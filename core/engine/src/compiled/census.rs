use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

pub(crate) struct Census;

#[derive(Default, Clone, Copy)]
pub(crate) struct Tally {
    pub calls: u64,
    pub rows: u64,
    pub ns: u128,
}

impl Census {
    thread_local! {
        static PATH: Cell<&'static str> = const { Cell::new("") };
        static STARTS: RefCell<Vec<Instant>> = const { RefCell::new(Vec::new()) };
    }

    pub fn begin() {
        if Self::on() {
            Self::STARTS.with_borrow_mut(|starts| starts.push(Instant::now()));
        }
    }

    pub fn elapsed() -> u128 {
        Self::STARTS
            .with_borrow_mut(|starts| starts.pop().map_or(0, |start| start.elapsed().as_nanos()))
    }

    pub fn on() -> bool {
        crate::compiled::switches::SWITCHES.census()
    }

    fn table() -> &'static Mutex<BTreeMap<String, Tally>> {
        static TABLE: OnceLock<Mutex<BTreeMap<String, Tally>>> = OnceLock::new();
        TABLE.get_or_init(|| Mutex::new(BTreeMap::new()))
    }

    pub fn mark(path: &'static str) {
        if Self::on() {
            Self::PATH.with(|p| p.set(path));
        }
    }

    pub fn path() -> &'static str {
        Self::PATH.with(|p| p.replace(""))
    }

    pub fn record(key: String, rows: usize, ns: u128) {
        if let Ok(mut table) = Self::table().lock() {
            let tally = table.entry(key).or_default();
            tally.calls += 1;
            tally.rows += rows as u64;
            tally.ns += ns;
        }
    }

    pub fn take() -> Vec<(String, u64, u64, u128)> {
        match Self::table().lock() {
            Ok(mut table) => std::mem::take(&mut *table)
                .into_iter()
                .map(|(k, t)| (k, t.calls, t.rows, t.ns))
                .collect(),
            Err(_) => Vec::new(),
        }
    }
}

use super::diagnostics::Movement;

impl Census {
    fn volumes() -> &'static Mutex<BTreeMap<&'static str, Movement>> {
        static VOLUMES: OnceLock<Mutex<BTreeMap<&'static str, Movement>>> = OnceLock::new();
        VOLUMES.get_or_init(|| Mutex::new(BTreeMap::new()))
    }

    #[inline]
    pub fn movement(operation: &'static str, rows: usize, bytes: usize) {
        if Self::on() {
            Self::accumulate(operation, rows, bytes);
        }
    }

    #[inline]
    pub fn domain(operation: &'static str, rows: usize, width: usize) {
        Self::movement(operation, rows, rows.saturating_mul(width));
        #[cfg(test)]
        super::runtime::inspect::column(super::runtime::inspect::ColumnEvent::Domain(
            operation, rows,
        ));
    }

    #[cold]
    fn accumulate(operation: &'static str, rows: usize, bytes: usize) {
        if let Ok(mut volumes) = Self::volumes().lock() {
            let tally = volumes.entry(operation).or_default();
            tally.operation = operation;
            tally.calls += 1;
            tally.rows += rows as u64;
            tally.bytes += bytes as u64;
        }
    }

    pub fn take_movement() -> Vec<Movement> {
        Self::volumes()
            .lock()
            .map(|mut map| std::mem::take(&mut *map).into_values().collect())
            .unwrap_or_default()
    }
}
