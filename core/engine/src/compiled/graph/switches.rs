use super::Content;
use crate::{model::GraphContent, Decision, EvaluationOptions, Variable};
use serde_json::json;
use zen_expression::lane::{Column, Columns, Values};

fn graph(policy: &str, conditions: &[&str]) -> GraphContent {
    let mut nodes = vec![
        json!({"id":"in","name":"in","type":"inputNode"}),
        json!({"id":"out","name":"out","type":"outputNode"}),
    ];
    let mut edges = vec![json!({"id":"start","sourceId":"in","targetId":"sw"})];
    let mut statements = Vec::new();
    for (at, condition) in conditions.iter().enumerate() {
        let id = format!("arm{at}");
        statements.push(json!({"id":id,"condition":condition}));
        nodes.push(json!({"type":"expressionNode","id":id,"name":id,"content":{
            "expressions":[{"id":"read","key":id,"value":"base.rate"}]}}));
        edges.push(json!({"id":id,"sourceId":"sw","targetId":id,"sourceHandle":id}));
        edges.push(json!({"id":format!("end{at}"),"sourceId":id,"targetId":"out"}));
    }
    nodes.push(json!({"type":"switchNode","id":"sw","name":"sw","content":{
        "hitPolicy":policy,"statements":statements}}));
    serde_json::from_value(json!({"nodes":nodes,"edges":edges})).unwrap()
}

#[test]
fn one_choice_retains_predicate_order_and_draw_barriers() {
    use crate::compiled::runtime::{Op, Test};
    for policy in ["first", "collect"] {
        let source = graph(policy, &["x == 0", "x == 1", "", "rand(100) > 50"]);
        let plan = Content::of(&source).prepare();
        let graph = plan.graph().ok().unwrap();
        let mut choices = graph
            .body
            .steps
            .iter()
            .filter_map(|step| match &step.action.op {
                Op::Choose(choice) => Some(choice),
                _ => None,
            });
        let choice = choices.next().unwrap();
        assert!(choices.next().is_none());
        assert_eq!(choice.first, policy == "first");
        assert!(matches!(choice.tests.as_slice(),
            [Test::Expr(a), Test::Expr(b), Test::Always, Test::Expr(draw)]
                if !a.lane().program().draws && !b.lane().program().draws && draw.lane().program().draws
        ));
    }
}

async fn compare(policy: &str, conditions: &[&str]) {
    let graph = Decision::from(graph(policy, conditions)).compiled_engine();
    let xs: Vec<i64> = (0..71).map(|row| row % 3).collect();
    let inputs: Vec<Variable> = xs
        .iter()
        .map(|x| json!({"x":x,"base":{"rate":2}}).into())
        .collect();
    let base: Vec<Variable> = xs.iter().map(|_| json!({"rate":2}).into()).collect();
    let cols = Columns::new(xs.len())
        .column("x", Column::new(Values::I64(&xs)))
        .column("base", Column::new(Values::Any(&base)));
    let reference = graph
        .interpreted()
        .evaluate_batch(&inputs, EvaluationOptions::default())
        .await;
    for trace in [false, true] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        let batch = graph.evaluate_batch(&inputs, options).await;
        let output = graph.evaluate_columns(&cols, options).await;
        for (row, expected) in reference.iter().enumerate() {
            let expected = expected.as_ref().unwrap().result.to_value();
            assert_eq!(batch[row].as_ref().unwrap().result.to_value(), expected);
            assert!(output.errors[row].is_none());
            assert_eq!(output.row(row).to_value(), expected, "{policy} row {row}");
            assert_eq!(base[row].to_value(), json!({"rate":2}));
            if row < 3 {
                let single = graph
                    .evaluate_with_opts(inputs[row].deep_clone(), options)
                    .await;
                assert_eq!(single.unwrap().result.to_value(), expected);
            }
        }
    }
}

