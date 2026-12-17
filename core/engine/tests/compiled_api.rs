use serde_json::{json, Value};
use std::sync::Arc;
use zen_engine::loader::MemoryLoader;
use zen_engine::model::DecisionContent;
use zen_engine::{Decision, DecisionEngine, EvaluationOptions};
use zen_expression::variable::Variable;

fn document(value: Value) -> DecisionContent {
    serde_json::from_value(value).expect("valid decision content")
}

fn graph_node(id: &str, kind: &str, content: Value) -> Value {
    json!({ "id": id, "name": id, "type": kind, "content": content })
}

fn edge(id: &str, source: &str, target: &str) -> Value {
    json!({ "id": id, "sourceId": source, "targetId": target, "sourceHandle": null })
}

fn dictionary_policy(imports: &[&str], name: &str, entries: &[(&str, &str)]) -> Value {
    json!({
        "imports": imports,
        "blocks": [{
            "id": "dict1",
            "type": "dictionary",
            "props": {
                "data": {
                    "name": name,
                    "entries": entries.iter().enumerate().map(|(i, (value, label))| json!({
                        "id": format!("e{i}"),
                        "value": value,
                        "label": label,
                    })).collect::<Vec<_>>(),
                }
            }
        }]
    })
}

fn schema_graph(imports: &[&str], tier_schema: Value, output_schema: Option<Value>) -> Value {
    let schema = json!({
        "type": "object",
        "properties": { "tier": tier_schema },
        "required": ["tier"]
    });
    let mut nodes = vec![
        graph_node("in", "inputNode", json!({ "schema": schema.to_string() })),
        graph_node(
            "calc",
            "expressionNode",
            json!({ "passThrough": true, "expressions": [{ "id": "e1", "key": "vip", "value": "tier == 'VIP'" }] }),
        ),
    ];
    nodes.push(match output_schema {
        Some(out) => graph_node("out", "outputNode", json!({ "schema": out.to_string() })),
        None => graph_node("out", "outputNode", json!({})),
    });
    json!({
        "imports": imports,
        "nodes": nodes,
        "edges": [edge("e1", "in", "calc"), edge("e2", "calc", "out")]
    })
}

fn policy_content_with_threshold(threshold: i64) -> DecisionContent {
    let doc = json!({
        "blocks": [
            { "id": "dm", "type": "dataModel", "props": { "data": {
                "name": "platform",
                "scope": "global",
                "properties": [
                    { "id": "g1", "name": "amount", "type": "number", "array": false, "optional": false }
                ]
            }}},
            { "id": "assert", "type": "assertion", "props": { "data": {
                "output": "approved",
                "conditions": [
                    { "id": "c1", "expression": format!("amount >= {threshold}"), "operator": "and", "depth": 0 }
                ]
            }}}
        ]
    });
    serde_json::from_value(doc).unwrap()
}

fn input(amount: i64) -> Variable {
    Variable::from(json!({ "amount": amount }))
}

fn approved(result: &Variable) -> Value {
    serde_json::to_value(result).unwrap()["approved"].clone()
}

fn parse_error_policy() -> DecisionContent {
    serde_json::from_value(json!({
        "blocks": [
            { "id": "dm", "type": "dataModel", "props": { "data": {
                "name": "platform", "scope": "global",
                "properties": [
                    { "id": "g1", "name": "amount", "type": "number", "array": false, "optional": false }
                ]
            }}},
            { "id": "a", "type": "assertion", "props": { "data": {
                "output": "x",
                "conditions": [
                    { "id": "c1", "expression": "if (( invalid )) {{", "operator": "and", "depth": 0 }
                ]
            }}}
        ]
    }))
    .unwrap()
}

