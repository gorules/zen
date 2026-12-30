use serde_json::{json, Value};
use std::sync::Arc;
use zen_engine::{
    compiled::{Column, Columns, Version, View},
    loader::MemoryLoader,
    model::{DecisionContent, GraphContent},
    Decision, DecisionEngine, EvaluationOptions, Variable,
};
use zen_expression::lane::rows::ByRow;

#[path = "support/envelope.rs"]
mod envelope;
#[path = "../../types/tests/support/shown.rs"]
mod shown;
use shown::shown;

fn graph(kind: &str, content: Value) -> GraphContent {
    serde_json::from_value(json!({"nodes":[{"id":"input","name":"input","type":"inputNode"},{"id":"calc","name":"calc","type":kind,"content":content},{"id":"output","name":"output","type":"outputNode"}],"edges":[{"id":"a","sourceId":"input","targetId":"calc"},{"id":"b","sourceId":"calc","targetId":"output"}]})).unwrap()
}
fn expression(value: &str) -> GraphContent {
    graph(
        "expressionNode",
        json!({"expressions":[{"id":"x","key":"cost","value":value}]}),
    )
}
fn traced() -> EvaluationOptions {
    EvaluationOptions {
        trace: true,
        ..Default::default()
    }
}
#[tokio::test]
async fn lane_columns_and_repeated_rows() {
    let decision = Decision::from(expression("price * count"));
    let plan = decision.prepare().await.unwrap();
    let data = Columns::new(3)
        .with("price", Column::I64(&[2, 3, 4]))
        .with("count", Column::I64(&[4, 5, 6]));
    let mut run = plan.session();
    run.run(&data, Default::default()).await;
    assert!(matches!(run.column("cost"), Some(Column::I64([8, 15, 24]))));
    run.run(View::from(&data).select(&[2, 0, 2]), traced())
        .await;
    for (i, cost) in [24, 8, 24].into_iter().enumerate() {
        assert_eq!(Value::from(run.result(i).unwrap()), json!({"cost":cost}));
        assert_eq!(
            run.trace(i).unwrap().document(false)["nodes"][1]["results"]["cost"],
            cost
        );
    }
}
#[tokio::test]
async fn graph_matches_v1_and_keeps_faults_local() {
    let data = vec![
        json!({"v":2}),
        json!({"v":false}),
        json!({"v":1.25}),
        json!({}),
    ];
    let decision = Decision::from(graph(
        "expressionNode",
        json!({"expressions":[{"id":"a","key":"x","value":"v+1"},{"id":"b","key":"y","value":"$.x*2"}]}),
    ));
    let plan = decision.prepare().await.unwrap();
    let mut run = plan.session();
    for opts in [traced(), EvaluationOptions::default()] {
        run.run(&data, opts).await;
        for (i, v) in data.iter().enumerate() {
            let expected = decision
                .evaluate(v.into())
                .await
                .map(|r| Value::from(r.result))
                .map_err(|e| e.to_string());
            let actual = run.result(i).map(Value::from).map_err(|e| e.to_string());
            assert_eq!(actual, expected);
        }
    }
    let response = decision
        .with_version(Version::V2)
        .evaluate_with_opts(data[0].clone().into(), traced())
        .await
        .unwrap();
    assert_eq!(json!(response)["trace"]["version"], 2)
}
#[tokio::test]
async fn flattened_calls_and_reuse() {
    let loader = Arc::new(MemoryLoader::default());
    loader.add("child", expression("price * 2"));
    loader.add(
        "main",
        graph(
            "decisionNode",
            json!({"key":"child","executionMode":"loop","inputField":"items","outputPath":"lines"}),
        ),
    );
    let engine = DecisionEngine::default().with_loader(loader);
    let p = engine.prepare("main", &[]).await.unwrap();
    let data = vec![
        json!({"items":[{"price":3},{"price":4}]}),
        json!({"items":[]}),
        json!({"items":[{"price":5}]}),
    ];
    let mut run = p.session();
    run.enable_diagnostics(true);
    for trace in [false, true] {
        run.run(
            &data,
            EvaluationOptions {
                trace,
                ..Default::default()
            },
        )
        .await;
        for (i, input) in data.iter().enumerate() {
            let v1 = engine.evaluate("main", input.into()).await.unwrap().result;
            assert_eq!(json!(run.result(i).unwrap()), json!(v1))
        }
        assert_eq!(run.diagnostics().unwrap().widths(), [3]);
    }
}
#[tokio::test]
async fn policy_import_and_goals() {
    let loader = Arc::new(MemoryLoader::default());
    for (name, doc) in [
        (
            "base",
            json!({"blocks":[{"id":"model","type":"dataModel","props":{"data":{"name":"person","properties":[{"id":"p","name":"age","type":"number"}]}}},{"id":"first","type":"expression","props":{"data":{"key":"person.next","value":"person.age + 1"}}}]}),
        ),
        (
            "main",
            json!({"imports":["base"],"blocks":[{"id":"second","type":"expression","props":{"data":{"key":"person.adult","value":"person.next >= 18"}}}]}),
        ),
    ] {
        loader.add(
            name,
            serde_json::from_value::<DecisionContent>(doc).unwrap(),
        );
    }
    let engine = DecisionEngine::default().with_loader(loader);
    let plan = engine
        .prepare("main", &["person.adult".into()])
        .await
        .unwrap();
    let data = vec![
        json!({"person":{"age":12}}),
        json!({"person":{"age":17}}),
        json!({"person":{}}),
    ];
    let mut run = plan.session();
    run.run(&data, traced()).await;
    for (i, v) in data.iter().enumerate() {
        let v1 = engine.evaluate("main", Variable::from(v)).await;
        assert_eq!(
            v1.map(|v| json!(v.result)).map_err(|e| e.to_string()),
            run.result(i).map(|v| json!(v)).map_err(|e| e.to_string())
        )
    }
    assert_eq!(
        run.trace(0).unwrap().document(false)["executions"][0]["policy"],
        "base"
    );
}

#[test]
fn checked_envelope() {
    let mut doc =
        json!({"version":2,"kind":"graph","nodes":[{"id":"x","output":{"$redacted":true}}]});
    assert!(envelope::validate(&doc).is_err());
    doc["requires"] = json!(["redacted"]);
    envelope::validate(&doc).unwrap();
    doc["nodes"][0]["output"]["extra"] = json!("x");
    assert!(envelope::validate(&doc).is_err());
}

fn chain(nodes: Vec<Value>, edges: &[(&str, &str, Option<&str>)]) -> Decision {
    let edges: Vec<_> = edges
        .iter()
        .enumerate()
        .map(
            |(i, (s, t, h))| json!({"id":i.to_string(),"sourceId":s,"targetId":t,"sourceHandle":h}),
        )
        .collect();
    Decision::from(
        serde_json::from_value::<GraphContent>(json!({"nodes":nodes,"edges":edges})).unwrap(),
    )
}
fn calc(id: &str, expression: &str) -> Value {
    json!({"id":id,"name":id,"type":"expressionNode","content":{"expressions":[{"id":id,"key":"cost","value":expression}]}})
}
fn input_node() -> Value {
    json!({"id":"i","name":"input","type":"inputNode"})
}
fn output_node() -> Value {
    json!({"id":"o","name":"output","type":"outputNode"})
}

#[tokio::test]
async fn rejoin_keeps_columns() {
    let route = json!({"id":"s","name":"s","type":"switchNode","content":{"hitPolicy":"first","statements":[{"id":"yes","condition":"price>2"},{"id":"no","condition":""}]}});
    let d = chain(
        vec![
            input_node(),
            route,
            calc("a", "price+1"),
            calc("b", "price*2"),
            calc("after", "cost+3"),
            output_node(),
        ],
        &[
            ("i", "s", None),
            ("s", "a", Some("yes")),
            ("s", "b", Some("no")),
            ("a", "after", None),
            ("b", "after", None),
            ("after", "o", None),
        ],
    );
    let plan = d.prepare().await.unwrap();
    let data = Columns::new(4).with("price", Column::I64(&[1, 2, 3, 4]));
    let mut run = plan.session();
    run.enable_diagnostics(true);
    run.run(&data, Default::default()).await;
    let m = run.diagnostics().unwrap();
    assert_eq!(m.widths(), [2, 2, 4]);
    assert_eq!(m.lookups, 4);
    assert_eq!(m.records, 0);
    for (i, n) in [5, 7, 7, 8].iter().enumerate() {
        assert_eq!(json!(run.result(i).unwrap()), json!({"cost":n}))
    }
}

#[tokio::test]
async fn list_domains_and_outer_history() {
    let mut a = calc("a", "price * 2");
    let mut b = calc("b", "cost + $nodes.input.fee");
    for node in [&mut a, &mut b] {
        node["content"]["executionMode"] = json!("loop");
        node["content"]["inputField"] = json!("items");
        node["content"]["outputPath"] = json!("items");
    }
    let d = chain(
        vec![input_node(), a, b, output_node()],
        &[("i", "a", None), ("a", "b", None), ("b", "o", None)],
    );
    let plan = d.prepare().await.unwrap();
    let items = Columns::new(3).with("price", Column::I64(&[3, 5, 7]));
    let children = Column::Struct(&items);
    let data = Columns::new(3)
        .with("items", Column::List(&[0, 2, 2, 3], &children))
        .with("fee", Column::I64(&[10, 20, 30]));
    let mut run = plan.session();
    run.enable_diagnostics(true);
    run.run(&data, Default::default()).await;
    let m = run.diagnostics().unwrap();
    assert_eq!(m.widths(), [3, 3]);
    assert_eq!((m.records, m.histories), (0, 0));
    for (i, list) in [
        json!([{"cost":16},{"cost":20}]),
        json!([]),
        json!([{"cost":44}]),
    ]
    .iter()
    .enumerate()
    {
        assert_eq!(json!(run.result(i).unwrap()), json!({"items":list}))
    }
}

#[tokio::test]
async fn history_is_demanded_by_paths() {
    for (source, result) in [
        ("$nodes.input.price + 1", json!(4)),
        ("'$nodes'", json!("$nodes")),
    ] {
        let plan = Decision::from(expression(source)).prepare().await.unwrap();
        let value = json!({"price":3});
        let mut run = plan.session();
        run.enable_diagnostics(true);
        run.run(&value, Default::default()).await;
        assert_eq!(json!(run.result(0).unwrap())["cost"], result);
        assert_eq!(run.diagnostics().unwrap().histories, 0)
    }
}
#[tokio::test]
async fn ordered_writes_scale_linearly() {
    for n in [512, 1024] {
        let plan = Decision::from(expression("rand(100) + price"))
            .prepare()
            .await
            .unwrap();
        let price = vec![3; n];
        let data = Columns::new(n).with("price", Column::I64(&price));
        let mut run = plan.session();
        run.enable_diagnostics(true);
        run.run(&data, Default::default()).await;
        assert!(run.result(n - 1).is_ok());
        let stats = run.diagnostics().unwrap();
        assert_eq!(stats.widths().iter().sum::<usize>(), n);
    }
}
#[tokio::test]
async fn shares_code_without_reusing_draws_or_local_versions() {
    let plan=Decision::from(graph("expressionNode",json!({"expressions":[
        {"id":"a","key":"a","value":"rand(100)"},{"id":"b","key":"b","value":"rand(100)"},
        {"id":"c","key":"c","value":"1"},{"id":"d","key":"c","value":"$.c+1"},{"id":"e","key":"c","value":"$.c+1"}
    ]}))).prepare().await.unwrap();
    assert_eq!((plan.expression_sites(), plan.unique_expressions()), (5, 3));
    let rows = vec![json!({}); 512];
    let mut run = plan.session();
    run.enable_diagnostics(true);
    run.run(&rows, Default::default()).await;
    let stats = run.diagnostics().unwrap();
    let (draws, pure) = stats.submissions.split_at(2);
    assert_eq!(stats.widths(), [512; 5]);
    assert_eq!(draws[0].id, draws[1].id);
    assert_eq!(pure[1].id, pure[2].id);
    assert_eq!(json!(run.result(511).unwrap())["c"], 3);
}

#[tokio::test]
async fn stable_table_tests_reuse_only_evaluated_rows() {
    let plan=Decision::from(graph("decisionTableNode",json!({"inputs":[{"id":"x"}],"outputs":[{"id":"v","field":"v"}],"hitPolicy":"first","rules":[
        {"_id":"a","x":"x + 0 > 0","v":"1 +"},
        {"_id":"b","x":"x + 0 > 0","v":"42"},
        {"_id":"c","x":"","v":"0"}
    ]}))).prepare().await.unwrap();
    let rows = [json!({"x":-1}), json!({"x":1})];
    let mut run = plan.session();
    run.enable_diagnostics(true);
    run.run(&rows[..], traced()).await;
    assert_eq!(plan.expression_sites(), 5);
    assert_eq!(plan.unique_expressions(), 4);
    assert_eq!(json!(run.result(1).unwrap()), json!({"v":42}));
    assert_eq!(json!(run.result(0).unwrap()), json!({"v":0}));
}

#[tokio::test]
async fn sibling_predecessor_reached_through_a_join() {
    let switch = json!({"id":"route","name":"route","type":"switchNode","content":{"hitPolicy":"collect","statements":[{"id":"one","condition":"left"},{"id":"two","condition":"right"}]}});
    let d = chain(
        vec![
            input_node(),
            switch,
            calc("x", "price"),
            calc("y", "price"),
            calc("join", "cost+1"),
            output_node(),
        ],
        &[
            ("i", "route", None),
            ("route", "x", Some("one")),
            ("x", "o", None),
            ("route", "y", Some("two")),
            ("y", "join", None),
            ("join", "o", None),
            ("x", "join", None),
        ],
    );
    let plan = d.prepare().await.unwrap();
    let rows = vec![
        json!({"left":true,"right":false,"price":1}),
        json!({"left":false,"right":true,"price":2}),
        json!({"left":true,"right":true,"price":3}),
    ];
    let mut run = plan.session();
    run.run(&rows, Default::default()).await;
    for (i, row) in rows.iter().enumerate() {
        let expected = d.evaluate(row.into()).await.unwrap();
        assert_eq!(json!(run.result(i).unwrap()), json!(expected.result));
    }
}

