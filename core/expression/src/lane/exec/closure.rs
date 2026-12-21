use super::context::Context;
use super::frame::{Fallbacks, Fault};
use super::frame::{Frame, Scratch};
use super::Executor;
use crate::functions::{ClosureFunction, InternalFunction};
use crate::lane::columns::{Column, Values};
use crate::lane::mask::{LaneSet, Lanes};
use crate::lane::ops::Ops;
use crate::lane::output::{Item, Items};
use crate::lane::program::{ClosureOp, FoldOp, Kind, Op, Reg, Step, Tally};
use crate::lane::scaled::Scaled;
use crate::lane::Bits;
use crate::variable::Variable;
use crate::vm::VMError;
use rust_decimal::Decimal;
use zen_types::variable::ShapeHint;

#[derive(Clone, Copy)]
enum Feed<'c> {
    Column(Column<'c>),
    // A struct or a dictionary whose sealed field projections carry
    // the item codes. A selected filter retains these logical indices.
    Records(Column<'c>),
    Items,
}

struct Gather<'c, M> {
    feed: Feed<'c>,
    picked: bool,
    owned: bool,
    lo: usize,
    total: usize,
    live: M,
}

impl<M> Gather<'_, M> {
    #[inline]
    fn index(&self, picks: &[u32], i: usize) -> usize {
        match self.picked {
            true => picks.get(i).copied().unwrap_or_default() as usize,
            false => self.lo + i,
        }
    }
}

impl Executor {
    pub(super) fn ones(words: &[u64], a: usize, b: usize) -> usize {
        let mut count = 0usize;
        let mut at = a;
        while at < b {
            let (word, shift) = (at / 64, at % 64);
            let take = (64 - shift).min(b - at);
            let mask = match take {
                64 => u64::MAX,
                n => ((1u64 << n) - 1) << shift,
            };
            count += (words.get(word).copied().unwrap_or(0) & mask).count_ones() as usize;
            at += take;
        }
        count
    }

