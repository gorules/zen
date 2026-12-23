use super::wire::Json;
use super::*;
use crate::model::{
    DecisionNode, DecisionNodeKind as Kind, DecisionTableContent, DecisionTableHitPolicy,
};
use serde::{ser::SerializeStruct, Serialize, Serializer};
use serde_json::Value;
use std::fmt::Write;
use std::sync::OnceLock;

const RAW: &str = "$serde_json::private::RawValue";

#[derive(Debug, Clone, Default)]
pub struct Trace {
    pub(super) text: Json,
    marks: Vec<(usize, Mark)>,
    steps: Vec<(String, String)>,
    scope: String,
    pub(super) lists: bool,
    pub(super) held: Vec<(usize, Vec<Variable>)>,
}
#[derive(Debug, Clone, Copy)]
pub(super) enum Mark {
    Perf(u64),
    Open,
    Close,
    Execution,
    Reads,
    Operands,
}

impl Serialize for Trace {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut raw = s.serialize_struct(RAW, 1)?;
        raw.serialize_field(RAW, self.as_str())?;
        raw.end()
    }
}
impl Trace {
    const CALL: &str = ",\"type\":\"decision\",\"sub\":{";

    pub fn as_str(&self) -> &str {
        &self.text
    }
    /// Standalone by default. With documents, read sets may be reconstructed
    /// from the supplied policy sources.
    pub fn document(&self, documents: bool) -> Value {
        let mut doc: Value = serde_json::from_str(&self.text).expect("trace document");
        if let Some(Value::Array(list)) = doc.get_mut("executions").filter(|_| documents) {
            for execution in list.iter_mut().filter_map(Value::as_object_mut) {
                execution.remove("reads");
            }
            let mut requires = vec!["documents".into()];
            if let Some(Value::Array(others)) = doc.get_mut("requires") {
                requires.append(others)
            }
            doc["requires"] = requires.into()
        }
        doc
    }

    pub(super) fn clear(&mut self) {
        self.text.clear();
        self.marks.clear();
        self.steps.clear();
        self.scope.clear();
        self.held.clear();
        self.lists = false
    }
    pub(super) fn mark(&mut self, mark: Mark) {
        self.marks.push((self.text.len(), mark))
    }
    pub(super) fn time(&mut self, perf: u64) {
        let mut depth = 0;
        for (_, mark) in self.marks.iter_mut().rev() {
            match mark {
                Mark::Close => depth += 1,
                Mark::Open => depth -= 1,
                Mark::Perf(ns) if depth == 0 => {
                    *ns = perf;
                    return;
                }
                _ => {}
            }
        }
    }
    pub(super) fn called(&self) -> bool {
        !self.text.is_empty()
    }
    pub(super) fn open_call(&mut self, id: &str) {
        self.text.push_str(Self::CALL);
        self.mark(Mark::Open);
        self.scope.push('/');
        self.scope.push_str(id)
    }
    pub(super) fn close_call(&mut self, id: &str) {
        self.mark(Mark::Close);
        self.text.push('}');
        self.scope.truncate(self.scope.len() - id.len() - 1)
    }
    pub(super) fn step(&mut self, body: Json) {
        self.steps.push((self.scope.clone(), body.to_string()))
    }
    pub(super) fn append(&mut self, child: Trace) {
        let base = self.text.len();
        self.text.push_str(&child.text);
        self.marks
            .extend(child.marks.iter().map(|&(at, mark)| (base + at, mark)));
        self.adopt(&child, "")
    }
    fn adopt(&mut self, child: &Trace, item: &str) {
        self.lists |= child.lists;
        let steps = child.steps.iter();
        let steps = steps.map(|(at, body)| (format!("{}{item}{at}", self.scope), body.clone()));
        self.steps.extend(steps)
    }

    fn settle(&self, out: &mut Json, times: Option<&mut Vec<u64>>) {
        let end = self.text.len();
        out.reserve(end);
        Self::splice(&self.text, 0..end, &self.marks, out, times)
    }
    fn splice(
        text: &str,
        range: std::ops::Range<usize>,
        marks: &[(usize, Mark)],
        out: &mut Json,
        mut times: Option<&mut Vec<u64>>,
    ) {
        let mut at = range.start;
        let mut own = None::<Vec<u64>>;
        let mut depth = 0;
        for (i, &(position, mark)) in marks.iter().enumerate() {
            out.push_str(&text[at..position]);
            at = position;
            let factored = times.is_some() || own.is_some();
            match mark {
                Mark::Perf(perf) => match times.as_deref_mut().or(own.as_mut()) {
                    Some(times) => times.push(perf),
                    None => out.key("perf").integer(perf),
                },
                Mark::Open => {
                    let mut calls = marks[i + 1..].iter().map(|(_, mark)| mark);
                    let next = calls.find(|mark| !matches!(mark, Mark::Perf(_)));
                    depth += 1;
                    if factored || matches!(next, Some(Mark::Open)) {
                        out.push_str("\"path\":{");
                        if !factored {
                            own = Some(vec![])
                        }
                    }
                }
                Mark::Close => {
                    depth -= 1;
                    if factored {
                        out.push('}')
                    }
                    if let Some(times) = own.take_if(|_| depth == 0) {
                        out.key("timings").list([times], Self::times)
                    }
                }
                _ => {}
            }
        }
        out.push_str(&text[at..range.end])
    }
    fn times(out: &mut Json, times: Vec<u64>) {
        out.list(times, Json::integer)
    }

