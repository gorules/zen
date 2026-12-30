use serde_json::{json, Value};
use std::{
    collections::HashSet,
    future::Future,
    pin::Pin,
    rc::Rc,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};
use zen_engine::{
    loader::MemoryLoader,
    model::DecisionContent,
    nodes::{custom, NodeResponse, NodeResult},
    DecisionEngine, EvaluationOptions, Variable,
};

#[path = "../../types/tests/support/shown.rs"]
mod shown;
use shown::shown;

#[derive(Debug, Default)]
struct Echo {
    objects: AtomicUsize,
    write: Option<&'static str>,
}
impl Echo {
    fn count(v: &Variable, seen: &mut HashSet<usize>) {
        match v {
            Variable::Array(a) if seen.insert(Rc::as_ptr(a) as *const () as usize) => {
                a.borrow().iter().for_each(|v| Self::count(v, seen))
            }
            Variable::Object(o) if seen.insert(Rc::as_ptr(o) as *const () as usize) => {
                o.borrow().iter().for_each(|(_, v)| Self::count(v, seen))
            }
            _ => {}
        }
    }
}
impl custom::CustomNodeAdapter for Echo {
    fn handle(
        &self,
        request: custom::CustomNodeRequest,
    ) -> Pin<Box<dyn Future<Output = NodeResult> + '_>> {
        let mut seen = HashSet::new();
        Self::count(&request.input, &mut seen);
        self.objects.fetch_max(seen.len(), Ordering::Relaxed);
        if let Some(path) = self.write {
            request.input.dot_insert(path, Variable::from(json!(99)));
        }
        Box::pin(async move {
            Ok(NodeResponse {
                output: request.input,
                trace_data: None,
            })
        })
    }
}

struct Case {
    engine: DecisionEngine,
}
impl Case {
    fn new(document: Value) -> Self {
        let loader = MemoryLoader::default();
        let document: DecisionContent = serde_json::from_value(document).unwrap();
        loader.add("main", document);
        let engine = DecisionEngine::default().with_loader(Arc::new(loader));
        Self { engine }
    }
    fn node(id: &str, kind: &str, content: Value) -> Value {
        json!({"id": id, "name": id, "type": kind, "content": content})
    }
    fn chain(nodes: Vec<Value>) -> Value {
        let mut all = vec![Self::node("i", "inputNode", json!({}))];
        all.extend(nodes);
        all.push(Self::node("o", "outputNode", json!({})));
        let edges = all.windows(2).enumerate().map(
            |(i, n)| json!({"id": i.to_string(), "sourceId": n[0]["id"], "targetId": n[1]["id"]}),
        );
        let edges: Vec<_> = edges.collect();
        json!({"nodes": all, "edges": edges})
    }
    fn custom(id: &str) -> Value {
        Self::node(id, "customNode", json!({"kind": "echo", "config": {}}))
    }
    fn each(items: &str, expressions: &[(&str, &str)]) -> Value {
        let expressions = expressions.iter();
        let expressions: Vec<_> = expressions
            .map(|(k, v)| json!({"id": k, "key": k, "value": v}))
            .collect();
        json!({"executionMode": "loop", "inputField": items, "outputPath": "r", "expressions": expressions})
    }
    fn table(extra: Value, rules: &[(&str, &str)]) -> Value {
        let rules = rules.iter().enumerate();
        let rules: Vec<_> = rules
            .map(|(i, (a, k))| json!({"_id": i.to_string(), "a": a, "k": k}))
            .collect();
        let mut content = json!({"hitPolicy": "first", "outputPath": "r", "rules": rules,
            "inputs": [{"id": "a", "name": "a"}], "outputs": [{"id": "k", "name": "k", "field": "k"}]});
        for (k, v) in extra.as_object().unwrap() {
            content[k] = v.clone()
        }
        Self::chain(vec![Self::node("t", "decisionTableNode", content)])
    }
    fn policy(models: &[(&str, Value)], blocks: &[(&str, &str)]) -> Value {
        let models = models.iter().map(|(name, properties)| {
            json!({"id": name, "type": "dataModel", "props": {"data": {"name": name, "scope": "entity", "properties": properties}}})
        });
        let blocks = blocks.iter().map(
            |(k, v)| json!({"id": k, "type": "expression", "props": {"data": {"key": k, "value": v}}}),
        );
        json!({"blocks": models.chain(blocks).collect::<Vec<_>>()})
    }
    fn companies(blocks: &[(&str, &str)]) -> Value {
        let number = json!([{"id": "v", "name": "rev", "type": "number"}]);
        let list = json!([{"id": "l", "name": "companies", "type": "relationship", "target": "company", "optional": false, "array": true}]);
        Self::policy(&[("customer", list), ("company", number)], blocks)
    }
    /// Rows alone and together, plain and traced.
    async fn answers(&self, rows: &[Value], expected: &[Value]) {
        let program = self.engine.prepare("main", &[]).await.unwrap();
        for trace in [false, true] {
            let options = || EvaluationOptions {
                trace,
                ..Default::default()
            };
            let mut batch = program.session();
            batch.run(rows, options()).await;
            for (i, expected) in expected.iter().enumerate() {
                let mut single = program.session();
                single.run(&rows[i..=i], options()).await;
                assert_eq!(shown(&batch.result(i).unwrap()), *expected, "batch {trace}");
                assert_eq!(
                    shown(&single.result(0).unwrap()),
                    *expected,
                    "single {trace}"
                );
                if trace {
                    batch.trace(i).unwrap().document(true);
                }
            }
        }
    }
    async fn as_v1(&self, rows: &[Value], expected: &[Value]) {
        for (row, expected) in rows.iter().zip(expected) {
            let v1 = self.engine.evaluate("main", row.into()).await;
            let v1 = v1.unwrap_or_else(|e| panic!("{e:?}"));
            assert_eq!(shown(&v1.result), *expected, "V1 {row}");
        }
        self.answers(rows, expected).await
    }
}

