use super::argument::{Arg, Env, Moment};
use super::Fail;
use crate::variable::Symbol;
use crate::vm::date::{Duration, DurationUnit, VmDate};
use crate::vm::helpers::{date_time, date_time_end_of, date_time_start_of, time, DateUnit};
use crate::vm::VMError;
use chrono::format::Item;
use chrono::{DateTime, Datelike, NaiveDateTime, Timelike};
use chrono_tz::Tz;
use rust_decimal::{prelude::ToPrimitive, Decimal};

pub(super) struct Dates;
impl Dates {
    pub fn date(value: &Arg, zone: Option<Tz>, env: &Env) -> VmDate {
        match value {
            Arg::Absent => VmDate::at(env.now(), env.timezone()),
            _ => Moment::of(value, zone, env),
        }
    }
    pub fn set(date: &VmDate, unit: DurationUnit, value: Decimal) -> Result<VmDate, Fail> {
        Ok(date.set(value.to_u32().ok_or("Invalid duration value")?, unit))
    }
    pub fn format(date: &VmDate, layout: Option<&[Item]>, env: &Env) -> Result<Symbol, Fail> {
        match (&date.0, layout) {
            (Some(date), Some(layout)) => {
                env.text(|out| date.format_with_items(layout.iter()).write_to(out))
            }
            _ => date.format(None).map(Into::into),
        }
        .map_err(|_| "Invalid date format".into())
    }

    pub fn second(date: &VmDate) -> Option<i64> {
        Some(date.0?.second().into())
    }
    pub fn minute(date: &VmDate) -> Option<i64> {
        Some(date.0?.minute().into())
    }
    pub fn hour(date: &VmDate) -> Option<i64> {
        Some(date.0?.hour().into())
    }
    pub fn day(date: &VmDate) -> Option<i64> {
        Some(date.0?.day().into())
    }
    pub fn weekday(date: &VmDate) -> Option<i64> {
        Some(date.0?.weekday().number_from_monday().into())
    }
    pub fn day_of_year(date: &VmDate) -> Option<i64> {
        Some(date.0?.ordinal().into())
    }
    pub fn week(date: &VmDate) -> Option<i64> {
        Some(date.0?.iso_week().week().into())
    }
    pub fn month(date: &VmDate) -> Option<i64> {
        Some(date.0?.month().into())
    }
    pub fn quarter(date: &VmDate) -> Option<i64> {
        Some(date.0?.quarter().into())
    }
    pub fn year(date: &VmDate) -> Option<i64> {
        Some(date.0?.year().into())
    }
    pub fn timestamp(date: &VmDate) -> Option<i64> {
        date.0.as_ref().map(DateTime::timestamp_millis)
    }
    pub fn offset_name(date: &VmDate) -> Option<&'static str> {
        Some(date.0?.timezone().name())
    }

    pub fn is_leap_year(date: &VmDate) -> Option<bool> {
        Some(date.0?.date_naive().leap_year())
    }
    fn is_day(date: &VmDate, day: VmDate) -> Option<bool> {
        date.0.map(|_| date.is_same(&day, Some(DurationUnit::Day)))
    }
    pub fn is_yesterday(date: &VmDate, env: &Env) -> Option<bool> {
        Self::is_day(
            date,
            VmDate::at(env.now(), env.timezone()).sub(Duration::day()),
        )
    }
    pub fn is_today(date: &VmDate, env: &Env) -> Option<bool> {
        Self::is_day(date, VmDate::at(env.now(), env.timezone()))
    }
    pub fn is_tomorrow(date: &VmDate, env: &Env) -> Option<bool> {
        Self::is_day(
            date,
            VmDate::at(env.now(), env.timezone()).add(Duration::day()),
        )
    }
}