fn dispatch_table(rules: Vec<Value>, mode: &str) -> Decision {
    Decision::from(graph(
        "decisionTableNode",
        json!({"inputs":[{"id":"i","field":"x"}],"outputs":[{"id":"v","field":"v"}],"hitPolicy":mode,"rules":rules}),
    ))
}
#[tokio::test]
async fn dispatch_overlaps_residuals_null_and_rejected_outputs() {
    for mode in ["first", "collect"] {
        let mut rules = (0..12)
            .map(|i| json!({"_id":i.to_string(),"i":format!("{i}.0"),"v":i.to_string()}))
            .collect::<Vec<_>>();
        rules.insert(1, json!({"_id":"bad","i":"2","v":"1 +"}));
        rules.insert(3, json!({"_id":"positive","i":"> 2","v":"x + 100"}));
        rules.push(json!({"_id":"again","i":"2","v":"22"}));
        rules.push(json!({"_id":"nil","i":"null","v":"-1"}));
        rules.push(json!({"_id":"other","i":"","v":"-2"}));
        let decision = dispatch_table(rules, mode);
        let plan = decision.prepare().await.unwrap();
        let data = [
            json!({"x":4}),
            json!({"x":2}),
            json!({}),
            json!({"x":null}),
            json!({"x":true}),
            json!({"x":1.5}),
        ];
        let ids = [2, 1, 1, 0, 4, 3, 5];
        let mut run = plan.session();
        for options in [traced(), Default::default()] {
            run.enable_diagnostics(true);
            run.run(View::from(&data[..]).select(&ids), options).await;
            assert_eq!(run.diagnostics().unwrap().lookups, 4);
            for (row, &index) in ids.iter().enumerate() {
                let expected = decision.evaluate((&data[index]).into()).await.unwrap();
                assert_eq!(
                    json!(run.result(row).unwrap()),
                    json!(expected.result),
                    "{mode} {row}"
                );
            }
        }
    }
}
#[tokio::test]
async fn dispatch_reuses_dictionary_entries_and_preserves_misses() {
    let decision = dispatch_table(
        (0..12)
            .map(|i| json!({"_id":i.to_string(),"i":format!("'k{i}'"),"v":i.to_string()}))
            .collect(),
        "first",
    );
    let plan = decision.prepare().await.unwrap();
    let keys = Column::Text(&["k7", "miss", "k0"]);
    let data = Columns::new(6).with("x", Column::Dictionary(&[0, 1, 0, 1, 2, 0], &keys));
    let mut run = plan.session();
    run.enable_diagnostics(true);
    run.run(&data, Default::default()).await;
    assert_eq!(run.diagnostics().unwrap().lookups, 6);
    for (i, v) in [
        json!({"v":7}),
        json!({}),
        json!({"v":7}),
        json!({}),
        json!({"v":0}),
        json!({"v":7}),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(json!(run.result(i).unwrap()), v)
    }
}
#[tokio::test]
async fn typed_member_domain_keeps_empty_parents() {
    let loader = Arc::new(MemoryLoader::default());
    loader.add("main",serde_json::from_value::<DecisionContent>(json!({"blocks":[{"id":"m","type":"dataModel","props":{"data":{"name":"customer","scope":"entity","properties":[{"id":"list","name":"companies","type":"relationship","target":"company","optional":false,"array":true}]}}},{"id":"c","type":"dataModel","props":{"data":{"name":"company","scope":"entity","properties":[{"id":"n","name":"revenue","type":"number","array":false,"optional":false}]}}},{"id":"b","type":"expression","props":{"data":{"key":"company.big","value":"company.revenue > 100"}}}]})).unwrap());
    let engine = DecisionEngine::default().with_loader(loader);
    let p = engine.prepare("main", &[]).await.unwrap();
    let items = Columns::new(3).with("revenue", Column::I64(&[99, 105, 1000]));
    let item = Column::Struct(&items);
    let customers = Columns::new(3).with("companies", Column::List(&[0, 2, 2, 3], &item));
    let input = Columns::new(3).with("customer", Column::Struct(&customers));
    let mut run = p.session();
    run.enable_diagnostics(true);
    run.run(&input, Default::default()).await;
    assert_eq!(
        json!(run.result(0).unwrap())["customer"]["companies"][1]["big"],
        true
    );
    assert_eq!(
        json!(run.result(1).unwrap())["customer"]["companies"],
        json!([])
    );
    assert_eq!(
        json!(run.result(2).unwrap())["customer"]["companies"][0]["big"],
        true
    );
    let d = run.diagnostics().unwrap();
    assert_eq!(d.records, 0, "{d:?}");
}

#[derive(Debug, Default)]
struct Calls(std::sync::Mutex<Vec<String>>);
impl zen_engine::nodes::custom::CustomNodeAdapter for Calls {
    fn handle(
        &self,
        req: zen_engine::nodes::custom::CustomNodeRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = zen_engine::nodes::NodeResult> + '_>>
    {
        Box::pin(async move {
            let value = json!(req.input)["cost"].as_i64().unwrap();
            self.0
                .lock()
                .unwrap()
                .push(format!("{}{value}", req.node.id));
            if value == 3 {
                return Err(zen_engine::nodes::NodeError {
                    node_id: req.node.id,
                    trace: None,
                    source: "stopped".into(),
                });
            }
            Ok(zen_engine::nodes::NodeResponse {
                output: req.input,
                trace_data: None,
            })
        })
    }
}
fn custom(id: &str) -> Value {
    json!({"id":id,"name":id,"type":"customNode","content":{"kind":"echo","config":{}}})
}
#[tokio::test]
async fn request_order_is_local_and_keeps_row_failures() {
    for two in [false, true] {
        let calls = Arc::new(Calls::default());
        let mut nodes = vec![input_node(), calc("x", "price+1"), custom("A")];
        if two {
            nodes.push(custom("B"))
        }
        nodes.extend([calc("y", "cost*2"), output_node()]);
        let edges = nodes
            .windows(2)
            .map(|w| {
                (
                    w[0]["id"].as_str().unwrap(),
                    w[1]["id"].as_str().unwrap(),
                    None,
                )
            })
            .collect::<Vec<_>>();
        let plan = chain(nodes.clone(), &edges)
            .with_adapter(calls.clone())
            .prepare()
            .await
            .unwrap();
        let data = Columns::new(4).with("price", Column::I64(&[0, 1, 2, 3]));
        let mut run = plan.session();
        run.enable_diagnostics(true);
        for opts in [traced(), Default::default()] {
            run.run(&data, opts).await;
            let log = std::mem::take(&mut *calls.0.lock().unwrap());
            assert_eq!(
                log,
                if two {
                    vec!["A1", "B1", "A2", "B2", "A3", "A4", "B4"]
                } else {
                    vec!["A1", "A2", "A3", "A4"]
                }
            );
            let d = run.diagnostics().unwrap();
            assert_eq!(d.widths(), [4, 3]);
            assert_eq!(d.records, 0);
            assert_eq!(json!(run.result(3).unwrap())["cost"], 8);
            assert!(run.result(2).unwrap_err().to_string().contains("stopped"));
            if opts.trace {
                assert_eq!(
                    run.trace(2).unwrap().document(false)["nodes"]
                        .as_array()
                        .unwrap()
                        .len(),
                    3
                )
            }
        }
    }
}
#[tokio::test]
async fn divergent_routes_preserve_order_through_the_merge() {
    let calls = Arc::new(Calls::default());
    let route = json!({"id":"s","name":"s","type":"switchNode","content":{"hitPolicy":"first","statements":[{"id":"pos","condition":"cost>0"},{"id":"skip","condition":""}]}});
    let plan = chain(
        vec![
            input_node(),
            calc("x", "price+1"),
            route,
            custom("A"),
            calc("skip", "cost"),
            custom("B"),
            calc("y", "cost*2"),
            output_node(),
        ],
        &[
            ("i", "x", None),
            ("x", "s", None),
            ("s", "A", Some("pos")),
            ("s", "skip", Some("skip")),
            ("A", "B", None),
            ("skip", "B", None),
            ("B", "y", None),
            ("y", "o", None),
        ],
    )
    .with_adapter(calls.clone())
    .prepare()
    .await
    .unwrap();
    let data = Columns::new(4).with("price", Column::I64(&[0, -1, 2, 3]));
    let mut run = plan.session();
    run.enable_diagnostics(true);
    run.run(&data, traced()).await;
    assert_eq!(
        *calls.0.lock().unwrap(),
        ["A1", "B1", "B0", "A3", "A4", "B4"]
    );
    assert_eq!(run.diagnostics().unwrap().widths().last(), Some(&3));
}
fn js(id: &str, source: &str) -> Value {
    json!({"id":id,"name":id,"type":"functionNode","content":{"source":source}})
}
#[tokio::test]
async fn js_state_is_scoped_to_the_request_across_calls_and_loop_items() {
    let source="export function handler(input) { globalThis.n=(globalThis.n||0)+1; return {cost:globalThis.n}; }";
    let loader = Arc::new(MemoryLoader::default());
    let nodes = vec![
        input_node(),
        js("one", source),
        js("two", source),
        output_node(),
    ];
    let leaf:GraphContent=serde_json::from_value(json!({"nodes":nodes,"edges":[{"id":"a","sourceId":"i","targetId":"one"},{"id":"b","sourceId":"one","targetId":"two"},{"id":"c","sourceId":"two","targetId":"o"}]})).unwrap();
    loader.add("leaf", leaf);
    loader.add(
        "main",
        graph(
            "decisionNode",
            json!({"key":"leaf","inputField":"items","executionMode":"loop","outputPath":"items"}),
        ),
    );
    let plan = DecisionEngine::default()
        .with_loader(loader)
        .prepare("main", &[])
        .await
        .unwrap();
    let rows = vec![
        json!({"items":[{},{}]}),
        json!({"items":[]}),
        json!({"items":[{}]}),
    ];
    let mut run = plan.session();
    run.enable_diagnostics(true);
    for opts in [traced(), Default::default()] {
        run.run(&rows, opts).await;
        assert_eq!(
            json!(run.result(0).unwrap()),
            json!({"items":[{"cost":2},{"cost":4}]})
        );
        assert_eq!(json!(run.result(2).unwrap()), json!({"items":[{"cost":2}]}));
        assert_eq!(run.diagnostics().unwrap().runtimes, 2);
    }
}

#[tokio::test]
async fn stateless_js_runs_in_the_shared_realm() {
    for source in [
        "export const handler = (input: {x:number}) => ({cost: input.x + 1});",
        "export async function handler(input){return {cost:input.x+1}}",
    ] {
        let plan = Decision::from(graph("functionNode", json!({"source":source})))
            .prepare()
            .await
            .unwrap();
        let data = Columns::new(3).with("x", Column::I64(&[5, 8, 7]));
        let mut run = plan.session();
        run.enable_diagnostics(true);
        for opts in [traced(), Default::default()] {
            run.run(View::from(&data).select(&[2, 0, 2]), opts).await;
            assert_eq!(json!(run.result(0).unwrap()), json!({"cost":8}));
            assert_eq!(json!(run.result(1).unwrap()), json!({"cost":6}));
            let d = run.diagnostics().unwrap();
            assert_eq!((d.runtimes, d.histories), (0, 0), "{d:?}");
        }
    }
}
#[tokio::test]
async fn js_log_config_history_and_prototypes_are_request_local() {
    let source = r#"export const handler = async (input, extra) => {
        Object.prototype.q = (Object.prototype.q || 0) + 1;
        console.log(input.cost);
        if(input.cost===3) throw new Error('stop');
        return {cost:input.$nodes.input.price+extra,trace:config.trace,count:({}).q};
    }"#;
    let plan = chain(
        vec![
            input_node(),
            calc("x", "price+1"),
            js("js", source),
            output_node(),
        ],
        &[("i", "x", None), ("x", "js", None), ("js", "o", None)],
    )
    .prepare()
    .await
    .unwrap();
    let data = vec![json!({"price":1}), json!({"price":2}), json!({"price":4})];
    let mut run = plan.session();
    run.enable_diagnostics(true);
    for opts in [traced(), Default::default()] {
        run.run(&data, opts).await;
        let d = run.diagnostics().unwrap();
        assert_eq!(d.runtimes, 3);
        assert_eq!(
            json!(run.result(2).unwrap()),
            json!({"count":1,"trace":opts.trace,"cost":9})
        );
        assert!(run.result(1).unwrap_err().to_string().contains("stop"));
        if opts.trace {
            let doc = run.trace(0).unwrap().document(false);
            assert_eq!(doc["nodes"][2]["log"].as_array().unwrap().len(), 1)
        }
    }
}
#[tokio::test]
async fn stateless_conversion_failures_are_per_row() {
    let d = Decision::from(graph(
        "functionNode",
        json!({"source":"export const handler = (input) => ({cost:1/input.x})"}),
    ));
    let plan = d.prepare().await.unwrap();
    let batch = vec![json!({"x":2}), json!({"x":0}), json!({"x":4})];
    let mut run = plan.session();
    run.enable_diagnostics(true);
    run.run(&batch, traced()).await;
    assert_eq!(run.diagnostics().unwrap().runtimes, 0);
    for (i, item) in batch.iter().enumerate() {
        let v1 = d
            .evaluate(item.into())
            .await
            .map(|v| json!(v.result))
            .map_err(|e| e.to_string());
        assert_eq!(
            run.result(i).map(|v| json!(v)).map_err(|e| e.to_string()),
            v1
        );
    }
}