#[tokio::test]
async fn a_chain_of_custom_nodes_does_not_multiply_its_history() {
    for write in [None, Some("x.y"), Some("$nodes.i.x.y")] {
        let nodes: Vec<_> = (0..14).map(|i| Case::custom(&format!("n{i}"))).collect();
        let echo = Arc::new(Echo {
            write,
            ..Default::default()
        });
        let mut case = Case::new(Case::chain(nodes));
        case.engine = case.engine.with_adapter(echo.clone());
        let program = case.engine.prepare("main", &[]).await.unwrap();
        let rows = [json!({"x": {"y": 1}})];
        let options = EvaluationOptions {
            trace: true,
            ..Default::default()
        };
        let mut session = program.session();
        session.run(&rows[..], options).await;
        assert!(session.error(0).is_none());
        let objects = echo.objects.load(Ordering::Relaxed);
        assert!(objects < 100, "{write:?} {objects}");
        let trace = session.trace(0).unwrap().as_str();
        assert!(trace.len() < 2000 && !trace.contains("$nodes"), "{trace}");
    }
}

#[tokio::test]
async fn a_custom_node_shares_its_input_and_the_history() {
    let read = |id: &str, key: &str, value: &str| json!({"id": id, "key": key, "value": value});
    let first = [
        read("1", "x", "x"),
        read("2", "z", "[{h: $root}, 1.50]"),
        read("3", "n", "null"),
    ];
    let last = [
        read("1", "own", "$nodes.b.x.y"),
        read("2", "input", "$nodes.i.x.y"),
        read("3", "before", "[$nodes.a.x.y, $nodes.a.z[0].h.x.y]"),
        read("4", "other", "$nodes.b.z[1]"),
        read("5", "history", "[$nodes.b.$nodes, $nodes.b.z[0].h.$nodes]"),
        read("6", "keys", "len(keys($nodes.b))"),
    ];
    for path in ["x.y", "$nodes.i.x.y", "$nodes.a.x.y"] {
        let nodes = vec![
            Case::node("a", "expressionNode", json!({"expressions": first})),
            Case::custom("b"),
            Case::node("c", "expressionNode", json!({"expressions": last})),
        ];
        let mut case = Case::new(Case::chain(nodes));
        case.engine = case.engine.with_adapter(Arc::new(Echo {
            write: Some(path),
            ..Default::default()
        }));
        let rows = [json!({"x": {"y": 1}}), json!({"x": {"y": 2}})];
        let expected = [1, 2].map(|y| {
            let request = json!({"x": {"y": y}});
            let a = json!({"n": null, "x": {"y": 99}, "z": [{"h": {"$": request, "x": {"y": y}}}, 1.5]});
            let history = json!([{"a": a, "i": {"x": {"y": 99}}}, {"i": request}]);
            json!({"own": 99, "input": 99, "before": [99, y], "other": 1.5, "history": history, "keys": 4})
        });
        case.as_v1(&rows, &expected).await;
        assert_eq!(rows[0], json!({"x": {"y": 1}}));
    }
}

