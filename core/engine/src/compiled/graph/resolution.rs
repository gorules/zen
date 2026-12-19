//! Loader order, invalidation and source-coordinate lifetime across invocations.
use super::call::Call;
use crate::compiled::composition::{chain, expression};
use crate::compiled::host::NodeHandlerExtensions;
use crate::compiled::runtime::inspect::{columns, record_columns, ColumnEvent::Domain};
use crate::loader::{DecisionLoader, LoaderError, LoaderResponse, MemoryLoader};
use crate::model::DecisionContent;
use crate::{Decision, DecisionEngine, EvaluationError, EvaluationOptions};
use serde_json::{json, Value};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use zen_expression::lane::{Column, Columns, Values};

#[derive(Debug, Default)]
struct Observed {
    memory: MemoryLoader,
    calls: Mutex<Vec<String>>,
}

impl DecisionLoader for Observed {
    fn load<'a>(
        &'a self,
        key: &'a str,
    ) -> Pin<Box<dyn Future<Output = LoaderResponse> + Send + 'a>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(key.to_owned());
            tokio::task::yield_now().await;
            // A fresh envelope can still hold the exact same graph or policy.
            self.memory
                .get(key)
                .map(|c| Arc::new((*c).clone()))
                .ok_or_else(|| LoaderError::NotFound(key.to_owned()))
        })
    }

    fn load_sync(&self, _: &str) -> Option<LoaderResponse> {
        panic!("the custom loader's synchronous snapshot is unrelated")
    }
}

impl Observed {
    fn expect(&self, keys: &[&str]) {
        let calls = std::mem::take(&mut *self.calls.lock().unwrap());
        assert_eq!(calls.iter().map(String::as_str).collect::<Vec<_>>(), keys);
    }
}

fn call(id: &str, key: &str) -> Value {
    json!({"id":id,"name":id,"type":"decisionNode","content":{"key":key}})
}

fn document(value: Value) -> DecisionContent {
    serde_json::from_value(value).unwrap()
}

fn imports(paths: &[&str]) -> DecisionContent {
    document(json!({"imports":paths,"blocks":[]}))
}

#[tokio::test]
async fn changed_transitive_graph_reuses_the_prefix_and_replaces_trace_sites() {
    let loader = Arc::new(Observed::default());
    for key in ["left", "right"] {
        loader
            .memory
            .add(key, chain(vec![call("invoke", "branch")]));
    }
    loader
        .memory
        .add("branch", chain(vec![call("child", "old")]));
    loader
        .memory
        .add("old", chain(vec![expression("oldExpr", "x + 1")]));
    let graph = Decision::from(chain(vec![call("a", "left"), call("b", "right")]))
        .with_loader(loader.clone())
        .compiled_engine();
    let old = ["left", "right", "branch", "old"];
    let new = ["left", "right", "branch", "new"];
    let rows = [json!({"x":1}).into(), json!({"x":2}).into()];
    let first = graph.evaluate_batch(&rows, Default::default()).await;
    assert_eq!(first[0].as_ref().unwrap().result.to_value(), json!({"x":3}));
    loader.expect(&old);

    let input = Columns::new(1).column("x", Column::new(Values::I64(&[1])));
    let traced = EvaluationOptions {
        trace: true,
        ..Default::default()
    };
    record_columns();
    let previous = graph.evaluate_columns(&input, traced).await;
    let log = columns();
    assert!(log.contains(&Domain("graph dependencies reused", 4)));
    assert!(log.contains(&Domain("trace graph sites bound", 5)));
    assert!(!log
        .iter()
        .any(|e| matches!(e, Domain("graph dependency edges scanned", _))));
    loader.expect(&old);

    loader.memory.add(
        "branch",
        chain(vec![expression("before", "x + 1"), call("next", "new")]),
    );
    loader
        .memory
        .add("new", chain(vec![expression("newExpr", "x * 2")]));
    record_columns();
    let current = graph.evaluate_columns(&input, traced).await;
    assert_eq!(current.row(0).to_value(), json!({"x":10}));
    assert!(columns().contains(&Domain("graph dependency invalidation", 3)));
    loader.expect(&new);
    assert!(previous.trace_json(0).unwrap().contains("oldExpr"));
    assert!(current.trace_json(0).unwrap().contains("newExpr"));

    record_columns();
    let response = graph
        .evaluate_with_opts(rows[0].clone(), traced)
        .await
        .unwrap();
    assert_eq!(response.result.to_value(), json!({"x":10}));
    assert!(!columns()
        .iter()
        .any(|e| matches!(e, Domain("trace graph sites bound", _))));
    loader.expect(&new);
}

