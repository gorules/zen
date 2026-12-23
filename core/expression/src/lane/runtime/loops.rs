use super::columns::{Location, Others};
use super::*;
use crate::functions::ClosureFunction as Loop;
use crate::lane::{builtins::Sum, compiler::Iteration};
use crate::vm::interval::VmInterval;

impl<'a> Runner<'a> {
    fn begin(value: Cell<'a>) -> Result<Cell<'a>> {
        if let Cell::Dynamic(d) = &value {
            if let Some(interval) = d.as_any().downcast_ref::<VmInterval>() {
                return Ok(Variable::from_array(
                    interval
                        .to_array()
                        .ok_or_else(|| Kernel::unsupported("Begin"))?,
                )
                .into());
            }
        }
        Ok(value)
    }

    /// Rebase the closure on the child slots. Filtering changes only the
    /// selection, so a subsequent map, sum or length sees the same buffers.
    pub(super) fn linked_items(
        &mut self,
        b: &Bound<'_, 'a>,
        it: &Iteration,
        dst: usize,
        domain: Domain,
    ) -> bool {
        let input = it.input.index();
        let (Location::Input(s) | Location::Filtered(s)) = self.vectors[input].location else {
            return false;
        };
        let Some((offsets, child, item, map, selection, exceptions)) = b.stored_rows(s) else {
            return false;
        };
        // A list among the rows, such as an interval, has no stored items.
        if exceptions.iter().any(|(_, v)| !v.is_null()) {
            return false;
        }
        // The target of this lexical scope is determined by the two layouts
        // and the item address.
        let mapping = match self.projected.take() {
            Some((scope, prior, mapping))
                if scope == it.scope
                    && prior == item
                    && mapping.connects(b.program.slots(), child.layout()) =>
            {
                mapping
            }
            _ => match map.project_scope(b.program.slots(), child.layout(), it.scope, item) {
                Some(m) => m,
                None => return false,
            },
        };
        let source = &mut self.vectors[input];
        let filtered = matches!(source.location, Location::Filtered(_));
        let whole = domain.mask.is_none() && self.faults.is_empty();
        let picked = source.selection.take().filter(|_| filtered);
        let mut rows = std::mem::take(&mut self.positions);
        let mut selected = std::mem::take(&mut self.offsets);
        let (offsets, chosen) = match &picked {
            Some(picked) if whole => (&picked.offsets[..], Selection::Indices(&picked.rows)),
            None if whole
                && matches!(selection, Selection::All)
                && offsets.last() == Some(&child.len()) =>
            {
                (offsets, Selection::All)
            }
            _ => {
                rows.clear();
                selected.clear();
                selected.push(0);
                for i in 0..b.len() {
                    if domain.active(i) && !self.faults.failed(i) {
                        if let Some(picked) = &picked {
                            rows.extend_from_slice(
                                &picked.rows[picked.offsets[i]..picked.offsets[i + 1]],
                            )
                        } else {
                            let r = selection.index(i).expect("logical parent");
                            rows.extend(offsets[r]..offsets[r + 1])
                        }
                    }
                    selected.push(rows.len())
                }
                (&selected[..], Selection::Indices(&rows))
            }
        };
        let mut items = b.program.link(&mapping, child);
        items.root = it.scope;
        items.evaluation = b.evaluation;
        if let Selection::Indices(rows) = chosen {
            items = items.select(rows)
        }
        self.items(
            b,
            items.within(b, offsets),
            it,
            offsets,
            dst,
            Some((s, chosen)),
        );
        self.positions = rows;
        self.offsets = selected;
        self.vectors[input].selection = picked;
        self.projected = Some((it.scope, item, mapping));
        // Parents without a list contribute no item positions.
        if !exceptions.is_empty() && matches!(self.vectors[input].location, Location::Input(_)) {
            for row in (0..b.len()).filter(|&row| domain.active(row)) {
                let r = selection.index(row).expect("logical parent");
                if exceptions.binary_search_by_key(&r, |v| v.0).is_ok() {
                    self.faults.set(row, Kernel::unsupported("Begin"))
                }
            }
        }
        true
    }

    /// Borrow contiguous lists directly. For record batches gather only the
    /// item handles, in logical order, into reusable scratch.
    pub(super) fn reduce(&mut self, b: &Bound<'_, 'a>, it: &Iteration, dst: usize, domain: Domain) {
        let index = it.input.index();
        let source = std::mem::take(&mut self.vectors[index]);
        let borrowed = domain.mask.is_none() && self.faults.is_empty();
        if let Some((offsets, items)) = borrowed.then(|| source.lists(b, it.scope)).flatten() {
            self.items(b, items.within(b, offsets), it, offsets, dst, None)
        } else {
            let mut rows = std::mem::take(&mut self.items);
            let mut offsets = std::mem::take(&mut self.offsets);
            let values = rows.values();
            offsets.clear();
            offsets.push(0);
            for i in 0..b.len() {
                if domain.active(i) && !self.faults.failed(i) {
                    match Self::begin(source.at(b, i)) {
                        Ok(list) if list.spread(values) => {}
                        Ok(_) => self.faults.set(i, Kernel::unsupported("Begin")),
                        Err(e) => self.faults.set(i, e),
                    }
                }
                offsets.push(values.len());
            }
            self.items(
                b,
                b.items(&rows, it.scope).within(b, &offsets),
                it,
                &offsets,
                dst,
                None,
            );
            self.items = rows;
            self.offsets = offsets;
        }
        self.vectors[index] = source;
    }

    /// Run the items and reduce their results to one value per row.
    fn items(
        &mut self,
        b: &Bound<'_, 'a>,
        items: Bound<'_, 'a>,
        it: &Iteration,
        offsets: &[usize],
        dst: usize,
        source: Option<(Slot, Selection<'_>)>,
    ) {
        let noted = self.notes.as_ref().map_or(0, Vec::len);
        for carry in &it.carries {
            let (dst, src) = Others::split(&mut self.vectors, carry.after.index());
            let before = src.at(carry.before);
            dst.location = Location::Buffer;
            dst.output.collect_typed(b.len(), |i| before.at(b, i));
        }
        let mut faults = self.apart(|vm| match it.in_turn {
            true => vm.rounds(b, &items, it, offsets),
            false => vm.frame(b, &items, it, offsets),
        });
        self.faults.adopt(&mut faults);
        let stops = self.reduce_children(&items, it, offsets, dst, source, &faults);
        let ends = stops.as_deref().unwrap_or(&offsets[1..]);
        if !it.in_turn {
            self.carry(b, &items, it, offsets, ends)
        }
        if let Some(notes) = self.notes.as_mut().filter(|notes| notes.len() > noted) {
            let parents = Column::parents(offsets, 0..);
            let mut at = 0;
            notes.retain_mut(|(_, i, _)| {
                at += 1;
                if at <= noted {
                    return true;
                }
                let item = std::mem::replace(i, parents[*i]);
                item < ends[*i]
            })
        }
        self.children = faults
    }
    /// Run with faults of its own, which count other rows.
    fn apart(&mut self, run: impl FnOnce(&mut Self)) -> Faults {
        let mut faults = std::mem::take(&mut self.children);
        faults.clear();
        std::mem::swap(&mut faults, &mut self.faults);
        run(self);
        std::mem::replace(&mut self.faults, faults)
    }
    fn frame(
        &mut self,
        b: &Bound<'_, 'a>,
        items: &Bound<'_, 'a>,
        it: &Iteration,
        offsets: &[usize],
    ) {
        if !it.lifts.is_empty() {
            let parents = Column::parents(offsets, 0..);
            for (inner, outer) in &it.lifts {
                let (dst, src) = Others::split(&mut self.vectors, inner.index());
                let outer = src.at(*outer);
                dst.location = Location::Buffer;
                dst.output
                    .collect_typed(parents.len(), |i| outer.at(b, parents[i]))
            }
        }
        self.columns(items, &it.body)
    }
    /// What the last item of each row leaves behind.
    fn carry(
        &mut self,
        b: &Bound<'_, 'a>,
        items: &Bound<'_, 'a>,
        it: &Iteration,
        starts: &[usize],
        ends: &[usize],
    ) {
        for carry in &it.carries {
            let (dst, src) = Others::split(&mut self.vectors, carry.after.index());
            let end = src.at(carry.end);
            self.spare.collect_typed(ends.len(), |r| match ends[r] {
                last if last > starts[r] => end.at(items, last - 1),
                _ => dst.at(b, r),
            });
            std::mem::swap(&mut self.spare, &mut dst.output)
        }
    }
    /// Items that read what earlier items of their row wrote, or that draw
    /// after them, run one position at a time over all rows.
    fn rounds(
        &mut self,
        b: &Bound<'_, 'a>,
        items: &Bound<'_, 'a>,
        it: &Iteration,
        offsets: &[usize],
    ) {
        let mut results = vec![Cell::Missing; items.len()];
        let mut rows: Vec<usize> = (0..b.len()).collect();
        let (mut handles, mut starts) = (Output::new(), vec![]);
        let result = it.body.result.index();
        for k in 0.. {
            rows.retain(|&r| offsets[r] + k < offsets[r + 1]);
            if rows.is_empty() {
                break;
            }
            let picked = rows.iter().map(|&r| items.direct(it.scope, offsets[r] + k));
            handles.values().extend(picked);
            starts.clear();
            starts.push(0);
            for r in 0..b.len() {
                let at = starts[r];
                starts.push(at + usize::from(rows.get(at) == Some(&r)))
            }
            let frame = b.items(&handles, it.scope).within(b, &starts);
            let noted = self.notes.as_ref().map_or(0, Vec::len);
            let mut faults = self.apart(|vm| vm.frame(b, &frame, it, &starts));
            for (_, i, _) in self.notes.iter_mut().flatten().skip(noted) {
                *i = offsets[rows[*i]] + k
            }
            self.carry(b, &frame, it, &starts, &starts[1..]);
            self.faults.adopt(&mut faults);
            let mut at = 0..;
            rows.retain(|&r| {
                let (i, at) = (offsets[r] + k, at.next().expect("a row"));
                if faults.failed(at) {
                    self.faults.record(i, faults.rows[at]);
                    return false;
                }
                results[i] = self.vectors[result].at(&frame, at);
                it.kind
                    .stop()
                    .is_none_or(|stop| !matches!(results[i], Cell::Bool(v) if v == stop))
            });
            self.children = faults
        }
        let dst = &mut self.vectors[result];
        dst.location = Location::Buffer;
        dst.output
            .collect_typed(results.len(), |i| std::mem::take(&mut results[i]))
    }

    /// Returns where each row stopped, if some items may not count.
    fn reduce_children(
        &mut self,
        items: &Bound<'_, 'a>,
        it: &Iteration,
        offsets: &[usize],
        dst: usize,
        source: Option<(Slot, Selection<'_>)>,
        faults: &Faults,
    ) -> Option<Vec<usize>> {
        if matches!(it.kind, Loop::Map | Loop::FlatMap) && !it.sum {
            let mut output = std::mem::take(&mut self.vectors[dst].output);
            let child = output.lists(offsets);
            self.export(items, it.body.result, child);
            child.resolve_missing();
            if it.kind == Loop::FlatMap {
                output.flatten()
            }
            if !faults.is_empty() {
                for (row, range) in offsets.windows(2).enumerate() {
                    if let Some(i) = (range[0]..range[1]).find(|&i| faults.failed(i)) {
                        self.faults.record(row, faults.rows[i]);
                    }
                }
            }
            self.vectors[dst].output = output;
            return None;
        }
        let (target, src) = Others::split(&mut self.vectors, dst);
        let results = src.at(it.body.result);
        let totals = &mut target.output;
        let n = offsets.len() - 1;
        if !it.sum {
            let filter = it.kind == Loop::Filter;
            let stop = it.kind.stop();
            let context = match it.kind {
                Loop::Some => "JumpIfTrue",
                Loop::None => "Not",
                _ => "JumpIfFalse",
            };
            let selection = target.selection.get_or_insert_with(Default::default);
            selection.cached.take();
            selection.rows.clear();
            selection.offsets.clear();
            selection.offsets.push(0);
            let indices = source.map_or(Selection::All, |(_, idx)| idx);
            let mut counts = Vec::with_capacity(n);
            let mut ends = offsets[1..].to_vec();
            for row in 0..n {
                let mut count = 0i64;
                for i in offsets[row]..offsets[row + 1] {
                    if faults.failed(i) {
                        self.faults.record(row, faults.rows[i]);
                        break;
                    }
                    match Kernel::boolean(&results.at(items, i), context) {
                        Ok(v) => {
                            count += i64::from(v == stop.unwrap_or(true));
                            if filter && v {
                                selection.rows.push(indices.index(i).unwrap())
                            }
                            if stop == Some(v) {
                                ends[row] = i + 1;
                                break;
                            }
                        }
                        Err(e) => {
                            self.faults.set(row, e);
                            break;
                        }
                    }
                }
                counts.push(count);
                selection.offsets.push(selection.rows.len())
            }
            match (it.kind, source) {
                (Loop::Count, _) => totals.integers().append(&mut counts),
                (Loop::Filter, Some((s, _))) => target.location = Location::Filtered(s),
                (Loop::Filter, None) => totals
                    .lists(&selection.offsets)
                    .collect_typed(selection.rows.len(), |i| {
                        items.direct(it.scope, selection.rows[i])
                    }),
                (kind, _) => totals.booleans().extend(counts.iter().map(|&n| match kind {
                    Loop::Some => n > 0,
                    Loop::One => n == 1,
                    _ => n == 0,
                })),
            }
            return Some(ends);
        }
        let mut sum = |row: usize| {
            let mut sum = Sum::default();
            for i in offsets[row]..offsets[row + 1] {
                if faults.failed(i) {
                    self.faults.record(row, faults.rows[i]);
                    return Cell::Missing;
                }
                sum.add(&results.at(items, i));
            }
            sum.finish().unwrap_or_else(|err| {
                self.faults.set(row, err);
                Cell::Missing
            })
        };
        match results.numbers(items) {
            Some(crate::lane::kernels::Numbers::Integers(values)) if faults.is_empty() => {
                totals.collect_integers(n, |row| {
                    values[offsets[row]..offsets[row + 1]]
                        .iter()
                        .copied()
                        .try_fold(0i64, i64::checked_add)
                        .ok_or_else(|| sum(row))
                });
            }
            _ => totals.collect_numeric(n, &mut sum),
        }
        None
    }
}
