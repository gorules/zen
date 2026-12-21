mod closure;
mod context;
mod date;
mod export;
mod frame;
mod load;
mod number;
mod switch;
mod text;
pub(super) mod workspace;

use crate::context::EvaluationContext;
use crate::functions::{FunctionKind, InternalFunction};
use crate::lane::builtins::{Arg, Builtins, Out};
use crate::lane::date::{Date, DynamicVariableExt};
use crate::lane::effect::Effect;
use crate::lane::interval::{Interval, IntervalData};
use crate::lane::mask::{LaneSet, Lanes};
use crate::lane::ops::{Ops, Subscript};
use crate::lane::output::Item;
use crate::lane::program::{
    Binary, Const, FetchProjection, Input, Kind, NumCmp, ObjectKey, Op, Operand, Program,
    RecordQuery, Reg,
};
use crate::lane::scaled::Scaled;
use crate::lane::RecordBinding;
use crate::variable::Variable;
use rust_decimal::Decimal;
use zen_types::symbol::Symbol;

pub use context::Context;
pub use frame::{CallFault, Fallbacks, Fault, Frame};

pub(super) type Parent<'a, M> = (&'a Frame<M>, &'a [u32], &'a [(Reg, Reg)]);

pub struct Executor;

impl Executor {
    fn member_call<M: LaneSet>(
        dst: Reg,
        kind: &FunctionKind,
        args: &[Input],
        active: M,
        f: &mut Frame<M>,
    ) -> M {
        let (FunctionKind::Internal(InternalFunction::Contains), [Input::Reg(a), b]) = (kind, args)
        else {
            return f.none();
        };
        let constant = match b {
            Input::Const(id) => match f.consts.get(*id as usize).cloned() {
                Some(Variable::String(needle)) => Some(needle),
                _ => return f.none(),
            },
            Input::Reg(r) if f.kind(*r) == Kind::Str => None,
            Input::Reg(_) => return f.none(),
        };
        let (mut word, mut done) = (f.none(), f.none());
        for lane in Lanes::of(active) {
            let needle: &str = match (&constant, b) {
                (Some(needle), _) => needle.as_str(),
                (None, Input::Reg(r)) if !f.generic(*r, lane) => f.text_at(*r, lane),
                _ => continue,
            };
            let needle_bytes = needle.as_bytes();
            if f.kind(*a) == Kind::List && !f.generic(*a, lane) {
                let (lo, hi) = f.lists[f.at(*a, lane)];
                let mut hit = Some(false);
                for i in lo as usize..hi as usize {
                    match f.items.get(i) {
                        Item::Text(x, y) => {
                            if f.arena.as_bytes().get(x as usize..y as usize) == Some(needle_bytes)
                            {
                                hit = Some(true);
                                break;
                            }
                        }
                        Item::Value(Variable::String(s)) if s.as_str() == needle => {
                            hit = Some(true);
                            break;
                        }
                        Item::Value(Variable::Dynamic(_)) => {
                            hit = None;
                            break;
                        }
                        _ => {}
                    }
                }
                if let Some(hit) = hit {
                    word.put(lane, hit);
                    done.set(lane);
                }
                continue;
            }
            if !f.generic(*a, lane) {
                continue;
            }
            let Variable::Array(items) = &f.regs[f.at(*a, lane)] else {
                continue;
            };
            let items = items.borrow();
            if items
                .iter()
                .any(|item| matches!(item, Variable::Dynamic(_)))
            {
                continue;
            }
            word.put(
                lane,
                items
                    .iter()
                    .any(|item| matches!(item, Variable::String(s) if s.as_str() == needle)),
            );
            done.set(lane);
        }
        match f.kind(dst) {
            Kind::Bool => {
                let d = dst as usize;
                f.bits[d] = (f.bits[d] & !done) | word;
                f.boxed[d] &= !done;
            }
            _ => {
                for lane in Lanes::of(done) {
                    f.set(dst, lane, Variable::Bool(word.get(lane)));
                }
            }
        }
        done
    }

    fn length_call<M: LaneSet>(
        dst: Reg,
        kind: &FunctionKind,
        args: &[Input],
        active: M,
        f: &mut Frame<M>,
    ) -> M {
        let (FunctionKind::Internal(InternalFunction::Len), [Input::Reg(a)]) = (kind, args) else {
            return f.none();
        };
        if f.kind(*a) != Kind::List {
            return f.none();
        }
        let mut done = f.none();
        for lane in Lanes::of(active) {
            if f.generic(*a, lane) {
                continue;
            }
            let (lo, hi) = f.lists[f.at(*a, lane)];
            let n = hi.saturating_sub(lo) as i64;
            match f.kind(dst) {
                Kind::Num => {
                    f.put_scaled(dst, lane, n, 0);
                }
                _ => f.set(dst, lane, Variable::Number(n.into())),
            }
            done.set(lane);
        }
        done
    }

    #[inline]
    fn equal_lane<M: LaneSet>(
        f: &Frame<M>,
        a: Reg,
        b: Reg,
        lane: usize,
        context: &EvaluationContext,
    ) -> Option<bool> {
        let typed = |reg: Reg, value: &Variable| match (f.kind(reg), value) {
            (Kind::List, _) => Some(false),
            (Kind::Str, Variable::String(s)) => Some(f.text_at(reg, lane) == s.as_str()),
            (Kind::Str, Variable::Dynamic(_)) => None,
            (Kind::Str, _) => Some(false),
            (Kind::Num, Variable::Number(n)) => Some(Ops::same_number(&f.number(reg, lane), n)),
            (Kind::Num, _) => Some(false),
            (Kind::Bool, Variable::Bool(x)) => Some(f.bits[reg as usize].get(lane) == *x),
            (Kind::Bool, _) => Some(false),
            (Kind::Date, Variable::Dynamic(d)) => {
                Some(d.as_date() == Some(f.dates[f.at(reg, lane)]))
            }
            (Kind::Date, value @ Variable::String(_)) => {
                Some(f.dates[f.at(reg, lane)].matches(value, context))
            }
            (Kind::Date, _) => Some(false),
            _ => None,
        };
        match (f.generic(a, lane), f.generic(b, lane)) {
            (true, true) => Some(Ops::equal(
                &f.regs[f.at(a, lane)],
                &f.regs[f.at(b, lane)],
                context,
            )),
            (false, true) => typed(a, &f.regs[f.at(b, lane)]),
            (true, false) => typed(b, &f.regs[f.at(a, lane)]),
            (false, false) => match (f.kind(a), f.kind(b)) {
                (Kind::List, _) | (_, Kind::List) => Some(false),
                (Kind::Str, Kind::Str) => Some(f.text_at(a, lane) == f.text_at(b, lane)),
                (Kind::Num, Kind::Num) => {
                    Some(Ops::same_number(&f.number(a, lane), &f.number(b, lane)))
                }
                (Kind::Bool, Kind::Bool) => {
                    Some(f.bits[a as usize].get(lane) == f.bits[b as usize].get(lane))
                }
                (Kind::Date, Kind::Date) => Some(f.dates[f.at(a, lane)] == f.dates[f.at(b, lane)]),
                _ => None,
            },
        }
    }

    fn date_in<M: LaneSet>(
        dst: Reg,
        a: Reg,
        b: Reg,
        active: M,
        f: &mut Frame<M>,
        context: &EvaluationContext,
    ) -> M {
        let mut done = f.none();
        for lane in Lanes::of(active) {
            if !f.generic(b, lane) {
                continue;
            }
            let Some(date) = Self::date_at(f, a, lane) else {
                continue;
            };
            let hit = match &f.regs[f.at(b, lane)] {
                Variable::Dynamic(d) => match d.as_any().downcast_ref::<Interval>() {
                    Some(interval) => interval.includes(IntervalData::Date(date)).ok(),
                    None => None,
                },
                Variable::Array(items) => {
                    Some(items.borrow().iter().any(|b| date.matches(b, context)))
                }
                _ => None,
            };
            if let Some(hit) = hit {
                f.write_bool(dst, lane, hit);
                done.set(lane);
            }
        }
        done
    }