#[tokio::test]
async fn items_read_the_history_of_their_own_parent() {
    let fields = [
        ("n", "len($nodes.i.items)"),
        ("k", "$nodes.i.items[a].b"),
        ("j", "$nodes['i'].k"),
        ("w", "keys($nodes)"),
        ("m", "$nodes.missing"),
    ];
    let node = Case::node("e", "expressionNode", Case::each("items", &fields));
    let case = Case::new(Case::chain(vec![node]));
    let row = |k: usize| {
        let items: Vec<_> = (0..k).map(|a| json!({"a": a, "b": a * k})).collect();
        json!({"k": k, "items": items})
    };
    let expected = |k: usize| {
        let items = (0..k).map(|a| json!({"n": k, "k": a * k, "j": k, "w": ["i"], "m": null}));
        json!({"r": items.collect::<Vec<_>>()})
    };
    case.as_v1(&[2, 0, 3].map(row), &[2, 0, 3].map(expected))
        .await;
}

#[tokio::test]
async fn a_result_which_holds_itself_fails() {
    let rows = [json!({"customer": {"companies": [{"rev": 1}, {"rev": 7}]}})];
    let swap = "len(customer.companies) > 1 ? customer.companies[company.rev == 1 ? 1 : 0] : null";
    for value in ["company.customer", "customer.companies", swap] {
        let case = Case::new(Case::companies(&[("company.o", value)]));
        let program = case.engine.prepare("main", &[]).await.unwrap();
        for trace in [false, true] {
            let options = EvaluationOptions {
                trace,
                ..Default::default()
            };
            let mut session = program.session();
            session.run(&rows[..], options).await;
            assert!(session.result(0).is_err(), "{value}")
        }
    }
}

#[tokio::test]
async fn an_endless_record_midway_can_end_in_a_finite_result() {
    let fields = |id: &str, list: &[(&str, &str)]| {
        let list = list.iter().enumerate();
        let list = list.map(|(i, (k, v))| json!({"id": format!("{id}{i}"), "key": k, "value": v}));
        let content = json!({"passThrough": id == "a", "expressions": list.collect::<Vec<_>>()});
        Case::node(id, "expressionNode", content)
    };
    let nodes = vec![
        fields("a", &[("r", "x = o; x.y = {k: 1, o: o}; 0")]),
        fields("b", &[("back", "o.y.o.y.o.n"), ("k", "o.y.k")]),
    ];
    let case = Case::new(Case::chain(nodes));
    let rows = [json!({"o": {"n": 1}}), json!({"o": {"n": 2}})];
    let expected = [json!({"back": 1, "k": 1}), json!({"back": 2, "k": 1})];
    case.as_v1(&rows, &expected).await;
}

