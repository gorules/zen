use crate::variable::DynamicVariable;
pub(crate) use crate::vm::date::duration::Duration;
pub(crate) use crate::vm::date::duration_unit::DurationUnit;
use crate::Variable;
use chrono::{DateTime, Offset, SecondsFormat, Utc};
use chrono_tz::Tz;
use serde_json::Value;
use std::any::Any;
use std::cell::OnceCell;
use std::cmp::Ordering;
use std::fmt::{Display, Formatter};
use std::rc::Rc;
use std::sync::OnceLock;

// Duration is a modified copy of `humantime`
mod duration;
mod duration_parser;
mod duration_unit;

#[derive(Debug, Clone)]
pub(crate) struct VmDate(pub Option<DateTime<Tz>>, Option<Rc<str>>, OnceCell<Rc<str>>);

impl PartialEq for VmDate {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for VmDate {}

impl PartialOrd for VmDate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for VmDate {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.cmp(&other.0)
    }
}

impl DynamicVariable for VmDate {
    fn type_name(&self) -> &'static str {
        "date"
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn to_value(&self) -> Value {
        Value::String(self.to_string())
    }

    fn as_text(&self) -> Option<&str> {
        let date_time = self.0?;
        Some(
            self.1
                .as_deref()
                .unwrap_or_else(|| self.2.get_or_init(|| Self::rfc3339(&date_time).into())),
        )
    }
}

impl Display for VmDate {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match (&self.0, &self.1) {
            (None, _) => write!(f, "Invalid date"),
            (Some(_), Some(text)) => write!(f, "{text}"),
            (Some(d), None) => f.write_str(&Self::rfc3339(d)),
        }
    }
}

impl From<Option<DateTime<Tz>>> for VmDate {
    fn from(value: Option<DateTime<Tz>>) -> Self {
        Self(value, None, OnceCell::new())
    }
}

impl VmDate {
    pub fn at(now: DateTime<Utc>, zone: Tz) -> Self {
        Self::from(Some(now.with_timezone(&zone)))
    }

    pub fn from_text(text: &str, zone: Tz) -> Option<Self> {
        helper::parse_text_in(text, zone)
            .map(|date_time| Self(Some(date_time), Some(Rc::from(text)), OnceCell::new()))
    }

    pub fn coerce(value: &Variable, zone: Tz) -> Option<Self> {
        match value {
            Variable::Dynamic(d) => d.as_date().cloned(),
            Variable::String(text) => Self::from_text(text, zone),
            _ => None,
        }
    }

    pub fn parses(text: &str) -> bool {
        helper::parse_text_in(text, system_timezone()).is_some()
    }

    pub fn source(&self) -> Option<&str> {
        self.1.as_deref()
    }

    pub fn textual(value: Variable) -> Variable {
        if let Variable::Dynamic(d) = &value {
            if let Some(text) = d.as_text() {
                return Variable::String(text.into());
            }
        }
        value
    }

    pub fn matches(&self, other: &Variable, zone: Tz) -> bool {
        self.0.is_some() && Self::coerce(other, zone).is_some_and(|other| other == *self)
    }

    /// Create a new VmDate from the current time
    pub fn new(var: Variable, tz_opt: Option<Tz>) -> Self {
        Self::new_at(var, tz_opt, utc_now)
    }

    pub fn new_at(var: Variable, tz_opt: Option<Tz>, now: impl FnOnce() -> DateTime<Utc>) -> Self {
        Self::from(helper::parse_date(var, tz_opt, now))
    }

    pub fn is_valid(&self) -> bool {
        self.0.is_some()
    }

    pub fn tz(&self, timezone: Tz) -> Self {
        let Some(date_time) = &self.0 else {
            return self.clone();
        };

        Self::from(Some(date_time.with_timezone(&timezone)))
    }

    fn rfc3339(date: &DateTime<Tz>) -> String {
        // Chrono's RFC 3339 options require a representable local date. Its
        // formatter also handles the extra day at either end of the UTC range.
        if date
            .naive_utc()
            .checked_add_offset(date.offset().fix())
            .is_none()
        {
            return date.format("%Y-%m-%dT%H:%M:%S%:z").to_string();
        }
        date.to_rfc3339_opts(SecondsFormat::Secs, true)
    }

