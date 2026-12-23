use serde_json::{json, Value};
use std::sync::Arc;
use zen_engine::{
    compiled::View,
    loader::MemoryLoader,
    model::GraphContent,
    nodes::{custom, NodeResponse, NodeResult},
    Decision, EvaluationOptions, Variable,
};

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
const FORK: [(&str, &str); 5] = [("i", "h"), ("h", "t"), ("i", "s"), ("t", "o"), ("s", "o")];
fn sibling() -> Value {
    assign("s", false, &[("sibling", "inp.x + 10")])
}

#[tokio::test]
async fn a_custom_node_changes_only_its_own_copy() {
    let nodes = vec![
        json!({"id":"h","name":"h","type":"customNode","content":{"kind":"k","config":{}}}),
        assign("t", false, &[("hazard", "seen")]),
        sibling(),
    ];
    check(decision(nodes, &FORK), |_| json!(99)).await;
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
async fn overlapping_writes_stay_in_their_branch() {
    let nodes = vec![
        assign("h", true, &[("copy", "inp"), ("copy.x", "99")]),
        assign("t", false, &[("hazard", "[copy.x, inp.x]")]),
        sibling(),
    ];
    check(decision(nodes, &FORK), |x| json!([99, x])).await;
}

#[tokio::test]
async fn copies_made_in_an_expression_stay_apart_from_the_request() {
    let copies = [("same", "c = inp; c"), ("copy", "c = inp; c.x = 5; c")];
    let body = "input.same.x = 99; return {seen: [input.same.x, input.copy.x]}";
    let custom =
        json!({"id":"t","name":"t","type":"customNode","content":{"kind":"k","config":{}}});
    let own = ("inp", "c = inp; c.y = 1; $root.inp");
    for (h, t, hazard) in [
        (assign("h", true, &copies), js("t", body), json!([99, 5])),
        (assign("h", false, &[own]), custom, json!(99)),
    ] {
        let mut edges = vec![("t", "u"), ("u", "o"), ("s", "o")];
        edges.extend([("i", "h"), ("h", "t"), ("i", "s")]);
        let nodes = vec![h, t, assign("u", false, &[("hazard", "seen")]), sibling()];
        check(decision(nodes, &edges), |_| hazard.clone()).await;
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
