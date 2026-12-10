use super::collect::{Fact, Hit, NodeT, RuleT};
use super::core::{canonical_index, dot_to_ptr, dotted, Seg};
use super::graph::plain_path;
use super::value::{from_variable, num_eq, write_num, write_str, Key};
use smallvec::SmallVec;
use std::rc::Rc;
use std::sync::Arc;
use zen_types::decision::{
    DecisionNode, DecisionNodeKind, TransformAttributes, TransformExecutionMode,
};
use zen_types::symbol::Symbol;
use zen_types::variable::{Variable, VariableMap};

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

pub(crate) fn veq(a: &Variable, b: &Variable) -> bool {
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
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(p, q)| veq(p, q))
        }
        (Variable::Object(x), Variable::Object(y)) => {
            if Rc::ptr_eq(x, y) {
                return true;
            }
            let (x, y) = (x.borrow(), y.borrow());
            if let (Some((sx, vx)), Some((sy, vy))) = (x.slots(), y.slots()) {
                if std::ptr::eq(sx, sy) {
                    return vx.iter().zip(vy.iter()).all(|(p, q)| veq(p, q));
                }
            }
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get_str(k).is_some_and(|w| veq(v, w)))
        }
        (Variable::Dynamic(_), _) | (_, Variable::Dynamic(_)) => {
            super::value::eq(&from_variable(a), &from_variable(b))
        }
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

fn child(v: &Variable, s: &Seg) -> Option<Variable> {
    match v {
        Variable::Array(a) => {
            let i = match s {
                Seg::I(i) => *i,
                Seg::K(k) => canonical_index(k)?,
            };
            a.borrow().get(i).cloned()
        }
        Variable::Object(o) => match s {
            Seg::K(k) => o.borrow().get_str(k).cloned(),
            Seg::I(i) => o.borrow().get_str(&i.to_string()).cloned(),
        },
        _ => None,
    }
}

pub(crate) fn vpath(v: &Variable, path: &[Seg]) -> Option<Variable> {
    let mut cur = v.clone();
    for s in path {
        cur = child(&cur, s)?;
    }
    Some(cur)
}

pub(crate) fn dotted_get(v: Option<&Variable>, f: &str) -> Option<Variable> {
    let mut cur = v?.clone();
    for s in f.split('.') {
        cur = match &cur {
            Variable::Array(a) => a.borrow().get(canonical_index(s)?).cloned()?,
            Variable::Object(o) => o.borrow().get_str(s).cloned()?,
            _ => return None,
        };
    }
    Some(cur)
}

fn each_entry(m: &VariableMap, mut f: impl FnMut(&Symbol, &Variable)) {
    match m.shape() {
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
            maps.iter()
                .all(|m| m.iter().all(|(k, _)| t.contains_key(k)))
                && t.iter().all(|(k, v)| {
                    let found: SmallVec<[&Variable; 4]> =
                        maps.iter().filter_map(|m| m.get(k)).collect();
                    !found.is_empty() && merges_to(&found, v)
                })
        }
    }
}

pub(crate) fn deep_merge(a: &Variable, b: &Variable) -> Variable {
    if let (Variable::Object(x), Variable::Object(y)) = (a, b) {
        let mut o: VariableMap = x.borrow().clone();
        each_entry(&y.borrow(), |k, v| {
            let nv = match o.get_str(k) {
                Some(cur) => deep_merge(cur, v),
                None => v.clone(),
            };
            o.insert(k.clone(), nv);
        });
        return Variable::from_object(o);
    }
    b.clone()
}

