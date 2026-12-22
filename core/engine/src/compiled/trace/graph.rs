use super::patch::{change, literal, literal_value};
use super::pointer;
use crate::{
    compiled::{
        compiler::graph::{Op, Step},
        runtime::transform::Item,
    },
    model::DecisionNodeKind as Node,
};
use serde_json::{json, Map, Value};
use std::time::Duration;

pub(crate) use super::iterations::transform;
pub(crate) fn event(
    step: &Step,
    before: &Value,
    after: &Value,
    item: &Item,
    elapsed: Duration,
    compact: bool,
    batch_input: bool,
) -> Value {
    let mut event = header(step, elapsed);
    if let Some(facts) = item.facts.as_object() {
        for (k, v) in facts {
            event[k] = v.clone();
        }
    }
    if matches!(step.op, Op::Call)
        && step.transform.execution_mode == crate::model::TransformExecutionMode::Single
    {
        if let Some(key) = step.transform.input_field.as_deref() {
            if before.pointer(&pointer(key)).is_none() {
                event.as_object_mut().unwrap().remove("scope");
                if let Some(nodes) = event
                    .get_mut("sub")
                    .and_then(|s| s.get_mut("nodes"))
                    .and_then(Value::as_array_mut)
                {
                    if let Some(first) = nodes.first_mut().filter(|e| e.get("failed").is_none()) {
                        first["output"] = item.facts.get("selected").cloned().unwrap_or_default();
                    }
                }
                event.as_object_mut().unwrap().remove("selected");
            }
        }
    }
    if let Some(error) = &item.error {
        event["error"] = json!(error);
        event["failed"] = true.into();
        return event;
    }
    if matches!(step.op, Op::Input | Op::Output | Op::Switch(_)) {
        return event;
    }
    let has_results = event.get("results").is_some() || event.get("resultColumns").is_some();

    if has_results && expression_output(step, before, after, &mut event, compact, batch_input) {
        return event;
    }
    if matches!(step.node.kind, Node::FunctionNode { .. }) {
        if after != &json!({}) {
            let mut best = change(&json!({}), after, false);
            if after.is_object() && before.is_object() {
                let mut patch = change(before, after, true);
                patch["$from"] = "input".into();
                if patch.to_string().len() < best.to_string().len()
                    || after == before && patch.to_string().len() <= best.to_string().len()
                {
                    best = patch;
                }
            }
            event["output"] = best;
        }
        return event;
    }
    if matches!(step.op, Op::Table(_)) && !step.transform.pass_through {
        event["output"] = literal_value(after);
        return event;
    }
    if before != after
        || has_results
        || (matches!(step.op, Op::Project(_))
            && event.get("loop").is_some()
            && !step.transform.pass_through
            && step.transform.input_field.is_none()
            && !compact)
    {
        event["output"] = change(
            before,
            after,
            has_results
                || (step.transform.pass_through
                    && !compact
                    && matches!(step.op, Op::Table(_) | Op::Project(_))),
        );
        if matches!(step.op, Op::Call)
            && event["output"].get("$delete").is_some()
            && after.is_object()
        {
            let mut patch = change(&json!({}), after, true);
            patch["$from"] = "empty".into();
            if patch.to_string().len() < event["output"].to_string().len() {
                event["output"] = patch;
            }
        }
        if has_results && event["output"].is_object() {
            if step.transform.execution_mode == crate::model::TransformExecutionMode::Loop {
                if let Some(key) = step.transform.output_path.as_deref().map(pointer) {
                    if let Some(array) = after
                        .pointer(&key)
                        .filter(|v| v.is_array() && event["output"].get("$delete").is_some())
                    {
                        event["output"] = json!({"$set":{(key):array}});
                    }
                }
            }
            event.as_object_mut().unwrap().remove("items");
            event["output"]["$from"] = "input".into();
        }
    }
    event
}
fn has_null(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Object(o) => o.values().any(has_null),
        Value::Array(a) => a.iter().any(has_null),
        _ => false,
    }
}
pub(crate) fn header(step: &Step, elapsed: Duration) -> Value {
    let node = &step.node;
    let kind = match &node.kind {
        Node::InputNode { .. } => "input",
        Node::OutputNode { .. } => "output",
        Node::ExpressionNode { .. } => "expression",
        Node::DecisionTableNode { .. } => "table",
        Node::SwitchNode { .. } => "switch",
        Node::DecisionNode { .. } => "decision",
        Node::FunctionNode { .. } => "function",
        Node::CustomNode { .. } => "custom",
    };
    let mut event = json!({"type":kind,"id":node.id,"perf":elapsed.as_micros() as u64});
    if node.name != node.id {
        event["name"] = json!(node.name)
    }
    event
}

