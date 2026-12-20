use super::*;
use crate::compiled::runtime::inspect::ColumnEvent::{self, Domain};
use crate::workspace::{EvaluateRequest, EvaluationError};
use zen_expression::context::Pinned;
use zen_expression::lane::Dictionary;
use zen_expression::Variable;

fn imported() -> EvalArtifact {
    policy(
        json!({"id":"fee","type":"expression","props":{"data":{
            "key":"acct.fee","value":"acct.seed * 2"
        }}}),
        json!({"id":"answer","type":"match","props":{"data":{
            "key":"acct.result","arms":[
                {"id":"positive","condition":"acct.seed > 0","value":"acct.fee + 1"},
                {"id":"pass","condition":"","value":"0"}
            ]
        }}}),
    )
}

fn document(doc: Value) -> EvalArtifact {
    let mut db = Db::new();
    db.set_policy(
        "main".into(),
        Arc::new(serde_json::from_value(doc).unwrap()),
    );
    EvalArtifact::new(&db, "main", db.eval_artifact("main"))
}

fn compare(
    artifact: &EvalArtifact,
    plan: &PolicyPlan,
    columns: &Columns<'_>,
    trace: bool,
) -> Vec<ColumnEvent> {
    inspect::record_columns();
    let (actual, traces) = plan.evaluate_columns(
        artifact,
        &"main".into(),
        columns,
        &EvaluationContext::default(),
        trace,
    );
    let events = inspect::columns();
    for row in 0..columns.rows {
        let request = EvaluateRequest {
            policy_path: "main".into(),
            input: columns.row(row),
            goals: plan.inputs.roots().to_vec(),
            trace,
        };
        match artifact.base().evaluate(&request, false, None) {
            Ok(result) => {
                assert!(actual.errors[row].is_none(), "{:?}", actual.errors[row]);
                assert_eq!(
                    actual.row(row).to_value(),
                    result.output.to_value(),
                    "row {row}"
                );
                if trace {
                    assert!(traces[row].is_some());
                }
            }
            Err(expected) => {
                let Some(crate::EvaluationError::Policy(error)) = actual.errors[row].as_deref()
                else {
                    panic!("expected row {row} error {expected}")
                };
                assert_eq!(error.to_string(), expected.to_string());
                if trace {
                    assert!(traces[row].is_none());
                }
            }
        }
    }
    events
}

#[test]
fn goals_share_terminal_checks_preserve_failures_and_survive_cache_rotation() {
    let artifact = imported();
    let context = EvaluationContext::default();
    let request = |goals: Vec<Arc<str>>, input: Value, trace| EvaluateRequest {
        policy_path: "main".into(),
        goals,
        input: input.into(),
        trace,
    };
    let sinks = artifact.eval_graph.terminal_sinks(&artifact.members);
    assert!(!sinks.is_empty());
    let implicit = request(Vec::new(), json!({}), false);
    let explicit = request(sinks.clone(), json!({"acct":{"seed":null}}), true);
    inspect::record_columns();
    for req in [&implicit, &explicit] {
        let Err(EvaluationError::MissingRequiredInputs { goals, missing }) =
            artifact.evaluate(req, &context)
        else {
            panic!("expected missing seed")
        };
        assert_eq!(goals, sinks);
        assert!(missing.iter().any(|path| path.as_ref() == "acct.seed"));
    }
    assert_eq!(
        inspect::columns()
            .iter()
            .filter(|e| matches!(e, Domain("policy requirements linked", _)))
            .count(),
        1
    );

    let mut requests = vec![
        request(vec!["acct.fee".into()], json!({"acct":{"seed":-4}}), true),
        request(
            vec!["acct.result".into()],
            json!({"acct":{"seed":-4}}),
            false,
        ),
        request(vec!["acct.fee".into()], json!({"acct":{"seed":8}}), true),
        request(
            vec!["acct.result".into(), "acct.fee".into()],
            json!({}),
            false,
        ),
        request(
            vec!["acct.fee".into(), "acct.result".into()],
            json!({}),
            true,
        ),
    ];
    for index in 0..40 {
        requests.push(request(
            vec![
                "acct.result".into(),
                format!("missing{index}").into(),
                "later".into(),
            ],
            json!({"acct":{"seed":"wrong type"}}),
            index % 2 == 0,
        ));
    }
    for _ in 0..2 {
        let results = artifact.evaluate_batch(&requests, &context);
        for (request, actual) in requests.iter().zip(results) {
            match artifact.base().evaluate(request, false, None) {
                Ok(expected) => {
                    let actual = actual.unwrap();
                    assert_eq!(actual.output.to_value(), expected.output.to_value());
                    assert_eq!(actual.trace.is_some(), request.trace);
                }
                Err(expected) => {
                    assert_eq!(actual.err().unwrap().to_string(), expected.to_string());
                }
            }
        }
    }
}

