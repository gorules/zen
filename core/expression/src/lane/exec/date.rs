use super::frame::Frame;
use super::Executor;
use crate::context::EvaluationContext;
use crate::functions::{DateMethod, FunctionKind, InternalFunction, MethodKind};
use crate::lane::builtins::{Arg, Dates, RowContext};
use crate::lane::date::{Date, DurationUnit, DynamicVariableExt, Formats};
use crate::lane::mask::{LaneSet, Lanes};
use crate::lane::program::{Input, Kind, Reg};
use crate::variable::Variable;
use std::str::FromStr;

#[derive(Clone, Copy)]
enum Zoning {
    Context,
    Fixed(chrono_tz::Tz),
    Column(Reg),
}

impl Executor {
    pub(super) fn date_call<M: LaneSet>(
        dst: Reg,
        kind: &FunctionKind,
        args: &[Input],
        active: M,
        f: &mut Frame<M>,
        ctx: RowContext,
    ) -> M {
        let mut done = f.none();
        if !matches!(kind, FunctionKind::Internal(InternalFunction::Date))
            || f.kind(dst) != Kind::Date
        {
            return done;
        }
        let (a, zoning) = match args {
            [Input::Reg(a)] => (*a, Zoning::Context),
            [Input::Reg(a), Input::Const(id)] => {
                match f.consts[*id as usize].as_str().map(chrono_tz::Tz::from_str) {
                    Some(Ok(zone)) => (*a, Zoning::Fixed(zone)),
                    _ => return done,
                }
            }
            [Input::Reg(a), Input::Reg(z)] if f.kind(*z) == Kind::Str => (*a, Zoning::Column(*z)),
            _ => return done,
        };
        let mut lanes = active & !f.boxed[a as usize];
        if let Zoning::Column(z) = zoning {
            lanes &= !f.boxed[z as usize];
        }
        let mut known: Option<((u32, u32), chrono_tz::Tz)> = None;
        let mut zone_of = |f: &Frame<M>, lane: usize| -> Option<Option<chrono_tz::Tz>> {
            match zoning {
                Zoning::Context => Some(None),
                Zoning::Fixed(zone) => Some(Some(zone)),
                Zoning::Column(z) => {
                    let span = f.spans[f.at(z, lane)];
                    let text = f.text(span);
                    match &known {
                        Some((prev, zone)) if f.text(*prev) == text => Some(Some(*zone)),
                        _ => {
                            let zone = chrono_tz::Tz::from_str(text).ok()?;
                            known = Some((span, zone));
                            Some(Some(zone))
                        }
                    }
                }
            }
        };
        match f.kind(a) {
            Kind::Date => {
                for lane in Lanes::of(lanes) {
                    let Some(zone) = zone_of(f, lane) else {
                        continue;
                    };
                    let date = f.dates[f.at(a, lane)];
                    let at = f.at(dst, lane);
                    f.dates[at] = zone.map_or(date, |zone| date.tz(zone));
                    f.boxed[dst as usize].unset(lane);
                    done.set(lane);
                }
            }
            Kind::Str => {
                let mut last: Option<((u32, u32), Option<chrono_tz::Tz>, Date)> = None;
                for lane in Lanes::of(lanes) {
                    let Some(zone) = zone_of(f, lane) else {
                        continue;
                    };
                    let span = f.spans[f.at(a, lane)];
                    let text = f.text(span);
                    let date = match &last {
                        Some((prev, seen, date)) if *seen == zone && f.text(*prev) == text => *date,
                        _ => Date::text(text, zone, ctx.context()),
                    };
                    let at = f.at(dst, lane);
                    f.dates[at] = date;
                    f.boxed[dst as usize].unset(lane);
                    last = Some((span, zone, date));
                    done.set(lane);
                }
            }
            _ => {}
        }
        done
    }

    #[inline]
    pub(super) fn dated<M: LaneSet>(f: &Frame<M>, reg: Reg) -> bool {
        matches!(f.kind(reg), Kind::Date | Kind::Dyn)
    }

