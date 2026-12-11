mod support;

use serde_json::{json, Value};
use std::sync::Arc;
use support::columns::Built;
use zen_engine::context::{parse_instant, parse_timezone, row_seed, unrowed_draws};
use zen_engine::loader::MemoryLoader;
use zen_engine::model::DecisionContent;
use zen_engine::trace::TraceFormat;
use zen_engine::{Decision, DecisionEngine, EvaluationOptions, Variable};

const NOW: &str = "2026-11-04T09:30:00.125Z";
const ROWS: usize = 7;

fn block<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

fn chain(nodes: Vec<Value>) -> Value {
    let ids: Vec<String> = nodes
        .iter()
        .map(|n| n["id"].as_str().unwrap().to_string())
        .collect();
    let edges: Vec<Value> = ids
        .windows(2)
        .map(|w| json!({"id": format!("{}-{}", w[0], w[1]), "sourceId": w[0], "targetId": w[1], "type": "edge"}))
        .collect();
    json!({"nodes": nodes, "edges": edges})
}

fn input() -> Value {
    json!({"id": "in", "name": "in", "type": "inputNode"})
}

fn output() -> Value {
    json!({"id": "out", "name": "out", "type": "outputNode"})
}

fn expressions(id: &str, fields: &[(&str, &str)], extra: Value) -> Value {
    let expressions: Vec<Value> = fields
        .iter()
        .enumerate()
        .map(|(i, (key, value))| json!({"id": format!("{id}{i}"), "key": key, "value": value}))
        .collect();
    let mut content = json!({"expressions": expressions});
    if let (Some(map), Some(extra)) = (content.as_object_mut(), extra.as_object()) {
        map.extend(extra.clone());
    }
    json!({"id": id, "name": id, "type": "expressionNode", "content": content})
}

fn content(graph: Value) -> Arc<DecisionContent> {
    Arc::new(serde_json::from_value(graph).unwrap())
}

fn decision(graph: Value, children: &[(&str, Value)]) -> Decision {
    let loader = Arc::new(MemoryLoader::default());
    for (key, child) in children {
        let child: DecisionContent = serde_json::from_value(child.clone()).unwrap();
        loader.add(*key, child);
    }
    DecisionEngine::default()
        .with_version(zen_engine::EngineVersion::V2)
        .with_loader(loader)
        .create_decision(content(graph))
        .unwrap()
}

fn top_level() -> Decision {
    decision(
        chain(vec![
            input(),
            expressions(
                "calc",
                &[
                    ("a", "rand(1000000)"),
                    ("b", "x + rand(1000000)"),
                    ("c", "x > 2 ? rand(100) : -1"),
                ],
                json!({}),
            ),
            output(),
        ]),
        &[],
    )
}

fn closures() -> Decision {
    decision(
        chain(vec![
            input(),
            expressions(
                "calc",
                &[
                    ("m", "map(xs, rand(1000000))"),
                    ("two", "map(xs, rand(1000) * 1000 + rand(1000))"),
                    ("f", "filter(xs, rand(10) > 4)"),
                    ("some", "some(xs, rand(10) > 7)"),
                    (
                        "nested",
                        "map(filter(xs, # < 3), map(filter(xs, # < 4), rand(1000)))",
                    ),
                    ("fixed", "map([1, 2, 3, 4, 5], rand(1000000))"),
                    ("after", "rand(1000000)"),
                ],
                json!({}),
            ),
            output(),
        ]),
        &[],
    )
}

fn looped() -> Decision {
    decision(
        chain(vec![
            input(),
            expressions(
                "calc",
                &[
                    ("r", "rand(1000000)"),
                    ("s", "n + rand(1000)"),
                    ("inner", "map([1, 2], rand(1000))"),
                ],
                json!({"inputField": "items", "outputPath": "looped", "executionMode": "loop"}),
            ),
            expressions(
                "after",
                &[("z", "rand(1000000)")],
                json!({"passThrough": true}),
            ),
            output(),
        ]),
        &[],
    )
}

fn child() -> Value {
    chain(vec![
        input(),
        expressions(
            "inner",
            &[("c", "rand(1000000)"), ("d", "map([1, 2, 3], rand(1000))")],
            json!({}),
        ),
        output(),
    ])
}

fn sub_decisions() -> Decision {
    decision(
        chain(vec![
            input(),
            expressions(
                "before",
                &[("a", "rand(1000000)")],
                json!({"passThrough": true}),
            ),
            json!({"id": "call", "name": "call", "type": "decisionNode", "content": {"key": "child"}}),
            expressions(
                "after",
                &[("b", "rand(1000000)")],
                json!({"passThrough": true}),
            ),
            output(),
        ]),
        &[("child", child())],
    )
}

fn looped_sub_decisions() -> Decision {
    decision(
        chain(vec![
            input(),
            json!({"id": "call", "name": "call", "type": "decisionNode", "content": {
                "key": "child", "inputField": "items", "outputPath": "children", "executionMode": "loop"
            }}),
            expressions(
                "after",
                &[("b", "rand(1000000)")],
                json!({"passThrough": true}),
            ),
            output(),
        ]),
        &[("child", child())],
    )
}

fn functions() -> Decision {
    decision(
        chain(vec![
            input(),
            expressions(
                "before",
                &[("a", "rand(1000000)")],
                json!({"passThrough": true}),
            ),
            json!({"id": "fn", "name": "fn", "type": "functionNode", "content": {
                "source": "export const handler = async (input) => ({ ...input, r: Math.random(), q: Math.random() })"
            }}),
            json!({"id": "fn1", "name": "fn1", "type": "functionNode", "content":
                "const handler = (input) => ({ ...input, v1: Math.random() })"
            }),
            expressions(
                "after",
                &[("b", "rand(1000000)")],
                json!({"passThrough": true}),
            ),
            output(),
        ]),
        &[],
    )
}

fn tables() -> Decision {
    decision(
        chain(vec![
            input(),
            json!({"id": "dt", "name": "dt", "type": "decisionTableNode", "content": {
                "hitPolicy": "collect",
                "inputs": [{"id": "i1", "name": "x", "field": "x"}],
                "outputs": [{"id": "o1", "name": "r", "field": "r"}, {"id": "o2", "name": "k", "field": "k"}],
                "rules": [
                    {"_id": "r1", "i1": "> 1", "o1": "rand(1000000)", "o2": "1"},
                    {"_id": "r2", "i1": "", "o1": "rand(1000000)", "o2": "2"}
                ]
            }}),
            output(),
        ]),
        &[],
    )
}

