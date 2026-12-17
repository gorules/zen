//! V1 merges terminal nodes into one accumulator. A write to an object
//! already held elsewhere in the result is observable at both paths.
//! Keep the input, sibling rows and recorded node values immutable.
use crate::compiled::host::graph::walker::GraphWalker;
use crate::compiled::merge::Merge;
use std::rc::Rc;
use zen_expression::Variable;

type Changes = ahash::HashMap<usize, Variable>;

pub(super) fn merge(parts: &[Variable]) -> Variable {
    if parts.len() < 2 {
        return GraphWalker::merge_ending(parts.iter());
    }
    let mut current = Variable::empty_object();
    let mut changes = Changes::default();
    for part in parts {
        let next = current.join_value(part);
        changed_children(&current, &next, &mut changes);
        current = if changes.is_empty() {
            next
        } else {
            let linked = relink(&next, &mut changes);
            changes.clear();
            linked
        };
    }
    current
}

#[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
fn changed_children(before: &Variable, after: &Variable, changes: &mut Changes) {
    let (Variable::Object(left), Variable::Object(right)) = (before, after) else {
        return;
    };
    if Rc::ptr_eq(left, right) {
        return;
    }
    let right = right.borrow();
    for (key, old) in left.borrow().iter() {
        let Variable::Object(original) = old else {
            continue;
        };
        let Some(new @ Variable::Object(updated)) = right.get_str(key) else {
            continue;
        };
        if !Rc::ptr_eq(original, updated) {
            changes.insert(Rc::as_ptr(original) as usize, new.clone());
            changed_children(old, new, changes);
        }
    }
}

#[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
fn relink(value: &Variable, changes: &mut Changes) -> Variable {
    match value {
        Variable::Object(o) => {
            let key = Rc::as_ptr(o) as usize;
            if let Some(updated) = changes.remove(&key) {
                // A back-reference in the patch sees the previous value.
                let result = relink(&updated, changes);
                changes.insert(key, updated);
                return result;
            }
            Variable::from_object(o.borrow().map_values(|v| relink(v, changes)))
        }
        Variable::Array(items) => {
            Variable::from_array(items.borrow().iter().map(|v| relink(v, changes)).collect())
        }
        _ => value.clone(),
    }
}
