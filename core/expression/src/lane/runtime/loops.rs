use super::columns::{Kept, Location, Others};
use super::*;
use crate::functions::ClosureFunction as Loop;
use crate::lane::{builtins::Sum, compiler::Iteration, kernels::Numbers, Reader};
use crate::vm::interval::VmInterval;
use std::ops::Range;

/// Buffers of one loop, handed on from loop to loop.
#[derive(Default)]
pub(super) struct Run<'a> {
    offsets: Vec<usize>,
    picks: Vec<usize>,
    /// Items of rows which hold their lists as values of their own.
    items: Output<'a>,
    /// Where each row stopped.
    ends: Vec<usize>,
    counts: Vec<i64>,
}

/// The items of a loop, the offsets of each row among them, and what a filter
/// has to keep to name some of them.
struct Items<'v, 'p, 'a> {
    bound: &'v Bound<'p, 'a>,
    offsets: &'v [usize],
    source: Option<(Kept<'a>, Selection<'v>)>,
}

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

    /// Run a closure on the items of all rows at once. Lists of a column only
    /// have their rows and items narrowed. Lists which rows hold as values of
    /// their own are gathered.
    pub(super) fn iterate(
        &mut self,
        b: &Bound<'_, 'a>,
        it: &Iteration,
        dst: usize,
        domain: Domain,
    ) {
        let index = it.input.index();
        let source = std::mem::take(&mut self.vectors[index]);
        let mut run = self.runs.pop().unwrap_or_default();
        let whole = domain.mask.is_none() && self.faults.is_empty();
        run.offsets.clear();
        run.offsets.push(0);
        if let Some(lists) = source.lists(b).filter(|lists| lists.regular()) {
            let (offsets, picks) = if let Some(offsets) = lists.whole(b.len()).filter(|_| whole) {
                for row in lists.missing() {
                    self.faults.set(row, Kernel::unsupported("Begin"))
                }
                (offsets, lists.picks())
            } else {
                run.picks.clear();
                for row in 0..b.len() {
                    if domain.active(row) && !self.faults.failed(row) {
                        match (lists.range(row), lists.picks()) {
                            (Some(range), Selection::All) => run.picks.extend(range),
                            (Some(range), Selection::Indices(picks)) => {
                                run.picks.extend_from_slice(&picks[range])
                            }
                            (None, _) => self.faults.set(row, Kernel::unsupported("Begin")),
                        }
                    }
                    run.offsets.push(run.picks.len())
                }
                (&run.offsets[..], Selection::Indices(&run.picks))
            };
            let items = b.items(lists.items().reader(), picks, it.scope);
            let items = Items {
                bound: &items.within(b, offsets),
                offsets,
                source: Some((source.keep(lists.items()), picks)),
            };
            self.reduce(b, items, it, dst, &mut run.ends, &mut run.counts)
        } else {
            let values = run.items.values();
            for row in 0..b.len() {
                if domain.active(row) && !self.faults.failed(row) {
                    match Self::begin(source.cell(b, row)) {
                        Ok(list) if list.spread(values) => {}
                        Ok(_) => self.faults.set(row, Kernel::unsupported("Begin")),
                        Err(e) => self.faults.set(row, e),
                    }
                }
                run.offsets.push(values.len());
            }
            let items = b.items(Reader::from(&run.items), Selection::All, it.scope);
            let items = Items {
                bound: &items.within(b, &run.offsets),
                offsets: &run.offsets,
                source: None,
            };
            self.reduce(b, items, it, dst, &mut run.ends, &mut run.counts)
        }
        self.runs.push(run);
        self.vectors[index] = source;
    }

    /// Run the items and reduce their results to one value per row.
    fn reduce(
        &mut self,
        b: &Bound<'_, 'a>,
        items: Items<'_, '_, 'a>,
        it: &Iteration,
        dst: usize,
        ends: &mut Vec<usize>,
        counts: &mut Vec<i64>,
    ) {
        let (bound, offsets) = (items.bound, items.offsets);
        let noted = self.notes.as_ref().map_or(0, Vec::len);
        for carry in &it.carries {
            let (dst, src) = Others::split(&mut self.vectors, carry.after.index());
            dst.location = Location::Buffer;
            src.at(carry.before).take(b, 0..b.len(), &mut dst.output)
        }
        let mut faults = self.apart(|vm| match it.in_turn {
            true => vm.rounds(b, bound, it, offsets),
            false => vm.frame(b, bound, it, offsets),
        });
        self.faults.adopt(&mut faults);
        ends.clear();
        match it.kind {
            _ if it.sum => self.sums(bound, it, offsets, dst, &faults),
            Loop::Map | Loop::FlatMap => self.collect(bound, it, offsets, dst, &faults),
            _ => self.test(items, it, dst, &faults, ends, counts),
        }
        let ends = if ends.is_empty() { &offsets[1..] } else { ends };
        if !it.in_turn {
            self.carry(b, bound, it, offsets, ends)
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
                dst.location = Location::Buffer;
                let parents = parents.iter().copied();
                src.at(*outer).take(b, parents, &mut dst.output)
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
                last if last > starts[r] => end.cell(items, last - 1),
                _ => dst.cell(b, r),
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
        let (mut picks, mut starts) = (vec![], vec![]);
        let result = it.body.result.index();
        for k in 0.. {
            rows.retain(|&r| offsets[r] + k < offsets[r + 1]);
            if rows.is_empty() {
                break;
            }
            picks.clear();
            picks.extend(rows.iter().map(|&r| items.physical(offsets[r] + k)));
            starts.clear();
            starts.push(0);
            for r in 0..b.len() {
                let at = starts[r];
                starts.push(at + usize::from(rows.get(at) == Some(&r)))
            }
            let frame = items.picked(&picks).within(b, &starts);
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
                results[i] = self.vectors[result].cell(&frame, at);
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

    fn collect(
        &mut self,
        items: &Bound<'_, 'a>,
        it: &Iteration,
        offsets: &[usize],
        dst: usize,
        faults: &Faults,
    ) {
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
        self.vectors[dst].output = output
    }

    /// Reduce the conditions of the items, up to the one which decides a row.
    fn test(
        &mut self,
        items: Items<'_, '_, 'a>,
        it: &Iteration,
        dst: usize,
        faults: &Faults,
        ends: &mut Vec<usize>,
        counts: &mut Vec<i64>,
    ) {
        let Items {
            bound,
            offsets,
            source,
        } = items;
        let (target, src) = Others::split(&mut self.vectors, dst);
        let op = match it.kind {
            Loop::Some => "JumpIfTrue",
            Loop::None => "Not",
            _ => "JumpIfFalse",
        };
        let stop = it.kind.stop();
        let kept = target.selection.get_or_insert_with(Default::default);
        kept.clear();
        counts.clear();
        let picks = source.as_ref().map_or(Selection::All, |(_, picks)| *picks);
        let mut keep = |i: usize| {
            if it.kind == Loop::Filter {
                kept.rows.push(picks.index(i).expect("an item"))
            }
        };
        let flags = src.at(it.body.result).flags(bound);
        for (row, range) in offsets.windows(2).enumerate() {
            let items = range[0]..range[1];
            let (count, end) = match flags {
                Flags::Dense(flags) if faults.is_empty() => {
                    Self::tally(items, stop, |i| Some(flags[i]), &mut keep)
                }
                _ => {
                    let test = |i| {
                        if faults.failed(i) {
                            self.faults.record(row, faults.rows[i]);
                            return None;
                        }
                        let flag = flags.test(i, op);
                        flag.map_err(|e| self.faults.set(row, e)).ok()
                    };
                    Self::tally(items, stop, test, &mut keep)
                }
            };
            counts.push(count);
            ends.push(end)
        }
        let totals = &mut target.output;
        let mut total = 0;
        kept.offsets.extend(counts.iter().map(|&n| {
            total += n as usize;
            total
        }));
        match (it.kind, source) {
            (Loop::Count, _) => totals.integers().extend_from_slice(counts),
            (Loop::Filter, Some((source, _))) => {
                kept.items = source;
                target.location = Location::Filtered
            }
            (Loop::Filter, None) => totals
                .lists(&kept.offsets)
                .collect_typed(kept.rows.len(), |i| bound.direct(it.scope, kept.rows[i])),
            (kind, _) => totals.booleans().extend(counts.iter().map(|&n| match kind {
                Loop::Some => n > 0,
                Loop::One => n == 1,
                _ => n == 0,
            })),
        }
    }
    /// Count the items which hold, or the one which stops the row, and say
    /// where it ended. An item without an answer ends it too.
    #[inline(always)]
    fn tally(
        items: Range<usize>,
        stop: Option<bool>,
        mut test: impl FnMut(usize) -> Option<bool>,
        mut keep: impl FnMut(usize),
    ) -> (i64, usize) {
        let end = items.end;
        let mut count = 0;
        for i in items {
            let Some(flag) = test(i) else {
                return (count, end);
            };
            count += i64::from(flag == stop.unwrap_or(true));
            if flag {
                keep(i)
            }
            if stop == Some(flag) {
                return (count, i + 1);
            }
        }
        (count, end)
    }

    fn sums(
        &mut self,
        items: &Bound<'_, 'a>,
        it: &Iteration,
        offsets: &[usize],
        dst: usize,
        faults: &Faults,
    ) {
        let (target, src) = Others::split(&mut self.vectors, dst);
        let results = src.at(it.body.result);
        let range = |row: usize| offsets[row]..offsets[row + 1];
        let mut sum = |row: usize| {
            let mut sum = Sum::default();
            for i in range(row) {
                if faults.failed(i) {
                    self.faults.record(row, faults.rows[i]);
                    return Cell::Missing;
                }
                sum.add(&results.cell(items, i));
            }
            sum.finish().unwrap_or_else(|err| {
                self.faults.set(row, err);
                Cell::Missing
            })
        };
        let (n, totals) = (offsets.len() - 1, &mut target.output);
        let (column, odd) = results.dense(items).unzip();
        let odd = odd.flatten();
        let other = |i| faults.failed(i) || odd.is_some_and(|odd| odd.exception(i).is_some());
        let clean = faults.is_empty() && odd.is_none();
        let typed = |row| (clean || !range(row).any(other)).then(|| range(row));
        match column.and_then(Numbers::column) {
            Some(Numbers::Integers(values)) => totals.collect_integers(n, |row| {
                let total = typed(row).and_then(|range| Numbers::integer_total(&values[range]));
                total.ok_or_else(|| sum(row))
            }),
            Some(Numbers::Decimals(values)) => totals.collect_numeric(n, |row| {
                let total = typed(row).and_then(|range| Numbers::decimal_total(&values[range]));
                total.map_or_else(|| sum(row), Cell::Number)
            }),
            _ => totals.collect_numeric(n, sum),
        }
    }
}
