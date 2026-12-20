use super::collect::{Fact, NodeT};
use super::core::{canonical_index, dotted};
use super::value::{from_variable, num_eq, write_num, write_str, Key};
use crate::compiled::census::Census;
use crate::compiled::core::special::Specialized;
use smallvec::SmallVec;
use std::rc::Rc;
use std::sync::Arc;
use zen_types::decision::{DecisionNode, DecisionNodeKind, TransformAttributes};
use zen_types::symbol::Symbol;
use zen_types::variable::{Shape, Variable, VariableMap};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Input,
    Output,
    Table,
    Expression,
    Switch,
    Function,
    Decision,
    Custom,
}

impl Kind {
    pub(crate) fn of(node: &DecisionNode) -> (Kind, Option<&TransformAttributes>) {
        match &node.kind {
            DecisionNodeKind::InputNode { .. } => (Kind::Input, None),
            DecisionNodeKind::OutputNode { .. } => (Kind::Output, None),
            DecisionNodeKind::FunctionNode { .. } => (Kind::Function, None),
            DecisionNodeKind::DecisionNode { content } => {
                (Kind::Decision, Some(&content.transform_attributes))
            }
            DecisionNodeKind::DecisionTableNode { content } => {
                (Kind::Table, Some(&content.transform_attributes))
            }
            DecisionNodeKind::ExpressionNode { content } => {
                (Kind::Expression, Some(&content.transform_attributes))
            }
            DecisionNodeKind::SwitchNode { .. } => (Kind::Switch, None),
            DecisionNodeKind::CustomNode { .. } => (Kind::Custom, None),
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Kind::Input => "input",
            Kind::Output => "output",
            Kind::Table => "table",
            Kind::Expression => "expression",
            Kind::Switch => "switch",
            Kind::Function => "function",
            Kind::Decision => "decision",
            Kind::Custom => "custom",
        }
    }
}

// Ordinary shaped maps are small. Public from_shape maps can be much
// wider, so retain the positions used to prove uniqueness. The cache
// holds only slot numbers, never the shape, key strings or row values.
const DIRECT: usize = 32;
const VACANT: usize = usize::MAX;

struct Positions {
    hash: ahash::RandomState,
    slots: Box<[usize]>,
}

impl Positions {
    // At most half full, so an unsuccessful search always reaches a
    // vacant bucket. A hash match alone never proves key equality.
    fn bucket(&self, names: &[Symbol], key: &str) -> (usize, usize) {
        let mask = self.slots.len() - 1;
        let mut at = self.hash.hash_one(key) as usize & mask;
        let mut probes = 1;
        while self.slots[at] != VACANT && names[self.slots[at]].as_str() != key {
            at = (at + 1) & mask;
            probes += 1;
        }
        (at, probes)
    }

    fn get(&self, names: &[Symbol], key: &str) -> Option<usize> {
        let (at, probes) = self.bucket(names, key);
        Census::domain("trace membership indexed lookups", 1, 0);
        Census::domain("trace membership lookup probes", probes, 0);
        let slot = self.slots[at];
        (slot != VACANT).then_some(slot)
    }
}

#[derive(Clone)]
struct Layout {
    unique: bool,
    index: Option<Rc<Positions>>,
}

impl Layout {
    fn cached(shape: &Shape) -> Self {
        thread_local! {
            static LAYOUTS: std::cell::RefCell<Specialized<u64, Layout, 128>> =
                std::cell::RefCell::new(Default::default());
        }
        LAYOUTS.with_borrow_mut(|cache| {
            cache.get_or_insert_with(&shape.id(), || Layout::bind(shape.keys()))
        })
    }