#[test]
fn wide_raw_positions_survive_interleaved_shapes_but_never_pin_kinds() {
    let artifact = imported();
    let plan = PolicyPlan::compile(&artifact, vec!["acct.result".into()].into());
    let names: Vec<_> = (0..48).map(|i| format!("other{i}")).collect();
    for (first, count, values, cold, trace) in [
        (false, 48, Values::I64(&[1, 2]), true, false),
        (false, 48, Values::Strs(&["bad", "type"]), false, true),
        (true, 48, Values::I64(&[3, -2]), true, true),
        (true, 47, Values::I64(&[7, 6]), true, false),
        (false, 48, Values::I64(&[0, 4]), false, true),
    ] {
        let mut columns = Columns::new(2);
        if first {
            columns = columns.column("acct.seed", Column::new(values));
        }
        for name in &names[..count] {
            columns = columns.column(name, Column::new(Values::I64(&[90, 91])));
        }
        if !first {
            columns = columns.column("acct.seed", Column::new(values));
        }
        let log = compare(&artifact, &plan, &columns, trace);
        assert_eq!(
            log.contains(&Domain("policy input layout bound", count + 1)),
            cold
        );
        assert_eq!(
            log.contains(&Domain("policy schema paths bound", count + 1)),
            cold
        );
        assert_eq!(
            log.iter()
                .any(|e| matches!(e, Domain("policy requirements bound", _))),
            cold
        );
        assert!(log.contains(&Domain("policy input layout used", 2)));
        assert_eq!(
            log.contains(&Domain("policy rows inspected", 2)),
            matches!(values, Values::Strs(_))
        );
    }
}

#[test]
fn expanded_and_opaque_columns_do_not_share_raw_paths_or_member_indices() {
    let artifact = imported();
    let plan = PolicyPlan::compile(&artifact, vec!["acct.result".into()].into());
    let seed = Column::new(Values::I64(&[3, 8]));
    let note = Column::new(Values::Strs(&["a", "b"]));
    let flat = Columns::new(2)
        .column("acct.seed", seed)
        .column("acct.note", note);
    compare(&artifact, &plan, &flat, false);
    let nulls = [Variable::Null, json!(4).into()];
    for (reverse, opaque, field, cold) in [
        (false, false, seed, true),
        (false, true, seed, true),
        (true, true, seed, true),
        (true, true, note, false),
        (true, true, Column::new(Values::Any(&nulls)), false),
        (
            false,
            true,
            Column::with_validity(seed.values, &[0b10], 0),
            false,
        ),
        (false, false, seed, false),
    ] {
        let mut members = [("seed", field), ("note", note)];
        if reverse {
            members.reverse();
        }
        let values = Values::Struct {
            fields: &members,
            len: 2,
        };
        let column = if opaque {
            Column::with_validity(values, &[0b11], 0)
        } else {
            Column::new(values)
        };
        let input = Columns::new(2).column("acct", column);
        let log = compare(&artifact, &plan, &input, opaque);
        assert_eq!(
            log.contains(&Domain("policy schema members bound", 2)),
            cold
        );
    }
    let dup = [("seed", seed), ("seed", Column::new(Values::Any(&nulls)))];
    let duplicate = Columns::new(2).column(
        "acct",
        Column::with_validity(
            Values::Struct {
                fields: &dup,
                len: 2,
            },
            &[3],
            0,
        ),
    );
    let log = compare(&artifact, &plan, &duplicate, true);
    assert!(log.contains(&Domain("duplicate member source rows", 2)));
    // Presence varies independently of the cached structure. The second
    // declaration is absent in row 0 and must not hide the earlier 3.
    let sparse = [
        ("seed", seed),
        ("seed", Column::with_validity(Values::Any(&nulls), &[2], 0)),
    ];
    let input = Columns::new(2).column(
        "acct",
        Column::with_validity(
            Values::Struct {
                fields: &sparse,
                len: 2,
            },
            &[3],
            0,
        ),
    );
    compare(&artifact, &plan, &input, false);
    let log = compare(&artifact, &plan, &flat, true);
    assert!(!log.contains(&Domain("duplicate member source rows", 2)));
}

