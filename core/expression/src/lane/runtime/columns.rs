use super::*;
use crate::lane::kernels::Numbers;

#[derive(Default, Copy, Clone)]
pub(super) enum Location {
    Input(Slot),
    Constant,
    #[default]
    Buffer,
}

#[derive(Default)]
pub(super) struct Vector<'a> {
    pub location: Location,
    pub output: Output<'a>,
    literal: Cell<'a>,
}
impl<'a> Vector<'a> {
    pub fn at(&self, b: &Bound<'_, 'a>, i: usize) -> Cell<'a> {
        match self.location {
            Location::Input(s) => b.direct(s, i).unwrap_or_default(),
            Location::Constant => self.literal.clone(),
            Location::Buffer => self.output.at(i),
        }
    }
    pub(super) fn numbers<'s>(&'s self, b: &'s Bound<'_, 'a>) -> Option<Numbers<'s>> {
        match self.location {
            Location::Input(s) => Numbers::column(b.column(s)?),
            Location::Constant => self.literal.number().map(Numbers::literal),
            Location::Buffer => Numbers::column(self.output.column()),
        }
    }
}

impl Op {
    fn operands(&self, mut visit: impl FnMut(Reg)) {
        match self {
            Self::Read(..) | Self::Literal(_) | Self::PointerError => {}
            Self::Neg(a) | Self::Not(a) | Self::Branch(a, _) | Self::LastIndex(a) => visit(*a),
            Self::Binary(_, a, b) | Self::Fetch(a, b) | Self::Interval(_, _, a, b) => {
                visit(*a);
                visit(*b)
            }
            Self::Slice(a, b, c) => {
                visit(*a);
                visit(*b);
                visit(*c)
            }
            Self::Array(args) | Self::Join(args) | Self::Call(_, args) => {
                args.iter().copied().for_each(visit)
            }
            Self::Object(pairs) => {
                for &(k, v) in pairs.iter() {
                    visit(k);
                    visit(v)
                }
            }
            Self::Iterate(it) => visit(it.input),
            Self::Store(..) | Self::BeginAssignments(_) | Self::EndAssignments(_) => unreachable!(),
        }
    }
}

