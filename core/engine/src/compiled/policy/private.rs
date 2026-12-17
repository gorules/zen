use std::rc::Rc;
use std::sync::Arc;

use ahash::{HashSet, HashSetExt};
use zen_expression::variable::Variable;

pub(crate) struct Privacy {
    pub(crate) written: Written,
    pub(crate) pools: Vec<Arc<str>>,
}

#[derive(Default)]
pub(crate) struct Written {
    keys: Vec<(Arc<str>, Written)>,
    members: Option<Box<Written>>,
}

impl Written {
    pub(crate) fn at(&mut self, path: &str) -> &mut Written {
        path.split('.')
            .filter(|part| !part.is_empty())
            .fold(self, |node, part| {
                let at = match node.keys.iter().position(|(key, _)| key.as_ref() == part) {
                    Some(at) => at,
                    None => {
                        node.keys.push((Arc::from(part), Written::default()));
                        node.keys.len() - 1
                    }
                };
                &mut node.keys[at].1
            })
    }

    pub(crate) fn parents(&mut self, path: &str) {
        if let Some((parents, _)) = path.rsplit_once('.') {
            self.at(parents);
        }
    }

    pub(crate) fn reaches(&self, path: &str) -> bool {
        let mut node = self;
        for part in path.split('.').filter(|part| !part.is_empty()) {
            match node.keys.iter().find(|(key, _)| key.as_ref() == part) {
                Some((_, next)) => node = next,
                None => return false,
            }
        }
        true
    }

    pub(crate) fn members(&mut self) -> &mut Written {
        self.members.get_or_insert_with(Box::default)
    }

    pub(crate) fn apply(&self, owned: &mut Owned, node: &Variable) {
        if let Some(object) = node.as_object() {
            for (key, written) in &self.keys {
                let child = object
                    .borrow_mut()
                    .get_mut_str(key)
                    .and_then(|slot| owned.claim(slot));
                if let Some(child) = child {
                    written.apply(owned, &child);
                }
            }
        }
        let Some(members) = &self.members else {
            return;
        };
        match node {
            Variable::Array(items) => {
                let count = items.borrow().len();
                for at in 0..count {
                    let item = owned.claim(&mut items.borrow_mut()[at]);
                    if let Some(item) = item {
                        members.apply(owned, &item);
                    }
                }
            }
            Variable::Object(_) => members.apply(owned, node),
            _ => {}
        }
    }
}

#[derive(Default)]
pub(crate) struct Owned(Option<HashSet<usize>>);

impl Owned {
    pub(crate) fn tracked() -> Self {
        Self(Some(HashSet::new()))
    }

    fn address(value: &Variable) -> Option<usize> {
        match value {
            Variable::Object(map) => Some(Rc::as_ptr(map) as *const () as usize),
            Variable::Array(items) => Some(Rc::as_ptr(items) as *const () as usize),
            _ => None,
        }
    }

    pub(crate) fn own(&mut self, value: &Variable) {
        if let (Some(seen), Some(at)) = (&mut self.0, Self::address(value)) {
            seen.insert(at);
        }
    }

    fn claim(&mut self, slot: &mut Variable) -> Option<Variable> {
        let at = Self::address(slot)?;
        if !self.0.as_ref().is_some_and(|seen| seen.contains(&at)) {
            *slot = slot.depth_clone(1);
            self.own(slot);
        }
        Some(slot.shallow_clone())
    }
}