use super::api::TraceDocument;
use crate::compiled::access::{Fields, View};

pub(crate) fn subgraph(doc: TraceDocument) -> Value {
    let mut nodes = doc.into_nodes();
    if let Some(list) = nodes.as_array_mut() {
        for e in list {
            if let Some(map) = e.as_object_mut() {
                map.remove("error");
            }
        }
    }
    Value::Object(Map::from_iter([("nodes".into(), nodes)]))
}
fn put(json: &mut Value, path: &str, value: Value) {
    let mut dest = json;
    for part in path.split('.') {
        dest = &mut dest[part];
    }
    *dest = value;
}
fn image(fields: &Fields, row: usize) -> Value {
    let mut after = json!({});
    for (path, col) in fields {
        let value = match col.items() {
            Some((offsets, child)) => Value::Array(
                (offsets[row] as usize..offsets[row + 1] as usize)
                    .map(|j| image(&child.columns, j))
                    .collect(),
            ),
            None => col.value(row).to_value(),
        };
        if path.is_empty() {
            return value;
        }
        if !value.is_null() || path.contains('.') {
            put(&mut after, path, value);
        }
    }
    after
}
fn list(step: &Step, fields: &Fields, row: usize, event: &mut Value) {
    let Some((offsets, child)) = fields.first().and_then(|(_, col)| col.items()) else {
        return;
    };
    let mut parts: Vec<_> = (offsets[row] as usize..offsets[row + 1] as usize)
        .map(|i| {
            let mut part = Item::default();
            if let Some(doc) = child.traces().and_then(|t| t.document(i)) {
                part.facts["sub"] = subgraph(doc.clone());
            } else if matches!(step.op, Op::Project(_)) {
                for (path, col) in &child.columns {
                    part.facts["results"][path.as_ref()] = col.value(i).to_value();
                }
            }
            part
        })
        .collect();
    let mut item = Item::default();
    transform(step, &mut item, &mut parts, true);
    if let Value::Object(map) = item.facts {
        for (k, v) in map {
            event[k] = v;
        }
    }
}
// A trace reads the producer before its version is released. Only an
// overlapping child result needs an input image to compute the JSON patch.
pub(crate) fn fields(
    step: &Step,
    input: View,
    fields: &Fields,
    row: usize,
    sub: Option<TraceDocument>,
    error: Option<&crate::EvaluationError>,
    elapsed: Duration,
) -> Value {
    let mut event = header(step, elapsed);
    let looping = step.transform.execution_mode == crate::model::TransformExecutionMode::Loop;
    if looping {
        list(step, fields, row, &mut event);
        results(&mut event, &Value::Null);
    }
    if let Some(doc) = sub {
        event["sub"] = subgraph(doc);
    }
    if let Some(crate::EvaluationError::NodeError { source, .. }) = error {
        event["error"] = source.to_string().into();
        event["failed"] = true.into();
    } else if matches!(step.op, Op::Project(_)) {
        if looping {
            return event;
        }
        for (path, col) in fields {
            event["results"][path.as_ref()] = literal(&col.value(row).to_value());
        }
    } else {
        let after = image(fields, row);
        let overlaps = |path: &str| {
            after
                .get(path.split('.').next().unwrap_or_default())
                .is_some()
        };
        let mut before = json!({});
        match input {
            View::Records(rows) => {
                if rows[row]
                    .as_object()
                    .is_some_and(|o| o.borrow().iter().any(|(key, _)| overlaps(key.as_ref())))
                {
                    before = rows[row].to_value();
                } else if after == before {
                    before = rows[row].to_value();
                }
            }
            View::Columns(c) | View::Intermediate(c) => {
                if after == before || c.iter().any(|(k, _)| overlaps(k)) {
                    for &(key, col) in c.iter() {
                        if col.valid(row) {
                            put(&mut before, key, col.variable(row).to_value());
                        }
                    }
                }
            }
        }
        if before != after {
            event["output"] = if before.as_object().is_some_and(Map::is_empty)
                && after
                    .as_object()
                    .is_some_and(|m| m.keys().all(|k| !k.starts_with('$')))
            {
                literal(&after)
            } else {
                super::pack(change(&before, &after, false))
            };
        }
    }
    event
}

