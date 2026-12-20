use super::context::Context;
use super::frame::{Fault, Frame, SEGMENTS};
use super::Executor;
use crate::compiler::FetchFastTarget;
use crate::functions::{FunctionKind, InternalFunction};
use crate::lane::builtins::{Arg, Builtins, ListView, Out, RowContext, Text, TextKernel};
use crate::lane::columns::{Column, Dictionary, Values};
use crate::lane::date::Date;
use crate::lane::effect::Effect;
use crate::lane::mask::{LaneSet, Lanes};
use crate::lane::ops::Ops;
use crate::lane::output::Item;
use crate::lane::program::{Kind, Load, LoadCall, Reg};
use crate::lane::scaled::Scaled;
use crate::lane::{Bits, LengthInput, LengthView, RecordBinding};
use crate::variable::Variable;
use crate::vm::VMError;
use rust_decimal::Decimal;
use std::sync::Arc;
use zen_types::variable::ShapeHint;

impl Executor {
    const MEMO: usize = 256;

    #[inline(never)]
    fn list_reduce<M: LaneSet>(
        c: &LoadCall,
        list: &Column,
        active: M,
        f: &mut Frame<M>,
        ctx: &Context,
    ) -> M {
        let mut done = f.none();
        let Some(child) = list.items() else {
            return done;
        };
        let len = matches!(c.kind, FunctionKind::Internal(InternalFunction::Len));
        let function = Self::reducer(&c.kind);
        if !len && function.is_none() {
            return done;
        }
        let child = &child;
        for lane in Lanes::of(active) {
            let row = ctx.base + f.rows[lane] as usize;
            let (a, b) = match list.list_range(row) {
                Some(range) => range,
                None if c.guarded => (0, 0),
                None => continue,
            };
            let int = match (len, function, child.values) {
                (true, ..) => i64::try_from(b - a).ok().map(|n| (n, 0)),
                (false, Some(InternalFunction::Sum), _) if a == b => Some((0, 0)),
                (false, Some(function), Values::I64(v)) if child.validity.is_none() => v
                    .get(a..b)
                    .and_then(|items| Self::reduce_ints(function, items))
                    .map(|n| (n, 0)),
                (false, Some(function), Values::Scaled { mant, scale })
                    if child.validity.is_none() =>
                {
                    mant.get(a..b)
                        .zip(scale.get(a..b))
                        .and_then(|(mant, scale)| Self::reduce_scaled(function, mant, scale))
                }
                _ => None,
            };
            match (int, function, f.kind(c.dst)) {
                (Some((v, s)), Some(InternalFunction::Avg), _) => {
                    let r = Scaled::decimal(v, s).checked_div(Decimal::from(b - a));
                    if let Some(n) = r {
                        f.write_num(c.dst, lane, n);
                        done.set(lane);
                        continue;
                    }
                }
                (Some((v, s)), _, Kind::Num) => {
                    let at = f.at(c.dst, lane);
                    f.mant[at] = v;
                    f.scales[at] = s;
                    f.wide[c.dst as usize].unset(lane);
                    f.boxed[c.dst as usize].unset(lane);
                    done.set(lane);
                    continue;
                }
                (Some((v, s)), _, _) => {
                    f.write_num(c.dst, lane, Scaled::decimal(v, s));
                    done.set(lane);
                    continue;
                }
                _ => {}
            }
            let out = function.and_then(|function| {
                Self::reduce(function, (a..b).map(|i| Self::child_number(child, i)))
            });
            if let (false, Some(n)) = (len, out) {
                f.write_num(c.dst, lane, n);
                done.set(lane);
            }
        }
        done
    }

    #[inline(never)]
    pub(super) fn load_call<M: LaneSet>(
        c: &LoadCall,
        active: M,
        f: &mut Frame<M>,
        ctx: &mut Context,
    ) {
        let Some(builtin) = Builtins::of(&c.kind) else {
            let e = Ops::error("CallFunction", format!("Function `{}` not found", c.kind));
            for lane in Lanes::of(active) {
                f.fail(lane, e.clone());
            }
            return;
        };
        let consts: smallvec::SmallVec<[Variable; 2]> = c
            .args
            .iter()
            .map(|id| f.consts[*id as usize].clone())
            .collect();
        let mut hint = 0usize;
        let context = ctx.context;
        let drawn = std::cell::Cell::new(ctx.first);
        let empty = match c.guarded {
            true => Variable::empty_array(),
            false => Variable::Null,
        };
        let mut call = |first: Arg| -> Result<Out, Fault> {
            let mut args: smallvec::SmallVec<[Arg; 4]> = smallvec::SmallVec::new();
            args.push(match first {
                Arg::Null if c.guarded => Arg::Var(&empty),
                first => first,
            });
            args.extend(consts.iter().map(Arg::of));
            Builtins::call_hinted(
                builtin,
                &c.kind,
                &args,
                &mut hint,
                &RowContext::new(context, drawn.get()),
            )
        };
        if (!ctx.records.is_empty() || !ctx.members.is_empty()) && c.length_only() {
            let view = match ctx.member(c.site) {
                Some(read) => Some(read as &dyn LengthView),
                None => match ctx.record(c.site) {
                    Some(RecordBinding::Lengths(view)) => Some(view),
                    _ => None,
                },
            };
            if let Some(view) = view {
                // No cumulative offsets or child column. Strict nulls,
                // dates, strings and faults still use the normal overloads.
                let mut object = None;
                for lane in Lanes::of(active) {
                    let row = ctx.base + f.rows[lane] as usize;
                    let result = match view.length_input(row) {
                        LengthInput::Items(n) => {
                            f.write_num(c.dst, lane, Decimal::from(n));
                            continue;
                        }
                        // Only the object's type is observable to Len.
                        LengthInput::Object => {
                            call(Arg::Var(object.get_or_insert_with(Variable::empty_object)))
                        }
                        LengthInput::Scalar(value) => call(Arg::of(&value)),
                    };
                    f.settle(c.dst, lane, result);
                }
                return;
            }
        }
        let column = ctx.column(c.site);
        if let Some(Some(col)) = column {
            // The call still runs once per occurrence. Only its input
            // (including children borrowed by Merge and Values) is shared.
            if ctx.sharing(c.site) {
                for lane in Lanes::of(active) {
                    let row = ctx.base + f.rows[lane] as usize;
                    let value = ctx.shared_value(c.site, f.request(lane), col, row);
                    f.settle(c.dst, lane, call(Arg::of(&value)));
                }
                return;
            }
            let cheap = matches!(col.values, Values::Dict { .. })
                && f.kind(c.scratch) == Kind::Str
                && matches!(
                    Text::kernel(&c.kind),
                    Some(TextKernel::Test(_) | TextKernel::Size)
                );
            let rows = ctx.columns.map_or(0, |c| c.rows);
            let wide = col.items().is_none()
                && matches!(col.values, Values::Dict { values, .. } if values.len() > Self::MEMO || values.len() * 4 > rows * 3);
            if !c.guarded
                && (cheap
                    || wide
                    || !matches!(
                        col.values,
                        Values::Dict { .. } | Values::Any(_) | Values::List { .. }
                    ))
            {
                Self::column_load(&c.site, &c.scratch, active, f, ctx);
                Self::step(&c.call, active, f, &mut [], ctx);
                return;
            }
        }
        let mut done = f.none();
        if let (
            true,
            Some(Some(
                col @ Column {
                    values: Values::Any(_),
                    ..
                },
            )),
        ) = (c.args.is_empty(), column)
        {
            done = Self::array_calls(c, col, active, f, ctx);
        }
        if let (true, Some(Some(list))) = (c.args.is_empty(), column) {
            done |= Self::list_reduce(c, list, active, f, ctx);
        }
        if let (
            FunctionKind::Internal(InternalFunction::Contains),
            [Variable::String(needle)],
            Some(Some(list)),
            Some(child),
        ) = (
            &c.kind,
            consts.as_slice(),
            column,
            column.flatten().and_then(Column::items),
        ) {
            if matches!(
                child.values,
                Values::Text { .. }
                    | Values::Utf8 { .. }
                    | Values::LargeUtf8 { .. }
                    | Values::Strs(_)
            ) {
                let needle = needle.as_bytes();
                for lane in Lanes::of(active & !done) {
                    let row = ctx.base + f.rows[lane] as usize;
                    let Some((a, b)) = list.list_range(row) else {
                        continue;
                    };
                    let hit = (a..b).any(|i| child.valid(i) && child.bytes(i) == Some(needle));
                    f.write_bool(c.dst, lane, hit);
                    done.set(lane);
                }
            }
        }
        let slot = c.memo as usize;
        let text = f.kind(c.dst) == Kind::Str;
        let pure = Effect::function(&c.kind) != Effect::Random;
        let pending = active & !done;
        if pending.is_empty() {
            return;
        }
        let dictionary = match column.flatten().map(|col| col.values) {
            Some(Values::Dict { values, .. }) if pure => {
                let source = values.column();
                // Guarded calls and list dictionaries may bypass the
                // wide-column path. Bound their slots too.
                let size = source.len().min(Self::MEMO);
                if f.memo.len() <= slot {
                    f.memo.resize_with(slot + 1, Vec::new);
                }
                f.memo[slot].resize_with(size, Default::default);
                if text {
                    Frame::<M>::cached(&mut f.shared, slot, size);
                }
                Some(source)
            }
            _ => None,
        };
        for lane in Lanes::of(pending) {
            let mut share = None;
            if !pure {
                drawn.set(ctx.drawn_row(f.rows[lane]));
            }
            let r = match column {
                Some(Some(col)) => {
                    let row = ctx.base + f.rows[lane] as usize;
                    match (dictionary, col.code(row)) {
                        (Some(source), Some(code)) if col.valid(row) => {
                            let mut evaluate = || Self::with_column_arg(&source, code, &mut call);
                            if code < f.memo[slot].len() {
                                if text {
                                    let span = f.shared[slot][code];
                                    if span != Frame::<M>::UNSET {
                                        let at = f.at(c.dst, lane);
                                        f.spans[at] = span;
                                        f.boxed[c.dst as usize].unset(lane);
                                        continue;
                                    }
                                    share = Some(code);
                                }
                                f.memo[slot][code].evaluate(evaluate)
                            } else {
                                evaluate()
                            }
                        }
                        _ => Self::with_column_arg(col, row, &mut call),
                    }
                }
                Some(None) => call(Arg::Null),
                None => Self::with_row_value(&c.load, c.site, lane, f, ctx, |v| match v {
                    Ok(v) => call(Arg::of(v)),
                    Err(e) => Err(Fault::Vm(e)),
                }),
            };
            f.settle(c.dst, lane, r);
            if let (Some(code), false, true) =
                (share, f.boxed[c.dst as usize].get(lane), f.alive.get(lane))
            {
                let span = f.spans[f.at(c.dst, lane)];
                f.shared[slot][code] = span;
            }
        }
    }

