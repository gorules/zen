mod bind;
mod columns;
mod loops;
mod row;

use super::compiler::{Block, Branch, Op, Reg};
use super::kernels::{Kernel, Result};
use super::{Column, Mapping, Output, Program, Slot, Storage, ValueRef as Cell, View};
use crate::functions::{arguments::Arguments, internal};
use crate::lexer::LogicalOperator as L;
use crate::variable::VariableMap;
use crate::{IsolateError, Variable};
pub use bind::Bound;
use columns::Vector;
use row::Row;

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
    pub mask: Option<(&'m [bool], bool)>,
}
impl Domain<'_> {
    #[inline]
    pub fn active(self, i: usize) -> bool {
        self.mask.is_none_or(|(flags, active)| flags[i] == active)
    }
}

/// Reusable scratch. Borrowed results last as long as the input. One failure
/// affects only its logical row, including repeated physical indices.
#[derive(Default)]
pub struct Runner<'a> {
    cells: Vec<Cell<'a>>,
    vectors: Vec<Vector<'a>>,
    row: Row<'a>,
    faults: Faults,
    children: Faults,
    prefixes: Vec<Vec<Cell<'a>>>,
    items: Vec<Cell<'a>>,
    offsets: Vec<usize>,
    spare: Output<'a>,
    steps: Vec<Vec<super::ExpressionStep>>,
}
impl<'a> Runner<'a> {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn failed_rows(&self) -> &[usize] {
        &self.faults.failed_rows
    }
    pub fn error(&self, row: usize) -> Option<&IsolateError> {
        self.faults.error(row)
    }
    pub fn one(&mut self, b: &Bound<'_, 'a>) -> std::result::Result<Cell<'a>, IsolateError> {
        assert_eq!(b.len(), 1);
        self.cells.resize(b.program.count, Cell::Missing);
        self.faults.clear();
        self.steps.clear();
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
        self.cells.resize(b.program.count, Cell::Missing);
        self.faults.clear();
        if self.steps.is_empty() && !b.program.ordered && b.columnar() && b.program.dollar.is_none()
        {
            self.vectors.resize_with(b.program.count, Vector::default);
            self.prefixes.iter_mut().for_each(Vec::clear);
            self.columns(b, &b.program.body);
            let r = b.program.body.result;
            self.export(b, r, out);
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
    /// Publish only after all operands have been consumed, retaining prior
    /// destination capacity for the next call.
    pub fn run_into(&mut self, p: &Program, map: &Mapping, storage: &mut Storage<'a>, dst: Slot) {
        let mut out = std::mem::take(&mut self.spare);
        self.run(&p.link(map, storage), &mut out);
        self.spare = storage.publish(dst, out);
    }
    fn observe(&mut self, b: &Bound<'_, 'a>, id: u32, value: Variable) {
        let entries = &mut self.steps[self.row.index];
        if let Some(e) = entries.iter_mut().find(|e| e.id == id) {
            e.values.push(value)
        } else {
            let mut e = b.program.steps[id as usize - 1].clone();
            e.values.push(value);
            entries.push(e);
        }
    }
    fn evaluate_row(
        &mut self,
        b: &Bound<'_, 'a>,
        i: usize,
    ) -> std::result::Result<Cell<'a>, IsolateError> {
        self.row.reset(b, i);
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
            Op::Literal(v) => v.as_ref().clone().into(),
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
            Op::Binary(op, a, c) => Kernel::binary(*op, get(*a), get(*c))?,
            Op::Interval(l, r, a, c) => Kernel::interval(*l, *r, get(*a), get(*c))?,
            Op::LastIndex(a) => {
                let value = get(*a);
                let len = if let Some(n) = value.list_len().or_else(|| value.text().map(str::len)) {
                    n.into()
                } else {
                    internal::imp::len(Arguments(&[value.materialize()]))
                        .map_err(|e| Kernel::error("Len", e.to_string()))?
                        .as_number()
                        .unwrap()
                };
                Cell::Number(len - rust_decimal::Decimal::ONE)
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
            Op::Call(call, args) => call.invoke(args, get)?,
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
