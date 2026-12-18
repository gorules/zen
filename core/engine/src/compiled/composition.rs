use super::runtime::{
    inspect::{instructions, record, Issued},
    WIDTH,
};
use zen_expression::lane::{Column, Columns, Values};

use crate::{
    loader::MemoryLoader,
    model::{DecisionContent, GraphContent},
    Decision, EvaluationOptions,
};
use serde_json::{json, Value};

pub(crate) fn chain(mut nodes: Vec<Value>) -> Arc<GraphContent> {
    nodes.insert(0, json!({"type":"inputNode","id":"input","name":"input"}));
    nodes.push(json!({"type":"outputNode","id":"output","name":"output"}));
    let edges: Vec<_> = nodes
        .windows(2)
        .enumerate()
        .map(|(i, n)| json!({"id":i.to_string(),"sourceId":n[0]["id"],"targetId":n[1]["id"]}))
        .collect();
    Arc::new(serde_json::from_value(json!({"nodes":nodes,"edges":edges})).unwrap())
}

pub(crate) fn expression(name: &str, value: &str) -> Value {
    json!({"id":name,"name":name,"type":"expressionNode","content":{
        "expressions":[{"id":name,"key":"x","value":value}]}})
}

#[tokio::test]
async fn nested_functions_keep_selections_trace_and_depth_across_tiles() {
    let loader = MemoryLoader::default();
    let call = |key: String| json!({"type":"decisionNode","id":"call","name":"call","content":{"key":key}});
    for depth in (0..5).rev() {
        let mut body = vec![expression("a", "x * 2"), expression("b", "x + 1")];
        if depth < 4 {
            body.push(call(format!("level{}", depth + 1)));
        }
        let key = format!("level{depth}");
        loader.add(key.as_str(), DecisionContent::Graph(chain(body)));
    }
    let graph = Decision::from(chain(vec![
        call("level0".into()),
        expression("after", "x - 1"),
    ]))
    .with_loader(Arc::new(loader))
    .compiled_engine();
    let values: Vec<i64> = (0..(WIDTH + 3) as i64).collect();
    let cols = Columns::new(values.len()).column("x", Column::new(Values::I64(&values)));
    for trace in [false, true] {
        let out = graph
            .evaluate_columns(
                &cols,
                EvaluationOptions {
                    trace,
                    ..Default::default()
                },
            )
            .await;
        assert!(
            out.errors.iter().all(Option::is_none),
            "{:?}",
            out.errors.iter().flatten().next()
        );
        for row in [0, WIDTH - 1, WIDTH, WIDTH + 2] {
            assert_eq!(out.row(row).to_value(), json!({"x":row*32+30}));
            if trace {
                assert_eq!(out.traces().unwrap().len(), values.len());
                let raw = out.trace_json(row).unwrap();
                assert!(raw.contains("call") && raw.contains("after"));
            }
        }
    }
    let one = Columns::new(1).column("x", Column::new(Values::I64(&values[..1])));
    let blocked = graph
        .evaluate_columns(
            &one,
            EvaluationOptions {
                max_depth: 4,
                ..Default::default()
            },
        )
        .await;
    assert!(blocked.errors[0].is_some());
}

#[tokio::test]
async fn projected_arguments_keep_their_scope_when_the_receiver_is_sparse() {
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "compute",
        DecisionContent::Graph(chain(vec![
            expression("add", "(x ?? 0) + 3"),
            expression("mul", "x * 2"),
        ])),
    );
    for field in ["account", "customer.account"] {
        let call = json!({"type":"decisionNode","id":"call","name":"call",
            "content":{"key":"compute","inputField":field,"outputPath":"answer"}});
        let graph = Decision::from(chain(vec![call]))
            .with_loader(loader.clone())
            .compiled_engine();
        let reference = graph.interpreted();
        let values = [3, 1, 5, 2, 7];
        let path = format!("{field}.x");
        for bits in [[0b11111u64], [0b10101u64], [0b11111u64]] {
            let columns = Columns::new(values.len())
                .column(&path, Column::with_validity(Values::I64(&values), &bits, 0));
            for trace in [false, true] {
                let result = graph
                    .evaluate_columns(
                        &columns,
                        EvaluationOptions {
                            trace,
                            ..Default::default()
                        },
                    )
                    .await;
                assert_eq!(
                    crate::compiled::diagnostics::plan_verdict(&graph, &columns),
                    Some(Ok(()))
                );
                for row in 0..values.len() {
                    let expected = reference.evaluate(columns.row(row)).await;
                    assert_eq!(
                        result.errors[row].is_some(),
                        expected.is_err(),
                        "{field} row {row}"
                    );
                    if let Ok(expected) = expected {
                        assert_eq!(
                            result.row(row).to_value(),
                            expected.result.to_value(),
                            "{field} row {row}"
                        );
                    }
                    if trace && result.errors[row].is_none() {
                        assert!(result.trace_json(row).unwrap().contains("call"));
                    }
                }
            }
        }
    }
}

