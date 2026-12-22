use super::wire::{Fields, Json};
use super::*;
use crate::model::{
    DecisionNode, DecisionNodeKind as Kind, DecisionTableContent, DecisionTableHitPolicy,
    TransformAttributes, TransformExecutionMode,
};
use serde::{Serialize, Serializer};
use serde_json::Value;
use std::rc::Rc;
use std::sync::OnceLock;
use zen_types::symbol::Symbol;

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
#[derive(Debug)]
pub(super) struct Model {
    node: Arc<DecisionNode>,
    labels: OnceLock<Labels>,
}
#[derive(Debug)]
struct Labels {
    id: Box<str>,
    name: Option<Box<str>>,
    inputs: Option<Box<str>>,
    rules: Vec<OnceLock<Rule>>,
}
#[derive(Debug)]
struct Rule {
    id: Box<str>,
    cells: Box<str>,
    description: Option<Box<str>>,
}
impl From<Arc<DecisionNode>> for Model {
    fn from(node: Arc<DecisionNode>) -> Self {
        Self {
            node,
            labels: OnceLock::new(),
        }
    }
}
impl std::ops::Deref for Model {
    type Target = DecisionNode;
    fn deref(&self) -> &DecisionNode {
        &self.node
    }
}
impl Model {
    pub(super) fn computed(field: &str) -> bool {
        field.starts_with('$') || field.contains('(')
    }
    fn labels(&self) -> &Labels {
        self.labels.get_or_init(|| {
            let fragment = |v: &str| Json::from(v).fragment();
            let mut inputs = Fields::default();
            let mut rules = 0;
            if let Kind::DecisionTableNode { content } = &self.kind {
                rules = content.rules.len();
                for input in content.inputs.iter() {
                    if let Some(field) = input.field.as_deref().filter(|f| !Self::computed(f)) {
                        inputs.set(&input.id, field)
                    }
                }
            }
            Labels {
                id: fragment(&self.id),
                name: (self.name != self.id).then(|| fragment(&self.name)),
                inputs: (!inputs.is_empty()).then(|| Json::from(inputs).fragment()),
                rules: (0..rules).map(|_| OnceLock::new()).collect(),
            }
        })
    }
    fn rule<'a>(
        &'a self,
        table: &'a DecisionTableContent,
        i: usize,
        detail: &'a Observation,
    ) -> Json<'a> {
        let source = &table.rules[i];
        let rule = self.labels().rules[i].get_or_init(|| {
            let mut cells = Fields::default();
            for f in table.inputs.iter() {
                if let (Some(field), Some(value)) = (&f.field, source.get(&f.id)) {
                    if Self::computed(field) {
                        cells.insert(format!("{field}[{}]", f.id).into(), value.as_ref())
                    } else {
                        cells.set(&f.id, value.as_ref())
                    }
                }
            }
            let text = |key: &str| source.get(key).map(|v| Json::from(v.as_ref()).fragment());
            Rule {
                id: text("_id").unwrap_or_else(|| "\"\"".into()),
                cells: Json::from(cells).literal().fragment(),
                description: text("_description"),
            }
        });
        let mut wire = Fields::default()
            .with("id", Json::raw(&rule.id))
            .with("cells", Json::raw(&rule.cells))
            .with("index", i);
        if let Some(description) = &rule.description {
            wire.set("description", Json::raw(description))
        }
        let mut refs = Fields::default();
        for (field, value) in &detail.references {
            let read = |f: &crate::model::DecisionTableInputField| {
                f.field.as_ref() == Some(field) && source.contains_key(&f.id)
            };
            if Self::computed(field) && !refs.contains(field) && table.inputs.iter().any(read) {
                refs.set(field, Json::value(value))
            }
        }
        if !refs.is_empty() {
            wire.set("references", Json::from(refs).literal())
        }
        wire.into()
    }
}
#[derive(Default)]
struct Previous<'t> {
    nodes: Vec<&'t NodeEvent>,
    scanned: usize,
    known: ahash::HashSet<usize>,
    published: Vec<(usize, Symbol, Variable)>,
}
impl Previous<'_> {
    fn reference(&mut self, value: &Variable) -> Option<Json<'static>> {
        for (i, node) in self.nodes.iter().enumerate().skip(self.scanned) {
            let Variable::Object(o) = &node.output else {
                continue;
            };
            let o = o.borrow();
            let mut fields: Vec<_> = o.iter().collect();
            fields.sort_unstable_by_key(|(k, _)| k.as_str());
            for (k, v) in fields {
                let address = match v {
                    Variable::Array(a) => Rc::as_ptr(a) as usize,
                    Variable::Object(o) => Rc::as_ptr(o) as usize,
                    _ => continue,
                };
                if self.known.insert(address) {
                    self.published.push((i, k.clone(), v.clone()))
                }
            }
        }
        self.scanned = self.nodes.len();
        let (i, key, _) = self.published.iter().find(|(_, _, v)| v == value)?;
        let key = Json::escape(key);
        let path = match i {
            0 => format!("request/{key}"),
            _ => format!("nodes/{}/output/{key}", self.nodes[*i].model.id),
        };
        Some(Fields::default().with("$ref", path).into())
    }
}