    #[inline(never)]
    pub(super) fn closure<'c, M: LaneSet>(
        c: &ClosureOp,
        active: M,
        f: &mut Frame<M>,
        rest: &mut [Frame<M>],
        ctx: &mut Context<'c>,
    ) {
        let mut scratch = std::mem::take(&mut f.scratch);
        let mut ranges = std::mem::take(&mut f.ranges);
        ranges.clear();
        ranges.resize(f.width, (0, 0));
        let mut g = Self::gather(c, active, f, ctx, &mut scratch.picks, &mut ranges);
        scratch.parents.clear();
        // A field that exposes an object needs its original logical
        // parent even if the closure reads nothing from that parent.
        if ctx.element_receivers || !Self::pure(c) || Self::source_origin(c, f, ctx).is_some() {
            for lane in Lanes::of(g.live) {
                let (a, b) = ranges[lane];
                scratch
                    .parents
                    .extend(std::iter::repeat_n(lane as u32, b - a));
            }
        }
        let words = g.total.div_ceil(64);
        for bits in [&mut scratch.truths, &mut scratch.settled] {
            bits.clear();
            bits.resize(words, 0);
        }
        scratch.pending.clear();
        let out = f.items.len();
        let decisive = matches!(
            c.kind,
            ClosureFunction::Some | ClosureFunction::All | ClosureFunction::None
        );
        match decisive && (c.body.draws || c.sequential) {
            true => Self::stepwise(c, &g, &ranges, &mut scratch, f, rest, ctx),
            false => {
                if !Self::projection(c, &g, &mut scratch, f, ctx) {
                    Self::sweep(c, &g, (0, g.total), &mut scratch, f, rest, ctx);
                }
                if let Some(tally) = &c.tally {
                    let done = match &c.source {
                        Some((_, site)) if !ctx.layered(*site) => {
                            Self::tally(tally, &g, &ranges, &scratch, f, ctx)
                        }
                        _ => f.none(),
                    };
                    f.masks[tally.rest as usize] = active & !done;
                    g.live &= !done;
                }
                Self::settle(c, &g, out, &ranges, &mut scratch, f, ctx);
            }
        }
        f.scratch = scratch;
        f.ranges = ranges;
    }

    fn tally<'c, M: LaneSet>(
        tally: &Tally,
        g: &Gather<'c, M>,
        ranges: &[(usize, usize)],
        scratch: &Scratch,
        f: &mut Frame<M>,
        ctx: &Context<'c>,
    ) -> M {
        let mut done = f.none();
        let Feed::Records(child) = g.feed else {
            return done;
        };
        let clean = scratch.pending.is_empty() && child.validity.is_none();
        let input = match (clean, f.kind(tally.dst)) {
            (true, Kind::Num) => FoldInput::of(
                ctx,
                &child,
                (tally.field_site, &tally.field),
                None,
                tally.default,
            ),
            _ => None,
        };
        let Some(input) = input else {
            return done;
        };
        let base = f.at(tally.dst, 0);
        f.wide[tally.dst as usize] &= !g.live;
        f.boxed[tally.dst as usize] &= !g.live;
        for lane in Lanes::of(g.live) {
            let (a, b) = ranges[lane];
            let kept = || {
                (a..b)
                    .filter(|i| Bits::get(&scratch.truths, *i))
                    .map(|i| g.index(&scratch.picks, i))
            };
            let mut numbers = kept().map(|i| input.number(i));
            let total = match tally.function {
                InternalFunction::Sum => {
                    numbers.try_fold((0i64, 0u8), |acc, x| FoldInput::accumulate(acc, x?))
                }
                function => Self::reduce(function, numbers).and_then(|n| Scaled::parts(&n)),
            };
            if let Some((m, s)) = total {
                f.mant[base + lane] = m;
                f.scales[base + lane] = s;
                done.set(lane);
                continue;
            }
            let exact = Self::reduce_exact(tally.function, kept().map(|i| input.decimal(i)));
            if let Some(n) = exact {
                f.put_number(tally.dst, lane, n);
                done.set(lane);
            }
        }
        done
    }

    fn pure(c: &ClosureOp) -> bool {
        c.imports.is_empty() && c.body.pure()
    }

    fn source_origin<M: LaneSet>(
        c: &ClosureOp,
        f: &Frame<M>,
        ctx: &Context,
    ) -> Option<super::context::Origin> {
        match &c.source {
            Some((_, site)) => ctx.items(*site),
            None => ctx.origin(f.program, c.list),
        }
    }

    fn gather<'c, M: LaneSet>(
        c: &ClosureOp,
        active: M,
        f: &mut Frame<M>,
        ctx: &Context<'c>,
        picks: &mut Vec<u32>,
        ranges: &mut [(usize, usize)],
    ) -> Gather<'c, M> {
        picks.clear();
        if let Some(children) = Self::list_children(c, ctx) {
            return Self::listed(c, children, active, f, ctx, picks, ranges);
        }
        let chosen = Self::selection(c, f, ctx)
            .and_then(|view| Self::chosen(c, view, active, f, picks, ranges));
        match chosen {
            Some(g) => g,
            None => Self::unpacked(c, active, f, ctx, ranges),
        }
    }

    fn listed<'c, M: LaneSet>(
        c: &ClosureOp,
        (feed, column): (Feed<'c>, Column<'c>),
        active: M,
        f: &mut Frame<M>,
        ctx: &Context<'c>,
        picks: &mut Vec<u32>,
        ranges: &mut [(usize, usize)],
    ) -> Gather<'c, M> {
        let whole = f.dense && active == M::all(f.width);
        if let Some((lo, total)) = whole
            .then(|| Self::spread(&column, ctx.base, ranges))
            .flatten()
        {
            return Gather {
                feed,
                picked: false,
                owned: false,
                lo,
                total,
                live: active,
            };
        }
        let mut live = f.none();
        let (mut first, mut next, mut contiguous) = (None, 0usize, true);
        for lane in Lanes::of(active) {
            let row = ctx.base + f.rows[lane] as usize;
            let (a, b) = match column.list_range(row) {
                Some(range) => range,
                None if c.guarded => (0, 0),
                None => {
                    f.fail(lane, Ops::unsupported("Begin"));
                    continue;
                }
            };
            live.set(lane);
            ranges[lane] = (a, b);
            if a == b {
                continue;
            }
            match first {
                None => first = Some(a),
                Some(_) if a != next => contiguous = false,
                Some(_) => {}
            }
            next = b;
        }
        let mut at = 0usize;
        for lane in Lanes::of(live) {
            let (a, b) = ranges[lane];
            if !contiguous {
                picks.extend((a..b).map(|i| i as u32));
            }
            ranges[lane] = (at, at + b - a);
            at += b - a;
        }
        Gather {
            feed,
            picked: !contiguous,
            owned: false,
            lo: first.filter(|_| contiguous).unwrap_or_default(),
            total: at,
            live,
        }
    }

    fn spread(
        column: &Column,
        base: usize,
        ranges: &mut [(usize, usize)],
    ) -> Option<(usize, usize)> {
        let (Values::List { offsets, .. }, None) = (column.values, column.validity) else {
            return None;
        };
        let window = offsets.get(base..=base + ranges.len())?;
        let lo = usize::try_from(*window.first()?).ok()?;
        let (mut at, mut sorted) = (0usize, true);
        for (range, end) in ranges.iter_mut().zip(&window[1..]) {
            let end = (*end as usize).wrapping_sub(lo);
            sorted &= at <= end && end <= i32::MAX as usize;
            *range = (at, end);
            at = end;
        }
        sorted.then_some((lo, at))
    }

    fn chosen<'c, M: LaneSet>(
        c: &ClosureOp,
        view: Column<'c>,
        active: M,
        f: &mut Frame<M>,
        picks: &mut Vec<u32>,
        ranges: &mut [(usize, usize)],
    ) -> Option<Gather<'c, M>> {
        let mut nulls = false;
        for lane in Lanes::of(active) {
            let at = f.at(c.list, lane);
            let a = picks.len();
            if f.generic(c.list, lane) {
                // An isolated producer can revive a failed parent with
                // null. Its old list span no longer belongs to this row.
                if !matches!(f.regs[at], Variable::Null) {
                    picks.clear();
                    return None;
                }
                ranges[lane] = (a, a);
                nulls = true;
                continue;
            }
            let (x, y) = f.lists[at];
            let Some(rows) = f.items.rows(x as usize, y as usize) else {
                picks.clear();
                return None;
            };
            picks.extend(rows.iter().map(|r| *r as u32));
            ranges[lane] = (a, picks.len());
        }
        // A reused register can still have an earlier view. Commit no
        // faults until all live spans prove this is a selection.
        let mut live = active;
        if nulls && !c.guarded {
            let missing = active & f.boxed[c.list as usize];
            for lane in Lanes::of(missing) {
                f.fail(lane, Ops::unsupported("Begin"));
            }
            live &= !missing;
        }
        Some(Gather {
            feed: Feed::Records(view),
            picked: true,
            owned: false,
            lo: 0,
            total: picks.len(),
            live,
        })
    }

    fn inplace<'c, M: LaneSet>(
        c: &ClosureOp,
        active: M,
        f: &Frame<M>,
        ranges: &mut [(usize, usize)],
    ) -> Option<Gather<'c, M>> {
        let (mut first, mut next) = (None, 0usize);
        for lane in Lanes::of(active) {
            if f.generic(c.list, lane) {
                return None;
            }
            let (x, y) = f.lists[f.at(c.list, lane)];
            if x == y {
                continue;
            }
            match first {
                None => first = Some(x as usize),
                Some(_) if x as usize != next => return None,
                Some(_) => {}
            }
            next = y as usize;
        }
        let lo = first.unwrap_or_default();
        if f.items.has_rows(lo, next) {
            return None;
        }
        let mut at = 0usize;
        for lane in Lanes::of(active) {
            let (x, y) = f.lists[f.at(c.list, lane)];
            ranges[lane] = (at, at + (y - x) as usize);
            at += (y - x) as usize;
        }
        Some(Gather {
            feed: Feed::Items,
            picked: false,
            owned: false,
            lo,
            total: at,
            live: active,
        })
    }

    fn unpacked<'c, M: LaneSet>(
        c: &ClosureOp,
        active: M,
        f: &mut Frame<M>,
        ctx: &Context<'c>,
        ranges: &mut [(usize, usize)],
    ) -> Gather<'c, M> {
        let typed = c.source.is_none() && f.kind(c.list) == Kind::List;
        if let Some(g) = typed.then(|| Self::inplace(c, active, f, ranges)).flatten() {
            return g;
        }
        let key = c.source.as_ref().map(|(_, site)| (*site, c.guarded));
        if let Some(g) = key.and_then(|key| Self::reuse(key, active, f, ranges)) {
            return g;
        }
        let view = typed.then(|| ctx.view(f.program, c.list)).flatten();
        let origin = view.and_then(|_| ctx.origin(f.program, c.list));
        let lo = f.items.len();
        let mut live = f.none();
        for lane in Lanes::of(active) {
            let a = f.items.len() - lo;
            let r = match &c.source {
                Some((load, site)) => match ctx.column(*site) {
                    Some(Some(column)) => {
                        let row = ctx.base + f.rows[lane] as usize;
                        if ctx.sharing(*site) {
                            let value = ctx.shared_value(*site, f.request(lane), column, row);
                            Self::unpack(c, f, &value)
                        } else {
                            match column.borrowed(row) {
                                Some(value) => Self::unpack(c, f, value),
                                None => Self::unpack(c, f, &column.variable(row)),
                            }
                        }
                    }
                    Some(None) => Self::unpack(c, f, &Variable::Null),
                    None => Self::row_value(load, *site, lane, f, ctx)
                        .and_then(|value| Self::unpack(c, f, &value)),
                },
                None if typed && !f.generic(c.list, lane) => {
                    let (x, y) = f.lists[f.at(c.list, lane)];
                    for i in x as usize..y as usize {
                        let item = match (f.items.row(i), view) {
                            (Some(row), Some(view)) => Item::Value(match &origin {
                                Some(source) => source.item(
                                    ctx,
                                    f.request(lane),
                                    f.rows[lane],
                                    &view,
                                    row as usize,
                                ),
                                None => view.variable(row as usize),
                            }),
                            _ => f.items.get(i),
                        };
                        f.items.push(item);
                    }
                    Ok(())
                }
                None => {
                    let value = f.value(c.list, lane);
                    Self::unpack(c, f, &value)
                }
            };
            match r {
                Ok(()) => {
                    live.set(lane);
                    ranges[lane] = (a, f.items.len() - lo);
                }
                Err(e) => f.fail(lane, e),
            }
        }
        let total = f.items.len() - lo;
        if let Some((site, guarded)) = key {
            let from = f.unpacks.ranges.len();
            f.unpacks.ranges.extend_from_slice(ranges);
            f.unpacks.keys.push((site, guarded, lo, total, live, from));
        }
        Gather {
            feed: Feed::Items,
            picked: false,
            owned: key.is_none(),
            lo,
            total,
            live,
        }
    }

    fn reuse<'c, M: LaneSet>(
        key: (u32, bool),
        active: M,
        f: &Frame<M>,
        ranges: &mut [(usize, usize)],
    ) -> Option<Gather<'c, M>> {
        let &(_, _, lo, total, live, from) = f
            .unpacks
            .keys
            .iter()
            .find(|(site, guarded, _, _, live, _)| (*site, *guarded) == key && *live == active)?;
        ranges.copy_from_slice(f.unpacks.ranges.get(from..from + ranges.len())?);
        Some(Gather {
            feed: Feed::Items,
            picked: false,
            owned: false,
            lo,
            total,
            live,
        })
    }

    fn unpack<M: LaneSet>(c: &ClosureOp, f: &mut Frame<M>, list: &Variable) -> Result<(), VMError> {
        let Variable::Array(values) = list else {
            return match (list, c.guarded) {
                (Variable::Null, true) => Ok(()),
                _ => match Ops::elements(list)? {
                    list @ Variable::Array(_) => Self::unpack(c, f, &list),
                    _ => Err(Ops::unsupported("Begin")),
                },
            };
        };
        for value in values.borrow().iter() {
            let item = f.item(value.clone());
            f.items.push(item);
        }
        Ok(())
    }

    fn projection<'c, M: LaneSet>(
        c: &ClosureOp,
        g: &Gather<'c, M>,
        scratch: &mut Scratch,
        f: &mut Frame<M>,
        ctx: &Context<'c>,
    ) -> bool {
        let child = match g.feed {
            Feed::Records(child) => child,
            Feed::Column(_) => return false,
            Feed::Items => return c.kind == ClosureFunction::Map && Self::project_items(c, g, f),
        };
        let Some((site, key, kind)) = Self::plain_field(c) else {
            return false;
        };
        let expected = match c.kind {
            ClosureFunction::Map => Kind::Num,
            ClosureFunction::FlatMap => return false,
            _ => Kind::Bool,
        };
        if kind != expected || child.validity.is_some() {
            return false;
        }
        let Some(field) = ctx.field(site, &child, key) else {
            return false;
        };
        let Scratch {
            picks,
            truths,
            settled,
            ..
        } = scratch;
        let picks = g.picked.then_some(picks.as_slice());
        let span = match g.picked {
            true => 0..g.total,
            false => g.lo..g.lo + g.total,
        };
        if c.kind == ClosureFunction::Map {
            return Self::project(&field, f, span, picks);
        }
        if Self::project_truths(&field, truths, span, picks) {
            settled.fill(u64::MAX);
            true
        } else {
            truths.fill(0);
            false
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn sweep<'c, M: LaneSet>(
        c: &ClosureOp,
        g: &Gather<'c, M>,
        span: (usize, usize),
        scratch: &mut Scratch,
        f: &mut Frame<M>,
        rest: &mut [Frame<M>],
        ctx: &mut Context<'c>,
    ) {
        let (from, to) = span;
        let chunk = match c.sequential {
            true => 1,
            false => M::LANES,
        };
        let pure = scratch.parents.is_empty();
        let blocks = {
            let (parents, rows) = (&scratch.parents, &f.rows);
            Executor::blocks(to - from, chunk, c.body.draws, ctx.context, |j| {
                ctx.drawn_row(rows[parents[from + j] as usize])
            })
        };
        for (start, width) in blocks {
            let (start, end) = (from + start, from + start + width);
            let Some(child) = rest.first_mut() else {
                return;
            };
            let Scratch {
                rows,
                parents,
                picks,
                ..
            } = &mut *scratch;
            rows.clear();
            match pure {
                true => {
                    rows.extend(0..width as u32);
                    Self::enter(&c.body, child, rows, None);
                }
                false => {
                    let parents = &parents[start..end];
                    rows.extend(parents.iter().map(|p| f.rows[*p as usize]));
                    Self::enter(&c.body, child, rows, Some((f, parents, &c.imports)));
                    if ctx.selected_scopes || !ctx.shared.is_empty() {
                        child
                            .requests
                            .extend(parents.iter().map(|&p| f.request(p as usize)));
                    }
                }
            }
            Self::feed(c, g, picks, (start, width), child, f, ctx);
            Self::execute(&c.body, rest, ctx);
            Self::collect(c, (start, width), &mut rest[0], f, scratch);
        }
    }

    fn feed<'c, M: LaneSet>(
        c: &ClosureOp,
        g: &Gather<'c, M>,
        picks: &[u32],
        (start, width): (usize, usize),
        child: &mut Frame<M>,
        f: &Frame<M>,
        ctx: &mut Context<'c>,
    ) {
        let Some(element) = c.body.element else {
            return;
        };
        match g.feed {
            Feed::Column(column) | Feed::Records(column) => {
                let index = |lane: usize| g.index(picks, start + lane);
                let origin = (!g.picked).then_some(g.lo + start);
                child.origin = origin;
                let source = Self::source_origin(c, f, ctx);
                let whole = c.body.whole_element
                    && c.body
                        .element_keys
                        .and_then(|site| ctx.item_keys(site))
                        .is_none();
                if column.native_receiver() && (whole || !matches!(g.feed, Feed::Records(_))) {
                    if let Some(source) = &source {
                        for lane in 0..width {
                            let value = source.item(
                                ctx,
                                child.request(lane),
                                child.rows[lane],
                                &column,
                                index(lane),
                            );
                            child.set(element, lane, value);
                        }
                        return;
                    }
                }
                if matches!(g.feed, Feed::Records(_)) {
                    ctx.register(c.body.id, element, column, source);
                    if !child.views.contains(&element) {
                        child.views.push(element);
                    }
                    child.elements.clear();
                    child
                        .elements
                        .extend((0..width).map(|lane| index(lane) as u32));
                    if !whole {
                        return;
                    }
                } else if origin.is_some_and(|at| Self::fill_dense(child, element, &column, at)) {
                    return;
                }
                Self::fill_with(child, element, &column, M::all(width), |_, lane| {
                    index(lane)
                });
            }
            Feed::Items => {
                Self::fill_items(child, element, &f.items, &f.arena, g.lo + start, width)
            }
        }
    }

    fn fill_items<M: LaneSet>(
        child: &mut Frame<M>,
        element: Reg,
        items: &Items,
        arena: &str,
        start: usize,
        width: usize,
    ) {
        let e = element as usize;
        let kind = child.kinds[e];
        if kind == Kind::Num {
            if let Some((mant, scales)) = items.numbers(start, start + width) {
                let (base, all) = (e * child.width, M::all(width));
                child.mant[base..base + width].copy_from_slice(mant);
                child.scales[base..base + width].copy_from_slice(scales);
                child.wide[e] &= !all;
                child.boxed[e] &= !all;
                return;
            }
        }
        for lane in 0..width {
            match (kind, items.get(start + lane)) {
                (Kind::Num, Item::Num(m, s)) => child.put_scaled(element, lane, m, s),
                (Kind::Bool, Item::Bool(b)) => {
                    child.bits[e].put(lane, b);
                    child.boxed[e].unset(lane);
                }
                (Kind::Str, Item::Text(x, y)) => {
                    let text = arena.get(x as usize..y as usize).unwrap_or_default();
                    child.put_text(element, lane, text);
                    child.boxed[e].unset(lane);
                }
                (_, Item::Value(value)) => child.set(element, lane, value),
                (_, item) => child.set(element, lane, item.variable(arena)),
            }
        }
    }

    fn failure<M: LaneSet>(child: &mut Frame<M>, lane: usize) -> VMError {
        child.errors[lane]
            .take()
            .map(Fault::vm)
            .unwrap_or_else(Fallbacks::error)
    }

    fn collect<M: LaneSet>(
        c: &ClosureOp,
        (start, width): (usize, usize),
        child: &mut Frame<M>,
        f: &mut Frame<M>,
        scratch: &mut Scratch,
    ) {
        let out = c.body.out;
        let o = out as usize;
        let all = M::all(width);
        let (kind, boxed, base) = (child.kinds[o], child.boxed[o], o * child.width);
        if matches!(c.kind, ClosureFunction::Map | ClosureFunction::FlatMap) {
            let clean = child.alive & !boxed & !child.wide[o] & all;
            if kind == Kind::Num && clean == all {
                f.items.extend_nums(
                    &child.mant[base..base + width],
                    &child.scales[base..base + width],
                );
                return;
            }
            for lane in 0..width {
                if !child.alive.get(lane) {
                    let e = Self::failure(child, lane);
                    scratch.pending.push(((start + lane) as u32, Err(e)));
                    f.items.push(Item::Value(Variable::Null));
                    continue;
                }
                let item = match (kind, boxed.get(lane)) {
                    (Kind::Num, false) if clean.get(lane) => {
                        Item::Num(child.mant[base + lane], child.scales[base + lane])
                    }
                    (Kind::Bool, false) => Item::Bool(child.bits[o].get(lane)),
                    (Kind::Str, false) => {
                        let (x, y) = child.spans[base + lane];
                        let text = child.arena.get(x as usize..y as usize).unwrap_or_default();
                        let (a, b) = f.intern(text);
                        Item::Text(a, b)
                    }
                    _ => f.item(child.take(out, lane)),
                };
                f.items.push(item);
            }
            return;
        }
        let ok = match kind {
            Kind::Bool => child.alive & !boxed & all,
            _ => M::none(width),
        };
        ok.store_bits(&mut scratch.settled, start, width);
        (child.bits[o] & ok).store_bits(&mut scratch.truths, start, width);
        for lane in Lanes::of(all & !ok) {
            let r = match child.alive.get(lane) {
                true => Ok(match (kind, boxed.get(lane)) {
                    (Kind::Num, false) => Variable::Number(child.number(out, lane)),
                    _ => child.take(out, lane),
                }),
                false => Err(Self::failure(child, lane)),
            };
            scratch.pending.push(((start + lane) as u32, r));
        }
    }

    fn outcome(
        kind: ClosureFunction,
        i: usize,
        scratch: &Scratch,
    ) -> Result<Option<bool>, VMError> {
        if Bits::get(&scratch.settled, i) {
            let b = Bits::get(&scratch.truths, i);
            return Ok(match kind {
                ClosureFunction::Some => b.then_some(true),
                ClosureFunction::All => (!b).then_some(false),
                _ => b.then_some(false),
            });
        }
        let at = scratch
            .pending
            .binary_search_by_key(&(i as u32), |(at, _)| *at);
        match at.ok().and_then(|at| scratch.pending.get(at)) {
            Some((_, r)) => Self::verdict(kind, r.clone()),
            None => Ok(None),
        }
    }

    fn first(
        kind: ClosureFunction,
        (a, b): (usize, usize),
        scratch: &Scratch,
    ) -> Result<bool, VMError> {
        for i in a..b {
            if let Some(v) = Self::outcome(kind, i, scratch)? {
                return Ok(v);
            }
        }
        Ok(!matches!(kind, ClosureFunction::Some))
    }

    fn decided<M: LaneSet>(c: &ClosureOp, lane: usize, r: Result<bool, VMError>, f: &mut Frame<M>) {
        match (r, f.kind(c.dst)) {
            (Ok(b), Kind::Bool) => {
                f.bits[c.dst as usize].put(lane, b);
                f.boxed[c.dst as usize].unset(lane);
            }
            (Ok(b), _) => f.set(c.dst, lane, Variable::Bool(b)),
            (Err(e), _) => f.fail(lane, e),
        }
    }

    fn stepwise<'c, M: LaneSet>(
        c: &ClosureOp,
        g: &Gather<'c, M>,
        ranges: &[(usize, usize)],
        scratch: &mut Scratch,
        f: &mut Frame<M>,
        rest: &mut [Frame<M>],
        ctx: &mut Context<'c>,
    ) {
        for lane in Lanes::of(g.live) {
            let (a, b) = ranges[lane];
            let mut end = a;
            while end < b {
                Self::sweep(c, g, (end, end + 1), scratch, f, rest, ctx);
                end += 1;
                if !matches!(Self::outcome(c.kind, end - 1, scratch), Ok(None)) {
                    break;
                }
            }
            let r = Self::first(c.kind, (a, end), scratch);
            Self::decided(c, lane, r, f);
        }
    }

    fn settle<'c, M: LaneSet>(
        c: &ClosureOp,
        g: &Gather<'c, M>,
        out: usize,
        ranges: &[(usize, usize)],
        scratch: &mut Scratch,
        f: &mut Frame<M>,
        ctx: &mut Context<'c>,
    ) {
        let d = c.dst;
        let list = f.kind(d) == Kind::List;
        let mut cursor = 0usize;
        let counted = scratch.pending.is_empty() && matches!(f.kind(d), Kind::Num | Kind::Bool);
        let source = Self::source_origin(c, f, ctx);
        let lanes = match counted {
            true => Self::counted(c, g.live, ranges, &scratch.truths, f),
            false => g.live,
        };
        for lane in Lanes::of(lanes) {
            let (a, b) = ranges[lane];
            let from = cursor;
            while scratch
                .pending
                .get(cursor)
                .is_some_and(|(at, _)| (*at as usize) < b)
            {
                cursor += 1;
            }
            let pending = from < cursor;
            match c.kind {
                ClosureFunction::Map | ClosureFunction::FlatMap => {
                    if let Some((_, Err(e))) = scratch.pending.get(from).filter(|_| pending) {
                        f.fail(lane, e.clone());
                        continue;
                    }
                    match (c.kind, list) {
                        (ClosureFunction::Map, true) => {
                            let at = f.at(d, lane);
                            f.lists[at] = ((out + a) as u32, (out + b) as u32);
                            f.boxed[d as usize].unset(lane);
                        }
                        (kind, _) => {
                            let values = (out + a..out + b)
                                .map(|i| f.items.variable(i, &f.arena))
                                .collect();
                            let value = Variable::from_array(values);
                            let r = match kind {
                                ClosureFunction::Map => Ok(value),
                                _ => Ops::flatten(value),
                            };
                            f.settle(d, lane, r);
                        }
                    }
                }
                ClosureFunction::Some | ClosureFunction::All | ClosureFunction::None if pending => {
                    let r = Self::first(c.kind, (a, b), scratch);
                    Self::decided(c, lane, r, f);
                }
                kind => {
                    let Scratch {
                        pending: results,
                        truths,
                        ..
                    } = &mut *scratch;
                    let mut failed = None;
                    for (at, r) in &results[from..cursor] {
                        let truth = match r {
                            Ok(Variable::Bool(b)) => Ok(*b),
                            Ok(v) => Ops::truthy(v, "JumpIfFalse"),
                            Err(e) => Err(e.clone()),
                        };
                        match truth {
                            Ok(true) => Bits::on(truths, *at as usize),
                            Ok(false) => {}
                            Err(e) => {
                                failed = Some(e);
                                break;
                            }
                        }
                    }
                    if let Some(e) = failed {
                        f.fail(lane, e);
                        continue;
                    }
                    let n = Self::ones(truths, a, b);
                    match (kind, f.kind(d)) {
                        (ClosureFunction::Filter, _) => {
                            Self::kept(c, g, lane, (a, b), scratch, f, ctx, source.as_ref())
                        }
                        (ClosureFunction::Count, Kind::Num) => f.put_scaled(d, lane, n as i64, 0),
                        (ClosureFunction::Count, _) => f.set(d, lane, Variable::Number(n.into())),
                        (kind, _) => Self::decided(c, lane, Ok(kind.holds(n, b - a)), f),
                    }
                }
            }
        }
        if !list || !matches!(c.kind, ClosureFunction::Map | ClosureFunction::Filter) {
            f.items.truncate(if g.owned { g.lo } else { out });
        }
        if let (ClosureFunction::Filter, true, true, Feed::Records(child)) =
            (c.kind, list, c.select, g.feed)
        {
            ctx.register(f.program, d, child, source);
        }
    }

    fn counted<M: LaneSet>(
        c: &ClosureOp,
        live: M,
        ranges: &[(usize, usize)],
        truths: &[u64],
        f: &mut Frame<M>,
    ) -> M {
        let (d, base) = (c.dst as usize, f.at(c.dst, 0));
        let mut word = f.none();
        match f.kinds[d] == Kind::Num {
            true => {
                for lane in Lanes::of(live) {
                    let (a, b) = ranges[lane];
                    f.mant[base + lane] = Self::ones(truths, a, b) as i64;
                    f.scales[base + lane] = 0;
                }
                f.wide[d] &= !live;
                f.boxed[d] &= !live;
            }
            false => {
                for lane in Lanes::of(live) {
                    let (a, b) = ranges[lane];
                    word.put(lane, c.kind.holds(Self::ones(truths, a, b), b - a));
                }
                f.put_mask(c.dst, live, word);
            }
        }
        f.none()
    }

    #[allow(clippy::too_many_arguments)]
    fn kept<'c, M: LaneSet>(
        c: &ClosureOp,
        g: &Gather<'c, M>,
        lane: usize,
        (a, b): (usize, usize),
        scratch: &Scratch,
        f: &mut Frame<M>,
        ctx: &Context,
        source: Option<&super::context::Origin>,
    ) {
        let list = f.kind(c.dst) == Kind::List;
        let start = f.items.len();
        let mut values = Vec::new();
        for i in (a..b).filter(|i| Bits::get(&scratch.truths, *i)) {
            let item = match g.feed {
                Feed::Records(_) if c.select && list => {
                    Item::Row(g.index(&scratch.picks, i) as u32)
                }
                Feed::Column(child) | Feed::Records(child) => {
                    let index = g.index(&scratch.picks, i);
                    match source {
                        Some(source) if child.native_receiver() => {
                            let value =
                                source.item(ctx, f.request(lane), f.rows[lane], &child, index);
                            f.item(value)
                        }
                        _ => Self::child_item(&child, index, f),
                    }
                }
                Feed::Items => f.items.get(g.lo + i),
            };
            match list {
                true => f.items.push(item),
                false => values.push(item.variable(&f.arena)),
            }
        }
        match list {
            true => {
                let at = f.at(c.dst, lane);
                f.lists[at] = (start as u32, f.items.len() as u32);
                f.boxed[c.dst as usize].unset(lane);
            }
            false => f.set(c.dst, lane, Variable::from_array(values)),
        }
    }

    fn plain_field(c: &ClosureOp) -> Option<(u32, &str, Kind)> {
        let (
            Some(element),
            [Step {
                op:
                    Op::Field {
                        dst,
                        src,
                        key,
                        site,
                        ..
                    },
                ..
            }],
        ) = (c.body.element, c.body.steps.as_slice())
        else {
            return None;
        };
        let kind = *c.body.kinds.get(*dst as usize)?;
        let plain = *src == element && *dst == c.body.out && c.imports.is_empty();
        plain.then_some((*site, key, kind))
    }

    fn project_items<M: LaneSet>(c: &ClosureOp, g: &Gather<'_, M>, f: &mut Frame<M>) -> bool {
        let Some((_, key, Kind::Dyn | Kind::Num | Kind::Str | Kind::Bool)) = Self::plain_field(c)
        else {
            return false;
        };
        let mut hint = ShapeHint::default();
        for i in g.lo..g.lo + g.total {
            let value = match f.items.value(i) {
                Some(Variable::Object(o)) => o.borrow().get_hinted(&mut hint, key).cloned(),
                _ => None,
            };
            let item = f.item(value.unwrap_or(Variable::Null));
            f.items.push(item);
        }
        true
    }

    fn project_truths(
        field: &Column,
        truths: &mut [u64],
        span: std::ops::Range<usize>,
        picks: Option<&[u32]>,
    ) -> bool {
        let Values::Bool { bits, offset } = field.values else {
            return false;
        };
        for (k, i) in span.enumerate() {
            let row = match picks {
                Some(picks) => picks.get(i).map(|p| *p as usize),
                None => Some(i),
            };
            let valid = row.filter(|row| {
                field
                    .validity
                    .is_none_or(|(valid, at)| Bits::get(valid, at + row))
            });
            match (valid, truths.get_mut(k / 64)) {
                (Some(row), Some(word)) => {
                    *word |= (Bits::get(bits, offset + row) as u64) << (k % 64)
                }
                _ => return false,
            }
        }
        true
    }

    fn project<M: LaneSet>(
        field: &Column,
        f: &mut Frame<M>,
        span: std::ops::Range<usize>,
        picks: Option<&[u32]>,
    ) -> bool {
        let valid = match (field.validity, picks) {
            (None, _) => true,
            (Some(_), None) => span.clone().all(|i| field.valid(i)),
            (Some(_), Some(picks)) => picks
                .get(span.clone())
                .is_some_and(|picks| picks.iter().all(|p| field.valid(*p as usize))),
        };
        if !valid {
            return false;
        }
        let items = f.items.len();
        let done = match (field.values, picks) {
            (Values::Scaled { mant, scale }, None) => mant
                .get(span.clone())
                .zip(scale.get(span))
                .map(|(m, s)| f.items.extend_scaled_column(m, s))
                .is_some(),
            (Values::Scaled { mant, scale }, Some(picks)) => picks.get(span).is_some_and(|picks| {
                f.items
                    .extend_parts(picks.iter().map(|p| Scaled::at(mant, scale, *p as usize)))
            }),
            (Values::I64(values), None) => values
                .get(span)
                .is_some_and(|values| f.items.extend_parts(values.iter().map(|n| Some((*n, 0))))),
            (Values::I64(values), Some(picks)) => picks.get(span).is_some_and(|picks| {
                f.items.extend_parts(
                    picks
                        .iter()
                        .map(|p| values.get(*p as usize).map(|n| (*n, 0))),
                )
            }),
            (Values::Dec(values), None) => values
                .get(span)
                .is_some_and(|values| f.items.extend_parts(values.iter().map(Scaled::parts))),
            (Values::Dec(values), Some(picks)) => picks.get(span).is_some_and(|picks| {
                f.items.extend_parts(
                    picks
                        .iter()
                        .map(|p| values.get(*p as usize).and_then(Scaled::parts)),
                )
            }),
            _ => false,
        };
        if !done {
            f.items.truncate(items);
        }
        done
    }

    pub(super) fn child_item<M: LaneSet>(child: &Column, index: usize, f: &mut Frame<M>) -> Item {
        if child.valid(index) {
            if let Some((m, s)) = child.parts(index) {
                return Item::Num(m, s);
            }
            if let Some(text) = child.text(index) {
                let (origin, end) = f.intern(text);
                return Item::Text(origin, end);
            }
        }
        f.item(child.variable(index))
    }

    fn selection<'c, M: LaneSet>(
        c: &ClosureOp,
        f: &Frame<M>,
        ctx: &Context<'c>,
    ) -> Option<Column<'c>> {
        match (&c.source, f.kinds.get(c.list as usize)) {
            (None, Some(Kind::List)) => ctx.view(f.program, c.list),
            _ => None,
        }
    }

    pub(super) fn fold<M: LaneSet>(op: &FoldOp, active: M, f: &mut Frame<M>, ctx: &Context) {
        let done = Self::fold_lanes(op, active, f, ctx);
        f.masks[op.rest as usize] = active & !done;
    }

    fn fold_lanes<M: LaneSet>(op: &FoldOp, active: M, f: &mut Frame<M>, ctx: &Context) -> M {
        let none = f.none();
        let Some(Some(column)) = ctx.column(op.site) else {
            return none;
        };
        if f.kind(op.dst) != Kind::Num {
            return none;
        }
        let child = match (column.items(), column.values) {
            (Some(child), _) => child,
            (None, Values::Any(_)) => return Self::fold_values(op, column, active, f, ctx),
            _ => return none,
        };
        if !matches!(child.values, Values::Struct { .. })
            || child.validity.is_some()
            || ctx.layered(op.site)
        {
            return none;
        }
        let filter = op.filter_site.zip(op.filter.as_deref());
        let Some(input) =
            FoldInput::of(ctx, &child, (op.field_site, &op.field), filter, op.default)
        else {
            return none;
        };
        let function = op.function;
        match (function, input.valid, input.filter, input.numbers) {
            (InternalFunction::Sum, None, None, Numbers::Scaled(mant, scale)) => {
                Self::fold_rows(op, column, active, f, ctx, &input, |a, b| {
                    FoldInput::sum_scaled(mant.get(a..b)?, scale.get(a..b)?)
                })
            }
            (InternalFunction::Sum, _, _, Numbers::Decs(values)) => {
                Self::fold_rows(op, column, active, f, ctx, &input, |a, b| {
                    input.walk(a, b, |i| Scaled::parts(values.get(i)?))
                })
            }
            (InternalFunction::Sum, _, _, Numbers::Scaled(mant, scale)) => {
                Self::fold_rows(op, column, active, f, ctx, &input, |a, b| {
                    input.walk(a, b, |i| Scaled::at(mant, scale, i))
                })
            }
            (InternalFunction::Sum, _, _, Numbers::Ints(values)) => {
                Self::fold_rows(op, column, active, f, ctx, &input, |a, b| {
                    input.walk(a, b, |i| Some((*values.get(i)?, 0)))
                })
            }
            (InternalFunction::Sum, _, _, Numbers::Other(values)) => {
                Self::fold_rows(op, column, active, f, ctx, &input, |a, b| {
                    input.walk(a, b, |i| Self::child_number(&values, i))
                })
            }
            _ => Self::fold_rows(op, column, active, f, ctx, &input, |a, b| {
                if !(a..b).all(|i| input.kept(i).is_some()) {
                    return None;
                }
                let values = (a..b)
                    .filter(|i| input.kept(*i) == Some(true))
                    .map(|i| input.number(i));
                Self::reduce(function, values).and_then(|n| Scaled::parts(&n))
            }),
        }
    }

    #[inline(always)]
    fn fold_rows<M: LaneSet>(
        op: &FoldOp,
        column: &Column,
        active: M,
        f: &mut Frame<M>,
        ctx: &Context,
        input: &FoldInput,
        total: impl Fn(usize, usize) -> Option<(i64, u8)>,
    ) -> M {
        let mut done = f.none();
        let base = op.dst as usize * f.width;
        f.wide[op.dst as usize] &= !active;
        f.boxed[op.dst as usize] &= !active;
        let offsets = match (column.values, column.validity) {
            (Values::List { offsets, .. }, None) => Some(offsets),
            _ => None,
        };
        for lane in Lanes::of(active) {
            let row = ctx.base + f.rows[lane] as usize;
            let range = match offsets {
                Some(offsets) => match (offsets.get(row), offsets.get(row + 1)) {
                    (Some(&a), Some(&b)) if 0 <= a && a <= b => Some((a as usize, b as usize)),
                    _ => column.list_range(row),
                },
                None => column.list_range(row),
            };
            let range = match (range, op.guarded) {
                (None, true) => Some((0, 0)),
                (range, _) => range,
            };
            let Some((a, b)) = range else {
                continue;
            };
            if let Some((m, s)) = total(a, b) {
                f.mant[base + lane] = m;
                f.scales[base + lane] = s;
                done.set(lane);
            } else if let Some(n) = input.exact(op.function, a, b) {
                f.put_number(op.dst, lane, n);
                done.set(lane);
            }
        }
        done
    }

    fn fold_values<M: LaneSet>(
        op: &FoldOp,
        column: &Column,
        active: M,
        f: &mut Frame<M>,
        ctx: &Context,
    ) -> M {
        let mut done = f.none();
        let base = op.dst as usize * f.width;
        let mut hints = (ShapeHint::default(), ShapeHint::default());
        for lane in Lanes::of(active) {
            let row = ctx.base + f.rows[lane] as usize;
            let total = match column.borrowed(row) {
                Some(Variable::Array(items)) => Self::fold_items(op, &items.borrow(), &mut hints),
                None | Some(Variable::Null) if op.guarded => Self::fold_items(op, &[], &mut hints),
                _ => None,
            };
            if let Some((m, s)) = total {
                f.mant[base + lane] = m;
                f.scales[base + lane] = s;
                done.set(lane);
            }
        }
        let d = op.dst as usize;
        f.wide[d] &= !done;
        f.boxed[d] &= !done;
        done
    }

    fn fold_items(
        op: &FoldOp,
        items: &[Variable],
        (field, filter): &mut (ShapeHint, ShapeHint),
    ) -> Option<(i64, u8)> {
        let mut number = |item: &Variable| -> Option<Option<(i64, u8)>> {
            let Variable::Object(map) = item else {
                return None;
            };
            let map = map.borrow();
            if let Some(key) = &op.filter {
                match map.get_hinted(filter, key)? {
                    Variable::Bool(true) => {}
                    Variable::Bool(false) => return Some(None),
                    _ => return None,
                }
            }
            match map.get_hinted(field, &op.field) {
                Some(Variable::Number(n)) => Scaled::parts(n).map(Some),
                None | Some(Variable::Null) => op.default.map(Some),
                Some(_) => None,
            }
        };
        let mut values = items.iter().filter_map(|item| match number(item) {
            None => Some(None),
            Some(x) => x.map(Some),
        });
        match op.function {
            InternalFunction::Sum => {
                values.try_fold((0i64, 0u8), |acc, x| FoldInput::accumulate(acc, x?))
            }
            InternalFunction::Min | InternalFunction::Max => {
                let max = op.function == InternalFunction::Max;
                let first = values.next()??;
                values.try_fold(first, |acc, x| {
                    let x = x?;
                    let order = Scaled::compare(x, acc)?;
                    Some(match max {
                        true if order.is_ge() => x,
                        false if order.is_lt() => x,
                        _ => acc,
                    })
                })
            }
            function => Self::reduce(function, values).and_then(|n| Scaled::parts(&n)),
        }
    }

    fn list_children<'c>(c: &ClosureOp, ctx: &Context<'c>) -> Option<(Feed<'c>, Column<'c>)> {
        let (_, site) = c.source.as_ref()?;
        let column = ctx.column(*site)??;
        let child = column.items()?;
        let feed = match child.values {
            Values::Struct { .. } => Feed::Records(child),
            Values::Dict { .. }
                if child.record_fields().is_some()
                    || matches!(
                        ctx.record(*site),
                        Some(crate::lane::RecordBinding::Packed(_))
                    ) =>
            {
                Feed::Records(child)
            }
            _ => Feed::Column(child),
        };
        Some((feed, *column))
    }

    pub(super) fn verdict(
        kind: ClosureFunction,
        r: Result<Variable, VMError>,
    ) -> Result<Option<bool>, VMError> {
        r.and_then(|v| match kind {
            ClosureFunction::Some => Ops::truthy(&v, "JumpIfTrue").map(|t| t.then_some(true)),
            ClosureFunction::All => Ops::truthy(&v, "JumpIfFalse").map(|t| (!t).then_some(false)),
            _ => Ops::not(v)
                .and_then(|n| Ops::truthy(&n, "JumpIfFalse"))
                .map(|t| (!t).then_some(false)),
        })
    }
}

