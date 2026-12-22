use super::*;
use crate::model::{
    DecisionNode, DecisionNodeKind as Kind, DecisionTableContent, DecisionTableHitPolicy,
    TransformAttributes, TransformExecutionMode,
};
use serde::{Serialize, Serializer};
use serde_json::{json, Value};

/// Values retained at their publication point. Paths and expression ids
/// remain attached to the original source, including repeated assignments.
#[derive(Debug, Clone, Default)]
pub struct Trace {
    policy: bool,
    events: Vec<Event>,
}
#[derive(Debug, Clone)]
pub(super) enum Event {
    Node(NodeEvent),
    Execution(Execution),
}
#[derive(Debug, Clone, Default)]
pub(super) struct Observation {
    pub detailed: bool,
    pub steps: Vec<(Name, Vec<lane::ExpressionStep>)>,
    pub writes: Vec<(Name, Variable)>,
    pub conditions: Vec<bool>,
    pub hits: Vec<usize>,
    pub failed: Vec<(usize, usize)>,
    pub evaluated: Vec<(usize, usize)>,
    pub references: Vec<(Name, Variable)>,
    pub sub: Option<Trace>,
    pub items: Vec<Observation>,
    pub details: Option<Variable>,
}
#[derive(Debug, Clone)]
pub(super) struct NodeEvent {
    pub model: Arc<DecisionNode>,
    pub incoming: Vec<Name>,
    pub slots: (Slot, Slot),
    pub values: std::cell::OnceCell<NodeValues>,
    pub error: Option<String>,
    pub perf: u64,
    pub detail: Observation,
}
#[derive(Debug, Clone)]
pub(super) struct NodeValues {
    input: Variable,
    output: Variable,
}

impl NodeEvent {
    pub(super) fn resolve(&self, data: &Storage, row: usize) {
        self.values.get_or_init(|| {
            if let Some(sub) = &self.detail.sub {
                sub.resolve(data, row)
            }
            let input = data.at(self.slots.0, row).materialize();
            let input = if matches!(self.model.kind, Kind::InputNode { .. }) {
                input.deep_clone()
            } else {
                input
            };
            NodeValues {
                input,
                output: data.at(self.slots.1, row).materialize(),
            }
        });
    }
}

// A trace can escape the owning frame only after resolution.
impl std::ops::Deref for NodeEvent {
    type Target = NodeValues;
    fn deref(&self) -> &NodeValues {
        self.values.get().expect("trace resolved before export")
    }
}

#[derive(Debug, Clone)]
pub(super) struct Execution {
    id: Name,
    policy: Option<Name>,
    kind: &'static str,
    member: Option<(Name, bool)>,
    reads: Vec<Name>,
    operands: Vec<Name>,
    detail: Observation,
    shape: Option<(usize, usize)>,
    collected: Vec<Name>,
    fields: Vec<Name>,
    others: Vec<Execution>,
}