#[tokio::test]
async fn depth_changes_restrict_the_loader_and_recursion_retains_no_prepared_graph() {
    fn shared<T: Send + Sync>() {}
    shared::<super::link::Linked>();
    shared::<crate::compiled::engine::Caches>();
    let loader = Arc::new(Observed::default());
    loader
        .memory
        .add("outer", chain(vec![call("child", "inner")]));
    loader
        .memory
        .add("inner", chain(vec![expression("inc", "x+1")]));
    let graph = Decision::from(chain(vec![call("start", "outer")]))
        .with_loader(loader.clone())
        .compiled_engine();
    for limit in [1, 1, 3, 3, 1] {
        let options = EvaluationOptions {
            max_depth: limit,
            ..Default::default()
        };
        let result = graph
            .evaluate_with_opts(json!({"x":1}).into(), options)
            .await;
        if limit == 1 {
            assert!(result.is_err());
            loader.expect(&["outer"]);
        } else {
            assert_eq!(result.unwrap().result.to_value(), json!({"x":2}));
            loader.expect(&["outer", "inner"]);
        }
    }

    let source = chain(vec![call("again", "cycle")]);
    loader.memory.add("cycle", source.clone());
    let ext = NodeHandlerExtensions {
        loader: loader.clone(),
        ..Default::default()
    };
    let kept = ext.prepared.graph("cycle", source);
    let weak = Arc::downgrade(&kept.ready);
    let compiled = Call::compiled(&kept.ready).unwrap();
    let bundle = compiled.resolve(&kept.ready, &ext).await;
    let sites = bundle.trace_sites();
    loader.expect(&["cycle"]);
    let again = compiled.resolve(&kept.ready, &ext).await;
    assert!(Arc::ptr_eq(&bundle.linked, &again.linked));
    assert!(Arc::ptr_eq(&sites, &again.trace_sites()));
    loader.expect(&["cycle"]);
    drop((bundle, again));
    drop((kept, ext));
    assert!(weak.upgrade().is_none());
}

#[tokio::test]
async fn warm_memory_misses_are_lazy_and_recover_without_reloading_the_key() {
    let loader = Arc::new(MemoryLoader::default());
    loader.add("leaf", chain(vec![expression("result", "x + 1")]));
    let graph = Decision::from(chain(vec![json!({
        "id":"map","name":"map","type":"decisionNode","content":{
            "key":"leaf","executionMode":"loop","inputField":"items","outputPath":"out"
        }
    })]))
    .with_loader(loader.clone())
    .compiled_engine();
    let inputs = [
        json!({"items":[]}).into(),
        json!({"items":[{"x":1}]}).into(),
    ];
    let run = || graph.evaluate_batch(&inputs, Default::default());
    assert_eq!(
        run().await[1].as_ref().unwrap().result.to_value(),
        json!({"out":[{"x":2}]})
    );
    loader.remove("leaf");
    for wrong_kind in [false, true] {
        if wrong_kind {
            loader.add("leaf", imports(&[]));
        }
        record_columns();
        let result = run().await;
        assert_eq!(
            result[0].as_ref().unwrap().result.to_value(),
            json!({"out":[]})
        );
        assert!(result[1].is_err());
        assert_eq!(
            columns()
                .iter()
                .filter(|e| matches!(e, Domain("memory loader reads", 1)))
                .count(),
            1
        );
    }
    loader.add("leaf", chain(vec![expression("changed", "x + 5")]));
    assert_eq!(
        run().await[1].as_ref().unwrap().result.to_value(),
        json!({"out":[{"x":6}]})
    );
}

