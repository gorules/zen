use serde_json::{json, Value};
use std::sync::Arc;
use zen_engine::model::DecisionContent;
use zen_engine::{DecisionEngine, EngineVersion, EvaluationOptions, Variable};

fn graph(node: Value) -> Value {
    json!({
        "nodes": [
            {"id": "in", "name": "in", "type": "inputNode"},
            node,
            {"id": "out", "name": "out", "type": "outputNode"}
        ],
        "edges": [
            {"id": "e1", "sourceId": "in", "targetId": "node", "type": "edge"},
            {"id": "e2", "sourceId": "node", "targetId": "out", "type": "edge"}
        ]
    })
}

fn expressions(pairs: &[(&str, &str)]) -> Value {
    let list: Vec<Value> = pairs
        .iter()
        .enumerate()
        .map(|(i, (key, value))| json!({"id": format!("x{i}"), "key": key, "value": value}))
        .collect();
    graph(
        json!({"id": "node", "name": "node", "type": "expressionNode", "content": {"expressions": list}}),
    )
}

fn table(policy: &str, field: &str, cells: &[&str]) -> Value {
    let rules: Vec<Value> = cells
        .iter()
        .enumerate()
        .map(|(i, cell)| json!({"_id": format!("r{i}"), "i0": cell, "o0": i.to_string()}))
        .collect();
    graph(
        json!({"id": "node", "name": "node", "type": "decisionTableNode", "content": {
            "hitPolicy": policy,
            "inputs": [{"id": "i0", "field": field}],
            "outputs": [{"id": "o0", "field": "out"}],
            "rules": rules
        }}),
    )
}

#[derive(Clone, Copy, Debug)]
enum Path {
    Repeated,
    Compiled,
    Batch,
}

fn outcomes(version: EngineVersion, path: Path, graph: &Value, input: &Value) -> Vec<Value> {
    let content: DecisionContent = serde_json::from_value(graph.clone()).unwrap();
    let engine = DecisionEngine::default().with_version(version);
    let mut decision = engine.create_decision(Arc::new(content)).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let one =
        |decision: &zen_engine::Decision| {
            runtime
                .block_on(decision.evaluate_with_opts(
                    Variable::from(input.clone()),
                    EvaluationOptions::default(),
                ))
                .map(|response| response.result.to_value())
                .unwrap_or_else(|error| json!({"error": error.to_string()}))
        };
    match path {
        Path::Repeated => (0..3).map(|_| one(&decision)).collect(),
        Path::Compiled => {
            decision.compile();
            (0..3).map(|_| one(&decision)).collect()
        }
        Path::Batch => {
            let rows = vec![Variable::from(input.clone()); 3];
            runtime
                .block_on(decision.evaluate_batch(&rows, EvaluationOptions::default()))
                .into_iter()
                .map(|row| {
                    row.map(|response| response.result.to_value())
                        .unwrap_or_else(|error| json!({"error": error.to_string()}))
                })
                .collect()
        }
    }
}

fn same_on_every_path(graph: &Value, input: &Value, want: Value) {
    same_on_paths_of(&[EngineVersion::V1, EngineVersion::V2], graph, input, want);
}

fn same_on_paths_of(versions: &[EngineVersion], graph: &Value, input: &Value, want: Value) {
    for path in [Path::Repeated, Path::Compiled, Path::Batch] {
        for &version in versions {
            for (call, got) in outcomes(version, path, graph, input)
                .into_iter()
                .enumerate()
            {
                assert_eq!(got, want, "{version:?} {path:?} call {call}");
            }
        }
    }
}

#[test]
fn a_field_can_hold_the_fields_built_so_far() {
    same_on_every_path(
        &expressions(&[("a", "1"), ("b", "$")]),
        &json!({}),
        json!({"a": 1, "b": {"a": 1}}),
    );
    same_on_every_path(
        &expressions(&[("r", "1"), ("s", "[$]")]),
        &json!({}),
        json!({"r": 1, "s": [{"r": 1}]}),
    );
    same_on_every_path(
        &expressions(&[("a.c", "1"), ("a.b", "$.a")]),
        &json!({}),
        json!({"a": {"b": {"c": 1}, "c": 1}}),
    );
    same_on_every_path(
        &expressions(&[("big", "false"), ("res", "$root")]),
        &json!({}),
        json!({"big": false, "res": {"$": {"big": false}}}),
    );
}

#[test]
fn a_field_read_earlier_keeps_its_value_when_the_branch_grows() {
    same_on_every_path(
        &expressions(&[("a.b", "1"), ("n", "$.a"), ("a.c", "2")]),
        &json!({}),
        json!({"a": {"b": 1, "c": 2}, "n": {"b": 1}}),
    );
    same_on_every_path(
        &expressions(&[("a.b.c", "1"), ("x", "[$.a.b]"), ("a.b.d", "2")]),
        &json!({}),
        json!({"a": {"b": {"c": 1, "d": 2}}, "x": [{"c": 1}]}),
    );
}

#[test]
fn a_date_matches_every_text_cell_naming_it() {
    let input = json!({"x": "2024-01-01"});
    for _ in 0..20 {
        same_on_every_path(
            &table("first", "d(x)", &["'2024-01-01'", "'2024'"]),
            &input,
            json!({"out": 0}),
        );
        same_on_every_path(
            &table("first", "d(x)", &["'a'", "'2024-01'", "'2024-01-01'"]),
            &input,
            json!({"out": 1}),
        );
        same_on_every_path(
            &table("collect", "d(x)", &["'2024-01-01'", "'2024-01'", ""]),
            &input,
            json!([{"out": 0}, {"out": 1}, {"out": 2}]),
        );
        same_on_every_path(
            &table("first", "d(x)", &["'2023-12-31', '2024'", "'2024-01-01'"]),
            &input,
            json!({"out": 0}),
        );
    }
}

fn chained(nodes: Vec<Value>) -> Value {
    let mut all = vec![json!({"id": "in", "name": "in", "type": "inputNode"})];
    all.extend(nodes);
    all.push(json!({"id": "out", "name": "out", "type": "outputNode"}));
    let ids: Vec<String> = all
        .iter()
        .map(|n| n["id"].as_str().unwrap().to_string())
        .collect();
    let edges: Vec<Value> = ids
        .windows(2)
        .map(|w| json!({"id": format!("{}-{}", w[0], w[1]), "sourceId": w[0], "targetId": w[1], "type": "edge"}))
        .collect();
    json!({"nodes": all, "edges": edges})
}

fn batch_rows_match_single_rows(graph: &Value, rows: &[Value]) {
    batch_rows_match(graph, rows, |row| {
        outcomes(EngineVersion::V1, Path::Repeated, graph, row).remove(0)
    });
}

fn batch_rows_match(graph: &Value, rows: &[Value], want: impl Fn(&Value) -> Value) {
    let content: DecisionContent = serde_json::from_value(graph.clone()).unwrap();
    let decision = DecisionEngine::default()
        .with_version(EngineVersion::V2)
        .create_decision(Arc::new(content))
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let inputs: Vec<Variable> = rows.iter().cloned().map(Variable::from).collect();
    let batch = runtime.block_on(decision.evaluate_batch(&inputs, EvaluationOptions::default()));
    for (at, (row, got)) in rows.iter().zip(batch).enumerate() {
        let got = got
            .map(|response| response.result.to_value())
            .unwrap_or_else(|error| json!({"error": error.to_string()}));
        assert_eq!(got, want(row), "row {at}");
    }
}

#[test]
fn a_batch_row_reads_earlier_nodes_beside_its_own_fields() {
    batch_rows_match_single_rows(
        &chained(vec![
            json!({"id": "calc", "name": "calc", "type": "expressionNode", "content": {
                "expressions": [
                    {"id": "a", "key": "q", "value": "$"},
                    {"id": "b", "key": "n", "value": "$nodes.in"},
                    {"id": "c", "key": "m", "value": "$nodes.in.x + 1"}
                ]
            }}),
        ]),
        &[json!({"x": 1}), json!({"x": 2})],
    );
}

#[test]
fn a_batch_row_sees_a_field_another_node_replaced() {
    let graph = |read: &str| {
        chained(vec![
            json!({"id": "first", "name": "first", "type": "expressionNode", "content": {
                "expressions": [{"id": "a", "key": "obj", "value": "{q: 1}"}],
                "passThrough": true
            }}),
            json!({"id": "second", "name": "second", "type": "expressionNode", "content": {
                "expressions": [{"id": "b", "key": "x", "value": read}],
                "inputField": "obj"
            }}),
        ])
    };
    let rows = [json!({"obj": {"p": 1}}), json!({"obj": "s"}), json!({})];
    batch_rows_match_single_rows(&graph("zz ?? 1"), &rows);
    batch_rows_match_single_rows(&graph("p ?? 9"), &rows);
    batch_rows_match_single_rows(&graph("q"), &rows);
}

fn wide_table(policy: &str, inputs: Value, rules: Vec<Value>) -> Value {
    graph(
        json!({"id": "node", "name": "node", "type": "decisionTableNode", "content": {
            "hitPolicy": policy,
            "inputs": inputs,
            "outputs": [{"id": "o0", "field": "v"}],
            "rules": rules
        }}),
    )
}

fn same_as_version_1_without_compile(graph: &Value, input: &Value, want: Value) {
    for path in [Path::Repeated, Path::Compiled, Path::Batch] {
        for got in outcomes(EngineVersion::V2, path, graph, input) {
            assert_eq!(got, want, "V2 {path:?}");
        }
    }
    for got in outcomes(EngineVersion::V1, Path::Repeated, graph, input) {
        assert_eq!(got, want, "V1 without compile");
    }
}

#[test]
fn a_table_cell_reads_the_last_tested_value_however_many_rules_there_are() {
    for padding in [0, 3, 7, 20] {
        let mut rules = vec![json!({"_id": "r0", "i0": "", "o0": "$"})];
        for at in 0..padding {
            rules.push(
                json!({"_id": format!("p{at}"), "i0": format!("\"q{at}\""), "o0": at.to_string()}),
            );
        }
        same_as_version_1_without_compile(
            &wide_table("first", json!([{"id": "i0", "field": "s"}]), rules.clone()),
            &json!({"s": "x"}),
            json!({}),
        );
        rules.rotate_left(1);
        same_as_version_1_without_compile(
            &wide_table("first", json!([{"id": "i0", "field": "s"}]), rules),
            &json!({"s": "x"}),
            match padding {
                0 => json!({}),
                _ => json!({"v": "x"}),
            },
        );
    }
}

#[test]
fn version_1_keeps_its_released_table_results_after_compile() {
    let mut rules = vec![json!({"_id": "r0", "i0": "", "o0": "$"})];
    for at in 1..8 {
        rules.push(
            json!({"_id": format!("r{at}"), "i0": format!("'k{at}'"), "o0": format!("'{at}'")}),
        );
    }
    let graph = wide_table("first", json!([{"id": "i0", "field": "s"}]), rules);
    let input = json!({"s": "x"});
    for got in outcomes(EngineVersion::V1, Path::Repeated, &graph, &input) {
        assert_eq!(got, json!({}));
    }
    for got in outcomes(EngineVersion::V1, Path::Compiled, &graph, &input) {
        assert_eq!(got, json!({"v": "x"}));
    }
}

#[test]
fn a_table_column_can_test_the_value_of_the_column_before_it() {
    let rules = vec![
        json!({"_id": "a", "i0": "> 1", "i1": "> 10", "o0": "'big'"}),
        json!({"_id": "b", "i0": "", "i1": "", "o0": "'other'"}),
    ];
    let inputs = json!([{"id": "i0", "field": "x"}, {"id": "i1", "field": "$"}]);
    same_on_every_path(
        &wide_table("first", inputs.clone(), rules.clone()),
        &json!({"x": 20}),
        json!({"v": "big"}),
    );
    same_on_every_path(
        &wide_table("first", inputs, rules),
        &json!({"x": 5}),
        json!({"v": "other"}),
    );
}

