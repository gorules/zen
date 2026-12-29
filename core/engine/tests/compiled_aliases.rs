use serde_json::{json, Value};
use std::sync::Arc;
use zen_engine::{
    compiled::{Version, View},
    loader::MemoryLoader,
    model::GraphContent,
    nodes::{custom, NodeResponse, NodeResult},
    Decision, EvaluationOptions, Variable,
};

#[path = "../../types/tests/support/shown.rs"]
mod shown;
use shown::shown;

#[derive(Debug)]
struct Mutating;
impl custom::CustomNodeAdapter for Mutating {
    fn handle(
        &self,
        request: custom::CustomNodeRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = NodeResult> + '_>> {
        request.input.dot_insert("inp.x", Variable::from(json!(99)));
        Box::pin(async move {
            Ok(NodeResponse {
                output: Variable::from(json!({"seen": json!(request.input)["inp"]["x"]})),
                trace_data: None,
            })
        })
    }
}

fn assign(id: &str, pass_through: bool, items: &[(&str, &str)]) -> Value {
    let items: Vec<_> = items
        .iter()
        .enumerate()
        .map(|(i, (key, value))| json!({"id":format!("{id}{i}"),"key":key,"value":value}))
        .collect();
    json!({"id":id,"name":id,"type":"expressionNode","content":{"passThrough":pass_through,"expressions":items}})
}
fn js(id: &str, body: &str) -> Value {
    let source = format!("export const handler = input => {{ {body} }}");
    json!({"id":id,"name":id,"type":"functionNode","content":{"source":source}})
}
fn decision(nodes: Vec<Value>, edges: &[(&str, &str)]) -> Decision {
    let mut all = vec![
        json!({"id":"i","name":"i","type":"inputNode"}),
        json!({"id":"o","name":"o","type":"outputNode"}),
    ];
    all.extend(nodes);
    let edges: Vec<_> = edges
        .iter()
        .enumerate()
        .map(|(i, (a, b))| json!({"id":i.to_string(),"sourceId":a,"targetId":b}))
        .collect();
    let graph: GraphContent = serde_json::from_value(json!({"nodes":all,"edges":edges})).unwrap();
    Decision::from(graph).with_adapter(Arc::new(Mutating))
}

async fn check(decision: Decision, hazard: impl Fn(i64) -> Value) {
    let plan = decision.prepare().await.unwrap();
    let rows = [json!({"inp":{"x":1}}), json!({"inp":{"x":2}})];
    let variables = rows.clone().map(Variable::from);
    for trace in [false, true] {
        for view in [View::from(&rows[..]), View::from(&variables[..])] {
            let options = EvaluationOptions {
                trace,
                ..Default::default()
            };
            let mut run = plan.session();
            run.enable_diagnostics(true);
            run.run(view.select(&[0, 1, 0]), options).await;
            for (i, x) in [1, 2, 1].into_iter().enumerate() {
                let result = json!(run.result(i).unwrap());
                assert_eq!(result["sibling"], x + 10, "{result}");
                assert_eq!(result["hazard"], hazard(x), "{result}");
                if trace {
                    let nodes = run.trace(i).unwrap().document(true)["nodes"].clone();
                    let sibling = nodes
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|n| n["id"] == "s")
                        .unwrap();
                    let values = json!([sibling["input"], sibling["results"]]);
                    assert!(!values.to_string().contains("99"), "{nodes}");
                }
            }
            let d = run.diagnostics().unwrap();
            assert_eq!(d.records, 0, "{d:?}");
        }
    }
    assert_eq!(rows[0], json!({"inp":{"x":1}}));
    assert_eq!(json!(variables[1]), json!({"inp":{"x":2}}));
}
/// Every way to run it returns what V1 returns.
async fn agrees(decision: Decision, seen: impl Fn(i64) -> Value) {
    let plan = decision.prepare().await.unwrap();
    let first = decision.with_version(Version::V1);
    let rows = [json!({"inp":{"x":1}}), json!({"inp":{"x":2}})];
    for trace in [false, true] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        let mut run = plan.session();
        run.run(&rows[..], options).await;
        for (i, row) in rows.iter().enumerate() {
            let expected = first.evaluate(row.into()).await.unwrap();
            assert_eq!(shown(&expected.result), seen(i as i64 + 1));
            assert_eq!(shown(&run.result(i).unwrap()), seen(i as i64 + 1));
        }
    }
}
const FORK: [(&str, &str); 5] = [("i", "h"), ("h", "t"), ("i", "s"), ("t", "o"), ("s", "o")];
fn sibling() -> Value {
    assign("s", false, &[("sibling", "inp.x + 10")])
}

#[tokio::test]
async fn a_custom_node_changes_the_request() {
    let nodes = vec![
        json!({"id":"h","name":"h","type":"customNode","content":{"kind":"k","config":{}}}),
        assign("t", false, &[("hazard", "seen")]),
        sibling(),
    ];
    let seen = |_| json!({"hazard": 99, "sibling": 109});
    agrees(decision(nodes, &FORK), seen).await;
}

