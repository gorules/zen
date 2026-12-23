use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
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
    fn order(kind: &str, content: Value) -> Value {
        json!({"blocks": [
            {"id": "m", "type": "dataModel", "props": {"data": {"name": "order", "scope": "entity", "properties": [
                {"id": "s", "name": "s", "type": "string"}, {"id": "k", "name": "k", "type": "string"}]}}},
            {"id": "b", "type": kind, "props": {"data": content}},
        ]})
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
    /// Whatever V1 answers, a batch answers too, after running the same nodes.
    async fn agrees(document: Value, rows: &[Value]) {
        let v1 = DecisionEngine::default().with_loader(Self::loader(document.clone()));
        let program = Self::prepare(document.clone()).await;
        let (mut plain, mut traced) = (program.session(), program.session());
        let options = || EvaluationOptions {
            trace: true,
            ..Default::default()
        };
        plain.run(rows, Default::default()).await;
        traced.run(rows, options()).await;
        for (i, row) in rows.iter().enumerate() {
            let Ok(expected) = v1.evaluate_with_opts("main", row.into(), options()).await else {
                continue;
            };
            for session in [&plain, &traced] {
                let result = session.result(i).map(|v| json!(v));
                let result = result.map_err(|e| e.to_string());
                assert_eq!(result, Ok(json!(expected.result)), "{row} {document}");
            }
            let trace = traced.trace(i).unwrap().document(true);
            let nodes = trace["nodes"].as_array().unwrap().iter();
            let ran: BTreeSet<_> = nodes.map(|n| n["id"].as_str().unwrap()).collect();
            let expected = json!(expected.trace);
            let nodes = expected.as_object().unwrap().keys();
            let expected: BTreeSet<_> = nodes.map(String::as_str).collect();
            assert_eq!(ran, expected, "{row} {document}");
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
            let node = match self.below(11) {
                0..=2 => {
                    let tests = ["true", "false", "a > 1", "a <= 1", ""];
                    let tests = [0; 3].map(|_| tests[self.below(5)]);
                    let hit = ["first", "collect", "collect"][self.below(3)];
                    Case::switch(&id(i), hit, &tests[..2 + self.below(2)])
                }
                3..=5 => Case::node(&id(i), "outputNode", json!({})),
                6 => Case::expression(&id(i), "flag + 1"),
                7 => Case::expression(&id(i), "len(keys($nodes))"),
                9 => Case::expression(&id(i), "[type($root), len(keys($root))]"),
                8 => {
                    let other = self.below(size);
                    Case::expression(&id(i), &format!("$nodes.n{other}.a ?? 0"))
                }
                _ => Case::expression(&id(i), "a + 1"),
            };
            nodes.push(node);
            let open: Vec<_> = (0..i)
                .filter(|&j| nodes[j]["type"] != "outputNode")
                .collect();
            let mut from = vec![];
            for _ in 0..[0, 1, 1, 1, 1, 2, 2, 3][self.below(8)] {
                from.push(open[self.below(open.len())])
            }
            from.sort_unstable();
            from.dedup();
            for j in from {
                let arm = (nodes[j]["type"] == "switchNode").then(|| self.below(2));
                edges.push(Case::edge(&id(j), &id(i), arm))
            }
        }
        if self.below(4) == 0 {
            nodes.push(match self.below(4) {
                0 => Case::switch("early", "first", &["a == null", "true"]),
                1 => Case::expression("early", "$nodes.n0.a ?? 5"),
                _ => Case::expression("early", "5"),
            });
            let arm = (nodes[size]["type"] == "switchNode").then(|| self.below(2));
            edges.push(Case::edge("early", "n0", arm));
            if self.below(2) == 0 {
                edges.push(Case::edge("early", &id(1 + self.below(size - 1)), arm))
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
async fn an_input_node_reads_the_request_after_its_edges() {
    let rows = [json!({"a": 1}), json!({"a": {"x": 1}, "early": 2})];
    let nodes = json!([
        Case::node("i", "inputNode", json!({})),
        Case::expression("early", "9"),
        Case::expression("other", "[$nodes.early, a]"),
        Case::expression("r", "[a, early, $nodes.i, $nodes.early, keys($root)]"),
        Case::node("o", "outputNode", json!({})),
    ]);
    for edges in [
        &[("early", "i"), ("i", "r"), ("r", "o")][..],
        &[("early", "i"), ("i", "r"), ("early", "r"), ("r", "o")],
        &[("early", "i"), ("other", "i"), ("i", "r"), ("r", "o")],
        &[
            ("early", "other"),
            ("other", "i"),
            ("i", "o"),
            ("other", "o"),
        ],
        &[("early", "i"), ("i", "o")],
        &[("early", "i")],
    ] {
        let edges = edges.iter().map(|(a, b)| Case::edge(a, b, None));
        let graph = json!({"nodes": nodes, "edges": edges.collect::<Vec<_>>()});
        Case::agrees(graph, &rows).await
    }
}

#[tokio::test]
async fn a_null_is_not_an_environment_to_assign_in() {
    let table = |attributes: Value| {
        let mut content = json!({"hitPolicy": "first",
            "inputs": [{"id": "i", "name": "i", "field": "(q = 1; q)"}],
            "outputs": [{"id": "o", "name": "o", "field": "r"}],
            "rules": [{"_id": "1", "i": "1", "o": "(q = 2; q)"}]});
        let known = content.as_object_mut().unwrap();
        known.extend(attributes.as_object().unwrap().clone());
        let nodes = json!([
            Case::node("i", "inputNode", json!({})),
            Case::node("t", "decisionTableNode", content),
        ]);
        json!({"nodes": nodes, "edges": [Case::edge("i", "t", None)]})
    };
    let rows = [
        json!(null),
        json!({}),
        json!({"a": null}),
        json!({"a": [null, {}]}),
    ];
    for attributes in [
        json!({}),
        json!({"inputField": "a"}),
        json!({"inputField": "a", "executionMode": "loop"}),
    ] {
        Case::agrees(table(attributes), &rows).await
    }
}

#[tokio::test]
async fn random_graphs_end_where_v1_ends() {
    let rows = [(1, json!(false)), (2, json!(1)), (2, json!(false))]
        .map(|(a, b)| json!({"a": a, "flag": b}));
    for seed in 1..4000u64 {
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        Case::agrees(random.graph(), &rows).await
    }
}

#[tokio::test]
async fn loops_read_the_lists_before_them() {
    let list = |id: &str, pass: bool, output: Value, key: &str, value: &str| {
        let content = json!({"executionMode": "loop", "inputField": "items", "outputPath": output,
            "passThrough": pass, "expressions": [{"id": "x", "key": key, "value": value}]});
        Case::node(id, "expressionNode", content)
    };
    let rows = [
        json!({"items": [{"price": 3}]}),
        json!({"items": []}),
        json!({"items": [{"price": 1}, {"price": 2}]}),
    ];
    for pass in [true, false] {
        for (seen, output) in [
            ("$nodes.a.items", json!("items")),
            ("[len($nodes.a.items), $nodes.i.items]", json!("items")),
            ("$nodes", json!("items")),
            ("$nodes.a.items[0].cost", json!("other")),
        ] {
            let nodes = [
                Case::node("i", "inputNode", json!({})),
                list("a", pass, json!("items"), "cost", "(price ?? 1) * 2"),
                list("b", pass, output, "seen", seen),
                Case::expression("c", "[$nodes.a.items, $nodes.b]"),
            ];
            let edges = [("i", "a"), ("a", "b"), ("b", "c")].map(|(a, b)| Case::edge(a, b, None));
            Case::agrees(json!({"nodes": nodes, "edges": edges}), &rows).await;
        }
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

#[tokio::test]
async fn a_missing_dictionary_fails_only_the_nodes_that_use_it() {
    let missing = json!({"type": "object", "properties": {"c": {"$dictionary": "missing"}}});
    let plain = json!({"type": "object", "properties": {"a": {"type": "number"}}});
    let schema = |schema: Value| json!({"schema": schema.to_string()});
    let graph = json!({
        "nodes": [
            Case::node("i", "inputNode", schema(plain)),
            Case::switch("s", "first", &["a > 0", ""]),
            Case::node("x", "outputNode", json!({})),
            Case::node("y", "outputNode", schema(missing)),
        ],
        "edges": [Case::edge("i", "s", None), Case::edge("s", "x", Some(0)), Case::edge("s", "y", Some(1))]});
    let rows = [json!({"a": 1}), json!({"a": 0})];
    Case::agrees(graph.clone(), &rows).await;
    let program = Case::prepare(graph).await;
    let mut session = program.session();
    session.run(&rows[..], Default::default()).await;
    let error = session.result(1).unwrap_err().to_string();
    assert!(error.contains("unknown dictionary 'missing'"), "{error}");
}

#[tokio::test]
async fn a_failing_cell_yields_to_one_that_rules_the_case_out() {
    let rule = |i: usize| json!({"_id": format!("r{i}"), "s": "number($) > 5", "k": format!("'k{i}'"), "v": i.to_string()});
    for (size, guard) in [(9, false), (9, true), (2, false), (2, true)] {
        let mut rules: Vec<_> = (0..size).map(rule).collect();
        if guard {
            rules[0]["k"] = json!("contains($, 'zz')")
        }
        rules.push(json!({"_id": "last", "s": "", "k": "'q'", "v": "77"}));
        let table = Case::order(
            "decisionTable",
            json!({
                "hitPolicy": "first",
                "inputs": [{"id": "s", "field": "order.s"}, {"id": "k", "field": "order.k"}],
                "outputs": [{"id": "v", "field": "order.v"}],
                "rules": rules,
            }),
        );
        let program = Case::prepare(table).await;
        let rows = ["q", "k1", "none"].map(|k| json!({"order": {"s": "-", "k": k}}));
        for trace in [false, true] {
            let options = EvaluationOptions {
                trace,
                ..Default::default()
            };
            let mut session = program.session();
            session.run(&rows[..], options).await;
            assert_eq!(json!(session.result(0).unwrap())["order"]["v"], 77);
            let error = session.result(1).unwrap_err().to_string();
            assert!(error.contains("number($) > 5"), "{error}");
            assert_eq!(json!(session.result(2).unwrap())["order"]["v"], Value::Null);
        }
    }
}

#[tokio::test]
async fn conditions_not_drawn_are_not_reported_as_met() {
    let arm = |test: &str| json!({"id": test, "condition": test, "value": "1"});
    let arms = [arm("order.s == 'x'"), arm("rand(100) < 0"), arm("")];
    let policy = Case::order("match", json!({"key": "order.v", "arms": arms}));
    let program = Case::prepare(policy).await;
    let rows = [json!({"order": {"s": "x"}})];
    let mut session = program.session();
    let options = EvaluationOptions {
        trace: true,
        ..Default::default()
    };
    session.run(&rows[..], options).await;
    let trace = session.trace(0).unwrap().document(false);
    assert_eq!(trace["executions"][0]["arms"], json!([true, false, true]));
}

#[tokio::test]
async fn one_request_sees_one_version_of_a_late_child() {
    let input = Case::node("i", "inputNode", json!({}));
    let version = Arc::new(AtomicUsize::new(0));
    let next = version.clone();
    let child = input.clone();
    let loader = ClosureLoader::new(move |key: String| {
        let found = match next.load(Ordering::Relaxed) {
            0 => Err(LoaderError::NotFound(key).into()),
            _ => {
                let v = next.fetch_add(1, Ordering::Relaxed).to_string();
                let graph = json!({"nodes": [child, Case::expression("v", &v)], "edges": [Case::edge("i", "v", None)]});
                Ok(Arc::new(serde_json::from_value(graph).unwrap()))
            }
        };
        async move { found }
    });
    let call =
        json!({"key": "late", "executionMode": "loop", "inputField": "xs", "outputPath": "ys"});
    let main = json!({
        "nodes": [input, Case::node("c", "decisionNode", call)], "edges": [Case::edge("i", "c", None)]});
    let DecisionContent::Graph(main) = serde_json::from_value(main).unwrap() else {
        panic!("graph")
    };
    let decision = Decision::from(main).with_loader(Arc::new(loader));
    let program = decision.prepare().await.unwrap();
    version.store(1, Ordering::Relaxed);
    let rows = [json!({"xs": [{}, {}, {}]}), json!({"xs": [{}, {}]})];
    let mut session = program.session();
    session.run(&rows[..], Default::default()).await;
    let results = [0, 1].map(|i| json!(session.result(i).unwrap())["ys"].clone());
    assert_eq!(
        results,
        [
            json!([{"v": 1}, {"v": 1}, {"v": 1}]),
            json!([{"v": 2}, {"v": 2}])
        ]
    );
}
