//! Object merges for the compiled engine. The interpreted engine keeps its
//! original merge rules, including its handling of equal objects with nulls.
use std::rc::Rc;
use zen_types::variable::{Variable, VariableMap};

pub(crate) fn merge_ending<'a>(values: impl Iterator<Item = &'a Variable>) -> Variable {
    values.fold(Variable::empty_object(), |acc, data| acc.join_value(data))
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

// Public from_shape maps can carry a different number of keys and values.
// Only the zipped prefix is visible. Its shape already exists in the
// parent chain, including the original order and any repeated names.
pub(crate) fn repaired(map: &VariableMap) -> Option<VariableMap> {
    let mut shape = map.shape()?;
    if shape.len() == map.len() {
        return None;
    }
    while shape.len() > map.len() {
        shape = shape.parent().expect("nonempty shape has a parent");
    }
    Some(VariableMap::from_shape(
        shape.clone(),
        map.values().cloned(),
    ))
}

// An unrelated public shape can install a duplicate-key transition.
// Replace the existing slot before considering append transitions.
pub(crate) fn write_member(map: &mut VariableMap, key: &str, value: Variable) {
    if let Some(slot) = map.get_mut_str(key) {
        *slot = value;
    } else {
        map.insert_new_str(key, value);
    }
}

// Merge equality keeps the existing representation of an equal array.
// Its elements can themselves contain public objects. Follow the same
// comparisons as Variable, with checked access to visible slots only.
pub(crate) fn equal(a: &Variable, b: &Variable) -> bool {
    match (a, b) {
        (Variable::Array(a), Variable::Array(b)) => {
            if Rc::ptr_eq(a, b) {
                return true;
            }
            let (a, b) = (a.borrow(), b.borrow());
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(a, b)| equal(a, b))
        }
        (Variable::Object(a), Variable::Object(b)) => {
            let (a, b) = (a.borrow(), b.borrow());
            visible_len(&a) == visible_len(&b)
                && a.iter()
                    .all(|(key, v)| member(&b, key).is_some_and(|w| equal(v, w)))
        }
        _ => a == b,
    }
}

pub(crate) fn visible_len(map: &VariableMap) -> usize {
    map.shape().map_or(map.len(), |s| s.len().min(map.len()))
}

pub(crate) fn member<'a>(map: &'a VariableMap, key: &str) -> Option<&'a Variable> {
    match map.slots() {
        Some((shape, values)) => values.get(shape.index_of(key)?),
        None => map.get_str(key),
    }
}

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
        if !equal(doc, patch) {
            *doc = patch.shallow_clone();
            return true;
        }
        return false;
    };
    let same = Rc::ptr_eq(doc_ref, patch_ref);
    // Only a shared receiver is a no-op. A distinct patch with the
    // same fields still deletes null-valued keys.
    if same
        && !(level == ValueMerge::Patch
            && patch_ref
                .borrow()
                .iter()
                .any(|(_, v)| matches!(v, Variable::Null)))
    {
        return false;
    }
    let result = {
        let current = doc_ref.borrow();
        let patch = patch_ref.borrow();
        // Both the cached slot plan and the fallback index by shape.
        // Repair only the two shells that this merge actually inspects.
        let left = repaired(&current);
        let right = if same { None } else { repaired(&patch) };
        let base = left.as_ref().unwrap_or(&current);
        let incoming = if same {
            base
        } else {
            right.as_ref().unwrap_or(&patch)
        };
        merge_objects(base, incoming, pairs).or(left)
    };
    if let Some(map) = result {
        *doc = Variable::from_object(map);
        true
    } else {
        false
    }
}