#[tokio::test]
async fn a_handler_changes_only_its_own_copy() {
    let nodes = vec![
        js("h", "input.inp.x = 99; return {seen: input.inp.x}"),
        assign("t", false, &[("hazard", "seen")]),
        sibling(),
    ];
    check(decision(nodes, &FORK), |_| json!(99)).await;
}

#[tokio::test]
async fn overlapping_writes_reach_the_other_branch() {
    let nodes = vec![
        assign("h", true, &[("copy", "inp"), ("copy.x", "99")]),
        assign("t", false, &[("hazard", "[copy.x, inp.x]")]),
        sibling(),
    ];
    let seen = |_| json!({"hazard": [99, 99], "sibling": 109});
    agrees(decision(nodes, &FORK), seen).await;
}

#[tokio::test]
async fn a_name_in_an_expression_writes_into_the_request() {
    let copies = [("same", "c = inp; c"), ("copy", "c = inp; c.x = 5; c")];
    let body = "input.same.x = 99; return {seen: [input.same.x, input.copy.x]}";
    let custom =
        json!({"id":"t","name":"t","type":"customNode","content":{"kind":"k","config":{}}});
    let own = ("inp", "c = inp; c.y = 1; $root.inp");
    for (h, t, seen) in [
        (
            assign("h", true, &copies),
            js("t", body),
            json!({"hazard": [99, 5], "sibling": 15}),
        ),
        (assign("h", false, &[own]), custom, json!({"hazard": 99})),
    ] {
        let mut edges = vec![("t", "u"), ("u", "o"), ("s", "o")];
        edges.extend([("i", "h"), ("h", "t"), ("i", "s")]);
        let nodes = vec![h, t, assign("u", false, &[("hazard", "seen")]), sibling()];
        let seen = |x| {
            let mut seen = seen.clone();
            if seen["sibling"].is_null() {
                seen["sibling"] = json!(x + 10)
            }
            seen
        };
        agrees(decision(nodes, &edges), seen).await;
    }
}

#[tokio::test]
async fn a_handler_sees_equal_contents_behind_two_names() {
    let nodes = vec![
        assign("h", true, &[("left", "inp"), ("right", "inp")]),
        js("t", "return {hazard: [input.left, input.right, input.inp]}"),
        sibling(),
    ];
    let d = decision(nodes, &FORK);
    let plan = d.prepare().await.unwrap();
    let rows = [json!({"inp":{"x":1}}), json!({"inp":{"x":2}})];
    let mut run = plan.session();
    run.run(&rows[..], Default::default()).await;
    for (i, x) in [1, 2].into_iter().enumerate() {
        let result = json!(run.result(i).unwrap());
        let hazard = vec![json!({"x": x}); 3];
        assert_eq!(result, json!({"hazard": hazard, "sibling": x + 10}));
    }
}

#[tokio::test]
async fn ends_which_hand_on_the_request_share_its_records() {
    let ends = [
        assign("a", true, &[("a", "1")]),
        assign("w", true, &[("inp.x", "inp.x + 10")]),
        assign("b", true, &[("b", "2")]),
    ];
    for (order, written) in [([0, 1, 2], true), ([0, 2, 1], true), ([1, 0, 2], false)] {
        let nodes = order.map(|i| ends[i].clone()).to_vec();
        let seen = |x| json!({"a": 1, "b": 2, "inp": {"x": if written { x + 10 } else { x }}});
        agrees(decision(nodes, &[("i", "a"), ("i", "w"), ("i", "b")]), seen).await;
    }
}

#[tokio::test]
async fn a_merged_child_result_drops_forwarded_nulls() {
    let edges = [("i", "p"), ("i", "q"), ("p", "o"), ("q", "o")];
    let nodes = json!([
        {"id":"i","name":"i","type":"inputNode"},
        assign("p", false, &[("a", "1")]),
        assign("q", false, &[("gone", "null"), ("b", "2")]),
        {"id":"o","name":"o","type":"outputNode"}
    ]);
    let edges: Vec<_> = edges
        .iter()
        .map(|(a, b)| json!({"id":format!("{a}{b}"),"sourceId":a,"targetId":b}))
        .collect();
    let child: GraphContent = serde_json::from_value(json!({"nodes":nodes,"edges":edges})).unwrap();
    let call = json!({"id":"d","name":"d","type":"decisionNode","content":{"key":"child"}});
    let loader = MemoryLoader::default();
    loader.add("child", child);
    let decision = decision(
        vec![call, assign("x", false, &[("n", "len(keys($root))")])],
        &[("i", "d"), ("d", "x"), ("x", "o")],
    )
    .with_loader(Arc::new(loader));
    let plan = decision.prepare().await.unwrap();
    let rows = [json!({"inp":1})];
    let mut run = plan.session();
    run.run(View::from(&rows[..]), EvaluationOptions::default())
        .await;
    assert_eq!(json!(run.result(0).unwrap()), json!({"n":3}));
}