impl Serialize for Trace {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.document(false).serialize(s)
    }
}
impl Trace {
    pub(super) fn new(policy: bool) -> Self {
        Self {
            policy,
            events: vec![],
        }
    }
    pub(super) fn resolve(&self, data: &Storage, row: usize) {
        for event in &self.events {
            if let Event::Node(n) = event {
                n.resolve(data, row)
            }
        }
    }
    pub(super) fn record(&mut self, event: Event) {
        self.events.push(event)
    }
    pub(super) fn len(&self) -> usize {
        self.events.len()
    }
    pub(super) fn split(&mut self, at: usize) -> Self {
        Self {
            policy: false,
            events: self.events.split_off(at),
        }
    }
    pub(super) fn take_execution(&mut self) -> Option<Execution> {
        match self.events.pop()? {
            Event::Execution(e) => Some(e),
            _ => None,
        }
    }
    /// Standalone by default. With documents, read sets may be reconstructed
    /// from the supplied policy sources.
    pub fn document(&self, documents: bool) -> Value {
        if self.policy {
            let mut doc = json!({"version":1,"kind":"policy","engine":crate::ENGINE_VERSION});
            let mut requires = vec![];
            if documents {
                requires.push("documents")
            }
            let mut body: Vec<_> = self
                .events
                .iter()
                .filter_map(|event| match event {
                    Event::Execution(e) => Some(e.wire(documents)),
                    _ => None,
                })
                .collect();
            let mut absent = vec![];
            for key in ["reads", "operands"] {
                let flag = format!("{key}Absent");
                if body.len() > 1 && body.iter().all(|v| v[&flag] == true) {
                    absent.push(key);
                    for v in &mut body {
                        if let Some(obj) = v.as_object_mut() {
                            obj.remove(&flag);
                        }
                    }
                }
            }
            if !absent.is_empty() {
                requires.push("absent-default");
                doc["absent"] = json!(absent)
            }
            if !requires.is_empty() {
                doc["requires"] = json!(requires)
            }
            doc["executions"] = Value::Array(body);
            doc
        } else {
            let mut features = false;
            let mut doc = self.graph(&mut features);
            doc["version"] = json!(1);
            doc["kind"] = json!("graph");
            let mut requirements = vec![];
            if features {
                requirements.push("result-rows")
            }
            let mut steps = vec![];
            self.write_steps("", &mut steps);
            if !steps.is_empty() {
                requirements.push("steps");
                doc["steps"] = Value::Array(steps)
            }
            if !requirements.is_empty() {
                doc["requires"] = json!(requirements)
            }
            doc
        }
    }
    fn write_steps(&self, scope: &str, dst: &mut Vec<Value>) {
        for event in &self.events {
            let Event::Node(n) = event else { continue };
            let detail = &n.detail;
            if let Some(sub) = &detail.sub {
                sub.write_steps(&format!("{scope}/{}", n.model.id), dst)
            }
            for (i, item) in detail.items.iter().enumerate() {
                if let Some(sub) = &item.sub {
                    sub.write_steps(&format!("{scope}/{}/{i}", n.model.id), dst)
                }
            }
            if detail.steps.is_empty() && detail.items.iter().all(|it| it.steps.is_empty()) {
                continue;
            }
            let mut v = json!({"node":n.model.id});
            if !scope.is_empty() {
                v["in"] = json!(scope)
            }
            let encode = |steps: &[lane::ExpressionStep]| {
                Value::Array(
                    steps
                        .iter()
                        .map(|s| {
                            let mut row = json!({"expr":s.expression});
                            let repeated = s.repeated || s.values.len() != 1;
                            let values = if repeated {
                                json!(s.values)
                            } else {
                                json!(s.values[0])
                            };
                            row[if repeated { "values" } else { "value" }] = Wire::encoded(values);
                            row
                        })
                        .collect(),
                )
            };
            for (key, steps) in &detail.steps {
                v["keys"][key.as_ref()] = encode(steps)
            }
            let mut keys = vec![];
            for (key, _) in detail.items.iter().flat_map(|it| &it.steps) {
                if !keys.contains(&key) {
                    keys.push(key)
                }
            }
            for key in keys {
                let values: Vec<_> = detail
                    .items
                    .iter()
                    .map(|it| {
                        it.steps
                            .iter()
                            .find(|(k, _)| k == key)
                            .map_or(&[][..], |(_, s)| s.as_slice())
                    })
                    .collect();
                let first = values[0];
                if values.len() > 1
                    && !first.is_empty()
                    && values.iter().all(|row| {
                        row.len() == first.len()
                            && row.iter().zip(first).all(|(s, t)| {
                                s.expression == t.expression && s.values.len() == 1 && !s.repeated
                            })
                    })
                {
                    v["columns"][key.as_ref()]=Value::Array(first.iter().enumerate().map(|(j,s)|json!({"expr":s.expression,"values":Wire::column(values.iter().map(|row|json!(row[j].values[0])).collect())})).collect())
                } else {
                    v["perItem"][key.as_ref()] =
                        Wire::column(values.into_iter().map(encode).collect())
                }
            }
            dst.push(v)
        }
    }
    fn graph(&self, features: &mut bool) -> Value {
        let mut nodes = Vec::new();
        let mut prior: Vec<&NodeEvent> = Vec::new();
        for event in &self.events {
            if let Event::Node(e) = event {
                nodes.push(e.wire(&prior, features));
                prior.push(e)
            }
        }
        let mut doc = json!({});
        doc["nodes"] = Value::Array(nodes);
        doc
    }
    /// Check the envelope and reserved markers without interpreting user
    /// literals, metadata, or expressions as directives.
    pub fn validate(doc: &Value) -> Result<(), String> {
        let body = match doc["kind"].as_str() {
            Some("graph") => "nodes",
            Some("policy") => "executions",
            _ => return Err("unknown trace kind".into()),
        };
        if doc["version"] != 1
            || !doc[body].is_array()
            || doc.get("context").is_some_and(|v| !v.is_object())
        {
            return Err("invalid trace envelope".into());
        }
        let mut required = vec![];
        if let Some(flags) = doc.get("requires") {
            for f in flags.as_array().ok_or("invalid requires")? {
                match f.as_str() {
                    Some(
                        key @ ("steps" | "result-rows" | "documents" | "redacted"
                        | "absent-default" | "truncated"),
                    ) => required.push(key),
                    _ => return Err("unsupported trace feature".into()),
                }
            }
        }
        if doc["truncated"] == true && !required.contains(&"truncated") {
            return Err("missing truncated feature".into());
        }
        Wire::check(&doc[body], body, &required, true)
    }
}