/// V1 has no end there and takes the process with it.
#[tokio::test]
async fn an_endless_record_fails_its_own_request_only() {
    let node = |id: &str, pass_through: bool, list: &[(&str, &str)]| {
        let list = list.iter();
        let list = list.map(|(k, v)| json!({"id": format!("{id}{k}"), "key": k, "value": v}));
        let list: Vec<_> = list.collect();
        let content = json!({"passThrough": pass_through, "expressions": list});
        Case::node(id, "expressionNode", content)
    };
    let endless = |name: &str| format!("x = {name}; x.y = c ? {name} : 1; 0");
    let (o, q) = (endless("o"), endless("q"));
    let first = node("a", true, &[("r", &o), ("s", &q)]);
    let call = json!({"passThrough": false, "key": "child"});
    let script = json!({"source": "export const handler = input => ({y: input.o})"});
    let nexts = [
        node("b", true, &[("o.n.y", "o")]),
        node("b", true, &[("n", "1")]),
        node("b", true, &[("o", "q")]),
        node("b", true, &[("o", "[o, q]"), ("z", "$.o")]),
        node("b", false, &[("n", "mergeDeep([o, q]).y")]),
        Case::node("b", "decisionNode", call),
        Case::node("b", "functionNode", script),
    ];
    let row = |c: bool| json!({"o": {"n": 1}, "q": {"n": 1}, "c": c});
    let rows = [row(false), row(true), row(false)];
    for next in nexts {
        let loader = MemoryLoader::default();
        let child = Case::chain(vec![node("k", false, &[("n", "o.n")])]);
        for (key, document) in [
            ("main", Case::chain(vec![first.clone(), next.clone()])),
            ("child", child),
        ] {
            let document: DecisionContent = serde_json::from_value(document).unwrap();
            loader.add(key, document)
        }
        let engine = DecisionEngine::default().with_loader(Arc::new(loader));
        let v1 = engine.evaluate("main", (&rows[0]).into()).await.unwrap();
        let program = engine.prepare("main", &[]).await.unwrap();
        for trace in [false, true] {
            let options = EvaluationOptions {
                trace,
                ..Default::default()
            };
            let mut batch = program.session();
            batch.run(&rows[..], options).await;
            for i in [0, 2] {
                let result = batch.result(i).unwrap();
                assert_eq!(shown(&result), shown(&v1.result), "{next}")
            }
            assert!(batch.result(1).is_err(), "{next}")
        }
    }
}

#[tokio::test]
async fn the_dollar_is_a_second_record_beside_the_result() {
    let list = [("a", "{k: 1}"), ("b", "x = $; x.a = 9; 0"), ("c", "$.a")];
    let list = list.map(|(k, v)| json!({"id": k, "key": k, "value": v}));
    let nodes = vec![Case::node(
        "e",
        "expressionNode",
        json!({"expressions": list}),
    )];
    let expected = json!({"a": {"k": 1}, "b": 0, "c": 9});
    Case::new(Case::chain(nodes))
        .as_v1(&[json!({})], &[expected])
        .await;
}

