use super::*;
use crate::functions::ClosureFunction as Loop;
use crate::lane::kernels::Numbers;
use crate::lexer::{ComparisonOperator as C, Operator};

#[derive(Default, Copy, Clone)]
pub(super) enum Location {
    Input(Slot),
    Filtered(Slot),
    Constant,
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
pub(super) struct Vector<'a> {
    pub location: Location,
    pub output: Output<'a>,
    literal: Cell<'a>,
    pub selection: Option<Box<SelectionBuffer<'a>>>,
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
            Location::Input(s) => b.direct(s, i).unwrap_or_default(),
            Location::Constant => self.literal.clone(),
            Location::Buffer => self.output.at(i),
        }
    }
    pub(super) fn lists<'s>(
        &'s self,
        b: &'s Bound<'_, 'a>,
        scope: Slot,
    ) -> Option<(&'s [usize], Bound<'s, 'a>)> {
        let (offsets, items) = match self.location {
            Location::Input(s) => {
                if let Some((offsets, items)) = b.list(s) {
                    let items = Bound::new(b.program, (*items).into(), scope, b.evaluation);
                    return Some((offsets, items));
                }
                b.grouped(s)?
            }
            Location::Buffer => self.output.grouped()?,
            _ => return None,
        };
        Some((offsets, b.items(items, scope)))
    }
    pub(super) fn numbers<'s>(&'s self, b: &'s Bound<'_, 'a>) -> Option<Numbers<'s>> {
        match self.location {
            Location::Filtered(_) => None,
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
            Location::Filtered(s) => {
                let selected = v.selection.as_mut().unwrap();
                if let Some(cached) = selected.cached.take() {
                    *out = cached
                } else {
                    selected.export(b, s, out)
                }
                if let Some(stats) = &mut self.stats {
                    stats.list_outputs += 1;
                }
            }
            Location::Constant => out.values().resize(b.len(), v.literal.clone()),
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
        let out = &mut arm.out;
        out.values().resize(domain.len, Cell::Missing);
        for yes in [true, false] {
            let chosen = match branch {
                Branch::If(t, f) => Some(if yes { t } else { f }),
                Branch::Short(_, rhs) => yes.then_some(rhs),
            };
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
                    Ok(v) => v == yes,
                    Err(e) => {
                        self.faults.set(i, e);
                        false
                    }
                }
            });
            if arm.rows.is_empty() {
                continue;
            }
            let result = if let Some(code) = chosen {
                if let Some(stats) = &mut self.stats {
                    stats.conditional_rows += arm.rows.len()
                }
                let all = arm.rows.len() == domain.len;
                if !all {
                    arm.mask.resize(domain.len, false);
                    for &r in &arm.rows {
                        arm.mask[r] = true
                    }
                }
                self.execute_columns(
                    b,
                    code,
                    Domain {
                        len: domain.len,
                        mask: (!all).then_some(&arm.mask),
                        rows: if all {
                            Selection::All
                        } else {
                            Selection::Indices(&arm.rows)
                        },
                    },
                );
                if !all {
                    for &r in &arm.rows {
                        arm.mask[r] = false
                    }
                }
                &self.vectors[code.result.index()]
            } else {
                &predicate
            };
            for &i in &arm.rows {
                if !self.faults.failed(i) {
                    out.replace(i, result.at(b, i))
                }
            }
        }
        self.vectors[test.index()] = predicate;
        self.vectors[d]
            .output
            .collect_typed(domain.len, |i| out.at(i));
        self.arms.push(arm);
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
                b.dictionary(s).filter(|(_, v, _, _)| v.len() <= domain.len)
            }
            _ => None,
        };
        if let Some((_, values, _, _)) = dict {
            self.dictionary.clear();
            self.dictionary.resize(values.len(), None)
        }
        if let Some(stats) = &mut self.stats {
            stats.predicates += 1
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
            if let Some((indices, values, outer, inner)) = dict {
                if let Some(&id) = inner
                    .index(i)
                    .and_then(|r| outer.index(r))
                    .and_then(|p| indices.get(p))
                    .filter(|&&id| id < values.len())
                {
                    return *self.dictionary[id].get_or_insert_with(|| {
                        if let Some(stats) = &mut self.stats {
                            stats.dictionary_tests += 1
                        }
                        Kernel::equal(&values.at(id), &c.literal) ^ negate
                    });
                }
            }
            Kernel::equal(&a.at(b, i), &c.at(b, i)) ^ negate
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
                    self.vectors[d].literal = value.as_ref().clone().into();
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
                    if let Some(stats) = &mut self.stats {
                        stats.local_writes += 1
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
                Op::Read(slot, mode) if b.addressed(*slot) => {
                    b.check_records(*slot, *mode, domain, &mut self.faults);
                    if !b.gather(*slot, &mut self.vectors[d].output) {
                        self.vectors[d].location = Location::Input(*slot);
                    }
                    continue;
                }
                Op::Read(slot, mode)
                    if b.project(
                        *slot,
                        *mode,
                        &mut self.vectors[d].output,
                        &mut self.faults,
                        domain,
                        &mut self.prefixes,
                    ) =>
                {
                    continue;
                }
                Op::Not(r) => {
                    let (dst, src) = self.vectors.split_at_mut(d + 1);
                    let operand = &src[r.index() - d - 1];
                    if let Some(stats) = &mut self.stats {
                        stats.predicates += 1
                    }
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
                        if Numbers::run(*kind, a, c, domain, &mut dst[d].output, &mut self.faults) {
                            if let Some(stats) = &mut self.stats {
                                stats.numeric += 1
                            }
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
                Op::Iterate(it)
                    if it.independent
                        && matches!(it.kind, Loop::Filter | Loop::Map | Loop::Count) =>
                {
                    if self.linked_items(b, it, d, domain) {
                        continue;
                    }
                    self.reduce(b, it, d, domain);
                    continue;
                }
                Op::Call(call, args) if call.aggregate() => {
                    let (out, src) = self.vectors.split_at_mut(d + 1);
                    let input = &src[args[0].index() - d - 1];
                    out[d].output.collect_numeric(n, |i| {
                        if !domain.active(i) || self.faults.failed(i) {
                            return Cell::Missing;
                        }
                        let result = if let Location::Filtered(s) = input.location {
                            let (_, data, item, _, _, _) = b.stored_rows(s).unwrap();
                            let picked = input.selection.as_ref().unwrap();
                            let rows = &picked.rows[picked.offsets[i]..picked.offsets[i + 1]];
                            call.fold(rows.len(), |j| data.observe(item, rows[j]))
                        } else {
                            let v = match input.location {
                                Location::Input(s) => b.observe(s, i),
                                _ => input.at(b, i),
                            };
                            if let Some(n) = v.list_len() {
                                call.fold(n, |j| v.element(j))
                            } else {
                                let cell = input.at(b, i);
                                return call
                                    .invoke(
                                        args,
                                        |_| &cell,
                                        b.evaluation.or(self.implicit.as_ref()),
                                    )
                                    .unwrap_or_else(|e| {
                                        self.faults.set(i, e);
                                        Cell::Missing
                                    });
                            }
                        };
                        if let Some(stats) = &mut self.stats {
                            stats.borrowed_aggregates += 1
                        }
                        result.unwrap_or_else(|e| {
                            self.faults.set(i, e);
                            Cell::Missing
                        })
                    });
                    continue;
                }
                Op::Call(call, args) if call.length() => {
                    let (out, src) = self.vectors.split_at_mut(d + 1);
                    let v = &src[args[0].index() - d - 1];
                    let lengths = match v.location {
                        Location::Filtered(_) => {
                            Some(v.selection.as_ref().unwrap().offsets.as_slice())
                        }
                        Location::Input(s) => b.dense_offsets(s),
                        _ => None,
                    };
                    if let Some(offsets) = lengths {
                        out[d].output.integers().extend((0..n).map(|i| {
                            if !domain.active(i) || self.faults.failed(i) {
                                return 0;
                            }
                            let r = if matches!(v.location, Location::Filtered(_)) {
                                i
                            } else {
                                b.physical(i)
                            };
                            (offsets[r + 1] - offsets[r]) as i64
                        }));
                        continue;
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
                    if !domain.active(i) || self.faults.failed(i) {
                        return Cell::Missing;
                    }
                    if let Some(stats) = &mut self.stats {
                        stats.scalar_cells += 1
                    }
                    Kernel::binary(kind, &a.at(b, i), &c.at(b, i)).unwrap_or_else(|e| {
                        self.faults.set(i, e);
                        Cell::Missing
                    })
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
            let values = output.values();
            values.reserve(n);
            for i in 0..n {
                if !domain.active(i) || self.faults.failed(i) {
                    values.push(Cell::Missing);
                    continue;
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
                        values.push(v);
                        continue;
                    }
                }
                if matches!(
                    inst.op,
                    Op::Read(..) | Op::Branch(..) | Op::Iterate(_) | Op::Array(_) | Op::Object(_)
                ) {
                    self.row.reset(b, i);
                }
                inst.op
                    .operands(|r| self.cells[r.index()] = self.vectors[r.index()].at(b, i));
                if let Some(stats) = &mut self.stats {
                    stats.scalar_cells += 1
                }
                match self.scalar(b, &inst.op) {
                    Ok(v) => values.push(v),
                    Err(e) => {
                        self.faults.set(i, e);
                        values.push(Cell::Missing)
                    }
                }
            }
            self.vectors[d].output = output;
        }
    }
}
