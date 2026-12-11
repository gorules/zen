use serde_json::json;
use std::sync::Arc;
use zen_engine::policy::{EvaluateRequest, EvaluationError, PolicyDocument, PolicyWorkspace};
use zen_engine::EngineVersion;
use zen_expression::variable::Variable;

fn adult(age: i64, imports: &[&str]) -> PolicyDocument {
    serde_json::from_value(json!({
        "imports": imports,
        "blocks": [
            {
                "id": "dm-customer",
                "type": "dataModel",
                "props": {
                    "data": {
                        "name": "customer",
                        "properties": [
                            { "id": "p1", "name": "age", "type": "number", "array": false, "optional": false }
                        ]
                    }
                },
                "children": []
            },
            {
                "id": "assert1",
                "type": "assertion",
                "props": {
                    "data": {
                        "output": "customer.isAdult",
                        "conditions": [
                            { "id": "c1", "expression": format!("customer.age >= {age}"), "operator": "and", "depth": 0 }
                        ]
                    }
                },
                "children": []
            }
        ]
    }))
    .unwrap()
}

fn request(path: &str) -> EvaluateRequest {
    EvaluateRequest {
        policy_path: Arc::from(path),
        input: Variable::from(json!({"customer": {"age": 19}})),
        goals: vec![],
        trace: zen_engine::trace::TraceFormat::Off,
    }
}

fn is_adult(ws: &PolicyWorkspace, path: &str) -> Result<serde_json::Value, EvaluationError> {
    ws.evaluate(&request(path))
        .map(|result| result.output.to_value()["customer"]["isAdult"].clone())
}

#[test]
fn a_replaced_policy_is_evaluated_again() {
    let mut ws = PolicyWorkspace::new().with_version(EngineVersion::V2);
    ws.set_policy("p", adult(18, &[]));
    assert_eq!(is_adult(&ws, "p").unwrap(), json!(true));
    assert_eq!(is_adult(&ws, "p").unwrap(), json!(true));
    ws.set_policy("p", adult(21, &[]));
    assert_eq!(is_adult(&ws, "p").unwrap(), json!(false));
}

#[test]
fn a_removed_policy_is_not_found() {
    let mut ws = PolicyWorkspace::new().with_version(EngineVersion::V2);
    ws.set_policy("p", adult(18, &[]));
    assert_eq!(is_adult(&ws, "p").unwrap(), json!(true));
    assert!(ws.remove_path("p"));
    assert!(matches!(
        is_adult(&ws, "p"),
        Err(EvaluationError::PolicyNotFound(_))
    ));
}

#[test]
fn a_removed_import_fails_the_importer() {
    let mut ws = PolicyWorkspace::new().with_version(EngineVersion::V2);
    ws.set_policy("base", adult(18, &[]));
    ws.set_policy("p", adult(18, &["base"]));
    assert_eq!(is_adult(&ws, "p").unwrap(), json!(true));
    assert!(ws.remove_path("base"));
    assert!(matches!(
        is_adult(&ws, "p"),
        Err(EvaluationError::ImportNotFound { .. })
    ));
}

#[test]
fn an_unrelated_change_keeps_the_result() {
    let mut ws = PolicyWorkspace::new().with_version(EngineVersion::V2);
    ws.set_policy("p", adult(18, &[]));
    assert_eq!(is_adult(&ws, "p").unwrap(), json!(true));
    ws.set_policy("other", adult(30, &[]));
    assert_eq!(is_adult(&ws, "p").unwrap(), json!(true));
    assert_eq!(is_adult(&ws, "other").unwrap(), json!(false));
}