#[tokio::test]
async fn indexed_ranges_follow_lane_for_endpoints_and_overlaps() {
    let patterns = [
        "x + 1 == 7",
        "< -2",
        "<= -2",
        "(-2..0.1]",
        "[0.1..2)",
        "> 0 and < 3",
        "1.5",
        ">= 3",
        "> 3",
        "",
    ];
    let rows: Vec<_> = [
        json!(-5),
        json!(-2),
        json!(-1.01),
        json!(0.1),
        json!(1.5),
        json!(2),
        json!(3),
        json!(6),
        json!(null),
        json!("oops"),
    ]
    .into_iter()
    .map(|x| json!({"x":x}))
    .collect();
    for mode in ["collect", "first"] {
        let rules=patterns.iter().enumerate().map(|(i,p)|json!({"_id":i.to_string(),"i":p,"v":if i==2{"1 +".to_string()}else{i.to_string()}})).collect();
        let d = dispatch_table(rules, mode);
        let p = d.prepare().await.unwrap();
        let mut run = p.session();
        run.enable_diagnostics(true);
        for opts in [traced(), Default::default()] {
            run.run(&rows, opts).await;
            let stats = run.diagnostics().unwrap();
            assert_eq!(stats.lookups, rows.len() - 2);
            for (i, v) in rows.iter().enumerate() {
                let expected = d.evaluate(v.into()).await.unwrap();
                assert_eq!(
                    json!(run.result(i).unwrap()),
                    json!(expected.result),
                    "{mode} {v}"
                );
            }
        }
    }
}
#[tokio::test]
async fn table_outcomes_agree_at_every_size() {
    let scalars = [json!(null), json!(true), json!(4), json!(4.5), json!("a")];
    let others = [json!("unlisted"), json!([1]), json!({"k": 1}), json!(99)];
    let values: Vec<_> = scalars.into_iter().chain(others).collect();
    let mut rows: Vec<_> = (values.iter())
        .flat_map(|a| values.iter().map(move |b| json!({"a": a, "b": b})))
        .collect();
    rows.extend([json!({}), json!({"b": 4}), json!({"a": "a"})]);
    for (policy, width, catch, extra) in [
        ("first", 5, true, None),
        ("first", 5, false, None),
        ("first", 90, false, None),
        ("first", 5, true, Some("$ == b")),
        ("first", 5, false, Some("1 +")),
        ("collect", 5, true, None),
    ] {
        let mut rules = vec![
            json!({"_id":"r0","a":"'a','b'","b":"> 4","p":"1.50","q":"'a long enough text to live on the heap'"}),
            json!({"_id":"r1","a":"'a'","p":"true"}),
            json!({"_id":"r2","a":"4","b":"4"}),
            json!({"_id":"r3","a":"[4..5]","b":"'a'","q":"null"}),
        ];
        rules.extend(extra.map(|test| json!({"_id":"extra","a":test,"p":"7"})));
        rules.extend((5..width).map(|i| {
            json!({"_id":format!("n{i}"),"a":i.to_string(),"b":format!("'t{i}'"),"q":i.to_string()})
        }));
        rules.extend(catch.then(|| json!({"_id":"last","p":"0"})));
        let decision = Decision::from(graph(
            "decisionTableNode",
            json!({"inputs":[{"id":"a","field":"a"},{"id":"b","field":"b"}],
            "outputs":[{"id":"p","field":"out.p"},{"id":"q","field":"q"}],
            "hitPolicy":policy,"rules":rules}),
        ));
        let plan = decision.prepare().await.unwrap();
        let mut run = plan.session();
        for opts in [Default::default(), traced()] {
            run.run(&rows, opts).await;
            let batch: Vec<_> = (0..rows.len())
                .map(|i| json!(run.result(i).unwrap()))
                .collect();
            for (row, found) in rows.iter().zip(&batch) {
                let expected = decision.evaluate(row.into()).await.unwrap();
                assert_eq!(*found, json!(expected.result), "{policy} {width} {row}");
                run.run(std::slice::from_ref(row), opts).await;
                assert_eq!(
                    json!(run.result(0).unwrap()),
                    *found,
                    "{policy} {width} {row}"
                );
            }
            run.run(&rows[..0], opts).await;
            assert_eq!(run.len(), 0);
        }
    }
}
#[tokio::test]
async fn one_exception_does_not_split_the_regular_domain() {
    let d = dispatch_table(
        (0..16)
            .map(|i| json!({"_id":i.to_string(),"i":format!("[{i}..{})",i+1),"v":"x+1"}))
            .collect(),
        "first",
    );
    let p = d.prepare().await.unwrap();
    for bad in [0, 503, 1023] {
        let mut keys: Vec<_> = (0..1024).map(|v| json!(v % 16)).collect();
        keys[bad] = json!("irregular");
        let data = Columns::new(1024).with("x", Column::Json(&keys));
        let mut run = p.session();
        run.enable_diagnostics(true);
        run.run(&data, Default::default()).await;
        let stats = run.diagnostics().unwrap();
        assert_eq!(stats.lookups, 1023);
        assert_eq!(stats.widths().iter().filter(|&&w| w > 1).count(), 16);
        assert_eq!(stats.widths().iter().filter(|&&w| w == 1).count(), 17);
        for r in 0..1024 {
            assert_eq!(
                json!(run.result(r).unwrap()),
                if r == bad {
                    json!({})
                } else {
                    json!({"v":r%16+1})
                },
                "r={r} bad={bad}"
            );
        }
    }
}
#[tokio::test]
async fn policy_dispatch_observes_failed_cells_after_first_hit() {
    let loader = Arc::new(MemoryLoader::default());
    let table = json!({"inputs":[{"id":"x","field":"order.x"}],"outputs":[{"id":"v","field":"order.v"}],"hitPolicy":"first","rules":[{"_id":"a","x":">= 0","v":"1"},{"_id":"b","x":"> 4","v":"2"},{"_id":"c","x":"","v":"3"}]});
    loader.add("main",serde_json::from_value::<DecisionContent>(json!({"blocks":[{"id":"m","type":"dataModel","props":{"data":{"name":"order","scope":"entity","properties":[{"id":"x","name":"x","type":"number","array":false,"optional":false}]}}},{"id":"t","type":"decisionTable","props":{"data":table}}]})).unwrap());
    let engine = DecisionEngine::default().with_loader(loader);
    let p = engine.prepare("main", &[]).await.unwrap();
    let data = vec![
        json!({"order":{"x":0}}),
        json!({"order":{"x":5}}),
        json!({"order":{"x":-1}}),
    ];
    let mut run = p.session();
    run.enable_diagnostics(true);
    run.run(&data, traced()).await;
    let stats = run.diagnostics().unwrap();
    assert_eq!((stats.lookups, stats.widths().len()), (3, 0));
    for (i, x) in data.iter().enumerate() {
        assert_eq!(
            json!(run.result(i).unwrap()),
            json!(engine.evaluate("main", x.into()).await.unwrap().result)
        );
    }
    for (i, cells) in [json!({"1":[0]}), Value::Null, json!({"0":[0],"1":[0]})]
        .into_iter()
        .enumerate()
    {
        assert_eq!(
            run.trace(i).unwrap().document(false)["executions"][0]["failedCells"],
            cells
        );
    }
}

#[tokio::test]
async fn writes_show_under_both_names_and_stay_within_their_selected_request() {
    let plan=Decision::from(graph("expressionNode",json!({"passThrough":true,"expressions":[{"id":"a","key":"copy","value":"inp"},{"id":"b","key":"copy.extra","value":"1"}]}))).prepare().await.unwrap();
    let rows = vec![json!({"inp":{"x":2}})];
    let mut run = plan.session();
    run.run(View::from(&rows).select(&[0, 0]), traced()).await;
    let v = run.result(0).unwrap();
    let expected = json!({"inp":{"x":2,"extra":1},"copy":{"x":2,"extra":1}});
    assert_eq!(json!(v), expected);
    v.dot_insert("copy.extra", Variable::from(json!(42)));
    assert_eq!(json!(run.result(1).unwrap()), expected);
    assert_eq!(rows[0], json!({"inp":{"x":2}}));
    let decision = chain(
        vec![
            input_node(),
            json!({"id":"a","name":"a","type":"expressionNode","content":{"expressions":[{"id":"x","key":"left","value":"inp"},{"id":"y","key":"right","value":"inp"}]}}),
            js(
                "js",
                "export const handler = input => ({same:[input.left, input.right]})",
            ),
            output_node(),
        ],
        &[("i", "a", None), ("a", "js", None), ("js", "o", None)],
    );
    let plan = decision.prepare().await.unwrap();
    let mut run = plan.session();
    run.run(&rows, Default::default()).await;
    assert_eq!(
        json!(run.result(0).unwrap())["same"],
        json!([{"x":2},{"x":2}])
    );
}

#[tokio::test]
async fn prepared_modules_are_lazy_and_respect_skipped_routes() {
    for (source, compiled) in [
        (
            "throw new Error('only at runtime');export function handler(input){return input}",
            1,
        ),
        ("export const handler = (bad", 0),
    ] {
        let route = json!({"id":"s","name":"s","type":"switchNode","content":{"hitPolicy":"first","statements":[{"id":"yes","condition":"x > 0"},{"id":"no","condition":""}]}});
        let d = chain(
            vec![
                input_node(),
                route,
                js("bad", source),
                calc("ok", "x+1"),
                output_node(),
            ],
            &[
                ("i", "s", None),
                ("s", "bad", Some("yes")),
                ("s", "ok", Some("no")),
                ("bad", "o", None),
                ("ok", "o", None),
            ],
        );
        let p = d.prepare().await.unwrap();
        assert_eq!(p.compiled_modules(), compiled);
        let input = vec![json!({"x":0}), json!({"x":1})];
        let mut run = p.session();
        run.run(&input, traced()).await;
        assert_eq!(json!(run.result(0).unwrap()), json!({"cost":1}));
        assert!(run.result(1).is_err());
    }
}
#[tokio::test]
async fn js_batches_scalars_and_objects_alike() {
    let source = r#"export const handler = async (i) => {
        const text = i.text ?? 'none';
        if (!i.enabled) return {label:'off'};
        const score = await (i.x * 2);
        return {label: text + (score > 1 ? '!' : '?'), score};
    }"#;
    let d = Decision::from(graph("functionNode", json!({"source":source})));
    let p = d.prepare().await.unwrap();
    assert_eq!(p.compiled_modules(), 1);
    let input = vec![
        json!({"enabled":true,"text":null,"x":1}),
        json!({"enabled":false,"text":"hello","x":4}),
        json!({"enabled":true,"text":"obj","x":[]}),
        json!({"enabled":true,"text":"on","x":0}),
    ];
    let ids = [1, 0, 2, 0, 3];
    for opts in [traced(), Default::default()] {
        let mut run = p.session();
        run.enable_diagnostics(true);
        run.run(View::from(&input).select(&ids), opts).await;
        for (r, &i) in ids.iter().enumerate() {
            let expected = d.evaluate((&input[i]).into()).await.unwrap();
            assert_eq!(json!(run.result(r).unwrap()), json!(expected.result));
        }
        let m = run.diagnostics().unwrap();
        assert_eq!((m.runtimes, m.histories), (0, 0), "{m:?}");
    }
}
#[tokio::test]
async fn mixed_loop_uses_one_bytecode_image_and_stable_positions() {
    let loader = Arc::new(MemoryLoader::default());
    let leaf = graph(
        "functionNode",
        json!({"source":"export function handler(x){const n=x.value*2;return {value:n}}" }),
    );
    loader.add("leaf", leaf);
    loader.add(
        "main",
        graph(
            "decisionNode",
            json!({"key":"leaf","inputField":"items","executionMode":"loop","outputPath":"items"}),
        ),
    );
    let p = DecisionEngine::default()
        .with_loader(loader)
        .prepare("main", &[])
        .await
        .unwrap();
    let rows = vec![
        json!({"items":[{"value":1},{"value":[]},{"value":4}]}),
        json!({"items":[]}),
        json!({"items":[{"value":8}]}),
    ];
    let mut run = p.session();
    run.enable_diagnostics(true);
    run.run(&rows, traced()).await;
    assert_eq!(
        json!(run.result(0).unwrap())["items"],
        json!([{"value":2},{"value":0},{"value":8}])
    );
    assert_eq!(
        json!(run.result(2).unwrap())["items"],
        json!([{"value":16}])
    );
    let m = run.diagnostics().unwrap();
    assert_eq!(m.runtimes, 0);
}

#[tokio::test]
async fn members_demand_import_once_per_selected_parent() {
    for (kind, rule) in [
        (
            "match",
            json!({"key":"company.fee","arms":[{"id":"yes","condition":"company.revenue > 0","value":"customer.factor"},{"id":"no","condition":"","value":"0"}]}),
        ),
        (
            "decisionTable",
            json!({"inputs":[{"id":"x","field":"company.revenue"}],"outputs":[{"id":"v","field":"company.fee"}],"hitPolicy":"first","rules":[{"_id":"a","x":"> 0","v":"customer.factor"},{"_id":"b","x":"","v":"0"}]}),
        ),
    ] {
        let loader = Arc::new(MemoryLoader::default());
        let base = json!({"blocks":[{"id":"m","type":"dataModel","props":{"data":{"name":"customer","scope":"entity","properties":[{"id":"list","name":"companies","type":"relationship","target":"company","optional":false,"array":true},{"id":"b","name":"base","type":"number"}]}}},{"id":"c","type":"dataModel","props":{"data":{"name":"company","scope":"entity","properties":[{"id":"n","name":"revenue","type":"number","array":false,"optional":false}]}}},{"id":"f","type":"expression","props":{"data":{"key":"customer.factor","value":"customer.base * 2"}}}]});
        let main =
            json!({"imports":["base"],"blocks":[{"id":"s","type":kind,"props":{"data":rule}}]});
        for (name, doc) in [("base", base), ("main", main)] {
            loader.add(
                name,
                serde_json::from_value::<DecisionContent>(doc).unwrap(),
            )
        }
        let engine = DecisionEngine::default().with_loader(loader);
        let p = engine
            .prepare("main", &["company.fee".into()])
            .await
            .unwrap();
        let data = vec![
            json!({"customer":{"base":4,"companies":[{"revenue":2},{"revenue":1}]}}),
            json!({"customer":{"base":5,"companies":[{"revenue":0}]}}),
            json!({"customer":{"base":"invalid","companies":[]}}),
            json!({"customer":{"base":6,"companies":[{"revenue":4}]}}),
        ];
        let mut run = p.session();
        run.enable_diagnostics(true);
        for opts in [traced(), Default::default()] {
            run.run(View::from(&data).select(&[3, 0, 1, 2, 0]), opts)
                .await;
            let d = run.diagnostics().unwrap();
            assert!(d.widths().contains(&3));
            for (i, fee) in [(0, 12), (1, 8), (2, 0), (4, 8)] {
                assert_eq!(
                    json!(run.result(i).unwrap())["customer"]["companies"][0]["fee"],
                    fee
                );
            }
            assert!(run.result(3).is_err());
        }
    }
}

