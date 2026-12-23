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
        if self.deep() {
            return self.parse::<Value>().serialize(s);
        }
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
    /// Whether parsers with the usual limit of 128 levels refuse the text.
    fn deep(&self) -> bool {
        let (mut depth, mut quoted, mut escaped) = (0, false, false);
        self.text.bytes().any(|b| {
            match b {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => quoted = !quoted,
                b'{' | b'[' if !quoted => depth += 1,
                b'}' | b']' if !quoted => depth -= 1,
                _ => {}
            }
            depth >= 128
        })
    }
    pub(super) fn parse<T: serde::de::DeserializeOwned>(&self) -> T {
        let mut text = serde_json::Deserializer::from_str(&self.text);
        text.disable_recursion_limit();
        T::deserialize(&mut text).expect("trace document")
    }
    /// Standalone by default. With documents, read sets may be reconstructed
    /// from the supplied policy sources.
    pub fn document(&self, documents: bool) -> Value {
        let mut doc: Value = self.parse();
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
        self.scope.push_str(&Json::escape(id))
    }
    pub(super) fn close_call(&mut self) {
        self.mark(Mark::Close);
        self.text.push('}');
        self.scope
            .truncate(self.scope.rfind('/').expect("open call"))
    }
    pub(super) fn step(&mut self, body: Json) {
        self.steps.push((self.scope.clone(), body.to_string()))
    }
    pub(super) fn append(&mut self, child: Trace) {
        let base = self.text.len();
        self.text.push_str(&child.text);
        self.marks
            .extend(child.marks.iter().map(|&(at, mark)| (base + at, mark)));
        self.lists |= child.lists;
        let steps = child.steps.into_iter();
        let steps = steps.map(|(at, body)| (format!("{}{at}", self.scope), body));
        self.steps.extend(steps)
    }

    fn splice(
        text: &str,
        range: std::ops::Range<usize>,
        marks: &[(usize, Mark)],
        out: &mut Json,
        mut times: Option<&mut Vec<u64>>,
    ) {
        out.reserve(range.len());
        let mut at = range.start;
        for &(position, mark) in marks {
            let Mark::Perf(perf) = mark else { continue };
            out.push_str(&text[at..position]);
            at = position;
            match &mut times {
                Some(times) => times.push(perf),
                None => out.key("perf").integer(perf),
            }
        }
        out.push_str(&text[at..range.end])
    }

    pub(super) fn calls(&mut self, items: &mut [Trace]) {
        for (i, item) in items.iter_mut().enumerate() {
            for (scope, body) in std::mem::take(&mut item.steps) {
                let end = scope[1..].find('/').map_or(scope.len(), |at| at + 1);
                let (call, rest) = scope.split_at(end);
                let scope = format!("{}{call}/{i}{rest}", self.scope);
                self.steps.push((scope, body))
            }
            self.lists |= item.lists
        }
        let subs: Vec<_> = items.iter().filter(|item| item.called()).collect();
        let path = |sub: &Trace, times: Option<&mut Vec<u64>>| {
            let mut path = Json::default();
            let range = Self::CALL.len() - 1..sub.text.len();
            Self::splice(&sub.text, range, &sub.marks, &mut path, times);
            path
        };
        let raw = |out: &mut Json, path: &Json| out.push_str(path);
        let out = &mut self.text;
        out.key("type").string("decision");
        out.key("loop");
        if subs.len() < 2 {
            return out.list(subs, |out, sub| raw(out, &path(sub, None)));
        }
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
        out.push('{');
        let times = |out: &mut Json, times| out.list(times, Json::integer);
        out.key("timings").list(timings, times);
        out.key("paths").list(&paths, raw);
        out.key("iterationPaths").integers(indices);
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
            Self::splice(&self.text, 0..self.text.len(), &self.marks, spare, None);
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
    /// What every trace of an expression or a table says about its node.
    pub kind: Box<str>,
    pub keys: Vec<Box<str>>,
    /// Results which overlap or could read as markers are listed in order.
    pub listed: bool,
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
            let mut kind = Json::default();
            kind.push(',');
            let mut keys = vec![];
            let mut listed = false;
            let mut rules = 0;
            match &self.kind {
                Kind::DecisionTableNode { content } => {
                    rules = content.rules.len();
                    kind.push_str("\"type\":\"table\"");
                    let mut inputs = std::collections::BTreeMap::new();
                    for input in content.inputs.iter() {
                        if let Some(field) = input.field.as_deref().filter(|f| !Self::computed(f)) {
                            inputs.insert(input.id.as_ref(), field);
                        }
                    }
                    if !inputs.is_empty() {
                        kind.key("inputs")
                            .record(inputs.iter().map(|(k, v)| (*k, *v)), Json::string)
                    }
                }
                Kind::ExpressionNode { content } => {
                    let attrs = &content.transform_attributes;
                    kind.push_str("\"type\":\"expression\"");
                    if let Some(path) = &attrs.output_path {
                        kind.key("resultsAt").string(&Json::path(path))
                    }
                    let paths: Vec<&str> = content.used().map(|e| e.key.as_ref()).collect();
                    listed = (paths.iter().enumerate()).any(|(i, path)| {
                        let mut earlier = paths[..i].iter();
                        path.starts_with('$') || earlier.any(|other| Target::overlap(other, path))
                    });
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
                kind: kind.as_str().into(),
                keys,
                listed,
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
            let cells = cells.iter().map(|(key, value)| (key.as_str(), *value));
            text.key("cells").record(cells, Json::string);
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
            out.key("references")
                .record(found.iter().map(|(k, v)| (*k, v)), Json::encoded)
        }
        out.push('}')
    }
}