#[derive(Debug, Clone)]
pub(super) struct NodeEvent {
    pub model: Arc<Model>,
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
    pub(super) fn resolve(&self, data: &Storage, row: usize, detach: bool) {
        self.values.get_or_init(|| {
            if let Some(sub) = &self.detail.sub {
                sub.resolve(data, row)
            }
            let input = if detach && matches!(self.model.kind, Kind::InputNode { .. }) {
                data.detached(self.slots.0, row)
            } else {
                data.at(self.slots.0, row).materialize()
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
        self.wire(false).serialize(s)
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
                n.resolve(data, row, false)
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
    fn nodes(&self) -> impl Iterator<Item = &NodeEvent> {
        self.events.iter().filter_map(|event| match event {
            Event::Node(n) => Some(n),
            _ => None,
        })
    }
    /// Standalone by default. With documents, read sets may be reconstructed
    /// from the supplied policy sources.
    pub fn document(&self, documents: bool) -> Value {
        serde_json::to_value(self.wire(documents)).expect("trace document")
    }
    fn wire(&self, documents: bool) -> Json<'_> {
        let mut requires = vec![];
        let mut doc = Fields::default().with("version", 1usize);
        if self.policy {
            doc.set("kind", "policy");
            doc.set("engine", crate::ENGINE_VERSION);
            if documents {
                requires.push("documents")
            }
            let executions = || {
                self.events.iter().filter_map(|event| match event {
                    Event::Execution(e) => Some(e),
                    _ => None,
                })
            };
            let many = executions().nth(1).is_some();
            let reads = many && executions().all(|e| e.reads.is_empty());
            let operands = many && executions().all(|e| e.operands.is_empty());
            let absent: Vec<_> = [("reads", reads), ("operands", operands)]
                .into_iter()
                .filter_map(|(key, absent)| absent.then_some(key))
                .collect();
            if !absent.is_empty() {
                requires.push("absent-default");
                doc.set("absent", absent)
            }
            let body: Vec<_> = executions()
                .map(|e| e.wire(documents, !reads, !operands))
                .collect();
            doc.set("executions", body)
        } else {
            let mut rows = false;
            doc.set("kind", "graph");
            doc.set("nodes", self.graph(&mut rows, None));
            if rows {
                requires.push("result-rows")
            }
            let mut steps = vec![];
            self.write_steps("", &mut steps);
            if !steps.is_empty() {
                requires.push("steps");
                doc.set("steps", steps)
            }
        }
        if !requires.is_empty() {
            doc.set("requires", requires)
        }
        doc.into()
    }
    fn write_steps<'t>(&'t self, scope: &str, dst: &mut Vec<Json<'t>>) {
        for n in self.nodes() {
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
            let mut v = Fields::default().with("node", Json::raw(&n.model.labels().id));
            if !scope.is_empty() {
                v.set("in", scope.to_owned())
            }
            let encode = |steps: &'t [lane::ExpressionStep]| -> Json<'t> {
                let rows = steps.iter().map(|s| {
                    let row = Fields::default().with("expr", s.expression.as_ref());
                    if s.repeated || s.values.len() != 1 {
                        let values = s.values.iter().map(Json::encoded).collect();
                        row.with("values", Json::column(values))
                    } else {
                        row.with("value", Json::encoded(&s.values[0]))
                    }
                });
                rows.collect::<Vec<_>>().into()
            };
            let mut keys = Fields::default();
            for (key, steps) in &detail.steps {
                keys.set(key, encode(steps))
            }
            let mut columns = Fields::default();
            let mut items = Fields::default();
            for (key, _) in detail.items.iter().flat_map(|it| &it.steps) {
                if columns.contains(key) || items.contains(key) {
                    continue;
                }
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
                    let steps = first.iter().enumerate().map(|(j, s)| {
                        let values = values.iter().map(|row| Json::value(&row[j].values[0]));
                        Fields::default()
                            .with("expr", s.expression.as_ref())
                            .with("values", Json::column(values.collect()))
                    });
                    columns.set(key, steps.collect::<Vec<_>>())
                } else {
                    items.set(key, Json::column(values.into_iter().map(encode).collect()))
                }
            }
            for (name, fields) in [("keys", keys), ("columns", columns), ("perItem", items)] {
                if !fields.is_empty() {
                    v.set(name, fields)
                }
            }
            dst.push(v.into())
        }
    }
    fn nested(&self) -> bool {
        self.nodes().any(|n| n.detail.sub.is_some())
    }
    fn graph<'t>(&'t self, rows: &mut bool, mut times: Option<&mut Vec<Json<'t>>>) -> Json<'t> {
        let mut previous = Previous::default();
        let mut nodes = Vec::with_capacity(self.events.len());
        for node in self.nodes() {
            nodes.push(node.wire(&mut previous, rows, times.as_deref_mut()));
            previous.nodes.push(node)
        }
        nodes.into()
    }
    fn call<'t>(&'t self, rows: &mut bool, times: Option<&mut Vec<Json<'t>>>) -> Fields<'t> {
        let factored = times.is_some();
        let path = Fields::default().with("nodes", self.graph(rows, times));
        if factored {
            Fields::default().with("path", path)
        } else {
            path
        }
    }
    fn calls<'t>(subs: &[&'t Self], rows: &mut bool) -> Json<'t> {
        if let [sub] = subs {
            return vec![sub.call(rows, None)].into();
        }
        if subs.is_empty() {
            return Vec::<Json>::new().into();
        }
        let nested = subs.iter().any(|sub| sub.nested());
        let mut paths = Vec::new();
        let mut indices = Vec::new();
        let mut timings = Vec::new();
        for sub in subs {
            let mut times = vec![];
            let nodes = sub.graph(rows, Some(&mut times));
            let path = Fields::default().with("nodes", nodes).into();
            let index = paths.iter().position(|p| *p == path).unwrap_or_else(|| {
                paths.push(path);
                paths.len() - 1
            });
            indices.push(index);
            timings.push(times);
        }
        let mut out = Fields::default().with("timings", timings);
        if paths.len() == 1 {
            if nested {
                out.set("path", paths.pop().expect("one path"))
            } else {
                out.set("paths", paths)
            }
            out.set("iterations", indices.len())
        } else if nested && paths.len() == indices.len() {
            out.set("iterationPaths", paths)
        } else {
            out.set("paths", Json::column(paths));
            let indices = indices.into_iter().map(Json::from).collect();
            out.set("iterationPaths", Json::column(indices))
        }
        out.into()
    }
}

