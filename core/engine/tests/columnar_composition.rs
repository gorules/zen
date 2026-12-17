//! Keep the process-wide movement counters isolated from other engine tests.
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Instant;
use zen_engine::diagnostics;
use zen_engine::loader::MemoryLoader;
use zen_engine::model::{DecisionContent, GraphContent};
use zen_engine::{Decision, EvaluationOptions};
use zen_expression::lane::{Column, Columns, Dictionary, Values};

fn graph(kind: &str, content: Value) -> Arc<GraphContent> {
    Arc::new(
        serde_json::from_value(json!({
            "nodes":[{"id":"in","name":"in","type":"inputNode"},
                {"id":"calc","name":"calc","type":kind,"content":content},
                {"id":"out","name":"out","type":"outputNode"}],
            "edges":[{"id":"a","sourceId":"in","targetId":"calc"},
                      {"id":"b","sourceId":"calc","targetId":"out"}]
        }))
        .unwrap(),
    )
}

fn pair(looped: bool) -> [Decision; 2] {
    pair_with_source(looped.then_some("items"))
}

fn pair_with_source(list: Option<&str>) -> [Decision; 2] {
    let calculation = json!({"expressions":[{"id":"total","key":"total","value":"price * 2"}]});
    let loader = MemoryLoader::default();
    loader.add(
        "child",
        DecisionContent::Graph(graph("expressionNode", calculation.clone())),
    );
    let mut call = json!({"key":"child"});
    let mut inline = calculation;
    if let Some(source) = list {
        for content in [&mut call, &mut inline] {
            content["executionMode"] = json!("loop");
            content["inputField"] = json!(source);
            content["outputPath"] = json!("lines");
        }
    }
    let loader = Arc::new(loader);
    [graph("expressionNode", inline), graph("decisionNode", call)].map(|graph| {
        Decision::from(graph)
            .with_loader(loader.clone())
            .compiled_engine()
    })
}

#[tokio::test]
async fn typed_children_run_once_without_dense_input_gathers() {
    let offsets = [0, 2, 2, 3, 5];
    let prices = [7, 0, -1, 3, 3];
    let fields = [("price", Column::new(Values::I64(&prices)))];
    let item = Column::new(Values::Struct {
        fields: &fields,
        len: prices.len(),
    });
    let list = Column::new(Values::List {
        offsets: &offsets,
        child: Dictionary::Column(&item),
    });
    let input = Columns::new(4).column("items", list);
    let [inline, _] = pair(true);
    for source in [
        "items",
        "(items ?? [])",
        "map(items ?? [], {price: #.price})",
    ] {
        let [_, nested] = pair_with_source(Some(source));
        for trace in [false, true] {
            let options = EvaluationOptions {
                trace,
                ..Default::default()
            };
            let expected = inline.evaluate_columns(&input, options).await;
            diagnostics::movement();
            diagnostics::set_census(true);
            let actual = nested.evaluate_columns(&input, options).await;
            diagnostics::set_census(false);
            let work = diagnostics::movement();
            if source != "items" {
                assert!(
                    work.iter().any(|m| m.operation == "bound list"),
                    "{source} {work:?}"
                );
            }
            let calls = work
                .iter()
                .find(|m| m.operation == "child loop items")
                .expect("columnar child");
            assert_eq!((calls.calls, calls.rows, calls.bytes), (1, 5, 0));
            assert!(
                work.iter().all(|m| !matches!(
                    m.operation,
                    "child loop fallback" | "dense gather" | "child loop result rows"
                )),
                "{work:?}"
            );
            for row in 0..4 {
                assert!(actual.errors[row].is_none(), "{:?}", actual.errors[row]);
                assert_eq!(actual.row(row).to_value(), expected.row(row).to_value());
                assert_eq!(actual.trace_json(row).is_some(), trace);
            }
            assert_eq!(actual.row(1).to_value(), json!({"lines":[]}));
            assert_eq!(
                actual.row(3).to_value(),
                json!({"lines":[{"total":6},{"total":6}]})
            );
        }
    }
    mixed_items().await;
    sibling_calls().await;
}

async fn mixed_items() {
    let loader = MemoryLoader::default();
    loader.add(
        "child",
        DecisionContent::Graph(graph(
            "expressionNode",
            json!({
                "expressions":[{"id":"kind","key":"kind","value":"type($nodes.in)"}]
            }),
        )),
    );
    let parent = Decision::from(graph(
        "decisionNode",
        json!({
            "key":"child","executionMode":"loop","inputField":"items","outputPath":"out"
        }),
    ))
    .with_loader(Arc::new(loader))
    .compiled_engine();
    let lists = [
        zen_expression::Variable::from(json!([{"a":1}, null, 3, [4]])),
        zen_expression::Variable::from(json!([])),
        zen_expression::Variable::from(json!(["end", {}])),
    ];
    let input = Columns::new(3).column("items", Column::new(Values::Any(&lists)));
    for trace in [false, true] {
        diagnostics::movement();
        diagnostics::set_census(true);
        let output = parent
            .evaluate_columns(
                &input,
                EvaluationOptions {
                    trace,
                    ..Default::default()
                },
            )
            .await;
        diagnostics::set_census(false);
        let work = diagnostics::movement();
        assert!(
            work.iter()
                .any(|m| m.operation == "whole child items" && m.rows == 6),
            "{work:?}"
        );
        assert!(!work.iter().any(|m| m.operation == "child loop fallback"));
        for (row, expected) in [
            json!(["object", "null", "number", "array"]),
            json!([]),
            json!(["string", "object"]),
        ]
        .into_iter()
        .enumerate()
        {
            assert!(output.errors[row].is_none(), "{:?}", output.errors[row]);
            let value = output.row(row).to_value();
            let kinds: Vec<_> = value["out"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| &v["kind"])
                .collect();
            assert_eq!(json!(kinds), expected);
            assert_eq!(output.trace_json(row).is_some(), trace);
        }
    }
}

