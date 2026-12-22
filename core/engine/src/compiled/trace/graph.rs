use super::{
    api::TraceDocument, frontier::Frontier, patch::Patch, Facts, Pointer, ResultField, Series,
};
use crate::compiled::{
    access::{Fields, View},
    compiler::graph::{Stage, Transform},
    program::*,
};
use serde::{Serialize, Serializer};
use serde_json::{json, Map, Value};
use std::{sync::Arc, time::Duration};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Kind {
    Input,
    Output,
    #[serde(rename = "expression")]
    Assign,
    #[serde(rename = "table")]
    Rows,
    #[serde(rename = "switch")]
    Route,
    #[serde(rename = "decision")]
    Call,
    Function,
    Custom,
}
#[derive(Debug)]
pub(super) struct Keys {
    pub repeated: bool,
    overlap: bool,
    parents: Vec<Arc<str>>,
    top_level: bool,
}
#[derive(Debug)]
pub(crate) struct Metadata {
    pub(super) kind: Kind,
    id: Arc<str>,
    name: Arc<str>,
    pub(super) assignment: Option<Keys>,
    pub(super) input_field: Option<Arc<str>>,
    pub(super) selector: Option<Arc<str>>,
    pub(super) output_path: Option<Arc<str>>,
    pub(super) looping: bool,
    pass_through: bool,
}
impl Metadata {
    pub fn compile(
        id: &Arc<str>,
        name: &Arc<str>,
        op: &Instruction,
        t: &Transform,
        path: Option<&str>,
    ) -> Self {
        let mut assignment = None;
        let kind = match op {
            Instruction::Bind(Port::Input) => Kind::Input,
            Instruction::Bind(Port::Output) => Kind::Output,
            Instruction::Host(HostCall::Custom(_)) => Kind::Custom,
            Instruction::Host(HostCall::JavaScript(_)) => Kind::Function,
            Instruction::Call(_) => Kind::Call,
            Instruction::Switch(s) if matches!(s.mode, Dispatch::Route { .. }) => Kind::Route,
            Instruction::Switch(_) => Kind::Rows,
            Instruction::Assign(p) => {
                let under = |a: &Field, b: &Field| {
                    a.path
                        .strip_prefix(b.path.key.as_ref())
                        .is_some_and(|s| s.starts_with('.'))
                };
                assignment = Some(Keys {
                    repeated: p.repeated,
                    overlap: p
                        .fields
                        .iter()
                        .enumerate()
                        .any(|(i, e)| p.fields[..i].iter().any(|old| under(old, e))),
                    top_level: p.fields.iter().any(|e| e.path.parts().len() == 1),
                    parents: p
                        .fields
                        .iter()
                        .filter(|e| p.assembled && p.fields.iter().any(|next| under(next, e)))
                        .map(|e| e.path.key.clone())
                        .collect(),
                });
                Kind::Assign
            }
            Instruction::Assert(_) => unreachable!(),
        };
        Self {
            kind,
            id: id.clone(),
            name: name.clone(),
            assignment,
            input_field: t.input_field.clone(),
            selector: path.map(Arc::from),
            output_path: t.output_path.as_ref().map(|w| w.key.clone()),
            looping: t.iteration != Iteration::Once,
            pass_through: t.pass_through,
        }
    }
}
#[derive(Debug, Clone)]
pub(crate) struct Event {
    meta: Arc<Metadata>,
    perf: u64,
    error: Option<String>,
    body: Body,
}
#[derive(Debug, Clone, Default)]
enum Body {
    #[default]
    Empty,
    Fields {
        facts: Facts,
        images: Option<Box<(Value, Value)>>,
        scalar: bool,
    },
    Scope {
        facts: Facts,
        before: Value,
        after: Value,
        sources: Vec<Arc<str>>,
        compact: bool,
        batch: bool,
    },
}
#[derive(Debug)]
pub(crate) struct GraphEvents(pub Vec<Event>);
impl GraphEvents {
    pub(super) fn nodes(&self) -> Value {
        let mut frontier = Frontier::default();
        Value::Array(self.0.iter().map(|e| e.encode(&mut frontier)).collect())
    }
}
impl Serialize for GraphEvents {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut frontier = Frontier::default();
        let mut seq = s.serialize_seq(Some(self.0.len()))?;
        for event in &self.0 {
            if matches!(event.body, Body::Empty) {
                seq.serialize_element(&Header::from(event))?;
            } else {
                seq.serialize_element(&event.encode(&mut frontier))?;
            }
        }
        seq.end()
    }
}
#[derive(Serialize)]
struct Header<'a> {
    id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    perf: u64,
    #[serde(rename = "type")]
    kind: Kind,
}
impl<'a> From<&'a Event> for Header<'a> {
    fn from(e: &'a Event) -> Self {
        let m = &e.meta;
        Self {
            id: &m.id,
            name: (m.id != m.name).then_some(&m.name),
            perf: e.perf,
            kind: m.kind,
        }
    }
}
impl Event {
    pub fn result_rows(&self) -> bool {
        matches!(
            &self.body,
            Body::Scope {
                facts: Facts::Results { repeated: true, .. },
                ..
            }
        )
    }
    pub fn request(&self) -> Option<(&str, &Value)> {
        if let Body::Scope { after, .. } = &self.body {
            Some((&self.meta.id, after))
        } else {
            None
        }
    }
    pub fn empty(step: &Stage, elapsed: Duration) -> Self {
        Self {
            meta: step.binding.meta.clone(),
            perf: elapsed.as_micros() as u64,
            error: None,
            body: Body::Empty,
        }
    }
    pub fn record(
        step: &Stage,
        elapsed: Duration,
        facts: Facts,
        error: Option<String>,
        before: Value,
        after: Value,
        sources: Vec<Arc<str>>,
        compact: bool,
        batch: bool,
    ) -> Self {
        Self {
            error,
            body: Body::Scope {
                facts,
                before,
                after,
                sources,
                compact,
                batch,
            },
            ..Self::empty(step, elapsed)
        }
    }
    pub fn fields(
        step: &Stage,
        input: View,
        fields: &Fields,
        row: usize,
        sub: Option<TraceDocument>,
        error: Option<&crate::EvaluationError>,
        elapsed: Duration,
    ) -> Self {
        let meta = &step.binding.meta;
        let error = match error {
            Some(crate::EvaluationError::NodeError { source, .. }) => Some(source.to_string()),
            _ => None,
        };
        let scalar = match input {
            View::Records(v) => !v[row].is_object() && !v[row].is_array(),
            View::Json(v) => !v[row].is_object() && !v[row].is_array(),
            _ => false,
        };
        let facts = if meta.looping {
            Self::list(fields, row)
        } else if let Some(doc) = sub {
            Facts::Call(doc)
        } else if meta.kind == Kind::Assign && error.is_none() {
            Self::results_at(fields, row)
        } else {
            Facts::None
        };
        let images = (meta.kind != Kind::Assign && error.is_none()).then(|| {
            let after = Self::image(fields, row);
            let overlaps = |path: &str| {
                after
                    .get(path.split('.').next().unwrap_or_default())
                    .is_some()
            };
            let mut before = json!({});
            match input {
                View::Json(v) => before = v[row].clone(),
                View::Selected { .. } | View::Output(_) | View::Scopes(_) => {
                    before = input.materialize(row).to_value()
                }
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
                            let col = col.resolved();
                            if col.valid(row) {
                                Self::put(&mut before, key, col.variable(row).to_value());
                            }
                        }
                    }
                }
            }

