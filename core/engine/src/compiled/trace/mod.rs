pub mod api;
pub(crate) mod batch;
mod bound;
mod chain;
pub(crate) mod collect;
mod format;
mod frozen;
mod publication;
mod reuse;
mod script;
mod shape;
mod v1;

pub(crate) use format::{core, transcode, value};
pub(crate) use publication::Rows as RecordWrite;
pub(crate) use v1::policy::{Execution, Outcome, PolicyDocument, PolicySite};
pub(crate) use v1::{native, rows};

pub(crate) use api::Evaluation;
use api::{bad, R};
use transcode::JsonText;

use crate::decision_graph::graph::{DecisionGraphResponse, EvaluationTrace};
use crate::workspace::types::Trace;
use crate::EvaluationError;
use serde::{Serialize, Serializer};
use serde_json::value::RawValue;
use std::sync::{Arc, Mutex, OnceLock};
use zen_expression::variable::{ToVariable, Variable};

enum Document {
    Rendered(String),
    Deferred {
        json: OnceLock<String>,
        source: Mutex<Option<Box<frozen::Frozen>>>,
    },
}

impl Document {
    fn json(&self) -> &str {
        match self {
            Self::Rendered(json) => json,
            Self::Deferred { json, source } => json.get_or_init(|| {
                let mut source = source.lock().unwrap_or_else(|e| e.into_inner());
                let text = source.as_ref().expect("first document read").encode();
                *source = None;
                text
            }),
        }
    }
}

impl std::fmt::Debug for Document {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Document")
            .field("json", &self.json())
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct TraceDocument {
    inner: Arc<Document>,
}

impl TraceDocument {
    pub(crate) fn new(json: String) -> Self {
        Self {
            inner: Arc::new(Document::Rendered(json)),
        }
    }

    pub fn json(&self) -> &str {
        self.inner.json()
    }

    pub fn raw(&self) -> Option<&RawValue> {
        serde_json::from_str(self.json()).ok()
    }

    pub fn to_variable(&self) -> Variable {
        api::parse_document(self.json()).unwrap_or(Variable::Null)
    }

    pub fn to_value(&self) -> serde_json::Value {
        serde_json::from_str(self.json()).unwrap_or_default()
    }
}

fn json_serializer<S>() -> bool {
    std::any::type_name::<S>().starts_with("&mut serde_json::ser::Serializer<")
}

struct Unchecked<'a>(&'a str);

impl Serialize for Unchecked<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        const TOKEN: &str = "$serde_json::private::RawValue";
        let mut s = serializer.serialize_struct(TOKEN, 1)?;
        s.serialize_field(TOKEN, self.0)?;
        s.end()
    }
}

impl Serialize for TraceDocument {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match json_serializer::<S>() {
            true => Unchecked(self.json()).serialize(serializer),
            false => JsonText(self.json()).serialize(serializer),
        }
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
        match self {
            Self::Legacy(t) => Some(t),
            Self::V1(_) => None,
        }
    }

    pub fn into_legacy(self) -> Option<Trace> {
        match self {
            Self::Legacy(t) => Some(t),
            Self::V1(_) => None,
        }
    }

    pub fn as_v1(&self) -> Option<&TraceDocument> {
        match self {
            Self::V1(d) => Some(d),
            Self::Legacy(_) => None,
        }
    }
}

pub(crate) fn policy_variable(trace: &Trace) -> Variable {
    Variable::from(serde_json::to_value(trace).unwrap_or_default())
}

pub(crate) type GraphResult = Result<DecisionGraphResponse, Box<EvaluationError>>;

#[derive(Default)]
struct Counters {
    planned: usize,
    batched: usize,
    runs: usize,
}

thread_local! {
    static COUNTERS: std::cell::RefCell<Counters> = std::cell::RefCell::new(Counters::default());
}

fn count(update: impl FnOnce(&mut Counters)) {
    COUNTERS.with_borrow_mut(update);
}

pub(crate) fn count_run() {
    count(|c| c.runs += 1);
}

pub(crate) fn count_columnar(planned: bool, rows: usize) {
    count(|c| match planned {
        true => c.planned += rows,
        false => c.batched += rows,
    });
}

#[doc(hidden)]
pub fn graph_runs() -> usize {
    COUNTERS.with_borrow(|c| c.runs)
}

#[doc(hidden)]
pub fn columnar_traced() -> (usize, usize) {
    COUNTERS.with_borrow(|c| (c.planned, c.batched))
}

pub struct TraceBatch<'a> {
    hint: std::cell::Cell<usize>,
    traces: batch::Recorded<'a>,
    mixed: std::cell::OnceCell<Vec<bool>>,
    requests: crate::compiled::runtime::Requests<'a>,
    failures: Vec<Option<String>>,
    context: zen_expression::context::EvaluationContext,
    header: std::cell::OnceCell<String>,
}

