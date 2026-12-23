mod bind;
mod columns;
mod loops;

use super::compiler::{Block, Branch, Op, Reg};
use super::kernels::{Kernel, Result};
use super::{Column, Mapping, Output, Program, Slot, ValueRef as Cell, View};
use super::{EvaluationContext, RuntimeOptions, Selection};
use crate::context::Timezone;
use crate::lane::builtins::{Arg, Input, Items, Scratch};
use crate::lexer::LogicalOperator as L;
use crate::variable::VariableMap;
use crate::vm::date::system_timezone;
use crate::{IsolateError, Variable};
use bind::Enclosing;
pub use bind::{Bound, Projection, Records};
use columns::Location;
pub(super) use columns::Vector;
use rust_decimal::prelude::ToPrimitive;
use smallvec::SmallVec;
use std::rc::Rc;

/// Zero denotes a live row. Allocate the index only on the first fault.
/// Identical type errors in one instruction can share one diagnostic.
#[derive(Default)]
pub(super) struct Faults {
    rows: Vec<usize>,
    failed_rows: Vec<usize>,
    errors: Vec<IsolateError>,
}
impl Faults {
    fn clear(&mut self) {
        for i in self.failed_rows.drain(..) {
            self.rows[i] = 0
        }
        self.errors.clear()
    }
    pub fn is_empty(&self) -> bool {
        self.failed_rows.is_empty()
    }
    #[inline]
    pub fn failed(&self, row: usize) -> bool {
        self.rows.get(row).is_some_and(|&id| id != 0)
    }
    fn error(&self, row: usize) -> Option<&IsolateError> {
        self.errors.get(self.rows.get(row)?.checked_sub(1)?)
    }
    #[inline]
    pub fn set(&mut self, row: usize, e: impl Into<IsolateError>) {
        self.share(row, &mut 0, || e.into());
    }
    pub fn share(&mut self, row: usize, id: &mut usize, make: impl FnOnce() -> IsolateError) {
        if self.failed(row) {
            return;
        }
        if *id == 0 {
            self.errors.push(make());
            *id = self.errors.len()
        }
        self.record(row, *id);
    }
    /// Take over the errors of other rows, whose faults keep naming them.
    fn adopt(&mut self, inner: &mut Self) {
        for &row in &inner.failed_rows {
            inner.rows[row] += self.errors.len()
        }
        self.errors.append(&mut inner.errors)
    }
    fn record(&mut self, row: usize, id: usize) {
        if self.rows.len() <= row {
            self.rows.resize(row + 1, 0)
        }
        debug_assert_eq!(self.rows[row], 0);
        self.failed_rows.push(row);
        self.rows[row] = id;
    }
}
#[derive(Clone, Copy)]
pub(super) struct Domain<'m> {
    pub len: usize,
    pub mask: Option<&'m [bool]>,
    pub rows: Selection<'m>,
}
impl Domain<'_> {
    pub fn all(len: usize) -> Self {
        Self {
            len,
            mask: None,
            rows: Selection::All,
        }
    }
    #[inline]
    pub fn active(self, i: usize) -> bool {
        self.mask.is_none_or(|flags| flags[i])
    }
}