struct Wire;
impl Wire {
    fn check(v: &Value, key: &str, flags: &[&str], last: bool) -> Result<(), String> {
        if let Value::Array(a) = v {
            for (i, v) in a.iter().enumerate() {
                Self::check(v, key, flags, i + 1 == a.len())?
            }
        }
        if let Value::Object(map) = v {
            if map.contains_key("$literal") {
                return Ok(());
            }
            if let Some(marker) = map.get("$redacted") {
                if !flags.contains(&"redacted")
                    || marker != true
                    || map.keys().any(|k| k != "$redacted" && k != "reason")
                    || map.get("reason").is_some_and(|v| !v.is_string())
                {
                    return Err("invalid redaction".into());
                }
                return Ok(());
            }
            if let Some(marker) = map.get("$omitted") {
                if !flags.contains(&"truncated")
                    || map.len() != 1
                    || !marker.is_object()
                    || marker.get("iterations").is_some() && !matches!(key, "loop" | "results")
                    || marker.get("nodes").is_some() && (key != "nodes" || !last)
                {
                    return Err("invalid omission".into());
                }
                return Ok(());
            }
            for (k, v) in map {
                Self::check(v, k, flags, true)?
            }
        }
        Ok(())
    }
    fn path(name: &str) -> String {
        format!(
            "/{}",
            name.replace('~', "~0").replace('/', "~1").replace('.', "/")
        )
    }
    fn literal(v: Value) -> Value {
        if v.as_object()
            .is_some_and(|m| m.keys().any(|k| k.starts_with('$')))
        {
            let mut wrapper = json!({});
            wrapper["$literal"] = v;
            wrapper
        } else {
            v
        }
    }
    fn encoded(v: Value) -> Value {
        match v {
            Value::Array(items) => Self::column(items.into_iter().map(Self::encoded).collect()),
            Value::Object(mut obj) => {
                for v in obj.values_mut() {
                    if v.is_array() || v.is_object() {
                        *v = Self::encoded(v.take());
                    }
                }
                Self::literal(Value::Object(obj))
            }
            v => v,
        }
    }
    fn diff(path: &str, from: &Value, to: &Value, delta: &mut Value) {
        if from == to {
            return;
        }
        let next = |k: &str| format!("{path}/{}", k.replace('~', "~0").replace('/', "~1"));
        match (from, to) {
            (Value::Object(a), Value::Object(b)) => {
                for k in a.keys().filter(|k| !b.contains_key(*k)) {
                    if !delta["$delete"].is_array() {
                        delta["$delete"] = json!([])
                    }
                    delta["$delete"]
                        .as_array_mut()
                        .expect("delete list")
                        .push(json!(next(k)));
                }
                for (k, v) in b {
                    if let Some(old) = a.get(k) {
                        Self::diff(&next(k), old, v, delta)
                    } else {
                        if v.as_object().is_some_and(|o| o.len() == 1) {
                            Self::diff(&next(k), &json!({}), v, delta)
                        } else {
                            delta["$set"][next(k)] = Self::encoded(v.clone())
                        }
                    }
                }
            }
            (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
                for (i, (a, b)) in a.iter().zip(b).enumerate() {
                    Self::diff(&next(&i.to_string()), a, b, delta)
                }
            }
            _ => delta["$set"][path] = Self::encoded(to.clone()),
        }
    }
    fn output(input: &Variable, output: &Variable) -> Value {
        let to = json!(output);
        if !input.is_object() || !output.is_object() {
            return Self::encoded(to);
        }
        let mut delta = json!({});
        Self::diff("", &json!(input), &to, &mut delta);
        let whole = Self::encoded(to);
        if delta != json!({}) && delta.to_string().len() < whole.to_string().len() {
            delta
        } else {
            whole
        }
    }
    // Factor execution times out of repeated call paths. Walk only call
    // metadata, never arbitrary user objects with keys named "perf".
    fn path_times(doc: &mut Value, times: &mut Vec<Value>) {
        let Some(nodes) = doc["nodes"].as_array_mut() else {
            return;
        };
        for node in nodes {
            let Some(fields) = node.as_object_mut() else {
                continue;
            };
            if let Some(perf) = fields.remove("perf") {
                times.push(perf)
            }
            if let Some(sub) = fields.get_mut("sub") {
                if let Some(t) = sub.as_object_mut().and_then(|m| m.remove("timings")) {
                    if let Some(row) = t[0].as_array() {
                        times.extend(row.iter().cloned())
                    }
                } else {
                    Self::path_times(sub, times);
                    *sub = json!({"path":sub.take()});
                }
            }
        }
    }
    fn calls(mut docs: Vec<Value>) -> Value {
        if docs.len() < 2 {
            return Value::Array(docs);
        }
        let mut paths = Vec::new();
        let mut indices = Vec::new();
        let mut timings = Vec::new();
        let mut nested = false;
        for doc in &mut docs {
            let mut row = vec![];
            Self::path_times(doc, &mut row);
            nested |= doc["nodes"]
                .as_array()
                .is_some_and(|ns| ns.iter().any(|n| n.get("sub").is_some()));
            let index = paths.iter().position(|p| p == doc).unwrap_or_else(|| {
                paths.push(doc.take());
                paths.len() - 1
            });
            indices.push(json!(index));
            timings.push(Value::Array(row));
        }
        let mut out = json!({});
        out["timings"] = Value::Array(timings);
        if paths.len() == 1 {
            if nested {
                out["path"] = paths.pop().expect("one path")
            } else {
                out["paths"] = Value::Array(paths)
            }
            out["iterations"] = json!(indices.len())
        } else if nested && paths.len() == indices.len() {
            out["iterationPaths"] = Value::Array(paths)
        } else {
            out["paths"] = Self::column(paths);
            out["iterationPaths"] = Self::column(indices)
        }
        out
    }
    fn sequence(values: &[Value]) -> Option<(usize, Value)> {
        let (a, b) = (values[0].as_object()?, values[1].as_object()?);
        if a.len() != b.len() {
            return None;
        }
        let mut delta = json!({});
        for (key, start) in a {
            let next = b.get(key)?;
            if start != next {
                delta[key] = json!(next.as_i64()?.checked_sub(start.as_i64()?)?)
            }
        }
        let len = values
            .iter()
            .enumerate()
            .take_while(|(i, value)| {
                value.as_object().is_some_and(|v| {
                    v.len() == a.len()
                        && a.iter().all(|(key, start)| {
                            let Some(cur) = v.get(key) else { return false };
                            match delta.get(key).and_then(Value::as_i64) {
                                None => cur == start,
                                Some(step) => cur.as_i64().is_some_and(|n| {
                                    i128::from(n)
                                        == i128::from(start.as_i64().expect("integer series"))
                                            + *i as i128 * i128::from(step)
                                }),
                            }
                        })
                })
            })
            .count();
        (len > 2).then_some((len, delta))
    }
    fn column(values: Vec<Value>) -> Value {
        if values.len() < 3 {
            return Value::Array(values);
        }
        let mut runs: Vec<Value> = vec![];
        let mut unique: Vec<&Value> = Vec::new();
        let mut at = vec![];
        let mut i = 0;
        while i < values.len() {
            let n = values[i..].iter().take_while(|v| **v == values[i]).count();
            if n == 1 && values[i].is_object() && i + 2 < values.len() {
                if let Some((count, step)) = Self::sequence(&values[i..]) {
                    runs.push(Value::Array(vec![values[i].clone(), json!(count), step]));
                    i += count;
                    continue;
                }
            }
            if n > 1 {
                runs.push(Value::Array(vec![values[i].clone(), json!(n)]));
                i += n;
                continue;
            }
            if let (Some(x), Some(y)) = (
                values[i].as_i64(),
                values.get(i + 1).and_then(Value::as_i64),
            ) {
                if let Some(delta) = y.checked_sub(x) {
                    let len = values[i..]
                        .iter()
                        .enumerate()
                        .take_while(|(j, v)| {
                            v.as_i64().is_some_and(|k| {
                                i128::from(k) == i128::from(x) + *j as i128 * i128::from(delta)
                            })
                        })
                        .count();
                    if len > 2 {
                        runs.push(json!([x, len, delta]));
                        i += len;
                        continue;
                    }
                }
            }
            runs.push(Value::Array(vec![values[i].clone()]));
            i += 1;
        }
        for v in &values {
            let idx = unique.iter().position(|p| *p == v).unwrap_or_else(|| {
                unique.push(v);
                unique.len() - 1
            });
            at.push(idx);
            if unique.len() > 128 {
                break;
            }
        }
        let pick = (at.len() == values.len()
            && unique.len() < values.len()
            && (unique.len() < 10 || !values[0].is_number()))
        .then(|| {
            let mut pick = json!({"at":at});
            pick["$pick"] = Value::Array(unique.into_iter().cloned().collect());
            pick
        });
        let runs = (runs.len() < values.len()).then(|| {
            let mut candidate = json!({});
            candidate["$runs"] = Value::Array(runs);
            candidate
        });
        if runs.is_none() && pick.is_none() {
            return Value::Array(values);
        }
        let mut best = Value::Array(values);
        let mut size = best.to_string().len();
        for alternative in runs.into_iter().chain(pick) {
            let bytes = alternative.to_string().len();
            if bytes + 4 < size {
                size = bytes;
                best = alternative
            }
        }
        best
    }
}
impl NodeEvent {
    fn results(&self, detail: &Observation, features: &mut bool) -> Value {
        let Kind::ExpressionNode { content } = &self.model.kind else {
            return Value::Null;
        };
        let mut result = json!({});
        for (key, value) in &detail.writes {
            if result.get(key.as_ref()).is_some() {
                *features = true;
                return Value::Array(content.expressions.iter().filter(|x|!x.key.is_empty()&&!x.value.is_empty()).zip(&detail.writes).map(|(x,(k,v))|json!({"id":x.id,"key":k,"value":Wire::literal(json!(v))})).collect());
            }
            let data = json!(value);
            result[key.as_ref()] = if let Some(items) = data.as_array().filter(|items| {
                items.len() == 2
                    && items[0] == items[1]
                    && items[0].is_object()
                    && items[0].to_string().len() > 24
            }) {
                json!([items[0],{"$ref":"self/0"}])
            } else {
                Wire::encoded(data)
            }
        }
        result
    }
    fn rule(table: &DecisionTableContent, i: usize, detail: &Observation) -> Value {
        let source = &table.rules[i];
        let mut cells = json!({});
        let mut refs = json!({});
        for f in table.inputs.iter() {
            if let (Some(field), Some(value)) = (&f.field, source.get(&f.id)) {
                if field.starts_with('$') || field.contains('(') {
                    cells[format!("{field}[{}]", f.id)] = json!(value);
                    if let Some((_, v)) = detail.references.iter().find(|(k, _)| k == field) {
                        refs[field.as_ref()] = json!(v)
                    }
                } else {
                    cells[f.id.as_ref()] = json!(value)
                }
            }
        }
        let mut rule = json!({"id":source.get("_id").cloned().unwrap_or_default(),"cells":Wire::literal(cells),"index":i});
        if let Some(description) = source.get("_description") {
            rule["description"] = json!(description)
        }
        if refs != json!({}) {
            rule["references"] = Wire::literal(refs)
        }
        rule
    }
    fn wire(&self, previous: &[&Self], features: &mut bool) -> Value {
        let mut v = json!({"id":self.model.id,"perf":self.perf});
        if self.model.name != self.model.id {
            v["name"] = json!(self.model.name)
        }
        let detail = &self.detail;
        let kind = &self.model.kind;
        if let Some(last) = previous.last() {
            let consecutive = self.incoming.len() > 1
                && self
                    .incoming
                    .iter()
                    .zip(previous.iter().rev())
                    .all(|(id, e)| *id == e.model.id);
            if (!consecutive && last.output != self.input)
                || (matches!(last.model.kind, Kind::SwitchNode { .. })
                    && last.incoming.first().is_some_and(|id| {
                        previous
                            .iter()
                            .rev()
                            .nth(1)
                            .is_some_and(|p| *id != p.model.id)
                    }))
            {
                let literal = Wire::encoded(json!(self.input));
                let merge = json!({"$merge":self.incoming});
                let mut resolved = None;
                for id in &self.incoming {
                    if let Some(node) = previous.iter().find(|e| e.model.id == *id) {
                        resolved = Some(match resolved {
                            Some(mut value) => Variable::merge_clone(&mut value, &node.output),
                            None => node.output.clone(),
                        });
                    }
                }
                v["input"] = if resolved.as_ref() == Some(&self.input)
                    && merge.to_string().len() <= literal.to_string().len() + 2
                {
                    merge
                } else {
                    literal
                };
            }
        }
        if let Some(e) = &self.error {
            v["failed"] = json!(true);
            v["error"] = json!(e)
        }
        // Expression results have their own wire representation. Avoid
        // building (and immediately discarding) an entire record diff.
        let results = matches!(kind,Kind::ExpressionNode{content} if content.transform_attributes.execution_mode!=TransformExecutionMode::Loop || !detail.items.is_empty());
        if self.error.is_none()
            && !results
            && !matches!(kind, Kind::OutputNode { .. })
            && self.output != self.input
        {
            v["output"] = Wire::output(&self.input, &self.output)
        }
        let scope = |v: &mut Value, attrs: &TransformAttributes| {
            if let Some(field) = &attrs.input_field {
                if matches!(attrs.execution_mode, TransformExecutionMode::Loop) {
                    if self.error.is_some() && !detail.items.is_empty()
                        || matches!(kind, Kind::DecisionTableNode { .. }) && detail.items.len() == 1
                    {
                        v["scope"] =
                            json!(format!("{}/{}", Wire::path(field), detail.items.len() - 1))
                    } else if self.input.dot(field).is_some() {
                        v["items"] = json!(Wire::path(field))
                    }
                } else {
                    v["scope"] = json!(Wire::path(field))
                }
            }
        };
        match kind {
            Kind::InputNode { .. } if self.error.is_none() => {
                v["type"] = json!("input");
            }
            Kind::OutputNode { .. } if self.error.is_none() => v["type"] = json!("output"),
            Kind::SwitchNode { content } => {
                v["type"] = json!("switch");
                v["branches"] = json!(detail
                    .hits
                    .iter()
                    .map(|&i| &content.statements[i].id)
                    .collect::<Vec<_>>());
            }
            Kind::FunctionNode { .. } => {
                v["type"] = json!("function");
                if let Some(log) = detail
                    .details
                    .as_ref()
                    .and_then(|d| d.dot("log"))
                    .filter(|l| l.as_array().is_some_and(|a| !a.borrow().is_empty()))
                {
                    v["log"] = json!(log)
                }
            }
            Kind::DecisionNode { content } => {
                scope(&mut v, &content.transform_attributes);
                if let Some(sub) = &detail.sub {
                    v["type"] = json!("decision");
                    let mut graph = sub.graph(features);
                    if graph["nodes"]
                        .as_array()
                        .is_some_and(|nodes| nodes.iter().any(|n| n.get("sub").is_some()))
                    {
                        let mut times = Vec::new();
                        Wire::path_times(&mut graph, &mut times);
                        v["sub"] = json!({});
                        v["sub"]["path"] = graph;
                        v["sub"]["timings"] = Value::Array(vec![Value::Array(times)]);
                    } else {
                        v["sub"] = graph
                    }
                } else if !detail.items.is_empty() {
                    v["type"] = json!("decision");
                    v["loop"] = Wire::calls(
                        detail
                            .items
                            .iter()
                            .filter_map(|o| o.sub.as_ref().map(|t| t.graph(features)))
                            .collect(),
                    );
                }
            }
            Kind::ExpressionNode { content } => {
                let attrs = &content.transform_attributes;
                let each = attrs.execution_mode == TransformExecutionMode::Loop;
                if each && detail.items.is_empty() {
                    if self.error.is_none() {
                        v["loop"] = json!([])
                    }
                    return v;
                }
                v["type"] = json!("expression");
                if let Some(path) = &attrs.output_path {
                    v["resultsAt"] = json!(Wire::path(path))
                }
                if each {
                    let results: Vec<_> = detail
                        .items
                        .iter()
                        .map(|item| self.results(item, features))
                        .collect();
                    if results.len() > 1 && results.iter().all(Value::is_object) {
                        let mut columns = json!({});
                        for expr in content.expressions.iter() {
                            let k = expr.key.as_ref();
                            if results[0].get(k).is_some() {
                                columns[k] =
                                    Wire::column(results.iter().map(|r| r[k].clone()).collect());
                            }
                        }
                        v["resultColumns"] = columns
                    } else {
                        v["results"] = Value::Array(results)
                    }
                } else {
                    let mut results = self.results(detail, features);
                    if let Some(fields) = results.as_object_mut() {
                        for (k, value) in &detail.writes {
                            if !value.is_array() && !value.is_object() {
                                continue;
                            }
                            let Some(encoded) = fields.get_mut(k.as_ref()) else {
                                continue;
                            };
                            for (i, prior) in previous.iter().enumerate() {
                                let Some(obj) = prior.output.as_object() else {
                                    continue;
                                };
                                if let Some((key, _)) =
                                    obj.borrow().iter().find(|(_, v)| *v == value)
                                {
                                    let base = if i == 0 {
                                        "request".to_owned()
                                    } else {
                                        format!("nodes/{}/output", prior.model.id)
                                    };
                                    let reference = json!({"$ref":format!("{base}/{}",key.as_str().replace('~',"~0").replace('/',"~1"))});
                                    if reference.to_string().len() < encoded.to_string().len() {
                                        *encoded = reference
                                    }
                                    break;
                                };
                            }
                        }
                    }
                    v["results"] = results
                }
                if self.error.is_some() && !each {
                    if let Some(failed) = content
                        .expressions
                        .iter()
                        .filter(|e| !e.key.is_empty() && !e.value.is_empty())
                        .nth(detail.writes.len())
                    {
                        if detail.detailed || !detail.writes.is_empty() {
                            v["failedKey"] = json!(failed.key)
                        }
                    }
                }
                if attrs.pass_through && self.error.is_none() {
                    let from = if each {
                        scope(&mut v, attrs);
                        if self
                            .input
                            .as_object()
                            .is_some_and(|o| o.borrow().len() == 1)
                            && attrs.input_field == attrs.output_path
                        {
                            "items+results"
                        } else {
                            "input+items+results"
                        }
                    } else if self.input == self.output {
                        "input"
                    } else {
                        "input+results"
                    };
                    let marker = json!({"$from":from});
                    // Each object member occupies at least five JSON bytes,
                    // even with an empty key and a one-digit value.
                    let marker_size = marker.to_string().len();
                    if self
                        .output
                        .as_object()
                        .is_some_and(|obj| obj.borrow().len() * 5 + 1 > marker_size)
                    {
                        v["output"] = marker;
                        return v;
                    }
                    let raw = Wire::encoded(json!(self.output));
                    v["output"] = if marker_size < raw.to_string().len() {
                        marker
                    } else if !each && attrs.output_path.is_none() {
                        let patch = Variable::empty_object();
                        for (key, value) in &detail.writes {
                            patch.dot_insert(key, value.clone());
                        }
                        Wire::output(&patch, &self.output)
                    } else {
                        raw
                    };
                }
            }
            Kind::DecisionTableNode { content } => {
                let attrs = &content.transform_attributes;
                let each = attrs.execution_mode == TransformExecutionMode::Loop;
                let multiple = content.hit_policy == DecisionTableHitPolicy::Collect
                    || content.outputs.iter().any(|o| o.write_path().1);
                if each && detail.items.is_empty() {
                    v["loop"] = json!([]);
                    return v;
                }
                if !multiple && !each && detail.hits.is_empty() {
                    return v;
                }
                v["type"] = json!("table");
                if !each || attrs.pass_through || detail.items.iter().any(|o| o.hits.len() != 1) {
                    scope(&mut v, attrs);
                }
                for input in content.inputs.iter() {
                    if let Some(field) = input
                        .field
                        .as_ref()
                        .filter(|f| !f.starts_with('$') && !f.contains('('))
                    {
                        v["inputs"][input.id.as_ref()] = json!(field)
                    }
                }
                let rules = |o: &Observation| {
                    o.hits
                        .iter()
                        .map(|&i| Self::rule(content, i, o))
                        .collect::<Vec<_>>()
                };
                if each {
                    if !multiple && detail.items.iter().all(|o| o.hits.len() == 1) {
                        v["rules"] = Wire::column(detail.items.iter().flat_map(rules).collect())
                    } else {
                        v["rulesPerItem"] = Wire::column(
                            detail
                                .items
                                .iter()
                                .map(|o| Value::Array(rules(o)))
                                .collect(),
                        )
                    }
                } else if multiple {
                    v["rules"] = Value::Array(rules(detail))
                } else {
                    v["rule"] = Self::rule(content, detail.hits[0], detail)
                }
            }
            _ => {
                if let Some(d) = &detail.details {
                    if !matches!(d, Variable::Null) {
                        v["details"] = Wire::literal(json!(d))
                    }
                }
            }
        }
        v
    }
}