#[tokio::test]
async fn blocks_write_into_their_entities() {
    let owned = Case::companies(&[("company.z", "c = company; c.hit = 1; 2")]);
    let row = json!({"customer": {"companies": [{"rev": 1}, {"rev": 2}]}});
    let made = [1, 2].map(|rev| json!({"rev": rev, "hit": 1, "z": 2}));
    let expected = json!({"customer": {"companies": made}});
    Case::new(owned).as_v1(&[row], &[expected]).await;

    let number = json!({"id": "n", "name": "n", "type": "number", "optional": true});
    let link = |name: &str, target: &str, array: bool| json!({"id": name, "name": name, "type": "relationship", "target": target, "optional": false, "array": array});
    let turns = Case::policy(
        &[
            ("customer", json!([link("items", "item", true)])),
            ("item", json!([number])),
        ],
        &[("item.k", "map(customer.items, len(keys(#)))")],
    );
    let row = json!({"customer": {"items": [{"n": 1}, {"n": 2}, {"n": 3}]}});
    let made = [[1, 1, 1], [2, 1, 1], [2, 2, 1]];
    let made: Vec<_> = (1..)
        .zip(made)
        .map(|(n, k)| json!({"n": n, "k": k}))
        .collect();
    let expected = json!({"customer": {"items": made}});
    Case::new(turns).as_v1(&[row], &[expected]).await;

    let one = Case::policy(
        &[
            ("customer", json!([link("prof", "prof", false)])),
            ("prof", json!([number])),
        ],
        &[
            ("prof.k", "p = prof; p.m = 5; len(values(prof))"),
            ("total", "customer.prof.k + 1"),
        ],
    );
    let rows = [
        json!({"customer": {"prof": {"n": 1}}}),
        json!({"customer": {"prof": {"n": 1, "o": 1}}}),
    ];
    let expected = [
        json!({"customer": {"prof": {"n": 1, "m": 5, "k": 3}}, "total": 4}),
        json!({"customer": {"prof": {"n": 1, "o": 1, "m": 5, "k": 4}}, "total": 5}),
    ];
    Case::new(one).as_v1(&rows, &expected).await;
}

#[tokio::test]
async fn a_table_without_a_match_answers_null_beside_shared_records() {
    let number = json!([{"id": "n", "name": "n", "type": "number"}]);
    let mut policy = Case::policy(&[("customer", number)], &[("seen", "customer.a")]);
    let column = |id: &str| json!({"id": id, "name": id, "field": format!("customer.{id}")});
    let table = json!({
        "hitPolicy": "first",
        "inputs": [column("n")],
        "outputs": [column("a"), column("b")],
        "rules": [{"_id": "1", "n": "> 5", "a": "c = customer; c.m = 9; 1", "b": "2"}]
    });
    let table = json!({"id": "t", "type": "decisionTable", "props": {"data": table}});
    policy["blocks"].as_array_mut().unwrap().push(table);
    let rows = [json!({"customer": {"n": 1}}), json!({"customer": {"n": 7}})];
    let expected = [
        json!({"customer": {"n": 1, "a": null, "b": null}, "seen": null}),
        json!({"customer": {"n": 7, "m": 9, "a": 1, "b": 2}, "seen": 1}),
    ];
    Case::new(policy).as_v1(&rows, &expected).await;
}

#[tokio::test]
async fn items_write_to_their_parent() {
    let number = |name: &str| json!({"id": name, "name": name, "type": "number", "optional": true});
    let link = |array: bool| json!({"id": "l", "name": "companies", "type": "relationship", "target": "company", "optional": true, "array": array});
    let blocks = [
        ("company.customer.y", "company.rev"),
        ("company.customer.a.b", "company.rev"),
        ("company.r", "company.customer.n"),
        ("company.z", "company.customer.y ?? 0"),
        ("total", "customer.n"),
    ];
    let case = |array: bool| {
        let models = [
            ("customer", json!([number("n"), link(array)])),
            ("company", json!([number("rev")])),
        ];
        Case::new(Case::policy(&models, &blocks))
    };
    let made = |rev: usize, n: usize, z: usize| json!({"rev": rev, "r": n, "z": z});
    let own = json!({"rev": 5, "customer": {"n": 9}});
    let kept = json!({"rev": 5, "customer": {"n": 9, "y": 5, "a": {"b": 5}}, "r": 9, "z": 5});
    let rows = [
        json!({"customer": {"n": 3, "companies": [{"rev": 1}, {"rev": 7}]}}),
        json!({"customer": {"n": 4, "companies": []}}),
        json!({"customer": {"n": 5, "companies": [{"rev": 2}, own]}}),
        json!({"customer": {"n": 6, "companies": [own]}}),
    ];
    let expected = [
        json!({"customer": {"n": 3, "y": 7, "a": {"b": 7}, "companies": [made(1, 3, 7), made(7, 3, 7)]}, "total": 3}),
        json!({"customer": {"n": 4, "companies": []}, "total": 4}),
        json!({"customer": {"n": 5, "y": 2, "a": {"b": 2}, "companies": [made(2, 5, 2), kept]}, "total": 5}),
        json!({"customer": {"n": 6, "companies": [kept]}, "total": 6}),
    ];
    case(true).as_v1(&rows, &expected).await;
    let rows = [
        json!({"customer": {"n": 3, "companies": {"rev": 1}}}),
        json!({"customer": {"n": 4}}),
    ];
    let expected = [
        json!({"customer": {"n": 3, "y": 1, "a": {"b": 1}, "companies": made(1, 3, 1)}, "total": 3}),
        json!({"customer": {"n": 4}, "total": 4}),
    ];
    case(false).as_v1(&rows, &expected).await;
}