impl<'a> TraceBatch<'a> {
    pub(in crate::compiled) fn new(
        bundle: &crate::compiled::graph::link::Bundle<'_>,
        events: crate::compiled::runtime::Events<'a>,
        logs: Vec<Option<Variable>>,
        requests: crate::compiled::runtime::Requests<'a>,
        failures: Vec<Option<String>>,
        context: &zen_expression::context::EvaluationContext,
    ) -> Self {
        Self {
            hint: std::cell::Cell::new(256),
            traces: batch::Recorded::new(bundle, events, logs),
            mixed: std::cell::OnceCell::new(),
            requests,
            failures,
            context: context.clone(),
            header: std::cell::OnceCell::new(),
        }
    }

    fn mixed(&self) -> &[bool] {
        self.mixed.get_or_init(|| batch::mixed_loops(&self.traces))
    }

    fn header(&self) -> &str {
        self.header.get_or_init(|| {
            let mut out = String::from("{\"version\":1,\"kind\":\"graph\",\"engine\":");
            value::write_str(crate::ENGINE_VERSION, &mut out);
            Evaluation {
                seed: None,
                ..crate::compiled::pinning::evaluation(&self.context)
            }
            .write(&mut out);
            out
        })
    }

    fn write(&self, row: usize, out: &mut String, defer: bool) -> frozen::Pending {
        let failure = self.failures[row].as_deref().map(Some);
        let request = std::cell::OnceCell::new();
        let mixed = self.mixed();
        let root = batch::Request {
            source: &self.requests,
            row,
            value: &request,
            mixed,
        };
        let projected = self.traces.project(root, failure.is_none());
        let mut writer = rows::RowWriter::new(self.traces.template());
        if defer && failure.is_none() {
            writer.pending = Some(frozen::Pending::default());
        } else if failure.is_none()
            && !matches!(&projected, batch::Projected::Records(level) if level.inherited.is_none())
        {
            writer.reuse = self.traces.reuse();
        }
        writer.begin(self.header(), self.context.row_seed(row), out);
        match projected {
            batch::Projected::Shared(series) => writer.root_series(series, out),
            batch::Projected::Records(ref level) => {
                writer.records(level, root.get(), failure, mixed, out);
            }
        }
        writer.finish(out);
        writer.pending.unwrap_or_default()
    }

