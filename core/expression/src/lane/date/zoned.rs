use crate::lane::date::helper::Calendar;
use crate::lane::date::{Duration, DurationUnit};
use chrono::{
    DateTime, Datelike, Days, Month, Months, NaiveDateTime, Offset, TimeDelta, TimeZone, Timelike,
};
use chrono_tz::Tz;

pub(crate) struct Zoned;

impl Zoned {
    #[inline]
    fn local(date_time: &DateTime<Tz>) -> Option<NaiveDateTime> {
        date_time
            .naive_utc()
            .checked_add_offset(date_time.offset().fix())
    }

    #[inline]
    fn single(tz: Tz, local: NaiveDateTime) -> Option<DateTime<Tz>> {
        tz.from_local_datetime(&local).single()
    }

    #[inline]
    fn settled(
        tz: Tz,
        low: NaiveDateTime,
        high: NaiveDateTime,
        chained: impl FnOnce() -> Option<DateTime<Tz>>,
    ) -> Option<(DateTime<Tz>, DateTime<Tz>)> {
        let bottom = Self::single(tz, low)?;
        if low == high {
            return Some((bottom, bottom));
        }
        let top = Self::single(tz, high)?;
        match bottom.offset() == top.offset() {
            true => Some((bottom, top)),
            false => chained().map(|at| (at, at)),
        }
    }

    pub(crate) fn start_of(date_time: DateTime<Tz>, unit: DurationUnit) -> Option<DateTime<Tz>> {
        let tz = date_time.timezone();
        let Some(local) = Self::local(&date_time) else {
            return Calendar::start_of(date_time, unit);
        };
        let first = match unit {
            DurationUnit::Second => local.with_nanosecond(0)?,
            DurationUnit::Minute => local.with_second(0)?,
            DurationUnit::Hour => local.with_minute(0)?,
            DurationUnit::Day => local.with_hour(0)?,
            DurationUnit::Week => {
                local.checked_sub_days(Days::new(local.weekday().num_days_from_monday() as u64))?
            }
            DurationUnit::Month => local.with_day0(0)?,
            DurationUnit::Quarter => local.with_month0((local.quarter() - 1) * 3)?,
            DurationUnit::Year => local.with_month0(0)?,
        };
        let last = Calendar::start_of(local, unit)?;
        let top = match unit {
            DurationUnit::Quarter | DurationUnit::Year => {
                let day = first.with_day0(0)?;
                if day != first {
                    Self::single(tz, first)?;
                }
                day
            }
            _ => first,
        };
        Self::settled(tz, last, top, || Calendar::start_of(date_time, unit)).map(|(at, _)| at)
    }

    pub(crate) fn end_of(date_time: DateTime<Tz>, unit: DurationUnit) -> Option<DateTime<Tz>> {
        let tz = date_time.timezone();
        let Some(local) = Self::local(&date_time) else {
            return Calendar::end_of(date_time, unit);
        };
        let first = local.with_nanosecond(999_999_999)?;
        let steps: [Option<NaiveDateTime>; 2] = match unit {
            DurationUnit::Second
            | DurationUnit::Minute
            | DurationUnit::Hour
            | DurationUnit::Day => [None, None],
            DurationUnit::Week => {
                let ahead = 6 - first.weekday().num_days_from_monday();
                match ahead {
                    0 => [None, None],
                    days => [first.checked_add_days(Days::new(days as u64)), None],
                }
            }
            DurationUnit::Month => {
                let month = Month::try_from(first.month() as u8).ok()?;
                [first.with_day(month.num_days(first.year())? as u32), None]
            }
            DurationUnit::Quarter => {
                let month = Month::try_from((first.quarter() * 3) as u8).ok()?;
                let moved = first.with_month(month.number_from_month())?;
                [
                    Some(moved),
                    moved.with_day(month.num_days(first.year())? as u32),
                ]
            }
            DurationUnit::Year => {
                let moved = first.with_month(12)?;
                [Some(moved), moved.with_day(31)]
            }
        };
        let mut low = first;
        for step in steps.into_iter().flatten() {
            if step != low {
                Self::single(tz, low)?;
            }
            low = step;
        }
        let last = Calendar::end_of(local, unit)?;
        Self::settled(tz, low, last, || Calendar::end_of(date_time, unit)).map(|(_, at)| at)
    }