impl ClosureFunction {
    pub(super) fn holds(self, trues: usize, total: usize) -> bool {
        match self {
            ClosureFunction::One => trues == 1,
            ClosureFunction::Some => trues > 0,
            ClosureFunction::All => trues == total,
            _ => trues == 0,
        }
    }
}

#[derive(Clone, Copy)]
enum Numbers<'c> {
    Scaled(&'c [i64], &'c [u8]),
    Ints(&'c [i64]),
    Decs(&'c [Decimal]),
    Other(Column<'c>),
}

type Bitmap<'c> = Option<(&'c [u64], usize)>;

struct FoldInput<'c> {
    numbers: Numbers<'c>,
    valid: Bitmap<'c>,
    filter: Option<(&'c [u64], usize, Bitmap<'c>)>,
    default: Option<(i64, u8)>,
}

impl<'c> FoldInput<'c> {
    fn of(
        ctx: &Context<'c>,
        child: &Column<'c>,
        field: (u32, &str),
        filter: Option<(u32, &str)>,
        default: Option<(i64, u8)>,
    ) -> Option<Self> {
        let column = ctx.field(field.0, child, field.1)?;
        let numbers = match column.values {
            Values::Scaled { mant, scale } => Numbers::Scaled(mant, scale),
            Values::I64(values) => Numbers::Ints(values),
            Values::Dec(values) => Numbers::Decs(values),
            _ => Numbers::Other(column),
        };
        let filter = match filter {
            None => None,
            Some((site, key)) => match ctx.field(site, child, key) {
                Some(Column {
                    values: Values::Bool { bits, offset },
                    validity,
                }) => Some((bits, offset, validity)),
                _ => return None,
            },
        };
        Some(Self {
            numbers,
            valid: column.validity,
            filter,
            default,
        })
    }

