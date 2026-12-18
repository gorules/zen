use super::CompiledGraph;
use crate::compiled::content::Content;
use crate::compiled::host::{NodeError, NodeHandlerExtensions};
use crate::compiled::pinning::Located;

use crate::loader::LoaderError;
use crate::EvaluationError;
use std::cell::OnceCell;
use std::error::Error;
use std::ops::Deref;
use std::sync::Arc;
use zen_expression::context::EvaluationContext;
use zen_expression::lane::{Programs, Session};
use zen_expression::Variable;
use zen_types::decision::TransformAttributes;

#[derive(Clone)]
pub(crate) struct Row<'a> {
    pub(crate) id: &'a Arc<str>,
    pub(crate) input: Variable,
    pub(crate) nodes: Option<Variable>,
    pub(crate) programs: Option<&'a Arc<Programs>>,
    pub(crate) context: EvaluationContext,
}

impl Row<'_> {
    pub(crate) fn session(&self) -> Session {
        let mut session = Session::with_environment(self.input.clone())
            .with_programs(self.programs.cloned())
            .with_context(self.context.clone());
        if let Some(nodes) = &self.nodes {
            session.set_local(Variable::nodes_key(), nodes.clone());
        }
        session
    }

    pub(crate) fn error(&self, source: impl Into<Box<dyn Error>>) -> NodeError {
        NodeError::new(self.id.clone(), source)
    }

    pub(crate) fn source(&self, attributes: &TransformAttributes) -> Result<Variable, NodeError> {
        match &attributes.input_field {
            None => Ok(self.input.clone()),
            Some(input_field) => {
                let mut session = self.session();
                session.locate(Located::input(self.id));
                session
                    .run_standard(input_field.deref())
                    .map_err(|err| self.error(crate::compiled::exact::Failure::input(err)))
            }
        }
    }
}

pub(crate) struct Call<'a> {
    pub(crate) node: &'a str,
    pub(crate) key: &'a str,
    pub(crate) extensions: &'a NodeHandlerExtensions,
}

pub(crate) enum Load {
    Graph(Arc<Content>),
    Kind(&'static str),
}

impl Call<'_> {
    pub(crate) async fn load(&self) -> Result<Load, LoaderError> {
        let loader = self.extensions.loader();
        let content = loader.load(self.key).await?;
        let kind = content.kind();
        match content.into_graph_arc() {
            Some(graph) => Ok(Load::Graph(
                self.extensions
                    .prepared
                    .graph(self.key, graph, loader)
                    .await,
            )),
            None => Ok(Load::Kind(kind)),
        }
    }

    pub(super) fn compiled(graph: &Content) -> Result<&CompiledGraph, Box<dyn Error>> {
        let plan = graph
            .compiled_plan
            .as_deref()
            .ok_or_else(Self::uncompiled)?;
        plan.graph().map_err(|invalid| invalid.source())
    }

    pub(super) fn uncompiled() -> Box<dyn Error> {
        "sub-decision is not compiled".into()
    }

    pub(super) fn kind(key: &str, kind: &str) -> Box<dyn Error> {
        format!("sub-decision '{key}' is a {kind}, expected graph").into()
    }

    #[allow(clippy::arc_with_non_send_sync)]
    pub(super) fn sub_extensions(
        &self,
        content: &Content,
        context: &EvaluationContext,
    ) -> NodeHandlerExtensions {
        NodeHandlerExtensions {
            context: context.nested(Located::decision(self.node, self.key)),
            depth: self.extensions.depth + 1,
            stripped_functions: content.stripped_functions.clone(),
            validator_cache: Arc::new(OnceCell::from(content.validator_cache.clone())),
            ..self.extensions.clone()
        }
    }

    pub(crate) async fn run(
        &self,
        graph: &Arc<Content>,
        input: Variable,
        parent: Option<Variable>,
        context: &EvaluationContext,
    ) -> Result<Variable, Box<dyn Error>> {
        let compiled = Self::compiled(graph)?;
        let content = compiled.schemas(graph, self.extensions.loader()).await;
        let extensions = self.sub_extensions(&content, context);
        let results = Box::pin(compiled.nested_rows(
            &content,
            &extensions,
            std::slice::from_ref(&input),
            &[parent],
            None,
            None,
        ))
        .await;
        match results.into_iter().next() {
            Some(Ok(result)) => Ok(result),
            Some(Err(error)) => Err(error.to_string().into()),
            None => Ok(Variable::empty_object()),
        }
    }

    pub(crate) async fn documented(
        &self,
        graph: &Arc<Content>,
        input: Variable,
        context: &EvaluationContext,
    ) -> Result<crate::compiled::trace::GraphResult, Box<dyn Error>> {
        let compiled = Self::compiled(graph)?;
        let content = compiled.schemas(graph, self.extensions.loader()).await;
        let extensions = self.sub_extensions(&content, context);
        let inputs = std::slice::from_ref(&input);
        Ok(Box::pin(compiled.traced_with(
            &content,
            &extensions,
            inputs,
            |mut results, batch, performance| {
                let result = results
                    .pop()
                    .ok_or_else(|| Box::new(EvaluationError::DepthLimitExceeded))??;
                Ok(crate::DecisionGraphResponse {
                    performance: performance.to_owned(),
                    result,
                    trace: batch.map(|b| b.recorded(0).script_trace()),
                })
            },
        ))
        .await)
    }
}
