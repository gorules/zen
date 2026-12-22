use serde_json::{json, Value};
use std::{
    fs::File,
    io::{BufRead, BufReader, Write},
    sync::Arc,
};
use zen_engine::{
    compiled::Trace, loader::MemoryLoader, model::DecisionContent, policy::EvaluateRequest,
    DecisionEngine, EvaluationError, EvaluationOptions, Workspace,
};

#[test]
#[ignore = "external trace documents"]
fn envelopes() {
    let dir = std::env::var("ZEN_TRACE").unwrap();
    for file in ["poc", "additions"] {
        let mut count = 0;
        for line in BufReader::new(File::open(format!("{dir}/{file}.jsonl")).unwrap()).lines() {
            let d: Value = serde_json::from_str(&line.unwrap()).unwrap();
            if file == "poc" {
                for key in ["poc", "pocNoDocs"] {
                    if let Some(doc) = d[key].as_str() {
                        Trace::validate(&serde_json::from_str(doc).unwrap())
                            .unwrap_or_else(|e| panic!("{} {e}", d["id"]));
                        count += 1
                    }
                }
            } else {
                assert_eq!(
                    Trace::validate(&d["doc"]).is_err(),
                    d["error"] == true,
                    "{}",
                    d["name"]
                );
                count += 1
            }
        }
        assert_eq!(count, if file == "poc" { 793 } else { 29 });
    }
}
fn err(e: &EvaluationError) -> Value {
    match e {
        EvaluationError::NodeError {
            node_id, source, ..
        } => json!({"node":node_id,"message":source.to_string()}),
        _ => json!(e.to_string()),
    }
}
#[test]
#[ignore = "external graph and policy corpus"]
fn compare() {
    let dir = std::env::var("ZEN_CASES").unwrap();
    let mut log = File::create(format!("{dir}/results.jsonl")).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for line in BufReader::new(File::open(format!("{dir}/cases.jsonl")).unwrap()).lines() {
        let g: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let cases = g["cases"].as_array().unwrap();
        let mut report = json!({"name":g["name"],"kind":g["kind"],"count":cases.len()});
        match rt.block_on(compare_group(&g, cases, &mut report)) {
            Ok(rows) => report["rows"] = Value::Array(rows),
            Err(e) => report["skipped"] = json!(e),
        }
        writeln!(log, "{report}").unwrap()
    }
}

