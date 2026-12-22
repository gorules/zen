use super::pointer;
use super::series::encode;
use crate::{
    compiled::policy::{
        compile::{Action, Instruction},
        select::Selection,
        Policy,
    },
    policy::blocks::Block,
    Variable,
};
use base64::Engine;
use serde_json::{json, Value};

pub(crate) fn event(
    policy: &Policy,
    step: &Instruction,
    pick: &Selection,
    operands: Option<Value>,
    member: Option<&str>,
    extras: bool,
) -> Value {
    let mut out = header(policy, step);
    if let Some(path) = member {
        out["member"] = pointer(path).into();
    }
    let kind = match &step.op {
        Action::Write { .. } => "expression",
        Action::Match { .. } => {
            if !pick.tests.is_empty() {
                out["arms"] = json!(pick.tests);
            }
            "match"
        }
        Action::Assert { .. } => {
            if !pick.tests.is_empty() {
                out["conditions"] = json!(pick.tests);
            }
            "assertion"
        }
        Action::Table(t) => {
            if !pick.rows.is_empty() {
                out["rows"] = Value::Array(
                    pick.rows
                        .iter()
                        .map(|&i| super::hit(i, t.rules[i].id.as_deref()))
                        .collect(),
                );
            }
            if extras {
                out["passes"] = base64::engine::general_purpose::STANDARD
                    .encode(&pick.bits)
                    .into();
            }
            "decisionTable"
        }
    };
    out["kind"] = kind.into();
    if !pick.writes.is_empty() {
        if pick.writes.len() == 1 {
            for (path, v) in &pick.writes {
                out["writes"][pointer(path)] = v.clone();
            }
        } else {
            out["writes"] = Value::Array(
                pick.writes
                    .iter()
                    .map(|(path, v)| json!({"path":pointer(path),"value":v}))
                    .collect(),
            );
        }
    }
    if extras {
        let mut reads = pick.reads.clone();
        if let Some(plan) = policy.source.read_plans.get(&step.owner) {
            reads.extend_from_slice(&plan.unconditional);
        }
        reads.sort();
        reads.dedup();
        if !reads.is_empty() {
            out["reads"] = json!(reads.iter().map(|k| pointer(k)).collect::<Vec<_>>());
        }
        if let Some(operands) = operands {
            out["operands"] = operands;
        }
    }
    out
}
pub(crate) fn group(mut events: Vec<Value>, path: Option<&str>) -> Value {
    if events.len() == 1 || path.is_none() {
        return encode(events.remove(0), false);
    }
    let n = events.len();
    let mut out = json!({"members":pointer(path.unwrap_or_default()),"count":n});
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
    encode(out, false)
}
pub(crate) fn header(policy: &Policy, step: &Instruction) -> Value {
    let mut out = json!({"block":step.owner.block_id});
    if step.owner.policy_path != policy.path {
        out["policy"] = json!(step.owner.policy_path)
    }
    out
}

pub(crate) fn snapshot(policy: &Policy, step: &Instruction, store: &Variable) -> Option<Value> {
    let fields = policy.source.reads.get(&step.owner)?;
    let mut operands = Value::Null;
    for (path, value) in Block::operand_values(true, fields, store) {
        operands[pointer(&path)] = value.to_value();
    }
    (!operands.is_null()).then_some(operands)
}
