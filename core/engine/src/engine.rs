use crate::decision::Decision;
use crate::decision_graph::graph::{DecisionGraphResponse, EvaluationTrace};
use crate::error::ContentKindError;
use crate::loader::{ClosureLoader, DynamicLoader, LoaderResponse, LoaderResult, NoopLoader};
use crate::model::{DecisionContent, GraphContent};
use crate::nodes::custom::{DynamicCustomNode, NoopCustomNode};
use crate::nodes::function::http_handler::DynamicHttpHandler;
use crate::policy::runtime::{CompiledEntry, CompiledSet};
use crate::{CompileFailure, EvaluationError};
use arc_swap::ArcSwapOption;
use serde_json::Value;
use std::fmt::Debug;
use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::task::{Context, Waker};
use std::time::Duration;
use strum::{EnumString, IntoStaticStr};
use zen_expression::context::{Instant, Timezone};
use zen_expression::variable::Variable;

/// Structure used for generating and evaluating JDM decisions
#[derive(Clone)]
pub struct DecisionEngine {
    loader: DynamicLoader,
    adapter: DynamicCustomNode,
    http_handler: DynamicHttpHandler,
    version: crate::compiled::Version,
    compiled: Arc<ArcSwapOption<CompiledSet>>,
    programs: crate::compiled::Cache,
}

impl Debug for DecisionEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecisionEngine")
            .field("loader", &self.loader)
            .field("adapter", &self.adapter)
            .field("http_handler", &self.http_handler)
            .finish()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct EvaluationOptions {
    pub trace: bool,
    pub max_depth: u8,
    pub now: Option<Instant>,
    pub timezone: Option<Timezone>,
    pub seed: Option<u64>,
    /// How many rows of a batch may wait at once, for a request or a timer in
    /// a function. It counts rows, not requests: a script which sends ten for
    /// its row still does.
    pub network_concurrency: NonZeroUsize,
    /// How long a function may take for one row once it has to wait. It ends
    /// the row with an error, the others go on.
    pub network_timeout: Duration,
}

impl Default for EvaluationOptions {
    fn default() -> Self {
        Self {
            trace: false,
            max_depth: 10,
            now: None,
            timezone: None,
            seed: None,
            network_concurrency: const { NonZeroUsize::new(100).unwrap() },
            network_timeout: Duration::from_secs(60),
        }
    }
}