async fn compare_group(
    g: &Value,
    cases: &[Value],
    report: &mut Value,
) -> Result<Vec<Value>, String> {
    let loader = Arc::new(MemoryLoader::default());
    let mut ws = Workspace::new();
    for (key, v) in g["deps"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.as_str(), v))
        .chain([("main", &g["main"])])
    {
        let content: DecisionContent =
            serde_json::from_value(v.clone()).map_err(|e| e.to_string())?;
        loader.add(key, content.clone());
        ws.set_document(key, content);
    }
    let engine = DecisionEngine::default().with_loader(loader);
    let goals: Vec<Arc<str>> = serde_json::from_value(g["goals"].clone()).unwrap();
    let data: Vec<_> = cases.iter().map(|c| c["input"].clone()).collect();
    let prepared = if g["steps"] == true {
        engine
            .get_decision("main")
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?
            .prepare_with_steps()
            .await
    } else {
        engine.prepare("main", &goals).await
    };
    let plan = match prepared {
        Ok(p) => p,
        Err(error) => {
            let input = data.first().ok_or("empty cases")?;
            let old = if matches!(
                &*error,
                EvaluationError::Policy(zen_engine::policy::EvaluationError::GoalNotFound(_))
            ) {
                ws.evaluate(&EvaluateRequest {
                    input: input.into(),
                    policy_path: "main".into(),
                    goals: goals.clone(),
                    trace: false,
                })
                .err()
                .map(EvaluationError::Policy)
            } else {
                engine
                    .evaluate("main", input.into())
                    .await
                    .err()
                    .map(|e| *e)
            };
            report["admission"] = json!(old.is_some_and(|e| err(&e) == err(&error)));
            return Err(error.to_string());
        }
    };
    let mut run = plan.session();
    let mut results = vec![];
    run.enable_diagnostics(true);
    run.run(&data, Default::default()).await;
    let d = run.diagnostics().unwrap();
    let mut bindings = std::collections::HashMap::new();
    let mut repeats = 0;
    let mut distinct_sites = 0;
    let mut ready = 0;
    let mut same_expr = std::collections::HashSet::new();
    let mut repeated_code = 0;
    for use_site in &d.submissions {
        if !same_expr.insert(use_site.id) {
            repeated_code += 1
        }
        if use_site.ordered {
            continue;
        }
        let key = (use_site.id, use_site.domain, &use_site.reads);
        if let Some((prev, epoch)) = bindings.insert(key, (use_site.site, use_site.ready)) {
            repeats += 1;
            if prev != use_site.site {
                distinct_sites += 1;
                if epoch == use_site.ready {
                    ready += 1
                }
            }
        }
    }
    report["metrics"] = json!({"groupedSites":d.grouped_sites,"independent":d.independent_widths.len(),"dependencies":d.dependency_widths.len(),"validated":d.validated,"fallbacks":d.validation_fallbacks,"sites":plan.expression_sites(),"unique":plan.unique_expressions(),"batches":d.widths.len(),"rows":d.widths.iter().sum::<usize>(),"sameCode":repeated_code,"sameInputs":repeats,"otherSite":distinct_sites,"samePhase":ready,"tests":d.reused_tests,"skips":d.skipped_rules,"copied":d.copied,"records":d.records,"histories":d.histories,"calls":d.linked_calls,"reusedFrames":d.reused_frames,"gathered":d.gathered});
    run.enable_diagnostics(false);
    for (i, input) in data.iter().enumerate() {
        let v1 = if g["kind"] == "policy" {
            ws.evaluate(&EvaluateRequest {
                input: input.into(),
                policy_path: "main".into(),
                goals: goals.clone(),
                trace: false,
            })
            .map(|v| v.output)
            .map_err(|e| Box::new(EvaluationError::Policy(e)))
        } else {
            engine
                .evaluate("main", input.into())
                .await
                .map(|r| r.result)
        };
        let v1 = v1.map(|v| json!(v)).map_err(|e| err(&e));
        let v2 = run.result(i).map(|v| json!(v)).map_err(err);
        let c = &cases[i];
        let mut row = json!({"id":c["id"],"parity":v1==v2,"error":v1.is_err(),"sameKind":v1.is_ok()==v2.is_ok()});
        if c.get("ok").is_some() {
            row["gold"] = json!(match &v2 {
                Ok(value) => c["ok"] == true && c["gold"] == *value,
                Err(_) => c["ok"] == false,
            });
        }
        if v1 != v2 {
            row["v1"] = json!(v1);
            row["v2"] = json!(v2)
        }
        results.push((row, v2));
    }
    run.run(
        &data,
        EvaluationOptions {
            trace: true,
            ..Default::default()
        },
    )
    .await;
    for (i, (row, expected)) in results.iter_mut().enumerate() {
        let traced = run.result(i).map(|v| json!(v)).map_err(err);
        row["observer"] = json!(*expected == traced);
        if *expected != traced {
            row["off"] = json!(*expected);
            row["on"] = json!(traced);
        }
        if cases[i]["id"] == "spec-9869" {
            let dir = std::env::var("ZEN_TRACE").unwrap();
            let regression: Value =
                serde_json::from_reader(File::open(format!("{dir}/loop-key-order.json")).unwrap())
                    .unwrap();
            assert_eq!(regression["request"], data[i]);
            assert_eq!(traced.as_ref().unwrap_err(), &regression["error"]);
        }
        if cases[i].get("poc").is_some() {
            let t = run.trace(i).unwrap();
            row["actual"] = t.document(true);
            if g["kind"] == "policy" {
                row["standalone"] = t.document(false)
            }
        }
    }
    Ok::<_, String>(results.into_iter().map(|(r, _)| r).collect::<Vec<_>>())
}