impl NodeEvent {
    fn results<'t>(&'t self, detail: &'t Observation) -> Result<Fields<'t>, Vec<Json<'t>>> {
        let mut results = Fields::default();
        for (key, value) in &detail.writes {
            if results.contains(key) {
                let Kind::ExpressionNode { content } = &self.model.kind else {
                    unreachable!()
                };
                return Err(content
                    .expressions
                    .iter()
                    .filter(|x| !x.key.is_empty() && !x.value.is_empty())
                    .zip(&detail.writes)
                    .map(|(x, (key, value))| {
                        Fields::default()
                            .with("id", x.id.as_ref())
                            .with("key", key.as_ref())
                            .with("value", Json::value(value).literal())
                            .into()
                    })
                    .collect());
            }
            if let Variable::Array(items) = value {
                if let [a, b] = items.borrow().as_slice() {
                    if a.is_object() && a == b {
                        let item = Json::value(a);
                        if item.size() > 24 {
                            let repeat = Fields::default().with("$ref", "self/0");
                            results.set(key, vec![item, repeat.into()]);
                            continue;
                        }
                    }
                }
            }
            results.set(key, Json::encoded(value))
        }
        Ok(results)
    }
    fn input<'t>(&'t self, previous: &Previous<'t>) -> Option<Json<'t>> {
        let nodes = &previous.nodes;
        let last = nodes.last()?;
        let consecutive = self.incoming.len() > 1
            && self
                .incoming
                .iter()
                .zip(nodes.iter().rev())
                .all(|(id, e)| *id == e.model.id);
        let rerouted = matches!(last.model.kind, Kind::SwitchNode { .. })
            && last
                .incoming
                .first()
                .is_some_and(|id| nodes.iter().rev().nth(1).is_some_and(|p| *id != p.model.id));
        if !rerouted && (consecutive || last.output == self.input) {
            return None;
        }
        let merged = self
            .incoming
            .iter()
            .filter_map(|id| nodes.iter().find(|e| e.model.id == *id))
            .map(|node| node.output.clone())
            .reduce(|mut value, next| value.merge_clone(&next));
        let literal = Json::encoded(&self.input);
        if merged.as_ref() == Some(&self.input) {
            let ids: Vec<_> = self.incoming.iter().map(|id| id.as_ref()).collect();
            let merge = Json::from(Fields::default().with("$merge", ids));
            if merge.size() <= literal.size() + 2 {
                return Some(merge);
            }
        }
        Some(literal)
    }
    fn scope(&self, attrs: &TransformAttributes) -> Option<(&'static str, String)> {
        let field = attrs.input_field.as_ref()?;
        let items = &self.detail.items;
        if !matches!(attrs.execution_mode, TransformExecutionMode::Loop) {
            return Some(("scope", Json::path(field)));
        }
        if self.error.is_some() && !items.is_empty()
            || matches!(self.model.kind, Kind::DecisionTableNode { .. }) && items.len() == 1
        {
            let item = items.len() - 1;
            return Some(("scope", format!("{}/{item}", Json::path(field))));
        }
        self.input
            .dot(field)
            .is_some()
            .then(|| ("items", Json::path(field)))
    }
    fn wire<'t>(
        &'t self,
        previous: &mut Previous<'t>,
        rows: &mut bool,
        mut times: Option<&mut Vec<Json<'t>>>,
    ) -> Json<'t> {
        let labels = self.model.labels();
        let mut v = Fields::default().with("id", Json::raw(&labels.id));
        match times.as_deref_mut() {
            Some(times) => times.push(self.perf.into()),
            None => v.set("perf", self.perf),
        }
        if let Some(name) = &labels.name {
            v.set("name", Json::raw(name))
        }
        if let Some(input) = self.input(previous) {
            v.set("input", input)
        }
        if let Some(e) = &self.error {
            v.set("failed", true);
            v.set("error", e.as_str())
        }
        let detail = &self.detail;
        let kind = &self.model.kind;
        // Expression results have their own wire representation. Avoid
        // building (and immediately discarding) an entire record diff.
        let results = match kind {
            Kind::ExpressionNode { content } => {
                let mode = &content.transform_attributes.execution_mode;
                *mode != TransformExecutionMode::Loop || !detail.items.is_empty()
            }
            _ => false,
        };
        if self.error.is_none()
            && !results
            && !matches!(kind, Kind::OutputNode { .. })
            && self.output != self.input
        {
            v.set("output", Json::output(&self.input, &self.output))
        }
        match kind {
            Kind::InputNode { .. } if self.error.is_none() => v.set("type", "input"),
            Kind::OutputNode { .. } if self.error.is_none() => v.set("type", "output"),
            Kind::SwitchNode { content } => {
                let hits = detail.hits.iter();
                let branches: Vec<_> = hits.map(|&i| content.statements[i].id.as_ref()).collect();
                v.set("type", "switch");
                v.set("branches", branches)
            }
            Kind::FunctionNode { .. } => {
                v.set("type", "function");
                if let Some(log) = detail
                    .details
                    .as_ref()
                    .and_then(|d| d.dot("log"))
                    .filter(|l| l.as_array().is_some_and(|a| !a.borrow().is_empty()))
                {
                    v.set("log", Json::value(&log))
                }
            }
            Kind::DecisionNode { content } => {
                if let Some((key, path)) = self.scope(&content.transform_attributes) {
                    v.set(key, path)
                }
                if let Some(sub) = &detail.sub {
                    v.set("type", "decision");
                    let call = if times.is_none() && sub.nested() {
                        let mut times = Vec::new();
                        let call = sub.call(rows, Some(&mut times));
                        call.with("timings", vec![times])
                    } else {
                        sub.call(rows, times)
                    };
                    v.set("sub", call)
                } else if !detail.items.is_empty() {
                    v.set("type", "decision");
                    let subs: Vec<_> = detail.items.iter().filter_map(|o| o.sub.as_ref()).collect();
                    v.set("loop", Trace::calls(&subs, rows))
                }
            }
            Kind::ExpressionNode { content } => {
                let attrs = &content.transform_attributes;
                let each = attrs.execution_mode == TransformExecutionMode::Loop;
                if each && detail.items.is_empty() {
                    if self.error.is_none() {
                        v.set("loop", Vec::<Json>::new())
                    }
                    return v.into();
                }
                v.set("type", "expression");
                if let Some(path) = &attrs.output_path {
                    v.set("resultsAt", Json::path(path))
                }
                if each {
                    let mut objects = Vec::new();
                    let mut lists = Vec::new();
                    for item in &detail.items {
                        match self.results(item) {
                            Ok(fields) => objects.push(fields),
                            Err(list) => {
                                *rows = true;
                                lists.push((objects.len() + lists.len(), list))
                            }
                        }
                    }
                    if objects.len() > 1 && lists.is_empty() {
                        let mut columns = Fields::default();
                        for expr in content.expressions.iter() {
                            if objects[0].contains(&expr.key) {
                                let values = objects.iter_mut();
                                let values = values
                                    .map(|r| r.take(&expr.key).unwrap_or_else(Json::null))
                                    .collect();
                                columns.set(&expr.key, Json::column(values))
                            }
                        }
                        v.set("resultColumns", columns)
                    } else {
                        let mut results: Vec<Json> = objects.into_iter().map(Json::from).collect();
                        for (i, list) in lists {
                            results.insert(i, list.into())
                        }
                        v.set("results", results)
                    }
                } else {
                    match self.results(detail) {
                        Ok(mut fields) => {
                            for (key, value) in &detail.writes {
                                if !value.is_array() && !value.is_object() {
                                    continue;
                                }
                                if let Some(reference) = previous.reference(value) {
                                    fields.shorten(key, reference)
                                }
                            }
                            v.set("results", fields)
                        }
                        Err(list) => {
                            *rows = true;
                            v.set("results", list)
                        }
                    }
                }
                if self.error.is_some() && !each {
                    if let Some(failed) = content
                        .expressions
                        .iter()
                        .filter(|e| !e.key.is_empty() && !e.value.is_empty())
                        .nth(detail.writes.len())
                    {
                        if detail.detailed || !detail.writes.is_empty() {
                            v.set("failedKey", failed.key.as_ref())
                        }
                    }
                }
                if attrs.pass_through && self.error.is_none() {
                    let from = if each {
                        if let Some((key, path)) = self.scope(attrs) {
                            v.set(key, path)
                        }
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
                    let marker = Json::from(Fields::default().with("$from", from));
                    // Each object member occupies at least five JSON bytes,
                    // even with an empty key and a one-digit value.
                    if self
                        .output
                        .as_object()
                        .is_some_and(|obj| obj.borrow().len() * 5 + 1 > marker.size())
                    {
                        v.set("output", marker);
                        return v.into();
                    }
                    let raw = Json::encoded(&self.output);
                    v.set(
                        "output",
                        if marker.size() < raw.size() {
                            marker
                        } else if !each && attrs.output_path.is_none() {
                            let patch = Variable::empty_object();
                            for (key, value) in &detail.writes {
                                patch.dot_insert(key, value.clone());
                            }
                            Json::output(&patch, &self.output)
                        } else {
                            raw
                        },
                    )
                }
            }
            Kind::DecisionTableNode { content } => {
                let attrs = &content.transform_attributes;
                let each = attrs.execution_mode == TransformExecutionMode::Loop;
                let multiple = content.hit_policy == DecisionTableHitPolicy::Collect
                    || content.outputs.iter().any(|o| o.write_path().1);
                if each && detail.items.is_empty() {
                    v.set("loop", Vec::<Json>::new());
                    return v.into();
                }
                if !multiple && !each && detail.hits.is_empty() {
                    return v.into();
                }
                v.set("type", "table");
                if !each || attrs.pass_through || detail.items.iter().any(|o| o.hits.len() != 1) {
                    if let Some((key, path)) = self.scope(attrs) {
                        v.set(key, path)
                    }
                }
                if let Some(inputs) = &labels.inputs {
                    v.set("inputs", Json::raw(inputs))
                }
                let rules = |o: &'t Observation| -> Vec<Json<'t>> {
                    let hits = o.hits.iter();
                    hits.map(|&i| self.model.rule(content, i, o)).collect()
                };
                if each {
                    if !multiple && detail.items.iter().all(|o| o.hits.len() == 1) {
                        let rules = detail.items.iter().flat_map(rules).collect();
                        v.set("rules", Json::column(rules))
                    } else {
                        let rules = detail.items.iter().map(|o| rules(o).into()).collect();
                        v.set("rulesPerItem", Json::column(rules))
                    }
                } else if multiple {
                    v.set("rules", rules(detail))
                } else {
                    v.set("rule", self.model.rule(content, detail.hits[0], detail))
                }
            }
            _ => {
                if let Some(d) = &detail.details {
                    if !matches!(d, Variable::Null) {
                        v.set("details", Json::value(d).literal())
                    }
                }
            }
        }
        v.into()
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
    pub(super) fn members(path: &Name, single: bool, mut records: Vec<Self>) -> Self {
        let mut first = records.remove(0);
        let mut path = Json::path(path);
        if !single && records.is_empty() {
            path.push_str("/0")
        }
        first.member = Some((path.into(), !records.is_empty()));
        first.others = records;
        first
    }
    fn wire(&self, documents: bool, reads: bool, operands: bool) -> Json<'_> {
        let mut v = Fields::default()
            .with("block", self.id.as_ref())
            .with("kind", self.kind);
        if let Some(policy) = &self.policy {
            v.set("policy", policy.as_ref())
        }
        if let Some((member, many)) = &self.member {
            v.set(if *many { "members" } else { "member" }, member.as_ref())
        }
        let items: Vec<_> = std::iter::once(self).chain(&self.others).collect();
        let many = items.len() > 1;
        let column = |f: &dyn Fn(&'_ Self) -> Json<'static>| {
            let mut values: Vec<_> = items.iter().map(|e| f(e)).collect();
            let present = values.iter().any(|v| !v.is_null());
            let column = if many {
                Json::column(values)
            } else {
                values.remove(0)
            };
            (column, present)
        };
        let paths = |names: &mut dyn Iterator<Item = &Name>| {
            names.map(|k| Json::path(k)).collect::<Vec<_>>()
        };
        let conditions = |e: &Self| e.detail.conditions.clone().into();
        match self.kind {
            "match" => v.set("arms", column(&conditions).0),
            "assertion" => v.set("conditions", column(&conditions).0),
            _ => {}
        }
        if let Some((rules, inputs)) = self.shape {
            v.set("rows", column(&|e| e.detail.hits.clone().into()).0);
            v.set("ruleCount", rules);
            v.set("inputCount", inputs);
            let failed = |e: &Self| {
                let mut failed = std::collections::BTreeMap::<usize, Vec<usize>>::new();
                for &(r, c) in &e.detail.failed {
                    failed.entry(r).or_default().push(c)
                }
                let mut fields = Fields::default();
                for (r, cells) in failed {
                    fields.insert(r.to_string().into(), cells)
                }
                fields
            };
            let evaluations = |e: &Self| {
                if e.detail.hits.is_empty()
                    || (e.detail.hits.len() == 1
                        && e.detail.evaluated.len() == e.fields.len()
                        && e.collected.is_empty())
                {
                    return Json::null();
                }
                let rows = e.detail.hits.iter().map(|i| {
                    let cells = e.detail.evaluated.iter().filter(|(row, _)| row == i);
                    let mut paths = paths(&mut cells.map(|&(_, j)| &e.fields[j]));
                    paths.sort();
                    paths
                });
                rows.collect::<Vec<_>>().into()
            };
            let collected =
                |e: &Self| {
                    let evaluated = &e.detail.evaluated;
                    let mut paths =
                        paths(&mut e.collected.iter().filter(|field| {
                            evaluated.iter().any(|&(_, j)| e.fields[j] == **field)
                        }));
                    paths.sort();
                    if paths.is_empty() {
                        Json::null()
                    } else {
                        paths.into()
                    }
                };
            let failed = |e: &Self| {
                let failed = failed(e);
                if failed.is_empty() {
                    Json::null()
                } else {
                    failed.into()
                }
            };
            for (key, (values, present)) in [
                ("failedCells", column(&failed)),
                ("evaluations", column(&evaluations)),
                ("collected", column(&collected)),
            ] {
                if present {
                    v.set(key, values)
                }
            }
        }
        let writes = &self.detail.writes;
        if let [(key, _)] = writes.as_slice() {
            let values = column(&|e| Json::value(&e.detail.writes[0].1).literal()).0;
            let mut write = Fields::default();
            write.insert(Json::path(key).into(), values);
            v.set("writes", write)
        } else if !writes.is_empty() {
            let writes = writes.iter().map(|(key, _)| {
                let values = column(&|e| {
                    let write = e.detail.writes.iter().find(|(k, _)| k == key);
                    write.map_or_else(Json::null, |(_, v)| Json::value(v).literal())
                });
                Fields::default()
                    .with("path", Json::path(key))
                    .with(if many { "values" } else { "value" }, values.0)
            });
            v.set("writes", writes.collect::<Vec<_>>())
        }
        if self.reads.is_empty() {
            if reads {
                v.set("readsAbsent", true)
            }
        } else if !documents {
            v.set("reads", paths(&mut self.reads.iter()))
        }
        if self.operands.is_empty() {
            if operands {
                v.set("operandsAbsent", true)
            }
        } else {
            let mut delta = Fields::default();
            for (key, a, b) in [
                ("add", &self.operands, &self.reads),
                ("remove", &self.reads, &self.operands),
            ] {
                let names = paths(&mut a.iter().filter(|k| !b.contains(k)));
                if !names.is_empty() {
                    delta.set(key, names)
                }
            }
            if !delta.is_empty() {
                v.set("operandKeys", delta)
            }
            let written = |p: &&Name| writes.iter().any(|(k, _)| k == *p);
            let after = paths(&mut self.operands.iter().filter(written));
            if !after.is_empty() {
                v.set("operandsAfterWrite", after)
            }
        }
        v.into()
    }
}