#[tokio::test]
async fn nested_dictionary_refresh_preserves_depth_first_precedence_and_retries_failures() {
    let loader = Arc::new(Observed::default());
    let schema = json!({"type":"object","properties":{"tier":{"$dictionary":"tier"}}});
    loader.memory.add(
        "child",
        document(json!({
            "imports":["fallback","source"],
            "nodes":[
                {"id":"in","name":"in","type":"inputNode","content":{"schema":schema.to_string()}},
                {"id":"out","name":"out","type":"outputNode"}
            ],
            "edges":[{"id":"e","sourceId":"in","targetId":"out"}]
        })),
    );
    let dictionary = |tier: &str| {
        document(json!({"blocks":[{
            "id":"d","type":"dictionary","props":{"data":{"name":"tier",
            "entries":[{"id":"a","value":tier,"label":"tier"}]}}
        }]}))
    };
    loader.memory.add("source", imports(&["old"]));
    loader.memory.add("fallback", dictionary("other"));
    loader.memory.add("old", dictionary("VIP"));
    loader.memory.add("new", dictionary("STD"));
    let graph = Decision::from(chain(vec![call("invoke", "child")]))
        .with_loader(loader.clone())
        .compiled_engine();
    let rows = [json!({"tier":"VIP"}).into(), json!({"tier":"STD"}).into()];
    let run = || graph.evaluate_batch(&rows, Default::default());
    for pass in 0..2 {
        record_columns();
        let results = run().await;
        assert!(results[0].is_ok() && results[1].is_err());
        loader.expect(&["child", "source", "old", "fallback"]);
        assert_eq!(
            columns().contains(&Domain("dictionary imports reused", 3)),
            pass == 1
        );
    }
    loader.memory.add("source", imports(&["new"]));
    record_columns();
    let changed = run().await;
    assert!(changed[0].is_err() && changed[1].is_ok());
    loader.expect(&["child", "source", "new", "fallback"]);
    assert!(columns().contains(&Domain("graph dependencies reused", 1)));
    loader.memory.remove("new");
    assert!(run().await.iter().all(Result::is_err));
    loader.expect(&["child", "source", "new"]);
    loader.memory.add("new", dictionary("VIP"));
    assert!(run().await[0].is_ok());
    loader.expect(&["child", "source", "new", "fallback"]);
}

#[tokio::test]
async fn ordinary_policy_imports_refresh_once_in_order_and_preserve_first_error() {
    let loader = Arc::new(Observed::default());
    loader.memory.add("entry", imports(&["left", "right"]));
    loader.memory.add("left", imports(&["branch"]));
    loader.memory.add("right", imports(&["branch"]));
    loader.memory.add("branch", imports(&["old"]));
    let leaf = |value: &str| {
        document(json!({"blocks":[
            {"id":"model","type":"dataModel","props":{"data":{
                "name":"account","properties":[
                    {"id":"p","name":"x","type":"number","optional":false,"array":false}
                ]
            }}},
            {"id":"calc","type":"expression","props":{"data":{
                "key":"account.result","value":value
            }}}
        ]}))
    };
    loader.memory.add("old", leaf("account.x + 1"));
    loader.memory.add("new", leaf("account.x + 3"));
    let engine = DecisionEngine::default()
        .with_loader(loader.clone())
        .compiled_engine();
    let input = || json!({"account":{"x":2}}).into();
    let run = || engine.evaluate("entry", input());
    for pass in 0..2 {
        record_columns();
        let value = run().await.unwrap().result.to_value();
        assert_eq!(value["account"]["result"], 3);
        loader.expect(&["entry", "left", "right", "branch", "old"]);
        let log = columns();
        assert_eq!(log.contains(&Domain("policy imports reused", 4)), pass == 1);
        assert_eq!(
            log.iter()
                .any(|e| matches!(e, Domain("policy import edges scanned", _))),
            pass == 0
        );
    }
    loader.memory.add("branch", imports(&["new"]));
    let rows = engine
        .evaluate_batch("entry", &[input(), input()], Default::default())
        .await;
    assert_eq!(
        rows[1].as_ref().unwrap().result.to_value()["account"]["result"],
        5
    );
    loader.expect(&["entry", "left", "right", "branch", "new"]);
    loader.memory.add("left", chain(vec![]));
    loader.memory.remove("right");
    let failure = run().await.unwrap_err();
    assert!(
        matches!(*failure, EvaluationError::LoaderError(LoaderError::NotFound(ref k)) if k == "right")
    );
    loader.expect(&["entry", "left", "right"]);
    loader.memory.add("right", imports(&["branch"]));
    let failure = run().await.unwrap_err();
    assert!(
        matches!(*failure, EvaluationError::ContentKindMismatch { ref key, .. } if key.as_ref() == "left")
    );
    loader.expect(&["entry", "left", "right"]);
}