    pub(super) fn calls(&mut self, id: &str, items: &mut [Trace]) {
        let mut subs = Vec::with_capacity(items.len());
        for (i, item) in items.iter().enumerate() {
            let own = 1 + id.len();
            for (scope, body) in &item.steps {
                let scope = format!("{}/{id}/{i}{}", self.scope, &scope[own..]);
                self.steps.push((scope, body.clone()))
            }
            self.lists |= item.lists;
            if item.called() {
                subs.push(item)
            }
        }
        let path = |sub: &Trace, times: Option<&mut Vec<u64>>| {
            let mut path = Json::default();
            let range = Self::CALL.len() - 1..sub.text.len();
            path.reserve(range.len());
            let marks = &sub.marks[1..sub.marks.len() - 1];
            Self::splice(&sub.text, range, marks, &mut path, times);
            path
        };
        let out = &mut self.text;
        out.key("type").string("decision");
        out.key("loop");
        if subs.len() < 2 {
            out.list(subs, |out, sub| out.push_str(&path(sub, None)));
            return;
        }
        let nested = |sub: &&Trace| {
            let mut inner = sub.marks[1..].iter();
            inner.any(|(_, mark)| matches!(mark, Mark::Open))
        };
        let nested = subs.iter().any(nested);
        let mut paths: Vec<Json> = vec![];
        let mut indices = vec![];
        let mut timings = vec![];
        for sub in subs {
            let mut times = vec![];
            let path = path(sub, Some(&mut times));
            let index = paths.iter().position(|p| **p == *path);
            indices.push(index.unwrap_or(paths.len()));
            if index.is_none() {
                paths.push(path)
            }
            timings.push(times)
        }
        let raw = |out: &mut Json, path: &Json| out.push_str(path);
        out.push('{');
        out.key("timings").list(timings, Self::times);
        if let [path] = paths.as_slice() {
            match nested {
                true => out.key("path").push_str(path),
                false => out.key("paths").list([path], raw),
            }
            out.key("iterations").integer(indices.len() as u64)
        } else if nested && paths.len() == indices.len() {
            out.key("iterationPaths").list(&paths, raw)
        } else {
            out.key("paths").list(&paths, raw);
            let index = |out: &mut Json, i| out.integer(i as u64);
            out.key("iterationPaths").list(indices, index)
        }
        out.push('}')
    }

    pub(super) fn finish(&mut self, policy: bool, spare: &mut Json) {
        for (at, values) in std::mem::take(&mut self.held).into_iter().rev() {
            let mut json = Json::default();
            let mut values = values.into_iter().map(Cell::from);
            match values.len() {
                1 => json.encoded(&values.next().expect("result")),
                _ => json.list(values, |json, v| json.encoded(&v)),
            }
            self.text.insert_str(at, &json);
            let later = self.marks.iter_mut().filter(|(position, _)| *position > at);
            later.for_each(|(position, _)| *position += json.len())
        }
        spare.clear();
        spare.push_str("{\"version\":1,\"kind\":");
        let mut requires = vec![];
        if policy {
            let count =
                |kind: fn(&Mark) -> bool| self.marks.iter().filter(|(_, mark)| kind(mark)).count();
            let executions = count(|m| matches!(m, Mark::Execution));
            let absent = |n| executions > 1 && n == executions;
            let reads = absent(count(|m| matches!(m, Mark::Reads)));
            let operands = absent(count(|m| matches!(m, Mark::Operands)));
            spare.string("policy");
            spare.key("engine").string(crate::ENGINE_VERSION);
            if reads || operands {
                requires.push("absent-default");
                let absent = [("reads", reads), ("operands", operands)];
                let absent = absent.into_iter().filter(|(_, absent)| *absent);
                spare
                    .key("absent")
                    .list(absent, |out, (key, _)| out.string(key))
            }
            spare.key("executions").push('[');
            let mut at = 0;
            for &(position, mark) in &self.marks {
                let missing = match mark {
                    Mark::Reads if !reads => "readsAbsent",
                    Mark::Operands if !operands => "operandsAbsent",
                    _ => continue,
                };
                spare.push_str(&self.text[at..position]);
                spare.key(missing).push_str("true");
                at = position
            }
            spare.push_str(&self.text[at..]);
            spare.push(']')
        } else {
            spare.string("graph");
            spare.push(',');
            self.settle(spare, None);
            if self.lists {
                requires.push("result-rows")
            }
            if !self.steps.is_empty() {
                requires.push("steps");
                spare.key("steps").list(&self.steps, |out, (scope, body)| {
                    out.push('{');
                    if !scope.is_empty() {
                        out.key("in").string(scope)
                    }
                    out.item().push_str(body);
                    out.push('}')
                })
            }
        }
        if !requires.is_empty() {
            spare
                .key("requires")
                .list(requires, |out, key| out.string(key))
        }
        spare.push('}');
        std::mem::swap(&mut self.text, spare)
    }
}

