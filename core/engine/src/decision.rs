use crate::decision_graph::graph::{DecisionGraph, DecisionGraphConfig, DecisionGraphResponse};
use crate::engine::{EvaluationOptions, EvaluationSerializedOptions};
use crate::loader::{DynamicLoader, NoopLoader};
use crate::model::GraphContent;
use crate::nodes::custom::{DynamicCustomNode, NoopCustomNode};
use crate::nodes::function::http_handler::DynamicHttpHandler;
use crate::nodes::NodeHandlerExtensions;
use crate::{DecisionGraphValidationError, EvaluationError};
use serde_json::Value;
use std::cell::OnceCell;
use std::sync::{Arc, OnceLock};
use zen_expression::variable::Variable;

/// Represents a JDM decision which can be evaluated
#[derive(Debug, Clone)]
pub struct Decision {
    content: Arc<GraphContent>,
    loader: DynamicLoader,
    adapter: DynamicCustomNode,
    http_handler: DynamicHttpHandler,
    compiled: OnceLock<Arc<crate::compiled::decision::CompiledDecision>>,
    engine: crate::compiled::Engine,
}

impl From<GraphContent> for Decision {
    fn from(value: GraphContent) -> Self {
        Self {
            content: value.into(),
            loader: Arc::new(NoopLoader::default()),
            adapter: Arc::new(NoopCustomNode::default()),
            http_handler: None,
            compiled: OnceLock::new(),
            engine: crate::compiled::Engine::Interpreted,
        }
    }
}

impl From<Arc<GraphContent>> for Decision {
    fn from(value: Arc<GraphContent>) -> Self {
        Self {
            content: value,
            loader: Arc::new(NoopLoader::default()),
            adapter: Arc::new(NoopCustomNode::default()),
            http_handler: None,
            compiled: OnceLock::new(),
            engine: crate::compiled::Engine::Interpreted,
        }
    }
}

impl Decision {
    pub fn with_loader(mut self, loader: DynamicLoader) -> Self {
        self.loader = loader;
        self.compiled = OnceLock::new();
        self
    }

    pub fn with_adapter(mut self, adapter: DynamicCustomNode) -> Self {
        self.adapter = adapter;
        self.compiled = OnceLock::new();
        self
    }

    pub fn with_http_handler(mut self, http_handler: DynamicHttpHandler) -> Self {
        self.http_handler = http_handler;
        self.compiled = OnceLock::new();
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
        if self.engine.compiled() {
            return self.compiled().evaluate_pinned(context, options).await;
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
                now: options.now,
                ..Default::default()
            },
        })?;

        let response = Box::pin(decision_graph.evaluate(context)).await?;

        Ok(response)
    }

    pub async fn evaluate_serialized(
        &self,
        context: Variable,
        options: EvaluationSerializedOptions,
    ) -> Result<Value, Value> {
        let response = self.evaluate_with_opts(context, options).await;
        DecisionGraphResponse::serialized(response)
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
        self.compiled = OnceLock::new();
        if self.engine.compiled() {
            self.compiled().compile();
        }
    }

    /// Uses the selected engine, defaulting to isolated V1 evaluations in input order.
    /// Select `EngineVersion::V2` for columnar execution.
    pub async fn evaluate_batch(
        &self,
        contexts: &[Variable],
        options: EvaluationOptions,
    ) -> Vec<Result<DecisionGraphResponse, Box<EvaluationError>>> {
        if !self.engine.compiled() {
            let mut results = Vec::with_capacity(contexts.len());
            for input in contexts {
                results.push(self.evaluate_with_opts(input.deep_clone(), options).await);
            }
            return results;
        }
        self.compiled()
            .evaluate_batch_pinned(contexts, options)
            .await
    }

    pub async fn evaluate_columns<'a>(
        &self,
        columns: &'a crate::columns::Columns<'a>,
        options: EvaluationOptions,
    ) -> crate::ColumnarOutput<'a> {
        if !self.engine.compiled() {
            let mut results = Vec::with_capacity(columns.rows);
            for row in 0..columns.rows {
                results.push(self.evaluate_with_opts(columns.row(row), options).await);
            }
            return crate::ColumnarOutput::interpreted(results, options.trace);
        }
        self.compiled()
            .evaluate_columns_pinned(columns, options)
            .await
    }

    pub(crate) fn with_engine(mut self, engine: crate::compiled::Engine) -> Self {
        self.engine = engine;
        self
    }

    pub fn with_version(&self, version: crate::EngineVersion) -> Self {
        Self {
            engine: version.into(),
            ..self.clone()
        }
    }

    pub fn version(&self) -> crate::EngineVersion {
        self.engine.version()
    }

    #[doc(hidden)]
    pub fn interpreted(&self) -> Self {
        Self {
            engine: crate::compiled::Engine::Interpreted,
            ..self.clone()
        }
    }

    #[doc(hidden)]
    pub fn compiled_engine(&self) -> Self {
        Self {
            engine: crate::compiled::Engine::Compiled,
            ..self.clone()
        }
    }

    pub(crate) fn compiled(&self) -> &crate::compiled::decision::CompiledDecision {
        self.compiled.get_or_init(|| {
            Arc::new(crate::compiled::decision::CompiledDecision::new(
                self.content.clone(),
                self.loader.clone(),
                self.adapter.clone(),
                self.http_handler.clone(),
                Default::default(),
            ))
        })
    }
}
