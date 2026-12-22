//! Compact graph snapshots. Keep user keys separate from wire directives.
use super::Pointer;
use serde_json::{json, Map, Value};
pub(super) struct Patch;
impl Patch {
    pub(super) fn overlay(base: &mut Value, update: &Value) {
        if let (Some(a), Some(b)) = (base.as_object_mut(), update.as_object()) {
            for (k, v) in b {
                Self::overlay(a.entry(k).or_insert(Value::Null), v);
            }
        } else {
            *base = update.clone();
        }
    }
    pub(super) fn change(before: &Value, after: &Value, force: bool) -> Value {
        let mut literal = Self::literal_value(after);
        if !before.is_object() || !after.is_object() {
            return literal;
        }
        let mut set = Map::new();
        let mut deleted = vec![];
        Self::diff(before, after, "", &mut set, &mut deleted);
        let mut patch = json!({});

        if !deleted.is_empty() {
            deleted.sort();
            patch["$delete"] = json!(deleted);
        }
        if !set.is_empty() {
            patch["$set"] = Value::Object(
                set.into_iter()
                    .map(|(k, v)| (k, Self::literal_value(&v)))
                    .collect(),
            );
        }
        if (force && literal.get("$literal").is_none())
            || patch.to_string().len() < literal.to_string().len()
        {
            literal = patch;
        }
        literal
    }
    fn diff(
        a: &Value,
        b: &Value,
        path: &str,
        set: &mut Map<String, Value>,
        deleted: &mut Vec<String>,
    ) {
        if a == b {
            return;
        }
        let mut changes = Map::new();
        let mut removals = vec![];
        if let (Value::Object(old), Value::Object(new)) = (a, b) {
            for k in old.keys() {
                if !new.contains_key(k) {
                    removals.push(format!("{path}{}", Pointer::encode(k)));
                }
            }
            for (k, v) in new {
                let key = format!("{path}{}", Pointer::encode(k));
                if let Some(w) = old.get(k) {
                    Self::diff(w, v, &key, &mut changes, &mut removals);
                } else if v.as_object().is_some_and(|o| !o.is_empty()) {
                    Self::diff(&json!({}), v, &key, &mut changes, &mut removals);
                } else {
                    changes.insert(key, v.clone());
                }
            }
        } else if let (Value::Array(old), Value::Array(new)) = (a, b) {
            if old.len() != new.len() {
                set.insert(path.into(), b.clone());
                return;
            }
            for (i, (x, y)) in old.iter().zip(new).enumerate() {
                Self::diff(x, y, &format!("{path}/{i}"), &mut changes, &mut removals);
            }
        } else {
            set.insert(path.into(), b.clone());
            return;
        }
        if !path.is_empty() && !changes.is_empty() {
            let cost = changes
                .iter()
                .map(|(key, value)| key.len() + value.to_string().len() + 4)
                .sum::<usize>();
            let same = a
                .as_object()
                .is_some_and(|old| old.iter().any(|(k, v)| b.get(k) == Some(v)));
            if !same
                && path.len() + b.to_string().len() + 4
                    < cost + removals.iter().map(|s| s.len() + 3).sum::<usize>()
            {
                set.insert(path.into(), b.clone());
                return;
            }
        }
        set.extend(changes);
        deleted.extend(removals);
    }

    pub(super) fn literal_value(v: &Value) -> Value {
        match v {
            Value::Object(o) if o.keys().any(|k| k.starts_with('$')) => json!({"$literal":v}),
            Value::Object(o) => Value::Object(
                o.iter()
                    .map(|(k, v)| (k.clone(), Self::literal_value(v)))
                    .collect(),
            ),
            Value::Array(a) => Value::Array(a.iter().map(Self::literal_value).collect()),
            _ => v.clone(),
        }
    }
    pub(super) fn literal(v: &Value) -> Value {
        super::Series::pack(Self::literal_value(v))
    }
}
