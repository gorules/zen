use crate::case::{Case, Expected, Origin};
use crate::diff::{Delta, Diff, Kind, Severity};
use crate::matrix::Mode;
use crate::outcome::Outcome;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write;
use std::time::{Duration, Instant};
use zen_expression::Variable;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Status {
    Match,
    Documented,
    Gated,
    Diverge,
    Invalid,
    Timeout,
}

impl Status {
    pub fn code(self) -> i32 {
        match self {
            Status::Match | Status::Documented => 0,
            Status::Diverge => 1,
            Status::Gated | Status::Invalid => 2,
            Status::Timeout => 3,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PathsOut {
    pub typed: usize,
    pub laned: usize,
    pub hosted: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModeStat {
    pub mode: String,
    pub rows: usize,
    pub compared: usize,
    pub diverged: usize,
    #[serde(skip_serializing_if = "ModeStat::is_zero")]
    pub skipped: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paths: Option<PathsOut>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub census: Option<Vec<CensusRow>>,
    pub ms: u128,
    #[serde(skip)]
    started: Option<Instant>,
}

impl ModeStat {
    fn is_zero(value: &usize) -> bool {
        *value == 0
    }

    pub fn start(mode: &Mode, rows: usize) -> ModeStat {
        crate::watchdog::Watchdog::enter(&mode.to_string());
        ModeStat {
            mode: mode.to_string(),
            rows,
            compared: 0,
            diverged: 0,
            skipped: 0,
            paths: None,
            census: None,
            ms: 0,
            started: Some(Instant::now()),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CensusRow {
    pub key: String,
    pub calls: u64,
    pub rows: u64,
}

impl CensusRow {
    pub fn take() -> Option<Vec<CensusRow>> {
        let rows: Vec<CensusRow> = zen_engine::diagnostics::census()
            .into_iter()
            .map(|(key, calls, rows, _)| CensusRow { key, calls, rows })
            .collect();
        (!rows.is_empty()).then_some(rows)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Fingerprint {
    pub id: String,
    pub family: String,
    pub kinds: Vec<&'static str>,
    pub severity: Severity,
    pub count: usize,
    #[serde(skip_serializing_if = "ModeStat::is_zero")]
    pub documented: usize,
    pub modes: Vec<String>,
    pub rows: Vec<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Divergence {
    pub fingerprint: String,
    pub severity: Severity,
    pub mode: String,
    pub row: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_row: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub documented: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub goals: Vec<String>,
    pub input: Value,
    pub v1: Value,
    pub v2: Value,
    pub deltas: Vec<Delta>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Expectation {
    pub row: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub expected: Value,
    pub v1: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub case: String,
    pub source: String,
    pub dialect: &'static str,
    pub status: Status,
    pub rows: usize,
    pub compared: usize,
    pub diverged: usize,
    pub undocumented: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fingerprints: Vec<Fingerprint>,
    pub modes: Vec<ModeStat>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub divergences: Vec<Divergence>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub expectations: Vec<Expectation>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verdicts: Option<Value>,
    pub ms: u128,
}

impl Report {
    pub fn invalid(source: &str, why: String) -> Report {
        Self::refused(String::new(), source, Status::Invalid, why)
    }

    pub fn gated(case: &Case, codes: &[String]) -> Report {
        Self::refused(
            case.name.clone(),
            &case.source,
            Status::Gated,
            format!("policy has blocking diagnostics {codes:?}, so DecisionEngine refuses it; fix the policy, pass --ungated, or list the codes under `diagnostics` in the suite"),
        )
    }

    fn refused(case: String, source: &str, status: Status, why: String) -> Report {
        Report {
            case,
            source: source.to_string(),
            dialect: "",
            status,
            rows: 0,
            compared: 0,
            diverged: 0,
            undocumented: 0,
            fingerprints: Vec::new(),
            modes: Vec::new(),
            divergences: Vec::new(),
            expectations: Vec::new(),
            notes: vec![why],
            verdicts: None,
            ms: 0,
        }
    }

    pub fn text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "{} [{}] {}: {:?}, {} rows, {} compared, {} diverged, {} undocumented ({} ms)",
            self.source,
            self.case,
            self.dialect,
            self.status,
            self.rows,
            self.compared,
            self.diverged,
            self.undocumented,
            self.ms
        );
        for fingerprint in &self.fingerprints {
            let _ = writeln!(
                out,
                "  {:?} {} x{} ({} documented) modes {} rows {:?}",
                fingerprint.severity,
                fingerprint.id,
                fingerprint.count,
                fingerprint.documented,
                fingerprint.modes.join(","),
                fingerprint.rows
            );
        }
        for divergence in self.divergences.iter().take(5) {
            let _ = writeln!(
                out,
                "  {} row {}: input {}",
                divergence.mode, divergence.row, divergence.input
            );
            for delta in divergence.deltas.iter().take(3) {
                let (left, right) = match delta.kind {
                    Kind::InputMutated => ("before", "after"),
                    _ => ("v1", "v2"),
                };
                let _ = writeln!(
                    out,
                    "    {} {}: {left} {} {right} {}",
                    delta.kind.name(),
                    delta.path,
                    delta.v1,
                    delta.v2
                );
            }
        }
        for expectation in &self.expectations {
            let _ = writeln!(
                out,
                "  expectation row {}: expected {} v1 {}",
                expectation.row, expectation.expected, expectation.v1
            );
        }
        for note in &self.notes {
            let _ = writeln!(out, "  note: {note}");
        }
        out
    }
}

pub struct Sample<'a> {
    pub row: usize,
    pub base: Option<usize>,
    pub origin: Option<&'a Origin>,
    pub goals: &'a [std::sync::Arc<str>],
    pub input: &'a Variable,
}

pub struct Collector {
    max: usize,
    started: Instant,
    modes: Vec<ModeStat>,
    divergences: Vec<Divergence>,
    fingerprints: BTreeMap<String, Fingerprint>,
    expectations: Vec<Expectation>,
    undocumented: usize,
    pub notes: Vec<String>,
    pub verdicts: Option<Value>,
    rates: HashMap<String, f64>,
    unaffordable: Vec<String>,
}

impl Collector {
    const DELTAS: usize = 8;
    const MODES: usize = 6;
    const ROWS: usize = 12;

    pub fn new(max: usize) -> Collector {
        Collector {
            max,
            started: Instant::now(),
            modes: Vec::new(),
            divergences: Vec::new(),
            fingerprints: BTreeMap::new(),
            expectations: Vec::new(),
            undocumented: 0,
            notes: Vec::new(),
            verdicts: None,
            rates: HashMap::new(),
            unaffordable: Vec::new(),
        }
    }

    pub fn affordable(&mut self, mode: &Mode, budget: Option<Duration>) -> bool {
        let (Some(budget), Some(size)) = (budget, mode.size) else {
            return true;
        };
        let name = mode.to_string();
        let Some(rate) = name
            .split('@')
            .next()
            .and_then(|shape| self.rates.get(shape))
        else {
            return true;
        };
        let projected = Duration::from_secs_f64(rate * size as f64 / 1000.0);
        if projected <= budget.saturating_sub(self.started.elapsed()) {
            return true;
        }
        self.unaffordable.push(name);
        false
    }

    pub fn compare(
        &mut self,
        mode: &Mode,
        stat: &mut ModeStat,
        sample: Sample,
        want: &Outcome,
        got: &Outcome,
        lenient: bool,
    ) {
        stat.compared += 1;
        let deltas = Diff::between(want, got, lenient);
        self.record(mode, stat, sample, deltas, want, got);
    }

    pub fn mutated(
        &mut self,
        mode: &Mode,
        stat: &mut ModeStat,
        sample: Sample,
        before: &Variable,
        after: &Variable,
    ) -> bool {
        let (before, after) = (
            Outcome::Value(before.clone()),
            Outcome::Value(after.clone()),
        );
        let deltas: Vec<Delta> = Diff::between(&before, &after, false)
            .into_iter()
            .map(|delta| Delta {
                kind: Kind::InputMutated,
                ..delta
            })
            .collect();
        let mutated = !deltas.is_empty();
        self.record(mode, stat, sample, deltas, &before, &after);
        mutated
    }

    fn record(
        &mut self,
        mode: &Mode,
        stat: &mut ModeStat,
        sample: Sample,
        deltas: Vec<Delta>,
        want: &Outcome,
        got: &Outcome,
    ) {
        if deltas.is_empty() {
            return;
        }
        stat.diverged += 1;
        let documented = sample
            .origin
            .and_then(|o| o.engines.as_ref())
            .filter(|engines| engines.covers(mode.family))
            .map(|engines| match engines.intended {
                true => format!("intended: {}", engines.why),
                false => format!("open: {}", engines.why),
            });
        if documented.is_none() {
            self.undocumented += 1;
        }
        let kinds: BTreeSet<Kind> = deltas.iter().map(|d| d.kind).collect();
        let severity = Severity::hint(mode.family, &kinds);
        let names: Vec<&'static str> = kinds.iter().map(|k| k.name()).collect();
        let id = format!("{}|{}", mode.family, names.join("+"));
        let row = sample.base.unwrap_or(sample.row);
        let fresh = !self.fingerprints.contains_key(&id);
        let fingerprint = self
            .fingerprints
            .entry(id.clone())
            .or_insert_with(|| Fingerprint {
                id: id.clone(),
                family: mode.family.to_string(),
                kinds: names,
                severity,
                count: 0,
                documented: 0,
                modes: Vec::new(),
                rows: Vec::new(),
            });
        fingerprint.count += 1;
        fingerprint.documented += usize::from(documented.is_some());
        let name = mode.to_string();
        if fingerprint.modes.len() < Self::MODES && !fingerprint.modes.contains(&name) {
            fingerprint.modes.push(name.clone());
        }
        if fingerprint.rows.len() < Self::ROWS && !fingerprint.rows.contains(&row) {
            fingerprint.rows.push(row);
        }
        if fresh || self.divergences.len() < self.max {
            self.divergences.push(Divergence {
                fingerprint: id,
                severity,
                mode: name,
                row: sample.row,
                base_row: sample.base,
                line: sample.origin.and_then(|o| o.line),
                note: sample.origin.and_then(|o| o.note.clone()),
                documented,
                goals: sample.goals.iter().map(|g| g.to_string()).collect(),
                input: sample.input.to_value(),
                v1: want.json(),
                v2: got.json(),
                deltas: deltas.into_iter().take(Self::DELTAS).collect(),
            });
        }
    }

    pub fn expect(&mut self, row: usize, origin: &Origin, v1: &Outcome) {
        let Some(expected) = &origin.expected else {
            return;
        };
        let pass = match (expected, v1) {
            (Expected::Error(None), Outcome::Error { .. }) => true,
            (Expected::Error(Some(text)), Outcome::Error { message, .. }) => {
                message.contains(text.as_str())
            }
            (Expected::Value(want), Outcome::Value(got)) => Diff::between(
                &Outcome::Value(want.clone()),
                &Outcome::Value(got.clone()),
                false,
            )
            .iter()
            .all(|d| d.kind == Kind::NumberFormat),
            _ => false,
        };
        if !pass {
            self.expectations.push(Expectation {
                row,
                line: origin.line,
                note: origin.note.clone(),
                expected: match expected {
                    Expected::Value(value) => value.to_value(),
                    Expected::Error(text) => {
                        serde_json::json!({"!error": text.clone().unwrap_or_default()})
                    }
                },
                v1: v1.json(),
            });
        }
    }

    pub fn finish_mode(&mut self, mut stat: ModeStat, census: bool) {
        stat.ms = stat.started.map_or(0, |s| s.elapsed().as_millis());
        if let (true, Some(shape)) = (stat.rows >= 16, stat.mode.split('@').next()) {
            self.rates
                .insert(shape.to_string(), stat.ms as f64 / stat.rows as f64);
        }
        if census {
            stat.census = CensusRow::take();
        }
        self.modes.push(stat);
    }

    pub fn report(mut self, case: &Case) -> Report {
        if !self.unaffordable.is_empty() {
            let shown: Vec<&str> = self
                .unaffordable
                .iter()
                .take(6)
                .map(String::as_str)
                .collect();
            self.notes.push(format!(
                "skipped {} modes that would not finish inside the case budget (--budget): {}{}",
                self.unaffordable.len(),
                shown.join(", "),
                if self.unaffordable.len() > shown.len() {
                    ", …"
                } else {
                    ""
                }
            ));
        }
        let compared = self.modes.iter().map(|m| m.compared).sum();
        let diverged = self.modes.iter().map(|m| m.diverged).sum();
        let mut fingerprints: Vec<Fingerprint> = self.fingerprints.into_values().collect();
        fingerprints.sort_by(|a, b| a.severity.cmp(&b.severity).then(b.count.cmp(&a.count)));
        let mut divergences = self.divergences;
        divergences.sort_by_key(|divergence| divergence.severity);
        Report {
            case: case.name.clone(),
            source: case.source.clone(),
            dialect: case.dialect.name(),
            status: match (diverged, self.undocumented) {
                (0, _) => Status::Match,
                (_, 0) => Status::Documented,
                _ => Status::Diverge,
            },
            rows: case.rows.len(),
            compared,
            diverged,
            undocumented: self.undocumented,
            fingerprints,
            modes: self.modes,
            divergences,
            expectations: self.expectations,
            notes: self.notes,
            verdicts: self.verdicts,
            ms: self.started.elapsed().as_millis(),
        }
    }
}
