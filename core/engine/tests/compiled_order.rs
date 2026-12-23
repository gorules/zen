use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use zen_engine::{
    compiled::{Program, Version},
    loader::{ClosureLoader, LoaderError, MemoryLoader},
    model::DecisionContent,
    Decision, DecisionEngine, EvaluationOptions,
};
use zen_expression::lane;

struct Case;
impl Case {
    fn node(id: &str, kind: &str, content: Value) -> Value {
        json!({"id": id, "name": id, "type": kind, "content": content})
    }
    fn expression(id: &str, value: &str) -> Value {
        let content =
            json!({"passThrough": true, "expressions": [{"id": "x", "key": id, "value": value}]});
        Self::node(id, "expressionNode", content)
    }
    fn switch(id: &str, hit: &str, conditions: &[&str]) -> Value {
        let arms = conditions.iter().enumerate();
        let arms: Vec<_> = arms
            .map(|(i, test)| json!({"id": format!("h{i}"), "condition": test}))
            .collect();
        Self::node(
            id,
            "switchNode",
            json!({"hitPolicy": hit, "statements": arms}),
        )
    }
    fn edge(from: &str, to: &str, arm: Option<usize>) -> Value {
        let arm = arm.map(|i| format!("h{i}"));
        json!({"id": format!("{from}-{to}"), "sourceId": from, "targetId": to, "sourceHandle": arm})
    }
    fn loader(document: Value) -> Arc<MemoryLoader> {
        let loader = MemoryLoader::default();
        let document: DecisionContent = serde_json::from_value(document).unwrap();
        loader.add("main", document);
        Arc::new(loader)
    }
    async fn prepare(document: Value) -> Program {
        let engine = DecisionEngine::default().with_loader(Self::loader(document));
        engine.prepare("main", &[]).await.unwrap()
    }
    /// Whatever V1 answers, a batch answers too.
    async fn agrees(document: Value, rows: &[Value]) {
        let v1 = DecisionEngine::default().with_loader(Self::loader(document.clone()));
        let program = Self::prepare(document.clone()).await;
        let mut session = program.session();
        session.run(rows, Default::default()).await;
        for (i, row) in rows.iter().enumerate() {
            if let Ok(expected) = v1.evaluate("main", row.into()).await {
                let result = session.result(i).map(|v| json!(v));
                let result = result.map_err(|e| e.to_string());
                assert_eq!(result, Ok(json!(expected.result)), "{row} {document}");
            }
        }
    }
}

struct Random(u64);
impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n
    }
    fn graph(&mut self) -> Value {
        let size = 3 + self.below(8);
        let id = |i: usize| format!("n{i}");
        let mut nodes = vec![Case::node("n0", "inputNode", json!({}))];
        let mut edges = vec![];
        for i in 1..size {
            let node = match self.below(10) {
                0..=2 => {
                    let tests = ["true", "false", "a > 1", "a <= 1", ""];
                    let tests = [0; 3].map(|_| tests[self.below(5)]);
                    let hit = ["first", "collect", "collect"][self.below(3)];
                    Case::switch(&id(i), hit, &tests[..2 + self.below(2)])
                }
                3..=5 => Case::node(&id(i), "outputNode", json!({})),
                6 => Case::expression(&id(i), "flag + 1"),
                _ => Case::expression(&id(i), "a + 1"),
            };
            nodes.push(node);
            let open: Vec<_> = (0..i)
                .filter(|&j| nodes[j]["type"] != "outputNode")
                .collect();
            let mut from = vec![];
            for _ in 0..[0, 1, 1, 1, 1, 1, 2, 2][self.below(8)] {
                from.push(open[self.below(open.len())])
            }
            from.sort_unstable();
            from.dedup();
            for j in from {
                let arm = (nodes[j]["type"] == "switchNode").then(|| self.below(2));
                edges.push(Case::edge(&id(j), &id(i), arm))
            }
        }
        for i in (1..edges.len()).rev() {
            edges.swap(i, self.below(i + 1))
        }
        json!({"nodes": nodes, "edges": edges})
    }
}

