use crate::case::{Case, Dialect, Row};
use crate::report::Report;
use serde::Serialize;
use serde_json::{json, Map, Value};

#[derive(Debug, Serialize)]
pub struct Shrunk {
    pub fingerprint: String,
    pub before: usize,
    pub after: usize,
    pub runs: usize,
    pub rows: Vec<usize>,
    pub case: Value,
}

pub struct Shrinker<'a> {
    case: &'a Case,
    fingerprint: String,
    runs: usize,
}

impl<'a> Shrinker<'a> {
    const SINGLES: usize = 64;

    pub fn new(case: &'a Case, fingerprint: String) -> Shrinker<'a> {
        Shrinker {
            case,
            fingerprint,
            runs: 0,
        }
    }

    pub fn target(report: &Report, wanted: Option<&str>) -> Option<String> {
        match wanted {
            Some(wanted) => report
                .fingerprints
                .iter()
                .find(|f| f.id == wanted || f.id.starts_with(wanted))
                .map(|f| f.id.clone()),
            None => report.fingerprints.first().map(|f| f.id.clone()),
        }
    }

    pub fn family(fingerprint: &str) -> String {
        fingerprint
            .split('|')
            .next()
            .unwrap_or_default()
            .to_string()
    }

    fn subset(&self, rows: &[usize]) -> Case {
        Case {
            rows: rows.iter().map(|&at| self.case.rows[at].clone()).collect(),
            ..self.case.clone()
        }
    }

    pub fn shrink(&mut self, check: impl Fn(&Case) -> Report) -> Shrunk {
        let all: Vec<usize> = (0..self.case.rows.len()).collect();
        let keeps = |rows: &[usize], runs: &mut usize| {
            *runs += 1;
            check(&self.subset(rows))
                .fingerprints
                .iter()
                .any(|f| f.id == self.fingerprint)
        };
        let mut runs = 0;
        let single = match all.len() <= Self::SINGLES {
            true => all
                .iter()
                .find(|&&at| keeps(&[at], &mut runs))
                .map(|&at| vec![at]),
            false => None,
        };
        let rows = match single {
            Some(rows) => rows,
            None => {
                let mut current = all.clone();
                let mut parts = 2usize;
                while current.len() >= 2 {
                    let chunk = current.len().div_ceil(parts);
                    let reduced = (0..parts).find_map(|part| {
                        let start = part * chunk;
                        let end = (start + chunk).min(current.len());
                        if start >= end {
                            return None;
                        }
                        let complement: Vec<usize> = current[..start]
                            .iter()
                            .chain(&current[end..])
                            .copied()
                            .collect();
                        (!complement.is_empty() && keeps(&complement, &mut runs))
                            .then_some(complement)
                    });
                    match reduced {
                        Some(complement) => {
                            current = complement;
                            parts = (parts - 1).max(2);
                        }
                        None if parts >= current.len() => break,
                        None => parts = (parts * 2).min(current.len()),
                    }
                }
                current
            }
        };
        self.runs = runs;
        Shrunk {
            fingerprint: self.fingerprint.clone(),
            before: self.case.rows.len(),
            after: rows.len(),
            runs: self.runs,
            rows: rows.clone(),
            case: Self::document(&self.subset(&rows)),
        }
    }

    pub fn document(case: &Case) -> Value {
        let (main, extra) = match case.dialect {
            Dialect::Graph => ("graph", "decisions"),
            Dialect::Policy => ("policy", "policies"),
        };
        let documents: Map<String, Value> = case
            .documents
            .iter()
            .map(|(key, document)| (key.clone(), json!({"raw": document})))
            .collect();
        let goals_shared = case
            .rows
            .first()
            .map(|first| case.rows.iter().all(|row| row.goals == first.goals))
            .unwrap_or(true);
        let mut out = Map::new();
        out.insert("name".into(), json!(format!("{} (shrunk)", case.name)));
        out.insert(main.into(), json!({"raw": case.content}));
        if case.ungated {
            out.insert("diagnostics".into(), json!([]));
        }
        if !documents.is_empty() {
            out.insert(extra.into(), Value::Object(documents));
        }
        if let Some(root) = &case.root {
            out.insert(
                "note".into(),
                json!(format!("sub-decisions were loaded from {}", root.display())),
            );
        }
        match goals_shared {
            true => {
                if let Some(first) = case.rows.first().filter(|row| !row.goals.is_empty()) {
                    out.insert("goals".into(), json!(Self::goals(first)));
                }
                out.insert(
                    "rows".into(),
                    Value::Array(case.rows.iter().map(|row| row.input.to_value()).collect()),
                );
            }
            false => {
                out.insert(
                    "cases".into(),
                    Value::Array(
                        case.rows
                            .iter()
                            .map(|row| json!({"input": row.input.to_value(), "goals": Self::goals(row)}))
                            .collect(),
                    ),
                );
            }
        }
        Value::Object(out)
    }

    fn goals(row: &Row) -> Vec<String> {
        row.goals.iter().map(|g| g.to_string()).collect()
    }
}