    #[inline(always)]
    fn number(&self, i: usize) -> Option<(i64, u8)> {
        if let Some((bits, offset)) = self.valid {
            if !Bits::get(bits, offset + i) {
                return self.default;
            }
        }
        match self.numbers {
            Numbers::Scaled(mant, scale) => Scaled::at(mant, scale, i),
            Numbers::Ints(values) => Some((*values.get(i)?, 0)),
            Numbers::Decs(values) => Scaled::parts(values.get(i)?),
            Numbers::Other(column) => Executor::child_number(&column, i),
        }
    }

    fn decimal(&self, i: usize) -> Option<Decimal> {
        let valid = self
            .valid
            .is_none_or(|(bits, offset)| Bits::get(bits, offset + i));
        match (valid, self.numbers) {
            (true, Numbers::Decs(values)) => values.get(i).copied(),
            (true, Numbers::Other(column)) => column.number(i),
            _ => self.number(i).map(|(m, s)| Scaled::decimal(m, s)),
        }
    }

    fn exact(&self, function: InternalFunction, a: usize, b: usize) -> Option<Decimal> {
        (a..b).all(|i| self.kept(i).is_some()).then_some(())?;
        let kept = (a..b).filter(|i| self.kept(*i) == Some(true));
        Executor::reduce_exact(function, kept.map(|i| self.decimal(i)))
    }

