//! Object merges for the compiled engine. The interpreted engine keeps its
//! original merge rules, including its handling of equal objects with nulls.
use std::rc::Rc;
use zen_types::variable::{Variable, VariableMap};

pub(crate) fn merge_ending<'a>(values: impl Iterator<Item = &'a Variable>) -> Variable {
    values.fold(Variable::empty_object(), |acc, data| acc.join_value(data))
}

pub(crate) fn merge_values<'a>(mut incoming: impl Iterator<Item = &'a Variable>) -> Variable {
    let Some(first) = incoming.next() else {
        return Variable::empty_object();
    };

    let head = match first {
        Variable::Object(_) | Variable::Array(_) => first.clone(),
        _ => Variable::empty_object(),
    };

    incoming.fold(head, |prev, data| prev.join_value(data))
}

pub(crate) trait Merge {
    fn join_value(&self, patch: &Variable) -> Variable;
    fn patch_value(&self, patch: &Variable) -> Variable;
    fn merge_nested(&self, patch: &Variable) -> Variable;
}

impl Merge for Variable {
    fn join_value(&self, patch: &Variable) -> Variable {
        ValueMerge::Join.apply(self, patch, false)
    }

    fn patch_value(&self, patch: &Variable) -> Variable {
        ValueMerge::Patch.apply(self, patch, false)
    }

    fn merge_nested(&self, patch: &Variable) -> Variable {
        ValueMerge::Nested.apply(self, patch, false)
    }
}

/// The root uses join or patch semantics. Object members always merge recursively.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ValueMerge {
    Patch,
    Join,
    Nested,
}

type MergedPairs = ahash::AHashMap<(usize, usize), Option<Variable>>;

impl ValueMerge {
    /// Only read-only plans may reuse a result for two references to the
    /// same pair of objects. A later write must see separate receivers.
    pub(crate) fn apply(self, base: &Variable, patch: &Variable, read_only: bool) -> Variable {
        let mut value = base.shallow_clone();
        let mut pairs = read_only.then(MergedPairs::default);
        merge_by_value(&mut value, patch, self, &mut pairs);
        value
    }
}

fn merge_child(doc: &mut Variable, patch: &Variable, pairs: &mut Option<MergedPairs>) -> bool {
    // Both operands stay alive through this merge. No identities are cached
    // across rows, mutations or separate merges, including the root operation.
    let key = match (&*doc, patch) {
        (Variable::Object(a), Variable::Object(b))
            if pairs.is_some() && !Rc::ptr_eq(a, b) && Rc::strong_count(b) > 1 =>
        {
            (Rc::as_ptr(a) as usize, Rc::as_ptr(b) as usize)
        }
        _ => return merge_by_value(doc, patch, ValueMerge::Nested, pairs),
    };
    if let Some(result) = pairs.as_ref().and_then(|known| known.get(&key)) {
        if let Some(value) = result {
            *doc = value.clone();
        }
        return result.is_some();
    }
    let changed = merge_by_value(doc, patch, ValueMerge::Nested, pairs);
    if let Some(known) = pairs {
        known.insert(key, changed.then(|| doc.clone()));
    }
    changed
}