    pub fn format(&self, format: Option<&str>) -> Result<String, std::fmt::Error> {
        let Some(date_time) = &self.0 else {
            return Ok(self.to_string());
        };
        let Some(fmt) = format else {
            return Ok(date_time.to_string());
        };

        let mut text = String::new();
        date_time.format(fmt).write_to(&mut text)?;
        Ok(text)
    }

    pub fn add(&self, duration: Duration) -> Self {
        let Some(date_time) = &self.0 else {
            return Self::from(None);
        };

        Self::from(helper::add_duration(date_time.clone(), duration))
    }

    pub fn sub(&self, duration: Duration) -> Self {
        let Some(date_time) = &self.0 else {
            return Self::from(None);
        };

        Self::from(helper::add_duration(date_time.clone(), duration.negate()))
    }

    pub fn start_of(&self, unit: DurationUnit) -> Self {
        let Some(date_time) = &self.0 else {
            return Self::from(None);
        };

        Self::from(helper::start_of(date_time.clone(), unit))
    }

    pub fn end_of(&self, unit: DurationUnit) -> Self {
        let Some(date_time) = &self.0 else {
            return Self::from(None);
        };

        Self::from(helper::end_of(date_time.clone(), unit))
    }

    pub fn diff(&self, date_time: &Self, unit: Option<DurationUnit>) -> Option<i64> {
        let (dt1, dt2) = match (self.0.clone(), date_time.0) {
            (Some(a), Some(b)) => (a, b),
            _ => return None,
        };

        helper::diff(dt1, dt2, unit)
    }

    pub fn set(&self, value: u32, unit: DurationUnit) -> Self {
        let Some(date_time) = self.0.clone() else {
            return Self::from(None);
        };

        Self::from(helper::set(date_time, value, unit))
    }

    pub fn is_same(&self, other: &Self, unit: Option<DurationUnit>) -> bool {
        let (dt1, dt2) = match (self.0.clone(), other.0) {
            (Some(a), Some(b)) => (a, b),
            _ => return false,
        };

        helper::is_same(dt1, dt2, unit).unwrap_or(false)
    }

    pub fn is_before(&self, other: &Self, unit: Option<DurationUnit>) -> bool {
        let (dt1, dt2) = match (self.0.clone(), other.0) {
            (Some(a), Some(b)) => (a, b),
            _ => return false,
        };

        helper::is_before(dt1, dt2, unit).unwrap_or(false)
    }

    pub fn is_after(&self, other: &Self, unit: Option<DurationUnit>) -> bool {
        let (dt1, dt2) = match (self.0.clone(), other.0) {
            (Some(a), Some(b)) => (a, b),
            _ => return false,
        };

        helper::is_after(dt1, dt2, unit).unwrap_or(false)
    }

    pub fn is_same_or_before(&self, other: &Self, unit: Option<DurationUnit>) -> bool {
        self.is_before(other, unit) || self.is_same(other, unit)
    }

    pub fn is_same_or_after(&self, other: &Self, unit: Option<DurationUnit>) -> bool {
        self.is_after(other, unit) || self.is_same(other, unit)
    }
}

mod helper {
    use crate::vm::date::{Duration, DurationUnit, DynamicVariableExt};
    use crate::Variable;
    use chrono::{
        DateTime, Datelike, Days, FixedOffset, LocalResult, Month, Months, NaiveDate,
        NaiveDateTime, Offset, TimeDelta, TimeZone, Timelike,
    };
    use chrono_tz::Tz;
    use rust_decimal::prelude::ToPrimitive;
    use std::ops::Deref;
    use std::str::FromStr;
    use std::sync::OnceLock;

    pub fn tz() -> Tz {
        static CACHED_TZ: OnceLock<Tz> = OnceLock::new();

        *CACHED_TZ.get_or_init(|| {
            iana_time_zone::get_timezone()
                .ok()
                .and_then(|tz| Tz::from_str(&tz).ok())
                .unwrap_or_else(|| Tz::UTC)
        })
    }

    const LENIENT: [&str; 2] = ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M"];

    const SHAPED: [(&str, &str); 11] = [
        ("9999-99-99T99:99:99", "%Y-%m-%dT%H:%M:%S%.f"),
        ("9999-99-99T99:99", "%Y-%m-%dT%H:%M"),
        ("9999-99-99 99:99:99", "%Y-%m-%d %H:%M:%S%.f"),
        ("99999999T999999", "%Y%m%dT%H%M%S%.f"),
        ("99999999T9999", "%Y%m%dT%H%M"),
        ("9999/99/99 99:99:99", "%Y/%m/%d %H:%M:%S%.f"),
        ("9999/99/99 99:99", "%Y/%m/%d %H:%M"),
        ("99999999", "%Y%m%d"),
        ("9999/99/99", "%Y/%m/%d"),
        ("9999-99", "%Y-%m"),
        ("9999", "%Y"),
    ];