use std::sync::Arc;
fn fork(output: &str, pass: bool) -> Arc<GraphContent> {
    let expr = |name: &str, text: &str| {
        let mut node = expression(name, text);
        node["content"]["passThrough"] = json!(pass);
        node
    };
    Arc::new(
        serde_json::from_value(json!({
            "nodes":[
                {"id":"input","name":"input","type":"inputNode"},
                {"id":"split","name":"split","type":"switchNode","content":{
                    "hitPolicy":"first","statements":[
                        {"id":"positive","condition":"x > 0"},
                        {"id":"other","condition":""}
                    ]}},
                expr("left","100 / x"),
                expr("right","x - 1"),
                expr("result", output),
                {"id":"output","name":"output","type":"outputNode"}
            ],
            "edges":[
                {"id":"1","sourceId":"input","targetId":"split"},
                {"id":"2","sourceId":"split","sourceHandle":"positive","targetId":"left"},
                {"id":"3","sourceId":"split","sourceHandle":"other","targetId":"right"},
                {"id":"4","sourceId":"left","targetId":"result"},
                {"id":"5","sourceId":"right","targetId":"result"},
                {"id":"6","sourceId":"result","targetId":"output"}
            ]
        }))
        .unwrap(),
    )
}

#[tokio::test]
async fn exclusive_arms_rejoin_with_per_row_trace_including_history() {
    let values = [5, 0, -1, 10];
    let columns = Columns::new(values.len()).column("x", Column::new(Values::I64(&values)));
    for (expr, expected) in [
        ("x + 2", [22, 1, 0, 12]),
        ("x + $nodes.input.x", [25, -1, -3, 20]),
    ] {
        let graph = Decision::from(fork(expr, false)).compiled_engine();
        for trace in [false, true, false] {
            record();
            let out = graph
                .evaluate_columns(
                    &columns,
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            let ops = instructions();
            let arms = ops
                .iter()
                .filter(|op| matches!(op, Issued::Selected))
                .count();
            assert_eq!(arms, 2, "{ops:?}");
            assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
            for (row, x) in expected.iter().enumerate() {
                assert_eq!(out.row(row).to_value(), json!({"x":x}));
                if trace {
                    let trace: Value = serde_json::from_str(&out.trace_json(row).unwrap()).unwrap();
                    let nodes = trace["nodes"].as_array().unwrap();
                    let (arm, branch) = if values[row] > 0 {
                        ("left", "positive")
                    } else {
                        ("right", "other")
                    };
                    let ids: Vec<_> = nodes.iter().map(|n| n["id"].as_str().unwrap()).collect();
                    assert_eq!(ids, ["input", "split", arm, "result", "output"]);
                    assert_eq!(nodes[1]["branches"], json!([branch]));
                    assert_eq!(nodes[3]["results"]["x"], json!(x));
                }
            }
        }
    }
}

#[tokio::test]
async fn exclusive_patches_retain_the_actual_row_in_both_trace_readers() {
    use crate::compiled::graph::columnar::Traced;
    let x = [5, 0, -1, 10];
    let tag = [31, 32, 33, 34];
    let columns = Columns::new(x.len())
        .column("x", Column::new(Values::I64(&x)))
        .column("tag", Column::new(Values::I64(&tag)));
    let graph = Decision::from(fork("x + 2", true)).compiled_engine();
    record();
    let out = graph
        .evaluate_columns(
            &columns,
            EvaluationOptions {
                trace: true,
                ..Default::default()
            },
        )
        .await;
    let ops = instructions();
    assert_eq!(
        ops.iter()
            .filter(|op| matches!(op, Issued::Selected))
            .count(),
        2,
        "{ops:?}"
    );
    let Some(Traced::Columns(batch)) = &out.traces else {
        panic!("expected columnar trace")
    };
    for (row, value) in [20, -1, -2, 10].into_iter().enumerate() {
        let arm = json!({"x":value,"tag":tag[row]});
        let joined = json!({"x":value+2,"tag":tag[row]});
        let compact: Value = serde_json::from_str(&out.trace_json(row).unwrap()).unwrap();
        assert_eq!(compact["nodes"][2]["results"]["x"], json!(value));
        assert_eq!(compact["nodes"][3]["results"]["x"], json!(value + 2));
        let level = batch.recorded(row);
        assert_eq!(
            level.records[2].input.to_value(),
            columns.row(row).to_value()
        );
        assert_eq!(level.records[2].output.to_value(), arm);
        assert_eq!(level.records[3].input.to_value(), arm);
        assert_eq!(level.records[3].output.to_value(), joined);
        assert_eq!(out.row(row).to_value(), joined);
    }
}

#[test]
fn conditional_policy_demand_runs_only_the_chosen_writer() {
    use crate::workspace::{EvaluateRequest, Workspace};
    let mut workspace = Workspace::new().compiled_engine();
    let document = json!({"blocks":[
        {"id":"model","type":"dataModel","props":{"data":{"name":"customer","properties":[
            {"id":"score","name":"score","type":"number","array":false,"optional":false}]}}},
        {"id":"double","type":"expression","props":{"data":{
            "key":"customer.high","value":"customer.score * 2"}}},
        {"id":"triple","type":"expression","props":{"data":{
            "key":"customer.low","value":"customer.score * 3"}}},
        {"id":"decision","type":"match","props":{"data":{"key":"customer.out","arms":[
            {"id":"a","condition":"customer.score >= 10","value":"customer.high"},
            {"id":"b","condition":"","value":"customer.low"}]}}}
    ]});
    workspace.set_policy("cut", serde_json::from_value(document).unwrap());
    for (score, value, missing) in [(2, 6, "high"), (10, 20, "low"), (3, 9, "high")] {
        let req = EvaluateRequest {
            policy_path: "cut".into(),
            goals: vec!["customer.out".into()],
            input: json!({"customer":{"score":score}}).into(),
            trace: true,
        };
        record();
        let out: Value = workspace.evaluate(&req).unwrap().output.into();
        let ops = instructions();
        assert_eq!(out["customer"]["out"], value);
        assert!(out["customer"].get(missing).is_none());
        let work: Vec<_> = ops
            .iter()
            .filter(|op| matches!(op, Issued::Choose | Issued::Compute | Issued::Commit))
            .copied()
            .collect();
        assert_eq!(
            work,
            [Issued::Choose, Issued::Compute, Issued::Commit],
            "{ops:?}"
        );
    }
}

#[tokio::test]
async fn mapped_grandchildren_keep_parent_order_and_empty_segments() {
    let loader = Arc::new(MemoryLoader::default());
    let mapped = |id: &str, key: &str, path: &str| {
        json!({
        "type":"decisionNode","id":id,"name":id,"content":{
            "key":key, "executionMode":"loop", "inputField":path, "outputPath":"out"
        }})
    };
    loader.add(
        "leaf",
        DecisionContent::Graph(chain(vec![expression("twice", "x * 2")])),
    );
    loader.add(
        "sub",
        DecisionContent::Graph(chain(vec![mapped("third", "leaf", "xs ?? []")])),
    );
    loader.add(
        "group",
        DecisionContent::Graph(chain(vec![mapped("second", "sub", "items ?? []")])),
    );
    let graph = Decision::from(chain(vec![mapped("first", "group", "groups")]))
        .with_loader(loader)
        .compiled_engine();
    let input = vec![
        json!({"groups":[{"items":[{"xs":[{"x":1},{"x":0}]},{"xs":[]}]},{"items":[]},{}]}).into(),
        json!({"groups":[]}).into(),
        json!({"groups":[{"items":[{},{"xs":[{"x":5}]}]}]}).into(),
    ];
    for trace in [false, true] {
        record();
        let actual = graph
            .evaluate_batch(
                &input,
                EvaluationOptions {
                    trace,
                    ..Default::default()
                },
            )
            .await;
        let ops = instructions();
        assert_eq!(
            ops.iter()
                .filter(|op| matches!(op, Issued::MapCall))
                .count(),
            3,
            "{ops:?}"
        );
        assert!(!ops.iter().any(|op| matches!(op, Issued::Host)), "{ops:?}");
        let expected = graph
            .interpreted()
            .evaluate_batch(&input, Default::default())
            .await;
        for (result, baseline) in actual.iter().zip(expected) {
            assert_eq!(
                result.as_ref().unwrap().result.to_value(),
                baseline.unwrap().result.to_value()
            );
        }
    }
}

#[tokio::test]
async fn ordered_child_calls_apply_only_their_own_date_schema() {
    let decision = |node: Value, schema: Option<&Value>| {
        let mut graph = chain(vec![node]);
        if let Some(schema) = schema {
            Arc::make_mut(&mut graph).nodes[0] = Arc::new(
                serde_json::from_value(json!({
                    "type":"inputNode","id":"input","name":"input",
                    "content":{"schema":schema.to_string()}
                }))
                .unwrap(),
            );
        }
        graph
    };
    let item = json!({
        "type":"object","required":["on"],
        "properties":{"on":{"type":"string","format":"date"}}
    });
    let parent = json!({
        "type":"object","properties":{"days":{"type":"array","items":item}}
    });
    let call = json!({"id":"call","name":"call","type":"decisionNode","content":{
        "key":"child","inputField":"days","executionMode":"loop","outputPath":"flags"
    }});
    // The draw orders mapped calls by ordinal, so each call sees a selection
    // of the parent date values instead of the entire list.
    let child = json!({"id":"calc","name":"calc","type":"expressionNode","content":{
        "expressions":[
            {"id":"kind","key":"kind","value":"type(on)"},
            {"id":"draw","key":"draw","value":"rand(100)"}
        ]
    }});
    let days = json!([{"on":"2025-03-22"},{"on":"2025-03-24"}]);
    let rows: [zen_expression::Variable; 2] =
        [json!({"days":days}).into(), json!({"days":[]}).into()];
    for (schema, kind) in [(None, "string"), (Some(&item), "date")] {
        let loader = Arc::new(MemoryLoader::default());
        loader.add(
            "child",
            DecisionContent::Graph(decision(child.clone(), schema)),
        );
        let graph = Decision::from(decision(call.clone(), Some(&parent)))
            .with_loader(loader)
            .compiled_engine();
        let check = |value: Value| {
            let items = value["flags"].as_array().expect("mapped flags");
            assert_eq!(items.len(), 2);
            for flag in items {
                assert_eq!(flag["kind"], kind, "{value}");
                assert!(flag["draw"].is_number(), "{value}");
            }
        };
        let baseline = graph
            .interpreted()
            .evaluate(rows[0].deep_clone())
            .await
            .unwrap();
        check(baseline.result.to_value());
        for trace in [false, true] {
            let options = EvaluationOptions {
                trace,
                ..Default::default()
            };
            record();
            let batch = graph.evaluate_batch(&rows, options).await;
            assert!(instructions().contains(&Issued::MapCall));
            check(batch[0].as_ref().unwrap().result.to_value());
            assert_eq!(
                batch[1].as_ref().unwrap().result.to_value(),
                json!({"flags":[]})
            );
            let lists = [days.clone().into(), json!([]).into()];
            let columns = Columns::new(2).column("days", Column::new(Values::Any(&lists)));
            let out = graph.evaluate_columns(&columns, options).await;
            assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
            check(out.row(0).to_value());
            assert_eq!(out.row(1).to_value(), json!({"flags":[]}));
        }
    }
}

#[test]
fn differing_tile_schemas_keep_only_observable_nulls() {
    use crate::compiled::{leaf::Leaf, output::OutputColumn, ColumnarOutput};
    let tile = |rows, key: &'static str, explicit| ColumnarOutput {
        rows,
        columns: vec![(
            key.into(),
            OutputColumn::planned(Leaf::nulls(rows), None, explicit),
        )],
        errors: Vec::new(),
        paths: Default::default(),
        traces: None,
    };
    let out = ColumnarOutput::concatenate(vec![
        tile(WIDTH, "omitted", false),
        tile(WIDTH, "retained", true),
        tile(1, "nested.a", false),
    ]);
    assert_eq!(out.row(WIDTH - 1).to_value(), json!({}));
    assert_eq!(out.row(WIDTH).to_value(), json!({"retained":null}));
    assert_eq!(out.row(WIDTH * 2).to_value(), json!({"nested":{"a":null}}));
}