fn branches() -> Decision {
    let graph = json!({
        "nodes": [
            input(),
            {"id": "sw", "name": "sw", "type": "switchNode", "content": {
                "hitPolicy": "first",
                "statements": [
                    {"id": "s1", "condition": "x > 2"},
                    {"id": "s2", "condition": ""}
                ]
            }},
            expressions(
                "high",
                &[("h", "rand(1000000)"), ("hs", "map(xs, rand(100))")],
                json!({"passThrough": true}),
            ),
            {"id": "low", "name": "low", "type": "decisionTableNode", "content": {
                "hitPolicy": "first",
                "passThrough": true,
                "inputs": [{"id": "i1", "name": "x", "field": "x"}],
                "outputs": [{"id": "o1", "name": "l", "field": "l"}],
                "rules": [
                    {"_id": "r1", "i1": "rand(10) > 6", "o1": "rand(1000000)"},
                    {"_id": "r2", "i1": "rand(10) > 3", "o1": "-rand(1000)"},
                    {"_id": "r3", "i1": "", "o1": "0"}
                ]
            }},
            expressions(
                "each",
                &[("e", "rand(1000) + n")],
                json!({"inputField": "items", "outputPath": "each", "executionMode": "loop", "passThrough": true}),
            ),
            output()
        ],
        "edges": [
            {"id": "e0", "sourceId": "in", "targetId": "sw", "type": "edge"},
            {"id": "e1", "sourceId": "sw", "sourceHandle": "s1", "targetId": "high", "type": "edge"},
            {"id": "e2", "sourceId": "sw", "sourceHandle": "s2", "targetId": "low", "type": "edge"},
            {"id": "e3", "sourceId": "high", "targetId": "each", "type": "edge"},
            {"id": "e4", "sourceId": "low", "targetId": "out", "type": "edge"},
            {"id": "e5", "sourceId": "each", "targetId": "out", "type": "edge"}
        ]
    });
    decision(graph, &[])
}

fn row(x: usize) -> Variable {
    let xs: Vec<usize> = (0..(3 + x * 23)).collect();
    let items: Vec<Value> = (0..(1 + x * 13 % 70)).map(|n| json!({"n": n})).collect();
    Variable::from(json!({"x": x, "xs": xs, "items": items}))
}

fn options(trace: TraceFormat, seed: u64) -> EvaluationOptions {
    EvaluationOptions {
        trace,
        now: parse_instant(NOW),
        timezone: parse_timezone("Europe/Berlin"),
        seed: Some(seed),
        ..Default::default()
    }
}

fn restored(trace: Value, request: &Variable) -> Value {
    let back = zen_engine::trace::restore(zen_engine::trace::RestoreArgs {
        trace: zen_engine::trace::Input::Json(&trace.to_string()),
        request: zen_engine::trace::Input::Variable(request),
        documents: None,
    })
    .expect("restore");
    serde_json::to_value(&back).unwrap()
}

fn untimed(v: Value) -> Value {
    match v {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(k, _)| k != "perf" && k != "performance" && k != "timings")
                .map(|(k, x)| (k, untimed(x)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(untimed).collect()),
        other => other,
    }
}

fn alone(d: &Decision, x: usize, seed: u64) -> (Value, Value) {
    let r = block(d.evaluate_with_opts(row(x), options(TraceFormat::V1, seed))).unwrap();
    let off = block(d.evaluate_with_opts(row(x), options(TraceFormat::Off, seed))).unwrap();
    let result = serde_json::to_value(&r.result).unwrap();
    assert_eq!(
        result,
        serde_json::to_value(&off.result).unwrap(),
        "traced and untraced single row {x}"
    );
    (result, serde_json::to_value(r.trace.unwrap()).unwrap())
}

fn rows_match_alone(name: &str, d: &Decision, base: u64) -> Vec<Value> {
    let inputs: Vec<Variable> = (0..ROWS).map(row).collect();
    let singles: Vec<(Value, Value)> = (0..ROWS).map(|x| alone(d, x, row_seed(base, x))).collect();
    for trace in [TraceFormat::V1, TraceFormat::Off] {
        let runs = zen_engine::trace::testing::graph_runs();
        let batch = block(d.evaluate_batch(&inputs, options(trace, base)));
        assert_eq!(
            zen_engine::trace::testing::graph_runs() - runs,
            1,
            "{name}: runs per batch"
        );
        for (x, result) in batch.into_iter().enumerate() {
            let result = result.unwrap();
            let (want, doc) = &singles[x];
            assert_eq!(
                &serde_json::to_value(&result.result).unwrap(),
                want,
                "{name}: batch row {x} ({trace:?})"
            );
            if let Some(t) = result.trace {
                let t = serde_json::to_value(&t).unwrap();
                assert_eq!(
                    t["seed"],
                    json!(row_seed(base, x)),
                    "{name}: seed of row {x}"
                );
                assert_eq!(untimed(t), untimed(doc.clone()), "{name}: batch trace {x}");
            }
        }
    }
    singles.into_iter().map(|(v, _)| v).collect()
}

fn row_json(x: usize) -> Value {
    serde_json::to_value(row(x)).unwrap()
}

fn columns_match_alone(name: &str, d: &Decision, base: u64, json: impl Fn(usize) -> Value) {
    let rows: Vec<Value> = (0..ROWS).map(&json).collect();
    let built = Built::nested(&rows)
        .or_else(|| Built::lists(&rows))
        .or_else(|| Built::new(&rows))
        .expect("columns");
    let columns = built.columns();
    for trace in [TraceFormat::V1, TraceFormat::Off] {
        let runs = zen_engine::trace::testing::graph_runs();
        let output = block(d.evaluate_columns(&columns, options(trace, base)));
        assert_eq!(
            zen_engine::trace::testing::graph_runs() - runs,
            1,
            "{name}: columnar runs"
        );
        for (x, row) in rows.iter().enumerate() {
            let input = Variable::from(row.clone());
            let single = block(
                d.evaluate_with_opts(input.clone(), options(TraceFormat::V1, row_seed(base, x))),
            )
            .unwrap();
            let got = serde_json::to_value(output.row(x)).unwrap();
            assert_eq!(
                got,
                serde_json::to_value(&single.result).unwrap(),
                "{name}: columnar row {x} ({trace:?})"
            );
            if trace == TraceFormat::V1 {
                let t: Value = serde_json::from_str(&output.trace_json(x).unwrap()).unwrap();
                let doc = serde_json::to_value(single.trace.unwrap()).unwrap();
                assert_eq!(
                    untimed(restored(t, &input)),
                    untimed(restored(doc, &input)),
                    "{name}: columnar trace {x}"
                );
            }
        }
    }
}

fn distinct(values: impl IntoIterator<Item = Value>) -> usize {
    let mut seen: Vec<String> = values.into_iter().map(|v| v.to_string()).collect();
    seen.sort();
    seen.dedup();
    seen.len()
}

