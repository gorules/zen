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

fn reference_table(imported: bool, read: &str, write: &str, value: &str) -> EvalArtifact {
    // A declared input cannot also be a goal writer. Pool lookup reads
    // the original ID from each item before the table replaces it.
    let mut properties = Vec::new();
    if write != "product.id" {
        properties.push(json!({"id":"id","name":"id","type":"string"}));
    }
    properties.push(json!({"id":"price","name":"price","type":"number"}));
    let source = json!({"blocks":[
        {"id":"product","type":"dataModel","props":{"data":{
            "name":"product","scope":"entity","properties":properties
        }}},
        {"id":"cart","type":"dataModel","props":{"data":{
            "name":"cart","scope":"entity","properties":[
                {"id":"picks","name":"picks","type":"reference","target":"product",
                 "array":true,"optional":true},
                {"id":"primary","name":"primary","type":"reference","target":"product",
                 "array":false,"optional":true}
            ]
        }}},
        {"id":"price","type":"decisionTable","props":{"data":{
            "hitPolicy":"first","inputs":[{"id":"i","name":"","field":"product.price"}],
            "outputs":[{"id":"out","name":"","field":write}],
            "rules":[{"_id":"big","i":">= 7","out":value},{"_id":"small","i":"","out":"'L'"}]
        }}},
        {"id":"observe","type":"expression","props":{"data":{"key":"cart.read","value":read}}}
    ]});
    let mut main = json!({"blocks":[
        {"id":"probe","type":"dataModel","props":{"data":{
            "name":"probe","scope":"entity","properties":[
                {"id":"use","name":"use","type":"boolean"}
            ]
        }}},
        {"id":"report","type":"expression","props":{"data":{
            "key":"probe.result","value":"{active:probe.use, observed:cart.read}"
        }}}
    ]});
    let mut db = Db::new();
    if imported {
        main["imports"] = json!(["source"]);
        db.set_policy(
            "source".into(),
            Arc::new(serde_json::from_value(source).unwrap()),
        );
    } else {
        main["blocks"]
            .as_array_mut()
            .unwrap()
            .extend(source["blocks"].as_array().unwrap().iter().cloned());
    }
    db.set_policy(
        "main".into(),
        Arc::new(serde_json::from_value(main).unwrap()),
    );
    EvalArtifact::new(&db, "main", db.eval_artifact("main"))
}

fn count_reference_work(log: &[ColumnEvent], name: &str) -> usize {
    log.iter()
        .filter_map(|event| match event {
            Domain(op, count) if *op == name => Some(*count),
            _ => None,
        })
        .sum()
}

fn owner_reference_document(read: &str) -> Value {
    json!({"blocks":[
        {"id":"customer","type":"dataModel","props":{"data":{
            "name":"customer","scope":"entity","properties":[
                {"id":"fav","name":"fav","type":"reference","target":"product","optional":true},
                {"id":"favs","name":"favs","type":"reference","target":"product",
                 "array":true,"optional":true},
                {"id":"items","name":"items","type":"relationship","target":"item",
                 "array":true,"optional":true},
                {"id":"n","name":"n","type":"number","optional":true}
            ]
        }}},
        {"id":"item","type":"dataModel","props":{"data":{
            "name":"item","scope":"entity","properties":[
                {"id":"k","name":"k","type":"number","optional":true}
            ]
        }}},
        {"id":"product","type":"dataModel","props":{"data":{
            "name":"product","scope":"entity","properties":[
                {"id":"id","name":"id","type":"string"},
                {"id":"v","name":"v","type":"number","optional":true}
            ]
        }}},
        {"id":"env","type":"dataModel","props":{"data":{
            "name":"env","scope":"global","properties":[
                {"id":"plan","name":"plan","type":"reference","target":"product","optional":true}
            ]
        }}},
        {"id":"b0","type":"expression","props":{"data":{
            "key":"product.g","value":"(product.v ?? 0) + 100"
        }}},
        {"id":"b1","type":"expression","props":{"data":{"key":"item.w","value":read}}}
    ]})
}

fn owner_reference_policy(read: &str, reread: bool) -> EvalArtifact {
    let mut doc = owner_reference_document(read);
    if reread {
        doc["blocks"].as_array_mut().unwrap().push(json!({
            "id":"b2","type":"expression","props":{"data":{"key":"item.after","value":read}}
        }));
    }
    document(doc)
}

#[test]
fn owner_assignments_replace_only_the_injected_slot_and_keep_pool_identity() {
    let fields = [("k", Column::new(Values::I64(&[1])))];
    let child = Column::new(Values::Struct {
        fields: &fields,
        len: 1,
    });
    let native = Column::new(Values::List {
        offsets: &[0, 1],
        child: Dictionary::Column(&child),
    });
    let mixed = [Variable::from(json!([
        {"k":1}, {"k":2,"customer":null},
        {"k":3,"customer":{"fav":{"v":45}}}, {"k":4}
    ]))];
    let pool = [Variable::from(json!([{"id":"p","v":5},{"id":"q","v":6}]))];
    let context = EvaluationContext::default();
    for read in ["plan", "item.k", "null", "item.customer.fav", "table"] {
        let mut doc = owner_reference_document(read);
        if read == "table" {
            doc["blocks"][5] = json!({"id":"b1","type":"decisionTable","props":{"data":{
                "hitPolicy":"first","inputs":[{"id":"i","name":"","field":"item.k"}],
                "outputs":[{"id":"o","name":"","field":"item.customer"}],
                "rules":[{"_id":"first","i":"1","o":"plan"},
                         {"_id":"last","i":"4","o":"item.customer.fav"}]
            }}});
        } else {
            doc["blocks"][5]["props"]["data"]["key"] = json!("item.customer");
        }
        let artifact = document(doc);
        for order in [
            ["item.customer", "product.g"],
            ["product.g", "item.customer"],
        ] {
            let goals: Vec<Arc<str>> = order.into_iter().map(Arc::from).collect();
            let plan = PolicyPlan::compile(&artifact, goals.clone().into());
            for items in [native, Column::new(Values::Any(&mixed))] {
                let data = Columns::new(1)
                    .column("customer.fav", Column::new(Values::Strs(&["p"])))
                    .column("customer.items", items)
                    .column("plan", Column::new(Values::Strs(&["q"])))
                    .column("product", Column::new(Values::Any(&pool)));
                for trace in [false, true] {
                    let request = || EvaluateRequest {
                        policy_path: "main".into(),
                        input: data.row(0),
                        goals: goals.clone(),
                        trace,
                    };
                    let expected = artifact.base().evaluate(&request(), false, None).unwrap();
                    let expected = expected.output.to_value();
                    for result in artifact.evaluate_batch(&[request(), request()], &context) {
                        assert_eq!(result.unwrap().output.to_value(), expected, "{read}");
                    }
                    let (output, _) =
                        plan.evaluate_columns(&artifact, &"main".into(), &data, &context, trace);
                    assert!(output.errors[0].is_none(), "{read}: {:?}", output.errors[0]);
                    let row = output.row(0);
                    assert_eq!(row.to_value(), expected, "{read}");
                    let items = expected["customer"]["items"].as_array().unwrap();
                    assert!(items.iter().all(|item| item.get("customer").is_some()));
                    if read == "table" && items.len() > 1 {
                        assert_eq!(items[1]["customer"], Value::Null);
                        assert_eq!(items[2]["customer"], Value::Null);
                        assert_eq!(items[3]["customer"]["g"], 105);
                    }
                    if read == "plan" || read == "table" {
                        row.dot_insert("plan.v", json!(77).into());
                        let changed = row.to_value();
                        assert_eq!(changed["product"][1]["v"], 77);
                        assert_eq!(changed["customer"]["items"][0]["customer"]["v"], 77);
                    }
                    assert_eq!(pool[0].to_value()[1], json!({"id":"q","v":6}));
                    assert!(mixed[0].to_value()[0].get("customer").is_none());
                }
            }
        }
    }
}

#[test]
fn injected_owner_references_observe_the_pool_at_each_demand() {
    let fields = [
        ("id", Column::new(Values::Strs(&["p", "q"]))),
        ("v", Column::new(Values::I64(&[5, 6]))),
    ];
    let products = Column::new(Values::Struct {
        fields: &fields,
        len: 2,
    });
    let items = [("k", Column::new(Values::I64(&[1])))];
    let item = Column::new(Values::Struct {
        fields: &items,
        len: 1,
    });
    let ids = Column::new(Values::Strs(&["p", "q"]));
    let data = Columns::new(1)
        .column("customer.fav", Column::new(Values::Strs(&["p"])))
        .column(
            "customer.favs",
            Column::new(Values::List {
                offsets: &[0, 2],
                child: Dictionary::Column(&ids),
            }),
        )
        .column(
            "customer.items",
            Column::new(Values::List {
                offsets: &[0, 1],
                child: Dictionary::Column(&item),
            }),
        )
        .column("customer.n", Column::new(Values::I64(&[1])))
        .column("plan", Column::new(Values::Strs(&["q"])))
        .column(
            "product",
            Column::new(Values::List {
                offsets: &[0, 2],
                child: Dictionary::Column(&products),
            }),
        );
    let context = EvaluationContext::default();
    // The default sinks read item.w before product.g. Requesting a second
    // observation explicitly must refresh the picks after the pool store.
    for (read, versions) in [
        ("keys(item.customer.fav)", 1),
        ("keys(item.customer.fav)", 2),
        ("item.customer.fav.v", 1),
        ("item.customer.fav.id", 1),
        ("item.customer.favs[0].v", 1),
        ("map(item.customer.favs as p, p.v)", 1),
        ("item.customer.fav", 0),
        ("item.customer.favs[0]", 0),
    ] {
        let artifact = owner_reference_policy(read, versions == 2);
        let goals: Vec<Arc<str>> = if versions == 2 {
            vec!["item.w".into(), "product.g".into(), "item.after".into()]
        } else {
            Vec::new()
        };
        let plan = PolicyPlan::compile(&artifact, goals.clone().into());
        for trace in [false, true] {
            let request = || EvaluateRequest {
                policy_path: "main".into(),
                input: data.row(0),
                goals: goals.clone(),
                trace,
            };
            let expected = artifact
                .base()
                .evaluate(&request(), false, None)
                .unwrap()
                .output
                .to_value();
            let single = artifact.evaluate(&request(), &context).unwrap();
            assert_eq!(single.output.to_value(), expected, "{read}");
            for result in artifact.evaluate_batch(&[request(), request()], &context) {
                assert_eq!(result.unwrap().output.to_value(), expected, "{read}");
            }
            inspect::record_columns();
            let (output, traces) =
                plan.evaluate_columns(&artifact, &"main".into(), &data, &context, trace);
            let log = inspect::columns();
            assert!(output.errors[0].is_none(), "{read}: {:?}", output.errors[0]);
            let row = output.row(0);
            assert_eq!(row.to_value(), expected, "{read}");
            assert_eq!(traces.first().is_some_and(Option::is_some), trace);
            let count = |name| count_reference_work(&log, name);
            assert_eq!(count("reference pool items indexed"), 2, "{read}: {log:?}");
            assert_eq!(
                count("reference projection parents"),
                versions,
                "{read}: {log:?}"
            );
            assert_eq!(
                count("reference positions projected"),
                4 * versions,
                "{read}: {log:?}"
            );
            if versions == 2 {
                let item = &expected["customer"]["items"][0];
                assert_eq!(item["w"], json!(["id", "v"]));
                assert_eq!(item["after"], json!(["id", "v", "g"]));
            } else if versions == 0 {
                // Returning a whole member must preserve the same receiver
                // through both the intervening store and public escape.
                row.dot_insert("customer.fav.v", json!(99).into());
                let changed = row.to_value();
                assert_eq!(changed["customer"]["items"][0]["w"]["v"], 99);
                assert_eq!(changed["product"][0]["v"], 99);
                assert_eq!(changed["customer"]["favs"][0]["v"], 99);
            }
        }
    }
}