pub(crate) fn place_at(path: &[Seg], value: Variable) -> Variable {
    let mut v = value;
    for s in path.iter().rev() {
        let mut o = VariableMap::with_capacity(1);
        o.insert((&*s.key()).into(), v);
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

pub(crate) fn derived<'r>(
    rule: &'r RuleT,
    scope: Option<&Variable>,
) -> SmallVec<[(&'r str, Variable); 8]> {
    let mut derived: SmallVec<[(&str, Variable); 8]> = SmallVec::new();
    let Some(fields) = &rule.derive else {
        return derived;
    };
    if scope.is_some_and(|scope| !matches!(scope, Variable::Object(_) | Variable::Null)) {
        return derived;
    }
    for f in fields {
        if f.is_empty() {
            continue;
        }
        let v = match dotted_get(scope, f) {
            Some(v) => v,
            None if plain_path(f) => Variable::Null,
            None => continue,
        };
        match derived.iter_mut().find(|(k, _)| *k == &**f) {
            Some(slot) => slot.1 = v,
            None => derived.push((&**f, v)),
        }
    }
    derived
}

pub(crate) fn table_env(node: &DecisionNode, input: &Variable) -> Variable {
    let (_, attrs) = Kind::of(node);
    match attrs.and_then(|a| a.input_field.as_deref()) {
        Some(field) => dotted_or_null(input, field),
        None => input.clone(),
    }
}

pub(crate) fn dotted_or_null(v: &Variable, f: &str) -> Variable {
    dotted_get(Some(v), f).unwrap_or(Variable::Null)
}

pub(crate) fn table_scope(
    node: &DecisionNode,
    input: &Variable,
    item: Option<usize>,
) -> Option<Variable> {
    let (_, attrs) = Kind::of(node);
    let scoped = scope_of(input, attrs);
    match (scoped, looped(attrs), item) {
        (Some((_, Variable::Array(a))), true, Some(j)) => a.borrow().get(j).cloned(),
        (_, true, Some(_)) => Some(input.clone()),
        (Some((_, v)), false, _) => Some(v),
        _ => Some(input.clone()),
    }
}

fn hit_refs(hit: &Hit) -> SmallVec<[(&str, &Variable); 8]> {
    let mut out: SmallVec<[(&str, &Variable); 8]> = SmallVec::new();
    for (k, v) in hit.refs.iter().flatten() {
        match out.iter_mut().find(|(x, _)| *x == &**k) {
            Some(slot) => slot.1 = v,
            None => out.push((&**k, v)),
        }
    }
    out.sort_unstable_by(|a, b| a.0.cmp(b.0));
    out
}

pub(crate) fn scope_of(
    input: &Variable,
    attrs: Option<&TransformAttributes>,
) -> Option<(String, Variable)> {
    let field = attrs?.input_field.as_deref()?;
    if !plain_path(field) {
        return None;
    }
    let v = dotted_get(Some(input), field)?;
    Some((dot_to_ptr(field), v))
}

pub(crate) fn looped(attrs: Option<&TransformAttributes>) -> bool {
    attrs.is_some_and(|a| matches!(a.execution_mode, TransformExecutionMode::Loop))
}

pub(crate) fn present(items: &[Fact]) -> impl Iterator<Item = &Fact> {
    items.iter().filter(|f| !matches!(f, Fact::None))
}

pub(crate) fn empty_fact(fact: &Fact) -> bool {
    match fact {
        Fact::Hits(h) => h.is_empty(),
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
    let repeats = m
        .iter()
        .enumerate()
        .any(|(i, (k, _))| m[..i].iter().any(|(x, _)| x == k));
    if !(repeats || force) || m.len() > n.exprs.len() {
        return None;
    }
    m.iter()
        .zip(&n.exprs)
        .map(|((k, v), (id, key))| (k == key).then(|| (id.clone(), Rc::from(&**k), v.clone())))
        .collect()
}

pub(crate) fn row_shaped(m: &[(Key, Variable)]) -> bool {
    m.len() == 3
        && ["id", "key", "value"]
            .iter()
            .all(|k| m.iter().any(|(x, _)| &**x == *k))
        && m.iter()
            .filter(|(k, _)| &**k != "value")
            .all(|(_, v)| matches!(v, Variable::String(_)))
}

pub(crate) fn sorted_results(m: &[(Arc<str>, Variable)]) -> Vec<(Key, Variable)> {
    let mut out: Vec<(Key, Variable)> = Vec::with_capacity(m.len());
    for (k, v) in m {
        match out.iter_mut().find(|(x, _)| **x == **k) {
            Some(slot) => slot.1 = v.clone(),
            None => out.push((Rc::from(&**k), v.clone())),
        }
    }
    out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    out
}

pub(crate) fn write_key(k: &str, out: &mut String) {
    write_str(k, out);
    out.push(':');
}

pub(crate) fn hit_text(
    rule: &RuleT,
    hit: &Hit,
    scope: Option<&Variable>,
    item: Option<usize>,
    out: &mut String,
) -> bool {
    out.push_str(&rule.head);
    if hit.refs.is_some() {
        let derived = derived(rule, scope);
        let refmap = hit_refs(hit);
        let differ: SmallVec<[(&str, &Variable); 8]> = refmap
            .iter()
            .filter(|(k, v)| {
                !derived
                    .iter()
                    .find(|(f, _)| f == k)
                    .is_some_and(|(_, d)| veq(d, v))
            })
            .cloned()
            .collect();
        if !differ.is_empty() {
            let dollar = differ.iter().any(|(k, _)| k.starts_with('$'));
            out.push_str(if dollar {
                ",\"references\":{\"$literal\":{"
            } else {
                ",\"references\":{"
            });
            for (i, (k, v)) in differ.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_key(k, out);
                write_clean(v, !dollar, out);
            }
            out.push_str(if dollar { "}}" } else { "}" });
        }
        let mut absent = false;
        for (f, _) in derived
            .iter()
            .filter(|(f, _)| !refmap.iter().any(|(k, _)| k == f))
        {
            out.push_str(if absent {
                ","
            } else {
                ",\"referencesAbsent\":["
            });
            absent = true;
            write_str(f, out);
        }
        if absent {
            out.push(']');
        }
    }
    if let Some(j) = item {
        out.push_str(",\"item\":");
        out.push_str(&j.to_string());
    }
    out.push('}');
    true
}

pub(crate) fn write_clean(v: &Variable, literal: bool, out: &mut String) -> bool {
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
                write_clean(x, literal, out);
            }
            out.push(']');
        }
        Variable::Object(o) => {
            let o = o.borrow();
            let wrap = literal
                && o.iter()
                    .any(|(k, _)| k.starts_with('$') && &**k != "$nodes");
            if wrap {
                out.push_str("{\"$literal\":");
            }
            out.push('{');
            let mut first = true;
            each_entry(&o, |k, x| {
                if &**k == "$nodes" {
                    return;
                }
                if !first {
                    out.push(',');
                }
                first = false;
                write_key(k, out);
                write_clean(x, literal && !wrap, out);
            });
            out.push('}');
            if wrap {
                out.push('}');
            }
        }
        Variable::Dynamic(d) => return write_clean(&Variable::from(d.to_value()), literal, out),
    }
    true
}

pub(crate) fn function_log(fact: &Fact) -> bool {
    matches!(fact, Fact::Data(Variable::Object(o)) if function_td(&o.borrow()))
}

fn function_td(o: &VariableMap) -> bool {
    o.len() == 1 && matches!(o.get_str("log"), Some(Variable::Array(_)))
}
