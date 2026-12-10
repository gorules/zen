pub mod api;
pub(crate) mod batch;
pub(crate) mod collect;
mod format;
pub(crate) mod migrate;
pub(crate) mod record;
mod v1;

pub(crate) use format::{core, transcode, value};
pub(crate) use v1::{native, rows};

pub(crate) use api::Evaluation;
use api::{
    bad, malformed, ConvertArgs, ConvertOutput, Input, LegacyTrace, Need, NodeError, Status,
    TraceError, R,
};
pub(crate) use format::graph::plain_path;
use transcode::JsonText;

use crate::decision_graph::graph::{DecisionGraphResponse, EvaluationTrace};
use crate::decision_graph::DecisionGraphTrace;
use crate::workspace::types::Trace;
use crate::EvaluationError;
use ahash::HashMap;
use serde::{Serialize, Serializer};
use serde_json::value::RawValue;
use std::sync::{Arc, OnceLock};
use strum::{EnumString, IntoStaticStr};
use zen_expression::variable::{ToVariable, Variable};

/// Trace format requested from an evaluation.
///
/// `V1` and `Legacy` apply to the compiled engine, the default. The interpreted engine always
/// produces legacy traces: any format other than `Off` returns the legacy trace, exactly as
/// before format v1 existed, and the `now`, `timezone` and `seed` evaluation options are ignored
/// by it (it reads the real clock and draws unseeded random numbers).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, EnumString, IntoStaticStr)]
#[strum(serialize_all = "camelCase")]
pub enum TraceFormat {
    #[default]
    Off,
    V1,
    Legacy,
}

impl TraceFormat {
    pub fn is_on(self) -> bool {
        self != TraceFormat::Off
    }
}

impl From<bool> for TraceFormat {
    fn from(value: bool) -> Self {
        match value {
            true => TraceFormat::V1,
            false => TraceFormat::Off,
        }
    }
}

#[derive(Debug)]
struct Document {
    json: String,
    verbatim: Option<Arc<str>>,
}

#[derive(Debug, Clone)]
pub struct TraceDocument {
    inner: Arc<Document>,
}

impl TraceDocument {
    pub(crate) fn new(json: String, verbatim: Option<Arc<str>>) -> Self {
        Self {
            inner: Arc::new(Document { json, verbatim }),
        }
    }

    pub(crate) fn failed(reason: String) -> Self {
        Self::new("null".to_string(), Some(Arc::from(reason)))
    }

    pub(crate) fn from_output(output: ConvertOutput) -> Self {
        let verbatim = match output.status {
            Status::Converted => None,
            Status::Verbatim { reason } => Some(Arc::from(reason)),
        };
        Self::new(output.json, verbatim)
    }

    pub fn json(&self) -> &str {
        &self.inner.json
    }

    pub fn raw(&self) -> Option<&RawValue> {
        serde_json::from_str(self.json()).ok()
    }