#[test]
fn explicit_member_fields_shadow_injected_reference_owners_even_when_null() {
    let artifact = owner_reference_policy("item.customer.fav.v ?? -1", false);
    let request = || EvaluateRequest {
        policy_path: "main".into(),
        input: json!({
            "customer":{"fav":"p","items":[
                {"k":1},
                {"k":2,"customer":{"fav":{"v":42}}},
                {"k":3,"customer":null},
                {"k":4,"customer":{"fav":null}}
            ]},
            "product":[{"id":"p","v":5}]
        })
        .into(),
        goals: vec![],
        trace: true,
    };
    let reference = artifact.base().evaluate(&request(), false, None).unwrap();
    let result = artifact
        .evaluate(&request(), &EvaluationContext::default())
        .unwrap();
    let actual = result.output.to_value();
    assert_eq!(actual, reference.output.to_value());
    let items = &actual["customer"]["items"];
    assert_eq!(items[0]["w"], 5);
    assert!(items[0].get("customer").is_none());
    assert_eq!(items[1]["w"], 42);
    assert_eq!(items[2]["w"], -1);
    assert_eq!(items[2].get("customer"), Some(&Value::Null));
    assert_eq!(items[3]["w"], -1);
}

#[test]
fn projected_pool_reads_use_current_slots_in_both_orders_and_preserve_public_identity() {
    use crate::compiled::input::Input;
    let context = EvaluationContext::default();
    let pools = [
        json!([{"id":"a","price":2},{"id":"b","price":9}]),
        json!([{"id":"b","price":12},{"id":"a","price":1}]),
    ]
    .map(Variable::from);
    let picks = [json!(["a", "a", "b"]), json!(["a", "b", "a"])].map(Variable::from);
    let used = Column::new(Values::Bool {
        bits: &[1],
        offset: 0,
    });
    let flat = Columns::new(2)
        .column("cart.picks", Column::new(Values::Any(&picks)))
        .column("cart.primary", Column::new(Values::Strs(&["a", "b"])))
        .column("product", Column::new(Values::Any(&pools)))
        .column("probe.use", used);
    let native_picks = Column::new(Values::Strs(&["b", "a", "a", "b", "a", "b", "a"]));
    let cart = [
        ("primary", Column::new(Values::Strs(&["a", "b"]))),
        (
            "picks",
            Column::new(Values::List {
                offsets: &[1, 4, 7],
                child: Dictionary::Column(&native_picks),
            }),
        ),
    ];
    let fields = [
        ("price", Column::new(Values::I64(&[99, 2, 9, 12, 1]))),
        (
            "id",
            Column::new(Values::Strs(&["unused", "a", "b", "b", "a"])),
        ),
    ];
    let products = Column::new(Values::Struct {
        fields: &fields,
        len: 5,
    });
    let native = Columns::new(2)
        .column(
            "product",
            Column::new(Values::List {
                child: Dictionary::Column(&products),
                offsets: &[1, 3, 5],
            }),
        )
        .column("probe.use", used)
        .column(
            "cart",
            Column::new(Values::Struct {
                fields: &cart,
                len: 2,
            }),
        );
    for imported in [false, true] {
        for (read, write, goals, expected) in [
            (
                "map(cart.picks as p, p.price)",
                "product.band",
                vec![],
                json!([2, 2, 9]),
            ),
            (
                "map(cart.picks as p, p.band)",
                "product.band",
                vec!["product.band", "probe.result"],
                json!(["L", "L", "H"]),
            ),
            (
                "map(cart.picks as p, p.id)",
                "product.id",
                vec!["product.id", "probe.result"],
                json!(["L", "L", "H"]),
            ),
            (
                "cart.primary.price",
                "product.band",
                vec!["probe.result", "product.band"],
                json!(2),
            ),
        ] {
            let artifact = reference_table(imported, read, write, "'H'");
            let goals: Arc<[Arc<str>]> = goals.into_iter().map(Arc::<str>::from).collect();
            let plan = PolicyPlan::compile(&artifact, goals);
            assert!(
                plan.inputs.unknown.is_none(),
                "{read}: {:?}",
                plan.inputs.unknown
            );
            for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
                for columns in [&flat, &native] {
                    let log = compare(&artifact, &plan, columns, trace);
                    let count = |name| count_reference_work(&log, name);
                    assert_eq!(count("policy rows inspected"), 0, "{read}: {log:?}");
                    assert_eq!(count("reference independent parents"), 2, "{read}: {log:?}");
                    assert_eq!(count("reference pool items indexed"), 4);
                    assert_eq!(count("reference positions probed"), 8);
                    assert!(
                        count("reference positions projected") > 0,
                        "{read}: {log:?}"
                    );
                    assert_eq!(count("private receiver"), 0, "{log:?}");
                    assert_eq!(count("list field issue"), 4, "{log:?}");
                    assert_eq!(count("ordered table cell"), 4, "{log:?}");
                    let (output, traces) = plan.tile(
                        &artifact,
                        &"main".into(),
                        Input::native(columns, &context),
                        Options {
                            trace,
                            enhanced,
                            ..Options::default()
                        },
                    );
                    assert!(
                        output.errors.iter().all(Option::is_none),
                        "{:?}",
                        output.errors
                    );
                    let first = output.row(0);
                    assert_eq!(first.to_value()["probe"]["result"]["observed"], expected);
                    let trace_value = || {
                        traces
                            .first()
                            .and_then(Option::as_ref)
                            .and_then(|t| t.as_v1())
                            .map(|v| v.to_value())
                    };
                    let doc = trace_value();
                    if let Some(doc) = &doc {
                        let events = doc["executions"].as_array().unwrap();
                        let mut writes = events.iter().filter(|e| e["block"] == "price");
                        assert_eq!(writes.next().unwrap()["count"], 2);
                        assert!(writes.next().is_none());
                        let observed = events.iter().find(|e| e["block"] == "observe").unwrap();
                        assert_eq!(observed["writes"]["/cart/read"], expected);
                        if enhanced {
                            let report = events.iter().find(|e| e["block"] == "report").unwrap();
                            assert_eq!(report["operands"]["/cart/read"], expected);
                        }
                    }
                    assert_eq!(doc.is_some(), trace);
                    first.dot_insert("cart.primary.price", json!(55).into());
                    let changed = first.to_value();
                    assert_eq!(changed["product"][0]["price"], 55);
                    assert_eq!(changed["cart"]["picks"][0]["price"], 55);
                    assert_eq!(changed["cart"]["picks"][1]["price"], 55);
                    assert_eq!(changed["cart"]["picks"][2]["price"], 9);
                    assert_eq!(trace_value(), doc);
                    assert_eq!(pools[0].to_value()[0], json!({"id":"a","price":2}));
                }
            }
        }
    }
}

#[test]
fn reference_diagnostics_and_aliases_are_local_to_their_original_requests() {
    let artifact = reference_table(true, "map(cart.picks as p, p.band)", "product.band", "'H'");
    let goals: Vec<Arc<str>> = vec!["product.band".into(), "probe.result".into()];
    let plan = PolicyPlan::compile(&artifact, goals.clone().into());
    let shared = Variable::from(json!({"id":"s","price":9}));
    let pool = Variable::from(json!([{"id":"a","price":3},{"id":"a","price":8}]));
    let pools = [
        pool.clone(),
        Variable::from_array(vec![shared.clone(), shared.clone()]),
        json!([{"id":"missing","price":3}]).into(),
        json!([{"id":"a","price":"bad"}]).into(),
        pool.clone(),
        json!([{"price":1}]).into(),
        json!([]).into(),
    ];
    let picks = [
        json!(["a", null, "a"]),
        json!(["s", "s"]),
        json!(["a"]),
        json!(["a"]),
        json!(["a", "a"]),
        json!(["a"]),
        json!([]),
    ]
    .map(Variable::from);
    let columns = Columns::new(pools.len())
        .column("product", Column::new(Values::Any(&pools)))
        .column("cart.picks", Column::new(Values::Any(&picks)))
        .column(
            "probe.use",
            Column::new(Values::Bool {
                bits: &[127],
                offset: 0,
            }),
        );
    let context = EvaluationContext::default();
    for trace in [false, true] {
        inspect::record_columns();
        let (out, _) = plan.evaluate_columns(&artifact, &"main".into(), &columns, &context, trace);
        let log = inspect::columns();
        let count = |key| count_reference_work(&log, key);
        assert_eq!(count("policy rows inspected"), 3, "{log:?}");
        assert_eq!(count("reference independent parents"), 3, "{log:?}");
        assert_eq!(count("reference projection parents"), 3, "{log:?}");
        assert_eq!(count("private receiver"), 1, "{log:?}");
        assert_eq!(count("ordered table cell"), 6, "{log:?}");
        let requests: Vec<_> = (0..columns.rows)
            .map(|i| EvaluateRequest {
                input: columns.row(i),
                goals: goals.clone(),
                policy_path: "main".into(),
                trace,
            })
            .collect();
        let batch = artifact.evaluate_batch(&requests, &context);
        for (i, request) in requests.iter().enumerate() {
            let expected = artifact.base().evaluate(
                &EvaluateRequest {
                    input: columns.row(i),
                    goals: goals.clone(),
                    policy_path: "main".into(),
                    trace,
                },
                false,
                None,
            );
            let single = artifact.evaluate(request, &context);
            match expected {
                Ok(value) => {
                    let expected = value.output.to_value();
                    assert!(out.errors[i].is_none(), "{:?}", out.errors);
                    assert_eq!(out.row(i).to_value(), expected);
                    assert_eq!(single.unwrap().output.to_value(), expected);
                    assert_eq!(batch[i].as_ref().unwrap().output.to_value(), expected);
                }
                Err(error) => {
                    assert_eq!(single.err().unwrap().to_string(), error.to_string());
                    assert_eq!(
                        batch[i].as_ref().err().unwrap().to_string(),
                        error.to_string()
                    );
                    assert!(matches!(out.errors[i].as_deref(),
                        Some(crate::EvaluationError::Policy(e)) if e.to_string() == error.to_string()));
                }
            }
        }
        let first = out.row(0);
        let products = first.dot("product").unwrap().as_array().unwrap();
        products.borrow()[1].dot_insert("price", json!(42).into());
        assert_eq!(first.to_value()["cart"]["picks"][0]["price"], 42);
        assert_eq!(first.to_value()["cart"]["picks"][1], Value::Null);
        assert_eq!(first.to_value()["cart"]["picks"][2]["price"], 42);
        assert_eq!(out.row(4).to_value()["cart"]["picks"][0]["price"], 8);
        assert_eq!(pool.to_value()[1]["price"], 8);
        assert_eq!(shared.to_value(), json!({"id":"s","price":9}));
    }
}