#[tokio::test]
async fn arms_with_one_id_give_the_value_of_the_first() {
    let arm =
        |condition: &str, value: &str| json!({"id": "a", "condition": condition, "value": value});
    let arms = [arm("customer.n > 5", "customer.x"), arm("", "customer.y")];
    let model = json!([{"id": "n", "name": "n", "type": "number"}]);
    let blocks = [("customer.x", "'X'"), ("customer.y", "'Y'")];
    let mut policy = Case::policy(&[("customer", model)], &blocks);
    let kind =
        json!({"id": "m", "type": "match", "props": {"data": {"key": "customer.m", "arms": arms}}});
    policy["blocks"].as_array_mut().unwrap().push(kind);
    let rows = [3, 9].map(|n| json!({"customer": {"n": n}}));
    let expected = [
        json!({"customer": {"n": 3, "x": "X", "m": "X"}}),
        json!({"customer": {"n": 9, "x": "X", "m": "X"}}),
    ];
    Case::new(policy).as_v1(&rows, &expected).await;
}

#[tokio::test]
async fn a_link_shows_what_is_computed_later() {
    let blocks = [
        ("customer.best", "customer.companies[0]"),
        ("company.d", "company.rev * 2"),
    ];
    let case = Case::new(Case::companies(&blocks));
    let rows = [1, 5].map(|rev| json!({"customer": {"companies": [{"rev": rev}, {"rev": 7}]}}));
    let expected = [1, 5].map(|rev| {
        let best = json!({"rev": rev, "d": rev * 2});
        json!({"customer": {"best": best, "companies": [best, {"rev": 7, "d": 14}]}})
    });
    case.as_v1(&rows, &expected).await;
}

#[tokio::test]
async fn nothing_is_computed_below_a_null() {
    let model = json!([{"id": "n", "name": "n", "type": "number", "optional": true}]);
    for (key, read) in [
        ("customer.c", "customer.c ?? 0"),
        ("customer.a.b", "customer.a.b ?? 0"),
    ] {
        let policy = Case::policy(&[("customer", model.clone())], &[(key, "1"), ("g", read)]);
        let made = |mut customer: Value| {
            match key {
                "customer.c" => customer["c"] = 1.into(),
                _ => customer["a"] = json!({"b": 1}),
            }
            json!({"customer": customer, "g": 1})
        };
        let rows = [
            json!({"customer": null}),
            json!({"customer": {"n": 1}}),
            json!({}),
        ];
        let expected = [
            json!({"customer": null, "g": 0}),
            made(json!({"n": 1})),
            made(json!({})),
        ];
        Case::new(policy).as_v1(&rows, &expected).await;
    }
}

