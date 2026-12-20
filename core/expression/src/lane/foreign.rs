use crate::lane::columns::{Column, Values};
use crate::lane::Bits;
use chrono::{Offset, TimeZone};
use chrono_tz::Tz;
use rust_decimal::prelude::FromPrimitive;
use rust_decimal::Decimal;
use std::cell::OnceCell;
use std::hash::Hasher;
use std::str::FromStr;

type Validity<'a> = Option<(&'a [u64], usize)>;

#[derive(Debug)]
enum Owned {
    Scaled { mant: Vec<i64>, scale: Vec<u8> },
    Dec(Vec<Decimal>),
    Text { offsets: Vec<i32>, data: String },
}

// Only the descriptor owns normalized values. Its bitmap describes which
// slots have a representation, independently of the visibility of any view.
#[derive(Debug)]
struct Resolved {
    values: Owned,
    valid: Option<Intrinsic>,
}

impl Resolved {
    fn values(&self) -> Values<'_> {
        match &self.values {
            Owned::Scaled { mant, scale } => Values::Scaled { mant, scale },
            Owned::Dec(values) => Values::Dec(values),
            Owned::Text { offsets, data } => Values::Text { offsets, data },
        }
    }

    fn column<'a>(&'a self, validity: Validity<'a>) -> Column<'a> {
        Column {
            values: self.values(),
            validity: match &self.valid {
                None => validity,
                Some(mask) => Some(mask.intersect(validity)),
            },
        }
    }

    fn covers(&self, validity: Validity<'_>) -> bool {
        self.valid.as_ref().is_none_or(|mask| mask.covers(validity))
    }

    fn mark(valid: &mut Option<Intrinsic>, len: usize, row: usize) {
        let mask = valid.get_or_insert_with(|| Intrinsic {
            bits: Bits::ones(len),
            len,
            first: row / 64,
            last: row / 64,
            combined: OnceCell::new(),
        });
        let word = row / 64;
        mask.first = mask.first.min(word);
        mask.last = mask.last.max(word);
        Bits::set(&mut mask.bits, row, false);
    }
}

#[derive(Debug)]
struct Intrinsic {
    bits: Vec<u64>,
    len: usize,
    first: usize,
    last: usize,
    combined: OnceCell<Box<Intersection>>,
}

impl Intrinsic {
    // There is at least one failed conversion. Only the affected range
    // can disqualify a caller's own bitmap or a numeric representation.
    fn covers(&self, validity: Validity<'_>) -> bool {
        let Some((bits, offset)) = validity else {
            return false;
        };
        (self.first..=self.last).all(|i| {
            let start = i * 64;
            let live = Bits::word(bits, offset + start, (self.len - start).min(64));
            live & !self.bits[i] == 0
        })
    }

    fn intersect<'a>(&'a self, validity: Validity<'a>) -> (&'a [u64], usize) {
        let Some((bits, offset)) = validity else {
            return (&self.bits, 0);
        };
        if self.covers(validity) {
            // A short child can be addressed past its physical length.
            // Do not expose padding or a following window in that case.
            let end = offset + self.len;
            let words = end.div_ceil(64).min(bits.len());
            if Bits::range(bits, end, words * 64, false) {
                return (&bits[..words], offset);
            }
        }
        let words = self
            .bits
            .iter()
            .enumerate()
            .map(|(i, &word)| word & Bits::word(bits, offset + i * 64, 64));
        if words.clone().eq(self.bits.iter().copied()) {
            return (&self.bits, 0);
        }
        (Intersection::intern(&self.combined, words), 0)
    }
}

// A Column can outlive later resolutions of the same descriptor. Append
// immutable bitmaps in stable cells and release them with the descriptor.
// Order by hash to avoid linear searches for many unrelated masks. Always
// compare the actual intersection, including on a hash collision.
#[derive(Debug)]
struct Intersection {
    hash: u64,
    bits: Box<[u64]>,
    left: OnceCell<Box<Self>>,
    right: OnceCell<Box<Self>>,
}

impl Intersection {
    fn intern(mut slot: &OnceCell<Box<Self>>, words: impl Iterator<Item = u64> + Clone) -> &[u64] {
        let mut hasher = ahash::AHasher::default();
        words.clone().for_each(|word| hasher.write_u64(word));
        let hash = hasher.finish();
        loop {
            let entry = slot.get_or_init(|| {
                Box::new(Self {
                    hash,
                    bits: words.clone().collect(),
                    left: OnceCell::new(),
                    right: OnceCell::new(),
                })
            });
            match hash
                .cmp(&entry.hash)
                .then_with(|| words.clone().cmp(entry.bits.iter().copied()))
            {
                std::cmp::Ordering::Equal => return &entry.bits,
                std::cmp::Ordering::Less => slot = &entry.left,
                std::cmp::Ordering::Greater => slot = &entry.right,
            }
        }
    }
}

/// Decimal column borrowed as Arrow `Decimal128` stores it: one `i128` per value and one
/// scale for the column. Values read as the decimal `value * 10^-scale`, exactly like the
/// same number given as text: digits beyond the engine's 96-bit decimal are rounded away
/// and values whose integer part does not fit read as null.
#[derive(Debug)]
pub struct Decimal128<'a> {
    values: &'a [i128],
    scale: i8,
    resolved: OnceCell<Resolved>,
}

impl<'a> Decimal128<'a> {
    pub fn new(values: &'a [i128], scale: i8) -> Self {
        Self {
            values,
            scale,
            resolved: OnceCell::new(),
        }
    }

    pub fn values(&self) -> &'a [i128] {
        self.values
    }

    pub fn scale(&self) -> i8 {
        self.scale
    }

    pub(crate) fn len(&self) -> usize {
        self.values.len()
    }

    pub(crate) fn column(&'a self, validity: Validity<'a>) -> Column<'a> {
        self.resolved
            .get_or_init(|| self.resolve())
            .column(validity)
    }

    fn text(value: i128, scale: u32) -> String {
        let digits = value.unsigned_abs().to_string();
        let scale = scale as usize;
        let padded = match digits.len() <= scale {
            true => format!("{}{digits}", "0".repeat(scale + 1 - digits.len())),
            false => digits,
        };
        let (whole, fraction) = padded.split_at(padded.len() - scale);
        let sign = if value < 0 { "-" } else { "" };
        match fraction.is_empty() {
            true => format!("{sign}{whole}"),
            false => format!("{sign}{whole}.{fraction}"),
        }
    }

    fn resolve(&self) -> Resolved {
        let len = self.values.len();
        let mut valid = None;
        let (factor, scale) = match self.scale {
            s if s < 0 => (10i128.checked_pow(u32::from(s.unsigned_abs())), 0u32),
            s => (Some(1), s as u32),
        };
        let mut values: Vec<i128> = Vec::new();
        let values: &[i128] = match factor {
            Some(1) => self.values,
            _ => {
                values.reserve(len);
                for (row, v) in self.values.iter().enumerate() {
                    // Even when 10^(-scale) itself overflows, zero is exact.
                    let scaled = if *v == 0 {
                        Some(0)
                    } else {
                        factor.and_then(|f| v.checked_mul(f))
                    };
                    match scaled {
                        Some(v) => values.push(v),
                        None => {
                            values.push(0);
                            Resolved::mark(&mut valid, len, row);
                        }
                    }
                }
                &values
            }
        };
        let narrow = scale <= 28 && values.iter().all(|v| i64::try_from(*v).is_ok());
        if narrow {
            return Resolved {
                values: Owned::Scaled {
                    mant: values.iter().map(|v| *v as i64).collect(),
                    scale: vec![scale as u8; len],
                },
                valid,
            };
        }
        let decimals = values
            .iter()
            .enumerate()
            .map(|(row, v)| {
                let parsed = match scale <= 28 {
                    true => Decimal::try_from_i128_with_scale(*v, scale).ok(),
                    false => None,
                };
                let parsed = parsed.or_else(|| Decimal::from_str(&Self::text(*v, scale)).ok());
                parsed.unwrap_or_else(|| {
                    Resolved::mark(&mut valid, len, row);
                    Decimal::ZERO
                })
            })
            .collect();
        Resolved {
            values: Owned::Dec(decimals),
            valid,
        }
    }
}

/// Floating point column borrowed as Arrow `Float64` stores it. Each value reads as the
/// decimal with the fewest digits that still identifies it, exactly like [`Values::F64`]
/// and like the same number given as JSON; the conversion runs once per column.
#[derive(Debug)]
pub struct Float64<'a> {
    values: &'a [f64],
    short: OnceCell<ShortFloats>,
    wide: OnceCell<Resolved>,
}

// A failed scaled conversion may still fit a full decimal. Keep these
// lanes separate from nulls, and only widen when a view needs them.
#[derive(Debug)]
struct ShortFloats {
    mant: Vec<i64>,
    scale: Vec<u8>,
    valid: Option<Intrinsic>,
}

impl ShortFloats {
    fn values(&self) -> Values<'_> {
        Values::Scaled {
            mant: &self.mant,
            scale: &self.scale,
        }
    }
}

impl<'a> Float64<'a> {
    pub fn new(values: &'a [f64]) -> Self {
        Self {
            values,
            short: OnceCell::new(),
            wide: OnceCell::new(),
        }
    }

    pub fn values(&self) -> &'a [f64] {
        self.values
    }

    pub(crate) fn len(&self) -> usize {
        self.values.len()
    }

    // Failed float conversion is a present null in F64, unlike a missing
    // decimal or date. Only lend a faster representation if it covers all
    // visible rows. Neither cache ever borrows a caller's bitmap.
    pub(crate) fn column(&'a self, validity: Validity<'a>) -> Column<'a> {
        let short = self.short.get_or_init(|| self.resolve());
        let values = if short
            .valid
            .as_ref()
            .is_none_or(|mask| mask.covers(validity))
        {
            short.values()
        } else {
            let wide = self.wide.get_or_init(|| self.widen(short));
            if wide.covers(validity) {
                wide.values()
            } else {
                Values::F64(self.values)
            }
        };
        Column { values, validity }
    }

    // Scalar and dictionary reads check only the addressed slot. A failed
    // conversion in the wide buffer reads as null, still present in F64.
    pub(crate) fn row(&'a self, row: usize) -> Column<'a> {
        let short = self.short.get_or_init(|| self.resolve());
        if short
            .valid
            .as_ref()
            .is_none_or(|mask| Bits::get(&mask.bits, row))
        {
            Column::new(short.values())
        } else {
            self.wide.get_or_init(|| self.widen(short)).column(None)
        }
    }

    fn resolve(&self) -> ShortFloats {
        let len = self.values.len();
        let mut mant = Vec::with_capacity(len);
        let mut scale = Vec::with_capacity(len);
        let mut hint = 2u8;
        let mut valid = None;
        for (row, f) in self.values.iter().enumerate() {
            let (m, s) = Float::guided(*f, &mut hint).unwrap_or_else(|| {
                Resolved::mark(&mut valid, len, row);
                (0, 0)
            });
            mant.push(m);
            scale.push(s);
        }
        ShortFloats { mant, scale, valid }
    }

    fn widen(&self, short: &ShortFloats) -> Resolved {
        let ShortFloats {
            mant,
            scale,
            valid: narrow,
        } = short;
        let mut valid = None;
        let decimals = self
            .values
            .iter()
            .enumerate()
            .map(|(row, f)| {
                if narrow
                    .as_ref()
                    .is_none_or(|mask| Bits::get(&mask.bits, row))
                {
                    return Decimal::new(mant[row], u32::from(scale[row]));
                }
                Float::printed(*f).unwrap_or_else(|| {
                    Resolved::mark(&mut valid, self.len(), row);
                    Decimal::ZERO
                })
            })
            .collect();
        Resolved {
            values: Owned::Dec(decimals),
            valid,
        }
    }
}

pub(crate) struct Float;

impl Float {
    const LIMIT: f64 = 1e15;
    const POWERS: [f64; 23] = [
        1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
        1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
    ];

    #[inline]
    pub(crate) fn parts(f: f64) -> Option<(i64, u8)> {
        let a = f.abs();
        if !(a < Self::LIMIT) {
            return None;
        }
        if a == a.trunc() {
            return (a != 0.0 || f.is_sign_positive()).then_some((f as i64, 0));
        }
        let exponent = ((a.to_bits() >> 52) as i32) - 1023;
        let digits = (exponent * 1233) >> 12;
        let mut s = (14 - digits).clamp(1, 22) as usize;
        if a * Self::POWERS[s] >= Self::LIMIT {
            s -= 1;
        }
        let scaled = (a * Self::POWERS[s]).round();
        if !(scaled < Self::LIMIT) || scaled / Self::POWERS[s] != a {
            return None;
        }
        let mut m = scaled as i64;
        for (step, by) in [(8usize, 100_000_000i64), (4, 10_000), (2, 100), (1, 10)] {
            while s >= step && m % by == 0 {
                m /= by;
                s -= step;
            }
        }
        Some((if f < 0.0 { -m } else { m }, s as u8))
    }

    #[inline]
    fn guided(f: f64, hint: &mut u8) -> Option<(i64, u8)> {
        let a = f.abs();
        let power = Self::POWERS[usize::from(*hint)];
        let scaled = (a * power).round();
        if a != a.trunc() && scaled < Self::LIMIT && scaled / power == a {
            let m = scaled as i64;
            if m % 10 != 0 {
                return Some((if f < 0.0 { -m } else { m }, *hint));
            }
        }
        let parts = Self::parts(f)?;
        if (1..=22).contains(&parts.1) {
            *hint = parts.1;
        }
        Some(parts)
    }

    #[inline]
    pub(crate) fn decimal(f: f64) -> Option<Decimal> {
        match Self::parts(f) {
            Some((m, s)) => Some(Decimal::new(m, u32::from(s))),
            None => Self::printed(f),
        }
    }

    fn printed(f: f64) -> Option<Decimal> {
        if !f.is_finite() {
            return None;
        }
        let mut buffer = [0u8; 512];
        let mut cursor = std::io::Cursor::new(&mut buffer[..]);
        let written = std::io::Write::write_fmt(&mut cursor, format_args!("{f}")).is_ok();
        let len = cursor.position() as usize;
        written
            .then(|| std::str::from_utf8(&buffer[..len]).ok())
            .flatten()
            .and_then(|text| Decimal::from_str(text).ok())
            .or_else(|| Decimal::from_f64(f))
    }
}

/// Unit of the values of a [`Temporal`] column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeUnit {
    Second,
    Millisecond,
    Microsecond,
    Nanosecond,
}