#[tokio::test]
async fn nothing_runs_after_the_output_that_ends_a_row() {
    let nodes = json!([
        Case::node("i", "inputNode", json!({})),
        Case::switch("s", "collect", &["true", "true", "true"]),
        Case::node("a", "outputNode", json!({})),
        Case::expression("x", "amount + 1"),
        Case::node("b", "outputNode", json!({})),
        Case::expression("y", "1"),
    ]);
    let arms = [("a", 0), ("x", 1), ("y", 2)];
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let mut edges = vec![Case::edge("i", "s", None), Case::edge("x", "b", None)];
        edges.extend(order.map(|i| Case::edge("s", arms[i].0, Some(arms[i].1))));
        let graph = json!({"nodes": nodes, "edges": edges});
        Case::agrees(graph, &[json!({"amount": false}), json!({"amount": 1})]).await;
    }
}

#[tokio::test]
async fn random_graphs_end_where_v1_ends() {
    let rows = [(1, json!(false)), (2, json!(1)), (2, json!(false))]
        .map(|(a, b)| json!({"a": a, "flag": b}));
    for seed in 1..3000u64 {
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        Case::agrees(random.graph(), &rows).await
    }
}

#[tokio::test]
async fn members_draw_in_turn() {
    let settings = lane::RuntimeOptions {
        seed: Some(42),
        ..Default::default()
    };
    let draws = format!("[{}]", ["rand(1000000)"; 5].join(","));
    let draws = lane::Program::standard(&draws).unwrap();
    let draws = draws.evaluate_with(&json!({}), settings).unwrap();
    let d = json!(draws);
    let arm = |test: &str, value: &str| json!({"id": test, "condition": test, "value": value});
    let choose = |arms: Vec<Value>| json!({"id": "b", "type": "match", "props": {"data": {"key": "company.v", "arms": arms}}});
    let draw = "rand(1000000)";
    let table = json!({"id": "b", "type": "decisionTable", "props": {"data": {
        "hitPolicy": "first",
        "inputs": [{"id": "in", "field": "company.revenue"}],
        "outputs": [{"id": "v", "field": "company.v"}, {"id": "w", "field": "company.w"}],
        "rules": [{"_id": "a", "in": "1", "v": draw, "w": draw}, {"_id": "b", "in": "", "v": draw, "w": draw}],
    }}});
    let second = format!("{draw} == {}", d[1]);
    let cases = [
        (
            choose(vec![arm("company.revenue == 1", draw), arm("", draw)]),
            json!([d[0], d[1], d[2]]),
        ),
        (table, json!([d[0], d[2], d[4]])),
        (
            choose(vec![
                arm(&format!("{draw} < 0"), "1"),
                arm(&second, "2"),
                arm("", "3"),
            ]),
            json!([2, 3, 3]),
        ),
    ];
    let rows = [json!({"companies": [{"revenue": 0}, {"revenue": 1}, {"revenue": 0}]})];
    for (block, expected) in cases {
        let policy = json!({"blocks": [
            {"id": "g", "type": "dataModel", "props": {"data": {"name": "globals", "scope": "global", "properties": [
                {"id": "c", "name": "companies", "type": "relationship", "target": "company", "array": true}]}}},
            {"id": "m", "type": "dataModel", "props": {"data": {"name": "company", "scope": "entity", "properties": [
                {"id": "r", "name": "revenue", "type": "number"}]}}},
            block,
        ]});
        let program = Case::prepare(policy).await;
        let mut session = program.session();
        let options = EvaluationOptions {
            seed: Some(42),
            ..Default::default()
        };
        session.run(&rows[..], options).await;
        let result = json!(session.result(0).unwrap());
        let members = result["companies"].as_array().unwrap().iter();
        assert_eq!(members.map(|m| m["v"].clone()).collect::<Value>(), expected);
    }
}