    #[inline(always)]
    fn kept(&self, i: usize) -> Option<bool> {
        let Some((bits, offset, valid)) = self.filter else {
            return Some(true);
        };
        if let Some((mask, at)) = valid {
            if !Bits::get(mask, at + i) {
                return None;
            }
        }
        Some(Bits::get(bits, offset + i))
    }

    #[inline(always)]
    fn accumulate(acc: (i64, u8), x: (i64, u8)) -> Option<(i64, u8)> {
        match (acc.0 == 0, x.0 == 0, acc.1 == x.1) {
            (true, _, _) => Some(x),
            (false, true, _) => Some(acc),
            (false, false, true) => Some((acc.0.checked_add(x.0)?, acc.1)),
            (false, false, false) => Scaled::add(acc, x, false),
        }
    }

    #[inline(always)]
    fn sum_scaled(mant: &[i64], scale: &[u8]) -> Option<(i64, u8)> {
        let mut acc = (0i64, 0u8);
        for (m, s) in mant.iter().zip(scale) {
            // The accumulator always has a representable scale. Keep
            // equal-scale addition free of per-element conversion.
            acc = match *s == acc.1 {
                true => (acc.0.checked_add(*m)?, acc.1),
                false => Self::accumulate(acc, Scaled::normalize(*m, *s))?,
            };
        }
        Some(acc)
    }