impl TimeUnit {
    fn per_second(self) -> i64 {
        match self {
            TimeUnit::Second => 1,
            TimeUnit::Millisecond => 1_000,
            TimeUnit::Microsecond => 1_000_000,
            TimeUnit::Nanosecond => 1_000_000_000,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Zone {
    Naive,
    Utc,
    Fixed(i32),
    Named(Tz),
}

impl Zone {
    fn parse(zone: Option<&str>) -> Option<Zone> {
        let Some(zone) = zone else {
            return Some(Zone::Naive);
        };
        if matches!(
            zone,
            "UTC" | "utc" | "Z" | "z" | "Etc/UTC" | "GMT" | "Etc/GMT"
        ) {
            return Some(Zone::Utc);
        }
        if let Some(seconds) = Self::offset(zone) {
            return Some(match seconds {
                0 => Zone::Utc,
                _ => Zone::Fixed(seconds),
            });
        }
        zone.parse::<Tz>().ok().map(Zone::Named)
    }

    fn offset(text: &str) -> Option<i32> {
        let bytes = text.as_bytes();
        let sign = match bytes.first()? {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let digits: Vec<u8> = bytes[1..].iter().copied().filter(|b| *b != b':').collect();
        if !digits.iter().all(u8::is_ascii_digit) {
            return None;
        }
        let number = |s: &[u8]| s.iter().fold(0i32, |n, d| n * 10 + i32::from(d - b'0'));
        let (hours, minutes) = match digits.len() {
            2 => (number(&digits), 0),
            4 => (number(&digits[..2]), number(&digits[2..])),
            _ => return None,
        };
        (hours < 24 && minutes < 60).then_some(sign * (hours * 3600 + minutes * 60))
    }
}

#[derive(Debug, Clone, Copy)]
enum Stamps<'a> {
    Days(&'a [i32]),
    DayMillis(&'a [i64]),
    Instants(&'a [i64], TimeUnit),
    Times32(&'a [i32], TimeUnit),
    Times64(&'a [i64], TimeUnit),
}

/// Date, timestamp or time-of-day column borrowed as Arrow stores it. Each value reads as
/// its ISO 8601 text, exactly like the same instant given as text: `2024-03-01` for dates,
/// `2024-03-01T12:30:00Z` (UTC), `2024-03-01T13:30:00+01:00` (other zones) or
/// `2024-03-01T12:30:00` (no zone) for timestamps, `12:30:00` for times, with a fraction of
/// 3, 6 or 9 digits only when it is not zero, as RFC 3339 writers do. Values outside the years 0 to 9999 read as null.
#[derive(Debug)]
pub struct Temporal<'a> {
    stamps: Stamps<'a>,
    zone: Zone,
    resolved: OnceCell<Resolved>,
}

impl<'a> Temporal<'a> {
    fn of(stamps: Stamps<'a>, zone: Zone) -> Self {
        Self {
            stamps,
            zone,
            resolved: OnceCell::new(),
        }
    }

    /// Days since 1970-01-01, as Arrow `Date32`.
    pub fn date32(days: &'a [i32]) -> Self {
        Self::of(Stamps::Days(days), Zone::Naive)
    }

    /// Milliseconds since 1970-01-01 of whole days, as Arrow `Date64`.
    pub fn date64(millis: &'a [i64]) -> Self {
        Self::of(Stamps::DayMillis(millis), Zone::Naive)
    }

    /// Instants since the epoch, as Arrow `Timestamp(unit, zone)`. `None` when the zone is
    /// neither an IANA name nor a `+hh:mm` offset.
    pub fn timestamp(values: &'a [i64], unit: TimeUnit, zone: Option<&str>) -> Option<Self> {
        Some(Self::of(Stamps::Instants(values, unit), Zone::parse(zone)?))
    }

    /// Time of day, as Arrow `Time32(unit)` (seconds or milliseconds).
    pub fn time32(values: &'a [i32], unit: TimeUnit) -> Self {
        Self::of(Stamps::Times32(values, unit), Zone::Naive)
    }

    /// Time of day, as Arrow `Time64(unit)` (microseconds or nanoseconds).
    pub fn time64(values: &'a [i64], unit: TimeUnit) -> Self {
        Self::of(Stamps::Times64(values, unit), Zone::Naive)
    }

    pub(crate) fn len(&self) -> usize {
        match self.stamps {
            Stamps::Days(v) | Stamps::Times32(v, _) => v.len(),
            Stamps::DayMillis(v) | Stamps::Instants(v, _) | Stamps::Times64(v, _) => v.len(),
        }
    }

    pub(crate) fn column(&'a self, validity: Validity<'a>) -> Column<'a> {
        self.resolved
            .get_or_init(|| self.resolve())
            .column(validity)
    }

    fn resolve(&self) -> Resolved {
        let len = self.len();
        let mut valid = None;
        let mut data = Vec::with_capacity(len * 20);
        let mut offsets = Vec::with_capacity(len + 1);
        offsets.push(0i32);
        for row in 0..len {
            let mark = data.len();
            if !self.write(&mut data, row) {
                data.truncate(mark);
                Resolved::mark(&mut valid, len, row);
            }
            offsets.push(i32::try_from(data.len()).unwrap_or(i32::MAX));
        }
        Resolved {
            values: Owned::Text {
                offsets,
                data: String::from_utf8(data).unwrap_or_default(),
            },
            valid,
        }
    }

    fn write(&self, out: &mut Vec<u8>, row: usize) -> bool {
        match self.stamps {
            Stamps::Days(days) => Clock::date(out, i64::from(days[row])),
            Stamps::DayMillis(millis) => Clock::date(out, millis[row].div_euclid(86_400_000)),
            Stamps::Instants(values, unit) => Clock::timestamp(out, values[row], unit, self.zone),
            Stamps::Times32(values, unit) => Clock::time_of_day(out, i64::from(values[row]), unit),
            Stamps::Times64(values, unit) => Clock::time_of_day(out, values[row], unit),
        }
    }
}

struct Clock;

impl Clock {
    fn civil(days: i64) -> (i64, u32, u32) {
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        (if m <= 2 { y + 1 } else { y }, m, d)
    }

    fn two(out: &mut Vec<u8>, n: u32) {
        out.push(b'0' + (n / 10) as u8);
        out.push(b'0' + (n % 10) as u8);
    }

    fn date(out: &mut Vec<u8>, days: i64) -> bool {
        if !(-719_528..=2_932_896).contains(&days) {
            return false;
        }
        let (y, m, d) = Self::civil(days);
        let y = y as u32;
        Self::two(out, y / 100);
        Self::two(out, y % 100);
        out.push(b'-');
        Self::two(out, m);
        out.push(b'-');
        Self::two(out, d);
        true
    }

    fn time(out: &mut Vec<u8>, seconds: i64, nanos: i64) {
        let seconds = seconds.rem_euclid(86_400) as u32;
        Self::two(out, seconds / 3600);
        out.push(b':');
        Self::two(out, seconds / 60 % 60);
        out.push(b':');
        Self::two(out, seconds % 60);
        if nanos != 0 {
            let digits = match (nanos % 1_000_000, nanos % 1_000) {
                (0, _) => 3,
                (_, 0) => 6,
                _ => 9,
            };
            out.push(b'.');
            let mut buffer = [b'0'; 9];
            let mut rest = nanos;
            for at in (0..9).rev() {
                buffer[at] = b'0' + (rest % 10) as u8;
                rest /= 10;
            }
            out.extend_from_slice(&buffer[..digits]);
        }
    }

    fn timestamp(out: &mut Vec<u8>, value: i64, unit: TimeUnit, zone: Zone) -> bool {
        let per = unit.per_second();
        let (seconds, fraction) = (value.div_euclid(per), value.rem_euclid(per));
        let shift = match zone {
            Zone::Naive | Zone::Utc => 0,
            Zone::Fixed(offset) => offset,
            Zone::Named(tz) => {
                let Some(utc) = chrono::DateTime::from_timestamp(seconds, 0) else {
                    return false;
                };
                tz.offset_from_utc_datetime(&utc.naive_utc())
                    .fix()
                    .local_minus_utc()
            }
        };
        let Some(local) = seconds.checked_add(i64::from(shift)) else {
            return false;
        };
        if !Self::date(out, local.div_euclid(86_400)) {
            return false;
        }
        out.push(b'T');
        Self::time(
            out,
            local.rem_euclid(86_400),
            fraction * (1_000_000_000 / per),
        );
        match zone {
            Zone::Naive => {}
            Zone::Utc => out.push(b'Z'),
            Zone::Fixed(_) | Zone::Named(_) => {
                out.push(if shift < 0 { b'-' } else { b'+' });
                let minutes = shift.unsigned_abs() / 60;
                Self::two(out, minutes / 60);
                out.push(b':');
                Self::two(out, minutes % 60);
            }
        }
        true
    }

    fn time_of_day(out: &mut Vec<u8>, value: i64, unit: TimeUnit) -> bool {
        let per = unit.per_second();
        if !(0..86_400 * per).contains(&value) {
            return false;
        }
        Self::time(out, value / per, value % per * (1_000_000_000 / per));
        true
    }
}

#[cfg(test)]
mod float_tests {
    use super::{Float, Float64};
    use crate::lane::columns::{Column, Values};
    use rust_decimal::prelude::FromPrimitive;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    fn reference(f: f64) -> Option<Decimal> {
        f.is_finite()
            .then(|| {
                Decimal::from_str(&format!("{f}"))
                    .ok()
                    .or_else(|| Decimal::from_f64(f))
            })
            .flatten()
    }

    fn samples() -> Vec<f64> {
        let mut out = vec![
            0.0,
            -0.0,
            1.0,
            -1.0,
            0.1,
            0.2,
            0.1 + 0.2,
            0.3,
            1.0 / 3.0,
            2.0 / 3.0,
            0.5,
            0.05,
            1e-7,
            1.5e-7,
            123456.789,
            1e15,
            1e15 - 1.0,
            1e15 - 0.125,
            999_999_999_999_999.9,
            99_999_999_999_999.98,
            9_007_199_254_740_991.0,
            9_007_199_254_740_992.0,
            9_007_199_254_740_993.0,
            1.7976931348623157e308,
            2.2250738585072014e-308,
            5e-324,
            4.9406564584124654e-324,
            7.922816251426434e28,
            7.922816251426433e28,
            7.9228162514264337593543950335e28,
            1e28,
            1e29,
            1e-28,
            1e-29,
            1.2345678901234567e-12,
            1.2345678901234567e-11,
            12345678.901234567,
            0.30000000000000004,
            5.551115123125783e-17,
            179.99999999999997,
            8.41,
            4.35,
            1.005,
            2.675,
            1e21,
            1e22,
            1e23,
            123e-20,
            f64::MAX,
            f64::MIN,
            f64::MIN_POSITIVE,
            f64::EPSILON,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ];
        for power in -30..=30 {
            let p = 10f64.powi(power);
            out.extend([p, p.next_up(), p.next_down(), -p, 3.0 * p, 7.0 * p]);
        }
        for power in 0..=60 {
            let p = 2f64.powi(power);
            out.extend([p, p - 1.0, p + 1.0, p + 0.5, 1.0 / p, -1.0 / p]);
        }
        let mut state = 0x243F_6A88_85A3_08D3u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for i in 0..600_000u64 {
            let bits = next();
            let digits = 1 + (next() % 17) as u32;
            let mantissa = (next() % 10u64.pow(digits)) as f64;
            let scale = (next() % 26) as i32;
            let f = match i % 8 {
                0 => f64::from_bits(bits),
                1 => (bits % 10_000_000) as f64 / 100.0,
                2 => (bits as i64 as f64) * 1e-30,
                3 => f64::from_bits(bits % 0x0010_0000_0000_0000),
                4 => mantissa / 10f64.powi(scale),
                5 => -mantissa * 10f64.powi(-scale),
                6 => (bits % 1_000_000_000) as f64 / 1e4 / 3.0,
                _ => ((bits >> 11) as f64) * 2f64.powi((next() % 80) as i32 - 60),
            };
            out.push(f);
            out.push(f.next_up());
        }
        out
    }

    #[test]
    fn direct_conversion_matches_the_printed_number() {
        let mut short = 0usize;
        for f in samples() {
            let got = Float::decimal(f);
            assert_eq!(
                got.map(|d| d.serialize()),
                reference(f).map(|d| d.serialize()),
                "{f:e}"
            );
            if let Some((m, s)) = Float::parts(f) {
                short += 1;
                let exact = Decimal::new(m, u32::from(s));
                assert_eq!(
                    Some(exact.serialize()),
                    reference(f).map(|d| d.serialize()),
                    "{f:e}"
                );
            }
        }
        assert!(short > 200_000, "{short}");
    }

    fn same(resolved: &Column, plain: &Column, rows: usize) {
        for row in 0..rows {
            assert_eq!(resolved.valid(row), plain.valid(row), "row {row}");
            if plain.valid(row) {
                assert_eq!(
                    resolved.number(row).map(|d| d.serialize()),
                    plain.number(row).map(|d| d.serialize()),
                    "row {row}"
                );
            }
            assert_eq!(
                format!("{:?}", resolved.variable(row)),
                format!("{:?}", plain.variable(row)),
                "row {row}"
            );
        }
    }

    #[test]
    fn float64_columns_read_like_f64_columns() {
        let all = samples();
        let finite: Vec<f64> = all
            .iter()
            .copied()
            .filter(|f| Float::decimal(*f).is_some())
            .collect();
        let short: Vec<f64> = finite
            .iter()
            .copied()
            .filter(|f| Float::parts(*f).is_some())
            .collect();
        let valid: Vec<u64> = (0..all.len().div_ceil(64))
            .map(|w| 0xB7E1_5162_8AED_2A6Bu64.rotate_left(w as u32 % 64))
            .collect();
        for values in [&all, &finite, &short] {
            let floats = Float64::new(values);
            let resolved = Column::new(Values::Float64(&floats));
            same(&resolved, &Column::new(Values::F64(values)), values.len());
            same(
                &resolved.resolved(),
                &Column::new(Values::F64(values)),
                values.len(),
            );
            let floats = Float64::new(values);
            let masked = Column::with_validity(Values::Float64(&floats), &valid, 0);
            same(
                &masked,
                &Column::with_validity(Values::F64(values), &valid, 0),
                values.len(),
            );
        }
        let floats = Float64::new(&short);
        let column = Column::new(Values::Float64(&floats)).resolved();
        assert!(matches!(column.values, Values::Scaled { .. }));
        let floats = Float64::new(&finite);
        let column = Column::new(Values::Float64(&floats)).resolved();
        assert!(matches!(column.values, Values::Dec(_)));
        let floats = Float64::new(&all);
        let column = Column::new(Values::Float64(&floats)).resolved();
        assert!(matches!(column.values, Values::F64(_)));
        let hidden = [1.5, f64::NAN, 2.25, f64::INFINITY];
        let bits = [0b0101u64];
        let floats = Float64::new(&hidden);
        let column = Column::with_validity(Values::Float64(&floats), &bits, 0).resolved();
        assert!(matches!(column.values, Values::Scaled { .. }));
        same(
            &column,
            &Column::with_validity(Values::F64(&hidden), &bits, 0),
            4,
        );
        for values in [&all, &finite, &short, &hidden.to_vec()] {
            let floats = Float64::new(values);
            let masked = Column::with_validity(Values::Float64(&floats), &valid, 0);
            let early = masked.resolved_validity();
            let settled = masked.resolved().validity;
            assert_eq!(
                early.map(|(b, o)| (b.as_ptr(), o)),
                settled.map(|(b, o)| (b.as_ptr(), o))
            );
            let floats = Float64::new(values);
            let plain = Column::new(Values::Float64(&floats));
            assert!(plain.resolved_validity().is_none() && plain.resolved().validity.is_none());
        }
    }
}

#[cfg(test)]
mod view_tests {
    use super::*;
    use crate::context::EvaluationContext;
    use crate::lane::{Columns, Kind, LaneProgram, LaneRunner};
    use crate::scope::Scope;
    use crate::variable::Variable;
    use serde_json::json;

    fn result_kind(plan: &LaneProgram) -> Kind {
        let p = plan.program();
        p.kinds[p.out as usize]
    }

    #[test]
    fn literal_labels_never_sample_a_different_struct_member() {
        let amounts = Decimal128::new(&[90, 80], 0);
        let number = Column::new(Values::Decimal128(&amounts));
        let text = Column::new(Values::Strs(&["A", "B"]));
        let nested = [("b", number)];
        let fields = [
            ("n", number),
            ("n[]usd", text),
            ("n[]", text),
            (
                "a",
                Column::new(Values::Struct {
                    fields: &nested,
                    len: 2,
                }),
            ),
            ("a.b", text),
        ];
        let cart = Column::new(Values::Struct {
            fields: &fields,
            len: 2,
        });
        let columns = Columns::new(2).column("cart", cart);
        let selected = Column::new(Values::Dict {
            keys: &[1, 0],
            values: (&cart).into(),
        });
        let wrappers = [("box", selected)];
        let outer = Column::new(Values::Struct {
            fields: &wrappers,
            len: 2,
        });
        let wrapped = Columns::new(2).column("cart", outer);
        let sample = Scope::new(
            json!({"cart": {
                "n": [9], "n[]usd": "A", "n[]": "A", "a": {"b": 9}, "a.b": "A"
            }})
            .into(),
        );
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        for (expr, site, kind) in [
            ("cart['n[]usd']", Some("cart.n[]usd"), Kind::Str),
            ("cart['n[]']", Some("cart.n[]"), Kind::Dyn),
            ("cart['a.b']", None, Kind::Dyn),
        ] {
            let source = LaneProgram::standard(expr).unwrap();
            assert!(source.program().read_sites().eq([site]));
            let keys = &source.program().keys;
            if kind == Kind::Dyn {
                assert!(keys.is_empty());
                source.specialize_bound(&columns, &|_| panic!()).unwrap();
            } else {
                assert_eq!(keys.as_slice(), &["cart.n[]usd"]);
            }
            let rows = source.specialize(std::slice::from_ref(&sample)).unwrap();
            let specialized = source.specialize_columns(&columns).unwrap();
            assert_eq!(result_kind(&rows), kind);
            assert_eq!(result_kind(&specialized), kind);
            assert_eq!(
                runner
                    .evaluate_one(&rows, &context, &sample)
                    .unwrap()
                    .to_value(),
                "A"
            );
            // A literal dotted key still needs an actual row during execution.
            if site.is_some() {
                runner.evaluate_columns(&specialized, &context, &columns, |i, result| {
                    assert_eq!(result.unwrap().to_value(), ["A", "B"][i]);
                });
            }
            assert!(amounts.resolved.get().is_none());
        }
        let source = LaneProgram::standard("cart.box['n[]usd']").unwrap();
        let specialized = source.specialize_columns(&wrapped).unwrap();
        assert_eq!(result_kind(&specialized), Kind::Str);
        runner.evaluate_columns(&specialized, &context, &wrapped, |i, result| {
            assert_eq!(result.unwrap().to_value(), ["B", "A"][i]);
        });
        assert!(amounts.resolved.get().is_none());

        let paths =
            LaneProgram::compile_many(&[("member", "cart.a.b"), ("literal", "cart['a.b']")], false)
                .unwrap();
        let rows = paths.specialize(std::slice::from_ref(&sample)).unwrap();
        let p = rows.program();
        assert_eq!(p.keys.as_slice(), &["cart.a.b"]);
        assert_eq!(p.kinds[p.outputs[0] as usize], Kind::Num);
        assert_eq!(p.kinds[p.outputs[1] as usize], Kind::Dyn);

        let number = LaneProgram::standard("cart.n").unwrap();
        let specialized = number.specialize_columns(&columns).unwrap();
        assert_eq!(result_kind(&specialized), Kind::Num);
        runner.evaluate_columns(&specialized, &context, &columns, |i, result| {
            assert_eq!(result.unwrap().to_value(), [90, 80][i]);
        });
        assert!(amounts.resolved.get().is_some());
    }

    #[test]
    fn generated_item_hints_and_literal_read_sites_can_share_a_spelling() {
        use crate::lane::{Binding, Region, Term, Wire};

        let items = Column::new(Values::I64(&[5, 8]));
        let list = Column::new(Values::List {
            offsets: &[0, 2],
            child: (&items).into(),
        });
        let columns = Columns::new(1)
            .column("cart.n", list)
            .column("cart.n[]", Column::new(Values::Strs(&["literal"])));
        let samples = [Scope::new(
            json!({"cart": {"n": [5, 8], "n[]": "literal"}}).into(),
        )];
        let item = LaneProgram::standard("cart.n[0]").unwrap();
        assert_eq!(item.program().keys.as_slice(), &["cart.n[]"]);
        assert!(item.program().read_sites().eq([Some("cart.n")]));
        assert_eq!(
            result_kind(&item.specialize_columns(&columns).unwrap()),
            Kind::Num
        );
        assert_eq!(result_kind(&item.specialize(&samples).unwrap()), Kind::Num);
        // The public callback may explicitly supply the element column.
        let explicit = item
            .specialize_bound(&columns, &|key| {
                assert_eq!(key, "cart.n[]");
                Binding::Column(1)
            })
            .unwrap();
        assert_eq!(result_kind(&explicit), Kind::Str);
        let inferred = item.specialize_bound(&columns, &|_| Binding::Row).unwrap();
        assert_eq!(result_kind(&inferred), Kind::Num);
        for expr in [
            "cart['n[]'][0]",
            "cart.n[0]['v[]']",
            "len(cart['n[]'] ?? [])",
        ] {
            assert!(LaneProgram::standard(expr)
                .unwrap()
                .program()
                .keys
                .is_empty());
        }
        // Rewiring a source to a qualified identifier preserves its
        // list-element hints and leaves the literal wire dynamic.
        let mut region = Region::default();
        region.push(
            Term::text("map(xs ?? [], # + 1)"),
            vec![("xs".into(), Wire::Column("cart.n".into()))],
        );
        region.push(
            Term::text("s"),
            vec![("s".into(), Wire::Column("cart.n[]".into()))],
        );
        let linked = region
            .observed()
            .unwrap()
            .specialize_columns(&columns)
            .unwrap();
        let p = linked.program();
        assert_eq!(p.keys.as_slice(), &["cart.n[]"]);
        assert!(p.read_sites().eq([Some("cart.n"), Some("cart.n[]")]));
        assert_eq!(p.kinds[p.outputs[1] as usize], Kind::Dyn);

        let mixed = LaneProgram::compile_many(
            &[
                ("first", "cart.n[0]"),
                ("literal", "cart['n[]']"),
                ("mapped", "map(cart.n ?? [], # + 1)"),
            ],
            false,
        )
        .unwrap();
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        for plan in [
            mixed.specialize_columns(&columns).unwrap(),
            mixed.specialize(&samples).unwrap(),
        ] {
            let p = plan.program();
            assert_eq!(p.keys.as_slice(), &["cart.n[]"]);
            assert_eq!(p.kinds[p.outputs[0] as usize], Kind::Num);
            assert_eq!(p.kinds[p.outputs[1] as usize], Kind::Dyn);
            runner.evaluate_columns_many(
                &plan,
                &context,
                &columns,
                &mut outputs,
                |_, _, _| panic!(),
            );
            for (i, expected) in [json!(5), json!("literal"), json!([6, 9])]
                .iter()
                .enumerate()
            {
                assert_eq!(
                    outputs[i].variable(0).unwrap().unwrap().to_value(),
                    *expected
                );
            }
        }
    }

    #[test]
    fn opaque_heads_bind_only_exact_writers_and_keep_list_lengths_columnar() {
        use crate::lane::{Region, Term, Wire};

        let mut region = Region::default();
        for (source, key, name) in [
            ("xs.n", "xs", "cart..data"),
            ("len(xs.n ?? [])", "xs.n", "cart..cost"),
            ("map([1], # + len(xs ?? []))", "xs", "cart..cost"),
        ] {
            region.push(
                Term::text(source),
                vec![(key.into(), Wire::Column(name.into()))],
            );
        }
        let region = region.observed().unwrap();
        let amounts = Decimal128::new(&[50, 60, 70], 0);
        let deferred = Column::new(Values::Decimal128(&amounts));
        let fields = [
            ("n", Column::new(Values::I64(&[5, 6, 7]))),
            (
                "n",
                Column::with_validity(Values::I64(&[8, 9, 10]), &[1], 0),
            ),
        ];
        let data = Column::new(Values::Struct {
            fields: &fields,
            len: 3,
        });
        let coded = Column::new(Values::Dict {
            keys: &[1, 0, -1],
            values: (&data).into(),
        });
        let first = Column::new(Values::List {
            offsets: &[0, 1, 2, 3],
            child: (&deferred).into(),
        });
        let list = Column::new(Values::List {
            offsets: &[0, 1, 3],
            child: (&deferred).into(),
        });
        let last = Column::with_validity(
            Values::Dict {
                keys: &[1, -1, 1],
                values: (&list).into(),
            },
            &[0b011],
            0,
        );
        let base = [
            ("cart", deferred),
            ("cart..cost", first),
            ("cart.extra", deferred),
            ("cart..data", deferred),
        ];
        let mut runner = LaneRunner::new();
        let context = EvaluationContext::default();
        let mut outputs = Vec::new();
        for (data, count, values) in [(data, 3, json!([8, 6, 7])), (coded, 4, json!([6, 8, null]))]
        {
            let columns = Columns::borrowed(3, &base[..count])
                .column("cart..data", data)
                .column("cart..cost", last)
                .deferred("cart..data.unused", deferred);
            for program in [&region, &region.specialize_columns(&columns).unwrap()] {
                runner.evaluate_columns_many(
                    program,
                    &context,
                    &columns,
                    &mut outputs,
                    |_, _, _| panic!(),
                );
                for (row, n) in [2, 0, 1].into_iter().enumerate() {
                    assert_eq!(
                        outputs[0].variable(row).unwrap().unwrap().to_value(),
                        values[row]
                    );
                    assert_eq!(outputs[1].variable(row).unwrap().unwrap().to_value(), n);
                    assert_eq!(
                        outputs[2].variable(row).unwrap().unwrap().to_value(),
                        json!([n + 1])
                    );
                }
                assert!(runner.scopes.is_empty());
                assert!(amounts.resolved.get().is_none());
            }
        }
        assert_eq!(first.variable(0).to_value(), json!([50]));
        assert!(amounts.resolved.get().is_some());
    }

    #[test]
    fn opaque_member_sites_keep_the_exact_receiver_and_each_distinct_suffix() {
        use crate::lane::{Binding, Region, Term, Wire};

        let items = Decimal128::new(&[3, 5, 7], 0);
        let unused = Decimal128::new(&[50, 60, 70], 0);
        let hidden = Decimal128::new(&[88, 89, 90], 0);
        let unrelated = Decimal128::new(&[98, 99, 100], 0);
        let payload = Column::new(Values::Decimal128(&items));
        let spare = Column::new(Values::Decimal128(&unused));
        let decoy = Column::new(Values::Decimal128(&unrelated));
        let n = Column::new(Values::List {
            offsets: &[0, 1, 3, 3],
            child: (&payload).into(),
        });
        let other = Column::new(Values::Dict {
            keys: &[1, 2, 0],
            values: (&n).into(),
        });
        let inner_fields = [
            ("n.usd", other),
            ("n", spare),
            ("unused", spare),
            ("id", Column::new(Values::I64(&[101, 102, 103]))),
        ];
        let inner = Column::new(Values::Struct {
            fields: &inner_fields,
            len: 3,
        });
        let fields = [
            ("n", n),
            ("inner", inner),
            ("unused", spare),
            ("id", Column::new(Values::Decimal128(&hidden))),
            ("id", Column::new(Values::I64(&[11, 22, 33]))),
        ];
        let data = Column::new(Values::Struct {
            fields: &fields,
            len: 3,
        });
        let last = Column::with_validity(
            Values::Dict {
                keys: &[2, 0, -1],
                values: (&data).into(),
            },
            &[0b101],
            0,
        );
        let mut runner = LaneRunner::new();
        let context = EvaluationContext::default();
        let mut outputs = Vec::new();
        let expected = [
            json!([11, 1, 2, 101, [2]]),
            json!([22, 2, 0, 102, [3]]),
            json!([33, 0, 1, 103, [1]]),
            json!([null, 0, 0, null, [1]]),
            json!([42, 4, 1, 142, [5]]),
        ];
        let assert_cold = || {
            assert!(items.resolved.get().is_none());
            assert!(unused.resolved.get().is_none());
            assert!(hidden.resolved.get().is_none());
            assert!(unrelated.resolved.get().is_none());
        };
        for head in ["cart..data", r"literal\key.data", r"literal\key"] {
            let wire = || vec![("xs".into(), Wire::Column(head.into()))];
            let mut region = Region::default();
            for source in [
                "xs.id",
                "len(xs.n ?? [])",
                "len(xs.inner['n.usd'] ?? [])",
                "xs.inner.id",
                "map([1], # + len(xs.n ?? []))",
            ] {
                region.push(Term::text(source), wire());
            }
            let region = region.observed().unwrap();
            let joined = format!("{head}.n");
            let base = [
                ("cart", decoy),
                (joined.as_str(), decoy),
                (head, decoy),
                (head, data),
            ];
            let single = Columns::new(3).column(head, data);
            let layered = Columns::borrowed(3, &base).column(head, last);
            let only_decoy = Columns::borrowed(3, &base[..2]);
            let scopes = [0, 1, 2].map(|_| {
                let mut scope = Scope::new(json!({(head): {"id":999}}).into());
                scope.set_local(
                    head.into(),
                    json!({
                        "id":42, "n":[4,3,2,1], "inner":{"n.usd":[0],"id":142}
                    })
                    .into(),
                );
                scope
            });
            for plan in [&region, &region.specialize_columns(&layered).unwrap()] {
                let p = plan.program();
                assert!(p.reads().all(|key| key == head));
                assert!(p.steps.iter().any(|step| {
                    let crate::lane::Op::LoadCall(call) = &step.op else {
                        return false;
                    };
                    let site = call.site as usize;
                    call.length_only() && p.member_suffix(site).is_some() && !p.length_site(site)
                }));
                for (columns, order) in [
                    (&single, [0, 1, 2]),
                    (&layered, [2, 1, 3]),
                    (&only_decoy, [3, 3, 3]),
                    (&single, [0, 1, 2]),
                ] {
                    runner.evaluate_columns_many(
                        plan,
                        &context,
                        columns,
                        &mut outputs,
                        |_, _, _| panic!(),
                    );
                    assert!(runner.scopes.is_empty());
                    for (row, code) in order.into_iter().enumerate() {
                        for (slot, out) in outputs.iter().enumerate() {
                            assert_eq!(
                                out.variable(row).unwrap().unwrap().to_value(),
                                expected[code][slot]
                            );
                        }
                    }
                    assert_cold();
                }
                for (binding, order) in [
                    (Binding::Column(3), [2, 0, 2, 1]),
                    (Binding::Column(4), [3, 2, 3, 3]),
                    (Binding::Row, [4; 4]),
                    (Binding::Absent, [3; 4]),
                ] {
                    runner.evaluate_bound_into(
                        plan,
                        &context,
                        &scopes,
                        &layered,
                        &|key| {
                            assert_eq!(key, head);
                            binding
                        },
                        Some(&[2, 0, 2, 1]),
                        &mut outputs,
                        |_, _, _| panic!(),
                    );
                    for (row, code) in order.into_iter().enumerate() {
                        for (slot, out) in outputs.iter().enumerate() {
                            assert_eq!(
                                out.variable(row).unwrap().unwrap().to_value(),
                                expected[code][slot]
                            );
                        }
                    }
                    assert_cold();
                }
            }
        }

        // A whole receiver is observable. A sibling projection must
        // neither trim it nor turn its list into a synthetic length.
        let mut all = Region::default();
        for source in ["xs", "xs.inner.id", "len(xs.n ?? [])"] {
            all.push(
                Term::text(source),
                vec![("xs".into(), Wire::Column("cart..data".into()))],
            );
        }
        let columns = Columns::new(3)
            .column("cart..data", data)
            .column("cart..data", last);
        runner.evaluate_columns_many(
            &all.observed().unwrap(),
            &context,
            &columns,
            &mut outputs,
            |_, _, _| panic!(),
        );
        let row = outputs[0].variable(1).unwrap().unwrap().to_value();
        assert_eq!(row["n"], json!([5, 7]));
        assert_eq!(row["unused"], 60);
        assert_eq!(row["inner"]["id"], 102);
        assert_eq!(outputs[2].variable(1).unwrap().unwrap().to_value(), 2);
        assert!(items.resolved.get().is_some());
        assert!(unused.resolved.get().is_some());
        assert!(unrelated.resolved.get().is_none());
        let mut pair = Region::default();
        pair.push(
            Term::text("{receiver: xs, projected: xs.n}"),
            vec![("xs".into(), Wire::Column("cart..data".into()))],
        );
        runner.evaluate_columns(
            &pair.observed().unwrap(),
            &context,
            &columns,
            |row, result| {
                let value = result.unwrap();
                if row == 1 {
                    let Some(Variable::Array(list)) = value.dot("projected") else {
                        panic!()
                    };
                    list.borrow_mut().push(json!(42).into());
                    assert_eq!(
                        value.dot("receiver.n").unwrap().to_value(),
                        json!([5, 7, 42])
                    );
                }
            },
        );
    }

    #[test]
    fn overlapping_native_receivers_are_lazy_and_private_to_each_request() {
        use crate::lane::{Binding, Context, Executor, Frame, Region, Term, Wire, Word};

        fn check(value: Variable) {
            let Some(Variable::Array(list)) = value.dot("projected") else {
                panic!()
            };
            assert_eq!(value.dot("receiver.n").unwrap().to_value(), json!([5, 7]));
            list.borrow_mut().push(json!(42).into());
            assert_eq!(
                value.dot("receiver.n").unwrap().to_value(),
                json!([5, 7, 42])
            );
        }

        let spare = Decimal128::new(&[90], 0);
        let numbers = Column::new(Values::I64(&[5, 7]));
        let n = Column::new(Values::List {
            offsets: &[0, 2],
            child: (&numbers).into(),
        });
        let fields = [("n", n)];
        let inner = Column::new(Values::Struct {
            fields: &fields,
            len: 1,
        });
        let outer = [
            ("inner", inner),
            ("spare", Column::new(Values::Decimal128(&spare))),
        ];
        let root = Column::new(Values::Struct {
            fields: &outer,
            len: 1,
        });
        let coded = Column::new(Values::Dict {
            keys: &[0, 0],
            values: (&root).into(),
        });
        let head = "cart..data";
        let direct = Columns::new(2).column(head, coded);
        // A later writer can be scalar and absent. The earlier native
        // writer still supplies the entire receiver and both of its reads.
        let layered = direct
            .over()
            .column(head, Column::with_validity(Values::I64(&[0, 0]), &[0], 0));
        let scopes = [Scope::default(), Scope::default()];
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let mut outs = Vec::new();
        for source in [
            "{receiver: xs.inner, projected: xs.inner.n}",
            "{projected: xs.inner.n, receiver: xs.inner}",
            "{receiver: {n: xs.inner.n}, projected: xs.inner.n}",
        ] {
            let mut child = Region::default();
            child.push(
                Term::text(source),
                vec![("xs".into(), Wire::Column(head.into()))],
            );
            let child = child.observed().unwrap();
            let mut relocated = Region::default();
            relocated.embed("", &child, 0, vec![]);
            let relocated = relocated.observed().unwrap();
            for plan in [
                &child,
                &relocated,
                &relocated.specialize_columns(&layered).unwrap(),
            ] {
                for columns in [&direct, &layered] {
                    runner.evaluate_columns(plan, &context, columns, |_, result| {
                        check(result.unwrap())
                    });
                    assert!(runner.scopes.is_empty());
                }
                let p = plan.program();
                let bound: Vec<_> = p
                    .read_sites()
                    .map(|name| {
                        if name == Some(head) {
                            Binding::Column(0)
                        } else {
                            Binding::Row
                        }
                    })
                    .collect();
                runner.evaluate_sites(
                    plan,
                    &context,
                    &scopes,
                    &layered,
                    &bound,
                    Some(&[1, 0, 1]),
                    &mut outs,
                    |_, _, _| panic!(),
                );
                for row in 0..3 {
                    check(outs[0].variable(row).unwrap().unwrap());
                }
                let mut ctx = Context::columnar(p, &scopes, &layered, &bound, 0, &context);
                let mut frames = [Frame::<Word>::default()];
                for _ in 0..2 {
                    Executor::enter_dense(p, &mut frames[0], 2);
                    Executor::execute_top(p, &mut frames, &mut ctx);
                    check(frames[0].take_result(p, 0).unwrap());
                }
                assert!(spare.resolved.get().is_none());
            }
        }

        for label in [head, "cart"] {
            let mut plan = Region::default();
            plan.push(
                Term::text("{receiver: xs, projected: xs.n}"),
                vec![("xs".into(), Wire::Column(label.into()))],
            );
            let columns = Columns::new(1).column(label, inner);
            runner.evaluate_columns(&plan.observed().unwrap(), &context, &columns, |_, value| {
                check(value.unwrap());
            });
            let mut masked = Region::default();
            masked.push(
                Term::text("{parent: gate ? xs : null, receiver: xs.inner, projected: xs.inner.n}"),
                vec![("xs".into(), Wire::Column(label.into()))],
            );
            let columns = Columns::new(2).column(label, coded).column(
                "gate",
                Column::new(Values::Bool {
                    bits: &[0],
                    offset: 0,
                }),
            );
            runner.evaluate_columns(
                &masked.observed().unwrap(),
                &context,
                &columns,
                |_, value| {
                    check(value.unwrap());
                },
            );
            assert!(spare.resolved.get().is_none());
        }

        // Explicit site bindings may split the same lexical key across
        // physical slots or choose a caller-owned scope instead.
        let mut split = Region::default();
        for source in ["xs.inner", "xs.inner.n"] {
            split.push(
                Term::text(source),
                vec![("xs".into(), Wire::Column(head.into()))],
            );
        }
        let split = split.commits().unwrap();
        let columns = direct.over().column(head, coded);
        let p = split.program();
        for second in [
            Binding::Column(0),
            Binding::Column(1),
            Binding::Row,
            Binding::Absent,
        ] {
            let sites: Vec<_> = p
                .read_sites()
                .enumerate()
                .map(|(site, _)| {
                    if p.member_suffix(site).is_some_and(|path| path.len() == 2) {
                        second
                    } else {
                        Binding::Column(0)
                    }
                })
                .collect();
            let scopes = [Scope::new(json!({(head):{"inner":{"n":[33]}}}).into())];
            let ctx = Context::columnar(p, &scopes, &columns, &sites, 0, &context);
            assert_eq!(ctx.shared.is_empty(), second != Binding::Column(0));
            runner.evaluate_sites(
                &split,
                &context,
                &scopes,
                &columns,
                &sites,
                None,
                &mut outs,
                |_, _, _| panic!(),
            );
            outs[0]
                .variable(0)
                .unwrap()
                .unwrap()
                .dot("n")
                .unwrap()
                .as_array()
                .unwrap()
                .borrow_mut()
                .clear();
            let expected = match second {
                Binding::Column(0) => json!([]),
                Binding::Column(_) => json!([5, 7]),
                Binding::Row => json!([33]),
                Binding::Absent => json!(null),
            };
            assert_eq!(outs[1].variable(0).unwrap().unwrap().to_value(), expected);
        }
        assert!(spare.resolved.get().is_none());
    }

    #[test]
    fn indexed_reads_and_filtered_views_share_only_the_original_item() {
        let spare = Decimal128::new(&[90, 91], 0);
        let numbers = Column::new(Values::I64(&[5, 7]));
        let n = Column::new(Values::List {
            offsets: &[0, 1, 2],
            child: (&numbers).into(),
        });
        let fields = [
            ("n", n),
            (
                "keep",
                Column::new(Values::Bool {
                    bits: &[2],
                    offset: 0,
                }),
            ),
            ("spare", Column::new(Values::Decimal128(&spare))),
        ];
        let records = Column::new(Values::Struct {
            fields: &fields,
            len: 2,
        });
        let list = Column::new(Values::List {
            offsets: &[0, 2],
            child: (&records).into(),
        });
        let columns = Columns::new(2)
            .column(
                "xs",
                Column::new(Values::Dict {
                    keys: &[0, 0],
                    values: (&list).into(),
                }),
            )
            .column("i", Column::new(Values::I64(&[1, 1])));
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        let program = LaneProgram::compile_many(
            &[
                ("projected", "xs[1].n"),
                ("filtered", "map(filter(xs, #.keep), #.n)"),
                ("captured", "map([1, 2], map([1], xs[1].n))"),
            ],
            false,
        )
        .unwrap();
        for plan in [&program, &program.specialize_columns(&columns).unwrap()] {
            runner.evaluate_bound_into(
                plan,
                &context,
                &[Scope::default(), Scope::default()],
                &columns,
                &|key| columns.bind(key),
                Some(&[1, 1, 0]),
                &mut outputs,
                |_, _, _| panic!(),
            );
            for row in 0..3 {
                let projected = outputs[0].variable(row).unwrap().unwrap();
                assert_eq!(projected.to_value(), json!([7]));
                projected.as_array().unwrap().borrow_mut().clear();
                assert_eq!(
                    outputs[1].variable(row).unwrap().unwrap().to_value(),
                    json!([[]])
                );
                assert_eq!(
                    outputs[2].variable(row).unwrap().unwrap().to_value(),
                    json!([[[]], [[]]])
                );
            }
            assert!(spare.resolved.get().is_none());
        }
        let repeated = LaneProgram::standard("map(xs, {left: #.n, right: #.n})").unwrap();
        runner.evaluate_columns(&repeated, &context, &columns, |_, result| {
            let values = result.unwrap().as_array().unwrap();
            let item = values.borrow()[0].clone();
            item.dot("left")
                .unwrap()
                .as_array()
                .unwrap()
                .borrow_mut()
                .clear();
            assert_eq!(item.dot("right").unwrap().to_value(), json!([]));
        });
        assert!(spare.resolved.get().is_none());
        let whole = LaneProgram::standard("map(xs, {item: #, projected: #.n})").unwrap();
        runner.evaluate_columns(&whole, &context, &columns, |_, result| {
            let values = result.unwrap().as_array().unwrap();
            let item = values.borrow()[0].clone();
            item.dot("projected")
                .unwrap()
                .as_array()
                .unwrap()
                .borrow_mut()
                .clear();
            assert_eq!(item.dot("item.n").unwrap().to_value(), json!([]));
        });
        for source in [
            "{projected: xs[1].n, item: xs[i], all: xs}",
            "{all: xs, item: xs[1], projected: xs[i].n}",
        ] {
            let program = LaneProgram::standard(source).unwrap();
            runner.evaluate_columns(&program, &context, &columns, |_, result| {
                let value = result.unwrap();
                let list = value.dot("projected").unwrap();
                assert_eq!(list.to_value(), json!([7]));
                list.as_array().unwrap().borrow_mut().clear();
                assert_eq!(value.dot("item.n").unwrap().to_value(), json!([]));
                let all = value.dot("all").unwrap().to_value();
                assert_eq!(all[0]["n"], json!([5]));
                assert_eq!(all[1]["n"], json!([]));
            });
        }
        assert!(spare.resolved.get().is_some());
    }

    #[test]
    fn transparent_list_guards_keep_their_offset_only_binding() {
        use crate::lane::{Binding, Op, Region, Term, Wire};

        let amounts = Decimal128::new(&[5, 7], 0);
        let child = Column::new(Values::Decimal128(&amounts));
        let list = Column::with_validity(
            Values::List {
                offsets: &[0, 2, 2],
                child: (&child).into(),
            },
            &[1],
            0,
        );
        let fields = [("n", list)];
        let data = Column::new(Values::Struct {
            fields: &fields,
            len: 2,
        });
        let head = "cart..data";
        let columns = Columns::new(2).column(head, data).column(head, data);
        let mut region = Region::default();
        for text in [
            "len((xs.n ?? []))",
            "len((((xs.n)) ?? (([]))))",
            "map([1], # + len(((xs.n) ?? ([]))))",
        ] {
            region.push(
                Term::text(text),
                vec![("xs".into(), Wire::Column(head.into()))],
            );
        }
        let program = region.observed().unwrap();
        let mut relocated = Region::default();
        for index in 0..3 {
            relocated.embed("", &program, index, vec![]);
        }
        let relocated = relocated.observed().unwrap();
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        let scopes = [Scope::default(), Scope::default()];
        for plan in [
            &program,
            &relocated,
            &relocated.specialize_columns(&columns).unwrap(),
        ] {
            assert!(plan.program().steps.iter().any(|step| {
                matches!(&step.op, Op::LoadCall(c) if c.guarded && c.length_only())
            }));
            runner.evaluate_columns_many(
                plan,
                &context,
                &columns,
                &mut outputs,
                |_, _, _| panic!(),
            );
            assert!(runner.scopes.is_empty());
            for row in 0..2 {
                let n = [2, 0][row];
                for out in &outputs[..2] {
                    assert_eq!(out.variable(row).unwrap().unwrap().to_value(), n);
                }
                assert_eq!(
                    outputs[2].variable(row).unwrap().unwrap().to_value(),
                    json!([1 + n])
                );
            }
            runner.evaluate_bound_into(
                plan,
                &context,
                &scopes,
                &columns,
                &|_| Binding::Column(0),
                Some(&[1, 0, 1]),
                &mut outputs,
                |_, _, _| panic!(),
            );
            assert_eq!(outputs[1].variable(1).unwrap().unwrap().to_value(), 2);
            assert!(amounts.resolved.get().is_none());
        }
        let mut linked = Region::default();
        let stage = linked.push(Term::text("[1, 2, 3]"), vec![]);
        linked.push(
            Term::text("len(((xs) ?? ([])))"),
            vec![("xs".into(), Wire::Stage(stage))],
        );
        runner.evaluate_columns_many(
            &linked.observed().unwrap(),
            &context,
            &columns,
            &mut outputs,
            |_, _, _| panic!(),
        );
        assert_eq!(outputs[1].variable(0).unwrap().unwrap().to_value(), 3);
        let mut effect = Region::default();
        let columns = columns
            .over()
            .column("zero", Column::new(Values::I64(&[0, 0])));
        effect.push(
            Term::text("len(((xs.n) ?? ([1 / zero > 0])))"),
            vec![("xs".into(), Wire::Column(head.into()))],
        );
        let mut failures = Vec::new();
        runner.evaluate_columns_many(
            &effect.observed().unwrap(),
            &context,
            &columns,
            &mut outputs,
            |row, _, _| failures.push(row),
        );
        assert_eq!(failures, [1]);
    }

    #[test]
    fn bound_subscripts_decode_only_the_winning_item_path() {
        use crate::lane::{Binding, Op, Region, Term, Wire};

        let unused = Decimal128::new(&[71, 72, 73], 0);
        let skipped = Decimal128::new(&[51, 52, 53], 0);
        let spare = Column::new(Values::Decimal128(&unused));
        let values = [
            ("value.usd", Column::new(Values::I64(&[1, 2, 3]))),
            (
                "value.usd",
                Column::with_validity(Values::I64(&[11, 12, 13]), &[5], 0),
            ),
            ("ignored", spare),
        ];
        let inner = Column::new(Values::Struct {
            fields: &values,
            len: 3,
        });
        let fields = [
            ("inner", inner),
            ("ignored", spare),
            ("value", Column::new(Values::I64(&[4, 5, 6]))),
            // A full-list decode would touch row 2. Both reached
            // ordinals resolve to a different row, even in reverse order.
            (
                "value",
                Column::with_validity(Values::Decimal128(&skipped), &[4], 0),
            ),
        ];
        let records = Column::new(Values::Struct {
            fields: &fields,
            len: 3,
        });
        let child = Column::new(Values::Dict {
            keys: &[1, 0, 2, -1],
            values: (&records).into(),
        });
        let list = Column::new(Values::List {
            offsets: &[0, 3, 4],
            child: (&child).into(),
        });
        let coded = Column::new(Values::Dict {
            keys: &[0, 1, -1],
            values: (&list).into(),
        });
        let outer = [("n", coded), ("n.usd", coded), ("spare", spare)];
        let root = Column::new(Values::Struct {
            fields: &outer,
            len: 3,
        });
        let head = "cart..data";
        let index = Column::new(Values::I64(&[1, 0, 0]));
        let direct = Columns::new(3).column(head, root).column("i", index);
        let layered = Columns::new(3)
            .column("i", index)
            .column(head, root)
            .column(head, Column::with_validity(root.values, &[2], 0));
        let mut region = Region::default();
        for source in [
            "xs.n[0].value",
            "xs.n[i].value",
            "xs.n[i].inner['value.usd']",
            "((xs['n.usd']) ?? ([]))[0].inner['value.usd']",
        ] {
            region.push(
                Term::text(source),
                vec![("xs".into(), Wire::Column(head.into()))],
            );
        }
        let region = region.observed().unwrap();
        let mut next = Region::default();
        for stage in 0..4 {
            next.embed("", &region, stage, vec![]);
        }
        let next = next.observed().unwrap();
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        let context = EvaluationContext::default();
        let scopes = [Scope::default(), Scope::default(), Scope::default()];
        let check = |outputs: &[crate::lane::Output], order: &[usize]| {
            for (at, &row) in order.iter().enumerate() {
                let expected = if row == 0 {
                    json!([5, 4, 11, 2])
                } else {
                    json!([null, null, null, null])
                };
                for (i, out) in outputs.iter().enumerate() {
                    assert_eq!(out.variable(at).unwrap().unwrap().to_value(), expected[i]);
                }
            }
            assert!(unused.resolved.get().is_none() && skipped.resolved.get().is_none());
        };
        for plan in [&region, &next, &next.specialize_columns(&layered).unwrap()] {
            assert!(plan
                .program()
                .steps
                .iter()
                .any(|step| matches!(step.op, Op::IndexSource { .. })));
            for columns in [&direct, &layered, &direct] {
                runner.evaluate_columns_many(
                    plan,
                    &context,
                    columns,
                    &mut outputs,
                    |_, _, _| panic!(),
                );
                assert!(runner.scopes.is_empty());
                check(&outputs, &[0, 1, 2]);
            }
            let bind = |key: &str| {
                if key == head {
                    Binding::Column(1)
                } else {
                    Binding::Column(0)
                }
            };
            runner.evaluate_bound_into(
                plan,
                &context,
                &scopes,
                &layered,
                &bind,
                Some(&[2, 0, 1, 0]),
                &mut outputs,
                |_, _, _| panic!(),
            );
            check(&outputs, &[2, 0, 1, 0]);
        }
        let plain = Columns::new(3).column("xs", coded).column("i", index);
        let ordinary = LaneProgram::compile_many(
            &[
                ("a", "xs[0].value"),
                ("b", "xs[i].value"),
                ("c", "xs[i].inner['value.usd']"),
                ("d", "xs[0].inner['value.usd']"),
            ],
            false,
        )
        .unwrap();
        runner.evaluate_columns_many(
            &ordinary,
            &context,
            &plain,
            &mut outputs,
            |_, _, _| panic!(),
        );
        check(&outputs, &[0, 1, 2]);
        assert_eq!(coded.variable(0).to_value()[2]["value"], 53);
        assert!(unused.resolved.get().is_some() && skipped.resolved.get().is_some());
    }

    #[test]
    fn guarded_indices_distinguish_null_from_empty_and_respect_row_bindings() {
        use crate::lane::{Binding, Region, Term, Wire};

        let fields = [("value", Column::new(Values::I64(&[5])))];
        let items = Column::new(Values::Struct {
            fields: &fields,
            len: 1,
        });
        let list = Column::with_validity(
            Values::List {
                offsets: &[0, 1, 1, 1],
                child: (&items).into(),
            },
            &[1],
            0,
        );
        let fields = [("n", list)];
        let head = "cart..data";
        let columns = Columns::new(3)
            .column(
                head,
                Column::new(Values::Struct {
                    fields: &fields,
                    len: 3,
                }),
            )
            .column("i", Column::new(Values::I64(&[-1, -1, 0])));
        let mut region = Region::default();
        for source in ["xs.n[i].value", "((xs.n) ?? ([]))[i].value"] {
            region.push(
                Term::text(source),
                vec![("xs".into(), Wire::Column(head.into()))],
            );
        }
        let program = region.commits().unwrap();
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        let scopes: Vec<_> = (0..3)
            .map(|i| Scope::new(json!({"cart..data": {"n": [{"value": 10 + i}]}, "i": 0}).into()))
            .collect();
        for plan in [&program, &program.specialize_columns(&columns).unwrap()] {
            let mut faults = Vec::new();
            runner.evaluate_columns_many(
                plan,
                &context,
                &columns,
                &mut outputs,
                |row, stage, _| faults.push((row, stage)),
            );
            faults.sort_unstable();
            assert_eq!(faults, [(0, 0), (0, 1), (1, 1)]);
            assert_eq!(
                outputs[0].variable(1).unwrap().unwrap().to_value(),
                json!(null)
            );
            for out in &outputs {
                assert_eq!(out.variable(2).unwrap().unwrap().to_value(), json!(null));
            }
            runner.evaluate_bound_into(
                plan,
                &context,
                &scopes,
                &columns,
                &|_| Binding::Row,
                Some(&[2, 1, 0]),
                &mut outputs,
                |_, _, _| panic!(),
            );
            for out in &outputs {
                for row in 0..3 {
                    assert_eq!(out.variable(row).unwrap().unwrap().to_value(), 12 - row);
                }
            }
            let missing = |name: &str| {
                if name == head {
                    Binding::Absent
                } else {
                    Binding::Row
                }
            };
            runner.evaluate_bound_into(
                plan,
                &context,
                &scopes,
                &columns,
                &missing,
                Some(&[0]),
                &mut outputs,
                |_, _, _| panic!(),
            );
            for out in &outputs {
                assert_eq!(out.variable(0).unwrap().unwrap().to_value(), json!(null));
            }
        }
    }

    #[test]
    fn layered_item_fields_share_the_winning_handle_with_the_original_list() {
        use crate::lane::{Binding, Context, Executor, Frame, Region, Term, Wire, Word};

        fn check(values: &[Variable], n: usize) {
            assert_eq!(values[0].to_value(), json!([[n]]));
            assert_eq!(values[1].to_value(), json!([{"n": [n]}]));
            assert_eq!(values[2].to_value(), json!([n]));
            let Variable::Array(projected) = &values[0] else {
                panic!()
            };
            let projected = projected.borrow();
            let Variable::Array(list) = &projected[0] else {
                panic!()
            };
            list.borrow_mut().push(json!(42).into());
            assert_eq!(values[1].to_value(), json!([{"n": [n, 42]}]));
            assert_eq!(values[2].to_value(), json!([n, 42]));
        }

        let low = Column::new(Values::I64(&[1, 3]));
        let high = Column::new(Values::I64(&[2, 4]));
        let offsets = &[0, 1, 2];
        let first = Column::new(Values::List {
            offsets,
            child: (&low).into(),
        });
        let second = Column::with_validity(
            Values::List {
                offsets,
                child: (&high).into(),
            },
            &[1],
            0,
        );
        let fields = [("n", first), ("n", second)];
        let items = Column::new(Values::Struct {
            fields: &fields,
            len: 2,
        });
        let list = Column::new(Values::List {
            offsets,
            child: (&items).into(),
        });
        let columns = Columns::new(2).column("xs", list);
        let program = LaneProgram::compile_many(
            &[
                ("projected", "map(xs, #.n)"),
                ("all", "xs"),
                ("index", "xs[0].n"),
            ],
            false,
        )
        .unwrap();
        let scopes = [Scope::default(), Scope::default()];
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        for plan in [&program, &program.specialize_columns(&columns).unwrap()] {
            let p = plan.program();
            runner.evaluate_columns_many(
                plan,
                &context,
                &columns,
                &mut outputs,
                |_, _, _| panic!(),
            );
            assert!(runner.scopes.is_empty());
            for (row, n) in [2, 3].into_iter().enumerate() {
                let values: Vec<_> = outputs
                    .iter()
                    .map(|o| o.variable(row).unwrap().unwrap())
                    .collect();
                check(&values, n);
            }
            let bound: Vec<_> = p
                .read_sites()
                .map(|name| {
                    if name == Some("xs") {
                        Binding::Column(0)
                    } else {
                        Binding::Row
                    }
                })
                .collect();
            runner.evaluate_sites(
                plan,
                &context,
                &scopes,
                &columns,
                &bound,
                Some(&[1, 0, 0]),
                &mut outputs,
                |_, _, _| panic!(),
            );
            for (row, n) in [3, 2, 2].into_iter().enumerate() {
                let values: Vec<_> = outputs
                    .iter()
                    .map(|o| o.variable(row).unwrap().unwrap())
                    .collect();
                check(&values, n);
            }
            let mut ctx = Context::columnar(p, &scopes, &columns, &bound, 0, &context);
            let mut frames = Vec::new();
            frames.resize_with(p.frames, Frame::<Word>::default);
            Executor::enter_dense(p, &mut frames[0], 2);
            Executor::execute_top(p, &mut frames, &mut ctx);
            check(&frames[0].outputs(p, 0), 2);
            check(&frames[0].outputs(p, 1), 3);
        }

        let fields = [("items", list)];
        let data = Column::new(Values::Struct {
            fields: &fields,
            len: 2,
        });
        let columns = Columns::new(2).column("cart..data", data);
        let mut region = Region::default();
        for source in ["xs.items[0].n", "xs.items", "xs"] {
            region.push(
                Term::text(source),
                vec![("xs".into(), Wire::Column("cart..data".into()))],
            );
        }
        runner.evaluate_columns_many(
            &region.observed().unwrap(),
            &context,
            &columns,
            &mut outputs,
            |_, _, _| panic!(),
        );
        for (row, n) in [2, 3].into_iter().enumerate() {
            let Variable::Array(item) = outputs[0].variable(row).unwrap().unwrap() else {
                panic!()
            };
            item.borrow_mut().push(json!(42).into());
            let want = json!([{"n": [n, 42]}]);
            assert_eq!(outputs[1].variable(row).unwrap().unwrap().to_value(), want);
            assert_eq!(
                outputs[2].variable(row).unwrap().unwrap().to_value()["items"],
                want
            );
        }
    }

    #[test]
    fn layered_item_reductions_and_selections_keep_per_item_winners() {
        use crate::lane::Binding;
        let spare = Decimal128::new(&[80, 90], 0);
        let fields = [
            ("n", Column::new(Values::I64(&[1, 3]))),
            ("n", Column::with_validity(Values::I64(&[2, 4]), &[1], 0)),
            (
                "keep",
                Column::new(Values::Bool {
                    bits: &[3],
                    offset: 0,
                }),
            ),
            (
                "keep",
                Column::with_validity(
                    Values::Bool {
                        bits: &[0],
                        offset: 0,
                    },
                    &[2],
                    0,
                ),
            ),
            ("spare", Column::new(Values::Decimal128(&spare))),
        ];
        let items = Column::new(Values::Struct {
            fields: &fields,
            len: 2,
        });
        let coded = Column::new(Values::Dict {
            keys: &[1, 0],
            values: (&items).into(),
        });
        let program = LaneProgram::compile_many(
            &[
                ("total", "sum(map(xs, #.n))"),
                ("selected", "sum(map(filter(xs, #.keep), #.n))"),
                ("mapped", "map(filter(xs, #.keep), #.n)"),
            ],
            false,
        )
        .unwrap();
        let scopes = [Scope::default()];
        let mut outputs = Vec::new();
        let mut runner = LaneRunner::new();
        for child in [&items, &coded, &items] {
            let list = Column::new(Values::List {
                offsets: &[0, 2],
                child: child.into(),
            });
            let columns = Columns::new(1).column("xs", list);
            let bind = |name: &str| {
                if name == "xs" {
                    Binding::Column(0)
                } else {
                    Binding::Row
                }
            };
            for plan in [
                &program,
                &program.specialize_bound(&columns, &bind).unwrap(),
                &program.specialize_columns(&columns).unwrap(),
            ] {
                runner.evaluate_columns_many(
                    plan,
                    &EvaluationContext::default(),
                    &columns,
                    &mut outputs,
                    |_, _, _| panic!(),
                );
                assert!(runner.scopes.is_empty() && spare.resolved.get().is_none());
                for (output, want) in outputs.iter().zip([json!(5), json!(2), json!([2])]) {
                    assert_eq!(output.variable(0).unwrap().unwrap().to_value(), want);
                }
                runner.evaluate_bound_into(
                    plan,
                    &EvaluationContext::default(),
                    &scopes,
                    &columns,
                    &bind,
                    None,
                    &mut outputs,
                    |_, _, _| panic!(),
                );
                for (output, want) in outputs.iter().zip([json!(5), json!(2), json!([2])]) {
                    assert_eq!(output.variable(0).unwrap().unwrap().to_value(), want);
                }
                assert!(spare.resolved.get().is_none());
            }
        }
        assert_eq!(items.variable(0).to_value()["spare"], 80);
        assert!(spare.resolved.get().is_some());
    }

    #[test]
    fn item_fields_and_fold_fallbacks_rebind_unique_and_missing_columns() {
        use crate::lane::{columns::MemberInput, Binding};
        let unused = Decimal128::new(&[33, 44], 0);
        let spare = ("other", Column::new(Values::Decimal128(&unused)));
        let keep = (
            "keep",
            Column::new(Values::Bool {
                bits: &[1],
                offset: 0,
            }),
        );
        let n = ("n", Column::new(Values::I64(&[3, 4])));
        let changed = ("n", Column::new(Values::I64(&[7, 8])));
        let first = [n, spare, keep];
        let second = [keep, spare, changed];
        let program = LaneProgram::compile_many(
            &[
                ("first", "xs[0].n"),
                ("all", "map(xs ?? [], #.n)"),
                ("sum", "sum(map(filter(xs, #.keep), #.n ?? 0))"),
            ],
            false,
        )
        .unwrap();
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        let keys = vec![0; crate::lane::LANES + 1];
        for (fields, want) in [
            (&first[..], json!([3, [3, 4], 3])),
            (&second[..], json!([7, [7, 8], 7])),
            (&second[..2], json!([null, [null, null], 0])),
            (&first[..], json!([3, [3, 4], 3])),
        ] {
            let child = Column::new(Values::Struct { fields, len: 2 });
            let list = Column::new(Values::List {
                offsets: &[0, 2],
                child: (&child).into(),
            });
            let columns = Columns::new(keys.len()).column(
                "xs",
                Column::new(Values::Dict {
                    keys: &keys,
                    values: (&list).into(),
                }),
            );
            for plan in [&program, &program.specialize_columns(&columns).unwrap()] {
                let p = plan.program();
                let bound = LaneRunner::bindings(p, &|_| Binding::Column(0));
                let mut members = Vec::new();
                p.bind_items(&columns, &bound, &[], &mut members);
                assert!(members.len() >= 4);
                assert!(members
                    .iter()
                    .all(|(_, m)| matches!(m, MemberInput::Field(_))));
                runner.evaluate_columns_many(
                    plan,
                    &EvaluationContext::default(),
                    &columns,
                    &mut outputs,
                    |_, _, _| panic!(),
                );
                for (slot, output) in outputs.iter().enumerate() {
                    for at in [0, keys.len() - 1] {
                        assert_eq!(output.variable(at).unwrap().unwrap().to_value(), want[slot]);
                    }
                }
                assert!(unused.resolved.get().is_none() && runner.scopes.is_empty());
            }
        }
    }

    #[test]
    fn successive_subscripts_do_not_materialize_intermediate_lists() {
        use crate::lane::{Binding, Op};
        let spare = Decimal128::new(&[70, 80, 90], 0);
        let skipped = Decimal128::new(&[10, 20, 30], 0);
        let fields = [
            ("v", Column::new(Values::I64(&[1, 2, 3]))),
            ("v", Column::with_validity(Values::I64(&[4, 5, 6]), &[1], 0)),
            (
                "v",
                Column::with_validity(Values::Decimal128(&skipped), &[4], 0),
            ),
            ("spare", Column::new(Values::Decimal128(&spare))),
        ];
        let items = Column::new(Values::Struct {
            fields: &fields,
            len: 3,
        });
        let coded = Column::new(Values::Dict {
            keys: &[1, 0, 2],
            values: (&items).into(),
        });
        let program = LaneProgram::compile_many(
            &[
                ("nested", "xs[0].children[1].v"),
                ("matrix", "ys[0][0].v"),
                ("missing", "ys[0][9].v"),
                ("guard", "gate ? xs[0].children[2].v : 7"),
            ],
            false,
        )
        .unwrap();
        assert!(program.program().steps.iter().any(|s| matches!(&s.op,
            Op::Indexed { path, at, .. } if path.len() == at + 4)));
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        let context = EvaluationContext::default();
        let scopes = [Scope::default(), Scope::default()];
        for (child, first, second) in [(&items, 4, 2), (&coded, 2, 4), (&items, 4, 2)] {
            let lists = Column::new(Values::List {
                offsets: &[0, 3],
                child: child.into(),
            });
            let selected = Column::new(Values::Dict {
                keys: &[0, -1],
                values: (&lists).into(),
            });
            let fields = [
                ("children", selected),
                ("spare", Column::new(Values::Decimal128(&spare))),
            ];
            let groups = Column::new(Values::Struct {
                fields: &fields,
                len: 2,
            });
            let offsets = &[0, 1, 2];
            let xs = Column::new(Values::List {
                offsets,
                child: (&groups).into(),
            });
            let ys = Column::new(Values::List {
                offsets,
                child: (&selected).into(),
            });
            let columns = Columns::new(2).column("xs", xs).column("ys", ys).column(
                "gate",
                Column::new(Values::Bool {
                    bits: &[0],
                    offset: 0,
                }),
            );
            let bind = |name: &str| columns.find(name).map_or(Binding::Absent, Binding::Column);
            let check = |out: &[crate::lane::Output], order: &[usize]| {
                for (at, row) in order.iter().enumerate() {
                    let expected = if *row == 0 {
                        json!([second, first, null, 7])
                    } else {
                        json!([null, null, null, 7])
                    };
                    for (slot, output) in out.iter().enumerate() {
                        assert_eq!(
                            output.variable(at).unwrap().unwrap().to_value(),
                            expected[slot]
                        );
                    }
                }
                assert!(spare.resolved.get().is_none() && skipped.resolved.get().is_none());
            };
            for plan in [&program, &program.specialize_columns(&columns).unwrap()] {
                runner.evaluate_columns_many(
                    plan,
                    &context,
                    &columns,
                    &mut outputs,
                    |_, _, _| panic!(),
                );
                check(&outputs, &[0, 1]);
                runner.evaluate_bound_into(
                    plan,
                    &context,
                    &scopes,
                    &columns,
                    &bind,
                    Some(&[1, 0, 0]),
                    &mut outputs,
                    |_, _, _| panic!(),
                );
                check(&outputs, &[1, 0, 0]);
            }
        }
        assert_eq!(items.variable(2).to_value(), json!({"v":30, "spare":90}));
        assert!(spare.resolved.get().is_some() && skipped.resolved.get().is_some());
    }

    #[test]
    fn nested_item_aliases_use_logical_positions_and_keep_dynamic_fetch_errors() {
        use crate::lane::Binding;
        let numbers = Column::new(Values::I64(&[5]));
        let values = Column::new(Values::List {
            offsets: &[0, 1],
            child: (&numbers).into(),
        });
        let fields = [("v", values), ("text", Column::new(Values::Strs(&["abc"])))];
        let item = Column::new(Values::Struct {
            fields: &fields,
            len: 1,
        });
        let coded = Column::new(Values::Dict {
            keys: &[0, 0],
            values: (&item).into(),
        });
        let lists = Column::new(Values::List {
            offsets: &[0, 2],
            child: (&coded).into(),
        });
        let xs = Column::new(Values::List {
            offsets: &[0, 1],
            child: (&lists).into(),
        });
        let columns = Columns::new(1)
            .column("xs", xs)
            .column("i", Column::new(Values::I64(&[-1])));
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        for entries in [
            [
                ("v", "xs[0][1].v"),
                ("all", "xs"),
                ("byte", "xs[0][0].text[1]"),
            ],
            [
                ("all", "xs"),
                ("v", "xs[0][1].v"),
                ("byte", "xs[0][0].text[1]"),
            ],
        ] {
            let program = LaneProgram::compile_many(&entries, false).unwrap();
            let pos = usize::from(entries[0].0 == "all");
            runner.evaluate_bound_into(
                &program,
                &context,
                &[Scope::default()],
                &columns,
                &|_| Binding::Column(0),
                Some(&[0, 0]),
                &mut outputs,
                |_, _, _| panic!(),
            );
            let Variable::Array(value) = outputs[pos].variable(0).unwrap().unwrap() else {
                panic!()
            };
            value.borrow_mut().push(json!(6).into());
            let whole = &outputs[1 - pos];
            let row = whole.variable(0).unwrap().unwrap().to_value();
            assert_eq!(row[0][0]["v"], json!([5]));
            assert_eq!(row[0][1]["v"], json!([5, 6]));
            assert_eq!(
                whole.variable(1).unwrap().unwrap().to_value()[0][1]["v"],
                json!([5])
            );
            assert_eq!(outputs[2].variable(0).unwrap().unwrap().to_value(), "b");
        }
        for (source, fault) in [
            ("xs[0][i].v", true),
            ("xs[1][i].v", false),
            ("(xs[1] ?? [])[i].v", true),
            ("i > 0 ? xs[0][i].v : null", false),
        ] {
            let p = LaneProgram::standard(source).unwrap();
            runner.evaluate_columns(&p, &context, &columns, |_, result| {
                assert_eq!(result.is_err(), fault, "{source}");
                if !fault {
                    assert_eq!(result.unwrap(), Variable::Null);
                }
            });
        }
    }

    #[test]
    fn opaque_member_index_keeps_its_guard_and_uses_the_original_numeric_fetch() {
        use crate::lane::{Binding, Region, Term, Wire};

        let amounts = Decimal128::new(&[5, 6, 7], 0);
        let unrelated = Decimal128::new(&[44, 55], 0);
        let payload = Column::new(Values::Decimal128(&amounts));
        let n = Column::new(Values::List {
            offsets: &[0, 2, 3],
            child: (&payload).into(),
        });
        let fields = [
            ("n", n),
            ("spare", Column::new(Values::Decimal128(&unrelated))),
        ];
        let data = Column::new(Values::Struct {
            fields: &fields,
            len: 2,
        });
        let columns = Columns::new(2)
            .column("cart..data", data)
            .column(
                "gate",
                Column::new(Values::Bool {
                    bits: &[1],
                    offset: 0,
                }),
            )
            .column("index", Column::new(Values::I64(&[1, -1])));
        let mut region = Region::default();
        for source in ["gate ? xs.n[index] : 77", "gate ? xs.n[0] : 88"] {
            region.push(
                Term::text(source),
                vec![("xs".into(), Wire::Column("cart..data".into()))],
            );
        }
        let program = region.observed().unwrap();
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        let scopes = [Scope::new(Variable::Null), Scope::new(Variable::Null)];
        let bind = |key: &str| {
            columns
                .find(key)
                .map(Binding::Column)
                .unwrap_or(Binding::Absent)
        };
        let inactive = Columns::new(2)
            .column("cart..data", data)
            .column("cart..data", Column::with_validity(data.values, &[1], 0))
            .column(
                "gate",
                Column::new(Values::Bool {
                    bits: &[0],
                    offset: 0,
                }),
            )
            .column("index", Column::new(Values::I64(&[-1, -1])));
        for plan in [&program, &program.specialize_columns(&inactive).unwrap()] {
            runner.evaluate_columns_many(
                plan,
                &context,
                &inactive,
                &mut outputs,
                |_, _, _| panic!(),
            );
            assert!(runner.scopes.is_empty());
            assert_eq!(outputs[0].variable(0).unwrap().unwrap().to_value(), 77);
            assert_eq!(outputs[1].variable(1).unwrap().unwrap().to_value(), 88);
            assert!(amounts.resolved.get().is_none() && unrelated.resolved.get().is_none());
        }
        runner.evaluate_bound_into(
            &program,
            &context,
            &scopes,
            &columns,
            &bind,
            Some(&[1, 1]),
            &mut outputs,
            |_, _, _| panic!(),
        );
        assert_eq!(outputs[0].variable(0).unwrap().unwrap().to_value(), 77);
        assert_eq!(outputs[1].variable(1).unwrap().unwrap().to_value(), 88);
        assert!(amounts.resolved.get().is_none() && unrelated.resolved.get().is_none());
        for plan in [
            &program,
            &program.specialize_bound(&columns, &bind).unwrap(),
        ] {
            runner.evaluate_columns_many(
                plan,
                &context,
                &columns,
                &mut outputs,
                |_, _, _| panic!(),
            );
            assert_eq!(outputs[0].variable(0).unwrap().unwrap().to_value(), 6);
            assert_eq!(outputs[1].variable(0).unwrap().unwrap().to_value(), 5);
            assert_eq!(outputs[0].variable(1).unwrap().unwrap().to_value(), 77);
            assert!(amounts.resolved.get().is_some() && unrelated.resolved.get().is_none());
        }
    }

    #[test]
    fn opaque_member_lengths_preserve_dynamic_values_and_strict_faults() {
        use crate::lane::{Dictionary, Region, Term, Wire};

        let spare = Decimal128::new(&[98, 99], 0);
        let objects = [json!({"n":"abc"}), json!({"n":[1,2]})].map(Variable::from);
        let fields = [
            (
                "inner",
                Column::new(Values::Dict {
                    keys: &[1, 0, -1],
                    values: Dictionary::Any(&objects),
                }),
            ),
            ("spare", Column::new(Values::Decimal128(&spare))),
        ];
        let columns = Columns::new(3).column(
            "cart..data",
            Column::new(Values::Struct {
                fields: &fields,
                len: 3,
            }),
        );
        let mut region = Region::default();
        for source in ["len(xs.inner.n)", "len(xs.inner.n ?? [])", "xs.inner.n"] {
            region.push(
                Term::text(source),
                vec![("xs".into(), Wire::Column("cart..data".into()))],
            );
        }
        let program = region.commits().unwrap();
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        for plan in [&program, &program.specialize_columns(&columns).unwrap()] {
            let mut failures = Vec::new();
            runner.evaluate_columns_many(
                plan,
                &EvaluationContext::default(),
                &columns,
                &mut outputs,
                |row, stage, _| failures.push((row, stage)),
            );
            assert_eq!(failures, [(2, 0)]);
            for (row, value) in [json!([1, 2]), json!("abc"), json!(null)]
                .iter()
                .enumerate()
            {
                assert_eq!(
                    outputs[1].variable(row).unwrap().unwrap().to_value(),
                    [2, 3, 0][row]
                );
                assert_eq!(
                    outputs[2].variable(row).unwrap().unwrap().to_value(),
                    *value
                );
            }
            assert!(runner.scopes.is_empty() && spare.resolved.get().is_none());
        }
    }

    #[test]
    fn qualified_wires_project_rows_without_reading_length_only_siblings() {
        use crate::lane::{Binding, Op, Region, Term, Wire};

        let mut region = Region::default();
        for (source, alias, path) in [
            ("map(xs ?? [], # + 1)", "xs", "cart.n"),
            ("s", "s", "cart.n[]"),
            ("xs[0]", "xs", "cart.n"),
            ("map([1], map(xs ?? [], # + 1))", "xs", "cart.n"),
            ("len(cost ?? [])", "cost", "cart.cost"),
        ] {
            region.push(
                Term::text(source),
                vec![(alias.into(), Wire::Column(path.into()))],
            );
        }
        let region = region.observed().unwrap();
        assert!(region.observes_local("cart"));
        assert!(!region.observes_local("cart.n"));
        assert!(region
            .program()
            .steps
            .iter()
            .any(|step| matches!(step.op, Op::Indexed { .. })));
        let amounts = Decimal128::new(&[70, 80, 90], 0);
        let deferred = Column::new(Values::Decimal128(&amounts));
        let cost = Column::new(Values::List {
            offsets: &[0, 1, 3],
            child: (&deferred).into(),
        });
        let ints = Column::new(Values::I64(&[5, 8, 3]));
        let n = Column::new(Values::List {
            offsets: &[0, 2, 3],
            child: (&ints).into(),
        });
        let literal = Column::new(Values::Strs(&["A", "B"]));
        let fields = [
            ("n", n),
            ("n[]", literal),
            ("cost", cost),
            ("unused", deferred),
        ];
        let cart = Column::new(Values::Struct {
            fields: &fields,
            len: 2,
        });
        let coded = Column::new(Values::Dict {
            keys: &[1, 0],
            values: (&cart).into(),
        });
        let flat = Columns::new(2)
            .column("cart.n", n)
            .column("cart.n[]", literal)
            .column("cart.cost", cost);
        let raw = Columns::new(2).column("cart", cart);
        let dict = Columns::new(2).column("cart", coded);
        let masked = Columns::new(2).column("cart", Column::with_validity(cart.values, &[1], 0));
        let extra = Column::new(Values::I64(&[9]));
        let mixed = raw.over().column(
            "cart.n",
            Column::with_validity(
                Values::List {
                    offsets: &[0, 0, 1],
                    child: (&extra).into(),
                },
                &[2],
                0,
            ),
        );
        let expected = [
            json!([[6, 9], "A", 5, [[6, 9]], 1]),
            json!([[4], "B", 3, [[4]], 2]),
            json!([[10], "B", 9, [[10]], 2]),
            json!([[], null, null, [[]], 0]),
        ];
        let mut runner = LaneRunner::new();
        let context = EvaluationContext::default();
        let mut outputs = Vec::new();
        for (columns, order) in [
            (&flat, [0, 1]),
            (&raw, [0, 1]),
            (&dict, [1, 0]),
            (&mixed, [0, 2]),
            (&masked, [0, 3]),
        ] {
            let direct = matches!(columns.bind("cart.n"), Binding::Column(_));
            for plan in [&region, &region.specialize_columns(columns).unwrap()] {
                let p = plan.program();
                let cost = p
                    .read_sites()
                    .position(|key| key == Some("cart.cost"))
                    .unwrap();
                assert!(p.length_site(cost));
                runner.evaluate_columns_many(
                    plan,
                    &context,
                    columns,
                    &mut outputs,
                    |_, _, _| panic!(),
                );
                assert_eq!(outputs.len(), 5);
                for (row, index) in order.into_iter().enumerate() {
                    for (slot, output) in outputs.iter().enumerate() {
                        assert_eq!(
                            output.variable(row).unwrap().unwrap().to_value(),
                            expected[index][slot]
                        );
                    }
                }
                assert_eq!(runner.scopes.len(), if direct { 0 } else { 2 });
                for scope in &runner.scopes {
                    assert!(scope.base().dot("cart.cost").is_none());
                    assert!(scope.base().dot("cart.unused").is_none());
                }
                assert!(amounts.resolved.get().is_none());
            }
        }
        assert_eq!(raw.row(0).to_value()["cart"]["unused"], 70);
        assert!(amounts.resolved.get().is_some());
    }

    #[test]
    fn guarded_lists_keep_embedded_brackets_and_count_only_real_item_steps() {
        use crate::lane::{Op, Program};

        fn body(p: &Program) -> &Program {
            p.steps
                .iter()
                .find_map(|step| match &step.op {
                    Op::Closure(c) => Some(&c.body),
                    _ => None,
                })
                .unwrap()
        }

        let amounts = Decimal128::new(&[99], 0);
        let items = Column::new(Values::I64(&[3, 7]));
        let list = Column::new(Values::List {
            offsets: &[0, 2],
            child: (&items).into(),
        });
        let grid = Column::new(Values::List {
            offsets: &[0, 1],
            child: (&list).into(),
        });
        let fields = [
            ("n", Column::new(Values::Decimal128(&amounts))),
            ("n[]usd", grid),
            ("n[]", grid),
        ];
        let cart = Column::new(Values::Struct {
            fields: &fields,
            len: 1,
        });
        let columns = Columns::new(1).column("cart", cart);
        let samples = [Scope::new(
            json!({"cart": {"n[]usd": [[3, 7]], "n[]": [[3, 7]]}}).into(),
        )];
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        for (expr, expected) in [
            ("map(cart['n[]usd'] ?? [], map(#, # + 1))", Kind::Num),
            ("map(cart['n[]'] ?? [], map(#, # + 1))", Kind::Dyn),
        ] {
            let source = LaneProgram::standard(expr).unwrap();
            if expected == Kind::Dyn {
                assert!(source.program().keys.is_empty());
            } else {
                assert_eq!(
                    source.program().keys.as_slice(),
                    &["cart.n[]usd[]", "cart.n[]usd[][]"]
                );
            }
            for plan in [
                source.specialize_columns(&columns).unwrap(),
                source.specialize(&samples).unwrap(),
            ] {
                let inner = body(body(plan.program()));
                assert_eq!(inner.kinds[inner.element.unwrap() as usize], expected);
                runner.evaluate_columns(&plan, &context, &columns, |_, result| {
                    assert_eq!(result.unwrap().to_value(), json!([[4, 8]]));
                });
                assert!(amounts.resolved.get().is_none());
            }
        }
    }

    #[test]
    fn lengths_skip_layered_items_including_guards_dictionaries_and_nested_sites() {
        use crate::lane::{Binding, Output};

        // Even a single decoded item initializes this foreign buffer.
        let amounts = Decimal128::new(&[90, 80, 70], 0);
        let fields = [
            ("v", Column::new(Values::Decimal128(&amounts))),
            ("v", Column::new(Values::I64(&[1, 2, 3]))),
        ];
        let items = Column::with_validity(
            Values::Struct {
                fields: &fields,
                len: 3,
            },
            &[0b101],
            0,
        );
        let list = Column::with_validity(
            Values::List {
                offsets: &[0, 2, 2, 3, 8],
                child: (&items).into(),
            },
            &[0b1011],
            0,
        );
        // The outer parent, dictionary key and referenced list have
        // independent validity. The final span exceeds the child length.
        let coded = Column::with_validity(
            Values::Dict {
                keys: &[3, 0, -1, 2, 0, 1],
                values: (&list).into(),
            },
            &[0b10_1111],
            0,
        );
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let mut out = Output::default();
        let strict = LaneProgram::standard("len(xs)").unwrap();
        let guarded = LaneProgram::standard("len(xs ?? [])").unwrap();
        let nested = LaneProgram::standard("map([1, 2], # + len(xs ?? []))").unwrap();
        for (column, expected) in [
            (list, &[Some(2), Some(0), None, Some(5)][..]),
            (coded, &[Some(5), Some(2), None, None, None, Some(0)][..]),
        ] {
            let columns = Columns::new(expected.len()).column("xs", column);
            for (source, guard, mapped) in [
                (&strict, false, false),
                (&guarded, true, false),
                (&nested, true, true),
            ] {
                let p = source.program();
                let site = p.read_sites().position(|key| key == Some("xs")).unwrap();
                assert!(p.length_site(site));
                assert_eq!(
                    columns.bind_input("xs", p.length_site(site)),
                    Binding::Column(0)
                );
                for program in [source, &source.specialize_columns(&columns).unwrap()] {
                    runner.evaluate_columns_into(program, &context, &columns, &mut out);
                    assert!(runner.scopes.is_empty());
                    for (i, &n) in expected.iter().enumerate() {
                        let result = out.variable(i).unwrap();
                        if !guard && n.is_none() {
                            assert!(result.is_err());
                            continue;
                        }
                        let n = n.unwrap_or(0);
                        let want = if mapped {
                            json!([1 + n, 2 + n])
                        } else {
                            json!(n)
                        };
                        assert_eq!(result.unwrap().to_value(), want);
                    }
                    assert!(amounts.resolved.get().is_none());
                }
            }
        }

        let columns = Columns::new(6)
            .column("xs", coded)
            .column("n", Column::new(Values::I64(&[1; 6])))
            .column("n", Column::with_validity(Values::I64(&[2; 6]), &[1], 0));
        let mixed = LaneProgram::standard("n + len(xs ?? [])").unwrap();
        runner.evaluate_columns(&mixed, &context, &columns, |row, value| {
            assert_eq!(value.unwrap().to_value(), [7, 3, 1, 1, 1, 1][row]);
        });
        assert!(runner.scopes.iter().all(|s| s.base().dot("xs").is_none()));
        assert!(amounts.resolved.get().is_none());

        let siblings = Columns::new(6)
            .column("cart.xs", coded)
            .column("cart.n", Column::new(Values::I64(&[1; 6])))
            .column(
                "cart.n",
                Column::with_validity(Values::I64(&[2; 6]), &[1], 0),
            );
        let mixed = LaneProgram::standard("cart.n + len(cart.xs ?? [])").unwrap();
        for program in [&mixed, &mixed.specialize_columns(&siblings).unwrap()] {
            runner.evaluate_columns(program, &context, &siblings, |row, value| {
                assert_eq!(value.unwrap().to_value(), [7, 3, 1, 1, 1, 1][row]);
            });
            assert!(runner
                .scopes
                .iter()
                .all(|s| s.base().dot("cart.xs").is_none()));
            assert!(amounts.resolved.get().is_none());
        }

        // A value use of the same root must still read its winning field.
        let both = LaneProgram::compile_many(&[("length", "len(xs)"), ("first", "xs[0].v")], false)
            .unwrap();
        let mut outputs = Vec::new();
        let one = Columns::new(1).column("xs", list);
        runner.evaluate_columns_many(&both, &context, &one, &mut outputs, |_, _, _| panic!());
        assert_eq!(
            outputs[0].variable(0).unwrap().unwrap().to_value(),
            json!(2)
        );
        assert_eq!(
            outputs[1].variable(0).unwrap().unwrap().to_value(),
            json!(1)
        );
        assert!(amounts.resolved.get().is_none());
        assert_eq!(one.row(0).to_value()["xs"][0]["v"], 1);
        assert!(amounts.resolved.get().is_some());
    }

    #[test]
    fn nested_row_paths_skip_independent_branches_but_whole_receivers_keep_them() {
        use crate::lane::Op;

        let amounts = Decimal128::new(&[7, 8, 9], 0);
        let payload = Column::new(Values::Decimal128(&amounts));
        let hidden = Column::with_validity(
            Values::List {
                offsets: &[0, 2, 3],
                child: (&payload).into(),
            },
            &[1],
            0,
        );
        let fields = [
            ("v", Column::new(Values::I64(&[0, 0, 0]))),
            ("v", Column::new(Values::I64(&[1, 2, 3]))),
        ];
        let items = Column::new(Values::Struct {
            fields: &fields,
            len: 3,
        });
        let prices = Column::new(Values::List {
            offsets: &[0, 2, 3],
            child: (&items).into(),
        });
        let small = Column::new(Values::I64(&[10, 20]));
        let columns = Columns::new(2)
            .column("cart.offers.active.xs", hidden)
            .column("cart.offers.active.prices", prices)
            .column("cart.offers.active.n", small)
            .column(
                "cart.offers.active.n",
                Column::with_validity(Values::I64(&[11, 21]), &[1], 0),
            )
            .column("cart.offers.active.next", hidden)
            .column("cart.offers.other.xs", hidden)
            .column("cart.offers.other.n", small)
            .column("cart.offers.other.n", small);
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let fold = LaneProgram::standard(
            "sum(map(cart.offers.active.prices, #.v)) + len(cart.offers.active.xs ?? [])",
        )
        .unwrap();
        assert!(fold
            .program()
            .steps
            .iter()
            .any(|step| matches!(&step.op, Op::Fold(_))));
        let nested = LaneProgram::standard(
            "map([1, 2], # + cart.offers.active.n + cart.offers.other.n + len(cart.offers.active.xs ?? []))",
        ).unwrap();
        for (source, want) in [
            (&fold, [json!(5), json!(3)]),
            (&nested, [json!([24, 25]), json!([41, 42])]),
        ] {
            for program in [source, &source.specialize_columns(&columns).unwrap()] {
                runner.evaluate_columns(program, &context, &columns, |i, result| {
                    assert_eq!(result.unwrap().to_value(), want[i]);
                });
                assert!(amounts.resolved.get().is_none());
            }
        }

        // Observing this record requires every live field in insertion
        // order, including xs, but still does not demand its sibling.
        let keys = LaneProgram::standard("keys(cart.offers.active)").unwrap();
        runner.evaluate_columns(&keys, &context, &columns, |i, result| {
            let want = [json!(["xs", "prices", "n", "next"]), json!(["prices", "n"])];
            assert_eq!(result.unwrap().to_value(), want[i]);
        });
        assert!(runner
            .scopes
            .iter()
            .all(|s| s.base().dot("cart.offers.other").is_none()));
        assert!(amounts.resolved.get().is_some());
    }

    #[test]
    fn struct_siblings_and_dictionary_lengths_share_a_narrow_path() {
        let amounts = Decimal128::new(&[7, 8, 9], 0);
        let payload = Column::new(Values::Decimal128(&amounts));
        let xs = Column::new(Values::List {
            offsets: &[0, 2, 2, 3],
            child: (&payload).into(),
        });
        let ys = Column::new(Values::List {
            offsets: &[0, 1, 1, 3],
            child: (&payload).into(),
        });
        let n = Column::new(Values::I64(&[7, 8, 9]));
        let fields = [("n", n), ("xs", xs), ("ys", ys)];
        let cart = Column::new(Values::Struct {
            fields: &fields,
            len: 3,
        });
        let coded = Column::with_validity(
            Values::Dict {
                keys: &[2, 0, 1, -1, 0],
                values: (&cart).into(),
            },
            &[0b01111],
            0,
        );
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let mixed = LaneProgram::standard("(cart.n ?? 10) + len(cart.xs ?? [])").unwrap();
        for (column, want) in [(cart, &[9, 8, 10][..]), (coded, &[10, 9, 8, 10, 10][..])] {
            let columns = Columns::new(want.len()).column("cart", column);
            for program in [&mixed, &mixed.specialize_columns(&columns).unwrap()] {
                runner.evaluate_columns(program, &context, &columns, |row, result| {
                    assert_eq!(result.unwrap().to_value(), want[row]);
                });
                assert!(runner
                    .scopes
                    .iter()
                    .all(|s| s.base().dot("cart.xs").is_none()));
                assert!(amounts.resolved.get().is_none());
            }
        }

        // The second xs is invisible on 0, replaces the first with a
        // one-item list on 1, and writes an explicit null on 2.
        let later = Column::with_validity(
            Values::Dict {
                keys: &[2, 0, -1],
                values: (&ys).into(),
            },
            &[0b110],
            0,
        );
        let inner = [("xs", xs), ("n", n), ("xs", later), ("ys", ys)];
        let nested = Column::new(Values::Struct {
            fields: &inner,
            len: 3,
        });
        let selection = Column::new(Values::Dict {
            keys: &[1, 2, 0, 0],
            values: (&nested).into(),
        });
        let outer = [("box", selection)];
        let parent = Column::with_validity(
            Values::Struct {
                fields: &outer,
                len: 4,
            },
            &[7],
            0,
        );
        let columns = Columns::new(4).column("cart", parent);
        let lengths = LaneProgram::standard(
            "map([1, 2], # + len(cart.box.xs ?? []) + len(cart.box.ys ?? []))",
        )
        .unwrap();
        let want = [json!([2, 3]), json!([3, 4]), json!([4, 5]), json!([1, 2])];
        runner.evaluate_columns(&lengths, &context, &columns, |i, value| {
            assert_eq!(value.unwrap().to_value(), want[i]);
        });
        assert!(runner.scopes.is_empty());
        let strict = LaneProgram::standard("len(cart.box.xs)").unwrap();
        runner.evaluate_columns(&strict, &context, &columns, |i, result| match i {
            0 => assert_eq!(result.unwrap().to_value(), 1),
            2 => assert_eq!(result.unwrap().to_value(), 2),
            _ => assert!(result.is_err()),
        });
        assert!(amounts.resolved.get().is_none());

        // A competing path must see each live overlay in input order.
        let over = columns.over().column(
            "cart.box.xs",
            Column::with_validity(
                Values::List {
                    offsets: &[0, 0, 3, 3, 3],
                    child: (&payload).into(),
                },
                &[2],
                0,
            ),
        );
        let guarded = LaneProgram::standard("len(cart.box.xs ?? [])").unwrap();
        runner.evaluate_columns(&guarded, &context, &over, |i, result| {
            assert_eq!(result.unwrap().to_value(), [1, 3, 2, 0][i]);
        });
        assert!(amounts.resolved.get().is_some());
    }

    #[test]
    fn exposing_a_hidden_value_never_reads_a_placeholder() {
        let days = Temporal::date32(&[0, 1]);
        let amounts = Decimal128::new(&[3, 1i128 << 70], 0);
        let dates = Values::Temporal(&days);
        let numbers = Values::Decimal128(&amounts);
        let masked = Columns::new(2)
            .column("d", Column::with_validity(dates, &[1], 0))
            .column("n", Column::with_validity(numbers, &[1], 0));
        assert_eq!(masked.row(1).to_value(), json!({}));
        assert_eq!(Column::new(dates).resolved().text(1), Some("1970-01-02"));
        assert_eq!(
            Column::new(numbers).resolved().number(1),
            Decimal::try_from_i128_with_scale(1i128 << 70, 0).ok()
        );
        assert_eq!(masked.row(1).to_value(), json!({}));

        for scale in [-39, i8::MIN] {
            let amounts = Decimal128::new(&[0, 1, -1, 0], scale);
            let values = Values::Decimal128(&amounts);
            let partial = Column::with_validity(values, &[0b0110], 1).resolved();
            let visible = Column::new(values).resolved();
            assert_eq!(partial.variable(0), Variable::Number(Decimal::ZERO));
            assert_eq!(visible.variable(3), Variable::Number(Decimal::ZERO));
            assert_eq!(partial.validity.unwrap().0, &[1]);
            assert_eq!(visible.validity.unwrap().0, &[9]);
        }
    }

    #[test]
    fn repeated_masks_share_only_the_effective_intersection() {
        const N: usize = 131;
        let mut days = [0i32; N];
        let mut amounts = [1i128; N];
        for row in [2, 63, 64, 130] {
            days[row] = i32::MAX;
            amounts[row] = i128::MAX;
        }
        let temporal = Temporal::date32(&days);
        let decimal = Decimal128::new(&amounts, 0);
        let present = |i| !matches!(i, 2 | 63 | 64 | 130);
        let a = Bits::of(N + 9, |i| i >= 9 && (i - 9) % 3 != 0);
        let b = Bits::of(N + 63, |i| i >= 63 && (i - 63) % 3 == 0);
        let equivalent = Bits::of(N + 2, |i| i >= 2 && (i - 2) % 3 != 0 && i - 2 != 64);
        let already = Bits::of(N + 7, |i| i >= 7 && present(i - 7));
        for source in [Values::Temporal(&temporal), Values::Decimal128(&decimal)] {
            let first = Column::with_validity(source, &a, 9);
            let early = first.resolved_validity().unwrap();
            let held = first.resolved();
            let other = Column::with_validity(source, &b, 63).resolved();
            let unmasked = Column::new(source).resolved();
            let again = Column::with_validity(source, &equivalent, 2).resolved();
            assert!(std::ptr::eq(early.0, held.validity.unwrap().0));
            assert!(std::ptr::eq(early.0, again.validity.unwrap().0));
            let borrowed = Column::with_validity(source, &already, 7).resolved();
            let (bits, offset) = borrowed.validity.unwrap();
            assert!(std::ptr::eq(bits, already.as_slice()));
            assert_eq!(offset, 7);
            for row in 0..N {
                assert_eq!(held.valid(row), present(row) && row % 3 != 0);
                assert_eq!(held.variable(row), first.variable(row));
                assert_eq!(held.variable(row), again.variable(row));
                assert_eq!(other.valid(row), present(row) && row % 3 == 0);
                assert_eq!(unmasked.valid(row), present(row));
            }
        }
    }

    #[test]
    fn scalar_reads_through_dicts_and_structs_do_not_intern_whole_masks() {
        let days = Temporal::date32(&[0, i32::MAX, 1]);
        let amounts = Decimal128::new(&[0, i128::MAX, 7], 0);
        let floats = Float64::new(&[0.0, f64::NAN, 1e16]);
        let fields = [
            (
                "d",
                Column::with_validity(Values::Temporal(&days), &[12], 1),
            ),
            (
                "n",
                Column::with_validity(Values::Decimal128(&amounts), &[12], 1),
            ),
            (
                "f",
                Column::with_validity(Values::Float64(&floats), &[12], 1),
            ),
        ];
        let child = Column::new(Values::Struct {
            fields: &fields,
            len: 3,
        });
        let coded = Column::new(Values::Dict {
            keys: &[2, 1, 0, 1],
            values: (&child).into(),
        });
        let cols = Columns::new(4).deferred("item", coded);
        for (name, column) in fields {
            let _ = column.kind();
            let _ = child.field(name);
        }
        assert!(days.resolved.get().is_none());
        assert!(amounts.resolved.get().is_none());
        assert!(floats.short.get().is_none());
        for _ in 0..2 {
            assert_eq!(
                cols.row(0).to_value(),
                json!({"item":{"d":"1970-01-02","n":7,"f":10000000000000000i64}})
            );
            assert_eq!(cols.row(1).to_value(), json!({"item":{"f":null}}));
            assert_eq!(cols.row(2).to_value(), json!({"item":{}}));
        }
        for resolved in [
            days.resolved.get().unwrap(),
            amounts.resolved.get().unwrap(),
        ] {
            assert!(resolved.valid.as_ref().unwrap().combined.get().is_none());
        }
    }

    #[test]
    fn float_views_choose_only_representations_covering_their_live_slots() {
        let numbers = [
            1.5,
            f64::NAN,
            1e16,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::from_bits(1),
            f64::MAX,
            f64::MIN,
            -0.0,
        ];
        for reverse in [false, true] {
            let floats = Float64::new(&numbers);
            let source = Values::Float64(&floats);
            let mut views = [
                Column::with_validity(source, &[2], 1),
                Column::with_validity(source, &[0b101 << 13], 13),
                Column::new(source),
            ];
            if reverse {
                views.reverse();
            }
            let mut resolved = views.map(|column| column.resolved());
            for (column, bound) in views.iter().zip(&resolved) {
                let reference = Column {
                    values: Values::F64(&numbers),
                    validity: column.validity,
                };
                for i in 0..numbers.len() {
                    assert_eq!(column.valid(i), reference.valid(i));
                    assert_eq!(bound.valid(i), reference.valid(i));
                    assert_eq!(column.variable(i), reference.variable(i));
                    assert_eq!(bound.variable(i), reference.variable(i));
                    assert_eq!(column.null(i), reference.null(i));
                }
            }
            if reverse {
                resolved.reverse();
            }
            assert!(matches!(resolved[0].values, Values::Scaled { .. }));
            assert!(matches!(resolved[1].values, Values::Dec(_)));
            assert!(matches!(resolved[2].values, Values::F64(_)));
        }
    }

    #[test]
    fn lane_reuses_one_program_across_deferred_and_bound_views() {
        const N: usize = 67;
        let vals: Vec<_> = (0..N).map(|i| [0, 1, i32::MAX][i % 3]).collect();
        let mask = Bits::of(N + 61, |i| i >= 61 && (i - 61) % 4 != 1);
        let context = EvaluationContext::default();
        let program = LaneProgram::standard("a == '' or b == '1970-01-02'").unwrap();
        let mut runner = LaneRunner::new();
        for reverse in [false, true] {
            let date = Temporal::date32(&vals);
            let source = Values::Temporal(&date);
            let mut pair = [
                Column::with_validity(source, &mask, 61),
                Column::new(source),
            ];
            if reverse {
                pair.reverse();
            }
            for deferred in [true, false, true] {
                let [a, b] = pair;
                let cols = if deferred {
                    Columns::new(N).deferred("a", a).deferred("b", b)
                } else {
                    Columns::new(N).column("a", a).column("b", b)
                };
                let mut seen = 0;
                runner.evaluate_columns(&program, &context, &cols, |row, actual| {
                    let expected = row % 3 == 1 && (b.validity.is_none() || row % 4 != 1);
                    assert_eq!(actual.unwrap(), Variable::Bool(expected), "row {row}");
                    seen += 1;
                });
                assert_eq!(seen, N);
                pair.reverse();
            }
        }
    }
}