fn schema_graph(input: Value, output: Value) -> GraphContent {
    let mut model = expression("price+1");
    if let zen_engine::model::DecisionNodeKind::InputNode { content } =
        &mut Arc::make_mut(&mut model.nodes[0]).kind
    {
        content.schema = Some(Arc::new(input))
    }
    if let zen_engine::model::DecisionNodeKind::OutputNode { content } =
        &mut Arc::make_mut(&mut model.nodes[2]).kind
    {
        content.schema = Some(Arc::new(output))
    }
    model
}
#[tokio::test]
async fn validators_preserve_columns_and_fall_back_for_exceptions() {
    let model = schema_graph(
        json!({"type":"object","properties":{"price":{"type":"number","minimum":0}},"required":["price"]}),
        json!({"type":"object","properties":{"cost":{"type":"integer","maximum":10}},"required":["cost"]}),
    );
    let loader = Arc::new(MemoryLoader::default());
    loader.add("child", model);
    loader.add("main", graph("decisionNode", json!({"key":"child"})));
    let engine = DecisionEngine::default().with_loader(loader);
    let plan = engine.prepare("main", &[]).await.unwrap();
    let entries = Column::I64(&[2, -3, 12, 7]);
    let data = Columns::new(5).with("price", Column::Dictionary(&[0, 1, 2, 3, 20], &entries));
    let mut run = plan.session();
    run.enable_diagnostics(true);
    for opts in [traced(), Default::default()] {
        run.run(&data, opts).await;
        let d = run.diagnostics().unwrap();
        assert_eq!((d.validation_fallbacks, d.records), (3, 3), "{d:?}");
        assert_eq!(d.widths(), [3]);
        for (i, x) in [
            json!({"price":2}),
            json!({"price":-3}),
            json!({"price":12}),
            json!({"price":7}),
            json!({}),
        ]
        .iter()
        .enumerate()
        {
            assert_eq!(
                engine
                    .evaluate("main", x.into())
                    .await
                    .map(|r| json!(r.result))
                    .map_err(|e| e.to_string()),
                run.result(i).map(|v| json!(v)).map_err(|e| e.to_string())
            )
        }
    }
    let model = schema_graph(
        json!({"type":"object","properties":{"date":{"type":"string","format":"date"},"price":{"type":"integer"}}}),
        json!({"anyOf":[{"type":"object"}]}),
    );
    let decision = Decision::from(model);
    let plan = decision.prepare().await.unwrap();
    let input = vec![
        json!({"price":1,"date":"2025-01-01"}),
        json!({"price":2,"date":null}),
    ];
    let mut run = plan.session();
    run.enable_diagnostics(true);
    run.run(&input, traced()).await;
    assert_eq!(run.diagnostics().unwrap().validation_fallbacks, 1);
    for i in 0..2 {
        assert_eq!(
            json!(run.result(i).unwrap()),
            json!(decision.evaluate((&input[i]).into()).await.unwrap().result)
        )
    }
}

#[tokio::test]
async fn dynamic_calls_follow_loaded_identity_and_item_boundaries() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use zen_engine::loader::ClosureLoader;
    let loads = Arc::new(AtomicUsize::new(0));
    let count = loads.clone();
    let a = Arc::new(DecisionContent::Graph(Arc::new(expression("price+1"))));
    let b = Arc::new(DecisionContent::Graph(Arc::new(expression("price*2"))));
    let loader = Arc::new(ClosureLoader::new(move |_| {
        let graph = if count.fetch_add(1, Ordering::Relaxed) % 5 < 3 {
            a.clone()
        } else {
            b.clone()
        };
        async move { Ok(graph) }
    }));
    let p = Decision::from(graph("decisionNode", json!({"key":"late"})))
        .with_loader(loader)
        .prepare()
        .await
        .unwrap();
    let data = Columns::new(5).with("price", Column::I64(&[2, 3, 4, 5, 6]));
    let mut run = p.session();
    run.enable_diagnostics(true);
    for opts in [traced(), Default::default()] {
        run.run(&data, opts).await;
        let d = run.diagnostics().unwrap();
        assert_eq!(d.child_preparations, 2);
        assert_eq!(d.widths(), [3, 2]);
        for (i, n) in [3, 4, 5, 10, 12].into_iter().enumerate() {
            assert_eq!(json!(run.result(i).unwrap())["cost"], n)
        }
    }
    run.run(
        &data,
        EvaluationOptions {
            max_depth: 1,
            ..Default::default()
        },
    )
    .await;
    assert!(run.result(0).is_err());
    assert_eq!(loads.load(Ordering::Relaxed), 10);
    let child = Arc::new(DecisionContent::Graph(Arc::new(expression("price"))));
    let loader = Arc::new(ClosureLoader::new(move |_| {
        let child = child.clone();
        async move { Ok(child) }
    }));
    let p = Decision::from(graph(
        "decisionNode",
        json!({"key":"late","inputField":"items","executionMode":"loop","outputPath":"lines"}),
    ))
    .with_loader(loader)
    .prepare()
    .await
    .unwrap();
    let data = vec![
        json!({"items":[{"price":2},{"price":3}]}),
        json!({"items":[]}),
        json!({"items":[{"price":7}]}),
    ];
    let mut run = p.session();
    run.enable_diagnostics(true);
    run.run(&data, traced()).await;
    let d = run.diagnostics().unwrap();
    assert_eq!(d.child_preparations, 1);
    assert_eq!(d.widths(), [3]);
    assert_eq!(json!(run.result(2).unwrap())["lines"][0]["cost"], 7);
}

#[tokio::test]
async fn independent_work_inside_draw_interval_keeps_error_order() {
    for independent in [true, false] {
        let value = if independent {
            "10 + price"
        } else {
            "$.a + price"
        };
        let p=Decision::from(graph("expressionNode",json!({"expressions":[
            {"id":"a","key":"a","value":"rand(100)"},{"id":"x","key":"x","value":value},{"id":"b","key":"b","value":"rand(100)"}
        ]}))).prepare().await.unwrap();
        let data = vec![
            json!({"price":5}),
            json!({"price":false}),
            json!({"price":2}),
            json!({"price":1}),
        ];
        let mut run = p.session();
        run.enable_diagnostics(true);
        for opts in [traced(), Default::default()] {
            run.run(&data, opts).await;
            let d = run.diagnostics().unwrap();
            let draws = d.submissions.iter();
            let draws = draws.filter(|s| s.id == d.submissions[0].id);
            assert_eq!(draws.map(|s| s.width).collect::<Vec<_>>(), [4, 3]);
            assert!(run.result(1).is_err());
            assert!(run.result(2).is_ok());
            if independent {
                assert_eq!(json!(run.result(2).unwrap())["x"], 12)
            }
        }
    }
}

#[tokio::test]
async fn disjoint_branches_keep_site_errors() {
    let route = json!({"id":"s","name":"s","type":"switchNode","content":{"hitPolicy":"first","statements":[{"id":"yes","condition":"price>2"},{"id":"no","condition":""}]}});
    let d = chain(
        vec![
            input_node(),
            route,
            calc("a", "amount + 1"),
            calc("b", "amount + 1"),
            output_node(),
        ],
        &[
            ("i", "s", None),
            ("s", "a", Some("yes")),
            ("s", "b", Some("no")),
            ("a", "o", None),
            ("b", "o", None),
        ],
    );
    let p = d.prepare_with_steps().await.unwrap();
    let amounts = [json!(false), json!(2), json!(1), json!(0)];
    let data = Columns::new(4)
        .with("price", Column::I64(&[0, 2, 3, 6]))
        .with("amount", Column::Json(&amounts));
    let mut run = p.session();
    run.enable_diagnostics(true);
    for opts in [traced(), Default::default()] {
        run.run(View::from(&data).select(&[3, 0, 1, 3, 2]), opts)
            .await;
        assert_eq!(json!(run.result(0).unwrap())["cost"], 1);
        assert_eq!(json!(run.result(2).unwrap())["cost"], 3);
        assert!(
            matches!(run.error(1),Some(zen_engine::EvaluationError::NodeError{node_id,..}) if node_id.as_ref()=="b")
        );
        if opts.trace {
            let wire = run.trace(2).unwrap().document(false);
            assert_eq!(wire["nodes"][2]["id"], "b", "{wire}");
        }
    }
}

#[tokio::test]
async fn independent_values_between_draws_keep_their_rows() {
    let expressions = json!({"expressions":[
        {"id":"d1","key":"d1","value":"rand(50)"},
        {"id":"a","key":"a","value":"price + 2"},
        {"id":"b","key":"b","value":"price * 2"},
        {"id":"d2","key":"d2","value":"rand(50)"},
        {"id":"c","key":"c","value":"price + 2"},
        {"id":"d3","key":"d3","value":"rand(50)"}
    ]});
    let loader = Arc::new(MemoryLoader::default());
    loader.add("child", graph("expressionNode", expressions.clone()));
    loader.add("main", graph("decisionNode", json!({"key":"child"})));
    let engine = DecisionEngine::default().with_loader(loader);
    let plan = engine.prepare("main", &[]).await.unwrap();
    let data = Columns::new(4).with("price", Column::I64(&[1, 2, 3, 4]));
    let mut run = plan.session();
    run.enable_diagnostics(true);
    for opts in [traced(), Default::default()] {
        run.run(&data, opts).await;
        let d = run.diagnostics().unwrap();
        let draws = d.submissions.iter();
        let draws = draws.filter(|s| s.id == d.submissions[0].id);
        assert_eq!(draws.map(|s| s.width).collect::<Vec<_>>(), [4; 3]);
        let v = json!(run.result(2).unwrap());
        assert_eq!(
            (&v["a"], &v["b"], &v["c"]),
            (&json!(5), &json!(6), &json!(5))
        );
    }
    let mut content = expressions;
    content["executionMode"] = json!("loop");
    content["inputField"] = json!("items");
    content["outputPath"] = json!("out");
    let plan = Decision::from(graph("expressionNode", content))
        .prepare()
        .await
        .unwrap();
    let item = Column::Struct(&data);
    let parents = Columns::new(3).with("items", Column::List(&[0, 1, 1, 4], &item));
    let mut run = plan.session();
    run.enable_diagnostics(true);
    run.run(&parents, traced()).await;
    assert_eq!(json!(run.result(2).unwrap())["out"][2]["b"], 8);
}

#[tokio::test]
async fn branch_faults_belong_to_their_row_and_node() {
    let route = json!({"id":"s","name":"s","type":"switchNode","content":{"hitPolicy":"first","statements":[
        {"id":"yes","condition":"k==1"},{"id":"middle","condition":"k==2"},{"id":"no","condition":""}]}});
    let d = chain(
        vec![
            input_node(),
            route,
            calc("a", "(x + 1) + y"),
            calc("skip", "99"),
            calc("b", "(x + 1) + y"),
            output_node(),
        ],
        &[
            ("i", "s", None),
            ("s", "a", Some("yes")),
            ("s", "skip", Some("middle")),
            ("s", "b", Some("no")),
            ("a", "o", None),
            ("skip", "o", None),
            ("b", "o", None),
        ],
    );
    let p = d.prepare_with_steps().await.unwrap();
    let data = vec![
        json!({"k":1,"x":1,"y":false}),
        json!({"k":1,"x":2,"y":2}),
        json!({"k":0,"x":false,"y":7}),
        json!({"k":2,"x":false,"y":false}),
    ];
    let mut run = p.session();
    run.enable_diagnostics(true);
    for opts in [Default::default(), traced()] {
        run.run(View::from(&data).select(&[0, 1, 2, 0, 3]), opts)
            .await;
        for (row, id) in [(0, "a"), (2, "b"), (3, "a")] {
            assert!(
                matches!(run.error(row),Some(zen_engine::EvaluationError::NodeError{node_id,..}) if node_id.as_ref()==id),
                "{row} {:?}",
                run.error(row)
            );
            if opts.trace {
                let t = run.trace(row).unwrap().document(false);
                assert_eq!(t["nodes"][2]["id"], id);
                assert_eq!(t["nodes"][2]["failed"], true)
            }
        }
        assert_eq!(json!(run.result(1).unwrap())["cost"], 5);
        assert_eq!(json!(run.result(4).unwrap())["cost"], 99);
    }
}

#[tokio::test]
async fn policy_roots_read_values_written_by_other_blocks() {
    let loader = Arc::new(MemoryLoader::default());
    let mut blocks = vec![
        json!({"id":"m","type":"dataModel","props":{"data":{"name":"order","properties":[{"id":"x","name":"x","type":"number"}]}}}),
    ];
    for (id, value) in [
        ("a", "order.x + 1"),
        ("b", "order.x * 2"),
        ("c", "order.x + 1"),
        ("d", "order.c + 1"),
    ] {
        blocks.push(json!({"id":id,"type":"expression","props":{"data":{"key":format!("order.{id}"),"value":value}}}))
    }
    loader.add(
        "main",
        serde_json::from_value::<DecisionContent>(json!({"blocks":blocks})).unwrap(),
    );
    let engine = DecisionEngine::default().with_loader(loader);
    let p = engine
        .prepare(
            "main",
            &[
                "order.a".into(),
                "order.b".into(),
                "order.c".into(),
                "order.d".into(),
            ],
        )
        .await
        .unwrap();
    let orders = Columns::new(3).with("x", Column::I64(&[1, 2, 3]));
    let rows = Columns::new(3).with("order", Column::Struct(&orders));
    let mut run = p.session();
    run.enable_diagnostics(true);
    for opts in [traced(), Default::default()] {
        run.run(&rows, opts).await;
        let stats = run.diagnostics().unwrap();
        assert_eq!(stats.widths(), [3, 3, 3, 3]);
        assert_eq!(
            json!(run.result(2).unwrap())["order"],
            json!({"x":3,"a":4,"b":6,"c":4,"d":5})
        );
    }
}

#[tokio::test]
async fn conditional_values_join_after_policy_demand() {
    let loader = Arc::new(MemoryLoader::default());
    let data = json!({"blocks":[{"id":"m","type":"dataModel","props":{"data":{"name":"o","properties":[{"id":"x","name":"x","type":"number"}]}}},
        {"id":"b","type":"match","props":{"data":{"key":"o.y","arms":[{"id":"a","condition":"o.x == 1","value":"o.x * 2"},{"id":"b","condition":"o.x == 2","value":"-1"},{"id":"c","condition":"","value":"o.x * 2"}]}}}]});
    loader.add(
        "main",
        serde_json::from_value::<DecisionContent>(data).unwrap(),
    );
    let engine = DecisionEngine::default().with_loader(loader);
    let p = engine.prepare("main", &[]).await.unwrap();
    let input = vec![
        json!({"o":{"x":1}}),
        json!({"o":{"x":2}}),
        json!({"o":{"x":3}}),
    ];
    let mut run = p.session();
    run.enable_diagnostics(true);
    for opts in [traced(), Default::default()] {
        run.run(&input, opts).await;
        let d = run.diagnostics().unwrap();
        assert!(d.submissions.iter().any(|s| s.width == 2), "{d:?}");
        for (i, y) in [2, -1, 6].into_iter().enumerate() {
            assert_eq!(json!(run.result(i).unwrap())["o"]["y"], y)
        }
    }
}