            Box::new((before, after))
        });
        Self {
            error,
            body: Body::Fields {
                facts,
                images,
                scalar,
            },
            ..Self::empty(step, elapsed)
        }
    }
    fn results_at(fields: &Fields, row: usize) -> Facts {
        Facts::Results {
            repeated: false,
            fields: fields
                .iter()
                .map(|(key, col)| ResultField {
                    key: key.clone(),
                    id: key.clone(),
                    value: col.value(row).to_value(),
                })
                .collect(),
        }
    }
    fn list(fields: &Fields, row: usize) -> Facts {
        let Some((offsets, child)) = fields.first().and_then(|(_, col)| col.items()) else {
            return Facts::None;
        };
        let parts = (offsets[row] as usize..offsets[row + 1] as usize)
            .map(|i| {
                child.traces().and_then(|t| t.document(i)).map_or_else(
                    || Self::results_at(&child.columns, i),
                    |d| Facts::Call(d.clone()),
                )
            })
            .collect();
        Facts::Parts {
            selected: Value::Null,
            parts,
            failed: None,
            merge: false,
        }
    }
    fn encode(&self, frontier: &mut Frontier) -> Value {
        let step = &self.meta;
        let mut event = serde_json::to_value(Header::from(self)).expect("trace header");
        match &self.body {
            Body::Empty => {}
            Body::Fields {
                facts,
                images,
                scalar,
            } => {
                facts.encode(step, &mut event);
                if *scalar {
                    event["input"] = json!({})
                }
                if step.looping {
                    Self::results(&mut event, &Value::Null)
                }
                if let Some(error) = &self.error {
                    event["error"] = error.clone().into();
                    event["failed"] = true.into()
                } else if let Some(pair) = images {
                    let (before, after) = pair.as_ref();
                    if before != after {
                        event["output"] = if before.as_object().is_some_and(Map::is_empty)
                            && after
                                .as_object()
                                .is_some_and(|m| m.keys().all(|k| !k.starts_with('$')))
                        {
                            Patch::literal(after)
                        } else {
                            Series::pack(Patch::change(before, after, false))
                        };
                    }
                } else if !step.looping {
                    Self::results(&mut event, &Value::Null)
                }
            }
            Body::Scope {
                facts,
                before,
                after,
                sources,
                compact,
                batch,
            } => {
                let compact = *compact || frontier.rebuilt(sources, before);
                let explicit = frontier.input(before, sources.clone());
                facts.encode(step, &mut event);
                event = self.scope(event, before, after, compact, *batch);
                if let Some(input) = explicit {
                    event["input"] = input
                }
                if let Some((_, request)) = frontier.request() {
                    Self::results(&mut event, request)
                }
                frontier.push(step.id.clone(), after.clone());
            }
        }
        event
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
                        .map(|j| Self::image(&child.columns, j))
                        .collect(),
                ),
                None => col.value(row).to_value(),
            };
            if path.is_empty() {
                return value;
            }
            if !value.is_null() || path.contains('.') {
                Self::put(&mut after, path, value);
            }
        }
        after
    }

    fn scope(
        &self,
        mut event: Value,
        before: &Value,
        after: &Value,
        compact: bool,
        batch_input: bool,
    ) -> Value {
        let step = &self.meta;
        if step.kind == Kind::Call && !step.looping {
            if let Some(key) = step.input_field.as_deref() {
                if before.pointer(&Pointer::encode(key)).is_none() {
                    event.as_object_mut().unwrap().remove("scope");
                    let selected = event.get("selected").cloned().unwrap_or_default();
                    if let Some(nodes) = event
                        .get_mut("sub")
                        .and_then(|s| s.get_mut("nodes"))
                        .and_then(Value::as_array_mut)
                    {
                        if let Some(first) = nodes.first_mut().filter(|e| e.get("failed").is_none())
                        {
                            first["output"] = selected;
                        }
                    }
                    event.as_object_mut().unwrap().remove("selected");
                }
            }
        }
        if let Some(error) = &self.error {
            event["error"] = json!(error);
            event["failed"] = true.into();
            return event;
        }
        if matches!(step.kind, Kind::Input | Kind::Output | Kind::Route) {
            return event;
        }
        let has_results = event.get("results").is_some() || event.get("resultColumns").is_some();

        if has_results
            && Self::expression_output(step, before, after, &mut event, compact, batch_input)
        {
            return event;
        }
        if step.kind == Kind::Function {
            if after != &json!({}) {
                let mut best = Patch::change(&json!({}), after, false);
                if after.is_object() && before.is_object() {
                    let mut patch = Patch::change(before, after, true);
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
        if step.kind == Kind::Rows && !step.pass_through {
            event["output"] = Patch::literal_value(after);
            return event;
        }
        if before != after
            || has_results
            || (step.kind == Kind::Assign
                && event.get("loop").is_some()
                && !step.pass_through
                && step.input_field.is_none()
                && !compact)
        {
            event["output"] = Patch::change(
                before,
                after,
                has_results
                    || (step.pass_through
                        && !compact
                        && matches!(step.kind, Kind::Rows | Kind::Assign)),
            );
            if step.kind == Kind::Call
                && event["output"].get("$delete").is_some()
                && after.is_object()
            {
                let mut patch = Patch::change(&json!({}), after, true);
                patch["$from"] = "empty".into();
                if patch.to_string().len() < event["output"].to_string().len() {
                    event["output"] = patch;
                }
            }
            if has_results && event["output"].is_object() {
                if step.looping {
                    if let Some(key) = step.output_path.as_deref().map(Pointer::encode) {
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
            Value::Object(o) => o.values().any(Self::has_null),
            Value::Array(a) => a.iter().any(Self::has_null),
            _ => false,
        }
    }
    fn removed_items(event: &Value, after: &Value) -> Option<Vec<String>> {
        let prefix = event["resultsAt"].as_str()?;
        let out = after.pointer(prefix)?.as_array()?;
        let mut removed = vec![];
        if let Some(rows) = event.get("results").and_then(Value::as_array) {
            for (i, row) in rows.iter().enumerate() {
                for (key, value) in row.as_object()? {
                    if value.is_null() && out.get(i)?.pointer(&Pointer::encode(key)).is_none() {
                        removed.push(format!("{prefix}/{i}{}", Pointer::encode(key)));
                    }
                }
            }
            return Some(removed);
        }
        for (key, values) in event["resultColumns"].as_object()? {
            for (i, value) in values.as_array()?.iter().enumerate() {
                if value.is_null() && out.get(i)?.pointer(&Pointer::encode(key)).is_none() {
                    removed.push(format!("{prefix}/{i}{}", Pointer::encode(key)));
                }
            }
        }
        Some(removed)
    }
    fn results(event: &mut Value, request: &Value) {
        for key in ["results", "resultColumns"] {
            if let Some(values) = event.get_mut(key) {
                if let Some(obj) = values.as_object_mut() {
                    for (name, v) in obj {
                        if v.as_array().is_some_and(|a| a.len() >= 8)
                            && request.get(name) == Some(v)
                        {
                            *v = json!({"$ref":format!("request{}",Pointer::encode(name))});
                        } else {
                            *v = Patch::literal(v);
                        }
                    }
                } else {
                    *values = Patch::literal(values);
                }
            }
        }
        if let Some(output) = event.get_mut("output") {
            *output = Series::pack(output.take());
        }
    }

    fn expression_output(
        step: &Metadata,
        before: &Value,
        after: &Value,
        event: &mut Value,
        compact: bool,
        batch_input: bool,
    ) -> bool {
        if !step.pass_through {
            if let Some(p) = &step.assignment {
                let overlap = p.overlap;
                let blocked = p.parents.iter().any(|key| {
                    event["results"]
                        .get(key.as_ref())
                        .is_some_and(|v| !v.is_object())
                });
                if overlap || blocked {
                    event["output"] = after.clone();
                }
            }
            return true;
        }
        if let Some(p) = &step.assignment {
            if p.repeated && !step.looping {
                let mut result = json!({});
                if let Some(rows) = event["results"].as_array() {
                    for row in rows {
                        if let Some(path) = row["key"].as_str() {
                            Self::put(&mut result, path, row["value"].clone());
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
                    Self::put(&mut result, k, v.clone());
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
            && keys.is_some_and(Self::has_null)
            && step.assignment.as_ref().is_some_and(|pr| pr.top_level)
        {
            if let Some(mut removed) = Self::removed_items(event, after) {
                event["output"] = json!({"$from":"input+items+results"});
                if !removed.is_empty() {
                    removed.sort();
                    event["output"]["$delete"] = json!(removed);
                }
                return true;
            }
        }
        if !keys.is_some_and(Self::has_null)
            && !(step.pass_through
                && step.looping
                && event.get("items").is_none()
                && !step
                    .input_field
                    .as_deref()
                    .is_some_and(|k| before.pointer(&Pointer::encode(k)).is_some()))
        {
            event["output"] = json!({"$from":if event.get("items").is_some(){"input+items+results"}else{"input+results"}});
            return true;
        }
        false
    }
}