// Use the same isolated process and counter window for the sibling checks.
async fn sibling_calls() {
    let parent: Arc<GraphContent> = Arc::new(serde_json::from_value(json!({
        "nodes":[
            {"id":"in","name":"in","type":"inputNode"},
            {"id":"a","name":"a","type":"decisionNode","content":{"key":"child","outputPath":"left"}},
            {"id":"b","name":"b","type":"decisionNode","content":{"key":"child","outputPath":"right"}},
            {"id":"out","name":"out","type":"outputNode"}],
        "edges":[
            {"id":"1","sourceId":"in","targetId":"a"},
            {"id":"2","sourceId":"in","targetId":"b"},
            {"id":"3","sourceId":"a","targetId":"out"},
            {"id":"4","sourceId":"b","targetId":"out"}]
    })).unwrap());
    let prices = [4, 1, 9];
    let input = Columns::new(3).column("price", Column::new(Values::I64(&prices)));
    for (value, pure) in [("price * 2", true), ("rand(1000000)", false)] {
        let loader = MemoryLoader::default();
        loader.add(
            "child",
            DecisionContent::Graph(graph(
                "expressionNode",
                json!({
                    "expressions":[{"id":"price","key":"total","value":value}]
                }),
            )),
        );
        let root = Decision::from(parent.clone())
            .with_loader(Arc::new(loader))
            .compiled_engine();
        for trace in [false, true] {
            diagnostics::movement();
            diagnostics::set_census(true);
            let output = root
                .evaluate_columns(
                    &input,
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            diagnostics::set_census(false);
            let work = diagnostics::movement();
            let reused = work
                .iter()
                .find(|m| m.operation == "reused child")
                .map_or(0, |m| m.calls);
            assert_eq!(reused, if pure && !trace { 1 } else { 0 }, "{work:?}");
            for (row, price) in prices.iter().enumerate() {
                assert!(output.errors[row].is_none());
                if pure {
                    assert_eq!(
                        output.row(row).to_value(),
                        json!({"left":{"total":price*2},"right":{"total":price*2}})
                    );
                }
                if trace {
                    let doc = output.trace_json(row).unwrap();
                    assert!(doc.contains(r#""a""#) && doc.contains(r#""b""#));
                }
            }
        }
    }
}

// Run separately with the release profile. Compare the same input buffers,
// compiled plans and result shape. Wall clock thresholds do not belong in CI.
#[tokio::test]
#[ignore = "manual composition benchmark"]
async fn inline_vs_compiled_children() {
    for rows in [128, 1024] {
        for looped in [false, true] {
            let width = if looped { 20 } else { 1 };
            let prices: Vec<i64> = (0..rows * width).map(|i| (i % 103) as i64).collect();
            let offsets: Vec<i32> = (0..=rows).map(|i| (i * width) as i32).collect();
            let price = Column::new(Values::I64(&prices));
            let fields = [("price", price)];
            let item = Column::new(Values::Struct {
                fields: &fields,
                len: prices.len(),
            });
            let input = if looped {
                Columns::new(rows).column(
                    "items",
                    Column::new(Values::List {
                        offsets: &offsets,
                        child: Dictionary::Column(&item),
                    }),
                )
            } else {
                Columns::new(rows).column("price", price)
            };
            let decisions = pair(looped);
            let mut samples = [Vec::new(), Vec::new()];
            let mut expected = None;
            for round in 0..=20 {
                for i in [round % 2, 1 - round % 2] {
                    let start = Instant::now();
                    let output = decisions[i]
                        .evaluate_columns(&input, Default::default())
                        .await;
                    let elapsed = start.elapsed().as_nanos();
                    if round == 0 {
                        assert!(output.errors.iter().all(Option::is_none));
                        let values: Vec<_> =
                            (0..rows).map(|at| output.row(at).to_value()).collect();
                        assert_eq!(expected.get_or_insert_with(|| values.clone()), &values);
                    } else {
                        samples[i].push(elapsed);
                        std::hint::black_box(output);
                    }
                }
            }
            let [inline, nested] = samples.map(|mut ns| {
                ns.sort_unstable();
                ns[ns.len() / 2]
            });
            println!("rows={rows} items={width} inline_ns={inline} child_ns={nested}");
        }
    }
}