#[test]
fn top_level_draws_follow_each_rows_stream() {
    let d = top_level();
    let rows = rows_match_alone("top level", &d, 41);
    assert_eq!(distinct(rows.iter().map(|r| r["a"].clone())), ROWS);
    columns_match_alone("top level", &d, 41, row_json);
    assert_eq!(unrowed_draws(), 0);
}

#[test]
fn closure_items_draw_independently() {
    let d = closures();
    let rows = rows_match_alone("closures", &d, 7);
    for r in &rows {
        let m = r["m"].as_array().unwrap();
        assert!(distinct(m.iter().cloned()) > m.len() / 2, "{r}");
        let fixed = r["fixed"].as_array().unwrap();
        assert!(distinct(fixed.iter().cloned()) > 2, "{r}");
        let nested = r["nested"].as_array().unwrap();
        assert!(distinct(nested.iter().flat_map(|n| n.as_array().unwrap().clone())) > 3);
    }
    assert_eq!(distinct(rows.iter().map(|r| r["fixed"].clone())), ROWS);
    let fixed = decision(
        chain(vec![
            input(),
            expressions(
                "calc",
                &[
                    ("m", "map([1, 2, 3, 4, 5, 6], rand(1000000) + x)"),
                    ("two", "map([1, 2, 3], rand(1000) * 1000 + rand(1000))"),
                    ("f", "filter([1, 2, 3, 4, 5, 6, 7, 8], rand(10) > 4)"),
                ],
                json!({}),
            ),
            output(),
        ]),
        &[],
    );
    columns_match_alone("closures", &d, 7, row_json);
    columns_match_alone("fixed closures", &fixed, 7, |x| json!({"x": x}));
    assert_eq!(unrowed_draws(), 0);
}

#[test]
fn loop_nodes_draw_per_row() {
    let d = looped();
    let rows = rows_match_alone("loops", &d, 3);
    assert_eq!(distinct(rows.iter().map(|r| r["z"].clone())), ROWS);
    let first: Vec<Value> = rows.iter().map(|r| r["looped"][0]["r"].clone()).collect();
    assert_eq!(distinct(first), ROWS);
    columns_match_alone("loops", &d, 3, row_json);
    assert_eq!(unrowed_draws(), 0);
}

#[test]
fn sub_decisions_draw_from_the_callers_row() {
    let d = sub_decisions();
    let rows = rows_match_alone("sub decisions", &d, 19);
    assert_eq!(distinct(rows.iter().map(|r| r["c"].clone())), ROWS);
    columns_match_alone("sub decisions", &d, 19, row_json);
    let d = looped_sub_decisions();
    rows_match_alone("looped sub decisions", &d, 23);
    columns_match_alone("looped sub decisions", &d, 23, row_json);
    assert_eq!(unrowed_draws(), 0);
}

#[test]
fn function_nodes_draw_per_row() {
    let d = functions();
    let rows = rows_match_alone("functions", &d, 5);
    assert_eq!(distinct(rows.iter().map(|r| r["r"].clone())), ROWS);
    assert_eq!(distinct(rows.iter().map(|r| r["v1"].clone())), ROWS);
    for r in &rows {
        assert_ne!(r["r"], r["q"]);
    }
    columns_match_alone("functions", &d, 5, row_json);
    assert_eq!(unrowed_draws(), 0);
}

#[test]
fn table_outputs_draw_per_row() {
    let d = tables();
    rows_match_alone("tables", &d, 11);
    columns_match_alone("tables", &d, 11, row_json);
    assert_eq!(unrowed_draws(), 0);
}

#[test]
fn switch_branches_draw_per_row() {
    let d = branches();
    rows_match_alone("branches", &d, 13);
    columns_match_alone("branches", &d, 13, row_json);
    assert_eq!(unrowed_draws(), 0);
}

#[test]
fn rows_with_different_seeds_differ() {
    let d = top_level();
    let a = block(d.evaluate_with_opts(row(1), options(TraceFormat::Off, 1))).unwrap();
    let b = block(d.evaluate_with_opts(row(1), options(TraceFormat::Off, 2))).unwrap();
    assert_ne!(
        serde_json::to_value(a.result).unwrap(),
        serde_json::to_value(b.result).unwrap()
    );
}

fn policy_document() -> zen_engine::policy::PolicyDocument {
    serde_json::from_value(json!({
        "blocks": [
            {"id": "dm-customer", "type": "dataModel", "props": {"data": {
                "name": "customer",
                "properties": [
                    {"id": "p0", "name": "age", "type": "number", "array": false, "optional": false},
                    {"id": "p1", "name": "companies", "type": "relationship", "target": "company", "array": true, "optional": false}
                ]
            }}},
            {"id": "dm-company", "type": "dataModel", "props": {"data": {
                "name": "company",
                "properties": [
                    {"id": "p2", "name": "revenue", "type": "number", "array": false, "optional": false}
                ]
            }}},
            {"id": "e1", "type": "expression", "props": {"data": {
                "key": "customer.lucky", "value": "rand(1000000) + customer.age"
            }}},
            {"id": "e2", "type": "expression", "props": {"data": {
                "key": "company.score", "value": "rand(1000) + company.revenue"
            }}},
            {"id": "e3", "type": "expression", "props": {"data": {
                "key": "customer.draws", "value": "map(customer.companies as c, rand(1000))"
            }}},
            {"id": "e4", "type": "expression", "props": {"data": {
                "key": "customer.after", "value": "rand(1000000)"
            }}}
        ]
    }))
    .unwrap()
}

fn policy_input(x: usize) -> Value {
    let companies: Vec<Value> = (0..(1 + x * 11 % 40))
        .map(|i| json!({"revenue": i * 10}))
        .collect();
    json!({"customer": {"age": x, "companies": companies}})
}

fn policy_request(x: usize, trace: TraceFormat) -> zen_engine::policy::EvaluateRequest {
    zen_engine::policy::EvaluateRequest {
        policy_path: Arc::from("policy"),
        input: Variable::from(policy_input(x)),
        goals: Vec::new(),
        trace,
    }
}

fn pinned(seed: u64) -> EvaluationOptions {
    EvaluationOptions {
        now: parse_instant(NOW),
        timezone: parse_timezone("UTC"),
        seed: Some(seed),
        ..Default::default()
    }
}

fn policy_trace(result: &zen_engine::policy::EvaluationResult) -> Value {
    untimed(serde_json::to_value(result.trace.as_ref().unwrap()).unwrap())
}