#[test]
fn dynamic_pool_ordinals_hydrate_dense_fields_once_and_keep_untouched_aliases() {
    use std::rc::Rc;
    let artifact = reference_table(true, "map(cart.picks as p, p.price)", "product.band", "'H'");
    let goals: Vec<Arc<str>> = vec!["probe.result".into(), "cart.read".into()];
    let plan = PolicyPlan::compile(&artifact, goals.into());
    let pool = Variable::from(json!([
        {"id":"a","price":2}, {"id":"b","price":4}, {"id":"a","price":9}
    ]));
    let pools = vec![pool.clone(); 6];
    let ids = [
        json!([]),
        json!(["a", null, "b", "a"]),
        json!([null, null]),
        json!(["b"]),
        json!(["a"]),
        json!([]),
    ]
    .map(Variable::from);
    let mirrors = [
        ids[0].clone(),
        Variable::Null,
        ids[2].clone(),
        Variable::Null,
        Variable::Null,
        ids[5].clone(),
    ];
    let columns = Columns::new(6)
        .column("product", Column::new(Values::Any(&pools)))
        .column(
            "cart.picks",
            Column::with_validity(Values::Any(&ids), &[0b1111110], 1),
        )
        .column("mirror", Column::new(Values::Any(&mirrors)))
        .column(
            "probe.use",
            Column::new(Values::Bool {
                bits: &[63],
                offset: 0,
            }),
        );
    let context = EvaluationContext::default();
    for trace in [false, true] {
        let log = compare(&artifact, &plan, &columns, trace);
        let count = |op| count_reference_work(&log, op);
        assert_eq!(count("policy rows inspected"), 0, "{log:?}");
        assert_eq!(count("reference pool items indexed"), 18);
        assert_eq!(count("reference positions probed"), 8);
        assert_eq!(count("reference positions shared"), 5);
        assert_eq!(count("reference pool handles"), 3);
        assert_eq!(count("reference pool handles borrowed"), 3);
        // Half of the rows are gaps. A compact pointer pair on 32-bit
        // targets can make the sparse directory cheaper for this input.
        let dense = size_of::<Variable>() <= 2 * size_of::<(usize, usize)>();
        assert_eq!(count("reference dense cells"), if dense { 6 } else { 0 });
        assert_eq!(count("reference positions projected"), 0);
        assert_eq!(count("ordered table cell"), 0);
        let (out, _) = plan.evaluate_columns(&artifact, &"main".into(), &columns, &context, trace);
        let row = out.row(1);
        let picks = row.dot("cart.picks").unwrap().as_array().unwrap();
        let products = row.dot("product").unwrap().as_array().unwrap();
        assert_eq!(picks.borrow()[1], Variable::Null);
        assert_eq!(picks.borrow()[2].to_value()["price"], 4);
        picks.borrow()[0].dot_insert("price", json!(71).into());
        assert_eq!(products.borrow()[0].to_value()["price"], 2);
        assert_eq!(products.borrow()[2].to_value()["price"], 71);
        assert_eq!(picks.borrow()[3].to_value()["price"], 71);
        assert_eq!(out.row(3).to_value()["product"][2]["price"], 9);
        assert_eq!(pool.to_value()[2]["price"], 9);
        assert_eq!(ids[1].to_value(), json!(["a", null, "b", "a"]));
        for i in [0, 2, 5] {
            let row = out.row(i);
            let picks = row.dot("cart.picks").unwrap().as_array().unwrap();
            let mirror = row.dot("mirror").unwrap().as_array().unwrap();
            assert!(Rc::ptr_eq(&picks, &mirror));
            assert!(!Rc::ptr_eq(&picks, &ids[i].as_array().unwrap()));
        }
    }
}

#[test]
fn dense_reference_storage_rechecks_presence_and_length_on_each_request() {
    let artifact = reference_table(false, "1", "product.band", "'H'");
    let plan = PolicyPlan::compile(&artifact, vec!["probe.result".into()].into());
    let pools = vec![Variable::from(json!([{"id":"a","price":3}])); 3];
    let ids = [json!(["a"]), json!(["a"]), json!(null), json!(["hidden"])].map(Variable::from);
    let hidden = [json!(["a"]), json!(["missing"]), json!(["a"])].map(Variable::from);
    let used = Column::new(Values::Bool {
        bits: &[7],
        offset: 0,
    });
    for trace in [true, false] {
        for (cells, mask, dense) in [
            (&ids[..3], 7, 3),
            (&hidden[..], 5, 0),
            (&ids[..], 7, 0),
            (&ids[..3], 7, 3),
        ] {
            let mask = [mask];
            let data = Columns::new(3)
                .column(
                    "cart.picks",
                    Column::with_validity(Values::Any(cells), &mask, 0),
                )
                .column("product", Column::new(Values::Any(&pools)))
                .column("probe.use", used);
            let log = compare(&artifact, &plan, &data, trace);
            let count = |op| count_reference_work(&log, op);
            assert_eq!(count("policy rows inspected"), 0, "{log:?}");
            assert_eq!(count("reference pool handles borrowed"), 2, "{log:?}");
            assert_eq!(count("reference dense cells"), dense, "{log:?}");
        }
        let pools = vec![pools[0].clone(); 65];
        let mut ids = vec![Variable::from(json!([])); 65];
        ids[32] = Variable::from_array(vec![Variable::from(json!("a")); 128]);
        let data = Columns::new(65)
            .column("cart.picks", Column::new(Values::Any(&ids)))
            .column("product", Column::new(Values::Any(&pools)))
            .column(
                "probe.use",
                Column::new(Values::Bool {
                    bits: &[u64::MAX, 1],
                    offset: 0,
                }),
            );
        let log = compare(&artifact, &plan, &data, trace);
        assert_eq!(
            count_reference_work(&log, "reference positions shared"),
            128
        );
        assert_eq!(
            count_reference_work(&log, "reference pool handles borrowed"),
            1
        );
        assert_eq!(count_reference_work(&log, "reference dense cells"), 0);
    }
}

#[test]
fn native_read_only_pool_projects_before_escape_without_inventing_a_writer() {
    let artifact = reference_table(
        true,
        "{many: map(cart.picks as p, p.price), one: cart.primary.price}",
        "product.band",
        "'H'",
    );
    let plan = PolicyPlan::compile(&artifact, vec!["probe.result".into()].into());
    let fields = [
        ("id", Column::new(Values::Strs(&["x", "y"]))),
        ("price", Column::new(Values::I64(&[3, 7]))),
    ];
    let items = Column::new(Values::Struct {
        fields: &fields,
        len: 2,
    });
    let picks = Column::new(Values::Strs(&["y", "x", "y"]));
    let data = Columns::new(1)
        .column(
            "probe.use",
            Column::new(Values::Bool {
                bits: &[1],
                offset: 0,
            }),
        )
        .column(
            "product",
            Column::new(Values::List {
                offsets: &[0, 2],
                child: Dictionary::Column(&items),
            }),
        )
        .column(
            "cart.picks",
            Column::new(Values::List {
                offsets: &[0, 3],
                child: Dictionary::Column(&picks),
            }),
        )
        .column("cart.primary", Column::new(Values::Strs(&["y"])));
    for trace in [false, true] {
        let log = compare(&artifact, &plan, &data, trace);
        let count = |key| count_reference_work(&log, key);
        assert_eq!(count("policy rows inspected"), 0, "{log:?}");
        assert_eq!(count("reference independent parents"), 1, "{log:?}");
        assert_eq!(count("reference positions projected"), 4, "{log:?}");
        assert_eq!(count("reference requirement paths probed"), 1, "{log:?}");
        let projected = log
            .iter()
            .position(|e| matches!(e, Domain("reference projection parents", 1)))
            .unwrap();
        let escaped = log
            .iter()
            .position(|e| matches!(e, Domain("reference pool handles", 1)))
            .unwrap();
        assert!(projected < escaped);
        assert_eq!(count("ordered table cell"), 0);
        assert_eq!(count("private receiver"), 0);
        let (output, _) = plan.evaluate_columns(
            &artifact,
            &"main".into(),
            &data,
            &EvaluationContext::default(),
            trace,
        );
        let row = output.row(0);
        assert_eq!(
            row.to_value()["cart"]["read"],
            json!({"many":[7,3,7],"one":7})
        );
        row.dot_insert("cart.primary.price", json!(99).into());
        assert_eq!(row.to_value()["product"][1]["price"], 99);
        assert_eq!(row.to_value()["cart"]["picks"][2]["price"], 99);
    }
}

