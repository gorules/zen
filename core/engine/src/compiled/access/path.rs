use std::{ops::Deref, sync::Arc};
use zen_expression::Variable;

#[derive(Clone, Debug)]
pub(crate) struct Read {
    pub key: Arc<str>,
    parts: smallvec::SmallVec<[Arc<str>; 1]>,
}
impl Read {
    pub fn compile(key: &Arc<str>) -> Self {
        let parts = if key.contains('.') {
            key.split('.').map(Arc::from).collect()
        } else {
            smallvec::smallvec![key.clone()]
        };
        Self {
            key: key.clone(),
            parts,
        }
    }
    pub fn root(&self) -> &str {
        &self.parts[0]
    }
    pub fn parts(&self) -> &[Arc<str>] {
        &self.parts
    }
    pub fn get(&self, base: &Variable) -> Option<Variable> {
        self.parts.iter().try_fold(base.clone(), |v, key| {
            v.as_object()?.borrow().get_str(key).cloned()
        })
    }
}
impl AsRef<str> for Read {
    fn as_ref(&self) -> &str {
        &self.key
    }
}
impl Deref for Read {
    type Target = str;
    fn deref(&self) -> &str {
        &self.key
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Write(Arc<Read>);
impl Deref for Write {
    type Target = Read;
    fn deref(&self) -> &Read {
        &self.0
    }
}
impl Write {
    pub fn compile(key: &Arc<str>) -> Self {
        Self(Arc::new(Read::compile(key)))
    }
    fn parent(&self, base: &Variable, skip: usize) -> Option<Variable> {
        self.parts[..self.parts.len() - 1]
            .iter()
            .skip(skip)
            .try_fold(base.clone(), |v, key| {
                let o = v.as_object()?;
                let mut obj = o.borrow_mut();
                if let Some(next) = obj.get_str(key) {
                    return Some(next.clone());
                }
                let next = Variable::empty_object();
                obj.insert_str(key, next.clone());
                Some(next)
            })
    }
    pub fn insert(&self, base: &Variable, value: Variable) {
        let key = self.parts.last().unwrap();
        if self.parts.len() == 1 {
            if let Variable::Object(o) = base {
                o.borrow_mut().insert_str(key, value);
            }
        } else if let Some(Variable::Object(o)) = self.parent(base, 0) {
            o.borrow_mut().insert_str(key, value);
        }
    }
    pub fn insert_member(&self, base: &Variable, value: Variable) {
        if let Some(Variable::Object(o)) = self.parent(base, 1) {
            o.borrow_mut().insert_str(self.parts.last().unwrap(), value);
        }
    }
    pub fn remove(&self, base: &Variable) -> Option<Variable> {
        self.parent(base, 0)?
            .as_object()?
            .borrow_mut()
            .remove_str(self.parts.last()?)
    }
    pub fn cycles(&self, base: &Variable, value: &Variable, skip: usize) -> bool {
        if !value.is_array() && !value.is_object() {
            return false;
        }
        let mut ancestors = smallvec::SmallVec::<[*const (); 4]>::new();
        let mut head = base.clone();
        for key in self.parts.iter().skip(skip) {
            let Variable::Object(o) = head else { break };
            ancestors.push(std::rc::Rc::as_ptr(&o).cast());
            let Some(child) = o.borrow().get_str(key).cloned() else {
                break;
            };
            head = child;
        }
        value.reaches_any(&ancestors)
    }
    pub fn publish(&self, store: &Variable, value: Variable) {
        self.insert(
            store,
            if self.cycles(store, &value, 0) {
                value.deep_clone()
            } else {
                value
            },
        );
    }
}