#[test]
fn policy_rows_draw_from_their_streams() {
    let mut ws = zen_engine::Workspace::new().with_version(zen_engine::EngineVersion::V2);
    ws.set_policy("policy", policy_document());
    let base = 29;
    let singles: Vec<(Value, Value)> = (0..ROWS)
        .map(|x| {
            let seed = row_seed(base, x);
            let traced = ws
                .evaluate_pinned(&policy_request(x, TraceFormat::V1), &pinned(seed))
                .unwrap();
            let plain = ws
                .evaluate_pinned(&policy_request(x, TraceFormat::Off), &pinned(seed))
                .unwrap();
            let value = serde_json::to_value(&traced.output).unwrap();
            assert_eq!(
                value,
                serde_json::to_value(&plain.output).unwrap(),
                "row {x}"
            );
            (value, policy_trace(&traced))
        })
        .collect();
    for trace in [TraceFormat::V1, TraceFormat::Off] {
        let requests: Vec<_> = (0..ROWS).map(|x| policy_request(x, trace)).collect();
        let batch = ws.evaluate_batch_pinned(&requests, &pinned(base));
        for (x, result) in batch.into_iter().enumerate() {
            let result = result.unwrap();
            assert_eq!(
                serde_json::to_value(&result.output).unwrap(),
                singles[x].0,
                "policy batch row {x} ({trace:?})"
            );
            if trace == TraceFormat::V1 {
                assert_eq!(policy_trace(&result), singles[x].1, "policy trace {x}");
            }
        }
    }
    let rows: Vec<Value> = (0..ROWS).map(policy_input).collect();
    let built = Built::nested(&rows).expect("columns");
    let columns = built.columns();
    let output = ws
        .evaluate_columns_pinned(&Arc::from("policy"), &[], &columns, &pinned(base))
        .unwrap();
    for (x, (single, _)) in singles.iter().enumerate() {
        assert_eq!(
            &serde_json::to_value(output.row(x)).unwrap(),
            single,
            "policy columnar row {x}"
        );
    }
    let distinct_lucky = distinct(singles.iter().map(|(v, _)| v["customer"]["lucky"].clone()));
    assert_eq!(distinct_lucky, ROWS);
    assert_eq!(unrowed_draws(), 0);
}

#[test]
fn engine_policy_batches_draw_per_row() {
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "policy",
        DecisionContent::Policy(zen_engine::model::PolicyContent(
            Arc::new(policy_document()),
        )),
    );
    let engine = DecisionEngine::default()
        .with_version(zen_engine::EngineVersion::V2)
        .with_loader(loader);
    let inputs: Vec<Variable> = (0..ROWS).map(|x| Variable::from(policy_input(x))).collect();
    for trace in [TraceFormat::V1, TraceFormat::Off] {
        let batch = block(engine.evaluate_batch("policy", &inputs, options(trace, 31)));
        for (x, result) in batch.into_iter().enumerate() {
            let result = result.unwrap();
            let single = block(engine.evaluate_with_opts(
                "policy",
                inputs[x].clone(),
                options(trace, row_seed(31, x)),
            ))
            .unwrap();
            assert_eq!(
                serde_json::to_value(&result.result).unwrap(),
                serde_json::to_value(&single.result).unwrap(),
                "engine policy row {x} ({trace:?})"
            );
            if let (Some(a), Some(b)) = (result.trace, single.trace) {
                let (a, b) = (
                    serde_json::to_value(a).unwrap(),
                    serde_json::to_value(b).unwrap(),
                );
                assert_eq!(a["seed"], json!(row_seed(31, x)));
                assert_eq!(untimed(a), untimed(b), "engine policy trace {x}");
            }
        }
    }
    assert_eq!(unrowed_draws(), 0);
}

fn located(d: &Decision, x: usize, seed: u64) -> Value {
    let result = block(d.evaluate_with_opts(row(x), options(TraceFormat::Off, seed))).unwrap();
    serde_json::to_value(result.result).unwrap()
}

fn agree(name: &str, d: &Decision, base: u64) -> Vec<Value> {
    let rows = rows_match_alone(name, d, base);
    columns_match_alone(name, d, base, row_json);
    rows
}

fn graph(nodes: Vec<Value>, edges: &[(&str, &str)]) -> Value {
    let edges: Vec<Value> = edges
        .iter()
        .map(|(from, to)| json!({"id": format!("{from}-{to}"), "sourceId": from, "targetId": to, "type": "edge"}))
        .collect();
    json!({"nodes": nodes, "edges": edges})
}

fn passing(id: &str, fields: &[(&str, &str)]) -> Value {
    expressions(id, fields, json!({"passThrough": true}))
}

#[test]
fn an_inserted_draw_leaves_other_draws_alone() {
    let plain = decision(
        chain(vec![
            input(),
            passing(
                "calc",
                &[
                    ("copy", "x"),
                    ("b", "rand(1000000)"),
                    ("m", "map(xs, rand(1000))"),
                    ("o", "{u: rand(1000000), v: rand(1000000)}"),
                ],
            ),
            output(),
        ]),
        &[],
    );
    let inserted = decision(
        chain(vec![
            input(),
            passing("pre", &[("p", "rand(1000000)")]),
            passing(
                "calc",
                &[
                    ("a", "rand(1000000)"),
                    ("copy", "x"),
                    ("b", "rand(1000000)"),
                    ("m", "map(xs, rand(1000))"),
                    ("o", "{u: rand(1000000), v: rand(1000000)}"),
                ],
            ),
            output(),
        ]),
        &[],
    );
    let base = 101;
    let before = agree("plain", &plain, base);
    let after = agree("inserted", &inserted, base);
    for (x, (a, b)) in before.iter().zip(&after).enumerate() {
        assert_eq!(a["b"], b["b"], "row {x}");
        assert_eq!(a["m"], b["m"], "row {x}");
        assert_eq!(a["o"], b["o"], "row {x}");
        assert_ne!(a["o"]["u"], a["o"]["v"], "row {x}");
        assert_ne!(b["a"], b["b"], "row {x}");
        assert_ne!(b["p"], b["b"], "row {x}");
    }
    assert_eq!(located(&plain, 2, 5), located(&plain, 2, 5));
}

#[test]
fn draws_in_one_expression_differ_and_ignore_evaluation_order() {
    let parallel = |order: [&str; 2]| {
        let node = |id: &str| match id {
            "left" => passing("left", &[("l", "[rand(1000000), rand(1000000)]")]),
            _ => passing(
                "right",
                &[("r", "x > 2 ? rand(1000000) : rand(1000000) + 1")],
            ),
        };
        decision(
            graph(
                vec![input(), node(order[0]), node(order[1]), output()],
                &[
                    ("in", "left"),
                    ("in", "right"),
                    ("left", "out"),
                    ("right", "out"),
                ],
            ),
            &[],
        )
    };
    let base = 103;
    let a = agree("left first", &parallel(["left", "right"]), base);
    let b = agree("right first", &parallel(["right", "left"]), base);
    assert_eq!(a, b);
    for r in &a {
        assert_ne!(r["l"][0], r["l"][1], "{r}");
    }
    let swapped = decision(
        chain(vec![
            input(),
            expressions(
                "calc",
                &[
                    ("c", "x > 2 ? rand(100) : -1"),
                    ("b", "x + rand(1000000)"),
                    ("a", "rand(1000000)"),
                ],
                json!({}),
            ),
            output(),
        ]),
        &[],
    );
    let original = agree("top level", &top_level(), 41);
    let reordered = agree("reordered keys", &swapped, 41);
    assert_eq!(original, reordered);
}