#[test]
fn a_policy_date_input_is_read_in_the_evaluation_zone() {
    let policy: zen_engine::policy::PolicyDocument = serde_json::from_value(json!({
        "blocks": [
            {"id": "dm", "type": "dataModel", "props": {"data": {"name": "c", "properties": [
                {"id": "p1", "name": "d", "type": "date", "array": false, "optional": false},
                {"id": "p2", "name": "s", "type": "string", "array": false, "optional": false}
            ]}}, "children": []},
            {"id": "e1", "type": "expression", "props": {"data": {
                "key": "c.typed", "value": "c.d == d('2025-01-01')"
            }}},
            {"id": "e2", "type": "expression", "props": {"data": {
                "key": "c.text", "value": "d(c.s) == d('2025-01-01')"
            }}},
            {"id": "e3", "type": "expression", "props": {"data": {
                "key": "c.shown", "value": "d(c.d).format('%Y-%m-%d %H:%M %z')"
            }}}
        ]
    }))
    .unwrap();
    let mut workspace = zen_engine::Workspace::new().with_version(EngineVersion::V2);
    workspace.set_policy("policy", policy);
    let request = zen_engine::policy::EvaluateRequest {
        policy_path: Arc::from("policy"),
        input: Variable::from(json!({"c": {"d": "2025-01-01", "s": "2025-01-01"}})),
        goals: Vec::new(),
        trace: false,
    };
    for zone in [
        "Europe/Berlin",
        "America/St_Johns",
        "Pacific/Kiritimati",
        "UTC",
    ] {
        let options = EvaluationOptions {
            now: zen_engine::context::parse_instant("2025-08-19T16:55:02.078Z"),
            timezone: zen_engine::context::parse_timezone(zone),
            ..Default::default()
        };
        let single = workspace.evaluate_pinned(&request, &options).unwrap();
        let batch = workspace
            .evaluate_batch_pinned(&[request.clone(), request.clone()], &options)
            .remove(1)
            .unwrap();
        for output in [single.output.to_value(), batch.output.to_value()] {
            assert_eq!(output["c"]["typed"], json!(true), "{zone} {output}");
            assert_eq!(output["c"]["text"], json!(true), "{zone} {output}");
            assert!(
                output["c"]["shown"]
                    .as_str()
                    .unwrap()
                    .starts_with("2025-01-01 00:00"),
                "{zone} {output}"
            );
        }
    }
}

#[test]
fn a_graph_date_input_is_read_in_the_evaluation_zone() {
    let schema =
        json!({"type": "object", "properties": {"x": {"type": "string", "format": "date"}}})
            .to_string();
    let graph = json!({
        "nodes": [
            {"id": "in", "name": "in", "type": "inputNode", "content": {"schema": schema}},
            {"id": "node", "name": "node", "type": "expressionNode", "content": {"expressions": [
                {"id": "a", "key": "typed", "value": "x == d('2025-01-01')"},
                {"id": "b", "key": "shown", "value": "d(x).format('%Y-%m-%d %H:%M')"}
            ]}},
            {"id": "out", "name": "out", "type": "outputNode"}
        ],
        "edges": [
            {"id": "e1", "sourceId": "in", "targetId": "node", "type": "edge"},
            {"id": "e2", "sourceId": "node", "targetId": "out", "type": "edge"}
        ]
    });
    let content: DecisionContent = serde_json::from_value(graph).unwrap();
    let mut decision = DecisionEngine::default()
        .with_version(EngineVersion::V2)
        .create_decision(Arc::new(content))
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for zone in [
        "Europe/Berlin",
        "America/St_Johns",
        "Pacific/Kiritimati",
        "UTC",
    ] {
        let options = EvaluationOptions {
            now: zen_engine::context::parse_instant("2025-08-19T16:55:02.078Z"),
            timezone: zen_engine::context::parse_timezone(zone),
            ..Default::default()
        };
        let input = || Variable::from(json!({"x": "2025-01-01"}));
        let mut outputs = Vec::new();
        for _ in 0..3 {
            outputs.push(runtime.block_on(decision.evaluate_with_opts(input(), options)));
        }
        outputs.extend(runtime.block_on(decision.evaluate_batch(&[input(), input()], options)));
        decision.compile();
        outputs.push(runtime.block_on(decision.evaluate_with_opts(input(), options)));
        for (at, output) in outputs.into_iter().enumerate() {
            let output = output.unwrap().result.to_value();
            assert_eq!(output["typed"], json!(true), "{zone} call {at} {output}");
            assert_eq!(
                output["shown"],
                json!("2025-01-01 00:00"),
                "{zone} call {at} {output}"
            );
        }
    }
}

#[test]
fn script_dates_agree_far_from_today() {
    let bodies = [
        "({ v: new Date(2100, 6, 1).getTimezoneOffset(), w: new Date(2100, 0, 1).getTimezoneOffset() })",
        "({ v: new Date(2250, 6, 1, 12).getTime(), w: new Date(2399, 11, 31, 23, 59).getHours() })",
        "({ v: new Date(-62183203200000).toString().split(' ')[3] })",
        "({ v: new Date(-62183203200000).toLocaleString().split(',')[0] })",
        "({ v: String(new Date(8.6e15)), w: new Date(-8.6e15).getFullYear() })",
        "({ v: new Date(['2024-01-01']).getTime(), w: new Date([5]).getTime() })",
        "({ v: new Date({ valueOf: () => 86400000 }).getTime(), w: new Date({ toString: () => '2024-03-01T00:00:00Z' }).getTime() })",
    ];
    for body in bodies {
        let source = format!("export const handler = async (input) => {body};");
        let graph = graph(
            json!({"id": "node", "name": "node", "type": "functionNode", "content": {"source": source}}),
        );
        let want = outcomes(EngineVersion::V1, Path::Repeated, &graph, &json!({})).remove(0);
        assert!(want.get("error").is_none(), "{body} {want}");
        for path in [Path::Repeated, Path::Compiled, Path::Batch] {
            for got in outcomes(EngineVersion::V2, path, &graph, &json!({})) {
                assert_eq!(got, want, "{body} {path:?}");
            }
        }
    }
    let source = "export const handler = async (input) => ({ v: new Date(2020n).getTime() });";
    let graph = graph(
        json!({"id": "node", "name": "node", "type": "functionNode", "content": {"source": source}}),
    );
    for version in [EngineVersion::V1, EngineVersion::V2] {
        let got = outcomes(version, Path::Repeated, &graph, &json!({})).remove(0);
        assert!(got.get("error").is_some(), "{version:?} {got}");
    }
}

#[test]
fn a_script_error_names_its_node_on_every_traced_batch_row() {
    let graph = graph(json!({
        "id": "node", "name": "node", "type": "functionNode",
        "content": {"source": "export const handler = async (input) => { throw new Error('boom'); }"}
    }));
    let content: DecisionContent = serde_json::from_value(graph).unwrap();
    let decision = DecisionEngine::default()
        .with_version(EngineVersion::V2)
        .create_decision(Arc::new(content))
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let inputs: Vec<Variable> = (1..=3).map(|x| Variable::from(json!({"x": x}))).collect();
    let shown = |error: Box<zen_engine::EvaluationError>| serde_json::to_value(&error).unwrap();
    let single = shown(
        runtime
            .block_on(decision.evaluate(inputs[0].clone()))
            .unwrap_err(),
    );
    assert!(single.to_string().contains("node:node:"), "{single}");
    for trace in [true, true] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        let rows = runtime.block_on(decision.evaluate_batch(&inputs, options));
        for (at, row) in rows.into_iter().enumerate() {
            let got = shown(row.unwrap_err());
            let message = |value: &Value| value["source"].to_string();
            assert!(
                got.to_string().contains("node:node:"),
                "{trace:?} row {at}: {got}"
            );
            assert_eq!(message(&got), message(&single), "{trace:?} row {at}");
        }
    }
}

#[test]
fn a_loop_entry_reading_earlier_entries_in_a_closure_keeps_every_item() {
    let graph = graph(json!({
        "id": "node", "name": "node", "type": "expressionNode",
        "content": {
            "inputField": "items",
            "executionMode": "loop",
            "expressions": [
                {"id": "a", "key": "s", "value": "k"},
                {"id": "b", "key": "o", "value": "some([1], $.s == 'a')"}
            ]
        }
    }));
    same_on_every_path(
        &graph,
        &json!({"items": [{"k": "a"}, {"k": "b"}]}),
        json!([{"s": "a", "o": true}, {"s": "b", "o": false}]),
    );
}

#[test]
fn tracing_keeps_a_table_field_that_reads_the_previous_cell() {
    let graph = graph(json!({
        "id": "node", "name": "node", "type": "decisionTableNode",
        "content": {
            "hitPolicy": "collect",
            "inputs": [{"id": "i0", "field": "p"}, {"id": "i1", "field": "$ ?? 0"}],
            "outputs": [{"id": "o0", "field": "o"}],
            "rules": [
                {"_id": "r0", "i1": "", "o0": "0"},
                {"_id": "r1", "i0": "> 0", "i1": "", "o0": "1"},
                {"_id": "r2", "i0": "> 0", "i1": "!= null", "o0": "$"}
            ]
        }
    }));
    let content: DecisionContent = serde_json::from_value(graph).unwrap();
    let content = Arc::new(content);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let want = json!([{"o": 0}, {"o": 1}, {"o": 2}]);
    for version in [EngineVersion::V1, EngineVersion::V2] {
        let decision = DecisionEngine::default()
            .with_version(version)
            .create_decision(content.clone())
            .unwrap();
        for trace in [false, true, true] {
            let options = EvaluationOptions {
                trace,
                ..Default::default()
            };
            for call in 0..3 {
                let got = runtime
                    .block_on(decision.evaluate_with_opts(Variable::from(json!({"p": 2})), options))
                    .unwrap()
                    .result
                    .to_value();
                assert_eq!(got, want, "{version:?} {trace:?} call {call}");
            }
            let rows = vec![Variable::from(json!({"p": 2})); 2];
            for (at, row) in runtime
                .block_on(decision.evaluate_batch(&rows, options))
                .into_iter()
                .enumerate()
            {
                assert_eq!(
                    row.unwrap().result.to_value(),
                    want,
                    "{version:?} {trace:?} batch row {at}"
                );
            }
        }
    }
}

#[test]
fn a_batch_row_reads_node_values_beside_an_input_field_built_upstream() {
    let graph = chained(vec![
        json!({"id": "n3", "name": "n3", "type": "expressionNode", "content": {"expressions": [
            {"id": "a", "key": "obj.k", "value": "1"}
        ]}}),
        json!({"id": "n4", "name": "n4", "type": "expressionNode", "content": {
            "inputField": "obj",
            "expressions": [
                {"id": "b", "key": "out", "value": "type($nodes.n3)"},
                {"id": "c", "key": "k", "value": "$nodes.n3.obj.k"}
            ]
        }}),
    ]);
    batch_rows_match_single_rows(&graph, &[json!({}), json!({"x": 1})]);
}

#[test]
fn a_batch_row_reads_node_values_after_a_table_writing_the_root() {
    let graph = chained(vec![
        json!({"id": "n0", "name": "n0", "type": "decisionTableNode", "content": {
            "hitPolicy": "first",
            "outputPath": "$",
            "inputs": [],
            "outputs": [{"id": "o", "field": "y"}],
            "rules": [{"_id": "r0", "o": "1"}]
        }}),
        json!({"id": "n1", "name": "n1", "type": "expressionNode", "content": {"expressions": [
            {"id": "a", "key": "got", "value": "$nodes.in"},
            {"id": "b", "key": "prev", "value": "$nodes.n0"}
        ]}}),
    ]);
    batch_rows_match_single_rows(&graph, &[json!({"a": 1}), json!({"a": 2})]);
}

