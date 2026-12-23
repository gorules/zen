use crate::vm::date::utc_now;
use chrono::{DateTime, Utc};
use fastrand::Rng;
use std::cell::{Cell, RefCell};

pub use crate::vm::date::system_timezone;
pub use chrono_tz::Tz as Timezone;
pub type Instant = DateTime<Utc>;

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
