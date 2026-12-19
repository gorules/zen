use crate::compiled::census::Census;
use crate::compiled::decision::CompiledDecision;
use crate::compiled::host::graph::graph::Responses;
use crate::compiled::pinning::Invocation;
use crate::compiled::policy::artifact::Artifact;
use crate::compiled::prepared::{Decisions, Document, Loader, Prepared, Replay};
use crate::decision_graph::graph::DecisionGraphResponse;
use crate::engine::{EvaluationOptions, EvaluationSerializedOptions};
use crate::loader::{DynamicLoader, LoaderError, LoaderResult};
use crate::model::{DecisionContent, GraphContent};
use crate::nodes::custom::DynamicCustomNode;
use crate::nodes::function::http_handler::DynamicHttpHandler;
use crate::workspace::db::Db;
use crate::workspace::{EvaluateRequest, EvaluationError as PolicyEvaluationError, Severity};
use crate::EvaluationError;
use ahash::{HashMap, HashSet, HashSetExt};
use arc_swap::ArcSwapOption;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use zen_expression::variable::Variable;

pub(crate) struct Parts<'e> {
    pub(crate) loader: &'e DynamicLoader,
    pub(crate) adapter: &'e DynamicCustomNode,
    pub(crate) http_handler: &'e DynamicHttpHandler,
}

#[derive(Clone)]
enum Entry {
    Policy(Arc<Artifact>),
    Graph(Arc<GraphContent>),
}

// Resolution is per invocation. Root loader errors have a distinct public
// channel on the serialized API, while import failures are evaluation errors.
enum ResolutionError {
    Root(LoaderError),
    Import(LoaderError),
    GraphImport(Arc<str>),
    Invalid(Arc<str>),
}

impl ResolutionError {
    fn into_error(self) -> Box<EvaluationError> {
        Box::new(match self {
            Self::Root(e) | Self::Import(e) => EvaluationError::LoaderError(e),
            Self::GraphImport(key) => EvaluationError::ContentKindMismatch {
                expected: "policy",
                got: "graph",
                key,
            },
            Self::Invalid(policy_path) => {
                EvaluationError::Policy(PolicyEvaluationError::CompilationErrors { policy_path })
            }
        })
    }

    fn repeated(&self) -> Self {
        fn copy(error: &LoaderError) -> LoaderError {
            match error {
                LoaderError::NotFound(key) => LoaderError::NotFound(key.clone()),
                LoaderError::Internal { key, source } => LoaderError::Internal {
                    key: key.clone(),
                    source: anyhow::Error::msg(source.to_string()),
                },
            }
        }
        match self {
            Self::Root(e) => Self::Root(copy(e)),
            Self::Import(e) => Self::Import(copy(e)),
            Self::GraphImport(key) => Self::GraphImport(key.clone()),
            Self::Invalid(path) => Self::Invalid(path.clone()),
        }
    }
}

#[derive(Default)]
struct Compiled {
    entries: HashMap<Arc<str>, Entry>,
}

struct Policy {
    // The first document is the entry, followed by imports in loader order.
    documents: Vec<Document>,
    artifact: Option<Arc<Artifact>>,
}

impl Policy {
    fn artifact(&self) -> Result<Arc<Artifact>, ResolutionError> {
        self.artifact
            .clone()
            .ok_or_else(|| ResolutionError::Invalid(self.documents[0].0.clone()))
    }
}

#[derive(Default)]
pub(crate) struct Caches {
    children: Arc<Prepared>,
    decisions: Decisions,
    policies: Mutex<HashMap<Arc<str>, Arc<Policy>>>,
    compiled: ArcSwapOption<Compiled>,
}

impl std::fmt::Debug for Caches {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Caches").finish_non_exhaustive()
    }
}