#[tokio::test]
async fn linked_overlays_trace_and_reuse() {
    let mut passthrough = calc("prior", "price + 1");
    passthrough["content"]["passThrough"] = json!(true);
    let mut wrap = calc("wrapped", "price + cost");
    wrap["content"]["outputPath"] = json!("nested.quote");
    let d = chain(
        vec![
            input_node(),
            passthrough,
            wrap,
            calc("end", "nested.quote.cost + $nodes.prior.price"),
            output_node(),
        ],
        &[
            ("i", "prior", None),
            ("prior", "wrapped", None),
            ("wrapped", "end", None),
            ("end", "o", None),
        ],
    );
    let plan = d.prepare().await.unwrap();
    let c = Columns::new(3).with("price", Column::I64(&[1, 4, 8]));
    let mut run = plan.session();
    run.enable_diagnostics(true);
    for options in [traced(), Default::default(), traced()] {
        run.run(&c, options).await;
        let stats = run.diagnostics().unwrap();
        assert_eq!((stats.records, stats.histories), (0, 0));
        for (i, v) in [4, 13, 25].into_iter().enumerate() {
            assert_eq!(json!(run.result(i).unwrap()), json!({"cost":v}));
            if options.trace {
                let t = run.trace(i).unwrap().document(false);
                envelope::validate(&t).unwrap();
                assert_eq!(run.trace(i).unwrap().document(false), t)
            }
        }
    }
}

#[tokio::test]
async fn mixed_join_keeps_regular_rows_and_static_history() {
    let route = json!({"id":"s","name":"s","type":"switchNode","content":{"hitPolicy":"collect","statements":[{"id":"left","condition":"price <= 3"},{"id":"right","condition":"price >= 3"}]}});
    let d = chain(
        vec![
            input_node(),
            route,
            calc("a", "$nodes.input.price + 1"),
            calc("b", "price * 2"),
            calc("end", "cost + 4"),
            output_node(),
        ],
        &[
            ("i", "s", None),
            ("s", "a", Some("left")),
            ("s", "b", Some("right")),
            ("a", "end", None),
            ("b", "end", None),
            ("end", "o", None),
        ],
    );
    let plan = d.prepare().await.unwrap();
    let c = Columns::new(5).with("price", Column::I64(&[1, 2, 3, 4, 5]));
    let mut run = plan.session();
    run.enable_diagnostics(true);
    for options in [traced(), Default::default(), traced()] {
        run.run(&c, options).await;
        let stats = run.diagnostics().unwrap();
        assert_eq!((stats.records, stats.histories), (0, 0));
        let last = stats.submissions.last().unwrap();
        assert_eq!(last.width, 5);
        assert_eq!(last.execution.scalar_cells, 0);
        for i in 0..5 {
            let v1 = d.evaluate(json!({"price":i+1}).into()).await.unwrap();
            assert_eq!(json!(run.result(i).unwrap()), json!(v1.result));
            if options.trace {
                envelope::validate(&run.trace(i).unwrap().document(false)).unwrap()
            }
        }
    }
}

#[tokio::test]
async fn residual_table_uses_linked_unary_columns() {
    let d = dispatch_table(
        vec![
            json!({"_id":"even","i":"$ % 2 == 0","v":"1"}),
            json!({"_id":"other","i":"","v":"2"}),
        ],
        "first",
    );
    let plan = d.prepare().await.unwrap();
    let c = Columns::new(4).with("x", Column::I64(&[0, 1, 2, 3]));
    let mut run = plan.session();
    run.enable_diagnostics(true);
    for options in [traced(), Default::default()] {
        run.run(View::from(&c).select(&[2, 3, 2, 0]), options).await;
        let stats = run.diagnostics().unwrap();
        assert!(stats.submissions.iter().any(|s| s.width == 4), "{stats:?}");
        for (i, v) in [1, 2, 1, 1].into_iter().enumerate() {
            assert_eq!(json!(run.result(i).unwrap()), json!({"v":v}))
        }
    }
}

#[tokio::test]
async fn member_chains_reuse_one_domain_and_parent_projection() {
    let loader = Arc::new(MemoryLoader::default());
    let mut doc = json!({"blocks":[
        {"id":"m","type":"dataModel","props":{"data":{"name":"customer","scope":"entity","properties":[{"id":"l","name":"companies","type":"relationship","target":"company","optional":false,"array":true},{"id":"b","name":"base","type":"number"}]}}},
        {"id":"c","type":"dataModel","props":{"data":{"name":"company","scope":"entity","properties":[{"id":"v","name":"revenue","type":"number"}]}}}
    ]});
    for (i, (key, value)) in [
        ("company.a", "company.revenue + 1"),
        ("company.b", "company.a + customer.base"),
        ("company.c", "company.b + customer.base"),
        ("company.d", "company.c * 2"),
        ("customer.total", "sum(map(customer.companies, #.d))"),
    ]
    .into_iter()
    .enumerate()
    {
        doc["blocks"].as_array_mut().unwrap().push(json!({"id":format!("n{i}"),"type":"expression","props":{"data":{"key":key,"value":value}}}));
    }
    loader.add(
        "main",
        serde_json::from_value::<DecisionContent>(doc).unwrap(),
    );
    let engine = DecisionEngine::default().with_loader(loader);
    let p = engine
        .prepare("main", &["customer.total".into()])
        .await
        .unwrap();
    let data = vec![
        json!({"customer":{"base":2,"companies":[{"revenue":5},{"revenue":3}]}}),
        json!({"customer":{"base":8,"companies":[]}}),
        json!({"customer":{"base":1,"companies":[{"revenue":7}]}}),
    ];
    let vars = data.iter().map(Variable::from).collect::<Vec<_>>();
    let arrays = vars
        .iter()
        .map(|v| v.dot("customer.companies").unwrap())
        .collect::<Vec<_>>();
    let customers = Columns::new(3)
        .with("base", Column::I64(&[2, 8, 1]))
        .with("companies", Column::Any(&arrays));
    let cols = Columns::new(3).with("customer", Column::Struct(&customers));
    let mut run = p.session();
    run.enable_diagnostics(true);
    for input in [View::from(&data), View::from(&vars), View::from(&cols)] {
        for options in [traced(), Default::default()] {
            run.run(input.select(&[2, 1, 0, 2]), options).await;
            for (r, total) in [20, 0, 36, 20].into_iter().enumerate() {
                assert_eq!(json!(run.result(r).unwrap())["customer"]["total"], total);
                if options.trace {
                    envelope::validate(&run.trace(r).unwrap().document(false)).unwrap()
                }
            }
            assert_eq!(json!(vars), json!(data));
        }
    }
}

#[tokio::test]
async fn exclusive_overlays_keep_untouched_keys_on_both_routes() {
    let route = json!({"id":"s","name":"s","type":"switchNode","content":{"hitPolicy":"first","statements":[{"id":"left","condition":"price <= 3"},{"id":"right","condition":""}]}});
    let branch = |id: &str, key: &str| {
        let mut node = calc(id, "price + 10");
        node["content"]["passThrough"] = json!(true);
        node["content"]["expressions"][0]["key"] = json!(key);
        node
    };
    let d = chain(
        vec![
            input_node(),
            route,
            branch("a", "leftVal"),
            branch("b", "rightVal"),
            output_node(),
        ],
        &[
            ("i", "s", None),
            ("s", "a", Some("left")),
            ("s", "b", Some("right")),
            ("a", "o", None),
            ("b", "o", None),
        ],
    );
    let plan = d.prepare().await.unwrap();
    let rows = [
        json!({"price":1,"leftVal":0,"rightVal":99}),
        json!({"price":7,"leftVal":123}),
        json!({"price":2}),
        json!({"price":8,"leftVal":null,"extra":{"child":"ok"}}),
    ];
    let mut run = plan.session();
    run.enable_diagnostics(true);
    for options in [Default::default(), traced()] {
        run.run(&rows[..], options).await;
        assert_eq!(run.diagnostics().unwrap().records, 0);
        for (i, row) in rows.iter().enumerate() {
            let v1 = d.evaluate(row.into()).await.unwrap();
            assert_eq!(json!(run.result(i).unwrap()), json!(v1.result));
        }
    }
}

#[tokio::test]
async fn missed_table_normalizes_the_next_input_but_keeps_history() {
    let table = json!({"id":"table","name":"table","type":"decisionTableNode","content":{
        "inputs":[{"id":"test","field":"x"}],"outputs":[{"id":"out","field":"k"}],"hitPolicy":"first",
        "rules":[{"_id":"first","test":"1","out":"42"},{"_id":"second","test":"2","out":"null"}]
    }});
    let decision = chain(
        vec![
            input_node(),
            table,
            calc("observe", "['k' in keys($root), type($nodes.table)]"),
            output_node(),
        ],
        &[
            ("i", "table", None),
            ("table", "observe", None),
            ("observe", "o", None),
        ],
    );
    let rows = [json!({"x":0}), json!({"x":1}), json!({"x":2})];
    let plan = decision.prepare().await.unwrap();
    let mut run = plan.session();
    for options in [traced(), Default::default()] {
        run.run(&rows[..], options).await;
        for (i, input) in rows.iter().enumerate() {
            let old = decision.evaluate(input.into()).await.unwrap();
            assert_eq!(json!(run.result(i).unwrap()), json!(old.result));
        }
    }
}

#[tokio::test]
async fn scoped_history_projects_only_visible_rows() {
    let switch = json!({"id":"s","name":"s","type":"switchNode","content":{"hitPolicy":"first","statements":[{"id":"p","condition":"price>2"},{"id":"n","condition":""}]}});
    let d=chain(vec![input_node(),switch,calc("a","price+2"),calc("b","price-1"),
        calc("end","[$nodes[$nodes.input.key].cost, $nodes.a.cost, $nodes.b.cost, len(keys($nodes)), $nodes.input.price]"),output_node()],
        &[("i","s",None),("s","a",Some("p")),("s","b",Some("n")),("a","end",None),("b","end",None),("end","o",None)]);
    let p = d.prepare().await.unwrap();
    let raw = vec![
        json!({"price":1,"key":"a"}),
        json!({"price":4,"key":"a"}),
        json!({"price":0,"key":"b"}),
    ];
    let mut run = p.session();
    run.enable_diagnostics(true);
    for opts in [Default::default(), traced(), Default::default()] {
        run.run(View::from(raw.as_slice()).select(&[2, 0, 1, 2]), opts)
            .await;
        for (i, r) in [2, 0, 1, 2].into_iter().enumerate() {
            let v = d.evaluate((&raw[r]).into()).await.unwrap();
            assert_eq!(json!(run.result(i).unwrap()), json!(v.result));
            if opts.trace {
                envelope::validate(&run.trace(i).unwrap().document(false)).unwrap();
            }
        }
        let m = run.diagnostics().unwrap();
        if !opts.trace {
            assert_eq!(m.histories, 0);
        }
    }
}

#[tokio::test]
async fn local_and_history_bindings_are_independent() {
    let d = Decision::from(graph(
        "expressionNode",
        json!({"expressions":[
            {"id":"a","key":"first","value":"$nodes.input.price"},
            {"id":"b","key":"second","value":"$.first + $nodes.input.price"},
            {"id":"c","key":"seen","value":"[$root.$.first, '$nodes' in keys($root), '$' in keys($root)]"},
            {"id":"d","key":"all","value":"$nodes"}
        ]}),
    ));
    let rows = vec![
        json!({"price":2,"$nodes":{"input":{"price":-1}}}),
        json!({"price":8}),
    ];
    let plan = d.prepare().await.unwrap();
    let mut run = plan.session();
    run.enable_diagnostics(true);
    for opts in [Default::default(), traced()] {
        run.run(&rows, opts).await;
        for (i, input) in rows.iter().enumerate() {
            let v = d.evaluate(input.into()).await.unwrap();
            assert_eq!(json!(run.result(i).unwrap()), json!(v.result));
        }
        if !opts.trace {
            assert_eq!(run.diagnostics().unwrap().histories, 2);
        }
    }
}

#[tokio::test]
async fn table_history_is_not_the_last_unary_input() {
    for (field, test, output, indexed) in [
        ("$nodes.input.price", "1", "$nodes.input.price + 1", true),
        ("price", "> 0", "$ + $nodes.input.price", false),
    ] {
        let decision = Decision::from(graph(
            "decisionTableNode",
            json!({"inputs":[{"id":"i","field":field}],
            "outputs":[{"id":"o","field":"answer"}],"hitPolicy":"first",
            "rules":[{"_id":"a","i":test,"o":output},{"_id":"b","i":"2","o":"10"}]}),
        ));
        let plan = decision.prepare().await.unwrap();
        let data = Columns::new(3).with("price", Column::I64(&[1, 2, 3]));
        let mut run = plan.session();
        run.enable_diagnostics(true);
        for opts in [traced(), Default::default()] {
            run.run(&data, opts).await;
            for i in 0..3 {
                let v = decision
                    .evaluate(json!({"price":i+1}).into())
                    .await
                    .unwrap();
                assert_eq!(json!(run.result(i).unwrap()), json!(v.result));
            }
            let d = run.diagnostics().unwrap();
            assert_eq!(d.histories, 0);
            assert_eq!(d.lookups > 0, indexed);
        }
    }
}

#[tokio::test]
async fn looped_child_history_maps_back_to_each_parent() {
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "child",
        expression("$nodes.input.price + $nodes.input.$nodes.input.fee"),
    );
    loader.add(
        "main",
        graph(
            "decisionNode",
            json!({"key":"child","executionMode":"loop","inputField":"items","outputPath":"lines"}),
        ),
    );
    let engine = DecisionEngine::default().with_loader(loader);
    let plan = engine.prepare("main", &[]).await.unwrap();
    let rows = vec![
        json!({"fee":10,"items":[{"price":3},{"price":5}]}),
        json!({"fee":1,"items":[]}),
        json!({"fee":100,"items":[{"price":6}]}),
    ];
    let mut run = plan.session();
    run.enable_diagnostics(true);
    for opts in [Default::default(), traced()] {
        run.run(View::from(rows.as_slice()).select(&[2, 1, 0, 2]), opts)
            .await;
        for (i, r) in [2, 1, 0, 2].into_iter().enumerate() {
            let v = engine.evaluate("main", (&rows[r]).into()).await.unwrap();
            assert_eq!(json!(run.result(i).unwrap()), json!(v.result));
        }
        let m = run.diagnostics().unwrap();
        assert_eq!(m.histories, 0);
        assert_eq!(m.widths(), [4]);
    }
}