#[test]
fn a_batch_trace_names_the_matched_row_like_a_single_trace() {
    let graph = graph(json!({
        "id": "node", "name": "node", "type": "decisionTableNode",
        "content": {
            "hitPolicy": "first",
            "inputs": [{"id": "i0", "field": "a"}, {"id": "i1", "field": "c"}],
            "outputs": [{"id": "o0", "field": "o"}],
            "rules": [{"_id": "r0", "_description": "x", "i0": "> 0", "i1": ">= 85", "o0": "1"}]
        }
    }));
    let content: DecisionContent = serde_json::from_value(graph).unwrap();
    let decision = DecisionEngine::default()
        .with_version(EngineVersion::V2)
        .create_decision(Arc::new(content))
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let request = Variable::from(json!({"a": 1, "c": 92.3}));
    let options = EvaluationOptions {
        trace: true,
        ..Default::default()
    };
    let matched = |response: zen_engine::DecisionGraphResponse| {
        let trace = serde_json::to_value(&response).unwrap()["trace"].clone();
        let node = trace["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["id"] == "node")
            .unwrap()
            .clone();
        node["rows"].clone()
    };
    let single = matched(
        runtime
            .block_on(decision.evaluate_with_opts(request.clone(), options))
            .unwrap(),
    );
    assert_eq!(single, json!([{"index": 0, "id": "r0"}]));
    let rows = vec![request.clone(), request.clone()];
    for (at, row) in runtime
        .block_on(decision.evaluate_batch(&rows, options))
        .into_iter()
        .enumerate()
    {
        assert_eq!(matched(row.unwrap()), single, "batch row {at}");
    }
}

#[test]
fn a_batch_row_keeps_a_null_written_under_an_upstream_scalar() {
    let graph = chained(vec![
        json!({"id": "n0", "name": "n0", "type": "expressionNode", "content": {"expressions": [
            {"id": "a", "key": "res", "value": "1"}
        ]}}),
        json!({"id": "n1", "name": "n1", "type": "expressionNode", "content": {
            "passThrough": true,
            "expressions": [{"id": "b", "key": "res.k", "value": "null"}]
        }}),
    ]);
    batch_rows_match_single_rows(&graph, &[json!({}), json!({})]);
}

#[test]
fn a_batch_row_keeps_an_object_of_null_leaves() {
    let graph = chained(vec![
        json!({"id": "n0", "name": "n0", "type": "expressionNode", "content": {"expressions": [
            {"id": "a", "key": "q", "value": "1"}
        ]}}),
        json!({"id": "n1", "name": "n1", "type": "expressionNode", "content": {
            "passThrough": true,
            "expressions": [{"id": "b", "key": "obj.a", "value": "null"}]
        }}),
        json!({"id": "n2", "name": "n2", "type": "expressionNode", "content": {"expressions": [
            {"id": "c", "key": "r", "value": "obj"},
            {"id": "d", "key": "t", "value": "type(obj)"}
        ]}}),
    ]);
    batch_rows_match_single_rows(&graph, &[json!({}), json!({})]);
}

#[test]
fn a_batch_row_keeps_nested_nulls_through_duplicate_edges() {
    let graph = json!({
        "nodes": [
            {"id": "in", "name": "in", "type": "inputNode"},
            {"id": "n4", "name": "n4", "type": "expressionNode", "content": {"expressions": [
                {"id": "a", "key": "v.w", "value": "null"}
            ]}},
            {"id": "out", "name": "out", "type": "outputNode"}
        ],
        "edges": [
            {"id": "e1", "sourceId": "in", "targetId": "n4", "type": "edge"},
            {"id": "e2", "sourceId": "n4", "targetId": "out", "type": "edge"},
            {"id": "e3", "sourceId": "n4", "targetId": "out", "type": "edge"}
        ]
    });
    batch_rows_match_single_rows(&graph, &[json!({}), json!({})]);
}

fn mixed_rows() -> Vec<Value> {
    vec![
        json!({"a": {"z": 1, "k": 3}}),
        json!({"a": 5}),
        json!({}),
        json!({"a": null}),
        json!({"a": {"k": {"m": 1}}}),
        json!({"a": [1]}),
    ]
}

#[test]
fn a_batch_row_keeps_a_null_only_where_its_parent_is_not_an_object() {
    let graph = chained(vec![
        json!({"id": "n0", "name": "n0", "type": "expressionNode", "content": {"expressions": [
            {"id": "a", "key": "obj", "value": "a"}
        ]}}),
        json!({"id": "n1", "name": "n1", "type": "expressionNode", "content": {
            "passThrough": true,
            "expressions": [{"id": "b", "key": "obj.k", "value": "null"}]
        }}),
        json!({"id": "n2", "name": "n2", "type": "expressionNode", "content": {"expressions": [
            {"id": "c", "key": "r", "value": "obj"},
            {"id": "d", "key": "t", "value": "type(obj)"},
            {"id": "e", "key": "u", "value": "obj.k"}
        ]}}),
    ]);
    batch_rows_match_single_rows(&graph, &mixed_rows());
}

#[test]
fn a_batch_row_keeps_a_deep_null_under_a_missing_branch() {
    let graph = chained(vec![
        json!({"id": "n0", "name": "n0", "type": "expressionNode", "content": {"expressions": [
            {"id": "a", "key": "x", "value": "a"}
        ]}}),
        json!({"id": "n1", "name": "n1", "type": "expressionNode", "content": {
            "passThrough": true,
            "expressions": [{"id": "b", "key": "x.k.z", "value": "null"}]
        }}),
        json!({"id": "n2", "name": "n2", "type": "expressionNode", "content": {"expressions": [
            {"id": "c", "key": "r", "value": "x"},
            {"id": "d", "key": "t", "value": "type(x.k)"}
        ]}}),
    ]);
    batch_rows_match_single_rows(&graph, &mixed_rows());
}

#[test]
fn a_batch_row_keeps_a_null_written_through_an_output_path_under_a_scalar() {
    let graph = chained(vec![
        json!({"id": "n0", "name": "n0", "type": "expressionNode", "content": {"expressions": [
            {"id": "a", "key": "res", "value": "1"}
        ]}}),
        json!({"id": "n1", "name": "n1", "type": "expressionNode", "content": {
            "passThrough": true,
            "outputPath": "res.k",
            "expressions": [{"id": "b", "key": "obj", "value": "null"}]
        }}),
        json!({"id": "n2", "name": "n2", "type": "expressionNode", "content": {"expressions": [
            {"id": "c", "key": "items", "value": "res"}
        ]}}),
    ]);
    batch_rows_match_single_rows(&graph, &[json!({}), json!({})]);
}

#[test]
fn a_batch_row_keeps_a_null_under_a_scalar_through_duplicate_edges() {
    let graph = json!({
        "nodes": [
            {"id": "in", "name": "in", "type": "inputNode"},
            {"id": "n0", "name": "n0", "type": "expressionNode", "content": {"expressions": [
                {"id": "a", "key": "res", "value": "1"}
            ]}},
            {"id": "n1", "name": "n1", "type": "expressionNode", "content": {
                "passThrough": true,
                "expressions": [{"id": "b", "key": "res.k", "value": "null"}]
            }},
            {"id": "out", "name": "out", "type": "outputNode"}
        ],
        "edges": [
            {"id": "e1", "sourceId": "in", "targetId": "n0", "type": "edge"},
            {"id": "e2", "sourceId": "n0", "targetId": "n1", "type": "edge"},
            {"id": "e3", "sourceId": "n1", "targetId": "out", "type": "edge"},
            {"id": "e4", "sourceId": "n1", "targetId": "out", "type": "edge"}
        ]
    });
    batch_rows_match_single_rows(&graph, &[json!({}), json!({})]);
}

#[test]
fn a_batch_row_drops_a_key_nulled_by_a_switch_reaching_the_output_twice() {
    let graph = json!({
        "nodes": [
            {"id": "in", "name": "in", "type": "inputNode"},
            {"id": "n0", "name": "n0", "type": "expressionNode", "content": {
                "passThrough": true,
                "expressions": [{"id": "a", "key": "q", "value": "1"}]
            }},
            {"id": "n2", "name": "n2", "type": "expressionNode", "content": {"expressions": [
                {"id": "b", "key": "flag", "value": "null"}
            ]}},
            {"id": "n3", "name": "n3", "type": "switchNode", "content": {
                "hitPolicy": "collect",
                "statements": [{"id": "s0", "condition": ""}, {"id": "s1", "condition": ""}]
            }},
            {"id": "out", "name": "out", "type": "outputNode"}
        ],
        "edges": [
            {"id": "e0", "sourceId": "in", "targetId": "n0", "type": "edge"},
            {"id": "e1", "sourceId": "in", "targetId": "n2", "type": "edge"},
            {"id": "e2", "sourceId": "n2", "targetId": "n3", "type": "edge"},
            {"id": "e3", "sourceId": "n3", "targetId": "out", "type": "edge", "sourceHandle": "s0"},
            {"id": "e4", "sourceId": "n3", "targetId": "out", "type": "edge", "sourceHandle": "s1"}
        ]
    });
    batch_rows_match_single_rows(&graph, &[json!({"flag": true}), json!({"flag": false})]);
}

#[test]
fn a_batch_row_lets_a_later_table_output_replace_an_earlier_one_under_it() {
    for policy in ["first", "collect"] {
        let graph = chained(vec![
            json!({"id": "n0", "name": "n0", "type": "decisionTableNode", "content": {
                "hitPolicy": policy,
                "inputs": [{"id": "i0", "field": "x"}],
                "outputs": [
                    {"id": "o0", "field": "res"},
                    {"id": "o1", "field": "res.k"},
                    {"id": "o2", "field": "res"},
                    {"id": "o3", "field": "res.j"}
                ],
                "rules": [{"_id": "r0", "i0": "", "o0": "0", "o1": "1", "o2": "{p: 2}", "o3": "x"}]
            }}),
        ]);
        batch_rows_match_single_rows(&graph, &[json!({}), json!({"x": 3})]);
    }
}

fn joined(nodes: Vec<Value>, edges: &[(&str, &str)]) -> Value {
    let mut all = vec![json!({"id": "in", "name": "in", "type": "inputNode"})];
    all.extend(nodes);
    all.push(json!({"id": "out", "name": "out", "type": "outputNode"}));
    let edges: Vec<Value> = edges
        .iter()
        .enumerate()
        .map(|(i, (from, to))| json!({"id": format!("e{i}"), "sourceId": from, "targetId": to, "type": "edge"}))
        .collect();
    json!({"nodes": all, "edges": edges})
}

#[test]
fn a_batch_row_keeps_a_nested_null_shared_by_two_branches_of_one_node() {
    for pass in [true, false] {
        let graph = joined(
            vec![
                json!({"id": "e1", "name": "e1", "type": "expressionNode", "content": {
                    "passThrough": pass,
                    "expressions": [{"id": "a", "key": "g.a", "value": "score"}, {"id": "b", "key": "q", "value": "score"}]
                }}),
                json!({"id": "e2", "name": "e2", "type": "expressionNode", "content": {
                    "passThrough": true,
                    "expressions": [{"id": "c", "key": "z", "value": "1"}]
                }}),
                json!({"id": "e3", "name": "e3", "type": "expressionNode", "content": {
                    "passThrough": true,
                    "expressions": [{"id": "d", "key": "w", "value": "2"}]
                }}),
            ],
            &[
                ("in", "e1"),
                ("e1", "e2"),
                ("e1", "e3"),
                ("e2", "out"),
                ("e3", "out"),
            ],
        );
        batch_rows_match_single_rows(
            &graph,
            &[
                json!({"score": null}),
                json!({"score": 1}),
                json!({}),
                json!({"g": {"b": null}, "score": null}),
            ],
        );
    }
}

#[test]
fn a_batch_row_keeps_a_nested_null_when_a_node_meets_its_own_descendant() {
    let graph = joined(
        vec![
            json!({"id": "e1", "name": "e1", "type": "expressionNode", "content": {
                "outputPath": "lines",
                "expressions": [{"id": "a", "key": "k", "value": "n"}]
            }}),
            json!({"id": "e2", "name": "e2", "type": "expressionNode", "content": {
                "passThrough": true,
                "expressions": [{"id": "b", "key": "j", "value": "lines.other ?? 0"}]
            }}),
        ],
        &[("in", "e1"), ("e1", "e2"), ("e2", "out"), ("e1", "out")],
    );
    batch_rows_match_single_rows(&graph, &[json!({}), json!({"n": 1}), json!({"n": null})]);
}

#[test]
fn a_batch_row_keeps_an_input_null_that_an_unchanged_pass_through_shares() {
    for value in ["null", "1"] {
        let graph = joined(
            vec![
                json!({"id": "n0", "name": "n0", "type": "expressionNode", "content": {
                    "passThrough": true,
                    "expressions": [{"id": "a", "key": "c", "value": value}]
                }}),
                json!({"id": "n1", "name": "n1", "type": "functionNode", "content": {
                    "source": "export const handler = async (input) => ({ keys: Object.keys(input || {}) });"
                }}),
            ],
            &[("in", "n0"), ("in", "n1"), ("n0", "n1"), ("n1", "out")],
        );
        batch_rows_match_single_rows(&graph, &[json!({"y": null}), json!({})]);
    }
}

#[test]
fn a_batch_row_keeps_a_nested_null_from_a_table_shared_with_a_pass_through_branch() {
    let graph = joined(
        vec![
            json!({"id": "t0", "name": "t0", "type": "decisionTableNode", "content": {
                "hitPolicy": "first",
                "inputs": [{"id": "i0", "name": "I0"}, {"id": "i1", "field": "r"}],
                "outputs": [{"id": "o0", "field": "o.p"}, {"id": "o1", "field": "o.q.z"}],
                "rules": [
                    {"_id": "r0", "i0": "", "i1": "'a', 'b'", "o0": "{a: 1}", "o1": "{a: 1}"},
                    {"_id": "r1", "i0": "", "i1": "x > 1", "o0": "{a: 1}", "o1": "a.b"},
                    {"_id": "r2", "i0": "'a'", "i1": "", "o0": "[1, 2]", "o1": "1"}
                ]
            }}),
            json!({"id": "t1", "name": "t1", "type": "decisionTableNode", "content": {
                "hitPolicy": "first",
                "passThrough": true,
                "inputs": [{"id": "i0", "name": "I0"}, {"id": "i1", "field": "v.w"}],
                "outputs": [{"id": "o0", "field": "m"}],
                "rules": [
                    {"_id": "r0", "i0": "null", "i1": "< 3", "o0": "{a: 1}"},
                    {"_id": "r1", "i0": "true", "i1": "[1..5]", "o0": "(x ?? 0) + 1"},
                    {"_id": "r2", "i0": "null", "o0": "a.b"},
                    {"_id": "r3", "i0": "< 3", "i1": "'a'", "o0": "x"},
                    {"_id": "r4", "i0": "", "i1": "\"b\"", "o0": "{a: 1}"},
                    {"_id": "r5", "i0": "true", "i1": "$ > 2", "o0": "null"},
                    {"_id": "r6", "i0": "x > 1", "i1": ">= 0", "o0": "null"},
                    {"_id": "r7", "i0": "", "i1": "\"b\"", "o0": "'s'"}
                ]
            }}),
        ],
        &[("in", "t0"), ("t0", "t1"), ("t0", "out"), ("t1", "out")],
    );
    batch_rows_match_single_rows(
        &graph,
        &[
            json!({"x": 9}),
            json!({"x": 3, "a": {"b": 66}}),
            json!({"x": 2, "a": {"b": 1}}),
        ],
    );
}

fn engine_with(version: EngineVersion, children: &[(&str, Value)]) -> DecisionEngine {
    let memory = zen_engine::loader::MemoryLoader::default();
    for (key, child) in children {
        let content: DecisionContent = serde_json::from_value(child.clone()).unwrap();
        memory.add(*key, content);
    }
    DecisionEngine::default()
        .with_loader(Arc::new(memory))
        .with_version(version)
}

fn copied_on_version_2(graph: &Value, good: &Value, bad: &Value, copied: Value) {
    copied_with_children(graph, &[], good, bad, None, copied);
}

fn copied_with_children(
    graph: &Value,
    children: &[(&str, Value)],
    good: &Value,
    bad: &Value,
    expected: Option<Value>,
    copied: Value,
) {
    let content: Arc<DecisionContent> = Arc::new(serde_json::from_value(graph.clone()).unwrap());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let shown =
        |row: Result<zen_engine::DecisionGraphResponse, Box<zen_engine::EvaluationError>>| {
            row.map(|response| response.result.to_value())
                .unwrap_or_else(
                    |error| json!({"error": serde_json::to_value(&error).unwrap().to_string()}),
                )
        };
    let want = expected.unwrap_or_else(|| {
        shown(
            runtime.block_on(
                engine_with(EngineVersion::V1, children)
                    .create_decision(content.clone())
                    .unwrap()
                    .evaluate(Variable::from(good.clone())),
            ),
        )
    });
    assert!(want.get("error").is_none(), "{want}");
    let wanted = |input: &Value| match input == bad {
        true => &copied,
        false => &want,
    };
    for trace in [false, true, true] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        let mut decision = engine_with(EngineVersion::V2, children)
            .create_decision(content.clone())
            .unwrap();
        for compiled in [false, true] {
            if compiled {
                decision.compile();
            }
            for call in 0..3 {
                for input in [bad, good] {
                    let got = shown(runtime.block_on(
                        decision.evaluate_with_opts(Variable::from(input.clone()), options),
                    ));
                    assert_eq!(
                        &got,
                        wanted(input),
                        "{trace:?} compiled {compiled} call {call} input {input}"
                    );
                }
            }
            for rows in [
                vec![bad.clone()],
                vec![good.clone(), bad.clone(), good.clone(), bad.clone()],
            ] {
                let inputs: Vec<Variable> = rows.iter().cloned().map(Variable::from).collect();
                let batch = runtime.block_on(decision.evaluate_batch(&inputs, options));
                assert_eq!(batch.len(), rows.len());
                for (row, (input, got)) in rows.iter().zip(batch).enumerate() {
                    assert_eq!(
                        &shown(got),
                        wanted(input),
                        "{trace:?} compiled {compiled} batch of {} row {row}",
                        rows.len()
                    );
                }
            }
        }
    }
}

