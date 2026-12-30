use super::wire::Json;
use super::{Arc, Name, Switch, Target, Used, ValueRef, Variable};
use crate::model::{
    DecisionNode, DecisionNodeKind as Kind, DecisionTableContent, DecisionTableHitPolicy,
};
use serde::{de::DeserializeOwned, ser::SerializeStruct, Serialize, Serializer};
use serde_json::Value;
use std::cell::Cell;
use std::fmt::Write;
use std::rc::Rc;
use std::sync::OnceLock;
use zen_expression::context::EvaluationContext;

const RAW: &str = "$serde_json::private::RawValue";
/// Records which start with such a key are not read as records by serde_json.
const PRIVATE: [&str; 2] = [RAW, "$serde_json::private::Number"];

#[derive(Debug, Clone, Default)]
pub struct Trace {
    pub(super) text: Json,
    pub(super) marks: Vec<(usize, Mark)>,
    steps: Vec<(String, String)>,
    scope: String,
    pub(super) lists: bool,
    /// Whether an item of the last loop still holds a null which a merge drops.
    pub(super) kept: bool,
}
/// What belongs at a place in the text and is not known when it is written.
#[derive(Debug, Clone)]
pub(super) enum Mark {
    /// The time a node took, once it is done.
    Time(Rc<Cell<u64>>),
    /// Results whose links show what is computed later.
    Held(Rc<[Variable]>),
    /// The end of an execution, which may have no reads or no operands.
    Execution([bool; 2]),
}

impl Serialize for Trace {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if self.deep() || self.private() {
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
    fn private(&self) -> bool {
        let starts = |key: &&str| self.text.contains(&format!("{{\"{key}\":"));
        PRIVATE.iter().any(starts)
    }
    fn read<T: DeserializeOwned>(text: &str) -> T {
        let mut text = serde_json::Deserializer::from_str(text);
        text.disable_recursion_limit();
        T::deserialize(&mut text).expect("trace document")
    }
    pub(super) fn parse<T: DeserializeOwned + From<Value>>(&self) -> T {
        if !self.private() {
            return Self::read(&self.text);
        }
        let hidden = PRIVATE.map(|key| (key, format!("\0{key}")));
        let mut text = self.text.to_string();
        for (key, other) in &hidden {
            let start = |key: &str| format!("{{{}:", Json::quoted(key));
            text = text.replace(&start(key), &start(other))
        }
        let mut doc = Self::read(&text);
        Self::reveal(&mut doc, &hidden);
        doc.into()
    }
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn reveal(v: &mut Value, hidden: &[(&str, String)]) {
        match v {
            Value::Object(fields) => {
                for (key, other) in hidden {
                    if let Some(v) = fields.remove(other) {
                        fields.insert(key.to_string(), v);
                    }
                }
                fields.values_mut().for_each(|v| Self::reveal(v, hidden))
            }
            Value::Array(items) => items.iter_mut().for_each(|v| Self::reveal(v, hidden)),
            _ => {}
        }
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
        self.lists = false
    }
    pub(super) fn mark(&mut self, mark: Mark) {
        self.marks.push((self.text.len(), mark))
    }
    pub(super) fn called(&self) -> bool {
        !self.text.is_empty()
    }
    pub(super) fn open_call(&mut self, id: &str) {
        self.text.push_str(Self::CALL);
        self.scope.push('/');
        self.scope.push_str(&Json::escape(id))
    }
    pub(super) fn close_call(&mut self) {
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
        let marks = child.marks.into_iter();
        self.marks.extend(marks.map(|(at, mark)| (base + at, mark)));
        self.lists |= child.lists;
        let steps = child.steps.into_iter();
        let steps = steps.map(|(at, body)| (format!("{}{at}", self.scope), body));
        self.steps.extend(steps)
    }

    /// Whether no execution had reads, and whether none had operands. That is
    /// said once for all of them.
    fn absent(&self) -> [bool; 2] {
        let ends = self.marks.iter().filter_map(|(_, mark)| match mark {
            Mark::Execution(without) => Some(*without),
            _ => None,
        });
        let many = ends.clone().nth(1).is_some();
        ends.fold([many; 2], |[a, b], [c, d]| [a && c, b && d])
    }
    /// Write the text with what was open, but for the times if there is a
    /// place for them.
    fn write(&self, from: usize, out: &mut Json, mut times: Option<&mut Vec<u64>>) {
        out.reserve(self.text.len() - from);
        let absent = self.absent();
        let mut at = from;
        for (position, mark) in &self.marks {
            out.push_str(&self.text[at..*position]);
            at = *position;
            match (mark, &mut times) {
                (Mark::Time(ns), Some(times)) => times.push(ns.get()),
                (Mark::Time(ns), None) => out.key("perf").integer(ns.get()),
                (Mark::Held(values), _) => {
                    let encode = |out: &mut Json, v: &Variable| out.encoded(&v.clone().into());
                    match &values[..] {
                        [v] => encode(out, v),
                        _ => out.list(&values[..], encode),
                    }
                }
                (Mark::Execution(without), _) => {
                    for (i, key) in ["readsAbsent", "operandsAbsent"].iter().enumerate() {
                        if without[i] && !absent[i] {
                            out.key(key).push_str("true")
                        }
                    }
                }
            }
        }
        out.push_str(&self.text[at..])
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
            sub.write(Self::CALL.len() - 1, &mut path, times);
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

    /// What the traces of all rows start with.
    pub(super) fn head(policy: bool, evaluation: &EvaluationContext) -> Json {
        let mut out = Json::default();
        out.push_str("{\"version\":2");
        out.key("kind")
            .string(if policy { "policy" } else { "graph" });
        out.key("engine").string(crate::ENGINE_VERSION);
        out.key("at").string(&evaluation.at());
        out.key("timezone").string(evaluation.timezone.name());
        out
    }
    pub(super) fn finish(&mut self, policy: bool, head: &Json, seed: u64, spare: &mut Json) {
        spare.clear();
        spare.push_str(head);
        write!(spare.key("seed"), "\"{seed}\"").expect("text");
        let mut requires = vec![];
        if policy {
            let absent = ["reads", "operands"].into_iter().zip(self.absent());
            let absent: Vec<_> = absent.filter(|(_, absent)| *absent).collect();
            if !absent.is_empty() {
                requires.push("absent-default");
                let name = |out: &mut Json, (name, _)| out.string(name);
                spare.key("absent").list(absent, name)
            }
            spare.key("executions").push('[');
            self.write(0, spare, None);
            spare.push(']')
        } else {
            spare.push(',');
            self.write(0, spare, None)
        }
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
        input: impl Fn(usize) -> ValueRef<'v>,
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
            if !matches!(v, ValueRef::Missing) {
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
