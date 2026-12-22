use crate::decision_graph::graph::{DecisionGraph, DecisionGraphConfig, DecisionGraphResponse};
use crate::engine::{EvaluationOptions, EvaluationSerializedOptions, EvaluationTraceKind};
use crate::loader::{DynamicLoader, NoopLoader};
use crate::model::{DecisionContent, GraphContent};
use crate::nodes::custom::{DynamicCustomNode, NoopCustomNode};
use crate::nodes::function::http_handler::DynamicHttpHandler;
use crate::nodes::NodeHandlerExtensions;
use crate::{DecisionGraphValidationError, EvaluationError, RuntimeOptions};
use serde_json::Value;
use std::cell::OnceCell;
use std::sync::Arc;
use zen_expression::variable::Variable;

/// Represents a JDM decision which can be evaluated
#[derive(Debug, Clone)]
pub struct Decision {
    content: Arc<GraphContent>,
    loader: DynamicLoader,
    adapter: DynamicCustomNode,
    http_handler: DynamicHttpHandler,
    version: crate::compiled::Version,
    runtime: RuntimeOptions,
    programs: crate::compiled::Cache,
}

impl From<GraphContent> for Decision {
    fn from(value: GraphContent) -> Self {
        Self::from(Arc::new(value))
    }
}

impl From<Arc<GraphContent>> for Decision {
    fn from(value: Arc<GraphContent>) -> Self {
        Self {
            content: value,
            loader: Arc::new(NoopLoader::default()),
            adapter: Arc::new(NoopCustomNode::default()),
            http_handler: None,
            version: Default::default(),
            runtime: RuntimeOptions::default(),
            programs: Default::default(),
        }
    }
}

impl Decision {
    /// Set expression defaults for V2 evaluation and preparation.
    pub fn with_runtime_options(mut self, options: RuntimeOptions) -> Self {
        self.runtime = options;
        self
    }

    pub fn with_version(mut self, version: crate::compiled::Version) -> Self {
        self.version = version;
        self
    }

    pub fn with_loader(mut self, loader: DynamicLoader) -> Self {
        self.loader = loader;
        self.programs = Default::default();
        self
    }

    pub fn with_adapter(mut self, adapter: DynamicCustomNode) -> Self {
        self.adapter = adapter;
        self.programs = Default::default();
        self
    }

    pub fn with_http_handler(mut self, http_handler: DynamicHttpHandler) -> Self {
        self.http_handler = http_handler;
        self.programs = Default::default();
        self
    }

    /// Evaluates a decision using an in-memory reference stored in struct
    pub async fn evaluate(
        &self,
        context: Variable,
    ) -> Result<DecisionGraphResponse, Box<EvaluationError>> {
        self.evaluate_with_opts(context, Default::default()).await
    }

    /// Evaluates a decision using in-memory reference with advanced options
    pub async fn evaluate_with_opts(
        &self,
        context: Variable,
        options: EvaluationOptions,
    ) -> Result<DecisionGraphResponse, Box<EvaluationError>> {
        if self.version == crate::compiled::Version::V2 {
            let content = DecisionContent::Graph(self.content.clone());
            return self
                .programs
                .get("", &content, &self.loader, self.prepare())
                .await?
                .evaluate_with(context, options, self.runtime)
                .await;
        }
        let mut decision_graph = DecisionGraph::try_new(DecisionGraphConfig {
            content: self.content.clone(),
            max_depth: options.max_depth,
            trace: options.trace,
            iteration: 0,
            extensions: NodeHandlerExtensions {
                loader: self.loader.clone(),
                custom_node: self.adapter.clone(),
                http_handler: self.http_handler.clone(),
                compiled_cache: self.content.compiled_cache.clone(),
                dt_indexes: self.content.dt_indexes.clone(),
                stripped_functions: self.content.stripped_functions.clone(),
                validator_cache: Arc::new(OnceCell::from(self.content.validator_cache.clone())),
                ..Default::default()
            },
        })?;

        let response = decision_graph.evaluate(context).await?;

        Ok(response)
    }

    pub async fn evaluate_serialized(
        &self,
        context: Variable,
        options: EvaluationSerializedOptions,
    ) -> Result<Value, Value> {
        let response = self
            .evaluate_with_opts(
                context,
                EvaluationOptions {
                    trace: options.trace != EvaluationTraceKind::None,
                    max_depth: options.max_depth,
                },
            )
            .await;

        match response {
            Ok(ok) => Ok(ok
                .serialize_with_mode(serde_json::value::Serializer, options.trace)
                .unwrap_or_default()),
            Err(err) => Err(err
                .serialize_with_mode(serde_json::value::Serializer, options.trace)
                .unwrap_or_default()),
        }
    }

    pub async fn prepare(&self) -> Result<crate::compiled::Program, Box<EvaluationError>> {
        self.prepare_graph(false).await
    }

    /// Include instruction locations for the optional trace-v1 steps feature.
    pub async fn prepare_with_steps(
        &self,
    ) -> Result<crate::compiled::Program, Box<EvaluationError>> {
        self.prepare_graph(true).await
    }

    async fn prepare_graph(
        &self,
        steps: bool,
    ) -> Result<crate::compiled::Program, Box<EvaluationError>> {
        crate::compiled::Program::graph(
            self.content.clone(),
            self.loader.clone(),
            self.adapter.clone(),
            self.http_handler.clone(),
            steps,
        )
        .await
        .map(|program| program.with_runtime_options(self.runtime))
    }

    pub fn validate(&self) -> Result<(), DecisionGraphValidationError> {
        let decision_graph = DecisionGraph::try_new(DecisionGraphConfig {
            content: self.content.clone(),
            max_depth: 1,
            trace: false,
            iteration: 0,
            extensions: Default::default(),
        })?;

        decision_graph.validate()
    }

    pub fn compile(&mut self) -> () {
        let cm = Arc::make_mut(&mut self.content);
        cm.compile();
    }
}