fn copied_in_columns_on_version_2(graph: &Value, flags: &[i64], want: impl Fn(i64) -> Value) {
    use zen_engine::columns::{Column, Columns, Values};
    let content: Arc<DecisionContent> = Arc::new(serde_json::from_value(graph.clone()).unwrap());
    let decision = DecisionEngine::default()
        .with_version(EngineVersion::V2)
        .create_decision(content)
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let ks = vec![1i64; flags.len()];
    let columns = Columns::new(flags.len())
        .column("x", Column::new(Values::I64(flags)))
        .column("obj.k", Column::new(Values::I64(&ks)));
    for trace in [false, true] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        let output = runtime.block_on(decision.evaluate_columns(&columns, options));
        for (row, &flag) in flags.iter().enumerate() {
            assert!(
                output.errors[row].is_none(),
                "{trace:?} row {row}: {:?}",
                output.errors[row].as_ref().map(|error| error.to_string())
            );
            assert_eq!(
                output.row(row).to_value(),
                want(flag),
                "{trace:?} row {row}"
            );
        }
    }
}

#[test]
fn version_2_copies_an_object_written_into_its_own_alias() {
    let graph = expressions(&[("a", "obj"), ("a.c", "x == 1 ? obj : 0")]);
    let good = json!({"x": 0, "obj": {"k": 1}});
    let bad = json!({"x": 1, "obj": {"k": 1}});
    copied_on_version_2(&graph, &good, &bad, json!({"a": {"k": 1, "c": {"k": 1}}}));
    copied_in_columns_on_version_2(&graph, &[0, 1, 0, 1], |flag| match flag {
        1 => json!({"a": {"k": 1, "c": {"k": 1}}}),
        _ => json!({"a": {"k": 1, "c": 0}}),
    });
}

#[test]
fn version_2_copies_an_input_object_written_into_itself() {
    let graph = expressions(&[("a", "a"), ("a.c", "x == 1 ? a : 0")]);
    let good = json!({"x": 0, "a": {"k": 1}});
    let bad = json!({"x": 1, "a": {"k": 1}});
    copied_on_version_2(&graph, &good, &bad, json!({"a": {"k": 1, "c": {"k": 1}}}));
}

#[test]
fn version_2_copies_an_object_written_deep_inside_its_alias() {
    let graph = expressions(&[("a", "obj"), ("a.k.z", "x == 1 ? [obj] : 0")]);
    let good = json!({"x": 0, "obj": {"k": {"q": 1}}});
    let bad = json!({"x": 1, "obj": {"k": {"q": 1}}});
    copied_on_version_2(
        &graph,
        &good,
        &bad,
        json!({"a": {"k": {"q": 1, "z": [{"k": {"q": 1}}]}}}),
    );
}

#[test]
fn version_2_copies_an_object_written_into_its_alias_under_an_output_path() {
    for pass_through in [false, true] {
        let graph = chained(vec![json!({
            "id": "node", "name": "node", "type": "expressionNode",
            "content": {
                "outputPath": "res",
                "passThrough": pass_through,
                "expressions": [
                    {"id": "a", "key": "a", "value": "obj"},
                    {"id": "b", "key": "a.c", "value": "x == 1 ? obj : 0"}
                ]
            }
        })]);
        let good = json!({"x": 0, "obj": {"k": 1}});
        let bad = json!({"x": 1, "obj": {"k": 1}});
        let (want, copied) = match pass_through {
            true => (
                json!({"x": 0, "obj": {"k": 1, "c": 0}, "res": {"a": {"k": 1, "c": 0}}}),
                json!({"x": 1, "obj": {"k": 1}, "res": {"a": {"k": 1, "c": {"k": 1}}}}),
            ),
            false => (
                json!({"res": {"a": {"k": 1, "c": 0}}}),
                json!({"res": {"a": {"k": 1, "c": {"k": 1}}}}),
            ),
        };
        copied_with_children(&graph, &[], &good, &bad, Some(want), copied);
    }
}

#[test]
fn version_2_copies_an_object_written_into_its_alias_inside_a_loop_item() {
    let graph = graph(json!({
        "id": "node", "name": "node", "type": "expressionNode",
        "content": {
            "inputField": "items",
            "executionMode": "loop",
            "expressions": [
                {"id": "a", "key": "a", "value": "o"},
                {"id": "b", "key": "a.c", "value": "x == 1 ? o : 0"}
            ]
        }
    }));
    let good = json!({"items": [{"x": 0, "o": {"k": 1}}, {"x": 0, "o": {"k": 2}}]});
    let bad = json!({"items": [{"x": 0, "o": {"k": 1}}, {"x": 1, "o": {"k": 2}}]});
    copied_on_version_2(
        &graph,
        &good,
        &bad,
        json!([{"a": {"k": 1, "c": 0}}, {"a": {"k": 2, "c": {"k": 2}}}]),
    );
}