pub(super) struct Times;
impl Times {
    const INVALID: Fail = Fail::Borrowed("Failed to convert value to date time");
    fn moment(value: &Arg, env: &Env) -> Result<NaiveDateTime, Fail> {
        if let Some(n) = value.number() {
            let seconds = n.to_i64();
            let seconds = seconds.ok_or("Opcode DateManipulation: Failed to extract date")?;
            return DateTime::from_timestamp(seconds, 0)
                .map(|moment| moment.naive_utc())
                .ok_or(Self::INVALID);
        }
        let instant = value.date().and_then(|date| date.0);
        value
            .text()
            .and_then(|text| date_time(text, || env.now()).ok())
            .or_else(|| instant.map(|date| date.naive_local()))
            .ok_or(Self::INVALID)
    }
    fn message(error: VMError) -> Fail {
        error.to_string().into()
    }
    fn whole<T>(n: Option<T>) -> Result<T, Fail> {
        n.ok_or("Number overflow".into())
    }
    pub fn date(value: &Arg, env: &Env) -> Result<i64, Fail> {
        if let Some(n) = value.number() {
            return Self::whole(n.to_i64());
        }
        match value.string() {
            Some(text) => date_time(text, || env.now()).map_err(Self::message),
            None => {
                Self::moment(value, env).map_err(|_| "Unsupported type for date function".into())
            }
        }
        .map(|moment| moment.and_utc().timestamp())
    }
    pub fn time(value: &Arg, env: &Env) -> Result<i64, Fail> {
        if let Some(n) = value.number() {
            return Self::whole(n.to_u32()).map(Into::into);
        }
        let parsed = value.text().map(|text| time(text, || env.now()));
        match parsed {
            Some(Ok(time)) => Ok(time),
            Some(Err(error)) if !value.dynamic() => Err(Self::message(error)),
            _ if value.dynamic() => Self::moment(value, env).map(|moment| moment.time()),
            _ => Err("Unsupported type for time function".into()),
        }
        .map(|time| time.num_seconds_from_midnight().into())
    }
    pub fn duration(value: &Arg) -> Result<Decimal, Fail> {
        match (value.string(), value.number()) {
            (Some(text), _) => humantime::parse_duration(text)
                .map(|duration| duration.as_secs())
                .map_err(|e| e.to_string().into()),
            (_, Some(n)) => Self::whole(n.to_u64()),
            _ => Err("Unsupported type for duration function".into()),
        }
        .map(Into::into)
    }
    pub fn year(value: &Arg, env: &Env) -> Result<i64, Fail> {
        Ok(Self::moment(value, env)?.year().into())
    }
    pub fn day_of_week(value: &Arg, env: &Env) -> Result<i64, Fail> {
        let weekday = Self::moment(value, env)?.weekday();
        Ok(weekday.number_from_monday().into())
    }
    pub fn day_of_month(value: &Arg, env: &Env) -> Result<i64, Fail> {
        Ok(Self::moment(value, env)?.day().into())
    }
    pub fn day_of_year(value: &Arg, env: &Env) -> Result<i64, Fail> {
        Ok(Self::moment(value, env)?.ordinal().into())
    }
    pub fn week_of_year(value: &Arg, env: &Env) -> Result<i64, Fail> {
        Ok(Self::moment(value, env)?.iso_week().week().into())
    }
    pub fn month_of_year(value: &Arg, env: &Env) -> Result<i64, Fail> {
        Ok(Self::moment(value, env)?.month().into())
    }
    pub fn month_string(value: &Arg, env: &Env) -> Result<Symbol, Fail> {
        Ok(Self::moment(value, env)?.format("%b").to_string().into())
    }
    pub fn weekday_string(value: &Arg, env: &Env) -> Result<Symbol, Fail> {
        Ok(Self::moment(value, env)?.weekday().to_string().into())
    }
    pub fn date_string(value: &Arg, env: &Env) -> Result<Symbol, Fail> {
        Ok(Self::moment(value, env)?.to_string().into())
    }
    fn unit(name: &str) -> Result<DateUnit, Fail> {
        DateUnit::try_from(name).map_err(|_| "Invalid date unit".into())
    }
    pub fn start_of(value: &Arg, unit: &str, env: &Env) -> Result<i64, Fail> {
        let moment = Self::moment(value, env)?;
        let start = date_time_start_of(moment, Self::unit(unit)?);
        let start = start.ok_or("Failed to calculate start of period")?;
        Ok(start.and_utc().timestamp())
    }
    pub fn end_of(value: &Arg, unit: &str, env: &Env) -> Result<i64, Fail> {
        let moment = Self::moment(value, env)?;
        let end = date_time_end_of(moment, Self::unit(unit)?);
        let end = end.ok_or("Failed to calculate end of period")?;
        Ok(end.and_utc().timestamp())
    }
}
