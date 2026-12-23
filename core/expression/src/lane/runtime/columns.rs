use super::*;
use crate::lane::builtins::{Input, Lane};
use crate::lane::kernels::Numbers;
use crate::lane::{Lent, Reader};
use crate::lexer::{ComparisonOperator as C, Operator};
use crate::vm::VmDate;
use rust_decimal::prelude::ToPrimitive;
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

impl Op {
    fn operands(&self, mut visit: impl FnMut(Reg)) {
        match self {
            Self::Read(..) | Self::Literal(_) | Self::PointerError => {}
            Self::Neg(a)
            | Self::Not(a)
            | Self::Branch(a, _)
            | Self::LastIndex(a)
            | Self::Within(a, ..) => visit(*a),
            Self::Binary(_, a, b) | Self::Fetch(a, b) | Self::Interval(_, _, a, b) => {
                visit(*a);
                visit(*b)
            }
            Self::Slice(a, b, c) => {
                visit(*a);
                visit(*b);
                visit(*c)
            }
            Self::Array(args) | Self::Join(args) | Self::Call(_, args) | Self::Fold(_, args) => {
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
        if let (Branch::Short(L::NullishCoalescing, _), Location::Input(s)) =
            (branch, self.vectors[test.index()].location)
        {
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
            let take = match branch {
                Branch::Short(L::NullishCoalescing, _) => Ok(v.is_null()),
                Branch::Short(L::Or, _) => Kernel::boolean(&v, "JumpIfTrue").map(|v| !v),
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
            let yes = match branch {
                Branch::If(yes, _) | Branch::Short(_, yes) => yes,
            };
            self.arm(b, yes, domain.len, &mut arm);
            std::mem::swap(&mut arm.first, &mut self.vectors[yes.result.index()]);
        }
        let rows = &mut arm.rows;
        (domain.rows).refine(domain.len, rows, |i| arm.sides[i] == Some(false));
        let rest = arm.rows.len();
        let second = match branch {
            Branch::If(_, no) => {
                if rest > 0 {
                    self.arm(b, no, domain.len, &mut arm)
                }
                no.result.index()
            }
            Branch::Short(..) => test.index(),
        };
        self.vectors[test.index()] = predicate;
        if rest == 0 && taken > 0 {
            std::mem::swap(&mut self.vectors[d], &mut arm.first)
        } else if taken == 0 && rest > 0 && matches!(branch, Branch::If(..)) {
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
        self.arms.push(arm);
    }
    fn arm(&mut self, b: &Bound<'_, 'a>, code: &Block, len: usize, arm: &mut Arm<'a>) {
        if arm.rows.len() == len {
            let (mask, rows) = (None, Selection::All);
            return self.execute_columns(b, code, Domain { len, mask, rows });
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
        let (dst, src) = self.vectors.split_at_mut(d + 1);
        let mut a = &src[left.index() - d - 1];
        let mut c = &src[right.index() - d - 1];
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
        let out = dst[d].output.booleans();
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
        self.execute_columns(
            b,
            block,
            Domain {
                len: b.len(),
                mask: None,
                rows: Selection::All,
            },
        )
    }
    fn execute_columns(&mut self, b: &Bound<'_, 'a>, block: &Block, domain: Domain) {
        let n = b.len();
        for inst in &block.code {
            let d = inst.dst.index();
            self.vectors[d].location = Location::Buffer;
            match &inst.op {
                Op::Literal(value) => {
                    self.vectors[d].location = Location::Constant;
                    self.vectors[d].literal = value.cell();
                    continue;
                }
                Op::BeginAssignments(_) => continue,
                Op::Store(slot, r) => {
                    for i in 0..n {
                        if !self.faults.failed(i) && !b.record(i) {
                            self.faults.set(
                                i,
                                Kernel::error(
                                    "AssignedObjectStep",
                                    "Failed to mutate existing env",
                                ),
                            )
                        }
                    }
                    let entry = &mut self.locals[slot.index()];
                    entry.0 = true;
                    std::mem::swap(&mut entry.1, &mut self.vectors[r.index()]);
                    continue;
                }
                Op::EndAssignments(Some(r)) => {
                    self.vectors.swap(d, r.index());
                    continue;
                }
                Op::Read(slot, mode)
                    if b.program.locals
                        && *mode != Lookup::Original
                        && self.locals[slot.index()].0 =>
                {
                    let local = &self.locals[slot.index()].1;
                    self.vectors[d].output.collect_typed(n, |i| local.at(b, i));
                    continue;
                }
                Op::Read(slot, mode) => {
                    b.check_records(*slot, *mode, domain, &mut self.faults);
                    if !b.gather(*slot, domain, &mut self.vectors[d].output) {
                        self.vectors[d].location = Location::Input(*slot);
                    }
                    continue;
                }
                Op::Not(r) => {
                    let (dst, src) = self.vectors.split_at_mut(d + 1);
                    let operand = &src[r.index() - d - 1];
                    dst[d].output.booleans().extend((0..n).map(|i| {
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
                    continue;
                }
                Op::Binary(kind, x, y) => {
                    let (dst, src) = self.vectors.split_at_mut(d + 1);
                    let nums = |r: Reg| src[r.index() - d - 1].numbers(b);
                    if let (Some(a), Some(c)) = (nums(*x), nums(*y)) {
                        if Numbers::run(
                            *kind,
                            a,
                            c,
                            self.timezone,
                            domain,
                            &mut dst[d].output,
                            &mut self.faults,
                        ) {
                            continue;
                        }
                    }
                    if let Operator::Comparison(op @ (C::Equal | C::NotEqual)) = kind {
                        self.equality(b, d, *x, *y, *op == C::NotEqual, domain);
                        continue;
                    }
                }
                Op::Branch(r, branch) => {
                    self.conditional(b, *r, branch, d, domain);
                    continue;
                }
                Op::Iterate(it) if it.independent => {
                    if self.linked_items(b, it, d, domain) {
                        continue;
                    }
                    self.reduce(b, it, d, domain);
                    continue;
                }
                Op::Call(call, args) | Op::Fold(call, args)
                    if b.records.is_none() || !call.keys() && !call.is_type() =>
                {
                    let mut out = std::mem::take(&mut self.vectors[d]);
                    {
                        let inputs: SmallVec<[Input; 4]> = args
                            .iter()
                            .map(|r| self.vectors[r.index()].input(b))
                            .collect();
                        let spread = [Input::Spread(&inputs)];
                        let inputs = match &inst.op {
                            Op::Fold(..) => &spread[..],
                            _ => &inputs[..],
                        };
                        let env = call.env(b.evaluation.or(self.implicit.as_ref()), &self.scratch);
                        call.batch(inputs, &env, domain, &mut self.faults, &mut out);
                    }
                    self.vectors[d] = out;
                    continue;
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
                    if !domain.active(i) || self.faults.failed(i) {
                        return Cell::Missing;
                    }
                    if let Some(stats) = &mut self.stats {
                        stats.scalar_cells += 1
                    }
                    Kernel::binary(kind, &a.at(b, i), &c.at(b, i), self.timezone).unwrap_or_else(
                        |e| {
                            self.faults.set(i, e);
                            Cell::Missing
                        },
                    )
                });
                self.vectors[d].output = output;
                continue;
            }
            // A known record can pass through ?? without losing its binding.
            // A subsequent shape query need not read its contents.
            let mut type_query = false;
            let projection = if b.records.is_some() {
                match &inst.op {
                    Op::Fetch(base, key) => Some((*base, Some(*key))),
                    Op::Call(call, args) if call.keys() || call.is_type() => {
                        type_query = call.is_type();
                        Some((args[0], None))
                    }
                    _ => None,
                }
                .and_then(|(base, key)| {
                    match self.vectors[base.index()].location {
                        Location::Input(slot) => Some((slot, key)),
                        _ => None,
                    }
                })
            } else {
                None
            };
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
                if let Op::Fetch(list, key) = &inst.op {
                    let list = &self.vectors[list.index()];
                    let key = self.vectors[key.index()].at(b, i);
                    let at = key.number().and_then(|n| n.to_usize());
                    if let (Location::Input(s), Some(at)) = (list.location, at) {
                        if let Some(v) = b.element(s, i, at) {
                            return v;
                        }
                    }
                    if let Some(stats) = &mut self.stats {
                        stats.scalar_cells += 1
                    }
                    return Kernel::fetch(&list.at(b, i), &key).unwrap_or_else(|e| {
                        self.faults.set(i, e);
                        Cell::Missing
                    });
                }
                if matches!(
                    inst.op,
                    Op::Branch(..) | Op::Iterate(_) | Op::Array(_) | Op::Object(_)
                ) {
                    self.row.reset(i);
                }
                inst.op
                    .operands(|r| self.cells[r.index()] = self.vectors[r.index()].at(b, i));
                if let Some(stats) = &mut self.stats {
                    stats.scalar_cells += 1
                }
                match self.scalar(b, &inst.op) {
                    Ok(v) => v,
                    Err(e) => {
                        self.faults.set(i, e);
                        Cell::Missing
                    }
                }
            });
            self.vectors[d].output = output;
        }
    }
}