#[test]
fn version_2_copies_an_object_written_into_its_alias_through_a_value_from_an_earlier_node() {
    let graph = chained(vec![
        json!({"id": "first", "name": "first", "type": "expressionNode", "content": {
            "expressions": [{"id": "a", "key": "a", "value": "obj"}, {"id": "b", "key": "x", "value": "x"}]
        }}),
        json!({"id": "second", "name": "second", "type": "expressionNode", "content": {
            "expressions": [
                {"id": "c", "key": "a", "value": "a"},
                {"id": "d", "key": "a.c", "value": "x == 1 ? a : 0"}
            ]
        }}),
        json!({"id": "third", "name": "third", "type": "expressionNode", "content": {
            "passThrough": true,
            "expressions": [{"id": "e", "key": "seen", "value": "$nodes.second.a.k"}]
        }}),
    ]);
    let good = json!({"x": 0, "obj": {"k": 1}});
    let bad = json!({"x": 1, "obj": {"k": 1}});
    copied_on_version_2(
        &graph,
        &good,
        &bad,
        json!({"a": {"k": 1, "c": {"k": 1}}, "seen": 1}),
    );
}

#[test]
fn version_2_copies_an_object_written_into_its_alias_inside_a_sub_decision() {
    let child = expressions(&[("a", "obj"), ("a.c", "x == 1 ? obj : 0")]);
    let graph = chained(vec![json!({
        "id": "sub", "name": "sub", "type": "decisionNode",
        "content": {"key": "child.json"}
    })]);
    let good = json!({"x": 0, "obj": {"k": 1}});
    let bad = json!({"x": 1, "obj": {"k": 1}});
    copied_with_children(
        &graph,
        &[("child.json", child)],
        &good,
        &bad,
        None,
        json!({"a": {"k": 1, "c": {"k": 1}}}),
    );
}

#[test]
fn writes_through_an_alias_are_visible_to_later_reads() {
    same_on_every_path(
        &expressions(&[
            ("a", "obj"),
            ("a.c", "obj.k"),
            ("a.d", "[1, 2]"),
            ("b", "obj"),
        ]),
        &json!({"obj": {"k": 1}}),
        json!({"a": {"k": 1, "c": 1, "d": [1, 2]}, "b": {"k": 1, "c": 1, "d": [1, 2]}}),
    );
    same_on_every_path(
        &expressions(&[("a", "obj"), ("a.c", "other"), ("a.e", "1")]),
        &json!({"obj": {"k": 1}, "other": {"j": [0]}}),
        json!({"a": {"k": 1, "c": {"j": [0]}, "e": 1}}),
    );
}

#[test]
fn writes_are_visible_in_order_but_dollar_reads_take_a_copy() {
    same_on_every_path(
        &expressions(&[
            ("before", "o.k"),
            ("a", "o"),
            ("snapshot", "$.a"),
            ("a.k", "o.k + 1"),
            ("after", "o.k"),
        ]),
        &json!({"o": {"k": 1}}),
        json!({"before":1, "snapshot":{"k":1}, "a":{"k":2}, "after":2}),
    );
}

#[test]
fn graph_history_reads_the_replaced_array_in_order() {
    let graph = expressions(&[
        ("before", "box.items"),
        ("alias", "box"),
        ("alias.items", "[box.items[1], box.items[0]]"),
        ("after", "box.items"),
        (
            "restored",
            "[$nodes.in.box.items[1], $nodes.in.box.items[0]]",
        ),
    ]);
    let expected = |n: i64| {
        json!({
            "before": [null, n],
            "alias": {"items": [n, null]},
            "after": [n, null],
            "restored": [null, n],
        })
    };
    same_on_every_path(&graph, &json!({"box":{"items":[null, 0]}}), expected(0));

    use zen_engine::columns::{Column, Columns, Values};
    let decision = engine_with(EngineVersion::V2, &[])
        .create_decision(Arc::new(serde_json::from_value(graph).unwrap()))
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let boxes: Vec<_> = (0..65)
        .map(|n| Variable::from(json!({"items": [null, n]})))
        .collect();
    let columns = Columns::new(boxes.len()).column("box", Column::new(Values::Any(&boxes)));
    for trace in [false, true] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        let out = runtime.block_on(decision.evaluate_columns(&columns, options));
        for (i, input) in boxes.iter().enumerate() {
            assert!(out.errors[i].is_none());
            assert_eq!(out.row(i).to_value(), expected(i as i64), "row {i}");
            assert_eq!(input.to_value(), json!({"items": [null, i]}));
        }
    }
}

#[test]
fn assembling_outputs_does_not_replay_an_earlier_write_over_a_later_one() {
    same_on_every_path(
        &expressions(&[
            ("a", "o"),
            ("a.k", "1"),
            ("z", "t = o; t.k = 2; 0"),
            ("r", "o.k"),
        ]),
        &json!({"o":{"k":0}}),
        json!({"a":{"k":2}, "z":0, "r":2}),
    );
}

#[test]
fn equal_sibling_records_are_not_aliases() {
    let program = chained(vec![
        expressions(&[("box.q", "v"), ("peer.q", "v")])["nodes"][1].clone(),
        json!({"id":"edit", "name":"edit", "type":"expressionNode", "content":{
            "expressions":[{"id":"a","key":"a","value":"box"},{"id":"b","key":"a.q","value":"0"},
                           {"id":"c","key":"peer","value":"peer.q"}]
        }}),
    ]);
    same_on_every_path(&program, &json!({"v":7}), json!({"a":{"q":0},"peer":7}));
}

#[test]
fn loop_items_read_earlier_writes_to_a_repeated_object_in_order() {
    let mut patch = expressions(&[
        ("before", "base.rate ?? -1"),
        ("copy", "base"),
        ("copy.rate", "step"),
    ]);
    let content = &mut patch["nodes"][1]["content"];
    content["inputField"] = json!("[{base:a,step:1},{base:b,step:2},{base:a,step:3}]");
    content["executionMode"] = json!("loop");
    content["outputPath"] = json!("out");
    let rows = vec![json!({"a":{}, "b":{}}); 65];
    batch_rows_match(&patch, &rows, |_| {
        json!({"out":[
            {"before":-1, "copy":{"rate":3}},
            {"before":-1, "copy":{"rate":2}},
            {"before":1, "copy":{"rate":3}}
        ]})
    });
}

#[test]
fn a_table_dictionary_cannot_reuse_a_result_after_a_row_writes_to_it() {
    let program = chained(vec![
        json!({"id":"t","name":"t","type":"decisionTableNode","content":{
            "hitPolicy":"collect", "inputs":[{"id":"k","field":"k"}],
            "outputs":[{"id":"v","field":"v"}],"rules":[
                {"_id":"a","k":"'a'","v":"{a:1}"},{"_id":"b","k":"","v":"{a:1}"}
            ],"passThrough":true,"outputPath":"c"
        }}),
        json!({"id":"w","name":"w","type":"expressionNode","content":{
            "passThrough":true,"expressions":[{"id":"w","key":"w","value":"x=c[0].v; x.a=n; x"}]
        }}),
        expressions(&[("seen", "c[0].v.a")])["nodes"][1].clone(),
    ]);
    let rows: Vec<_> = (0..65)
        .map(|n| json!({"k": if n%2==0 {"a"} else {"b"}, "n":n}))
        .collect();
    batch_rows_match(&program, &rows, |row| json!({"seen":row["n"]}));
}

#[test]
fn shared_writes_are_private_to_one_row_and_one_call() {
    use zen_engine::columns::{Column, Columns, Values};
    let graph = expressions(&[
        ("changed", "v = items[0]; v.k = x; v.k"),
        ("observed", "items[0].k"),
    ]);
    let decision = engine_with(EngineVersion::V2, &[])
        .create_decision(Arc::new(serde_json::from_value(graph).unwrap()))
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let shared = Variable::from(json!([{"k": -1}]));
    let xs: Vec<i64> = (0..137).collect();
    let items = vec![shared.clone(); xs.len()];
    let columns = Columns::new(xs.len())
        .column("x", Column::new(Values::I64(&xs)))
        .column("items", Column::new(Values::Any(&items)));
    for trace in [false, true, false] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        let out = runtime.block_on(decision.evaluate_columns(&columns, options));
        for (i, x) in xs.iter().enumerate() {
            assert!(out.errors[i].is_none());
            assert_eq!(out.row(i).to_value(), json!({"changed":x,"observed":x}));
        }
        assert_eq!(shared.to_value(), json!([{"k": -1}]));
    }
}

#[test]
fn a_table_reading_the_whole_root_sees_the_tested_value_under_its_key() {
    let one = |policy: &str, output: &str| {
        graph(
            json!({"id": "node", "name": "node", "type": "decisionTableNode", "content": {
                "hitPolicy": policy,
                "inputs": [{"id": "i0", "field": "a"}, {"id": "i1", "field": "b"}],
                "outputs": [{"id": "o0", "field": "out"}],
                "rules": [
                    {"_id": "r0", "i0": "> 5", "i1": "", "o0": "'big'"},
                    {"_id": "r1", "i0": "> 0", "i1": "", "o0": output},
                    {"_id": "r2", "i0": "", "i1": "", "o0": output}
                ]
            }}),
        )
    };
    let input = json!({"a": 1, "b": "x"});
    same_on_every_path(
        &one("first", "$root"),
        &input,
        json!({"out": {"$": 1, "a": 1, "b": "x"}}),
    );
    same_on_every_path(
        &one("first", "keys($root)"),
        &input,
        json!({"out": ["a", "b", "$nodes", "$"]}),
    );
    same_on_every_path(&one("first", "$root.b"), &input, json!({"out": "x"}));
    same_on_every_path(
        &one("collect", "$root"),
        &input,
        json!([{"out": {"$": 1, "a": 1, "b": "x"}}, {"out": {"$": 1, "a": 1, "b": "x"}}]),
    );
    let mut wide = vec![json!({"_id": "w0", "i0": "> 0", "o0": "$root"})];
    for at in 0..9 {
        wide.push(
            json!({"_id": format!("p{at}"), "i0": format!("{}", 100 + at), "o0": at.to_string()}),
        );
    }
    same_on_every_path(
        &wide_table("first", json!([{"id": "i0", "field": "a"}]), wide),
        &json!({"a": 1}),
        json!({"v": {"$": 1, "a": 1}}),
    );
    let cell = graph(
        json!({"id": "node", "name": "node", "type": "decisionTableNode", "content": {
            "hitPolicy": "first",
            "inputs": [{"id": "i0", "field": "a"}],
            "outputs": [{"id": "o0", "field": "out"}],
            "rules": [
                {"_id": "r0", "i0": "len(keys($root)) == 3", "o0": "'three'"},
                {"_id": "r1", "i0": "", "o0": "'other'"}
            ]
        }}),
    );
    same_on_every_path(&cell, &json!({"a": 1}), json!({"out": "three"}));
}

#[test]
fn history_reads_are_detached_but_direct_reads_share_the_original() {
    let graph = |source: &str| {
        chained(vec![
            json!({"id": "n2", "name": "n2", "type": "expressionNode", "content": {"expressions": [
                {"id": "a", "key": "a", "value": "{b: {res: null}}"}
            ]}}),
            json!({"id": "n3", "name": "n3", "type": "expressionNode", "content": {
                "passThrough": true,
                "expressions": [{"id": "b", "key": "a", "value": source}]
            }}),
        ])
    };
    let want = json!({"a": {"b": {"res": null}}});
    same_on_every_path(&graph("a"), &json!({}), want.clone());
    same_on_every_path(&graph("$nodes.n2.a"), &json!({}), json!({"a":{"b":{}}}));
    let rows = [json!({}), json!({"x": 1})];
    for source in ["a", "$nodes.n2.a"] {
        batch_rows_match(&graph(source), &rows, |row| {
            outcomes(EngineVersion::V1, Path::Repeated, &graph(source), row).remove(0)
        });
    }
}

