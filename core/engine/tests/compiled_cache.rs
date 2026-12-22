use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicI64, Ordering},
    Arc,
};
use zen_engine::{
    compiled::{Program, Version},
    loader::{ClosureLoader, MemoryLoader},
    model::DecisionContent,
    DecisionEngine, Variable,
};

fn graph(kind: &str, content: Value) -> DecisionContent {
    serde_json::from_value(json!({
        "nodes":[{"id":"i","name":"i","type":"inputNode"},{"id":"n","name":"n","type":kind,"content":content}],
        "edges":[{"id":"e","sourceId":"i","targetId":"n"}]
    }))
    .unwrap()
}
fn expression(value: &str) -> DecisionContent {
    graph(
        "expressionNode",
        json!({"expressions":[{"id":"x","key":"cost","value":value}]}),
    )
}
fn call(key: &str) -> DecisionContent {
    graph("decisionNode", json!({ "key": key }))
}
fn base(value: &str) -> DecisionContent {
    serde_json::from_value(json!({"blocks":[
        {"id":"m","type":"dataModel","props":{"data":{"name":"item","properties":[{"id":"p","name":"price","type":"number"}]}}},
        {"id":"b","type":"expression","props":{"data":{"key":"item.net","value":value}}}
    ]}))
    .unwrap()
}
async fn cost(engine: &DecisionEngine, key: &str) -> Value {
    let input = || Variable::from(json!({"price":2}));
    let result = engine.evaluate(key, input()).await.unwrap().result;
    let serialized = engine
        .evaluate_serialized(key, input(), Default::default())
        .await
        .unwrap();
    assert_eq!(serialized["result"], json!(result));
    json!(result)
}

#[tokio::test]
async fn edits_reach_every_program_that_links_them() {
    let loader = Arc::new(MemoryLoader::default());
    let engine = DecisionEngine::default()
        .with_loader(loader.clone())
        .with_version(Version::V2);
    loader.add("leaf", expression("price+1"));
    loader.add("mid", call("leaf"));
    loader.add("root", call("mid"));
    loader.add("other", expression("price*10"));
    for _ in 0..2 {
        assert_eq!(cost(&engine, "root").await["cost"], 3);
        assert_eq!(cost(&engine, "other").await["cost"], 20);
    }
    let kept = engine.get_decision("root").await.unwrap().unwrap();
    let kept_cost = || async {
        let input = Variable::from(json!({"price":2}));
        json!(kept.evaluate(input).await.unwrap().result)["cost"].clone()
    };
    assert_eq!(kept_cost().await, 3);
    loader.add("leaf", expression("price+5"));
    assert_eq!(cost(&engine, "root").await["cost"], 7);
    assert_eq!(kept_cost().await, 7);
    loader.add("root", expression("price+100"));
    assert_eq!(cost(&engine, "root").await["cost"], 102);
    assert_eq!(kept_cost().await, 7);
    assert_eq!(cost(&engine, "other").await["cost"], 20);

    loader.add("base", base("item.price + 1"));
    let entry = json!({"imports":["base"],"blocks":[
        {"id":"t","type":"expression","props":{"data":{"key":"item.total","value":"item.net * 2"}}}
    ]});
    loader.add(
        "entry",
        serde_json::from_value::<DecisionContent>(entry).unwrap(),
    );
    let item = || Variable::from(json!({"item":{"price":2}}));
    for (value, total) in [("item.price + 1", 6), ("item.price + 2", 8)] {
        loader.add("base", base(value));
        for _ in 0..2 {
            let result = engine.evaluate("entry", item()).await.unwrap().result;
            assert_eq!(json!(result)["item"]["total"], total);
        }
    }

    let replaced = Arc::new(MemoryLoader::default());
    replaced.add("other", expression("price*7"));
    let clone = engine.clone().with_loader(replaced);
    assert_eq!(cost(&clone, "other").await["cost"], 14);
    assert_eq!(cost(&engine, "other").await["cost"], 20);
}

#[tokio::test]
async fn a_loader_with_fresh_documents_is_never_stale() {
    let version = Arc::new(AtomicI64::new(0));
    let source = version.clone();
    let loader = ClosureLoader::new(move |key: String| {
        let n = source.fetch_add(1, Ordering::Relaxed);
        let content = match key.as_str() {
            "root" => call("leaf"),
            _ => expression(&format!("price * 0 + {n}")),
        };
        async move { Ok(Arc::new(content)) }
    });
    let engine = DecisionEngine::default()
        .with_loader(Arc::new(loader))
        .with_version(Version::V2);
    for i in 0..4 {
        let result = engine.evaluate("root", json!({"price":2}).into()).await;
        assert_eq!(json!(result.unwrap().result)["cost"], 2 * i + 1);
    }
}

#[test]
fn threads_share_prepared_programs() {
    fn shared<T: Send + Sync>() {}
    shared::<Program>();
    let long = "a constant longer than an inline string";
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "main",
        expression(&format!(
            "price > 1 ? '{long}' + string(max([price, 3])) : null"
        )),
    );
    let engine = DecisionEngine::default()
        .with_loader(loader)
        .with_version(Version::V2);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap()
                    .block_on(async {
                        for _ in 0..50 {
                            assert_eq!(cost(&engine, "main").await["cost"], format!("{long}3"));
                        }
                    })
            });
        }
    })
}