    pub fn verbatim_reason(&self) -> Option<&str> {
        self.inner.verbatim.as_deref()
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

pub(crate) fn verify() -> bool {
    static VERIFY: OnceLock<bool> = OnceLock::new();
    *VERIFY.get_or_init(|| std::env::var("ZEN_TRACE_VERIFY").is_ok_and(|v| v != "0"))
}

pub(crate) type GraphMap = HashMap<Arc<str>, DecisionGraphTrace>;

pub(crate) fn graph_v1_at(
    legacy: &Variable,
    request: &Variable,
    error: Option<(&str, &str)>,
    evaluation: Option<&Evaluation>,
) -> TraceDocument {
    let args = ConvertArgs {
        trace: LegacyTrace::Variable(legacy),
        request: Input::Variable(request),
        error: error.map(|(node, message)| NodeError {
            node,
            message: Some(message),
        }),
        engine_version: Some(crate::ENGINE_VERSION),
        documents: None,
        verify: verify(),
        evaluation,
    };
    match api::convert(args) {
        Ok(output) => TraceDocument::from_output(output),
        Err(error) => TraceDocument::failed(error.to_string()),
    }
}

pub(crate) fn policy_variable(trace: &Trace) -> Variable {
    Variable::from(serde_json::to_value(trace).unwrap_or_default())
}

pub(crate) fn policy_v1(
    trace: &Trace,
    request: &Variable,
    documents: &str,
    evaluation: Option<&Evaluation>,
) -> TraceDocument {
    let legacy = policy_variable(trace);
    let args = ConvertArgs {
        trace: LegacyTrace::Variable(&legacy),
        request: Input::Variable(request),
        error: None,
        engine_version: None,
        documents: Some(Input::Json(documents)),
        verify: verify(),
        evaluation,
    };
    match api::convert(args) {
        Ok(output) => TraceDocument::from_output(output),
        Err(error) => TraceDocument::failed(error.to_string()),
    }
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

#[doc(hidden)]
pub fn graph_runs() -> usize {
    COUNTERS.with_borrow(|c| c.runs)
}

pub(crate) fn count_columnar(planned: bool, rows: usize) {
    count(|c| match planned {
        true => c.planned += rows,
        false => c.batched += rows,
    });
}

#[doc(hidden)]
pub fn columnar_traced() -> (usize, usize) {
    COUNTERS.with_borrow(|c| (c.planned, c.batched))
}

pub(crate) fn failure(
    result: &Result<Variable, Box<EvaluationError>>,
) -> Option<(Arc<str>, String)> {
    match result.as_ref().err()?.as_ref() {
        EvaluationError::NodeError {
            node_id, source, ..
        } => Some((node_id.clone(), source.to_string())),
        _ => None,
    }
}

pub(crate) fn pair(
    request: &Variable,
    result: &Result<Variable, Box<EvaluationError>>,
    batch: &TraceBatch<'_>,
    evaluation: Option<&Evaluation>,
) -> Option<(TraceDocument, TraceDocument)> {
    let failed = failure(result);
    if result.is_err() && failed.is_none() {
        return None;
    }
    let level = batch.level(0)?;
    let error = failed.as_ref().map(|(n, m)| (&**n, m.as_str()));
    Some((
        batch.document(0)?,
        graph_v1_at(&level.legacy(), request, error, evaluation),
    ))
}

pub(crate) enum Requests<'a> {
    Owned(Vec<Variable>),
    Derived {
        data: std::rc::Rc<crate::compiled::graph::data::Data<'a>>,
        rows: Vec<std::cell::OnceCell<Variable>>,
    },
}

impl<'a> Requests<'a> {
    pub(crate) fn derived(data: std::rc::Rc<crate::compiled::graph::data::Data<'a>>) -> Self {
        let rows = (0..data.len()).map(|_| Default::default()).collect();
        Requests::Derived { data, rows }
    }

    pub(crate) fn get(&self, row: usize) -> Option<Variable> {
        match self {
            Requests::Owned(rows) => rows.get(row).cloned(),
            Requests::Derived { data, rows } => rows
                .get(row)
                .map(|cell| cell.get_or_init(|| data.materialize_row(row)).clone()),
        }
    }

    fn has(&self, row: usize) -> bool {
        match self {
            Requests::Owned(rows) => row < rows.len(),
            Requests::Derived { rows, .. } => row < rows.len(),
        }
    }
}

pub struct TraceBatch<'a> {
    hint: std::cell::Cell<usize>,
    traces: batch::Traces<'a>,
    requests: Requests<'a>,
    owned: Vec<Variable>,
    failures: Vec<Option<(Arc<str>, String)>>,
    format: TraceFormat,
    context: zen_expression::context::EvaluationContext,
}

impl<'a> TraceBatch<'a> {
    pub(crate) fn with_failures(
        traces: batch::Traces<'a>,
        requests: Requests<'a>,
        owned: Vec<Variable>,
        failures: Vec<Option<(Arc<str>, String)>>,
        format: TraceFormat,
        context: &zen_expression::context::EvaluationContext,
    ) -> Self {
        Self {
            hint: std::cell::Cell::new(256),
            traces,
            requests,
            owned,
            failures,
            format,
            context: context.clone(),
        }
    }

    fn evaluation(&self, row: usize) -> Option<Evaluation> {
        Some(crate::compiled::pinning::row_evaluation(&self.context, row))
    }

