mod bind;
mod columns;
mod loops;
mod row;

use super::compiler::{Block, Branch, Lookup, Op, Reg};
use super::kernels::{Kernel, Result};
use super::{Column, Mapping, Output, Program, Slot, ValueRef as Cell, View};
use super::{EvaluationContext, RuntimeOptions, Selection};
use crate::context::Timezone;
use crate::lane::builtins::{Arg, Input, Items, Scratch};
use crate::lexer::LogicalOperator as L;
use crate::variable::VariableMap;
use crate::vm::date::system_timezone;
use crate::{IsolateError, Variable};
pub use bind::{Bound, Projection, Records};
pub(super) use columns::Vector;
use row::Row;
use smallvec::SmallVec;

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
    #[inline]
    pub fn active(self, i: usize) -> bool {
        self.mask.is_none_or(|flags| flags[i])
    }
}

/// The dispatch decision for a real submission, before instruction fallbacks.
#[derive(Clone, Copy, Default, Debug, Eq, PartialEq)]
pub enum ExecutionPath {
    #[default]
    Columns,
    Single,
    Ordered,
    Steps,
}
#[derive(Clone, Copy, Default, Debug)]
pub struct RunStats {
    pub path: ExecutionPath,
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
    cells: Vec<Cell<'a>>,
    vectors: Vec<Vector<'a>>,
    locals: Vec<(bool, Vector<'a>)>,
    arms: Vec<Arm<'a>>,
    dictionary: Vec<Option<bool>>,
    stats: Option<RunStats>,
    row: Row<'a>,
    faults: Faults,
    children: Faults,
    items: Output<'a>,
    positions: Vec<usize>,
    projected: Option<(Slot, Slot, Mapping)>,
    offsets: Vec<usize>,
    scratch: Scratch,
    steps: Vec<Vec<super::ExpressionStep>>,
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
    fn begin_run(&mut self, b: &Bound<'_, 'a>) {
        self.implicit =
            (b.evaluation.is_none() && b.program.clock).then(|| RuntimeOptions::default().start());
        self.timezone = b.evaluation.map_or_else(system_timezone, |e| e.timezone);
        self.cells.resize(b.program.count, Cell::Missing);
        self.faults.clear();
    }
    pub fn one(&mut self, b: &Bound<'_, 'a>) -> std::result::Result<Cell<'a>, IsolateError> {
        assert_eq!(b.len(), 1);
        self.begin_run(b);
        self.steps.clear();
        if let Some(stats) = &mut self.stats {
            *stats = RunStats {
                path: ExecutionPath::Single,
                ..Default::default()
            }
        }
        self.evaluate_row(b, 0)
    }
    pub fn run(&mut self, b: &Bound<'_, 'a>, out: &mut Output<'a>) {
        self.steps.clear();
        self.execute(b, out)
    }
    pub fn run_with_steps(&mut self, b: &Bound<'_, 'a>, out: &mut Output<'a>) {
        self.steps.clear();
        self.steps.resize_with(b.len(), Vec::new);
        self.execute(b, out)
    }
    pub fn take_steps(&mut self, row: usize) -> Vec<super::ExpressionStep> {
        let Some(entries) = self.steps.get_mut(row) else {
            return vec![];
        };
        entries.sort_unstable_by_key(|e| e.id);
        std::mem::take(entries)
    }
    fn execute(&mut self, b: &Bound<'_, 'a>, out: &mut Output<'a>) {
        let n = b.len();
        self.begin_run(b);
        let path = if !self.steps.is_empty() {
            ExecutionPath::Steps
        } else if b.program.ordered {
            ExecutionPath::Ordered
        } else if !b.columnar() {
            ExecutionPath::Single
        } else {
            ExecutionPath::Columns
        };
        if let Some(stats) = &mut self.stats {
            *stats = RunStats {
                path,
                ..Default::default()
            }
        }
        if path == ExecutionPath::Columns {
            if b.program.locals {
                self.locals
                    .resize_with(b.program.slots().len(), Default::default);
                for (valid, _) in &mut self.locals {
                    *valid = false
                }
            }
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
            self.vectors.resize_with(b.program.count, Vector::default);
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
        } else {
            let values = out.values();
            values.reserve(n);
            for i in 0..n {
                match self.evaluate_row(b, i) {
                    Ok(v) => values.push(v),
                    Err(e) => {
                        self.faults.set(i, e);
                        values.push(Cell::Missing)
                    }
                }
            }
        }
    }
    fn observe(&mut self, b: &Bound<'_, 'a>, id: u32, value: Variable) {
        let entries = &mut self.steps[self.row.index];
        if let Some(e) = entries.iter_mut().find(|e| e.id == id) {
            e.values.push(value)
        } else {
            let source = &b.program.steps[id as usize - 1];
            entries.push(super::ExpressionStep {
                expression: source.expression.clone(),
                repeated: source.repeated,
                values: vec![value],
                id,
            });
        }
    }
    fn evaluate_row(
        &mut self,
        b: &Bound<'_, 'a>,
        i: usize,
    ) -> std::result::Result<Cell<'a>, IsolateError> {
        self.row.reset(b, i);
        if let Some(evaluation) = b.evaluation.filter(|_| b.program.draws()) {
            evaluation.enter(b.origin(i))
        }
        if let Some(s) = b.program.dollar {
            if matches!(
                self.row.read(b, s, super::compiler::Lookup::Env)?,
                Cell::Missing
            ) {
                return Err(IsolateError::MissingContextReference);
            }
        }
        let v = self.block(b, &b.program.body)?;
        if b.program.dollar.is_some() && !matches!(v, Cell::Bool(_)) {
            return Err(IsolateError::ValueCastError);
        }
        Ok(v)
    }
    #[inline]
    fn block(&mut self, b: &Bound<'_, 'a>, block: &Block) -> Result<Cell<'a>> {
        if !self.steps.is_empty() {
            for inst in &block.code {
                let v = self.scalar(b, &inst.op)?;
                if inst.step != 0 {
                    self.observe(b, inst.step, v.materialize());
                }
                self.cells[inst.dst.index()] = v;
            }
            return Ok(self.cells[block.result.index()].clone());
        }
        let (last, body) = block.code.split_last().expect("expression has a result");
        for inst in body {
            self.cells[inst.dst.index()] = self.scalar(b, &inst.op)?;
        }
        self.scalar(b, &last.op)
    }
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn nested(&mut self, b: &Bound<'_, 'a>, block: &Block) -> Result<Cell<'a>> {
        self.block(b, block)
    }
    #[inline]
    fn scalar(&mut self, b: &Bound<'_, 'a>, op: &Op) -> Result<Cell<'a>> {
        let cells = &self.cells;
        let get = |r: Reg| &cells[r.index()];
        Ok(match op {
            Op::Literal(v) => v.cell(),
            Op::Read(s, mode) => self.row.read(b, *s, *mode)?,
            Op::PointerError => {
                return Err(Kernel::error("Pointer", "Scope depth 0 out of bounds"));
            }
            Op::Fetch(a, k) => Kernel::fetch(get(*a), get(*k))?,
            Op::Neg(a) => Cell::Number(
                -get(*a)
                    .number()
                    .ok_or_else(|| Kernel::unsupported("Negate"))?,
            ),
            Op::Not(a) => Cell::Bool(!Kernel::boolean(get(*a), "Not")?),
            Op::Binary(op, a, c) => Kernel::binary(*op, get(*a), get(*c), self.timezone)?,
            Op::Interval(l, r, a, c) => Kernel::interval(*l, *r, get(*a), get(*c))?,
            Op::LastIndex(a) => {
                let len = Items::len(&Arg::Fixed(get(*a)));
                Cell::Number((len.map_err(|e| Kernel::error("Len", e))? - 1).into())
            }
            Op::Slice(a, f, t) => Kernel::slice(get(*a), get(*f), get(*t))?,
            Op::Array(args) => {
                Variable::from_array(args.iter().map(|r| self.row.capture(get(*r))).collect())
                    .into()
            }
            Op::Object(pairs) => {
                let mut map = VariableMap::with_capacity(pairs.len());
                for (k, v) in pairs.iter().rev() {
                    let key = get(*k)
                        .text()
                        .ok_or_else(|| Kernel::error("Object", "Unexpected key value"))?;
                    map.insert(key.into(), self.row.capture(get(*v)));
                }
                Variable::from_object(map).into()
            }
            Op::Join(parts) => {
                let mut s = String::new();
                for r in parts {
                    s.push_str(get(*r).text().ok_or_else(|| Kernel::unsupported("Join"))?)
                }
                Variable::String(s.into()).into()
            }
            Op::Call(call, args) | Op::Fold(call, args) => {
                let inputs: SmallVec<[Input; 4]> =
                    args.iter().map(|r| Input::Fixed(get(*r))).collect();
                let env = call.env(b.evaluation.or(self.implicit.as_ref()), &self.scratch);
                match op {
                    Op::Fold(..) => call.row(&[Input::Spread(&inputs)], &env)?,
                    _ => call.row(&inputs, &env)?,
                }
            }
            Op::Within(a, test, op) => Kernel::within(*op, get(*a), test, self.timezone)?,
            Op::Branch(test, branch) => {
                let v = get(*test);
                let chosen = match branch.as_ref() {
                    Branch::If(yes, no) => {
                        if Kernel::boolean(v, "JumpIfFalse")? {
                            yes
                        } else {
                            no
                        }
                    }
                    Branch::Short(kind, rhs) => {
                        let stop = match kind {
                            L::And => !Kernel::boolean(v, "JumpIfFalse")?,
                            L::Or => Kernel::boolean(v, "JumpIfTrue")?,
                            L::NullishCoalescing => !v.is_null(),
                            _ => unreachable!(),
                        };
                        if stop {
                            return Ok(v.clone());
                        }
                        rhs
                    }
                };
                self.nested(b, chosen)?
            }
            Op::Iterate(it) => self.iterate(b, it, get(it.input).clone())?,
            Op::BeginAssignments(build) => {
                self.row.begin(*build || b.program.mutable_aliases);
                Cell::Missing
            }
            Op::Store(s, r) => {
                self.row.store(b, *s, get(*r).clone())?;
                Cell::Missing
            }
            Op::EndAssignments(result) => {
                let obj = self.row.end();
                result.map(|r| get(r).clone()).unwrap_or(obj)
            }
        })
    }
}