    fn shape(value: &str) -> String {
        let seconds = value
            .rfind('.')
            .filter(|&dot| {
                dot + 1 < value.len() && value[dot + 1..].bytes().all(|b| b.is_ascii_digit())
            })
            .map_or(value, |dot| &value[..dot]);
        seconds
            .chars()
            .map(|c| if c.is_ascii_digit() { '9' } else { c })
            .collect()
    }

    fn parse_shaped(value: &str) -> Option<NaiveDateTime> {
        let shape = shape(value);
        let (_, format) = SHAPED.iter().find(|(pattern, _)| *pattern == shape)?;
        match *format {
            "%Y" => NaiveDate::from_ymd_opt(value.parse().ok()?, 1, 1)?.and_hms_opt(0, 0, 0),
            "%Y-%m" => NaiveDate::parse_from_str(&format!("{value}-01"), "%Y-%m-%d")
                .ok()?
                .and_hms_opt(0, 0, 0),
            format if !format.contains("%H") => NaiveDate::parse_from_str(value, format)
                .ok()?
                .and_hms_opt(0, 0, 0),
            format => NaiveDateTime::parse_from_str(value, format).ok(),
        }
    }

    fn split_offset(value: &str) -> Option<(&str, FixedOffset)> {
        if let Some(local) = value.strip_suffix('Z') {
            return Some((local, FixedOffset::east_opt(0)?));
        }
        let time = value.find('T')?;
        let sign_at = value[time..].rfind(['+', '-'])? + time;
        let digits: String = value[sign_at + 1..].chars().filter(|c| *c != ':').collect();
        let valid = matches!(value.len() - sign_at - 1, 2 | 4 | 5)
            && matches!(digits.len(), 2 | 4)
            && digits.bytes().all(|b| b.is_ascii_digit());
        if !valid {
            return None;
        }
        let hours: i32 = digits[..2].parse().ok()?;
        let minutes: i32 = match &digits[2..] {
            "" => 0,
            minutes => minutes.parse().ok()?,
        };
        let sign = if value.as_bytes()[sign_at] == b'-' {
            -1
        } else {
            1
        };
        let seconds = sign * (hours * 3600 + minutes * 60);
        Some((&value[..sign_at], FixedOffset::east_opt(seconds)?))
    }

    fn resolve_local(naive: NaiveDateTime, tz: Tz) -> Option<DateTime<Tz>> {
        tz.from_local_datetime(&naive).earliest().or_else(|| {
            let before = tz
                .from_local_datetime(&naive.checked_sub_signed(TimeDelta::hours(3))?)
                .earliest()?;
            Some(tz.from_utc_datetime(&naive.checked_sub_offset(before.offset().fix())?))
        })
    }

    fn parse_plain(value: &str, tz: Tz) -> Option<DateTime<Tz>> {
        let part = |at: usize, len: usize| {
            let digits = value.as_bytes().get(at..at + len)?;
            digits.iter().try_fold(0, |n, b| {
                b.is_ascii_digit().then(|| n * 10 + u32::from(b - b'0'))
            })
        };
        let mark = |at: usize, marks: &[u8]| marks.contains(&value.as_bytes()[at]);
        let time = match value.len() {
            10 => (0, 0, 0),
            16 | 19 | 20 if mark(10, b"T ") && mark(13, b":") => {
                let seconds = match value.len() {
                    16 => 0,
                    _ if mark(16, b":") => part(17, 2)?,
                    _ => return None,
                };
                (part(11, 2)?, part(14, 2)?, seconds)
            }
            _ => return None,
        };
        if !mark(4, b"-") || !mark(7, b"-") {
            return None;
        }
        let date = NaiveDate::from_ymd_opt(part(0, 4)? as i32, part(5, 2)?, part(8, 2)?)?;
        let naive = date.and_hms_opt(time.0, time.1, time.2)?;
        match value.len() {
            20 if mark(10, b"T") && mark(19, b"Z") => Some(tz.from_utc_datetime(&naive)),
            20 => None,
            _ => resolve_local(naive, tz),
        }
    }