impl Execution {
    pub(super) fn new(
        p: &Policy,
        b: &Block,
        reads: Vec<Name>,
        mut operands: Vec<Name>,
        detail: Observation,
    ) -> Self {
        let mut shape = None;
        let mut collected = vec![];
        let mut fields = vec![];
        let kind = match &b.op {
            Op::Assign(_) => "expression",
            Op::Assert(..) => "assertion",
            Op::Switch(s) if s.mode == Mode::Match => "match",
            Op::Switch(s) => {
                shape = Some((
                    if s.inputs.is_empty() {
                        0
                    } else {
                        s.cases.len()
                    },
                    s.inputs.len(),
                ));
                for o in &s.outputs {
                    fields.push(o.target.path.clone());
                    if o.collect {
                        collected.push(o.target.path.clone())
                    }
                }
                "decisionTable"
            }
            _ => unreachable!(),
        };
        operands.sort();
        operands.dedup();
        Self {
            id: b.owner.block_id.clone(),
            policy: (b.owner.policy_path != p.entry).then(|| b.owner.policy_path.clone()),
            kind,
            reads,
            operands,
            detail,
            shape,
            collected,
            fields,
            member: None,
            others: vec![],
        }
    }
    pub(super) fn members(m: &Member, single: bool, mut records: Vec<Self>) -> Self {
        let mut first = records.remove(0);
        let mut path = Wire::path(&m.path);
        if !single && records.is_empty() {
            path.push_str("/0")
        }
        first.member = Some((path.into(), !records.is_empty()));
        first.others = records;
        first
    }
    fn wire(&self, documents: bool) -> Value {
        let mut v = json!({"block":self.id,"kind":self.kind});
        if let Some(policy) = &self.policy {
            v["policy"] = json!(policy)
        }
        if let Some((member, many)) = &self.member {
            v[if *many { "members" } else { "member" }] = json!(member)
        }
        let items: Vec<_> = std::iter::once(self).chain(&self.others).collect();
        let column = |f: &dyn Fn(&Self) -> Value| {
            if items.len() == 1 {
                f(self)
            } else {
                Wire::column(items.iter().map(|e| f(e)).collect())
            }
        };
        match self.kind {
            "match" => v["arms"] = column(&|e| json!(e.detail.conditions)),
            "assertion" => v["conditions"] = column(&|e| json!(e.detail.conditions)),
            _ => {}
        }
        if let Some((rules, inputs)) = self.shape {
            v["rows"] = column(&|e| json!(e.detail.hits));
            v["ruleCount"] = json!(rules);
            v["inputCount"] = json!(inputs);
            if items.iter().any(|e| !e.detail.failed.is_empty()) {
                v["failedCells"] = column(&|e| {
                    let mut failed = json!({});
                    for &(r, c) in &e.detail.failed {
                        let key = r.to_string();
                        if failed.get(&key).is_none() {
                            failed[&key] = json!([])
                        }
                        if let Some(cols) = failed[&key].as_array_mut() {
                            cols.push(json!(c))
                        }
                    }
                    if failed == json!({}) {
                        Value::Null
                    } else {
                        failed
                    }
                });
            }
            let evals = |e: &Self| {
                if e.detail.hits.is_empty()
                    || (e.detail.hits.len() == 1
                        && e.detail.evaluated.len() == e.fields.len()
                        && e.collected.is_empty())
                {
                    return Value::Null;
                }
                Value::Array(
                    e.detail
                        .hits
                        .iter()
                        .map(|i| {
                            let mut paths: Vec<_> = e
                                .detail
                                .evaluated
                                .iter()
                                .filter(|(row, _)| row == i)
                                .map(|&(_, j)| Wire::path(&e.fields[j]))
                                .collect();
                            paths.sort();
                            json!(paths)
                        })
                        .collect(),
                )
            };
            let collects = |e: &Self| {
                let mut paths: Vec<_> = e
                    .collected
                    .iter()
                    .filter(|field| {
                        e.detail
                            .evaluated
                            .iter()
                            .any(|&(_, j)| e.fields[j] == **field)
                    })
                    .map(|s| Wire::path(s))
                    .collect();
                paths.sort();
                if paths.is_empty() {
                    Value::Null
                } else {
                    json!(paths)
                }
            };
            if items.iter().any(|e| !evals(e).is_null()) {
                v["evaluations"] = column(&evals)
            }
            if items.iter().any(|e| !collects(e).is_null()) {
                v["collected"] = column(&collects)
            }
        }
        if self.detail.writes.len() == 1 {
            let key = Wire::path(&self.detail.writes[0].0);
            v["writes"][key] = column(&|e| Wire::literal(json!(e.detail.writes[0].1)));
        } else if self.detail.writes.len() > 1 {
            let mut writes = Vec::new();
            for (key, _) in &self.detail.writes {
                let value = column(&|e| {
                    e.detail
                        .writes
                        .iter()
                        .find(|(k, _)| k == key)
                        .map(|(_, val)| Wire::literal(json!(val)))
                        .unwrap_or_default()
                });
                let mut write = json!({"path":Wire::path(key)});
                write[if items.len() > 1 { "values" } else { "value" }] = value;
                writes.push(write)
            }
            v["writes"] = Value::Array(writes)
        }
        let paths = |names: &[Name]| names.iter().map(|k| Wire::path(k)).collect::<Vec<_>>();
        if self.reads.is_empty() {
            v["readsAbsent"] = json!(true)
        } else if !documents {
            v["reads"] = json!(paths(&self.reads))
        }
        if self.operands.is_empty() {
            v["operandsAbsent"] = json!(true)
        } else {
            for (key, a, b) in [
                ("add", &self.operands, &self.reads),
                ("remove", &self.reads, &self.operands),
            ] {
                let delta: Vec<_> = a
                    .iter()
                    .filter(|k| !b.contains(k))
                    .map(|k| Wire::path(k))
                    .collect();
                if !delta.is_empty() {
                    v["operandKeys"][key] = json!(delta)
                }
            }
            let after: Vec<_> = self
                .operands
                .iter()
                .filter(|p| self.detail.writes.iter().any(|(k, _)| k == *p))
                .map(|k| Wire::path(k))
                .collect();
            if !after.is_empty() {
                v["operandsAfterWrite"] = json!(after)
            }
        }
        v
    }
}