#[test]
fn dates_use_the_current_zone_and_current_values_after_a_warm_bind() {
    let artifact = document(json!({"blocks":[
        {"type":"dataModel","id":"model","props":{"data":{
            "name":"order","scope":"entity","properties":[
                {"id":"due","name":"due","type":"date","array":false,"optional":false}
            ]
        }}},
        {"type":"expression","id":"date","props":{"data":{
            "key":"order.when","value":"order.due.timestamp()"
        }}}
    ]}));
    let plan = PolicyPlan::compile(&artifact, vec!["order.when".into()].into());
    let mut timestamps = Vec::new();
    for (i, zone) in ["UTC", "Asia/Tokyo", "UTC"].into_iter().enumerate() {
        let context = EvaluationContext::new(Pinned {
            timezone: Some(zone.parse().unwrap()),
            ..Default::default()
        });
        let columns = Columns::new(2).column(
            "order.due",
            Column::new(Values::Strs(&["2024-02-01 11:00:00", "bad date"])),
        );
        inspect::record_columns();
        let (out, _) = plan.evaluate_columns(&artifact, &"main".into(), &columns, &context, i == 1);
        assert_eq!(
            inspect::columns().contains(&Domain("policy date positions bound", 1)),
            i == 0
        );
        assert!(out.errors[0].is_none(), "{:?}", out.errors);
        assert!(out.errors[1].is_some());
        timestamps.push(out.row(0).to_value()["order"]["when"].clone());
    }
    assert_ne!(timestamps[0], timestamps[1]);
    assert_eq!(timestamps[0], timestamps[2]);
}

#[test]
fn reference_positions_reuse_layout_but_pool_members_and_identity_are_per_row() {
    let artifact = document(
        serde_json::from_str(include_str!(
            "../../../../tests/data/policy/fixtures/reference_iteration.json"
        ))
        .unwrap(),
    );
    let plan = PolicyPlan::compile(&artifact, artifact.sinks.clone());
    for (index, (id, revenue, reverse)) in [
        ("a", 300000, false),
        ("b", 20, false),
        ("b", 30, true),
        ("a", 50, false),
    ]
    .into_iter()
    .enumerate()
    {
        let pools: [Variable; 2] = [
            json!([{"id":id,"revenue":revenue}]).into(),
            json!([{"id":"other","revenue":12}]).into(),
        ];
        let customers: [Variable; 2] = [
            json!({"name":"buyer","companies":[id]}).into(),
            json!({"name":"buyer","companies":[id]}).into(),
        ];
        let pool = Column::new(Values::Any(&pools));
        let customer = Column::new(Values::Any(&customers));
        let columns = if reverse {
            Columns::new(2)
                .column("company", pool)
                .column("customer", customer)
        } else {
            Columns::new(2)
                .column("customer", customer)
                .column("company", pool)
        };
        let log = compare(&artifact, &plan, &columns, index % 2 != 0);
        assert_eq!(
            log.contains(&Domain("policy reference roots bound", 2)),
            index == 0 || reverse
        );
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("policy reference pools", 1))
                .count(),
            2
        );
        assert_eq!(customers[0].to_value()["companies"][0], id);
        assert!(pools[0].to_value()[0].get("riskLevel").is_none());
    }
}

