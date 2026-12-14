use crate::symbol::Symbol;
use crate::variable::map::Entry;
use crate::variable::ref_ser::RefSerializer;
use rust_decimal::Decimal;
use rust_decimal::prelude::Zero;
use serde_json::Value;
use std::any::Any;
use std::cell::RefCell;
use std::fmt::{Debug, Display, Formatter};
use std::ops::Deref;
use std::rc::Rc;

use crate::rcvalue::RcValue;
pub use crate::variable::conv::VariableConversionError;
pub use crate::variable::ref_deser::RefDeserializeError;
use crate::variable::ref_deser::RefDeserializer;
pub use de::VariableDeserializer;
pub use impls::ToVariable;

mod conv;
mod de;
mod impls;
mod map;
mod ref_deser;
mod ref_ser;
mod ser;
mod shape;

pub use crate::rccell::RcCell;

pub use crate::variable::map::{Iter as MapIter, VariableMap};
pub use crate::variable::shape::{Shape, ShapeHint};

thread_local! {
    static DOLLAR_KEY_RC: Rc<str> = Rc::from("$");
    static ROOT_KEY_RC: Rc<str> = Rc::from("$root");
}

pub enum Variable {
    Null,
    Bool(bool),
    Number(Decimal),
    String(Symbol),
    Array(RcCell<Vec<Variable>>),
    Object(RcCell<VariableMap>),
    Dynamic(Rc<dyn DynamicVariable>),
}

pub trait DynamicVariable: Display {
    fn type_name(&self) -> &'static str;

    fn as_any(&self) -> &dyn Any;

    fn to_value(&self) -> Value;

    fn as_text(&self) -> Option<&str> {
        None
    }
}

impl Variable {
    pub fn dollar_key() -> Symbol {
        Symbol::from_static("$")
    }

    pub fn root_key() -> Symbol {
        Symbol::from_static("$root")
    }

    pub fn nodes_key() -> Symbol {
        Symbol::from_static("$nodes")
    }

    pub fn key(name: &str) -> Symbol {
        Symbol::from(name)
    }

    pub fn dollar_key_rc() -> Rc<str> {
        DOLLAR_KEY_RC.with(Rc::clone)
    }

    pub fn root_key_rc() -> Rc<str> {
        ROOT_KEY_RC.with(Rc::clone)
    }

    pub fn from_array(arr: Vec<Self>) -> Self {
        Self::Array(Rc::new(RefCell::new(arr)))
    }

    pub fn serialize_ref(&self) -> RcValue {
        RefSerializer::new().serialize(self)
    }

    pub fn deserialize_ref(serialized: RcValue) -> Result<Self, RefDeserializeError> {
        RefDeserializer::new().deserialize(serialized)
    }

    pub fn from_object(obj: VariableMap) -> Self {
        Self::Object(Rc::new(RefCell::new(obj)))
    }

    pub fn empty_object() -> Self {
        Variable::Object(Default::default())
    }