#[tokio::test]
async fn dynamic_calls_use_one_program_snapshot_per_invocation() {
    use crate::loader::{ClosureLoader, LoaderError};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let visits = Arc::new(AtomicUsize::new(0));
    let calls = visits.clone();
    let invoke = |name: &str| {
        json!({"id":"invoke", "name":"invoke", "type":"decisionNode",
        "content":{"key":name,"inputField":"{x: x + 1}"}})
    };
    let sub = Arc::new(DecisionContent::Graph(chain(vec![invoke("leaf")])));
    let leaf = Arc::new(DecisionContent::Graph(chain(vec![expression(
        "double", "x * 2",
    )])));
    let loader = ClosureLoader::new(move |key: String| {
        let result = match key.as_str() {
            "sub" => Ok(sub.clone()),
            "leaf" if calls.fetch_add(1, Ordering::Relaxed) > 0 => Ok(leaf.clone()),
            _ => Err(LoaderError::NotFound(key)),
        };
        std::future::ready(result)
    });
    let graph = Decision::from(chain(vec![invoke("sub")]))
        .with_loader(Arc::new(loader))
        .compiled_engine();
    let input = [json!({"x": 5}).into(), json!({"x": 7}).into()];
    let results = graph.evaluate_batch(&input, Default::default()).await;
    assert!(results.iter().all(Result::is_err));
    assert_eq!(visits.load(Ordering::Relaxed), 1);
    record();
    let results = graph.evaluate_batch(&input, Default::default()).await;
    assert_eq!(visits.load(Ordering::Relaxed), 2);
    assert_eq!(
        results[0].as_ref().unwrap().result.to_value(),
        json!({"x":14})
    );
    assert_eq!(
        results[1].as_ref().unwrap().result.to_value(),
        json!({"x":18})
    );
    assert_eq!(
        instructions()
            .iter()
            .filter(|op| matches!(op, Issued::Call))
            .count(),
        2
    );
}

