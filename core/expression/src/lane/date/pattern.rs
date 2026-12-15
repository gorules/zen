use chrono::format::{Fixed, Item, Numeric, Pad, StrftimeItems};
use chrono::{DateTime, Datelike, NaiveDateTime, Offset, Timelike};
use chrono_tz::Tz;
use std::fmt::Write;

#[derive(Debug, Clone)]
pub(crate) enum Piece {
    Text(Box<str>),
    Year(Pad),
    Two(Field, Pad),
    Month(bool),
    Weekday(bool),
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Field {
    Month,
    Day,
    Hour,
    Minute,
    Second,
}

#[derive(Debug)]
pub(crate) enum Pattern {
    Plain(Box<[Piece]>),
    Items(Box<[Item<'static>]>),
    Broken,
}

impl Pattern {
    const SHORT_MONTHS: [&'static str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    const LONG_MONTHS: [&'static str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    const SHORT_WEEKDAYS: [&'static str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const LONG_WEEKDAYS: [&'static str; 7] = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ];

    pub(crate) fn new(format: &str) -> Pattern {
        let Ok(items) = StrftimeItems::new(format).parse_to_owned() else {
            return Pattern::Broken;
        };
        let pieces: Option<Vec<Piece>> = items.iter().map(Self::piece).collect();
        match pieces {
            Some(pieces) => Pattern::Plain(Self::merged(pieces)),
            None => Pattern::Items(items.into_boxed_slice()),
        }
    }

    fn piece(item: &Item) -> Option<Piece> {
        Some(match item {
            Item::Literal(text) | Item::Space(text) => Piece::Text((*text).into()),
            Item::OwnedLiteral(text) | Item::OwnedSpace(text) => Piece::Text(text.clone()),
            Item::Numeric(Numeric::Year, pad) => Piece::Year(*pad),
            Item::Numeric(Numeric::Month, pad) => Piece::Two(Field::Month, *pad),
            Item::Numeric(Numeric::Day, pad) => Piece::Two(Field::Day, *pad),
            Item::Numeric(Numeric::Hour, pad) => Piece::Two(Field::Hour, *pad),
            Item::Numeric(Numeric::Minute, pad) => Piece::Two(Field::Minute, *pad),
            Item::Numeric(Numeric::Second, pad) => Piece::Two(Field::Second, *pad),
            Item::Fixed(Fixed::ShortMonthName) => Piece::Month(false),
            Item::Fixed(Fixed::LongMonthName) => Piece::Month(true),
            Item::Fixed(Fixed::ShortWeekdayName) => Piece::Weekday(false),
            Item::Fixed(Fixed::LongWeekdayName) => Piece::Weekday(true),
            _ => return None,
        })
    }

    fn merged(pieces: Vec<Piece>) -> Box<[Piece]> {
        let mut out: Vec<Piece> = Vec::with_capacity(pieces.len());
        for piece in pieces {
            match (out.last_mut(), piece) {
                (Some(Piece::Text(previous)), Piece::Text(text)) => {
                    *previous = format!("{previous}{text}").into();
                }
                (_, piece) => out.push(piece),
            }
        }
        out.into_boxed_slice()
    }

    pub(crate) fn render(
        &self,
        date_time: &DateTime<Tz>,
        format: &str,
    ) -> Result<String, std::fmt::Error> {
        let mut out = String::with_capacity(32);
        self.write(date_time, format, &mut out)?;
        Ok(out)
    }

    #[inline]
    pub(crate) fn write(
        &self,
        date_time: &DateTime<Tz>,
        format: &str,
        out: &mut String,
    ) -> std::fmt::Result {
        let local = date_time
            .naive_utc()
            .checked_add_offset(date_time.offset().fix());
        match (self, local) {
            (Pattern::Plain(pieces), Some(local)) => {
                Self::plain(pieces, &local, out);
                Ok(())
            }
            (Pattern::Plain(_), None) => write!(out, "{}", date_time.format(format)),
            (Pattern::Items(items), _) => {
                write!(out, "{}", date_time.format_with_items(items.iter()))
            }
            (Pattern::Broken, _) => Err(std::fmt::Error),
        }
    }

    #[inline]
    fn plain(pieces: &[Piece], local: &NaiveDateTime, out: &mut String) {
        for piece in pieces {
            match piece {
                Piece::Text(text) => out.push_str(text),
                Piece::Year(pad) => Self::year(local.year(), *pad, out),
                Piece::Two(field, pad) => {
                    let value = match field {
                        Field::Month => local.month(),
                        Field::Day => local.day(),
                        Field::Hour => local.hour(),
                        Field::Minute => local.minute(),
                        Field::Second => local.second() + local.nanosecond() / 1_000_000_000,
                    };
                    Self::two(value as u8, *pad, out);
                }
                Piece::Month(long) => out.push_str(match long {
                    true => Self::LONG_MONTHS[local.month0() as usize],
                    false => Self::SHORT_MONTHS[local.month0() as usize],
                }),
                Piece::Weekday(long) => {
                    let day = local.weekday().num_days_from_sunday() as usize;
                    out.push_str(match long {
                        true => Self::LONG_WEEKDAYS[day],
                        false => Self::SHORT_WEEKDAYS[day],
                    })
                }
            }
        }
    }

    #[inline]
    fn two(value: u8, pad: Pad, out: &mut String) {
        match (value / 10, pad) {
            (0, Pad::None) => {}
            (0, Pad::Space) => out.push(' '),
            (tens, _) => out.push((b'0' + tens) as char),
        }
        out.push((b'0' + value % 10) as char);
    }

    #[inline]
    fn year(year: i32, pad: Pad, out: &mut String) {
        if (1000..=9999).contains(&year) {
            let year = year as u32;
            for digit in [year / 1000, year / 100 % 10, year / 10 % 10, year % 10] {
                out.push((b'0' + digit as u8) as char);
            }
            return;
        }
        let value = year as i64;
        let _ = match ((0..10_000).contains(&year), pad) {
            (false, Pad::None) => write!(out, "{value:+}"),
            (false, Pad::Zero) => write!(out, "{value:+05}"),
            (false, Pad::Space) => write!(out, "{value:+5}"),
            (true, Pad::None) => write!(out, "{value}"),
            (true, Pad::Zero) => write!(out, "{value:04}"),
            (true, Pad::Space) => write!(out, "{value:4}"),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::Pattern;
    use chrono::{DateTime, TimeZone, Utc};
    use chrono_tz::Tz;

    const PATTERNS: [&str; 16] = [
        "%Y-%m-%d",
        "%Y-%m-%dT%H:%M:%S",
        "%A, %-d %B %Y",
        "%d/%m/%Y %H:%M",
        "%e %b %y",
        "%-m/%-d/%Y",
        "%H:%M:%S",
        "%a %e %_m %_H",
        "%Y%m%d",
        "%F %T",
        "%B %Y, %A",
        "%-Y %_Y %Y",
        "%Y-%m-%d %H:%M:%S %Z",
        "%Y-%m-%d %:z",
        "week %V of %G",
        "%Y-%m-%dT%H:%M:%S%.3f",
    ];

    #[test]
    fn plain_patterns_match_chrono() {
        let zones = [
            Tz::UTC,
            Tz::Europe__Berlin,
            Tz::America__New_York,
            Tz::Asia__Kolkata,
            Tz::Pacific__Kiritimati,
            Tz::Australia__Lord_Howe,
        ];
        let mut state = 0x2545F4914F6CDD1Du64;
        let mut next = |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        let patterns: Vec<(Pattern, &str)> =
            PATTERNS.iter().map(|p| (Pattern::new(p), *p)).collect();
        assert!(
            patterns
                .iter()
                .filter(|(p, _)| matches!(p, Pattern::Plain(_)))
                .count()
                >= 10
        );
        for _ in 0..60_000 {
            let seconds = match next(4) {
                0 => next(400_000_000_000) as i64 - 200_000_000_000,
                1 => next(70_000_000_000) as i64 - 62_000_000_000,
                _ => next(8_000_000_000) as i64 - 2_000_000_000,
            };
            let nanos = match next(5) {
                0 => 1_000_000_000 + next(1_000_000_000) as u32,
                1 => 0,
                _ => next(1_000_000_000) as u32,
            };
            let Some(instant) = DateTime::from_timestamp(seconds, nanos) else {
                continue;
            };
            let tz = zones[next(zones.len() as u64) as usize];
            let date_time = instant.with_timezone(&tz);
            for (pattern, text) in &patterns {
                assert_eq!(
                    pattern.render(&date_time, text).unwrap(),
                    date_time.format(text).to_string(),
                    "{text} {date_time:?}"
                );
            }
        }
        let edge = Utc
            .with_ymd_and_hms(999, 1, 2, 3, 4, 5)
            .unwrap()
            .with_timezone(&Tz::UTC);
        for (pattern, text) in &patterns {
            assert_eq!(
                pattern.render(&edge, text).unwrap(),
                edge.format(text).to_string()
            );
        }
    }
}
