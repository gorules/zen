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

type Faults = Vec<Option<Box<IsolateError>>>;

/// Reusable scratch. Borrowed results last as long as the input. One failure
/// affects only its logical row, including repeated physical indices.
#[derive(Default)]
pub struct Runner<'a> {
    cells: Vec<Cell<'a>>,
    vectors: Vec<Vector<'a>>,
    row: Row<'a>,
    faults: Faults,
    children: Faults,
    spare: Output<'a>,
}
impl<'a> Runner<'a> {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn error(&self, row: usize) -> Option<&IsolateError> {
        self.faults.get(row)?.as_deref()
    }
    pub fn one(&mut self, b: &Bound<'_, 'a>) -> std::result::Result<Cell<'a>, IsolateError> {
        assert_eq!(b.len(), 1);
        self.cells.resize(b.program.count, Cell::Missing);
        self.faults.clear();
        self.evaluate_row(b, 0)
    }
    pub fn run(&mut self, b: &Bound<'_, 'a>, out: &mut Output<'a>) {
        let n = b.len();
        self.cells.resize(b.program.count, Cell::Missing);
        self.faults.clear();
        self.faults.resize_with(n, || None);
        if !b.program.ordered && b.columnar() && b.program.dollar.is_none() {
            self.vectors.resize_with(b.program.count, Vector::default);
            self.columns(b, &b.program.body);
            let r = b.program.body.result;
            self.export(b, r, out);
        } else {
            let values = out.values();
            values.reserve(n);
            for i in 0..n {
                match self.evaluate_row(b, i) {
                    Ok(v) => values.push(v),
                    Err(e) => {
                        self.faults[i] = Some(Box::new(e));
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
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn block(&mut self, b: &Bound<'_, 'a>, block: &Block) -> Result<Cell<'a>> {
        for inst in &block.code {
            self.cells[inst.dst.index()] = self.scalar(b, &inst.op)?;
        }
        Ok(std::mem::take(&mut self.cells[block.result.index()]))
    }
    fn scalar(&mut self, b: &Bound<'_, 'a>, op: &Op) -> Result<Cell<'a>> {
        let cells = &self.cells;
        let get = |r: Reg| &cells[r.index()];
        Ok(match op {
            Op::Literal(v) => v.as_ref().clone().into(),
            Op::Read(s, mode) => self.row.read(b, *s, *mode)?,
            Op::PointerError => {
                return Err(Kernel::error("Pointer", "Scope depth 0 out of bounds"))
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
                let v = internal::imp::len(Arguments(&[get(*a).materialize()]))
                    .map_err(|e| Kernel::error("Len", e.to_string()))?;
                Cell::Number(v.as_number().unwrap() - rust_decimal::Decimal::ONE)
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
                self.block(b, chosen)?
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