#[derive(Debug)]
pub(super) struct Model {
    node: Arc<DecisionNode>,
    labels: OnceLock<Labels>,
}
#[derive(Debug)]
pub(super) struct Labels {
    pub id: Box<str>,
    pub head: Box<str>,
    pub keys: Vec<Box<str>>,
    pub distinct: usize,
    pub inputs: Option<Box<str>>,
    rules: Vec<OnceLock<Rule>>,
}
#[derive(Debug)]
struct Rule {
    text: Box<str>,
    references: Vec<usize>,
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
    pub(super) fn labels(&self) -> &Labels {
        self.labels.get_or_init(|| {
            let id = Json::quoted(&self.id);
            let mut head = Json::default();
            write!(head, "{{\"id\":{id}").expect("text");
            if self.name != self.id {
                head.key("name").string(&self.name)
            }
            let mut inputs = Json::default();
            let mut keys = vec![];
            let mut distinct = usize::MAX;
            let mut rules = 0;
            match &self.kind {
                Kind::DecisionTableNode { content } => {
                    rules = content.rules.len();
                    let mut plain = std::collections::BTreeMap::new();
                    for input in content.inputs.iter() {
                        if let Some(field) = input.field.as_deref().filter(|f| !Self::computed(f)) {
                            plain.insert(input.id.as_ref(), field);
                        }
                    }
                    for (id, field) in plain {
                        inputs.key(id).string(field)
                    }
                }
                Kind::ExpressionNode { content } => {
                    let paths: Vec<&str> = content.used().map(|e| e.key.as_ref()).collect();
                    let listed = |&i: &usize| {
                        let mut earlier = paths[..i].iter();
                        paths[i].starts_with('$')
                            || earlier.any(|path| Target::overlap(path, paths[i]))
                    };
                    distinct = (0..paths.len()).find(listed).unwrap_or(distinct);
                    keys.extend(paths.into_iter().map(Json::quoted))
                }
                Kind::SwitchNode { content } => {
                    keys.extend(content.statements.iter().map(|s| Json::quoted(&s.id)))
                }
                _ => {}
            }
            Labels {
                id,
                head: head.as_str().into(),
                keys,
                distinct,
                inputs: (!inputs.is_empty()).then(|| format!("{{{}}}", *inputs).into()),
                rules: (0..rules).map(|_| OnceLock::new()).collect(),
            }
        })
    }
    pub(super) fn multiple(table: &DecisionTableContent) -> bool {
        table.hit_policy == DecisionTableHitPolicy::Collect
            || table.outputs.iter().any(|o| o.write_path().1)
    }
    pub(super) fn rule<'v>(
        &self,
        table: &DecisionTableContent,
        switch: &Switch,
        i: usize,
        input: impl Fn(usize) -> Cell<'v>,
        out: &mut Json,
    ) {
        let rule = self.labels().rules[i].get_or_init(|| {
            let source = &table.rules[i];
            let mut cells = std::collections::BTreeMap::new();
            for f in table.inputs.iter() {
                if let (Some(field), Some(value)) = (&f.field, source.get(&f.id)) {
                    let key = match Self::computed(field) {
                        true => format!("{field}[{}]", f.id),
                        false => f.id.to_string(),
                    };
                    cells.insert(key, value.as_ref());
                }
            }
            let mut text = Json::default();
            text.push('{');
            text.key("id")
                .string(source.get("_id").map_or("", |id| id.as_ref()));
            text.key("cells").push('{');
            let marked = cells.keys().any(|k| k.starts_with('$'));
            if marked {
                text.key("$literal").push('{')
            }
            for (key, value) in cells {
                text.key(&key).string(value)
            }
            text.push_str(if marked { "}}" } else { "}" });
            text.key("index").integer(i as u64);
            if let Some(description) = source.get("_description") {
                text.key("description").string(description)
            }
            let read = |field: &Name| {
                let mut inputs = table.inputs.iter();
                inputs.any(|f| f.field.as_ref() == Some(field) && source.contains_key(&f.id))
            };
            let references = switch.inputs.iter().enumerate();
            let references =
                references.filter(|(_, f)| f.traced().is_some_and(|e| read(&e.source)));
            Rule {
                text: text.as_str().into(),
                references: references.map(|(j, _)| j).collect(),
            }
        });
        out.push_str(&rule.text);
        let mut found = std::collections::BTreeMap::new();
        for &j in &rule.references {
            let v = input(j);
            if !matches!(v, Cell::Missing) {
                let source = switch.inputs[j].source.as_ref().expect("reference");
                found.entry(source.source.as_ref()).or_insert(v);
            }
        }
        if !found.is_empty() {
            let marked = found.keys().any(|k| k.starts_with('$'));
            out.key("references").push('{');
            if marked {
                out.key("$literal").push('{')
            }
            for (key, v) in &found {
                out.key(key).value(v)
            }
            out.push_str(if marked { "}}" } else { "}" })
        }
        out.push('}')
    }
}