#[test]
fn repeated_runs_agree_across_paths() {
    for (name, d) in [
        ("top level", top_level()),
        ("closures", closures()),
        ("loops", looped()),
        ("sub decisions", sub_decisions()),
        ("tables", tables()),
        ("branches", branches()),
    ] {
        let first = agree(name, &d, 107);
        let second = agree(name, &d, 107);
        assert_eq!(first, second, "{name}");
    }
}

#[test]
fn closures_and_loops_draw_stably_per_item() {
    let rows = agree("closures", &closures(), 7);
    let rerun = decision(
        chain(vec![
            input(),
            passing("extra", &[("e", "map(xs, rand(1000000))")]),
            expressions(
                "calc",
                &[
                    ("m", "map(xs, rand(1000000))"),
                    ("two", "map(xs, rand(1000) * 1000 + rand(1000))"),
                    ("f", "filter(xs, rand(10) > 4)"),
                    ("some", "some(xs, rand(10) > 7)"),
                    (
                        "nested",
                        "map(filter(xs, # < 3), map(filter(xs, # < 4), rand(1000)))",
                    ),
                    ("fixed", "map([1, 2, 3, 4, 5], rand(1000000))"),
                    ("after", "rand(1000000)"),
                ],
                json!({}),
            ),
            output(),
        ]),
        &[],
    );
    let again = agree("closures with a node before", &rerun, 7);
    assert_eq!(rows, again);
    let loops = agree("loops", &looped(), 3);
    let shifted = decision(
        chain(vec![
            input(),
            passing("first", &[("q", "rand(1000000)")]),
            expressions(
                "calc",
                &[
                    ("r", "rand(1000000)"),
                    ("s", "n + rand(1000)"),
                    ("inner", "map([1, 2], rand(1000))"),
                ],
                json!({"inputField": "items", "outputPath": "looped", "executionMode": "loop"}),
            ),
            expressions(
                "after",
                &[("z", "rand(1000000)")],
                json!({"passThrough": true}),
            ),
            output(),
        ]),
        &[],
    );
    let moved = agree("loops with a node before", &shifted, 3);
    for (a, b) in loops.iter().zip(&moved) {
        assert_eq!(a["looped"], b["looped"]);
        assert_eq!(a["z"], b["z"]);
        let items = a["looped"].as_array().unwrap();
        if items.len() > 3 {
            assert!(distinct(items.iter().map(|i| i["r"].clone())) > items.len() / 2);
        }
    }
}

fn twice_called() -> Decision {
    decision(
        chain(vec![
            input(),
            json!({"id": "one", "name": "one", "type": "decisionNode", "content": {"key": "child", "outputPath": "one", "passThrough": true}}),
            json!({"id": "two", "name": "two", "type": "decisionNode", "content": {"key": "child", "outputPath": "two", "passThrough": true}}),
            output(),
        ]),
        &[("child", child())],
    )
}

#[test]
fn a_sub_decision_draws_per_calling_node() {
    let rows = agree("twice called", &twice_called(), 109);
    for r in &rows {
        assert_ne!(r["one"]["c"], r["two"]["c"], "{r}");
        assert_ne!(r["one"]["d"], r["two"]["d"], "{r}");
    }
    let alone = decision(
        chain(vec![
            input(),
            json!({"id": "two", "name": "two", "type": "decisionNode", "content": {"key": "child", "outputPath": "two", "passThrough": true}}),
            output(),
        ]),
        &[("child", child())],
    );
    let single = agree("called once", &alone, 109);
    for (a, b) in rows.iter().zip(&single) {
        assert_eq!(a["two"], b["two"]);
    }
    let looped = agree("looped sub decisions", &looped_sub_decisions(), 23);
    assert_eq!(
        looped,
        agree("looped sub decisions", &looped_sub_decisions(), 23)
    );
}

fn script(id: &str, field: &str) -> Value {
    json!({"id": id, "name": id, "type": "functionNode", "content": {
        "source": format!("export const handler = async (input) => ({{ ...input, {field}: Math.random(), {field}2: Math.random() }})")
    }})
}

#[test]
fn function_nodes_draw_independently_of_other_nodes() {
    let plain = decision(chain(vec![input(), script("fn", "r"), output()]), &[]);
    let preceded = decision(
        chain(vec![
            input(),
            script("pre", "p"),
            passing("calc", &[("a", "rand(1000000)")]),
            script("fn", "r"),
            output(),
        ]),
        &[],
    );
    let a = agree("one function", &plain, 113);
    let b = agree("preceded function", &preceded, 113);
    for (x, (a, b)) in a.iter().zip(&b).enumerate() {
        assert_eq!(a["r"], b["r"], "row {x}");
        assert_eq!(a["r2"], b["r2"], "row {x}");
        assert_ne!(a["r"], a["r2"], "row {x}");
        assert_ne!(b["p"], b["r"], "row {x}");
    }
}

fn located_tables(extra: bool) -> Decision {
    let mut rules = vec![
        json!({"_id": "r1", "i1": "> 1", "o1": "rand(1000000)", "o2": "1"}),
        json!({"_id": "r2", "i1": "", "o1": "rand(1000000)", "o2": "2"}),
        json!({"_id": "r3", "i1": "", "o1": "rand(1000000)", "o2": "3"}),
    ];
    if extra {
        rules.insert(
            0,
            json!({"_id": "r0", "i1": "rand(10) >= 0", "o1": "rand(1000000)", "o2": "0"}),
        );
    }
    decision(
        chain(vec![
            input(),
            json!({"id": "dt", "name": "dt", "type": "decisionTableNode", "content": {
                "hitPolicy": "collect",
                "inputs": [{"id": "i1", "name": "x", "field": "x"}],
                "outputs": [{"id": "o1", "name": "r", "field": "r"}, {"id": "o2", "name": "k", "field": "k"}],
                "rules": rules
            }}),
            output(),
        ]),
        &[],
    )
}

#[test]
fn table_rules_draw_by_rule_and_column() {
    let plain = agree("tables", &located_tables(false), 127);
    let extra = agree("tables with a rule before", &located_tables(true), 127);
    for (a, b) in plain.iter().zip(&extra) {
        let a = a.as_array().unwrap();
        let b = b.as_array().unwrap();
        assert_eq!(&b[1..], &a[..]);
        assert_ne!(a[a.len() - 1]["r"], a[a.len() - 2]["r"]);
    }
}

