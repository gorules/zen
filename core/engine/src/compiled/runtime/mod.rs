mod execute;
pub(crate) mod fields;
pub(crate) mod host;
mod schedule;
mod table;
pub(crate) mod transform;
pub(crate) use crate::compiled::access::{evaluate, project, Input};
pub(crate) use execute::Graph;
pub(crate) use table::References;
use zen_expression::{context::EvaluationContext, Variable};
pub(crate) fn indices(n: usize) -> Vec<usize> {
    (0..n).collect()
}

pub(crate) fn windows(len: usize) -> impl Iterator<Item = std::ops::Range<usize>> {
    const ROWS: usize = 1024;
    (0..len).step_by(ROWS).map(move |i| i..(i + ROWS).min(len))
}
pub(crate) fn window_context(
    cx: &EvaluationContext,
    range: &std::ops::Range<usize>,
) -> EvaluationContext {
    if range.start == 0 {
        cx.clone()
    } else {
        cx.rows(&range.clone().collect::<Vec<_>>())
    }
}
// Share aliases within one request, including aliases reached via arrays.
// Unshared containers never need entries in the identity map.
#[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
pub(crate) fn isolate(v: &Variable, seen: &mut ahash::HashMap<usize, Variable>) -> Variable {
    use std::rc::Rc;
    let key = match v {
        Variable::Array(a) if Rc::strong_count(a) > 1 => Some(Rc::as_ptr(a) as usize),
        Variable::Object(o) if Rc::strong_count(o) > 1 => Some(Rc::as_ptr(o) as usize),
        _ => None,
    };
    if let Some(k) = key {
        if let Some(value) = seen.get(&k) {
            return value.clone();
        }
        seen.insert(k, Variable::Null);
    }
    let copy = match v {
        Variable::Array(a) => {
            Variable::from_array(a.borrow().iter().map(|x| isolate(x, seen)).collect())
        }
        Variable::Object(o) => Variable::from_object(o.borrow().map_values(|x| isolate(x, seen))),
        _ => v.clone(),
    };
    if let Some(k) = key {
        seen.insert(k, copy.clone());
    }
    copy
}

pub(crate) fn zoned(value: &Variable, cx: &EvaluationContext) -> Option<Variable> {
    use crate::nodes::input::dates::DeclaredDates;
    use zen_expression::DateValue;
    match value {
        Variable::Dynamic(_) => {
            DateValue::from_text_in(&DateValue::source_text(value)?.as_rc_str()?, cx.timezone())
        }
        Variable::Array(_) => DeclaredDates::rewrite_items(value, |v| zoned(v, cx)),
        Variable::Object(_) => DeclaredDates::rewrite_fields(value, |_, v| zoned(v, cx)),
        _ => None,
    }
}
