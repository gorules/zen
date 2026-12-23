use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicI64, AtomicUsize, Ordering},
    Arc, Mutex,
};
use zen_engine::{
    compiled::{Column, Columns, Program, Version},
    loader::{ClosureLoader, DecisionLoader, LoaderResponse, MemoryLoader},
    model::DecisionContent,
    Decision, DecisionEngine, EvaluationOptions, Variable,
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

#[derive(Debug)]
struct Late {
    log: Mutex<Vec<String>>,
    rows: AtomicUsize,
    children: [Arc<DecisionContent>; 2],
    leaves: [Arc<DecisionContent>; 2],
}
impl DecisionLoader for Late {
    fn load<'a>(
        &'a self,
        key: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = LoaderResponse> + 'a + Send>> {
        self.log.lock().unwrap().push(key.into());
        let row = self.rows.fetch_add(1, Ordering::Relaxed);
        let child = self.children[usize::from(row >= 4)].clone();
        Box::pin(async move { Ok(child) })
    }
    fn load_sync(&self, key: &str) -> Option<LoaderResponse> {
        if key != "leaf" {
            return None;
        }
        self.log.lock().unwrap().push(key.into());
        let row = self.rows.load(Ordering::Relaxed) - 1;
        Some(Ok(self.leaves[usize::from(row >= 2)].clone()))
    }
}

#[tokio::test]
async fn an_effectful_child_is_kept_until_it_or_its_links_change() {
    let child = |script: &str| {
        Arc::new(
            serde_json::from_value::<DecisionContent>(json!({
                "nodes":[
                    {"id":"i","name":"i","type":"inputNode"},
                    {"id":"f","name":"f","type":"functionNode","content":{"source":script}},
                    {"id":"d","name":"d","type":"decisionNode","content":{"key":"leaf"}}
                ],
                "edges":[{"id":"a","sourceId":"i","targetId":"f"},{"id":"b","sourceId":"f","targetId":"d"}]
            }))
            .unwrap(),
        )
    };
    let state = "globalThis.n = (globalThis.n ?? 0) + 1;";
    let loader = Arc::new(Late {
        log: Default::default(),
        rows: Default::default(),
        children: [1, 100].map(|scale| {
            child(&format!(
                "export const handler = i => {{ {state} return {{price: i.price * {scale} + globalThis.n - 1}} }}"
            ))
        }),
        leaves: ["price+1", "price+2"].map(|e| Arc::new(expression(e))),
    });
    let DecisionContent::Graph(root) = call("late") else {
        unreachable!()
    };
    let plan = Decision::from(root)
        .with_loader(loader.clone())
        .prepare()
        .await
        .unwrap();
    let data = Columns::new(6).with("price", Column::I64(&[1, 2, 3, 4, 5, 6]));
    let mut run = plan.session();
    run.enable_diagnostics(true);
    run.run(&data, EvaluationOptions::default()).await;
    for (i, expected) in [2, 3, 5, 6, 502, 602].into_iter().enumerate() {
        assert_eq!(json!(run.result(i).unwrap())["cost"], expected, "{i}");
    }
    assert_eq!(run.diagnostics().unwrap().child_preparations, 3);
    let log = std::mem::take(&mut *loader.log.lock().unwrap());
    let calls: Vec<_> = log.iter().filter(|k| *k == "late").collect();
    assert_eq!(calls.len(), 6);
    assert_eq!(log.len(), 6 + 6 + 2);
}

#[tokio::test]
async fn a_child_called_from_everywhere_is_compiled_a_bounded_number_of_times() {
    let loader = Arc::new(MemoryLoader::default());
    let fork = |next: &str| {
        let call = |id: usize| json!({"id":id.to_string(),"name":id.to_string(),"type":"decisionNode","content":{"key":next,"outputPath":format!("c{id}")}});
        let nodes: Vec<_> = (0..6).map(call).collect();
        let ends = [
            json!({"id":"i","name":"i","type":"inputNode"}),
            json!({"id":"o","name":"o","type":"outputNode"}),
        ];
        let edges: Vec<_> = (0..6)
            .flat_map(|id| {
                [
                    ("i".to_owned(), id.to_string()),
                    (id.to_string(), "o".to_owned()),
                ]
            })
            .enumerate()
            .map(|(k, (a, b))| json!({"id":k.to_string(),"sourceId":a,"targetId":b}))
            .collect();
        let nodes = [ends.to_vec(), nodes].concat();
        serde_json::from_value::<DecisionContent>(json!({"nodes":nodes,"edges":edges})).unwrap()
    };
    loader.add("f0", expression("price+1"));
    for depth in 1..5 {
        loader.add(format!("f{depth}"), fork(&format!("f{}", depth - 1)));
    }
    let DecisionContent::Graph(root) = fork("f4") else {
        unreachable!()
    };
    let decision = Decision::from(root).with_loader(loader);
    let plan = decision.prepare().await.unwrap();
    assert!(plan.expression_sites() < 6_000);
    let rows = [json!({"price":1}), json!({"price":2})];
    let mut run = plan.session();
    run.enable_diagnostics(true);
    run.run(&rows[..], EvaluationOptions::default()).await;
    for (i, row) in rows.iter().enumerate() {
        let result = json!(run.result(i).unwrap());
        let expected = json!(decision.evaluate(row.into()).await.unwrap().result);
        assert_eq!(result, expected);
        assert_eq!(result["c5"]["c0"]["c3"]["c1"]["c2"], json!({"cost":i + 2}));
    }
    assert!(run.diagnostics().unwrap().child_preparations <= 5);
}