    fn array_calls<M: LaneSet>(
        c: &LoadCall,
        col: &Column,
        active: M,
        f: &mut Frame<M>,
        ctx: &Context,
    ) -> M {
        let mut done = f.none();
        let len = matches!(c.kind, FunctionKind::Internal(InternalFunction::Len));
        let function = Self::reducer(&c.kind);
        if !len && function.is_none() {
            return done;
        }
        let empty = Variable::empty_array();
        for lane in Lanes::of(active) {
            let row = ctx.base + f.rows[lane] as usize;
            let items = match col.borrowed(row) {
                Some(Variable::Array(items)) => items,
                None | Some(Variable::Null) if c.guarded => match &empty {
                    Variable::Array(items) => items,
                    _ => continue,
                },
                _ => continue,
            };
            let items = items.borrow();
            let out = match function {
                None => Some(Decimal::from(items.len())),
                Some(InternalFunction::Sum) if items.is_empty() => Some(Decimal::ZERO),
                Some(function) => Self::reduce(
                    function,
                    items.iter().map(|item| match item {
                        Variable::Number(n) => Scaled::parts(n),
                        _ => None,
                    }),
                ),
            };
            if let Some(n) = out {
                f.write_num(c.dst, lane, n);
                done.set(lane);
            }
        }
        done
    }

    pub(super) fn with_column_arg<T>(col: &Column, row: usize, f: impl FnOnce(Arg) -> T) -> T {
        if !col.valid(row) {
            return f(Arg::Null);
        }
        match col.values {
            Values::Utf8 { .. }
            | Values::Text { .. }
            | Values::LargeUtf8 { .. }
            | Values::Strs(_) => match col.text(row) {
                Some(text) => f(Arg::Str(text)),
                None => f(Arg::Null),
            },
            Values::Dec(_) | Values::Scaled { .. } | Values::I64(_) | Values::F64(_) => {
                match col.number(row) {
                    Some(n) => f(Arg::Num(n)),
                    None => f(Arg::Null),
                }
            }
            Values::Bool { .. } => match col.boolean(row) {
                Some(b) => f(Arg::Bool(b)),
                None => f(Arg::Null),
            },
            _ => match (col.items(), col.borrowed(row)) {
                (Some(child), _) => {
                    // Dictionary keys and the referenced list have their
                    // own validity, independent of the outer column mask.
                    let Some((start, end)) = col.list_range(row) else {
                        return f(Arg::Null);
                    };
                    f(Arg::List(ListView {
                        child: &child,
                        start,
                        end,
                    }))
                }
                (None, Some(value)) => f(Arg::of(value)),
                (None, None) => {
                    let value = col.variable(row);
                    f(Arg::of(&value))
                }
            },
        }
    }

    pub(super) fn with_row_value<T, M: LaneSet>(
        load: &Load,
        site: u32,
        lane: usize,
        f: &mut Frame<M>,
        ctx: &Context,
        then: impl FnOnce(Result<&Variable, VMError>) -> T,
    ) -> T {
        if let Some(value) = ctx.live_value(site, f, lane) {
            return then(Ok(&value));
        }
        let row = ctx.scope_row(f, lane);
        match load {
            Load::Env(key) => Self::lookup(key, site, row, f, ctx, |_, result| then(result)),
            Load::Path(path) => {
                let env = ctx.envs.get(row);
                let slot = site as usize * SEGMENTS;
                if Self::simple(path) && env.locals().is_empty() {
                    Self::path_with(env.base(), &path[1..], &mut f.hints[slot..], |v| {
                        then(Ok(v))
                    })
                } else {
                    then(Ok(&Ops::fetch_fast(path, ctx.roots.get(row), env)))
                }
            }
        }
    }

    pub(super) fn row_value<M: LaneSet>(
        load: &Load,
        site: u32,
        lane: usize,
        f: &mut Frame<M>,
        ctx: &Context,
    ) -> Result<Variable, VMError> {
        Self::with_row_value(load, site, lane, f, ctx, |value| value.cloned())
    }

    fn fill_codes<M: LaneSet>(
        f: &mut Frame<M>,
        (site, dst): (u32, Reg),
        column: &Column,
        active: M,
        index: impl Fn(&Frame<M>, usize) -> usize,
    ) -> bool {
        let (Values::Dict { keys, values }, Kind::Str) = (column.values, f.kind(dst)) else {
            return false;
        };
        let (base, mut slow) = (f.at(dst, 0), f.none());
        let mut cache = std::mem::take(Frame::<M>::cached(
            &mut f.dicts,
            site as usize,
            values.len(),
        ));
        for lane in Lanes::of(active) {
            let row = index(f, lane);
            let code = keys.get(row).and_then(|k| usize::try_from(*k).ok());
            let entry = code.filter(|_| column.valid(row));
            let Some((code, span)) = entry.and_then(|code| Some((code, cache.get_mut(code)?)))
            else {
                slow.set(lane);
                continue;
            };
            if *span == Frame::<M>::UNSET {
                match values.valid(code).then(|| values.text(code)).flatten() {
                    Some(text) => *span = f.intern(text),
                    None => {
                        slow.set(lane);
                        continue;
                    }
                }
            }
            f.spans[base + lane] = *span;
        }
        f.dicts[site as usize] = cache;
        f.boxed[dst as usize] &= !(active & !slow);
        Self::fill_slow(f, dst, column, slow, index);
        true
    }

