use super::bind::Enclosing;
use super::{
    Block, Bound, Branch, Cell, Column, Domain, Kernel, Op, Output, Projection, Read, Reg, Result,
    Runner, L,
};
use crate::lane::builtins::{Input, Lane};
use crate::lane::kernels::Numbers;
use crate::lane::{compiler::Literal, Lent, Lists, Reader};
use crate::lexer::{ComparisonOperator as C, Operator};
use crate::vm::VmDate;
use smallvec::SmallVec;
use std::cell::OnceCell;
use std::rc::Rc;

#[derive(Default, Copy, Clone)]
pub(super) enum Location {
    Input(Read),
    /// Some items of lists which stay where they are.
    Filtered,
    Constant,
    Dates,
    #[default]
    Buffer,
}

/// Whose items a filter picked. A register can outlive the binding, so items
/// of the storage are found again by where their list is read.
#[derive(Clone)]
pub(super) enum Kept<'a> {
    Input(&'a Column<'a>),
    Computed(Rc<Output<'a>>),
    Stored(Read),
}
impl Default for Kept<'_> {
    fn default() -> Self {
        Self::Stored(Read::default())
    }
}

#[derive(Default)]
pub(super) struct Picked<'a> {
    pub items: Kept<'a>,
    pub offsets: Vec<usize>,
    pub rows: Vec<usize>,
    pub cached: OnceCell<Output<'a>>,
}
impl<'a> Picked<'a> {
    pub fn clear(&mut self) {
        self.cached.take();
        self.rows.clear();
        self.offsets.clear();
        self.offsets.push(0)
    }
    fn lists<'s>(&'s self, b: &'s Bound<'_, 'a>) -> Lists<'s, 'a> {
        let items = match &self.items {
            Kept::Input(items) => Lent::Input(items),
            Kept::Computed(items) => Lent::Computed(items),
            Kept::Stored(s) => b.lists(*s).expect("a filtered list").items(),
        };
        Lists::new(&self.offsets, items).picked(&self.rows)
    }
    // A filter that escapes its source frame gathers the selected child
    // column once. Consumers inside the frame keep the indices instead.
    pub(super) fn export<'s>(&'s self, b: &'s Bound<'_, 'a>, out: &mut Output<'a>) {
        let items = self.lists(b).items().reader();
        out.lists(&self.offsets).gather(&items, &self.rows)
    }
}

#[derive(Default)]
pub(in crate::lane) struct Vector<'a> {
    pub(super) location: Location,
    pub output: Output<'a>,
    pub(super) literal: Cell<'a>,
    pub(super) dates: Vec<VmDate>,
    pub(super) selection: Option<Box<Picked<'a>>>,
}

