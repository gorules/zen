use crate::vm::date::utc_now;
use chrono::{DateTime, Datelike, SecondsFormat, Utc};
use fastrand::Rng;
use std::cell::{Cell, RefCell};
use thiserror::Error;

pub use crate::vm::date::system_timezone;
pub use chrono_tz::Tz as Timezone;
pub type Instant = DateTime<Utc>;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum InvalidOption {
    #[error("invalid now '{0}', expected an RFC 3339 instant with an offset")]
    Now(String),
    #[error("invalid now {0}, expected milliseconds within the years 0 to 9999")]
    Millis(i64),
    #[error("invalid timezone '{0}', expected an IANA name")]
    Timezone(String),
}

pub fn parse_instant(text: &str) -> Result<Instant, InvalidOption> {
    DateTime::parse_from_rfc3339(text)
        .map(|at| at.to_utc())
        .map_err(|_| InvalidOption::Now(text.into()))
}

pub fn instant_from_millis(ms: i64) -> Result<Instant, InvalidOption> {
    DateTime::from_timestamp_millis(ms)
        .filter(|at| (0..=9999).contains(&at.year()))
        .ok_or(InvalidOption::Millis(ms))
}

pub fn parse_timezone(name: &str) -> Result<Timezone, InvalidOption> {
    name.parse()
        .map_err(|_| InvalidOption::Timezone(name.into()))
}

#[derive(Debug, Default, Clone, Copy)]
pub struct RuntimeOptions {
    pub now: Option<Instant>,
    pub timezone: Option<Timezone>,
    pub seed: Option<u64>,
}

#[derive(Debug)]
pub struct EvaluationContext {
    pub now: Instant,
    pub timezone: Timezone,
    pub options: RuntimeOptions,
    row: Cell<usize>,
    streams: RefCell<Vec<Rng>>,
}

impl RuntimeOptions {
    /// With a seed of its own if none is given, so that the draws can be repeated.
    pub fn seeded(self) -> Self {
        let seed = self.seed.or_else(|| Some(fastrand::u64(..)));
        Self { seed, ..self }
    }
    pub fn start(self) -> EvaluationContext {
        EvaluationContext {
            now: self.now.unwrap_or_else(utc_now),
            timezone: self.timezone.unwrap_or_else(system_timezone),
            options: self,
            row: Cell::default(),
            streams: RefCell::default(),
        }
    }
}

impl EvaluationContext {
    /// Now in the text form `parse_instant` reads.
    pub fn at(&self) -> String {
        self.now.to_rfc3339_opts(SecondsFormat::AutoSi, true)
    }
    pub fn enter(&self, row: usize) {
        self.row.set(row)
    }
    pub fn row(&self) -> usize {
        self.row.get()
    }
    pub fn draw<T>(&self, take: impl FnOnce(&mut Rng) -> T) -> Option<T> {
        let seed = self.options.seed?;
        let row = self.row();
        let mut streams = self.streams.borrow_mut();
        for i in streams.len()..=row {
            let mut scramble = Rng::with_seed(seed.wrapping_add(i as u64));
            streams.push(scramble.fork())
        }
        Some(take(&mut streams[row]))
    }
}
