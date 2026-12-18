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

fn widths(policy: &str, conditions: &[&str]) -> Vec<usize> {
    let plan = Content::of(&graph(policy, conditions)).prepare();
    let graph = plan.graph().ok().unwrap();
    let columns = Columns::new(2).column("x", Column::new(Values::I64(&[0, 1])));
    let (_, root) = graph.plan().root(graph, &columns, None, &[], true).unwrap();
    let seg = root.as_ref().as_ref().unwrap();
    seg.pool.predicate.iter().map(|op| op.outs.len()).collect()
}

#[test]
fn only_pure_tests_share_an_instruction_and_first_stops_at_static_hits() {
    assert_eq!(widths("first", &["x == 0", "x == 1", ""]), [2]);
    let draw = "rand(100) > 50";
    assert_eq!(widths("first", &["x == 0", draw, ""]), [1, 1]);
    for always in ["", "true"] {
        assert_eq!(widths("first", &["x == 0", always, draw]), [1]);
        assert_eq!(widths("collect", &["x == 0", always, draw]), [1, 1]);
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
async fn first_hit_restricts_shared_writes_and_later_tests_see_earlier_writes() {
    let write = "v = base; v.rate = 9; x == 1";
    compare("first", &["x == 0", write, "base.rate == 9", ""]).await;
    let hit = "v = base; v.rate = 9; true";
    compare("first", &["x == 0", hit]).await;
    compare("first", &["x == 0", "", hit]).await;
    compare("collect", &["", hit]).await;
}