/// Answers with its own input.
#[derive(Debug)]
struct Same;
impl custom::CustomNodeAdapter for Same {
    fn handle(
        &self,
        request: custom::CustomNodeRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = NodeResult> + '_>> {
        Box::pin(async move {
            Ok(NodeResponse {
                output: request.input,
                trace_data: None,
            })
        })
    }
}

/// Runs steps one after another, on a request whose lists hold records.
async fn steps(nodes: Vec<Value>) -> Value {
    let ids: Vec<_> = nodes
        .iter()
        .map(|n| n["id"].as_str().unwrap().to_string())
        .collect();
    let path: Vec<&str> = (std::iter::once("i"))
        .chain(ids.iter().map(String::as_str))
        .chain(["o"])
        .collect();
    let edges: Vec<_> = path.windows(2).map(|w| (w[0], w[1])).collect();
    let decision = decision(nodes, &edges).with_adapter(Arc::new(Same));
    let plan = decision.prepare().await.unwrap();
    let first = decision.with_version(Version::V1);
    let row = |n: usize| json!({"n": n, "o": {"k": 1}, "items": [{"k": 1}, {"k": 2}, {"k": 3}]});
    let rows: Vec<_> = (0..3).map(row).collect();
    let mut run = plan.session();
    let mut results = vec![];
    for trace in [false, true] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        results.clear();
        run.run(&rows[..], options).await;
        for (i, row) in rows.iter().enumerate() {
            let v1 = first.evaluate(row.into()).await.unwrap();
            let result = shown(&run.result(i).unwrap());
            assert_eq!(result, shown(&v1.result), "{row}");
            results.push(result)
        }
    }
    json!(results)
}

#[tokio::test]
async fn a_write_reaches_an_item_which_the_row_picks() {
    let found = steps(vec![assign(
        "a",
        true,
        &[("x", "v = items[n]; v.k = 9; 0")],
    )])
    .await;
    for (i, result) in found.as_array().unwrap().iter().enumerate() {
        assert_eq!(result["items"][i]["k"], 9, "{result}")
    }
    let first = ("w", "filter(items, #.k > 1)[0]");
    let found = steps(vec![assign("a", true, &[first, ("w.k", "9")])]).await;
    assert_eq!(found[0]["items"], json!([{"k": 1}, {"k": 9}, {"k": 3}]));
    let written = [("w", "n > 0 ? o : items[n]"), ("w.k", "9")];
    let found = steps(vec![assign("a", true, &written)]).await;
    assert_eq!(
        [&found[0]["o"]["k"], &found[0]["items"][0]["k"]],
        [&json!(1), &json!(9)]
    );
    assert_eq!(
        [&found[1]["o"]["k"], &found[1]["items"][0]["k"]],
        [&json!(9), &json!(1)]
    );
}

#[tokio::test]
async fn a_custom_node_can_answer_with_its_input() {
    let custom =
        json!({"id":"c","name":"c","type":"customNode","content":{"kind":"k","config":{}}});
    let write = assign("a", true, &[("x", "v = o; v.k = 9; 0")]);
    let read = assign("b", true, &[("seen", "[o.k, $nodes.c.o.k, $nodes.i.o.k]")]);
    let found = steps(vec![custom, write, read]).await;
    assert_eq!(found[0]["seen"], json!([9, 9, 9]));
}

#[tokio::test]
async fn a_script_changes_a_record_under_both_names() {
    let change = "input.o.k = 9; return input;";
    for copy in [
        ("w", "o"),
        ("w", "{r: o}"),
        ("w", "n > 0 ? o : items[0]"),
        ("w.a", "o"),
    ] {
        let found = steps(vec![assign("a", true, &[copy]), js("s", change)]).await;
        assert!(found[1]["w"].to_string().contains("\"k\":9"), "{found}");
    }
}

#[tokio::test]
async fn a_table_copies_each_cell_before_the_next_one_writes() {
    let output = |id: &str| json!({"id": id, "name": id, "field": id});
    let table = json!({"id":"t","name":"t","type":"decisionTableNode","content":{
        "hitPolicy": "first",
        "passThrough": true,
        "inputs": [{"id": "in", "name": "in", "field": "n"}],
        "outputs": [output("a"), output("b")],
        "rules": [{"_id": "1", "in": "", "a": "o", "b": "v = o; v.k = 9; 0"}]
    }});
    let found = steps(vec![table]).await;
    assert_eq!(
        [&found[0]["a"], &found[0]["o"]],
        [&json!({"k": 1}), &json!({"k": 9})]
    );
}
