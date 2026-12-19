use crate::compiled::census::Census;
use crate::compiled::host::function::v2::strip::TypeStripper;
use crate::compiled::prepared::{Document, Loader, Replay};
use crate::compiled::CompiledPlan;
use crate::decision_graph::schema_dict;
use crate::model::{DecisionNodeKind, FunctionNodeContent, GraphContent};
use crate::policy::raw::BlockDoc;
use ahash::{HashMap, HashMapExt, HashSet};
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
pub(crate) struct Content {
    pub(crate) subdecision: bool,
    graph: GraphContent,
    dictionaries: Option<Arc<Dictionaries>>,
    pub(crate) compiled_plan: Option<Arc<CompiledPlan>>,
    pub(crate) schema_failures: Option<Arc<HashMap<Arc<str>, Arc<str>>>>,
}

impl Deref for Content {
    type Target = GraphContent;

    fn deref(&self) -> &GraphContent {
        &self.graph
    }
}

impl DerefMut for Content {
    fn deref_mut(&mut self) -> &mut GraphContent {
        &mut self.graph
    }
}

impl Content {
    pub(crate) fn of(graph: &GraphContent) -> Self {
        let mut graph = graph.clone();
        graph.dt_indexes = None;
        Self {
            subdecision: false,
            graph,
            dictionaries: None,
            compiled_plan: None,
            schema_failures: None,
        }
    }

    pub(crate) fn compiled_verdict(&self) -> Option<Result<(), String>> {
        self.compiled_plan.as_deref().map(CompiledPlan::verdict)
    }

    pub(crate) fn prepare(&mut self) -> Arc<CompiledPlan> {
        self.compile_functions();
        match &self.compiled_plan {
            Some(plan) => plan.clone(),
            None => {
                if self.resolved_schemas.is_none() {
                    self.dictionaries = Dictionaries::plan(self);
                }
                let plan = Arc::new(CompiledPlan::compile(self));
                self.compiled_plan = Some(plan.clone());
                plan
            }
        }
    }

    pub(super) fn dictionary(&self, id: &str) -> bool {
        self.dictionaries
            .as_ref()
            .is_some_and(|plan| plan.nodes.contains_key(id))
    }

    pub(super) async fn bind(self: &Arc<Self>, loader: Loader<'_>) -> Arc<Self> {
        match &self.dictionaries {
            Some(plan) => plan.bind(self, loader).await,
            None => self.clone(),
        }
    }

    fn compile_functions(&mut self) {
        if self.stripped_functions.is_some() {
            return;
        }
        let mut stripped: HashMap<Arc<str>, Arc<str>> = HashMap::new();
        for node in &self.nodes {
            let DecisionNodeKind::FunctionNode {
                content: FunctionNodeContent::Version2(function),
            } = &node.kind
            else {
                continue;
            };
            stripped
                .entry(function.source.clone())
                .or_insert_with(|| TypeStripper::strip(&function.source));
        }
        self.stripped_functions
            .replace(Arc::new(stripped.into_iter().collect()));
    }
}

type Values = HashMap<Arc<str>, Vec<Arc<str>>>;

#[derive(Debug)]
struct Dictionaries {
    nodes: HashMap<Arc<str>, Arc<serde_json::Value>>,
    cache: Mutex<Option<Arc<Resolved>>>,
}

#[derive(Debug)]
struct Resolved {
    imports: Vec<Document>,
    content: Arc<Content>,
}

impl Dictionaries {
    fn plan(content: &Content) -> Option<Arc<Self>> {
        let mut nodes = HashMap::new();
        for node in &content.nodes {
            let schema = match &node.kind {
                DecisionNodeKind::InputNode { content } => content.schema.as_ref(),
                DecisionNodeKind::OutputNode { content } => content.schema.as_ref(),
                _ => None,
            };
            if let Some(schema) = schema.filter(|s| schema_dict::schema_references_dictionary(s)) {
                nodes.insert(node.id.clone(), schema.clone());
            }
        }
        (!nodes.is_empty()).then(|| {
            Arc::new(Self {
                nodes,
                cache: Mutex::default(),
            })
        })
    }

    async fn bind(&self, content: &Content, loader: Loader<'_>) -> Arc<Content> {
        let cached = self.cache.lock().ok().and_then(|cache| cache.clone());
        let replay = if let Some(previous) = &cached {
            let Some(changed) = loader.changed(&previous.imports).await else {
                Census::domain("dictionary imports reused", previous.imports.len(), 0);
                return previous.content.clone();
            };
            changed
        } else {
            Replay::default()
        };
        Box::pin(self.resolve(content, loader, replay)).await
    }

    async fn resolve(
        &self,
        content: &Content,
        loader: Loader<'_>,
        replay: Replay<'_>,
    ) -> Arc<Content> {
        let mut imports = Vec::new();
        let values = Self::load(&content.imports, loader, replay, &mut imports).await;
        let mut resolved = HashMap::with_capacity(self.nodes.len());
        let mut failures = HashMap::new();
        for (id, schema) in &self.nodes {
            match values
                .as_ref()
                .map_err(Clone::clone)
                .and_then(|values| schema_dict::resolve_schema(schema, values))
            {
                Ok((value, salt)) => {
                    resolved.insert(id.clone(), (Arc::new(value), salt));
                }
                Err(message) => {
                    failures.insert(id.clone(), Arc::from(message));
                }
            }
        }
        let mut bound = content.clone();
        // A resolved snapshot shares the program but never owns this cache.
        bound.dictionaries = None;
        bound.validator_cache = Default::default();
        bound.resolved_schemas = Some(Arc::new(resolved));
        bound.schema_failures = Some(Arc::new(failures));
        let bound = Arc::new(bound);
        if values.is_ok() {
            if let Ok(mut cache) = self.cache.lock() {
                *cache = Some(Arc::new(Resolved {
                    imports,
                    content: bound.clone(),
                }));
            }
        }
        bound
    }

    // Match schema_dict::load_import_dictionaries: a stack, untrimmed keys,
    // ignored graph imports and the first definition of each name.
    async fn load(
        roots: &[Arc<str>],
        loader: Loader<'_>,
        mut replay: Replay<'_>,
        imports: &mut Vec<Document>,
    ) -> Result<Values, String> {
        let mut values = Values::default();
        let mut seen = HashSet::default();
        let mut stack = roots.to_vec();
        while let Some(key) = stack.pop() {
            if !seen.insert(key.clone()) {
                continue;
            }
            let source = replay
                .next(loader, &key)
                .await
                .map_err(|error| format!("failed to load imported policy '{key}': {error:?}"))?;
            if let Some(policy) = source.as_policy() {
                let doc = &policy.0;
                Census::domain("dictionary import edges scanned", doc.imports.len(), 0);
                stack.extend(doc.imports.iter().cloned());
                for block in &doc.blocks {
                    if let BlockDoc::Dictionary { data, .. } = block {
                        values.entry(data.name.clone()).or_insert_with(|| {
                            data.entries
                                .iter()
                                .map(|entry| entry.value.clone())
                                .collect()
                        });
                    }
                }
            }
            imports.push((key, source));
        }
        Ok(values)
    }
}
