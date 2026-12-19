//! Graph frontend. Validation, lowering and source coordinates live here.
//! Both row and column adapters invoke the same linked physical program.
pub(crate) mod call;
pub(super) mod columnar;
pub use columnar::ColumnarOutput;
pub(in crate::compiled) mod link;
mod lower;
mod projection;
#[cfg(test)]
mod resolution;
mod services;
mod snapshot;
#[cfg(test)]
mod switches;
#[cfg(test)]
mod tests;

use crate::compiled::content::Content;
use crate::compiled::runtime::{Body, Edge, Key, Step};
use crate::compiled::trace::collect::Template;
use crate::{DecisionGraphValidationError, EvaluationError};
use std::fmt::{Debug, Formatter};
use std::sync::{Arc, Mutex, OnceLock};
use zen_expression::lane::Columns;
use zen_types::decision::DecisionNode;

// Before loader resolution a call names a graph-local key. It cannot be
// used to index the linked program's function table.
#[repr(transparent)]
#[derive(Clone, Copy)]
struct Target(usize);

pub struct CompiledGraph {
    body: Body<Step<Target>>,
    nodes: Vec<Arc<DecisionNode>>,
    pub(in crate::compiled) parents: Arc<[Vec<Edge>]>,
    targets: Vec<Key>,
    degraded: Vec<(Key, Key)>,
    dictionaries: bool,
    template: OnceLock<Arc<Template>>,
    layouts: super::input::GraphLayouts,
    cache: Mutex<Option<Arc<link::Linked>>>,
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
        Self(CompiledGraph::compile(content))
    }

    pub fn verdict(&self) -> Result<(), String> {
        self.0.as_ref().map(|_| ()).map_err(Invalid::reason)
    }

    pub(crate) fn graph(&self) -> Result<&CompiledGraph, &Invalid> {
        self.0.as_ref()
    }
}

impl CompiledGraph {
    pub(crate) fn census() -> Vec<(String, u64, u64, u128)> {
        crate::compiled::census::Census::take()
    }

    pub(crate) fn degraded(&self) -> Vec<(Key, Key)> {
        self.degraded.clone()
    }

    pub(crate) fn warm(&self) {
        if self.targets.is_empty() {
            self.local();
        }
    }

    pub(crate) fn template(&self) -> &Arc<Template> {
        self.template
            .get_or_init(|| Arc::new(Template::new(self.nodes.iter().cloned().map(Some))))
    }

    pub(crate) fn plan_verdict(&self, _columns: &Columns) -> Result<(), String> {
        self.warm();
        Ok(())
    }
}
