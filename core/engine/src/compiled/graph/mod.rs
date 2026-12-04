mod batched;
pub(crate) mod call;
mod plan;
mod state;
mod step;
pub(crate) mod traced;
pub use columnar::ColumnarOutput;
pub(super) mod columnar;
pub(crate) mod data;
pub(crate) mod errors;
mod schedule;
mod schema;

use crate::compiled::content::Content;
use crate::compiled::host::graph::walker::StableDiDecisionGraph;
use crate::compiled::host::NodeHandlerExtensions;
use crate::{DecisionGraphValidationError, EvaluationError};
use schedule::Segment;
use state::Host;
use state::NodeColumn;

use std::cell::RefCell;
use std::fmt::{Debug, Formatter};
use std::sync::{Arc, OnceLock};
use step::{Body, Condition, Kind, Step, Transform};
use zen_expression::lane::Columns;
use zen_expression::lane::LaneRunner;
use zen_expression::Variable;

pub struct CompiledGraph {
    graph: StableDiDecisionGraph,
    steps: Vec<Option<Step>>,
    root: Arc<Segment>,
    dictionaries: bool,
    plan: OnceLock<plan::Plan>,
    template: OnceLock<Arc<crate::compiled::trace::collect::Template>>,
    census: usize,
    seen: std::sync::RwLock<Arc<[Arc<str>]>>,
}

pub struct CompiledPlan(Result<CompiledGraph, Invalid>);

pub(crate) enum Invalid {
    Build(DecisionGraphValidationError),
    Validation(DecisionGraphValidationError),
}

impl Invalid {
    fn duplicate(error: &DecisionGraphValidationError) -> DecisionGraphValidationError {
        match error {
            DecisionGraphValidationError::InvalidInputCount(count) => {
                DecisionGraphValidationError::InvalidInputCount(*count)
            }
            DecisionGraphValidationError::InvalidOutputCount(count) => {
                DecisionGraphValidationError::InvalidOutputCount(*count)
            }
            DecisionGraphValidationError::CyclicGraph => DecisionGraphValidationError::CyclicGraph,
            DecisionGraphValidationError::MissingNode(node) => {
                DecisionGraphValidationError::MissingNode(node.clone())
            }
        }
    }

    pub(crate) fn evaluation(&self) -> Box<EvaluationError> {
        match self {
            Invalid::Build(error) | Invalid::Validation(error) => {
                Box::new(EvaluationError::InvalidGraph(Self::duplicate(error)))
            }
        }
    }

    fn reason(&self) -> String {
        match self {
            Invalid::Build(error) => error.to_string(),
            Invalid::Validation(_) => "graph fails validation".into(),
        }
    }

    pub(crate) fn source(&self) -> Box<dyn std::error::Error> {
        match self {
            Invalid::Build(error) => Box::new(Self::duplicate(error)),
            Invalid::Validation(_) => self.evaluation().to_string().into(),
        }
    }
}

impl Debug for CompiledPlan {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Ok(_) => write!(f, "CompiledPlan(Ok)"),
            Err(invalid) => write!(f, "CompiledPlan(Err({}))", invalid.reason()),
        }
    }
}

impl CompiledPlan {
    pub fn compile(content: &Content) -> Self {
        Self(CompiledGraph::compile(content, true))
    }

    pub(crate) fn hosted(content: &Content) -> Self {
        Self(CompiledGraph::compile(content, false))
    }

    pub fn verdict(&self) -> Result<(), String> {
        self.0.as_ref().map(|_| ()).map_err(Invalid::reason)
    }

    pub(crate) fn graph(&self) -> Result<&CompiledGraph, &Invalid> {
        self.0.as_ref()
    }
}

impl CompiledGraph {
    thread_local! {
        static RUNNER: RefCell<LaneRunner> = RefCell::new(LaneRunner::new());
    }

    pub(crate) fn census() -> Vec<(String, u64, u64, u128)> {
        crate::compiled::census::Census::take()
    }

    pub(crate) fn degraded(&self) -> Vec<(Arc<str>, Arc<str>)> {
        let mut out = Vec::new();
        for step in self.steps.iter().flatten() {
            match &step.kind {
                Kind::Host(Some(why)) => out.push((step.node.id.clone(), why.clone())),
                Kind::Switch { conditions, .. } => out.extend(conditions.iter().filter_map(
                    |(_, condition)| match condition {
                        Condition::Invalid(why) => Some((step.node.id.clone(), why.clone())),
                        _ => None,
                    },
                )),
                _ => {}
            }
        }
        out
    }

    fn plan(&self) -> &plan::Plan {
        self.plan.get_or_init(|| plan::Plan::analyze(self))
    }

    pub(crate) fn template(&self) -> &Arc<crate::compiled::trace::collect::Template> {
        self.template.get_or_init(|| {
            Arc::new(crate::compiled::trace::collect::Template::new(
                self.steps
                    .iter()
                    .map(|step| step.as_ref().map(|step| step.node.clone())),
            ))
        })
    }

    pub(crate) fn plan_verdict(&self, columns: &Columns) -> Result<(), String> {
        self.plan()
            .verdict(self, columns)
            .map_err(|refusal| refusal.to_string())
    }

    pub(crate) async fn traced_batch(
        &self,
        content: &Arc<Content>,
        extensions: &NodeHandlerExtensions,
        inputs: &[Variable],
    ) -> (
        Vec<Result<Variable, Box<EvaluationError>>>,
        crate::compiled::trace::batch::Traces<'static>,
    ) {
        let mut traces =
            crate::compiled::trace::batch::Traces::new(self.template().clone(), 0, inputs.len());
        let mut results = Vec::with_capacity(inputs.len());
        for (row, input) in inputs.iter().enumerate() {
            let fresh = extensions.row(row);
            let traced = traced::Traced {
                graph: self,
                content,
                extensions: &fresh,
                parent: None,
            };
            let run = Box::pin(traced.run(input.clone())).await;
            if let Ok(result) = &run.result {
                crate::decision_graph::cleaner::VariableCleaner::new().clean(result);
            }
            traces.replaced[row] = Some(run.recording);
            results.push(run.result);
        }
        (results, traces)
    }
}