impl From<EvaluationSerializedOptions> for EvaluationOptions {
    fn from(options: EvaluationSerializedOptions) -> Self {
        Self {
            trace: options.trace != EvaluationTraceKind::None,
            max_depth: options.max_depth,
            now: options.now,
            timezone: options.timezone,
            seed: options.seed,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct EvaluationSerializedOptions {
    pub trace: EvaluationTraceKind,
    pub max_depth: u8,
    pub now: Option<Instant>,
    pub timezone: Option<Timezone>,
    pub seed: Option<u64>,
}

impl Default for EvaluationSerializedOptions {
    fn default() -> Self {
        Self {
            trace: EvaluationTraceKind::None,
            max_depth: 10,
            now: None,
            timezone: None,
            seed: None,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, EnumString, IntoStaticStr)]
#[strum(serialize_all = "camelCase")]
pub enum EvaluationTraceKind {
    #[default]
    None,
    Default,
    String,
    Reference,
    ReferenceString,
}

impl EvaluationTraceKind {
    pub fn serialize_trace(&self, trace: &Variable) -> Value {
        match self {
            EvaluationTraceKind::None => Value::Null,
            EvaluationTraceKind::Default => serde_json::to_value(&trace).unwrap_or_default(),
            EvaluationTraceKind::String => {
                Value::String(serde_json::to_string(&trace).unwrap_or_default())
            }
            EvaluationTraceKind::Reference => {
                serde_json::to_value(&trace.serialize_ref()).unwrap_or_default()
            }
            EvaluationTraceKind::ReferenceString => {
                Value::String(serde_json::to_string(&trace.serialize_ref()).unwrap_or_default())
            }
        }
    }
}

impl Default for DecisionEngine {
    fn default() -> Self {
        Self::new(
            Arc::new(NoopLoader::default()),
            Arc::new(NoopCustomNode::default()),
        )
    }
}

impl DecisionEngine {
    pub fn new(loader: DynamicLoader, adapter: DynamicCustomNode) -> Self {
        Self {
            loader,
            adapter,
            http_handler: None,
            version: Default::default(),
            compiled: Arc::new(ArcSwapOption::empty()),
            programs: Default::default(),
        }
    }

    pub fn with_adapter(mut self, adapter: DynamicCustomNode) -> Self {
        self.adapter = adapter;
        self.compiled = Arc::new(ArcSwapOption::empty());
        self.programs = Default::default();
        self
    }

    pub fn with_version(mut self, version: crate::compiled::Version) -> Self {
        self.version = version;
        self
    }

    pub fn with_loader(mut self, loader: DynamicLoader) -> Self {
        self.loader = loader;
        self.compiled = Arc::new(ArcSwapOption::empty());
        self.programs = Default::default();
        self
    }

    pub fn with_http_handler(mut self, http_handler: DynamicHttpHandler) -> Self {
        self.http_handler = http_handler;
        self.compiled = Arc::new(ArcSwapOption::empty());
        self.programs = Default::default();
        self
    }

    pub fn with_closure_loader<F, O>(mut self, loader: F) -> Self
    where
        F: Fn(String) -> O + Sync + Send + 'static,
        O: Future<Output = LoaderResponse> + Send,
    {
        self.loader = Arc::new(ClosureLoader::new(loader));
        self.compiled = Arc::new(ArcSwapOption::empty());
        self.programs = Default::default();
        self
    }

    pub async fn prepare(
        &self,
        key: &str,
        goals: &[Arc<str>],
    ) -> Result<crate::compiled::Program, Box<EvaluationError>> {
        let content = self.loader.load(key).await?;
        self.program(key, content, goals).await
    }

    async fn program(
        &self,
        key: &str,
        content: Arc<DecisionContent>,
        goals: &[Arc<str>],
    ) -> Result<crate::compiled::Program, Box<EvaluationError>> {
        match content.as_ref() {
            DecisionContent::Graph(g) => self.decision_from_graph(g.clone()).prepare().await,
            DecisionContent::Policy(_) => {
                crate::compiled::Program::policy(self.loader.clone(), key, content, goals).await
            }
        }
    }

    pub fn compile(&self) -> Vec<CompileFailure> {
        let Some(keys) = self.loader.keys() else {
            return Vec::new();
        };

        let set = CompiledSet::build_sync(&self.loader, &keys);

        let failures = set.failures().to_vec();
        self.compiled.store(Some(Arc::new(set)));
        if self.version == crate::compiled::Version::V2 {
            let warm = std::pin::pin!(self.warm(&keys));
            let _ = warm.poll(&mut Context::from_waker(Waker::noop()));
        }
        failures
    }

    /// Loads every decision before preparing one, as a cached loader may
    /// replace a linked document when it is loaded by itself.
    async fn warm(&self, keys: &[Arc<str>]) {
        let keys = || keys.iter().take(crate::compiled::Cache::CAPACITY);
        for key in keys() {
            let _ = self.loader.load(key).await;
        }
        for key in keys() {
            let _ = self.current(key).await;
        }
    }

    /// The program of a decision, prepared again when a document it uses changed.
    async fn current(
        &self,
        key: &str,
    ) -> Result<Arc<crate::compiled::Program>, Box<EvaluationError>> {
        let content = self.loader.load(key).await?;
        let prepare = self.program(key, content.clone(), &[]);
        self.programs
            .get(key, &content, &self.loader, prepare)
            .await
    }

    pub fn compile_failures(&self) -> Vec<CompileFailure> {
        self.compiled
            .load_full()
            .map(|set| set.failures().to_vec())
            .unwrap_or_default()
    }

    /// Evaluates a decision through loader using a key
    pub async fn evaluate<K>(
        &self,
        key: K,
        context: Variable,
    ) -> Result<DecisionGraphResponse, Box<EvaluationError>>
    where
        K: AsRef<str>,
    {
        self.evaluate_with_opts(key, context, Default::default())
            .await
    }

    /// Evaluates a decision through loader using a key with advanced options
    pub async fn evaluate_with_opts<K>(
        &self,
        key: K,
        context: Variable,
        options: EvaluationOptions,
    ) -> Result<DecisionGraphResponse, Box<EvaluationError>>
    where
        K: AsRef<str>,
    {
        let key_str = key.as_ref();
        if self.version == crate::compiled::Version::V2 {
            return self
                .current(key_str)
                .await?
                .evaluate(context, options)
                .await;
        }
        if let Some(set) = self.compiled.load_full() {
            if let Some(entry) = set.get(key_str) {
                return match entry {
                    CompiledEntry::Policy(artifact) => artifact
                        .evaluate_entry(key_str, context, options.trace)
                        .map(|r| DecisionGraphResponse {
                            performance: format!("{:.1?}", r.duration),
                            result: r.output,
                            trace: r.trace.map(EvaluationTrace::Policy),
                        })
                        .map_err(|e| Box::new(EvaluationError::Policy(e))),
                    CompiledEntry::Graph(graph) => {
                        self.decision_from_graph(graph)
                            .evaluate_with_opts(context, options)
                            .await
                    }
                };
            }
        }
        let content = self.loader.load(key_str).await?;
        match content.as_ref() {
            DecisionContent::Graph(_) => {
                let decision = self.decision_from_graph_arc(content);
                decision.evaluate_with_opts(context, options).await
            }
            DecisionContent::Policy(_) => {
                crate::policy::runtime::evaluate_policy(
                    &self.loader,
                    key_str,
                    content,
                    context,
                    options,
                )
                .await
            }
        }
    }

    pub async fn evaluate_serialized<K>(
        &self,
        key: K,
        context: Variable,
        options: EvaluationSerializedOptions,
    ) -> Result<Value, Value>
    where
        K: AsRef<str>,
    {
        let key_str = key.as_ref();
        if self.version == crate::compiled::Version::V2 {
            return self
                .evaluate_with_opts(key_str, context, options.into())
                .await
                .map(|r| {
                    r.serialize_with_mode(serde_json::value::Serializer, options.trace)
                        .unwrap_or_default()
                })
                .map_err(|e| {
                    e.serialize_with_mode(serde_json::value::Serializer, options.trace)
                        .unwrap_or_default()
                });
        }
        if let Some(set) = self.compiled.load_full() {
            if let Some(entry) = set.get(key_str) {
                match entry {
                    CompiledEntry::Policy(artifact) => {
                        let trace_mode = options.trace;
                        let trace = options.trace != EvaluationTraceKind::None;
                        return match artifact.evaluate_entry(key_str, context, trace) {
                            Ok(r) => {
                                let response = DecisionGraphResponse {
                                    performance: format!("{:.1?}", r.duration),
                                    result: r.output,
                                    trace: r.trace.map(EvaluationTrace::Policy),
                                };
                                Ok(response
                                    .serialize_with_mode(serde_json::value::Serializer, trace_mode)
                                    .unwrap_or_default())
                            }
                            Err(e) => {
                                let err = EvaluationError::Policy(e);
                                Err(err
                                    .serialize_with_mode(serde_json::value::Serializer, trace_mode)
                                    .unwrap_or_default())
                            }
                        };
                    }
                    CompiledEntry::Graph(graph) => {
                        return self
                            .decision_from_graph(graph)
                            .evaluate_serialized(context, options)
                            .await;
                    }
                }
            }
        }
        let content = self
            .loader
            .load(key_str)
            .await
            .map_err(|err| Value::String(err.to_string()))?;

        match content.as_ref() {
            DecisionContent::Graph(_) => {
                let decision = self.decision_from_graph_arc(content);
                decision.evaluate_serialized(context, options).await
            }
            DecisionContent::Policy(_) => {
                let trace_mode = options.trace;
                let response = crate::policy::runtime::evaluate_policy(
                    &self.loader,
                    key_str,
                    content,
                    context,
                    options.into(),
                )
                .await;
                match response {
                    Ok(ok) => Ok(ok
                        .serialize_with_mode(serde_json::value::Serializer, trace_mode)
                        .unwrap_or_default()),
                    Err(err) => Err(err
                        .serialize_with_mode(serde_json::value::Serializer, trace_mode)
                        .unwrap_or_default()),
                }
            }
        }
    }

    fn decision_from_graph_arc(&self, content: Arc<DecisionContent>) -> Decision {
        let graph: Arc<GraphContent> = match Arc::try_unwrap(content) {
            Ok(DecisionContent::Graph(g)) => g,
            Err(arc) => match arc.as_ref() {
                DecisionContent::Graph(g) => g.clone(),
                DecisionContent::Policy(_) => {
                    panic!("decision_from_graph_arc called with Policy variant")
                }
            },
            Ok(DecisionContent::Policy(_)) => {
                panic!("decision_from_graph_arc called with Policy variant")
            }
        };
        self.decision_from_graph(graph)
    }

    fn decision_from_graph(&self, graph: Arc<GraphContent>) -> Decision {
        Decision::from(graph)
            .with_version(self.version)
            .with_loader(self.loader.clone())
            .with_adapter(self.adapter.clone())
            .with_http_handler(self.http_handler.clone())
    }

    /// Creates a decision from DecisionContent, exists for easier binding creation
    pub fn create_decision(
        &self,
        content: Arc<DecisionContent>,
    ) -> Result<Decision, ContentKindError> {
        match content.as_ref() {
            DecisionContent::Graph(_) => Ok(self.decision_from_graph_arc(content)),
            DecisionContent::Policy(_) => Err(ContentKindError {
                expected: "graph",
                got: "policy",
            }),
        }
    }

    /// Retrieves a decision based on the loader
    pub async fn get_decision(
        &self,
        key: &str,
    ) -> LoaderResult<Result<Decision, ContentKindError>> {
        let content = self.loader.load(key).await?;
        Ok(self.create_decision(content))
    }
    pub fn loader(&self) -> DynamicLoader {
        self.loader.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiled::Version;
    use crate::loader::{CachedLoader, MemoryLoader};
    use serde_json::json;

    #[tokio::test]
    async fn compile_prepares_the_programs_requests_use() {
        let memory = MemoryLoader::default();
        for (key, kind, content) in [
            ("root", "decisionNode", json!({"key": "leaf"})),
            (
                "leaf",
                "expressionNode",
                json!({"expressions": [{"id": "x", "key": "x", "value": "a + 1"}]}),
            ),
        ] {
            let graph = json!({
                "nodes": [{"id": "i", "name": "i", "type": "inputNode"}, {"id": "n", "name": "n", "type": kind, "content": content}],
                "edges": [{"id": "e", "sourceId": "i", "targetId": "n"}]
            });
            memory.add(
                key,
                serde_json::from_value::<DecisionContent>(graph).unwrap(),
            );
        }
        let memory: DynamicLoader = Arc::new(memory);
        for loader in [memory.clone(), Arc::new(CachedLoader::from(memory))] {
            let engine = DecisionEngine::default()
                .with_version(Version::V2)
                .with_loader(loader);
            assert!(engine.compile().is_empty());
            let ready = [engine.programs.peek("root"), engine.programs.peek("leaf")];
            assert!(ready.iter().all(Option::is_some));
            let result = engine
                .evaluate("root", json!({"a": 1}).into())
                .await
                .unwrap()
                .result;
            assert_eq!(json!(result)["x"], json!(2));
            let same = |a: &Option<Arc<_>>, b: Option<Arc<_>>| {
                Arc::ptr_eq(a.as_ref().unwrap(), &b.unwrap())
            };
            assert!(same(&ready[0], engine.programs.peek("root")));
        }
    }
}