    #[inline]
    pub(super) fn same_date(a: &Date, b: &Date) -> bool {
        match (a.0, b.0) {
            (Some(x), Some(y)) => x == y && x.timezone() == y.timezone(),
            (None, None) => true,
            _ => false,
        }
    }

    #[inline]
    pub(super) fn date_at<M: LaneSet>(f: &Frame<M>, reg: Reg, lane: usize) -> Option<Date> {
        let at = f.at(reg, lane);
        match (f.kind(reg), f.boxed[reg as usize].get(lane)) {
            (Kind::Date, false) => Some(f.dates[at]),
            _ => match &f.regs[at] {
                Variable::Dynamic(dynamic) => dynamic.as_date(),
                _ => None,
            },
        }
    }

    fn unit_arg<M: LaneSet>(f: &Frame<M>, rest: &[Input]) -> Option<Option<DurationUnit>> {
        match rest {
            [] => Some(None),
            [Input::Const(id)] => f.consts[*id as usize]
                .as_str()
                .and_then(DurationUnit::parse)
                .map(Some),
            _ => None,
        }
    }

    fn fixed<M: LaneSet>(f: &Frame<M>, other: &Input) -> Option<Option<Date>> {
        match other {
            Input::Const(id) => Arg::of(&f.consts[*id as usize]).date().map(Some),
            Input::Reg(reg) if Self::dated(f, *reg) => Some(None),
            Input::Reg(_) => None,
        }
    }