    pub fn empty_array() -> Self {
        Variable::Array(Default::default())
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Variable::String(s) => Some(s.as_ref()),
            Variable::Dynamic(d) => d.as_text(),
            _ => None,
        }
    }

    pub fn as_rc_str(&self) -> Option<Rc<str>> {
        match self {
            Variable::String(s) => Some(Rc::from(s.as_str())),
            Variable::Dynamic(d) => d.as_text().map(Rc::from),
            _ => None,
        }
    }

    pub fn as_sym(&self) -> Option<&Symbol> {
        match self {
            Variable::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<RcCell<Vec<Variable>>> {
        match self {
            Variable::Array(arr) => Some(arr.clone()),
            _ => None,
        }
    }

    pub fn is_array(&self) -> bool {
        match self {
            Variable::Array(_) => true,
            _ => false,
        }
    }

    pub fn as_object(&self) -> Option<RcCell<VariableMap>> {
        match self {
            Variable::Object(obj) => Some(obj.clone()),
            _ => None,
        }
    }

    pub fn is_object(&self) -> bool {
        match self {
            Variable::Object(_) => true,
            _ => false,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Variable::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_number(&self) -> Option<Decimal> {
        match self {
            Variable::Number(n) => Some(*n),
            _ => None,
        }
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Variable::Null => "null",
            Variable::Bool(_) => "bool",
            Variable::Number(_) => "number",
            Variable::String(_) => "string",
            Variable::Array(_) => "array",
            Variable::Object(_) => "object",
            Variable::Dynamic(d) => d.type_name(),
        }
    }

    pub fn dynamic<T: DynamicVariable + 'static>(&self) -> Option<&T> {
        match self {
            Variable::Dynamic(d) => d.as_any().downcast_ref::<T>(),
            _ => None,
        }
    }

    pub fn to_value(&self) -> Value {
        Value::from(self.shallow_clone())
    }

    pub fn dot(&self, key: &str) -> Option<Variable> {
        key.split('.')
            .try_fold(self.shallow_clone(), |var, part| match var {
                Variable::Object(obj) => {
                    let reference = obj.borrow();
                    reference.get_str(part).map(|v| v.shallow_clone())
                }
                _ => None,
            })
    }

    fn dot_head_detach(&self, key: &str) -> (Variable, Option<Variable>) {
        let mut parts = Vec::from_iter(key.split('.'));
        parts.pop();

        let cloned_self = self.depth_clone(1);
        let head = parts
            .iter()
            .try_fold(cloned_self.shallow_clone(), |var, part| match var {
                Variable::Object(obj) => {
                    let mut obj_ref = obj.borrow_mut();
                    Some(match obj_ref.entry(Symbol::from(*part)) {
                        Entry::Occupied(mut occ) => {
                            let var = occ.get();
                            let new_obj = match var {
                                Variable::Object(_) => var.depth_clone(1),
                                _ => Variable::empty_object(),
                            };

                            occ.insert(new_obj.shallow_clone());
                            new_obj
                        }
                        Entry::Vacant(vac) => vac.insert(Self::empty_object()).shallow_clone(),
                    })
                }
                _ => None,
            });

        (cloned_self, head)
    }

    pub fn dot_remove(&self, key: &str) -> Option<Variable> {
        let mut parts = key.split('.');
        let last_part = parts.next_back()?;
        let head = parts.try_fold(self.shallow_clone(), |var, part| match var {
            Variable::Object(obj) => {
                let mut obj_ref = obj.borrow_mut();
                Some(match obj_ref.entry(Symbol::from(part)) {
                    Entry::Occupied(occ) => occ.get().shallow_clone(),
                    Entry::Vacant(vac) => vac.insert(Self::empty_object()).shallow_clone(),
                })
            }
            _ => None,
        })?;
        let Variable::Object(object_ref) = head else {
            return None;
        };

        let mut object = object_ref.borrow_mut();
        object.remove_str(last_part)
    }

    pub fn dot_insert(&self, key: &str, variable: Variable) -> Option<Variable> {
        let Some((parts, last_part)) = key.rsplit_once('.') else {
            let Variable::Object(object) = self else {
                return None;
            };
            return object.borrow_mut().insert_str(key, variable);
        };
        let head = parts
            .split('.')
            .try_fold(self.shallow_clone(), |var, part| match var {
                Variable::Object(obj) => {
                    let mut obj_ref = obj.borrow_mut();
                    if let Some(existing) = obj_ref.get_str(part) {
                        return Some(existing.shallow_clone());
                    }
                    let fresh = Self::empty_object();
                    obj_ref.insert_str(part, fresh.shallow_clone());
                    Some(fresh)
                }
                _ => None,
            })?;
        let Variable::Object(object_ref) = head else {
            return None;
        };

        let mut object = object_ref.borrow_mut();
        object.insert_str(last_part, variable)
    }

    pub fn escaped_insert(&self, path: &str, variable: Variable) -> Option<Variable> {
        use crate::path::DotPath;
        let Some((parts, last)) = path.rsplit_once('.') else {
            let Variable::Object(object) = self else {
                return None;
            };
            return object
                .borrow_mut()
                .insert_str(&DotPath::unescape(path), variable);
        };
        let head = parts
            .split('.')
            .try_fold(self.shallow_clone(), |var, part| match var {
                Variable::Object(obj) => {
                    let part = DotPath::unescape(part);
                    let mut obj_ref = obj.borrow_mut();
                    if let Some(existing) = obj_ref.get_str(&part) {
                        return Some(existing.shallow_clone());
                    }
                    let fresh = Self::empty_object();
                    obj_ref.insert_str(&part, fresh.shallow_clone());
                    Some(fresh)
                }
                _ => None,
            })?;
        let Variable::Object(object) = head else {
            return None;
        };
        let mut object = object.borrow_mut();
        object.insert_str(&DotPath::unescape(last), variable)
    }

    pub fn dot_insert_owned(&self, key: &str, variable: Variable) -> Option<Variable> {
        let mut parts = key.split('.');
        let last_part = parts.next_back()?;
        let head = parts.try_fold(self.shallow_clone(), |var, part| match var {
            Variable::Object(obj) => {
                let mut obj_ref = obj.borrow_mut();
                let detached = match obj_ref.get_str(part) {
                    Some(Variable::Object(existing)) if Rc::strong_count(existing) > 1 => {
                        Self::from_object(existing.borrow().clone())
                    }
                    Some(existing) => return Some(existing.shallow_clone()),
                    None => Self::empty_object(),
                };
                obj_ref.insert_str(part, detached.shallow_clone());
                Some(detached)
            }
            _ => None,
        })?;
        let Variable::Object(object_ref) = head else {
            return None;
        };

        let mut object = object_ref.borrow_mut();
        object.insert_str(last_part, variable)
    }

    pub fn dot_insert_cycles(&self, key: &str, variable: &Variable) -> bool {
        if !matches!(variable, Variable::Object(_) | Variable::Array(_)) {
            return false;
        }
        let Variable::Object(root) = self else {
            return false;
        };
        let mut ancestors: Vec<*const ()> = vec![Rc::as_ptr(root) as *const ()];
        let mut parts = key.split('.');
        parts.next_back();
        let mut head = root.clone();
        for part in parts {
            let next = match head.borrow().get_str(part) {
                Some(Variable::Object(next)) => next.clone(),
                _ => break,
            };
            ancestors.push(Rc::as_ptr(&next) as *const ());
            head = next;
        }
        drop(head);
        variable.reaches_any(&ancestors)
    }

    pub fn reaches_any(&self, targets: &[*const ()]) -> bool {
        let mut seen: std::collections::HashSet<*const ()> = Default::default();
        let mut pending: Vec<Variable> = vec![self.shallow_clone()];
        while let Some(current) = pending.pop() {
            let pointer = match &current {
                Variable::Object(object) => Rc::as_ptr(object) as *const (),
                Variable::Array(array) => Rc::as_ptr(array) as *const (),
                _ => continue,
            };
            if targets.contains(&pointer) {
                return true;
            }
            if !seen.insert(pointer) {
                continue;
            }
            match &current {
                Variable::Object(object) => pending.extend(
                    object
                        .borrow()
                        .values()
                        .filter(|value| matches!(value, Variable::Object(_) | Variable::Array(_)))
                        .map(Variable::shallow_clone),
                ),
                Variable::Array(array) => pending.extend(
                    array
                        .borrow()
                        .iter()
                        .filter(|value| matches!(value, Variable::Object(_) | Variable::Array(_)))
                        .map(Variable::shallow_clone),
                ),
                _ => {}
            }
        }
        false
    }

    pub fn dot_insert_detached(&self, key: &str, variable: Variable) -> Option<Variable> {
        let last_part = key.split('.').last()?;
        let (new_var, head_opt) = self.dot_head_detach(key);
        let head = head_opt?;
        let Variable::Object(object_ref) = head else {
            return None;
        };

        let mut object = object_ref.borrow_mut();
        object.insert(Symbol::from(last_part), variable);
        Some(new_var)
    }

    pub fn merge(&mut self, patch: &Variable) -> Variable {
        let _ = merge_variables(self, patch, true, MergeStrategy::InPlace);

        self.shallow_clone()
    }

    pub fn merge_clone(&mut self, patch: &Variable) -> Variable {
        let mut new_self = self.shallow_clone();

        let _ = merge_variables(&mut new_self, patch, true, MergeStrategy::CloneOnWrite);
        new_self
    }

    pub fn merge_value(&self, patch: &Variable) -> Variable {
        let mut new_self = self.shallow_clone();
        let _ = merge_by_value(&mut new_self, patch, true, false);
        new_self
    }

    pub fn patch_value(&self, patch: &Variable) -> Variable {
        let mut new_self = self.shallow_clone();
        let _ = merge_by_value(&mut new_self, patch, true, true);
        new_self
    }

    pub fn merge_nested(&self, patch: &Variable) -> Variable {
        let mut new_self = self.shallow_clone();
        let _ = merge_by_value(&mut new_self, patch, false, false);
        new_self
    }

    pub fn overlay_value(&self, patch: &Variable) -> Variable {
        let mut new_self = self.shallow_clone();
        let _ = overlay_by_value(&mut new_self, patch);
        new_self
    }

    pub fn alike(&self, other: &Variable) -> bool {
        match (self, other) {
            (Variable::Number(a), Variable::Number(b)) => a == b && a.scale() == b.scale(),
            (Variable::Array(a), Variable::Array(b)) => {
                RcCell::ptr_eq(a, b) || {
                    let (a, b) = (a.borrow(), b.borrow());
                    a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x.alike(y))
                }
            }
            (Variable::Object(a), Variable::Object(b)) => {
                RcCell::ptr_eq(a, b) || {
                    let (a, b) = (a.borrow(), b.borrow());
                    a.len() == b.len()
                        && a.iter()
                            .all(|(key, x)| b.get(key).is_some_and(|y| x.alike(y)))
                }
            }
            _ => self == other,
        }
    }

    pub fn shallow_clone(&self) -> Self {
        match self {
            Variable::Null => Variable::Null,
            Variable::Bool(b) => Variable::Bool(*b),
            Variable::Number(n) => Variable::Number(*n),
            Variable::String(s) => Variable::String(s.clone()),
            Variable::Array(a) => Variable::Array(a.clone()),
            Variable::Object(o) => Variable::Object(o.clone()),
            Variable::Dynamic(d) => Variable::Dynamic(d.clone()),
        }
    }

    pub fn deep_clone(&self) -> Self {
        match self {
            Variable::Array(a) => {
                let arr = a.borrow();
                Variable::from_array(arr.iter().map(Variable::deep_child).collect())
            }
            Variable::Object(o) => {
                Variable::from_object(o.borrow().map_values(Variable::deep_child))
            }
            _ => self.shallow_clone(),
        }
    }

    fn deep_child(&self) -> Self {
        match self {
            Variable::Array(_) | Variable::Object(_) => self.deep_nested(),
            _ => self.shallow_clone(),
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn deep_nested(&self) -> Self {
        self.deep_clone()
    }

    fn depth_child(&self, depth: usize) -> Self {
        match self {
            Variable::Array(_) | Variable::Object(_) if !depth.is_zero() => {
                self.depth_nested(depth)
            }
            _ => self.shallow_clone(),
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn depth_nested(&self, depth: usize) -> Self {
        self.depth_clone(depth)
    }

    pub fn depth_clone(&self, depth: usize) -> Self {
        match depth.is_zero() {
            true => self.shallow_clone(),
            false => match self {
                Variable::Array(a) => {
                    let arr = a.borrow();
                    Variable::from_array(arr.iter().map(|v| v.depth_child(depth - 1)).collect())
                }
                Variable::Object(o) => Variable::from_object(
                    o.borrow().map_values(|value| value.depth_child(depth - 1)),
                ),
                _ => self.shallow_clone(),
            },
        }
    }
}

impl Clone for Variable {
    fn clone(&self) -> Self {
        self.shallow_clone()
    }
}

#[derive(Copy, Clone)]
enum MergeStrategy {
    InPlace,
    CloneOnWrite,
}

fn merge_by_value(doc: &mut Variable, patch: &Variable, top_level: bool, deletes: bool) -> bool {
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
        if doc.alike(patch) {
            return false;
        }
        *doc = patch.shallow_clone();
        return true;
    };
    let same = Rc::ptr_eq(doc_ref, patch_ref);
    let doc_ref = doc_ref.clone();
    let current = doc_ref.borrow();
    let patch = patch_ref.borrow();
    let unchanged = match top_level && deletes {
        true => {
            same && !patch
                .iter()
                .any(|(_, value)| matches!(value, Variable::Null))
        }
        false => {
            same || patch.iter().any(|(key, value)| {
                matches!(value, Variable::Null) && matches!(current.get(key), Some(Variable::Null))
            }) && *current == *patch
        }
    };
    if unchanged {
        if same
            || current
                .iter()
                .all(|(key, x)| patch.get(key).is_some_and(|y| x.alike(y)))
        {
            return false;
        }
        drop(current);
        *doc = Variable::Object(patch_ref.clone());
        return true;
    }
    match current.merge_cow(&patch, |entry, value| {
        merge_by_value(entry, value, false, false)
    }) {
        Some(Some(map)) => {
            drop(current);
            *doc = Variable::from_object(map);
            return true;
        }
        Some(None) => return false,
        None => {}
    }

    let mut map: Option<VariableMap> = None;
    for (key, value) in patch.deref() {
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
                if merge_by_value(&mut entry, value, false, false) {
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

fn overlay_by_value(doc: &mut Variable, patch: &Variable) -> bool {
    match (&*doc, patch) {
        (_, Variable::Null) => false,
        (Variable::Object(doc_ref), Variable::Object(patch_ref)) => {
            if RcCell::ptr_eq(doc_ref, patch_ref) {
                return false;
            }
            let doc_ref = doc_ref.clone();
            let current = doc_ref.borrow();
            let mut map: Option<VariableMap> = None;
            for (key, value) in patch_ref.borrow().iter() {
                let mut entry = current
                    .get(key)
                    .map_or(Variable::Null, Variable::shallow_clone);
                if overlay_by_value(&mut entry, value) {
                    *map.get_or_insert_with(|| current.clone())
                        .entry(key.clone())
                        .or_insert(Variable::Null) = entry;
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
        _ if doc.alike(patch) => false,
        _ => {
            *doc = patch.shallow_clone();
            true
        }
    }
}

fn merge_variables(
    doc: &mut Variable,
    patch: &Variable,
    top_level: bool,
    strategy: MergeStrategy,
) -> bool {
    if patch.is_array() && top_level {
        *doc = patch.shallow_clone();
        return true;
    }

    if !patch.is_object() && top_level {
        return false;
    }

    if doc.is_object() && patch.is_object() {
        let doc_ref = doc.as_object().unwrap();
        let patch_ref = patch.as_object().unwrap();
        if RcCell::ptr_eq(&doc_ref, &patch_ref) {
            return false;
        }

        let patch = patch_ref.borrow();
        match strategy {
            MergeStrategy::InPlace => {
                if doc_ref.borrow_mut().merge_in_place(&patch, |entry, value| {
                    merge_variables(entry, value, false, strategy);
                }) {
                    return true;
                }
            }
            MergeStrategy::CloneOnWrite => {
                let merged = doc_ref.borrow().merge_cow(&patch, |entry, value| {
                    merge_variables(entry, value, false, strategy)
                });
                match merged {
                    Some(Some(map)) => {
                        *doc = Variable::from_object(map);
                        return true;
                    }
                    Some(None) => return false,
                    None => {}
                }
            }
        }
        match strategy {
            MergeStrategy::InPlace => {
                let mut map = doc_ref.borrow_mut();
                for (key, value) in patch.deref() {
                    if value == &Variable::Null {
                        map.remove(key);
                    } else {
                        let entry = map.entry(key.clone()).or_insert(Variable::Null);
                        merge_variables(entry, value, false, strategy);
                    }
                }

                return true;
            }
            MergeStrategy::CloneOnWrite => {
                let mut changed = false;
                let mut new_map: Option<VariableMap> = None;

                for (key, value) in patch.deref() {
                    // Get or create the new map if we haven't yet
                    let map = if let Some(ref mut m) = new_map {
                        m
                    } else {
                        let m = doc_ref.borrow().clone();
                        new_map = Some(m);
                        new_map.as_mut().unwrap()
                    };

                    if value == &Variable::Null {
                        // Remove null values
                        if map.remove(key).is_some() {
                            changed = true;
                        }
                    } else {
                        // Handle nested merging
                        let entry = map.entry(key.clone()).or_insert(Variable::Null);
                        if merge_variables(entry, value, false, strategy) {
                            changed = true;
                        }
                    }
                }

                // Only update doc if changes were made
                if changed {
                    if let Some(new_map) = new_map {
                        *doc = Variable::Object(Rc::new(RefCell::new(new_map)));
                    }
                    return true;
                }

                return false;
            }
        }
    } else {
        let new_value = patch.shallow_clone();
        if *doc != new_value {
            *doc = new_value;
            return true;
        }

        return false;
    }
}

impl Default for Variable {
    fn default() -> Self {
        Variable::Null
    }
}

impl Display for Variable {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Variable::Null => write!(f, "null"),
            Variable::Bool(b) => match *b {
                true => write!(f, "true"),
                false => write!(f, "false"),
            },
            Variable::Number(n) => write!(f, "{n}"),
            Variable::String(s) => write!(f, "\"{s}\""),
            Variable::Array(arr) => {
                let arr = arr.borrow();
                let s = arr
                    .iter()
                    .map(|v| v.to_string())
                    .collect::<Vec<String>>()
                    .join(",");
                write!(f, "[{s}]")
            }
            Variable::Object(obj) => {
                let obj = obj.borrow();
                let s = obj
                    .iter()
                    .map(|(k, v)| format!("\"{k}\":{v}"))
                    .collect::<Vec<String>>()
                    .join(",");

                write!(f, "{{{s}}}")
            }
            Variable::Dynamic(d) => write!(f, "{d}"),
        }
    }
}

impl Debug for Variable {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self)
    }
}

impl PartialEq for Variable {
    fn eq(&self, other: &Self) -> bool {
        match (&self, &other) {
            (Variable::Null, Variable::Null) => true,
            (Variable::Bool(b1), Variable::Bool(b2)) => b1 == b2,
            (Variable::Number(n1), Variable::Number(n2)) => n1 == n2,
            (Variable::String(s1), Variable::String(s2)) => s1.as_str() == s2.as_str(),
            (Variable::Array(a1), Variable::Array(a2)) => a1 == a2,
            (Variable::Object(obj1), Variable::Object(obj2)) => obj1 == obj2,
            (Variable::Dynamic(d1), Variable::Dynamic(d2)) => Rc::ptr_eq(d1, d2),
            _ => false,
        }
    }
}

impl Eq for Variable {}

#[cfg(test)]
mod tests {
    use crate::variable::Variable;
    use rust_decimal_macros::dec;
    use serde_json::json;

    #[test]
    fn merges_keep_order_and_sharing() {
        let base: Variable = json!({ "b": 1, "a": { "x": 1, "y": [1] }, "c": "s" }).into();
        for _ in 0..3 {
            let mut doc = base.clone();
            let patch: Variable = json!({ "a": { "y": [1], "z": 2 }, "d": true, "b": 1 }).into();
            let merged = doc.merge_clone(&patch);
            assert_eq!(
                merged.to_string(),
                r#"{"a":{"x":1,"y":[1],"z":2},"b":1,"c":"s","d":true}"#
            );
            assert_eq!(base.to_string(), r#"{"a":{"x":1,"y":[1]},"b":1,"c":"s"}"#);
            let mut same = base.clone();
            let unchanged = same.merge_clone(&json!({ "b": 1, "c": "s" }).into());
            assert!(std::rc::Rc::ptr_eq(
                &unchanged.as_object().unwrap(),
                &base.as_object().unwrap()
            ));
            let mut empty = Variable::empty_object();
            let ending = empty.merge(&merged);
            assert_eq!(ending.to_string(), merged.to_string());
            assert!(std::rc::Rc::ptr_eq(
                &ending.dot("a").unwrap().as_object().unwrap(),
                &merged.dot("a").unwrap().as_object().unwrap()
            ));
            let removed = doc.merge_clone(&json!({ "b": null, "e": 1 }).into());
            assert_eq!(
                removed.to_string(),
                r#"{"a":{"x":1,"y":[1]},"c":"s","e":1}"#
            );
        }
    }

    #[test]
    fn insert_detached() {
        let some_data: Variable = json!({ "customer": { "firstName": "John" }}).into();

        let a_a = some_data
            .dot_insert_detached("a.a", Variable::Number(dec!(1)))
            .unwrap();
        let a_b = a_a
            .dot_insert_detached("a.b", Variable::Number(dec!(2)))
            .unwrap();
        let a_c = a_b
            .dot_insert_detached("a.c", Variable::Number(dec!(3)))
            .unwrap();

        assert_eq!(a_a.dot("a"), Some(Variable::from(json!({ "a": 1 }))));
        assert_eq!(
            a_b.dot("a"),
            Some(Variable::from(json!({ "a": 1, "b": 2 })))
        );
        assert_eq!(
            a_c.dot("a"),
            Some(Variable::from(json!({ "a": 1, "b": 2, "c": 3 })))
        );
    }
}
