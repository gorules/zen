mod bind;
mod columns;
mod loops;
mod scalar;

use super::compiler::{Block, Branch, Op, Reg};
use super::kernels::{Kernel, Result};
use super::{Column, Output, Program, Slot, ValueRef as Cell, View};
use super::{EvaluationContext, RuntimeOptions, Selection};
use crate::context::Timezone;
use crate::lane::builtins::{Input, Scratch};
use crate::lexer::LogicalOperator as L;
use crate::vm::date::system_timezone;
use crate::{IsolateError, Variable};
use bind::Enclosing;
pub use bind::{Bound, Projection, Records};
pub(super) use columns::Vector;
use columns::{Flags, Location};
use loops::Run;
use scalar::Captured;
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
    runs: Vec<Run<'a>>,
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
            let (dst, mut cast) = (out.booleans(), 0);
            let error = || IsolateError::ValueCastError;
            match self.vectors[r.index()].flags(b) {
                Flags::Dense(flags) => dst.extend_from_slice(&flags[..n]),
                flags => dst.extend((0..n).map(|i| {
                    let live = !self.faults.failed(i);
                    live && flags.test(i, "Bool").unwrap_or_else(|_| {
                        self.faults.share(i, &mut cast, error);
                        false
                    })
                })),
            }
        } else {
            self.export(b, r, out);
        }
        for &i in &self.faults.failed_rows {
            out.replace(i, Cell::Missing)
        }
    }
}
