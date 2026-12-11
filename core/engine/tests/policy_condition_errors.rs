mod conformance;
#[allow(dead_code)]
mod support;

use conformance::literal::Parser;
use conformance::policy::Policy;
use serde_json::json;
use std::sync::Arc;
use zen_engine::policy::{EvaluateRequest, PolicyWorkspace};
use zen_engine::trace::TraceFormat;
use zen_engine::{EngineVersion, EvaluationOptions};
use zen_expression::Variable;

fn workspace(policy: &str) -> PolicyWorkspace {
    let lit = Parser::document(policy).unwrap().remove(0);
    let document = Policy::expand(&lit).unwrap();
    let mut ws = PolicyWorkspace::new().with_version(EngineVersion::V2);
    ws.set_policy("p", serde_json::from_value(document).unwrap());
    ws
}

fn outcomes(ws: &PolicyWorkspace, input: serde_json::Value) -> [String; 3] {
    let request = |trace| EvaluateRequest {
        policy_path: Arc::from("p"),
        input: Variable::from(input.clone()),
        goals: vec![],
        trace,
    };
    let text = |result: Result<(), zen_engine::policy::EvaluationError>| match result {
        Ok(()) => String::from("ok"),
        Err(error) => error.to_string(),
    };
    let options = EvaluationOptions::default();
    let single = ws.evaluate_pinned(&request(TraceFormat::Off), &options);
    let traced = ws.evaluate_pinned(&request(TraceFormat::V1), &options);
    let batch = ws
        .evaluate_batch_pinned(&[request(TraceFormat::Off)], &options)
        .remove(0);
    [
        text(single.map(drop)),
        text(traced.map(drop)),
        text(batch.map(drop)),
    ]
}

fn fails(ws: &PolicyWorkspace, input: serde_json::Value) {
    for outcome in outcomes(ws, input) {
        assert!(
            outcome != "ok" && !outcome.contains("cannot evaluate this yet"),
            "{outcome}"
        );
    }
}

fn failed_on(ws: &PolicyWorkspace, input: serde_json::Value, expression: &str) {
    let [single, traced, batch] = outcomes(ws, input);
    assert_eq!(single, traced);
    assert_eq!(single, batch);
    assert!(single.contains(expression), "{single}");
}

#[test]
fn a_failing_root_condition_fails_with_that_condition() {
    let ws = workspace(
        r#"{
            models: {order: {qty: "number?"}},
            blocks: [{assertion: "order.ok", conditions: ["order.qty != 3", "order.qty in [1..5]"]}],
        }"#,
    );
    failed_on(&ws, json!({"order": {"qty": null}}), "order.qty in [1..5]");
    let [single, _, _] = outcomes(&ws, json!({"order": {"qty": 2}}));
    assert_eq!(single, "ok");
}

#[test]
fn a_failing_fused_condition_fails_with_that_condition() {
    let ws = workspace(
        r#"{
            models: {order: {qty: "number", items: "item[]"}, item: {rate: "number"}},
            blocks: [
                {expression: "order.n", value: "order.qty * 2"},
                {assertion: "order.ok", conditions: ["order.n > 0", "min(map(order.items, #.rate)) > 0"]},
            ],
        }"#,
    );
    failed_on(
        &ws,
        json!({"order": {"qty": 1, "items": []}}),
        "min(map(order.items, #.rate)) > 0",
    );
}

#[test]
fn a_failing_member_condition_fails_the_row() {
    let ws = workspace(
        r#"{
            models: {order: {items: "item[]"}, item: {a: "number?", b: "number?"}},
            blocks: [{assertion: "item.ok", conditions: ["item.a in [1..5]", "item.b in [1..5]"]}],
        }"#,
    );
    fails(
        &ws,
        json!({"order": {"items": [{"a": 1, "b": null}, {"a": null, "b": 1}]}}),
    );
    fails(
        &ws,
        json!({"order": {"items": [{"a": null, "b": null}, {"a": 1, "b": 1}]}}),
    );
}

#[test]
fn a_failing_root_arm_value_fails_with_that_value() {
    let ws = workspace(
        r#"{
            models: {order: {qty: "number", items: "item[]"}, item: {rate: "number"}},
            blocks: [{match: "order.band", arms: [["order.qty > 3", "min(map(order.items, #.rate))"], ["", "0"]]}],
        }"#,
    );
    failed_on(
        &ws,
        json!({"order": {"qty": 5, "items": []}}),
        "min(map(order.items, #.rate))",
    );
    let [single, _, _] = outcomes(&ws, json!({"order": {"qty": 1, "items": []}}));
    assert_eq!(single, "ok");
}

#[test]
fn a_failing_member_arm_value_fails_the_row() {
    let ws = workspace(
        r#"{
            models: {order: {items: "item[]"}, item: {a: "number?", b: "number?"}},
            blocks: [{match: "item.band", arms: [["item.a == null", "item.a in [1..5]"], ["", "item.b in [1..5]"]]}],
        }"#,
    );
    fails(
        &ws,
        json!({"order": {"items": [{"a": 1, "b": null}, {"a": null, "b": 1}]}}),
    );
    fails(
        &ws,
        json!({"order": {"items": [{"a": null, "b": null}, {"a": 1, "b": null}]}}),
    );
}
