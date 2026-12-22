use super::{
    graph::{Kind, Metadata},
    Facts, Pointer, Series,
};
use crate::{
    compiled::{compiler::graph::Stage, runtime::transform::Item},
    Variable,
};
use serde_json::{json, Map, Value};
impl Facts {
    pub fn transform(step: &Stage, selected: &Variable, parts: &mut [Item], looping: bool) -> Self {
        let meta = &step.binding.meta;
        let failed = parts.iter().position(|p| p.error.is_some());
        if failed.is_some() && meta.kind != Kind::Call {
            return Self::None;
        }
        let merge = step.binding.transform.pass_through
            && selected
                .as_array()
                .is_some_and(|a| a.borrow().iter().all(Variable::is_object));
        if !looping && meta.kind != Kind::Call {
            return std::mem::take(&mut parts[0].facts);
        }
        let selected = if meta.kind == Kind::Call
            && (meta.selector.is_none()
                || failed.is_some()
                || meta
                    .input_field
                    .as_deref()
                    .is_some_and(|k| k.starts_with('$')))
        {
            selected.to_value()
        } else {
            Value::Null
        };
        Self::Parts {
            selected,
            parts: parts
                .iter_mut()
                .map(|p| std::mem::take(&mut p.facts))
                .collect(),
            failed,
            merge,
        }
    }
    pub(super) fn encode(&self, step: &Metadata, out: &mut Value) {
        match self {
            Self::None => {}
            Self::Branches(v) => out["branches"] = json!(v),
            Self::Log(v) => out["log"] = v.clone(),
            Self::Data(v) => out["data"] = v.clone(),
            Self::Hits(v) => out["rows"] = json!(v),
            Self::Call(doc) => {
                let mut nodes = doc.nodes();
                if let Some(list) = nodes.as_array_mut() {
                    for v in list.iter_mut().filter_map(Value::as_object_mut) {
                        v.remove("error");
                    }
                }
                out["sub"] = Value::Object(Map::from_iter([("nodes".into(), nodes)]));
            }
            Self::Results { fields, repeated } => {
                out["results"] = if *repeated {
                    json!(fields)
                } else {
                    Value::Object(
                        fields
                            .iter()
                            .map(|f| (f.key.to_string(), f.value.clone()))
                            .collect(),
                    )
                }
            }
            Self::Parts {
                selected,
                parts,
                failed,
                merge,
            } => {
                if let Some(i) = failed {
                    parts[*i].encode(step, out);
                    if out.get("sub").is_some() {
                        if let Some(key) = step
                            .input_field
                            .as_deref()
                            .filter(|_| step.selector.is_some())
                        {
                            out["scope"] = Pointer::encode(key).into()
                        }
                        if step.looping {
                            Self::input(out, &selected[*i])
                        }
                    }
                    return;
                }
                if !step.looping {
                    parts[0].encode(step, out);
                    if let Some(key) = &step.input_field {
                        out["scope"] = Pointer::encode(key).into();
                        if step.selector.is_none() || key.starts_with('$') {
                            out["selected"] = selected.clone()
                        }
                    }
                } else {
                    let field = step.selector.as_deref().map(Pointer::encode);
                    match step.kind {
                        Kind::Assign if !parts.is_empty() => {
                            if parts.len() == 1
                                || step.assignment.as_ref().is_some_and(|p| p.repeated)
                            {
                                out["results"] = Value::Array(
                                    parts
                                        .iter()
                                        .map(|part| {
                                            let mut v = json!({});
                                            part.encode(step, &mut v);
                                            v["results"].take()
                                        })
                                        .collect(),
                                );
                            } else {
                                let mut columns = Map::new();
                                for part in parts {
                                    if let Self::Results { fields, .. } = part {
                                        for f in fields {
                                            if let Value::Array(list) = columns
                                                .entry(f.key.to_string())
                                                .or_insert_with(|| Value::Array(vec![]))
                                            {
                                                list.push(f.value.clone());
                                            }
                                        }
                                    }
                                }
                                if !columns.is_empty() {
                                    out["resultColumns"] = Value::Object(columns)
                                }
                            }
                            if *merge {
                                if let Some(key) = field {
                                    out["items"] = key.into()
                                }
                            }
                        }
                        Kind::Rows => {
                            out["rowsPerItem"] = Series::series(
                                parts
                                    .iter()
                                    .map(|p| {
                                        if let Self::Hits(h) = p {
                                            json!(h)
                                        } else {
                                            json!([])
                                        }
                                    })
                                    .collect(),
                            );
                            if let Some(path) = field.filter(|p| !p.starts_with("/$")) {
                                out["items"] = path.into()
                            }
                        }
                        Kind::Call => {
                            let paths: Vec<_> = parts
                                .iter()
                                .enumerate()
                                .filter_map(|(i, p)| {
                                    let mut event = json!({});
                                    p.encode(step, &mut event);
                                    if field.is_none() {
                                        Self::input(&mut event, &selected[i])
                                    }
                                    event.get_mut("sub").map(Value::take)
                                })
                                .collect();
                            if !paths.is_empty() {
                                if let Some(path) = field {
                                    out["items"] = path.into()
                                }
                            }
                            out["loop"] = Self::paths(paths);
                        }
                        _ => out["loop"] = json!([]),
                    }
                }
            }
        }
        if (out.get("results").is_some() || out.get("resultColumns").is_some())
            && step.output_path.is_some()
        {
            out["resultsAt"] = Pointer::encode(step.output_path.as_deref().unwrap()).into()
        }
    }
    fn input(event: &mut Value, value: &Value) {
        if let Some(first) = event
            .get_mut("sub")
            .and_then(|v| v.get_mut("nodes"))
            .and_then(Value::as_array_mut)
            .and_then(|v| v.first_mut())
            .filter(|n| n.get("failed").is_none())
        {
            first["output"] = value.clone();
        }
    }
    fn paths(mut paths: Vec<Value>) -> Value {
        if paths.len() < 2 {
            return Value::Array(paths);
        }
        let mut timings = vec![];
        for path in &mut paths {
            Self::strip(path, &mut timings);
        }
        let mut out = if paths[1..].iter().all(|p| *p == paths[0]) {
            let n = paths.len();
            json!({"iterations":n,"path":paths.remove(0)})
        } else {
            let mut out = json!({});
            out["iterationPaths"] = Series::series(paths);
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
                Self::strip(sub, timings);
                let mut child = json!({});
                child["path"] = sub.take();
                *sub = child;
            }
            if let Some(body) = node.get_mut("loop") {
                match body {
                    Value::Array(items) => {
                        for item in items.iter_mut() {
                            Self::strip(item, timings);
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
}