#[tokio::test]
async fn statements_with_one_id_share_their_edges() {
    let set = |id: &str| {
        Case::node(
            id,
            "expressionNode",
            json!({"expressions": [{"id": id, "key": id, "value": "a"}]}),
        )
    };
    for hit in ["first", "collect"] {
        let statements = json!([{"id": "h", "condition": "a > 5"}, {"id": "g", "condition": "a > 3"},
            {"id": "h", "condition": "a > 1"}]);
        let nodes = json!([
            Case::node("i", "inputNode", json!({})),
            Case::node(
                "s",
                "switchNode",
                json!({"hitPolicy": hit, "statements": statements})
            ),
            set("x"),
            set("y"),
        ]);
        let edges = json!([{"id": "0", "sourceId": "i", "targetId": "s"},
            {"id": "1", "sourceId": "s", "targetId": "x", "sourceHandle": "h"},
            {"id": "2", "sourceId": "s", "targetId": "y", "sourceHandle": "g"},
            {"id": "3", "sourceId": "s", "targetId": "y", "sourceHandle": "none"}]);
        let case = Case::new(json!({"nodes": nodes, "edges": edges}));
        let rows = [6, 4, 2, 0].map(|a| json!({"a": a}));
        let expected = match hit {
            "first" => [json!({"x": 6}), json!({"y": 4}), json!({"x": 2}), json!({})],
            _ => [
                json!({"x": 6, "y": 6}),
                json!({"x": 4, "y": 4}),
                json!({"x": 2}),
                json!({}),
            ],
        };
        case.as_v1(&rows, &expected).await;
    }
}

#[tokio::test]
async fn an_unset_dollar_is_a_name_of_the_input() {
    let each = json!({"executionMode": "loop", "inputField": "items"});
    let case = Case::new(Case::table(each, &[("", "$")]));
    let rows = [
        json!({"items": [1, 2]}),
        json!({"items": [{"a": 1}, 2]}),
        json!({"items": [{"$": 3}, null]}),
    ];
    let expected = [
        json!({"r": [null, null]}),
        json!({"r": [{"k": null}, null]}),
        json!({"r": [{"k": 3}, {"k": null}]}),
    ];
    case.as_v1(&rows, &expected).await;
    let case = Case::new(Case::table(json!({}), &[("", "$")]));
    let rows = [json!({"$": 7}), json!({"a": 1})];
    case.as_v1(&rows, &[json!({"r": {"k": 7}}), json!({"r": {"k": null}})])
        .await;
}

#[tokio::test]
async fn a_number_has_no_more_digits_than_it_can_hold() {
    let node = json!({"expressions": [{"id": "x", "key": "x", "value": "string(trunc(a, 100))"},
        {"id": "y", "key": "y", "value": "round(a, 100) == trunc(a, 29)"}]});
    let case = Case::new(Case::chain(vec![Case::node("e", "expressionNode", node)]));
    let rows = ["0.5", "0.0000000001", "-2.25"];
    let expected =
        rows.map(|a| json!({"x": format!("{a:0<w$}", w = a.find('.').unwrap() + 29), "y": true}));
    let rows = rows.map(|a| json!({"a": a.parse::<f64>().unwrap()}));
    case.answers(&rows, &expected).await;
}

#[tokio::test]
async fn a_policy_leaves_the_values_of_its_caller_alone() {
    let blocks = [
        ("company.v", "company.rev"),
        ("company.w", "x = company; x.rev = 5; x.rev"),
    ];
    let case = Case::new(Case::companies(&blocks));
    let program = case.engine.prepare("main", &[]).await.unwrap();
    let row = json!({"customer": {"companies": [{"rev": 1, "v": 1}, {"rev": 2}]}});
    let rows = [Variable::from(&row)];
    for _ in 0..2 {
        let mut session = program.session();
        session.run(&rows[..], Default::default()).await;
        let result = shown(&session.result(0).unwrap());
        let v1 = case.engine.evaluate("main", (&row).into()).await.unwrap();
        assert_eq!(result, shown(&v1.result));
        assert_eq!(json!(rows[0]), row)
    }
}