    pub(super) fn any_text<'k, M: LaneSet>(
        f: &mut Frame<M>,
        reg: Reg,
        keys: impl Iterator<Item = &'k [u8]>,
        lanes: M,
    ) -> M {
        let mut found = std::mem::take(&mut f.found);
        let base = reg as usize * f.width;
        let spans = &f.spans[base..base + f.width];
        let arena = f.arena.as_bytes();
        found.read(arena, spans.iter().map(|(a, b)| (*a as usize, *b as usize)));
        let hits = keys.fold(f.none(), |hits, key| {
            hits | found.hits::<M>(key, |lane| {
                arena.get(spans[lane].0 as usize..spans[lane].1 as usize)
            })
        });
        f.found = found;
        hits & lanes
    }

    pub fn blocks(
        total: usize,
        width: usize,
        draws: bool,
        context: &EvaluationContext,
        row: impl Fn(usize) -> usize,
    ) -> smallvec::SmallVec<[(usize, usize); 4]> {
        let mut out = smallvec::SmallVec::new();
        if !draws {
            let mut start = 0;
            while start < total {
                let n = (total - start).min(width);
                out.push((start, n));
                start += n;
            }
            return out;
        }
        let key = |i: usize| context.stream(row(i));
        let cap = crate::lane::Word::LANES.min(width);
        let (mut start, mut n, mut i) = (0usize, 0usize, 0usize);
        while i < total {
            let k = key(i);
            let mut j = i + 1;
            while j < total && j - i < cap && key(j) == k {
                j += 1;
            }
            if n + (j - i) > cap {
                out.push((start, n));
                start = i;
                n = 0;
            }
            n += j - i;
            i = j;
        }
        if n > 0 {
            out.push((start, n));
        }
        out
    }

    pub(super) fn run_dense<M: LaneSet>(
        program: &Program,
        frames: &mut [Frame<M>],
        ctx: &mut Context,
        width: usize,
    ) {
        let Some(frame) = frames.first_mut() else {
            return;
        };
        Self::enter_dense(program, frame, width);
        Self::execute_top(program, frames, ctx);
    }

    pub(super) fn enter_dense<M: LaneSet>(program: &Program, frame: &mut Frame<M>, width: usize) {
        frame.prepare(program, width);
        frame.rows.extend(0..width as u32);
        frame.dense = true;
    }

    // Bind selected rows in the frame itself. Keep arbitrary order and
    // repetitions, including a single nonzero source row.
    pub(super) fn run_selected<M: LaneSet>(
        program: &Program,
        frames: &mut [Frame<M>],
        ctx: &mut Context,
        rows: &[usize],
    ) {
        let Some(frame) = frames.first_mut() else {
            return;
        };
        Self::enter_rows(program, frame, rows.iter().map(|&row| row as u32), true);
        Self::execute_top(program, frames, ctx);
    }

    pub fn execute_top<M: LaneSet>(program: &Program, frames: &mut [Frame<M>], ctx: &mut Context) {
        ctx.reset_receivers();
        Self::execute(program, frames, ctx);
    }

    fn enter_rows<M: LaneSet>(
        program: &Program,
        frame: &mut Frame<M>,
        rows: impl ExactSizeIterator<Item = u32>,
        top: bool,
    ) {
        frame.prepare(program, rows.len());
        frame.rows.extend(rows);
        frame.dense = top
            && frame
                .rows
                .iter()
                .zip(0u32..)
                .fold(0u32, |acc, (r, i)| acc | (r ^ i))
                == 0;
    }

    pub(super) fn enter<M: LaneSet>(
        program: &Program,
        frame: &mut Frame<M>,
        rows: &[u32],
        parent: Option<Parent<M>>,
    ) {
        Self::enter_rows(program, frame, rows.iter().copied(), parent.is_none());
        if let Some((parent, parents, imports)) = parent {
            for (from, to) in imports {
                for (lane, p) in parents.iter().enumerate() {
                    frame.import(*to, lane, parent, *from, *p as usize);
                }
            }
        }
    }

    fn observe_record<M: LaneSet>(
        query: RecordQuery,
        view: &dyn crate::lane::RecordView,
        dst: Reg,
        active: M,
        frame: &mut Frame<M>,
        base: usize,
    ) {
        match query {
            RecordQuery::Type => frame.fill_text(dst, active, "object"),
            RecordQuery::Keys | RecordQuery::KeysAfterWrite => {
                for lane in Lanes::of(active) {
                    let row = base + frame.rows[lane] as usize;
                    let mut keys = view.keys(row);
                    if query == RecordQuery::KeysAfterWrite
                        && !keys
                            .iter()
                            .any(|key| matches!(key, Variable::String(s) if s.as_str() == "$"))
                    {
                        keys.push(Variable::String(Variable::dollar_key()));
                    }
                    frame.set(dst, lane, Variable::from_array(keys));
                }
            }
        }
    }

    // The linked projection proves an exclusive, same-mask chain.
    fn project_fields<M: LaneSet>(
        steps: &mut std::slice::Iter<'_, crate::lane::Step>,
        frame: &mut Frame<M>,
        target: Reg,
        writes: &[Reg],
    ) -> Reg {
        let Some(&last) = writes.last() else {
            return target;
        };
        *steps = steps.as_slice()[writes.len()..].iter();
        frame.views.retain(|r| !writes.contains(r));
        last
    }

    // A packed provider supplies its own prefix at execution. Keep the
    // existing check on every supplied field, unlike a linked target list.
    fn packed_fields<M: LaneSet>(
        steps: &mut std::slice::Iter<'_, crate::lane::Step>,
        frame: &mut Frame<M>,
        mut target: Reg,
        count: usize,
    ) -> Reg {
        for _ in 0..count {
            let Some(crate::lane::Step {
                op: Op::Field { dst, .. },
                ..
            }) = steps.next()
            else {
                unreachable!("sealed packed field")
            };
            target = *dst;
            frame.views.retain(|r| *r != target);
        }
        target
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub(super) fn execute<M: LaneSet>(
        program: &Program,
        frames: &mut [Frame<M>],
        ctx: &mut Context,
    ) {
        let Some((frame, rest)) = frames.split_first_mut() else {
            return;
        };
        let mut steps = program.steps.iter();
        while let Some(step) = steps.next() {
            if program.isolated && matches!(step.op, Op::Stage { .. }) {
                frame.revive(program);
            }
            let active = frame.masks[step.mask as usize] & frame.alive;
            if active.is_empty() {
                continue;
            }
            if !frame.views.is_empty() {
                if let Some(dst) = step.op.dst() {
                    frame.views.retain(|r| *r != dst);
                }
            }
            if !ctx.members.is_empty() {
                match &step.op {
                    Op::Fetch {
                        dst,
                        b,
                        source: Some(site),
                        guarded,
                        ..
                    } => {
                        if let Some((read, fields)) = ctx
                            .member(*site)
                            .and_then(|read| Some((read, read.item_fields()?)))
                        {
                            let target =
                                Self::project_fields(&mut steps, frame, *dst, read.targets());
                            let shared = ctx.sharing(*site);
                            for lane in Lanes::of(active) {
                                let row = ctx.base + frame.rows[lane] as usize;
                                let mut root =
                                    shared.then(|| ctx.receiver(*site, frame.request(lane)));
                                let key = Subscript::Fetch(frame.take(*b, lane), *guarded);
                                let value = read.indexed(row, key, fields, root.as_deref_mut());
                                frame.settle(target, lane, value);
                            }
                            continue;
                        }
                    }
                    Op::Field { src, dst, site, .. } if frame.views.contains(src) => {
                        if let Some(read) = ctx.member(*site) {
                            let fields = read.suffix();
                            let target =
                                Self::project_fields(&mut steps, frame, *dst, read.targets());
                            let origin = ctx.origin(frame.program, *src);
                            for lane in Lanes::of(active) {
                                let item = frame.elements[lane] as usize;
                                let value = read.read(
                                    item,
                                    |column, at| match &origin {
                                        Some(origin) if column.native_receiver() => origin
                                            .projected(
                                                ctx,
                                                frame.request(lane),
                                                frame.rows[lane],
                                                item,
                                                column,
                                                at,
                                                fields,
                                            ),
                                        _ => column.variable(at),
                                    },
                                    std::convert::identity,
                                );
                                frame.set(target, lane, value);
                            }
                            continue;
                        }
                    }
                    _ => {}
                }
            }
            if !ctx.records.is_empty() {
                match &step.op {
                    Op::Env { site, dst, .. } | Op::Path { site, dst, .. }
                        if matches!(ctx.record(*site), Some(RecordBinding::Return)) =>
                    {
                        frame.fill_null(*dst, active);
                        continue;
                    }
                    Op::Env { site, dst, .. } | Op::Path { site, dst, .. } => {
                        if let Some(RecordBinding::Packed(view)) = ctx.record(*site) {
                            if view.forwarded() {
                                frame.fill_null(*dst, active);
                                continue;
                            }
                            let column = ctx.column(*site).flatten().expect("packed list");
                            for lane in Lanes::of(active) {
                                let row = ctx.base + frame.rows[lane] as usize;
                                let value = column
                                    .list_range(row)
                                    .map_or(Variable::Null, |(start, end)| {
                                        view.list(row, start, end)
                                    });
                                frame.set(*dst, lane, value);
                            }
                            continue;
                        }
                    }
                    Op::IndexSource { site, .. }
                        if matches!(ctx.record(*site), Some(RecordBinding::View(_))) =>
                    {
                        continue
                    }
                    Op::Call {
                        kind: FunctionKind::Internal(InternalFunction::Keys),
                        dst,
                        args,
                        ..
                    } if program.element_keys.is_some()
                        && matches!(**args, [Input::Reg(r)] if Some(r) == program.element
                            && frame.views.contains(&r)) =>
                    {
                        if let Some(keys) =
                            program.element_keys.and_then(|site| ctx.item_keys(site))
                        {
                            for lane in Lanes::of(active) {
                                let item = frame.elements[lane] as usize;
                                frame.set(*dst, lane, Variable::from_array(keys.keys(item)));
                            }
                            continue;
                        }
                    }
                    Op::Field { src, dst, site, .. } if frame.views.contains(src) => {
                        if let Some(RecordBinding::Packed(view)) = ctx.record(*site) {
                            if let Some(path) = view.projection(*site) {
                                let parent = ctx.view(frame.program, *src).expect("element view");
                                let target = Self::packed_fields(
                                    &mut steps,
                                    frame,
                                    *dst,
                                    path.fields.saturating_sub(1),
                                );
                                if let crate::lane::Projected::Column(field) = path.read {
                                    Self::element_column(
                                        frame,
                                        (*site, target),
                                        &parent,
                                        &ctx.text(field),
                                        active,
                                    );
                                    continue;
                                }
                                for lane in Lanes::of(active) {
                                    let item = frame.elements[lane] as usize;
                                    let value = if parent.valid(item) {
                                        path.variable(
                                            view,
                                            ctx.base + frame.rows[lane] as usize,
                                            item,
                                        )
                                    } else {
                                        Variable::Null
                                    };
                                    frame.set(target, lane, value);
                                }
                                continue;
                            }
                        }
                    }
                    Op::Fetch {
                        dst,
                        b,
                        source: Some(site),
                        projection,
                        guarded,
                        ..
                    } => {
                        let member = match projection {
                            Some(FetchProjection::Field(key)) => Some(key.as_ref()),
                            _ => None,
                        };
                        if let Some(RecordBinding::Packed(view)) = ctx.record(*site) {
                            let column = ctx.column(*site).flatten().expect("packed list");
                            let child = column.items().expect("packed child");
                            let path = view.projection(*site);
                            let count = path.map_or(usize::from(member.is_some()), |p| p.fields);
                            let target = Self::packed_fields(&mut steps, frame, *dst, count);
                            let field = member
                                .filter(|_| path.is_none())
                                .map(|key| child.field(key));
                            for lane in Lanes::of(active) {
                                let row = ctx.base + frame.rows[lane] as usize;
                                let value = Subscript::Fetch(frame.take(*b, lane), *guarded).item(
                                    column.list_range(row),
                                    |start, item| match field {
                                        _ if !child.valid(item) => Variable::Null,
                                        Some(Some(field)) => field.variable(item),
                                        Some(None) => Variable::Null,
                                        None => match path {
                                            Some(path) => path.variable(view, row, item),
                                            None => view.item(row, start, item),
                                        },
                                    },
                                );
                                frame.settle(target, lane, value);
                            }
                            continue;
                        }
                        if let Some(RecordBinding::View(view)) = ctx.record(*site) {
                            if let Some(FetchProjection::NullTest) = projection {
                                let Some(crate::lane::Step {
                                    op: Op::EqConst { dst, not, .. },
                                    ..
                                }) = steps.next()
                                else {
                                    unreachable!("sealed record null test")
                                };
                                frame.views.retain(|r| *r != *dst);
                                for lane in Lanes::of(active) {
                                    let row = ctx.base + frame.rows[lane] as usize;
                                    let null = match Date::textual(frame.take(*b, lane)) {
                                        Variable::String(key) => {
                                            view.member_is_null(row, key.as_str())
                                        }
                                        _ => true,
                                    };
                                    frame.write_bool(*dst, lane, null != *not);
                                }
                                continue;
                            }
                            let mut target = *dst;
                            if member.is_some() {
                                let Some(crate::lane::Step {
                                    op: Op::Field { dst, .. },
                                    ..
                                }) = steps.next()
                                else {
                                    unreachable!("sealed record projection")
                                };
                                target = *dst;
                                frame.views.retain(|r| *r != target);
                            }
                            for lane in Lanes::of(active) {
                                let row = ctx.base + frame.rows[lane] as usize;
                                let value = match Date::textual(frame.take(*b, lane)) {
                                    Variable::String(key) => view.member(row, key.as_str(), member),
                                    _ => Variable::Null,
                                };
                                frame.set(target, lane, value);
                            }
                            continue;
                        }
                    }
                    // A record view is dense and the site proof only admits
                    // LoadEq against null. Missing and nullable inputs keep
                    // the ordinary column or scope implementation.
                    Op::LoadEq { site, dst, not, .. }
                        if matches!(ctx.record(*site), Some(RecordBinding::View(_))) =>
                    {
                        frame.fill_bool(*dst, active, *not);
                        continue;
                    }
                    Op::LoadCall(c) => {
                        if let Some(query) = c.query {
                            if let Some(RecordBinding::View(view)) = ctx.record(c.site) {
                                Self::observe_record(query, view, c.dst, active, frame, ctx.base);
                                continue;
                            }
                        }
                    }
                    Op::GuardedRecord {
                        site,
                        query,
                        out,
                        skip,
                        ..
                    } => {
                        if let Some(RecordBinding::View(view)) = ctx.record(*site) {
                            frame.views.retain(|r| *r != *out);
                            Self::observe_record(*query, view, *out, active, frame, ctx.base);
                            steps = steps.as_slice()[*skip..].iter();
                            continue;
                        }
                    }
                    _ => {}
                }
            }
            Self::step(&step.op, active, frame, rest, ctx);
        }
        if program.isolated {
            frame.finish_isolated(program);
        }
    }

    pub(super) fn step<M: LaneSet>(
        op: &Op,
        active: M,
        f: &mut Frame<M>,
        rest: &mut [Frame<M>],
        ctx: &mut Context,
    ) {
        match op {
            Op::Const { dst, id } if matches!(f.kind(*dst), Kind::Num | Kind::Bool) => {
                match (f.kind(*dst), &f.consts[*id as usize]) {
                    (Kind::Num, Variable::Number(n)) => f.fill_num(*dst, active, *n),
                    (Kind::Bool, Variable::Bool(b)) => f.fill_bool(*dst, active, *b),
                    _ => Self::cold(op, active, f, rest, ctx),
                }
            }
            Op::Branch {
                cond,
                opcode,
                on_true,
                on_false,
            } => {
                let (t, e) = f.split(*cond, active, opcode);
                f.masks[*on_true as usize] = t;
                f.masks[*on_false as usize] = e;
            }
            Op::Merge { dst, mask, a, b }
                if f.kind(*dst) == Kind::Bool
                    && f.kind(*a) == Kind::Bool
                    && f.kind(*b) == Kind::Bool =>
            {
                let m = f.masks[*mask as usize];
                let (ta, tb) = (active & m, active & !m);
                let (d, ra, rb) = (*dst as usize, *a as usize, *b as usize);
                let bits = (f.bits[ra] & ta) | (f.bits[rb] & tb);
                let boxed = (f.boxed[ra] & ta) | (f.boxed[rb] & tb);
                for lane in Lanes::of(boxed) {
                    let src = if ta.get(lane) { *a } else { *b };
                    let v = f.take(src, lane);
                    let at = f.at(*dst, lane);
                    f.regs[at] = v;
                }
                f.bits[d] = (f.bits[d] & !active) | bits;
                f.boxed[d] = (f.boxed[d] & !active) | boxed;
            }
            Op::Stage { index } => {
                f.position = frame::Position {
                    stage: *index,
                    site: *index,
                }
            }
            Op::FaultSite { index } => f.position.site = *index,
            Op::Num { dst, op, a, b } => Self::num(*op, *dst, *a, *b, active, f),
            Op::Quotient {
                dst,
                a,
                b,
                places,
                rest,
            } => {
                let done = Self::quotient(*dst, *a, *b, *places, active, f);
                f.masks[*rest as usize] = active & !done;
            }
            Op::Cmp { dst, op, a, b } => Self::cmp(*op, *dst, *a, *b, active, f, ctx.context),
            Op::Env { site, dst, .. } | Op::Path { site, dst, .. }
                if ctx.column(*site).is_some() =>
            {
                Self::column_load(site, dst, active, f, ctx)
            }
            Op::Env { dst, key, site } => Self::env(dst, key, site, active, f, ctx),
            Op::Path { dst, path, site } => Self::path(dst, path, site, active, f, ctx),
            Op::Indexed {
                dst,
                path,
                at,
                site,
            } => match ctx.column(*site) {
                Some(Some(column)) => {
                    if let Some(read) = ctx.member(*site) {
                        if let Some(fields) = read.item_fields() {
                            let crate::compiler::FetchFastTarget::Number(index) = &path[*at] else {
                                unreachable!("linked static subscript")
                            };
                            let shared = ctx.sharing(*site);
                            for lane in Lanes::of(active) {
                                let row = ctx.base + f.rows[lane] as usize;
                                let mut root = shared.then(|| ctx.receiver(*site, f.request(lane)));
                                let result = read.indexed(
                                    row,
                                    Subscript::Static(*index),
                                    fields,
                                    root.as_deref_mut(),
                                );
                                f.settle(*dst, lane, result);
                            }
                            return;
                        }
                        Self::column_load(site, dst, active, f, ctx)
                    } else {
                        Self::indexed(*dst, column, &path[*at..], active, f, ctx, *site)
                    }
                }
                Some(None) => f.fill_null(*dst, active),
                None => Self::path(dst, path, site, active, f, ctx),
            },
            Op::Field {
                dst,
                src,
                key,
                site,
                nested,
            } if f.views.contains(src) => {
                Self::view_field(dst, src, key, (*site, *nested), active, f, ctx)
            }
            Op::Field {
                dst,
                src,
                key,
                site,
                ..
            } => Self::field(dst, src, key, site, active, f),
            Op::LoadEq {
                dst,
                load,
                site,
                id,
                not,
            } => Self::load_eq(dst, load, site, id, not, active, f, ctx),
            Op::LoadIn { dst, a, load, site } => Self::load_in(dst, a, load, site, active, f, ctx),
            Op::Coalesce { dst, a, id } => Self::coalesce(dst, a, id, active, f),
            Op::LoadCall(c) => Self::load_call(c, active, f, ctx),
            Op::Fold(fold) => Self::fold(fold, active, f, ctx),
            Op::Switch(switch) => Self::switch(switch, active, f, ctx),
            _ => Self::cold(op, active, f, rest, ctx),
        }
    }

    fn date_compare<M: LaneSet>(
        dst: Reg,
        a: Reg,
        b: Reg,
        c: crate::compiler::Compare,
        active: M,
        f: &mut Frame<M>,
    ) -> M {
        let (mut word, mut fast) = (f.none(), f.none());
        let typed = match (f.kind(a), f.kind(b)) {
            (Kind::Date, Kind::Date) => active & !f.boxed[a as usize] & !f.boxed[b as usize],
            _ => f.none(),
        };
        let (base_a, base_b) = (f.at(a, 0), f.at(b, 0));
        for lane in Lanes::of(typed) {
            word.put(
                lane,
                Ops::ordered(&f.dates[base_a + lane], &f.dates[base_b + lane], c),
            );
        }
        fast |= typed;
        for lane in Lanes::of(active & !typed) {
            let (Some(x), Some(y)) = (Self::date_at(f, a, lane), Self::date_at(f, b, lane)) else {
                continue;
            };
            word.put(lane, Ops::ordered(&x, &y, c));
            fast.set(lane);
        }
        match f.kind(dst) {
            Kind::Bool => {
                let d = dst as usize;
                f.bits[d] = (f.bits[d] & !fast) | (word & fast);
                f.boxed[d] &= !fast;
            }
            _ => {
                for lane in Lanes::of(fast) {
                    f.set(dst, lane, Variable::Bool(word.get(lane)));
                }
            }
        }
        fast
    }

    #[inline(never)]
    fn static_object<M: LaneSet>(
        dst: Reg,
        pairs: &[(ObjectKey, Reg)],
        active: M,
        f: &mut Frame<M>,
    ) -> bool {
        if pairs.len() >= 32 {
            return false;
        }
        let mut template = crate::variable::VariableMap::with_capacity(pairs.len());
        for (key, _) in pairs.iter().rev() {
            let ObjectKey::Static(key) = key else {
                return false;
            };
            template.insert(Symbol::from(key.as_ref()), Variable::Null);
        }
        let Some(shape) = template
            .shape()
            .filter(|_| template.len() == pairs.len())
            .cloned()
        else {
            return false;
        };
        for lane in Lanes::of(active) {
            let values: Vec<Variable> = pairs.iter().rev().map(|(_, v)| f.take(*v, lane)).collect();
            f.set(
                dst,
                lane,
                Variable::from_object(crate::variable::VariableMap::from_shape(
                    shape.clone(),
                    values,
                )),
            );
        }
        true
    }

    fn boxed_call<M: LaneSet>(
        dst: Reg,
        kind: &FunctionKind,
        args: &[Input],
        active: M,
        f: &mut Frame<M>,
    ) -> M {
        let FunctionKind::Internal(function) = kind else {
            return f.none();
        };
        let mut done = f.none();
        match (function, args) {
            (InternalFunction::Contains, [Input::Reg(a), Input::Const(id)])
                if f.kind(*a) == Kind::Dyn =>
            {
                let Variable::String(needle) = f.consts[*id as usize].clone() else {
                    return done;
                };
                for lane in Lanes::of(active) {
                    let found = f.with(*a, lane, |value| match value {
                        Variable::String(text) => Some(text.contains(needle.as_ref() as &str)),
                        Variable::Array(items) => {
                            let items = items.borrow();
                            items
                                .iter()
                                .all(|item| matches!(item, Variable::String(_) | Variable::Null))
                                .then(|| items.iter().any(|item| matches!(item, Variable::String(text) if text.as_ref() as &str == needle.as_ref() as &str)))
                        }
                        _ => None,
                    });
                    if let Some(found) = found {
                        f.write_bool(dst, lane, found);
                        done.set(lane);
                    }
                }
            }
            (InternalFunction::Len, [Input::Reg(a)]) if f.kind(*a) == Kind::Dyn => {
                for lane in Lanes::of(active) {
                    let len = f.with(*a, lane, |value| match value {
                        Variable::String(text) => Some(text.len()),
                        Variable::Array(items) => Some(items.borrow().len()),
                        _ => None,
                    });
                    if let Some(len) = len {
                        f.write_num(dst, lane, Decimal::from(len));
                        done.set(lane);
                    }
                }
            }
            _ => {}
        }
        done
    }

    fn identity_call<M: LaneSet>(
        dst: Reg,
        kind: &FunctionKind,
        args: &[Input],
        active: M,
        f: &mut Frame<M>,
    ) -> M {
        let (FunctionKind::Internal(InternalFunction::Bool), [Input::Reg(a)]) = (kind, args) else {
            return f.none();
        };
        let (a, d) = (*a as usize, dst as usize);
        if f.kind(a as Reg) != Kind::Bool || f.kind(dst) != Kind::Bool {
            return f.none();
        }
        let lanes = active & !f.boxed[a];
        let bits = f.bits[a];
        f.bits[d] = (bits & lanes) | (f.bits[d] & !lanes);
        f.boxed[d] &= !lanes;
        lanes
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub(super) fn cold<M: LaneSet>(
        op: &Op,
        active: M,
        f: &mut Frame<M>,
        rest: &mut [Frame<M>],
        ctx: &mut Context,
    ) {
        match op {
            Op::Const { dst, id } => {
                let r = *dst as usize;
                let pinned = f.fixed[r];
                let missing = match pinned {
                    true => active & !f.filled[r],
                    false => active,
                };
                if missing.any() {
                    let v = f.consts[*id as usize].clone();
                    match (f.kind(*dst), &v) {
                        (Kind::Str, Variable::String(text)) => {
                            let start = f.arena.len() as u32;
                            f.arena.push_str(text);
                            let span = (start, f.arena.len() as u32);
                            for lane in Lanes::of(missing) {
                                let at = f.at(*dst, lane);
                                f.spans[at] = span;
                            }
                            f.boxed[r] &= !missing;
                        }
                        _ => {
                            for lane in Lanes::of(missing) {
                                let value = match pinned {
                                    true => v.clone(),
                                    false => v.deep_clone(),
                                };
                                f.set(*dst, lane, value);
                            }
                        }
                    }
                    if pinned {
                        f.filled[r] |= missing;
                    }
                }
            }
            Op::SelectConst { dst, cond, a, b } => {
                let (va, vb) = (f.consts[*a as usize].clone(), f.consts[*b as usize].clone());
                let (mut t, mut e) = (f.none(), f.none());
                let mut slow = active;
                if f.kind(*cond) == Kind::Bool {
                    let boxed = f.boxed[*cond as usize];
                    let bits = f.bits[*cond as usize];
                    t = active & !boxed & bits;
                    e = active & !boxed & !bits;
                    slow = active & boxed;
                }
                for lane in Lanes::of(slow) {
                    match f.with(*cond, lane, |v| Ops::truthy(v, "JumpIfFalse")) {
                        Ok(true) => t.set(lane),
                        Ok(false) => e.set(lane),
                        Err(err) => f.fail(lane, err),
                    }
                }
                let all = M::all(f.width);
                if slow.is_empty() && (t | e) == all && f.select_const(*dst, t, &va, &vb) {
                    return;
                }
                for (lanes, v) in [(t, va), (e, vb)] {
                    match (f.kind(*dst), v) {
                        (Kind::Num, Variable::Number(n)) => f.fill_num(*dst, lanes, n),
                        (Kind::Str, Variable::String(text)) => f.fill_text(*dst, lanes, &text),
                        (Kind::Bool, Variable::Bool(b)) => f.fill_bool(*dst, lanes, b),
                        (_, v) => {
                            for lane in Lanes::of(lanes) {
                                f.set(*dst, lane, v.clone());
                            }
                        }
                    }
                }
            }
            Op::Not { dst, a } if f.kind(*a) == Kind::Bool && f.kind(*dst) == Kind::Bool => {
                let (d, r) = (*dst as usize, *a as usize);
                let fast = active & !f.boxed[r];
                f.bits[d] = (f.bits[d] & !fast) | (!f.bits[r] & fast);
                f.boxed[d] &= !fast;
                for lane in Lanes::of(active & f.boxed[r]) {
                    let v = Ops::not(f.take(*a, lane));
                    f.settle(*dst, lane, v);
                }
            }
            Op::Not { dst, a } => {
                for lane in Lanes::of(active) {
                    let r = Ops::not(f.take(*a, lane));
                    f.settle(*dst, lane, r);
                }
            }
            Op::NullBranch { a, null, other } => {
                let typed = active & f.typed(*a);
                let (mut n, mut o) = (f.none(), typed);
                for lane in Lanes::of(active & !typed) {
                    match f.with(*a, lane, |v| matches!(v, Variable::Null)) {
                        true => n.set(lane),
                        false => o.set(lane),
                    }
                }
                f.masks[*null as usize] = n;
                f.masks[*other as usize] = o;
            }
            Op::Merge { dst, mask, a, b } => {
                let m = f.masks[*mask as usize];
                let kind = f.kind(*dst);
                let (ta, tb) = match (kind == f.kind(*a), kind == f.kind(*b)) {
                    _ if kind == Kind::Dyn => (f.none(), f.none()),
                    (ka, kb) => (
                        if ka {
                            active & m & f.typed(*a)
                        } else {
                            f.none()
                        },
                        if kb {
                            active & !m & f.typed(*b)
                        } else {
                            f.none()
                        },
                    ),
                };
                if active == M::all(f.width)
                    && (ta | tb) == active
                    && f.select_typed(*dst, *a, *b, m)
                {
                    return;
                }
                if ta.any() {
                    f.copy_typed(*dst, *a, ta);
                }
                if tb.any() {
                    f.copy_typed(*dst, *b, tb);
                }
                for lane in Lanes::of(active & !ta & !tb) {
                    let src = if m.get(lane) { *a } else { *b };
                    let v = f.take(src, lane);
                    f.set(*dst, lane, v);
                }
            }
            Op::Move { dst, src } => {
                let typed = match f.kind(*dst) == f.kind(*src) {
                    true => active & f.typed(*src),
                    false => f.none(),
                };
                if typed.any() {
                    f.copy_typed(*dst, *src, typed);
                }
                for lane in Lanes::of(active & !typed) {
                    let v = f.value(*src, lane);
                    f.set(*dst, lane, v);
                }
            }
            Op::EqConst {
                dst,
                a,
                value,
                id,
                not,
            } => {
                let d = *dst as usize;
                let mut word = f.none();
                let mut slow = active;
                if let (Kind::Bool, Const::Bool(k)) = (f.kind(*a), value) {
                    let r = *a as usize;
                    let bits = if *k { f.bits[r] } else { !f.bits[r] };
                    word = active & !f.boxed[r] & bits;
                    slow = active & f.boxed[r];
                }
                if let (Kind::Str, Const::String(k)) = (f.kind(*a), value) {
                    let fast = active & !f.boxed[*a as usize];
                    word = Self::any_text(f, *a, std::iter::once(k.as_bytes()), fast);
                    slow = active & f.boxed[*a as usize];
                }
                if let (Kind::Num, Const::Number(k)) = (f.kind(*a), value) {
                    let fast = active & !f.boxed[*a as usize];
                    let (done, hits) = Self::scaled_cmp(
                        NumCmp::Equal,
                        Operand::Reg(*a),
                        Operand::Num(*k),
                        fast,
                        f,
                    );
                    word |= hits;
                    for lane in Lanes::of(fast & !done) {
                        if Ops::same_number(&f.number(*a, lane), k) {
                            word.set(lane);
                        }
                    }
                    slow = active & f.boxed[*a as usize];
                }
                if slow.any() {
                    let k = f.consts[*id as usize].clone();
                    let context = ctx.context;
                    for lane in Lanes::of(slow) {
                        if f.with(*a, lane, |v| Ops::equal(v, &k, context)) {
                            word.set(lane);
                        }
                    }
                }
                let word = if *not { !word & active } else { word };
                f.bits[d] = (f.bits[d] & !active) | word;
                f.boxed[d] &= !active;
            }
            Op::InRange {
                dst,
                a,
                lo,
                hi,
                left,
                right,
            } => {
                let interval = Interval {
                    left_bracket: *left,
                    right_bracket: *right,
                    left: IntervalData::Number(*lo),
                    right: IntervalData::Number(*hi),
                };
                let includes = |n: Decimal| {
                    interval
                        .includes(IntervalData::Number(n))
                        .map_err(|err| Ops::error("In", err.to_string()))
                };
                let d = *dst as usize;
                let typed = match f.kind(*a) {
                    Kind::Num => active & !f.boxed[*a as usize],
                    _ => f.none(),
                };
                let (done, mut word) = Self::within(*a, *lo, *hi, *left, *right, typed, f);
                for lane in Lanes::of(typed & !done) {
                    match includes(f.number(*a, lane)) {
                        Ok(h) => word.put(lane, h),
                        Err(e) => f.fail(lane, e),
                    }
                }
                let mut generic = None;
                for lane in Lanes::of(active & !typed) {
                    let r = match f.take(*a, lane) {
                        Variable::Number(n) => includes(n),
                        x => match generic.get_or_insert_with(|| {
                            Ops::interval(
                                &Variable::Number(*lo),
                                &Variable::Number(*hi),
                                *left,
                                *right,
                            )
                        }) {
                            Ok(range) => Ops::membership(x, range, ctx.context),
                            Err(e) => Err(e.clone()),
                        },
                    };
                    match r {
                        Ok(h) => word.put(lane, h),
                        Err(e) => f.fail(lane, e),
                    }
                }
                f.bits[d] = (f.bits[d] & !active) | (word & active);
                f.boxed[d] &= !active;
            }
            Op::EqAny { dst, a, id } => {
                let d = *dst as usize;
                let (done, mut word) = Self::any_number(*a, *id, active, f);
                if let Variable::Array(list) = &f.consts[*id as usize] {
                    let list = list.borrow();
                    let context = ctx.context;
                    for lane in Lanes::of(active & !done) {
                        let hit =
                            f.with(*a, lane, |x| list.iter().any(|k| Ops::equal(x, k, context)));
                        word.put(lane, hit);
                    }
                }
                f.bits[d] = (f.bits[d] & !active) | word;
                f.boxed[d] &= !active;
            }
            Op::InConst { dst, a, id } => {
                let (done, word) = Self::any_number(*a, *id, active, f);
                let d = *dst as usize;
                f.bits[d] = (f.bits[d] & !done) | word;
                f.boxed[d] &= !done;
                for lane in Lanes::of(active & !done) {
                    let x = f.take(*a, lane);
                    let r = Ops::membership(x, &f.consts[*id as usize], ctx.context)
                        .map(Variable::Bool);
                    f.settle(*dst, lane, r);
                }
            }
            Op::RootEnv { dst } => {
                for lane in Lanes::of(active) {
                    let v = ctx.envs.get(ctx.scope_row(f, lane)).materialize();
                    f.set(*dst, lane, v);
                }
            }
            Op::SplitAt {
                dst,
                src,
                separator,
                index,
            } => {
                Self::split_at(*dst, *src, separator, *index, active, f);
            }
            Op::IndexSource { dst, load, site }
            | Op::GuardedRecord {
                dst, load, site, ..
            } => match ctx.column(*site) {
                Some(Some(column))
                    if matches!(op, Op::IndexSource { .. })
                        && (column.items().is_some()
                            || ctx
                                .member(*site)
                                .and_then(|read| read.item_fields())
                                .is_some()) => {}
                Some(_) => Self::column_load(site, dst, active, f, ctx),
                None => match load {
                    crate::lane::program::Load::Env(key) => {
                        Self::env(dst, key, site, active, f, ctx)
                    }
                    crate::lane::program::Load::Path(path) => {
                        Self::path(dst, path, site, active, f, ctx)
                    }
                },
            },
            Op::Fetch {
                dst,
                a,
                b,
                source,
                guarded,
                ..
            } => {
                let list = source
                    .and_then(|site| ctx.column(site).flatten())
                    .and_then(|column| Some((column, column.items()?)));
                if let Some((column, child)) = list {
                    let shared =
                        source.filter(|site| ctx.sharing(*site) && child.native_receiver());
                    for lane in Lanes::of(active) {
                        let row = ctx.base + f.rows[lane] as usize;
                        let r = Subscript::Fetch(f.take(*b, lane), *guarded).item(
                            column.list_range(row),
                            |start, item| {
                                if let Some(site) = shared {
                                    return ctx.receiver(site, f.request(lane)).item(
                                        item - start,
                                        &[],
                                        &child,
                                        item,
                                    );
                                }
                                child.variable(item)
                            },
                        );
                        f.settle(*dst, lane, r);
                    }
                } else {
                    for lane in Lanes::of(active) {
                        let receiver = f.take(*a, lane);
                        let r = Subscript::Fetch(f.take(*b, lane), *guarded).fetch(receiver);
                        f.settle(*dst, lane, r);
                    }
                }
            }
            Op::Negate { dst, a } => Self::negate(*dst, *a, active, f),
            Op::Binary {
                dst,
                op: Binary::Compare(c),
                a,
                b,
            } => {
                let fast = match Self::dated(f, *a) && Self::dated(f, *b) {
                    true => Self::date_compare(*dst, *a, *b, *c, active, f),
                    false => f.none(),
                };
                for lane in Lanes::of(active & !fast) {
                    let (x, y) = (f.take(*a, lane), f.take(*b, lane));
                    match Ops::compared(&x, &y, *c, ctx.context) {
                        Some(hit) => f.set(*dst, lane, Variable::Bool(hit)),
                        None => f.fault(lane, Ops::compare_fault(&x, &y)),
                    }
                }
            }
            Op::Binary {
                dst,
                op: Binary::Equal,
                a,
                b,
            } => {
                let (mut word, mut done) = (f.none(), f.none());
                for lane in Lanes::of(active) {
                    if let Some(hit) = Self::equal_lane(f, *a, *b, lane, ctx.context) {
                        word.put(lane, hit);
                        done.set(lane);
                    }
                }
                match f.kind(*dst) {
                    Kind::Bool => {
                        let d = *dst as usize;
                        f.bits[d] = (f.bits[d] & !done) | word;
                        f.boxed[d] &= !done;
                    }
                    _ => {
                        for lane in Lanes::of(done) {
                            f.set(*dst, lane, Variable::Bool(word.get(lane)));
                        }
                    }
                }
                for lane in Lanes::of(active & !done) {
                    let (x, y) = (f.take(*a, lane), f.take(*b, lane));
                    f.write_bool(*dst, lane, Ops::equal(&x, &y, ctx.context));
                }
            }
            Op::Binary {
                dst,
                op: Binary::Exponent,
                a,
                b,
            } => Self::exponent(*dst, *a, *b, active, f),
            Op::Binary { dst, op, a, b } => {
                let done = match op {
                    Binary::In if Self::dated(f, *a) => {
                        Self::date_in(*dst, *a, *b, active, f, ctx.context)
                    }
                    _ => f.none(),
                };
                for lane in Lanes::of(active & !done) {
                    let (x, y) = (f.take(*a, lane), f.take(*b, lane));
                    let r = match op {
                        Binary::Add => Ops::add(x, y),
                        Binary::Subtract => Ops::subtract(x, y),
                        Binary::Multiply => Ops::multiply(x, y),
                        Binary::Divide => Ops::divide(x, y),
                        Binary::Modulo => Ops::modulo(x, y),
                        Binary::Exponent => unreachable!(),
                        Binary::Equal => Ok(Variable::Bool(Ops::equal(&x, &y, ctx.context))),
                        Binary::In => Ops::membership(x, &y, ctx.context).map(Variable::Bool),
                        Binary::Compare(c) => {
                            Ops::compare(&x, &y, *c, ctx.context).map(Variable::Bool)
                        }
                    };
                    f.settle(*dst, lane, r);
                }
            }
            Op::Interval {
                dst,
                a,
                b,
                left,
                right,
            } => {
                let mut fast = f.none();
                if Self::dated(f, *a) && Self::dated(f, *b) {
                    let mut last: Option<(Date, Date, Variable)> = None;
                    for lane in Lanes::of(active) {
                        let (Some(x), Some(y)) =
                            (Self::date_at(f, *a, lane), Self::date_at(f, *b, lane))
                        else {
                            continue;
                        };
                        let value = match &last {
                            Some((lo, hi, value))
                                if Self::same_date(lo, &x) && Self::same_date(hi, &y) =>
                            {
                                value.clone()
                            }
                            _ => {
                                let value = Variable::Dynamic(std::rc::Rc::new(Interval {
                                    left_bracket: *left,
                                    right_bracket: *right,
                                    left: IntervalData::Date(x),
                                    right: IntervalData::Date(y),
                                }));
                                last = Some((x, y, value.clone()));
                                value
                            }
                        };
                        f.set(*dst, lane, value);
                        fast.set(lane);
                    }
                }
                for lane in Lanes::of(active & !fast) {
                    let r = Ops::interval(&f.value(*a, lane), &f.value(*b, lane), *left, *right);
                    f.settle(*dst, lane, r);
                }
            }
            Op::Slice { dst, a, to, from } => {
                for lane in Lanes::of(active) {
                    let r = Ops::slice(f.take(*a, lane), f.take(*to, lane), f.take(*from, lane));
                    f.settle(*dst, lane, r);
                }
            }
            Op::Len { dst, a } => {
                for lane in Lanes::of(active) {
                    let row_ctx = ctx.here();
                    let r = f.with(*a, lane, |v| Ops::len(v, &row_ctx));
                    f.settle(*dst, lane, r);
                }
            }
            Op::Array { dst, items } => {
                for lane in Lanes::of(active) {
                    let arr = items.iter().map(|r| f.take(*r, lane)).collect();
                    f.set(*dst, lane, Variable::from_array(arr));
                }
            }
            Op::Object { dst, pairs } if Self::static_object(*dst, pairs, active, f) => {}
            Op::Object { dst, pairs } => {
                for lane in Lanes::of(active) {
                    let mut map = crate::variable::VariableMap::with_capacity(pairs.len());
                    let mut failed = None;
                    for (k, v) in pairs.iter().rev() {
                        let key = match k {
                            ObjectKey::Static(k) => Ok(Symbol::from(k.as_ref())),
                            ObjectKey::Reg(k) => Ops::object_key(f.take(*k, lane)),
                        };
                        match key {
                            Ok(key) => {
                                map.insert(key, f.take(*v, lane));
                            }
                            Err(e) => {
                                failed = Some(e);
                                break;
                            }
                        }
                    }
                    match failed {
                        Some(e) => f.fail(lane, e),
                        None => f.set(*dst, lane, Variable::from_object(map)),
                    }
                }
            }
            Op::Join { dst, parts } => Self::join(*dst, parts, active, f),
            Op::Extreme {
                dst,
                items,
                largest,
            } => Self::extreme(*dst, items, *largest, active, f, ctx.here()),
            Op::Concat { dst, a, b } => {
                let typed = match f.kind(*dst) {
                    Kind::Str => active & !f.boxed[*a as usize] & !f.boxed[*b as usize],
                    _ => f.none(),
                };
                let (ba, bb, bd) = (
                    *a as usize * f.width,
                    *b as usize * f.width,
                    *dst as usize * f.width,
                );
                let mut text = std::mem::take(&mut f.text);
                text.clear();
                let origin = f.arena.len() as u32;
                let (arena, spans) = (f.arena.as_str(), &mut f.spans);
                for lane in Lanes::of(typed) {
                    let before = text.len() as u32;
                    for (x, y) in [spans[ba + lane], spans[bb + lane]] {
                        text.push_str(arena.get(x as usize..y as usize).unwrap_or_default());
                    }
                    spans[bd + lane] = (origin + before, origin + text.len() as u32);
                }
                f.arena.push_str(&text);
                f.text = text;
                f.boxed[*dst as usize] &= !typed;
                for lane in Lanes::of(active & !typed) {
                    let r = Ops::add(f.take(*a, lane), f.take(*b, lane));
                    f.settle(*dst, lane, r);
                }
            }
            Op::Call {
                dst,
                kind: FunctionKind::Internal(InternalFunction::String),
                args,
                ..
            } if matches!(**args, [Input::Reg(a)] if matches!(f.kind(a), Kind::Str | Kind::Num))
                && f.kind(*dst) == Kind::Str =>
            {
                let [Input::Reg(a)] = **args else { return };
                let typed = match f.kind(a) {
                    Kind::Str => {
                        let typed = active & f.typed(a);
                        f.copy_typed(*dst, a, typed);
                        typed
                    }
                    _ => {
                        let typed = active & !f.boxed[a as usize] & !f.wide[a as usize];
                        let (ba, bd) = (a as usize * f.width, *dst as usize * f.width);
                        for lane in Lanes::of(typed) {
                            let start = f.arena.len() as u32;
                            Scaled::write(f.mant[ba + lane], f.scales[ba + lane], &mut f.arena);
                            f.spans[bd + lane] = (start, f.arena.len() as u32);
                        }
                        f.boxed[*dst as usize] &= !typed;
                        typed
                    }
                };
                let kind = FunctionKind::Internal(InternalFunction::String);
                let Some(builtin) = Builtins::of(&kind) else {
                    return;
                };
                let mut null = None;
                for lane in Lanes::of(active & !typed) {
                    if f.with(a, lane, |value| matches!(value, Variable::Null)) {
                        let r = null
                            .get_or_insert_with(|| {
                                Builtins::call(builtin, &kind, &[Arg::Null], &ctx.here())
                            })
                            .clone();
                        f.settle(*dst, lane, r);
                        continue;
                    }
                    let r = {
                        let value = f.arg_view(a, lane);
                        Builtins::call(builtin, &kind, &[value], &ctx.here())
                    };
                    f.settle(*dst, lane, r);
                }
            }
            Op::Call {
                dst,
                kind,
                args,
                draw,
            } if Effect::function(kind) == Effect::Random => {
                let Some(builtin) = Builtins::of(kind) else {
                    return;
                };
                f.box_lists(args, active);
                let mut hint = 0usize;
                for lane in Lanes::of(active) {
                    let result = {
                        let values: smallvec::SmallVec<[Arg; 4]> = args
                            .iter()
                            .map(|a| match *a {
                                Input::Const(id) => Arg::of(&f.consts[id as usize]),
                                Input::Reg(r) => f.arg_view(r, lane),
                            })
                            .collect();
                        Builtins::call_hinted(
                            builtin,
                            kind,
                            &values,
                            &mut hint,
                            &ctx.at(f.rows[lane]).with_site(*draw),
                        )
                    };
                    f.settle(*dst, lane, result);
                }
            }
            Op::Call {
                dst, kind, args, ..
            } => {
                let Some(builtin) = Builtins::of(kind) else {
                    let e = Ops::error("CallFunction", format!("Function `{kind}` not found"));
                    for lane in Lanes::of(active) {
                        f.fail(lane, e.clone());
                    }
                    return;
                };
                let mut done = Self::text_call(*dst, kind, args, active, f);
                if done.is_empty() {
                    done = Self::number_call(*dst, kind, args, active, f)
                        | Self::list_call(*dst, kind, args, active, f)
                        | Self::date_call(*dst, kind, args, active, f, ctx.here());
                }
                done |= Self::member_call(*dst, kind, args, active & !done, f);
                done |= Self::length_call(*dst, kind, args, active & !done, f);
                done |= Self::identity_call(*dst, kind, args, active & !done, f);
                done |= Self::boxed_call(*dst, kind, args, active & !done, f);
                let mut hint = 0usize;
                let rest = active & !done;
                if rest.any() && args.iter().all(|a| matches!(a, Input::Const(_))) {
                    let result = {
                        let values: smallvec::SmallVec<[Arg; 4]> = args
                            .iter()
                            .filter_map(|a| match *a {
                                Input::Const(id) => Some(Arg::of(&f.consts[id as usize])),
                                Input::Reg(_) => None,
                            })
                            .collect();
                        Builtins::call_hinted(builtin, kind, &values, &mut hint, &ctx.here())
                    };
                    if let (Kind::Date, Ok(Out::Date(date))) = (f.kind(*dst), &result) {
                        let base = f.at(*dst, 0);
                        for lane in Lanes::of(rest) {
                            f.dates[base + lane] = *date;
                        }
                        f.boxed[*dst as usize] &= !rest;
                        return;
                    }
                    for lane in Lanes::of(rest) {
                        let copy = match &result {
                            Ok(Out::Var(value @ (Variable::Array(_) | Variable::Object(_)))) => {
                                Ok(Out::Var(value.deep_clone()))
                            }
                            other => other.clone(),
                        };
                        f.settle(*dst, lane, copy);
                    }
                    return;
                }
                f.box_lists(args, active & !done);
                for lane in Lanes::of(active & !done) {
                    let result = {
                        let values: smallvec::SmallVec<[Arg; 4]> = args
                            .iter()
                            .map(|a| match *a {
                                Input::Const(id) => Arg::of(&f.consts[id as usize]),
                                Input::Reg(r) => f.arg_view(r, lane),
                            })
                            .collect();
                        Builtins::call_hinted(builtin, kind, &values, &mut hint, &ctx.here())
                    };
                    f.settle(*dst, lane, result);
                }
            }
            Op::Method { dst, kind, args } => {
                let builtin = Builtins::method(kind);
                f.box_lists(args, active);
                let done = Self::date_method(*dst, kind, args, active, f, ctx.context);
                for lane in Lanes::of(active & !done) {
                    let result = {
                        let values: smallvec::SmallVec<[Arg; 4]> = args
                            .iter()
                            .map(|a| match *a {
                                Input::Const(id) => Arg::of(&f.consts[id as usize]),
                                Input::Reg(r) => f.arg_view(r, lane),
                            })
                            .collect();
                        Builtins::call_method(builtin, kind, &values, &ctx.here())
                    };
                    f.settle(*dst, lane, result);
                }
            }
            Op::AssignBegin { dst } => {
                for lane in Lanes::of(active) {
                    f.set(*dst, lane, Variable::empty_object());
                }
            }
            Op::AssignStep { object, key, value } => {
                for lane in Lanes::of(active) {
                    let key = match Ops::assigned_key(f.take(*key, lane)) {
                        Ok(k) => k,
                        Err(e) => {
                            f.fail(lane, e);
                            continue;
                        }
                    };
                    let (obj, val) = (f.value(*object, lane), f.take(*value, lane));
                    let row = ctx.scope_row(f, lane);
                    let r = match ctx.envs.get_mut(row) {
                        Some(env) => Ops::assign(env, &obj, &key, val),
                        None => Err(Ops::error(
                            "AssignedObjectStep",
                            "Failed to mutate existing env",
                        )),
                    };
                    if let Err(e) = r {
                        f.fail(lane, e);
                    }
                }
            }
            Op::Closure(closure) => Self::closure(closure, active, f, rest, ctx),
            Op::Rewind => {
                for lane in Lanes::of(active) {
                    let row = ctx.scope_row(f, lane);
                    let root = ctx.roots.get(row).clone();
                    if let Some(env) = ctx.envs.get_mut(row) {
                        *env = root;
                    }
                }
            }
            Op::ListHandle { value } => f.box_list(*value, active),
            Op::Snapshot { value } => {
                // Scalars cannot retain a receiver. Do not box a typed
                // number, date or string just to discover this.
                let pending = if f.kind(*value) == Kind::List {
                    active
                } else {
                    active & !f.typed(*value)
                };
                for lane in Lanes::of(pending) {
                    let v = f.value(*value, lane);
                    if matches!(v, Variable::Object(_) | Variable::Array(_)) {
                        f.set(*value, lane, v.deep_clone());
                    }
                }
            }
            Op::DollarInsert {
                key,
                value,
                copy,
                object,
                refresh_unpacks,
            } => {
                // A supplied dollar can replace a closure receiver while
                // the guarded reads retain the same external binding.
                if *refresh_unpacks {
                    f.unpacks.keys.clear();
                    f.unpacks.ranges.clear();
                }
                for lane in Lanes::of(active) {
                    let row = ctx.scope_row(f, lane);
                    let v = f.value(*value, lane);
                    let v = if *copy || ctx.feeds_dollar(row, &v) {
                        let copied = v.deep_clone();
                        f.set(*value, lane, copied.clone());
                        copied
                    } else {
                        v
                    };
                    // The result register is only observed by the trace
                    // for assembled outputs. Keep the live alias in $.
                    if ctx.snapshot_entries && matches!(v, Variable::Object(_) | Variable::Array(_))
                    {
                        f.set(*value, lane, v.deep_clone());
                    }
                    let Some(root) = ctx.roots.get_mut(row) else {
                        continue;
                    };
                    let dollar = match root.local(&Variable::dollar_key()) {
                        Some(existing @ Variable::Object(_)) => existing.shallow_clone(),
                        _ => {
                            let created = Variable::empty_object();
                            root.set_local(Variable::dollar_key(), created.clone());
                            created
                        }
                    };
                    Ops::insert(&dollar, key, v);
                    if let Some(dst) = object {
                        f.set(*dst, lane, dollar.clone());
                    }
                    if let Some(env) = ctx.envs.get_mut(row) {
                        env.set_local(Variable::dollar_key(), dollar);
                    }
                }
            }
            Op::Fail { error } => {
                for lane in Lanes::of(active) {
                    f.fail(lane, error.clone());
                }
            }
            Op::Branch { .. }
            | Op::Stage { .. }
            | Op::FaultSite { .. }
            | Op::Num { .. }
            | Op::Quotient { .. }
            | Op::Cmp { .. }
            | Op::Env { .. }
            | Op::Path { .. }
            | Op::Indexed { .. }
            | Op::Field { .. }
            | Op::LoadEq { .. }
            | Op::LoadIn { .. }
            | Op::Coalesce { .. }
            | Op::LoadCall(_)
            | Op::Fold(_)
            | Op::Switch(_) => unreachable!("instruction handled by the main dispatch"),
        }
    }
}