/// Conditions of all rows. Only rows which hold other values as well are
/// looked at one by one.
#[derive(Clone, Copy)]
pub(super) enum Flags<'v, 'p, 'a> {
    Dense(&'v [bool]),
    Sparse(&'v [bool], &'v Output<'v>),
    Rows(&'v Vector<'a>, &'v Bound<'p, 'a>),
}
impl Flags<'_, '_, '_> {
    #[inline]
    pub fn test(self, row: usize, op: &str) -> Result<bool> {
        match self {
            Self::Dense(flags) => Ok(flags[row]),
            Self::Sparse(flags, odd) => odd
                .exception(row)
                .map_or(Ok(flags[row]), |v| Kernel::boolean(v, op)),
            Self::Rows(vector, b) => vector.look(b, row, |v| Kernel::boolean(v, op)),
        }
    }
}

impl<'a> Vector<'a> {
    pub(super) fn filtered(&self) -> &Picked<'a> {
        self.selection.as_deref().expect("a filtered list")
    }
    pub(in crate::lane) fn fix(&mut self, value: Cell<'a>) {
        self.location = Location::Constant;
        self.literal = value;
    }
    pub(in crate::lane) fn hold(&mut self, dates: impl Iterator<Item = VmDate>) {
        self.location = Location::Dates;
        self.dates.clear();
        self.dates.extend(dates);
    }
    fn input<'s>(&'s self, b: &'s Bound<'_, 'a>) -> Input<'s> {
        match self.location {
            Location::Constant => Input::Fixed(&self.literal),
            Location::Dates => Input::Dates(&self.dates),
            Location::Buffer => Input::Column(self.output.column()),
            Location::Input(s) => match b.view(s) {
                Some(view) => view.whole().map_or(Input::View(view), Input::Column),
                None => Input::Rows(b, s),
            },
            Location::Filtered => {
                let picked = self.filtered();
                let items = picked.lists(b).items().view();
                Input::Picked(items, &picked.offsets, &picked.rows)
            }
        }
    }
    /// None if rows hold their lists as values of their own.
    pub(super) fn lists<'s>(&'s self, b: &'s Bound<'_, 'a>) -> Option<Lists<'s, 'a>> {
        match self.location {
            Location::Input(s) => b.lists(s),
            Location::Buffer => Reader::from(&self.output).lists(),
            Location::Filtered => Some(self.filtered().lists(b)),
            Location::Constant | Location::Dates => None,
        }
    }
    pub(super) fn keep(&self, items: Lent<'_, 'a>) -> Kept<'a> {
        match (self.location, items) {
            (Location::Filtered, _) => self.filtered().items.clone(),
            (_, Lent::Input(items)) => Kept::Input(items),
            (_, Lent::Computed(items)) => Kept::Computed(items.clone()),
            (Location::Input(s), Lent::Stored(..)) => Kept::Stored(s),
            (_, Lent::Stored(..)) => unreachable!("only slots hold published lists"),
        }
    }
    /// The values by their type, and the output which holds others on some
    /// of the rows.
    pub(super) fn dense<'s>(
        &'s self,
        b: &'s Bound<'_, 'a>,
    ) -> Option<(Column<'s>, Option<&'s Output<'s>>)> {
        let column = match self.location {
            Location::Input(s) => b.column(s)?,
            Location::Buffer => self.output.column(),
            Location::Filtered | Location::Dates | Location::Constant => return None,
        };
        Some(match column {
            Column::Overlay(odd) => (odd.base(), Some(odd)),
            column => (column, None),
        })
    }
    pub(super) fn flags<'s, 'p>(&'s self, b: &'s Bound<'p, 'a>) -> Flags<'s, 'p, 'a> {
        match self.dense(b) {
            Some((Column::Bool(flags), None)) => Flags::Dense(flags),
            Some((Column::Bool(flags), Some(odd))) => Flags::Sparse(flags, odd),
            _ => Flags::Rows(self, b),
        }
    }
    pub(super) fn numbers<'s>(&'s self, b: &'s Bound<'_, 'a>) -> Option<Numbers<'s>> {
        match self.location {
            Location::Filtered | Location::Dates => None,
            Location::Input(s) => Numbers::column(b.column(s)?),
            Location::Constant => self.literal.number().map(Numbers::literal),
            Location::Buffer => Numbers::column(self.output.column()),
        }
    }
    /// Copy these rows into a buffer, numbers and conditions as they are.
    pub(super) fn take(
        &self,
        b: &Bound<'_, 'a>,
        mut rows: impl ExactSizeIterator<Item = usize>,
        out: &mut Output<'a>,
    ) {
        match self.dense(b) {
            Some((column, None)) if out.copy(column, rows.by_ref()) => {}
            _ => out.collect_typed(rows.len(), |_| self.cell(b, rows.next().expect("a row"))),
        }
    }
    /// The rows of another with a constant for null, if both are of one type.
    fn fill(&mut self, b: &Bound<'_, 'a>, from: &Self, other: &Literal) -> Option<()> {
        let (column, odd) = from.dense(b)?;
        let (base, held) = match column {
            Column::Nullable(base, held) | Column::Present(base, held) => (*base, Some(held)),
            _ => (column, None),
        };
        let known = |i| {
            held.is_none_or(|held| held.get(i) == Some(&true))
                && odd.is_none_or(|odd| odd.exception(i).is_none())
        };
        let rest = |i| Some(from.cell(b, i)).filter(|v| !v.is_null());
        macro_rules! fill {
            ($collect:ident, $rows:expr, $other:expr) => {
                self.output.$collect(b.len(), |i| match known(i) {
                    true => Ok($rows[i].into()),
                    false => rest(i).map_or(Ok($other), Err),
                })
            };
        }
        match (base, other) {
            (Column::Bool(v), Literal::Bool(flag)) => fill!(collect_booleans, v, *flag),
            (Column::Decimal(v), Literal::Number(n)) => fill!(collect_decimals, v, *n),
            (Column::I64(v), Literal::Number(n)) => match Output::exact(*n) {
                Some(n) => fill!(collect_integers, v, n),
                None => fill!(collect_decimals, v, *n),
            },
            _ => return None,
        }
        Some(())
    }
    /// Take each row from one of two others. Rows on neither side hold
    /// nothing that is read, and a side without rows never ran: its register
    /// still belongs to another expression.
    fn blend(&mut self, b: &Bound<'_, 'a>, sides: &[Option<bool>], yes: &Self, no: &Self) {
        self.location = Location::Buffer;
        let (n, out) = (sides.len(), &mut self.output);
        let ran = |side| sides.contains(&Some(side));
        let (yes, no) = match (ran(true), ran(false)) {
            (true, true) => (yes, no),
            (true, false) => (yes, yes),
            (false, true) => (no, no),
            (false, false) => return out.values().resize(n, Cell::Missing),
        };
        if let (Flags::Dense(yes), Flags::Dense(no)) = (yes.flags(b), no.flags(b)) {
            let side = |(i, side): (usize, &Option<bool>)| match side {
                Some(true) => yes[i],
                _ => no[i],
            };
            return out.booleans().extend(sides.iter().enumerate().map(side));
        }
        match (yes.numbers(b), no.numbers(b)) {
            (Some(yes), Some(no)) if yes.is_integer() && no.is_integer() => {
                out.collect_integers(n, |i| match sides[i] {
                    Some(true) => Ok(yes.integer(i)),
                    _ => Ok(no.integer(i)),
                })
            }
            _ => out.collect_typed(n, |i| match sides[i] {
                Some(true) => yes.cell(b, i),
                Some(false) => no.cell(b, i),
                None => Cell::Missing,
            }),
        }
    }
}