impl Caches {
    pub(crate) fn compile(&self, loader: &DynamicLoader, keys: &[Arc<str>]) {
        let mut db = Db::new();
        let mut policies: Vec<Arc<str>> = Vec::new();
        let mut entries: HashMap<Arc<str>, Entry> = HashMap::default();
        for key in keys {
            let Some(Ok(content)) = loader.load_sync(key.as_ref()) else {
                continue;
            };
            match content.as_ref() {
                DecisionContent::Policy(policy) => {
                    db.set_policy(key.clone(), policy.0.clone());
                    policies.push(key.clone());
                }
                DecisionContent::Graph(graph) => {
                    entries.insert(key.clone(), Entry::Graph(graph.clone()));
                }
            }
        }
        for key in &policies {
            let blocked = db
                .evaluation_diagnostics(key)
                .into_iter()
                .any(|d| d.severity == Severity::Error);
            if !blocked {
                let artifact = Artifact::new(&db, key, db.eval_artifact(key));
                entries.insert(key.clone(), Entry::Policy(Arc::new(artifact)));
            }
        }
        self.compiled.store(Some(Arc::new(Compiled { entries })));
    }

    fn entry(&self, key: &str) -> Option<Entry> {
        self.compiled
            .load_full()
            .and_then(|compiled| compiled.entries.get(key).cloned())
    }

    fn decision(
        &self,
        parts: &Parts,
        key: &str,
        graph: &Arc<GraphContent>,
    ) -> Arc<CompiledDecision> {
        self.decisions.get(key, graph, || {
            CompiledDecision::new(
                graph.clone(),
                parts.loader.clone(),
                parts.adapter.clone(),
                parts.http_handler.clone(),
                self.children.clone(),
            )
        })
    }

    pub(crate) async fn evaluate_pinned(
        &self,
        parts: &Parts<'_>,
        key: &str,
        input: Variable,
        options: EvaluationOptions,
    ) -> LoaderResult<Result<DecisionGraphResponse, Box<EvaluationError>>> {
        let invocation = Invocation::single(&options);
        self.evaluate(parts, key, input, &invocation).await
    }

    pub(crate) async fn evaluate_serialized_pinned(
        &self,
        parts: &Parts<'_>,
        key: &str,
        input: Variable,
        options: EvaluationSerializedOptions,
    ) -> Result<Value, Value> {
        let invocation = Invocation::single(&options);
        self.evaluate_serialized(parts, key, input, &invocation)
            .await
    }

    pub(crate) async fn evaluate_batch_pinned(
        &self,
        parts: &Parts<'_>,
        key: &str,
        contexts: &[Variable],
        options: EvaluationOptions,
    ) -> Vec<Result<DecisionGraphResponse, Box<EvaluationError>>> {
        let invocation = Invocation::batch(&options);
        self.evaluate_batch(parts, key, contexts, &invocation).await
    }

    async fn resolve(&self, loader: &DynamicLoader, key: &str) -> Result<Entry, ResolutionError> {
        if let Some(entry) = self.entry(key) {
            return Ok(entry);
        }
        let loader = Loader::new(loader);
        let content = loader.load(key).await.map_err(ResolutionError::Root)?;
        match content.as_ref() {
            DecisionContent::Graph(graph) => Ok(Entry::Graph(graph.clone())),
            DecisionContent::Policy(_) => {
                self.policy(loader, key, content).await.map(Entry::Policy)
            }
        }
    }

    pub(crate) async fn evaluate(
        &self,
        parts: &Parts<'_>,
        key: &str,
        input: Variable,
        invocation: &Invocation,
    ) -> LoaderResult<Result<DecisionGraphResponse, Box<EvaluationError>>> {
        Ok(match self.resolve(parts.loader, key).await {
            Ok(Entry::Policy(artifact)) => artifact
                .evaluate_entry(key, input, invocation)
                .map(Responses::policy)
                .map_err(|e| Box::new(EvaluationError::Policy(e))),
            Ok(Entry::Graph(graph)) => {
                self.decision(parts, key, &graph)
                    .evaluate_with_opts(input, invocation)
                    .await
            }
            Err(ResolutionError::Root(error)) => return Err(error),
            Err(error) => Err(error.into_error()),
        })
    }

    pub(crate) async fn evaluate_serialized(
        &self,
        parts: &Parts<'_>,
        key: &str,
        input: Variable,
        invocation: &Invocation,
    ) -> Result<Value, Value> {
        match self.evaluate(parts, key, input, invocation).await {
            Ok(response) => Responses::serialized(response),
            Err(err) => Err(Value::String(err.to_string())),
        }
    }