    #[inline(never)]
    pub(super) fn column_load<M: LaneSet>(
        site: &u32,
        dst: &Reg,
        active: M,
        f: &mut Frame<M>,
        ctx: &mut Context,
    ) {
        match (ctx.column(*site).flatten(), ctx.member(*site)) {
            (Some(column), member) if ctx.sharing(*site) => {
                for lane in Lanes::of(active) {
                    let row = ctx.base + f.rows[lane] as usize;
                    let request = f.request(lane);
                    let value = match member {
                        Some(read) => read.shared(row, &mut ctx.receiver(*site, request)),
                        None => ctx.shared_value(*site, request, column, row),
                    };
                    f.set(*dst, lane, value);
                }
            }
            (Some(_), Some(read)) => {
                for lane in Lanes::of(active) {
                    f.set(*dst, lane, read.variable(ctx.base + f.rows[lane] as usize));
                }
            }
            (Some(column), _)
                if Self::fill_codes(f, (*site, *dst), column, active, |f, lane| {
                    ctx.base + f.rows[lane] as usize
                }) => {}
            (Some(column), _) => Self::fill(f, *dst, column, ctx.base, active),
            (None, _) if f.kind(*dst) == Kind::Dyn && active == M::all(f.width) => {
                let base = *dst as usize * f.width;
                f.regs[base..base + f.width].fill(Variable::Null);
            }
            (None, _) => {
                for lane in Lanes::of(active) {
                    f.set(*dst, lane, Variable::Null);
                }
            }
        }
    }

    #[inline(never)]
    pub(super) fn env<M: LaneSet>(
        dst: &Reg,
        key: &Arc<str>,
        site: &u32,
        active: M,
        f: &mut Frame<M>,
        ctx: &mut Context,
    ) {
        let slot = *site as usize * SEGMENTS;
        for lane in Lanes::of(active) {
            if let Some(value) = ctx.live_value(*site, f, lane) {
                f.set(*dst, lane, value);
                continue;
            }
            let env = ctx.envs.get(ctx.scope_row(f, lane));
            if let Some(v) = env.local_str(key) {
                let v = v.clone();
                f.set(*dst, lane, v);
                continue;
            }
            match env.base() {
                Variable::Object(o) => {
                    let o = o.borrow();
                    match o.get_hinted(&mut f.hints[slot], key) {
                        Some(v) => f.store(*dst, lane, v),
                        None => f.set(*dst, lane, Variable::Null),
                    }
                }
                Variable::Null => f.set(*dst, lane, Variable::Null),
                _ => f.fail(lane, Ops::error("FetchEnv", "Unsupported type")),
            }
        }
    }