#[tokio::test]
async fn history_is_lazy_on_skipped_reads_and_duplicate_names() {
    let mut a = calc("a", "price + 1");
    let mut b = calc("b", "cost * 2");
    a["name"] = json!("quote");
    b["name"] = json!("quote");
    let d = chain(
        vec![
            input_node(),
            a,
            b,
            calc(
                "c",
                "[false ? $nodes : null, $nodes.quote.cost, len(keys($nodes))]",
            ),
            output_node(),
        ],
        &[
            ("i", "a", None),
            ("a", "b", None),
            ("b", "c", None),
            ("c", "o", None),
        ],
    );
    let plan = d.prepare().await.unwrap();
    let rows = vec![json!({"price":2}), json!({"price":4})];
    let mut run = plan.session();
    run.enable_diagnostics(true);
    run.run(&rows, Default::default()).await;
    assert_eq!(run.diagnostics().unwrap().histories, 0);
    for (i, x) in [6, 10].into_iter().enumerate() {
        assert_eq!(json!(run.result(i).unwrap()), json!({"cost":[null,x,2]}));
    }
}

#[tokio::test]
async fn record_shape_queries_keep_nested_scopes_lazy() {
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "child",
        expression("[len(keys($root ?? {})), type($root), type($nodes)]"),
    );
    loader.add(
        "main",
        graph(
            "decisionNode",
            json!({"key":"child","executionMode":"loop","inputField":"items","outputPath":"lines"}),
        ),
    );
    let engine = DecisionEngine::default().with_loader(loader);
    let plan = engine.prepare("main", &[]).await.unwrap();
    let rows = vec![
        json!({"items":[{"x":1},{"x":2}]}),
        json!({"items":[]}),
        json!({"items":[{"x":null}]}),
    ];
    let mut run = plan.session();
    run.enable_diagnostics(true);
    for opts in [traced(), Default::default()] {
        run.run(&rows, opts).await;
        for (i, row) in rows.iter().enumerate() {
            let old = engine.evaluate("main", row.into()).await.unwrap();
            assert_eq!(json!(run.result(i).unwrap()), json!(old.result));
        }
        assert_eq!(run.diagnostics().unwrap().histories, 0);
    }
}

#[tokio::test]
async fn staged_table_fields_publish_together_and_feed_a_second_program() {
    let rows = [json!({"v":2}), json!({"v":"oops"}), json!({"v":7})];
    for mode in ["collect", "first"] {
        let d = Decision::from(graph(
            "decisionTableNode",
            json!({
                "inputs":[{"id":"i","field":"v"}],
                "outputs":[{"id":"a","field":"price.tax"},{"id":"b","field":"price.base"}],
                "hitPolicy":mode,
                "rules":[{"_id":"a","a":"20","b":"v * 2"},{"_id":"b","a":"null","b":"99"}]
            }),
        ));
        let plan = d.prepare().await.unwrap();
        let follow = Decision::from(expression("price.base + 1"))
            .prepare()
            .await
            .unwrap();
        let mut session = plan.session();
        for options in [Default::default(), traced()] {
            const ORDER: [usize; 4] = [1, 2, 1, 0];
            session
                .run(View::from(&rows[..]).select(&ORDER), options)
                .await;
            for (i, &r) in ORDER.iter().enumerate() {
                let expected = d.evaluate((&rows[r]).into()).await.unwrap();
                assert_eq!(json!(session.result(i).unwrap()), json!(expected.result));
                let row = session.view().at(i);
                let first = if mode == "collect" {
                    assert_eq!(row.list_len(), Some(if r == 1 { 1 } else { 2 }));
                    row.element(0)
                } else {
                    row
                };
                assert_eq!(
                    first.field("price").field("base").number(),
                    Some([4, 99, 14][r].into())
                );
            }
            if mode == "first" {
                let mut downstream = follow.session();
                downstream
                    .run(session.view().select(&[3, 1, 1, 0]), options)
                    .await;
                for (i, v) in [5, 15, 15, 100].into_iter().enumerate() {
                    assert_eq!(json!(downstream.result(i).unwrap()), json!({"cost":v}))
                }
            }
        }
    }
}
#[tokio::test]
async fn member_filter_keeps_the_original_selection_for_map_and_length() {
    let doc = json!({"blocks":[
        {"id":"m","type":"dataModel","props":{"data":{"name":"customer","scope":"entity","properties":[{"id":"l","name":"companies","type":"relationship","target":"company","optional":false,"array":true},{"id":"b","name":"base","type":"number"}]}}},
        {"id":"c","type":"dataModel","props":{"data":{"name":"company","scope":"entity","properties":[{"id":"v","name":"revenue","type":"number"}]}}},
        {"id":"a","type":"expression","props":{"data":{"key":"company.total","value":"company.revenue + customer.base"}}},
        {"id":"p","type":"expression","props":{"data":{"key":"company.keep","value":"company.total > 4"}}},
        {"id":"v","type":"expression","props":{"data":{"key":"customer.list","value":"map(filter(customer.companies, #.keep), #.total)"}}},
        {"id":"n","type":"expression","props":{"data":{"key":"customer.n","value":"len(filter(customer.companies, #.keep))"}}}
    ]});
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "main",
        serde_json::from_value::<DecisionContent>(doc).unwrap(),
    );
    let plan = DecisionEngine::default()
        .with_loader(loader)
        .prepare("main", &["customer.list".into(), "customer.n".into()])
        .await
        .unwrap();
    let data = [
        json!({"customer":{"base":2,"companies":[{"revenue":5},{"revenue":1},{"revenue":3}]}}),
        json!({"customer":{"base":1,"companies":[]}}),
    ];
    let irregular = [Variable::from(&json!([{"revenue":12},null,{"revenue":5}]))];
    let customers = Columns::new(1)
        .with("base", Column::I64(&[3]))
        .with("companies", Column::Any(&irregular));
    let mixed = Columns::new(1).with("customer", Column::Struct(&customers));
    let mixed_rows = [
        data[0].clone(),
        json!({"customer":{"base":3,"companies":[{"revenue":12},null,{"revenue":5}]}}),
        data[1].clone(),
    ];
    let mut session = plan.session();
    let snapshot = json!(irregular);
    session.run(&mixed, Default::default()).await;
    assert_eq!(json!(irregular), snapshot);
    session.enable_diagnostics(true);
    for options in [Default::default(), traced()] {
        session
            .run(View::from(&mixed_rows[..]).select(&[0, 1, 2, 0]), options)
            .await;
        let d = session.diagnostics().unwrap();
        assert!(d.widths().contains(&9));
        for i in [0, 3] {
            assert_eq!(
                json!(session.result(i).unwrap())["customer"]["list"],
                json!([7, 5])
            );
        }
        assert!(session.error(1).is_some());
        assert_eq!(
            json!(session.result(2).unwrap())["customer"]["list"],
            json!([])
        );
    }
    for options in [traced(), Default::default()] {
        session
            .run(View::from(&data[..]).select(&[0, 1, 0]), options)
            .await;
        for i in 0..3 {
            let result = json!(session.result(i).unwrap());
            let customer = &result["customer"];
            assert_eq!(
                customer["list"],
                if i == 1 { json!([]) } else { json!([7, 5]) }
            );
            assert_eq!(customer["n"], if i == 1 { 0 } else { 2 });
        }
    }
}

#[tokio::test]
async fn omitted_duplicate_collect_cells_and_nested_fanout_preserve_prior_values() {
    let table = Decision::from(graph(
        "decisionTableNode",
        json!({
            "inputs":[{"id":"n","field":"n"}],"outputs":[{"id":"a","field":"x"},{"id":"b","field":"x"}],
            "hitPolicy":"collect","rules":[
                {"_id":"p","n":"> 0","a":"1","b":"2"},{"_id":"q","n":"> 1","a":"3","b":""}]
        }),
    ));
    let patch = |id: &str, key: &str, value: &str| {
        json!({"id":id,"name":id,"type":"expressionNode","content":{"passThrough":true,
        "expressions":[{"id":"a","key":key,"value":value}]}})
    };
    let fork = chain(
        vec![
            input_node(),
            patch("a", "g.v", "score"),
            patch("b", "z", "1"),
            output_node(),
        ],
        &[
            ("i", "a", None),
            ("a", "b", None),
            ("a", "o", None),
            ("b", "o", None),
        ],
    );
    let data = [json!({"n":2,"score":null}), json!({"n":1,"score":4})];
    let mut wrapper = patch("a", "v", "score");
    wrapper["content"]["outputPath"] = json!("g");
    let route = json!({"id":"r","name":"r","type":"switchNode","content":{"hitPolicy":"collect","statements":[{"id":"one","condition":"n > 0"},{"id":"two","condition":""}]}});
    let routed = chain(
        vec![
            input_node(),
            wrapper,
            route,
            patch("b", "x", "1"),
            patch("c", "y", "2"),
            output_node(),
        ],
        &[
            ("i", "a", None),
            ("a", "r", None),
            ("r", "b", Some("one")),
            ("r", "c", Some("two")),
            ("b", "o", None),
            ("c", "o", None),
        ],
    );
    for decision in [table, fork, routed] {
        let plan = decision.prepare().await.unwrap();
        let mut run = plan.session();
        for opts in [Default::default(), traced()] {
            run.run(&data[..], opts).await;
            for (r, row) in data.iter().enumerate() {
                let expected = decision.evaluate(row.into()).await.unwrap();
                assert_eq!(json!(run.result(r).unwrap()), json!(expected.result))
            }
        }
    }
}

#[tokio::test]
async fn grouped_table_items_project_through_repeated_pass_through() {
    let table = |id: &str, path: &str, v: &str| {
        json!({
            "id":id,"name":id,"type":"decisionTableNode","content":{
                "hitPolicy":"collect","passThrough":true,"outputPath":path,
                "inputs":[{"id":"n","field":"n"}],"outputs":[{"id":"a","field":"amount"}],
                "rules":[{"_id":"p","n":"> 0","a":v},{"_id":"q","n":"> 1","a":"3"}]
            }
        })
    };
    let decision = chain(
        vec![
            input_node(),
            table("a", "items", "1"),
            table("b", "other", "n"),
            table("c", "items", "n + 1"),
            calc("x", "sum(map(items, #.amount)) + sum(map(other, #.amount))"),
            output_node(),
        ],
        &[
            ("i", "a", None),
            ("a", "b", None),
            ("b", "c", None),
            ("c", "x", None),
            ("x", "o", None),
        ],
    );
    let data = [json!({"n":2}), json!({"n":1}), json!({"n":0})];
    let plan = decision.prepare().await.unwrap();
    let mut session = plan.session();
    for opts in [Default::default(), traced()] {
        session
            .run(View::from(&data[..]).select(&[1, 0, 1, 2]), opts)
            .await;
        for (r, idx) in [1, 0, 1, 2].into_iter().enumerate() {
            let expected = decision.evaluate((&data[idx]).into()).await.unwrap();
            assert_eq!(json!(session.result(r).unwrap()), json!(expected.result))
        }
    }
}

#[tokio::test]
async fn mapped_records_feed_loop_and_disjoint_wrapped_child_joins() {
    let build = |nodes: Vec<Value>, edges: Vec<(&str, &str)>| -> GraphContent {
        let edges: Vec<_> = edges
            .iter()
            .enumerate()
            .map(|(i, (a, b))| json!({"id":format!("e{i}"),"sourceId":a,"targetId":b}))
            .collect();
        serde_json::from_value(json!({"nodes":nodes,"edges":edges})).unwrap()
    };
    let loader = Arc::new(MemoryLoader::default());
    loader.add("leaf", expression("v + 1"));
    let call = |id: &str| json!({"id":id,"type":"decisionNode","name":id,"content":{"key":"leaf","outputPath":id}});
    loader.add(
        "pair",
        build(
            vec![input_node(), call("a"), call("b"), output_node()],
            vec![("i", "a"), ("i", "b"), ("a", "o"), ("b", "o")],
        ),
    );
    let each = json!({"id":"each","name":"each","type":"decisionNode","content":{"key":"pair","executionMode":"loop","inputField":"cost","outputPath":"pairs"}});
    loader.add(
        "main",
        build(
            vec![
                input_node(),
                calc("x", "map(filter(xs, #.v > 0), #)"),
                each,
                output_node(),
            ],
            vec![("i", "x"), ("x", "each"), ("each", "o")],
        ),
    );
    let engine = DecisionEngine::default().with_loader(loader);
    let plan = engine.prepare("main", &[]).await.unwrap();
    let rows = [json!({"xs":[{"v":2},{"v":-1},{"v":3}]}), json!({"xs":[]})];
    let mut session = plan.session();
    session.enable_diagnostics(true);
    for opts in [Default::default(), traced(), Default::default()] {
        session
            .run(View::from(&rows[..]).select(&[0, 1, 0]), opts)
            .await;
        let stats = session.diagnostics().unwrap();
        assert_eq!(stats.records, 0, "{stats:?}");
        for (i, r) in [0, 1, 0].into_iter().enumerate() {
            let v = engine.evaluate("main", (&rows[r]).into()).await.unwrap();
            assert_eq!(json!(session.result(i).unwrap()), json!(v.result));
        }
    }
}

#[tokio::test]
async fn a_bare_loop_result_keeps_merge_precedence_in_both_edge_orders() {
    let rows = [json!({"xs":[{"v":2},{"v":4}]}), json!({"xs":[]})];
    for (first, second) in [("each", "meta"), ("meta", "each")] {
        let mut each = calc("each", "v");
        each["content"]["inputField"] = json!("xs");
        each["content"]["executionMode"] = json!("loop");
        let d = chain(
            vec![input_node(), each, calc("meta", "len(xs)"), output_node()],
            &[
                ("i", first, None),
                (first, "o", None),
                ("i", second, None),
                (second, "o", None),
            ],
        );
        let p = d.prepare().await.unwrap();
        let mut run = p.session();
        for opts in [traced(), Default::default()] {
            run.run(&rows[..], opts).await;
            for (i, row) in rows.iter().enumerate() {
                assert_eq!(
                    json!(run.result(i).unwrap()),
                    json!(d.evaluate(row.into()).await.unwrap().result)
                );
            }
        }
    }
}

