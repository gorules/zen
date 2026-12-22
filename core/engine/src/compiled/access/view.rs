use super::{Bindings, Fields, Schema, Selection};
use crate::compiled::{diagnostics, ColumnarOutput};
use serde_json::Value;
use std::borrow::Cow;
use zen_expression::{context::EvaluationContext, lane::Columns, Variable};

#[derive(Clone, Copy)]
pub enum View<'s, 'a> {
    Json(&'s [Value]),
    Output(&'s ColumnarOutput<'a>),
    #[non_exhaustive]
    Selected {
        view: &'s View<'s, 'a>,
        rows: Selection<'s>,
    },
    #[doc(hidden)]
    #[non_exhaustive]
    Scopes(&'s [zen_expression::Scope]),
    Records(&'s [Variable]),
    Columns(&'s Columns<'a>),
    Intermediate(&'s Columns<'s>),
}
pub(crate) type Input<'a> = View<'a, 'a>;
impl<'s, 'a> View<'s, 'a> {
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }
    pub fn select(&'s self, rows: Selection<'s>) -> Option<Self> {
        let n = self.len();
        let valid = match rows {
            Selection::Range { start, len } => start <= n && len <= n - start,
            Selection::All(len) => len <= n,
            Selection::One(i) => i < n,
            Selection::Indices(s) => s.iter().all(|&i| i < n),
        };
        valid.then_some(Self::Selected { view: self, rows })
    }
    pub(crate) fn windows(self) -> impl Iterator<Item = std::ops::Range<usize>> {
        const ROWS: usize = 1024;
        let n = self.len();
        (0..n).step_by(ROWS).map(move |i| i..(i + ROWS).min(n))
    }
    pub(crate) fn slice(&'s self, range: std::ops::Range<usize>) -> Self {
        match self {
            Self::Records(v) => Self::Records(&v[range]),
            Self::Json(v) => Self::Json(&v[range]),
            _ if range == (0..self.len()) => *self,
            _ => Self::Selected {
                view: self,
                rows: range.into(),
            },
        }
    }

    pub fn len(self) -> usize {
        match self {
            Self::Records(v) => v.len(),
            Self::Scopes(v) => v.len(),
            Self::Json(v) => v.len(),
            Self::Output(o) => o.rows,
            Self::Selected { rows, .. } => rows.len(),
            Self::Columns(c) => c.rows,
            Self::Intermediate(c) => c.rows,
        }
    }
    /// Only the column descriptors for a prior output need fresh storage.
    pub(crate) fn operands(self) -> Option<(Cow<'s, Columns<'s>>, Selection<'s>)> {
        let (base, rows) = match self {
            Self::Selected { view, rows } => (*view, rows),
            _ => (self, Selection::All(self.len())),
        };
        let columns = match base {
            Self::Columns(c) => Cow::Borrowed(c),
            Self::Intermediate(c) => Cow::Borrowed(c),
            Self::Output(o) if o.can_borrow() => Cow::Owned(o.as_columns()),
            _ => return None,
        };
        Some((columns, rows))
    }
    pub(crate) fn project(self, i: usize, roots: Option<&[std::sync::Arc<str>]>) -> Variable {
        match (self, roots) {
            (Self::Json(v), Some(keys)) if v[i].is_object() => {
                diagnostics::Diagnostics::record("projected json", 1, 0);
                let out = Variable::empty_object();
                for key in keys {
                    if let Some(value) = v[i].get(key.as_ref()) {
                        out.dot_insert(key, Variable::from(value));
                    }
                }
                out
            }
            (Self::Selected { view, rows }, _) => view.project(rows.at(i), roots),
            (Self::Records(rows), _) => {
                let v = &rows[i];
                if v.is_object() || v.is_array() {
                    crate::nodes::input::dates::DeclaredDates::prepare(v, None)
                        .unwrap_or_else(|| v.clone())
                } else {
                    Variable::empty_object()
                }
            }
            (Self::Columns(c), Some(keys)) => c.row_of(keys, i),
            (Self::Intermediate(c), Some(keys)) => c.row_of(keys, i),
            _ => self.materialize(i),
        }
    }
    pub(crate) fn bind(self, bindings: &Bindings<Schema>) -> Requests<'s, 'a> {
        let mut base = self;
        while let View::Selected { view, .. } = base {
            base = *view
        }
        let schema = match base {
            View::Columns(c) | View::Intermediate(c) => Some(bindings.bind(c, Schema::clone)),
            _ => None,
        };
        Requests { view: self, schema }
    }
    /// Construct an isolated, mutable request. Use this at an ownership boundary.
    pub fn materialize(self, i: usize) -> Variable {
        self.record(i, None)
    }
    fn record(self, i: usize, schema: Option<&Schema>) -> Variable {
        match self {
            Self::Json(rows) => {
                diagnostics::Diagnostics::record("json record", 1, 0);
                Variable::from(&rows[i])
            }
            Self::Output(o) => Isolation::default().copy(&o.row(i)),
            Self::Selected { view, rows } => view.record(rows.at(i), schema),
            Self::Scopes(s) => Isolation::default().copy(s[i].base()),
            Self::Records(rows) => {
                diagnostics::Diagnostics::record("isolate request", 1, 0);
                Isolation::default().copy(&rows[i])
            }
            Self::Intermediate(c) | Self::Columns(c) => {
                diagnostics::Diagnostics::record("input record", 1, 0);
                schema.map_or_else(|| Schema::compile(c).row(c, i, None), |s| s.row(c, i, None))
            }
        }
    }
}

pub(crate) struct Requests<'s, 'a> {
    view: View<'s, 'a>,
    schema: Option<Schema>,
}
impl Requests<'_, '_> {
    pub fn materialize(&self, i: usize) -> Variable {
        self.view.record(i, self.schema.as_ref())
    }
    pub fn receiver(&self, i: usize) -> (Variable, Option<Variable>) {
        match self.view {
            View::Scopes(s) => (
                s[i].base().clone(),
                s[i].local(&Variable::nodes_key()).cloned(),
            ),
            _ => (self.materialize(i), None),
        }
    }
}

impl View<'_, '_> {
    pub(crate) fn join<'s>(
        rows: usize,
        slots: &'s [Option<Fields<'_>>],
        sources: &[crate::compiled::program::Id],
    ) -> Columns<'s> {
        let mut columns = Columns::with_capacity(
            rows,
            sources
                .iter()
                .map(|&j| slots[j.0].as_ref().map_or(0, Vec::len))
                .sum(),
        );
        for &source in sources {
            for (name, field) in slots[source.0].as_deref().expect("compiled source version") {
                columns = columns.column(name, field.column());
            }
        }
        columns
    }
}
impl<'s, 'a> From<&'s Variable> for View<'s, 'a> {
    fn from(value: &'s Variable) -> Self {
        Self::Records(std::slice::from_ref(value))
    }
}
impl<'s, 'a> From<&'s [Variable]> for View<'s, 'a> {
    fn from(value: &'s [Variable]) -> Self {
        Self::Records(value)
    }
}
impl<'s, 'a> From<&'s Vec<Variable>> for View<'s, 'a> {
    fn from(value: &'s Vec<Variable>) -> Self {
        Self::Records(value)
    }
}
impl<'s, 'a> From<&'s Value> for View<'s, 'a> {
    fn from(value: &'s Value) -> Self {
        Self::Json(std::slice::from_ref(value))
    }
}
impl<'s, 'a> From<&'s [Value]> for View<'s, 'a> {
    fn from(value: &'s [Value]) -> Self {
        Self::Json(value)
    }
}
impl<'s, 'a> From<&'s Vec<Value>> for View<'s, 'a> {
    fn from(value: &'s Vec<Value>) -> Self {
        Self::Json(value)
    }
}
impl<'s, 'a> From<&'s Columns<'a>> for View<'s, 'a> {
    fn from(value: &'s Columns<'a>) -> Self {
        Self::Columns(value)
    }
}
impl<'s, 'a> From<&'s ColumnarOutput<'a>> for View<'s, 'a> {
    fn from(value: &'s ColumnarOutput<'a>) -> Self {
        Self::Output(value)
    }
}
// Share aliases within one request, including aliases reached via arrays.
// Unshared containers never need entries in the identity map.
#[derive(Default)]
pub(crate) struct Isolation(ahash::HashMap<usize, Variable>);
impl Isolation {
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub(crate) fn copy(&mut self, v: &Variable) -> Variable {
        use std::rc::Rc;
        let key = match v {
            Variable::Array(a) if Rc::strong_count(a) > 1 => Some(Rc::as_ptr(a) as usize),
            Variable::Object(o) if Rc::strong_count(o) > 1 => Some(Rc::as_ptr(o) as usize),
            _ => None,
        };
        if let Some(k) = key {
            if let Some(value) = self.0.get(&k) {
                return value.clone();
            }
            self.0.insert(k, Variable::Null);
        }
        let copy = match v {
            Variable::Array(a) => {
                Variable::from_array(a.borrow().iter().map(|x| self.copy(x)).collect())
            }
            Variable::Object(o) => Variable::from_object(o.borrow().map_values(|x| self.copy(x))),
            _ => v.clone(),
        };
        if let Some(k) = key {
            self.0.insert(k, copy.clone());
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
            Variable::Array(_) => DeclaredDates::rewrite_items(value, |v| Self::zoned(v, cx)),
            Variable::Object(_) => DeclaredDates::rewrite_fields(value, |_, v| Self::zoned(v, cx)),
            _ => None,
        }
    }
}

impl<'s, 'a, const N: usize> From<&'s [Value; N]> for View<'s, 'a> {
    fn from(value: &'s [Value; N]) -> Self {
        Self::Json(value)
    }
}

impl<'s, 'a, const N: usize> From<&'s [Variable; N]> for View<'s, 'a> {
    fn from(value: &'s [Variable; N]) -> Self {
        Self::Records(value)
    }
}