#[tokio::test]
async fn unresolved_dictionaries_resolve_per_evaluation_like_the_walker() {
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "dicts",
        document(dictionary_policy(
            &[],
            "customerTier",
            &[("VIP", "Very important"), ("STD", "Standard")],
        )),
    );
    let tier = json!({ "$dictionary": "customerTier" });
    let unknown =
        json!({ "type": "object", "properties": { "tier": { "$dictionary": "missingTier" } } });
    let graphs = [
        schema_graph(
            &["dicts"],
            tier.clone(),
            Some(json!({ "type": "object", "properties": { "tier": tier.clone() } })),
        ),
        schema_graph(&[], tier.clone(), None),
        schema_graph(&["dicts"], tier.clone(), Some(unknown.clone())),
        schema_graph(&["absent"], tier.clone(), None),
        schema_graph(&["dicts"], json!({ "type": "string" }), Some(unknown)),
    ];
    let inputs = [
        json!({ "tier": "VIP" }),
        json!({ "tier": "GOLD" }),
        json!({}),
        json!({ "tier": 1 }),
    ];
    for graph in graphs {
        let DecisionContent::Graph(content) = document(graph) else {
            panic!("graph content");
        };
        let decision = Decision::from(content)
            .with_loader(loader.clone())
            .compiled_engine();
        let walker = decision.interpreted();
        let contexts: Vec<zen_expression::Variable> =
            inputs.iter().map(|i| i.clone().into()).collect();
        let batch = decision
            .evaluate_batch(&contexts, EvaluationOptions::default())
            .await;
        for (input, batched) in contexts.iter().zip(batch) {
            let want = walker.evaluate(input.clone()).await;
            let got = decision.evaluate(input.clone()).await;
            let describe = |r: &Result<
                zen_engine::DecisionGraphResponse,
                Box<zen_engine::EvaluationError>,
            >| match r {
                Ok(response) => format!("ok {}", response.result.to_value()),
                Err(error) => format!("err {error} {}", serde_json::to_value(&**error).unwrap()),
            };
            assert_eq!(describe(&want), describe(&got), "{input:?}");
            assert_eq!(describe(&want), describe(&batched), "{input:?}");
        }
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn evaluate_batch_leaves_the_callers_contexts_unchanged() {
    let content = json!({
        "nodes": [
            { "id": "in", "name": "input", "type": "inputNode", "content": {} },
            { "id": "calc", "name": "calc", "type": "expressionNode", "content": {
                "passThrough": true, "inputField": null, "outputPath": null, "executionMode": "single",
                "expressions": [
                    { "id": "e1", "key": "copy", "value": "inp" },
                    { "id": "e2", "key": "copy.extra", "value": "1" }
                ]
            } },
            { "id": "out", "name": "output", "type": "outputNode", "content": {} }
        ],
        "edges": [
            { "id": "a", "sourceId": "in", "targetId": "calc", "type": "edge" },
            { "id": "b", "sourceId": "calc", "targetId": "out", "type": "edge" }
        ]
    });
    let content: zen_engine::model::DecisionContent = serde_json::from_value(content).unwrap();
    let zen_engine::model::DecisionContent::Graph(graph) = content else {
        panic!("graph");
    };
    let mut compiled = Decision::from(graph.clone());
    compiled.compile();
    let decisions = vec![
        Decision::from(graph.clone()).compiled_engine(),
        compiled.compiled_engine(),
    ];
    for decision in decisions {
        let contexts: Vec<Variable> = (0..3)
            .map(|v| json!({ "inp": { "v": v } }).into())
            .collect();
        let before: Vec<serde_json::Value> = contexts.iter().map(Variable::to_value).collect();
        let results = decision
            .evaluate_batch(&contexts, EvaluationOptions::default())
            .await;
        let after: Vec<serde_json::Value> = contexts.iter().map(Variable::to_value).collect();
        assert_eq!(before, after);
        assert!(results.iter().all(Result::is_ok));
    }
}

#[tokio::test]
async fn lazy_policies_follow_changed_content() {
    let loader = Arc::new(MemoryLoader::default());
    loader.add("policy", policy_content_with_threshold(100));
    let engine = DecisionEngine::default()
        .compiled_engine()
        .with_loader(loader.clone());

    for _ in 0..3 {
        let result = engine.evaluate("policy", input(150)).await.unwrap();
        assert_eq!(approved(&result.result), json!(true));
    }

    loader.add("policy", policy_content_with_threshold(200));
    for _ in 0..3 {
        let result = engine.evaluate("policy", input(150)).await.unwrap();
        assert_eq!(approved(&result.result), json!(false));
    }

    loader.add("policy", parse_error_policy());
    assert!(engine.evaluate("policy", input(150)).await.is_err());

    loader.add("policy", policy_content_with_threshold(100));
    let result = engine.evaluate("policy", input(150)).await.unwrap();
    assert_eq!(approved(&result.result), json!(true));
}

#[tokio::test]
async fn lazy_policies_follow_changed_imports() {
    let base = |threshold: i64| -> DecisionContent {
        serde_json::from_value(json!({
            "imports": [],
            "blocks": [
                { "id": "dm", "type": "dataModel", "props": { "data": {
                    "name": "platform", "scope": "global",
                    "properties": [
                        { "id": "g1", "name": "amount", "type": "number", "array": false, "optional": false }
                    ]
                }}},
                { "id": "qual", "type": "assertion", "props": { "data": {
                    "output": "qualified",
                    "conditions": [
                        { "id": "c1", "expression": format!("amount >= {threshold}"), "operator": "and", "depth": 0 }
                    ]
                }}}
            ]
        }))
        .unwrap()
    };
    let loader = Arc::new(MemoryLoader::default());
    loader.add("base.json", base(100));
    loader.add(
        "main.json",
        serde_json::from_value::<DecisionContent>(json!({
            "imports": ["base.json"],
            "blocks": [
                { "id": "appr", "type": "assertion", "props": { "data": {
                    "output": "approved",
                    "conditions": [
                        { "id": "c1", "expression": "qualified", "operator": "and", "depth": 0 }
                    ]
                }}}
            ]
        }))
        .unwrap(),
    );
    let engine = DecisionEngine::default()
        .compiled_engine()
        .with_loader(loader.clone());
    let result = engine.evaluate("main.json", input(150)).await.unwrap();
    assert_eq!(approved(&result.result), json!(true));

    loader.add("base.json", base(200));
    let result = engine.evaluate("main.json", input(150)).await.unwrap();
    assert_eq!(approved(&result.result), json!(false));
}

fn customer_policy() -> Value {
    json!({
        "blocks": [
            { "id": "dm", "type": "dataModel", "props": { "data": {
                "name": "customer",
                "properties": [
                    { "id": "p1", "name": "score", "type": "number", "array": false, "optional": false }
                ]
            } } },
            { "id": "e-base", "type": "expression", "props": { "data": {
                "key": "customer.base",
                "value": "customer.score * 2"
            } } },
            { "id": "a-rich", "type": "assertion", "props": { "data": {
                "output": "customer.rich",
                "conditions": [
                    { "id": "c1", "expression": "customer.base >= 30", "operator": "and", "depth": 0 }
                ]
            } } }
        ]
    })
}

fn shared_customer_contexts() -> Vec<Variable> {
    let shared: Variable = json!({ "customer": { "score": 20 } }).into();
    vec![shared.clone(), shared.clone(), shared]
}

fn assert_untouched(contexts: &[Variable], results: Vec<Value>) {
    for context in contexts {
        assert_eq!(context.to_value(), json!({ "customer": { "score": 20 } }));
    }
    assert!(results.windows(2).all(|pair| pair[0] == pair[1]));
    assert_eq!(results[0]["customer"]["rich"], json!(true));
}

#[tokio::test]
async fn policy_batches_leave_the_callers_contexts_unchanged() {
    let loader = Arc::new(MemoryLoader::default());
    loader.add("policy", document(customer_policy()));
    let lazy = DecisionEngine::default().with_loader(loader.clone());
    let compiled = DecisionEngine::default().with_loader(loader);
    compiled.compile();
    for engine in [
        lazy.clone(),
        compiled.clone(),
        lazy.compiled_engine(),
        compiled.compiled_engine(),
    ] {
        let contexts = shared_customer_contexts();
        let results = engine
            .evaluate_batch("policy", &contexts, EvaluationOptions::default())
            .await
            .into_iter()
            .map(|r| r.expect("evaluates").result.to_value())
            .collect();
        assert_untouched(&contexts, results);
    }

    let mut workspace = zen_engine::policy::PolicyWorkspace::new();
    workspace.set_policy("policy", serde_json::from_value(customer_policy()).unwrap());
    let contexts = shared_customer_contexts();
    let requests: Vec<zen_engine::policy::EvaluateRequest> = contexts
        .iter()
        .map(|context| zen_engine::policy::EvaluateRequest {
            policy_path: Arc::from("policy"),
            input: context.clone(),
            goals: Vec::new(),
            trace: false,
        })
        .collect();
    let results = workspace
        .evaluate_batch(&requests)
        .into_iter()
        .map(|r| r.expect("evaluates").output.to_value())
        .collect();
    assert_untouched(&contexts, results);
}

#[tokio::test]
async fn dynamic_policy_resolves_imports_once_per_batch_even_on_failure() {
    use std::sync::Mutex;
    use zen_engine::{loader::LoaderError, EngineVersion, EvaluationError};
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let engine = DecisionEngine::default()
        .with_version(EngineVersion::V2)
        .with_closure_loader(move |key| {
            let mut calls = seen.lock().unwrap();
            calls.push(key.clone());
            let mut policy = customer_policy();
            policy["imports"] = json!(["common"]);
            let response = match key.as_str() {
                "policy" => Ok(Arc::new(document(policy))),
                "common" if calls.len() == 2 => Ok(Arc::new(document(dictionary_policy(
                    &[],
                    "tiers",
                    &[("a", "A")],
                )))),
                _ => Err(LoaderError::NotFound(key)),
            };
            async move { response }
        });
    let inputs = shared_customer_contexts();
    let options = EvaluationOptions {
        trace: true,
        ..Default::default()
    };
    assert!(engine
        .evaluate_batch("policy", &[], options)
        .await
        .is_empty());
    assert!(calls.lock().unwrap().is_empty());
    let results = engine.evaluate_batch("policy", &inputs, options).await;
    assert_eq!(calls.lock().unwrap().as_slice(), ["policy", "common"]);
    assert_eq!(results.len(), inputs.len());
    assert_untouched(
        &inputs,
        results
            .into_iter()
            .map(|result| {
                let response = result.unwrap();
                assert!(response.trace.is_some());
                response.result.to_value()
            })
            .collect(),
    );
    let results = engine.evaluate_batch("policy", &inputs, options).await;
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        ["policy", "common", "policy", "common"]
    );
    assert_eq!(results.len(), inputs.len());
    for result in results {
        assert!(
            matches!(*result.unwrap_err(), EvaluationError::LoaderError(LoaderError::NotFound(ref key)) if key == "common")
        );
    }
}