#[tokio::test]
async fn frozen_instant_batches_nested_date_calls_and_preserves_ordered_draws() {
    let settings = EvaluationOptions {
        now: Some("2024-01-01T01:02:03Z".parse().unwrap()),
        seed: Some(41),
        ..Default::default()
    };
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "child",
        graph(
            "expressionNode",
            json!({"expressions":[
                {"id":"now","key":"now","value":"d().timestamp()"},
                {"id":"h","key":"hour","value":"d(zone).hour()"}
            ]}),
        ),
    );
    for (name, key, field) in [("main", "mid", "groups"), ("mid", "child", "items")] {
        loader.add(
            name,
            graph(
                "decisionNode",
                json!({"key":key,"executionMode":"loop","inputField":field,"outputPath":field}),
            ),
        );
    }
    let engine = DecisionEngine::default().with_loader(loader);
    let plan = engine.prepare("main", &[]).await.unwrap();
    let data = [
        json!({"groups":[{"items":[{"zone":"UTC"},{"zone":"America/New_York"}]},{"items":[]}]}),
        json!({"groups":[]}),
    ];
    let selected = View::from(&data[..]).select(&[1, 0, 0]);
    let mut session = plan.session();
    session.enable_diagnostics(true);
    for trace in [true, false] {
        let opts = EvaluationOptions { trace, ..settings };
        session.run(selected, opts).await;
        assert_eq!(session.diagnostics().unwrap().widths(), [4, 4]);
        assert_eq!(json!(session.result(0).unwrap()), json!({"groups":[]}));
        for i in 1..3 {
            assert_eq!(
                json!(session.result(i).unwrap()),
                json!({"groups":[{"items":[{"now":1704070923000i64,"hour":1},{"now":1704070923000i64,"hour":20}]},{"items":[]}]})
            );
            if opts.trace {
                envelope::validate(&session.trace(i).unwrap().document(false)).unwrap()
            }
        }
    }
    let p=Decision::from(graph("expressionNode",json!({"expressions":[
        {"id":"a","key":"a","value":"rand(99999)"},{"id":"now","key":"now","value":"d().timestamp()"},{"id":"b","key":"b","value":"rand(99999)"}
    ]}))).prepare().await.unwrap();
    let rows = vec![json!({}); 5];
    let mut run = p.session();
    let draws = |row: u64| {
        let options = zen_expression::lane::RuntimeOptions {
            seed: Some(41 + row),
            ..Default::default()
        };
        let pair = zen_expression::lane::Program::standard("[rand(99999), rand(99999)]").unwrap();
        pair.evaluate_with(&json!({}), options).unwrap().to_value()
    };
    for trace in [false, true, true] {
        let opts = EvaluationOptions { trace, ..settings };
        run.run(&rows, opts).await;
        for i in 0..5 {
            let pair = draws(i as u64);
            let expected = json!({"a":pair[0],"b":pair[1],"now":1704070923000i64});
            assert_eq!(json!(run.result(i).unwrap()), expected);
            if opts.trace {
                assert_eq!(
                    run.trace(i).unwrap().document(false)["nodes"][1]["results"],
                    expected
                )
            }
        }
    }
    let other = EvaluationOptions {
        now: Some("2025-01-01T00:00:00Z".parse().unwrap()),
        seed: Some(42),
        ..Default::default()
    };
    run.run(&rows, other).await;
    let changed = json!(run.result(0).unwrap());
    assert_ne!(changed["a"], draws(0)[0]);
    assert_eq!(changed["now"], 1735689600000i64);
    let v = p.evaluate(json!({}).into(), settings).await.unwrap();
    assert_eq!(json!(v.result)["a"], draws(0)[0]);
}

#[tokio::test]
async fn replay_settings_survive_dynamic_child_and_policy_imports() {
    use zen_engine::loader::ClosureLoader;
    let opts = EvaluationOptions {
        now: Some("2025-01-01T00:00:00Z".parse().unwrap()),
        seed: Some(71),
        ..Default::default()
    };
    let child = Arc::new(DecisionContent::Graph(Arc::new(expression(
        "d().timestamp() + rand(99)",
    ))));
    let loader = Arc::new(ClosureLoader::new(move |_| {
        let child = child.clone();
        async move { Ok(child) }
    }));
    let p = Decision::from(graph("decisionNode", json!({"key":"late"})))
        .with_loader(loader)
        .prepare()
        .await
        .unwrap();
    let input = vec![json!({"person":{"age":1}}); 3];
    let mut run = p.session();
    let expression = zen_expression::lane::Program::standard("d().timestamp() + rand(99)").unwrap();
    let seq = [71, 72, 73].map(|seed| {
        let options = zen_expression::lane::RuntimeOptions {
            now: opts.now,
            seed: Some(seed),
            ..Default::default()
        };
        expression
            .evaluate_with(&json!({}), options)
            .unwrap()
            .to_value()
    });
    run.run(
        &input,
        EvaluationOptions {
            trace: true,
            ..opts
        },
    )
    .await;
    for i in 0..3 {
        assert_eq!(json!(run.result(i).unwrap())["cost"], seq[i])
    }
    let loader = Arc::new(MemoryLoader::default());
    for (key, doc) in [
        (
            "base",
            json!({"blocks":[{"id":"m","type":"dataModel","props":{"data":{"name":"person","properties":[{"id":"age","name":"age","type":"number"}]}}},{"id":"a","type":"expression","props":{"data":{"key":"person.a","value":"d().timestamp() + rand(99)"}}}]}),
        ),
        (
            "main",
            json!({"imports":["base"],"blocks":[{"id":"b","type":"expression","props":{"data":{"key":"person.b","value":"person.a + d().timestamp()"}}}]}),
        ),
    ] {
        loader.add(key, serde_json::from_value::<DecisionContent>(doc).unwrap());
    }
    let engine = DecisionEngine::default().with_loader(loader);
    let p = engine.prepare("main", &["person.b".into()]).await.unwrap();
    let mut run = p.session();
    for trace in [true, false] {
        run.run(&input, EvaluationOptions { trace, ..opts }).await;
        for i in 0..3 {
            assert_eq!(
                json!(run.result(i).unwrap())["person"]["b"],
                seq[i].as_i64().unwrap() + 1735689600000i64
            );
        }
    }
}

async fn agrees_with_v1(decision: &Decision, rows: &[Value]) {
    let plan = decision.prepare().await.unwrap();
    let batches = [rows.to_vec(), rows[..1].to_vec(), vec![]];
    let mut run = plan.session();
    for rows in &batches {
        for options in [EvaluationOptions::default(), traced()] {
            run.run(rows, options).await;
            for (i, row) in rows.iter().enumerate() {
                let expected = decision.evaluate(row.into()).await;
                assert_eq!(
                    run.result(i).map(|v| json!(v)).map_err(|e| e.to_string()),
                    expected.map(|r| json!(r.result)).map_err(|e| e.to_string()),
                    "{row}"
                )
            }
        }
    }
}
fn kinds() -> Vec<Value> {
    [
        json!("a"),
        json!("other"),
        json!(5),
        json!(5.0),
        json!(10),
        json!(null),
        json!(true),
        json!({"k":1}),
        json!([1]),
        json!("2024-01-01"),
    ]
    .into_iter()
    .map(|x| json!({"x":x,"y":3,"r":{"keep":1}}))
    .chain([json!({"y":"bad"})])
    .collect()
}
#[tokio::test]
async fn table_classes_keep_kinds_errors_and_overlapping_outputs() {
    for policy in ["first", "collect"] {
        for tests in [
            ["'a'", "5", "null"],
            ["'a', 'b'", "[5..10)", ""],
            ["not in ['a']", "> 5", "true"],
            ["$ == 'a'", "$ + 1 > 5", "len($) > 1"],
            ["", "", ""],
        ] {
            let rule = |i: usize| json!({"_id":i.to_string(),"x":tests[i],"y":if i==1 {"> 2"} else {""},"p":i.to_string(),"q":if i==2 {""} else {"y * 2"}});
            let table = json!({"id":"t","name":"t","type":"decisionTableNode","content":{"hitPolicy":policy,"passThrough":policy=="first","inputs":[{"id":"x","name":"x","field":"x"},{"id":"y","name":"y","field":"y"}],"outputs":[{"id":"p","name":"p","field":"r.p"},{"id":"q","name":"q","field":"r.q"}],"rules":[rule(0),rule(1),rule(2)]}});
            let d = chain(
                vec![input_node(), table, output_node()],
                &[("i", "t", None), ("t", "o", None)],
            );
            agrees_with_v1(&d, &kinds()).await;
        }
    }
}
#[tokio::test]
async fn table_branches_join_when_no_rule_hits() {
    let table = |id: &str, test: &str| json!({"id":id,"name":id,"type":"decisionTableNode","content":{"hitPolicy":"first","passThrough":true,"inputs":[{"id":"x","name":"x","field":"x"}],"outputs":[{"id":"p","name":"p","field":"rate"}],"rules":[{"_id":"1","x":test,"p":"7"}]}});
    let route = json!({"id":"s","name":"s","type":"switchNode","content":{"hitPolicy":"first","statements":[{"id":"yes","condition":"x == 5"},{"id":"no","condition":""}]}});
    let d = chain(
        vec![
            input_node(),
            route,
            table("a", "10"),
            table("b", "'a'"),
            calc("c", "(rate ?? 1) * 2"),
            output_node(),
        ],
        &[
            ("i", "s", None),
            ("s", "a", Some("yes")),
            ("s", "b", Some("no")),
            ("a", "c", None),
            ("b", "c", None),
            ("c", "o", None),
        ],
    );
    agrees_with_v1(&d, &kinds()).await;
}
#[tokio::test]
async fn closures_read_fields_a_loop_only_passed_through() {
    let each = json!({"id":"e","name":"e","type":"expressionNode","content":{"executionMode":"loop","passThrough":true,"inputField":"xs","outputPath":"xs","expressions":[{"id":"g","key":"gross","value":"price * 2"}]}});
    let total = json!({"id":"t","name":"t","type":"expressionNode","content":{"expressions":[
        {"id":"a","key":"sum","value":"sum(map(filter(xs, #.kind == 'k'), #.gross + #.extra.fee))"},
        {"id":"b","key":"any","value":"some(xs, #.kind == want)"},
        {"id":"c","key":"kinds","value":"map(xs, #.kind)"}]}});
    let d = chain(
        vec![input_node(), each, total, output_node()],
        &[("i", "e", None), ("e", "t", None), ("t", "o", None)],
    );
    let item = |kind: Value, price: Value| json!({"kind":kind,"price":price,"extra":{"fee":0.50}});
    agrees_with_v1(
        &d,
        &[
            json!({"want":"k","xs":[item(json!("k"), json!(1)), item(json!("z"), json!(2.0))]}),
            json!({"want":null,"xs":[item(json!(null), json!(1))]}),
            json!({"want":"k","xs":[]}),
            json!({"want":"k","xs":[{"kind":"k","price":3}]}),
            json!({"want":"k","xs":[item(json!("k"), json!("bad"))]}),
        ],
    )
    .await;
}

