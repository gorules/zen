use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use zen_engine::loader::MemoryLoader;
use zen_engine::model::{DecisionContent, GraphContent};
use zen_engine::nodes::custom::{CustomNodeAdapter, CustomNodeRequest};
use zen_engine::nodes::{NodeError, NodeResponse, NodeResult};
use zen_engine::{Decision, EvaluationOptions};
use zen_expression::lane::{Column, Columns, Values};
use zen_expression::Variable;

#[derive(Debug, Default, Clone)]
struct Counts(Arc<Mutex<BTreeMap<String, usize>>>);

impl Counts {
    fn bump(&self, key: &str) {
        if let Ok(mut map) = self.0.lock() {
            *map.entry(key.to_string()).or_default() += 1;
        }
    }

    fn take(&self) -> BTreeMap<String, usize> {
        self.0
            .lock()
            .map(|mut map| std::mem::take(&mut *map))
            .unwrap_or_default()
    }
}

#[derive(Debug)]
struct Adapter(Counts);

impl CustomNodeAdapter for Adapter {
    fn handle(&self, request: CustomNodeRequest) -> Pin<Box<dyn Future<Output = NodeResult> + '_>> {
        Box::pin(async move {
            self.0.bump(&request.node.name);
            let odd = request
                .input
                .dot("x")
                .is_some_and(|x| x.to_value().as_i64().is_some_and(|x| x % 2 == 1));
            let output = match request.node.kind.as_ref() {
                "array" => Variable::from(json!([1, 2])),
                "flaky" if odd => {
                    return Err(NodeError {
                        node_id: request.node.id.clone(),
                        trace: None,
                        source: "odd row".into(),
                    })
                }
                "echo" | "flaky" => request.input.clone(),
                _ => Variable::from(json!({ "seen": true })),
            };
            Ok(NodeResponse {
                output,
                trace_data: None,
            })
        })
    }
}

fn node(id: &str, kind: &str, content: Value) -> Value {
    json!({ "id": id, "name": id, "type": kind, "content": content })
}

fn input(name: &str) -> Value {
    json!({ "id": name, "name": name, "type": "inputNode" })
}

fn output() -> Value {
    json!({ "id": "out", "name": "out", "type": "outputNode" })
}

fn expression(id: &str, fields: &[(&str, &str)]) -> Value {
    let expressions: Vec<Value> = fields
        .iter()
        .enumerate()
        .map(|(i, (key, value))| json!({ "id": format!("{id}-{i}"), "key": key, "value": value }))
        .collect();
    node(id, "expressionNode", json!({ "expressions": expressions }))
}

fn decision(id: &str, key: &str, attributes: Value) -> Value {
    let mut content = json!({ "key": key });
    if let (Some(map), Some(extra)) = (content.as_object_mut(), attributes.as_object()) {
        map.extend(extra.clone());
    }
    node(id, "decisionNode", content)
}

fn custom(id: &str, kind: &str) -> Value {
    node(id, "customNode", json!({ "kind": kind, "config": {} }))
}

fn chain(nodes: Vec<Value>) -> Value {
    let ids: Vec<String> = nodes
        .iter()
        .map(|n| n["id"].as_str().unwrap_or_default().to_string())
        .collect();
    let edges: Vec<Value> = ids
        .windows(2)
        .map(|w| json!({ "id": format!("{}-{}", w[0], w[1]), "sourceId": w[0], "targetId": w[1] }))
        .collect();
    json!({ "nodes": nodes, "edges": edges })
}

struct Scenario {
    name: &'static str,
    graph: Value,
    children: Vec<(&'static str, Value)>,
    planned: bool,
    max_depth: u8,
}

impl Scenario {
    const ROWS: i64 = 6;