#[derive(Clone, Copy, Default, Debug)]
pub struct RunStats {
    pub scalar_cells: usize,
}
#[derive(Default)]
struct Arm<'a> {
    first: Vector<'a>,
    rows: Vec<usize>,
    mask: Vec<bool>,
    sides: Vec<Option<bool>>,
}
/// Reusable scratch. Borrowed results last as long as the input. One failure
/// affects only its logical row, including repeated physical indices.
#[derive(Default)]
pub struct Runner<'a> {
    implicit: Option<EvaluationContext>,
    timezone: Timezone,
    vectors: Vec<Vector<'a>>,
    arms: Vec<Arm<'a>>,
    dictionary: Vec<Option<bool>>,
    stats: Option<RunStats>,
    faults: Faults,
    children: Faults,
    items: Output<'a>,
    positions: Vec<usize>,
    projected: Option<(Slot, Slot, Mapping)>,
    offsets: Vec<usize>,
    scratch: Scratch,
    captured: Captured<'a>,
    spare: Output<'a>,
    /// Intermediate results as (step, row, value), when they are asked for.
    notes: Option<Vec<(u32, usize, Variable)>>,
}
impl<'a> Runner<'a> {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn enable_diagnostics(&mut self, enabled: bool) {
        self.stats = enabled.then(RunStats::default)
    }
    pub fn diagnostics(&self) -> Option<RunStats> {
        self.stats
    }
    pub fn failed_rows(&self) -> &[usize] {
        &self.faults.failed_rows
    }
    pub fn error(&self, row: usize) -> Option<&IsolateError> {
        self.faults.error(row)
    }
    pub fn one(&mut self, b: &Bound<'_, 'a>) -> std::result::Result<Cell<'a>, IsolateError> {
        assert_eq!(b.len(), 1);
        let mut out = Output::new();
        self.run(b, &mut out);
        match self.faults.failed(0) {
            true => Err(self.faults.errors.swap_remove(self.faults.rows[0] - 1)),
            false => Ok(out.at(0)),
        }
    }
    pub fn run(&mut self, b: &Bound<'_, 'a>, out: &mut Output<'a>) {
        self.notes = None;
        self.execute(b, out)
    }
    pub fn run_with_steps(&mut self, b: &Bound<'_, 'a>, out: &mut Output<'a>) {
        self.notes.get_or_insert_default().clear();
        self.execute(b, out);
        let notes = self.notes.get_or_insert_default();
        notes.sort_by_key(|(id, row, _)| (*row, *id))
    }
    /// What a row of the last run with steps computed on its way.
    pub fn steps(&self, program: &Program, row: usize) -> Vec<super::ExpressionStep> {
        let notes = self.notes.as_deref().unwrap_or_default();
        let start = notes.partition_point(|n| n.1 < row);
        let end = notes.partition_point(|n| n.1 <= row);
        let steps = notes[start..end].chunk_by(|a, b| a.0 == b.0);
        let steps = steps.map(|notes| {
            let (expression, repeated) = program.steps[notes[0].0 as usize - 1].clone();
            super::ExpressionStep {
                expression,
                repeated,
                values: notes.iter().map(|(_, _, v)| v.clone()).collect(),
            }
        });
        steps.collect()
    }
    fn execute(&mut self, b: &Bound<'_, 'a>, out: &mut Output<'a>) {
        let n = b.len();
        self.implicit =
            (b.evaluation.is_none() && b.program.clock).then(|| RuntimeOptions::default().start());
        self.timezone = b.evaluation.map_or_else(system_timezone, |e| e.timezone);
        self.faults.clear();
        if self.vectors.len() < b.program.count {
            self.vectors.resize_with(b.program.count, Vector::default);
        }
        self.stats = self.stats.map(|_| RunStats::default());
        if let Some(slot) = b.program.dollar {
            let dense = b
                .column(slot)
                .is_some_and(|c| c.primitive() || matches!(c, Column::Struct(_)));
            if !dense {
                let mut missing = 0;
                for i in 0..n {
                    if matches!(b.direct(slot, i), Cell::Missing) {
                        self.faults
                            .share(i, &mut missing, || IsolateError::MissingContextReference)
                    }
                }
            }
        }
        self.columns(b, &b.program.body);
        let r = b.program.body.result;
        if b.program.is_unary() {
            let result = &self.vectors[r.index()];
            let dst = out.booleans();
            let mut cast = 0;
            dst.extend((0..n).map(|i| {
                if self.faults.failed(i) {
                    return false;
                }
                if let Cell::Bool(v) = result.at(b, i) {
                    v
                } else {
                    self.faults
                        .share(i, &mut cast, || IsolateError::ValueCastError);
                    false
                }
            }))
        } else {
            self.export(b, r, out);
        }
        for &i in &self.faults.failed_rows {
            out.replace(i, Cell::Missing)
        }
    }
    /// One cell of an operation without a columnar body for its operands.
    fn scalar(&mut self, b: &Bound<'_, 'a>, op: &Op, row: usize) -> Result<Cell<'a>> {
        let vectors = &self.vectors;
        let get = |r: Reg| vectors[r.index()].at(b, row);
        self.captured.0.clear();
        Ok(match op {
            Op::PointerError => {
                return Err(Kernel::error("Pointer", "Scope depth 0 out of bounds"));
            }
            Op::Neg(a) => Cell::Number(
                -get(*a)
                    .number()
                    .ok_or_else(|| Kernel::unsupported("Negate"))?,
            ),
            Op::Binary(op, x, y) => Kernel::binary(*op, &get(*x), &get(*y), self.timezone)?,
            Op::Fetch(list, key) => {
                let key = get(*key);
                let at = key.number().and_then(|n| n.to_usize());
                match (vectors[list.index()].location, at) {
                    (Location::Input(s), Some(at)) => b.element(s, row, at),
                    _ => None,
                }
                .map_or_else(|| Kernel::fetch(&get(*list), &key), Ok)?
            }
            Op::Interval(l, r, a, c) => Kernel::interval(*l, *r, &get(*a), &get(*c))?,
            Op::LastIndex(a) => {
                let len = Items::len(&Arg::Fixed(&get(*a)));
                Cell::Number((len.map_err(|e| Kernel::error("Len", e))? - 1).into())
            }
            Op::Slice(a, f, t) => Kernel::slice(&get(*a), &get(*f), &get(*t))?,
            Op::Array(args) => {
                let items = args.iter().map(|r| self.captured.take(&get(*r)));
                Variable::from_array(items.collect()).into()
            }
            Op::Object(pairs) => {
                let mut map = VariableMap::with_capacity(pairs.len());
                for (k, v) in pairs.iter().rev() {
                    let key = get(*k);
                    let key = key.text();
                    let key = key.ok_or_else(|| Kernel::error("Object", "Unexpected key value"))?;
                    map.insert(key.into(), self.captured.take(&get(*v)));
                }
                Variable::from_object(map).into()
            }
            Op::Overlay(over) => {
                let (base, maybe) = (get(over.base.0), over.base.1);
                let absent = maybe && matches!(base, Cell::Missing);
                if over.fixed && !base.is_record() && !absent {
                    return Ok(base);
                }
                let record = base.materialize().as_object();
                let mut record = record.unwrap_or_default();
                let map = Rc::make_mut(&mut record).get_mut();
                for (key, r, maybe) in &over.fields {
                    let value = get(*r);
                    if !maybe || !matches!(value, Cell::Missing) {
                        map.insert(key.as_str().into(), self.captured.take(&value));
                    }
                }
                Variable::Object(record).into()
            }
            Op::Project(r, steps) => steps.iter().fold(get(*r), |v, s| v.project(s)),
            Op::Given(r) => match get(*r) {
                Cell::Missing => Cell::Null,
                v => v,
            },
            Op::Join(parts) => {
                let mut s = String::new();
                for r in parts {
                    s.push_str(get(*r).text().ok_or_else(|| Kernel::unsupported("Join"))?)
                }
                Variable::String(s.into()).into()
            }
            Op::Call(call, args) | Op::Fold(call, args) => {
                if let Some(evaluation) = b.evaluation.filter(|_| call.draws()) {
                    evaluation.enter(b.origin(row))
                }
                let cells: SmallVec<[Cell; 4]> = args.iter().map(|r| get(*r)).collect();
                let inputs: SmallVec<[Input; 4]> = cells.iter().map(Input::Fixed).collect();
                let env = call.env(b.evaluation.or(self.implicit.as_ref()), &self.scratch);
                match op {
                    Op::Fold(..) => call.row(&[Input::Spread(&inputs)], &env)?,
                    _ => call.row(&inputs, &env)?,
                }
            }
            Op::Within(a, test, op) => Kernel::within(*op, &get(*a), test, self.timezone)?,
            _ => unreachable!("runs by column"),
        })
    }
}

/// Repeated references in one container refer to one object, even when the
/// input came from immutable JSON or columns.
#[derive(Default)]
struct Captured<'a>(SmallVec<[(Cell<'a>, Variable); 2]>);
impl<'a> Captured<'a> {
    fn take(&mut self, value: &Cell<'a>) -> Variable {
        if !matches!(
            value,
            Cell::Record(..) | Cell::Json(_) | Cell::List(..) | Cell::Items(..)
        ) {
            return value.materialize();
        }
        if let Some((_, v)) = self.0.iter().find(|(key, _)| key.same_source(value)) {
            return v.clone();
        }
        let v = value.materialize();
        self.0.push((value.clone(), v.clone()));
        v
    }
}