#[test]
fn absent_optional_links_and_absent_pools_do_not_require_row_hydration() {
    let artifact = reference_table(false, "1", "product.band", "'H'");
    let plan = PolicyPlan::compile(&artifact, vec!["probe.result".into()].into());
    let pools = [Variable::from(json!([{"id":"a","price":3}]))];
    let empty = [Variable::from(json!([]))];
    let used = Column::new(Values::Bool {
        bits: &[1],
        offset: 0,
    });
    let input = || Columns::new(1).column("probe.use", used);
    for columns in [
        input(),
        input().column("product", Column::new(Values::Any(&pools))),
        input().column("cart.picks", Column::new(Values::Any(&empty))),
    ] {
        let log = compare(&artifact, &plan, &columns, true);
        assert_eq!(
            count_reference_work(&log, "policy rows inspected"),
            0,
            "{log:?}"
        );
        assert_eq!(count_reference_work(&log, "reference pool handles"), 0);
        assert_eq!(
            count_reference_work(&log, "reference pool items indexed"),
            0
        );
    }
    let invalid = [Variable::from(json!([{"id":"a","price":false}]))];
    let bad_pool = input().column("product", Column::new(Values::Any(&invalid)));
    let log = compare(&artifact, &plan, &bad_pool, true);
    assert_eq!(count_reference_work(&log, "policy rows inspected"), 1);
    assert_eq!(
        count_reference_work(&log, "reference pool items indexed"),
        0
    );
    let bad = input().column("cart.primary", Column::new(Values::Strs(&["x"])));
    let log = compare(&artifact, &plan, &bad, true);
    assert_eq!(count_reference_work(&log, "policy rows inspected"), 1);
}

#[test]
fn selected_table_faults_and_reference_validation_keep_request_order() {
    let artifact = reference_table(
        true,
        "map(cart.picks as p, p.price)",
        "product.band",
        // Division by zero returns null. Adding zero then faults on the selected item.
        "(1 / (product.price - 9)) + 0",
    );
    let plan = PolicyPlan::compile(
        &artifact,
        vec!["product.band".into(), "probe.result".into()].into(),
    );
    let pools = [
        json!([{"id":"x","price":9},{"id":"y","price":2}]),
        json!([{"id":"x","price":3}]),
        json!([{"id":"other","price":9}]),
    ]
    .map(Variable::from);
    let picks = [json!(["x", "x"]), json!(["x"]), json!(["x"])].map(Variable::from);
    let input = Columns::new(3)
        .column(
            "probe.use",
            Column::new(Values::Bool {
                bits: &[7],
                offset: 0,
            }),
        )
        .column("product", Column::new(Values::Any(&pools)))
        .column("cart.picks", Column::new(Values::Any(&picks)));
    for trace in [false, true] {
        let log = compare(&artifact, &plan, &input, trace);
        assert_eq!(count_reference_work(&log, "policy rows inspected"), 1);
        let (out, docs) = plan.evaluate_columns(
            &artifact,
            &"main".into(),
            &input,
            &EvaluationContext::default(),
            trace,
        );
        assert!(matches!(
            out.errors[0].as_deref(),
            Some(crate::EvaluationError::Policy(
                EvaluationError::ExpressionFailed { block_id, .. }
            )) if block_id.as_ref() == "price"
        ));
        assert!(out.errors[1].is_none());
        assert!(matches!(
            out.errors[2].as_deref(),
            Some(crate::EvaluationError::Policy(
                EvaluationError::InputValidationFailed { .. }
            ))
        ));
        if trace {
            assert!(docs[0].is_none() && docs[1].is_some() && docs[2].is_none());
        }
        assert_eq!(pools[0].to_value()[0], json!({"id":"x","price":9}));
    }
}

#[test]
fn reference_selection_uses_converted_dates_and_validates_the_selected_suffix() {
    let artifact = document(json!({"blocks":[
        {"id":"model","type":"dataModel","props":{"data":{
            "name":"product","scope":"entity","properties":[
                {"id":"id","name":"id","type":"string"},
                {"id":"date","name":"when","type":"date"}
            ]
        }}},
        {"id":"cart","type":"dataModel","props":{"data":{
            "name":"cart","scope":"entity","properties":[
                {"id":"primary","name":"primary","type":"reference","target":"product"}
            ]
        }}},
        {"id":"due","type":"expression","props":{"data":{
            "key":"cart.result","value":"cart.primary.when"
        }}}
    ]}));
    let plan = PolicyPlan::compile(&artifact, vec!["cart.result".into()].into());
    let pools = [
        json!([{"id":"a","when":"2025-01-03"}]),
        json!([{"id":"a","when":"bad"}]),
        json!([{"id":"a"},{"id":"b","when":"2025-01-02"}]),
    ]
    .map(Variable::from);
    let primary = Column::new(Values::Strs(&["a", "a", "a"]));
    let flat = Columns::new(3)
        .column("product", Column::new(Values::Any(&pools)))
        .column("cart.primary", primary);
    let fields = [
        (
            "when",
            Column::with_validity(
                Values::Strs(&["2025-01-03", "bad", "", "2025-01-02"]),
                &[11],
                0,
            ),
        ),
        ("id", Column::new(Values::Strs(&["a", "a", "a", "b"]))),
    ];
    let products = Column::new(Values::Struct {
        fields: &fields,
        len: 4,
    });
    let native = Columns::new(3).column("cart.primary", primary).column(
        "product",
        Column::new(Values::List {
            child: Dictionary::Column(&products),
            offsets: &[0, 1, 2, 4],
        }),
    );
    for data in [&flat, &native] {
        let log = compare(&artifact, &plan, data, true);
        assert_eq!(
            count_reference_work(&log, "policy rows inspected"),
            2,
            "{log:?}"
        );
        assert_eq!(pools[0].to_value()[0]["when"], "2025-01-03");
    }
}

#[test]
fn cached_reference_layouts_reject_competing_raw_and_expanded_positions() {
    let artifact = reference_table(true, "cart.primary.price", "product.band", "'H'");
    let compile = || PolicyPlan::compile(&artifact, vec!["probe.result".into()].into());
    let context = EvaluationContext::default();
    let pools = [
        json!([{"id":"a","price":1},{"id":"b","price":7}]),
        json!([{"id":"a","price":2},{"id":"b","price":8}]),
    ]
    .map(Variable::from);
    let pool = Column::new(Values::Any(&pools));
    let left = Column::new(Values::Strs(&["a", "a"]));
    let active = Column::new(Values::Bool {
        bits: &[3],
        offset: 0,
    });
    for trace in [false, true] {
        let warm = compile();
        for bits in [0u64, 2, 1, 3, 0, 2] {
            let mask = [bits];
            let right = Column::with_validity(Values::Strs(&["b", "missing"]), &mask, 0);
            let fields = [("primary", left), ("primary", right)];
            let data = Columns::new(2)
                .column(
                    "cart",
                    Column::new(Values::Struct {
                        fields: &fields,
                        len: 2,
                    }),
                )
                .column("product", pool)
                .column("probe.use", active);
            for plan in [&warm, &compile()] {
                let log = compare(&artifact, plan, &data, trace);
                assert_eq!(
                    count_reference_work(&log, "policy rows inspected"),
                    2,
                    "{log:?}"
                );
                assert_eq!(
                    count_reference_work(&log, "reference pool items indexed"),
                    0
                );
                let (out, docs) =
                    plan.evaluate_columns(&artifact, &"main".into(), &data, &context, trace);
                let first = out.row(0).to_value();
                let expected = if bits & 1 == 0 { 1 } else { 7 };
                assert_eq!(first["cart"]["primary"]["price"], expected);
                assert_eq!(first["probe"]["result"]["observed"], expected);
                if bits & 2 == 0 {
                    assert_eq!(out.row(1).to_value()["cart"]["primary"]["id"], "a");
                } else {
                    assert!(matches!(
                        out.errors[1].as_deref(),
                        Some(crate::EvaluationError::Policy(
                            EvaluationError::InputValidationFailed { .. }
                        ))
                    ));
                    if trace {
                        assert!(docs[1].is_none());
                    }
                }
            }
        }
    }

    let members = [("primary", left)];
    let picks = [json!(["a"]), json!(["a"])].map(Variable::from);
    let bad = [json!(["b"]), json!(["missing"])].map(Variable::from);
    let bad_pool = [json!([]), json!([{"id":"other","price":5}])].map(Variable::from);
    let input = || {
        Columns::new(2)
            .column("product", pool)
            .column("probe.use", active)
    };
    let plan = compile();
    for bits in [0u64, 2, 3, 0] {
        let mask = [bits];
        let right = Column::with_validity(Values::Strs(&["b", "missing"]), &mask, 0);
        for data in [
            input()
                .column("cart.primary", left)
                .column("cart.primary", right),
            input()
                .column(
                    "cart",
                    Column::new(Values::Struct {
                        fields: &members,
                        len: 2,
                    }),
                )
                .column("cart.primary", right),
            input()
                .column("cart.primary", left)
                .column("cart.picks", Column::new(Values::Any(&picks)))
                .column(
                    "cart.picks",
                    Column::with_validity(Values::Any(&bad), &mask, 0),
                ),
            input().column("cart.primary", left).column(
                "product",
                Column::with_validity(Values::Any(&bad_pool), &mask, 0),
            ),
        ] {
            let log = compare(&artifact, &plan, &data, true);
            assert_eq!(
                count_reference_work(&log, "policy rows inspected"),
                2,
                "{log:?}"
            );
            assert_eq!(
                count_reference_work(&log, "reference pool items indexed"),
                0
            );
        }
    }
}

#[test]
fn cached_reference_slots_that_stop_lending_columns_are_not_absent() {
    use crate::compiled::input::Input;
    use crate::compiled::leaf::Leaf;
    use crate::compiled::runtime::InputSite;
    let artifact = reference_table(false, "1", "product.band", "'H'");
    let plan = PolicyPlan::compile(&artifact, vec!["probe.result".into()].into());
    let context = EvaluationContext::default();
    let products = [Variable::from(json!([{"id":"a","price":3}]))];
    let picks = [Variable::from(json!(["a"]))];
    let columns = Columns::new(1)
        .column("product", Column::new(Values::Any(&products)))
        .column("cart.primary", Column::new(Values::Strs(&["a"])))
        .column("cart.picks", Column::new(Values::Any(&picks)));
    let cache = InputSite::default();
    let (data, binding) = cache.bind(Input::native(&columns, &context), true, |raw, data| {
        plan.references.bind(raw, data).unwrap()
    });
    assert!(binding
        .select(&plan.references, &data, &mut [true], Default::default())
        .is_some());
    for name in ["product", "cart.primary", "cart.picks"] {
        let mut current = data.clone();
        let slot = current.fields.first_slot(name).unwrap();
        let value = current.fields[slot].1.materialize(0);
        *current.fields.leaf_mut(slot) = Leaf::Any(vec![value].into());
        assert!(
            binding
                .select(&plan.references, &current, &mut [true], Default::default())
                .is_none(),
            "{name}"
        );
    }
}

