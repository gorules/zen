//! Walks which would not end, because a record is inside itself.
use crate::variable::Variable;
use ahash::HashSet;
use std::rc::Rc;

type Pair = (usize, usize);

impl Variable {
    /// Whether it leads back to itself.
    pub fn endless(&self) -> bool {
        let again = |open: &[Pair], pair| open.contains(&pair).then_some(true);
        Self::walk(self, self, &mut vec![], &mut Default::default(), &again)
    }
    /// A copy which shares nothing, if there is an end to it.
    pub fn separate(&self) -> Option<Self> {
        (!self.endless()).then(|| self.deep_clone())
    }
    /// `merge_clone`, if there is an end to it.
    pub fn merged(mut self, patch: &Self) -> Option<Self> {
        (!self.circles(patch)).then(|| self.merge_clone(patch))
    }
    /// `merge`, unless it comes to a record which it is still changing.
    pub fn merged_in_place(mut self, patch: &Self) -> Option<Self> {
        (!self.collides(patch)).then(|| self.merge(patch))
    }
    fn circles(&self, patch: &Self) -> bool {
        let again = |open: &[Pair], pair: Pair| match pair.0 == pair.1 {
            true => Some(false),
            false => open.contains(&pair).then_some(true),
        };
        Self::walk(self, patch, &mut vec![], &mut Default::default(), &again)
    }
    fn collides(&self, patch: &Self) -> bool {
        let again = |open: &[Pair], (a, b): Pair| {
            let busy = |&(x, y): &Pair| a == x || a == y || b == x;
            (a == b || open.iter().any(busy)).then_some(a != b)
        };
        Self::walk(self, patch, &mut vec![], &mut Default::default(), &again)
    }
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn walk(
        a: &Self,
        b: &Self,
        open: &mut Vec<Pair>,
        done: &mut HashSet<Pair>,
        again: &dyn Fn(&[Pair], Pair) -> Option<bool>,
    ) -> bool {
        let pair = match (a, b) {
            (Self::Array(a), Self::Array(b)) => (Rc::as_ptr(a).addr(), Rc::as_ptr(b).addr()),
            (Self::Object(a), Self::Object(b)) => (Rc::as_ptr(a).addr(), Rc::as_ptr(b).addr()),
            _ => return false,
        };
        if let Some(found) = again(open, pair) {
            return found;
        }
        if done.contains(&pair) {
            return false;
        }
        open.push(pair);
        let found = match (a, b) {
            (Self::Array(a), Self::Array(b)) => {
                let (a, b) = (a.borrow(), b.borrow());
                let mut items = a.iter().zip(b.iter());
                a.len() == b.len() && items.any(|(a, b)| Self::walk(a, b, open, done, again))
            }
            (Self::Object(a), Self::Object(b)) => {
                let (a, b) = (a.borrow(), b.borrow());
                b.iter().any(|(key, v)| {
                    let own = a.get(key);
                    own.is_some_and(|own| Self::walk(own, v, open, done, again))
                })
            }
            _ => false,
        };
        open.pop();
        done.insert(pair);
        found
    }
}
