use super::{
    compiler::graph::GraphPlan as Program,
    decision::CompiledDecision,
    pinning,
    policy::Policy,
    runtime::{host::Host, Input},
    Outcome,
};
use crate::{
    loader::{DynamicLoader, LoaderError},
    model::{DecisionContent, GraphContent},
    nodes::{custom::DynamicCustomNode, function::http_handler::DynamicHttpHandler},
    policy::{PolicyDocument, Severity},
    DecisionGraphResponse, EvaluationError, EvaluationOptions, Variable, Workspace,
};
use ahash::{HashMap, HashSet};
use serde_json::Value;
use std::sync::{Arc, RwLock};

pub(crate) struct Parts<'a> {
    pub loader: &'a DynamicLoader,
    pub adapter: &'a DynamicCustomNode,
    pub http_handler: &'a DynamicHttpHandler,
}
#[derive(Clone)]
enum Entry {
    Graph(Arc<Program>),
    Policy(Arc<Policy>),
}
type Documents = Vec<(Arc<str>, Arc<PolicyDocument>)>;
#[derive(Default)]
pub(crate) struct Caches {
    prepared: RwLock<HashMap<Arc<str>, Entry>>,
    graphs: RwLock<HashMap<Arc<str>, Arc<Program>>>,
    policies: RwLock<HashMap<Arc<str>, (Documents, Arc<Policy>)>>,
}
impl Caches {
    pub fn graph(&self, key: &str, content: Arc<GraphContent>) -> Arc<Program> {
        if let Some(p) = self
            .graphs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .filter(|p| Arc::ptr_eq(&p.content, &content))
        {
            return p.clone();
        }
        let program = Arc::new(Program::compile(content));
        self.graphs
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.into(), program.clone());
        program
    }
    pub fn compile(&self, loader: &DynamicLoader, keys: &[Arc<str>]) {
        let mut entries = HashMap::default();
        let mut workspace = Workspace::new();
        for key in keys {
            let Some(Ok(doc)) = loader.load_sync(key) else {
                continue;
            };
            match doc.as_ref() {
                DecisionContent::Graph(g) => {
                    entries.insert(key.clone(), Entry::Graph(self.graph(key, g.clone())));
                }
                DecisionContent::Policy(p) => workspace.set_policy_arc(key.clone(), p.0.clone()),
            }
        }
        for path in workspace.paths() {
            if let Ok(code) = Self::compile_policy(&workspace, path.clone()) {
                entries.insert(path, Entry::Policy(code));
            }
        }
        *self.prepared.write().unwrap_or_else(|e| e.into_inner()) = entries;
    }
    fn compile_policy(ws: &Workspace, key: Arc<str>) -> Result<Arc<Policy>, EvaluationError> {
        if ws
            .evaluation_diagnostics(&key)
            .iter()
            .any(|d| d.severity == Severity::Error)
        {
            return Err(EvaluationError::Policy(
                crate::policy::EvaluationError::CompilationErrors { policy_path: key },
            ));
        }
        let artifact = ws.eval_artifact(&key);
        Ok(Arc::new(Policy::compile(key, artifact)))
    }
    async fn resolve(&self, loader: &DynamicLoader, key: &str) -> Result<Entry, EvaluationError> {
        if let Some(entry) = self
            .prepared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
        {
            return Ok(entry.clone());
        }
        let root = loader
            .load(key)
            .await
            .map_err(EvaluationError::LoaderError)?;
        if let DecisionContent::Graph(g) = root.as_ref() {
            return Ok(Entry::Graph(self.graph(key, g.clone())));
        }
        let path: Arc<str> = key.into();
        let mut seen = HashSet::default();
        seen.insert(path.clone());
        let mut docs = Documents::new();
        let mut queue = std::collections::VecDeque::from([(path.clone(), root)]);
        while let Some((name, doc)) = queue.pop_front() {
            let DecisionContent::Policy(p) = doc.as_ref() else {
                return Err(EvaluationError::ContentKindMismatch {
                    expected: "policy",
                    got: "graph",
                    key: name,
                });
            };
            for import in &p.0.imports {
                if seen.insert(import.clone()) {
                    queue.push_back((
                        import.clone(),
                        loader
                            .load(import)
                            .await
                            .map_err(EvaluationError::LoaderError)?,
                    ));
                }
            }
            docs.push((name, p.0.clone()));
        }
        if let Some((_, code)) = self
            .policies
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .filter(|(old, _)| {
                old.len() == docs.len()
                    && old
                        .iter()
                        .zip(&docs)
                        .all(|((a, x), (b, y))| a == b && Arc::ptr_eq(x, y))
            })
        {
            return Ok(Entry::Policy(code.clone()));
        }
        let mut ws = Workspace::new();
        for (name, doc) in &docs {
            ws.set_policy_arc(name.clone(), doc.clone())
        }
        let code = Self::compile_policy(&ws, path.clone())?;
        self.policies
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path, (docs, code.clone()));
        Ok(Entry::Policy(code))
    }
    fn decision(self: &Arc<Self>, parts: &Parts<'_>, program: Arc<Program>) -> CompiledDecision {
        CompiledDecision {
            program,
            host: Host {
                loader: parts.loader.clone(),
                adapter: parts.adapter.clone(),
                http: parts.http_handler.clone(),
                cache: self.clone(),
            },
        }
    }
    pub async fn evaluate_pinned(
        self: &Arc<Self>,
        parts: &Parts<'_>,
        key: &str,
        input: Variable,
        options: EvaluationOptions,
    ) -> Result<Outcome, Box<EvaluationError>> {
        Ok(match self.resolve(parts.loader, key).await? {
            Entry::Graph(code) => {
                self.decision(parts, code)
                    .evaluate_pinned(input, options)
                    .await
            }
            Entry::Policy(code) => code
                .run(
                    Input::from(&input),
                    &[],
                    &options.single(),
                    options.trace,
                    false,
                )
                .remove(0)
                .map(Into::into)
                .map_err(Into::into),
        })
    }
    pub async fn evaluate_serialized_pinned(
        self: &Arc<Self>,
        parts: &Parts<'_>,
        key: &str,
        input: Variable,
        options: EvaluationOptions,
    ) -> Result<Value, Value> {
        DecisionGraphResponse::serialized(
            self.evaluate_pinned(parts, key, input, options)
                .await
                .unwrap_or_else(Err),
        )
    }
    pub async fn evaluate_batch_pinned(
        self: &Arc<Self>,
        parts: &Parts<'_>,
        key: &str,
        inputs: &[Variable],
        options: EvaluationOptions,
    ) -> Vec<Outcome> {
        if inputs.is_empty() {
            return vec![];
        }
        match self.resolve(parts.loader, key).await {
            Ok(Entry::Graph(code)) => {
                self.decision(parts, code)
                    .evaluate_batch_pinned(inputs, options)
                    .await
            }
            Ok(Entry::Policy(code)) => code
                .run(
                    Input::from(inputs),
                    &[],
                    &pinning::Batch::from(&options),
                    options.trace,
                    false,
                )
                .into_iter()
                .map(|v| v.map(Into::into).map_err(Into::into))
                .collect(),
            Err(error) => inputs
                .iter()
                .map(|_| {
                    Err(Box::new(match &error {
                        EvaluationError::LoaderError(LoaderError::NotFound(k)) => {
                            EvaluationError::LoaderError(LoaderError::NotFound(k.clone()))
                        }
                        EvaluationError::LoaderError(LoaderError::Internal { key, source }) => {
                            EvaluationError::LoaderError(LoaderError::Internal {
                                key: key.clone(),
                                source: anyhow::anyhow!(source.to_string()),
                            })
                        }
                        EvaluationError::ContentKindMismatch { expected, got, key } => {
                            EvaluationError::ContentKindMismatch {
                                expected,
                                got,
                                key: key.clone(),
                            }
                        }
                        _ => EvaluationError::Policy(
                            crate::policy::EvaluationError::CompilationErrors {
                                policy_path: key.into(),
                            },
                        ),
                    }))
                })
                .collect(),
        }
    }
}