#[test]
fn named_pool_publication_retains_outer_aliases_and_isolates_every_request() {
    use std::rc::Rc;
    let context = EvaluationContext::default();
    let artifact = reference_table(false, "1", "product.band", "'H'");
    let goals: Vec<Arc<str>> = vec!["product.band".into(), "probe.result".into()];
    let plan = PolicyPlan::compile(&artifact, goals.clone().into());
    for (empty, linked) in [(true, true), (true, false), (false, true), (false, false)] {
        let original = if empty {
            json!([])
        } else {
            json!([{"id":"a","price":9}])
        };
        let pool = Variable::from(original.clone());
        let peer = if linked && empty {
            "cart.picks"
        } else {
            "mirror"
        };
        let input = Variable::from(json!({"probe":{"use":true}}));
        input.dot_insert("product", pool.clone());
        input.dot_insert(peer, pool.clone());
        if linked && !empty {
            input.dot_insert("cart.picks", json!(["a", "a"]).into());
        }
        let check = |row: &Variable| {
            let products = row.dot("product").unwrap().as_array().unwrap();
            let alias = row.dot(peer).unwrap().as_array().unwrap();
            assert!(Rc::ptr_eq(&products, &alias));
            assert!(!Rc::ptr_eq(&products, &pool.as_array().unwrap()));
            assert_eq!(products.borrow().len(), usize::from(!empty));
            if !empty {
                assert_eq!(row.to_value()["product"][0]["band"], "H");
                assert_eq!(row.to_value()["mirror"][0]["band"], "H");
                if linked {
                    products.borrow()[0].dot_insert("price", json!(21).into());
                    assert_eq!(row.to_value()["cart"]["picks"][0]["price"], 21);
                    assert_eq!(row.to_value()["cart"]["picks"][1]["price"], 21);
                }
            }
            products.borrow_mut().push(json!({"id":"new"}).into());
            assert_eq!(alias.borrow().last().unwrap().to_value()["id"], "new");
            if linked && !empty {
                assert_eq!(
                    row.dot("cart.picks")
                        .unwrap()
                        .as_array()
                        .unwrap()
                        .borrow()
                        .len(),
                    2
                );
            }
            assert_eq!(pool.to_value(), original);
        };
        for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
            // Keep the actual caller handles. Reconstructing a request
            // with Columns::row would clone each Any column separately.
            let request = EvaluateRequest {
                input: input.clone(),
                goals: goals.clone(),
                policy_path: "main".into(),
                trace,
            };
            inspect::record_columns();
            let single = plan
                .requests(&artifact, [&request], &context, enhanced)
                .pop()
                .unwrap()
                .unwrap();
            let log = inspect::columns();
            assert_eq!(
                count_reference_work(&log, "policy rows inspected"),
                0,
                "{log:?}"
            );
            assert_eq!(
                count_reference_work(&log, "reference independent parents"),
                0,
                "{log:?}"
            );
            assert_eq!(
                count_reference_work(&log, "named array receivers retained"),
                1,
                "{log:?}"
            );
            assert_eq!(
                count_reference_work(&log, "ordered table cell"),
                usize::from(!empty)
            );
            assert_eq!(
                count_reference_work(&log, "private receiver"),
                usize::from(!empty)
            );
            if !linked {
                assert_eq!(
                    count_reference_work(&log, "reference pool items indexed"),
                    0
                );
            }
            let document = || {
                single
                    .trace
                    .as_ref()
                    .and_then(|t| t.as_v1())
                    .map(|t| t.to_value())
            };
            let before = document();
            assert_eq!(before.is_some(), trace);
            check(&single.output);
            assert_eq!(document(), before);
            let ordinary = EvaluateRequest {
                input: json!({
                    "probe":{"use":false},
                    "product":[{"id":"b","price":1}],
                    "cart":{"picks":["b","b"]}
                })
                .into(),
                goals: goals.clone(),
                policy_path: "main".into(),
                trace,
            };
            let batch = plan.requests(
                &artifact,
                [&request, &ordinary, &request],
                &context,
                enhanced,
            );
            check(&batch[0].as_ref().unwrap().output);
            let middle = batch[1].as_ref().unwrap().output.to_value();
            assert_eq!(middle["product"][0]["band"], "L");
            assert_eq!(middle["cart"]["picks"][1]["band"], "L");
            check(&batch[2].as_ref().unwrap().output);
            let pools = [pool.clone()];
            let picks = [Variable::from(json!(["a", "a"]))];
            let mut columns = Columns::new(1)
                .column(
                    "probe.use",
                    Column::new(Values::Bool {
                        bits: &[1],
                        offset: 0,
                    }),
                )
                .column("product", Column::new(Values::Any(&pools)))
                .column(peer, Column::new(Values::Any(&pools)));
            if linked && !empty {
                columns = columns.column("cart.picks", Column::new(Values::Any(&picks)));
            }
            let (out, _) =
                plan.evaluate_columns(&artifact, &"main".into(), &columns, &context, trace);
            assert!(out.errors[0].is_none(), "{:?}", out.errors);
            check(&out.row(0));
        }
    }
}

#[test]
fn competing_reference_labels_keep_unrelated_pool_aliases_on_cold_and_warm_inputs() {
    use std::rc::Rc;
    let artifact = reference_table(true, "cart.primary.price", "product.band", "'H'");
    let goals: Vec<Arc<str>> = vec!["product.band".into(), "probe.result".into()];
    let compile = || PolicyPlan::compile(&artifact, goals.clone().into());
    let context = EvaluationContext::default();
    let original = json!([{"id":"a","price":9},{"id":"b","price":8}]);
    let pool = Variable::from(original.clone());
    let pools = [pool.clone(), pool.clone()];
    let first = |pool: &Variable| pool.as_array().unwrap().borrow()[0].clone();
    let items = [first(&pool), first(&pool)];
    let links = [Variable::from(json!(["a"])), Variable::from(json!(["b"]))];
    let left = Column::new(Values::Strs(&["a", "a"]));
    for trace in [false, true] {
        let warm = compile();
        for bits in [0u64, 2, 1, 3, 0] {
            let mask = [bits];
            let right = Column::with_validity(Values::Strs(&["b", "missing"]), &mask, 0);
            let fields = [("primary", left), ("primary", right)];
            let base = Columns::new(2)
                .column(
                    "cart",
                    Column::new(Values::Struct {
                        fields: &fields,
                        len: 2,
                    }),
                )
                .column("product", Column::new(Values::Any(&pools)))
                .column("mirror", Column::new(Values::Any(&pools)))
                .column("other.item", Column::new(Values::Any(&items)))
                .column(
                    "probe.use",
                    Column::new(Values::Bool {
                        bits: &[3],
                        offset: 0,
                    }),
                );
            let blocked = base.clone().column("product.ignored", left);
            let inherited = blocked
                .clone()
                .column("cart.picks", Column::new(Values::Any(&links)))
                .column("other.ids", Column::new(Values::Any(&links)));
            for (columns, linked) in [(&base, false), (&blocked, false), (&inherited, true)] {
                for plan in [&warm, &compile()] {
                    inspect::record_columns();
                    let (out, traces) =
                        plan.evaluate_columns(&artifact, &"main".into(), columns, &context, trace);
                    let log = inspect::columns();
                    assert_eq!(count_reference_work(&log, "policy rows inspected"), 2);
                    assert_eq!(
                        count_reference_work(&log, "reference pool items indexed"),
                        0
                    );
                    let valid = if bits & 2 == 0 { 2 } else { 1 };
                    assert_eq!(
                        count_reference_work(&log, "reference object receivers isolated"),
                        valid
                    );
                    assert_eq!(
                        count_reference_work(&log, "reference list receivers isolated"),
                        valid * usize::from(linked)
                    );
                    assert_eq!(
                        count_reference_work(&log, "ordered table cell"),
                        valid * 2,
                        "{log:?}"
                    );
                    for row in 0..2 {
                        let id = if bits & (1 << row) == 0 {
                            "a"
                        } else {
                            ["b", "missing"][row]
                        };
                        // Build the oracle from a fresh shared graph. Copying
                        // individual columns would lose both aliases.
                        let source = Variable::from(original.clone());
                        let request = Variable::empty_object();
                        request.dot_insert("cart.primary", json!(id).into());
                        request.dot_insert("product", source.clone());
                        request.dot_insert("mirror", source.clone());
                        request.dot_insert("other.item", first(&source));
                        request.dot_insert("probe.use", json!(true).into());
                        if linked {
                            let list = Variable::from(links[row].to_value());
                            request.dot_insert("cart.picks", list.clone());
                            request.dot_insert("other.ids", list);
                        }
                        let expected = artifact.base().evaluate(
                            &EvaluateRequest {
                                input: request,
                                policy_path: "main".into(),
                                goals: goals.clone(),
                                trace,
                            },
                            false,
                            None,
                        );
                        if id == "missing" {
                            let failure = expected.err().unwrap();
                            assert!(matches!(out.errors[row].as_deref(),
                                Some(crate::EvaluationError::Policy(e)) if e.to_string() == failure.to_string()));
                            if trace {
                                assert!(traces[row].is_none());
                            }
                            continue;
                        }
                        assert!(out.errors[row].is_none(), "{:?}", out.errors);
                        assert_eq!(traces.get(row).and_then(Option::as_ref).is_some(), trace);
                        let actual = out.row(row);
                        assert_eq!(actual.to_value(), expected.unwrap().output.to_value());
                        let products = actual.dot("product").unwrap().as_array().unwrap();
                        let mirror = actual.dot("mirror").unwrap().as_array().unwrap();
                        assert!(Rc::ptr_eq(&products, &mirror));
                        assert!(!Rc::ptr_eq(&products, &pool.as_array().unwrap()));
                        assert_eq!(actual.to_value()["other"]["item"]["band"], "H");
                        if linked {
                            let ids = actual.dot("other.ids").unwrap().as_array().unwrap();
                            let picks = actual.dot("cart.picks").unwrap().as_array().unwrap();
                            assert!(Rc::ptr_eq(&ids, &picks));
                            assert_eq!(ids.borrow()[0].to_value()["band"], "H");
                            assert_eq!(links[row].to_value(), [json!(["a"]), json!(["b"])][row]);
                        }
                        actual.dot_insert("other.item.price", json!(17).into());
                        assert_eq!(mirror.borrow()[0].to_value()["price"], 17);
                        products.borrow_mut().push(Variable::Null);
                        assert_eq!(mirror.borrow().len(), 3);
                        assert_eq!(pool.to_value(), original);
                    }
                }
            }
        }
    }
}

