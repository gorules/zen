use ahash::HashSet;
use smallvec::SmallVec;
use std::rc::Rc;
use zen_expression::Variable;

// The input owns every address for this read-only walk. Unshared
// containers have only one path to them and need no entry at all.
enum Seen {
    Inline(SmallVec<[*const (); 8]>),
    Many(HashSet<*const ()>),
}

impl Seen {
    fn insert(&mut self, id: *const ()) -> bool {
        let ids = match self {
            Self::Many(set) => return set.insert(id),
            Self::Inline(ids) => ids,
        };
        if ids.contains(&id) {
            return false;
        }
        if ids.len() < ids.capacity() {
            ids.push(id);
        } else {
            *self = Self::Many(ids.iter().copied().chain([id]).collect());
        }
        true
    }
}

/// Search a read-only value once per shared container. Decision inputs can
/// reference the same upstream result through many branches of their history.
#[inline]
pub(crate) fn any_nested(value: &Variable, predicate: impl Fn(&Variable) -> bool) -> bool {
    // Keep the ordinary root and scalar leaves off the stack-growth path.
    // Only an edge into a nested container can extend the recursion.
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn descend(value: &Variable, seen: &mut Seen, predicate: &impl Fn(&Variable) -> bool) -> bool {
        visit(value, seen, predicate)
    }

    fn visit(value: &Variable, seen: &mut Seen, predicate: &impl Fn(&Variable) -> bool) -> bool {
        let shared = match value {
            Variable::Object(map) if Rc::strong_count(map) > 1 => Some(Rc::as_ptr(map).cast()),
            Variable::Array(items) if Rc::strong_count(items) > 1 => Some(Rc::as_ptr(items).cast()),
            _ => None,
        };
        if shared.is_some_and(|id| !seen.insert(id)) {
            return false;
        }
        if predicate(value) {
            return true;
        }
        let child = |v: &Variable| match v {
            Variable::Object(_) | Variable::Array(_) => descend(v, seen, predicate),
            _ => predicate(v),
        };
        match value {
            Variable::Object(map) => map.borrow().values().any(child),
            Variable::Array(items) => items.borrow().iter().any(child),
            _ => unreachable!("container"),
        }
    }

    match value {
        Variable::Object(_) | Variable::Array(_) => {
            visit(value, &mut Seen::Inline(SmallVec::new()), &predicate)
        }
        _ => predicate(value),
    }
}

pub(crate) struct Failure;

impl Failure {
    pub const EXPRESSION: &'static str = "Failed to evaluate expression";

    pub fn expression(source: &str) -> String {
        format!(r#"{}: "{source}""#, Self::EXPRESSION)
    }

    pub fn input(error: impl std::fmt::Display) -> String {
        format!("{}: {error}", Self::EXPRESSION)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::{Cell, RefCell};

    #[test]
    fn shared_containers_keep_their_first_preorder_visit_across_overflow() {
        for count in [1, 8, 9, 64] {
            let mut values = Vec::new();
            let mut expected = vec![json!("array")];
            for i in 0..count {
                let (child, label) = if i % 2 == 0 {
                    (Variable::from(json!([i])), "array")
                } else {
                    (Variable::from(json!({"x":i})), "object")
                };
                expected.extend([json!(label), json!(i)]);
                values.push(child.clone());
                values.push(child);
            }
            // Revisit both the first and most recent identities after
            // promotion. Equal scalars still have separate occurrences.
            let mut children = values.clone();
            children.extend(values.into_iter().rev());
            children.extend([Variable::Null, Variable::Null]);
            expected.extend([json!(null), json!(null)]);
            let root = Variable::from_array(children);
            let visits = RefCell::new(Vec::new());
            assert!(!any_nested(&root, |v| {
                visits.borrow_mut().push(match v {
                    Variable::Array(_) => json!("array"),
                    Variable::Object(_) => json!("object"),
                    _ => v.to_value(),
                });
                false
            }));
            assert_eq!(visits.into_inner(), expected);
        }
    }

    #[test]
    fn back_edges_stop_before_the_predicate_and_a_hit_skips_later_borrows() {
        let object = Variable::empty_object();
        let array = Variable::from_array(vec![object.clone(), Variable::Null]);
        object.dot_insert("back", array.clone());
        let visits = Cell::new(0);
        let found = any_nested(&object, |_| {
            visits.set(visits.get() + 1);
            false
        });
        object.as_object().unwrap().borrow_mut().remove_str("back");
        assert!(!found);
        assert_eq!(visits.get(), 3);
        let map = object.as_object().unwrap();
        let _guard = map.borrow_mut();
        assert!(any_nested(&array, |v| matches!(v, Variable::Object(_))));
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn deeply_nested_containers_reach_a_scalar_without_recursive_drop() {
        let mut value = Variable::Null;
        for _ in 0..4096 {
            value = Variable::from_array(vec![value]);
        }
        let found = any_nested(&value, |v| matches!(v, Variable::Null));
        while let Variable::Array(array) = value {
            value = array.borrow_mut().pop().unwrap();
        }
        assert!(found);
    }
}