#[test]
fn pass_through_null_deletions_follow_the_source_of_the_value() {
    let expression = |id: &str, pass: bool, key: &str, value: &str| {
        json!({"id": id, "name": id, "type": "expressionNode", "content": {
            "passThrough": pass,
            "expressions": [{"id": format!("{id}e"), "key": key, "value": value}]
        }})
    };
    let written = |source: &str| {
        chained(vec![
            expression("n1", false, "x", "{k: a}"),
            expression("n2", true, "x", source),
        ])
    };
    let cases = [
        written("x"),
        written("$nodes.n1.x"),
        chained(vec![expression("n1", true, "a", "$nodes.in.a")]),
        chained(vec![expression("n1", true, "obj", "obj")]),
    ];
    let rows = [
        json!({}),
        json!({"a": {"p": null, "q": 1}, "obj": {"x": {"y": null}, "k": null, "v": 1}}),
    ];
    for (at, graph) in cases.iter().enumerate() {
        let want = |row: &Value| outcomes(EngineVersion::V1, Path::Repeated, graph, row).remove(0);
        for row in &rows {
            for path in [Path::Repeated, Path::Compiled, Path::Batch] {
                for got in outcomes(EngineVersion::V2, path, graph, row) {
                    assert_eq!(got, want(row), "case {at} {path:?} {row}");
                }
            }
        }
        batch_rows_match(graph, &rows, want);
    }
}

#[test]
fn a_table_output_reads_the_value_its_rule_tested_last() {
    let table = |policy: &str, rules: Value| {
        graph(
            json!({"id": "node", "name": "node", "type": "decisionTableNode", "content": {
                "hitPolicy": policy,
                "inputs": [
                    {"id": "i0", "field": "tier"},
                    {"id": "i1", "field": "amount * 2"},
                    {"id": "i2", "field": "obj"}
                ],
                "outputs": [{"id": "o0", "field": "v"}, {"id": "o1", "field": "w"}],
                "rules": rules
            }}),
        )
    };
    let rules = json!([
        {"_id": "r0", "i0": "'gold'", "i1": "> 100", "i2": "", "o0": "$ + 1", "o1": "'a'"},
        {"_id": "r1", "i0": "'gold'", "i1": "", "i2": "", "o0": "upper($)", "o1": "$ == 'gold'"},
        {"_id": "r2", "i0": "", "i1": "> 10", "i2": "$.k > 0", "o0": "$.k * 10", "o1": "sum(map([1, 2], # + $.k))"},
        {"_id": "r3", "i0": "'silver'", "i1": "", "i2": "", "o0": "len($)", "o1": "'$ stays text'"},
        {"_id": "r4", "i0": "", "i1": "", "i2": "", "o0": "$", "o1": "'none'"}
    ]);
    let inputs = [
        json!({"tier": "gold", "amount": 80, "obj": {"k": 2}}),
        json!({"tier": "gold", "amount": 3, "obj": {"k": 2}}),
        json!({"tier": "bronze", "amount": 30, "obj": {"k": 3}}),
        json!({"tier": "silver", "amount": 1, "obj": {"k": 0}}),
        json!({"tier": "bronze", "amount": 1, "obj": {"k": 0}}),
        json!({"tier": null, "amount": null, "obj": null}),
    ];
    let mut tested = rules.clone();
    tested.as_array_mut().unwrap().pop();
    let unknown = json!([
        {"_id": "r0", "i0": "'gold'", "i1": "> 100", "i2": "", "o0": "1", "o1": "'a'"},
        {"_id": "r1", "i0": "", "i1": "", "i2": "", "o0": "$", "o1": "'left over'"}
    ]);
    for policy in ["first", "collect"] {
        for rules in [rules.clone(), tested.clone(), unknown.clone()] {
            let graph = table(policy, rules);
            for input in &inputs {
                let want = outcomes(EngineVersion::V1, Path::Repeated, &graph, input).remove(0);
                same_as_version_1_without_compile(&graph, input, want);
            }
            batch_rows_match_single_rows(&graph, &inputs);
            let content: DecisionContent = serde_json::from_value(graph).unwrap();
            let mut decision = DecisionEngine::default()
                .with_version(EngineVersion::V2)
                .create_decision(Arc::new(content))
                .unwrap();
            decision.compile();
            let degraded = zen_engine::diagnostics::degraded(&decision).unwrap_or_default();
            assert!(degraded.is_empty(), "{policy} {degraded:?}");
        }
    }
}

#[test]
fn responses_serialise_their_trace_in_every_released_mode() {
    use std::str::FromStr;
    use zen_engine::EvaluationTraceKind;
    let graph = table("first", "a", &["> 0"]);
    let content: DecisionContent = serde_json::from_value(graph).unwrap();
    let content = Arc::new(content);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for version in [EngineVersion::V1, EngineVersion::V2] {
        let decision = DecisionEngine::default()
            .with_version(version)
            .create_decision(content.clone())
            .unwrap();
        let options = EvaluationOptions {
            trace: true,
            ..Default::default()
        };
        let response = runtime
            .block_on(decision.evaluate_with_opts(Variable::from(json!({"a": 1})), options))
            .unwrap();
        let shown = |mode: &str| {
            let kind = EvaluationTraceKind::from_str(mode).unwrap();
            response
                .serialize_with_mode(serde_json::value::Serializer, kind)
                .unwrap()
        };
        let plain = shown("default");
        assert!(plain["trace"].is_object(), "{version:?}");
        assert_eq!(
            plain,
            serde_json::to_value(&response).unwrap(),
            "{version:?}"
        );
        assert!(shown("none")["trace"].is_null(), "{version:?}");
        let text: Value = serde_json::from_str(shown("string")["trace"].as_str().unwrap()).unwrap();
        assert_eq!(text, plain["trace"], "{version:?}");
        let reference = shown("reference");
        let both =
            serde_json::from_str::<Value>(shown("referenceString")["trace"].as_str().unwrap())
                .unwrap();
        match version {
            EngineVersion::V1 => {
                assert!(reference["trace"].get("$refs").is_some());
                let restored = Variable::deserialize_ref(
                    serde_json::from_value(reference["trace"].clone()).unwrap(),
                )
                .unwrap();
                assert_eq!(restored.to_value(), plain["trace"]);
                let both =
                    Variable::deserialize_ref(serde_json::from_value(both).unwrap()).unwrap();
                assert_eq!(both.to_value(), plain["trace"]);
            }
            EngineVersion::V2 => {
                assert_eq!(plain["trace"]["version"], json!(1));
                assert_eq!(reference["trace"], plain["trace"]);
                assert_eq!(both, plain["trace"]);
            }
        }
    }
}

#[test]
fn two_outputs_sharing_an_object_observe_each_others_writes() {
    same_on_every_path(
        &expressions(&[
            ("a", "item"),
            ("b", "item"),
            ("a.side", "'left'"),
            ("b.side", "'right'"),
            ("b.n", "item.n + 1"),
        ]),
        &json!({"item": {"n": 1}}),
        json!({"a": {"n": 2, "side": "right"}, "b": {"n": 2, "side": "right"}}),
    );
    same_on_every_path(
        &expressions(&[("a", "item"), ("b", "item"), ("b.n", "item.n + 1")]),
        &json!({"item": {"n": 1}}),
        json!({"a": {"n": 2}, "b": {"n": 2}}),
    );
}

#[test]
fn a_table_field_that_fails_to_compile_matches_only_empty_cells() {
    let input = json!({"x": 3});
    same_on_every_path(
        &table("first", "len(x, 1)", &["> 1", ""]),
        &input,
        json!({"out": 1}),
    );
    same_on_every_path(
        &table("collect", "upper(x, 2)", &["> 1", "", "null"]),
        &input,
        json!([{"out": 1}]),
    );
}

#[test]
fn a_dollar_after_a_field_that_fails_to_compile_reads_the_last_good_field() {
    let node = |policy: &str, fields: [&str; 2], rules: Value| {
        graph(
            json!({"id": "node", "name": "node", "type": "decisionTableNode", "content": {
                "hitPolicy": policy,
                "inputs": [{"id": "i0", "field": fields[0]}, {"id": "i1", "field": fields[1]}],
                "outputs": [{"id": "o0", "field": "o"}],
                "rules": rules
            }}),
        )
    };
    let input = json!({"x": 3, "s": "t"});
    same_on_every_path(
        &node(
            "first",
            ["x", "upper(x, 2)"],
            json!([
                {"_id": "r0", "i0": "> 1", "i1": "== null", "o0": "$"},
                {"_id": "r1", "i0": "> 1", "i1": "", "o0": "$"}
            ]),
        ),
        &input,
        json!({"o": 3}),
    );
    same_on_every_path(
        &node(
            "collect",
            ["abs()", "s"],
            json!([
                {"_id": "r0", "i0": "", "i1": "\"t\"", "o0": "$"},
                {"_id": "r1", "i0": "1", "i1": "\"t\"", "o0": "1"},
                {"_id": "r2", "i0": "", "i1": "", "o0": "$ + \"!\""}
            ]),
        ),
        &input,
        json!([{"o": "t"}, {"o": "t!"}]),
    );
}

fn object(pairs: Vec<(&str, Variable)>) -> Variable {
    let mut map = zen_expression::variable::VariableMap::new();
    for (key, value) in pairs {
        map.insert_new_str(key, value);
    }
    Variable::from_object(map)
}

fn number(mantissa: i64, scale: u32) -> Variable {
    Variable::Number(rust_decimal::Decimal::new(mantissa, scale))
}

fn alike(a: &Variable, b: &Variable) -> bool {
    match (a, b) {
        (Variable::Number(x), Variable::Number(y)) => {
            x == y && x.scale() == y.scale() && x.is_sign_negative() == y.is_sign_negative()
        }
        (Variable::Array(x), Variable::Array(y)) => {
            let (x, y) = (x.borrow(), y.borrow());
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(x, y)| alike(x, y))
        }
        (Variable::Object(x), Variable::Object(y)) => {
            let (x, y) = (x.borrow(), y.borrow());
            x.len() == y.len()
                && x.iter()
                    .all(|(key, x)| y.get(key).is_some_and(|y| alike(x, y)))
        }
        _ => a == b,
    }
}

fn existing_form_matches(graph: Value, rows: &[Variable], path: &str, kept: Variable) {
    let content: Arc<DecisionContent> = Arc::new(serde_json::from_value(graph).unwrap());
    let decision = |version| {
        DecisionEngine::default()
            .with_version(version)
            .create_decision(content.clone())
            .unwrap()
    };
    let (v1, v2) = (decision(EngineVersion::V1), decision(EngineVersion::V2));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let single = |decision: &zen_engine::Decision, row: &Variable| {
        runtime
            .block_on(
                decision.evaluate_with_opts(row.depth_clone(64), EvaluationOptions::default()),
            )
            .ok()
            .map(|response| response.result)
    };
    let batch = runtime.block_on(v2.evaluate_batch(rows, EvaluationOptions::default()));
    for (at, (row, got)) in rows.iter().zip(batch).enumerate() {
        let Some(want) = single(&v1, row) else {
            continue;
        };
        let one = single(&v2, row).unwrap();
        let got = got.unwrap().result;
        assert!(
            alike(&one, &want),
            "row {at}: single {one} version 1 {want}"
        );
        assert!(alike(&got, &want), "row {at}: batch {got} version 1 {want}");
    }
    let first = single(&v2, &rows[0]).unwrap();
    assert!(
        first.dot(path).is_some_and(|value| alike(&value, &kept)),
        "{first}"
    );
}