/// One register to write and all others to read.
pub(super) struct Others<'v, 'a>(&'v [Vector<'a>], &'v [Vector<'a>]);
impl<'v, 'a> Others<'v, 'a> {
    pub fn split(all: &'v mut [Vector<'a>], d: usize) -> (&'v mut Vector<'a>, Self) {
        let (before, after) = all.split_at_mut(d);
        let (dst, after) = after.split_first_mut().expect("a register");
        (dst, Self(before, after))
    }
    pub fn at(&self, r: Reg) -> &'v Vector<'a> {
        let i = r.index();
        let after = i.checked_sub(self.0.len() + 1);
        after.map_or_else(|| &self.0[i], |i| &self.1[i])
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
                _ => out.values().extend((0..b.len()).map(|i| v.cell(b, i))),
            },
            Location::Filtered => {
                let picked = v.selection.as_mut().expect("a filtered list");
                match picked.cached.take() {
                    Some(cached) => *out = cached,
                    None => picked.export(b, out),
                }
            }
            Location::Constant => out.values().resize(b.len(), v.literal.clone()),
            Location::Dates => out
                .values()
                .extend(v.dates.drain(..).map(|date| date.cell())),
        }
    }
    // The enclosing selection and the binding's physical selection are
    // independent. Registers and faults always use the logical row number.
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn conditional(
        &mut self,
        b: &Bound<'_, 'a>,
        test: Reg,
        branch: &Branch,
        d: usize,
        domain: Domain,
    ) {
        if let (Some(L::NullishCoalescing), true, Location::Input(s)) = (
            branch.kind,
            branch.merges.is_empty(),
            self.vectors[test.index()].location,
        ) {
            let lists = b.lists(s);
            let known = |i| match &lists {
                Some(lists) => lists.range(i).is_some(),
                None => b.known_record(s, i),
            };
            let live = |&i: &usize| domain.active(i) && !self.faults.failed(i);
            if (lists.is_some() || b.records.is_some()) && (0..domain.len).filter(live).all(known) {
                self.vectors[d].location = Location::Input(s);
                return;
            }
        }
        let first = branch.yes.code.first().map(|inst| &inst.op);
        if let (Some(L::NullishCoalescing), Some(Op::Literal(other))) = (branch.kind, first) {
            let (dst, src) = Others::split(&mut self.vectors, d);
            let alone = branch.yes.code.len() == 1 && branch.merges.is_empty();
            if alone && self.notes.is_none() && dst.fill(b, src.at(test), other).is_some() {
                return;
            }
        }
        let predicate = std::mem::take(&mut self.vectors[test.index()]);
        let flags = predicate.flags(b);
        let mut arm = self.arms.pop().unwrap_or_default();
        arm.sides.clear();
        arm.sides.resize(domain.len, None);
        arm.rows.iter_mut().for_each(Vec::clear);
        for i in (0..domain.len).filter(|&i| domain.active(i)) {
            if self.faults.failed(i) {
                continue;
            }
            let side = match branch.kind {
                Some(L::NullishCoalescing) => Ok(predicate.look(b, i, |v| v.is_null())),
                Some(L::Or) => flags.test(i, "JumpIfTrue").map(|v| !v),
                _ => flags.test(i, "JumpIfFalse"),
            };
            match side {
                Ok(side) => {
                    arm.sides[i] = Some(side);
                    arm.rows[usize::from(side)].push(i)
                }
                Err(e) => self.faults.set(i, e),
            }
        }
        let [rest, taken] = arm.rows.each_ref().map(|rows| !rows.is_empty());
        if taken {
            self.arm(b, &branch.yes, domain.len, &mut arm.mask, &arm.rows[1]);
            let result = &mut self.vectors[branch.yes.result.index()];
            std::mem::swap(&mut arm.first, result);
        }
        if rest && !branch.no.code.is_empty() {
            self.arm(b, &branch.no, domain.len, &mut arm.mask, &arm.rows[0])
        }
        let second = branch.no.result.index();
        self.vectors[test.index()] = predicate;
        if taken && !rest {
            std::mem::swap(&mut self.vectors[d], &mut arm.first)
        } else if rest && !taken && branch.kind.is_none() {
            self.vectors.swap(d, second)
        } else {
            let mut out = std::mem::take(&mut self.vectors[d]);
            out.blend(b, &arm.sides, &arm.first, &self.vectors[second]);
            self.vectors[d] = out
        }
        for &(to, yes, no) in &branch.merges {
            let (dst, src) = Others::split(&mut self.vectors, to.index());
            dst.blend(b, &arm.sides, src.at(yes), src.at(no))
        }
        self.arms.push(arm);
    }
    fn arm(
        &mut self,
        b: &Bound<'_, 'a>,
        code: &Block,
        len: usize,
        mask: &mut Vec<bool>,
        rows: &[usize],
    ) {
        if rows.len() == len {
            return self.execute_columns(b, code, Domain::all(len));
        }
        mask.resize(len, false);
        rows.iter().for_each(|&r| mask[r] = true);
        let active = Some(mask.as_slice());
        self.execute_columns(b, code, Domain { len, mask: active });
        rows.iter().for_each(|&r| mask[r] = false)
    }
    fn equality(
        &mut self,
        b: &Bound<'_, 'a>,
        d: usize,
        left: Reg,
        right: Reg,
        negate: bool,
        domain: Domain,
    ) {
        let (dst, src) = Others::split(&mut self.vectors, d);
        let (mut a, mut c) = (src.at(left), src.at(right));
        if matches!(a.location, Location::Constant) {
            std::mem::swap(&mut a, &mut c)
        }
        let dict = match (a.location, c.location) {
            (Location::Input(s), Location::Constant) => {
                let reader = b.reader(s);
                let entries = reader.entries().filter(|v| v.len() <= domain.len);
                entries.map(|entries| (reader, entries))
            }
            _ => None,
        };
        if let Some((_, entries)) = dict {
            self.dictionary.clear();
            self.dictionary.resize(entries.len(), None)
        }
        let out = dst.output.booleans();
        let whole = domain.mask.is_none() && self.faults.is_empty();
        let view = match (a.location, c.location) {
            (Location::Input(s), Location::Constant) if whole => b.view(s),
            _ => None,
        };
        if let Some(view) = view {
            let rows = (0..domain.len).map(|i| view.selection().index(i));
            match (view.base(), &c.literal, c.literal.text()) {
                (Column::Bool(v), Cell::Bool(flag), _) => {
                    let same = |i: Option<usize>| i.and_then(|i| v.get(i)) == Some(flag);
                    return out.extend(rows.map(|i| same(i) ^ negate));
                }
                (Column::Text(v), _, Some(text)) => {
                    let same = |i: Option<usize>| i.and_then(|i| v.get(i)) == Some(&text);
                    return out.extend(rows.map(|i| same(i) ^ negate));
                }
                (Column::Utf8(ends, data), _, Some(text)) => {
                    let data = data.as_bytes();
                    let read = |i| data.get(*ends.get(i)?..*ends.get(i + 1)?);
                    let same = |i: Option<usize>| i.and_then(read) == Some(text.as_bytes());
                    return out.extend(rows.map(|i| same(i) ^ negate));
                }
                _ => {}
            }
        }
        let equal = |x: &Cell, y: &Cell| Kernel::equal(x, y, self.timezone) ^ negate;
        out.extend((0..domain.len).map(|i| {
            if !domain.active(i) || self.faults.failed(i) {
                return false;
            }
            if let Some((reader, entries)) = dict {
                let id = reader.entry(b.physical(i));
                if let Some(id) = id.filter(|&id| id < entries.len()) {
                    return *self.dictionary[id]
                        .get_or_insert_with(|| a.look(b, i, |v| equal(v, &c.literal)));
                }
            }
            a.look(b, i, |x| c.look(b, i, |y| equal(x, y)))
        }))
    }
    pub(super) fn columns(&mut self, b: &Bound<'_, 'a>, block: &Block) {
        self.execute_columns(b, block, Domain::all(b.len()))
    }
    fn execute_columns(&mut self, b: &Bound<'_, 'a>, block: &Block, domain: Domain) {
        for inst in &block.code {
            let d = inst.dst.index();
            self.operation(b, &inst.op, d, domain);
            if let (Some(notes), true) = (&mut self.notes, inst.step > 0) {
                let live = |i: &usize| domain.active(*i) && !self.faults.failed(*i);
                let value = |i| self.vectors[d].cell(b, i).materialize();
                notes.extend((0..b.len()).filter(live).map(|i| (inst.step, i, value(i))))
            }
        }
    }
    fn operation(&mut self, b: &Bound<'_, 'a>, op: &Op, d: usize, domain: Domain) {
        let n = b.len();
        self.vectors[d].location = Location::Buffer;
        match op {
            Op::Literal(value) => {
                self.vectors[d].location = Location::Constant;
                self.vectors[d].literal = value.cell();
                return;
            }
            Op::Writable => {
                let error = || Kernel::error("AssignedObjectStep", "Failed to mutate existing env");
                let mut id = 0;
                for i in 0..n {
                    if domain.active(i) && !b.record(i) {
                        self.faults.share(i, &mut id, || error().into())
                    }
                }
                return;
            }
            Op::Project(r, steps) if steps.is_empty() => {
                let (dst, src) = Others::split(&mut self.vectors, d);
                let from = src.at(*r);
                match from.location {
                    Location::Input(s) => dst.location = Location::Input(s),
                    Location::Constant => dst.fix(from.literal.clone()),
                    _ => from.take(b, 0..n, &mut dst.output),
                }
                return;
            }
            Op::Read(slot, mode) => {
                b.check_records(*slot, *mode, domain, &mut self.faults);
                let out = &mut self.vectors[d].output;
                if b.gather(*slot, domain, out) {
                    return;
                }
                if !b.program().stores() {
                    self.vectors[d].location = Location::Input(*slot);
                    return;
                }
                out.collect_typed(n, |i| match domain.active(i) {
                    true => b.direct(*slot, i),
                    false => Cell::Missing,
                });
                return;
            }
            Op::Not(r) => {
                let (dst, src) = Others::split(&mut self.vectors, d);
                let (out, operand) = (dst.output.booleans(), src.at(*r).flags(b));
                if let (Flags::Dense(flags), None) = (operand, domain.mask) {
                    out.extend(flags[..n].iter().map(|v| !v));
                    return;
                }
                out.extend((0..n).map(|i| {
                    if !domain.active(i) || self.faults.failed(i) {
                        return false;
                    }
                    let flag = operand.test(i, "Not").map(|v| !v);
                    flag.unwrap_or_else(|e| {
                        self.faults.set(i, e);
                        false
                    })
                }));
                return;
            }
            Op::Binary(kind, x, y) => {
                let (dst, src) = Others::split(&mut self.vectors, d);
                let nums = |r: Reg| src.at(r).numbers(b);
                if let (Some(a), Some(c)) = (nums(*x), nums(*y)) {
                    if Numbers::run(
                        *kind,
                        a,
                        c,
                        self.timezone,
                        domain,
                        &mut dst.output,
                        &mut self.faults,
                    ) {
                        return;
                    }
                }
                if let Operator::Comparison(op @ (C::Equal | C::NotEqual)) = kind {
                    self.equality(b, d, *x, *y, *op == C::NotEqual, domain);
                    return;
                }
            }
            Op::Branch(r, branch) => {
                self.conditional(b, *r, branch, d, domain);
                return;
            }
            Op::Iterate(it) => {
                self.iterate(b, it, d, domain);
                return;
            }
            Op::Call(call, args) | Op::Fold(call, args)
                if !call.draws() && (b.records.is_none() || !call.keys() && !call.is_type()) =>
            {
                let mut out = std::mem::take(&mut self.vectors[d]);
                {
                    let inputs: SmallVec<[Input; 4]> = args
                        .iter()
                        .map(|r| self.vectors[r.index()].input(b))
                        .collect();
                    let spread = [Input::Spread(&inputs)];
                    let inputs = match op {
                        Op::Fold(..) => &spread[..],
                        _ => &inputs[..],
                    };
                    let env = call.env(b.evaluation.or(self.implicit.as_ref()), &self.scratch);
                    call.batch(inputs, &env, domain, &mut self.faults, &mut out);
                }
                self.vectors[d] = out;
                return;
            }
            _ => {}
        }
        // A mixed operand falls back at this instruction only. Prefix
        // computations and successful siblings are never evaluated again.
        // A known record can pass through ?? without losing its binding.
        // A subsequent shape query need not read its contents.
        let mut type_query = false;
        let projection = if b.records.is_some() {
            match op {
                Op::Fetch(base, key) => Some((*base, Some(*key))),
                Op::Call(call, args) if call.keys() || call.is_type() => {
                    type_query = call.is_type();
                    Some((args[0], None))
                }
                _ => None,
            }
            .and_then(|(base, key)| match self.vectors[base.index()].location {
                Location::Input(slot) => Some((slot, key)),
                _ => None,
            })
        } else {
            None
        };
        let mut output = std::mem::take(&mut self.vectors[d].output);
        output.collect_typed(n, |i| {
            if !domain.active(i) || self.faults.failed(i) {
                return Cell::Missing;
            }
            if let Some((slot, key)) = projection {
                let projected = if type_query {
                    b.known_record(slot, i).then_some(Cell::Text("object"))
                } else if let Some(reg) = key {
                    self.vectors[reg.index()]
                        .cell(b, i)
                        .text()
                        .and_then(|k| b.projection(slot, i, Projection::Field(k)))
                } else {
                    b.projection(slot, i, Projection::Keys)
                };
                if let Some(v) = projected {
                    return v;
                }
            }
            if let Some(stats) = &mut self.stats {
                stats.scalar_cells += 1
            }
            self.scalar(b, op, i).unwrap_or_else(|e| {
                self.faults.set(i, e);
                Cell::Missing
            })
        });
        self.vectors[d].output = output;
    }
}