    fn write(&self, row: usize, out: &mut String) -> bool {
        let Some(failure) = self.failures.get(row).filter(|_| self.requests.has(row)) else {
            return false;
        };
        let make = || self.requests.get(row).unwrap_or(Variable::Null);
        let asked = batch::Asked::new(&make);
        self.traces.write_row(
            row,
            &asked,
            self.owned.get(row),
            Some(crate::ENGINE_VERSION),
            self.evaluation(row).as_ref(),
            failure
                .as_ref()
                .map(|(node, message)| (&**node, message.as_str())),
            out,
        );
        true
    }

    pub fn len(&self) -> usize {
        self.traces.rows()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn format(&self) -> TraceFormat {
        self.format
    }

    pub(crate) fn recorded(&self, row: usize) -> collect::Level {
        self.traces.level(row)
    }

    fn level(&self, row: usize) -> Option<collect::Level> {
        self.cleaned_level(self.traces.level(row))
    }

    fn cleaned_level(&self, mut level: collect::Level) -> Option<collect::Level> {
        for key in crate::decision_graph::cleaner::ZEN_RESERVED_PROPERTIES {
            level.strip(key);
        }
        let mut cleaner = crate::decision_graph::cleaner::VariableCleaner::new();
        level.values_mut(&mut |v| {
            if rows::reserved(v) {
                *v = v.deep_clone();
                cleaner.clean(v);
            }
        });
        Some(level)
    }

    pub fn document(&self, row: usize) -> Option<TraceDocument> {
        let mut out = String::with_capacity(self.hint.get());
        if !self.write(row, &mut out) {
            return None;
        }
        self.hint.set(out.len() + out.len() / 8);
        Some(TraceDocument::new(out, None))
    }

    pub fn trace(&self, row: usize) -> Option<EvaluationTrace> {
        if row >= self.len() {
            return None;
        }
        Some(match self.format {
            TraceFormat::Legacy => EvaluationTrace::Graph(self.level(row)?.graph_map()),
            _ => EvaluationTrace::V1(self.document(row)?),
        })
    }

    pub fn json(&self, row: usize) -> Option<String> {
        match self.format {
            TraceFormat::Legacy => serde_json::to_string(&self.trace(row)?).ok(),
            _ => self.document(row).map(|doc| doc.json().to_string()),
        }
    }

    pub fn write_all(&self, out: &mut String) -> Vec<usize> {
        let mut ends = Vec::with_capacity(self.len());
        let start = out.len();
        for row in 0..self.len() {
            if self.format == TraceFormat::Legacy {
                match self.json(row) {
                    Some(text) => out.push_str(&text),
                    None => out.push_str("null"),
                }
            } else if !self.write(row, out) {
                out.push_str("null");
            }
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

impl crate::workspace::types::EvaluateRequest<TraceFormat> {
    pub(crate) fn legacy(&self) -> crate::workspace::types::EvaluateRequest {
        crate::workspace::types::EvaluateRequest {
            policy_path: self.policy_path.clone(),
            input: self.input.clone(),
            goals: self.goals.clone(),
            trace: self.trace.is_on(),
        }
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
            performance: format!("{:.1?}", result.duration),
            result: result.output,
            trace: result.trace.map(|trace| match trace {
                PolicyTrace::V1(document) => EvaluationTrace::V1(document),
                legacy => EvaluationTrace::Policy(legacy),
            }),
        }
    }
}

impl EvaluationTrace {
    pub fn as_policy(&self) -> Option<&Trace> {
        match self {
            Self::Policy(trace) => trace.as_legacy(),
            _ => None,
        }
    }

    pub fn as_v1(&self) -> Option<&TraceDocument> {
        match self {
            Self::V1(document) => Some(document),
            Self::Policy(trace) => trace.as_v1(),
            Self::Graph(_) => None,
        }
    }

    pub fn to_variable(&self) -> Variable {
        match self {
            Self::Graph(map) => map.to_variable(),
            Self::Policy(PolicyTrace::Legacy(trace)) => policy_variable(trace),
            Self::Policy(PolicyTrace::V1(document)) | Self::V1(document) => document.to_variable(),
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
        match &self.trace {
            None => {}
            Some(EvaluationTrace::Graph(graph)) => {
                map.serialize_entry("trace", &mode.serialize_trace(&graph.to_variable()))?;
            }
            Some(other) => match mode.text() {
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