#[test]
fn record_output_keeps_column_access_after_tiling() {
    use crate::compiled::{
        leaf::{Bits, Leaf, Records},
        output::OutputColumn,
        ColumnarOutput,
    };
    let tile = |value: i64| {
        let list = Records::new(
            2,
            vec![0, 0, 1],
            Bits::ones(2),
            vec![(
                "x".into(),
                Leaf::Any(vec![json!(value).into()].into()),
                Bits::ones(1).into(),
            )],
            None,
        );
        ColumnarOutput {
            rows: 2,
            columns: vec![(
                "items".into(),
                OutputColumn::planned(Leaf::Records(std::rc::Rc::new(list)), None, false),
            )],
            errors: Vec::new(),
            paths: Default::default(),
            traces: None,
        }
    };
    let out = ColumnarOutput::concatenate(vec![tile(1), tile(2)]);
    let view = out.columns[0].1.records().unwrap();
    assert_eq!(view.offsets, &[0, 0, 1, 1, 2]);
    assert_eq!(out.row(3).to_value(), json!({"items":[{"x":2}]}));
}

#[tokio::test]
async fn diagnostic_layout_cannot_replace_a_missing_call_target() {
    let graph = Decision::from(chain(vec![json!({
        "id":"invoke","name":"invoke","type":"decisionNode",
        "content":{"key":"missing","inputField":"{ x: x + 1 }"}
    })]))
    .compiled_engine();
    let columns = Columns::new(1).column("x", Column::new(Values::I64(&[1])));
    let _ = crate::compiled::diagnostics::plan_verdict(&graph, &columns);
    let out = graph.evaluate_columns(&columns, Default::default()).await;
    assert!(out.errors[0].is_some());
}