impl<'a> Runner<'a> {
    pub(super) fn export(&mut self, b: &Bound<'_, 'a>, r: Reg, out: &mut Output<'a>) {
        let v = &mut self.vectors[r.index()];
        match v.location {
            Location::Buffer => std::mem::swap(out, &mut v.output),
            Location::Input(s) => match b.column(s) {
                Some(Column::I64(x)) => out.integers().extend_from_slice(&x[..b.len()]),
                Some(Column::Decimal(x)) => out.decimals().extend_from_slice(&x[..b.len()]),
                Some(Column::Bool(x)) => out.booleans().extend_from_slice(&x[..b.len()]),
                _ => out.values().extend((0..b.len()).map(|i| v.at(b, i))),
            },
            Location::Constant => out.values().resize(b.len(), v.literal.clone()),
        }
    }
    /// The two arms reuse the same temporary registers. Scatter each
    /// result before entering its sibling and never execute an inactive row.
    fn conditional(
        &mut self,
        b: &Bound<'_, 'a>,
        test: Reg,
        yes: &Block,
        no: &Block,
        d: usize,
    ) -> bool {
        let index = test.index();
        let predicate = std::mem::take(&mut self.vectors[index]);
        let flags = match predicate.location {
            Location::Input(s) => b.column(s),
            Location::Buffer => Some(predicate.output.column()),
            Location::Constant => None,
        };
        let Some(Column::Bool(flags)) = flags else {
            self.vectors[index] = predicate;
            return false;
        };
        let mut out = std::mem::take(&mut self.vectors[d].output);
        let n = b.len();
        out.integers().resize(n, 0);
        for (active, arm) in [(true, yes), (false, no)] {
            self.execute_columns(b, arm, Some((flags, active)));
            let result = &self.vectors[arm.result.index()];
            if let Some(nums) = result.numbers(b) {
                if nums.is_integer() && matches!(out.column(), Column::I64(_)) {
                    let values = out.integer_buffer().unwrap();
                    for i in 0..n {
                        if flags[i] == active {
                            values[i] = nums.integer(i)
                        }
                    }
                    continue;
                }
            }
            let values = out.cells();
            for i in 0..n {
                if flags[i] == active {
                    values[i] = result.at(b, i)
                }
            }
        }
        self.vectors[index] = predicate;
        self.vectors[d].output = out;
        true
    }
    pub(super) fn columns(&mut self, b: &Bound<'_, 'a>, block: &Block) {
        self.execute_columns(b, block, None)
    }
    fn execute_columns(&mut self, b: &Bound<'_, 'a>, block: &Block, mask: Option<(&[bool], bool)>) {
        let inactive = |i: usize| mask.is_some_and(|(flags, active)| flags[i] != active);
        let n = b.len();
        let mut failed = false;
        for inst in &block.code {
            let d = inst.dst.index();
            self.vectors[d].location = Location::Buffer;
            match &inst.op {
                Op::Literal(value) => {
                    self.vectors[d].location = Location::Constant;
                    self.vectors[d].literal = value.as_ref().clone().into();
                    continue;
                }
                Op::Read(slot, _) if b.addressed(*slot) => {
                    if !b.gather(*slot, &mut self.vectors[d].output) {
                        self.vectors[d].location = Location::Input(*slot);
                    }
                    continue;
                }
                Op::Read(slot, mode)
                    if mask.is_none()
                        && b.project(
                            *slot,
                            *mode,
                            &mut self.vectors[d].output,
                            &mut self.faults,
                        ) =>
                {
                    continue
                }
                Op::Binary(kind, x, y) if !failed => {
                    let (dst, src) = self.vectors.split_at_mut(d + 1);
                    let nums = |r: Reg| src[r.index() - d - 1].numbers(b);
                    if let (Some(a), Some(c)) = (nums(*x), nums(*y)) {
                        if Numbers::run(*kind, a, c, n, &mut dst[d].output, mask) {
                            continue;
                        }
                    }
                }
                Op::Branch(r, branch) if mask.is_none() && !failed => {
                    if let Branch::If(yes, no) = branch.as_ref() {
                        if self.conditional(b, *r, yes, no, d) {
                            continue;
                        }
                    }
                }
                Op::Iterate(it) if mask.is_none() && !failed && it.sum && it.independent => {
                    if let Location::Input(s) = self.vectors[it.input.index()].location {
                        if let Some((offsets, items)) = b.list(s) {
                            failed = self.reduce_children(b, it, offsets, *items, d);
                            continue;
                        }
                    }
                }
                _ => {}
            }
            // A mixed operand falls back at this instruction only. Prefix
            // computations and successful siblings are never evaluated again.
            let mut output = std::mem::take(&mut self.vectors[d].output);
            if let Op::Binary(kind, x, y) = inst.op {
                let a = &self.vectors[x.index()];
                let c = &self.vectors[y.index()];
                output.collect_numeric(n, |i| {
                    if inactive(i) || self.faults[i].is_some() {
                        return Cell::Missing;
                    }
                    Kernel::binary(kind, &a.at(b, i), &c.at(b, i)).unwrap_or_else(|e| {
                        self.faults[i] = Some(Box::new(e.into()));
                        failed = true;
                        Cell::Missing
                    })
                });
                self.vectors[d].output = output;
                continue;
            }
            let values = output.values();
            values.reserve(n);
            for i in 0..n {
                if inactive(i) || self.faults[i].is_some() {
                    values.push(Cell::Missing);
                    continue;
                }
                if matches!(
                    inst.op,
                    Op::Read(..) | Op::Branch(..) | Op::Iterate(_) | Op::Array(_) | Op::Object(_)
                ) {
                    self.row.reset(b, i);
                }
                inst.op
                    .operands(|r| self.cells[r.index()] = self.vectors[r.index()].at(b, i));
                match self.scalar(b, &inst.op) {
                    Ok(v) => values.push(v),
                    Err(e) => {
                        failed = true;
                        self.faults[i] = Some(Box::new(e.into()));
                        values.push(Cell::Missing)
                    }
                }
            }
            self.vectors[d].output = output;
        }
    }
}
