use super::columns::{Kept, Location, Others};
use super::{
    Bound, Cell, Column, Domain, Faults, Flags, Kernel, Output, Result, Runner, Selection, Variable,
};
use crate::functions::ClosureFunction as Loop;
use crate::lane::{builtins::Sum, compiler::Iteration, kernels::Numbers};
use crate::vm::interval::VmInterval;
use std::ops::Range;
use zen_types::view::rows::ByRow;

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

    /// Run a closure on the items of all rows at once. The items of lists in a
    /// column stay where they are. Those which rows hold as values of their own
    /// are put behind them.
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
        let lists = source.lists(b);
        let own = run.items.values();
        let begin =
            |row, own: &mut Vec<_>, faults: &mut Faults| match Self::begin(source.cell(b, row)) {
                Ok(list) if list.spread(own) => {}
                Ok(_) => faults.set(row, Kernel::unsupported("Begin")),
                Err(e) => faults.set(row, e),
            };
        let whole = lists.as_ref().filter(|_| domain.mask.is_none());
        let whole = whole.filter(|_| self.faults.is_empty());
        let whole = whole.and_then(|lists| Some((lists.whole(b.len())?, lists)));
        for row in whole.iter().flat_map(|(_, lists)| lists.missing()) {
            begin(row, own, &mut self.faults)
        }
        let (offsets, picks) = match whole.filter(|_| own.is_empty()) {
            Some((offsets, lists)) => (offsets, lists.picks()),
            None => {
                own.clear();
                run.picks.clear();
                run.offsets.clear();
                run.offsets.push(0);
                let first = lists.as_ref().map_or(0, |lists| lists.items().len());
                for row in 0..b.len() {
                    if domain.active(row) && !self.faults.failed(row) {
                        let lists = lists.as_ref();
                        if !lists.is_some_and(|v| v.append(row, &mut run.picks)) {
                            let at = first + own.len();
                            begin(row, own, &mut self.faults);
                            run.picks.extend(at..first + own.len())
                        }
                    }
                    run.offsets.push(run.picks.len())
                }
                let picks = lists.as_ref().map(|_| Selection::Indices(&run.picks));
                (&run.offsets[..], picks.unwrap_or_default())
            }
        };
        let kept = lists.as_ref().filter(|_| run.items.is_empty());
        let items = lists.as_ref().map(|lists| lists.items().reader());
        let items = items.unwrap_or_default().followed((&run.items).into());
        let items = Items {
            bound: &b.items(items, picks).within(b, offsets),
            offsets,
            source: kept.map(|lists| (source.keep(lists.items()), picks)),
        };
        self.reduce(b, items, it, dst, &mut run.ends, &mut run.counts);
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
            false => vm.frame(b, bound, it),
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
            let last = |r| (ends[r] > offsets[r]).then(|| (r, ends[r] - 1));
            self.carry(bound, it, (0..ends.len()).filter_map(last))
        }
        for carry in &it.carries {
            let dst = &mut self.vectors[carry.after.index()];
            self.spare.collect_typed(b.len(), |r| dst.output.at(r));
            std::mem::swap(&mut self.spare, &mut dst.output)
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
    fn frame(&mut self, b: &Bound<'_, 'a>, items: &Bound<'_, 'a>, it: &Iteration) {
        for (inner, outer) in &it.lifts {
            let (dst, src) = Others::split(&mut self.vectors, inner.index());
            dst.location = Location::Buffer;
            let parents = items.parents().iter().copied();
            src.at(*outer).take(b, parents, &mut dst.output)
        }
        self.columns(items, &it.body)
    }
    /// What the last item of a row leaves behind.
    fn carry(
        &mut self,
        items: &Bound<'_, 'a>,
        it: &Iteration,
        last: impl Iterator<Item = (usize, usize)> + Clone,
    ) {
        for carry in &it.carries {
            let (dst, src) = Others::split(&mut self.vectors, carry.after.index());
            let end = src.at(carry.end);
            for (row, item) in last.clone() {
                dst.output.replace(row, end.cell(items, item))
            }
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
        let given = |&r: &usize| offsets[r] < offsets[r + 1];
        let mut rows: Vec<_> = (0..b.len()).filter(given).collect();
        let (mut picks, mut next) = (vec![], vec![]);
        let result = it.body.result.index();
        for k in 0.. {
            if rows.is_empty() {
                break;
            }
            picks.clear();
            picks.extend(rows.iter().map(|&r| items.physical(offsets[r] + k)));
            let frame = items.picked(&picks).below(b, &rows);
            let noted = self.notes.as_ref().map_or(0, Vec::len);
            let mut faults = self.apart(|vm| vm.frame(b, &frame, it));
            for (_, i, _) in self.notes.iter_mut().flatten().skip(noted) {
                *i = offsets[rows[*i]] + k
            }
            self.carry(&frame, it, rows.iter().copied().zip(0..));
            self.faults.adopt(&mut faults);
            for (at, &r) in rows.iter().enumerate() {
                let i = offsets[r] + k;
                if faults.failed(at) {
                    self.faults.record(i, faults.rows[at]);
                    continue;
                }
                results[i] = self.vectors[result].cell(&frame, at);
                let stopped = |stop| matches!(results[i], Cell::Bool(v) if v == stop);
                if i + 1 < offsets[r + 1] && !it.kind.stop().is_some_and(stopped) {
                    next.push(r)
                }
            }
            self.children = faults;
            std::mem::swap(&mut rows, &mut next);
            next.clear()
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
                .collect_typed(kept.rows.len(), |i| bound.item(kept.rows[i])),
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
                results.look(items, i, |v| sum.add(v));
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