fn removed_items(event: &Value, after: &Value) -> Option<Vec<String>> {
    let prefix = event["resultsAt"].as_str()?;
    let out = after.pointer(prefix)?.as_array()?;
    let mut removed = vec![];
    if let Some(rows) = event.get("results").and_then(Value::as_array) {
        for (i, row) in rows.iter().enumerate() {
            for (key, value) in row.as_object()? {
                if value.is_null() && out.get(i)?.pointer(&pointer(key)).is_none() {
                    removed.push(format!("{prefix}/{i}{}", pointer(key)));
                }
            }
        }
        return Some(removed);
    }
    for (key, values) in event["resultColumns"].as_object()? {
        for (i, value) in values.as_array()?.iter().enumerate() {
            if value.is_null() && out.get(i)?.pointer(&pointer(key)).is_none() {
                removed.push(format!("{prefix}/{i}{}", pointer(key)));
            }
        }
    }
    Some(removed)
}
pub(crate) fn results(event: &mut Value, request: &Value) {
    for key in ["results", "resultColumns"] {
        if let Some(values) = event.get_mut(key) {
            if let Some(obj) = values.as_object_mut() {
                for (name, v) in obj {
                    if v.as_array().is_some_and(|a| a.len() >= 8) && request.get(name) == Some(v) {
                        *v = json!({"$ref":format!("request{}",pointer(name))});
                    } else {
                        *v = literal(v);
                    }
                }
            } else {
                *values = literal(values);
            }
        }
    }
    if let Some(output) = event.get_mut("output") {
        *output = super::pack(output.take());
    }
}

fn expression_output(
    step: &Step,
    before: &Value,
    after: &Value,
    event: &mut Value,
    compact: bool,
    batch_input: bool,
) -> bool {
    if !step.transform.pass_through {
        if let Op::Project(p) = &step.op {
            let overlap = p.fields.iter().enumerate().any(|(i, e)| {
                p.fields[..i].iter().any(|old| {
                    old.key
                        .strip_prefix(e.key.as_ref())
                        .is_some_and(|r| r.starts_with('.'))
                })
            });
            let blocked = p.assembled
                && p.fields.iter().any(|e| {
                    event["results"]
                        .get(e.key.as_ref())
                        .is_some_and(|v| !v.is_object())
                        && p.fields.iter().any(|next| {
                            next.key
                                .strip_prefix(e.key.as_ref())
                                .is_some_and(|s| s.starts_with('.'))
                        })
                });
            if overlap || blocked {
                event["output"] = after.clone();
            }
        }
        return true;
    }
    if let Op::Project(p) = &step.op {
        if p.repeated
            && step.transform.execution_mode == crate::model::TransformExecutionMode::Single
        {
            let mut result = json!({});
            if let Some(rows) = event["results"].as_array() {
                for row in rows {
                    if let Some(path) = row["key"].as_str() {
                        put(&mut result, path, row["value"].clone());
                    }
                }
            }
            if result == *after {
                return true;
            }
        }
    }
    if compact {
        if let Some(obj) = event.get("results").and_then(Value::as_object) {
            let mut result = json!({});
            for (k, v) in obj {
                put(&mut result, k, v.clone());
            }
            if result == *after {
                return true;
            }
            if after.to_string().len() < json!({"$from":"input+results"}).to_string().len() {
                event["output"] = after.clone();
                return true;
            }
        }
    }
    let keys = event.get("results").or_else(|| event.get("resultColumns"));
    if batch_input
        && event.get("items").is_some()
        && keys.is_some_and(has_null)
        && matches!(&step.op,Op::Project(pr) if pr.fields.iter().any(|e|!e.key.contains('.')))
    {
        if let Some(mut removed) = removed_items(event, after) {
            event["output"] = json!({"$from":"input+items+results"});
            if !removed.is_empty() {
                removed.sort();
                event["output"]["$delete"] = json!(removed);
            }
            return true;
        }
    }
    if !keys.is_some_and(has_null)
        && !(step.transform.pass_through
            && step.transform.execution_mode == crate::model::TransformExecutionMode::Loop
            && event.get("items").is_none()
            && !step
                .transform
                .input_field
                .as_deref()
                .is_some_and(|k| before.pointer(&pointer(k)).is_some()))
    {
        event["output"] = json!({"$from":if event.get("items").is_some(){"input+items+results"}else{"input+results"}});
        return true;
    }
    false
}