fn merge_objects(
    current: &VariableMap,
    patch: &VariableMap,
    pairs: &mut Option<MergedPairs>,
) -> Option<VariableMap> {
    if let Some(map) = current.merge_cow(patch, |entry, value| merge_child(entry, value, pairs)) {
        return map;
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
    map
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

    fn shaped(names: &[&str], values: Vec<Variable>) -> Variable {
        use zen_types::symbol::Symbol;
        use zen_types::variable::Shape;
        let keys: Vec<_> = names
            .iter()
            .map(|name| Symbol::from(name.to_string()))
            .collect();
        Variable::from_object(VariableMap::from_shape(Shape::of(&keys), values))
    }

    #[test]
    fn each_merge_uses_the_visible_prefix_on_both_sides() {
        let cases = [
            (shaped(&["x"], vec![]), json!({"x":null}).into(), json!({})),
            (
                shaped(&["hole", "x"], vec![]),
                json!({"x":2}).into(),
                json!({"x":2}),
            ),
            (
                shaped(&["a"], vec![json!(1).into(), Variable::Bool(true)]),
                json!({"x":2}).into(),
                json!({"a":1,"x":2}),
            ),
            (
                json!({"a":1}).into(),
                shaped(&["x", "hole"], vec![json!(2).into()]),
                json!({"a":1,"x":2}),
            ),
            (
                json!({"x":1}).into(),
                shaped(&["x"], vec![Variable::Null, Variable::Bool(true)]),
                json!({}),
            ),
            (
                shaped(&["a", "hole"], vec![json!(1).into()]),
                shaped(&["x"], vec![json!(2).into(), Variable::Null]),
                json!({"a":1,"x":2}),
            ),
        ];
        for (base, patch, expected) in cases {
            let original = (base.to_value(), patch.to_value());
            for level in [ValueMerge::Join, ValueMerge::Nested, ValueMerge::Patch] {
                for nested in [false, true] {
                    let wrap = |v: &Variable| {
                        if nested {
                            object(vec![("inner", v.clone())])
                        } else {
                            v.clone()
                        }
                    };
                    let out = level.apply(&wrap(&base), &wrap(&patch), false);
                    let value = if nested {
                        out.dot("inner").unwrap()
                    } else {
                        out
                    };
                    assert_eq!(value.to_value(), expected);
                    let map = value.as_object().unwrap();
                    assert!(repaired(&map.borrow()).is_none());
                    assert!(value.dot("hole").is_none());
                }
            }
            assert_eq!((base.to_value(), patch.to_value()), original);
        }
    }

    #[test]
    fn a_public_shape_wider_than_the_spill_point_keeps_its_visible_parent() {
        use zen_types::symbol::Symbol;
        use zen_types::variable::Shape;
        let keys: Vec<_> = (0..40).map(|i| Symbol::from(format!("wide-{i}"))).collect();
        let shape = Shape::of(&keys);
        let short = VariableMap::from_shape(shape.clone(), vec![Variable::Bool(true); 39]);
        let prefix = repaired(&short).unwrap();
        assert_eq!(prefix.shape_id(), Some(shape.parent().unwrap().id()));
        assert_eq!(prefix.len(), 39);
        assert!(prefix.keys().eq(keys[..39].iter()));
    }

    #[test]
    fn arity_repair_preserves_duplicate_slots_self_merges_and_shared_children() {
        let one = Variable::Bool(true);
        let two = Variable::Bool(false);
        let repeated = shaped(&["x", "x", "missing"], vec![one.clone(), two.clone()]);
        let merged = repeated.join_value(&json!({"last":3}).into());
        let map = merged.as_object().unwrap();
        let map = map.borrow();
        assert!(map.keys().map(|k| k.as_str()).eq(["x", "x", "last"]));
        assert_eq!(merged.dot("x"), Some(one));
        assert_eq!(merged.to_value(), json!({"x":false,"last":3}));
        let exact = shaped(&["x", "x"], vec![Variable::Bool(true), two]);
        assert!(repaired(&exact.as_object().unwrap().borrow()).is_none());

        let child = Variable::from(json!({"cold":1}));
        let base = shaped(
            &["keep", "remove", "hole"],
            vec![child.clone(), Variable::Null],
        );
        let original = base.as_object().unwrap();
        for level in [ValueMerge::Join, ValueMerge::Nested] {
            let result = level.apply(&base, &base, false);
            assert!(RcCell::ptr_eq(&result.as_object().unwrap(), &original));
        }
        let cleaned = base.patch_value(&base);
        assert_eq!(cleaned.to_value(), json!({"keep":{"cold":1}}));
        let pair = |v: Variable| object(vec![("a", v.clone()), ("b", v)]);
        let left = pair(base.clone());
        let right = pair(shaped(&["x", "hole"], vec![json!(2).into()]));
        for read_only in [false, true] {
            let merged = ValueMerge::Join.apply(&left, &right, read_only);
            let a = merged.dot("a").unwrap().as_object().unwrap();
            let b = merged.dot("b").unwrap().as_object().unwrap();
            assert_eq!(RcCell::ptr_eq(&a, &b), read_only);
            assert!(RcCell::ptr_eq(
                &merged.dot("a.keep").unwrap().as_object().unwrap(),
                &child.as_object().unwrap()
            ));
            assert_eq!(merged.dot("a.x").unwrap().to_value(), json!(2));
        }
        assert_eq!(base.to_value(), json!({"keep":{"cold":1},"remove":null}));
        assert_eq!(original.borrow().shape().unwrap().len(), 3);
        assert_eq!(original.borrow().len(), 2);
    }

    #[test]
    fn array_equality_checks_nested_visible_slots_and_retains_equal_receivers() {
        let list = |item| Variable::from_array(vec![item]);
        let prior = list(json!({"x":true}).into());
        for (key, same) in [("x", true), ("other", false)] {
            let incoming = list(shaped(&[key, "x"], vec![Variable::Bool(true)]));
            assert_eq!(equal(&prior, &incoming), same);
            assert_eq!(equal(&incoming, &prior), same);
            let merged = prior.merge_nested(&incoming);
            let expected = if same { &prior } else { &incoming };
            assert!(RcCell::ptr_eq(
                &merged.as_array().unwrap(),
                &expected.as_array().unwrap()
            ));
        }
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