    /// Use the bound item field and read only the selected list offset.
    #[inline(never)]
    pub(super) fn indexed<'c, M: LaneSet>(
        dst: Reg,
        column: &Column<'c>,
        path: &[FetchFastTarget],
        active: M,
        f: &mut Frame<M>,
        ctx: &Context<'c>,
        site: u32,
    ) {
        let base = ctx.base;
        let packed = match ctx.record(site) {
            Some(RecordBinding::Packed(view)) => Some((view, site)),
            _ => None,
        };
        let (Some(child), [FetchFastTarget::Number(index), tail @ ..]) = (column.items(), path)
        else {
            for lane in Lanes::of(active) {
                let value = column.variable(base + f.rows[lane] as usize);
                f.set(dst, lane, path.iter().fold(value, Ops::member));
            }
            return;
        };
        let projection = packed.and_then(|(view, site)| view.projection(site));
        let (value, rest) = match (projection, child.values, tail) {
            (Some(projected), _, _) => (None, &tail[projected.fields..]),
            // Native layered reads already carry a bound winner path.
            // The remaining ordinary single-field case is unique.
            (None, Values::Struct { .. }, [FetchFastTarget::String(key), rest @ ..])
                if ctx.record(site).is_none() =>
            {
                let Some(field) = ctx.field(site, &child, key) else {
                    return f.fill_null(dst, active);
                };
                (Some(field), rest)
            }
            (None, Values::Struct { fields, .. }, [FetchFastTarget::String(key), rest @ ..]) => {
                let mut matches = fields.iter().filter(|(name, _)| *name == key.as_ref());
                match (matches.next(), matches.next()) {
                    (Some((_, field)), None) => (Some(*field), rest),
                    _ if packed.is_some() => return f.fill_null(dst, active),
                    _ => (Some(child), tail),
                }
            }
            _ => (packed.is_none().then_some(child), tail),
        };
        let shared = ctx.sharing(site) && value.is_some_and(|c| c.native_receiver());
        for lane in Lanes::of(active) {
            let row = base + f.rows[lane] as usize;
            let item = column.list_range(row).and_then(|(start, end)| {
                let n = start.checked_add(*index as usize)?;
                (n < end && child.valid(n)).then_some((start, n))
            });
            let result = match item {
                Some((start, n)) => {
                    let v = match value {
                        Some(column) if shared => {
                            let prefix = &tail[..tail.len() - rest.len()];
                            ctx.receiver(site, f.request(lane)).item(
                                *index as usize,
                                prefix,
                                &column,
                                n,
                            )
                        }
                        Some(column) => column.variable(n),
                        None => {
                            let (view, _) = packed.expect("ordered item");
                            match projection {
                                Some(path) => path.variable(view, row, n),
                                None => view.item(row, start, n),
                            }
                        }
                    };
                    rest.iter().fold(v, Ops::member)
                }
                None => Variable::Null,
            };
            f.set(dst, lane, result);
        }
    }

    #[inline(never)]
    pub(super) fn path<M: LaneSet>(
        dst: &Reg,
        path: &[FetchFastTarget],
        site: &u32,
        active: M,
        f: &mut Frame<M>,
        ctx: &mut Context,
    ) {
        let slot = *site as usize * SEGMENTS;
        let simple = Self::simple(path);
        let mut hints = std::mem::take(&mut f.hints);
        for lane in Lanes::of(active) {
            if let Some(value) = ctx.live_value(*site, f, lane) {
                f.set(*dst, lane, value);
                continue;
            }
            let row = ctx.scope_row(f, lane);
            let env = ctx.envs.get(row);
            if simple && env.locals().is_empty() {
                Self::path_with(env.base(), &path[1..], &mut hints[slot..], |v| {
                    f.store(*dst, lane, v)
                });
                continue;
            }
            let v = Ops::fetch_fast(path, ctx.roots.get(row), env);
            f.set(*dst, lane, v);
        }
        f.hints = hints;
    }

    #[inline(never)]
    pub(super) fn field<M: LaneSet>(
        dst: &Reg,
        src: &Reg,
        key: &Arc<str>,
        site: &u32,
        active: M,
        f: &mut Frame<M>,
    ) {
        let slot = *site as usize * SEGMENTS;
        for lane in Lanes::of(active) {
            let object = match f.generic(*src, lane) {
                true => match &f.regs[f.at(*src, lane)] {
                    Variable::Object(o) => Some(o.clone()),
                    _ => None,
                },
                false => None,
            };
            match object {
                Some(o) => {
                    let o = o.borrow();
                    match o.get_hinted(&mut f.hints[slot], key) {
                        Some(v) => f.store(*dst, lane, v),
                        None => f.set(*dst, lane, Variable::Null),
                    }
                }
                None => f.set(*dst, lane, Variable::Null),
            }
        }
    }

    pub(super) fn view_field<M: LaneSet>(
        dst: &Reg,
        src: &Reg,
        key: &Arc<str>,
        (site, nested): (u32, bool),
        active: M,
        f: &mut Frame<M>,
        ctx: &mut Context,
    ) {
        let Some(parent) = ctx.view(f.program, *src) else {
            return;
        };
        let Some(field) = ctx.field(site, &parent, key) else {
            for lane in Lanes::of(active) {
                f.set(*dst, lane, Variable::Null);
            }
            return;
        };
        let field = ctx.text(field);
        let origin = field
            .native_receiver()
            .then(|| ctx.origin(f.program, *src))
            .flatten()
            .map(|origin| origin.field(key));
        if let (true, Values::Struct { .. }, None) = (nested, field.values, parent.validity) {
            ctx.register(f.program, *dst, field, origin);
            f.views.push(*dst);
            return;
        }
        if let Some(origin) = origin {
            for lane in Lanes::of(active) {
                let at = f.elements[lane] as usize;
                let value = if parent.valid(at) {
                    origin.item(ctx, f.request(lane), f.rows[lane], &field, at)
                } else {
                    Variable::Null
                };
                f.set(*dst, lane, value);
            }
            return;
        }
        Self::element_column(f, (site, *dst), &parent, &field, active);
    }

    pub(super) fn element_column<M: LaneSet>(
        f: &mut Frame<M>,
        (site, dst): (u32, Reg),
        parent: &Column,
        field: &Column,
        active: M,
    ) {
        let at =
            |f: &Frame<M>, lane: usize| f.elements.get(lane).copied().unwrap_or_default() as usize;
        if !Self::fill_codes(f, (site, dst), field, active, at) {
            let dense = parent.validity.is_none() && active.count() * 2 >= f.width;
            if let (Some(origin), true) = (f.origin, dense) {
                if Self::fill_dense(f, dst, field, origin) {
                    return;
                }
            }
            Self::fill_with(f, dst, field, active, at);
        }
        if parent.validity.is_some() {
            for lane in Lanes::of(active) {
                let index = f.elements.get(lane).copied().unwrap_or_default() as usize;
                if !parent.valid(index) {
                    f.set(dst, lane, Variable::Null);
                }
            }
        }
    }

    fn eq_cached<M: LaneSet>(
        f: &mut Frame<M>,
        offsets: &[i32],
        data: &[u8],
        k: &[u8],
        base: usize,
    ) -> Option<M> {
        let width = f.width;
        let window = offsets.get(base..=base + width)?;
        let at = Self::prefixes(f, offsets, data, base)?;
        let entry = &f.prefixes[at];
        Some(entry.hits(k, |lane| {
            data.get(window[lane] as usize..window[lane + 1] as usize)
        }))
    }

    pub(super) fn prefixes<M: LaneSet>(
        f: &mut Frame<M>,
        offsets: &[i32],
        data: &[u8],
        base: usize,
    ) -> Option<usize> {
        let width = f.width;
        let window = offsets.get(base..=base + width)?;
        let id = Some((data.as_ptr() as usize, offsets.as_ptr() as usize, base));
        let at = match f.prefixes.iter().position(|p| p.id == id) {
            Some(at) => at,
            None => {
                let at = match f.prefixes.iter().position(|p| p.id.is_none()) {
                    Some(at) => at,
                    None if f.prefixes.len() < 8 => {
                        f.prefixes.push(Default::default());
                        f.prefixes.len() - 1
                    }
                    None => 0,
                };
                let entry = &mut f.prefixes[at];
                entry.id = id;
                entry.read(
                    data,
                    window.windows(2).map(|w| (w[0] as usize, w[1] as usize)),
                );
                at
            }
        };
        Some(at)
    }

    fn same(x: &[u8], k: &[u8]) -> bool {
        x.len() == k.len() && x.iter().zip(k).all(|(a, b)| a == b)
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn load_eq<M: LaneSet>(
        dst: &Reg,
        load: &Load,
        site: &u32,
        id: &u32,
        not: &bool,
        active: M,
        f: &mut Frame<M>,
        ctx: &mut Context,
    ) {
        let k = f.consts[*id as usize].clone();
        let context = ctx.context;
        let d = *dst as usize;
        let mut word = f.none();
        match ctx.column(*site) {
            Some(Some(column)) if matches!(column.values, Values::Dict { values, .. } if values.len() <= Self::MEMO) =>
            {
                let mut matched = [0u64; 4];
                let Values::Dict { values, .. } = column.values else {
                    unreachable!()
                };
                let len = values.len();
                for code in 0..len {
                    matched[code / 64] |= (values.equals(code, &k, context) as u64) << (code % 64);
                }
                let null = matches!(k, Variable::Null);
                for lane in Lanes::of(active) {
                    let row = ctx.base + f.rows[lane] as usize;
                    let hit = match (column.valid(row), column.code(row)) {
                        (true, Some(code)) if code < len => Bits::get(&matched, code),
                        // A selection may address logical items past a short
                        // buffer. Decode them just as a non-memoized load does.
                        (true, Some(code)) => values.equals(code, &k, context),
                        _ => null,
                    };
                    word.put(lane, hit);
                }
            }
            Some(Some(column)) => {
                let bytes = match column.values {
                    Values::Text { offsets, data } => Some((offsets, data.as_bytes())),
                    Values::Utf8 { offsets, data } => Some((offsets, data)),
                    _ => None,
                };
                let texts = match (&k, f.dense, bytes) {
                    (Variable::String(_), true, None) => column.texts(ctx.base, f.width),
                    _ => None,
                };
                let window = match (f.dense, bytes, k.as_str()) {
                    (true, Some((offsets, data)), Some(k)) => {
                        Self::eq_cached(f, offsets, data, k.as_bytes(), ctx.base)
                            .map(|w: M| w & column.valid_mask(ctx.base, f.width))
                    }
                    _ => None,
                };
                match (texts, bytes, k.as_str()) {
                    _ if window.is_some() => word = window.unwrap_or(word),
                    (Some(texts), _, Some(k)) => {
                        let valid = active & column.valid_mask(ctx.base, f.width);
                        let k = k.as_bytes();
                        texts.each_bytes(valid, |lane, x| word.put(lane, Self::same(x, k)));
                    }
                    (None, Some((offsets, data)), Some(k)) => {
                        let k = k.as_bytes();
                        for lane in Lanes::of(active) {
                            let row = ctx.base + f.rows[lane] as usize;
                            let hit =
                                match (column.valid(row), offsets.get(row), offsets.get(row + 1)) {
                                    (true, Some(&a), Some(&b)) => {
                                        (b - a) as usize == k.len()
                                            && data
                                                .get(a as usize..b as usize)
                                                .is_some_and(|x| Self::same(x, k))
                                    }
                                    _ => false,
                                };
                            word.put(lane, hit);
                        }
                    }
                    _ => {
                        for lane in Lanes::of(active) {
                            let row = ctx.base + f.rows[lane] as usize;
                            word.put(lane, column.equals(row, &k, context));
                        }
                    }
                }
            }
            Some(None) => {
                if matches!(k, Variable::Null) {
                    word = active;
                }
            }
            None => {
                for lane in Lanes::of(active) {
                    let hit = Self::with_row_value(load, *site, lane, f, ctx, |r| {
                        r.map(|v| Ops::equal(v, &k, context))
                    });
                    match hit {
                        Ok(h) => word.put(lane, h),
                        Err(e) => f.fail(lane, e),
                    }
                }
            }
        }
        let word = if *not { !word & active } else { word & active };
        f.put_mask(d as Reg, active, word);
    }

    #[inline(never)]
    pub(super) fn load_in<M: LaneSet>(
        dst: &Reg,
        a: &Reg,
        load: &Load,
        site: &u32,
        active: M,
        f: &mut Frame<M>,
        ctx: &mut Context,
    ) {
        let list = match ctx.column(*site) {
            Some(Some(column)) => column
                .items()
                .filter(Self::scannable)
                .map(|child| (column, child)),
            _ => None,
        };
        for lane in Lanes::of(active) {
            let hit = match list {
                Some((column, child)) => {
                    let row = ctx.base + f.rows[lane] as usize;
                    column.list_range(row).and_then(|(from, to)| {
                        f.with(*a, lane, |needle| Self::scan(needle, &child, from, to))
                    })
                }
                None => None,
            };
            let result = match hit {
                Some(hit) => Ok(hit),
                None => {
                    let haystack = match ctx.column(*site) {
                        Some(Some(column)) => Ok(column.variable(ctx.base + f.rows[lane] as usize)),
                        Some(None) => Ok(Variable::Null),
                        None => Self::row_value(load, *site, lane, f, ctx),
                    };
                    haystack.and_then(|h| Ops::membership(f.take(*a, lane), &h, ctx.context))
                }
            };
            f.settle(*dst, lane, result.map(Variable::Bool));
        }
    }

    fn scannable(child: &Column) -> bool {
        matches!(
            child.values,
            Values::Strs(_)
                | Values::Utf8 { .. }
                | Values::Text { .. }
                | Values::LargeUtf8 { .. }
                | Values::I64(_)
                | Values::Dec(_)
                | Values::Scaled { .. }
                | Values::Bool { .. }
        )
    }

    fn scan(needle: &Variable, child: &Column, from: usize, to: usize) -> Option<bool> {
        let mut items = from..to;
        Some(match needle {
            Variable::Null => items.any(|i| child.null(i)),
            Variable::Number(n) => items.any(|i| {
                child.valid(i) && child.number(i).is_some_and(|x| Ops::same_number(&x, n))
            }),
            Variable::String(s) => {
                items.any(|i| child.valid(i) && child.text(i) == Some(s.as_ref()))
            }
            Variable::Bool(b) => items.any(|i| child.valid(i) && child.boolean(i) == Some(*b)),
            _ => return None,
        })
    }

    #[inline(never)]
    pub(super) fn coalesce<M: LaneSet>(dst: &Reg, a: &Reg, id: &u32, active: M, f: &mut Frame<M>) {
        let typed = match f.kind(*dst) == f.kind(*a) && f.kind(*a) != Kind::Dyn {
            true => active & f.typed(*a),
            false => f.none(),
        };
        f.copy_typed(*dst, *a, typed);
        let mut null = f.none();
        for lane in Lanes::of(active & !typed) {
            match f.with(*a, lane, |v| matches!(v, Variable::Null)) {
                true => null.set(lane),
                false => {
                    let v = f.take(*a, lane);
                    f.set(*dst, lane, v);
                }
            }
        }
        if null.is_empty() {
            return;
        }
        let value = f.consts[*id as usize].clone();
        if f.fill_typed(*dst, null, &value) {
            return;
        }
        match value {
            fallback @ (Variable::Array(_) | Variable::Object(_)) => {
                for lane in Lanes::of(null) {
                    f.set(*dst, lane, fallback.depth_clone(usize::MAX));
                }
            }
            fallback => {
                for lane in Lanes::of(null) {
                    f.set(*dst, lane, fallback.clone());
                }
            }
        }
    }

    #[inline]
    pub(super) fn lookup<T, M: LaneSet>(
        key: &str,
        site: u32,
        row: u32,
        f: &mut Frame<M>,
        ctx: &Context,
        then: impl FnOnce(&mut Frame<M>, Result<&Variable, VMError>) -> T,
    ) -> T {
        let env = ctx.envs.get(row);
        if let Some(v) = env.local_str(key) {
            return then(f, Ok(v));
        }
        match env.base() {
            Variable::Object(o) => {
                let o = o.borrow();
                match o.get_hinted(&mut f.hints[site as usize * SEGMENTS], key) {
                    Some(v) => then(f, Ok(v)),
                    None => then(f, Ok(&Variable::Null)),
                }
            }
            Variable::Null => then(f, Ok(&Variable::Null)),
            _ => then(f, Err(Ops::error("FetchEnv", "Unsupported type"))),
        }
    }

    pub(super) fn simple(path: &[FetchFastTarget]) -> bool {
        matches!(path.first(), Some(FetchFastTarget::Begin))
            && path.len() <= SEGMENTS
            && path[1..]
                .iter()
                .all(|p| matches!(p, FetchFastTarget::String(_)))
    }

    const SHALLOW: usize = 64;

    pub(super) fn path_with<T>(
        base: &Variable,
        path: &[FetchFastTarget],
        hints: &mut [ShapeHint],
        then: impl FnOnce(&Variable) -> T,
    ) -> T {
        match path.len() < Self::SHALLOW {
            true => Self::walk_path(base, path, hints, then),
            false => Self::deep_path(base, path, hints, then),
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn deep_path<T>(
        base: &Variable,
        path: &[FetchFastTarget],
        hints: &mut [ShapeHint],
        then: impl FnOnce(&Variable) -> T,
    ) -> T {
        Self::walk_path(base, path, hints, then)
    }

    fn walk_path<T>(
        base: &Variable,
        path: &[FetchFastTarget],
        hints: &mut [ShapeHint],
        then: impl FnOnce(&Variable) -> T,
    ) -> T {
        let Some((FetchFastTarget::String(key), rest)) = path.split_first() else {
            return then(base);
        };
        let Variable::Object(o) = base else {
            return then(&Variable::Null);
        };
        let o = o.borrow();
        let (hint, tail) = hints.split_at_mut(1);
        match o.get_hinted(&mut hint[0], key) {
            Some(next) => Self::path_with(next, rest, tail, then),
            None => then(&Variable::Null),
        }
    }

    pub(super) fn fill<M: LaneSet>(
        f: &mut Frame<M>,
        dst: Reg,
        column: &Column,
        base: usize,
        active: M,
    ) {
        if f.dense && active == M::all(f.width) && Self::fill_dense(f, dst, column, base) {
            return;
        }
        Self::fill_with(f, dst, column, active, |f, lane| {
            base + f.rows[lane] as usize
        })
    }

    pub(super) fn fill_dense<M: LaneSet>(
        f: &mut Frame<M>,
        dst: Reg,
        column: &Column,
        base: usize,
    ) -> bool {
        let width = f.width;
        let d = dst as usize;
        let at = d * width;
        let all = M::all(width);
        let valid: M = column.valid_mask(base, width);
        let mut slow = all & !valid;
        match (f.kind(dst), column.values) {
            (Kind::Num, Values::I64(values)) => {
                let Some(src) = values.get(base..base + width) else {
                    return false;
                };
                f.mant[at..at + width].copy_from_slice(src);
                f.scales[at..at + width].fill(0);
            }
            (Kind::Num, Values::Scaled { mant, scale }) => {
                let (Some(m), Some(sc)) =
                    (mant.get(base..base + width), scale.get(base..base + width))
                else {
                    return false;
                };
                // A malformed scale needs the same conversion as a
                // scalar read. Keep the block copy for normal inputs.
                if !Scaled::valid_scales(sc) {
                    return false;
                }
                f.mant[at..at + width].copy_from_slice(m);
                f.scales[at..at + width].copy_from_slice(sc);
            }
            (Kind::Num, Values::Dec(values)) => {
                let Some(src) = values.get(base..base + width) else {
                    return false;
                };
                for (lane, n) in src.iter().enumerate() {
                    match Scaled::parts(n) {
                        Some((m, sc)) => {
                            f.mant[at + lane] = m;
                            f.scales[at + lane] = sc;
                        }
                        None => slow.set(lane),
                    }
                }
            }
            (Kind::Bool, Values::Bool { bits, offset }) => {
                f.bits[d] = Column::mask(bits, offset + base, width);
            }
            (Kind::Dyn, Values::Any(values)) => {
                let Some(src) = values.get(base..base + width) else {
                    return false;
                };
                f.regs[at..at + width].clone_from_slice(src);
            }
            (Kind::Date, Values::Date(values)) => {
                let Some(src) = values.get(base..base + width) else {
                    return false;
                };
                for (slot, date) in f.dates[at..at + width].iter_mut().zip(src) {
                    *slot = Date(*date);
                }
            }
            (
                Kind::Num,
                Values::Dict {
                    values: Dictionary::Scaled { .. },
                    ..
                },
            ) => {
                for lane in 0..width {
                    match column.parts(base + lane) {
                        Some((m, sc)) => {
                            f.mant[at + lane] = m;
                            f.scales[at + lane] = sc;
                        }
                        None => slow.set(lane),
                    }
                }
            }
            (
                Kind::Bool,
                Values::Dict {
                    keys,
                    values: Dictionary::Bool { bits, valid: None },
                },
            ) => {
                let Some(codes) = keys.get(base..base + width) else {
                    return false;
                };
                let mut word = f.none();
                for (lane, code) in codes.iter().enumerate() {
                    match usize::try_from(*code)
                        .ok()
                        .and_then(|c| bits.get(c / 64).map(|w| w >> (c % 64) & 1 == 1))
                    {
                        Some(b) => word.put(lane, b),
                        None => slow.set(lane),
                    }
                }
                f.bits[d] = word;
            }
            (Kind::Str, Values::Utf8 { .. } | Values::Text { .. }) => {
                let (offsets, text) = match column.values {
                    Values::Text { offsets, data } => {
                        let (Some(first), Some(last)) =
                            (offsets.get(base), offsets.get(base + width))
                        else {
                            return false;
                        };
                        let Some(text) = data.get(*first as usize..*last as usize) else {
                            return false;
                        };
                        (offsets, text)
                    }
                    Values::Utf8 { offsets, data } => {
                        let (Some(first), Some(last)) =
                            (offsets.get(base), offsets.get(base + width))
                        else {
                            return false;
                        };
                        let Some(text) = data
                            .get(*first as usize..*last as usize)
                            .and_then(|b| std::str::from_utf8(b).ok())
                        else {
                            return false;
                        };
                        (offsets, text)
                    }
                    _ => return false,
                };
                let first = &offsets[base];
                let window = &offsets[base..=base + width];
                let monotonic = window.windows(2).fold(true, |ok, w| ok & (w[0] <= w[1]));
                let bounded = monotonic
                    && (text.is_ascii()
                        || window.iter().all(|o| {
                            usize::try_from(o - first).is_ok_and(|i| text.is_char_boundary(i))
                        }));
                if !bounded {
                    return false;
                }
                let start = f.arena.len() as i64 - *first as i64;
                f.arena.push_str(text);
                for (lane, pair) in offsets[base..=base + width].windows(2).enumerate() {
                    f.spans[at + lane] = (
                        (start + pair[0] as i64) as u32,
                        (start + pair[1] as i64) as u32,
                    );
                }
            }
            (Kind::Str, Values::Strs(texts)) => {
                let Some(texts) = texts.get(base..base + width) else {
                    return false;
                };
                for (lane, text) in texts.iter().enumerate() {
                    let span = f.intern(text);
                    f.spans[at + lane] = span;
                }
            }
            _ => return false,
        }
        let fast = all & !slow;
        if f.kind(dst) != Kind::Dyn {
            f.boxed[d] &= !fast;
        }
        if f.kind(dst) == Kind::Num {
            f.wide[d] &= !fast;
        }
        Self::fill_slow(f, dst, column, slow, |_, lane| base + lane);
        true
    }

    #[inline]
    pub(super) fn fill_with<M: LaneSet>(
        f: &mut Frame<M>,
        dst: Reg,
        column: &Column,
        active: M,
        index: impl Fn(&Frame<M>, usize) -> usize,
    ) {
        let kind = f.kind(dst);
        let d = dst as usize;
        let at = d * f.width;
        let mut slow = f.none();
        match (kind, column.values) {
            (Kind::Num, Values::Dec(values)) => {
                for lane in Lanes::of(active) {
                    let row = index(f, lane);
                    match (column.valid(row), values.get(row)) {
                        (true, Some(n)) => match Scaled::parts(n) {
                            Some((m, s)) => {
                                f.mant[at + lane] = m;
                                f.scales[at + lane] = s;
                            }
                            None => slow.set(lane),
                        },
                        _ => slow.set(lane),
                    }
                }
            }
            (
                Kind::Num,
                Values::Scaled { .. }
                | Values::Dict {
                    values: Dictionary::Scaled { .. },
                    ..
                },
            ) => {
                for lane in Lanes::of(active) {
                    let row = index(f, lane);
                    match (column.valid(row), column.parts(row)) {
                        (true, Some((m, s))) => {
                            f.mant[at + lane] = m;
                            f.scales[at + lane] = s;
                        }
                        _ => slow.set(lane),
                    }
                }
            }
            (Kind::Num, Values::I64(values)) => {
                for lane in Lanes::of(active) {
                    let row = index(f, lane);
                    match (column.valid(row), values.get(row)) {
                        (true, Some(n)) => {
                            f.mant[at + lane] = *n;
                            f.scales[at + lane] = 0;
                        }
                        _ => slow.set(lane),
                    }
                }
            }
            (
                Kind::Str,
                Values::Utf8 { .. }
                | Values::Text { .. }
                | Values::LargeUtf8 { .. }
                | Values::Strs(_)
                | Values::Dict { .. },
            ) => {
                for lane in Lanes::of(active) {
                    let row = index(f, lane);
                    match (column.valid(row), column.text(row)) {
                        (true, Some(t)) => f.put_text(dst, lane, t),
                        _ => slow.set(lane),
                    }
                }
            }
            (Kind::Dyn, Values::Any(values)) => {
                for lane in Lanes::of(active) {
                    let row = index(f, lane);
                    match (column.valid(row), values.get(row)) {
                        (true, Some(value)) => f.regs[at + lane] = value.clone(),
                        _ => slow.set(lane),
                    }
                }
            }
            (Kind::Date, Values::Date(values)) => {
                for lane in Lanes::of(active) {
                    let row = index(f, lane);
                    match (column.valid(row), values.get(row)) {
                        (true, Some(date)) => f.dates[at + lane] = Date(*date),
                        _ => slow.set(lane),
                    }
                }
            }
            (
                Kind::Bool,
                Values::Bool { .. }
                | Values::Dict {
                    values: Dictionary::Bool { .. },
                    ..
                },
            ) => {
                let mut word = f.none();
                for lane in Lanes::of(active) {
                    let row = index(f, lane);
                    match (column.valid(row), column.boolean(row)) {
                        (true, Some(b)) => word.put(lane, b),
                        _ => slow.set(lane),
                    }
                }
                f.bits[d] = (f.bits[d] & !active) | word;
            }
            (Kind::List, _) => {
                let child = column.items().filter(|child| {
                    child.validity.is_none()
                        && matches!(
                            child.values,
                            Values::Scaled { .. }
                                | Values::Text { .. }
                                | Values::Bool { .. }
                                | Values::Utf8 { .. }
                                | Values::LargeUtf8 { .. }
                                | Values::Strs(_)
                                | Values::I64(_)
                                | Values::Dec(_)
                        )
                });
                if let Some(child) = child {
                    for lane in Lanes::of(active) {
                        let row = index(f, lane);
                        let Some((a, b)) = column.list_range(row) else {
                            slow.set(lane);
                            continue;
                        };
                        let start = f.items.len() as u32;
                        match child.values {
                            Values::Scaled { mant, scale } => {
                                match mant.get(a..b).zip(scale.get(a..b)) {
                                    Some((m, sc)) => f.items.extend_scaled_column(m, sc),
                                    None => {
                                        slow.set(lane);
                                        continue;
                                    }
                                }
                            }
                            Values::Bool { bits, offset } => {
                                for i in a..b {
                                    f.items.push(Item::Bool(Bits::get(bits, offset + i)));
                                }
                            }
                            Values::I64(values) => match values.get(a..b) {
                                Some(values) => {
                                    values.iter().for_each(|v| f.items.push(Item::Num(*v, 0)))
                                }
                                None => {
                                    slow.set(lane);
                                    continue;
                                }
                            },
                            Values::Dec(values) => match values.get(a..b) {
                                Some(values) => values.iter().for_each(|v| {
                                    f.items.push(match Scaled::parts(v) {
                                        Some((m, s)) => Item::Num(m, s),
                                        None => Item::Value(Variable::Number(*v)),
                                    })
                                }),
                                None => {
                                    slow.set(lane);
                                    continue;
                                }
                            },
                            Values::Text { offsets: co, data }
                                if co
                                    .get(a)
                                    .is_some_and(|&i| data.is_char_boundary(i as usize))
                                    && Self::block(
                                        f,
                                        co.get(a..=b).map(|o| o.iter().map(|x| *x as i64)),
                                        data.as_bytes(),
                                    ) => {}
                            Values::Utf8 { offsets: co, data }
                                if Self::block(
                                    f,
                                    co.get(a..=b).map(|o| o.iter().map(|x| *x as i64)),
                                    data,
                                ) => {}
                            Values::LargeUtf8 { offsets: co, data }
                                if Self::block(
                                    f,
                                    co.get(a..=b).map(|o| o.iter().copied()),
                                    data,
                                ) => {}
                            Values::Text { .. }
                            | Values::Utf8 { .. }
                            | Values::LargeUtf8 { .. }
                            | Values::Strs(_) => {
                                if (a..b).any(|i| child.text(i).is_none()) {
                                    slow.set(lane);
                                    continue;
                                }
                                for i in a..b {
                                    let (x, y) = f.intern(child.text(i).unwrap_or_default());
                                    f.items.push(Item::Text(x, y));
                                }
                            }
                            _ => {
                                slow.set(lane);
                                continue;
                            }
                        }
                        f.lists[at + lane] = (start, f.items.len() as u32);
                    }
                } else {
                    slow = active;
                }
            }
            _ => slow = active,
        }
        if kind != Kind::Dyn {
            f.boxed[d] &= !(active & !slow);
        }
        if kind == Kind::Num {
            f.wide[d] &= !(active & !slow);
        }
        Self::fill_slow(f, dst, column, slow, index);
    }

    fn block<M: LaneSet>(
        f: &mut Frame<M>,
        offsets: Option<impl Iterator<Item = i64> + Clone>,
        data: &[u8],
    ) -> bool {
        let Some(offsets) = offsets else {
            return false;
        };
        let mut bounds = offsets.clone();
        let (Some(first), Some(last)) = (bounds.next(), offsets.clone().last()) else {
            return false;
        };
        let (Ok(lo), Ok(hi)) = (usize::try_from(first), usize::try_from(last)) else {
            return false;
        };
        let Some(text) = data
            .get(lo..hi)
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
        else {
            return false;
        };
        let mut previous = lo;
        for offset in offsets.clone() {
            let Ok(at) = usize::try_from(offset) else {
                return false;
            };
            if at < previous || at > hi || !text.is_char_boundary(at - lo) {
                return false;
            }
            previous = at;
        }
        let base = f.arena.len();
        f.arena.push_str(text);
        let mut start = lo;
        for end in offsets.skip(1) {
            let end = end as usize;
            let (x, y) = ((base + start - lo) as u32, (base + end - lo) as u32);
            f.items.push(Item::Text(x, y));
            start = end;
        }
        true
    }

    pub(super) fn fill_slow<M: LaneSet>(
        f: &mut Frame<M>,
        dst: Reg,
        column: &Column,
        slow: M,
        index: impl Fn(&Frame<M>, usize) -> usize,
    ) {
        let kind = f.kind(dst);
        for lane in Lanes::of(slow) {
            let row = index(f, lane);
            if !column.valid(row) {
                f.null(dst, lane);
                continue;
            }
            match kind {
                Kind::Num => match column.number(row) {
                    Some(n) => {
                        f.put_number(dst, lane, n);
                        f.boxed[dst as usize].unset(lane);
                    }
                    None => f.set(dst, lane, column.variable(row)),
                },
                Kind::Bool => match column.boolean(row) {
                    Some(b) => f.set(dst, lane, Variable::Bool(b)),
                    None => f.set(dst, lane, column.variable(row)),
                },
                Kind::Dyn | Kind::Str | Kind::Date | Kind::List => {
                    f.set(dst, lane, column.variable(row))
                }
            }
        }
    }
}

#[cfg(test)]
mod dynamic_index {
    use crate::context::EvaluationContext;
    use crate::lane::{
        Column, Columns, Dictionary, LaneProgram, LaneRunner, Op, Output, Values, LANES,
    };
    use crate::scope::Scope;
    use crate::variable::Variable;
    use rust_decimal::Decimal;
    use std::rc::Rc;

    #[test]
    fn repeated_codes_reuse_text_and_failures_but_never_share_split_arrays() {
        use crate::lane::builtins::Out;
        use serde_json::json;
        use std::collections::HashSet;

        let keys: Vec<i32> = (0..LANES + 5).map(|i| (i % 2) as i32).collect();
        let column = Column::new(Values::Dict {
            keys: &keys,
            values: Dictionary::Text {
                offsets: &[0, 3, 6],
                data: "a,bc,d",
                valid: None,
            },
        });
        let columns = Columns::new(keys.len()).column("s", column);
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let split = LaneProgram::standard("split(s, ',')").unwrap();
        for program in [&split, &split.specialize_columns(&columns).unwrap()] {
            let mut rows = Vec::new();
            let mut handles = HashSet::new();
            runner.evaluate_columns(program, &context, &columns, |i, result| {
                let value = result.unwrap();
                let handle = value.as_array().unwrap();
                assert!(
                    handles.insert(Rc::as_ptr(&handle)),
                    "duplicate receiver at {i}"
                );
                rows.push(value);
            });
            assert_eq!(rows.len(), keys.len());
            assert_eq!(runner.wide[0].memo[0].len(), 2);
            rows[0].as_array().unwrap().borrow_mut().clear();
            assert_eq!(rows[2].to_value(), json!(["a", "b"]));
            assert_eq!(rows[LANES].to_value(), json!(["a", "b"]));
            assert_eq!(rows[LANES + 1].to_value(), json!(["c", "d"]));
        }

        let upper = LaneProgram::standard("upper(s)").unwrap();
        let expected = ["A,B", "C,D"];
        runner.evaluate_columns(&upper, &context, &columns, |i, result| {
            assert_eq!(result.unwrap().as_str(), Some(expected[i % 2]));
        });
        let frame = &mut runner.wide[0];
        for (i, expected) in expected.into_iter().enumerate() {
            let (a, b) = frame.shared[0][i];
            assert_eq!(&frame.arena[a as usize..b as usize], expected);
            let hit = frame.memo[0][i].evaluate(|| panic!("missing text result"));
            assert!(matches!(hit, Ok(Out::Str(s)) if s.as_str() == expected));
        }

        let fail = LaneProgram::standard("number(s)").unwrap();
        let mut failures = 0;
        runner.evaluate_columns(&fail, &context, &columns, |i, result| {
            assert!(result.is_err());
            assert_eq!(i, failures);
            failures += 1;
        });
        assert_eq!(failures, columns.rows);
        for i in 0..2 {
            let hit = runner.wide[0].memo[0][i].evaluate(|| panic!("missing failure"));
            assert!(hit.is_err());
        }
    }

    #[test]
    fn scaled_loads_agree_for_dense_selected_dictionary_and_exported_values() {
        use crate::lane::Kind;

        let mant = &[10, -19, i64::MAX, 1230, 10];
        let scale = &[29, 29, 255, 3, 255];
        let valid = &[0b01111];
        let expected = [
            Decimal::new(1, 28),
            Decimal::new(-1, 28),
            Decimal::new(0, 28),
            Decimal::new(1230, 3),
        ];
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        for column in [
            Column::with_validity(Values::Scaled { mant, scale }, valid, 0),
            Column::new(Values::Dict {
                keys: &[0, 1, 2, 3, -1],
                values: Dictionary::Scaled {
                    mant,
                    scale,
                    valid: None,
                },
            }),
            Column::new(Values::Dict {
                keys: &[0, 1, 2, 3, 4],
                values: Dictionary::Scaled {
                    mant,
                    scale,
                    valid: Some(valid),
                },
            }),
        ] {
            let columns = Columns::new(5).column("x", column);
            let program = LaneProgram::standard("x")
                .unwrap()
                .specialize_columns(&columns)
                .unwrap();
            let mut output = Output::default();
            runner.evaluate_columns_into(&program, &context, &columns, &mut output);
            assert_eq!(output.kind(), Kind::Num);
            assert_eq!(&output.scales()[..4], &[28, 28, 28, 3]);
            assert_eq!(&output.mantissas()[..4], &[1, -1, 0, 1230]);
            for (i, n) in expected.into_iter().enumerate() {
                assert_eq!(column.number(i).unwrap().serialize(), n.serialize());
                let Variable::Number(actual) = output.variable(i).unwrap().unwrap() else {
                    panic!()
                };
                assert_eq!(actual.serialize(), n.serialize());
            }
            assert_eq!(output.variable(4).unwrap().unwrap(), Variable::Null);

            let roots: Vec<_> = (0..5).map(|_| Scope::default()).collect();
            let subset = [2, 4, 1, 3, 0, 2];
            let mut seen = Vec::new();
            runner.evaluate_bound(
                &program,
                &context,
                &roots,
                &columns,
                &|name| columns.bind(name),
                Some(&subset),
                |row, actual| {
                    seen.push(row);
                    let want = expected
                        .get(row)
                        .copied()
                        .map_or(Variable::Null, Variable::Number);
                    assert_eq!(actual.unwrap(), [want]);
                },
            );
            assert_eq!(seen, subset);

            // The raw second value is -19e-29. Truncating only after
            // multiplication would return -19e-28 instead of -10e-28.
            let test = LaneProgram::standard("(x ?? 0) * 10")
                .unwrap()
                .specialize_columns(&columns)
                .unwrap();
            runner.evaluate_columns(&test, &context, &columns, |i, actual| {
                let n = expected.get(i).copied().unwrap_or_default();
                assert_eq!(actual.unwrap(), Variable::Number(n * Decimal::from(10)));
            });
        }
    }

    fn check_lists(column: Column<'_>, expressions: &[&str]) {
        use crate::lane::{Kind, Shape};
        let columns = Columns::new(column.len()).column("xs", column);
        let roots: Vec<_> = (0..columns.rows)
            .map(|i| Scope::new(columns.row(i)))
            .collect();
        let subset = [3, 0, 2, 1, 0, 4];
        let context = EvaluationContext::default();
        let mut scalar = LaneRunner::new();
        let mut vector = LaneRunner::new();
        for &source in expressions {
            let plain = LaneProgram::standard(source).unwrap();
            let typed = plain.specialize_columns(&columns).unwrap();
            let expected: Vec<_> = roots
                .iter()
                .map(|row| scalar.evaluate_one(&plain, &context, row).unwrap())
                .collect();
            for program in [&plain, &typed] {
                let mut output = Output::default();
                vector.evaluate_columns_into(program, &context, &columns, &mut output);
                for (i, want) in expected.iter().enumerate() {
                    assert_eq!(
                        &output.variable(i).unwrap().unwrap(),
                        want,
                        "{source} at {i}"
                    );
                }
                if let Shape::List(child) = output.shape() {
                    if child.kind() == Kind::Num {
                        assert!(child.scales().iter().all(|s| *s <= 28), "{source}");
                    }
                }
                let mut seen = Vec::new();
                vector.evaluate_bound(
                    program,
                    &context,
                    &roots,
                    &columns,
                    &|name| columns.bind(name),
                    Some(&subset),
                    |i, result| {
                        seen.push(i);
                        assert_eq!(&result.unwrap()[0], &expected[i], "{source} selected {i}");
                    },
                );
                assert_eq!(seen, subset);
            }
        }
    }

    #[test]
    fn list_reductions_normalize_each_member_before_combining_mantissas() {
        let numbers = Dictionary::Scaled {
            mant: &[9, 9, 19, -9, 123, 77, i64::MAX, i64::MIN, 19, 9],
            scale: &[29, 29, 29, 29, 2, 2, 255, 255, 29, 28],
            valid: None,
        };
        let offsets = &[0, 2, 4, 6, 8, 10];
        let list = Column::new(Values::List {
            offsets,
            child: numbers,
        });
        let sum = LaneProgram::standard("sum(xs)").unwrap();
        assert!(sum
            .program()
            .steps
            .iter()
            .any(|s| matches!(&s.op, Op::LoadCall(_))));
        let mut output = Output::default();
        LaneRunner::new().evaluate_columns_into(
            &sum,
            &EvaluationContext::default(),
            &Columns::new(5).column("xs", list),
            &mut output,
        );
        let expected = [
            Decimal::ZERO,
            Decimal::new(1, 28),
            Decimal::TWO,
            Decimal::ZERO,
            Decimal::new(10, 28),
        ];
        for (i, value) in expected.into_iter().enumerate() {
            assert_eq!(
                output.variable(i).unwrap().unwrap(),
                Variable::Number(value)
            );
        }

        let children = Column::new(Values::Dict {
            keys: &[1, 0, 3, 2, 5, 4, 7, 6, 9, 8],
            values: numbers,
        });
        let coded_items = Column::new(Values::List {
            offsets,
            child: (&children).into(),
        });
        let parents = Column::new(Values::Dict {
            keys: &[0, 0, 4, 2, 3],
            values: (&list).into(),
        });
        for column in [list, coded_items, parents] {
            check_lists(
                column,
                &[
                    "xs",
                    "sum(xs)",
                    "min(xs)",
                    "max(xs)",
                    "avg(xs)",
                    "sum(map(xs, #))",
                    "map(xs, # * 10)",
                    "len(filter(xs, # > 0))",
                ],
            );
        }
    }

    #[test]
    fn scaled_struct_projections_and_filtered_folds_match_scalar_rows() {
        let raw = Values::Scaled {
            mant: &[9, 9, 19, -9, 123, 77, i64::MAX, i64::MIN, 19, 9],
            scale: &[29, 29, 29, 29, 2, 2, 255, 255, 29, 28],
        };
        let fields = [
            ("v", Column::new(raw)),
            ("nullable", Column::with_validity(raw, &[0b11_0101_0111], 0)),
            (
                "keep",
                Column::new(Values::Bool {
                    bits: &[0b01_0101_0111],
                    offset: 0,
                }),
            ),
        ];
        let items = Column::new(Values::Struct {
            fields: &fields,
            len: 10,
        });
        let list = Column::new(Values::List {
            offsets: &[0, 2, 4, 6, 8, 10],
            child: (&items).into(),
        });
        let fold = LaneProgram::standard("sum(map(xs, #.v))").unwrap();
        assert!(fold
            .program()
            .steps
            .iter()
            .any(|s| matches!(&s.op, Op::Fold(_))));
        check_lists(
            list,
            &[
                "map(xs, #.v)",
                "map(filter(xs, #.keep), #.v)",
                "sum(map(xs, #.v))",
                "sum(map(filter(xs, #.keep), #.v))",
                "sum(map(xs, #.nullable ?? 0))",
                "avg(map(xs, #.v))",
                "min(map(xs, #.v))",
                "max(map(xs, #.v))",
            ],
        );
    }

    #[test]
    fn dictionary_equality_decodes_keys_outside_the_memoized_range() {
        let numbers = Column::new(Values::I64(&[1, 2]));
        let column = Column::new(Values::Dict {
            keys: &[1, 0, 2, -1, 255, 256, 3],
            values: (&numbers).into(),
        });
        let columns = Columns::new(7).column("x", column);
        let context = EvaluationContext::default();
        let mut vector = LaneRunner::new();
        let mut scalar = LaneRunner::new();
        for text in ["x == null", "x != null", "x == 2"] {
            let plain = LaneProgram::standard(text).unwrap();
            for program in [&plain, &plain.specialize_columns(&columns).unwrap()] {
                let mut seen = 0;
                vector.evaluate_columns(program, &context, &columns, |row, actual| {
                    let scope = Scope::new(columns.row(row));
                    let expected = scalar.evaluate_one(&plain, &context, &scope);
                    assert_eq!(actual.unwrap(), expected.unwrap(), "{text} at {row}");
                    seen += 1;
                });
                assert_eq!(seen, columns.rows);
            }
        }
    }

    #[test]
    fn logical_spans_match_decoded_text_items_for_both_load_kinds() {
        let text = Column::new(Values::Text {
            offsets: &[0, 2, 3],
            data: "éx",
        });
        let split = Column::new(Values::Text {
            offsets: &[1, 1, 2],
            data: "é",
        });
        let mut scalar = LaneRunner::new();
        let mut vector = LaneRunner::new();
        let context = EvaluationContext::default();
        for child in [&text, &split] {
            let list = Column::new(Values::List {
                offsets: &[0, 1, 4, 1, -1, 2],
                child: child.into(),
            });
            let dict = Column::new(Values::Dict {
                keys: &[1, 0, 7, -1, 4, 2],
                values: (&list).into(),
            });
            for column in [list, dict] {
                let columns = Columns::new(7).column("a", column);
                for expr in [
                    "a",
                    "len(a)",
                    "len(a ?? [])",
                    "null in a",
                    "contains(a, '')",
                    "map(a ?? [], #)",
                    "count(a ?? [], # == null)",
                ] {
                    let plain = LaneProgram::standard(expr).unwrap();
                    for program in [&plain, &plain.specialize_columns(&columns).unwrap()] {
                        let mut seen = 0;
                        vector.evaluate_columns(program, &context, &columns, |row, actual| {
                            let scope = Scope::new(columns.row(row));
                            let expected = scalar.evaluate_one(&plain, &context, &scope);
                            assert_eq!(actual.ok(), expected.ok(), "{expr} at {row}");
                            seen += 1;
                        });
                        assert_eq!(seen, columns.rows);
                    }
                }
            }
        }
    }

    #[test]
    fn dynamic_receivers_honor_offsets_masks_and_row_order() {
        let fields = [("v", Column::new(Values::I64(&[2, 7, 9, 12, 15])))];
        let child = Column::with_validity(
            Values::Struct {
                fields: &fields,
                len: 5,
            },
            &[0b11101],
            0,
        );
        let lists = Column::with_validity(
            Values::List {
                offsets: &[0, 2, 2, 3, 4, 5],
                child: (&child).into(),
            },
            &[0b11011],
            0,
        );
        let keys: Vec<_> = (0..1031).map(|i| i % 6 - 1).collect();
        let indices: Vec<_> = (0..1031).map(|i| (i / 6) % 4 - 1).collect();
        let columns = Columns::new(keys.len())
            .column(
                "a.items",
                Column::new(Values::Dict {
                    keys: &keys,
                    values: (&lists).into(),
                }),
            )
            .column("index", Column::new(Values::I64(&indices)));
        let context = EvaluationContext::default();
        let mut rows = LaneRunner::new();
        let mut vector = LaneRunner::new();
        for source in [
            "a.items[index].v",
            "a.items[len(a.items) - 1].v",
            "index < 0 ? 0 : a.items[index].v",
            "len(a.items)",
            "len(a.items ?? [])",
            "map(a.items, #.v)",
            "map(a.items ?? [], #.v)",
        ] {
            let p = LaneProgram::standard(source).unwrap();
            if source.contains("a.items[") {
                assert!(p
                    .program()
                    .steps
                    .iter()
                    .any(|step| matches!(&step.op, Op::IndexSource { .. })));
            }
            let mut seen = 0;
            vector.evaluate_columns(&p, &context, &columns, |row, actual| {
                let expected = rows.evaluate_one(&p, &context, &Scope::new(columns.row(row)));
                assert_eq!(actual.ok(), expected.ok(), "{source} row {row}");
                seen += 1;
            });
            assert_eq!(seen, keys.len());
        }
    }
}