#[test]
fn optional_parent_absence_and_present_null_child_follow_row_requirements() {
    let artifact = document(json!({"blocks":[
        {"type":"dataModel","id":"order","props":{"data":{
            "name":"order","scope":"entity","properties":[
                {"id":"ship","name":"shipping","type":"relationship",
                 "target":"address","array":false,"optional":true}
            ]
        }}},
        {"type":"dataModel","id":"address","props":{"data":{
            "name":"address","scope":"entity","properties":[
                {"id":"zip","name":"zip","type":"number","array":false,"optional":false}
            ]
        }}},
        {"type":"expression","id":"read","props":{"data":{
            "key":"order.result","value":"order.shipping.zip ?? 0"
        }}}
    ]}));
    let plan = PolicyPlan::compile(&artifact, vec!["order.result".into()].into());
    let zips = [
        Variable::Null,
        Variable::Null,
        Variable::Null,
        json!(5).into(),
    ];
    for mask in [0b1100, 0b1000, 0b1111] {
        let valid = [mask];
        let columns = Columns::new(4)
            .column(
                "order.shipping.zip",
                Column::with_validity(Values::Any(&zips), &valid, 0),
            )
            .column(
                "order.shipping.extra",
                Column::with_validity(Values::I64(&[9; 4]), &[2], 0),
            );
        compare(&artifact, &plan, &columns, mask == 0b1000);
    }
}

#[test]
fn member_maps_follow_logical_struct_coordinates_across_dictionary_and_mask_changes() {
    let artifact = document(json!({"blocks":[
        {"type":"dataModel","id":"cart","props":{"data":{
            "name":"cart","scope":"entity","properties":[
                {"id":"lines","name":"lines","type":"relationship",
                 "target":"line","array":true,"optional":true}
            ]
        }}},
        {"type":"dataModel","id":"line","props":{"data":{
            "name":"line","scope":"entity","properties":[
                {"id":"n","name":"n","type":"number","array":false,"optional":true}
            ]
        }}},
        {"type":"expression","id":"price","props":{"data":{
            "key":"line.price","value":"(line.n ?? 0) + 1"
        }}}
    ]}));
    let plan = PolicyPlan::compile(&artifact, vec!["line.price".into()].into());
    let n = Column::new(Values::I64(&[4, 7]));
    for field in [n, Column::with_validity(n.values, &[3], 0), n] {
        let fields = [("n", field)];
        let lines = Column::new(Values::Struct {
            fields: &fields,
            len: 2,
        });
        let list = Column::new(Values::List {
            offsets: &[0, 1, 4, 4],
            child: (&lines).into(),
        });
        let dict = Column::new(Values::Dict {
            keys: &[1, 0, 2, 7],
            values: (&list).into(),
        });
        for column in [list, dict] {
            let columns = Columns::new(4).column("cart.lines", column);
            for trace in [false, true] {
                let log = compare(&artifact, &plan, &columns, trace);
                assert!(
                    log.contains(&Domain("list ordinals beyond child", 2)),
                    "{log:?}"
                );
                if field.validity.is_none() {
                    assert!(log.contains(&Domain("list field issue", 4)), "{log:?}");
                } else {
                    assert!(log.contains(&Domain("list field issue", 1)), "{log:?}");
                    assert!(log.contains(&Domain("list receiver issue", 3)), "{log:?}");
                }
            }
        }
    }
}

