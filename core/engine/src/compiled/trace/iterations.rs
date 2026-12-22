use super::pointer;
use crate::compiled::{
    compiler::graph::{Op, Step},
    runtime::transform::Item,
};
use crate::Variable;
use serde_json::Map;
use serde_json::{json, Value};
fn encode(mut paths: Vec<Value>) -> Value {
    if paths.len() < 2 {
        return Value::Array(paths);
    }
    let mut timings = vec![];
    for path in &mut paths {
        strip(path, &mut timings);
    }
    let mut out = if paths[1..].iter().all(|p| *p == paths[0]) {
        let n = paths.len();
        json!({"iterations":n,"path":paths.remove(0)})
    } else {
        let mut out = json!({});
        out["iterationPaths"] = super::series::series(paths);
        out
    };
    out["timings"] = Value::Array(timings);
    out
}
fn strip(path: &mut Value, timings: &mut Vec<Value>) {
    let Some(nodes) = path.get_mut("nodes").and_then(Value::as_array_mut) else {
        return;
    };
    for node in nodes.iter_mut().filter_map(Value::as_object_mut) {
        if let Some(perf) = node.remove("perf") {
            timings.push(perf);
        }
        if let Some(sub) = node.get_mut("sub") {
            strip(sub, timings);
            let mut child = json!({});
            child["path"] = sub.take();
            *sub = child;
        }
        if let Some(body) = node.get_mut("loop") {
            match body {
                Value::Array(items) => {
                    for item in items.iter_mut() {
                        strip(item, timings);
                    }
                    if items.len() == 1 {
                        *body = json!({"iterations":1,"path":items[0].take()});
                    }
                }
                Value::Object(o) => {
                    if let Some(Value::Array(mut inner)) = o.remove("timings") {
                        timings.append(&mut inner);
                    }
                }
                _ => {}
            }
        }
    }
}

pub(crate) fn transform(step: &Step, item: &mut Item, parts: &mut [Item], looping: bool) {
    let t = &step.transform;
    if let Some(failed) = parts.iter_mut().find(|p| p.error.is_some()) {
        if matches!(step.op, Op::Call) {
            item.facts = failed.facts.take();
            if let Some(key) = &t.input_field {
                if item.facts.get("sub").is_some() && step.selector.is_some() {
                    item.facts["scope"] = pointer(key).into();
                }
            }
            if looping && item.facts.get("sub").is_some() {
                if let Some(Value::Array(nodes)) = item.facts["sub"].get_mut("nodes") {
                    if let Some(first) = nodes.first_mut().filter(|e| e.get("failed").is_none()) {
                        if let Some(items) = item.value.as_array() {
                            first["output"] = items.borrow()
                                [parts.iter().position(|p| p.error.is_some()).unwrap()]
                            .to_value();
                        }
                    }
                }
            }
        }
        return;
    }
    let merge_items = t.pass_through
        && item
            .value
            .as_array()
            .is_some_and(|items| items.borrow().iter().all(Variable::is_object));
    if !looping {
        item.facts = parts[0].facts.take();
        if matches!(step.op, Op::Call) {
            if let Some(key) = &t.input_field {
                item.facts["scope"] = pointer(key).into();
                if step.selector.is_none() || key.starts_with('$') {
                    item.facts["selected"] = item.value.to_value();
                }
            }
        }
    } else {
        let field = step
            .select
            .as_ref()
            .and_then(|s| s.code.as_ref().ok()?.path())
            .map(pointer);
        match &step.op {
            Op::Project(expr) if (expr.repeated || parts.len() == 1) && !parts.is_empty() => {
                item.facts["results"] = Value::Array(
                    parts
                        .iter_mut()
                        .map(|p| p.facts["results"].take())
                        .collect(),
                );
                if merge_items {
                    if let Some(path) = field {
                        item.facts["items"] = path.into();
                    }
                }
            }
            Op::Project(_) if !parts.is_empty() => {
                let mut columns = Map::new();
                for part in parts.iter_mut() {
                    if let Some(values) = part.facts["results"].as_object() {
                        for (key, value) in values {
                            if let Value::Array(list) = columns
                                .entry(key.clone())
                                .or_insert_with(|| Value::Array(vec![]))
                            {
                                list.push(value.clone());
                            }
                        }
                    }
                }
                if !columns.is_empty() {
                    item.facts["resultColumns"] = Value::Object(columns);
                }
                if merge_items {
                    if let Some(path) = field {
                        item.facts["items"] = path.into();
                    }
                }
            }
            Op::Table(_) => {
                item.facts["rowsPerItem"] = super::series::series(
                    parts
                        .iter_mut()
                        .map(|p| {
                            if p.facts["rows"].is_null() {
                                json!([])
                            } else {
                                p.facts["rows"].take()
                            }
                        })
                        .collect(),
                );
                if let Some(path) = field.filter(|p| !p.starts_with("/$")) {
                    item.facts["items"] = path.into();
                }
            }
            Op::Call => {
                if field.is_none() {
                    if let Some(items) = item.value.as_array() {
                        for (part, value) in parts.iter_mut().zip(items.borrow().iter()) {
                            if let Some(nodes) = part.facts["sub"]["nodes"].as_array_mut() {
                                if let Some(first) =
                                    nodes.first_mut().filter(|e| e.get("failed").is_none())
                                {
                                    first["output"] = value.to_value();
                                }
                            }
                        }
                    }
                }
                let paths: Vec<_> = parts
                    .iter_mut()
                    .filter_map(|p| p.facts.get_mut("sub").map(Value::take))
                    .collect();
                if !paths.is_empty() {
                    if let Some(path) = field {
                        item.facts["items"] = path.into();
                    }
                }
                item.facts["loop"] = encode(paths);
            }
            _ => item.facts["loop"] = json!([]),
        }
    }
    if (item.facts.get("results").is_some() || item.facts.get("resultColumns").is_some())
        && t.output_path.is_some()
    {
        item.facts["resultsAt"] = pointer(t.output_path.as_deref().unwrap_or_default()).into();
    }
}