fn table(id: &str, hit: &str, inputs: Value, outputs: Value, rules: Value, extra: Value) -> Value {
    let mut content =
        json!({"hitPolicy": hit, "inputs": inputs, "outputs": outputs, "rules": rules});
    if let (Some(map), Some(extra)) = (content.as_object_mut(), extra.as_object()) {
        map.extend(extra.clone());
    }
    json!({"id": id, "name": id, "type": "decisionTableNode", "content": content})
}

#[test]
fn table_cells_draw_alike_on_every_path() {
    let same = json!([
        {"_id": "a", "i1": "rand(10) > 5", "o1": "rand(1000000)"},
        {"_id": "b", "i1": "rand(10) > 5", "o1": "rand(1000000)"},
        {"_id": "c", "i1": "", "o1": "-1"}
    ]);
    let d = decision(
        chain(vec![
            input(),
            table(
                "plain",
                "first",
                json!([{"id": "i1", "name": "p"}]),
                json!([{"id": "o1", "name": "p", "field": "p"}]),
                json!([
                    {"_id": "a", "i1": "rand(10) > 5 and x > 1", "o1": "rand(1000000)"},
                    {"_id": "b", "i1": "rand(10) > 5", "o1": "rand(1000000)"},
                    {"_id": "c", "i1": "", "o1": "-1"}
                ]),
                json!({"passThrough": true}),
            ),
            table(
                "same",
                "first",
                json!([{"id": "i1", "name": "x", "field": "x"}]),
                json!([{"id": "o1", "name": "s", "field": "s"}]),
                same.clone(),
                json!({"passThrough": true}),
            ),
            table(
                "gathered",
                "collect",
                json!([{"id": "i1", "name": "x", "field": "x"}]),
                json!([{"id": "o1", "name": "g", "field": "g"}]),
                same,
                json!({"passThrough": true, "outputPath": "gathered"}),
            ),
            table(
                "drawn",
                "first",
                json!([{"id": "i1", "name": "f", "field": "rand(10) + x"}]),
                json!([{"id": "o1", "name": "f", "field": "f"}]),
                json!([
                    {"_id": "a", "i1": "> 8", "o1": "$ * 1000 + rand(1000)"},
                    {"_id": "b", "i1": "", "o1": "$"}
                ]),
                json!({"passThrough": true}),
            ),
            table(
                "each",
                "first",
                json!([{"id": "i1", "name": "n", "field": "n"}]),
                json!([{"id": "o1", "name": "e", "field": "e"}]),
                json!([
                    {"_id": "a", "i1": "rand(10) > 3", "o1": "rand(1000000)"},
                    {"_id": "b", "i1": "", "o1": "n"}
                ]),
                json!({"passThrough": true, "inputField": "items", "outputPath": "each", "executionMode": "loop"}),
            ),
            output(),
        ]),
        &[],
    );
    let rows = agree("drawing tables", &d, 151);
    let first = |key: &str| distinct(rows.iter().map(|r| r[key].clone()));
    assert!(first("p") > 2, "{rows:?}");
    assert!(first("s") > 2, "{rows:?}");
    assert!(first("f") > 2, "{rows:?}");
    let picked: Vec<Value> = rows
        .iter()
        .flat_map(|r| r["each"].as_array().unwrap().clone())
        .map(|item| item["e"].clone())
        .collect();
    assert!(distinct(picked) > 10);
    assert_eq!(unrowed_draws(), 0);
}

fn located_policy(extra: bool) -> zen_engine::policy::PolicyDocument {
    let mut document = serde_json::to_value(policy_document()).unwrap();
    if extra {
        let blocks = document["blocks"].as_array_mut().unwrap();
        blocks.insert(
            2,
            json!({"id": "e0", "type": "expression", "props": {"data": {
                "key": "customer.first", "value": "rand(1000000)"
            }}}),
        );
    }
    serde_json::from_value(document).unwrap()
}

#[test]
fn policies_draw_by_block() {
    let run = |extra: bool| {
        let mut ws = zen_engine::Workspace::new().with_version(zen_engine::EngineVersion::V2);
        ws.set_policy("policy", located_policy(extra));
        let singles: Vec<Value> = (0..ROWS)
            .map(|x| {
                let r = ws
                    .evaluate_pinned(
                        &policy_request(x, TraceFormat::Off),
                        &pinned(row_seed(131, x)),
                    )
                    .unwrap();
                serde_json::to_value(&r.output).unwrap()
            })
            .collect();
        let requests: Vec<_> = (0..ROWS)
            .map(|x| policy_request(x, TraceFormat::Off))
            .collect();
        let batch = ws.evaluate_batch_pinned(&requests, &pinned(131));
        for (x, result) in batch.into_iter().enumerate() {
            assert_eq!(
                serde_json::to_value(&result.unwrap().output).unwrap(),
                singles[x],
                "policy batch row {x} ({extra})"
            );
        }
        singles
    };
    let plain = run(false);
    let extra = run(true);
    for (a, b) in plain.iter().zip(&extra) {
        let mut b = b.clone();
        assert!(b["customer"]["first"].is_number());
        b["customer"].as_object_mut().unwrap().remove("first");
        assert_eq!(a, &b);
        assert_ne!(a["customer"]["lucky"], a["customer"]["after"]);
    }
}

#[test]
fn a_seed_is_written_only_when_a_row_draws() {
    let d = decision(
        chain(vec![
            input(),
            expressions("calc", &[("r", "x > 3 ? rand(100) : 0")], json!({})),
            output(),
        ]),
        &[],
    );
    let inputs: Vec<Variable> = (0..ROWS).map(row).collect();
    let batch = block(d.evaluate_batch(&inputs, options(TraceFormat::V1, 9)));
    for (x, result) in batch.into_iter().enumerate() {
        let t = serde_json::to_value(result.unwrap().trace.unwrap()).unwrap();
        match x > 3 {
            true => assert_eq!(t["seed"], json!(row_seed(9, x))),
            false => assert!(t.get("seed").is_none(), "row {x}: {t}"),
        }
    }
}

