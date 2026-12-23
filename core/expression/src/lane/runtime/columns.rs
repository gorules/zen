use super::*;
use crate::lane::builtins::{Input, Lane};
use crate::lane::kernels::Numbers;
use crate::lane::{Lent, Reader};
use crate::lexer::{ComparisonOperator as C, Operator};
use crate::vm::VmDate;
use smallvec::SmallVec;
use std::rc::Rc;

#[derive(Default, Copy, Clone)]
pub(super) enum Location {
    Input(Slot),
    Filtered(Slot),
    Constant,
    Dates,
    #[default]
    Buffer,
}

#[derive(Default)]
pub(super) struct SelectionBuffer<'a> {
    pub offsets: Vec<usize>,
    pub rows: Vec<usize>,
    pub cached: std::cell::OnceCell<Output<'a>>,
}
#[derive(Default)]
pub(in crate::lane) struct Vector<'a> {
    pub(super) location: Location,
    pub output: Output<'a>,
    literal: Cell<'a>,
    dates: Vec<VmDate>,
    pub(super) selection: Option<Box<SelectionBuffer<'a>>>,
}
impl<'a> SelectionBuffer<'a> {
    // A filter that escapes its source frame gathers the selected child
    // column once. Consumers inside the frame keep the indices instead.
    pub(super) fn export(&self, b: &Bound<'_, 'a>, s: Slot, out: &mut Output<'a>) {
        let (_, data, item, _, _, _) = b.stored_rows(s).expect("filtered domain");
        out.lists(&self.offsets)
            .collect_typed(self.rows.len(), |i| data.at(item, self.rows[i]));
    }
}
impl<'a> Vector<'a> {
    pub fn at(&self, b: &Bound<'_, 'a>, i: usize) -> Cell<'a> {
        match self.location {
            Location::Filtered(s) => {
                let selection = self.selection.as_ref().unwrap();
                selection
                    .cached
                    .get_or_init(|| {
                        let mut out = Output::new();
                        selection.export(b, s, &mut out);
                        out
                    })
                    .at(i)
            }
            Location::Input(s) => b.direct(s, i),
            Location::Constant => self.literal.clone(),
            Location::Dates => Variable::Dynamic(Rc::new(self.dates[i].clone())).into(),
            Location::Buffer => self.output.at(i),
        }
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
            Location::Input(s) => b.column(s).map_or(Input::Rows(b, s), Input::Column),
            Location::Filtered(s) => {
                let (_, data, item, _, _, _) = b.stored_rows(s).expect("filtered domain");
                let picked = self.selection.as_ref().expect("filtered domain");
                Input::Picked(data, item, &picked.offsets, &picked.rows)
            }
        }
    }
    pub(super) fn lists<'s>(
        &'s self,
        b: &'s Bound<'_, 'a>,
        scope: Slot,
    ) -> Option<(&'s [usize], Bound<'s, 'a>)> {
        let (offsets, items) = match self.location {
            Location::Input(s) => b.lists(s)?,
            Location::Buffer => Reader::from(&self.output).lists()?,
            _ => return None,
        };
        let items = match items {
            Lent::Input(items) => b.view(*items, scope),
            Lent::Computed(items) => b.items(items, scope),
        };
        Some((offsets, items))
    }
    pub(super) fn numbers<'s>(&'s self, b: &'s Bound<'_, 'a>) -> Option<Numbers<'s>> {
        match self.location {
            Location::Filtered(_) | Location::Dates => None,
            Location::Input(s) => Numbers::column(b.column(s)?),
            Location::Constant => self.literal.number().map(Numbers::literal),
            Location::Buffer => Numbers::column(self.output.column()),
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
                _ => out.values().extend((0..b.len()).map(|i| v.at(b, i))),
            },
            Location::Filtered(s) => {
                let selected = v.selection.as_mut().unwrap();
                if let Some(cached) = selected.cached.take() {
                    *out = cached
                } else {
                    selected.export(b, s, out)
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
            if b.dense_offsets(s).is_some()
                || b.records.is_some()
                    && (0..domain.len)
                        .all(|i| !domain.active(i) || self.faults.failed(i) || b.known_record(s, i))
            {
                self.vectors[d].location = Location::Input(s);
                return;
            }
        }
        let predicate = std::mem::take(&mut self.vectors[test.index()]);
        let mut arm = self.arms.pop().unwrap_or_default();
        arm.sides.clear();
        arm.sides.resize(domain.len, None);
        domain.rows.refine(domain.len, &mut arm.rows, |i| {
            if self.faults.failed(i) {
                return false;
            }
            let v = predicate.at(b, i);
            let take = match branch.kind {
                Some(L::NullishCoalescing) => Ok(v.is_null()),
                Some(L::Or) => Kernel::boolean(&v, "JumpIfTrue").map(|v| !v),
                _ => Kernel::boolean(&v, "JumpIfFalse"),
            };
            match take {
                Ok(side) => arm.sides[i] = Some(side),
                Err(e) => self.faults.set(i, e),
            }
            arm.sides[i] == Some(true)
        });
        let taken = arm.rows.len();
        if taken > 0 {
            self.arm(b, &branch.yes, domain.len, &mut arm);
            let result = &mut self.vectors[branch.yes.result.index()];
            std::mem::swap(&mut arm.first, result);
        }
        let rows = &mut arm.rows;
        (domain.rows).refine(domain.len, rows, |i| arm.sides[i] == Some(false));
        let rest = arm.rows.len();
        if rest > 0 && !branch.no.code.is_empty() {
            self.arm(b, &branch.no, domain.len, &mut arm)
        }
        let second = branch.no.result.index();
        self.vectors[test.index()] = predicate;
        if rest == 0 && taken > 0 {
            std::mem::swap(&mut self.vectors[d], &mut arm.first)
        } else if taken == 0 && rest > 0 && branch.kind.is_none() {
            self.vectors.swap(d, second)
        } else {
            let mut output = std::mem::take(&mut self.vectors[d].output);
            output.collect_typed(domain.len, |i| match arm.sides[i] {
                _ if self.faults.failed(i) => Cell::Missing,
                Some(true) => arm.first.at(b, i),
                Some(false) => self.vectors[second].at(b, i),
                None => Cell::Missing,
            });
            self.vectors[d].output = output
        }
        for &(to, yes, no) in &branch.merges {
            let (dst, src) = Others::split(&mut self.vectors, to.index());
            dst.location = Location::Buffer;
            dst.output
                .collect_typed(domain.len, |i| match arm.sides[i] {
                    Some(true) => src.at(yes).at(b, i),
                    Some(false) => src.at(no).at(b, i),
                    None => Cell::Missing,
                })
        }
        self.arms.push(arm);
    }
    fn arm(&mut self, b: &Bound<'_, 'a>, code: &Block, len: usize, arm: &mut Arm<'a>) {
        if arm.rows.len() == len {
            return self.execute_columns(b, code, Domain::all(len));
        }
        arm.mask.resize(len, false);
        for &r in &arm.rows {
            arm.mask[r] = true
        }
        let (mask, rows) = (Some(arm.mask.as_slice()), Selection::Indices(&arm.rows));
        self.execute_columns(b, code, Domain { len, mask, rows });
        for &r in &arm.rows {
            arm.mask[r] = false
        }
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
        if let (None, true, Location::Input(s), Location::Constant) =
            (domain.mask, self.faults.is_empty(), a.location, c.location)
        {
            match (b.column(s), &c.literal) {
                (Some(Column::Text(values)), v) if v.text().is_some() => {
                    let text = v.text().expect("text literal");
                    out.extend(values[..domain.len].iter().map(|x| (*x == text) ^ negate));
                    return;
                }
                (Some(Column::Bool(values)), Cell::Bool(v)) => {
                    out.extend(values[..domain.len].iter().map(|x| (x == v) ^ negate));
                    return;
                }
                _ => {}
            }
        }
        out.extend((0..domain.len).map(|i| {
            if !domain.active(i) || self.faults.failed(i) {
                return false;
            }
            if let Some((reader, entries)) = dict {
                let id = reader.entry(b.physical(i));
                if let Some(id) = id.filter(|&id| id < entries.len()) {
                    return *self.dictionary[id].get_or_insert_with(|| {
                        Kernel::equal(&entries.at(id), &c.literal, self.timezone) ^ negate
                    });
                }
            }
            Kernel::equal(&a.at(b, i), &c.at(b, i), self.timezone) ^ negate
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
                let value = |i| self.vectors[d].at(b, i).materialize();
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
                    _ => dst.output.collect_typed(n, |i| match domain.active(i) {
                        true => from.at(b, i),
                        false => Cell::Missing,
                    }),
                }
                return;
            }
            Op::Read(slot, mode) => {
                b.check_records(*slot, *mode, domain, &mut self.faults);
                if !b.gather(*slot, domain, &mut self.vectors[d].output) {
                    self.vectors[d].location = Location::Input(*slot);
                }
                return;
            }
            Op::Not(r) => {
                let (dst, src) = Others::split(&mut self.vectors, d);
                let operand = src.at(*r);
                dst.output.booleans().extend((0..n).map(|i| {
                    if !domain.active(i) || self.faults.failed(i) {
                        return false;
                    }
                    match Kernel::boolean(&operand.at(b, i), "Not") {
                        Ok(v) => !v,
                        Err(e) => {
                            self.faults.set(i, e);
                            false
                        }
                    }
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
                if !self.linked_items(b, it, d, domain) {
                    self.reduce(b, it, d, domain)
                }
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
                        .at(b, i)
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
