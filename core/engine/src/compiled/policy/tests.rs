use super::artifact::Artifact as EvalArtifact;
use super::PolicyPlan;
use crate::compiled::runtime::{inspect, inspect::Issued, Options};
use crate::workspace::db::Db;
use serde_json::{json, Value};
use std::sync::Arc;
use zen_expression::context::EvaluationContext;
use zen_expression::lane::{Column, Columns, Values};

fn policy(library: Value, main: Value) -> EvalArtifact {
    let mut db = Db::new();
    let schema = json!({"type":"dataModel","id":"model","props":{"data":{
        "name":"acct","scope":"entity","properties":[
            {"id":"seed","name":"seed","type":"number","array":false,"optional":false}
        ]
    }}});
    for (name, doc) in [
        ("lib", json!({"blocks":[schema,library]})),
        ("middle", json!({"imports":["lib"],"blocks":[]})),
        ("main", json!({"imports":["middle"],"blocks":[main]})),
    ] {
        db.set_policy(
            name.into(),
            Arc::new(serde_json::from_value(doc).expect("policy")),
        );
    }
    EvalArtifact::new(&db, "main", db.eval_artifact("main"))
}

#[test]
fn imported_policy_keeps_literal_siblings_through_validation_and_scatter() {
    use crate::workspace::EvaluateRequest;
    use zen_expression::Variable;

    let artifact = policy(
        json!({"id":"fees","type":"expression","props":{"data":{
            "key":"acct.fee","value":"acct.seed * 2"
        }}}),
        json!({"id":"answer","type":"expression","props":{"data":{
            "key":"acct.result","value":"acct.fee + 1"
        }}}),
    );
    let goals = vec![Arc::<str>::from("acct.result")];
    let plan = PolicyPlan::compile(&artifact, goals.clone().into());
    let context = EvaluationContext::default();
    let seeds: [Variable; 3] = [json!(3).into(), json!("invalid").into(), json!(4).into()];
    let first = Column::new(Values::I64(&[11, 12, 13]));
    let second = Column::new(Values::I64(&[21, 22, 23]));
    let nested = [("b", second)];
    let fields = [
        ("seed", Column::new(Values::Any(&seeds))),
        ("a.b", first),
        (
            "a",
            Column::new(Values::Struct {
                fields: &nested,
                len: 3,
            }),
        ),
        ("", Column::with_validity(first.values, &[1], 0)),
        (r"\", second),
    ];
    let mut reversed = fields;
    reversed.reverse();
    for (trace, members) in [(false, &fields), (true, &reversed), (false, &fields)] {
        let record = Column::new(Values::Struct {
            fields: members,
            len: 3,
        });
        let columns = Columns::new(3)
            .column("acct", record)
            .column("original", record)
            .column(r"metadata.\", first)
            .column("metadata.", second);
        let (output, traces) =
            plan.evaluate_columns(&artifact, &"main".into(), &columns, &context, trace);
        let mut lines = String::new();
        output.write_rows(&mut lines);
        assert_eq!(lines.lines().count(), 3);
        assert!(output.errors[1].is_some());
        for (row, line) in lines.lines().enumerate() {
            let request = EvaluateRequest {
                policy_path: "main".into(),
                goals: goals.clone(),
                trace,
                input: columns.row(row),
            };
            let reference = artifact.base().evaluate(&request, false, None);
            assert_eq!(output.errors[row].is_some(), reference.is_err());
            if row == 1 {
                assert_eq!(line, "null");
                continue;
            }
            let expected = reference.unwrap().output.to_value();
            assert_eq!(output.row(row).to_value(), expected);
            assert_eq!(serde_json::from_str::<Value>(line).unwrap(), expected);
            assert_eq!(expected["original"]["a.b"], row + 11);
            assert_eq!(expected["original"]["a"]["b"], row + 21);
            if trace {
                let doc = traces[row].as_ref().unwrap().as_v1().unwrap().to_value();
                assert_eq!(doc["executions"][0]["block"], "fees");
                assert_eq!(doc["executions"][1]["block"], "answer");
            }
        }
    }
}

#[test]
fn enhanced_fused_imports_record_each_writers_operands_after_commit() {
    use crate::compiled::input::Input;
    use inspect::ColumnEvent::Trace;
    let artifact = policy(
        json!({"id":"fees","type":"expression","props":{"data":{
            "key":"acct.fee","value":"acct.seed * 2"
        }}}),
        json!({"id":"answer","type":"expression","props":{"data":{
            "key":"acct.result","value":"acct.fee + 1"
        }}}),
    );
    let goals = vec![Arc::<str>::from("acct.result")];
    let plan = PolicyPlan::compile(&artifact, goals.clone().into());
    let columns = Columns::new(2).column("acct.seed", Column::new(Values::I64(&[2, 4])));
    let context = EvaluationContext::default();
    let evaluate = || {
        plan.tile(
            &artifact,
            &"main".into(),
            Input::native(&columns, &context),
            Options {
                trace: true,
                enhanced: true,
                ..Default::default()
            },
        )
    };
    inspect::record_columns();
    let (out, documents) = evaluate();
    let log = inspect::columns();
    assert!(log.contains(&Trace("trace fused stages", 2)), "{log:?}");
    assert!(!log
        .iter()
        .any(|e| matches!(e, Trace("trace base fields" | "trace materialized row", _))));
    inspect::record_columns();
    let (reference, controls) = crate::compiled::controls::Controls {
        separate_blocks: true,
        ..Default::default()
    }
    .run(evaluate);
    assert!(!inspect::columns()
        .iter()
        .any(|e| matches!(e, Trace("trace fused stages", _))));
    for (row, seed) in [2, 4].into_iter().enumerate() {
        assert_eq!(out.row(row).to_value(), reference.row(row).to_value());
        let actual = documents[row].as_ref().unwrap().as_v1().unwrap().to_value();
        let expected = controls[row].as_ref().unwrap().as_v1().unwrap().to_value();
        let events = &actual["executions"];
        assert_eq!(events, &expected["executions"]);
        assert_eq!(events[0]["block"], "fees");
        assert_eq!(events[0]["policy"], "lib");
        assert_eq!(events[0]["operands"]["/acct/seed"], seed);
        assert_eq!(events[1]["block"], "answer");
        assert_eq!(events[1]["operands"]["/acct/fee"], seed * 2);
        assert_eq!(out.row(row).to_value()["acct"]["result"], seed * 2 + 1);
    }
}

#[test]
fn different_arms_share_imported_table_but_retain_their_picks() {
    let artifact = policy(
        json!({"id":"fees","type":"decisionTable","props":{"data":{
            "hitPolicy":"first","inputs":[{"id":"i","name":"","field":"acct.seed"}],
            "outputs":[{"id":"o","name":"","field":"acct.fee"}],
            "rules":[{"_id":"double","i":"","o":"acct.seed * 2"}]
        }}}),
        json!({"id":"answer","type":"match","props":{"data":{
            "key":"acct.result","arms":[
                {"id":"big","condition":"acct.seed > 2","value":"acct.fee + 1"},
                {"id":"small","condition":"acct.seed > 0","value":"acct.fee"},
                {"id":"none","condition":"","value":"0"}
            ]
        }}}),
    );
    let goals = vec![Arc::<str>::from("acct.result")];
    let columns = Columns::new(4).column("acct.seed", Column::new(Values::I64(&[2, -1, 0, 3])));
    let plan = PolicyPlan::compile(&artifact, goals.clone().into());
    for traced in [false, true, false] {
        inspect::record();
        let (result, traces) = plan.evaluate_columns(
            &artifact,
            &"main".into(),
            &columns,
            &EvaluationContext::default(),
            traced,
        );
        let issued = inspect::instructions();
        assert_eq!(issued.iter().filter(|&&op| op == Issued::Lookup).count(), 1);
        assert!(issued.contains(&Issued::Choose));
        assert!(issued.contains(&Issued::Commit));
        assert!(
            result.errors.iter().all(Option::is_none),
            "{:?}",
            result.errors
        );
        for (row, expected) in [4, 0, 0, 7].iter().enumerate() {
            let output = result.row(row).to_value();
            assert_eq!(output["acct"]["result"], *expected);
            assert_eq!(output["acct"].get("fee").is_some(), *expected != 0);
            if traced {
                assert!(traces[row].is_some());
            }
        }
    }
}

#[test]
fn linked_arms_report_the_original_predicate_or_value_without_replay() {
    use crate::workspace::EvaluateRequest;
    let artifact = policy(
        json!({"id":"seed","type":"expression","props":{"data":{
            "key":"acct.fee","value":"acct.seed"
        }}}),
        json!({"id":"choice","type":"match","props":{"data":{
            "key":"acct.result","arms":[
                {"id":"a","condition":"acct.fee == 1","value":"10 / (acct.fee - 1) > 0"},
                {"id":"b","condition":"100 / acct.fee > 0","value":"20 / (acct.fee - 2) > 0"},
                {"id":"c","condition":"","value":"30 / (acct.fee + 1) > 0"}
            ]
        }}}),
    );
    let goals = vec![Arc::<str>::from("acct.result")];
    let plan = PolicyPlan::compile(&artifact, goals.clone().into());
    let seeds = [1, 0, 2, -1, 3, -2];
    let columns = Columns::new(6).column("acct.seed", Column::new(Values::I64(&seeds)));
    for trace in [false, true] {
        inspect::record();
        let (out, _) = plan.evaluate_columns(
            &artifact,
            &"main".into(),
            &columns,
            &EvaluationContext::default(),
            trace,
        );
        let code = inspect::instructions();
        assert!(code.contains(&Issued::Choose), "{code:?}");
        // Division by zero returns null. It is the comparison of
        // that null with a number that raises a type error.
        for (row, seed) in seeds.iter().enumerate() {
            let request = EvaluateRequest {
                policy_path: "main".into(),
                goals: goals.clone(),
                trace,
                input: json!({"acct":{"seed":seed}}).into(),
            };
            match artifact.base().evaluate(&request, false, None) {
                Ok(expected) => {
                    assert!(row >= 4 && out.errors[row].is_none(), "{row} {code:?}");
                    assert_eq!(out.row(row).to_value(), expected.output.to_value());
                }
                Err(expected) => {
                    assert!(row < 4, "{expected}");
                    let Some(crate::EvaluationError::Policy(error)) = out.errors[row].as_deref()
                    else {
                        panic!("expected a policy error for {row} {code:?}");
                    };
                    assert_eq!(error.to_string(), expected.to_string(), "{row} {code:?}");
                }
            }
        }
    }
}

#[test]
fn policy_table_preserves_predicate_errors_and_all_trace_cells() {
    use crate::compiled::input::Input;
    let artifact = policy(
        json!({"id":"fees","type":"decisionTable","props":{"data":{
            "hitPolicy":"first","inputs":[
                {"id":"a","name":"","field":"acct.seed"},
                {"id":"b","name":"","field":"acct.seed"}
            ],
            "outputs":[{"id":"o","name":"","field":"acct.fee"}],
            "rules":[
                {"_id":"first","a":"> 1","b":"","o":"11"},
                {"_id":"second","a":"< 1","b":"100 / $ > 0","o":"22"},
                {"_id":"third","a":"","b":"","o":"33"}
            ]
        }}}),
        json!({"type":"expression","id":"answer","props":{"data":{
            "key":"acct.result","value":"acct.fee"
        }}}),
    );
    let goals = vec![Arc::<str>::from("acct.result")];
    let columns = Columns::new(3).column("acct.seed", Column::new(Values::I64(&[2, 1, 0])));
    let context = EvaluationContext::default();
    let plan = PolicyPlan::compile(&artifact, goals.clone().into());
    for extras in [false, true] {
        let (out, rendered) = plan.tile(
            &artifact,
            &"main".into(),
            Input::native(&columns, &context),
            Options {
                trace: true,
                enhanced: extras,
                ..Options::default()
            },
        );
        assert_eq!(out.row(0).to_value()["acct"]["result"], 11);
        assert_eq!(out.row(1).to_value()["acct"]["result"], 33);
        let error = out.errors[2]
            .as_ref()
            .expect("division by zero")
            .to_string();
        assert!(
            error.contains("100 / $ > 0") && error.contains("fees"),
            "{error}"
        );
        // Each bit is one input predicate. Extras also observes b on
        // the unselected second rule, without changing the chosen rule.
        for (row, mask) in ["AwID", "AgID"].iter().enumerate() {
            let trace = rendered[row]
                .as_ref()
                .expect("trace")
                .as_v1()
                .expect("compact")
                .json();
            assert_eq!(trace.contains(*mask), extras, "{trace}");
        }
    }
}

#[test]
fn whitespace_predicates_pass_and_parse_faults_require_a_reached_rule() {
    use crate::compiled::input::Input;
    use crate::workspace::EvaluationError;
    use zen_expression::vm::VMError;
    use zen_expression::IsolateError;
    let artifact = policy(
        json!({"id":"fees","type":"decisionTable","props":{"data":{
            "hitPolicy":"first","inputs":[
                {"id":"a","name":"","field":"acct.seed"},
                {"id":"b","name":"","field":"acct.seed"}
            ],
            "outputs":[{"id":"o","name":"","field":"acct.fee"}],
            "rules":[
                {"_id":"first","a":"> 1","b":" \t ","o":"11"},
                {"_id":"later","a":"  ","b":"> > 1","o":"22"}
            ]
        }}}),
        json!({"type":"expression","id":"answer","props":{"data":{
            "key":"acct.result","value":"acct.fee"
        }}}),
    );
    let goals = vec![Arc::<str>::from("acct.result")];
    let plan = PolicyPlan::compile(&artifact, goals.clone().into());
    let columns = Columns::new(2).column("acct.seed", Column::new(Values::I64(&[2, 1])));
    let context = EvaluationContext::default();
    for enhanced in [false, true] {
        let (out, traces) = plan.tile(
            &artifact,
            &"main".into(),
            Input::native(&columns, &context),
            Options {
                trace: true,
                enhanced,
                ..Options::default()
            },
        );
        assert!(out.errors[0].is_none());
        assert_eq!(out.row(0).to_value()["acct"]["result"], 11);
        let trace = traces[0].as_ref().unwrap().as_v1().unwrap().json();
        // Both first-row predicates pass. Only the wildcard passes on
        // the second row, whose invalid predicate was diagnostic only.
        assert_eq!(trace.contains("AwE="), enhanced, "{trace}");
        let Some(crate::EvaluationError::Policy(EvaluationError::ExpressionFailed {
            expression,
            source:
                IsolateError::VMError {
                    source: VMError::OpcodeErr { opcode, .. },
                },
            partial_trace,
            ..
        })) = out.errors[1].as_deref()
        else {
            panic!("expected a reached parse fault: {:?}", out.errors[1]);
        };
        assert_eq!(expression.as_ref(), "> > 1");
        assert_eq!(opcode, "Parse");
        assert!(partial_trace.is_none());
    }
}

#[test]
fn enhanced_match_observes_later_date_tests_without_changing_the_selection() {
    use crate::workspace::EvaluateRequest;
    let artifact = policy(
        json!({"type":"expression","id":"start","props":{"data":{
            "key":"acct.start","value":"d('2019-12-31')"
        }}}),
        json!({"type":"match","id":"answer","props":{"data":{
            "key":"acct.result","arms":[
                {"id":"a","condition":"acct.start < d('2020-01-01')","value":"1"},
                {"id":"b","condition":"acct.start < d('2025-01-01')","value":"2"},
                {"id":"c","condition":"","value":"3"}
            ]
        }}}),
    );
    let request = EvaluateRequest {
        policy_path: "main".into(),
        input: json!({"acct":{"seed":1}}).into(),
        goals: vec!["acct.result".into()],
        trace: true,
    };
    let plan = PolicyPlan::compile(&artifact, request.goals.clone().into());
    for enhanced in [false, true] {
        let result = plan
            .requests(
                &artifact,
                std::slice::from_ref(&request),
                &EvaluationContext::default(),
                enhanced,
            )
            .pop()
            .unwrap()
            .unwrap();
        assert_eq!(result.output.to_value()["acct"]["result"], 1);
        let trace = result.trace.unwrap();
        let doc: Value = serde_json::from_str(trace.as_v1().unwrap().json()).unwrap();
        let expected = if enhanced {
            json!([true, true, true])
        } else {
            json!([true])
        };
        assert_eq!(doc["executions"][1]["arms"], expected);
    }
}

#[test]
fn enhanced_member_operands_see_prior_commits_through_a_filtered_list() {
    use crate::workspace::EvaluateRequest;
    let mut db = Db::new();
    let doc = json!({"blocks":[
        {"id":"account","type":"dataModel","props":{"data":{
            "name":"account","scope":"entity","properties":[
                {"id":"members","name":"members","type":"relationship","target":"member","array":true}
            ]
        }}},
        {"id":"member","type":"dataModel","props":{"data":{
            "name":"member","scope":"entity","properties":[
                {"id":"qty","name":"qty","type":"number"}
            ]
        }}},
        {"id":"filtered","type":"expression","props":{"data":{
            "key":"account.weighted","value":"filter(account.members, #.qty > 1)"
        }}},
        {"id":"fees","type":"decisionTable","props":{"data":{
            "hitPolicy":"first",
            "inputs":[{"id":"i","name":"","field":"sum(map(account.weighted, #.qty))"}],
            "outputs":[{"id":"o","name":"","field":"member.fee"}],
            "rules":[{"_id":"r","i":"> 0","o":"member.qty + 1"}]
        }}}
    ]});
    db.set_policy(
        "main".into(),
        Arc::new(serde_json::from_value(doc).unwrap()),
    );
    let artifact = EvalArtifact::new(&db, "main", db.eval_artifact("main"));
    let request = EvaluateRequest {
        policy_path: "main".into(),
        input: json!({"account":{"members":[{"qty":3},{"qty":7}]}}).into(),
        goals: vec!["member.fee".into()],
        trace: true,
    };
    let plan = PolicyPlan::compile(&artifact, request.goals.clone().into());
    let result = plan
        .requests(&artifact, &[request], &EvaluationContext::default(), true)
        .pop()
        .unwrap()
        .unwrap();
    let trace = result.trace.unwrap();
    let doc: Value = serde_json::from_str(trace.as_v1().unwrap().json()).unwrap();
    let snapshots = &doc["executions"][1]["perMember"];
    assert_eq!(
        snapshots[0]["operands"]["/account/weighted"],
        json!([{"qty":3},{"qty":7}])
    );
    assert_eq!(
        snapshots[1]["operands"]["/account/weighted"],
        json!([{"qty":3,"fee":4},{"qty":7}])
    );
    assert_eq!(
        result.output.to_value()["account"]["weighted"],
        json!([{"qty":3,"fee":4},{"qty":7,"fee":8}])
    );
}

#[test]
fn policy_table_outputs_see_commit_scope_even_after_an_import() {
    use crate::workspace::EvaluateRequest;
    for value in ["$ + 1", "($ ?? 0) + acct.base"] {
        let artifact = policy(
            json!({"type":"expression","id":"base","props":{"data":{
                "key":"acct.base","value":"acct.seed * 2"
            }}}),
            json!({"id":"answer","type":"decisionTable","props":{"data":{
                "hitPolicy":"first","inputs":[{"id":"i","name":"","field":"acct.seed"}],
                "outputs":[{"id":"o","name":"","field":"acct.result"}],
                "rules":[{"_id":"fee","i":"> 0","o":value}]
            }}}),
        );
        let goals = vec![Arc::<str>::from("acct.result")];
        let plan = PolicyPlan::compile(&artifact, goals.clone().into());
        let columns = Columns::new(2).column("acct.seed", Column::new(Values::I64(&[2, 7])));
        let (out, _) = plan.evaluate_columns(
            &artifact,
            &"main".into(),
            &columns,
            &EvaluationContext::default(),
            true,
        );
        for (row, seed) in [2, 7].into_iter().enumerate() {
            let request = EvaluateRequest {
                policy_path: "main".into(),
                goals: goals.clone(),
                trace: true,
                input: json!({"acct":{"seed":seed}}).into(),
            };
            match artifact.base().evaluate(&request, false, None) {
                Ok(expected) => {
                    assert!(out.errors[row].is_none(), "{:?}", out.errors[row]);
                    assert_eq!(
                        out.row(row).to_value(),
                        expected.output.to_value(),
                        "{value}"
                    );
                }
                Err(_) => assert!(out.errors[row].is_some(), "{value}"),
            }
        }
    }
}

#[test]
fn policy_cell_failures_follow_rule_order_and_survive_overwrites() {
    for duplicate in [false, true] {
        let other = if duplicate { "acct.a" } else { "acct.b" };
        // Division by zero yields null. The following comparison is
        // the fault, just as in the input predicate test.
        let rules = if duplicate {
            json!([{"_id":"first","i":">= 0","a":"11 / acct.seed > 0 ? 11 : 0","b":"99"}])
        } else {
            json!([
                {"_id":"first","i":">= 0","a":"","b":"11 / acct.seed > 0 ? 11 : 0"},
                {"_id":"later","i":">= 0","a":"22 / acct.seed > 0 ? 22 : 0","b":""}
            ])
        };
        let artifact = policy(
            json!({"id":"fees","type":"decisionTable","props":{"data":{
                "hitPolicy":"first","inputs":[{"id":"i","name":"","field":"acct.seed"}],
                "outputs":[
                    {"id":"a","name":"","field":"acct.a"},
                    {"id":"b","name":"","field":other}
                ],
                "rules":rules
            }}}),
            json!({"type":"expression","id":"answer","props":{"data":{
                "key":"acct.result","value":"acct.a"
            }}}),
        );
        let goals = vec![Arc::<str>::from("acct.result")];
        let plan = PolicyPlan::compile(&artifact, goals.clone().into());
        let columns = Columns::new(2).column("acct.seed", Column::new(Values::I64(&[0, 1])));
        for traced in [false, true] {
            let (out, _) = plan.evaluate_columns(
                &artifact,
                &"main".into(),
                &columns,
                &EvaluationContext::default(),
                traced,
            );
            let request = crate::workspace::EvaluateRequest {
                policy_path: "main".into(),
                goals: goals.clone(),
                trace: traced,
                input: json!({"acct":{"seed":0}}).into(),
            };
            let reference = artifact
                .base()
                .evaluate(&request, false, None)
                .err()
                .expect("the first rule must fail in V1")
                .to_string();
            assert!(reference.contains("11 / acct.seed"), "{reference}");
            let first = out.errors[0]
                .as_ref()
                .expect("the first rule must fail in V2")
                .to_string();
            assert!(first.contains("11 / acct.seed > 0 ? 11 : 0"), "{first}");
            assert!(out.errors[1].is_none(), "{:?}", out.errors[1]);
            assert_eq!(
                out.row(1).to_value()["acct"]["result"],
                if duplicate { 99 } else { 22 }
            );
        }
    }
}

#[test]
fn unary_table_locals_keep_their_original_environment() {
    use crate::workspace::EvaluateRequest;
    for cell in ["(limit = 2; $ > limit)", "value = $; value == 1"] {
        let artifact = policy(
            json!({"id":"fees","type":"decisionTable","props":{"data":{
                "hitPolicy":"first","inputs":[{"id":"i","name":"","field":"acct.seed"}],
                "outputs":[{"id":"o","name":"","field":"acct.fee"}],
                "rules":[{"_id":"some","i":cell,"o":"11"},{"_id":"rest","i":"","o":"0"}]
            }}}),
            json!({"type":"expression","id":"answer","props":{"data":{
                "key":"acct.result","value":"acct.fee"
            }}}),
        );
        let goals = vec![Arc::<str>::from("acct.result")];
        let plan = PolicyPlan::compile(&artifact, goals.clone().into());
        let seeds = [1, 2, 3];
        let columns =
            Columns::new(seeds.len()).column("acct.seed", Column::new(Values::I64(&seeds)));
        for trace in [false, true] {
            let (out, _) = plan.evaluate_columns(
                &artifact,
                &"main".into(),
                &columns,
                &EvaluationContext::default(),
                trace,
            );
            for (row, seed) in seeds.iter().enumerate() {
                let request = EvaluateRequest {
                    policy_path: "main".into(),
                    goals: goals.clone(),
                    trace,
                    input: json!({"acct":{"seed":seed}}).into(),
                };
                let reference = artifact
                    .base()
                    .evaluate(&request, false, None)
                    .expect("valid unary assignment");
                assert!(out.errors[row].is_none(), "{cell}: {:?}", out.errors[row]);
                assert_eq!(
                    out.row(row).to_value(),
                    reference.output.to_value(),
                    "{cell}"
                );
            }
        }
    }
}

#[test]
fn schema_free_expressions_use_native_columns() {
    let mut db = Db::new();
    let doc = json!({"blocks":[
        {"type":"expression","id":"double","props":{"data":{"key":"x","value":"seed * 2"}}},
        {"type":"expression","id":"answer","props":{"data":{"key":"result","value":"x + 1"}}}
    ]});
    db.set_policy(
        "main".into(),
        Arc::new(serde_json::from_value(doc).expect("policy")),
    );
    let artifact = EvalArtifact::new(&db, "main", db.eval_artifact("main"));
    let goals = vec![Arc::<str>::from("result")];
    let plan = PolicyPlan::compile(&artifact, goals.clone().into());
    assert!(!artifact.input_schema.rootless());
    let columns = Columns::new(3).column("seed", Column::new(Values::I64(&[3, -1, 0])));
    let (out, _) = plan.evaluate_columns(
        &artifact,
        &"main".into(),
        &columns,
        &EvaluationContext::default(),
        false,
    );
    assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
    for (row, expected) in [7, -1, 1].iter().enumerate() {
        assert_eq!(out.row(row).to_value()["result"], *expected);
    }
}

#[test]
fn private_locals_keep_single_and_vector_requests_isolated() {
    use crate::workspace::EvaluateRequest;
    let artifact = policy(
        json!({"id":"fees","type":"expression","props":{"data":{
            "key":"acct.fee","value":"work = acct.seed * 2; work"
        }}}),
        json!({"id":"answer","type":"expression","props":{"data":{
            "key":"acct.result","value":"work = acct.fee + 1; work"
        }}}),
    );
    let goals = vec![Arc::<str>::from("acct.result")];
    let plan = PolicyPlan::compile(&artifact, goals.clone().into());
    let context = EvaluationContext::default();
    let columns = Columns::new(2).column("acct.seed", Column::new(Values::I64(&[3, 5])));
    for trace in [false, true] {
        let (out, _) = plan.evaluate_columns(&artifact, &"main".into(), &columns, &context, trace);
        let requests = [3, 5].map(|seed| EvaluateRequest {
            policy_path: "main".into(),
            goals: goals.clone(),
            trace,
            input: json!({"acct":{"seed":seed}}).into(),
        });
        let batch = artifact.evaluate_batch(&requests, &context);
        for (row, request) in requests.iter().enumerate() {
            let before = request.input.to_value();
            let single = artifact
                .evaluate(request, &context)
                .expect("scalar receiver");
            let expected = single.output.to_value();
            assert_eq!(expected["acct"]["result"], [7, 11][row]);
            assert!(expected.get("work").is_none());
            assert_eq!(single.trace.is_some(), trace);
            assert_eq!(request.input.to_value(), before);
            assert_eq!(out.row(row).to_value(), expected);
            assert_eq!(
                batch[row].as_ref().expect("batch").output.to_value(),
                expected
            );
        }
    }
}

#[test]
fn standalone_member_match_commits_directly_or_retains_traced_indices() {
    use crate::compiled::shred::Shredder;
    use zen_expression::Variable;
    let mut db = Db::new();
    let doc = json!({"blocks":[
        {"id":"owner","type":"dataModel","props":{"data":{
            "name":"acct","scope":"entity","properties":[
                {"id":"items","name":"items","type":"relationship","target":"item","array":true}
            ]
        }}},
        {"id":"member","type":"dataModel","props":{"data":{
            "name":"item","scope":"entity","properties":[
                {"id":"code","name":"code","type":"string"}
            ]
        }}},
        {"id":"label","type":"match","props":{"data":{
            "key":"item.label","arms":[
                {"id":"a","condition":"item.code == 'a'","value":"'first'"},
                {"id":"b","condition":"item.code == 'b'","value":"'second'"},
                {"id":"c","condition":"item.code == 'value'","value":"20 / (len(item.code) - 5) > 0"},
                {"id":"d","condition":"10 / (len(item.code) - 4) > 0","value":"'long'"},
                {"id":"e","condition":"","value":"'other'"}
            ]
        }}},
        {"id":"total","type":"expression","props":{"data":{
            "key":"acct.total","value":"len(filter(acct.items, #.label != 'other'))"
        }}}
    ]});
    db.set_policy(
        "main".into(),
        Arc::new(serde_json::from_value(doc).expect("policy")),
    );
    let artifact = EvalArtifact::new(&db, "main", db.eval_artifact("main"));
    let goals = vec![Arc::<str>::from("acct.total")];
    let plan = PolicyPlan::compile(&artifact, goals.clone().into());
    let rows = [
        Variable::from(json!({"acct":{"items":[{"code":"b"},{"code":"a"},{"code":"c"}]}})),
        Variable::from(json!({"acct":{"items":[{"code":"c"}]}})),
        // Member zero's value fails, but member one's predicate runs
        // in the earlier selection phase and takes priority.
        Variable::from(json!({"acct":{"items":[{"code":"value"},{"code":"test"}]}})),
    ];
    let built = Shredder::rows(&rows);
    let columns = built.columns();
    for trace in [false, true] {
        inspect::record();
        let (out, traces) = plan.evaluate_columns(
            &artifact,
            &"main".into(),
            &columns,
            &EvaluationContext::default(),
            trace,
        );
        let code = inspect::instructions();
        let result = out.row(0).to_value();
        assert_eq!(result["acct"]["total"], 2, "{code:?}");
        assert_eq!(result["acct"]["items"][0]["label"], "second");
        assert_eq!(result["acct"]["items"][1]["label"], "first");
        assert_eq!(result["acct"]["items"][2]["label"], "other");
        assert_eq!(out.row(1).to_value()["acct"]["total"], 0);
        let error = out.errors[2].as_ref().expect("selection fault").to_string();
        assert!(error.contains("10 / (len(item.code) - 4) > 0"), "{error}");
        assert!(code.contains(&Issued::Choose));
        assert!(code.contains(&Issued::Commit));
        if trace {
            assert!(traces[0].is_some() && traces[1].is_some());
        }
    }
}

#[test]
fn local_assignments_are_visible_only_in_the_expression_environment() {
    let rule = |id: &str, key: &str, value: &str| json!({"type":"expression","id":id,"props":{"data":{"key":key,"value":value}}});
    for (source, observed) in [
        ("work = acct.fee + 1; work", false),
        ("acct.fee + work", true),
        ("work = work + acct.fee; work", true),
    ] {
        let artifact = policy(
            rule("fees", "acct.fee", "work = acct.seed * 2; work"),
            rule("answer", "acct.result", source),
        );
        let plan = PolicyPlan::compile(&artifact, vec!["acct.result".into()].into());
        // The driver validates free reads before running any writer.
        // Seed a distinct value to separate that required input from the
        // private local shadowing it during evaluation.
        for supplied in [false, true] {
            let mut columns =
                Columns::new(2).column("acct.seed", Column::new(Values::I64(&[2, 5])));
            if supplied {
                columns = columns.column("work", Column::new(Values::I64(&[77, 77])));
            }
            let (out, _) = plan.evaluate_columns(
                &artifact,
                &"main".into(),
                &columns,
                &EvaluationContext::default(),
                false,
            );
            for (index, seed) in [2, 5].into_iter().enumerate() {
                let mut input = json!({"acct":{"seed":seed}});
                if supplied {
                    input["work"] = json!(77);
                }
                let request = crate::workspace::EvaluateRequest {
                    policy_path: "main".into(),
                    goals: vec!["acct.result".into()],
                    trace: false,
                    input: input.into(),
                };
                let expected = artifact.base().evaluate(&request, false, None);
                assert_eq!(
                    out.errors[index].is_some(),
                    expected.is_err(),
                    "{source} {:?}",
                    out.errors[index]
                );
                if let Ok(reference) = expected {
                    let row = out.row(index).to_value();
                    assert_eq!(row, reference.output.to_value(), "{source}");
                    assert_eq!(
                        row["acct"]["result"],
                        if observed {
                            77 + 2 * seed
                        } else {
                            2 * seed + 1
                        },
                        "{source}"
                    );
                    assert_eq!(row.get("work").cloned(), supplied.then(|| json!(77)));
                } else {
                    assert!(!supplied && observed, "{source}");
                }
            }
        }
    }
}

#[test]
fn imported_root_alias_and_later_descendant_write_share_one_receiver() {
    use crate::workspace::EvaluateRequest;
    use zen_expression::Variable;
    let artifact = policy(
        json!({"id":"capture","type":"expression","props":{"data":{
            "key":"saved","value":"$root.account.address"
        }}}),
        json!({"id":"change","type":"expression","props":{"data":{
            "key":"account.address.n","value":"saved.n + 5"
        }}}),
    );
    let goals = vec![Arc::<str>::from("account.address.n")];
    let plan = PolicyPlan::compile(&artifact, goals.clone().into());
    let addresses: [Variable; 2] = [json!({"n":2}).into(), json!({"n":4}).into()];
    // The policy read plan can contain a literal qualified input. It
    // must never become the physical operand for the root expression.
    let columns = Columns::new(2)
        .column("acct.seed", Column::new(Values::I64(&[1, 2])))
        .column("account.address", Column::new(Values::Any(&addresses)))
        .column(
            "$root.account.address.n",
            Column::new(Values::I64(&[80, 90])),
        );
    let context = EvaluationContext::default();
    for trace in [false, true] {
        let request = |row| EvaluateRequest {
            policy_path: "main".into(),
            input: columns.row(row),
            goals: goals.clone(),
            trace,
        };
        let batch = artifact.evaluate_batch(&[request(0), request(1)], &context);
        let (out, _) = plan.evaluate_columns(&artifact, &"main".into(), &columns, &context, trace);
        for (row, n) in [7, 9].into_iter().enumerate() {
            let expected = artifact
                .base()
                .evaluate(&request(row), false, None)
                .unwrap()
                .output
                .to_value();
            assert_eq!(expected["saved"]["n"], n);
            assert_eq!(expected["account"]["address"]["n"], n);
            assert_eq!(
                artifact
                    .evaluate(&request(row), &context)
                    .unwrap()
                    .output
                    .to_value(),
                expected
            );
            assert_eq!(batch[row].as_ref().unwrap().output.to_value(), expected);
            assert!(out.errors[row].is_none(), "{:?}", out.errors[row]);
            assert_eq!(out.row(row).to_value(), expected);
            assert_eq!(addresses[row].to_value()["n"], n - 5);
        }
    }
}

#[test]
fn root_member_uses_the_current_line_across_native_lists() {
    use crate::workspace::EvaluateRequest;
    use zen_expression::lane::Dictionary;
    let mut db = Db::new();
    let doc = json!({"blocks":[
        {"id":"owner","type":"dataModel","props":{"data":{
            "name":"cart","scope":"entity","properties":[
                {"id":"lines","name":"lines","type":"relationship","target":"line","array":true}
            ]
        }}},
        {"id":"member","type":"dataModel","props":{"data":{
            "name":"line","scope":"entity","properties":[
                {"id":"n","name":"n","type":"number"}
            ]
        }}},
        {"id":"price","type":"expression","props":{"data":{
            "key":"line.price","value":"line.n + $root.line.n"
        }}}
    ]});
    db.set_policy(
        "main".into(),
        Arc::new(serde_json::from_value(doc).unwrap()),
    );
    let artifact = EvalArtifact::new(&db, "main", db.eval_artifact("main"));
    let goals = vec![Arc::<str>::from("line.price")];
    let plan = PolicyPlan::compile(&artifact, goals.clone().into());
    let fields = [("n", Column::new(Values::I64(&[7, 3, 4])))];
    let lines = Column::new(Values::Struct {
        fields: &fields,
        len: 3,
    });
    let columns = Columns::new(2)
        .column(
            "cart.lines",
            Column::new(Values::List {
                offsets: &[0, 2, 3],
                child: Dictionary::Column(&lines),
            }),
        )
        .column("$root.line.n", Column::new(Values::I64(&[100, 200])));
    let context = EvaluationContext::default();
    for trace in [false, true] {
        let request = |row| EvaluateRequest {
            policy_path: "main".into(),
            input: columns.row(row),
            goals: goals.clone(),
            trace,
        };
        let batch = artifact.evaluate_batch(&[request(0), request(1)], &context);
        let (out, _) = plan.evaluate_columns(&artifact, &"main".into(), &columns, &context, trace);
        for row in 0..2 {
            let expected = artifact
                .base()
                .evaluate(&request(row), false, None)
                .unwrap()
                .output
                .to_value();
            let members = expected["cart"]["lines"].as_array().unwrap();
            assert_eq!(members.len(), 2 - row);
            for member in members {
                assert_eq!(member["price"], member["n"].as_i64().unwrap() * 2);
            }
            assert_eq!(
                artifact
                    .evaluate(&request(row), &context)
                    .unwrap()
                    .output
                    .to_value(),
                expected
            );
            assert_eq!(batch[row].as_ref().unwrap().output.to_value(), expected);
            assert!(out.errors[row].is_none(), "{:?}", out.errors[row]);
            assert_eq!(out.row(row).to_value(), expected);
        }
    }
}

#[test]
fn injected_owner_reads_observe_already_demanded_writes() {
    use crate::workspace::EvaluateRequest;
    let mut db = Db::new();
    let doc = json!({"blocks":[
        {"id":"owner","type":"dataModel","props":{"data":{
            "name":"order","scope":"entity","properties":[
                {"id":"seed","name":"seed","type":"number"},
                {"id":"lines","name":"lines","type":"relationship","target":"line","array":true}
            ]
        }}},
        {"id":"member","type":"dataModel","props":{"data":{
            "name":"line","scope":"entity","properties":[
                {"id":"quantity","name":"quantity","type":"number"},
                {"id":"orderly","name":"orderly","type":"number"}
            ]
        }}},
        {"id":"discount","type":"expression","props":{"data":{
            "key":"order.discount","value":"{rate: order.seed * 2}"
        }}},
        {"id":"amount","type":"expression","props":{"data":{
            "key":"line.amount","value":"line.quantity * line.order.discount.rate + line.orderly"
        }}}
    ]});
    db.set_policy(
        "main".into(),
        Arc::new(serde_json::from_value(doc).unwrap()),
    );
    let artifact = EvalArtifact::new(&db, "main", db.eval_artifact("main"));
    // Reading an injected owner observes writes already committed to it.
    // It does not introduce a new demand for an otherwise unrelated goal.
    for goals in [
        vec!["order.discount", "line.amount"],
        vec!["line.amount", "order.discount"],
        vec!["line.amount"],
    ] {
        let request = || EvaluateRequest {
            policy_path: "main".into(),
            input: json!({"order":{"seed":3,"lines":[{"quantity":5,"orderly":1}]}}).into(),
            goals: goals.iter().copied().map(Arc::from).collect(),
            trace: true,
        };
        let expected = artifact.base().evaluate(&request(), false, None);
        let actual = artifact.evaluate(&request(), &EvaluationContext::default());
        if goals[0] == "order.discount" {
            let row = actual.unwrap().output.to_value();
            assert_eq!(row, expected.unwrap().output.to_value());
            assert_eq!(row["order"]["lines"][0]["amount"], 31);
            assert!(row["order"]["lines"][0].get("order").is_none());
        } else {
            let reference = expected.err().expect("owner has no discount").to_string();
            let error = actual.err().expect("read before owner write").to_string();
            assert!(
                reference.contains("line.order.discount.rate"),
                "{reference}"
            );
            assert!(error.contains("line.order.discount.rate"), "{error}");
        }
    }
}

#[test]
fn null_members_can_fault_in_rows_and_native_struct_lists() {
    use crate::workspace::EvaluateRequest;
    use inspect::ColumnEvent::Domain as Movement;
    use zen_expression::lane::Dictionary;
    let mut db = Db::new();
    let doc = json!({"blocks":[
        {"id":"owner","type":"dataModel","props":{"data":{
            "name":"cart","scope":"entity","properties":[
                {"id":"lines","name":"lines","type":"relationship","target":"line","array":true,"optional":true}
            ]
        }}},
        {"id":"member","type":"dataModel","props":{"data":{
            "name":"line","scope":"entity","properties":[
                {"id":"n","name":"n","type":"number","optional":true}
            ]
        }}},
        {"id":"price","type":"expression","props":{"data":{
            "key":"line.price","value":"line.n * 2"
        }}}
    ]});
    db.set_policy(
        "main".into(),
        Arc::new(serde_json::from_value(doc).unwrap()),
    );
    let artifact = EvalArtifact::new(&db, "main", db.eval_artifact("main"));
    let goals = vec![Arc::<str>::from("line.price")];
    let plan = PolicyPlan::compile(&artifact, goals.clone().into());
    let fields = [("n", Column::new(Values::I64(&[7, 3, 4])))];
    let lines = Column::with_validity(
        Values::Struct {
            fields: &fields,
            len: 3,
        },
        &[0b110],
        0,
    );
    let columns = Columns::new(2).column(
        "cart.lines",
        Column::new(Values::List {
            offsets: &[0, 2, 3],
            child: Dictionary::Column(&lines),
        }),
    );
    let context = EvaluationContext::default();
    for trace in [false, true] {
        let requests = [json!([null,{"n":3}]), json!([{"n":4}])].map(|items| EvaluateRequest {
            policy_path: "main".into(),
            input: json!({"cart":{"lines":items}}).into(),
            goals: goals.clone(),
            trace,
        });
        let baseline = EvaluateRequest {
            input: requests[0].input.deep_clone(),
            ..requests[0].clone()
        };
        let expected = artifact.base().evaluate(&baseline, false, None);
        let single = artifact.evaluate(&requests[0], &context);
        let batch = artifact.evaluate_batch(&requests, &context);
        inspect::record_columns();
        let (out, _) = plan.evaluate_columns(&artifact, &"main".into(), &columns, &context, trace);
        let events = inspect::columns();
        // Only the parent containing a null member needs a receiver.
        assert!(
            events.contains(&Movement("list field issue", 1)),
            "{events:?}"
        );
        assert!(
            events.contains(&Movement("list receiver issue", 2)),
            "{events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Movement("list parent view", _)))
                .count(),
            2
        );
        assert!(!events
            .iter()
            .any(|e| matches!(e, Movement("list parent streams", _))));
        for error in [
            expected.err().expect("driver").to_string(),
            single.err().expect("single").to_string(),
            batch[0].as_ref().err().expect("batch").to_string(),
            out.errors[0].as_ref().expect("native").to_string(),
        ] {
            assert!(error.contains("line.n * 2"), "{error}");
        }
        let good = batch[1].as_ref().expect("valid sibling").output.to_value();
        assert_eq!(good["cart"]["lines"][0]["price"], 8);
        assert!(out.errors[1].is_none());
        assert_eq!(out.row(1).to_value(), good);
    }
}

#[test]
fn mixed_root_columns_retain_hydrated_references() {
    use crate::workspace::EvaluateRequest;
    let mut db = Db::new();
    let doc = include_str!("../../../tests/data/policy/fixtures/reference_iteration.json");
    db.set_policy("main".into(), Arc::new(serde_json::from_str(doc).unwrap()));
    let artifact = EvalArtifact::new(&db, "main", db.eval_artifact("main"));
    let valid = json!({
        "customer":{"name":"Alice","companies":["c1","c2"]},
        "company":[{"id":"c1","revenue":300000},{"id":"c2","revenue":50000}]
    });
    for trace in [false, true] {
        let requests =
            [valid.clone(), json!({"customer":7,"company":[]})].map(|input| EvaluateRequest {
                policy_path: "main".into(),
                goals: Vec::new(),
                trace,
                input: input.into(),
            });
        let batch = artifact.evaluate_batch(&requests, &EvaluationContext::default());
        let result = batch[0]
            .as_ref()
            .expect("hydrated customer")
            .output
            .to_value();
        assert_eq!(result["customer"]["totalRevenue"], 350000);
        assert_eq!(result["customer"]["companies"], result["company"]);
        assert_eq!(result["company"][0]["riskLevel"], "low");
        assert!(batch[1].is_err());
        assert_eq!(requests[0].input.to_value(), valid);
    }
}

#[test]
fn wide_groups_preserve_ancestor_and_unreadable_write_barriers() {
    use crate::compiled::leaf::Leaf;
    use crate::compiled::runtime::Data;
    let mut data = Data::empty(1);
    for i in 0..48 {
        data.write(
            format!("client.f{i}.score").into(),
            Leaf::Any(vec![json!(i).into()].into()),
        );
        if i == 3 {
            data.write("client.f3".into(), Leaf::nulls(1));
            data.write(
                "client.f3.score".into(),
                Leaf::Any(vec![json!(5).into()].into()),
            );
        }
        if i >= 3 {
            assert!(data.materialize_field("client.f3").null(0));
            assert!(data.materialize_field("client.f3.score").null(0));
            assert_eq!(
                data.materialize_field("client.f1.score")
                    .materialize(0)
                    .to_value(),
                1
            );
            assert!(!data.materialize_field("client.f1.scores").present_at(0));
        }
    }
}

#[test]
fn wide_sheet_resolves_the_latest_live_relative() {
    use crate::compiled::leaf::Leaf;
    use crate::compiled::runtime::Data;
    use zen_expression::Variable;
    let mut data = Data::empty(1);
    for i in 0..64 {
        data.write(format!("p{i}").into(), Leaf::nulls(1));
    }
    let expected = Variable::empty_object();
    for (index, key) in ["a.b", "a.c.d", "a", "a-b", "a.bc", "a.b", "a.b", "é.x"]
        .iter()
        .enumerate()
    {
        let value = if *key == "a" { json!({}) } else { json!(index) };
        expected.dot_insert(key, value.clone().into());
        data.write((*key).into(), Leaf::Any(vec![value.into()].into()));
        for query in ["a", "a.b", "a.b.c", "a.c", "a.c.d", "é", "absent"] {
            let got = data.materialize_field(query);
            let wanted = expected.dot(query);
            assert_eq!(got.present_at(0), wanted.is_some(), "{query} after {key}");
            if let Some(wanted) = wanted {
                assert_eq!(got.materialize(0), wanted, "{query} after {key}");
            }
        }
    }
}

#[test]
fn sparse_repeated_writes_follow_a_row_model() {
    use crate::compiled::leaf::Leaf;
    use crate::compiled::runtime::Data;
    use zen_expression::Variable;
    for rows in [63, 64, 65, 1024] {
        let mut data = Data::empty(rows);
        let mut expected = vec![None; rows];
        for (positions, values) in [
            (vec![0, 4, rows - 1], vec![1, 2, 3]),
            (vec![4, 7], vec![0, 5]),
            (vec![7, rows - 1], vec![6, 0]),
        ] {
            let cells: Vec<_> = values
                .into_iter()
                .map(|value| {
                    if value == 0 {
                        Variable::Null
                    } else {
                        json!(value).into()
                    }
                })
                .collect();
            for (&i, v) in positions.iter().zip(&cells) {
                expected[i] = Some(v.shallow_clone());
            }
            data.scatter(
                &positions.into(),
                Data::one("score".into(), Leaf::Any(cells.into())),
            );
        }
        let score = data.materialize_field("score");
        for (i, want) in expected.iter().enumerate() {
            assert_eq!(score.present_at(i), want.is_some());
            if let Some(value) = want {
                assert_eq!(&score.materialize(i), value);
            }
        }
    }
}

mod dialects {
    use super::*;
    use crate::workspace::EvaluateRequest;

    fn documents(docs: &[(&str, Value)]) -> EvalArtifact {
        let mut db = Db::new();
        for (key, doc) in docs {
            db.set_policy(
                (*key).into(),
                Arc::new(serde_json::from_value(doc.clone()).unwrap()),
            );
        }
        EvalArtifact::new(&db, "main", db.eval_artifact("main"))
    }

    fn compare(
        artifact: &EvalArtifact,
        goals: &[&str],
        inputs: &[Value],
        columns: &Columns<'_>,
    ) -> Vec<Value> {
        let goals: Vec<Arc<str>> = goals.iter().copied().map(Arc::from).collect();
        let plan = PolicyPlan::compile(artifact, goals.clone().into());
        let context = EvaluationContext::default();
        let requests = |trace| {
            inputs
                .iter()
                .map(|input| EvaluateRequest {
                    policy_path: "main".into(),
                    input: input.clone().into(),
                    goals: goals.clone(),
                    trace,
                })
                .collect::<Vec<_>>()
        };
        let expected: Vec<_> = requests(false)
            .iter()
            .map(|req| {
                artifact
                    .base()
                    .evaluate(req, false, None)
                    .unwrap()
                    .output
                    .to_value()
            })
            .collect();
        for trace in [false, true] {
            let batch = requests(trace);
            let results = artifact.evaluate_batch(&batch, &context);
            let (out, _) =
                plan.evaluate_columns(artifact, &"main".into(), columns, &context, trace);
            for (i, req) in batch.iter().enumerate() {
                let single = artifact.evaluate(req, &context).unwrap();
                assert_eq!(single.output.to_value(), expected[i]);
                assert_eq!(results[i].as_ref().unwrap().output.to_value(), expected[i]);
                assert!(out.errors[i].is_none(), "{:?}", out.errors[i]);
                assert_eq!(out.row(i).to_value(), expected[i]);
                assert_eq!(req.input.to_value(), inputs[i]);
            }
        }
        expected
    }

    #[test]
    fn assignments_are_local_to_one_predicate_within_the_same_rule() {
        let blocks = [
            json!({"id":"answer","type":"match","props":{"data":{
                "key":"acct.result","arms":[
                    {"id":"a","condition":"(acct = {seed: 100}; acct.seed > 500)","value":"1"},
                    {"id":"b","condition":"acct.seed > 50","value":"2"},
                    {"id":"c","condition":"","value":"-1"}
                ]
            }}}),
            json!({"id":"answer","type":"decisionTable","props":{"data":{
                "hitPolicy":"first","inputs":[
                    {"id":"a","name":"","field":""},{"id":"b","name":"","field":""}
                ],
                "outputs":[{"id":"o","name":"","field":"acct.result"}],
                "rules":[
                    {"_id":"some","a":"(acct = {seed: 100}; true)","b":"acct.seed > 50","o":"2"},
                    {"_id":"rest","a":"","b":"","o":"-1"}
                ]
            }}}),
        ];
        let inputs = [1, 60].map(|seed| json!({"acct":{"seed":seed}}));
        let columns = Columns::new(2).column("acct.seed", Column::new(Values::I64(&[1, 60])));
        for block in blocks {
            let artifact = policy(
                json!({"id":"unused","type":"expression","props":{"data":{
                    "key":"acct.other","value":"0"
                }}}),
                block,
            );
            let rows = compare(&artifact, &["acct.result"], &inputs, &columns);
            assert_eq!(rows[0]["acct"]["result"], -1);
            assert_eq!(rows[1]["acct"]["result"], 2);
        }
    }

    #[test]
    fn duplicate_match_id_uses_the_first_value_and_its_dependencies() {
        let artifact = policy(
            json!({"id":"fee","type":"expression","props":{"data":{
                "key":"acct.fee","value":"acct.seed * 2"
            }}}),
            json!({"id":"answer","type":"match","props":{"data":{
                "key":"acct.result","arms":[
                    {"id":"a","condition":"acct.seed > 5","value":"acct.fee"},
                    {"id":"a","condition":"acct.seed > 0","value":"-1"},
                    {"id":"b","condition":"","value":"0"}
                ]
            }}}),
        );
        let inputs = [3, 9, 0].map(|seed| json!({"acct":{"seed":seed}}));
        let columns = Columns::new(3).column("acct.seed", Column::new(Values::I64(&[3, 9, 0])));
        let rows = compare(&artifact, &["acct.result"], &inputs, &columns);
        assert_eq!(rows[0]["acct"]["result"], 6);
        assert_eq!(rows[1]["acct"]["result"], 18);
        assert_eq!(rows[2]["acct"]["result"], 0);
    }

    #[test]
    fn demanding_the_remaining_global_members_preserves_earlier_collect_results() {
        let doc = json!({"blocks":[
            {"id":"settings","type":"dataModel","props":{"data":{
                "name":"settings","scope":"global","properties":[
                    {"id":"caps","name":"caps","type":"relationship","target":"cap","array":true}
                ]
            }}},
            {"id":"cap","type":"dataModel","props":{"data":{
                "name":"cap","scope":"entity","properties":[{"id":"n","name":"n","type":"number"}]
            }}},
            {"id":"plan","type":"dataModel","props":{"data":{
                "name":"plan","scope":"entity","properties":[
                    {"id":"limit","name":"limit","type":"number","optional":true}
                ]
            }}},
            {"id":"probe","type":"dataModel","props":{"data":{
                "name":"probe","scope":"entity","properties":[
                    {"id":"use","name":"use","type":"boolean"},{"id":"limit","name":"limit","type":"number"}
                ]
            }}},
            {"id":"readout","type":"decisionTable","props":{"data":{
                "hitPolicy":"collect",
                "inputs":[{"id":"u","name":"","field":"probe.use"},{"id":"l","name":"","field":"probe.limit"}],
                "outputs":[{"id":"r","name":"","field":"probe.result"}],
                "rules":[{"_id":"used","u":"true","l":"","r":"plan.total"},
                         {"_id":"positive","u":"","l":"> 0","r":"plan.total"}]
            }}},
            {"id":"limit","type":"expression","props":{"data":{"key":"limit","value":"plan.limit ?? 85"}}},
            {"id":"assign","type":"decisionTable","props":{"data":{
                "hitPolicy":"first",
                "inputs":[{"id":"n","name":"","field":"cap.n"},{"id":"c","name":"","field":""}],
                "outputs":[{"id":"m","name":"","field":"cap.mark[]"},{"id":"r","name":"","field":"cap.rate"}],
                "rules":[{"_id":"big","n":"> 0","c":"cap.n >= limit","m":"'big'","r":"cap.n * 2"},
                         {"_id":"all","n":"","c":"","m":"'all'","r":"cap.n"}]
            }}},
            {"id":"total","type":"expression","props":{"data":{
                "key":"plan.total","value":"sum(map(caps, #.rate))"
            }}}
        ]});
        let artifact = documents(&[("main", doc)]);
        let inputs = [
            json!({"plan":{"limit":85},"caps":[{"n":0}],"probe":{"use":false,"limit":2}}),
            json!({"plan":{"limit":23},"caps":[],"probe":{"use":false,"limit":0}}),
            json!({"plan":{"limit":85},"caps":[{"n":85},{"n":86}],"probe":{"use":false,"limit":-1}}),
        ];
        let originals = inputs.clone().map(zen_expression::Variable::from);
        let fields = crate::compiled::input::policy(&originals);
        let rows = compare(
            &artifact,
            &["probe.result", "plan.total"],
            &inputs,
            &fields.columns(),
        );
        assert_eq!(rows[0]["probe"]["result"], json!([0]));
        assert_eq!(rows[0]["plan"]["total"], 0);
        assert_eq!(rows[1]["plan"]["total"], 0);
        assert_eq!(rows[2]["plan"]["total"], 342);
        for (item, rate) in [170, 172].into_iter().enumerate() {
            assert_eq!(rows[2]["caps"][item]["rate"], rate);
            assert_eq!(rows[2]["caps"][item]["mark"], json!(["big", "all"]));
        }
        for row in &rows[1..] {
            assert_eq!(row["probe"]["result"], json!([]));
        }
    }

    #[test]
    fn scalar_and_collection_sharing_a_cell_both_commit_every_hit() {
        let artifact = policy(
            json!({"id":"fees","type":"decisionTable","props":{"data":{
                "hitPolicy":"first","inputs":[{"id":"i","name":"","field":"acct.seed"}],
                "outputs":[
                    {"id":"o","name":"","field":"acct.a"},
                    {"id":"o","name":"","field":"acct.b[]"}
                ],
                "rules":[
                    {"_id":"one","i":"> 3","o":"'big'"},
                    {"_id":"two","i":"> 0","o":"'pos'"},
                    {"_id":"three","i":"","o":"'any'"}
                ]
            }}}),
            json!({"id":"answer","type":"expression","props":{"data":{
                "key":"acct.result","value":"acct.a"
            }}}),
        );
        let inputs = [4, 0].map(|seed| json!({"acct":{"seed":seed}}));
        let columns = Columns::new(2).column("acct.seed", Column::new(Values::I64(&[4, 0])));
        let rows = compare(&artifact, &["acct.result"], &inputs, &columns);
        assert_eq!(rows[0]["acct"]["a"], "any");
        assert_eq!(rows[0]["acct"]["b"], json!(["big", "pos", "any"]));
        assert_eq!(rows[1]["acct"]["b"], json!(["any"]));
    }

    #[test]
    fn static_imports_share_a_member_interval_with_local_matches() {
        use crate::compiled::input::Input;
        use inspect::ColumnEvent::*;
        use zen_expression::Variable;
        let lib = json!({"blocks":[
            {"id":"cart","type":"dataModel","props":{"data":{
                "name":"cart","scope":"entity","properties":[
                    {"id":"items","name":"items","type":"relationship","target":"item","array":true}
                ]
            }}},
            {"id":"item","type":"dataModel","props":{"data":{
                "name":"item","scope":"entity","properties":[
                    {"id":"n","name":"n","type":"number"}
                ]
            }}},
            {"id":"copy","type":"expression","props":{"data":{"key":"item.x","value":"item.n"}}}
        ]});
        let middle = json!({"imports":["lib"],"blocks":[
            {"id":"rate","type":"match","props":{"data":{
                "key":"item.rate","arms":[
                    {"id":"large","condition":"item.x > 10","value":"item.x * 2"},
                    {"id":"positive","condition":"item.x > 0","value":"item.x + 1"},
                    {"id":"other","condition":"","value":"0"}
                ]
            }}}
        ]});
        let main = json!({"imports":["middle"],"blocks":[
            {"id":"amount","type":"match","props":{"data":{
                "key":"item.amount","arms":[
                    {"id":"rated","condition":"item.rate > 0","value":"item.rate + 2"},
                    {"id":"other","condition":"","value":"-1"}
                ]
            }}}
        ]});
        let artifact = documents(&[("lib", lib), ("middle", middle), ("main", main)]);
        let input = [
            json!({"cart":{"items":[{"n":1}]}}),
            json!({"cart":{"items":[{"n":11},{"n":2},{"n":-1}]}}),
        ];
        let lists = input
            .each_ref()
            .map(|v| Variable::from(v["cart"]["items"].clone()));
        let columns = Columns::new(2).column("cart.items", Column::new(Values::Any(&lists)));
        let want = compare(&artifact, &["item.amount"], &input, &columns);
        let context = EvaluationContext::default();
        let plan = PolicyPlan::compile(&artifact, vec!["item.amount".into()].into());
        for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
            let evaluate = || {
                plan.tile(
                    &artifact,
                    &"main".into(),
                    Input::native(&columns, &context),
                    Options {
                        trace,
                        enhanced,
                        ..Default::default()
                    },
                )
            };
            inspect::record_columns();
            let (output, traces) = evaluate();
            let log = inspect::columns();
            assert!(!log.iter().any(|e| matches!(e, Visit { .. })), "{log:?}");
            assert_eq!(
                log.iter()
                    .filter(|e| matches!(e, Domain("member interval items", 4)))
                    .count(),
                1,
                "{log:?}"
            );
            assert_eq!(
                log.iter()
                    .filter(|e| matches!(e, Domain("list record output", 4)))
                    .count(),
                1
            );
            assert_eq!(
                log.iter()
                    .filter(|e| matches!(e, Domain("register choice rows", 4)))
                    .count(),
                2
            );
            let (_, controls) = crate::compiled::controls::Controls {
                separate_blocks: true,
                ..Default::default()
            }
            .run(evaluate);
            for row in 0..2 {
                assert_eq!(output.row(row).to_value(), want[row]);
                if trace {
                    let trace = traces[row].as_ref().unwrap().as_v1().unwrap().to_value();
                    let control = controls[row].as_ref().unwrap().as_v1().unwrap().to_value();
                    assert_eq!(trace["executions"], control["executions"]);
                }
            }
        }
    }

    #[test]
    fn imported_member_writers_keep_records_through_match_table_and_list_reads() {
        use inspect::ColumnEvent::Domain;
        use zen_expression::Variable;
        let lib = json!({"blocks":[
            {"id":"cart","type":"dataModel","props":{"data":{
                "name":"cart","scope":"entity","properties":[
                    {"id":"items","name":"items","type":"relationship","target":"item","array":true},
                    {"id":"limit","name":"limit","type":"number"}
                ]
            }}},
            {"id":"item","type":"dataModel","props":{"data":{
                "name":"item","scope":"entity","properties":[
                    {"id":"qty","name":"qty","type":"number"}
                ]
            }}},
            {"id":"large","type":"match","props":{"data":{
                "key":"item.large","arms":[
                    {"id":"yes","condition":"item.qty > cart.limit","value":"true"},
                    {"id":"no","condition":"","value":"false"}
                ]
            }}},
            {"id":"price","type":"decisionTable","props":{"data":{
                "hitPolicy":"first","inputs":[{"id":"i","name":"","field":"item.qty"}],
                "outputs":[{"id":"o","name":"","field":"item.price"}],
                "rules":[{"_id":"bulk","i":"> 2","o":"5"},{"_id":"unit","i":"","o":"8"}]
            }}},
            {"id":"amount","type":"expression","props":{"data":{
                "key":"item.amount","value":"item.price * item.qty"
            }}}
        ]});
        let main = json!({"imports":["lib"],"blocks":[
            {"id":"total","type":"expression","props":{"data":{
                "key":"cart.total","value":"sum(map(cart.items, #.amount))"
            }}},
            {"id":"selected","type":"expression","props":{"data":{
                "key":"cart.selected","value":"map(filter(cart.items, #.large), #.qty)"
            }}},
            {"id":"last","type":"expression","props":{"data":{
                "key":"cart.last","value":"cart.items[len(cart.items) - 1].amount ?? -1"
            }}}
        ]});
        let artifact = documents(&[("lib", lib), ("main", main)]);
        let input = [
            json!({"cart":{"items":[{"qty":1},{"qty":4}],"limit":1}}),
            json!({"cart":{"items":[{"qty":3}],"limit":7}}),
        ];
        let values = input
            .each_ref()
            .map(|v| Variable::from(v["cart"]["items"].clone()));
        let columns = Columns::new(2)
            .column("cart.items", Column::new(Values::Any(&values)))
            .column("cart.limit", Column::new(Values::I64(&[1, 7])));
        let goals = [
            "item.large",
            "item.price",
            "item.amount",
            "cart.total",
            "cart.selected",
            "cart.last",
        ];
        let expected = compare(&artifact, &goals, &input, &columns);
        assert_eq!(expected[0]["cart"]["total"], 28);
        assert_eq!(expected[0]["cart"]["selected"], json!([4]));
        assert_eq!(expected[1]["cart"]["last"], 15);
        let goals: Vec<_> = goals.into_iter().map(Arc::<str>::from).collect();
        let plan = PolicyPlan::compile(&artifact, goals.clone().into());
        for trace in [false, true] {
            inspect::record_columns();
            let (out, _) = plan.evaluate_columns(
                &artifact,
                &"main".into(),
                &columns,
                &EvaluationContext::default(),
                trace,
            );
            let log = inspect::columns();
            assert!(out.errors.iter().all(Option::is_none));
            assert_eq!(
                log.iter()
                    .filter(|e| **e == Domain("list field issue", 3))
                    .count(),
                3,
                "{log:?}"
            );
            assert_eq!(
                log.iter()
                    .filter(|e| **e == Domain("list dynamic fields", 3))
                    .count(),
                1,
                "{log:?}"
            );
            assert!(
                !log.iter().any(|e| matches!(
                    e,
                    Domain(
                        "private receiver" | "list item handles" | "list receiver issue",
                        _
                    )
                )),
                "{log:?}"
            );
            let (_, items) = out
                .columns
                .iter()
                .find(|(k, _)| k.as_ref() == "cart.items")
                .unwrap();
            let records = items.records().expect("retained member columns");
            assert_eq!(records.offsets, &[0, 2, 3]);
            for key in ["qty", "large", "price", "amount"] {
                assert!(records.fields.iter().any(|(field, _, _)| *field == key));
            }
        }
    }

    #[test]
    fn a_member_can_write_through_its_owner_without_publishing_the_binding() {
        let doc = json!({"blocks":[
            {"id":"owner","type":"dataModel","props":{"data":{
                "name":"customer","scope":"entity","properties":[
                    {"id":"companies","name":"companies","type":"relationship","target":"company","array":true}
                ]
            }}},
            {"id":"member","type":"dataModel","props":{"data":{
                "name":"company","scope":"entity","properties":[
                    {"id":"rev","name":"rev","type":"number"}
                ]
            }}},
            {"id":"set","type":"expression","props":{"data":{
                "key":"company.customer.y","value":"company.rev"
            }}},
            {"id":"label","type":"match","props":{"data":{
                "key":"company.m","arms":[
                    {"id":"a","condition":"company.rev > 5","value":"'big'"},
                    {"id":"a","condition":"company.rev > 0","value":"'pos'"},
                    {"id":"b","condition":"","value":"'neg'"}
                ]
            }}}
        ]});
        let artifact = documents(&[("main", doc)]);
        let companies = json!([{"rev":3},{"rev":9},{"rev":-2}]);
        let inputs = [json!({"customer":{"companies":companies}})];
        let values = [companies.into()];
        let columns =
            Columns::new(1).column("customer.companies", Column::new(Values::Any(&values)));
        let rows = compare(
            &artifact,
            &["company.customer.y", "company.m"],
            &inputs,
            &columns,
        );
        assert_eq!(rows[0]["customer"]["y"], -2);
        assert_eq!(
            rows[0]["customer"]["companies"],
            json!([{"rev":3,"m":"big"},{"rev":9,"m":"big"},{"rev":-2,"m":"neg"}])
        );
    }

    #[test]
    fn imported_member_writer_skips_a_scalar_and_keeps_the_original_value() {
        let customer = |property: Value| {
            json!({
                "id":"model:customer","type":"dataModel","props":{"data":{
                    "name":"customer","scope":"entity","properties":[
                        {"id":"n","name":"n","type":"number","optional":true},property
                    ]
                }}
            })
        };
        let scalar = customer(json!({"id":"p","name":"p","type":"number","optional":true}));
        let nested = customer(
            json!({"id":"p","name":"p","type":"relationship","target":"prof","optional":true}),
        );
        let artifact = documents(&[
            ("alib", json!({"blocks":[scalar]})),
            (
                "blib",
                json!({"blocks":[nested,
                    {"id":"prof","type":"dataModel","props":{"data":{
                        "name":"prof","scope":"entity","properties":[
                            {"id":"a","name":"a","type":"number","optional":true}
                        ]
                    }}},
                    {"id":"profile","type":"expression","props":{"data":{
                        "key":"prof.k","value":"(prof.a ?? 0) + 1"
                    }}}
                ]}),
            ),
            (
                "main",
                json!({"imports":["alib","blib"],"blocks":[
                    {"id":"result","type":"expression","props":{"data":{
                        "key":"customer.r","value":"customer.n + 1"
                    }}}
                ]}),
            ),
        ]);
        let inputs = [json!({"customer":{"n":1,"p":3}})];
        let columns = Columns::new(1)
            .column("customer.n", Column::new(Values::I64(&[1])))
            .column("customer.p", Column::new(Values::I64(&[3])));
        let rows = compare(&artifact, &["prof.k", "customer.r"], &inputs, &columns);
        assert_eq!(rows[0], json!({"customer":{"n":1,"p":3,"r":2}}));
    }

    #[test]
    fn trailing_empty_flat_column_is_a_member_key() {
        let doc = json!({"blocks":[
            {"id":"owner","type":"dataModel","props":{"data":{
                "name":"customer","scope":"entity","properties":[
                    {"id":"prof","name":"prof","type":"relationship","target":"prof","optional":true}
                ]
            }}},
            {"id":"member","type":"dataModel","props":{"data":{
                "name":"prof","scope":"entity","properties":[
                    {"id":"p","name":"p","type":"number","optional":true}
                ]
            }}},
            {"id":"lookup","type":"expression","props":{"data":{
                "key":"prof.k","value":"string(prof[''])"
            }}}
        ]});
        let artifact = documents(&[("main", doc)]);
        let inputs = [json!({"customer":{"":7,"prof":{"":4,"p":1}}})];
        let columns = Columns::new(1)
            .column("customer.", Column::new(Values::I64(&[7])))
            .column("customer.prof.", Column::new(Values::I64(&[4])))
            .column("customer.prof.p", Column::new(Values::I64(&[1])));
        let rows = compare(&artifact, &["prof.k"], &inputs, &columns);
        assert_eq!(rows[0]["customer"]["prof"]["k"], "4");
    }
}

#[test]
fn conditional_imports_commit_only_their_fields_for_their_first_visits() {
    use crate::compiled::runtime::Id;
    use inspect::ColumnEvent::*;
    let artifact = policy(
        json!({"id":"fees","type":"expression","props":{"data":{
            "key":"acct.fee","value":"acct.seed * 2"
        }}}),
        json!({"id":"answer","type":"match","props":{"data":{
            "key":"acct.result","arms":[
                {"id":"positive","condition":"acct.seed > 0","value":"acct.fee + 1"},
                {"id":"none","condition":"","value":"0"}
            ]
        }}}),
    );
    let keys: Vec<_> = (0..100).map(|i| format!("acct.extra{i}")).collect();
    let mut columns = Columns::new(4).column("acct.seed", Column::new(Values::I64(&[-1, 2, 0, 3])));
    for key in &keys {
        columns = columns.column(key, Column::new(Values::I64(&[9, 8, 7, 6])));
    }
    for also_goal in [false, true] {
        let mut goals = vec![Arc::<str>::from("acct.result")];
        if also_goal {
            goals.push("acct.fee".into());
        }
        let plan = PolicyPlan::compile(&artifact, goals.clone().into());
        for trace in [false, true, false] {
            inspect::record_columns();
            let (out, traces) = plan.evaluate_columns(
                &artifact,
                &"main".into(),
                &columns,
                &EvaluationContext::default(),
                trace,
            );
            let log = inspect::columns();
            let visits: Vec<_> = log
                .iter()
                .filter_map(|event| match event {
                    Visit { target, rows } => Some((*target, rows.clone())),
                    _ => None,
                })
                .collect();
            assert_eq!(visits.len(), if also_goal { 2 } else { 1 }, "{log:?}");
            // The library writer sorts first. Function zero is the root
            // and its one demanded import occupies function one.
            assert_eq!(visits[0], (Id(1), vec![1, 3]));
            if also_goal {
                assert_eq!(visits[1], (visits[0].0, vec![0, 2]));
            }
            assert!(
                log.contains(&WriterInput {
                    keys: vec!["acct.seed".into()],
                    rows: 2
                }),
                "{log:?}"
            );
            assert!(
                log.contains(&WriterReturn {
                    keys: vec!["acct.fee".into()],
                    rows: 2
                }),
                "{log:?}"
            );
            assert!(!log.iter().any(|event| match event {
                WriterInput { keys, .. } | WriterReturn { keys, .. } =>
                    keys.iter().any(|k| k.starts_with("acct.extra")),
                _ => false,
            }));
            assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
            for (row, seed) in [-1, 2, 0, 3].into_iter().enumerate() {
                let out = out.row(row).to_value();
                let acct = &out["acct"];
                assert_eq!(acct["extra99"], 9 - row);
                assert_eq!(acct["result"], if seed > 0 { seed * 2 + 1 } else { 0 });
                if also_goal || seed > 0 {
                    assert_eq!(acct["fee"], seed * 2);
                } else {
                    assert!(acct.get("fee").is_none());
                }
                if trace {
                    assert!(traces[row].is_some());
                }
            }
        }
    }
}

#[test]
fn policy_results_isolate_aliases_after_validation_selection_and_imports() {
    use crate::workspace::EvaluateRequest;
    use zen_expression::Variable;
    let artifact = policy(
        json!({"id":"fees","type":"expression","props":{"data":{
            "key":"acct.fee","value":"acct.seed * 2"
        }}}),
        json!({"id":"answer","type":"expression","props":{"data":{
            "key":"acct.result","value":"acct.fee + 1"
        }}}),
    );
    let goals = vec![Arc::<str>::from("acct.result")];
    let plan = PolicyPlan::compile(&artifact, goals.clone().into());
    let context = EvaluationContext::default();
    let source = Variable::from(json!({"n":4}));
    let target = vec![source.clone(); 3];
    let pool = vec![Variable::from_array(vec![source.clone()]); 3];
    let seeds = [
        Variable::from(json!(1)),
        json!("bad").into(),
        json!(3).into(),
    ];
    let columns = Columns::new(3)
        .column("acct.seed", Column::new(Values::Any(&seeds)))
        .column("acct.target", Column::new(Values::Any(&target)))
        .column("acct.pool", Column::new(Values::Any(&pool)));
    let mutate = |value: &Variable| {
        value.dot_insert("acct.target.n", json!(9).into());
        assert_eq!(value.to_value()["acct"]["pool"][0]["n"], 9);
        assert_eq!(source.to_value(), json!({"n":4}));
    };
    for trace in [false, true] {
        let requests = [0, 1, 2].map(|i| EvaluateRequest {
            policy_path: "main".into(),
            goals: goals.clone(),
            // Columns::row deep-copies each Any field independently. Give the
            // row APIs the same shared handles that the native columns carry.
            input: {
                let row = Variable::empty_object();
                row.dot_insert("acct.seed", seeds[i].clone());
                row.dot_insert("acct.target", target[i].clone());
                row.dot_insert("acct.pool", pool[i].clone());
                row
            },
            trace,
        });
        let single = artifact.evaluate(&requests[0], &context).unwrap();
        let batch = artifact.evaluate_batch(&requests, &context);
        assert!(batch[1].is_err());
        mutate(&single.output);
        mutate(&batch[0].as_ref().unwrap().output);
        assert_eq!(
            batch[2].as_ref().unwrap().output.to_value()["acct"]["target"]["n"],
            4
        );
        let (out, traces) =
            plan.evaluate_columns(&artifact, &"main".into(), &columns, &context, trace);
        assert!(out.errors[1].is_some());
        assert!(out.errors[0].is_none() && out.errors[2].is_none());
        let doc = || {
            traces
                .first()
                .and_then(Option::as_ref)
                .and_then(|t| t.as_v1())
                .map(|d| d.to_value())
        };
        let before = doc();
        assert_eq!(before.is_some(), trace);
        mutate(&out.row(0));
        assert_eq!(out.row(2).to_value()["acct"]["pool"][0]["n"], 4);
        assert_eq!(doc(), before);
    }
}

#[test]
fn conditional_receivers_open_and_escape_only_for_actual_writer_visits() {
    use inspect::ColumnEvent::{Domain, Visit};
    let artifact = policy(
        json!({"id":"fees","type":"expression","props":{"data":{
            "key":"acct.fee","value":"v = acct.target; v.n = acct.seed; v.n"
        }}}),
        json!({"id":"answer","type":"match","props":{"data":{
            "key":"acct.result","arms":[
                {"id":"positive","condition":"acct.seed > 0","value":"acct.fee + 1"},
                {"id":"none","condition":"","value":"0"}
            ]
        }}}),
    );
    let plan = PolicyPlan::compile(&artifact, vec![Arc::<str>::from("acct.result")].into());
    const N: usize = 1024;
    let values = [-1; N];
    let target = Column::new(Values::I64(&values));
    let fields = [("n", target)];
    for hits in [0, 1, N, 1, 0] {
        let seeds: Vec<i64> = (0..N)
            .map(|i| {
                if (i + N / 2) % N < hits {
                    i as i64 + 1
                } else {
                    -1
                }
            })
            .collect();
        for native in [false, true] {
            let seed = Column::new(Values::I64(&seeds));
            let acct = [
                ("seed", seed),
                (
                    "target",
                    Column::new(Values::Struct {
                        fields: &fields,
                        len: N,
                    }),
                ),
            ];
            let columns = if native {
                Columns::new(N).column(
                    "acct",
                    Column::new(Values::Struct {
                        fields: &acct,
                        len: N,
                    }),
                )
            } else {
                Columns::new(N)
                    .column("acct.seed", seed)
                    .column("acct.target.n", target)
            };
            for trace in [false, true] {
                inspect::record_columns();
                let (out, _) = plan.evaluate_columns(
                    &artifact,
                    &"main".into(),
                    &columns,
                    &EvaluationContext::default(),
                    trace,
                );
                let log = inspect::columns();
                assert!(out.errors.iter().all(Option::is_none));
                let units = |op: &str| {
                    log.iter()
                        .filter_map(|event| match event {
                            Domain(name, count) if *name == op => Some(*count),
                            _ => None,
                        })
                        .sum::<usize>()
                };
                let visits: usize = log
                    .iter()
                    .filter_map(|event| match event {
                        Visit { rows, .. } => Some(rows.len()),
                        _ => None,
                    })
                    .sum();
                assert_eq!(visits, hits);
                assert_eq!(units("record aggregate"), if native { 0 } else { hits });
                assert_eq!(units("receiver cells owned"), if native { hits } else { 0 });
                assert_eq!(
                    units("native object materialized"),
                    if native { hits } else { 0 }
                );
                assert_eq!(units("structural receiver materialized"), 0);
                assert_eq!(units("output containers copied"), 0, "{log:?}");
                assert_eq!(units("output containers transferred"), hits, "{log:?}");
                assert_eq!(
                    units("output cells adapted") + units("output cells transferred"),
                    hits,
                    "{log:?}",
                );
                for (i, &seed) in seeds.iter().enumerate() {
                    let row = out.row(i).to_value();
                    let acct = &row["acct"];
                    assert_eq!(acct["target"]["n"], seed);
                    assert_eq!(acct["result"], if seed > 0 { seed + 1 } else { 0 });
                    assert_eq!(
                        acct.get("fee").and_then(Value::as_i64),
                        (seed > 0).then_some(seed)
                    );
                    if seed <= 0 {
                        assert!(acct.get("fee").is_none());
                    }
                }
            }
        }
    }
}

#[test]
fn conditional_imports_protect_only_selected_receiver_aliases() {
    use inspect::ColumnEvent::*;
    use zen_expression::Variable;
    let source = Variable::from(json!({"n":-1}));
    let targets = vec![source.clone(); 4];
    let hidden = vec![Variable::from_array(vec![source.clone()]); 4];
    let columns = Columns::new(4)
        .column("acct.seed", Column::new(Values::I64(&[-1, 2, 0, 4])))
        .column("acct.target", Column::new(Values::Any(&targets)))
        .column("acct.pool", Column::new(Values::Any(&hidden)));
    for writes in [false, true] {
        let expression = if writes {
            "v = acct.target; v.n = acct.seed; v.n"
        } else {
            "acct.seed"
        };
        let artifact = policy(
            json!({"id":"fees","type":"expression","props":{"data":{
                "key":"acct.fee","value":expression
            }}}),
            json!({"id":"answer","type":"match","props":{"data":{
                "key":"acct.result","arms":[
                    {"id":"positive","condition":"acct.seed > 0","value":"acct.fee + 1"},
                    {"id":"none","condition":"","value":"0"}
                ]
            }}}),
        );
        let goals = vec![Arc::<str>::from("acct.result")];
        let plan = PolicyPlan::compile(&artifact, goals.clone().into());
        for trace in [false, true] {
            inspect::record_columns();
            let (out, _) = plan.evaluate_columns(
                &artifact,
                &"main".into(),
                &columns,
                &EvaluationContext::default(),
                trace,
            );
            let log = inspect::columns();
            assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
            assert!(log
                .iter()
                .any(|e| matches!(e, Visit { rows, .. } if rows == &[1, 3])));
            for op in ["private receiver", "alias ancestor"] {
                assert_eq!(
                    log.iter().filter(|e| **e == Domain(op, 1)).count(),
                    if writes { 2 } else { 0 },
                    "{log:?}"
                );
            }
            if !writes {
                assert!(
                    log.iter().any(|e| matches!(e, Issue { rows: 2, .. })),
                    "{log:?}"
                );
            }
            for (row, seed) in [-1, 2, 0, 4].into_iter().enumerate() {
                let output = out.row(row).to_value();
                let n = if seed > 0 && writes { seed } else { -1 };
                assert_eq!(
                    output["acct"]["result"],
                    if seed > 0 { seed + 1 } else { 0 }
                );
                assert_eq!(output["acct"]["target"]["n"], n);
                assert_eq!(output["acct"]["pool"][0]["n"], n);
            }
            assert_eq!(source.to_value()["n"], -1);
        }
    }
}

#[test]
fn shared_import_layout_rechecks_conditional_rows_and_updated_values() {
    let artifact = policy(
        json!({"id":"fees","type":"expression","props":{"data":{
            "key":"acct.fee","value":"acct.seed * 2"
        }}}),
        json!({"id":"answer","type":"match","props":{"data":{
            "key":"acct.result","arms":[
                {"id":"positive","condition":"acct.seed > 0","value":"acct.fee + 1"},
                {"id":"none","condition":"","value":"0"}
            ]
        }}}),
    );
    let goals = vec![Arc::<str>::from("acct.result")];
    let plan = PolicyPlan::compile(&artifact, goals.clone().into());
    for (last, seeds, trace) in [
        (false, [5, -1], false),
        (true, [-2, 6], true),
        (false, [-3, 7], true),
        (true, [8, -4], false),
    ] {
        let seed = Column::new(Values::I64(&seeds));
        let mut input = Columns::new(2);
        if !last {
            input = input.column("acct.seed", seed);
        }
        for name in [
            "acct.pad1",
            "acct.pad2",
            "acct.pad3",
            "acct.pad4",
            "acct.pad5",
        ] {
            input = input.column(name, Column::new(Values::I64(&[99, 100])));
        }
        if last {
            input = input.column("acct.seed", seed);
        }
        inspect::record_columns();
        let (result, _) = plan.evaluate_columns(
            &artifact,
            &"main".into(),
            &input,
            &EvaluationContext::default(),
            trace,
        );
        let issued = inspect::columns();
        assert!(result.errors.iter().all(Option::is_none));
        let visits: Vec<_> = issued
            .iter()
            .filter_map(|event| match event {
                inspect::ColumnEvent::Visit { rows, .. } => Some(rows.as_slice()),
                _ => None,
            })
            .collect();
        assert_eq!(visits, vec![&[usize::from(seeds[0] < 0)][..]], "{issued:?}");
        for (row, value) in seeds.iter().copied().enumerate() {
            let output = result.row(row).to_value();
            let acct = &output["acct"];
            assert_eq!(acct["result"], if value > 0 { value * 2 + 1 } else { 0 });
            assert_eq!(acct.get("fee").is_some(), value > 0);
            assert_eq!(acct["pad5"], 99 + row);
        }
    }
}

mod input_layout;

#[test]
fn imported_indexed_cells_preserve_duplicate_priority_and_commit_scope() {
    use crate::compiled::input::Input;
    use crate::workspace::EvaluateRequest;
    use inspect::ColumnEvent::Domain;
    let mut rules: Vec<_> = (0..70)
        .map(|i| {
            json!({
                "_id":format!("key{i}"), "i":format!("{}", if i == 2 { 0 } else { i }),
                "o":format!("{i} + 100")
            })
        })
        .collect();
    rules.push(json!({"_id":"rest", "i":"", "o":"($ ?? 0) + 9"}));
    let artifact = policy(
        json!({"id":"fees","type":"decisionTable","props":{"data":{
            "hitPolicy":"first","inputs":[{"id":"i","name":"","field":"acct.seed"}],
            "outputs":[{"id":"o","name":"","field":"acct.fee"}],"rules":rules
        }}}),
        json!({"type":"expression","id":"answer","props":{"data":{
            "key":"acct.result","value":"acct.fee"
        }}}),
    );
    let goals = vec![Arc::<str>::from("acct.result")];
    let plan = PolicyPlan::compile(&artifact, goals.clone().into());
    let context = EvaluationContext::default();
    let missing_input = EvaluateRequest {
        policy_path: "main".into(),
        goals: goals.clone(),
        trace: false,
        input: json!({"acct":{"seed":2}}).into(),
    };
    fn check_missing<T, U>(result: Result<T, crate::workspace::types::EvaluationError<U>>) {
        let Err(crate::workspace::types::EvaluationError::MissingRequiredInputs {
            missing, ..
        }) = result
        else {
            panic!("the output cell must require the $ input");
        };
        assert!(missing.iter().any(|path| path.as_ref() == "$"));
    }
    check_missing(artifact.base().evaluate(&missing_input, false, None));
    check_missing(artifact.evaluate(&missing_input, &context));
    // The default output references an ordinary policy input named $.
    // Provide it explicitly so both evaluators reach the indexed rules.
    let columns = Columns::new(4)
        .column("acct.seed", Column::new(Values::I64(&[0, 2, 69, 72])))
        .column("$", Column::new(Values::I64(&[0; 4])));
    for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
        let requests: Vec<_> = (0..4)
            .map(|row| EvaluateRequest {
                policy_path: "main".into(),
                goals: goals.clone(),
                trace,
                input: columns.row(row),
            })
            .collect();
        let batch = plan.requests(&artifact, &requests, &context, enhanced);
        inspect::record_columns();
        let (out, traces) = plan.tile(
            &artifact,
            &"main".into(),
            Input::native(&columns, &context),
            Options {
                trace,
                enhanced,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert_eq!(
            log.contains(&Domain("table index classification", 4)),
            !enhanced,
            "{log:?}"
        );
        for (row, request) in requests.iter().enumerate() {
            let expected = artifact
                .base()
                .evaluate(request, false, None)
                .unwrap()
                .output
                .to_value();
            let one = plan
                .requests(&artifact, [request], &context, enhanced)
                .pop()
                .unwrap()
                .unwrap();
            assert_eq!(one.output.to_value(), expected);
            assert_eq!(batch[row].as_ref().unwrap().output.to_value(), expected);
            assert!(out.errors[row].is_none());
            assert_eq!(out.row(row).to_value(), expected);
            assert_eq!(expected["acct"]["result"], [100, 9, 169, 9][row]);
            if trace {
                let trace = traces[row].as_ref().unwrap().as_v1().unwrap().to_value();
                assert_eq!(trace["executions"][0]["block"], "fees");
                assert_eq!(trace["executions"][0]["policy"], "lib");
            }
        }
    }
}

#[test]
fn observed_imports_bind_once_without_leaking_mode_or_selected_arm() {
    use crate::workspace::EvaluateRequest;
    use inspect::ColumnEvent::Domain;

    let artifact = policy(
        json!({"id":"fees","type":"decisionTable","props":{"data":{
            "hitPolicy":"first","inputs":[{"id":"i","name":"","field":"acct.seed"}],
            "outputs":[{"id":"o","name":"","field":"acct.fee"}],
            "rules":[{"_id":"double","i":"","o":"acct.seed * 2"}]
        }}}),
        json!({"id":"answer","type":"match","props":{"data":{
            "key":"acct.result","arms":[
                {"id":"paid","condition":"acct.seed > 0","value":"acct.fee"},
                {"id":"free","condition":"","value":"0"}
            ]
        }}}),
    );
    let goals: Arc<[Arc<str>]> = vec![Arc::from("acct.result")].into();
    let plan = PolicyPlan::compile(&artifact, goals.clone());
    for (trace, enhanced, binds) in [
        (false, false, 0),
        (true, false, 2),
        (true, true, 0),
        (false, false, 0),
        (true, false, 0),
    ] {
        let requests = [2, -1, 3].map(|seed| EvaluateRequest {
            policy_path: "main".into(),
            goals: goals.to_vec(),
            trace,
            input: json!({"acct":{"seed":seed}}).into(),
        });
        inspect::record_columns();
        let results = plan.requests(
            &artifact,
            &requests,
            &EvaluationContext::default(),
            enhanced,
        );
        let log = inspect::columns();
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("trace policy sites bound", 1))
                .count(),
            binds
        );
        for (result, expected) in results.into_iter().zip([4, 0, 6]) {
            let result = result.unwrap();
            assert_eq!(result.output.to_value()["acct"]["result"], expected);
            assert_eq!(result.trace.is_some(), trace);
            if let Some(trace) = result.trace {
                let trace = trace.as_v1().unwrap().to_value();
                let executions = trace["executions"].as_array().unwrap();
                assert_eq!(executions.len(), if expected == 0 { 1 } else { 2 });
                if expected != 0 {
                    assert_eq!(executions[0]["policy"], "lib");
                    assert_eq!(executions[0]["rows"][0]["id"], "double");
                }
                let selection = executions.last().unwrap();
                assert_eq!(selection["block"], "answer");
                assert_eq!(selection.get("reads").is_some(), enhanced);
                if enhanced {
                    let paths = selection["reads"].as_array().unwrap();
                    assert_eq!(paths.iter().any(|path| path == "/acct/fee"), expected != 0);
                }
            }
        }
    }
}