    pub(super) fn date_method<M: LaneSet>(
        dst: Reg,
        kind: &MethodKind,
        args: &[Input],
        active: M,
        f: &mut Frame<M>,
        context: &EvaluationContext,
    ) -> M {
        let mut done = f.none();
        match (args, f.kind(dst)) {
            ([Input::Reg(this)], Kind::Num) if Self::dated(f, *this) => {
                for lane in Lanes::of(active) {
                    let Some(date) = Self::date_at(f, *this, lane) else {
                        continue;
                    };
                    if let Some(n) = Dates::part_of(kind, &date) {
                        f.put_scaled(dst, lane, n, 0);
                        done.set(lane);
                    }
                }
            }
            ([Input::Reg(this), rest @ ..], Kind::Date) if Self::dated(f, *this) => {
                let fixed = match rest.iter().all(|a| matches!(a, Input::Const(_))) {
                    true => {
                        let consts: smallvec::SmallVec<[Arg; 4]> = std::iter::once(Arg::Null)
                            .chain(rest.iter().map(|a| match a {
                                Input::Const(id) => Arg::of(&f.consts[*id as usize]),
                                Input::Reg(_) => Arg::Null,
                            }))
                            .collect();
                        match Dates::shift(kind, &consts) {
                            Some(shift) => Some(shift),
                            None => return done,
                        }
                    }
                    false => None,
                };
                let mut last: Option<(Date, Date)> = None;
                for lane in Lanes::of(active) {
                    let Some(date) = Self::date_at(f, *this, lane) else {
                        continue;
                    };
                    let shifted = match &fixed {
                        Some(shift) => match last {
                            Some((from, to)) if Self::same_date(&from, &date) => to,
                            _ => {
                                let to = shift.apply(&date);
                                last = Some((date, to));
                                to
                            }
                        },
                        None => {
                            let values: smallvec::SmallVec<[Arg; 4]> = std::iter::once(Arg::Null)
                                .chain(rest.iter().map(|a| match *a {
                                    Input::Const(id) => Arg::of(&f.consts[id as usize]),
                                    Input::Reg(r) => f.arg_view(r, lane),
                                }))
                                .collect();
                            match Dates::shift(kind, &values) {
                                Some(shift) => shift.apply(&date),
                                None => continue,
                            }
                        }
                    };
                    let at = f.at(dst, lane);
                    f.dates[at] = shifted;
                    f.boxed[dst as usize].unset(lane);
                    done.set(lane);
                }
            }
            ([Input::Reg(this), Input::Const(id)], Kind::Str)
                if Self::dated(f, *this)
                    && matches!(kind, MethodKind::DateMethod(DateMethod::Format)) =>
            {
                let Variable::String(format) = f.consts[*id as usize].clone() else {
                    return done;
                };
                Formats::with(&format, |pattern| {
                    for lane in Lanes::of(active) {
                        let Some(date) = Self::date_at(f, *this, lane) else {
                            continue;
                        };
                        let start = f.arena.len();
                        match &date.0 {
                            Some(date_time) => {
                                if pattern.write(date_time, &format, &mut f.arena).is_err() {
                                    // Leave this lane for the fallible generic method.
                                    f.arena.truncate(start);
                                    continue;
                                }
                            }
                            None => f.arena.push_str("Invalid date"),
                        }
                        match f.arena.len() - start > Frame::<M>::INLINE_TEXT {
                            true => {
                                let text = Variable::String(f.arena[start..].into());
                                f.arena.truncate(start);
                                f.set(dst, lane, text);
                            }
                            false => {
                                let at = f.at(dst, lane);
                                f.spans[at] = (start as u32, f.arena.len() as u32);
                                f.boxed[dst as usize].unset(lane);
                            }
                        }
                        done.set(lane);
                    }
                });
            }
            ([Input::Reg(this)], Kind::Bool) if Self::dated(f, *this) => {
                let MethodKind::DateMethod(method) = kind;
                let method = *method;
                if !matches!(
                    method,
                    DateMethod::IsValid
                        | DateMethod::IsLeapYear
                        | DateMethod::IsToday
                        | DateMethod::IsYesterday
                        | DateMethod::IsTomorrow
                ) {
                    return done;
                }
                let mut reference: Option<Date> = None;
                let mut last: Option<(Date, bool)> = None;
                for lane in Lanes::of(active) {
                    let Some(date) = Self::date_at(f, *this, lane) else {
                        continue;
                    };
                    let hit = match (method, date.0) {
                        (DateMethod::IsValid, _) => date.is_valid(),
                        (_, None) => continue,
                        (DateMethod::IsLeapYear, Some(date_time)) => {
                            date_time.date_naive().leap_year()
                        }
                        _ => match last {
                            Some((from, hit)) if Self::same_date(&from, &date) => hit,
                            _ => {
                                let reference = *reference.get_or_insert_with(|| match method {
                                    DateMethod::IsYesterday => Date::yesterday(context),
                                    DateMethod::IsTomorrow => Date::tomorrow(context),
                                    _ => Date::now(context),
                                });
                                let hit = date.is_same(&reference, Some(DurationUnit::Day));
                                last = Some((date, hit));
                                hit
                            }
                        },
                    };
                    f.bits[dst as usize].put(lane, hit);
                    f.boxed[dst as usize].unset(lane);
                    done.set(lane);
                }
            }
            ([Input::Reg(this), other, rest @ ..], Kind::Bool | Kind::Num)
                if Self::dated(f, *this) =>
            {
                let (Some(unit), Some(fixed)) = (Self::unit_arg(f, rest), Self::fixed(f, other))
                else {
                    return done;
                };
                let diff = matches!(kind, MethodKind::DateMethod(DateMethod::Diff));
                if diff != (f.kind(dst) == Kind::Num) {
                    return done;
                }
                for lane in Lanes::of(active) {
                    let y = match (fixed, other) {
                        (Some(date), _) => Some(date),
                        (None, Input::Reg(reg)) => Self::date_at(f, *reg, lane),
                        _ => None,
                    };
                    let (Some(x), Some(y)) = (Self::date_at(f, *this, lane), y) else {
                        continue;
                    };
                    match diff {
                        true => {
                            let Some(n) = x.diff(&y, unit) else {
                                continue;
                            };
                            f.put_scaled(dst, lane, n, 0);
                        }
                        false => {
                            let Some(hit) = Dates::ordered(kind, &x, &y, unit) else {
                                continue;
                            };
                            f.bits[dst as usize].put(lane, hit);
                            f.boxed[dst as usize].unset(lane);
                        }
                    }
                    done.set(lane);
                }
            }
            _ => {}
        }
        done
    }
}
