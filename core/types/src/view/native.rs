use super::{Column, Output, ValueRef};
use crate::variable::Variable;
use chrono::{
    DateTime, Datelike, FixedOffset, NaiveDate, NaiveDateTime, Offset, SecondsFormat, TimeDelta,
    TimeZone, Utc,
};
use chrono_tz::Tz;
use rust_decimal::Decimal;
use serde_json::Number;
use std::cell::OnceCell;
use std::str::FromStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeUnit {
    Second,
    Millisecond,
    Microsecond,
    Nanosecond,
}
impl TimeUnit {
    fn per_second(self) -> i64 {
        match self {
            Self::Second => 1,
            Self::Millisecond => 1_000,
            Self::Microsecond => 1_000_000,
            Self::Nanosecond => 1_000_000_000,
        }
    }
    fn moment(self, count: i64) -> Option<NaiveDateTime> {
        let unit = self.per_second();
        let nanos = count.rem_euclid(unit) * (1_000_000_000 / unit);
        let moment = DateTime::from_timestamp(count.div_euclid(unit), nanos as u32)?;
        Some(moment.naive_utc())
    }
    fn count(self, moment: NaiveDateTime) -> Option<i64> {
        let since = moment.and_utc();
        let unit = i128::from(self.per_second());
        let nanos = i128::from(since.timestamp_subsec_nanos());
        let whole = i128::from(since.timestamp()) * unit;
        (whole + nanos * unit / 1_000_000_000).try_into().ok()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Zone {
    Named(Tz),
    Fixed(FixedOffset),
}
impl Zone {
    fn offset(self, moment: NaiveDateTime) -> FixedOffset {
        match self {
            Self::Named(zone) => zone.offset_from_utc_datetime(&moment).fix(),
            Self::Fixed(offset) => offset,
        }
    }
}
impl FromStr for Zone {
    type Err = chrono_tz::ParseError;
    fn from_str(name: &str) -> Result<Self, Self::Err> {
        match name.parse() {
            Ok(offset) => Ok(Self::Fixed(offset)),
            Err(_) => name.parse().map(Self::Named),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Buffer<'a> {
    Float64(&'a [f64]),
    Decimal128(&'a [i128], i8),
    Date32(&'a [i32]),
    Timestamp(&'a [i64], TimeUnit, Option<Zone>),
}

#[derive(Debug)]
pub struct Native<'a> {
    buffer: Buffer<'a>,
    cells: OnceCell<Output<'static>>,
}
impl<'a> From<Buffer<'a>> for Native<'a> {
    fn from(buffer: Buffer<'a>) -> Self {
        Self {
            buffer,
            cells: OnceCell::new(),
        }
    }
}
impl<'a> Native<'a> {
    pub fn buffer(&self) -> Buffer<'a> {
        self.buffer
    }
    pub(super) fn len(&self) -> usize {
        match self.buffer {
            Buffer::Float64(v) => v.len(),
            Buffer::Decimal128(v, _) => v.len(),
            Buffer::Date32(v) => v.len(),
            Buffer::Timestamp(v, ..) => v.len(),
        }
    }
    pub(super) fn column(&self) -> Column<'_> {
        let cells = self.cells.get_or_init(|| {
            let mut cells = Output::new();
            cells.collect_typed(self.len(), |i| self.read(i));
            cells
        });
        cells.column()
    }
    fn read(&self, i: usize) -> ValueRef<'static> {
        match self.buffer {
            Buffer::Float64(v) => Self::float(v[i]),
            Buffer::Decimal128(v, scale) => Self::scaled(v[i], scale),
            Buffer::Date32(v) => Self::date(v[i]),
            Buffer::Timestamp(v, unit, zone) => Self::timestamp(v[i], unit, zone),
        }
    }
    fn float(value: f64) -> ValueRef<'static> {
        if let Some(short) = Self::short(value) {
            return ValueRef::Number(short);
        }
        let number = Number::from_f64(value);
        let decimal = number.and_then(|n| Variable::decimal_from_number(&n));
        decimal.map_or(ValueRef::Null, ValueRef::Number)
    }
    /// Few enough digits to find them by division, which rounds correctly
    /// here. The scale is the one the printed number has.
    fn short(value: f64) -> Option<Decimal> {
        (1..=6).find_map(|scale| {
            let power = 10f64.powi(scale);
            let digits = (value * power).round();
            let exact = digits.abs() < 1e15 && digits / power == value;
            exact.then(|| Decimal::new(digits as i64, scale as u32))
        })
    }
    fn scaled(value: i128, scale: i8) -> ValueRef<'static> {
        let power = |digits| 10i128.checked_pow(digits);
        let decimal = match u32::try_from(scale) {
            Ok(scale) => (0..=scale).find_map(|dropped| {
                let kept = power(dropped).map_or(0, |p| {
                    let (whole, rest) = (value / p, value % p);
                    let up = rest.unsigned_abs() * 2 >= p.unsigned_abs();
                    whole + i128::from(up) * value.signum()
                });
                Decimal::try_from_i128_with_scale(kept, scale - dropped).ok()
            }),
            Err(_) => power(scale.unsigned_abs().into())
                .and_then(|p| value.checked_mul(p))
                .and_then(|n| Decimal::try_from_i128_with_scale(n, 0).ok()),
        };
        decimal.map_or(ValueRef::Null, ValueRef::Number)
    }
    fn date(days: i32) -> ValueRef<'static> {
        let date = NaiveDate::default().checked_add_signed(TimeDelta::days(days.into()));
        Self::calendar(date, |date| format!("{date:?}"))
    }
    fn timestamp(count: i64, unit: TimeUnit, zone: Option<Zone>) -> ValueRef<'static> {
        let Some(moment) = unit.moment(count) else {
            return ValueRef::Null;
        };
        let Some(zone) = zone else {
            return Self::calendar(Some(moment), |moment| format!("{moment:?}"));
        };
        let offset = Some(zone.offset(moment)).filter(|o| o.local_minus_utc() % 60 == 0);
        let offset = offset.unwrap_or(Utc.fix());
        Self::calendar(moment.checked_add_offset(offset), |_| {
            let local = offset.from_utc_datetime(&moment);
            local.to_rfc3339_opts(SecondsFormat::AutoSi, true)
        })
    }
    fn calendar<T: Datelike>(
        value: Option<T>,
        text: impl FnOnce(T) -> String,
    ) -> ValueRef<'static> {
        let value = value.filter(|value| (0..=9999).contains(&value.year()));
        value.map_or(ValueRef::Null, |value| ValueRef::String(text(value).into()))
    }
}