    pub fn len(&self) -> usize {
        self.traces.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn recorded(&self, row: usize) -> collect::Level {
        self.traces.level(row)
    }

    pub fn document(&self, row: usize) -> Option<TraceDocument> {
        if row >= self.len() {
            return None;
        }
        let mut out = String::with_capacity(self.hint.get());
        let pending = self.write(row, &mut out, true);
        match pending.finish(out) {
            Ok(source) => Some(TraceDocument {
                inner: Arc::new(Document::Deferred {
                    json: OnceLock::new(),
                    source: Mutex::new(Some(Box::new(source))),
                }),
            }),
            Err(text) => {
                crate::compiled::census::Census::domain("trace immediate documents", 1, 0);
                self.hint.set(text.len() + text.len() / 8);
                Some(TraceDocument::new(text))
            }
        }
    }

    pub fn trace(&self, row: usize) -> Option<EvaluationTrace> {
        self.document(row).map(EvaluationTrace::V1)
    }

    pub fn json(&self, row: usize) -> Option<String> {
        let mut out = String::with_capacity(self.hint.get());
        if row >= self.len() {
            return None;
        }
        self.write(row, &mut out, false);
        self.hint.set(out.len() + out.len() / 8);
        Some(out)
    }

    pub fn write_all(&self, out: &mut String) -> Vec<usize> {
        let mut ends = Vec::with_capacity(self.len());
        let start = out.len();
        for row in 0..self.len() {
            self.write(row, out, false);
            if row == 0 {
                let first = out.len() - start;
                out.reserve((first + first / 16 + 16).saturating_mul(self.len() - 1));
            }
            ends.push(out.len());
            out.push('\n');
        }
        ends
    }

    pub(crate) fn responses(
        &self,
        results: Vec<Result<Variable, Box<EvaluationError>>>,
        performance: &str,
    ) -> Vec<GraphResult> {
        results
            .into_iter()
            .enumerate()
            .map(|(row, result)| match result {
                Ok(result) => Ok(DecisionGraphResponse {
                    performance: performance.to_string(),
                    result,
                    trace: self.trace(row),
                }),
                Err(error) => match *error {
                    EvaluationError::NodeError {
                        node_id, source, ..
                    } => {
                        let trace = self.trace(row).map(|t| match t {
                            EvaluationTrace::Graph(map) => map.to_variable(),
                            other => other.to_variable(),
                        });
                        Err(Box::new(EvaluationError::NodeError {
                            node_id,
                            trace,
                            source,
                        }))
                    }
                    other => Err(Box::new(other)),
                },
            })
            .collect()
    }
}

impl From<crate::workspace::types::EvaluationResult> for crate::workspace::EvaluationResult {
    fn from(result: crate::workspace::types::EvaluationResult) -> Self {
        Self {
            output: result.output,
            duration: result.duration,
            trace: result.trace.map(PolicyTrace::Legacy),
        }
    }
}

impl From<crate::workspace::types::EvaluationError> for crate::workspace::EvaluationError {
    fn from(error: crate::workspace::types::EvaluationError) -> Self {
        use crate::workspace::types::EvaluationError as Legacy;
        match error {
            Legacy::PolicyNotFound(path) => Self::PolicyNotFound(path),
            Legacy::GraphNotEvaluable(path) => Self::GraphNotEvaluable(path),
            Legacy::ImportNotFound {
                policy_path,
                import,
            } => Self::ImportNotFound {
                policy_path,
                import,
            },
            Legacy::CompilationErrors { policy_path } => Self::CompilationErrors { policy_path },
            Legacy::GoalNotFound(goal) => Self::GoalNotFound(goal),
            Legacy::Unsupported(reason) => Self::Unsupported(reason),
            Legacy::MissingRequiredInputs { goals, missing } => {
                Self::MissingRequiredInputs { goals, missing }
            }
            Legacy::InputValidationFailed { errors } => Self::InputValidationFailed { errors },
            Legacy::ExpressionFailed {
                policy_path,
                block_id,
                expression,
                source,
                partial_trace,
            } => Self::ExpressionFailed {
                policy_path,
                block_id,
                expression,
                source,
                partial_trace: partial_trace.map(|trace| Box::new(PolicyTrace::Legacy(*trace))),
            },
        }
    }
}

impl From<crate::workspace::EvaluationResult> for DecisionGraphResponse {
    fn from(result: crate::workspace::EvaluationResult) -> Self {
        Self {
            performance: core::perf_text(result.duration.as_nanos() as u64, |text| {
                text.to_string()
            }),
            result: result.output,
            trace: result.trace.map(EvaluationTrace::from),
        }
    }
}

impl From<PolicyTrace> for EvaluationTrace {
    fn from(trace: PolicyTrace) -> Self {
        match trace {
            PolicyTrace::Legacy(trace) => Self::Policy(trace),
            PolicyTrace::V1(document) => Self::V1(document),
        }
    }
}

impl EvaluationTrace {
    pub fn as_policy(&self) -> Option<&Trace> {
        match self {
            Self::Policy(trace) => Some(trace),
            _ => None,
        }
    }

    pub fn as_v1(&self) -> Option<&TraceDocument> {
        match self {
            Self::V1(document) => Some(document),
            _ => None,
        }
    }

    pub fn to_variable(&self) -> Variable {
        match self {
            Self::Graph(map) => map.to_variable(),
            Self::Policy(trace) => policy_variable(trace),
            Self::V1(document) => document.to_variable(),
        }
    }
}

impl DecisionGraphResponse {
    pub fn serialize_with_mode<S>(
        &self,
        serializer: S,
        mode: crate::EvaluationTraceKind,
    ) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;
        use zen_expression::variable::ToVariable;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("performance", &self.performance)?;
        map.serialize_entry("result", &self.result)?;
        match (&self.trace, mode) {
            (None, _) => {}
            (Some(_), crate::EvaluationTraceKind::None) => {
                map.serialize_entry("trace", &serde_json::Value::Null)?
            }
            (Some(EvaluationTrace::Graph(graph)), _) => {
                map.serialize_entry("trace", &mode.serialize_trace(&graph.to_variable()))?;
            }
            (Some(other), _) => match mode.text() {
                true => {
                    map.serialize_entry("trace", &serde_json::to_string(other).unwrap_or_default())?
                }
                false => map.serialize_entry("trace", other)?,
            },
        }
        map.end()
    }

    pub(crate) fn serialized(
        response: Result<Self, Box<EvaluationError>>,
    ) -> Result<serde_json::Value, serde_json::Value> {
        match response {
            Ok(ok) => Ok(serde_json::to_value(&ok).unwrap_or_default()),
            Err(err) => Err(serde_json::to_value(&*err).unwrap_or_default()),
        }
    }
}

impl From<crate::workspace::types::EvaluationResult> for DecisionGraphResponse {
    fn from(result: crate::workspace::types::EvaluationResult) -> Self {
        crate::workspace::EvaluationResult::from(result).into()
    }
}

#[cfg(test)]
mod tests;
