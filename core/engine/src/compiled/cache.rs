use super::{Arc, DynamicLoader, Failure, Name, Program};
use crate::loader::{DecisionLoader, LoaderResponse};
use crate::model::DecisionContent;
use std::collections::HashMap;
use std::fmt::{Debug, Formatter};
use std::future::Future;
use std::pin::Pin;
use std::sync::{atomic::Ordering, Mutex};

#[derive(Clone, Default)]
pub(crate) struct Cache(Arc<Mutex<HashMap<Name, (DecisionContent, Arc<Program>)>>>);

impl Debug for Cache {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("Cache")
    }
}

impl Cache {
    pub const CAPACITY: usize = 1024;

    pub async fn get(
        &self,
        key: &str,
        content: &DecisionContent,
        loader: &DynamicLoader,
        prepare: impl Future<Output = Result<Program, Failure>>,
    ) -> Result<Arc<Program>, Failure> {
        let entries = || self.0.lock().unwrap_or_else(|e| e.into_inner());
        let found = entries()
            .get(key)
            .filter(|(source, _)| Self::same(source, content))
            .map(|(_, program)| program.clone());
        if let Some(program) = found {
            if program.links.current(loader).await {
                return Ok(program);
            }
        }
        let program = Arc::new(prepare.await?);
        let mut entries = entries();
        if entries.len() >= Self::CAPACITY && !entries.contains_key(key) {
            let other = entries.keys().next().cloned();
            other.map(|key| entries.remove(&key));
        }
        entries.insert(key.into(), (content.clone(), program.clone()));
        Ok(program)
    }
    #[cfg(test)]
    pub fn peek(&self, key: &str) -> Option<Arc<Program>> {
        let entries = self.0.lock().unwrap();
        entries.get(key).map(|(_, program)| program.clone())
    }
    fn same(a: &DecisionContent, b: &DecisionContent) -> bool {
        match (a, b) {
            (DecisionContent::Graph(a), DecisionContent::Graph(b)) => Arc::ptr_eq(a, b),
            (DecisionContent::Policy(a), DecisionContent::Policy(b)) => Arc::ptr_eq(&a.0, &b.0),
            _ => false,
        }
    }
}

#[derive(Default)]
pub(super) struct Links {
    loads: Vec<Link>,
    history: bool,
}
#[derive(Debug, Clone)]
struct Link {
    key: Name,
    sync: bool,
    found: Option<Result<Arc<DecisionContent>, String>>,
}
impl Links {
    pub fn history_enabled() -> bool {
        crate::ZEN_CONFIG.nodes_in_context.load(Ordering::Relaxed)
    }
    pub async fn current(&self, loader: &DynamicLoader) -> bool {
        if self.history != Self::history_enabled() {
            return false;
        }
        for link in &self.loads {
            let found = if link.sync {
                loader.load_sync(&link.key)
            } else {
                Some(loader.load(&link.key).await)
            };
            if !match (&link.found, &found) {
                (Some(Ok(a)), Some(Ok(b))) => Cache::same(a, b),
                (Some(Err(a)), Some(Err(b))) => *a == b.to_string(),
                (a, b) => a.is_none() && b.is_none(),
            } {
                return false;
            }
        }
        true
    }
}

#[derive(Debug)]
pub(super) struct Recorder {
    loader: DynamicLoader,
    history: bool,
    loads: Mutex<Vec<Link>>,
}
impl Recorder {
    pub fn new(loader: DynamicLoader) -> Self {
        Self {
            loader,
            history: Links::history_enabled(),
            loads: Default::default(),
        }
    }
    pub fn links(&self) -> Links {
        Links {
            loads: std::mem::take(&mut *self.loads.lock().expect("recorded loads")),
            history: self.history,
        }
    }
    fn note(&self, key: &str, sync: bool, found: Option<&LoaderResponse>) {
        self.loads.lock().expect("recorded loads").push(Link {
            key: key.into(),
            sync,
            found: found.map(|r| r.as_ref().map(Arc::clone).map_err(|e| e.to_string())),
        })
    }
}
impl DecisionLoader for Recorder {
    fn load<'a>(
        &'a self,
        key: &'a str,
    ) -> Pin<Box<dyn Future<Output = LoaderResponse> + 'a + Send>> {
        Box::pin(async move {
            let response = self.loader.load(key).await;
            self.note(key, false, Some(&response));
            response
        })
    }
    fn load_sync(&self, key: &str) -> Option<LoaderResponse> {
        let response = self.loader.load_sync(key);
        self.note(key, true, response.as_ref());
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{loader::MemoryLoader, Decision};
    use serde_json::json;

    fn add(loader: &MemoryLoader, key: &str, kind: &str, content: serde_json::Value) {
        let graph: DecisionContent = serde_json::from_value(json!({
            "nodes":[{"id":"i","name":"i","type":"inputNode"},{"id":"n","name":"n","type":kind,"content":content}],
            "edges":[{"id":"e","sourceId":"i","targetId":"n"}]
        }))
        .unwrap();
        loader.add(key, graph)
    }

    #[tokio::test]
    async fn programs_are_reused_until_a_linked_document_changes() {
        let memory = Arc::new(MemoryLoader::default());
        let loader: DynamicLoader = memory.clone();
        let cache = Cache::default();
        let get = |key: &'static str| {
            let (cache, loader) = (cache.clone(), loader.clone());
            async move {
                let content = loader.load(key).await.unwrap();
                let DecisionContent::Graph(graph) = content.as_ref() else {
                    unreachable!()
                };
                let decision = Decision::from(graph.clone()).with_loader(loader.clone());
                cache
                    .get(key, &content, &loader, decision.prepare())
                    .await
                    .unwrap()
            }
        };
        let leaf = json!({"expressions":[{"id":"x","key":"x","value":"1"}]});
        add(&memory, "root", "decisionNode", json!({"key":"mid"}));
        add(&memory, "mid", "decisionNode", json!({"key":"leaf"}));
        let missing = get("root").await;
        assert!(Arc::ptr_eq(&missing, &get("root").await));
        add(&memory, "leaf", "expressionNode", leaf.clone());
        let first = get("root").await;
        assert!(!Arc::ptr_eq(&missing, &first));
        let other = get("mid").await;
        assert!(Arc::ptr_eq(&first, &get("root").await));
        for key in ["leaf", "mid", "root"] {
            let before = get("root").await;
            let content = memory.get(key).unwrap();
            memory.add(
                key,
                serde_json::from_value::<DecisionContent>(json!(content)).unwrap(),
            );
            let after = get("root").await;
            assert!(!Arc::ptr_eq(&before, &after), "{key}");
            assert!(Arc::ptr_eq(&after, &get("root").await), "{key}");
        }
        assert!(!Arc::ptr_eq(&other, &get("mid").await));
        assert_eq!(cache.0.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn one_program_makes_room_for_another() {
        let memory = Arc::new(MemoryLoader::default());
        add(&memory, "a", "expressionNode", json!({"expressions": []}));
        let loader: DynamicLoader = memory.clone();
        let content = memory.get("a").unwrap();
        let DecisionContent::Graph(graph) = content.as_ref() else {
            unreachable!()
        };
        let cache = Cache::default();
        for i in 0..Cache::CAPACITY + 10 {
            let (key, decision) = (i.to_string(), Decision::from(graph.clone()));
            let program = cache.get(&key, &content, &loader, decision.prepare());
            assert!(Arc::ptr_eq(
                &program.await.unwrap(),
                &cache.peek(&key).unwrap()
            ));
        }
        assert_eq!(cache.0.lock().unwrap().len(), Cache::CAPACITY);
    }
}