fn table_policy(extra: bool) -> zen_engine::policy::PolicyDocument {
    let mut rules = vec![
        json!({"_id": "r1", "i1": "rand(10) > 6", "o1": "rand(1000000)"}),
        json!({"_id": "r2", "i1": "> 3", "o1": "rand(1000000) + 1"}),
        json!({"_id": "r3", "i1": "", "o1": "rand(1000)"}),
    ];
    if extra {
        rules.insert(
            0,
            json!({"_id": "r0", "i1": "rand(10) > 20", "o1": "rand(5)"}),
        );
    }
    let mut document = serde_json::to_value(policy_document()).unwrap();
    let blocks = document["blocks"].as_array_mut().unwrap();
    blocks.push(
        json!({"id": "dt-customer", "type": "decisionTable", "props": {"data": {
            "hitPolicy": "first",
            "columns": [
                {"id": "i1", "field": "customer.age", "kind": "input"},
                {"id": "o1", "field": "customer.tier", "kind": "output"}
            ],
            "rules": rules
        }}}),
    );
    blocks.push(
        json!({"id": "dt-company", "type": "decisionTable", "props": {"data": {
            "hitPolicy": "first",
            "columns": [
                {"id": "i1", "field": "company.revenue", "kind": "input"},
                {"id": "o1", "field": "company.bonus", "kind": "output"}
            ],
            "rules": [
                {"_id": "c1", "i1": "> 50 and rand(10) > 4", "o1": "rand(1000000)"},
                {"_id": "c2", "i1": "", "o1": "rand(1000000) * 2"}
            ]
        }}}),
    );
    serde_json::from_value(document).unwrap()
}

#[test]
fn policy_tables_draw_per_row_by_rule_and_column() {
    let run = |extra: bool| {
        let mut ws = zen_engine::Workspace::new().with_version(zen_engine::EngineVersion::V2);
        ws.set_policy("policy", table_policy(extra));
        let base = 137;
        let singles: Vec<Value> = (0..ROWS)
            .map(|x| {
                let r = ws
                    .evaluate_pinned(
                        &policy_request(x, TraceFormat::Off),
                        &pinned(row_seed(base, x)),
                    )
                    .unwrap();
                serde_json::to_value(&r.output).unwrap()
            })
            .collect();
        let requests: Vec<_> = (0..ROWS)
            .map(|x| policy_request(x, TraceFormat::Off))
            .collect();
        let batch = ws.evaluate_batch_pinned(&requests, &pinned(base));
        for (x, result) in batch.into_iter().enumerate() {
            assert_eq!(
                serde_json::to_value(&result.unwrap().output).unwrap(),
                singles[x],
                "policy table batch row {x} ({extra})"
            );
        }
        let rows: Vec<Value> = (0..ROWS).map(policy_input).collect();
        let built = Built::nested(&rows).expect("columns");
        let columns = built.columns();
        let output = ws
            .evaluate_columns_pinned(&Arc::from("policy"), &[], &columns, &pinned(base))
            .unwrap();
        for (x, single) in singles.iter().enumerate() {
            assert_eq!(
                &serde_json::to_value(output.row(x)).unwrap(),
                single,
                "policy table columnar row {x} ({extra})"
            );
        }
        singles
    };
    let plain = run(false);
    let extra = run(true);
    assert_eq!(plain, extra);
    assert_eq!(
        distinct(plain.iter().map(|v| v["customer"]["tier"].clone())),
        ROWS
    );
    let bonuses: Vec<Value> = plain
        .iter()
        .flat_map(|v| v["customer"]["companies"].as_array().unwrap().clone())
        .map(|c| c["bonus"].clone())
        .collect();
    assert!(bonuses.iter().all(Value::is_number), "{bonuses:?}");
    assert!(distinct(bonuses.iter().cloned()) > bonuses.len() / 2);
    assert_eq!(unrowed_draws(), 0);
}

fn dollar_tables(version: zen_engine::EngineVersion, rooted: bool) -> Decision {
    let first = table(
        "first",
        "first",
        json!([{"id": "i1", "name": "d", "field": "rand(100)"}, {"id": "i2", "name": "x", "field": "x"}]),
        json!([{"id": "o1", "name": "band", "field": "band"}, {"id": "o2", "name": "v", "field": "v"}]),
        json!([
            {"_id": "a", "i1": "< 50", "i2": "", "o1": "'low'", "o2": "$"},
            {"_id": "b", "i1": "> 1000", "i2": "> 100", "o1": "'never'", "o2": "$"},
            {"_id": "c", "i1": "", "i2": "", "o1": "'high'", "o2": "$ + 0"}
        ]),
        json!({"passThrough": true, "outputPath": "first"}),
    );
    let gathered = table(
        "gathered",
        "collect",
        json!([{"id": "i1", "name": "d", "field": "rand(100) + x"}]),
        json!([{"id": "o1", "name": "rule", "field": "rule"}, {"id": "o2", "name": "v", "field": "v"}]),
        json!([
            {"_id": "a", "i1": "< 60", "o1": "'a'", "o2": "$"},
            {"_id": "b", "i1": ">= 40", "o1": "'b'", "o2": "{d: $}"}
        ]),
        json!({"passThrough": true, "outputPath": "gathered"}),
    );
    let plain = table(
        "plain",
        "first",
        json!([{"id": "i1", "name": "d", "field": "rand(100)"}, {"id": "i2", "name": "p"}]),
        json!([{"id": "o1", "name": "band", "field": "band"}, {"id": "o2", "name": "v", "field": "v"}]),
        json!([
            {"_id": "a", "i1": "$ < 50 and $root != null", "i2": "$ < 50", "o1": "'low'", "o2": "$"},
            {"_id": "b", "i1": "", "i2": "", "o1": "'high'", "o2": "$"}
        ]),
        json!({"passThrough": true, "outputPath": "plain"}),
    );
    let nodes = match rooted {
        true => vec![input(), plain, output()],
        false => vec![input(), first, gathered, output()],
    };
    DecisionEngine::default()
        .with_version(version)
        .with_loader(Arc::new(MemoryLoader::default()))
        .create_decision(content(chain(nodes)))
        .unwrap()
}

fn banded_hold(name: &str, rows: &[Value], key: &str) {
    for row in rows {
        let banded = &row[key];
        let v = banded["v"].as_f64().unwrap();
        let low = banded["band"] == json!("low");
        assert_eq!(v < 50.0, low, "{name}: {row}");
        assert!(low || banded["band"] == json!("high"), "{name}: {row}");
    }
    assert!(distinct(rows.iter().map(|r| r[key]["band"].clone())) == 2 || rows.len() < 20);
}

fn dollars_hold(name: &str, rows: &[Value]) {
    banded_hold(name, rows, "first");
    for row in rows {
        let gathered = row["gathered"].as_array().unwrap();
        assert!(!gathered.is_empty(), "{name}: {row}");
        let mut values = Vec::new();
        for item in gathered {
            let v = match item["rule"].as_str().unwrap() {
                "a" => item["v"].as_f64().unwrap(),
                _ => item["v"]["d"].as_f64().unwrap(),
            };
            match item["rule"].as_str().unwrap() {
                "a" => assert!(v < 60.0, "{name}: {row}"),
                _ => assert!(v >= 40.0, "{name}: {row}"),
            }
            values.push(v);
        }
        assert!(values.windows(2).all(|w| w[0] == w[1]), "{name}: {row}");
    }
}

