use super::*;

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
thread_local! {
    static ISSUED: std::cell::RefCell<Option<Vec<Inst>>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn issued(op: Inst) {
    ISSUED.with_borrow_mut(|log| {
        if let Some(log) = log {
            log.push(op);
        }
    });
}

pub(crate) fn record() {
    ISSUED.with_borrow_mut(|log| *log = Some(Vec::new()));
}

pub(crate) fn instructions() -> Vec<Inst> {
    ISSUED.with_borrow_mut(|log| log.take().unwrap())
}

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
async fn exclusive_arms_rejoin_with_per_row_trace_unless_the_program_reads_history() {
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
            let arms = ops.iter().filter(|op| matches!(op, Inst::Enter(_))).count();
            assert_eq!(arms, if expr.contains('$') { 0 } else { 2 }, "{ops:?}");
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
        ops.iter().filter(|op| matches!(op, Inst::Enter(_))).count(),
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
        assert!(
            matches!(
                ops.as_slice(),
                [Inst::Match(_), Inst::Compute(_), Inst::Commit(_)]
            ),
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
                .filter(|op| matches!(op, Inst::MapCall(_)))
                .count(),
            3,
            "{ops:?}"
        );
        assert!(!ops.iter().any(|op| matches!(op, Inst::Host(_))), "{ops:?}");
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
            .filter(|op| matches!(op, Inst::Invoke(_)))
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