#[tokio::test]
async fn version_controls_engine_decision_and_workspace_bulk_calls() {
    use zen_engine::{
        columns::{Column, Columns, Values},
        policy::EvaluateRequest,
        EngineVersion,
    };
    let graph = document(json!({
        "nodes": [graph_node("in", "inputNode",json!({})),
            graph_node("calc", "expressionNode",json!({"expressions":[{"id":"e","key":"score","value":"customer.score * 2"}]})),
            graph_node("out", "outputNode",json!({}))],
        "edges":[edge("e1","in","calc"),edge("e2","calc","out")]
    }));
    let loader = Arc::new(MemoryLoader::default());
    loader.add("graph", graph.clone());
    let mut engine = DecisionEngine::default().with_loader(loader);
    let mut workspace = zen_engine::Workspace::new();
    workspace.set_policy("policy", serde_json::from_value(customer_policy()).unwrap());
    let path = Arc::from("policy");
    let inputs = shared_customer_contexts();
    let options = EvaluationOptions {
        trace: true,
        ..Default::default()
    };
    let columns = Columns::new(3).column("customer.score", Column::new(Values::I64(&[20, 20, 20])));
    for version in [EngineVersion::V1, EngineVersion::V2, EngineVersion::V1] {
        engine.set_version(version);
        workspace.set_version(version);
        let legacy = version == EngineVersion::V1;
        let decision = engine.create_decision(Arc::new(graph.clone())).unwrap();
        for results in [
            engine.evaluate_batch("graph", &inputs, options).await,
            decision.evaluate_batch(&inputs, options).await,
        ] {
            for result in results {
                let response = result.unwrap();
                assert_eq!(response.result.to_value()["score"], 40);
                assert_eq!(response.trace.unwrap().as_graph().is_some(), legacy);
            }
        }
        let requests = inputs
            .iter()
            .map(|input| EvaluateRequest {
                input: input.clone(),
                policy_path: Arc::from("policy"),
                goals: Vec::new(),
                trace: true,
            })
            .collect::<Vec<_>>();
        for result in workspace.evaluate_batch(&requests) {
            assert_eq!(result.unwrap().trace.unwrap().as_legacy().is_some(), legacy);
        }
        let graph_out = decision.evaluate_columns(&columns, options).await;
        let policy_out = workspace
            .evaluate_columns_pinned(&path, &[], &columns, &options)
            .unwrap();
        for row in 0..3 {
            assert_eq!(graph_out.row(row).to_value()["score"], 40);
            assert_eq!(policy_out.row(row).to_value()["customer"]["base"], 40);
            let trace: Value = serde_json::from_str(&graph_out.trace_json(row).unwrap()).unwrap();
            assert_eq!(trace.get("calc").is_some(), legacy);
            let trace: Value = serde_json::from_str(&policy_out.trace_json(row).unwrap()).unwrap();
            assert!(trace["executions"].is_array());
            assert_eq!(trace.get("engineVersion").is_some(), legacy);
            assert_eq!(trace.get("kind").is_some(), !legacy);
        }
    }
}