#[test]
fn shared_id_lists_hydrate_in_place_only_within_the_selected_request() {
    use std::rc::Rc;
    let artifact = reference_table(false, "1", "product.band", "'H'");
    let goals: Vec<Arc<str>> = vec!["product.band".into(), "probe.result".into()];
    let plan = PolicyPlan::compile(&artifact, goals.clone().into());
    let context = EvaluationContext::default();
    let request = |trace| {
        let input = Variable::from(json!({"product":[{"id":"a","price":9}],"probe":{"use":true}}));
        let ids = Variable::from(json!(["a"]));
        input.dot_insert("cart.picks", ids.clone());
        input.dot_insert("mirror", ids);
        EvaluateRequest {
            input,
            policy_path: "main".into(),
            goals: goals.clone(),
            trace,
        }
    };
    let original = request(false).input;
    let ids = original.dot("cart.picks").unwrap();
    let pool = original.dot("product").unwrap();
    let check = |actual: &Variable| {
        let picks = actual.dot("cart.picks").unwrap().as_array().unwrap();
        let mirror = actual.dot("mirror").unwrap().as_array().unwrap();
        assert!(Rc::ptr_eq(&picks, &mirror));
        assert!(!Rc::ptr_eq(&picks, &ids.as_array().unwrap()));
        assert_eq!(picks.borrow().len(), 1);
        assert_eq!(
            mirror.borrow()[0].to_value(),
            json!({"id":"a","price":9,"band":"H"})
        );
        mirror.borrow()[0].dot_insert("price", json!(57).into());
        assert_eq!(actual.to_value()["product"][0]["price"], 57);
        picks.borrow_mut().push(Variable::Null);
        assert_eq!(mirror.borrow().len(), 2);
        assert_eq!(ids.to_value(), json!(["a"]));
        assert_eq!(pool.to_value(), json!([{"id":"a","price":9}]));
    };
    for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
        let expected = artifact
            .base()
            .evaluate(&request(trace), enhanced, None)
            .unwrap()
            .output
            .to_value();
        let req = EvaluateRequest {
            input: original.clone(),
            goals: goals.clone(),
            policy_path: "main".into(),
            trace,
        };
        for inputs in [vec![&req], vec![&req, &req]] {
            let batch = plan.requests(&artifact, inputs, &context, enhanced);
            for result in batch {
                let result = result.unwrap();
                assert_eq!(result.output.to_value(), expected);
                assert_eq!(result.trace.is_some(), trace);
                check(&result.output);
            }
        }
        let pools = [pool.clone(), pool.clone(), pool.clone(), pool.clone()];
        let picks = [
            ids.clone(),
            json!(["missing"]).into(),
            json!(["a"]).into(),
            ids.clone(),
        ];
        let mirrors = [
            ids.clone(),
            Variable::Null,
            json!(["different"]).into(),
            ids.clone(),
        ];
        let columns = Columns::new(4)
            .column("product", Column::new(Values::Any(&pools)))
            .column("cart.picks", Column::new(Values::Any(&picks)))
            .column("mirror", Column::new(Values::Any(&mirrors)))
            .column(
                "probe.use",
                Column::new(Values::Bool {
                    bits: &[15],
                    offset: 0,
                }),
            );
        inspect::record_columns();
        let (out, traces) = plan.tile(
            &artifact,
            &"main".into(),
            crate::compiled::input::Input::native(&columns, &context),
            crate::compiled::runtime::Options {
                trace,
                enhanced,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        let count = |op| count_reference_work(&log, op);
        assert_eq!(count("reference shared ID lists"), 2, "{log:?}");
        assert_eq!(count("reference list receivers isolated"), 2, "{log:?}");
        assert_eq!(count("reference ID sibling probes"), 3);
        assert_eq!(count("policy rows inspected"), 3);
        assert_eq!(count("reference independent parents"), 1, "{log:?}");
        assert_eq!(count("ordered table cell"), 3);
        assert!(matches!(
            out.errors[1].as_deref(),
            Some(crate::EvaluationError::Policy(
                EvaluationError::InputValidationFailed { .. }
            ))
        ));
        if trace {
            assert!(traces[1].is_none());
        }
        for row in [0, 3] {
            assert!(out.errors[row].is_none(), "{:?}", out.errors);
            let actual = out.row(row);
            assert_eq!(actual.to_value(), expected);
            check(&actual);
        }
        assert_eq!(out.row(2).to_value()["mirror"], json!(["different"]));
        assert_eq!(out.row(2).to_value()["cart"]["picks"][0]["band"], "H");

        let other = Variable::empty_object();
        other.dot_insert("nested.ids", ids.clone());
        let entries = [other];
        let hidden = Columns::new(1)
            .column("product", Column::new(Values::Any(&pools[..1])))
            .column("cart.picks", Column::new(Values::Any(&picks[..1])))
            .column("other", Column::new(Values::Any(&entries)))
            .column(
                "probe.use",
                Column::new(Values::Bool {
                    bits: &[1],
                    offset: 0,
                }),
            );
        inspect::record_columns();
        let (out, _) = plan.evaluate_columns(&artifact, &"main".into(), &hidden, &context, trace);
        let log = inspect::columns();
        assert_eq!(count_reference_work(&log, "reference shared ID lists"), 1);
        assert!(out.errors[0].is_none(), "{:?}", out.errors);
        let actual = out.row(0);
        let list = actual.dot("cart.picks").unwrap().as_array().unwrap();
        let peer = actual.dot("other.nested.ids").unwrap().as_array().unwrap();
        assert!(Rc::ptr_eq(&list, &peer));
        assert_eq!(peer.borrow()[0].to_value()["band"], "H");
        assert_eq!(entries[0].to_value(), json!({"nested":{"ids":["a"]}}));
    }
}

#[test]
fn reference_hydration_keeps_opaque_ancestors_and_surviving_layer_children() {
    use std::rc::Rc;
    let artifact = reference_table(true, "cart.primary.price", "product.band", "'H'");
    let goals: Vec<Arc<str>> = vec!["product.band".into(), "probe.result".into()];
    let plan = PolicyPlan::compile(&artifact, goals.clone().into());
    let context = EvaluationContext::default();
    let make_input = |layered| {
        let cart = Variable::from(json!({"primary":"a","picks":["a","a"]}));
        let input = Variable::from(json!({"product":[{"id":"a","price":9}],"probe":{"use":true}}));
        input.dot_insert("cart", cart.clone());
        if layered {
            input.dot_insert("cart.detail.label", json!(42).into());
        } else {
            input.dot_insert("mirror", cart.clone());
        }
        input.dot_insert("other.ids", cart.dot("picks").unwrap());
        input
    };
    for layered in [false, true] {
        let source = make_input(false);
        let cart = source.dot("cart").unwrap();
        let ids = cart.dot("picks").unwrap();
        let products = [source.dot("product").unwrap()];
        let carts = [cart.clone()];
        let aliases = [ids.clone()];
        let detail = [Variable::from(json!({"literal.key":true}))];
        let null = [Variable::Null];
        let mut columns = Columns::new(1)
            .column("product", Column::new(Values::Any(&products)))
            .column(
                "probe.use",
                Column::new(Values::Bool {
                    bits: &[1],
                    offset: 0,
                }),
            )
            .column("cart", Column::new(Values::Any(&carts)));
        columns = if layered {
            columns
                .column("cart.detail", Column::new(Values::Any(&detail)))
                .column("cart.detail.label", Column::new(Values::I64(&[42])))
                .column(r"cart.detail.\flag", Column::new(Values::Any(&null)))
                .column(
                    "cart.detail.absent",
                    Column::with_validity(Values::Any(&null), &[0], 0),
                )
        } else {
            columns.column("mirror", Column::new(Values::Any(&carts)))
        };
        let columns = columns.column("other.ids", Column::new(Values::Any(&aliases)));
        for trace in [false, true] {
            let oracle = make_input(layered);
            if layered {
                let expected = Variable::from(json!({"literal.key":true}));
                expected.dot_insert("label", json!(42).into());
                expected.dot_insert(r"\flag", Variable::Null);
                oracle.dot_insert("cart.detail", expected);
            }
            let expected = artifact
                .base()
                .evaluate(
                    &EvaluateRequest {
                        input: oracle,
                        policy_path: "main".into(),
                        goals: goals.clone(),
                        trace,
                    },
                    false,
                    None,
                )
                .unwrap()
                .output
                .to_value();
            inspect::record_columns();
            let (out, _) =
                plan.evaluate_columns(&artifact, &"main".into(), &columns, &context, trace);
            let log = inspect::columns();
            assert_eq!(count_reference_work(&log, "policy rows inspected"), 1);
            assert_eq!(
                count_reference_work(&log, "reference list receivers isolated"),
                1
            );
            assert_eq!(
                count_reference_work(&log, "reference object receivers isolated"),
                1
            );
            assert!(count_reference_work(&log, "input alias cells") > 0);
            assert!(out.errors[0].is_none(), "{:?}", out.errors);
            let actual = out.row(0);
            assert_eq!(actual.to_value(), expected);
            if layered {
                let fields = actual.dot("cart.detail").unwrap().as_object().unwrap();
                let keys: Vec<_> = fields
                    .borrow()
                    .keys()
                    .map(|k| k.as_str().to_owned())
                    .collect();
                assert_eq!(keys, ["literal.key", "label", r"\flag"]);
            } else {
                assert!(Rc::ptr_eq(
                    &actual.dot("cart").unwrap().as_object().unwrap(),
                    &actual.dot("mirror").unwrap().as_object().unwrap(),
                ));
            }
            actual.dot_insert("cart.primary.price", json!(88).into());
            assert_eq!(actual.to_value()["other"]["ids"][1]["price"], 88);
            let picks = actual.dot("cart.picks").unwrap().as_array().unwrap();
            picks.borrow_mut().pop();
            assert_eq!(
                actual
                    .dot("other.ids")
                    .unwrap()
                    .as_array()
                    .unwrap()
                    .borrow()
                    .len(),
                1
            );
            assert_eq!(cart.to_value(), json!({"primary":"a","picks":["a","a"]}));
            assert_eq!(detail[0].to_value(), json!({"literal.key":true}));
        }
    }
}

#[test]
fn repeated_id_buffer_between_reference_paths_uses_declaration_order() {
    use std::rc::Rc;
    let artifact = document(json!({"blocks":[
        {"id":"product","type":"dataModel","props":{"data":{
            "name":"product","scope":"entity","properties":[{"id":"id","name":"id","type":"string"}]
        }}},
        {"id":"alternate","type":"dataModel","props":{"data":{
            "name":"alternate","scope":"entity","properties":[{"id":"id","name":"id","type":"string"}]
        }}},
        {"id":"cart","type":"dataModel","props":{"data":{
            "name":"cart","scope":"entity","properties":[
                {"id":"picks","name":"picks","type":"reference","target":"product","array":true},
                {"id":"more","name":"more","type":"reference","target":"alternate","array":true}
            ]
        }}},
        {"id":"report","type":"expression","props":{"data":{"key":"result","value":"1"}}}
    ]}));
    let plan = PolicyPlan::compile(&artifact, vec!["result".into()].into());
    let context = EvaluationContext::default();
    let products = [Variable::from(json!([{"id":"a","from":1}]))];
    let alternate = [Variable::from(json!([{"id":"a","from":2}]))];
    let shared = [Variable::from(json!(["a"]))];
    let fresh = [Variable::from(json!(["a"]))];
    for repeated in [false, true, false, true] {
        let more = if repeated { &shared } else { &fresh };
        let data = Columns::new(1)
            .column("cart.more", Column::new(Values::Any(more)))
            .column("alternate", Column::new(Values::Any(&alternate)))
            .column("product", Column::new(Values::Any(&products)))
            .column("cart.picks", Column::new(Values::Any(&shared)));
        inspect::record_columns();
        let (out, _) = plan.evaluate_columns(&artifact, &"main".into(), &data, &context, true);
        let log = inspect::columns();
        assert_eq!(
            count_reference_work(&log, "policy rows inspected"),
            usize::from(repeated)
        );
        assert_eq!(
            count_reference_work(&log, "reference list receivers isolated"),
            usize::from(repeated)
        );
        if !repeated {
            // Two distinct sole arrays need a single probe of the two
            // physical pool cells and no traversal of their children.
            assert_eq!(count_reference_work(&log, "reference ID sibling probes"), 1);
            assert_eq!(
                count_reference_work(&log, "reference ID handles visited"),
                2
            );
        }
        assert!(out.errors[0].is_none(), "{:?}", out.errors);
        let row = out.row(0);
        let ids = Variable::from(json!(["a"]));
        let source = Variable::from(json!({
            "product":[{"id":"a","from":1}],"alternate":[{"id":"a","from":2}]
        }));
        source.dot_insert("cart.picks", ids.clone());
        source.dot_insert(
            "cart.more",
            if repeated { ids } else { json!(["a"]).into() },
        );
        let expected = artifact
            .base()
            .evaluate(
                &EvaluateRequest {
                    input: source,
                    policy_path: "main".into(),
                    goals: vec!["result".into()],
                    trace: true,
                },
                false,
                None,
            )
            .unwrap();
        assert_eq!(row.to_value(), expected.output.to_value());
        let first = row.dot("cart.picks").unwrap().as_array().unwrap();
        let second = row.dot("cart.more").unwrap().as_array().unwrap();
        assert_eq!(Rc::ptr_eq(&first, &second), repeated);
        assert_eq!(
            second.borrow()[0].to_value()["from"],
            if repeated { 1 } else { 2 }
        );
        assert_eq!(shared[0].to_value(), json!(["a"]));
        assert_eq!(fresh[0].to_value(), json!(["a"]));
    }
}

#[test]
fn hydrated_pool_items_follow_redirects_before_and_after_a_list_is_resolved() {
    use crate::compiled::policy::artifact::StoreOps;
    use crate::policy::queries::scope::ReferenceField;
    use crate::policy::refs::RefPoolIndex;
    use std::rc::Rc;

    for first in [true, false] {
        let owner = Variable::from(json!({"id":"a","primary":"b"}));
        let ids = Variable::from(json!(["a", "a"]));
        let mut store = Variable::from(json!({"vendor":[{"id":"b","price":4}]}));
        store.dot_insert("product", Variable::from_array(vec![owner.clone()]));
        store.dot_insert("account", owner.clone());
        store.dot_insert("cart.picks", ids.clone());
        store.dot_insert("mirror", ids.clone());
        let original = store.clone();
        let index = RefPoolIndex::from_input(&store, ["product".into(), "vendor".into()]);
        let mut fields = [
            ReferenceField {
                path: "account.primary".into(),
                target: "vendor".into(),
                array: false,
            },
            ReferenceField {
                path: "cart.picks".into(),
                target: "product".into(),
                array: true,
            },
        ];
        if !first {
            fields.reverse();
        }
        let _ = store.hydrate_references(&fields, &index);
        let current = store.dot("account").unwrap().as_object().unwrap();
        let picks = store.dot("cart.picks").unwrap().as_array().unwrap();
        let products = store.dot("product").unwrap().as_array().unwrap();
        assert!(Rc::ptr_eq(
            &current,
            &products.borrow()[0].as_object().unwrap()
        ));
        assert!(Rc::ptr_eq(
            &picks,
            &store.dot("mirror").unwrap().as_array().unwrap()
        ));
        for item in picks.borrow().iter() {
            assert!(Rc::ptr_eq(&current, &item.as_object().unwrap()));
            assert_eq!(item.to_value()["primary"]["price"], 4);
        }
        assert_eq!(original.to_value()["cart"]["picks"], json!(["a", "a"]));
        assert_eq!(original.to_value()["account"]["primary"], "b");
    }
}

// A reference may target one of the receiver's own ancestors, even
// though the input object graph is acyclic. The row evaluator can create
// a cycle in this case. Exercise the compiled adapters directly.
fn back_edge_table(array: bool) -> EvalArtifact {
    let read = if array { "cart.picks" } else { "cart.primary" };
    document(json!({"blocks":[
        {"id":"product","type":"dataModel","props":{"data":{
            "name":"product","scope":"entity","properties":[
                {"id":"id","name":"id","type":"string"}
            ]
        }}},
        {"id":"cart","type":"dataModel","props":{"data":{
            "name":"cart","scope":"entity","properties":[
                {"id":"picks","name":"picks","type":"reference","target":"product",
                 "array":true,"optional":true},
                {"id":"primary","name":"primary","type":"reference","target":"product",
                 "array":false,"optional":true}
            ]
        }}},
        {"id":"probe","type":"dataModel","props":{"data":{
            "name":"probe","scope":"entity","properties":[
                {"id":"use","name":"use","type":"boolean"}
            ]
        }}},
        {"id":"report","type":"decisionTable","props":{"data":{
            "hitPolicy":"first","inputs":[{"id":"i","name":"","field":"probe.use"}],
            "outputs":[{"id":"out","name":"","field":"probe.result"}],
            "rules":[{"_id":"active","i":"true","out":read}]
        }}}
    ]}))
}

fn back_edge_source(array: bool, count: usize) -> Variable {
    let item = Variable::from(json!({"id":"a"}));
    let source = Variable::from(json!({"probe":{"use":true}}));
    source.dot_insert("product", Variable::from_array(vec![item.clone()]));
    if array {
        let ids = Variable::from_array(vec![Variable::from(json!("a")); count]);
        item.dot_insert("saved", ids.clone());
        source.dot_insert("cart.picks", ids);
    } else {
        item.dot_insert("primary", json!("a").into());
        source.dot_insert("cart", item);
    }
    source
}

// Reachability is iterative and cycle-safe. Always do this before any
// serialization, trace capture or value comparison of the hydrated graph.
fn check_back_edge(row: &Variable, array: bool, count: usize) -> Variable {
    use std::rc::Rc;
    let product = row.dot("product").unwrap().as_array().unwrap().borrow()[0].clone();
    let owner = product.as_object().unwrap();
    let picked = if array {
        let picks = row.dot("cart.picks").unwrap().as_array().unwrap();
        let saved = product.dot("saved").unwrap().as_array().unwrap();
        assert!(Rc::ptr_eq(&picks, &saved));
        let entries = picks.borrow();
        assert_eq!(entries.len(), count);
        let first = entries[0].as_object().unwrap();
        assert!(entries
            .iter()
            .all(|entry| Rc::ptr_eq(&entry.as_object().unwrap(), &first)));
        entries[0].clone()
    } else {
        assert!(Rc::ptr_eq(
            &row.dot("cart").unwrap().as_object().unwrap(),
            &owner
        ));
        row.dot("cart.primary").unwrap()
    };
    assert!(!picked.reaches_any(&[Rc::as_ptr(&owner).cast()]));
    if array {
        let raw = picked.dot("saved").unwrap().as_array().unwrap();
        let current = product.dot("saved").unwrap().as_array().unwrap();
        assert!(!Rc::ptr_eq(&raw, &current));
        assert_eq!(raw.borrow().len(), count);
        assert!(raw.borrow().iter().all(|id| id.as_str() == Some("a")));
    } else {
        assert_eq!(picked.dot("primary").unwrap().as_str(), Some("a"));
    }
    product
}

#[test]
fn flat_pool_proofs_follow_current_contents_and_leave_undeclared_aliases_visible() {
    let artifact = back_edge_table(true);
    let plan = PolicyPlan::compile(&artifact, vec!["probe.result".into()].into());
    let context = EvaluationContext::default();
    let ids = Variable::from(json!(["a"]));
    let links = [ids.clone()];
    let item = Variable::from(json!({"id":"a", "extra":1}));
    let products = [Variable::from_array(vec![item.clone()])];
    let picks = Column::new(Values::Any(&links));
    let extra: Vec<_> = (0..63).map(|i| format!("extra{i}")).collect();
    // The same item, column and plan are reused even when an undeclared
    // member starts or stops reaching the ID list.
    for (trace, reversed) in [(false, false), (true, true)] {
        for (saved, masked, alias, handles) in [
            (Variable::Null, false, false, 1),
            (ids.clone(), false, true, 3),
            (Variable::from_array(Vec::new()), false, false, 3),
            (Variable::Null, true, false, 2),
            (Variable::Null, false, false, 1),
        ] {
            item.dot_insert("saved", saved);
            let pool = if masked {
                Column::with_validity(Values::Any(&products), &[1], 0)
            } else {
                Column::new(Values::Any(&products))
            };
            let base = Columns::new(1).column(
                "probe.use",
                Column::new(Values::Bool {
                    bits: &[1],
                    offset: 0,
                }),
            );
            let columns = if reversed {
                let mut fields = base.column("cart.picks", picks);
                for name in &extra {
                    fields = fields.column(name, Column::new(Values::I64(&[9])));
                }
                fields.column("product", pool)
            } else {
                base.column("product", pool).column("cart.picks", picks)
            };
            inspect::record_columns();
            let (out, traces) =
                plan.evaluate_columns(&artifact, &"main".into(), &columns, &context, trace);
            let log = inspect::columns();
            let work = |name| count_reference_work(&log, name);
            assert_eq!(work("reference ID handles visited"), handles, "{log:?}");
            assert_eq!(work("reference shared ID lists"), usize::from(alias));
            assert_eq!(work("policy rows inspected"), usize::from(alias));
            assert!(out.errors[0].is_none(), "{:?}", out.errors);
            assert_eq!(traces.first().is_some_and(Option::is_some), trace);
            let row = out.row(0);
            if alias {
                check_back_edge(&row, true, 1);
            } else {
                assert_eq!(row.to_value()["cart"]["picks"][0]["id"], "a");
            }
            assert_eq!(ids.to_value(), json!(["a"]));
        }
    }

    // A rejected cell cannot establish a proof for the rest of the slice.
    let pools = [products[0].clone(), Variable::Bool(true)];
    let links = [ids.clone(), ids];
    let columns = Columns::new(2)
        .column("product", Column::new(Values::Any(&pools)))
        .column("cart.picks", Column::new(Values::Any(&links)))
        .column(
            "probe.use",
            Column::new(Values::Bool {
                bits: &[3],
                offset: 0,
            }),
        );
    inspect::record_columns();
    let (out, _) = plan.evaluate_columns(&artifact, &"main".into(), &columns, &context, false);
    let log = inspect::columns();
    assert_eq!(
        count_reference_work(&log, "reference ID handles visited"),
        2
    );
    assert!(out.errors[0].is_none());
    assert!(out.errors[1].is_some());
}

#[test]
fn reference_back_edges_share_predecessors_and_never_escape_as_cycles() {
    use crate::compiled::input::Input;
    use crate::compiled::policy::validator::DateTexts;
    use std::rc::Rc;
    let context = EvaluationContext::default();
    let texts = DateTexts::remembered(context.timezone());
    let goals: Vec<Arc<str>> = vec!["probe.result".into()];
    for array in [true, false] {
        let artifact = back_edge_table(array);
        let plan = PolicyPlan::compile(&artifact, goals.clone().into());
        let mut baseline = None;
        let sizes: &[usize] = if array { &[1, 256] } else { &[1] };
        for &count in sizes {
            let source = back_edge_source(array, count);
            inspect::record_columns();
            let weak = {
                let (store, _edits) = plan.inputs.validated(&artifact, &source, &texts).unwrap();
                let item = check_back_edge(&store, array, count);
                Rc::downgrade(&item.as_object().unwrap())
            };
            assert!(weak.upgrade().is_none());
            let log = inspect::columns();
            let amount = |name| count_reference_work(&log, name);
            assert_eq!(amount("reference cycle edges frozen"), count);
            assert_eq!(amount("reference item versions bound"), count);
            assert_eq!(amount("reference prior edits probed"), 0);
            let work = amount("reference hydration handles visited");
            assert!(work > 0);
            assert_eq!(*baseline.get_or_insert(work), work);
        }

        let count = if array { 3 } else { 1 };
        let source = back_edge_source(array, count);
        let original = source.to_value();
        let path = if array { "cart.picks" } else { "cart.primary" };
        let expected = if array {
            Value::Array(vec![json!({"id":"a","saved":["a","a","a"]}); count])
        } else {
            json!({"id":"a","primary":"a"})
        };
        let check = |row: &Variable| {
            check_back_edge(row, array, count);
            assert_eq!(row.dot(path).unwrap().to_value(), expected);
            assert_eq!(row.dot("probe.result").unwrap().to_value(), expected);
        };
        let products = [source.dot("product").unwrap()];
        let cart = [source.dot("cart").unwrap()];
        let items = [products[0].as_array().unwrap().borrow()[0].clone()];
        let links = [source.dot(path).unwrap()];
        let fields = [
            ("id", Column::new(Values::Strs(&["a"]))),
            ("saved", Column::new(Values::Any(&links))),
        ];
        let records = Column::new(Values::Struct {
            fields: &fields,
            len: 1,
        });
        let base = || {
            Columns::new(1).column(
                "probe.use",
                Column::new(Values::Bool {
                    bits: &[1],
                    offset: 0,
                }),
            )
        };
        let opaque = base()
            .column("product", Column::new(Values::Any(&products)))
            .column("cart", Column::new(Values::Any(&cart)));
        let flat = array.then(|| {
            base()
                .column("product", Column::new(Values::Any(&products)))
                .column("cart.picks", Column::new(Values::Any(&links)))
        });
        let native = base().column(
            "product",
            Column::new(Values::List {
                child: if array {
                    Dictionary::Column(&records)
                } else {
                    Dictionary::Any(&items)
                },
                offsets: &[0, 1],
            }),
        );
        let native = if array {
            native.column("cart.picks", Column::new(Values::Any(&links)))
        } else {
            native.column("cart", Column::new(Values::Any(&cart)))
        };

        // The untraced passes precede the ordered table's deep trace
        // capture. No oracle here should ever invoke V1 hydration.
        for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
            let req = EvaluateRequest {
                input: back_edge_source(array, count),
                policy_path: "main".into(),
                goals: goals.clone(),
                trace,
            };
            for requests in [vec![&req], vec![&req, &req]] {
                let results = plan.requests(&artifact, requests, &context, enhanced);
                for result in results {
                    let result = result.unwrap();
                    check(&result.output);
                    assert_eq!(result.trace.is_some(), trace);
                }
            }
            assert_eq!(req.input.to_value(), original);
            for columns in [&opaque, &native].into_iter().chain(flat.iter()) {
                inspect::record_columns();
                let (out, traces) = plan.tile(
                    &artifact,
                    &"main".into(),
                    Input::native(columns, &context),
                    Options {
                        trace,
                        enhanced,
                        ..Default::default()
                    },
                );
                let log = inspect::columns();
                assert_eq!(count_reference_work(&log, "policy rows inspected"), 1);
                assert_eq!(
                    count_reference_work(&log, "reference cycle edges frozen"),
                    count
                );
                if array && !std::ptr::eq(columns, &opaque) {
                    assert_eq!(
                        count_reference_work(&log, "reference shared ID lists"),
                        1,
                        "{log:?}"
                    );
                }
                assert_eq!(
                    count_reference_work(&log, "ordered table cell"),
                    1,
                    "{log:?}"
                );
                assert!(out.errors[0].is_none(), "{:?}", out.errors);
                check(&out.row(0));
                if trace {
                    let doc = traces[0].as_ref().unwrap().as_v1().unwrap().to_value();
                    let report = doc["executions"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|e| e["block"] == "report")
                        .unwrap();
                    assert_eq!(report["writes"]["/probe/result"], expected);
                }
                assert_eq!(source.to_value(), original);
            }
        }
    }
}

