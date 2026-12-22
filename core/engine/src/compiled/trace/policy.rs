use super::{Hit, Pointer, Series};
use crate::compiled::{
    policy::{compile::Block, Policy},
    program::Instruction,
    runtime::frame::{Change, Choice},
};
use crate::Variable;
use base64::Engine;
use serde::{Serialize, Serializer};
use serde_json::{json, Value};
use std::sync::Arc;

#[derive(Debug)]
enum Evidence {
    Expression,
    Assertion(Vec<bool>),
    Match(Vec<bool>),
    Rows {
        hits: Vec<Hit>,
        passes: Option<Vec<u8>>,
    },
}
#[derive(Debug)]
pub(crate) struct Execution {
    block: Arc<str>,
    policy: Option<Arc<str>>,
    member: Option<String>,
    evidence: Evidence,
    writes: Vec<(Arc<str>, Value)>,
    reads: Vec<Arc<str>>,
    operands: Vec<(Arc<str>, Value)>,
}
impl Execution {
    fn new(p: &Policy, step: &Block, evidence: Evidence, writes: Vec<(Arc<str>, Value)>) -> Self {
        let owner = &step.binding.owner;
        Self {
            block: owner.block_id.clone(),
            policy: (owner.policy_path != p.path).then(|| owner.policy_path.clone()),
            evidence,
            writes,
            member: None,
            reads: vec![],
            operands: vec![],
        }
    }
    pub fn snapshot(step: &Block, store: &Variable) -> Vec<(Arc<str>, Value)> {
        step.binding
            .operands
            .iter()
            .filter_map(|r| Some((r.key.clone(), r.get(store)?.to_value())))
            .collect()
    }
    pub fn record(
        p: &Policy,
        step: &Block,
        pick: &mut Change,
        operands: Vec<(Arc<str>, Value)>,
        member: Option<String>,
        extras: bool,
    ) -> Self {
        let mut reads = vec![];
        if extras {
            reads.extend_from_slice(&step.binding.reads);
            if let Instruction::Switch(s) = &step.op {
                pick.choice.dependencies(s.columns.len(), |j| {
                    reads.extend(step.binding.branches[j].iter().map(|d| d.path.clone()))
                });
            }
            reads.sort();
            reads.dedup();
        }
        let evidence = match std::mem::take(&mut pick.choice) {
            Choice::First { tests, .. } => Evidence::Match(tests),
            Choice::Tests(tests) => Evidence::Assertion(tests),
            Choice::Cells { hits, bits, .. } => {
                let Instruction::Switch(s) = &step.op else {
                    unreachable!()
                };
                Evidence::Rows {
                    hits: hits
                        .into_iter()
                        .map(|i| Hit::new(i, s.rules[i].id.clone()))
                        .collect(),
                    passes: extras.then_some(bits),
                }
            }
            Choice::None => Evidence::Expression,
        };
        Self {
            reads,
            operands,
            member,
            ..Self::new(p, step, evidence, std::mem::take(&mut pick.writes))
        }
    }
    fn encode(&self) -> Value {
        let mut out = json!({"block":self.block});
        if let Some(p) = &self.policy {
            out["policy"] = json!(p)
        }
        if let Some(m) = &self.member {
            out["member"] = Pointer::encode(m).into()
        }
        let kind = match &self.evidence {
            Evidence::Expression => "expression",
            Evidence::Assertion(tests) => {
                if !tests.is_empty() {
                    out["conditions"] = json!(tests)
                }
                "assertion"
            }
            Evidence::Match(tests) => {
                if !tests.is_empty() {
                    out["arms"] = json!(tests)
                }
                "match"
            }
            Evidence::Rows { hits, passes } => {
                if !hits.is_empty() {
                    out["rows"] = json!(hits)
                }
                if let Some(bits) = passes {
                    out["passes"] = base64::engine::general_purpose::STANDARD
                        .encode(bits)
                        .into()
                }
                "decisionTable"
            }
        };
        out["kind"] = kind.into();
        match self.writes.as_slice() {
            [] => {}
            [(path, v)] => out["writes"][Pointer::encode(path)] = v.clone(),
            many => {
                out["writes"] = Value::Array(
                    many.iter()
                        .map(|(k, v)| json!({"path":Pointer::encode(k),"value":v}))
                        .collect(),
                )
            }
        }
        if !self.reads.is_empty() {
            out["reads"] = self
                .reads
                .iter()
                .map(|k| Value::String(Pointer::encode(k)))
                .collect()
        }
        for (key, v) in &self.operands {
            out["operands"][Pointer::encode(key)] = v.clone()
        }
        out
    }
}
#[derive(Debug)]
pub(crate) enum PolicyEvents {
    Single(Execution),
    Group {
        path: Arc<str>,
        events: Vec<Execution>,
    },
}
impl Serialize for PolicyEvents {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Single(e) => Series::encode(e.encode(), false),
            Self::Group { path, events } => Self::encode(path, events),
        }
        .serialize(s)
    }
}
impl PolicyEvents {
    pub fn expression(p: &Policy, step: &Block, path: &Arc<str>, value: Value) -> Self {
        Self::Single(Execution::new(
            p,
            step,
            Evidence::Expression,
            vec![(path.clone(), value)],
        ))
    }
    pub fn group(mut events: Vec<Execution>, path: Option<&Arc<str>>) -> Self {
        if let Some(path) = path.filter(|_| events.len() > 1) {
            Self::Group {
                path: path.clone(),
                events,
            }
        } else {
            Self::Single(events.remove(0))
        }
    }
    fn encode(path: &str, items: &[Execution]) -> Value {
        let events: Vec<_> = items.iter().map(Execution::encode).collect();
        let n = events.len();
        let mut out = json!({"members":Pointer::encode(path),"count":n});
        let mut details = vec![json!({}); n];
        let mut detailed = false;
        for key in [
            "block",
            "kind",
            "policy",
            "arms",
            "conditions",
            "rows",
            "writes",
            "reads",
            "operands",
            "passes",
        ] {
            if events.iter().all(|v| v.get(key).is_none()) {
                continue;
            }
            match key {
                "arms" | "conditions" | "rows" => {
                    out[key] = Value::Array(
                        events
                            .iter()
                            .map(|v| v.get(key).cloned().unwrap_or_default())
                            .collect(),
                    )
                }
                "writes" if events.iter().all(|v| v[key].is_object()) => {
                    if let Some(writes) = events[0][key].as_object() {
                        for k in writes.keys() {
                            out[key][k] =
                                Value::Array(events.iter().map(|v| v[key][k].clone()).collect());
                        }
                    }
                }
                "writes"
                    if events[0][key].as_array().is_some_and(|first| {
                        events.iter().all(|e| {
                            e[key].as_array().is_some_and(|other| {
                                first.len() == other.len()
                                    && first.iter().zip(other).all(|(a, b)| a["path"] == b["path"])
                            })
                        })
                    }) =>
                {
                    out[key]=Value::Array(events[0][key].as_array().unwrap().iter().enumerate().map(|(i,w)|{
                    json!({"path":w["path"],"values":Value::Array(events.iter().map(|e|e[key][i]["value"].clone()).collect())})
                }).collect());
                }
                _ if events.iter().all(|v| v[key] == events[0][key]) => {
                    out[key] = events[0][key].clone()
                }
                _ => {
                    detailed = true;
                    for (row, e) in details.iter_mut().zip(&events) {
                        if let Some(v) = e.get(key) {
                            row[key] = v.clone();
                        }
                    }
                }
            }
        }
        if detailed {
            out["perMember"] = Value::Array(details);
        }
        Series::encode(out, false)
    }
}
