use super::CompiledGraph;
use crate::compiled::content::Content;
use crate::compiled::host::NodeHandlerExtensions;
use crate::compiled::pinning::Located;

use crate::loader::LoaderError;
use crate::EvaluationError;
use std::cell::OnceCell;
use std::error::Error;
use std::sync::Arc;
use zen_expression::context::EvaluationContext;
use zen_expression::Variable;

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
        Box::pin(compiled.nested(&content, &extensions, input, parent))
            .await
            .map_err(|error| error.to_string().into())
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