#[test]
fn reference_cycles_keep_earlier_edits_when_a_later_receiver_is_reached_through_a_pick() {
    use crate::compiled::policy::artifact::StoreOps;
    use crate::compiled::runtime::{Data, InputEdits};
    use crate::policy::queries::scope::ReferenceField;
    use crate::policy::refs::RefPoolIndex;
    use std::rc::Rc;

    for (first, second, id) in [("cart", "account", "a"), ("account", "cart", "b")] {
        for through_pick in [false, true] {
            let a = Variable::from(json!({"id":"a","primary":"b"}));
            let b = Variable::from(json!({"id":"b","primary":"a"}));
            let mut store = Variable::empty_object();
            store.dot_insert("product", Variable::from_array(vec![a.clone(), b.clone()]));
            store.dot_insert("cart", a.clone());
            store.dot_insert("account", b.clone());
            let mut data = Data::whole(vec![store.clone()]);
            let index = RefPoolIndex::from_input(&store, ["product".into()]);
            let reference = |path: String| ReferenceField {
                path: path.into(),
                target: "product".into(),
                array: false,
            };
            let fields = [
                reference(format!("{first}.primary")),
                reference(if through_pick {
                    format!("{first}.primary.primary")
                } else {
                    format!("{second}.primary")
                }),
            ];
            inspect::record_columns();
            let edits = store.hydrate_references(&fields, &index);
            InputEdits::install(&mut data, vec![(0, edits)]);
            let log = inspect::columns();
            assert_eq!(
                count_reference_work(&log, "reference cycle edges frozen"),
                1
            );
            assert_eq!(
                count_reference_work(&log, "reference object receivers isolated"),
                2
            );
            assert_eq!(
                count_reference_work(&log, "reference prior edits probed"),
                1
            );

            let left = store.dot(first).unwrap().as_object().unwrap();
            let right = store.dot(second).unwrap().as_object().unwrap();
            let forward = store.dot(&format!("{first}.primary")).unwrap();
            assert!(Rc::ptr_eq(&forward.as_object().unwrap(), &right));
            let frozen = forward.dot("primary").unwrap();
            assert!(!frozen.reaches_any(&[Rc::as_ptr(&left).cast(), Rc::as_ptr(&right).cast()]));
            assert_eq!(frozen.dot("id").unwrap().as_str(), Some(id));
            // Preserve the first successful binding on the predecessor.
            // Its old target still contains the second raw ID.
            assert_eq!(frozen.dot("primary.primary").unwrap().as_str(), Some(id));
            let published = data.materialize_row(0);
            assert!(Rc::ptr_eq(
                &left,
                &published.dot(first).unwrap().as_object().unwrap()
            ));
            assert!(Rc::ptr_eq(
                &right,
                &published.dot(second).unwrap().as_object().unwrap()
            ));
            assert_eq!(a.dot("primary").unwrap().as_str(), Some("b"));
            assert_eq!(b.dot("primary").unwrap().as_str(), Some("a"));
        }
    }
}