#[tokio::test]
async fn competing_replacements_share_the_same_implicit_record() {
    let source = json!({
        "nodes":[
            {"id":"i","name":"input","type":"inputNode"},
            {"id":"sw","name":"sw","type":"switchNode","content":{
                "hitPolicy":"collect","statements":[
                    {"id":"a","condition":"true"},{"id":"b","condition":"base.rate > 1"}
                ]
            }},
            {"id":"a","name":"a","type":"expressionNode","content":{
                "expressions":[{"id":"a","key":"a","value":"base"}]
            }},
            {"id":"b","name":"b","type":"expressionNode","content":{
                "expressions":[{"id":"b","key":"b","value":"base"}]
            }},
            {"id":"o","name":"output","type":"outputNode"}
        ],
        "edges":[
            {"id":"start","sourceId":"i","targetId":"sw"},
            {"id":"a","sourceId":"sw","sourceHandle":"a","targetId":"a"},
            {"id":"b","sourceId":"sw","sourceHandle":"b","targetId":"b"},
            {"id":"endA","sourceId":"a","targetId":"o"},
            {"id":"endB","sourceId":"b","targetId":"o"}
        ]
    });
    for delayed in [false, true] {
        let mut graph = source.clone();
        if delayed {
            // The first reader on each arm carries base but does not
            // mention it. The competing reads happen one stage later.
            for arm in ["a", "b"] {
                let stage = format!("before-{arm}");
                graph["nodes"].as_array_mut().unwrap().push(json!({
                    "id":stage, "name":stage, "type":"expressionNode",
                    "content":{"passThrough":true, "expressions":[
                        {"id":"aux","key":"aux","value":"1"}
                    ]}
                }));
                let edges = graph["edges"].as_array_mut().unwrap();
                let edge = edges.iter_mut().find(|edge| edge["id"] == arm).unwrap();
                edge["targetId"] = json!(stage);
                edges.push(json!({"id":stage, "sourceId":stage, "targetId":arm}));
            }
        }
        let content: GraphContent = serde_json::from_value(graph).unwrap();
        let graph = Decision::from(content).compiled_engine();
        let input = Columns::new(3).column("base.rate", Column::new(Values::I64(&[1, 2, 3])));
        for trace in [false, true] {
            let output = graph
                .evaluate_columns(
                    &input,
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            assert!(
                output.errors.iter().all(Option::is_none),
                "{:?}",
                output.errors
            );
            assert_eq!(output.row(0).to_value(), json!({"a":{"rate":1}}));
            for row in [1, 2] {
                let before = output.trace_json(row);
                let value = output.row(row);
                value.dot("a").unwrap().dot_insert("rate", json!(91).into());
                assert_eq!(value.to_value()["b"]["rate"], 91);
                assert_eq!(output.trace_json(row), before);
            }
        }
    }
}

#[tokio::test]
async fn first_hit_restricts_shared_writes_and_later_tests_see_earlier_writes() {
    let write = "v = base; v.rate = 9; x == 1";
    compare("first", &["x == 0", write, "base.rate == 9", ""]).await;
    let hit = "v = base; v.rate = 9; true";
    compare("first", &["x == 0", hit]).await;
    compare("first", &["x == 0", "", hit]).await;
    compare("collect", &["", hit]).await;
}

#[tokio::test]
async fn fused_switches_resume_only_the_rows_of_suppressed_faults() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};

    let tests = ["x == 0", "10 / (x - 1) > 0", "x == 1", ""];
    for policy in ["first", "collect"] {
        compare(policy, &tests).await;
        let graph = Decision::from(graph(policy, &tests)).compiled_engine();
        let xs: Vec<i64> = (0..131).map(|i| i % 3).collect();
        let base: Vec<Variable> = xs.iter().map(|_| json!({"rate":2}).into()).collect();
        let columns = Columns::new(xs.len())
            .column("x", Column::new(Values::I64(&xs)))
            .column("base", Column::new(Values::Any(&base)));
        for trace in [false, true] {
            inspect::record_columns();
            let out = graph
                .evaluate_columns(
                    &columns,
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            let log = inspect::columns();
            assert!(log.contains(&Domain("fused switch rows", 131)), "{log:?}");
            assert_eq!(
                log.contains(&Domain("switch resumed rows", 44)),
                policy == "first"
            );
            assert!(out.errors.iter().all(Option::is_none));
            for (row, x) in xs.iter().enumerate() {
                let key = match x {
                    0 => "arm0",
                    1 => "arm2",
                    _ => "arm1",
                };
                let mut expected = vec![key];
                if policy == "collect" {
                    expected.push("arm3");
                }
                if trace {
                    let doc: serde_json::Value =
                        serde_json::from_str(&out.trace_json(row).unwrap()).unwrap();
                    assert_eq!(doc["nodes"][1]["branches"], json!(expected));
                }
                let output = out.row(row).to_value();
                assert_eq!(output.as_object().unwrap().len(), expected.len());
                for key in expected {
                    assert_eq!(output[key], 2);
                }
            }
        }
    }
}

#[tokio::test]
async fn uniform_switches_preserve_first_hits_and_wide_collections() {
    for policy in ["first", "collect"] {
        let mut conditions = vec!["x < 0"; 66];
        conditions[1] = "x >= 0";
        conditions[65] = "x > 1";
        let graph = Decision::from(graph(policy, &conditions)).compiled_engine();
        let options = EvaluationOptions {
            trace: true,
            ..Default::default()
        };
        let input = json!({"x":2,"base":{"rate":7}});
        let single = graph
            .evaluate_with_opts(input.clone().into(), options)
            .await
            .unwrap();
        let expected = if policy == "first" {
            json!({"arm1":7})
        } else {
            json!({"arm1":7,"arm65":7})
        };
        assert_eq!(single.result.to_value(), expected);
        let base: Vec<Variable> = vec![input["base"].clone().into(); 71];
        let cols = Columns::new(71)
            .column("x", Column::new(Values::I64(&[2; 71])))
            .column("base", Column::new(Values::Any(&base)));
        let batch = graph.evaluate_columns(&cols, options).await;
        assert!(batch.errors.iter().all(Option::is_none));
        for row in [0, 63, 64, 70] {
            assert_eq!(batch.row(row).to_value(), expected);
            let trace: serde_json::Value =
                serde_json::from_str(&batch.trace_json(row).unwrap()).unwrap();
            let taken = if policy == "first" {
                json!(["arm1"])
            } else {
                json!(["arm1", "arm65"])
            };
            assert_eq!(trace["nodes"][1]["branches"], taken);
        }
    }
}