fn step(id: &str, fields: &[(&str, &str)]) -> Value {
    let list: Vec<_> = (fields.iter())
        .map(|(key, value)| json!({"id":format!("{id}{key}"),"key":key,"value":value}))
        .collect();
    json!({"id":id,"name":id,"type":"expressionNode","content":{"passThrough":true,"expressions":list}})
}
fn call(id: &str, key: &str, attrs: Value) -> Value {
    let mut content = json!({"key":key,"passThrough":true});
    (content.as_object_mut().unwrap()).extend(attrs.as_object().unwrap().clone());
    json!({"id":id,"name":id,"type":"decisionNode","content":content})
}
#[tokio::test]
async fn routes_of_different_length_join_by_field() {
    for policy in ["first", "collect"] {
        let route = json!({"id":"s","name":"s","type":"switchNode","content":{"hitPolicy":policy,"statements":[{"id":"one","condition":"n > 2"},{"id":"two","condition":"n < 5"},{"id":"three","condition":"n == 4"}]}});
        let d = chain(
            vec![
                input_node(),
                route,
                step("a", &[("fee", "n"), ("r.a", "gone"), ("gone", "null")]),
                step("b", &[("r.b", "n / (n - 1)"), ("kept", "null")]),
                step("c", &[("fee", "r.b"), ("r.c", "gone ?? kept")]),
                step("end", &[("all", "[r, fee, gone, kept]")]),
                output_node(),
            ],
            &[
                ("i", "s", None),
                ("s", "a", Some("one")),
                ("s", "b", Some("two")),
                ("b", "c", None),
                ("s", "end", Some("three")),
                ("a", "end", None),
                ("c", "end", None),
                ("end", "o", None),
            ],
        );
        let rows = [
            json!({"n":4,"gone":{"x":1},"r":{"a":{"y":2.0},"z":null}}),
            json!({"n":4,"gone":{"x":1},"r":{"a":{"y":2.0}},"other":null}),
            json!({"n":4,"kept":3.0,"r":null}),
            json!({"n":3,"gone":[1],"r":5}),
            json!({"n":1,"gone":true}),
            json!({"n":9,"r":{"a":{"y":2}}}),
            json!({"n":"bad"}),
            json!({}),
        ];
        agrees_with_v1(&d, &rows).await;
        agrees_with_v1(&d, &rows[..1]).await;
    }
}
#[tokio::test]
async fn calls_pass_their_results_on_by_field() {
    let loader = Arc::new(MemoryLoader::default());
    let model = |nodes: Vec<Value>, edges: &[(&str, &str, Option<&str>)]| {
        let edges: Vec<_> = (edges.iter().enumerate())
            .map(|(i, e)| json!({"id":i.to_string(),"sourceId":e.0,"targetId":e.1,"sourceHandle":e.2}))
            .collect();
        serde_json::from_value::<GraphContent>(json!({"nodes":nodes,"edges":edges})).unwrap()
    };
    let line = [("i", "t", None), ("t", "o", None)];
    let table = json!({"id":"t","name":"t","type":"decisionTableNode","content":{"hitPolicy":"first","inputs":[{"id":"x","name":"x","field":"x"}],"outputs":[{"id":"p","name":"p","field":"rate"},{"id":"q","name":"q","field":"info.tag"}],"rules":[{"_id":"1","x":"> 5","p":"x * 2","q":"'big'"},{"_id":"2","x":"[1..5]","p":"null","q":""}]}});
    let mut plain = step("t", &[("rate", "x / 2"), ("info", "note"), ("x", "null")]);
    plain["content"]["passThrough"] = json!(false);
    let enrich = step("t", &[("rate", "x + 1")]);
    loader.add(
        "table",
        model(vec![input_node(), table, output_node()], &line),
    );
    loader.add(
        "plain",
        model(vec![input_node(), plain, output_node()], &line),
    );
    loader.add(
        "enrich",
        model(vec![input_node(), enrich, output_node()], &line),
    );
    let engine = DecisionEngine::default().with_loader(loader.clone());
    let row = |x: Value, note: Value| json!({"x":x,"note":note,"info":{"old":1},"xs":[{"x":x,"note":note,"info":{"tag":false}},{"x":3,"rate":"prior"}]});
    let rows = [
        row(json!(7), json!({"tag":1})),
        row(json!(2), json!(null)),
        row(json!(0), json!("t")),
        row(json!(6.0), json!([1])),
        json!({"x":1,"xs":[]}),
        json!({"x":8,"xs":[{"x":9},{"x":null}]}),
        json!({"x":8,"xs":[{"x":"bad"}]}),
        json!({"x":8,"xs":null}),
    ];
    let route = json!({"id":"s","name":"s","type":"switchNode","content":{"hitPolicy":"first","statements":[{"id":"yes","condition":"x > 1"},{"id":"no","condition":""}]}});
    for key in ["table", "plain", "enrich"] {
        for attrs in [
            json!({}),
            json!({"outputPath":"info"}),
            json!({"passThrough":false}),
            json!({"passThrough":false,"outputPath":"a.b"}),
            json!({"executionMode":"loop","inputField":"xs","outputPath":"xs"}),
            json!({"executionMode":"loop","inputField":"xs","outputPath":"done","passThrough":false}),
        ] {
            let nodes = vec![
                input_node(),
                route.clone(),
                call("c", key, attrs),
                step("n", &[("rate", "x")]),
                step("end", &[("seen", "[rate, info, x, xs]")]),
                output_node(),
            ];
            let edges = [
                ("i", "s", None),
                ("s", "c", Some("yes")),
                ("s", "n", Some("no")),
                ("c", "end", None),
                ("n", "end", None),
                ("end", "o", None),
            ];
            loader.add("main", model(nodes, &edges));
            let d = engine.get_decision("main").await.unwrap().unwrap();
            agrees_with_v1(&d, &rows).await;
            agrees_with_v1(&d, &rows[..1]).await;
        }
    }
}
#[tokio::test]
async fn only_uncertain_rows_leave_the_columns_for_a_validator() {
    let lines = json!({"type":"array","minItems":1,"items":{"type":"object","required":["sku"],
        "properties":{"sku":{"type":"string"},"n":{"type":"integer","minimum":0},
            "tags":{"type":"array","items":{"type":["string","null"]}}}}});
    let input = json!({"type":"object","required":["price"],"properties":{"price":{"type":"number"},
        "note":{"type":"string"},"lines":lines,"day":{"type":"string","format":"date"}}});
    let output =
        json!({"type":"object","required":["cost"],"properties":{"cost":{"type":"number"}}});
    let loader = Arc::new(MemoryLoader::default());
    loader.add("child", schema_graph(input, output));
    loader.add("main", graph("decisionNode", json!({"key":"child"})));
    let engine = DecisionEngine::default().with_loader(loader);
    let plan = engine.prepare("main", &[]).await.unwrap();
    let line = json!({"sku":"a","n":1,"tags":["x",null]});
    let good = json!({"price":1.5,"note":"x","lines":[line, line],"day":"2024-01-15"});
    let mut rows = vec![good; 64];
    rows[7]["note"] = json!(null);
    rows[9]["lines"][1]["n"] = json!(-1);
    rows[11]["lines"] = json!([]);
    let mut run = plan.session();
    run.enable_diagnostics(true);
    for opts in [traced(), Default::default()] {
        run.run(&rows, opts).await;
        assert_eq!(run.diagnostics().unwrap().validation_fallbacks, 3);
        for (i, row) in rows.iter().enumerate() {
            let expected = engine.evaluate("main", row.into()).await;
            let expected = expected.map(|r| json!(r.result));
            assert_eq!(
                expected.map_err(|e| e.to_string()),
                run.result(i).map(|v| json!(v)).map_err(|e| e.to_string())
            )
        }
    }
}
#[tokio::test]
async fn nested_schemas_are_checked_on_columns() {
    let model = schema_graph(
        json!({"type":"object","required":["owner"],"properties":{
            "price":{"type":"number"},
            "owner":{"type":"object","required":["age","id"],"properties":{"age":{"type":"integer","minimum":18}}},
            "tags":{"type":"array","minItems":1},
            "notes":{"type":"array"}}}),
        json!({"type":"object"}),
    );
    let d = Decision::from(model);
    let good = json!({"price":1,"owner":{"age":20,"id":null},"tags":[1],"notes":[]});
    let mut rows = vec![good.clone(), good];
    let plan = d.prepare().await.unwrap();
    let values: Vec<zen_engine::Variable> = rows.iter().map(Into::into).collect();
    let mut run = plan.session();
    run.enable_diagnostics(true);
    run.run(Column::Any(&values), Default::default()).await;
    assert_eq!(run.diagnostics().unwrap().validation_fallbacks, 0);
    rows.extend([
        json!({"price":1,"owner":{"age":17,"id":1}}),
        json!({"price":1,"owner":{"age":20}}),
        json!({"price":1,"owner":null}),
        json!({"price":1,"owner":[]}),
        json!({"price":1,"owner":{"age":20,"id":1},"tags":[]}),
        json!({"price":1,"owner":{"age":20,"id":1},"notes":{}}),
        json!({"price":1,"owner":{"age":20,"id":1},"notes":null}),
        json!({"price":1}),
    ]);
    agrees_with_v1(&d, &rows).await;
}

fn untimed(mut doc: Value) -> Value {
    match &mut doc {
        Value::Object(fields) => {
            fields.retain(|k, _| k != "perf" && k != "timings");
            fields.values_mut().for_each(|v| *v = untimed(v.take()))
        }
        Value::Array(items) => items.iter_mut().for_each(|v| *v = untimed(v.take())),
        _ => {}
    }
    doc
}

#[tokio::test]
async fn traces_of_a_batch_equal_those_of_single_rows() {
    let table = json!({"id":"t","name":"t","type":"decisionTableNode","content":{
        "hitPolicy":"first","passThrough":true,
        "inputs":[{"id":"i","field":"price"}],"outputs":[{"id":"o","field":"band.name"}],
        "rules":[{"_id":"r1","i":"> 5","o":"'high'"},{"_id":"r2","i":"null","o":"'none'"}]}});
    let each = json!({"id":"e","name":"e","type":"expressionNode","content":{
        "executionMode":"loop","inputField":"lines","outputPath":"lines","passThrough":true,
        "expressions":[{"id":"x","key":"total","value":"qty * 2"},{"id":"y","key":"same","value":"$.total"}]}});
    let sum = json!({"id":"s","name":"sum","type":"expressionNode","content":{"passThrough":true,
        "expressions":[{"id":"a","key":"first","value":"price == null or price + 1 > 0"},
            {"id":"b","key":"copy","value":"lines"},{"id":"c","key":"price","value":"price"}]}});
    let d = chain(
        vec![input_node(), table, each, sum, output_node()],
        &[
            ("i", "t", None),
            ("t", "e", None),
            ("e", "s", None),
            ("s", "o", None),
        ],
    );
    let p = d.prepare_with_steps().await.unwrap();
    let long = "a value which is long enough to be referred to";
    let rows = vec![
        json!({"price":7,"lines":[{"qty":1},{"qty":2},{"qty":3}],"$note":long}),
        json!({"price":null,"lines":[],"note":long}),
        json!({"lines":[{"qty":1.50,"text":"\"\\\n\u{1}é"}],"note":[1,2,3,4,5,6]}),
        json!({"price":1,"lines":[{"qty":1},{"qty":"x"},{"qty":3}]}),
        json!({"price":2,"lines":4}),
        json!({"price":true,"lines":[{"qty":null}]}),
        json!({"price":7,"lines":[{"qty":1},{"qty":1},{"qty":1}],"note":{"a":{"b":null}}}),
    ];
    let empty = Vec::<Value>::new();
    let singles: Vec<_> = rows.iter().map(|row| vec![row.clone()]).collect();
    let mut many = p.session();
    let mut one = p.session();
    let given = |row| EvaluationOptions {
        now: Some("2025-01-01T00:00:00Z".parse().unwrap()),
        seed: Some(7 + row as u64),
        ..traced()
    };
    many.run(&empty, traced()).await;
    assert!(many.trace(0).is_none());
    for _ in 0..2 {
        many.run(&rows, given(0)).await;
        for (i, single) in singles.iter().enumerate() {
            one.run(single, given(i)).await;
            let (a, b) = (many.trace(i).unwrap(), one.trace(0).unwrap());
            let doc = a.document(false);
            envelope::validate(&doc).unwrap();
            assert_eq!(serde_json::to_value(a).unwrap(), doc);
            assert_eq!(untimed(doc), untimed(b.document(false)), "row {i}");
            assert_eq!(many.error(i).is_some(), one.error(0).is_some())
        }
    }
    let nodes = many.trace(0).unwrap().document(false)["nodes"].clone();
    assert_eq!(nodes[1]["output"], json!({"$set":{"/band/name":"high"}}));
    assert_eq!(nodes[1]["rule"]["id"], "r1");
    assert_eq!(nodes[2]["resultColumns"]["total"], json!([2, 4, 6]));
    assert_eq!(
        nodes[3]["results"]["copy"],
        json!([{"qty":1,"same":2,"total":2},{"qty":2,"same":4,"total":4},{"qty":3,"same":6,"total":6}])
    );
    let failed = many.trace(3).unwrap().document(false)["nodes"].clone();
    assert_eq!(failed.as_array().unwrap().len(), 3);
    assert_eq!(failed[2]["failed"], true);
}

#[tokio::test]
async fn a_kept_trace_outlives_the_next_run() {
    let d = chain(
        vec![input_node(), calc("a", "price + 1"), output_node()],
        &[("i", "a", None), ("a", "o", None)],
    );
    let p = d.prepare().await.unwrap();
    let rows = vec![json!({"price":1}), json!({"price":"x"})];
    let next = vec![json!({"price":5})];
    let mut run = p.session();
    run.run(&rows, traced()).await;
    let kept = [0, 1].map(|i| run.trace(i).unwrap().clone());
    let docs = kept.each_ref().map(|t| t.document(false));
    run.run(&next, traced()).await;
    assert!(run.trace(1).is_none());
    assert_eq!(kept.each_ref().map(|t| t.document(false)), docs);
    assert_eq!(docs[0]["nodes"][1]["results"], json!({"cost":2}));
    assert_eq!(docs[1]["nodes"][1]["failed"], true);
    run.run(&next, Default::default()).await;
    assert!(run.trace(0).is_none())
}

#[tokio::test]
async fn nested_forks_pass_columns_through_every_level() {
    let loader = Arc::new(MemoryLoader::default());
    let fork = |nodes: Vec<Value>| {
        let ids = nodes.iter().map(|n| n["id"].as_str().unwrap().to_owned());
        let edges: Vec<_> = ids
            .flat_map(|id| [("i".to_owned(), id.clone()), (id, "o".to_owned())])
            .enumerate()
            .map(|(i, (a, b))| json!({"id":i.to_string(),"sourceId":a,"targetId":b}))
            .collect();
        let nodes = [vec![input_node()], nodes, vec![output_node()]].concat();
        serde_json::from_value::<GraphContent>(json!({"nodes":nodes,"edges":edges})).unwrap()
    };
    loader.add("k3", fork(vec![step("e", &[("leaf", "x + 1")])]));
    for (key, next) in [("k2", "k3"), ("k1", "k2")] {
        let path = |p: &str| json!({"outputPath":p});
        let calls = vec![call("a", next, path("p")), call("b", next, path("q"))];
        loader.add(key, fork(calls));
    }
    let clean = |x: i64| json!({"x":x,"kept":{"deep":null}});
    let rows = [
        clean(1),
        json!({"x":2,"gone":null}),
        json!({"x":3,"p":{"old":1,"q":{"leaf":7}}}),
        json!({"x":4,"p":null,"q":[1],"leaf":{"a":1}}),
        json!({"x":"bad"}),
        json!({"x":5}),
    ];
    for attrs in [
        json!({}),
        json!({"outputPath":"res"}),
        json!({"passThrough":false}),
        json!({"inputField":"kept"}),
        json!({"inputField":"x"}),
    ] {
        loader.add("main", fork(vec![call("top", "k1", attrs)]));
        let engine = DecisionEngine::default().with_loader(loader.clone());
        let d = engine.get_decision("main").await.unwrap().unwrap();
        agrees_with_v1(&d, &rows).await;
        agrees_with_v1(&d, &[clean(1), clean(2)]).await;
    }
}

#[tokio::test]
async fn a_merged_record_shares_the_records_inside() {
    let own = |key: &str, value: &str| {
        let content = json!({"passThrough":true,"expressions":[
            {"id":"copy","key":"r","value":"merge([b, {}])"},
            {"id":"field","key":key,"value":value}
        ]});
        Decision::from(graph("expressionNode", content))
    };
    let inside = "(r = merge([b, {}]); r.p.q = 5; merge([r, {o: b}]))";
    let b = |q: i64| json!({"p":{"q":q}});
    let rows = [json!({"b":b(1)}), json!({"b":b(1)})];
    for (key, value, expected, references) in [
        ("r.p.q", "5", json!({"b":b(5),"r":b(5)}), true),
        ("r.k", "5", json!({"b":b(1),"r":{"p":{"q":1},"k":5}}), false),
        (
            "s",
            inside,
            json!({"b":b(5),"r":b(5),"s":{"p":{"q":5},"o":b(5)}}),
            true,
        ),
    ] {
        let decision = own(key, value);
        let v1 = decision.evaluate((&rows[0]).into()).await.unwrap();
        assert_eq!(shown(&v1.result), expected, "{value}");
        let plan = decision.prepare().await.unwrap();
        let mut run = plan.session();
        run.enable_diagnostics(true);
        run.run(&rows[..], Default::default()).await;
        for i in 0..2 {
            assert_eq!(shown(&run.result(i).unwrap()), expected, "{value}")
        }
        assert_eq!(run.diagnostics().unwrap().references, references, "{value}")
    }
}

#[tokio::test]
async fn a_field_written_under_a_second_name_shows_in_its_source() {
    let content = json!({"passThrough":true,"expressions":[
        {"id":"copy","key":"r","value":"b"},
        {"id":"field","key":"r.a","value":"b.a + 1"},
        {"id":"other","key":"r.x","value":"1"}
    ]});
    let decision = Decision::from(graph("expressionNode", content));
    let plan = decision.prepare().await.unwrap();
    let rows = [json!({"b":{"a":1}}), json!({"b":{"a":2}})];
    let mut run = plan.session();
    for trace in [false, true] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        run.run(&rows[..], options).await;
        for i in 0..rows.len() {
            let b = json!({"a":i + 2,"x":1});
            let expected = json!({"b":b,"r":b});
            assert_eq!(shown(&run.result(i).unwrap()), expected);
        }
    }
}