#[tokio::test]
async fn failed_cells_name_their_own_column() {
    let policy = json!({"blocks": [
        {"id": "m", "type": "dataModel", "props": {"data": {"name": "order", "scope": "entity", "properties": [
            {"id": "x", "name": "x", "type": "number"}]}}},
        {"id": "t", "type": "decisionTable", "props": {"data": {
            "hitPolicy": "first",
            "inputs": [{"id": "low", "field": "order.x"}, {"id": "high", "field": "order.x"}],
            "outputs": [{"id": "v", "field": "order.v"}],
            "rules": [{"_id": "a", "low": ">= 0", "high": "> 4", "v": "1"}, {"_id": "b", "low": "", "high": "", "v": "2"}],
        }}},
    ]});
    let program = Case::prepare(policy).await;
    let rows = [0, -1, 5].map(|x| json!({"order": {"x": x}}));
    let mut session = program.session();
    let options = EvaluationOptions {
        trace: true,
        ..Default::default()
    };
    session.run(&rows[..], options).await;
    for (i, failed) in [json!({"0": [1]}), json!({"0": [0, 1]}), Value::Null]
        .into_iter()
        .enumerate()
    {
        let trace = session.trace(i).unwrap().document(false);
        assert_eq!(trace["executions"][0]["failedCells"], failed);
    }
}

#[tokio::test]
async fn late_children_keep_their_steps_behind_a_plain_wrapper() {
    let call = |id: &str, key: &str| Case::node(id, "decisionNode", json!({ "key": key }));
    let input = Case::node("i", "inputNode", json!({}));
    let document = |v: Value| Arc::new(serde_json::from_value::<DecisionContent>(v).unwrap());
    let child = document(json!({
        "nodes": [input, Case::expression("v", "(a + 1) * 2")], "edges": [Case::edge("i", "v", None)]}));
    let wrapper = document(json!({
        "nodes": [input, call("c", "child")], "edges": [Case::edge("i", "c", None)]}));
    let ready = Arc::new(AtomicBool::new(false));
    let open = ready.clone();
    let loader = ClosureLoader::new(move |key: String| {
        let found = open.load(Ordering::Relaxed).then(|| match key.as_str() {
            "child" => child.clone(),
            _ => wrapper.clone(),
        });
        async move { found.ok_or_else(|| LoaderError::NotFound(key).into()) }
    });
    let main = json!({
        "nodes": [input, call("first", "wrapper"), call("second", "child")],
        "edges": [Case::edge("i", "first", None), Case::edge("i", "second", None)]});
    let DecisionContent::Graph(main) = serde_json::from_value(main).unwrap() else {
        panic!("graph")
    };
    let decision = Decision::from(main).with_loader(Arc::new(loader));
    let program = decision.prepare_with_steps().await.unwrap();
    ready.store(true, Ordering::Relaxed);
    let rows = [json!({"a": 1})];
    let mut session = program.session();
    let options = EvaluationOptions {
        trace: true,
        ..Default::default()
    };
    session.run(&rows[..], options).await;
    let trace = session.trace(0).unwrap().document(false);
    let steps = trace["steps"].as_array().unwrap().iter();
    let places: Vec<_> = steps.map(|step| step["in"].clone()).collect();
    assert_eq!(places, ["/first/c", "/second"]);
}

#[tokio::test]
async fn a_new_loader_failure_replaces_the_old_one() {
    let schema = json!({"type": "object", "properties": {"c": {"$dictionary": "colors"}}});
    let main: DecisionContent = serde_json::from_value(json!({
        "imports": ["colors"], "edges": [],
        "nodes": [Case::node("i", "inputNode", json!({"schema": schema.to_string()}))]}))
    .unwrap();
    let main = Arc::new(main);
    let offline = Arc::new(AtomicBool::new(false));
    let state = offline.clone();
    let loader = ClosureLoader::new(move |key: String| {
        let result = match (key.as_str(), state.load(Ordering::Relaxed)) {
            ("main", _) => Ok(main.clone()),
            (_, false) => Err(LoaderError::NotFound(key).into()),
            (_, true) => Err(LoaderError::Internal {
                key,
                source: anyhow::anyhow!("offline"),
            }
            .into()),
        };
        async move { result }
    });
    let engine = DecisionEngine::default()
        .with_loader(Arc::new(loader))
        .with_version(Version::V2);
    let error = || async {
        let input = json!({"c": "red"}).into();
        engine.evaluate("main", input).await.unwrap_err()
    };
    assert!(error().await.to_string().contains("NotFound"));
    offline.store(true, Ordering::Relaxed);
    assert!(error().await.to_string().contains("offline"));
}