#[test]
fn sliced_member_lists_use_the_alternate_path_and_only_visit_live_child_ranges() {
    let artifact = document(json!({"blocks":[
        {"type":"dataModel","id":"cart","props":{"data":{
            "name":"cart","scope":"entity","properties":[
                {"id":"lines","name":"lines","type":"relationship",
                 "target":"line","array":true,"optional":false}
            ]
        }}},
        {"type":"dataModel","id":"line","props":{"data":{
            "name":"line","scope":"entity","properties":[
                {"id":"n","name":"n","type":"number","array":false,"optional":false},
                {"id":"tag","name":"tag","type":"string","array":true,"optional":true}
            ]
        }}},
        {"type":"expression","id":"double","props":{"data":{
            "key":"line.double","value":"line.n * 2"
        }}}
    ]}));
    let plan = PolicyPlan::compile(&artifact, vec!["line.double".into()].into());
    let tags: [Variable; 8] = [
        json!(42),
        json!(42),
        json!(42),
        json!(42),
        json!("a"),
        json!("b"),
        json!("c"),
        json!(42),
    ]
    .map(Into::into);
    let tag = Column::new(Values::List {
        offsets: &[0, 1, 2, 4, 5, 7, 8],
        child: Dictionary::Any(&tags),
    });
    let n = Column::new(Values::I64(&[7, 8, 9, 2, 4, 12]));
    for (i, start) in [3, 4, 3].into_iter().enumerate() {
        let mut fields = [("tag", tag), ("n", n)];
        if i == 2 {
            fields.reverse();
        }
        let lines = Column::new(Values::Struct {
            fields: &fields,
            len: 6,
        });
        let offsets = [1, start, 5];
        let columns = Columns::new(2).column(
            "cart.lines",
            Column::with_validity(
                Values::List {
                    offsets: &offsets,
                    child: Dictionary::Column(&lines),
                },
                &[2],
                0,
            ),
        );
        let log = compare(&artifact, &plan, &columns, i == 1);
        let selected: Vec<_> = log
            .iter()
            .filter_map(|e| match e {
                Domain("policy list items selected", count) => Some(*count),
                _ => None,
            })
            .collect();
        assert_eq!(
            selected,
            if start == 3 {
                vec![2, 1, 2]
            } else {
                vec![1, 2]
            }
        );
        assert_eq!(
            log.contains(&Domain("policy schema members bound", 2)),
            i != 1
        );
        assert!(log.contains(&Domain("policy rows inspected", 1)));
    }
}

#[test]
fn dictionary_keys_are_checked_only_where_reached_and_never_retained() {
    let artifact = imported();
    let plan = PolicyPlan::compile(&artifact, vec!["acct.result".into()].into());
    for (i, value) in [json!(4), json!("bad"), json!(7)].into_iter().enumerate() {
        let mut dictionary = vec![Variable::Null; 4096];
        dictionary[23] = value.into();
        dictionary[4030] = json!(6).into();
        let codes = [23, 4030, 23];
        let columns = Columns::new(3).column(
            "acct.seed",
            Column::new(Values::Dict {
                keys: &codes,
                values: Dictionary::Any(&dictionary),
            }),
        );
        let log = compare(&artifact, &plan, &columns, i != 1);
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("policy dictionary codes inspected", 1))
                .count(),
            2
        );
        assert_eq!(log.contains(&Domain("policy rows inspected", 2)), i == 1);
        assert_eq!(
            log.contains(&Domain("policy input layout bound", 1)),
            i == 0
        );
    }
}

#[test]
fn repeated_raw_paths_admit_only_the_current_winner_for_imported_goals() {
    let artifact = imported();
    let plan = PolicyPlan::compile(&artifact, vec!["acct.result".into()].into());
    let values = vec![5; 4097];
    let n = Column::new(Values::I64(&values));
    let items = Column::new(Values::List {
        offsets: &[0, 4096, 4097],
        child: Dictionary::Column(&n),
    });
    let valid = Column::new(Values::I64(&[3, 4]));
    let wrong = Column::new(Values::Strs(&["bad", "hidden"]));
    let late = Column::with_validity(Values::I64(&[8, 9]), &[2], 0);
    let nulls = [Variable::Null, Variable::Null];
    let null = Column::with_validity(Values::Any(&nulls), &[2], 0);
    let invalid = Column::with_validity(wrong.values, &[1], 0);
    for trace in [false, true] {
        for (first, last, inspected) in [
            (wrong, valid, 0),
            (valid, late, 0),
            (valid, null, 1),
            (wrong, late, 1),
            (valid, invalid, 1),
            (wrong, valid, 0),
        ] {
            let columns = Columns::new(2)
                .column("acct.seed", first)
                .column("marker", valid)
                .column("acct.items", items)
                .column("acct.seed", last);
            let log = compare(&artifact, &plan, &columns, trace);
            assert!(log.contains(&Domain("layered path rows", 2)), "{log:?}");
            let diagnostics: usize = log
                .iter()
                .map(|event| match event {
                    Domain("policy rows inspected", count) => *count,
                    _ => 0,
                })
                .sum();
            assert_eq!(diagnostics, inspected, "{log:?}");
            if inspected == 0 && !trace {
                assert!(
                    !log.iter().any(|e| matches!(
                        e,
                        Domain("native list materialized" | "native object materialized", _)
                    )),
                    "{log:?}"
                );
            }
        }
    }
}