    #[inline(always)]
    fn walk(
        &self,
        a: usize,
        b: usize,
        number: impl Fn(usize) -> Option<(i64, u8)>,
    ) -> Option<(i64, u8)> {
        let mut acc = (0i64, 0u8);
        for i in a..b {
            if !self.kept(i)? {
                continue;
            }
            let valid = self
                .valid
                .is_none_or(|(bits, offset)| Bits::get(bits, offset + i));
            let x = match valid {
                true => number(i)?,
                false => self.default?,
            };
            acc = match x.1 == acc.1 {
                true => (acc.0.checked_add(x.0)?, acc.1),
                false => Self::accumulate(acc, x)?,
            };
        }
        Some(acc)
    }
}

#[cfg(test)]
mod selection_tests {
    use super::*;
    use crate::context::EvaluationContext;
    use crate::lane::{
        Binding, Columns, LaneProgram, LaneRunner, Output, PackedAccess, PackedRead, PackedView,
        Projected, Projection, RecordBinding, Region, Term, Word,
    };
    use crate::Scope;
    use serde_json::json;
    use std::cell::RefCell;

    struct Fields<'a> {
        plan: &'a PackedRead,
        column: Column<'a>,
        used: RefCell<Vec<u32>>,
    }

    impl PackedView for Fields<'_> {
        fn forwarded(&self) -> bool {
            false
        }
        fn element_receivers(&self) -> bool {
            false
        }

        fn projection(&self, site: u32) -> Option<Projection<'_>> {
            let path = self.plan.paths().iter().find(|p| p.site == site)?;
            self.used.borrow_mut().push(site);
            Some(Projection {
                fields: path.keys.len(),
                read: Projected::Column(self.column),
            })
        }

        fn receiver(&self, _: usize, _: usize, _: usize) -> Variable {
            panic!("scalar field")
        }
        fn item(&self, _: usize, _: usize, _: usize) -> Variable {
            panic!("whole item")
        }
        fn list(&self, _: usize, _: usize, _: usize) -> Variable {
            panic!("whole list")
        }
    }

    // Match the binding owner. Ask Lane for the sealed access proof
    // first, then install only its element projections on the list slot.
    fn selected(
        runner: &mut LaneRunner,
        code: &LaneProgram,
        columns: &Columns,
        packed: Option<Column<'_>>,
        rows: &[usize],
        outputs: &mut Vec<Output>,
    ) -> Vec<(usize, usize)> {
        let p = code.program();
        let mut sites = LaneRunner::bindings(p, &|key| columns.bind(key));
        let proof = p.packed_reads(&sites, columns.len(), |_| None);
        let plan = proof[0].as_ref().expect("projected filter and consumers");
        assert_eq!(plan.access(), PackedAccess::Fields);
        assert!(plan.paths().len() >= 2);
        for path in plan.paths() {
            assert!(path.element);
            assert_eq!(path.keys.len(), 1);
            assert_eq!(path.keys[0].as_ref(), "v");
        }
        let view = packed.map(|column| Fields {
            plan,
            column,
            used: RefCell::default(),
        });
        let mut records = Vec::new();
        if let Some(view) = &view {
            records.push((0, RecordBinding::Packed(view)));
            for path in plan.paths() {
                sites[path.site as usize] = Binding::Column(0);
            }
        }
        let mut faults = Vec::new();
        runner.evaluate_records(
            code,
            &EvaluationContext::default(),
            &vec![Scope::default(); columns.rows],
            columns,
            &sites,
            &records,
            Some(rows),
            outputs,
            |at, site, _| faults.push((at, site)),
        );
        if let Some(view) = &view {
            let used = view.used.borrow();
            assert!(
                plan.paths().iter().all(|p| used.contains(&p.site)),
                "{used:?}"
            );
        }
        let items = if rows.len() <= Word::LANES {
            &runner.frames[0].items
        } else {
            &runner.wide[0].items
        };
        assert!(
            items.has_rows(0, items.len()),
            "a filter retained item positions"
        );
        assert!(!(0..items.len()).any(|i| matches!(items.value(i), Some(Variable::Object(_)))));
        faults.sort_unstable();
        faults
    }

    #[test]
    fn revived_null_does_not_decode_surviving_dictionary_or_struct_selections() {
        let plan = Region::named(
            &[
                ("kept".into(), Term::text("filter(xs, #.v > 0)")),
                ("values".into(), Term::text("map(kept, #.v)")),
                ("size".into(), Term::text("len(kept)")),
                ("other".into(), Term::text("map([1], # + 2)")),
            ],
            &[false, true, true, true],
        )
        .unwrap();
        let physical = Column::new(Values::I64(&[-1, 33, 11]));
        let fields = [("v", physical)];
        let records = Column::new(Values::Struct {
            fields: &fields,
            len: 3,
        });
        let keys = &[2, 0, 1];
        let dictionary = Column::new(Values::Dict {
            keys,
            values: (&records).into(),
        });
        let projected = Column::new(Values::Dict {
            keys,
            values: (&physical).into(),
        });
        let fields = [("v", Column::new(Values::I64(&[11, -1, 33])))];
        let plain = Column::new(Values::Struct {
            fields: &fields,
            len: 3,
        });
        let columns = |child| {
            Columns::new(3).column(
                "xs",
                Column::with_validity(
                    Values::List {
                        offsets: &[0, 2, 2, 3],
                        child,
                    },
                    &[0b101],
                    0,
                ),
            )
        };
        let coded = columns((&dictionary).into());
        let raw = columns((&plain).into());
        let long: Vec<_> = [2, 1, 0].into_iter().cycle().take(1031).collect();
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        for code in [&plan, &plan.specialize_columns(&coded).unwrap()] {
            let p = code.program();
            assert!(p
                .steps
                .iter()
                .any(|s| matches!(&s.op, Op::Closure(c) if c.select)));
            assert_eq!(p.projected[0].reg, p.outputs[2]);
            for (columns, field) in [
                (&coded, Some(projected)),
                (&raw, None),
                (&coded, Some(projected)),
            ] {
                for rows in [&[0, 2][..], &[1, 2, 0], &[2, 1, 0], &long, &[2, 0]] {
                    let faults = selected(&mut runner, code, columns, field, rows, &mut outputs);
                    let mut expected = Vec::new();
                    for (at, &row) in rows.iter().enumerate() {
                        if row == 1 {
                            expected.extend([(at, 0), (at, 1), (at, 2)]);
                            assert!(outputs[0].variable(at).is_none());
                            assert!(outputs[1].variable(at).is_none());
                        } else {
                            let n = if row == 0 { 11 } else { 33 };
                            assert_eq!(
                                outputs[0].variable(at).unwrap().unwrap().to_value(),
                                json!([n])
                            );
                            assert_eq!(outputs[1].variable(at).unwrap().unwrap().to_value(), 1);
                        }
                        assert_eq!(
                            outputs[2].variable(at).unwrap().unwrap().to_value(),
                            json!([3])
                        );
                    }
                    assert_eq!(faults, expected);
                }
            }
        }
    }

    #[test]
    fn nested_selections_preserve_item_codes_masks_and_conditional_consumers() {
        let code = Region::named(
            &[
                (
                    "live".into(),
                    Term::text("filter(xs ?? [], (#.v ?? 0) > 0)"),
                ),
                (
                    "kept".into(),
                    Term::text("filter(live, #.v == 20 ? 1 + {} : #.v > 1)"),
                ),
                ("values".into(), Term::text("gate ? map(kept, #.v) : [99]")),
                ("size".into(), Term::text("len(kept)")),
                ("prior".into(), Term::text("len(live)")),
            ],
            &[false, false, true, true, true],
        )
        .unwrap();
        let physical = Column::new(Values::I64(&[-1, 33, 11, 20]));
        let fields = [("v", physical)];
        let records = Column::new(Values::Struct {
            fields: &fields,
            len: 4,
        });
        let keys = &[2, 0, 1, 3, 2, 2, -1, 1, 3];
        let child = Column::with_validity(
            Values::Dict {
                keys,
                values: (&records).into(),
            },
            &[0b1_1101_1111],
            0,
        );
        let projected = Column::new(Values::Dict {
            keys,
            values: (&physical).into(),
        });
        let xs = Column::with_validity(
            Values::List {
                offsets: &[0, 2, 2, 3, 5, 8, 9],
                child: (&child).into(),
            },
            &[0b11_1101],
            0,
        );
        let columns = Columns::new(6).column("xs", xs).column(
            "gate",
            Column::new(Values::Bool {
                bits: &[0b01_1111],
                offset: 0,
            }),
        );
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        let rows = [4, 5, 3, 1, 2, 3, 0, 5];
        for plan in [&code, &code.specialize_columns(&columns).unwrap()] {
            let n = plan
                .program()
                .steps
                .iter()
                .filter(|s| matches!(&s.op, Op::Closure(c) if c.select))
                .count();
            assert_eq!(n, 2);
            let faults = selected(
                &mut runner,
                plan,
                &columns,
                Some(projected),
                &rows,
                &mut outputs,
            );
            let mut expected = Vec::new();
            for (at, row) in rows.into_iter().enumerate() {
                let prior = [1, 0, 1, 2, 1, 1][row];
                assert_eq!(outputs[2].variable(at).unwrap().unwrap().to_value(), prior);
                if row == 3 || row == 5 {
                    expected.push((at, 1));
                    if row == 3 {
                        expected.push((at, 2));
                        assert!(outputs[0].variable(at).is_none());
                    } else {
                        assert_eq!(
                            outputs[0].variable(at).unwrap().unwrap().to_value(),
                            json!([99])
                        );
                    }
                    expected.push((at, 3));
                    assert!(outputs[1].variable(at).is_none());
                } else {
                    let want = match row {
                        0 => json!([11]),
                        1 => json!([]),
                        _ => json!([33]),
                    };
                    assert_eq!(outputs[0].variable(at).unwrap().unwrap().to_value(), want);
                    assert_eq!(
                        outputs[1].variable(at).unwrap().unwrap().to_value(),
                        usize::from(row != 1)
                    );
                }
            }
            assert_eq!(faults, expected);
        }
    }

    #[test]
    fn escaping_filter_keeps_records_and_ordinary_guarded_consumption() {
        let code = Region::named(
            &[
                ("kept".into(), Term::text("filter(xs, #.v > 0)")),
                ("values".into(), Term::text("map(kept ?? [], #.v)")),
            ],
            &[true, true],
        )
        .unwrap();
        let fields = [("v", Column::new(Values::I64(&[11, 33])))];
        let records = Column::new(Values::Struct {
            fields: &fields,
            len: 2,
        });
        let child = Column::new(Values::Dict {
            keys: &[1, 0],
            values: (&records).into(),
        });
        let xs = Column::with_validity(
            Values::List {
                offsets: &[0, 1, 1, 2],
                child: (&child).into(),
            },
            &[0b101],
            0,
        );
        let columns = Columns::new(3).column("xs", xs);
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        for plan in [&code, &code.specialize_columns(&columns).unwrap()] {
            let p = plan.program();
            assert!(p.steps.iter().any(|s| matches!(
                &s.op, Op::Closure(c) if c.kind == ClosureFunction::Filter && !c.select
            )));
            let sites = LaneRunner::bindings(p, &|key| columns.bind(key));
            assert!(p.packed_reads(&sites, 1, |_| None)[0].is_none());
            let mut faults = Vec::new();
            runner.evaluate_columns_many(
                plan,
                &EvaluationContext::default(),
                &columns,
                &mut outputs,
                |at, site, _| faults.push((at, site)),
            );
            assert_eq!(faults, [(1, 0)]);
            let items = &runner.wide[0].items;
            assert!(!items.has_rows(0, items.len()));
            for (at, n) in [(0, 33), (2, 11)] {
                assert_eq!(
                    outputs[0].variable(at).unwrap().unwrap().to_value(),
                    json!([{"v": n}])
                );
                assert_eq!(
                    outputs[1].variable(at).unwrap().unwrap().to_value(),
                    json!([n])
                );
            }
            assert!(outputs[0].variable(1).is_none());
            assert_eq!(
                outputs[1].variable(1).unwrap().unwrap().to_value(),
                json!([])
            );
        }
    }
}