    fn all() -> Vec<Scenario> {
        let child = chain(vec![
            input("childIn"),
            expression("c", &[("double", "x * 2"), ("label", "'n' + string(x)")]),
            output(),
        ]);
        vec![
            Scenario {
                name: "plain child",
                graph: chain(vec![
                    input("in"),
                    decision("call", "child", json!({})),
                    output(),
                ]),
                children: vec![("child", child.clone())],
                planned: true,
                max_depth: 10,
            },
            Scenario {
                name: "output path and pass through",
                graph: chain(vec![
                    input("in"),
                    decision(
                        "call",
                        "child",
                        json!({ "transformAttributes": { "outputPath": "res.inner", "passThrough": true } }),
                    ),
                    expression("after", &[("total", "res.inner.double + x")]),
                    output(),
                ]),
                children: vec![("child", child.clone())],
                planned: true,
                max_depth: 10,
            },
            Scenario {
                name: "input field",
                graph: chain(vec![
                    input("in"),
                    expression("wrap", &[("inner.x", "x + 1")]),
                    decision(
                        "call",
                        "child",
                        json!({ "transformAttributes": { "inputField": "inner" } }),
                    ),
                    output(),
                ]),
                children: vec![("child", child.clone())],
                planned: true,
                max_depth: 10,
            },
            Scenario {
                name: "grandchild reads parents through input views",
                graph: chain(vec![
                    input("root"),
                    expression("pre", &[("r", "x * 10"), ("x", "x")]),
                    decision("call", "mid", json!({})),
                    output(),
                ]),
                children: vec![
                    (
                        "mid",
                        chain(vec![
                            input("midIn"),
                            expression("m", &[("x", "x"), ("mid", "x + 1")]),
                            decision("call", "leaf", json!({})),
                            output(),
                        ]),
                    ),
                    (
                        "leaf",
                        chain(vec![
                            input("leafIn"),
                            custom("probe", "echo"),
                            expression(
                                "l",
                                &[
                                    ("fromMid", "$nodes.leafIn.$nodes.m.mid"),
                                    ("fromRoot", "$nodes.leafIn.$nodes.midIn.$nodes.pre.r"),
                                ],
                            ),
                            output(),
                        ]),
                    ),
                ],
                planned: false,
                max_depth: 10,
            },
            Scenario {
                name: "child errors on odd rows",
                graph: chain(vec![
                    input("in"),
                    decision(
                        "call",
                        "flaky",
                        json!({ "transformAttributes": { "outputPath": "res" } }),
                    ),
                    output(),
                ]),
                children: vec![(
                    "flaky",
                    chain(vec![input("flakyIn"), custom("side", "flaky"), output()]),
                )],
                planned: true,
                max_depth: 10,
            },
            Scenario {
                name: "child side effect then parent array",
                graph: chain(vec![
                    input("in"),
                    decision("call", "effect", json!({})),
                    custom("arr", "array"),
                    expression("e", &[("y", "1")]),
                    output(),
                ]),
                children: vec![(
                    "effect",
                    chain(vec![input("effectIn"), custom("inner", "object"), output()]),
                )],
                planned: false,
                max_depth: 10,
            },
            Scenario {
                name: "depth limit",
                graph: chain(vec![
                    input("in"),
                    decision("call", "a", json!({})),
                    output(),
                ]),
                children: vec![
                    (
                        "a",
                        chain(vec![
                            input("aIn"),
                            decision("next", "b", json!({})),
                            output(),
                        ]),
                    ),
                    (
                        "b",
                        chain(vec![
                            input("bIn"),
                            decision("next", "c", json!({})),
                            output(),
                        ]),
                    ),
                    (
                        "c",
                        chain(vec![
                            input("cIn"),
                            expression("e", &[("deep", "x")]),
                            output(),
                        ]),
                    ),
                ],
                planned: false,
                max_depth: 3,
            },
        ]
    }

