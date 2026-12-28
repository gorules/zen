use serde_json::{json, Value};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{future::Future, pin::Pin, sync::Arc};
use zen_engine::{
    compiled::Program,
    loader::MemoryLoader,
    model::DecisionContent,
    nodes::{custom, NodeResponse, NodeResult},
    DecisionEngine, EvaluationOptions,
};

/// Counts all bytes ever asked for: they follow the work of a run, and are the
/// same each time.
struct Counting;
static ASKED: AtomicUsize = AtomicUsize::new(0);
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ASKED.fetch_add(layout.size(), Ordering::Relaxed);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        ASKED.fetch_add(size.saturating_sub(layout.size()), Ordering::Relaxed);
        System.realloc(ptr, layout, size)
    }
}
#[global_allocator]
static GLOBAL: Counting = Counting;

#[derive(Debug)]
struct Echo;
impl custom::CustomNodeAdapter for Echo {
    fn handle(
        &self,
        request: custom::CustomNodeRequest,
    ) -> Pin<Box<dyn Future<Output = NodeResult> + '_>> {
        Box::pin(async move {
            Ok(NodeResponse {
                output: request.input,
                trace_data: None,
            })
        })
    }
}

struct Case;
impl Case {
    fn node(id: &str, kind: &str, mut content: Value) -> Value {
        content["passThrough"] = json!(true);
        json!({"id": id, "name": id, "type": kind, "content": content})
    }
    fn chain(mut nodes: Vec<Value>) -> DecisionContent {
        nodes.insert(0, Self::node("i", "inputNode", json!({})));
        nodes.push(Self::node("o", "outputNode", json!({})));
        let edges = nodes.windows(2).enumerate().map(|(i, n)| {
            let arm = (n[0]["type"] == "switchNode").then_some("arm");
            json!({"id": i.to_string(), "sourceId": n[0]["id"], "targetId": n[1]["id"],
                "sourceHandle": arm})
        });
        let edges: Vec<_> = edges.collect();
        serde_json::from_value(json!({"nodes": nodes, "edges": edges})).unwrap()
    }
    fn expression(id: &str, value: &str, mode: Value) -> Value {
        let mut content = json!({"expressions": [{"id": id, "key": id, "value": value}]});
        let fields = content.as_object_mut().unwrap();
        fields.extend(mode.as_object().unwrap().clone());
        Self::node(id, "expressionNode", content)
    }
    fn table(id: &str, rules: impl Iterator<Item = (String, String)>) -> Value {
        let rules = rules.enumerate();
        let rules: Vec<_> = rules
            .map(|(i, (x, v))| json!({"_id": i.to_string(), "x": x, "v": v}))
            .collect();
        let content = json!({"hitPolicy": "first", "rules": rules,
            "inputs": [{"id": "x", "name": "x", "field": "x"}],
            "outputs": [{"id": "v", "name": "v", "field": id}]});
        Self::node(id, "decisionTableNode", content)
    }
    async fn program(nodes: Vec<Value>) -> Program {
        let loader = MemoryLoader::default();
        let rules = [("> 2", "1"), ("", "x + 1")].map(|(x, v)| (x.into(), v.into()));
        let child = vec![
            Self::expression("w", "x * 3", json!({})),
            Self::table("u", rules.into_iter()),
        ];
        loader.add("child", Self::chain(child));
        loader.add("main", Self::chain(nodes));
        let engine = DecisionEngine::default().with_loader(Arc::new(loader));
        let engine = engine.with_adapter(Arc::new(Echo));
        engine.prepare("main", &[]).await.unwrap()
    }
    async fn asked(program: &Program, rows: &[Value], trace: bool) -> usize {
        let before = ASKED.load(Ordering::Relaxed);
        let mut session = program.session();
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        session.run(rows, options).await;
        let asked = ASKED.load(Ordering::Relaxed) - before;
        (0..rows.len()).for_each(|i| assert!(session.result(i).is_ok()));
        asked
    }
}

/// Between two nodes with effects one row goes on before the next one starts.
/// Whatever is in between may then only work for that row. Tables are not
/// paid for by the number of their rules either.
#[tokio::test]
async fn work_follows_the_rows_and_not_the_batch_or_the_rules() {
    let custom = |id| Case::node(id, "customNode", json!({"kind": "echo", "config": {}}));
    let rules = [
        ("> 5", "1"),
        ("[2..5]", "x * 2"),
        ("x + 1 > 1", ""),
        ("", "3"),
    ];
    let rules = rules.map(|(x, v)| (x.into(), v.into()));
    let arms = json!({"hitPolicy": "first", "statements": [{"id": "arm", "condition": "x >= 0"}]});
    let each = json!({"executionMode": "loop", "inputField": "items", "outputPath": "items"});
    let inner = [
        Case::table("t", rules.into_iter()),
        Case::node("s", "switchNode", arms),
        Case::expression("e", "x + 1", json!({})),
        Case::node("d", "decisionNode", json!({"key": "child"})),
        Case::expression("l", "p * 2", each),
        Case::expression("h", "$nodes.t.t", json!({})),
    ];
    let row = |i: usize| json!({"x": i % 9, "items": [{"p": i}, {"p": 2}]});
    for trace in [false, true] {
        for node in &inner {
            let last = [node.clone()].into_iter().filter(|n| n["id"] != "h");
            let middle = if node["id"] == "h" {
                inner.to_vec()
            } else {
                last.collect()
            };
            let nodes = [vec![custom("a")], middle, vec![custom("b")]].concat();
            let program = Case::program(nodes).await;
            let mut costs = vec![];
            for n in [256, 4096] {
                let rows: Vec<_> = (0..n).map(row).collect();
                costs.push(Case::asked(&program, &rows, trace).await / n)
            }
            assert!(
                costs[1] < costs[0] + costs[0] / 8,
                "{costs:?} {trace} {node}"
            )
        }
    }
    for test in ["K", "["] {
        let mut costs = vec![];
        for size in [30, 3000] {
            let cell = |k| match test {
                "K" => format!("\"K{k}\""),
                _ => format!("[{k}..{}]", k + 2),
            };
            let table = Case::table("t", (0..size).map(|k| (cell(k), k.to_string())));
            let program = Case::program(vec![table]).await;
            let row = if test == "K" {
                json!({"x": "K7"})
            } else {
                json!({"x": 7})
            };
            costs.push(Case::asked(&program, &[row], false).await)
        }
        assert_eq!(costs[0], costs[1], "{test}")
    }
}