    pub fn parse_text_in(value: &str, tz: Tz) -> Option<DateTime<Tz>> {
        parse_plain(value, tz).or_else(|| parse_formats(value, tz))
    }

    fn parse_formats(value: &str, tz: Tz) -> Option<DateTime<Tz>> {
        if let Ok(date_time) = DateTime::parse_from_rfc3339(value) {
            return Some(date_time.with_timezone(&tz));
        }
        if let Some(naive) = LENIENT
            .iter()
            .find_map(|format| NaiveDateTime::parse_from_str(value, format).ok())
            .or_else(|| {
                NaiveDate::parse_from_str(value, "%Y-%m-%d")
                    .ok()?
                    .and_hms_opt(0, 0, 0)
            })
        {
            return resolve_local(naive, tz);
        }
        match split_offset(value) {
            Some((local, offset)) if local.contains('T') => {
                let naive = parse_shaped(local)?;
                let utc = naive.checked_sub_offset(offset)?;
                (utc.year().abs() <= 9999).then(|| tz.from_utc_datetime(&utc))
            }
            _ => {
                let naive = parse_shaped(value)?;
                (naive.year().abs() <= 9999).then(|| resolve_local(naive, tz))?
            }
        }
    }

    pub fn parse_date(
        var: Variable,
        tz_opt: Option<Tz>,
        now: impl FnOnce() -> DateTime<chrono::Utc>,
    ) -> Option<DateTime<Tz>> {
        let tz = tz_opt.unwrap_or_else(|| tz());

        match var {
            Variable::Number(n) => {
                let n_i64 = n.to_i64()?;
                let date_time = match tz.timestamp_millis_opt(n_i64) {
                    LocalResult::Single(date_time) => date_time,
                    LocalResult::Ambiguous(date_time, _) => date_time,
                    LocalResult::None => return None,
                };

                Some(date_time)
            }
            Variable::String(str) => parse_text_in(str.deref(), tz).or_else(|| {
                Tz::from_str(str.deref())
                    .ok()
                    .map(|z| now().with_timezone(&z))
            }),
            Variable::Dynamic(d) => {
                let date = d.as_date()?;
                match (tz_opt, &date.1) {
                    (Some(tz), Some(text)) => parse_text_in(text, tz),
                    (Some(tz), None) => date.0.map(|date_time| date_time.with_timezone(&tz)),
                    (None, _) => date.0,
                }
            }
            _ => None,
        }
    }

    pub fn add_duration(mut date_time: DateTime<Tz>, duration: Duration) -> Option<DateTime<Tz>> {
        date_time = date_time.checked_add_signed(TimeDelta::try_seconds(duration.seconds)?)?;
        date_time = match duration.months < 0 {
            true => date_time.checked_sub_months(Months::new(duration.months.unsigned_abs()))?,
            false => date_time.checked_add_months(Months::new(duration.months.unsigned_abs()))?,
        };

        date_time.with_year(date_time.year().checked_add(duration.years)?)
    }

    pub fn start_of(date_time: DateTime<Tz>, unit: DurationUnit) -> Option<DateTime<Tz>> {
        Some(match unit {
            DurationUnit::Second => date_time.with_nanosecond(0)?,
            DurationUnit::Minute => date_time.with_second(0)?.with_nanosecond(0)?,
            DurationUnit::Hour => date_time
                .with_minute(0)?
                .with_second(0)?
                .with_nanosecond(0)?,
            DurationUnit::Day => date_time
                .with_hour(0)?
                .with_minute(0)?
                .with_second(0)?
                .with_nanosecond(0)?,
            DurationUnit::Week => {
                let weekday = date_time.weekday().num_days_from_monday();

                date_time
                    .checked_sub_days(Days::new(weekday.to_u64()?))?
                    .with_hour(0)?
                    .with_minute(0)?
                    .with_second(0)?
                    .with_nanosecond(0)?
            }
            DurationUnit::Month => date_time
                .with_day0(0)?
                .with_hour(0)?
                .with_minute(0)?
                .with_second(0)?
                .with_nanosecond(0)?,
            DurationUnit::Quarter => date_time
                .with_month0((date_time.quarter() - 1) * 3)?
                .with_day0(0)?
                .with_hour(0)?
                .with_minute(0)?
                .with_second(0)?
                .with_nanosecond(0)?,
            DurationUnit::Year => date_time
                .with_month0(0)?
                .with_day0(0)?
                .with_hour(0)?
                .with_minute(0)?
                .with_second(0)?
                .with_nanosecond(0)?,
        })
    }