impl ValueRef<'_> {
    pub fn float(&self) -> Option<f64> {
        self.number()?.to_string().parse().ok()
    }
    pub fn date(&self) -> Option<i32> {
        let local = self.calendar(|moment| moment.naive_local())?;
        let days = local.date().signed_duration_since(NaiveDate::default());
        days.num_days().try_into().ok()
    }
    pub fn timestamp(&self, unit: TimeUnit) -> Option<i64> {
        unit.count(self.calendar(|moment| moment.naive_utc())?)
    }
    fn calendar(
        &self,
        read: impl FnOnce(DateTime<FixedOffset>) -> NaiveDateTime,
    ) -> Option<NaiveDateTime> {
        let text = match self {
            Self::Owned(Variable::Dynamic(value)) => value.as_text()?,
            _ => self.text()?,
        };
        let zoned = DateTime::parse_from_rfc3339(text).map(read).ok();
        zoned
            .or_else(|| text.parse().ok())
            .or_else(|| text.parse::<NaiveDate>().ok()?.and_hms_opt(0, 0, 0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_floats_read_as_they_print() {
        let mut state = 7u64;
        for i in 0..400_000u32 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let digits = (state >> 12) as i64 % 10i64.pow(1 + i % 16);
            let value = digits as f64 / 10f64.powi((i % 9) as i32);
            for value in [value, -value, value * 0.1, f64::from_bits(state)] {
                let printed = Number::from_f64(value);
                let printed = printed.and_then(|n| Variable::decimal_from_number(&n));
                if let Some(short) = Native::short(value) {
                    let printed = printed.unwrap();
                    assert_eq!(short, printed, "{value}");
                    assert_eq!(short.to_string(), printed.to_string(), "{value}");
                }
            }
        }
    }
}