    pub(crate) fn shift(date_time: DateTime<Tz>, duration: Duration) -> Option<DateTime<Tz>> {
        let tz = date_time.timezone();
        let Some(local) = Self::local(&date_time) else {
            return Calendar::shift(date_time, duration);
        };
        let (moved, mut known) = match duration.seconds {
            0 => (local, None),
            seconds => {
                let delta = TimeDelta::try_seconds(seconds)?;
                let utc = date_time.naive_utc().checked_add_signed(delta)?;
                let guess = local.checked_add_signed(delta);
                match guess.and_then(|guess| Some((guess, Self::single(tz, guess)?))) {
                    Some((guess, at)) if at.naive_utc() == utc => (guess, Some(at)),
                    _ => {
                        let at = tz.from_utc_datetime(&utc);
                        match Self::local(&at) {
                            Some(local) => (local, None),
                            None => return Calendar::shift(date_time, duration),
                        }
                    }
                }
            }
        };
        let months = match duration.months < 0 {
            true => moved.checked_sub_months(Months::new(duration.months.unsigned_abs()))?,
            false => moved.checked_add_months(Months::new(duration.months.unsigned_abs()))?,
        };
        if months != moved {
            known = None;
        }
        let at = match known {
            Some(at) => at,
            None => Self::single(tz, months)?,
        };
        if duration.years == 0 {
            return Some(at);
        }
        let years = months.with_year(months.year().checked_add(duration.years)?)?;
        match years == months {
            true => Some(at),
            false => Self::single(tz, years),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Zoned;
    use crate::lane::date::helper::Calendar;
    use crate::lane::date::{Duration, DurationUnit};
    use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
    use chrono_tz::{Tz, TZ_VARIANTS};

    const UNITS: [DurationUnit; 8] = [
        DurationUnit::Second,
        DurationUnit::Minute,
        DurationUnit::Hour,
        DurationUnit::Day,
        DurationUnit::Week,
        DurationUnit::Month,
        DurationUnit::Quarter,
        DurationUnit::Year,
    ];

    struct Rng(u64);

    impl Rng {
        fn next(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }

        fn signed(&mut self, n: u64) -> i64 {
            self.next(2 * n + 1) as i64 - n as i64
        }
    }

    fn key(found: Option<DateTime<Tz>>) -> Option<(NaiveDateTime, String)> {
        found.map(|at| (at.naive_utc(), format!("{:?}", at.offset())))
    }

    fn transitions(tz: Tz) -> Vec<i64> {
        let step = 3 * 86_400;
        let offset = |seconds: i64| {
            let utc = DateTime::from_timestamp(seconds, 0).unwrap().naive_utc();
            format!("{:?}", tz.offset_from_utc_datetime(&utc))
        };
        let mut found = Vec::new();
        let mut at = -2_208_988_800i64;
        let mut current = offset(at);
        while at < 2_240_524_800 {
            let next = offset(at + step);
            if next != current {
                let (mut low, mut high) = (at, at + step);
                while high - low > 1 {
                    let middle = (low + high) / 2;
                    match offset(middle) == current {
                        true => low = middle,
                        false => high = middle,
                    }
                }
                found.push(high);
                current = next;
            }
            at += step;
        }
        found
    }

    fn durations(rng: &mut Rng) -> Vec<Duration> {
        let seconds = |rng: &mut Rng| match rng.next(4) {
            0 => rng.signed(40) * 86_400,
            1 => rng.signed(72) * 3_600,
            2 => rng.signed(90) * 60,
            _ => rng.signed(4_000_000),
        };
        let mut all = vec![Duration::default()];
        for _ in 0..2 {
            all.push(Duration {
                seconds: seconds(rng),
                ..Default::default()
            });
            all.push(Duration {
                months: rng.signed(40) as i32,
                ..Default::default()
            });
            all.push(Duration {
                years: rng.signed(6) as i32,
                ..Default::default()
            });
            all.push(Duration {
                seconds: seconds(rng),
                months: rng.signed(30) as i32,
                years: rng.signed(4) as i32,
            });
        }
        all
    }

    fn check(date_time: DateTime<Tz>, durations: &[Duration]) {
        for unit in UNITS {
            assert_eq!(
                key(Zoned::start_of(date_time, unit)),
                key(Calendar::start_of(date_time, unit)),
                "start {date_time:?} {unit:?}"
            );
            assert_eq!(
                key(Zoned::end_of(date_time, unit)),
                key(Calendar::end_of(date_time, unit)),
                "end {date_time:?} {unit:?}"
            );
        }
        for duration in durations {
            assert_eq!(
                key(Zoned::shift(date_time, duration.clone())),
                key(Calendar::shift(date_time, duration.clone())),
                "shift {date_time:?} {duration:?}"
            );
        }
    }

    #[test]
    fn zoned_steps_match_chained_steps_near_transitions() {
        let mut rng = Rng(0x9E3779B97F4A7C15);
        let mut checked = 0usize;
        for tz in TZ_VARIANTS {
            let found = transitions(tz);
            for _ in 0..found.len().min(24) {
                let at = found[rng.next(found.len() as u64) as usize];
                for _ in 0..6 {
                    let shift = match rng.next(5) {
                        0 => rng.signed(7_200),
                        1 => rng.signed(3 * 86_400),
                        2 => rng.signed(4) * 3_600 + rng.signed(2),
                        3 => rng.signed(40) * 86_400 + rng.signed(3_600),
                        _ => rng.signed(400) * 86_400,
                    };
                    let nanos = match rng.next(3) {
                        0 => 0,
                        _ => rng.next(1_000_000_000) as u32,
                    };
                    let Some(instant) = DateTime::from_timestamp(at + shift, nanos) else {
                        continue;
                    };
                    let durations = durations(&mut rng);
                    check(instant.with_timezone(&tz), &durations);
                    checked += 1;
                }
            }
            for _ in 0..12 {
                let seconds = rng.signed(6_000_000_000);
                let nanos = rng.next(1_000_000_000) as u32;
                let Some(instant) = Utc.timestamp_opt(seconds, nanos).single() else {
                    continue;
                };
                let durations = durations(&mut rng);
                check(instant.with_timezone(&tz), &durations);
                checked += 1;
            }
        }
        assert!(checked > 50_000, "{checked}");
    }

    #[test]
    fn zoned_steps_match_chained_steps_minute_by_minute() {
        let mut rng = Rng(0xD1B54A32D192ED03);
        let mut checked = 0usize;
        for tz in TZ_VARIANTS {
            let found = transitions(tz);
            for index in 0..found.len().min(3) {
                let at = found[(index * 7919) % found.len()];
                for minutes in -26 * 60..=26 * 60i64 {
                    if minutes % 13 != 0 && minutes.abs() > 150 {
                        continue;
                    }
                    let instant = DateTime::from_timestamp(at + minutes * 60, 0).unwrap();
                    let duration = Duration {
                        seconds: rng.signed(26) * 3_600 + rng.signed(1) * 1_800,
                        months: rng.signed(2) as i32,
                        years: rng.signed(1) as i32,
                    };
                    check(instant.with_timezone(&tz), &[Duration::default(), duration]);
                    checked += 1;
                }
            }
        }
        assert!(checked > 50_000, "{checked}");
    }
}