    pub fn end_of(mut date_time: DateTime<Tz>, unit: DurationUnit) -> Option<DateTime<Tz>> {
        date_time = date_time.with_nanosecond(999_999_999)?;

        Some(match unit {
            DurationUnit::Second => date_time,
            DurationUnit::Minute => date_time.with_second(59)?,
            DurationUnit::Hour => date_time.with_minute(59)?.with_second(59)?,
            DurationUnit::Day => date_time.with_hour(23)?.with_minute(59)?.with_second(59)?,
            DurationUnit::Week => {
                let days_until_sunday = 6 - date_time.weekday().num_days_from_monday();

                date_time
                    .checked_add_days(Days::new(days_until_sunday.to_u64()?))?
                    .with_hour(23)?
                    .with_minute(59)?
                    .with_second(59)?
            }
            DurationUnit::Month => {
                let month = Month::try_from(date_time.month().to_u8()?).ok()?;
                let days_in_month = month.num_days(date_time.year())?.to_u32()?;

                date_time
                    .with_day(days_in_month)?
                    .with_hour(23)?
                    .with_minute(59)?
                    .with_second(59)?
            }
            DurationUnit::Quarter => {
                let new_month_index = date_time.quarter() * 3;
                let month = Month::try_from(new_month_index.to_u8()?).ok()?;
                let days_in_month = month.num_days(date_time.year())?.to_u32()?;

                date_time
                    .with_month(month.number_from_month())?
                    .with_day(days_in_month)?
                    .with_hour(23)?
                    .with_minute(59)?
                    .with_second(59)?
            }
            DurationUnit::Year => {
                let year = date_time.year();
                let month = Month::December;
                let days_in_month = month.num_days(year)?.to_u32()?;

                date_time
                    .with_month(month.number_from_month())?
                    .with_day(days_in_month)?
                    .with_hour(23)?
                    .with_minute(59)?
                    .with_second(59)?
            }
        })
    }

    pub fn diff(a: DateTime<Tz>, b: DateTime<Tz>, maybe_unit: Option<DurationUnit>) -> Option<i64> {
        let zone_delta = (b.offset().fix().local_minus_utc() as i64
            - a.offset().fix().local_minus_utc() as i64)
            * 1000;

        let diff_ms = a.timestamp_millis() - b.timestamp_millis();
        let Some(unit) = maybe_unit else {
            return Some(diff_ms);
        };

        let result = match unit {
            DurationUnit::Year => month_diff(a, b) / 12.0,
            DurationUnit::Month => month_diff(a, b),
            DurationUnit::Quarter => month_diff(a, b) / 3.0,
            DurationUnit::Week => {
                (diff_ms - zone_delta) as f64 / DurationUnit::Week.as_millis().unwrap_or_default()
            }
            DurationUnit::Day => {
                (diff_ms - zone_delta) as f64 / DurationUnit::Day.as_millis().unwrap_or_default()
            }
            DurationUnit::Hour => {
                diff_ms as f64 / DurationUnit::Hour.as_millis().unwrap_or_default()
            }
            DurationUnit::Minute => {
                diff_ms as f64 / DurationUnit::Minute.as_millis().unwrap_or_default()
            }
            DurationUnit::Second => {
                diff_ms as f64 / DurationUnit::Second.as_millis().unwrap_or_default()
            }
        };

        Some(if result < 0.0 {
            result.ceil() as i64
        } else {
            result.floor() as i64
        })
    }

    pub fn set(date_time: DateTime<Tz>, value: u32, unit: DurationUnit) -> Option<DateTime<Tz>> {
        match unit {
            DurationUnit::Second => date_time.with_second(value),
            DurationUnit::Minute => date_time.with_minute(value),
            DurationUnit::Hour => date_time.with_hour(value),
            DurationUnit::Day => date_time.with_day(value),
            DurationUnit::Month => date_time.with_month(value),
            DurationUnit::Year => date_time.with_year(value.to_i32()?),
            // Noops
            DurationUnit::Week | DurationUnit::Quarter => Some(date_time),
        }
    }