    fn bind(names: &[Symbol]) -> Self {
        Census::domain("trace membership layouts bound", 1, 0);
        if names.len() <= DIRECT {
            let mut scanned = 0;
            let unique = names.iter().enumerate().all(|(i, key)| {
                scanned += 1;
                !names[..i].contains(key)
            });
            Census::domain("trace membership keys inspected", scanned, 0);
            return Self {
                unique,
                index: None,
            };
        }
        let capacity = (2 * names.len()).next_power_of_two();
        let mut index = Positions {
            hash: ahash::RandomState::default(),
            slots: vec![VACANT; capacity].into_boxed_slice(),
        };
        let mut probes = 0;
        let mut unique = true;
        for (i, key) in names.iter().enumerate() {
            let (at, steps) = index.bucket(names, key);
            probes += steps;
            if index.slots[at] == VACANT {
                index.slots[at] = i;
            } else {
                // A script read still needs the first occurrence even
                // when no unambiguous JSON pointer can be proved.
                unique = false;
            }
        }
        Census::domain("trace membership keys inspected", names.len(), 0);
        Census::domain("trace membership binding probes", probes, 0);
        Self {
            unique,
            index: Some(Rc::new(index)),
        }
    }
}

// A negative membership proof, a source pointer and a cross-layout
// equality all require one actual value per distinct visible name.
pub(crate) struct Members<'a> {
    map: &'a VariableMap,
    index: Option<Rc<Positions>>,
}

impl<'a> Members<'a> {
    pub fn bind(map: &'a VariableMap) -> Option<Self> {
        let Some((shape, values)) = map.slots() else {
            return Some(Self { map, index: None });
        };
        // Arity belongs to this particular object, never to the key cache.
        if shape.len() != values.len() {
            Census::domain("trace membership arity rejected", 1, 0);
            return None;
        }
        if values.len() < 2 {
            return Some(Self { map, index: None });
        }
        let layout = Layout::cached(shape);
        layout.unique.then_some(Self {
            map,
            index: layout.index,
        })
    }

    pub fn get(&self, key: &str) -> Option<&'a Variable> {
        Self::lookup(self.map, self.index.as_deref(), key)
    }

    // A JavaScript reference_map reports what Variable::dot read. It
    // does not assert uniqueness or authorize edits or references.
    pub fn first(map: &'a VariableMap, key: &str) -> Option<&'a Variable> {
        let index = map
            .shape()
            .filter(|shape| shape.len() > DIRECT && !map.is_empty())
            .and_then(|shape| Layout::cached(shape).index);
        Self::lookup(map, index.as_deref(), key)
    }

    fn lookup(map: &'a VariableMap, index: Option<&Positions>, key: &str) -> Option<&'a Variable> {
        let Some((shape, values)) = map.slots() else {
            return map.get_str(key);
        };
        if values.is_empty() {
            return None;
        }
        let slot = match index {
            None => shape.index_of(key)?,
            Some(index) => index.get(shape.keys(), key)?,
        };
        values.get(slot)
    }

    pub fn contains(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }
}

pub(crate) fn veq(a: &Variable, b: &Variable) -> bool {
    equal(a, b, &mut |a, b| {
        super::value::eq(&from_variable(a), &from_variable(b))
    })
}

// Guard checks may never invoke a host-defined DynamicVariable.
pub(crate) fn stable_equal(a: &Variable, b: &Variable) -> bool {
    equal(a, b, &mut |_, _| false)
}

// A negative answer from stable_equal alone is insufficient when both
// outcomes choose a wire encoding. Reject only if this exact comparison
// reached a dynamic cell, without first walking the complete input.
pub(crate) fn checked_equal(a: &Variable, b: &Variable) -> Option<bool> {
    let mut known = true;
    let answer = equal(a, b, &mut |_, _| {
        known = false;
        false
    });
    known.then_some(answer)
}

fn equal(
    a: &Variable,
    b: &Variable,
    dynamic: &mut impl FnMut(&Variable, &Variable) -> bool,
) -> bool {
    match (a, b) {
        (Variable::Null, Variable::Null) => true,
        (Variable::Bool(x), Variable::Bool(y)) => x == y,
        (Variable::Number(x), Variable::Number(y)) => num_eq(x, y),
        (Variable::String(x), Variable::String(y)) => x == y,
        (Variable::Array(x), Variable::Array(y)) => {
            if Rc::ptr_eq(x, y) {
                return true;
            }
            let (x, y) = (x.borrow(), y.borrow());
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(p, q)| equal(p, q, dynamic))
        }
        (Variable::Object(x), Variable::Object(y)) => {
            if Rc::ptr_eq(x, y) {
                return true;
            }
            let (x, y) = (x.borrow(), y.borrow());
            if x.len() != y.len() {
                return false;
            }
            if let (Some((sx, vx)), Some((sy, vy))) = (x.slots(), y.slots()) {
                if std::ptr::eq(sx, sy) {
                    // Identical key sequences and arity allow a complete
                    // positional comparison even for irregular snapshots.
                    return vx.iter().zip(vy.iter()).all(|(p, q)| equal(p, q, dynamic));
                }
            }
            let (Some(_), Some(right)) = (Members::bind(&x), Members::bind(&y)) else {
                return false;
            };
            x.iter()
                .all(|(k, v)| right.get(k).is_some_and(|w| equal(v, w, dynamic)))
        }
        (Variable::Dynamic(_), _) | (_, Variable::Dynamic(_)) => dynamic(a, b),
        _ => false,
    }
}