fn merge_by_value(
    doc: &mut Variable,
    patch: &Variable,
    level: ValueMerge,
    pairs: &mut Option<MergedPairs>,
) -> bool {
    let top_level = level != ValueMerge::Nested;

    if top_level {
        match patch {
            Variable::Array(_) => {
                *doc = patch.shallow_clone();
                return true;
            }
            Variable::Object(_) => {}
            _ => return false,
        }
    }

    let (Variable::Object(doc_ref), Variable::Object(patch_ref)) = (&*doc, patch) else {
        let new_value = patch.shallow_clone();
        if *doc != new_value {
            *doc = new_value;
            return true;
        }
        return false;
    };
    let same = Rc::ptr_eq(doc_ref, patch_ref);
    let doc_ref = doc_ref.clone();
    let current = doc_ref.borrow();
    let patch = patch_ref.borrow();
    // Only a shared receiver is a no-op. A distinct patch with the
    // same fields still deletes null-valued keys.
    let unchanged = same
        && !(level == ValueMerge::Patch
            && patch
                .iter()
                .any(|(_, value)| matches!(value, Variable::Null)));
    if unchanged {
        return false;
    }
    match current.merge_cow(&patch, |entry, value| merge_child(entry, value, pairs)) {
        Some(Some(map)) => {
            drop(current);
            *doc = Variable::from_object(map);
            return true;
        }
        Some(None) => return false,
        None => {}
    }

    let mut map: Option<VariableMap> = None;
    for (key, value) in patch.iter() {
        match value {
            Variable::Null => {
                if current.contains_key(key) {
                    map.get_or_insert_with(|| current.clone()).remove(key);
                }
            }
            _ => {
                let mut entry = current
                    .get(key)
                    .map_or(Variable::Null, Variable::shallow_clone);
                if merge_child(&mut entry, value, pairs) {
                    *map.get_or_insert_with(|| current.clone())
                        .entry(key.clone())
                        .or_insert(Variable::Null) = entry;
                }
            }
        }
    }
    drop(current);
    match map {
        Some(map) => {
            *doc = Variable::from_object(map);
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use zen_types::rccell::RcCell;

    fn object(pairs: Vec<(&str, Variable)>) -> Variable {
        let mut map = VariableMap::new();
        for (key, value) in pairs {
            map.insert_new_str(key, value);
        }
        Variable::from_object(map)
    }

    fn alike(a: &Variable, b: &Variable) -> bool {
        match (a, b) {
            (Variable::Number(x), Variable::Number(y)) => x == y && x.scale() == y.scale(),
            (Variable::Array(x), Variable::Array(y)) => {
                let (x, y) = (x.borrow(), y.borrow());
                x.len() == y.len() && x.iter().zip(y.iter()).all(|(x, y)| alike(x, y))
            }
            (Variable::Object(x), Variable::Object(y)) => {
                let (x, y) = (x.borrow(), y.borrow());
                x.len() == y.len()
                    && x.iter()
                        .all(|(key, x)| y.get(key).is_some_and(|y| alike(x, y)))
            }
            _ => a == b,
        }
    }

    #[test]
    fn merges_keep_the_existing_form_of_an_equal_value() {
        let n = Variable::Number;
        let doc = object(vec![
            ("a", n("3.0".parse().unwrap())),
            ("b", Variable::from_array(vec![n("1.50".parse().unwrap())])),
            ("c", object(vec![("d", n("2.00".parse().unwrap()))])),
            ("e", n("1".parse().unwrap())),
        ]);
        let patch = object(vec![
            ("a", n("3".parse().unwrap())),
            ("b", Variable::from_array(vec![n("1.5".parse().unwrap())])),
            ("c", object(vec![("d", n("2".parse().unwrap()))])),
        ]);
        for merged in [
            doc.join_value(&patch),
            doc.patch_value(&patch),
            doc.merge_nested(&patch),
            doc.depth_clone(8).merge_clone(&patch),
        ] {
            assert!(alike(&merged, &doc), "{merged}");
        }
    }

    #[test]
    fn repeated_pairs_share_only_in_a_read_only_merge() {
        let base = Variable::from(json!({"keep": 1, "remove": 2}));
        let patch = Variable::from(json!({"extra": 3, "remove": null}));
        let pair = |v: &Variable| object(vec![("a", v.clone()), ("b", v.clone())]);
        let (left, right) = (pair(&base), pair(&patch));
        for level in [ValueMerge::Join, ValueMerge::Nested, ValueMerge::Patch] {
            for read_only in [true, false] {
                let out = level.apply(&left, &right, read_only);
                assert_eq!(
                    out.to_value(),
                    json!({"a":{"keep":1,"extra":3},"b":{"keep":1,"extra":3}})
                );
                let a = out.dot("a").unwrap().as_object().unwrap();
                let b = out.dot("b").unwrap().as_object().unwrap();
                assert_eq!(RcCell::ptr_eq(&a, &b), read_only);
            }
        }
        assert_eq!(base.to_value(), json!({"keep": 1, "remove": 2}));
        assert_eq!(patch.to_value(), json!({"extra": 3, "remove": null}));
    }
}