#[tokio::test]
async fn a_choice_for_the_items_of_a_list_needs_no_items() {
    let customer = json!([
        {"id": "l", "name": "companies", "type": "relationship", "target": "company", "optional": false, "array": true},
        {"id": "m", "name": "limit", "type": "number"}
    ]);
    let company = json!([{"id": "v", "name": "rev", "type": "number"}]);
    let models = [("customer", customer), ("company", company)];
    let mut policy = Case::policy(&models, &[("customer.rate", "2")]);
    let arms = json!([
        {"id": "big", "condition": "company.rev > customer.limit", "value": "customer.rate"},
        {"id": "small", "condition": "", "value": "0"}
    ]);
    let choice = json!({"id": "m", "type": "match", "props": {"data": {"key": "company.fee", "arms": arms}}});
    policy["blocks"].as_array_mut().unwrap().push(choice);
    let empty = json!({"customer": {"companies": [], "limit": 1}});
    let rejected = json!({"customer": {"companies": [{"rev": 1}]}});
    let rows = [empty.clone(), rejected, empty.clone()];
    let case = Case::new(policy);
    case.as_v1(&rows[..1], &[empty.clone()]).await;
    case.answers(&rows, &[empty]).await;
}

#[tokio::test]
async fn a_later_loop_knows_no_more_of_its_items_than_the_first() {
    let each = json!({
        "executionMode": "loop", "inputField": "items", "outputPath": "items",
        "passThrough": true
    });
    let table = |id: &str| {
        let table = Case::table(each.clone(), &[("", "[v]")]);
        Case::node(
            id,
            "decisionTableNode",
            table["nodes"][1]["content"].clone(),
        )
    };
    let case = Case::new(Case::chain(vec![table("a"), table("b")]));
    let rows = [json!({"items": [[{"v": 5}], {"v": 0}]})];
    let expected = [json!({"items": [[{"v": 5}], {"v": 0, "k": [0]}]})];
    case.as_v1(&rows, &expected).await;
}

#[tokio::test]
async fn a_chain_over_an_input_without_fields_finds_what_its_nodes_add() {
    let table = json!({"outputPath": null, "passThrough": true});
    let table = Case::table(table, &[("a == 1", "7"), ("a == null", "8")]);
    let fields = json!([{"id": "p", "key": "p", "value": "k ?? 0"}]);
    let fields = json!({"expressions": fields, "passThrough": true});
    let case = Case::new(Case::chain(vec![
        table["nodes"][1].clone(),
        Case::node("e", "expressionNode", fields.clone()),
        Case::node("f", "expressionNode", fields),
    ]));
    let rows = [json!({"a": 1}), json!({"a": 2}), json!(null), json!(5)];
    let found = json!({"k": 8, "p": 8});
    let expected = [json!({"a": 1, "k": 7, "p": 7}), json!({"a": 2, "p": 0})];
    let expected = [&expected[..], &[found.clone(), found]].concat();
    case.as_v1(&rows, &expected).await;
}

#[tokio::test]
async fn history_lists_names_and_results_in_the_same_order() {
    let fields = |list: Value| Case::node("n", "expressionNode", json!({ "expressions": list }));
    let first = json!([{"id": "x", "key": "x", "value": "p + 1"}]);
    let read = json!([{"id": "k", "key": "k", "value": "keys($nodes)"},
        {"id": "v", "key": "v", "value": "values($nodes)"}]);
    let mut nodes = vec![fields(first), fields(read)];
    nodes[1]["id"] = json!("m");
    nodes[1]["name"] = json!("m");
    let expected = json!({"k": ["i", "n"], "v": [{"p": 1}, {"x": 2}]});
    let case = Case::new(Case::chain(nodes));
    case.answers(&[json!({"p": 1})], &[expected]).await;
}