    fn decision(&self, counts: &Counts) -> Decision {
        let memory = MemoryLoader::default();
        for (key, graph) in &self.children {
            let content: GraphContent = serde_json::from_value(graph.clone()).expect("child");
            memory.add(*key, DecisionContent::Graph(Arc::new(content)));
        }
        Decision::from(Arc::new(
            serde_json::from_value::<GraphContent>(self.graph.clone()).expect("graph"),
        ))
        .with_adapter(Arc::new(Adapter(counts.clone())))
        .with_loader(Arc::new(memory))
        .compiled_engine()
    }

    fn error(error: &zen_engine::EvaluationError) -> String {
        serde_json::to_value(error)
            .map(|v| v.to_string())
            .unwrap_or_else(|_| error.to_string())
    }

    async fn check(&self) -> Vec<String> {
        let counts = Counts::default();
        let decision = self.decision(&counts);
        let options = EvaluationOptions {
            trace: false,
            max_depth: self.max_depth,
            ..Default::default()
        };
        let xs: Vec<i64> = (1..=Self::ROWS).collect();
        let columns = Columns::new(xs.len()).column("x", Column::new(Values::I64(&xs)));
        let contexts: Vec<Variable> = xs
            .iter()
            .map(|x| Variable::from(json!({ "x": x })))
            .collect();
        let mut failures = Vec::new();
        let columnar = decision.evaluate_columns(&columns, options).await;
        let columnar_counts = counts.take();
        if self.planned {
            match zen_engine::diagnostics::plan_verdict(&decision, &columns) {
                Some(Ok(())) => {}
                other => failures.push(format!("{}: not planned: {other:?}", self.name)),
            }
        }
        let mut singles = Vec::new();
        for context in &contexts {
            singles.push(decision.evaluate_with_opts(context.clone(), options).await);
        }
        let single_counts = counts.take();
        let batch = decision.evaluate_batch(&contexts, options).await;
        for (row, (single, batched)) in singles.iter().zip(&batch).enumerate() {
            let want = single
                .as_ref()
                .map(|r| r.result.to_value())
                .map_err(|e| Self::error(e));
            let other = batched
                .as_ref()
                .map(|r| r.result.to_value())
                .map_err(|e| Self::error(e));
            let got = match &columnar.errors[row] {
                Some(error) => Err(Self::error(error)),
                None => Ok(columnar.row(row).to_value()),
            };
            if got != want {
                failures.push(format!(
                    "{} row {row}: columnar {got:?} vs single {want:?}",
                    self.name
                ));
            }
            if other != want {
                failures.push(format!(
                    "{} row {row}: batch {other:?} vs single {want:?}",
                    self.name
                ));
            }
        }
        if columnar_counts != single_counts {
            failures.push(format!(
                "{}: custom calls columnar {columnar_counts:?} vs single {single_counts:?}",
                self.name
            ));
        }
        failures
    }
}

#[tokio::test]
async fn columnar_sub_decisions_match_row_evaluation() {
    let mut failures = Vec::new();
    for scenario in Scenario::all() {
        failures.extend(scenario.check().await);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn observation_keeps_the_child_plan_and_its_row_ownership() {
    let scenario = Scenario {
        name: "child with visible parent and output path",
        graph: chain(vec![
            input("in"),
            decision(
                "call",
                "child",
                json!({"passThrough":true,"outputPath":"nested"}),
            ),
            output(),
        ]),
        children: vec![(
            "child",
            chain(vec![
                input("childIn"),
                expression("calc", &[("doubled", "x * 2")]),
                output(),
            ]),
        )],
        planned: true,
        max_depth: 10,
    };
    let decision = scenario.decision(&Counts::default());
    let xs: Vec<i64> = (0..129).collect();
    let columns = Columns::new(xs.len()).column("x", Column::new(Values::I64(&xs)));
    let plain = decision
        .evaluate_columns(&columns, EvaluationOptions::default())
        .await;
    let observed = decision
        .evaluate_columns(
            &columns,
            EvaluationOptions {
                trace: true,
                ..Default::default()
            },
        )
        .await;
    assert!(plain.traces().is_none());
    assert_eq!(plain.paths().laned, observed.paths().laned);
    assert_eq!(plain.paths().hosted, observed.paths().hosted);
    for (row, &x) in xs.iter().enumerate() {
        let expected = json!({"x":x,"nested":{"doubled":x*2}});
        assert_eq!(plain.row(row).to_value(), expected);
        assert_eq!(observed.row(row).to_value(), expected);
        let trace = observed.trace_json(row).unwrap();
        let _: Value = serde_json::from_str(&trace).unwrap();
        assert!(trace.contains("calc"), "{trace}");
    }
}

#[tokio::test]
async fn repeated_loop_items_keep_their_trace_when_a_sibling_has_more_fields() {
    let mut calc = expression(
        "calc",
        &[("meta", "{source: 'calc', id: id, ok: id != null}")],
    );
    calc["content"]["passThrough"] = json!(true);
    let decision = Scenario {
        name: "repeated item layouts",
        planned: false,
        max_depth: 10,
        graph: chain(vec![
            input("in"),
            decision(
                "call",
                "child",
                json!({"executionMode":"loop","inputField":"items","outputPath":"items"}),
            ),
            output(),
        ]),
        children: vec![("child", chain(vec![input("childIn"), calc, output()]))],
    }
    .decision(&Counts::default());
    let repeated = json!({"items":[{},{"id":1},{"id":1,"meta":{"source":"input"}},{"id":1}]});
    let rows = [
        repeated.clone(),
        json!({"items":[]}),
        json!({"items":[{"id":2}]}),
        repeated,
    ]
    .map(Variable::from);
    let options = EvaluationOptions {
        trace: true,
        ..Default::default()
    };
    let results = decision.evaluate_batch(&rows, options).await;
    let node = |i: usize| {
        let doc = results[i]
            .as_ref()
            .unwrap()
            .trace
            .as_ref()
            .unwrap()
            .as_v1()
            .unwrap()
            .to_value();
        doc["nodes"][1].clone()
    };
    let first = node(0);
    let last = node(3);
    assert_eq!(first["output"], last["output"]);
    assert_eq!(
        first["loop"]["iterationPaths"],
        last["loop"]["iterationPaths"]
    );
    assert_eq!(first["loop"]["path"], last["loop"]["path"]);
    assert_eq!(
        results[1].as_ref().unwrap().result.to_value(),
        json!({"items":[]})
    );
    assert_eq!(
        results[2].as_ref().unwrap().result.to_value()["items"][0]["meta"]["id"],
        2
    );
}

#[tokio::test]
async fn nested_loops_keep_empty_lists_item_order_and_parent_values() {
    let leaf = chain(vec![
        input("line"),
        expression("price", &[("cost", "qty * 7")]),
        output(),
    ]);
    let order = chain(vec![
        input("order"),
        decision(
            "lines",
            "leaf",
            json!({"inputField":"lines","executionMode":"loop","outputPath":"totals","passThrough":true}),
        ),
        output(),
    ]);
    let parent = Scenario {
        name: "two list levels",
        planned: false,
        max_depth: 10,
        graph: chain(vec![
            input("root"),
            decision(
                "orders",
                "order",
                json!({"inputField":"orders","executionMode":"loop","outputPath":"priced"}),
            ),
            output(),
        ]),
        children: vec![("order", order), ("leaf", leaf)],
    }
    .decision(&Counts::default());
    let cases = [
        json!({"orders":[{"id":2,"lines":[{"qty":4},{"qty":1}]},{"id":1,"lines":[]}]}),
        json!({"orders":[]}),
        json!({"orders":[{"id":7,"lines":[{"qty":3}]}]}),
    ];
    let expected = [
        json!({"priced":[{"id":2,"lines":[{"qty":4},{"qty":1}],"totals":[{"qty":4,"cost":28},{"qty":1,"cost":7}]},{"id":1,"lines":[],"totals":[]}]}),
        json!({"priced":[]}),
        json!({"priced":[{"id":7,"lines":[{"qty":3}],"totals":[{"qty":3,"cost":21}]}]}),
    ];
    let rows: Vec<_> = cases
        .iter()
        .cycle()
        .take(129)
        .cloned()
        .map(Variable::from)
        .collect();
    for trace in [false, true] {
        let output = parent
            .evaluate_batch(
                &rows,
                EvaluationOptions {
                    trace,
                    ..Default::default()
                },
            )
            .await;
        for (row, value) in output.into_iter().enumerate() {
            let result = value.unwrap();
            assert_eq!(result.result.to_value(), expected[row % 3]);
            assert_eq!(result.trace.is_some(), trace);
            assert_eq!(rows[row].to_value(), cases[row % 3]);
        }
    }
}

#[tokio::test]
async fn grouped_child_outputs_keep_empty_objects_and_absent_siblings() {
    let child = chain(vec![
        input("in"),
        expression("make", &[("payload.inner", "{}"), ("missing", "null")]),
        output(),
    ]);
    let decision = Scenario {
        name: "empty child objects",
        planned: false,
        max_depth: 10,
        graph: chain(vec![
            input("root"),
            decision(
                "call",
                "child",
                json!({
                    "executionMode":"loop","inputField":"items","outputPath":"result"
                }),
            ),
            output(),
        ]),
        children: vec![("child", child)],
    }
    .decision(&Counts::default());
    let rows = [
        zen_expression::Variable::from(json!({"items":[{"id":1},{"id":2}]})),
        zen_expression::Variable::from(json!({"items":[]})),
    ];
    let output = decision
        .evaluate_batch(
            &rows,
            EvaluationOptions {
                trace: true,
                ..Default::default()
            },
        )
        .await;
    assert_eq!(
        output[0].as_ref().unwrap().result.to_value(),
        json!({"result":[{"payload":{"inner":{}}},{"payload":{"inner":{}}}]})
    );
    assert_eq!(
        output[1].as_ref().unwrap().result.to_value(),
        json!({"result":[]})
    );
}

#[tokio::test]
async fn defaulted_lists_preserve_empty_ranges_and_invalid_rows() {
    let child = chain(vec![
        input("in"),
        expression("calc", &[("n", "qty + 1")]),
        output(),
    ]);
    let parent = Scenario {
        name: "defaulted list",
        planned: false,
        max_depth: 10,
        graph: chain(vec![
            input("root"),
            decision(
                "run",
                "child",
                json!({
                    "inputField":"items ?? []","executionMode":"loop","outputPath":"results"
                }),
            ),
            output(),
        ]),
        children: vec![("child", child)],
    }
    .decision(&Counts::default());
    let rows = [
        json!({}),
        json!({"items":null}),
        json!({"items":[]}),
        json!({"items":4}),
        json!({"items":[{"qty":2},{"qty":0}]}),
    ]
    .map(Variable::from);
    for trace in [false, true] {
        let output = parent
            .evaluate_batch(
                &rows,
                EvaluationOptions {
                    trace,
                    ..Default::default()
                },
            )
            .await;
        for result in &output[..3] {
            assert_eq!(
                result.as_ref().unwrap().result.to_value(),
                json!({"results":[]})
            );
        }
        assert!(output[3].is_err());
        assert_eq!(
            output[4].as_ref().unwrap().result.to_value(),
            json!({"results":[{"n":3},{"n":1}]})
        );
    }
}

#[tokio::test]
async fn child_switch_keeps_branch_fields_in_item_order() {
    let child = json!({
        "nodes":[input("in"),node("sw","switchNode",json!({"hitPolicy":"first","statements":[
            {"id":"hi","condition":"qty > 1"},{"id":"lo","condition":""}
        ]})), expression("a",&[("a","qty + 1")]),expression("b",&[("b","qty * 2")]),output()],
        "edges":[
            {"id":"1","sourceId":"in","targetId":"sw"},
            {"id":"2","sourceId":"sw","sourceHandle":"hi","targetId":"a"},
            {"id":"3","sourceId":"sw","sourceHandle":"lo","targetId":"b"},
            {"id":"4","sourceId":"a","targetId":"out"},
            {"id":"5","sourceId":"b","targetId":"out"}]
    });
    let parent = Scenario {
        name: "loop with a switch",
        planned: false,
        max_depth: 10,
        graph: chain(vec![
            input("input"),
            decision(
                "run",
                "child",
                json!({
                    "inputField":"items","executionMode":"loop","outputPath":"result"
                }),
            ),
            output(),
        ]),
        children: vec![("child", child.clone())],
    }
    .decision(&Counts::default());
    let direct = Scenario {
        name: "read a switched result",
        planned: false,
        max_depth: 10,
        graph: chain(vec![
            input("input"),
            decision("run", "child", json!({"outputPath":"result"})),
            expression("read", &[("mapped", "result.a ?? result.b")]),
            output(),
        ]),
        children: vec![("child", child)],
    }
    .decision(&Counts::default());
    let quantities = [2, 1, 4, 0];
    let input = Columns::new(4).column("qty", Column::new(Values::I64(&quantities)));
    let rows: Vec<_> = (0..65)
        .map(|i| {
            Variable::from(if i % 2 == 0 {
                json!({"items":[{"qty":2},{"qty":1},{"qty":4},{"qty":0}]})
            } else {
                json!({"items":[]})
            })
        })
        .collect();
    for trace in [false, true] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        let columns = direct.evaluate_columns(&input, options).await;
        for (row, n) in [3, 2, 5, 0].into_iter().enumerate() {
            assert_eq!(columns.row(row).to_value(), json!({"mapped":n}));
        }
        for (i, row) in parent
            .evaluate_batch(&rows, options)
            .await
            .into_iter()
            .enumerate()
        {
            let row = row.unwrap();
            assert_eq!(
                row.result.to_value(),
                if i % 2 == 0 {
                    json!({"result":[{"a":3},{"b":2},{"a":5},{"b":0}]})
                } else {
                    json!({"result":[]})
                }
            );
            assert_eq!(row.trace.is_some(), trace);
        }
    }
}

#[tokio::test]
async fn list_default_does_not_swallow_invalid_receiver_errors() {
    let loop_over = |name: &str, source: &str| {
        chain(vec![
            input("input"),
            decision(
                "call",
                name,
                json!({
                    "executionMode":"loop", "inputField":source, "outputPath":"out"
                }),
            ),
            output(),
        ])
    };
    for source in ["xs ?? []", "map(xs ?? [], {n: #.n})"] {
        let graph = Scenario {
            name: "an array in place of a record",
            planned: false,
            max_depth: 10,
            graph: loop_over("middle", "items ?? []"),
            children: vec![
                ("middle", loop_over("inner", source)),
                (
                    "inner",
                    chain(vec![input("in"), expression("e", &[("v", "n")]), output()]),
                ),
            ],
        }
        .decision(&Counts::default());
        let rows = [
            json!({"items":[{}]}),
            json!({"items":[[{}]]}),
            json!({"items":[{"xs":null}]}),
        ]
        .map(Variable::from);
        for trace in [false, true] {
            let options = EvaluationOptions {
                trace,
                ..Default::default()
            };
            let results = graph.evaluate_batch(&rows, options).await;
            for i in [0, 2] {
                assert_eq!(
                    results[i].as_ref().unwrap().result.to_value(),
                    json!({"out":[{"out":[]}]})
                );
            }
            assert!(results[1].is_err(), "{source}");
        }
    }
}