fn dollar_singles(d: &Decision) -> Vec<Value> {
    (0..40)
        .map(|x| {
            let r = block(d.evaluate_with_opts(row(x % ROWS), options(TraceFormat::Off, x as u64)));
            serde_json::to_value(&r.unwrap().result).unwrap()
        })
        .collect()
}

fn untraced_agree(name: &str, d: &Decision, base: u64) -> Vec<Value> {
    let singles: Vec<Value> = (0..ROWS)
        .map(|x| {
            let r =
                block(d.evaluate_with_opts(row(x), options(TraceFormat::Off, row_seed(base, x))));
            serde_json::to_value(&r.unwrap().result).unwrap()
        })
        .collect();
    let inputs: Vec<Variable> = (0..ROWS).map(row).collect();
    let batch = block(d.evaluate_batch(&inputs, options(TraceFormat::Off, base)));
    for (x, result) in batch.into_iter().enumerate() {
        let result = serde_json::to_value(&result.unwrap().result).unwrap();
        assert_eq!(result, singles[x], "{name}: batch row {x}");
    }
    let rows: Vec<Value> = (0..ROWS).map(row_json).collect();
    let built = Built::new(&rows).expect("columns");
    let columns = built.columns();
    let output = block(d.evaluate_columns(&columns, options(TraceFormat::Off, base)));
    for (x, single) in singles.iter().enumerate() {
        let got = serde_json::to_value(output.row(x)).unwrap();
        assert_eq!(&got, single, "{name}: columnar row {x}");
    }
    singles
}

#[test]
fn a_dollar_in_a_cell_is_the_field_value_its_rule_matched() {
    let v1 = dollar_singles(&dollar_tables(zen_engine::EngineVersion::V1, false));
    dollars_hold("v1", &v1);
    assert!(distinct(v1.iter().map(|r| r["first"]["v"].clone())) > 10);
    let rooted = dollar_singles(&dollar_tables(zen_engine::EngineVersion::V1, true));
    banded_hold("v1 rooted", &rooted, "plain");
    let v2 = dollar_tables(zen_engine::EngineVersion::V2, false);
    let v2_rooted = dollar_tables(zen_engine::EngineVersion::V2, true);
    for base in [3, 59, 211] {
        dollars_hold("v2 paths", &agree("dollar tables", &v2, base));
        banded_hold(
            "v2 rooted paths",
            &untraced_agree("rooted dollar table", &v2_rooted, base),
            "plain",
        );
    }
    let singles = dollar_singles(&v2);
    dollars_hold("v2 singles", &singles);
    assert!(distinct(singles.iter().map(|r| r["first"]["v"].clone())) > 10);
    banded_hold("v2 rooted", &dollar_singles(&v2_rooted), "plain");
    assert_eq!(unrowed_draws(), 0);
}

fn banded_policy() -> zen_engine::policy::PolicyDocument {
    let table = |id: &str, read: &str, output: &str| {
        json!({"id": id, "type": "decisionTable", "props": {"data": {
            "hitPolicy": "first",
            "columns": [
                {"id": "i1", "field": "rand(100)", "kind": "input"},
                {"id": "o1", "field": output, "kind": "output"}
            ],
            "rules": [
                {"_id": "low", "i1": format!("$ < 50 and {read} >= 0"), "o1": "'low'"},
                {"_id": "high", "i1": format!("$ >= 50 and {read} >= 0"), "o1": "'high'"}
            ]
        }}})
    };
    let mut document = serde_json::to_value(policy_document()).unwrap();
    let blocks = document["blocks"].as_array_mut().unwrap();
    blocks.truncate(2);
    blocks.push(table("dt-customer", "customer.age", "customer.band"));
    blocks.push(table(
        "dt-indexed",
        "customer.companies[0].revenue",
        "customer.indexed",
    ));
    blocks.push(table("dt-company", "company.revenue", "company.band"));
    blocks.push(table(
        "dt-company-indexed",
        "customer.companies[0].revenue",
        "company.indexed",
    ));
    serde_json::from_value(document).unwrap()
}

fn bands(output: &Value) -> Vec<Value> {
    let customer = &output["customer"];
    [customer["band"].clone(), customer["indexed"].clone()]
        .into_iter()
        .chain(
            customer["companies"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|c| [c["band"].clone(), c["indexed"].clone()]),
        )
        .collect()
}

fn bands_hold(name: &str, outputs: &[Value]) {
    let all: Vec<Value> = outputs.iter().flat_map(bands).collect();
    for band in &all {
        assert!(
            *band == json!("low") || *band == json!("high"),
            "{name}: {outputs:?}"
        );
    }
    assert_eq!(
        distinct(outputs.iter().map(|o| o["customer"]["band"].clone())),
        2
    );
    assert_eq!(distinct(all), 2);
}

#[test]
fn a_policy_cell_reads_the_field_its_column_evaluated_once() {
    const RUNS: usize = 40;
    let base = 41;
    let singles = |version: zen_engine::EngineVersion| -> Vec<Value> {
        let mut ws = zen_engine::Workspace::new().with_version(version);
        ws.set_policy("policy", banded_policy());
        (0..RUNS)
            .map(|x| {
                let r = ws
                    .evaluate_pinned(
                        &policy_request(x, TraceFormat::Off),
                        &pinned(row_seed(base, x)),
                    )
                    .unwrap();
                serde_json::to_value(&r.output).unwrap()
            })
            .collect()
    };
    bands_hold("v1", &singles(zen_engine::EngineVersion::V1));
    let v2 = singles(zen_engine::EngineVersion::V2);
    bands_hold("v2 singles", &v2);
    let mut ws = zen_engine::Workspace::new().with_version(zen_engine::EngineVersion::V2);
    ws.set_policy("policy", banded_policy());
    for trace in [TraceFormat::V1, TraceFormat::Off] {
        let requests: Vec<_> = (0..RUNS).map(|x| policy_request(x, trace)).collect();
        let batch = ws.evaluate_batch_pinned(&requests, &pinned(base));
        for (x, result) in batch.into_iter().enumerate() {
            assert_eq!(
                serde_json::to_value(&result.unwrap().output).unwrap(),
                v2[x],
                "banded policy batch row {x} ({trace:?})"
            );
        }
    }
    let rows: Vec<Value> = (0..RUNS).map(policy_input).collect();
    let built = Built::nested(&rows).expect("columns");
    let columns = built.columns();
    let output = ws
        .evaluate_columns_pinned(&Arc::from("policy"), &[], &columns, &pinned(base))
        .unwrap();
    for (x, single) in v2.iter().enumerate() {
        assert_eq!(
            &serde_json::to_value(output.row(x)).unwrap(),
            single,
            "banded policy columnar row {x}"
        );
    }
    assert_eq!(unrowed_draws(), 0);
}