#[test]
fn policy_keys_follow_the_first_live_path_in_each_row() {
    let artifact = policy(
        json!({"id":"names","type":"expression","props":{"data":{
            "key":"names","value":"keys(acct)"
        }}}),
        json!({"id":"answer","type":"expression","props":{"data":{
            "key":"result","value":"names"
        }}}),
    );
    let plan = PolicyPlan::compile(&artifact, vec!["result".into()].into());
    let n = Column::new(Values::I64(&[7, 9]));
    for trace in [false, true] {
        for mask in [2, 1, 2] {
            let bits = [mask];
            let columns = Columns::new(2)
                .column("acct.seed", Column::with_validity(n.values, &bits, 0))
                .column("marker", n)
                .column("acct.tag", n)
                .column("acct.seed", n);
            compare(&artifact, &plan, &columns, trace);
            let (out, _) = plan.evaluate_columns(
                &artifact,
                &"main".into(),
                &columns,
                &EvaluationContext::default(),
                trace,
            );
            for row in 0..2 {
                let expected = if mask & (1 << row) != 0 {
                    json!(["seed", "tag"])
                } else {
                    json!(["tag", "seed"])
                };
                assert_eq!(out.row(row).to_value()["result"], expected);
            }
        }
    }
}

#[test]
fn layered_receivers_only_force_diagnostics_for_rows_where_they_are_present() {
    let artifact = imported();
    let plan = PolicyPlan::compile(&artifact, vec!["acct.result".into()].into());
    let parents: [Variable; 2] = [json!({"seed":7}).into(), Variable::Null];
    for mask in [1, 0, 1] {
        let valid = [mask];
        let columns = Columns::new(2)
            .column(
                "acct",
                Column::with_validity(Values::Any(&parents), &valid, 0),
            )
            .column("acct.seed", Column::new(Values::I64(&[4, 5])));
        let log = compare(&artifact, &plan, &columns, false);
        assert_eq!(log.contains(&Domain("policy rows inspected", 1)), mask == 1);
    }
}

#[test]
fn imported_policy_rechecks_foreign_presence_on_flat_and_nested_fields() {
    use zen_expression::lane::Decimal128;
    let artifact = imported();
    let plan = PolicyPlan::compile(&artifact, vec!["acct.result".into()].into());
    let decimal = Decimal128::new(&[2, 5, i128::MAX, 7], 0);
    let raw = Values::Decimal128(&decimal);
    let fields = [
        Column::with_validity(raw, &[0b1010], 1),
        Column::new(raw),
        Column::with_validity(raw, &[0b1110 << 7], 7),
    ];
    for field in fields.iter().chain(fields.iter().rev()) {
        for trace in [false, true] {
            let children = [("seed", *field)];
            let account = Column::new(Values::Struct {
                fields: &children,
                len: 4,
            });
            let nested = Columns::new(4).column("acct", account);
            let flat = Columns::new(4).deferred("acct.seed", *field);
            let bound = Columns::new(4).column("acct.seed", *field);
            for columns in [&flat, &bound, &nested] {
                compare(&artifact, &plan, columns, trace);
                let (out, _) = plan.evaluate_columns(
                    &artifact,
                    &"main".into(),
                    columns,
                    &EvaluationContext::default(),
                    trace,
                );
                for (i, value) in [2, 5, 0, 7].into_iter().enumerate() {
                    let live = i != 2
                        && field.validity.is_none_or(|(bits, offset)| {
                            zen_expression::lane::Bits::get(bits, offset + i)
                        });
                    if live {
                        assert_eq!(out.row(i).to_value()["acct"]["result"], value * 2 + 1);
                    } else {
                        assert!(out.errors[i].is_some(), "missing required seed at row {i}");
                    }
                }
            }
        }
    }
}
