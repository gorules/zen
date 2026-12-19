use crate::compiled::census::Census;
use crate::compiled::content::Content;
use crate::compiled::decision::CompiledDecision;
use crate::loader::{DynamicLoader, LoaderError, LoaderResponse, MemoryLoader};
use crate::model::{DecisionContent, GraphContent};
use ahash::HashMap;
use std::sync::{Arc, Mutex};

// Only MemoryLoader guarantees that get observes exactly what load would.
// Other loaders may expose a different snapshot via load_sync.
#[derive(Clone, Copy)]
pub(super) enum Loader<'a> {
    Memory(&'a MemoryLoader),
    Dynamic(&'a DynamicLoader),
}

impl<'a> Loader<'a> {
    pub(super) fn new(loader: &'a DynamicLoader) -> Self {
        match loader.downcast_ref::<MemoryLoader>() {
            Some(memory) => Self::Memory(memory),
            None => Self::Dynamic(loader),
        }
    }

    pub(super) async fn load(self, key: &str) -> LoaderResponse {
        match self {
            Self::Memory(memory) => {
                Census::domain("memory loader reads", 1, 0);
                memory
                    .get(key)
                    .ok_or_else(|| LoaderError::NotFound(key.to_owned()))
            }
            Self::Dynamic(loader) => {
                Census::domain("async loader reads", 1, 0);
                loader.load(key).await
            }
        }
    }

    // Each unchanged document proves the next lookup is still required.
    // Stop at the first difference, including a failure or a change of kind.
    pub(super) async fn changed<'d>(self, imports: &'d [Document]) -> Option<Replay<'d>> {
        for (index, (key, source)) in imports.iter().enumerate() {
            let current = self.load(key).await;
            let same = match (source.as_ref(), current.as_deref()) {
                (DecisionContent::Policy(a), Ok(DecisionContent::Policy(b))) => {
                    Arc::ptr_eq(&a.0, &b.0)
                }
                (DecisionContent::Graph(a), Ok(DecisionContent::Graph(b))) => Arc::ptr_eq(a, b),
                _ => false,
            };
            if !same {
                Census::domain("import invalidation", index + 1, 0);
                return Some(Replay {
                    prefix: &imports[..index],
                    changed: Some(current),
                });
            }
        }
        None
    }
}

pub(super) type Document = (Arc<str>, Arc<DecisionContent>);

// Discovery follows the same order up to and including the changed key.
// Supply these exact answers, even if another invocation has since started.
#[derive(Default)]
pub(super) struct Replay<'a> {
    prefix: &'a [Document],
    changed: Option<LoaderResponse>,
}

impl Replay<'_> {
    pub(super) async fn next(&mut self, loader: Loader<'_>, key: &str) -> LoaderResponse {
        if let Some(((path, content), rest)) = self.prefix.split_first() {
            debug_assert_eq!(path.as_ref(), key);
            self.prefix = rest;
            return Ok(content.clone());
        }
        match self.changed.take() {
            Some(answer) => answer,
            None => loader.load(key).await,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Prepared {
    graphs: Mutex<HashMap<Arc<str>, Arc<Kept>>>,
}

// Prepared code is independent of live dictionary imports. A linked program
// refers weakly to these handles, including when a graph calls itself.
#[derive(Debug)]
pub(super) struct Kept {
    pub(super) source: Arc<GraphContent>,
    pub(super) ready: Arc<Content>,
}

impl Prepared {
    pub(super) fn graph(&self, key: &str, source: Arc<GraphContent>) -> Arc<Kept> {
        if let Ok(graphs) = self.graphs.lock() {
            if let Some(kept) = graphs.get(key) {
                if Arc::ptr_eq(&kept.source, &source) {
                    return kept.clone();
                }
            }
        }
        let mut nested = Content::of(&source);
        nested.subdecision = true;
        nested.prepare();
        let kept = Arc::new(Kept {
            source,
            ready: Arc::new(nested),
        });
        if let Ok(mut graphs) = self.graphs.lock() {
            graphs.insert(Arc::from(key), kept.clone());
        }
        kept
    }
}

#[derive(Debug, Default)]
pub(crate) struct Decisions {
    decisions: Mutex<HashMap<Arc<str>, Arc<CompiledDecision>>>,
}

impl Decisions {
    pub fn get(
        &self,
        key: &str,
        source: &Arc<GraphContent>,
        build: impl FnOnce() -> CompiledDecision,
    ) -> Arc<CompiledDecision> {
        if let Ok(decisions) = self.decisions.lock() {
            if let Some(decision) = decisions.get(key) {
                if decision.holds(source) {
                    return decision.clone();
                }
            }
        }
        let decision = Arc::new(build());
        if let Ok(mut decisions) = self.decisions.lock() {
            decisions.insert(Arc::from(key), decision.clone());
        }
        decision
    }
}