#[test]
fn a_batch_row_keeps_the_existing_form_of_an_equal_number() {
    let graph = chained(vec![
        json!({"id": "t", "name": "t", "type": "decisionTableNode", "content": {
            "hitPolicy": "first", "passThrough": true, "inputs": [],
            "outputs": [{"id": "o0", "field": "customer.a"}, {"id": "o1", "field": "customer.b"}],
            "rules": [{"_id": "r0", "o0": "x", "o1": "x + 1"}]
        }}),
    ]);
    let customer = |a: Variable| object(vec![("a", a), ("b", number(4, 0)), ("c", number(2, 0))]);
    let rows = [
        object(vec![
            ("customer", customer(number(30, 1))),
            ("x", number(3, 0)),
        ]),
        object(vec![
            ("customer", Variable::from_array(vec![])),
            ("x", Variable::String("".into())),
        ]),
        object(vec![
            ("customer", customer(number(3, 0))),
            ("x", number(3, 0)),
        ]),
    ];
    existing_form_matches(graph, &rows, "customer.a", number(30, 1));
}

#[test]
fn a_typed_column_keeps_the_existing_form_of_an_equal_number() {
    let graph = chained(vec![
        json!({"id": "e", "name": "e", "type": "expressionNode", "content": {
            "expressions": [
                {"id": "x0", "key": "x", "value": "round(x)"},
                {"id": "x1", "key": "y", "value": "y * 1"},
                {"id": "x2", "key": "z", "value": "2.000"}
            ],
            "passThrough": true
        }}),
    ]);
    let row = |x: Variable, y: Variable, z: Variable| object(vec![("x", x), ("y", y), ("z", z)]);
    let rows = [
        row(number(20, 1), number(-0, 1), number(2, 0)),
        row(number(3, 0), number(1, 0), number(25, 1)),
        row(number(41, 1), number(-15, 1), number(2, 0)),
    ];
    existing_form_matches(graph, &rows, "x", number(20, 1));
}

#[test]
fn an_unchanged_object_keeps_the_existing_form_of_an_equal_number() {
    let graph = chained(vec![
        json!({"id": "e", "name": "e", "type": "expressionNode", "content": {
            "expressions": [{"id": "x0", "key": "o", "value": "{a: x, d: o.d}"}],
            "passThrough": true
        }}),
    ]);
    let o = |a: Variable, d: Variable| object(vec![("a", a), ("d", d)]);
    let rows = [
        object(vec![
            ("o", o(number(30, 1), object(vec![("p", number(1, 0))]))),
            ("x", number(3, 0)),
        ]),
        object(vec![
            (
                "o",
                o(number(30, 1), Variable::from_array(vec![number(1, 0)])),
            ),
            ("x", number(3, 0)),
        ]),
        object(vec![
            ("o", o(number(3, 0), Variable::String("s".into()))),
            ("x", number(3, 0)),
        ]),
    ];
    existing_form_matches(graph, &rows, "o.a", number(30, 1));
}

#[test]
fn a_failing_output_overwritten_by_a_later_output_still_drops_its_rule() {
    let graph = graph(
        json!({"id": "node", "name": "node", "type": "decisionTableNode", "content": {
            "hitPolicy": "first",
            "inputs": [{"id": "i0", "field": "k"}],
            "outputs": [{"id": "o0", "field": "r.a"}, {"id": "o1", "field": "r"}],
            "rules": [
                {"_id": "r0", "i0": "> 0", "o0": "x + 1", "o1": "'later'"},
                {"_id": "r1", "i0": "", "o0": "0", "o1": "'fallback'"}
            ]
        }}),
    );
    same_on_every_path(&graph, &json!({"k": 1, "x": "s"}), json!({"r": "fallback"}));
    same_on_every_path(&graph, &json!({"k": 1, "x": 1}), json!({"r": "later"}));
}

#[test]
fn a_local_date_setter_with_a_non_finite_argument_keeps_the_date() {
    let source = r#"export const handler = async () => {
  const run = (f) => { const d = new Date(1705312800000); const r = f(d); return [String(r), String(d.getTime())]; };
  let conversions = 0;
  const invalid = new Date(NaN);
  const value = invalid.setHours({ valueOf() { conversions++; return 1; } });
  return {
    invalid: [String(value), String(invalid.getTime()), conversions],
    hours: run(d => d.setHours(undefined)),
    minutes: run(d => d.setMinutes(5, NaN)),
    year: run(d => d.setFullYear(Infinity)),
    none: run(d => d.setHours()),
  };
};"#;
    let graph = graph(
        json!({"id": "node", "name": "node", "type": "functionNode", "content": {"source": source}}),
    );
    let kept = json!(["NaN", "1705312800000"]);
    same_on_every_path(
        &graph,
        &json!({}),
        json!({
            "invalid": ["NaN", "NaN", 1],
            "hours": kept, "minutes": kept, "year": kept, "none": ["NaN", "NaN"]
        }),
    );
}

#[test]
fn a_dollar_with_no_input_reference_reads_the_input_key() {
    let graph = graph(
        json!({"id": "node", "name": "node", "type": "decisionTableNode", "content": {
            "hitPolicy": "first",
            "inputs": [{"id": "i0", "field": "x"}],
            "outputs": [{"id": "o0", "field": "y"}],
            "rules": [{"_id": "r0", "i0": "", "o0": "$"}]
        }}),
    );
    same_on_every_path(&graph, &json!({"x": 3, "$": 9}), json!({"y": 9}));
}

#[test]
fn input_fields_with_the_same_text_share_their_first_value() {
    let graph = graph(
        json!({"id": "node", "name": "node", "type": "decisionTableNode", "content": {
            "hitPolicy": "first",
            "inputs": [{"id": "a", "field": "$"}, {"id": "b", "field": "p"}, {"id": "c", "field": "$"}],
            "outputs": [{"id": "o", "field": "r"}],
            "rules": [{"_id": "r0", "a": "p > 0", "b": "< 3", "c": "$ > 0", "o": "'HIT'"}]
        }}),
    );
    same_on_every_path(&graph, &json!({"p": 2}), json!({}));
    same_on_every_path(&graph, &json!({"p": 2, "$": 1}), json!({"r": "HIT"}));
}

#[test]
fn an_assignment_in_an_object_literal_is_visible_to_later_keys() {
    same_on_every_path(
        &expressions(&[("y", "{a: (t = 1; t), b: t, c: (o.k = 2; o.k), d: o.k}")]),
        &json!({"t": 9, "o": {"k": 5}}),
        json!({"y": {"a": 1, "b": 1, "c": 2, "d": 2}}),
    );
}

#[test]
fn an_output_path_with_a_leading_dot_writes_under_an_empty_key() {
    let node = |pass: bool| {
        graph(
            json!({"id": "node", "name": "node", "type": "expressionNode", "content": {
                "expressions": [{"id": "x", "key": "w", "value": "2"}],
                "outputPath": ".b",
                "passThrough": pass
            }}),
        )
    };
    same_on_every_path(
        &node(true),
        &json!({"b": 1, "k": 1}),
        json!({"": {"b": {"w": 2}}, "b": 1, "k": 1}),
    );
    same_on_every_path(&node(false), &json!({"k": 1}), json!({"": {"b": {"w": 2}}}));
}

#[test]
fn a_loop_keeps_the_existing_form_of_an_equal_number() {
    let graph = json!({
        "nodes": [
            {"id": "in", "name": "in", "type": "inputNode"},
            {"id": "node", "name": "node", "type": "expressionNode", "content": {
                "expressions": [{"id": "x0", "key": "x", "value": "x * 100"}],
                "inputField": "items", "outputPath": "items", "executionMode": "loop", "passThrough": true
            }},
            {"id": "out", "name": "out", "type": "outputNode"}
        ],
        "edges": [
            {"id": "e1", "sourceId": "in", "targetId": "node", "type": "edge"},
            {"id": "e2", "sourceId": "node", "targetId": "out", "type": "edge"}
        ]
    });
    let negative = {
        let mut zero = rust_decimal::Decimal::ZERO;
        zero.set_sign_negative(true);
        Variable::Number(zero)
    };
    let items = |values: Vec<Variable>| {
        Variable::from_array(values.into_iter().map(|x| object(vec![("x", x)])).collect())
    };
    let rows = vec![
        object(vec![("items", items(vec![number(1, 0), negative.clone()]))]),
        object(vec![("items", items(vec![number(0, 1)]))]),
        object(vec![
            ("items", items(vec![number(2, 0)])),
            ("y", number(1, 0)),
        ]),
        object(vec![("items", items(vec![negative.clone(), number(0, 2)]))]),
    ];
    let kept = items(vec![number(100, 0), negative]);
    existing_form_matches(graph, &rows, "items", kept);
}

#[test]
fn traced_console_does_not_invoke_accessors_or_abort_on_non_json_values() {
    let source = r#"export const handler = (input) => {
        let n = 0;
        const obj = { get x() { n++; return 42; }, toJSON() { n++; return {}; } };
        const cycle = {};
        cycle.self = cycle;
        console.log(obj, cycle, 42n, input);
        console.log({ get boom() { throw new Error("getter"); } });
        return {n};
    };"#;
    let content: DecisionContent = serde_json::from_value(graph(json!({
        "id": "node", "name": "node", "type": "functionNode", "content": {"source": source}
    })))
    .unwrap();
    let decision = DecisionEngine::default()
        .with_version(EngineVersion::V2)
        .create_decision(Arc::new(content))
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for trace in [false, true] {
        let opts = EvaluationOptions {
            trace,
            ..Default::default()
        };
        let result = runtime
            .block_on(decision.evaluate_with_opts(json!({}).into(), opts))
            .unwrap();
        assert_eq!(result.result.to_value(), json!({"n": 0}));
    }
}

#[test]
fn expression_loop_preserves_numbered_field_names() {
    let graph = graph(json!({
        "id":"node","name":"node","type":"expressionNode",
        "content":{
            "executionMode":"loop", "inputField":"items", "outputPath":"res",
            "expressions":[
                {"id":"x","key":"sum","value":"map(l, # + (#0 ?? 0))"},
                {"id":"y","key":"tag","value":"#1 ?? 'n'"}
            ]
        }
    }));
    batch_rows_match_single_rows(
        &graph,
        &[
            json!({"items":[{"#0":10,"l":[1,2]},{"#1":"tag","l":[3]}]}),
            json!({"items":[{"#1":"two","#0":-3,"l":[2,4]}]}),
        ],
    );
}

#[test]
fn table_returns_an_independent_object_even_when_it_reads_the_output_path() {
    let mut g = wide_table(
        "first",
        json!([{"id":"i","field":"x"}]),
        vec![json!({"_id":"r","i":"","o0":"v"})],
    );
    g["nodes"][1]["content"]["passThrough"] = json!(true);
    let row = json!({"v":{"removed":null,"kept":2}});
    same_as_version_1_without_compile(&g, &row, json!({"v":{"kept":2}}));
    batch_rows_match_single_rows(&g, &[row, json!({"v":1}), json!({"v":{"removed":4}})]);
}

#[test]
fn table_closure_with_a_shadowed_field_compares_against_the_reference() {
    let g = wide_table(
        "collect",
        json!([{"id":"i","field":"a"}]),
        vec![json!({"_id":"r","i":"some(items as a, a > $)","o0":"'hit'"})],
    );
    same_as_version_1_without_compile(&g, &json!({"a":5,"items":[10]}), json!([{"v":"hit"}]));
}

