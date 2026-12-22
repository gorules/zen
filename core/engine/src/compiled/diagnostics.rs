//! Opt-in, per-thread accounting. Reading a sample drains it.
use crate::{columns::Columns, ColumnarOutput, Decision, Workspace};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    time::Instant,
};
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Paths {
    pub laned: usize,
    pub hosted: usize,
}
#[derive(Default, Debug, Clone)]
pub struct Movement {
    pub operation: &'static str,
    pub calls: usize,
    pub rows: usize,
    pub bytes: usize,
}
type Census = BTreeMap<&'static str, (usize, usize, u64)>;
thread_local! {
 static ENABLED:Cell<bool>=const{Cell::new(false)};
 static WORK:RefCell<BTreeMap<&'static str,Movement>>=RefCell::default();
 static TIMING:RefCell<Census>=RefCell::default();
 pub(super) static COMPILES:Cell<usize>=const{Cell::new(0)};
 pub(super) static PLANS:Cell<usize>=const{Cell::new(0)};
}
pub struct Diagnostics;
impl Diagnostics {
    pub fn compilations() -> usize {
        COMPILES.get()
    }
    pub fn plans() -> usize {
        PLANS.get()
    }
    pub fn set_census(enabled: bool) {
        ENABLED.set(enabled)
    }
    pub fn movement() -> Vec<Movement> {
        WORK.take().into_values().collect()
    }
    pub fn census() -> Vec<(String, usize, usize, u64)> {
        TIMING
            .take()
            .into_iter()
            .map(|(key, (calls, rows, ns))| (key.into(), calls, rows, ns))
            .collect()
    }
    pub(super) fn record(operation: &'static str, rows: usize, bytes: usize) {
        if ENABLED.get() {
            WORK.with_borrow_mut(|m| {
                let e = m.entry(operation).or_default();
                e.operation = operation;
                e.calls += 1;
                e.rows += rows;
                e.bytes += bytes;
            });
        }
    }
    pub(super) fn timed<T>(name: &'static str, rows: usize, run: impl FnOnce() -> T) -> T {
        if !ENABLED.get() {
            return run();
        }
        let start = Instant::now();
        let v = run();
        let ns = start.elapsed().as_nanos() as u64;
        TIMING.with_borrow_mut(|m| {
            let e = m.entry(name).or_default();
            e.0 += 1;
            e.1 += rows;
            e.2 += ns;
        });
        v
    }
    pub fn paths(out: &ColumnarOutput) -> Paths {
        out.paths()
    }
    pub fn evaluation_diagnostics(
        workspace: &Workspace,
        key: &str,
    ) -> Vec<crate::policy::Diagnostic> {
        workspace.evaluation_diagnostics(key)
    }
    pub fn degraded(d: &Decision) -> Option<Vec<(String, String)>> {
        Some(d.compiled().program.degraded.clone())
    }
    pub fn compiled_verdict(d: &Decision) -> Option<Result<(), String>> {
        Some(d.compiled().program.valid().map_err(|e| e.to_string()))
    }
    pub fn plan_verdict(d: &Decision, _columns: &Columns) -> Option<Result<(), String>> {
        Self::compiled_verdict(d)
    }
}

// Keep the original module paths for the public measurement harness.
#[allow(non_upper_case_globals)]
mod compatibility {
    use super::*;
    pub const compilations: fn() -> usize = Diagnostics::compilations;
    pub const plans: fn() -> usize = Diagnostics::plans;
    pub const set_census: fn(bool) = Diagnostics::set_census;
    pub const movement: fn() -> Vec<Movement> = Diagnostics::movement;
    pub const census: fn() -> Vec<(String, usize, usize, u64)> = Diagnostics::census;
    pub const paths: fn(&ColumnarOutput) -> Paths = Diagnostics::paths;
    pub const evaluation_diagnostics: fn(&Workspace, &str) -> Vec<crate::policy::Diagnostic> =
        Diagnostics::evaluation_diagnostics;
    pub const degraded: fn(&Decision) -> Option<Vec<(String, String)>> = Diagnostics::degraded;
    pub const compiled_verdict: fn(&Decision) -> Option<Result<(), String>> =
        Diagnostics::compiled_verdict;
    pub const plan_verdict: fn(&Decision, &Columns) -> Option<Result<(), String>> =
        Diagnostics::plan_verdict;
}
pub use compatibility::*;