    pub(crate) async fn evaluate_batch(
        &self,
        parts: &Parts<'_>,
        key: &str,
        contexts: &[Variable],
        invocation: &Invocation,
    ) -> Vec<Result<DecisionGraphResponse, Box<EvaluationError>>> {
        if contexts.is_empty() {
            return Vec::new();
        }
        match self.resolve(parts.loader, key).await {
            Ok(Entry::Policy(artifact)) => {
                let path: Arc<str> = Arc::from(key);
                let requests: Vec<_> = contexts
                    .iter()
                    .map(|input| EvaluateRequest {
                        policy_path: path.clone(),
                        input: input.clone(),
                        goals: Vec::new(),
                        trace: invocation.trace,
                    })
                    .collect();
                artifact
                    .evaluate_batch(&requests, &invocation.context)
                    .into_iter()
                    .map(|result| {
                        result
                            .map(Responses::policy)
                            .map_err(|e| Box::new(EvaluationError::Policy(e)))
                    })
                    .collect()
            }
            Ok(Entry::Graph(graph)) => {
                self.decision(parts, key, &graph)
                    .evaluate_batch(contexts, invocation)
                    .await
            }
            Err(error) => {
                let mut results = Vec::with_capacity(contexts.len());
                results.extend((1..contexts.len()).map(|_| Err(error.repeated().into_error())));
                results.push(Err(error.into_error()));
                results
            }
        }
    }

    async fn policy(
        &self,
        loader: Loader<'_>,
        key: &str,
        content: Arc<DecisionContent>,
    ) -> Result<Arc<Artifact>, ResolutionError> {
        let cached = self
            .policies
            .lock()
            .ok()
            .and_then(|map| map.get(key).cloned());
        let mut replay = Replay::default();
        if let Some(previous) = &cached {
            let entry = previous.documents[0].1.as_policy().expect("policy entry");
            if content
                .as_policy()
                .is_some_and(|p| Arc::ptr_eq(&entry.0, &p.0))
            {
                let imports = &previous.documents[1..];
                let Some(changed) = loader.changed(imports).await else {
                    Census::domain("policy imports reused", imports.len(), 0);
                    return previous.artifact();
                };
                replay = changed;
            }
        }

        let entry: Arc<str> = Arc::from(key);
        let documents = Self::documents(loader, entry.clone(), content, replay).await?;
        let mut db = Db::new();
        for (path, source) in &documents {
            db.set_policy(
                path.clone(),
                source.as_policy().expect("checked policy").0.clone(),
            );
        }
        let blocked = db
            .evaluation_diagnostics(&entry)
            .into_iter()
            .any(|d| d.severity == Severity::Error);
        let artifact =
            (!blocked).then(|| Arc::new(Artifact::new(&db, &entry, db.eval_artifact(&entry))));
        let policy = Arc::new(Policy {
            documents,
            artifact,
        });
        if let Ok(mut policies) = self.policies.lock() {
            policies.insert(entry, policy.clone());
        }
        policy.artifact()
    }

    async fn documents(
        loader: Loader<'_>,
        entry: Arc<str>,
        content: Arc<DecisionContent>,
        mut replay: Replay<'_>,
    ) -> Result<Vec<Document>, ResolutionError> {
        use crate::policy::ArcStrTrim;
        let mut seen = HashSet::new();
        seen.insert(entry.clone());
        let mut documents = vec![(entry, content)];
        let mut at = 0;
        // Check kind on dequeue. A sibling load error may legitimately be
        // observed before an earlier import is diagnosed as a graph.
        while at < documents.len() {
            let (path, content) = &documents[at];
            let Some(policy) = content.as_policy() else {
                return Err(ResolutionError::GraphImport(path.clone()));
            };
            let doc = policy.0.clone();
            Census::domain("policy import edges scanned", doc.imports.len(), 0);
            for import in doc.imports.iter().map(ArcStrTrim::trimmed) {
                if import.is_empty() || !seen.insert(import.clone()) {
                    continue;
                }
                let next = replay
                    .next(loader, &import)
                    .await
                    .map_err(ResolutionError::Import)?;
                documents.push((import, next));
            }
            at += 1;
        }
        Ok(documents)
    }
}