#[test]
fn an_equal_array_patch_retains_the_original_decimal_scale() {
    let g = chained(vec![
        json!({"id":"a","name":"a","type":"expressionNode","content":{
          "executionMode":"loop","inputField":"items","outputPath":"res",
          "expressions":[{"id":"x","key":"v","value":"price * 1.00"}]}}),
        json!({"id":"b","name":"b","type":"expressionNode","content":{
          "passThrough":true,"expressions":[{"id":"x","key":"res","value":"map(res, {v: round(#.v, 1)})"}]}}),
        json!({"id":"c","name":"c","type":"expressionNode","content":{
          "expressions":[{"id":"x","key":"s","value":"string(res[0].v)"}]}}),
    ]);
    same_as_version_1_without_compile(&g, &json!({"items":[{"price":5}]}), json!({"s":"5.00"}));
}

#[test]
fn ordered_table_programs_share_only_their_own_row() {
    let g = wide_table(
        "first",
        json!([{"id":"i","field":"n"}]),
        vec![json!({"_id":"r","i":"","o0":"x = items[0]; x.n = 9; 1"})],
    );
    let mut t = g["nodes"][1].clone();
    t["content"]["passThrough"] = json!(true);
    let g = chained(vec![
        t,
        json!({"id":"read","name":"read","type":"expressionNode","content":{
        "expressions":[{"id":"x","key":"result","value":"items[0].n"}]}}),
    ]);
    same_as_version_1_without_compile(&g, &json!({"items":[{"n":0}]}), json!({"result":9}));
}

#[test]
fn coalescing_a_projected_object_preserves_nested_nulls() {
    let mut g = expressions(&[("o.q", "o.q ?? 'missing'")]);
    g["nodes"][1]["content"]["passThrough"] = json!(true);
    let rows = [json!({"o":{"q":{"value":null}}}), json!({"o":{"p":1}})];
    batch_rows_match_single_rows(&g, &rows);
    same_as_version_1_without_compile(&g, &rows[0], rows[0].clone());
}

#[test]
fn merging_a_later_ending_updates_a_shared_value_in_an_array() {
    let first = json!({"id":"keep","name":"keep","type":"expressionNode",
      "content":{"expressions":[{"id":"a","key":"saved","value":"[src]"},{"id":"b","key":"data","value":"src"}]}});
    let second = json!({"id":"patch","name":"patch","type":"expressionNode",
      "content":{"expressions":[{"id":"p","key":"data.after","value":"$nodes.in.n"}]}});
    let g = joined(
        vec![first, second],
        &[("in", "keep"), ("in", "patch"), ("patch", "out")],
    );
    let row = json!({"src":{"before":1},"n":2});
    same_as_version_1_without_compile(
        &g,
        &row,
        json!({"saved":[{"before":1,"after":2}],"data":{"before":1,"after":2}}),
    );
}

#[test]
fn an_object_returned_through_an_alias_is_its_own_receiver() {
    let g = chained(vec![
        json!({"id":"copy","name":"copy","type":"expressionNode","content":{
            "passThrough":true,"expressions":[{"id":"a","key":"x","value":"o"}]}}),
        json!({"id":"back","name":"back","type":"expressionNode","content":{
            "passThrough":true,"expressions":[{"id":"b","key":"o","value":"x"}]}}),
    ]);
    let row = json!({"o":{"a":null},"x":2});
    same_on_every_path(&g, &row, json!({"o":{"a":null},"x":{"a":null}}));
    batch_rows_match_single_rows(&g, &[row, json!({"o":1}), json!({"o":{"a":3}})]);
}

#[test]
fn a_conditional_distinguishes_an_alias_from_an_equal_patch() {
    let mut g = expressions(&[("o", "x > 5 ? o : {a: null}")]);
    g["nodes"][1]["content"]["passThrough"] = json!(true);
    let keep = json!({"x":6,"o":{"a":null}});
    let clear = json!({"x":4,"o":{"a":null}});
    same_on_every_path(&g, &keep, keep.clone());
    same_on_every_path(&g, &clear, json!({"x":4,"o":{}}));
    batch_rows_match_single_rows(&g, &[keep, clear, json!({"x":7,"o":2})]);
}

#[test]
fn coalescing_one_branch_preserves_the_shared_record_at_the_join() {
    let g = joined(
        vec![
            json!({"id":"p","name":"p","type":"expressionNode","content":{
                "expressions":[{"id":"a","key":"box.note","value":"x > 0 ? x : null"}]}}),
            json!({"id":"q","name":"q","type":"expressionNode","content":{
                "expressions":[{"id":"b","key":"box","value":"box ?? {}"}]}}),
        ],
        &[("in", "p"), ("p", "out"), ("p", "q"), ("q", "out")],
    );
    same_on_every_path(&g, &json!({"x":0}), json!({"box":{"note":null}}));
    copied_in_columns_on_version_2(
        &g,
        &[0, 5, -1],
        |x| json!({"box":{"note":(x > 0).then_some(x)}}),
    );
}

#[test]
fn ordered_table_history_is_available_with_non_object_scopes() {
    let mut g = graph(
        json!({"id":"node","name":"node","type":"decisionTableNode","content":{
            "hitPolicy":"first","inputs":[{"id":"i","field":"n"}],
            "outputs":[{"id":"r","field":"root"},{"id":"s","field":"original"}],
            "rules":[{"_id":"row","i":"","r":"$root","s":"$nodes.in"}]
        }}),
    );
    same_on_every_path(&g, &json!([1, 2]), json!({"root":[1,2],"original":[1,2]}));
    g["nodes"][1]["content"]["inputField"] = json!("o");
    same_on_every_path(&g, &json!({"o":null}), json!({"original":{"o":null}}));
    batch_rows_match_single_rows(
        &g,
        &[json!({"o":null}), json!({"o":5}), json!({"o":{"n":3}})],
    );
}

#[test]
fn a_pass_through_table_miss_rejoins_the_original_input() {
    let g = joined(
        vec![
            json!({"id":"t","name":"t","type":"decisionTableNode","content":{
                "hitPolicy":"first","passThrough":true,"inputs":[{"id":"i","field":"x"}],
                "outputs":[{"id":"r","field":"r"}],"rules":[{"_id":"row","i":"> 2","r":"$root.x"}]}}),
            json!({"id":"e","name":"e","type":"expressionNode","content":{
                "expressions":[{"id":"a","key":"seen","value":"keys($root)"}]}}),
        ],
        &[("in", "t"), ("in", "e"), ("t", "e"), ("e", "out")],
    );
    let row = json!({"x":null});
    same_on_every_path(&g, &row, json!({"seen":["x","$nodes"]}));
    batch_rows_match_single_rows(&g, &[row, json!({"x":5}), json!({})]);
}

#[test]
fn empty_output_segments_do_not_replace_the_row_at_a_fork() {
    let g = joined(
        vec![
            json!({"id":"p","name":"p","type":"expressionNode","content":{
                "outputPath":"..","passThrough":true,"expressions":[{"id":"a","key":"w","value":"2"}]}}),
            json!({"id":"q","name":"q","type":"expressionNode","content":{
                "expressions":[{"id":"b","key":"y","value":"x"}]}}),
        ],
        &[("in", "p"), ("p", "out"), ("p", "q"), ("q", "out")],
    );
    same_on_every_path(
        &g,
        &json!({"x":1}),
        json!({"":{"":{"":{"w":2}}},"x":1,"y":1}),
    );
}

#[test]
fn tracing_a_child_with_a_deep_table_output_keeps_the_leaf() {
    let path = "a.".repeat(256) + "value";
    let mut child = wide_table(
        "first",
        json!([{"id":"i","field":"v"}]),
        vec![json!({"_id":"r","i":"","o0":"v"})],
    );
    child["nodes"][1]["content"]["outputs"][0]["field"] = json!(path);
    let parent = graph(
        json!({"id":"node","name":"node","type":"decisionNode","content":{
            "key":"child","executionMode":"loop","inputField":"items","outputPath":"lo"
        }}),
    );
    let decision = engine_with(EngineVersion::V2, &[("child", child)])
        .create_decision(Arc::new(serde_json::from_value(parent).unwrap()))
        .unwrap();
    let input = Variable::from(json!({"items":[{"v":7}]}));
    let options = EvaluationOptions {
        trace: true,
        ..Default::default()
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let response = runtime
        .block_on(decision.evaluate_with_opts(input, options))
        .unwrap();
    assert!(response.trace.is_some());
    let row = response.result.dot("lo").unwrap();
    let items = row.as_array().unwrap();
    assert_eq!(items.borrow()[0].dot(&path).unwrap().to_value(), json!(7));
}

#[test]
fn equal_branch_results_only_share_nulls_when_both_writes_were_no_ops() {
    let expression = |id: &str, key: &str, value: &str, pass: bool| {
        json!({"id":id,"name":id,"type":"expressionNode","content":{
            "passThrough":pass,
            "expressions":[{"id":"x0","key":key,"value":value}]
        }})
    };
    for (first, value, unchanged) in [
        ("[2]", "[2]", true),
        ("null", "null", false),
        ("2", "2", false),
        ("[1]", "[2]", false),
    ] {
        let graph = joined(
            vec![
                expression("start", "items", first, true),
                expression("a", "items", value, true),
                expression("b", "items", value, true),
                expression("j", "n", "1", true),
                expression("read", "was", "'s' in keys($nodes.j)", false),
            ],
            &[
                ("in", "start"),
                ("start", "a"),
                ("in", "b"),
                ("a", "j"),
                ("b", "j"),
                ("j", "read"),
                ("read", "out"),
            ],
        );
        let rows = [
            json!({"items":[1],"s":null}),
            json!({"items":[2],"s":null}),
            json!({"items":[1],"s":"2"}),
        ];
        for (row, was) in rows.iter().zip([false, unchanged, true]) {
            same_on_every_path(&graph, row, json!({"was":was}));
        }
        batch_rows_match_single_rows(&graph, &rows);
    }
}

#[test]
fn deep_outputs_preserve_the_leaf_when_tracing_single_and_batch() {
    let path = "a.".repeat(512) + "value";
    let mut table = wide_table(
        "first",
        json!([{"id":"i","field":"v"}]),
        vec![json!({"_id":"r","i":"","o0":"v"})],
    );
    table["nodes"][1]["content"]["outputs"][0]["field"] = json!(path);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let options = EvaluationOptions {
        trace: true,
        ..Default::default()
    };
    for graph in [table, expressions(&[(&path, "v")])] {
        let decision = DecisionEngine::default()
            .with_version(EngineVersion::V2)
            .create_decision(Arc::new(serde_json::from_value(graph).unwrap()))
            .unwrap();
        let rows = [
            Variable::from(json!({"v":7})),
            Variable::from(json!({"v":9})),
        ];
        let single = runtime.block_on(decision.evaluate_with_opts(rows[0].clone(), options));
        let batch = runtime.block_on(decision.evaluate_batch(&rows, options));
        for (row, expected) in std::iter::once(&single).chain(batch.iter()).zip([7, 7, 9]) {
            let response = row.as_ref().unwrap();
            assert!(response.trace.is_some());
            assert_eq!(
                response.result.dot(&path).unwrap().to_value(),
                json!(expected)
            );
        }
    }
}

#[test]
fn repeated_object_reads_keep_deep_columns_separate() {
    let tail = "inner.".repeat(128) + "value";
    let output = format!("left.{tail}");
    let other = format!("right.{tail}");
    let graph = joined(
        vec![
            json!({"id":"build","name":"build","type":"expressionNode","content":{
                "expressions":[
                    {"id":"a","key":output,"value":"v"},
                    {"id":"b","key":other,"value":"v+1"}
                ]
            }}),
            json!({"id":"read","name":"read","type":"expressionNode","content":{
                "expressions":[
                    {"id":"a","key":"values","value":format!("map([left, right, left], #.{tail})")}
                ]
            }}),
        ],
        &[("in", "build"), ("build", "read"), ("read", "out")],
    );
    same_on_every_path(&graph, &json!({"v":3}), json!({"values":[3,4,3]}));
}
