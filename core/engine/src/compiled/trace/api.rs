use super::{Event, GraphEvents, PolicyEvents};
use crate::{policy::Trace, EvaluationTrace};
use serde::{Serialize, Serializer};
use serde_json::Value;
use std::{
    cell::Cell,
    sync::{Arc, OnceLock},
};
#[derive(Debug, Clone)]
pub struct TraceDocument(Arc<Document>);
// Keep metadata typed. A child hands its event list straight to its
// caller without constructing and stripping an intermediate JSON header.
#[derive(Debug)]
struct Document {
    data: Data,
    json: OnceLock<String>,
}
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum Data {
    Encoded(Value),
    Events {
        kind: &'static str,
        version: u8,
        engine: &'static str,
        #[serde(rename = "evaluatedAt")]
        evaluated_at: Arc<str>,
        timezone: Arc<str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        seed: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        requires: Option<[&'static str; 1]>,
        #[serde(flatten)]
        body: Body,
    },
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "lowercase")]
enum Body {
    Nodes(GraphEvents),
    Executions(Vec<PolicyEvents>),
}
impl TraceDocument {
    fn store(data: Data) -> Self {
        Self(Arc::new(Document {
            data,
            json: OnceLock::new(),
        }))
    }
    pub(crate) fn new(value: Value) -> Self {
        Self::store(Data::Encoded(value))
    }
    pub(crate) fn graph(
        cx: &zen_expression::context::EvaluationContext,
        row: usize,
        events: Vec<Event>,
    ) -> Self {
        let rows = events.iter().any(Event::result_rows);
        Self::recorded(cx, row, "graph", Body::Nodes(GraphEvents(events)), rows)
    }
    pub(crate) fn policy(
        cx: &zen_expression::context::EvaluationContext,
        row: usize,
        events: Vec<PolicyEvents>,
    ) -> Self {
        Self::recorded(cx, row, "policy", Body::Executions(events), false)
    }
    fn recorded(
        context: &zen_expression::context::EvaluationContext,
        row: usize,
        kind: &'static str,
        body: Body,
        rows: bool,
    ) -> Self {
        Self::store(Data::Events {
            kind,
            version: 1,
            engine: crate::ENGINE_VERSION,
            evaluated_at: context.evaluated_at(),
            timezone: context.zone(),
            seed: context.at(row).seed(),
            requires: rows.then_some(["result-rows"]),
            body,
        })
    }
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).expect("serializable trace")
    }
    pub(super) fn nodes(&self) -> Value {
        match &self.0.data {
            Data::Events {
                body: Body::Nodes(v),
                ..
            } => v.nodes(),
            Data::Encoded(v) => v["nodes"].clone(),
            _ => Value::Null,
        }
    }
    pub fn json(&self) -> &str {
        self.0
            .json
            .get_or_init(|| serde_json::to_string(self).expect("serializable trace"))
    }
}
impl Serialize for TraceDocument {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.0.data.serialize(s)
    }
}
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum PolicyTrace {
    Legacy(Trace),
    V1(TraceDocument),
}
impl PolicyTrace {
    pub fn as_legacy(&self) -> Option<&Trace> {
        if let Self::Legacy(t) = self {
            Some(t)
        } else {
            None
        }
    }
    pub fn into_legacy(self) -> Option<Trace> {
        if let Self::Legacy(t) = self {
            Some(t)
        } else {
            None
        }
    }
    pub fn as_v1(&self) -> Option<&TraceDocument> {
        if let Self::V1(t) = self {
            Some(t)
        } else {
            None
        }
    }
}
impl From<Trace> for PolicyTrace {
    fn from(t: Trace) -> Self {
        Self::Legacy(t)
    }
}
impl From<Trace> for EvaluationTrace {
    fn from(t: Trace) -> Self {
        Self::Policy(t)
    }
}
impl From<PolicyTrace> for EvaluationTrace {
    fn from(t: PolicyTrace) -> Self {
        match t {
            PolicyTrace::Legacy(t) => Self::Policy(t),
            PolicyTrace::V1(t) => Self::V1(t),
        }
    }
}
impl EvaluationTrace {
    pub fn as_v1(&self) -> Option<&TraceDocument> {
        if let Self::V1(t) = self {
            Some(t)
        } else {
            None
        }
    }
}
#[derive(Debug, Default)]
pub struct Traces(pub(crate) Vec<Option<TraceDocument>>);
impl Traces {
    pub fn document(&self, row: usize) -> Option<&TraceDocument> {
        self.0.get(row)?.as_ref()
    }
    pub fn write_all(&self, out: &mut String) -> Vec<usize> {
        self.0
            .iter()
            .map(|t| {
                out.push_str(t.as_ref().map_or("null", TraceDocument::json));
                let end = out.len();
                out.push('\n');
                end
            })
            .collect()
    }
}
#[doc(hidden)]
pub(crate) mod counters {
    use super::Cell;
    thread_local! {
    pub(crate) static GRAPHS:Cell<usize>=const{Cell::new(0)};
    pub(crate) static PLANNED:Cell<usize>=const{Cell::new(0)};
    pub(crate) static BATCHED:Cell<usize>=const{Cell::new(0)};
    }
    pub struct Counters;
    impl Counters {
        pub fn graph_runs() -> usize {
            GRAPHS.get()
        }
        pub fn columnar_traced() -> (usize, usize) {
            (PLANNED.get(), BATCHED.get())
        }
    }
}
#[doc(hidden)]
pub use counters::Counters as testing;