    pub fn is_same(a: DateTime<Tz>, b: DateTime<Tz>, unit: Option<DurationUnit>) -> Option<bool> {
        match unit {
            Some(unit) => {
                let start_a = start_of(a, unit.clone())?;
                let end_a = end_of(a, unit.clone())?;

                Some(start_a <= b && b <= end_a)
            }
            None => Some(a.timestamp_millis() == b.timestamp_millis()),
        }
    }

    pub fn is_before(a: DateTime<Tz>, b: DateTime<Tz>, unit: Option<DurationUnit>) -> Option<bool> {
        match unit {
            Some(unit) => {
                let end_a = end_of(a, unit)?;
                Some(end_a < b)
            }
            None => Some(a < b),
        }
    }

    pub fn is_after(a: DateTime<Tz>, b: DateTime<Tz>, unit: Option<DurationUnit>) -> Option<bool> {
        match unit {
            Some(unit) => {
                let start_a = start_of(a, unit)?;
                Some(b < start_a)
            }
            None => Some(a > b),
        }
    }

    fn month_diff(a: DateTime<Tz>, b: DateTime<Tz>) -> f64 {
        if a.day() < b.day() {
            return -month_diff(b, a);
        }

        let whole_month_diff = ((b.year() - a.year()) * 12) + (b.month() as i32 - a.month() as i32);
        let anchor = add_months_to_date(a, whole_month_diff);
        let c = (b.timestamp_millis() - anchor.timestamp_millis()) < 0;
        let anchor2 = add_months_to_date(a, whole_month_diff + if c { -1 } else { 1 });

        let numerator = b.timestamp_millis() - anchor.timestamp_millis();
        let denominator = if c {
            anchor.timestamp_millis() - anchor2.timestamp_millis()
        } else {
            anchor2.timestamp_millis() - anchor.timestamp_millis()
        };

        let fractional = if denominator != 0 {
            numerator as f64 / denominator as f64
        } else {
            0.0
        };

        -((whole_month_diff as f64) + fractional)
    }

    fn add_months_to_date(date: DateTime<Tz>, months: i32) -> DateTime<Tz> {
        if months >= 0 {
            date.checked_add_months(Months::new(months as u32))
        } else {
            date.checked_sub_months(Months::new((-months) as u32))
        }
        .unwrap_or(date)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn plain_text_parses_like_every_format() {
            let dates = [
                "2025-03-30",
                "2024-02-29",
                "2023-02-29",
                "0000-01-01",
                "9999-12-31",
                "2025-13-01",
                "2025/03/30",
                "+025-03-30",
                "2025-1-011",
                "2025-00-10",
                "é25-03-30",
            ];
            let times = [
                "",
                "T00:00:00",
                "T02:30:00",
                " 02:30",
                " 23:59:59",
                "T23:59",
                "T23:59:60",
                "T24:00:00",
                " 02:30:00Z",
                "T02:30:00Z",
                "T02:30:00z",
                "T02:30Z",
                "T2:030:00",
                "T02-30-00",
                "t02:30:00",
                "T02:30:00.5",
                "T02:30:00+02:00",
                "_02:30:00",
                "T02:3é",
                "T02:30:0é",
            ];
            for tz in [
                Tz::UTC,
                Tz::Europe__Belgrade,
                Tz::America__New_York,
                Tz::Asia__Kolkata,
            ] {
                for date in dates {
                    for time in times {
                        let text = format!("{date}{time}");
                        assert_eq!(
                            parse_text_in(&text, tz),
                            parse_formats(&text, tz),
                            "{text} {tz}"
                        );
                    }
                }
            }
        }
    }
}

pub(crate) trait DynamicVariableExt {
    fn as_date(&self) -> Option<&VmDate>;
}

impl DynamicVariableExt for dyn DynamicVariable {
    fn as_date(&self) -> Option<&VmDate> {
        self.as_any().downcast_ref::<VmDate>()
    }
}

pub use helper::tz as system_timezone;

pub(crate) fn utc_now() -> DateTime<Utc> {
    static CURRENT_DATE_VALUE: OnceLock<Option<DateTime<Utc>>> = OnceLock::new();

    CURRENT_DATE_VALUE
        .get_or_init(|| match std::env::var("__ZEN_MOCK_UTC_TIME") {
            Ok(v) => {
                let now = v.parse::<DateTime<Utc>>().unwrap();
                Some(now)
            }
            Err(_) => None,
        })
        .unwrap_or_else(|| Utc::now())
}