#[test]
fn projected_policy_groups_keep_presence_order_errors_and_trace_ownership() {
    use zen_engine::{
        columns::{Column, Columns, Values},
        policy::EvaluateRequest,
        EngineVersion,
    };
    let n = 131;
    let mut workspace = zen_engine::Workspace::new().with_version(EngineVersion::V2);
    let mut policy = customer_policy();
    policy["blocks"].as_array_mut().unwrap().push(json!({
        "id":"draw","type":"expression","props":{"data":{"key":"customer.draw","value":"rand(1000000)"}}
    }));
    workspace.set_policy("policy", serde_json::from_value(policy).unwrap());
    let path: Arc<str> = Arc::from("policy");
    let scores: Vec<_> = (0..n as i64).collect();
    let mut present = vec![u64::MAX; 3];
    present[1] &= !(1 << 3);
    let fields = [(
        "score",
        Column::with_validity(Values::I64(&scores), &present, 3),
    )];
    let extra: Vec<_> = (0..n)
        .map(|i| {
            Variable::from(match i % 4 {
                0 => Value::Null,
                1 => json!({}),
                2 => json!({"a":[2,1,2]}),
                _ => json!({"b":i}),
            })
        })
        .collect();
    let mask = [0xdddddddddddddddd; 3];
    let columns = Columns::new(n)
        .column(
            "customer",
            Column::new(Values::Struct {
                fields: &fields,
                len: n,
            }),
        )
        .column(
            "other.value",
            Column::with_validity(Values::Any(&extra), &mask, 1),
        );
    let options = EvaluationOptions {
        trace: true,
        seed: Some(42),
        ..Default::default()
    };
    let requests: Vec<_> = (0..n)
        .map(|row| EvaluateRequest {
            policy_path: path.clone(),
            goals: Vec::new(),
            input: columns.row(row),
            trace: true,
        })
        .collect();
    let expected = workspace.evaluate_batch_pinned(&requests, &options);
    let result = workspace
        .evaluate_columns_pinned(&path, &[], &columns, &options)
        .unwrap();
    let mut encoded = String::new();
    result.write_rows(&mut encoded);
    let encoded: Vec<Value> = encoded
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for (row, reference) in expected.into_iter().enumerate() {
        assert_eq!(reference.is_err(), row == 64, "row {row}");
        assert_eq!(
            result.errors[row].is_some(),
            reference.is_err(),
            "row {row}"
        );
        if let Ok(reference) = reference {
            let value = reference.output.to_value();
            assert_eq!(result.row(row).to_value(), value, "row {row}");
            assert_eq!(encoded[row], value, "serialized row {row}");
            let trace = result.traces().unwrap().document(row).unwrap().to_value();
            let expected = reference.trace.unwrap().as_v1().unwrap().to_value();
            assert_eq!(trace["executions"], expected["executions"], "row {row}");
        }
        assert_eq!(columns.row(row).to_value(), requests[row].input.to_value());
    }
}