pub(crate) fn same_prim(a: &Variable, b: &Variable) -> bool {
    match (a, b) {
        (Variable::Array(x), Variable::Array(y)) => Rc::ptr_eq(x, y),
        (Variable::Object(x), Variable::Object(y)) => Rc::ptr_eq(x, y),
        (Variable::Null, Variable::Null) => true,
        (Variable::Bool(x), Variable::Bool(y)) => x == y,
        (Variable::Number(x), Variable::Number(y)) => x == y,
        (Variable::String(x), Variable::String(y)) => x == y,
        _ => false,
    }
}

pub(crate) fn vpath(v: &Variable, path: &[Arc<str>]) -> Option<Variable> {
    let mut cur = v.clone();
    for s in path {
        cur = match &cur {
            Variable::Array(a) => a.borrow().get(canonical_index(s)?).cloned()?,
            Variable::Object(o) => Members::bind(&o.borrow())?.get(s).cloned()?,
            _ => return None,
        };
    }
    Some(cur)
}

pub(super) fn each_entry(m: &VariableMap, mut f: impl FnMut(&Symbol, &Variable)) {
    match m.shape() {
        Some(_) if Members::bind(m).is_none() => {
            // Preserve the original shaped order even if the repaired
            // object needs dictionary storage.
            visible(m).iter().for_each(|(k, v)| f(k, v));
        }
        Some(_) => m.iter().for_each(|(k, v)| f(k, v)),
        None => {
            let mut all: Vec<(&Symbol, &Variable)> = m.iter().collect();
            all.sort_unstable_by(|a, b| a.0.cmp(b.0));
            all.into_iter().for_each(|(k, v)| f(k, v));
        }
    }
}