#[tokio::test]
async fn sparse_loop_patches_append_new_fields_in_observable_order() {
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "set",
        DecisionContent::Graph(chain(vec![expression("assign", "9")])),
    );
    let input = json!({"items":[{"x":1,"y":2},{"y":3}]});
    for mut node in [
        expression("assign", "9"),
        json!({"id":"invoke","name":"invoke","type":"decisionNode","content":{"key":"set"}}),
    ] {
        node["content"]["passThrough"] = json!(true);
        node["content"]["executionMode"] = json!("loop");
        node["content"]["inputField"] = json!("items");
        node["content"]["outputPath"] = json!("out");
        let graph = Decision::from(chain(vec![node, expression("order", "map(out, keys(#))")]))
            .with_loader(loader.clone())
            .compiled_engine();
        let expected = graph
            .interpreted()
            .evaluate(input.clone().into())
            .await
            .unwrap()
            .result
            .to_value();
        assert_eq!(expected, json!({"x":[["x","y"],["y","x"]]}));
        let result = graph
            .evaluate_batch(
                &[input.clone().into(), input.clone().into()],
                Default::default(),
            )
            .await;
        for row in result {
            assert_eq!(row.unwrap().result.to_value(), expected);
        }
    }
}

#[tokio::test]
async fn discovery_is_bounded_for_a_loader_that_generates_new_keys() {
    use crate::loader::ClosureLoader;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let visits = Arc::new(AtomicUsize::new(0));
    let calls = visits.clone();
    let invoke = |name: String| {
        json!({"id":"invoke","name":"invoke","type":"decisionNode",
        "content":{"key":name}})
    };
    let loader = ClosureLoader::new(move |key: String| {
        let n = key.parse::<usize>().unwrap();
        assert!(calls.fetch_add(1, Ordering::Relaxed) < 4);
        std::future::ready(Ok(Arc::new(DecisionContent::Graph(chain(vec![invoke(
            (n + 1).to_string(),
        )])))))
    });
    let graph = Decision::from(chain(vec![invoke("1".into())]))
        .with_loader(Arc::new(loader))
        .compiled_engine();
    let actual = graph
        .evaluate_with_opts(
            json!({"x":1}).into(),
            EvaluationOptions {
                max_depth: 3,
                ..Default::default()
            },
        )
        .await;
    assert!(actual.is_err());
    assert_eq!(visits.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn repeated_calls_keep_both_observations_and_share_only_pure_work() {
    use crate::compiled::graph::columnar::Traced;
    use crate::compiled::trace::collect::Fact;
    use std::rc::Rc;
    let parent: Arc<GraphContent> = Arc::new(serde_json::from_value(json!({
        "nodes":[
            {"id":"input","name":"input","type":"inputNode"},
            {"id":"left","name":"left","type":"decisionNode","content":{"key":"child","outputPath":"a"}},
            {"id":"right","name":"right","type":"decisionNode","content":{"key":"child","outputPath":"b"}},
            {"id":"output","name":"output","type":"outputNode"}
        ],
        "edges":[
            {"id":"1","sourceId":"input","targetId":"left"},
            {"id":"2","sourceId":"input","targetId":"right"},
            {"id":"3","sourceId":"left","targetId":"output"},
            {"id":"4","sourceId":"right","targetId":"output"}
        ]
    })).unwrap());
    for (text, pure) in [("x + 1", true), ("x + rand(1000)", false)] {
        let loader = MemoryLoader::default();
        loader.add(
            "child",
            DecisionContent::Graph(chain(vec![expression("plus", text)])),
        );
        loader.add("siblings", DecisionContent::Graph(parent.clone()));
        let graph = Decision::from(chain(vec![json!({
            "id":"root","name":"root","type":"decisionNode","content":{"key":"siblings"}
        })]))
        .with_loader(Arc::new(loader))
        .compiled_engine();
        let x = [1i64, 7, 12];
        let columns = Columns::new(x.len()).column("x", Column::new(Values::I64(&x)));
        let out = graph
            .evaluate_columns(
                &columns,
                EvaluationOptions {
                    trace: true,
                    ..Default::default()
                },
            )
            .await;
        let Some(Traced::Columns(batch)) = &out.traces else {
            panic!("expected columnar trace")
        };
        for (row, x) in x.into_iter().enumerate() {
            let caller = batch.recorded(row);
            let Fact::Sub {
                level,
                reused: false,
            } = &caller.records[1].fact
            else {
                panic!("expected the nested sibling graph");
            };
            let calls: Vec<_> = level
                .records
                .iter()
                .filter_map(|r| match &r.fact {
                    Fact::Sub { level, reused } => Some((level, *reused)),
                    _ => None,
                })
                .collect();
            assert_eq!(calls.len(), 2);
            assert_eq!(
                calls.iter().filter(|(_, reused)| *reused).count(),
                usize::from(pure)
            );
            assert_eq!(Rc::ptr_eq(calls[0].0, calls[1].0), pure);
            let json: Value = serde_json::from_str(&out.trace_json(row).unwrap()).unwrap();
            let nodes = json["nodes"][1]["sub"]["nodes"].as_array().unwrap();
            assert_eq!(nodes.iter().filter(|n| n.get("sub").is_some()).count(), 2);
            for (record, node) in level.records.iter().zip(nodes) {
                if let Fact::Sub { reused: true, .. } = &record.fact {
                    let children = node["sub"]["nodes"].as_array().unwrap();
                    assert!(children.iter().all(|n| n["perf"] == 0));
                }
            }
            if pure {
                assert_eq!(
                    out.row(row).to_value(),
                    json!({"a":{"x":x+1},"b":{"x":x+1}})
                );
            }
        }
    }
}

// V1 revisits the surviving graph after pruning, retaining the execution
// history of nodes it already evaluated. Check the visible order as well
// as the returned data, including a failure in just one batch row.
mod traversal {
    use super::*;
    use crate::compiled::trace::GraphResult;
    use crate::EvaluationError;

    fn input() -> Value {
        json!({"id":"I","name":"I","type":"inputNode"})
    }

    fn output() -> Value {
        json!({"id":"Out","name":"Out","type":"outputNode"})
    }

    fn sink(name: &str, source: &str) -> Value {
        json!({"id":name,"name":name,"type":"expressionNode","content":{
            "expressions":[{"id":name,"key":name,"value":source}]
        }})
    }

    fn missing() -> Value {
        json!({"id":"B","name":"B","type":"decisionNode","content":{"key":"missing"}})
    }

    fn edge(from: &str, to: &str) -> Value {
        json!({"id":format!("{from}-{to}"),"sourceId":from,"targetId":to})
    }

    fn arm(handle: &str, to: &str) -> Value {
        let mut link = edge("S", to);
        link["sourceHandle"] = json!(handle);
        link
    }

    fn node_id(error: &EvaluationError) -> String {
        let EvaluationError::NodeError { node_id, .. } = error else {
            panic!("expected a node error, got {error:?}")
        };
        node_id.to_string()
    }

    fn order(doc: Value) -> Vec<String> {
        let mut nodes: Vec<_> = match doc.get("nodes").and_then(Value::as_array) {
            Some(nodes) => nodes.iter().collect(),
            None => doc.as_object().unwrap().values().collect(),
        };
        if doc.get("nodes").is_none() {
            nodes.sort_by_key(|node| node["order"].as_u64().unwrap());
        }
        nodes
            .iter()
            .map(|node| node["id"].as_str().unwrap().to_owned())
            .collect()
    }

    fn observed(row: &GraphResult) -> (Result<Value, String>, Option<Vec<String>>) {
        match row {
            Ok(response) => (
                Ok(response.result.to_value()),
                response
                    .trace
                    .as_ref()
                    .map(|trace| order(serde_json::to_value(trace).unwrap())),
            ),
            Err(error) => {
                let EvaluationError::NodeError { trace, .. } = &**error else {
                    panic!("unexpected error {error:?}")
                };
                (
                    Err(node_id(error)),
                    trace.as_ref().map(|trace| order(trace.to_value())),
                )
            }
        }
    }

    async fn compare(
        nodes: Vec<Value>,
        edges: Vec<Value>,
        xs: &[i64],
        expected: &[Result<Value, &str>],
    ) {
        let source: GraphContent = serde_json::from_value(json!({
            "nodes":nodes,"edges":edges
        }))
        .unwrap();
        let reference = Decision::from(source).with_loader(Arc::new(MemoryLoader::default()));
        let compiled = reference.compiled_engine();
        let mut columns = Columns::new(expected.len());
        if !xs.is_empty() {
            assert_eq!(xs.len(), expected.len());
            columns = columns.column("x", Column::new(Values::I64(xs)));
        }
        let inputs: Vec<_> = (0..expected.len()).map(|row| columns.row(row)).collect();
        for trace in [false, true] {
            let options = EvaluationOptions {
                trace,
                ..Default::default()
            };
            let old = reference.evaluate_batch(&inputs, options).await;
            let batch = compiled.evaluate_batch(&inputs, options).await;
            let native = compiled.evaluate_columns(&columns, options).await;
            for row in 0..expected.len() {
                let label = format!("trace={trace}, row={row}, edges={edges:?}");
                let want = observed(&old[row]);
                assert_eq!(
                    want.0,
                    expected[row].clone().map_err(str::to_owned),
                    "{label}"
                );
                assert_eq!(want.1.is_some(), trace, "{label}");
                assert_eq!(observed(&batch[row]), want, "batch {label}");
                let single = compiled
                    .evaluate_with_opts(inputs[row].deep_clone(), options)
                    .await;
                assert_eq!(observed(&single), want, "single {label}");
                let value = match &native.errors[row] {
                    Some(error) => Err(node_id(error)),
                    None => Ok(native.row(row).to_value()),
                };
                let ids = native
                    .trace_json(row)
                    .map(|raw| order(serde_json::from_str(&raw).unwrap()));
                assert_eq!((value, ids), want, "columns {label}");
            }
        }
    }

    #[tokio::test]
    async fn output_retains_only_sinks_visited_before_termination() {
        for bonus_first in [true, false] {
            let mut edges = vec![edge("I", "bonus"), edge("I", "Out")];
            if !bonus_first {
                edges.reverse();
            }
            let result = if bonus_first {
                json!({"bonus":1})
            } else {
                json!({})
            };
            compare(
                vec![input(), sink("bonus", "1"), output()],
                edges,
                &[],
                &[Ok(result)],
            )
            .await;
        }
    }

    #[tokio::test]
    async fn an_output_with_a_successor_terminates_but_never_contributes_to_the_merge() {
        for bonus_first in [true, false] {
            let mut edges = vec![edge("I", "bonus"), edge("I", "Out"), edge("Out", "B")];
            if !bonus_first {
                edges.reverse();
            }
            let result = if bonus_first {
                json!({"bonus":1})
            } else {
                json!({})
            };
            compare(
                vec![input(), sink("bonus", "1"), output(), missing()],
                edges,
                &[7],
                &[Ok(result)],
            )
            .await;
        }
    }

    #[tokio::test]
    async fn a_pruned_join_cannot_fault_a_row_that_reaches_output_first() {
        let switch = json!({"id":"S","name":"S","type":"switchNode","content":{
            "hitPolicy":"first","statements":[
                {"id":"yes","condition":"x > 0"},{"id":"no","condition":""}
            ]
        }});
        for switch_first in [true, false] {
            for output_arm_first in [false, true] {
                let mut edges = vec![edge("I", "S"), edge("I", "B")];
                if !switch_first {
                    edges.reverse();
                }
                let mut arms = [arm("no", "J"), arm("yes", "Out")];
                if output_arm_first {
                    arms.reverse();
                }
                edges.extend(arms);
                edges.push(edge("B", "J"));
                // When B is scheduled before S, the switch cannot rescue
                // either row from a call that has already failed.
                let yes = if switch_first {
                    Ok(json!({"x":3}))
                } else {
                    Err("B")
                };
                compare(
                    vec![input(), switch.clone(), missing(), sink("J", "2"), output()],
                    edges,
                    &[3, 0],
                    &[yes, Err("B")],
                )
                .await;
            }
        }
    }

    #[tokio::test]
    async fn a_pruned_choice_is_traced_but_not_published_in_history() {
        let switch = json!({"id":"S","name":"S","type":"switchNode","content":{
            "hitPolicy":"first","statements":[{"id":"high","condition":"x > 10"},
                {"id":"unconnected","condition":"x == 8"}]
        }});
        compare(
            vec![
                input(),
                switch,
                sink("used", "1"),
                sink("bonus", "$nodes.S.x ?? -1"),
            ],
            vec![edge("I", "S"), arm("high", "used"), edge("I", "bonus")],
            &[7, 8, 15],
            &[
                Ok(json!({"bonus":-1})),
                Ok(json!({"bonus":-1})),
                Ok(json!({"bonus":15,"used":1})),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn a_switch_without_hits_prunes_both_directions_and_keeps_sibling_sinks() {
        for reverse in [false, true] {
            let switch = json!({"id":"S","name":"S","type":"switchNode","content":{
                "hitPolicy":"first","statements":[{"id":"high","condition":"prefix > 10"}]
            }});
            let mut edges = vec![
                edge("I", "prefix"),
                edge("prefix", "S"),
                arm("high", "B"),
                edge("B", "tail"),
                edge("I", "bonus"),
                edge("I", "extra"),
            ];
            if reverse {
                edges.reverse();
            }
            compare(
                vec![
                    input(),
                    sink("prefix", "7"),
                    switch,
                    missing(),
                    sink("tail", "99"),
                    sink("bonus", "1"),
                    sink("extra", "2"),
                ],
                edges,
                &[],
                &[Ok(json!({"bonus":1,"extra":2}))],
            )
            .await;
        }
    }
}

#[tokio::test]
async fn projected_patches_keep_shared_receivers_but_delete_independent_nulls() {
    use zen_expression::Variable;
    let nulls = [Variable::Null, Variable::Null];
    let input = Columns::new(2)
        .column("flag", Column::new(Values::I64(&[1, 0])))
        .column("customer.profile.id", Column::new(Values::I64(&[1, 2])))
        .column("customer.profile.keep", Column::new(Values::Any(&nulls)));
    for selector in ["customer", "customer ?? {}", ""] {
        for (key, source) in [
            ("profile", "profile"),
            ("other", "profile"),
            ("profile", "{id: profile.id, keep: null}"),
            (
                "profile",
                "profile.id == 1 ? profile : {id: profile.id, keep: null}",
            ),
        ] {
            let mut formula = source.to_string();
            if selector.is_empty() {
                formula = source
                    .replace("profile.id == 1", "flag == 1")
                    .replace("profile", "customer.profile");
            }
            let mut node = json!({"type":"expressionNode","id":"write","name":"write","content":{
                "inputField":selector, "outputPath":"customer", "passThrough":true,
                "expressions":[{"id":"read","key":key,"value":formula}]
            }});
            if selector.is_empty() {
                node["content"]
                    .as_object_mut()
                    .unwrap()
                    .remove("inputField");
            }
            let graph = Decision::from(chain(vec![node])).compiled_engine();
            for trace in [false, true] {
                let out = graph
                    .evaluate_columns(
                        &input,
                        EvaluationOptions {
                            trace,
                            ..Default::default()
                        },
                    )
                    .await;
                for row in 0..2 {
                    let expected = graph
                        .interpreted()
                        .evaluate(input.row(row))
                        .await
                        .unwrap()
                        .result;
                    assert!(out.errors[row].is_none());
                    assert_eq!(
                        out.row(row).to_value(),
                        expected.to_value(),
                        "{selector} {key} {source} {row} {trace}"
                    );
                    assert_eq!(out.trace_json(row).is_some(), trace);
                }
            }
        }
    }
}

#[tokio::test]
async fn patching_an_identity_child_keeps_the_nested_receiver_in_each_layout() {
    use zen_expression::{lane::Dictionary, Variable};
    let nulls = [Variable::Null, Variable::Null];
    let fields = [
        ("id", Column::new(Values::I64(&[1, 2]))),
        ("keep", Column::new(Values::Any(&nulls))),
    ];
    let members = [(
        "profile",
        Column::new(Values::Struct {
            fields: &fields,
            len: 2,
        }),
    )];
    let item = Column::new(Values::Struct {
        fields: &members,
        len: 2,
    });
    let items = Column::new(Values::List {
        offsets: &[0, 1, 2],
        child: Dictionary::Column(&item),
    });
    let child = chain(vec![
        json!({"type":"expressionNode","id":"project","name":"project","content":{
            "expressions":[{"id":"x","key":"profile","value":"profile"}]
        }}),
    ]);
    let loader = Arc::new(MemoryLoader::default());
    loader.add("child", DecisionContent::Graph(child));
    for (source, input) in [
        (
            json!({"key":"child","passThrough":true}),
            Columns::new(2)
                .column("profile.id", Column::new(Values::I64(&[1, 2])))
                .column("profile.keep", Column::new(Values::Any(&nulls))),
        ),
        (
            json!({"key":"child","passThrough":true}),
            Columns::new(2).column(
                "profile",
                Column::new(Values::Dict {
                    keys: &[0, 1],
                    values: Dictionary::Column(&members[0].1),
                }),
            ),
        ),
        (
            json!({"key":"child","inputField":"items","executionMode":"loop","passThrough":true}),
            Columns::new(2).column("items", items),
        ),
    ] {
        let invoke = json!({"type":"decisionNode","id":"call","name":"call","content":source});
        let graph = Decision::from(chain(vec![invoke]))
            .with_loader(loader.clone())
            .compiled_engine();
        for trace in [false, true] {
            let out = graph
                .evaluate_columns(
                    &input,
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            for row in 0..2 {
                let expected = graph.interpreted().evaluate(input.row(row)).await.unwrap();
                assert!(out.errors[row].is_none());
                assert_eq!(
                    out.row(row).to_value(),
                    expected.result.to_value(),
                    "{source} row {row}"
                );
            }
        }
    }
}