pub(crate) fn merges_to(parts: &[&Variable], target: &Variable) -> bool {
    let start = parts
        .iter()
        .rposition(|p| !matches!(p, Variable::Object(_)))
        .map_or(0, |i| i + 1);
    match &parts[start.min(parts.len().saturating_sub(1))..] {
        [] => false,
        [only] => veq(only, target),
        run => {
            let Variable::Object(t) = target else {
                return false;
            };
            let maps: SmallVec<[_; 4]> = run
                .iter()
                .filter_map(|p| match p {
                    Variable::Object(o) => Some(o.borrow()),
                    _ => None,
                })
                .collect();
            let t = t.borrow();
            let Some(target) = Members::bind(&t) else {
                return false;
            };
            let mut parts = SmallVec::<[Members<'_>; 4]>::new();
            for map in &maps {
                let Some(members) = Members::bind(map) else {
                    return false;
                };
                if !map.iter().all(|(k, _)| target.contains(k)) {
                    return false;
                }
                parts.push(members);
            }
            t.iter().all(|(k, v)| {
                let found: SmallVec<[&Variable; 4]> =
                    parts.iter().filter_map(|m| m.get(k)).collect();
                !found.is_empty() && merges_to(&found, v)
            })
        }
    }
}

// JSON keeps a repeated key in its first position with its last visible
// value. Resolve duplicates *before* recursive merge, on either side.
// Replacing via get_mut also avoids following a live duplicate-key shape
// transition. This fresh map spills at the normal bounded width.
fn visible(map: &VariableMap) -> VariableMap {
    let mut out = VariableMap::new();
    for (key, value) in map.iter() {
        if let Some(slot) = out.get_mut(key) {
            *slot = value.clone();
        } else {
            out.insert_new(key.clone(), value.clone());
        }
    }
    Census::domain("trace repaired object members", out.len(), 0);
    out
}

pub(super) fn merge_into(map: &mut VariableMap, incoming: &VariableMap) {
    let index = match Members::bind(map) {
        Some(members) => members.index,
        None => {
            *map = visible(map);
            None
        }
    };
    if incoming.is_empty() {
        return;
    }
    if let Some(index) = index {
        // VariableMap offers mutable iteration but no mutable slot access.
        // Borrow the wide receiver's slots once. Keep the original shape
        // intact until all replacements finish, then append in wire order.
        let shape = map.shape().expect("indexed shaped object").clone();
        let mut slots: Vec<_> = map.values_mut().collect();
        Census::domain("trace merge slots borrowed", slots.len(), 0);
        let mut added = SmallVec::<[(Symbol, Variable); 4]>::new();
        each_entry(incoming, |key, value| {
            if let Some(i) = index.get(shape.keys(), key) {
                let old = &mut *slots[i];
                *old = deep_merge(old, value);
            } else {
                added.push((key.clone(), value.clone()));
            }
        });
        drop(slots);
        for (key, value) in added {
            map.insert_new(key, value);
        }
        return;
    }
    each_entry(incoming, |key, value| {
        if let Some(old) = map.get_mut(key) {
            *old = deep_merge(old, value);
        } else {
            map.insert_new(key.clone(), value.clone());
        }
    });
}

pub(crate) fn deep_merge(a: &Variable, b: &Variable) -> Variable {
    if let (Variable::Object(x), Variable::Object(y)) = (a, b) {
        let mut o: VariableMap = x.borrow().clone();
        merge_into(&mut o, &y.borrow());
        return Variable::from_object(o);
    }
    b.clone()
}

pub(crate) fn place_at(path: &[impl AsRef<str>], value: Variable) -> Variable {
    let mut v = value;
    for s in path.iter().rev() {
        let mut o = VariableMap::with_capacity(1);
        o.insert(s.as_ref().into(), v);
        v = Variable::from_object(o);
    }
    v
}

pub(crate) fn build_results(m: &[(Key, Variable)]) -> Variable {
    let mut keys: Vec<&(Key, Variable)> = m.iter().collect();
    keys.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
    if keys.iter().all(|(k, _)| !k.is_empty() && !k.contains('.')) {
        let mut o = VariableMap::with_capacity(keys.len());
        for (k, v) in keys {
            o.insert((&**k).into(), v.clone());
        }
        return Variable::from_object(o);
    }
    let mut o = Variable::empty_object();
    for (k, v) in keys {
        o = deep_merge(&o, &place_at(&dotted(k), v.clone()));
    }
    o
}

pub(crate) fn present(items: &[Fact]) -> impl Iterator<Item = &Fact> {
    items.iter().filter(|f| !matches!(f, Fact::None))
}

pub(crate) fn empty_fact(fact: &Fact) -> bool {
    match fact {
        Fact::Items(items) => present(items).next().is_none(),
        _ => false,
    }
}

pub(crate) type ResultRows = Vec<(Arc<str>, Key, Variable)>;

pub(crate) fn result_rows(
    n: &NodeT,
    m: &[(Arc<str>, Variable)],
    force: bool,
) -> Option<ResultRows> {
    if !force || m.len() > n.exprs.len() {
        return None;
    }
    m.iter()
        .zip(&n.exprs)
        .map(|((k, v), (id, key))| (k == key).then(|| (id.clone(), Rc::from(&**k), v.clone())))
        .collect()
}

pub(crate) fn result_row_names<T>(m: &[T], key: impl Fn(&T) -> &str) -> bool {
    m.len() == 3
        && ["id", "key", "value"]
            .iter()
            .all(|k| m.iter().any(|entry| key(entry) == *k))
}

pub(crate) fn row_shaped(m: &[(Key, Variable)]) -> bool {
    result_row_names(m, |(k, _)| k)
        && m.iter()
            .filter(|(k, _)| &**k != "value")
            .all(|(_, v)| matches!(v, Variable::String(_)))
}

pub(crate) fn sorted_results(n: &NodeT, m: &[(Arc<str>, Variable)]) -> Vec<(Key, Variable)> {
    let owned = |(k, v): &(Arc<str>, Variable)| (Rc::<str>::from(k.as_ref()), v.clone());
    if n.order.len() == m.len()
        && n.exprs.len() == m.len()
        && m.iter()
            .zip(&n.exprs)
            .all(|((key, _), (_, expected))| key == expected)
    {
        Census::domain("trace linked result fields", m.len(), 0);
        return n.order.iter().map(|key| owned(&m[key.ordinal])).collect();
    }
    // A failed or overlapping expression may publish a partial or repeated
    // key set. Stable sorting from the end keeps the final write per key.
    Census::domain("trace sorted result fields", m.len(), 0);
    let mut sorted: Vec<_> = m.iter().rev().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    sorted.dedup_by(|a, b| a.0 == b.0);
    sorted.into_iter().map(owned).collect()
}

pub(crate) fn write_key(k: &str, out: &mut String) {
    write_str(k, out);
    out.push(':');
}

pub(crate) fn write_variable(v: &Variable, literal: bool, out: &mut String) -> bool {
    match v {
        Variable::Null => out.push_str("null"),
        Variable::Bool(true) => out.push_str("true"),
        Variable::Bool(false) => out.push_str("false"),
        Variable::Number(d) => write_num(d, out),
        Variable::String(x) => write_str(x, out),
        Variable::Array(a) => {
            out.push('[');
            for (i, x) in a.borrow().iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_variable(x, literal, out);
            }
            out.push(']');
        }
        Variable::Object(o) => {
            let o = o.borrow();
            let wrap = literal && o.iter().any(|(k, _)| k.starts_with('$'));
            if wrap {
                out.push_str("{\"$literal\":");
            }
            out.push('{');
            let mut first = true;
            each_entry(&o, |k, x| {
                if !first {
                    out.push(',');
                }
                first = false;
                write_key(k, out);
                write_variable(x, literal && !wrap, out);
            });
            out.push('}');
            if wrap {
                out.push('}');
            }
        }
        Variable::Dynamic(d) => return write_variable(&Variable::from(d.to_value()), literal, out),
    }
    true
}

pub(crate) fn function_log(fact: &Fact) -> bool {
    matches!(fact, Fact::Data(Variable::Object(o)) if function_data(&o.borrow()).is_some())
}

pub(super) fn function_data(o: &VariableMap) -> Option<&Variable> {
    if o.len() != 1 {
        return None;
    }
    Members::bind(o)?
        .get("log")
        .filter(|v| matches!(v, Variable::Array(_)))
}

pub(crate) fn plain_path(f: &str) -> bool {
    f.split('.').all(|s| {
        let b = s.as_bytes();
        !b.is_empty()
            && (b[0].is_ascii_alphabetic() || b[0] == b'_')
            && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
    })
}
