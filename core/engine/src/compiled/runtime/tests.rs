//! These programs deliberately have no graph or policy representation.
use super::faults::Capture;
use super::registers::Reg;
use super::*;
use serde_json::{json, Value};
use zen_expression::context::EvaluationContext;
use zen_expression::lane::{Column, Columns, Values};

mod packed_lane {
    use super::*;
    use crate::compiled::leaf::{Bits, Field, Leaf, List, ListParents, Records};
    use inspect::ColumnEvent::{self, Domain};
    use zen_expression::lane::LaneRunner;

    fn entries(source: &[(&str, &str)]) -> Expression {
        Expression::from(LaneProgram::compile_many(source, true).unwrap())
    }

    fn evaluate<'a>(
        code: &Expression,
        input: &Data<'a>,
        selected: Option<&[usize]>,
        trace: bool,
    ) -> (Vec<Leaf<'a>>, Faults, Vec<ColumnEvent>) {
        let mut runner = LaneRunner::new().with_graph_inputs(true, trace);
        let context = EvaluationContext::default();
        let mut faults = Faults::empty(input.rows);
        let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, trace);
        inspect::record_columns();
        let values = kernel.eval(code, input, selected, 0, false);
        drop(kernel);
        (values.into_vec(), faults, inspect::columns())
    }

    fn work(log: &[ColumnEvent], operation: &str) -> usize {
        log.iter()
            .map(|e| match e {
                Domain(name, n) if *name == operation => *n,
                _ => 0,
            })
            .sum()
    }

    #[test]
    fn expanded_lane_handles_keep_sibling_identity_only_within_a_caller() {
        let handle = Variable::from(json!({"n":1}));
        let groups: Rc<[usize]> = Rc::from([0, 0, 0]);
        let leaf = Leaf::Any(Rc::from([handle.clone()]));
        let mut out = [leaf.pick(&groups), leaf.pick(&groups)];
        Leaf::isolate_repeats(&mut out, groups.len());
        out[0]
            .materialize(1)
            .dot_insert("n", Variable::from(json!(9)));
        for field in &out {
            for row in 0..3 {
                assert_eq!(
                    field.materialize(row).to_value()["n"],
                    if row == 1 { 9 } else { 1 }
                );
            }
        }
        assert_eq!(handle.to_value()["n"], 1);
    }

    fn ranked(null_item: bool) -> Leaf<'static> {
        let v = Leaf::input(Column::new(Values::I64(&[2, 4, 1, 9, 3, 7, 8])), 7);
        let kind = Leaf::input(
            Column::with_validity(
                Values::Strs(&["pos", "hidden", "hidden", "neg", "hidden", "pos", "pos"]),
                &[0b1111011],
                0,
            ),
            7,
        );
        // 1 and 4 have no kind key. At 2 the key is present with
        // an invalid payload. Its hidden storage must never be read.
        let fields: Vec<Field<'static>> = vec![
            ("v".into(), v, Rc::from([127])),
            ("kind".into(), kind.clone(), Rc::from([0b1101101])),
        ];
        let ordered = vec![
            ("kind".into(), kind.clone(), Rc::from([0b0101000])),
            fields[0].clone(),
            ("kind".into(), kind, Rc::from([0b1000101])),
        ];
        let nulls = null_item.then(|| Rc::<[u64]>::from([64]));
        Leaf::Records(Rc::new(
            Records::new(3, vec![0, 4, 4, 7], vec![7], fields, nulls).with_order(Some(ordered)),
        ))
    }

    #[test]
    fn element_key_queries_read_full_ranks_beside_projected_fields() {
        let code = entries(&[
            ("sizes", "map(items, len(keys(#)))"),
            ("keys", "map(items, keys(#))"),
            ("v", "map(items, #.v)"),
        ]);
        assert!(code.packed(0).unwrap().read.item_keys());
        assert!(code.item_fields(0).is_none());
        let input = Data::one("items".into(), ranked(false));
        let order = [
            json!([["v", "kind"], ["v"], ["v", "kind"], ["kind", "v"]]),
            json!([]),
            json!([["v"], ["kind", "v"], ["v", "kind"]]),
        ];
        let values = [json!([2, 4, 1, 9]), json!([]), json!([3, 7, 8])];
        for trace in [false, true] {
            let at = [2, 0, 2, 1];
            let (out, faults, log) = evaluate(&code, &input, Some(&at), trace);
            assert!(!faults.any());
            assert!(work(&log, "packed item key views") > 0, "{log:?}");
            assert_eq!(work(&log, "record item objects"), 0, "{log:?}");
            assert_eq!(work(&log, "packed list fallback"), 0, "{log:?}");
            for (slot, row) in at.into_iter().enumerate() {
                assert_eq!(out[1].materialize(slot).to_value(), order[row]);
                assert_eq!(out[2].materialize(slot).to_value(), values[row]);
            }
            assert_eq!(out[0].materialize(1).to_value(), json!([2, 1, 2, 2]));
        }
        let opaque = Data::one("items".into(), ranked(true));
        let query = Expression::from(LaneProgram::standard("map(items, keys(#))").unwrap());
        let (_, faults, log) = evaluate(&query, &opaque, None, false);
        assert_eq!(work(&log, "packed item key views"), 0);
        assert!(faults[0].is_none() && faults[1].is_none() && faults[2].is_some());
        let escape = entries(&[("both", "map(items, [#, keys(#)])")]);
        assert!(escape.packed(0).is_none());

        let mut runner = LaneRunner::new().with_graph_inputs(true, false);
        let list = input.fields[0].1.lane_value(runner.packed_owner(), 0, None);
        list.as_array().unwrap().borrow()[0].dot_insert("late", json!(1).into());
        let context = EvaluationContext::default();
        let mut faults = Faults::empty(3);
        let mut kernel = Kernel::new(&context, &mut runner, &mut faults, false, false);
        inspect::record_columns();
        let result = kernel.eval(&query, &input, Some(&[0]), 0, false);
        assert_eq!(work(&inspect::columns(), "packed item key views"), 0);
        assert_eq!(
            result[0].materialize(0).to_value()[0],
            json!(["v", "kind", "late"])
        );
    }

    #[test]
    fn nullable_root_keys_follow_only_the_reached_parent_rows() {
        let code = entries(&[("x", "1"), ("k", "keys($root)")]);
        let v = Leaf::input(Column::new(Values::I64(&[1, 2])), 2);
        let mut input = Data::one("v".into(), v);
        for mask in [2, 0, 2] {
            input.nulls = Some(Rc::from([mask]));
            let (out, faults, log) = evaluate(&code, &input, Some(&[0, 0]), false);
            assert!(!faults.any());
            assert_eq!(work(&log, "root key views"), 1, "{log:?}");
            assert_eq!(work(&log, "scope slots"), 0);
            for i in 0..2 {
                assert_eq!(out[1].materialize(i).to_value(), json!(["v", "$"]));
            }
            let (_, faults, _) = evaluate(&code, &input, None, false);
            assert!(faults[0].is_none());
            assert_eq!(faults[1].is_some(), mask == 2);
        }
    }

    #[test]
    fn record_metadata_shares_a_root_with_projected_history_and_linked_writes() {
        let code = Expression::from(
            LaneProgram::compile_writes(
                &[
                    ("x", "v * 2"),
                    ("r", "$root.v ?? 0"),
                    ("g", "$root.g ?? 0"),
                    ("n", "$nodes.input.g ?? 0"),
                    ("d", "$.x + 1"),
                    ("k", "keys($root)"),
                ],
                &[],
            )
            .unwrap(),
        );
        assert!(code.record_roots() && !code.projectable());
        let v = Leaf::input(Column::new(Values::I64(&[1, 2, 3])), 3);
        let nodes = Data::one("input.g".into(), v.clone()).history_object();
        for (dollar, expected) in [
            (false, json!(["v", "x.y", "$nodes", "$"])),
            (true, json!(["v", "$", "x.y", "$nodes"])),
        ] {
            let mut fields = vec![("v".into(), v.clone())];
            if dollar {
                fields.push(("$".into(), Leaf::nulls(3)));
            }
            fields.push((
                zen_types::path::DotPath::escape("x.y").as_ref().into(),
                Leaf::nulls(3),
            ));
            fields.push(("$nodes".into(), nodes.clone()));
            let data = Data::from_fields(3, fields);
            for trace in [false, true] {
                let (out, faults, log) = evaluate(&code, &data, Some(&[2, 0]), trace);
                assert!(!faults.any());
                assert_eq!(work(&log, "scope slots"), 0, "{log:?}");
                assert_eq!(work(&log, "record row materialized"), 0, "{log:?}");
                assert_eq!(work(&log, "Lane record view"), 2, "{log:?}");
                for (slot, n) in [3, 1].into_iter().enumerate() {
                    assert_eq!(out[1].materialize(slot).to_value(), n);
                    assert_eq!(out[2].materialize(slot).to_value(), 0);
                    assert_eq!(out[3].materialize(slot).to_value(), n);
                    assert_eq!(out[4].materialize(slot).to_value(), n * 2 + 1);
                    assert_eq!(out[5].materialize(slot).to_value(), expected);
                }
            }
        }
    }

    #[test]
    fn record_queries_share_one_view_and_keep_fallbacks_lazy_on_other_inputs() {
        let record = Data::from_fields(
            3,
            vec![
                (
                    "x".into(),
                    Leaf::input(Column::new(Values::I64(&[1, 2, 3])), 3),
                ),
                ("z".into(), Leaf::masked(Leaf::nulls(3), &Rc::from([0b101]))),
            ],
        )
        .history_object();
        let columns = Columns::new(3).column("k", Column::new(Values::Strs(&["x", "x", "z"])));
        let input = Data::input(&columns).local("rec".into(), record.clone());
        let expression = |text| Expression::from(LaneProgram::standard(text).unwrap());
        let query = expression(
            "[type(rec ?? 17), keys(rec ?? {fallback: 1}), null != rec, rec[k], \
             map([1, 2], # == 1 ? keys(rec ?? (1 + {})) : type(rec))]",
        );
        let expected = [
            json!(["object", ["x", "z"], true, 1, [["x", "z"], "object"]]),
            json!(["object", ["x"], true, 2, [["x"], "object"]]),
            json!(["object", ["x", "z"], true, null, [["x", "z"], "object"]]),
        ];
        for trace in [false, true] {
            let selected = [2, 1, 0, 2];
            let (values, faults, log) = evaluate(&query, &input, Some(&selected), trace);
            assert!(!faults.any(), "{log:?}");
            assert_eq!(work(&log, "Lane record view"), selected.len(), "{log:?}");
            assert_eq!(work(&log, "structural receiver materialized"), 0);
            for (at, row) in selected.into_iter().enumerate() {
                assert_eq!(values[0].materialize(at).to_value(), expected[row]);
            }

            let sparse = Data::one(
                "rec".into(),
                Leaf::masked(record.clone(), &Rc::from([0b101])),
            );
            let fallback = expression("[type(rec ?? 17), keys(rec ?? {fallback: 1}), rec == null]");
            let (values, faults, _) = evaluate(&fallback, &sparse, None, trace);
            assert!(!faults.any());
            assert_eq!(
                values[0].materialize(1).to_value(),
                json!(["number", ["fallback"], true])
            );
            let failing = expression("keys(rec ?? (1 + {}))");
            let (_, faults, _) = evaluate(&failing, &sparse, None, trace);
            assert!(faults[0].is_none() && faults[1].is_some() && faults[2].is_none());

            let escape = expression("[keys(rec ?? {}), type(rec), rec]");
            let (values, faults, log) = evaluate(&escape, &input, None, trace);
            assert!(!faults.any());
            assert_eq!(work(&log, "Lane record view"), 0);
            assert_eq!(
                values[0].materialize(0).to_value()[2],
                json!({"x":1,"z":null})
            );
        }
    }

    #[test]
    fn irregular_item_capture_decodes_only_selected_list_rows() {
        use zen_expression::lane::Dictionary;
        let inner = [("v", Column::new(Values::I64(&[2, 3, 4])))];
        let fields = [
            ("", Column::new(Values::I64(&[8, 8, 8]))),
            (
                "box",
                Column::new(Values::Struct {
                    fields: &inner,
                    len: 3,
                }),
            ),
        ];
        let child = Column::new(Values::Struct {
            fields: &fields,
            len: 3,
        });
        let list = Column::new(Values::List {
            offsets: &[0, 1, 2, 3],
            child: Dictionary::Column(&child),
        });
        let input = Data::one("items".into(), Leaf::input(list, 3));
        let capture = entries(&[("a", "items[0].box"), ("b", "map(items, #.box)[0]")]);
        let scalar = entries(&[("n", "items[0].box.v"), ("size", "len(items)")]);
        let mut previous = None;
        for trace in [false, true] {
            let (values, errors, log) = evaluate(&capture, &input, Some(&[2]), trace);
            assert!(!errors.any(), "{errors:?}");
            assert_eq!(work(&log, "irregular native list rows"), 1, "{log:?}");
            let first = values[0].materialize(0);
            let second = values[1].materialize(0);
            assert_eq!(first.to_value()["v"], 4);
            assert!(Rc::ptr_eq(
                &first.as_object().unwrap(),
                &second.as_object().unwrap()
            ));
            if let Some(prior) = previous {
                assert!(!Rc::ptr_eq(&prior, &first.as_object().unwrap()));
            }
            first.dot_insert("v", json!(98).into());
            previous = first.as_object();
            let (values, errors, log) = evaluate(&scalar, &input, None, trace);
            assert!(!errors.any(), "{errors:?}");
            assert_eq!(work(&log, "irregular native list rows"), 0, "{log:?}");
            assert_eq!(work(&log, "packed object adapter"), 0, "{log:?}");
            assert_eq!(values[0].materialize(2).to_value(), 4);
            assert_eq!(values[1].materialize(2).to_value(), 1);
        }
    }

    #[test]
    fn native_dictionary_paths_preserve_masks_and_occurrences_without_struct_decodes() {
        use zen_expression::lane::Dictionary;
        let names: Vec<_> = (0..64).map(|i| format!("cold{i}")).collect();
        let number = Column::new(Values::I64(&[2, 4, 6, 8]));
        let mut fields: Vec<_> = names.iter().map(|name| (name.as_str(), number)).collect();
        fields.push(("v", number));
        let boxed = [(
            "box",
            Column::with_validity(
                Values::Struct {
                    fields: &fields,
                    len: 4,
                },
                &[0b10110],
                1,
            ),
        )];
        let items = Column::new(Values::Struct {
            fields: &boxed,
            len: 4,
        });
        let codes = Column::with_validity(
            Values::Dict {
                keys: &[1, 0, 1, 2, 3, 0],
                values: Dictionary::Column(&items),
            },
            &[0b011111],
            0,
        );
        let list = Column::new(Values::List {
            offsets: &[0, 3, 4, 5, 6],
            child: Dictionary::Column(&codes),
        });
        let parent = [("items", list)];
        for masked in [false, true] {
            let (columns, path) = if masked {
                (
                    Columns::new(4).column(
                        "envelope",
                        Column::with_validity(
                            Values::Struct {
                                fields: &parent,
                                len: 4,
                            },
                            &[15],
                            0,
                        ),
                    ),
                    "envelope.items",
                )
            } else {
                (Columns::new(4).column("items", list), "items")
            };
            let input = Data::input(&columns);
            let read = entries(&[
                ("head", &format!("{path}[0].box.v")),
                ("all", &format!("map({path}, #.box.v)")),
            ]);
            let sum = entries(&[("total", &format!("sum(map({path}, #.box.v))"))]);
            for trace in [false, true] {
                let (out, errors, log) = evaluate(&read, &input, None, trace);
                assert!(!errors.any(), "{errors:?}");
                for (row, want) in [
                    json!([4, [4, 2, 4]]),
                    json!([null, [null]]),
                    json!([8, [8]]),
                    json!([null, [null]]),
                ]
                .into_iter()
                .enumerate()
                {
                    for (i, column) in out.iter().enumerate() {
                        assert_eq!(column.materialize(row).to_value(), want[i]);
                    }
                }
                let (out, errors, totals) = evaluate(&sum, &input, Some(&[0, 2]), trace);
                assert!(!errors.any(), "{errors:?}");
                assert_eq!(out[0].materialize(0).to_value(), 10);
                assert_eq!(out[0].materialize(1).to_value(), 8);
                for events in [&log, &totals] {
                    assert!(work(events, "native projected column") > 0, "{events:?}");
                    for op in [
                        "native item receivers",
                        "irregular native list rows",
                        "native object materialized",
                        "packed object adapter",
                        "receiver cells owned",
                    ] {
                        assert_eq!(work(events, op), 0, "{op} {events:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn layered_input_lengths_survive_parent_masks_and_reordered_selections() {
        use zen_expression::lane::Dictionary;
        let values = vec![5; 4098];
        let numbers = Column::new(Values::I64(&values));
        let items = Column::new(Values::List {
            offsets: &[0, 4096, 4097, 4098],
            child: Dictionary::Column(&numbers),
        });
        let later = Column::with_validity(
            Values::List {
                offsets: &[0, 0, 2, 2],
                child: Dictionary::Column(&numbers),
            },
            &[2],
            0,
        );
        let text = "2025-03-22T13:15:00+02:00";
        let dates = vec![zen_expression::DateValue::from_text(text).unwrap(); 3];
        let first = Column::with_validity(Values::Any(&dates), &[1], 0);
        let nulls = [Variable::Null, Variable::Null, Variable::Null];
        let last = Column::with_validity(Values::Any(&nulls), &[2], 0);
        let fields = [
            ("when", first),
            ("items", items),
            ("when", last),
            ("items", later),
        ];
        let parent = Column::with_validity(
            Values::Struct {
                fields: &fields,
                len: 3,
            },
            &[3],
            0,
        );
        let coded = Column::with_validity(
            Values::Dict {
                keys: &[0, 1, 2, -1, 1, 0],
                values: (&parent).into(),
            },
            &[0b101111],
            0,
        );
        let columns = Columns::new(6).column("parent", coded);
        inspect::record_columns();
        let mut input = Data::input(&columns);
        let log = inspect::columns();
        assert_eq!(work(&log, "layered parent rows"), 6, "{log:?}");
        for op in [
            "duplicate member source rows",
            "native list materialized",
            "native object materialized",
        ] {
            assert_eq!(work(&log, op), 0, "{op} {log:?}");
        }
        for row in 0..columns.rows {
            assert_eq!(
                input.materialize_row(row).to_string(),
                columns.row(row).to_string()
            );
        }
        // The invalid target and negative code are present nulls. The
        // outer invalid bit is missing. Ranks differ on the live rows.
        assert_eq!(input.materialize_row(2).to_value(), json!({"parent":null}));
        assert_eq!(input.materialize_row(3).to_value(), json!({"parent":null}));
        assert_eq!(input.materialize_row(4).to_value(), json!({}));
        inspect::record_columns();
        for (_, leaf) in input.fields.values_mut() {
            crate::compiled::shred::Normalizer::input(leaf);
        }
        let log = inspect::columns();
        assert_eq!(work(&log, "source date conversion"), 2, "{log:?}");
        assert_eq!(work(&log, "native list materialized"), 0, "{log:?}");
        assert_eq!(work(&log, "structural receiver materialized"), 0, "{log:?}");
        assert_eq!(input.materialize_row(0).to_value()["parent"]["when"], text);
        let picks = Rc::from([1, 4, 5, 3, 1, 2]);
        let picked = input.pick(&picks);
        let size = entries(&[("n", "len(parent.items)")]);
        for trace in [false, true] {
            let (out, faults, log) = evaluate(&size, &picked, Some(&[0, 2, 4]), trace);
            assert!(!faults.any(), "{faults:?}");
            for (row, expected) in [2, 4096, 2].into_iter().enumerate() {
                assert_eq!(out[0].materialize(row).to_value(), expected);
            }
            for op in [
                "native list materialized",
                "native object materialized",
                "structural receiver materialized",
                "woven cells",
            ] {
                assert_eq!(work(&log, op), 0, "{op} {log:?}");
            }
        }
    }

    #[test]
    fn duplicate_item_labels_decode_only_for_selected_consumers() {
        use zen_expression::lane::Dictionary;
        let fields = [
            ("n", Column::new(Values::I64(&[2, 4, 6, 8]))),
            (
                "n",
                Column::with_validity(Values::I64(&[12, 14, 16, 18]), &[0b1010], 0),
            ),
        ];
        let items = Column::new(Values::Struct {
            fields: &fields,
            len: 4,
        });
        let list = Column::new(Values::List {
            offsets: &[0, 1, 3, 4],
            child: Dictionary::Column(&items),
        });
        let parent = [("items", list)];
        for masked in [false, true] {
            let (columns, path) = if masked {
                (
                    Columns::new(3).column(
                        "envelope",
                        Column::with_validity(
                            Values::Struct {
                                fields: &parent,
                                len: 3,
                            },
                            &[7],
                            0,
                        ),
                    ),
                    "envelope.items",
                )
            } else {
                (Columns::new(3).column("items", list), "items")
            };
            inspect::record_columns();
            let input = Data::input(&columns);
            assert_eq!(work(&inspect::columns(), "duplicate member source rows"), 0);
            let size = entries(&[("length", &format!("len({path})"))]);
            let cells = entries(&[("n", &format!("map({path}, #.n)"))]);
            for trace in [false, true] {
                let (out, errors, log) = evaluate(&size, &input, None, trace);
                assert!(!errors.any(), "{errors:?}");
                assert_eq!(out[0].materialize(1).to_value(), 2);
                assert_eq!(work(&log, "irregular native list rows"), 0, "{log:?}");
                let (out, errors, log) = evaluate(&cells, &input, Some(&[1]), trace);
                assert!(!errors.any(), "{errors:?}");
                assert_eq!(out[0].materialize(0).to_value(), json!([14, 6]));
                assert_eq!(work(&log, "irregular native list rows"), 1, "{log:?}");
            }
            let (domain, invalid) = super::Domain::open(&input.pick(&Rc::from([1])), path, false);
            assert!(invalid.is_empty());
            assert_eq!(domain.items.materialize_row(0).to_value(), json!({"n":14}));
            assert_eq!(domain.items.materialize_row(1).to_value(), json!({"n":6}));
            assert_eq!(
                input.materialize_row(1).to_value(),
                columns.row(1).to_value()
            );
        }
    }

    #[test]
    fn collected_duplicate_fields_reopen_with_one_value_and_row_specific_order() {
        let handle = Variable::from(json!({"n":1}));
        let cells = [
            json!(9).into(),
            json!(8).into(),
            Variable::Null,
            handle.clone(),
        ];
        let source = Data::whole(vec![json!({"items":[{},{},{},{}]}).into()]);
        let (domain, invalid) = super::Domain::open(&source, "items", false);
        assert!(invalid.is_empty());
        let old = Leaf::input(
            Column::with_validity(Values::I64(&[1, 2, 3, 4]), &[7], 0),
            4,
        );
        let sibling = Leaf::input(Column::new(Values::I64(&[5, 6, 7, 8])), 4);
        let new = Leaf::input(Column::with_validity(Values::Any(&cells), &[13], 0), 4);
        let list = domain.collect(Data::from_fields(
            4,
            vec![
                ("v".into(), old),
                ("other".into(), sibling.clone()),
                ("v".into(), new),
            ],
        ));
        let records = list.records().unwrap();
        assert_eq!(records.fields().len(), 2);
        assert!(records.fields()[1].1.same(&sibling));
        assert_eq!(records.fields()[0].2.as_ref(), &[15]);
        assert_eq!(records.ordered_fields()[0].2.as_ref(), &[7]);
        assert_eq!(records.ordered_fields()[2].2.as_ref(), &[8]);
        let input = Data::one("items".into(), list);
        let (reopened, invalid) = super::Domain::open(&input, "items", false);
        assert!(invalid.is_empty());
        let values = reopened.items.materialize_field("v");
        assert!(values.present_at(2) && values.null(2));
        assert_eq!(values.materialize(0).to_value(), 9);
        assert_eq!(values.materialize(1).to_value(), 2);
        let code = entries(&[
            ("seen", "map(items, #.v)"),
            ("order", "map(items, keys(#))"),
        ]);
        for trace in [false, true] {
            let (out, errors, _) = evaluate(&code, &input, None, trace);
            assert!(!errors.any(), "{errors:?}");
            assert_eq!(
                out[0].materialize(0).to_value(),
                json!([9, 2, null, {"n":1}])
            );
            assert_eq!(
                out[1].materialize(0).to_value(),
                json!([
                    ["v", "other"],
                    ["v", "other"],
                    ["v", "other"],
                    ["other", "v"]
                ])
            );
        }
        handle.dot_insert("n", json!(5).into());
        assert_eq!(values.materialize(3).to_value(), json!({"n":5}));
    }

    #[test]
    fn native_scalar_paths_use_per_level_slots_without_item_receivers() {
        use zen_expression::lane::Dictionary;
        let program = entries(&[
            ("direct", "items[0].box.v"),
            ("mapped", "map(items, #.box.v)"),
            ("size", "len(items)"),
        ]);
        for width in [0, 8, 64] {
            let names: Vec<_> = (0..width).map(|i| format!("other{i}")).collect();
            let number = Column::new(Values::I64(&[1, 2, 3, 4]));
            let cold = Column::new(Values::I64(&[7, 7, 7, 7]));
            let mut members: Vec<_> = names.iter().map(|name| (name.as_str(), cold)).collect();
            members.push(("v", number));
            let nested = Column::with_validity(
                Values::Struct {
                    fields: &members,
                    len: 4,
                },
                &[0b11010],
                1,
            );
            let mut fields: Vec<_> = names.iter().map(|name| (name.as_str(), cold)).collect();
            fields.insert(0, ("box", nested));
            // External list offsets may address a longer field buffer
            // than the struct's advertised length.
            let child = Column::new(Values::Struct {
                fields: &fields,
                len: if width == 8 { 2 } else { 4 },
            });
            let list = Column::new(Values::List {
                offsets: &[0, 1, 3, 4],
                child: Dictionary::Column(&child),
            });
            let input = Data::one("items".into(), Leaf::input(list, 3));
            for trace in [false, true] {
                let (columns, errors, log) = evaluate(&program, &input, Some(&[2, 0, 1]), trace);
                assert!(!errors.any(), "{errors:?}");
                assert!(work(&log, "native projected column") > 0, "{log:?}");
                assert_eq!(work(&log, "native deep paths bound") > 0, !trace, "{log:?}");
                for operation in [
                    "native item receivers",
                    "packed member receivers",
                    "record item objects",
                    "packed object adapter",
                    "receiver cells owned",
                ] {
                    assert_eq!(work(&log, operation), 0, "{operation} {log:?}");
                }
                for (row, want) in [
                    json!([4, [4], 1]),
                    json!([1, [1], 1]),
                    json!([null, [null, 3], 2]),
                ]
                .into_iter()
                .enumerate()
                {
                    for (i, column) in columns.iter().enumerate() {
                        assert_eq!(column.materialize(row).to_value(), want[i]);
                    }
                }
            }
        }
    }

    #[test]
    fn missing_structural_descendants_skip_receivers_but_opaque_ancestors_still_resolve() {
        let code = entries(&[
            ("direct", "out[0].box.bonus.n"),
            ("mapped", "map(out, #.box.bonus.n)"),
        ]);
        for (name, expected) in [("other", Value::Null), ("bonus", json!(8))] {
            let column = Leaf::Any(vec![Variable::from(json!({"n":8})); 3].into());
            let record = Data::one(name.into(), column).history_object();
            let out = Leaf::Records(Rc::new(Records::new(
                2,
                vec![0, 2, 3],
                vec![3],
                vec![("box".into(), record, Rc::from([7]))],
                None,
            )));
            let input = Data::one("out".into(), out);
            for trace in [false, true] {
                let (values, faults, log) = evaluate(&code, &input, Some(&[1, 0]), trace);
                assert!(!faults.any(), "{faults:?}");
                assert_eq!(values[0].materialize(0).to_value(), expected);
                assert_eq!(values[1].materialize(0).to_value(), json!([expected]));
                assert_eq!(
                    values[1].materialize(1).to_value(),
                    json!([expected, expected])
                );
                assert_eq!(work(&log, "record item objects"), 0, "{log:?}");
                assert_eq!(work(&log, "list dense records"), 0, "{log:?}");
                if name == "other" {
                    assert_eq!(work(&log, "packed member receivers"), 0, "{log:?}");
                    assert_eq!(work(&log, "structural receiver materialized"), 0);
                } else {
                    assert!(work(&log, "packed member receivers") > 0, "{log:?}");
                }
            }
        }
    }

    #[test]
    fn packed_structural_descendants_follow_lent_receiver_changes_in_one_owner() {
        let record = Data::one("n".into(), Leaf::Any(Rc::from([json!(4).into()]))).history_object();
        let out = Leaf::Records(Rc::new(Records::new(
            1,
            vec![0, 1],
            vec![1],
            vec![("box".into(), record, Rc::from([1]))],
            None,
        )));
        let input = Data::one("out".into(), out);
        let capture = entries(&[("member", "out[0].box")]);
        let read = entries(&[
            ("stored", "out[0].box.n"),
            ("missing", "map(out, #.box.bonus)"),
        ]);
        for trace in [false, true] {
            let context = EvaluationContext::default();
            let mut runner = LaneRunner::new().with_graph_inputs(true, trace);
            let mut faults = Faults::empty(1);
            let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, trace);
            let initial = kernel.eval(&read, &input, None, 0, false);
            assert_eq!(initial[0].materialize(0).to_value(), 4);
            assert_eq!(initial[1].materialize(0).to_value(), json!([null]));
            let member = kernel.eval(&capture, &input, None, 0, false)[0].materialize(0);
            member.dot_insert("n", json!(8).into());
            member.dot_insert("bonus", json!(12).into());
            let changed = kernel.eval(&read, &input, None, 0, false);
            assert_eq!(changed[0].materialize(0).to_value(), 8);
            assert_eq!(changed[1].materialize(0).to_value(), json!([12]));
            member.as_object().unwrap().borrow_mut().remove_str("n");
            let deleted = kernel.eval(&read, &input, None, 0, false);
            assert_eq!(deleted[0].materialize(0).to_value(), Value::Null);
            drop(kernel);
            assert!(!faults.any(), "{faults:?}");
        }
    }

    #[test]
    fn dotted_groups_follow_live_prefixes_including_new_and_deleted_keys() {
        let capture = entries(&[("member", "out[0].box")]);
        let read = entries(&[
            ("stored", "out[0].box.n"),
            ("missing", "map(out, #.box.bonus)"),
        ]);
        let deep = entries(&[
            ("literal", "out[0].box.inner.n"),
            ("computed", "out[idx].box.inner.n"),
            ("mapped", "map(out, #.box.inner.n)"),
            ("missing", "map(out, #.box.extra.n)"),
            ("inner", "out[0].box.inner"),
            ("suffix", "out[0].box.items[0].x"),
        ]);
        for trace in [false, true] {
            for nested in [false, true] {
                let name = if nested { "box.inner.n" } else { "box.n" };
                let fields = vec![(
                    name.into(),
                    Leaf::Any(Rc::from([json!(4).into()])),
                    Rc::from([1]),
                )];
                let source =
                    Leaf::Records(Rc::new(Records::new(1, vec![0, 1], vec![1], fields, None)));
                let input = Data::from_fields(
                    1,
                    vec![
                        ("out".into(), source),
                        ("idx".into(), Leaf::Any(Rc::from([json!(0).into()]))),
                    ],
                );
                let context = EvaluationContext::default();
                let mut runner = LaneRunner::new().with_graph_inputs(true, trace);
                let mut faults = Faults::empty(1);
                let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, trace);
                let member = kernel.eval(&capture, &input, None, 0, false)[0].materialize(0);
                if !nested {
                    member.dot_insert("n", json!(8).into());
                    member.dot_insert("bonus", json!(12).into());
                    inspect::record_columns();
                    let changed = kernel.eval(&read, &input, None, 0, false);
                    let log = inspect::columns();
                    assert_eq!(changed[0].materialize(0).to_value(), 8);
                    assert_eq!(changed[1].materialize(0).to_value(), json!([12]));
                    assert_eq!(work(&log, "packed live fields"), 2, "{log:?}");
                    assert_eq!(work(&log, "record item objects"), 0);
                    member.as_object().unwrap().borrow_mut().remove_str("n");
                    let deleted = kernel.eval(&read, &input, None, 0, false);
                    assert_eq!(deleted[0].materialize(0).to_value(), Value::Null);
                } else {
                    let detached = member.dot("inner").unwrap();
                    detached.dot_insert("n", json!(99).into());
                    let replacement = Variable::from(json!({"n":17}));
                    member.dot_insert("inner", replacement.clone());
                    member.dot_insert("extra", json!({"n":19}).into());
                    member.dot_insert("items", json!([{"x":31}]).into());
                    let changed = kernel.eval(&deep, &input, None, 0, false);
                    for (column, expected) in changed.iter().zip([
                        json!(17),
                        json!(17),
                        json!([17]),
                        json!([19]),
                        json!({"n":17}),
                        json!(31),
                    ]) {
                        assert_eq!(column.materialize(0).to_value(), expected);
                    }
                    assert!(Rc::ptr_eq(
                        &changed[4].materialize(0).as_object().unwrap(),
                        &replacement.as_object().unwrap()
                    ));
                    member.dot_insert("inner", json!(42).into());
                    let scalar = kernel.eval(&deep, &input, None, 0, false);
                    assert_eq!(scalar[0].materialize(0).to_value(), Value::Null);
                    assert_eq!(scalar[4].materialize(0).to_value(), 42);
                    member.as_object().unwrap().borrow_mut().remove_str("inner");
                    let gone = kernel.eval(&deep, &input, None, 0, false);
                    assert_eq!(gone[4].materialize(0).to_value(), Value::Null);
                    assert_eq!(detached.to_value()["n"], 99);
                }
                drop(kernel);
                assert!(!faults.any(), "{faults:?}");
            }
        }
    }

    #[test]
    fn escaped_items_guard_direct_columns_folds_and_mixed_parents_without_object_gathers() {
        let capture = entries(&[("item", "out[0]")]);
        let read = entries(&[
            ("head", "out[0].v"),
            ("added", "map(out, #.bonus)"),
            ("values", "map(out, #.v)"),
            ("total", "sum(map(out, #.v))"),
            ("selected", "sum(map(filter(out, #.kind == 'pos'), #.v))"),
        ]);
        for trace in [false, true] {
            let source = ranked(false);
            let input = Data::one("out".into(), source.clone());
            let context = EvaluationContext::default();
            let mut runner = LaneRunner::new().with_graph_inputs(true, trace);
            let mut faults = Faults::empty(3);
            let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, trace);
            let head = kernel.eval(&capture, &input, Some(&[0]), 0, false)[0].materialize(0);
            head.dot_insert("v", json!(41).into());
            head.dot_insert("bonus", json!(12).into());
            inspect::record_columns();
            let values = kernel.eval(&read, &input, None, 0, false);
            let log = inspect::columns();
            for (column, expected) in values.iter().zip([
                json!(41),
                json!([12, null, null, null]),
                json!([41, 4, 1, 9]),
                json!(55),
                json!(41),
            ]) {
                assert_eq!(column.materialize(0).to_value(), expected);
            }
            assert_eq!(values[3].materialize(2).to_value(), 18);
            assert!(work(&log, "packed live fields") > 0, "{log:?}");
            assert!(work(&log, "packed stored fields") > 0, "{log:?}");
            for name in [
                "record item objects",
                "packed object adapter",
                "packed list rows",
                "list dense records",
                "woven cells",
            ] {
                assert_eq!(work(&log, name), 0, "{name} {log:?}");
            }
            let object = head.as_object().unwrap();
            let held = object.borrow_mut();
            inspect::record_columns();
            let sparse = kernel.eval(&read, &input, Some(&[2]), 0, false);
            let log = inspect::columns();
            drop(held);
            assert_eq!(sparse[2].materialize(0).to_value(), json!([3, 7, 8]));
            assert_eq!(work(&log, "packed routed parents"), 1);
            assert_eq!(work(&log, "packed unchanged parents"), 1);
            assert_eq!(work(&log, "packed live fields"), 0);
            assert_eq!(work(&log, "record item objects"), 0);
            let mixed = Data::one(
                "out".into(),
                Leaf::stitched(
                    vec![
                        source,
                        Leaf::Any(Rc::from([json!([{"v":6,"kind":"pos"}]).into()])),
                    ],
                    Rc::from([(0, 2), (1, 0), (0, 0)]),
                ),
            );
            inspect::record_columns();
            let result = kernel.eval(&read, &mixed, Some(&[2, 0, 1, 2]), 0, false);
            let log = inspect::columns();
            for (i, expected) in [55, 18, 6, 55].into_iter().enumerate() {
                assert_eq!(result[3].materialize(i).to_value(), expected);
            }
            assert_eq!(work(&log, "record item objects"), 0);
            assert_eq!(work(&log, "packed object adapter"), 0);
            drop(kernel);
            assert!(!faults.any(), "{faults:?}");
            let (fresh, faults, log) = evaluate(&read, &input, None, trace);
            assert!(!faults.any(), "{faults:?}");
            assert_eq!(fresh[0].materialize(0).to_value(), 2);
            assert_eq!(fresh[3].materialize(0).to_value(), 16);
            assert_eq!(work(&log, "packed routed parents"), 0);
            assert_eq!(head.to_value()["v"], 41);
        }
    }

    #[test]
    fn whole_array_lengths_and_replacements_follow_duplicate_occurrences_after_reordering() {
        let capture = entries(&[("all", "out"), ("a", "out[0]"), ("b", "out[0]")]);
        let length = Expression::from(LaneProgram::standard("len(out)").unwrap());
        let read = entries(&[
            ("head", "out[0]"),
            ("values", "map(out, #.v)"),
            ("size", "len(out)"),
            ("bonus", "out[0].bonus"),
        ]);
        let forward = entries(&[("all", "out"), ("head", "out[0].v")]);
        for trace in [false, true] {
            for duplicate in [false, true] {
                let source = ranked(false);
                let source = if duplicate {
                    source.pick(&Rc::from([0, 0]))
                } else {
                    source
                };
                let input = Data::one("out".into(), source);
                let context = EvaluationContext::default();
                let mut runner = LaneRunner::new().with_graph_inputs(true, trace);
                let mut faults = Faults::empty(input.rows);
                let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, trace);
                let lent = kernel.eval(&capture, &input, None, 0, false);
                let row = usize::from(duplicate);
                let array = lent[0].materialize(row).as_array().unwrap();
                let detached = lent[1].materialize(row);
                let replacement = Variable::from(json!({"v":88,"bonus":12}));
                array.borrow_mut().pop();
                array.borrow_mut()[0] = replacement.clone();
                detached.dot_insert("v", json!(103).into());
                inspect::record_columns();
                let lengths = kernel.eval(&length, &input, None, 0, false);
                let log = inspect::columns();
                assert_eq!(lengths[0].materialize(row).to_value(), 3);
                if duplicate {
                    assert_eq!(lengths[0].materialize(0).to_value(), 4);
                }
                assert_eq!(work(&log, "packed live lengths"), input.rows);
                unopened_length_payloads(&log);
                for selected in [&[row][..], &[row, 0, row][..]] {
                    let sizes = kernel.eval(&length, &input, Some(selected), 0, false);
                    let values = kernel.eval(&read, &input, Some(selected), 0, false);
                    let returned = kernel.eval(&forward, &input, Some(selected), 0, false);
                    for (i, &at) in selected.iter().enumerate() {
                        let target = at == row;
                        let n = if target { 3 } else { 4 };
                        assert_eq!(sizes[0].materialize(i).to_value(), n);
                        assert_eq!(values[2].materialize(i).to_value(), n);
                        assert_eq!(
                            values[3].materialize(i).to_value(),
                            if target { json!(12) } else { Value::Null }
                        );
                        assert_eq!(
                            values[1].materialize(i).to_value(),
                            if target {
                                json!([88, 4, 1])
                            } else {
                                json!([2, 4, 1, 9])
                            }
                        );
                        let expected = lent[0].materialize(at).as_array().unwrap();
                        assert!(Rc::ptr_eq(
                            &values[0].materialize(i).as_object().unwrap(),
                            &expected.borrow()[0].as_object().unwrap()
                        ));
                        assert!(Rc::ptr_eq(
                            &returned[0].materialize(i).as_array().unwrap(),
                            &expected
                        ));
                    }
                }
                array.borrow_mut().clear();
                let empty = kernel.eval(&read, &input, Some(&[row]), 0, false);
                assert_eq!(empty[0].materialize(0).to_value(), Value::Null);
                assert_eq!(empty[1].materialize(0).to_value(), json!([]));
                array.borrow_mut().push(json!({"v":9}).into());
                let replaced = kernel.eval(&read, &input, Some(&[row]), 0, false);
                assert_eq!(replaced[1].materialize(0).to_value(), json!([9]));
                drop(kernel);
                assert!(!faults.any(), "{faults:?}");
            }
        }
    }

    #[test]
    fn materialized_scopes_and_table_headers_share_the_reached_occurrence() {
        let expression = |text| Expression::from(LaneProgram::standard(text).unwrap());
        let capture = entries(&[("all", "items"), ("a", "items[0]"), ("b", "items[0]")]);
        let root = expression("$root[k]");
        let named = expression("rec[k]");
        let length = expression("len($root[k])");
        let table = expression("len($.items)");
        let table_value = expression("$root['$'][k]");
        let direct = expression("len(items)");
        let write = expression("t = $root[k][0]; t.v = 37; len($root[k])");
        let point = expression("items[0].v");
        for trace in [false, true] {
            for first in [&capture, &root, &named] {
                let child = ranked(false).pick(&Rc::from([0, 0]));
                let parent = Data::one("items".into(), child.clone()).history_object();
                let key = Leaf::input(Column::new(Values::Strs(&["items", "items"])), 2);
                let input = Data::one("items".into(), child).local("k".into(), key.clone());
                let record = Data::one("rec".into(), parent.clone()).local("k".into(), key.clone());
                let local =
                    Data::from_fields(2, vec![("".into(), parent.clone()), ("k".into(), key)]);
                let mut runner = LaneRunner::new().with_graph_inputs(true, trace);
                let mut faults = Faults::empty(2);
                let context = EvaluationContext::default();
                let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, trace);
                let source = if std::ptr::eq(first, &named) {
                    &record
                } else {
                    &input
                };
                let all = kernel.eval(first, source, None, 0, false);
                let held = all[0].materialize(1).as_array().unwrap();
                held.borrow_mut().pop();
                let order = [1, 0, 1];
                inspect::record_columns();
                let sizes = kernel.eval(&length, &input, Some(&order), 0, false);
                let log = inspect::columns();
                assert_eq!(work(&log, "scope slots"), 2, "{log:?}");
                assert_eq!(work(&log, "record row materialized"), 2, "{log:?}");
                assert_eq!(work(&log, "record item objects"), 0, "{log:?}");
                let capture = &Capture::Commit;
                let header = kernel
                    .predicate(&table, &input, Some(&order), 0, Some(&parent), capture)
                    .columns();
                let values = kernel
                    .predicate(
                        &table_value,
                        &input,
                        Some(&order),
                        0,
                        Some(&parent),
                        capture,
                    )
                    .columns();
                for (i, n) in [3, 4, 3].into_iter().enumerate() {
                    let item = values[0].materialize(i).as_array().unwrap();
                    assert!(Rc::ptr_eq(
                        &item,
                        &all[0].materialize(order[i]).as_array().unwrap()
                    ));
                    assert_eq!(sizes[0].materialize(i).to_value(), n);
                    assert_eq!(header[0].materialize(i).to_value(), n);
                }
                for (read, data) in [(&root, &input), (&root, &local), (&named, &record)] {
                    let result = kernel.eval(read, data, Some(&order), 0, false);
                    for (i, row) in order.into_iter().enumerate() {
                        let actual = result[0].materialize(i).as_array().unwrap();
                        assert!(Rc::ptr_eq(
                            &actual,
                            &all[0].materialize(row).as_array().unwrap()
                        ));
                    }
                }
                let changed = kernel.eval(&write, &input, Some(&[1]), 0, false);
                assert_eq!(changed[0].materialize(0).to_value(), 3);
                assert_eq!(held.borrow()[0].dot("v").unwrap().to_value(), 37);
                inspect::record_columns();
                let sizes = kernel.eval(&direct, &input, Some(&[1]), 0, false);
                let log = inspect::columns();
                assert_eq!(sizes[0].materialize(0).to_value(), 3);
                unopened_length_payloads(&log);
                assert_eq!(work(&log, "scope slots"), 0, "{log:?}");
                let values = kernel.eval(&point, &input, Some(&[1, 0]), 0, false);
                assert_eq!(values[0].materialize(0).to_value(), 37);
                assert_eq!(values[0].materialize(1).to_value(), 2);
                drop(kernel);
                assert!(!faults.any(), "{faults:?}");
                let (fresh, errors, _) = evaluate(&root, &input, Some(&[1]), trace);
                assert!(!errors.any(), "{errors:?}");
                let other = fresh[0].materialize(0).as_array().unwrap();
                assert!(!Rc::ptr_eq(&other, &held));
                assert_eq!(other.borrow().len(), 4);
                assert_eq!(other.borrow()[0].dot("v").unwrap().to_value(), 2);
            }
        }
    }

    #[test]
    fn dynamic_scope_reads_honor_ranks_masks_and_literal_dots() {
        use zen_types::path::DotPath;
        let key = Key::from(DotPath::escape("x.y").as_ref());
        let child = ranked(false).pick(&Rc::from([0, 0]));
        let mut input = Data::from_fields(
            2,
            vec![
                (key.clone(), Leaf::masked(child.clone(), &Rc::from([2]))),
                (
                    "k".into(),
                    Leaf::input(Column::new(Values::Strs(&["x.y", "x.y"])), 2),
                ),
            ],
        );
        input.order = Some(vec![("k".into(), Rc::from([3])), (key, Rc::from([2]))]);
        let root = Expression::from(LaneProgram::standard("$root[k]").unwrap());
        let keys = Expression::from(LaneProgram::standard("keys($root)").unwrap());
        let mut runner = LaneRunner::new().with_graph_inputs(true, false);
        let owner = runner.packed_owner().clone();
        let mut faults = Faults::empty(2);
        let context = EvaluationContext::default();
        let mut kernel = Kernel::new(&context, &mut runner, &mut faults, false, false);
        inspect::record_columns();
        let values = kernel.eval(&root, &input, Some(&[1]), 0, false);
        let log = inspect::columns();
        assert_eq!(work(&log, "scope slots"), 1, "{log:?}");
        assert_eq!(work(&log, "record item objects"), 4, "{log:?}");
        let current = values[0].materialize(0).as_array().unwrap();
        current.borrow_mut().clear();
        let live = child.lane_rows(&owner, Some(&[1]));
        assert!(Rc::ptr_eq(&live[1].as_array().unwrap(), &current));
        let names = kernel.eval(&keys, &input, None, 0, false);
        assert_eq!(names[0].materialize(0).to_value(), json!(["k"]));
        assert_eq!(names[0].materialize(1).to_value(), json!(["k", "x.y"]));
        let missing = kernel.eval(&root, &input, Some(&[0]), 0, false);
        assert_eq!(missing[0].materialize(0).to_value(), Value::Null);
        drop(kernel);
        assert!(!faults.any(), "{faults:?}");
    }

    #[test]
    fn dynamic_dictionary_members_and_whole_reads_share_the_first_capture() {
        let item = [("v", Column::new(Values::I64(&[3, 5])))];
        let child = Column::new(Values::Struct {
            fields: &item,
            len: 2,
        });
        let members = [(
            "items",
            Column::new(Values::List {
                offsets: &[0, 2],
                child: (&child).into(),
            }),
        )];
        let parent = Column::new(Values::Struct {
            fields: &members,
            len: 1,
        });
        let inner = Column::new(Values::Dict {
            keys: &[0],
            values: (&parent).into(),
        });
        let code = Column::new(Values::Dict {
            keys: &[0, 0],
            values: (&inner).into(),
        });
        let capture = entries(&[
            ("all", "rec.items"),
            ("a", "rec.items[0]"),
            ("b", "rec.items[0]"),
        ]);
        let whole = Expression::from(LaneProgram::standard("rec.items").unwrap());
        let lookup = Expression::from(LaneProgram::standard("rec[k]").unwrap());
        let joined = Expression::from(LaneProgram::standard("[rec, rec[k]]").unwrap());
        let suffix = Expression::from(LaneProgram::standard("box[b].items").unwrap());
        let length = Expression::from(LaneProgram::standard("len(rec.items)").unwrap());
        for trace in [false, true] {
            for first in [&joined, &lookup, &suffix, &capture, &whole] {
                let rec = Leaf::input(code, 2);
                let boxed = Data::one("rec".into(), rec.clone()).history_object();
                let input = Data::from_fields(
                    2,
                    vec![
                        ("rec".into(), rec.clone()),
                        ("box".into(), boxed),
                        (
                            "k".into(),
                            Leaf::input(Column::new(Values::Strs(&["items", "items"])), 2),
                        ),
                        (
                            "b".into(),
                            Leaf::input(Column::new(Values::Strs(&["rec", "rec"])), 2),
                        ),
                    ],
                );
                let context = EvaluationContext::default();
                let mut runner = LaneRunner::new().with_graph_inputs(true, trace);
                let mut faults = Faults::empty(2);
                let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, trace);
                let captured = kernel.eval(first, &input, None, 0, false);
                let selected = captured[0].materialize(1).as_array().unwrap();
                let held = if std::ptr::eq(first, &joined) {
                    let pair = selected.borrow();
                    let items = pair[0].dot("items").unwrap().as_array().unwrap();
                    assert!(Rc::ptr_eq(&items, &pair[1].as_array().unwrap()));
                    items
                } else {
                    selected
                };
                if std::ptr::eq(first, &capture) {
                    for head in &captured[1..] {
                        assert!(Rc::ptr_eq(
                            &head.materialize(1).as_object().unwrap(),
                            &held.borrow()[0].as_object().unwrap(),
                        ));
                    }
                }
                held.borrow_mut().clear();
                let size = kernel.eval(&length, &input, Some(&[1]), 0, false);
                assert_eq!(size[0].materialize(0).to_value(), 0);
                for read in [&lookup, &suffix, &whole] {
                    let current = kernel.eval(read, &input, Some(&[1]), 0, false);
                    assert!(Rc::ptr_eq(
                        &current[0].materialize(0).as_array().unwrap(),
                        &held
                    ));
                }
                inspect::record_columns();
                let sizes = kernel.eval(&length, &input, Some(&[1, 0, 1]), 0, false);
                let log = inspect::columns();
                unopened_length_payloads(&log);
                for (i, n) in [0, 2, 0].into_iter().enumerate() {
                    assert_eq!(sizes[0].materialize(i).to_value(), n);
                }
                drop(kernel);
                assert!(!faults.any(), "{faults:?}");
            }
        }
    }

    #[test]
    fn projected_native_lists_share_their_parent_before_and_after_a_point_capture() {
        let values = [("v", Column::new(Values::I64(&[3, 5])))];
        let item = [(
            "box",
            Column::new(Values::Struct {
                fields: &values,
                len: 2,
            }),
        )];
        let child = Column::new(Values::Struct {
            fields: &item,
            len: 2,
        });
        let fields = [(
            "items",
            Column::new(Values::List {
                offsets: &[0, 2],
                child: (&child).into(),
            }),
        )];
        let parent = Column::new(Values::Struct {
            fields: &fields,
            len: 1,
        });
        let inner = Column::new(Values::Dict {
            keys: &[0],
            values: (&parent).into(),
        });
        let code = Column::new(Values::Dict {
            keys: &[0, 0],
            values: (&inner).into(),
        });
        let expression = |text| Expression::from(LaneProgram::standard(text).unwrap());
        let parent_first = entries(&[("p", "rec"), ("a", "rec.items"), ("head", "rec.items[0]")]);
        let list_first = entries(&[("a", "rec.items"), ("head", "rec.items[0]"), ("p", "rec")]);
        let record = expression("rec");
        let point = expression("rec.items[0]");
        let nested = expression("rec.items[0].box");
        let dynamic = expression("rec[k]");
        let sizes = expression("len(rec.items)");
        let narrow = entries(&[
            ("v", "rec.items[0].box.v"),
            ("values", "map(rec.items, #.box.v)"),
        ]);
        for trace in [false, true] {
            for first in [&record, &parent_first, &list_first, &point, &nested] {
                let rec = Leaf::input(code, 2);
                let input = Data::from_fields(
                    2,
                    vec![
                        ("rec".into(), rec.clone()),
                        (
                            "k".into(),
                            Leaf::input(Column::new(Values::Strs(&["items", "items"])), 2),
                        ),
                    ],
                );
                let mut runner = LaneRunner::new().with_graph_inputs(true, trace);
                let mut faults = Faults::empty(2);
                let context = EvaluationContext::default();
                let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, trace);
                inspect::record_columns();
                let cold = kernel.eval(&narrow, &input, Some(&[1]), 0, false);
                let log = inspect::columns();
                assert_eq!(cold[1].materialize(0).to_value(), json!([3, 5]));
                assert!(!rec.any_records(|_| true));
                assert_eq!(work(&log, "native item receivers"), 0, "{log:?}");
                for name in [
                    "record item objects",
                    "packed object adapter",
                    "woven cells",
                    "native object materialized",
                    "native list materialized",
                ] {
                    assert_eq!(work(&log, name), 0, "{log:?}");
                }
                inspect::record_columns();
                let result = kernel.eval(first, &input, Some(&[1]), 0, false);
                let log = inspect::columns();
                assert_eq!(work(&log, "woven cells"), 0, "{log:?}");
                let head = if std::ptr::eq(first, &point) || std::ptr::eq(first, &nested) {
                    assert_eq!(work(&log, "packed list rows"), 0, "{log:?}");
                    assert_eq!(
                        work(&log, "record item objects"),
                        usize::from(std::ptr::eq(first, &point)),
                        "{log:?}"
                    );
                    let value = result[0].materialize(0);
                    if std::ptr::eq(first, &nested) {
                        value
                    } else {
                        value.dot("box").unwrap()
                    }
                } else {
                    let (p, all, head) = if std::ptr::eq(first, &list_first) {
                        (2, 0, 1)
                    } else {
                        (0, 1, 2)
                    };
                    let held = result[p]
                        .materialize(0)
                        .dot("items")
                        .unwrap()
                        .as_array()
                        .unwrap();
                    assert_eq!(work(&log, "packed list rows"), 1, "{log:?}");
                    if result.len() > 1 {
                        assert!(Rc::ptr_eq(
                            &held,
                            &result[all].materialize(0).as_array().unwrap()
                        ));
                        assert!(Rc::ptr_eq(
                            &held.borrow()[0].as_object().unwrap(),
                            &result[head].materialize(0).as_object().unwrap(),
                        ));
                    }
                    let member = held.borrow()[0].dot("box").unwrap();
                    member
                };
                head.dot_insert("v", json!(42).into());
                let updated = kernel.eval(&narrow, &input, Some(&[1, 0, 1]), 0, false);
                for (i, expected) in [42, 3, 42].into_iter().enumerate() {
                    assert_eq!(updated[0].materialize(i).to_value(), expected);
                    assert_eq!(updated[1].materialize(i).to_value(), json!([expected, 5]));
                }
                let values = kernel.eval(&dynamic, &input, Some(&[1]), 0, false);
                let held = values[0].materialize(0).as_array().unwrap();
                let current = held.borrow()[0].dot("box").unwrap();
                assert!(Rc::ptr_eq(
                    &head.as_object().unwrap(),
                    &current.as_object().unwrap()
                ));
                held.borrow_mut().clear();
                let lengths = kernel.eval(&sizes, &input, None, 0, false);
                assert_eq!(lengths[0].materialize(0).to_value(), 2);
                assert_eq!(lengths[0].materialize(1).to_value(), 0);
                drop(kernel);
                assert!(!faults.any(), "{faults:?}");
                let (fresh, errors, work) = evaluate(&sizes, &input, Some(&[1]), trace);
                assert!(!errors.any(), "{errors:?}");
                assert_eq!(fresh[0].materialize(0).to_value(), 2);
                unopened_length_payloads(&work);
            }
        }
    }

    #[test]
    fn scalar_list_returns_keep_dense_and_repeated_sparse_coordinates() {
        use crate::compiled::leaf::{Array, Store};

        let read = entries(&[("result", "items")]);
        let items = Array::parts(Store::Bool(vec![5]), Some(vec![5]), 3);
        let values = Leaf::typed(Array::lists(vec![0, 2, 2, 3], items));
        let dense = Data::one("items".into(), values.clone());
        let sparse = Data::one(
            "items".into(),
            Leaf::scattered(values, Rc::from([0, 2, 3]), 4),
        );
        for trace in [false, true] {
            let (results, faults, log) = evaluate(&read, &dense, None, trace);
            assert!(!faults.any(), "{faults:?}");
            assert_eq!(work(&log, "scalar list results forwarded"), 3, "{log:?}");
            assert_eq!(work(&log, "native list materialized"), 0, "{log:?}");
            assert!(results[0].same(&dense.fields[0].1));
            let (results, faults, log) = evaluate(&read, &sparse, Some(&[3, 0, 3, 1, 2]), trace);
            assert!(!faults.any(), "{faults:?}");
            assert_eq!(work(&log, "scalar list results forwarded"), 5, "{log:?}");
            assert_eq!(work(&log, "native list materialized"), 0, "{log:?}");
            assert_eq!(work(&log, "full scatter"), 0, "{log:?}");
            let rows: Vec<_> = (0..5)
                .map(|row| {
                    assert!(results[0].present_at(row));
                    results[0].materialize(row).to_value()
                })
                .collect();
            assert_eq!(json!(rows), json!([[true], [true, null], [true], null, []]));
        }
    }

    #[test]
    fn primitive_list_returns_keep_lane_member_semantics_and_the_parent_handle() {
        let child = Column::new(Values::I64(&[7, 9]));
        let fields = [(
            "items",
            Column::new(Values::List {
                offsets: &[0, 2],
                child: (&child).into(),
            }),
        )];
        let parent = Column::new(Values::Struct {
            fields: &fields,
            len: 1,
        });
        let coded = Column::new(Values::Dict {
            keys: &[0],
            values: (&parent).into(),
        });
        let read = entries(&[
            ("all", "rec.items"),
            ("missing", "rec.items[0].v"),
            ("parent", "rec"),
        ]);
        let length = Expression::from(LaneProgram::standard("len(rec.items)").unwrap());
        for trace in [false, true] {
            let input = Data::one("rec".into(), Leaf::input(coded, 1));
            let context = EvaluationContext::default();
            let mut runner = LaneRunner::new().with_graph_inputs(true, trace);
            let mut faults = Faults::empty(1);
            let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, trace);
            let values = kernel.eval(&read, &input, None, 0, false);
            let current = values[0].materialize(0).as_array().unwrap();
            let parent = values[2]
                .materialize(0)
                .dot("items")
                .unwrap()
                .as_array()
                .unwrap();
            assert!(Rc::ptr_eq(&current, &parent));
            assert_eq!(values[1].materialize(0).to_value(), Value::Null);
            current.borrow_mut().pop();
            let size = kernel.eval(&length, &input, None, 0, false);
            assert_eq!(size[0].materialize(0).to_value(), 1);
            drop(kernel);
            assert!(!faults.any(), "{faults:?}");
        }
    }

    #[test]
    fn a_cold_mixed_native_list_links_only_the_reached_sources() {
        let fields = [("v", Column::new(Values::I64(&[4, 6])))];
        let child = Column::new(Values::Struct {
            fields: &fields,
            len: 2,
        });
        let list = Column::new(Values::List {
            offsets: &[0, 1, 2],
            child: (&child).into(),
        });
        let capture = entries(&[("all", "out"), ("a", "out[0]"), ("b", "out[0]")]);
        let point = Expression::from(LaneProgram::standard("out[0]").unwrap());
        let length = Expression::from(LaneProgram::standard("len(out)").unwrap());
        for trace in [false, true] {
            let reached = Leaf::input(list, 2);
            let hidden = Leaf::input(list, 2);
            let mixed = Leaf::stitched(
                vec![
                    reached.clone(),
                    hidden.clone(),
                    Leaf::Any(Rc::from([json!([{"v":9}]).into()])),
                ],
                Rc::from([(0, 0), (1, 0), (0, 1), (2, 0)]),
            );
            let source = Data::one("out".into(), reached.clone());
            let input = Data::one("out".into(), Leaf::masked(mixed, &Rc::from([0b1101])));
            let mut runner = LaneRunner::new().with_graph_inputs(true, trace);
            let mut faults = Faults::empty(4);
            let context = EvaluationContext::default();
            let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, trace);
            inspect::record_columns();
            let sizes = kernel.eval(&length, &input, Some(&[2]), 0, false);
            let log = inspect::columns();
            assert_eq!(sizes[0].materialize(0).to_value(), 1);
            unopened_length_payloads(&log);
            assert!(!reached.any_records(|_| true));
            inspect::record_columns();
            let held = kernel.eval(&capture, &input, Some(&[2, 1, 3, 2]), 0, false);
            let log = inspect::columns();
            assert_eq!(work(&log, "packed routed parents"), 2, "{log:?}");
            assert_eq!(work(&log, "record item objects"), 1, "{log:?}");
            assert_eq!(work(&log, "woven cells"), 0, "{log:?}");
            assert_eq!(work(&log, "packed object adapter"), 0, "{log:?}");
            let current = held[0].materialize(0).as_array().unwrap();
            assert_eq!(held[0].materialize(1).to_value(), Value::Null);
            assert!(Rc::ptr_eq(
                &current,
                &held[0].materialize(3).as_array().unwrap()
            ));
            let head = kernel.eval(&point, &source, Some(&[1]), 0, false);
            assert!(Rc::ptr_eq(
                &current.borrow()[0].as_object().unwrap(),
                &head[0].materialize(0).as_object().unwrap()
            ));
            current.borrow_mut().clear();
            let sizes = kernel.eval(&length, &source, None, 0, false);
            assert_eq!(sizes[0].materialize(0).to_value(), 1);
            assert_eq!(sizes[0].materialize(1).to_value(), 0);
            assert!(!hidden.any_records(|_| true));
            drop(kernel);
            assert!(!faults.any(), "{faults:?}");
        }
    }

    #[test]
    fn nested_gathers_do_not_use_the_positions_buffer_as_the_occurrence() {
        let length = Expression::from(LaneProgram::standard("len(out)").unwrap());
        for trace in [false, true] {
            for reuse in [false, true] {
                let at = Rc::<[usize]>::from([2, 2, 2]);
                let first = ranked(false).pick(&at);
                let mut runner = LaneRunner::new().with_graph_inputs(true, trace);
                let owner = runner.packed_owner().clone();
                let one = first.lane_rows(&owner, None);
                let next = if reuse {
                    at.clone()
                } else {
                    Rc::from([2, 2, 2])
                };
                let twice = first.pick(&next);
                let two = twice.lane_rows(&owner, None);
                let arrays = two
                    .iter()
                    .map(|v| v.as_array().unwrap())
                    .collect::<Vec<_>>();
                assert!(Rc::ptr_eq(&arrays[0], &one[2].as_array().unwrap()));
                for (i, array) in arrays.iter().enumerate() {
                    assert!(arrays[..i].iter().all(|other| !Rc::ptr_eq(array, other)));
                }
                arrays[2].borrow_mut().clear();
                assert!(one
                    .iter()
                    .all(|v| v.as_array().unwrap().borrow().len() == 3));
                let arguments = Data::one("out".into(), twice.clone());
                let mut faults = Faults::empty(3);
                let context = EvaluationContext::default();
                let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, trace);
                inspect::record_columns();
                let sizes = kernel.eval(&length, &arguments, Some(&[2, 0, 2, 1]), 0, false);
                let log = inspect::columns();
                for (i, n) in [0, 3, 0, 3].into_iter().enumerate() {
                    assert_eq!(sizes[0].materialize(i).to_value(), n);
                }
                assert!(
                    (3..=4).contains(&work(&log, "packed live lengths")),
                    "{log:?}"
                );
                unopened_length_payloads(&log);
                drop(kernel);
                assert!(!faults.any(), "{faults:?}");
                let reordered = twice
                    .borrow_rows(&Rc::from([2, 0, 2, 1]))
                    .lane_rows(&owner, None);
                for (i, row) in [2, 0, 2, 1].into_iter().enumerate() {
                    assert!(Rc::ptr_eq(&arrays[row], &reordered[i].as_array().unwrap()));
                }
            }
        }
    }

    #[test]
    fn borrowed_plain_list_scopes_reuse_sparse_and_dense_gather_shells() {
        let length = Expression::from(LaneProgram::standard("len(items)").unwrap());
        let dynamic = Expression::from(LaneProgram::standard("$root[k]").unwrap());
        let arguments = Data::one("args".into(), ranked(false).pick(&Rc::from([0, 2])));
        let (domain, errors) = super::Domain::open(&arguments, "args", false);
        assert!(errors.is_empty());
        for trace in [false, true] {
            let list = List::leaf(Leaf::nulls(4099), Rc::from([0, 4096, 4099]), Rc::from([3]));
            let gather = list.pick(&Rc::from([1, 1]));
            let parent = Data::from_fields(
                2,
                vec![
                    ("items".into(), gather.clone()),
                    (
                        "k".into(),
                        Leaf::input(Column::new(Values::Strs(&["items", "items"])), 2),
                    ),
                ],
            );
            let borrowed = parent.borrow_rows(&Rc::from([1, 0, 1]));
            let dense = domain.parents(&parent);
            let sparse = domain.scope_at(&parent, "arg", None, &Rc::from([5, 0, 4]));
            let (cold, errors, log) = evaluate(&length, &borrowed, None, trace);
            assert!(!errors.any(), "{errors:?}");
            assert_eq!(cold[0].materialize(0).to_value(), 3);
            assert_eq!(work(&log, "list live lengths"), 0);
            unopened_length_payloads(&log);
            let owner = Rc::new(());
            inspect::record_columns();
            let held = gather.lane_rows(&owner, None);
            assert_eq!(work(&inspect::columns(), "list items materialized"), 6);
            let first = held[0].as_array().unwrap();
            let second = held[1].as_array().unwrap();
            assert!(!Rc::ptr_eq(&first, &second));
            first.borrow_mut().pop();
            second.borrow_mut().push(Variable::Null);
            for promoted in [false, true] {
                if promoted {
                    inspect::record_columns();
                    let column = borrowed.materialize_field("items");
                    let values = column.materialize_column();
                    assert!(Rc::ptr_eq(&values.variable(0).as_array().unwrap(), &second));
                    assert!(Rc::ptr_eq(&values.variable(1).as_array().unwrap(), &first));
                    assert!(Rc::ptr_eq(&values.variable(2).as_array().unwrap(), &second));
                    assert!(Rc::ptr_eq(
                        &gather.materialize_column().variable(1).as_array().unwrap(),
                        &second
                    ));
                    assert_eq!(work(&inspect::columns(), "list items materialized"), 0);
                    first.borrow_mut().push(Variable::Null);
                    second.borrow_mut().clear();
                }
                for (scope, rows) in [
                    (&borrowed, &[1usize, 0, 1][..]),
                    (&dense, &[0, 0, 0, 0, 1, 1, 1][..]),
                    (&sparse, &[1, 0, 1][..]),
                ] {
                    inspect::record_columns();
                    let field = scope.materialize_field("items");
                    assert!(ListParents::bind(&field).is_none());
                    let arrays = field.lane_rows(&owner, None);
                    assert_eq!(work(&inspect::columns(), "list items materialized"), 0);
                    let (sizes, errors, log) = evaluate(&length, scope, None, trace);
                    assert!(!errors.any(), "{errors:?}");
                    assert_eq!(work(&log, "list live lengths"), rows.len(), "{log:?}");
                    unopened_length_payloads(&log);
                    for (i, &row) in rows.iter().enumerate() {
                        let original = held[row].as_array().unwrap();
                        assert!(Rc::ptr_eq(&arrays[i].as_array().unwrap(), &original));
                        assert_eq!(sizes[0].materialize(i).to_value(), original.borrow().len());
                    }
                }
                let (values, errors, log) = evaluate(&dynamic, &borrowed, Some(&[2, 1, 0]), trace);
                assert!(!errors.any(), "{errors:?}");
                assert_eq!(work(&log, "list items materialized"), 0);
                for (i, expected) in [&second, &first, &second].into_iter().enumerate() {
                    assert!(Rc::ptr_eq(
                        expected,
                        &values[0].materialize(i).as_array().unwrap()
                    ));
                }
                let fresh = gather.pick(&Rc::from([1, 0]));
                let (sizes, errors, log) =
                    evaluate(&length, &Data::one("items".into(), fresh), None, trace);
                assert!(!errors.any(), "{errors:?}");
                assert_eq!(sizes[0].materialize(0).to_value(), 3);
                assert_eq!(sizes[0].materialize(1).to_value(), 3);
                unopened_length_payloads(&log);
            }
        }
    }

    #[test]
    fn packed_observation_restores_the_picked_plain_sibling_without_a_new_gather() {
        let owner = Rc::new(());
        let source = List::leaf(Leaf::nulls(9), Rc::from([0, 3, 6, 9]), Rc::from([7]));
        let obj = Data::from_fields(
            3,
            vec![("a".into(), source.clone()), ("b".into(), ranked(false))],
        )
        .history_object()
        .pick(&Rc::from([0, 0]));
        let held = obj.lane_rows(&owner, None);
        let first = held[0].dot("a").unwrap().as_array().unwrap();
        let second = held[1].dot("a").unwrap().as_array().unwrap();
        assert!(!Rc::ptr_eq(&first, &second));
        second.borrow_mut().clear();
        let packed = held[1].dot("b").unwrap();
        let check = |record: Variable| {
            let plain = record.dot("a").unwrap().as_array().unwrap();
            assert!(Rc::ptr_eq(&plain, &second));
            assert!(plain.borrow().is_empty());
            assert!(Rc::ptr_eq(
                &record.dot("b").unwrap().as_array().unwrap(),
                &packed.as_array().unwrap(),
            ));
        };
        inspect::record_columns();
        let returned = obj.live_return(&owner, None, obj.clone());
        let log = inspect::columns();
        assert_eq!(work(&log, "packed return overlays"), 2, "{log:?}");
        assert_eq!(work(&log, "list items materialized"), 0, "{log:?}");
        assert_eq!(work(&log, "record item objects"), 0, "{log:?}");
        check(returned.materialize(1));
        assert!(Rc::ptr_eq(
            &first,
            &returned
                .materialize(0)
                .dot("a")
                .unwrap()
                .as_array()
                .unwrap()
        ));
        let order = Rc::<[usize]>::from([1, 0, 1]);
        let sparse = obj.live_return(&owner, Some(&order), obj.borrow_rows(&order));
        check(sparse.materialize(0));
        check(sparse.materialize(2));
        let mut published = Data::from_fields(
            2,
            vec![
                ("record".into(), obj.clone()),
                (
                    "alias".into(),
                    Leaf::Any(Rc::from([Variable::Null, packed.clone()])),
                ),
            ],
        );
        inspect::record_columns();
        published.bind_escaped_lists(&owner);
        let log = inspect::columns();
        assert_eq!(work(&log, "packed aliased lists"), 1, "{log:?}");
        assert_eq!(work(&log, "native parents with live members"), 1, "{log:?}");
        assert_eq!(work(&log, "list items materialized"), 0, "{log:?}");
        assert_eq!(work(&log, "record item objects"), 0, "{log:?}");
        check(published.fields[0].1.materialize(1));
        assert_eq!(first.borrow().len(), 3);
        assert!(!source.exposed_lists());

        // Keeping b outside the published registers is not a reason to
        // rebuild the record. The stored a must not qualify itself.
        let mut inactive = Data::one("record".into(), obj.clone());
        inspect::record_columns();
        inactive.bind_escaped_lists(&owner);
        let other = obj.live_return(&Rc::new(()), None, obj.clone());
        let log = inspect::columns();
        assert!(inactive.fields[0].1.same(&obj));
        assert!(other.same(&obj));
        assert_eq!(work(&log, "packed aliased lists"), 0, "{log:?}");
        assert_eq!(work(&log, "native parents with live members"), 0, "{log:?}");
        unopened_length_payloads(&log);
    }

    #[test]
    fn observing_only_a_packed_member_never_lends_the_cold_plain_sibling() {
        let owner = Rc::new(());
        let plain = List::leaf(
            Leaf::nulls(4102),
            Rc::from([0, 4096, 4099, 4102]),
            Rc::from([7]),
        );
        let mut data = Data::from_fields(
            3,
            vec![
                ("a".into(), plain.clone()),
                ("hidden".into(), Leaf::masked(plain.clone(), &Rc::from([1]))),
                ("b".into(), ranked(false)),
            ],
        );
        data.order = Some(vec![
            ("b".into(), Rc::from([7])),
            ("hidden".into(), Rc::from([1])),
            ("a".into(), Rc::from([7])),
        ]);
        let obj = data.history_object().pick(&Rc::from([0, 2]));
        let field = Data::materialize_member(&obj, "b");
        let held = field.lane_rows(&owner, Some(&[1]));
        let selected = Rc::<[usize]>::from([1]);
        inspect::record_columns();
        let returned = obj.live_return(&owner, Some(&selected), obj.borrow_rows(&selected));
        let record = returned.materialize(0);
        let log = inspect::columns();
        assert_eq!(work(&log, "list items materialized"), 3, "{log:?}");
        assert_eq!(work(&log, "record item objects"), 0, "{log:?}");
        assert_eq!(work(&log, "native parents with live members"), 1, "{log:?}");
        assert!(!obj.exposed_lists());
        assert!(!plain.exposed_lists());
        assert!(record.dot("hidden").is_none());
        assert!(Rc::ptr_eq(
            &held[1].as_array().unwrap(),
            &record.dot("b").unwrap().as_array().unwrap()
        ));
        let keys = record.as_object().unwrap();
        assert_eq!(
            keys.borrow()
                .iter()
                .map(|(key, _)| key.as_str())
                .collect::<Vec<_>>(),
            ["b", "a"]
        );
    }

    #[test]
    fn a_plain_list_projection_shares_the_picked_parent_and_survives_a_sibling_merge() {
        let list = List::leaf(Leaf::nulls(4099), Rc::from([0, 4096, 4099]), Rc::from([3]));
        let parent = Data::one("items".into(), list.clone())
            .history_object()
            .pick(&Rc::from([1, 1]));
        let child = Data::materialize_member(&parent, "items");
        let owner = Rc::new(());
        let held = parent.lane_rows(&owner, None);
        let first = held[0].dot("items").unwrap().as_array().unwrap();
        let second = held[1].dot("items").unwrap().as_array().unwrap();
        assert!(!Rc::ptr_eq(&first, &second));
        second.borrow_mut().clear();
        let tag = Leaf::input(Column::new(Values::I64(&[7, 7])), 2);
        let patch = Leaf::masked(
            Data::one("tag".into(), tag).history_object(),
            &Rc::from([2]),
        );
        inspect::record_columns();
        let merged = Data::field(Some(&parent), &patch);
        let rows = merged.lane_rows(&owner, None);
        assert_eq!(rows[1].to_value(), json!({"items":[], "tag":7}));
        assert!(Rc::ptr_eq(
            &second,
            &rows[1].dot("items").unwrap().as_array().unwrap()
        ));
        for source in [child, Data::materialize_member(&merged, "items")] {
            let values = source.lane_rows(&owner, None);
            assert!(Rc::ptr_eq(&first, &values[0].as_array().unwrap()));
            assert!(Rc::ptr_eq(&second, &values[1].as_array().unwrap()));
        }
        assert_eq!(work(&inspect::columns(), "list items materialized"), 0);
        let raw = list.lane_rows(&owner, Some(&[1]))[1].as_array().unwrap();
        assert!(!Rc::ptr_eq(&first, &raw));
        raw.borrow_mut().pop();
        let input = Data::one("rec".into(), merged);
        let length = Expression::from(LaneProgram::standard("len(rec.items)").unwrap());
        let (sizes, faults, log) = evaluate(&length, &input, Some(&[1, 0, 1]), true);
        assert!(!faults.any(), "{faults:?}");
        assert_eq!(sizes[0].materialize(0).to_value(), 0);
        assert_eq!(sizes[0].materialize(1).to_value(), 3);
        unopened_length_payloads(&log);
    }

    #[test]
    fn borrowed_plain_list_promotion_keeps_explicit_null_separate_from_missing() {
        use crate::compiled::leaf::ListMask;

        let list = List::packed(
            Leaf::nulls(2),
            Rc::from([0, 1, 1, 2]),
            ListMask::bind(vec![1], &Leaf::masked(Leaf::nulls(3), &Rc::from([3]))),
        );
        let view = list.borrow_rows(&Rc::from([2, 1, 0, 1]));
        let held = list.lane_rows(&Rc::new(()), Some(&[0]))[0]
            .as_array()
            .unwrap();
        held.borrow_mut().clear();
        let dense = view.materialize_column();
        for (i, present) in [false, true, true, true].into_iter().enumerate() {
            assert_eq!(view.present_at(i), present);
            assert_eq!(dense.valid(i), present);
        }
        assert_eq!(dense.variable(1).to_value(), Value::Null);
        assert!(Rc::ptr_eq(&held, &dense.variable(2).as_array().unwrap()));
    }

    #[test]
    fn ordinary_kernel_exposure_of_a_dense_plain_list_preserves_dropped_edits() {
        let all = Expression::from(LaneProgram::standard("items").unwrap());
        let point = Expression::from(LaneProgram::standard("items[0]").unwrap());
        for trace in [false, true] {
            let list = List::leaf(
                Leaf::input(Column::new(Values::I64(&[3, 7])), 2),
                Rc::from([0, 2]),
                Rc::from([1]),
            );
            let _ = list.materialize_column();
            let mut input = Data::one("items".into(), list);
            let (values, faults, log) = evaluate(&all, &input, None, trace);
            assert!(!faults.any(), "{faults:?}");
            assert_eq!(work(&log, "list items materialized"), 0);
            values[0]
                .materialize(0)
                .as_array()
                .unwrap()
                .borrow_mut()
                .reverse();
            drop(values);
            let (head, errors, log) = evaluate(&point, &input, Some(&[0]), trace);
            assert!(!errors.any(), "{errors:?}");
            assert_eq!(head[0].materialize(0).to_value(), 7);
            assert_eq!(work(&log, "list items materialized"), 0);
            input.isolate_output(&[]);
            assert_eq!(
                input.materialize_field("items").materialize(0).to_value(),
                json!([7, 3])
            );
        }
    }

    #[test]
    fn reopening_a_plain_list_keeps_cold_spans_and_live_parent_order() {
        let list = List::leaf(Leaf::nulls(4099), Rc::from([0, 4096, 4099]), Rc::from([3]));
        let held = list.lane_rows(&Rc::new(()), Some(&[1]))[1]
            .as_array()
            .unwrap();
        *held.borrow_mut() = vec![json!(7).into(), json!(8).into()];
        let input = Data::one("items".into(), list.borrow_rows(&Rc::from([1, 0, 1])));
        inspect::record_columns();
        let (domain, errors) = super::Domain::open(&input, "items", false);
        assert!(errors.is_empty());
        assert_eq!(domain.offsets.range(0), 0..2);
        assert_eq!(domain.offsets.range(1), 2..4098);
        assert_eq!(domain.offsets.range(2), 4098..4100);
        let child = domain.items.materialize_field("");
        assert_eq!(child.materialize(0).to_value(), 7);
        assert_eq!(child.materialize(4099).to_value(), 8);
        let log = inspect::columns();
        assert_eq!(work(&log, "list live item handles"), 2, "{log:?}");
        assert_eq!(work(&log, "list items materialized"), 0, "{log:?}");
    }

    #[test]
    fn list_waves_borrow_the_parent_array_for_every_child() {
        let arguments = Data::one("args".into(), ranked(false).pick(&Rc::from([0, 2])));
        let (domain, errors) = super::Domain::open(&arguments, "args", false);
        assert!(errors.is_empty());
        let source = ranked(false).pick(&Rc::from([0, 0]));
        let owner = Rc::new(());
        let held = source.lane_rows(&owner, None);
        held[1].as_array().unwrap().borrow_mut().clear();
        let parent = Data::one("items".into(), source);
        let dense = domain.parents(&parent);
        let sparse = domain.scope_at(&parent, "arg", None, &Rc::from([5, 0, 4]));
        for (scope, rows) in [
            (&dense, &[0usize, 0, 0, 0, 1, 1, 1][..]),
            (&sparse, &[1, 0, 1][..]),
        ] {
            inspect::record_columns();
            let items = scope.materialize_field("items").lane_rows(&owner, None);
            let log = inspect::columns();
            assert_eq!(work(&log, "packed list rows"), 0, "{log:?}");
            for (i, &row) in rows.iter().enumerate() {
                assert!(Rc::ptr_eq(
                    &held[row].as_array().unwrap(),
                    &items[i].as_array().unwrap()
                ));
            }
        }
    }

    #[test]
    fn a_sparse_record_merge_retains_the_selected_child_receiver() {
        let old = Data::one("items".into(), ranked(false))
            .history_object()
            .pick(&Rc::from([0, 0]));
        let owner = Rc::new(());
        let held = old.lane_rows(&owner, None);
        let second = held[1].dot("items").unwrap().as_array().unwrap();
        second.borrow_mut().clear();
        let tag = Leaf::input(Column::new(Values::I64(&[7, 7])), 2);
        let patch = Leaf::masked(
            Data::one("tag".into(), tag).history_object(),
            &Rc::from([2]),
        );
        inspect::record_columns();
        let merged = Data::field(Some(&old), &patch);
        let current = merged.lane_rows(&owner, Some(&[1]));
        let log = inspect::columns();
        assert_eq!(work(&log, "structural object merges"), 1, "{log:?}");
        assert_eq!(work(&log, "record item objects"), 0, "{log:?}");
        assert_eq!(current[1].to_value(), json!({"items":[], "tag":7}));
        assert!(Rc::ptr_eq(
            &second,
            &current[1].dot("items").unwrap().as_array().unwrap()
        ));
        let first = merged.lane_rows(&owner, Some(&[0]));
        assert!(first[0].dot("tag").is_none());
        assert!(Rc::ptr_eq(
            &held[0].dot("items").unwrap().as_array().unwrap(),
            &first[0].dot("items").unwrap().as_array().unwrap(),
        ));
    }

    #[test]
    fn packed_occurrences_survive_structural_parents_and_borrowed_issues() {
        let capture = entries(&[("all", "out"), ("a", "out[0]"), ("b", "out[0]")]);
        let length = Expression::from(LaneProgram::standard("len(parent.items)").unwrap());
        let indexed = entries(&[
            ("head", "parent.items[0].v"),
            ("all", "map(parent.items, #.v)"),
        ]);
        let header = Expression::from(LaneProgram::standard("len($)").unwrap());
        let dynamic = Expression::from(LaneProgram::standard("parent[k]").unwrap());
        let dynamic_len = Expression::from(LaneProgram::standard("len(parent[k])").unwrap());
        let probes = Expression::from(
            LaneProgram::standard("[keys(parent), type(parent), parent[k] == null]").unwrap(),
        );
        for trace in [false, true] {
            for repeated in [false, true] {
                let source = ranked(false);
                let child = if repeated {
                    source.pick(&Rc::from([0, 0]))
                } else {
                    source
                };
                let rows = child.len();
                let target = usize::from(repeated);
                let direct = Data::one("out".into(), child.clone());
                let parent = Data::one("items".into(), child.clone()).history_object();
                let record = Data::from_fields(
                    rows,
                    vec![
                        ("parent".into(), parent.clone()),
                        (
                            "k".into(),
                            Leaf::Any(vec![Variable::from(json!("items")); rows].into()),
                        ),
                    ],
                );
                let mut runner = LaneRunner::new().with_graph_inputs(true, trace);
                let mut faults = Faults::empty(rows);
                let context = EvaluationContext::default();
                let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, trace);
                let lent = kernel.eval(&capture, &direct, None, 0, false);
                let current = lent[0].materialize(target).as_array().unwrap();
                current.borrow_mut().pop();
                current.borrow_mut()[0] = json!({"v":28}).into();
                let repeated_issue = [target, target, 1 - target];
                for issue in [&[target][..], &repeated_issue[..], &[1, 0][..]] {
                    inspect::record_columns();
                    let sizes = kernel.eval(&length, &record, Some(issue), 0, false);
                    let log = inspect::columns();
                    unopened_length_payloads(&log);
                    assert!(
                        (1..=issue.len()).contains(&work(&log, "packed live lengths")),
                        "{log:?}"
                    );
                    let argument = kernel
                        .predicate(
                            &header,
                            &record,
                            Some(issue),
                            0,
                            Some(&child),
                            &Capture::Commit,
                        )
                        .columns();
                    inspect::record_columns();
                    let values = kernel.eval(&indexed, &record, Some(issue), 0, false);
                    let log = inspect::columns();
                    assert_eq!(work(&log, "record item objects"), 0, "{log:?}");
                    assert_eq!(work(&log, "packed object adapter"), 0, "{log:?}");
                    let keys = kernel.eval(&dynamic, &record, Some(issue), 0, false);
                    let lengths = kernel.eval(&dynamic_len, &record, Some(issue), 0, false);
                    for (i, &row) in issue.iter().enumerate() {
                        let expected = lent[0].materialize(row).as_array().unwrap();
                        let n = expected.borrow().len();
                        assert_eq!(sizes[0].materialize(i).to_value(), n);
                        assert_eq!(argument[0].materialize(i).to_value(), n);
                        assert_eq!(lengths[0].materialize(i).to_value(), n);
                        assert!(Rc::ptr_eq(
                            &expected,
                            &keys[0].materialize(i).as_array().unwrap()
                        ));
                        let first = if row == target {
                            json!(28)
                        } else if repeated {
                            json!(2)
                        } else {
                            Value::Null
                        };
                        assert_eq!(values[0].materialize(i).to_value(), first);
                        assert_eq!(
                            values[1]
                                .materialize(i)
                                .to_value()
                                .as_array()
                                .unwrap()
                                .len(),
                            n
                        );
                    }
                }
                let held = current.borrow_mut();
                inspect::record_columns();
                let metadata = kernel.eval(&probes, &record, Some(&[target]), 0, false);
                let log = inspect::columns();
                drop(held);
                assert_eq!(metadata[0].materialize(0).to_value()[0], json!(["items"]));
                unopened_length_payloads(&log);
                drop(kernel);
                assert!(!faults.any(), "{faults:?}");
                let owner = runner.packed_owner();
                let order = Rc::<[usize]>::from([1, 0]);
                let reordered = parent.pick(&order);
                let moved_child = Data::one("items".into(), child.pick(&order)).history_object();
                for (view, positions) in [
                    (&parent, &[0usize, 1, 2][..rows]),
                    (&reordered, &order[..]),
                    (&moved_child, &order[..]),
                ] {
                    let lane = view.lane_rows(owner, None);
                    let returned = view.live_return(owner, None, view.clone());
                    let mut published = Data::from_fields(
                        view.len(),
                        vec![
                            ("record".into(), view.clone()),
                            ("held".into(), lent[0].pick(&Rc::from(positions))),
                        ],
                    );
                    published.bind_escaped_lists(owner);
                    for (i, &row) in positions.iter().enumerate() {
                        let expected = lent[0].materialize(row).as_array().unwrap();
                        for value in [
                            lane[i].clone(),
                            returned.materialize(i),
                            published.fields[0].1.materialize(i),
                        ] {
                            assert!(Rc::ptr_eq(
                                &value.dot("items").unwrap().as_array().unwrap(),
                                &expected
                            ));
                        }
                    }
                }
                let masked = Leaf::masked(child, &Rc::from([1u64 << target]));
                let masked = Data::one("items".into(), masked).history_object();
                let result = masked.live_return(owner, None, masked.clone());
                assert!(result.materialize(1 - target).dot("items").is_none());
                assert!(Rc::ptr_eq(
                    &result
                        .materialize(target)
                        .dot("items")
                        .unwrap()
                        .as_array()
                        .unwrap(),
                    &current,
                ));
                let (fresh, errors, log) = evaluate(&length, &record, Some(&[target]), trace);
                assert!(!errors.any(), "{errors:?}");
                assert_eq!(fresh[0].materialize(0).to_value(), 4);
                assert_eq!(work(&log, "packed live lengths"), 0);
            }
        }
    }

    #[test]
    fn prebuilt_rejoins_keep_a_duplicate_even_when_physical_rows_form_an_identity() {
        let child = ranked(false).pick(&Rc::from([0, 0, 1, 2]));
        let joined = Leaf::stitched(vec![child.clone()], Rc::from([(0, 1), (0, 2), (0, 3)]));
        let mixed = Leaf::stitched(
            vec![joined.clone(), Leaf::nulls(1)],
            Rc::from([(0, 0), (1, 0), (0, 2)]),
        );
        let owner = Rc::new(());
        let held = child.lane_rows(&owner, None);
        let second = held[1].as_array().unwrap();
        second.borrow_mut().clear();
        for source in [joined, mixed] {
            inspect::record_columns();
            let rows = source.lane_rows(&owner, Some(&[0]));
            let log = inspect::columns();
            assert!(Rc::ptr_eq(&rows[0].as_array().unwrap(), &second));
            assert_eq!(work(&log, "record item objects"), 0);
            assert_eq!(work(&log, "packed list rows"), 0);
        }
    }

    #[test]
    fn native_rejoins_built_before_a_capture_retain_the_repeated_child() {
        let fields = [("v", Column::new(Values::I64(&[2, 4])))];
        let item = Column::new(Values::Struct {
            fields: &fields,
            len: 2,
        });
        let native = Column::new(Values::List {
            offsets: &[0, 2],
            child: (&item).into(),
        });
        let coded = Column::new(Values::Dict {
            keys: &[0],
            values: (&native).into(),
        });
        for column in [native, coded] {
            let raw = Leaf::input(column, 1);
            let child = raw.pick(&Rc::from([0, 0]));
            let joined = Leaf::stitched(vec![child.clone()], Rc::from([(0, 1)]));
            let mixed = Leaf::stitched(
                vec![joined.clone(), Leaf::nulls(1)],
                Rc::from([(0, 0), (1, 0)]),
            );
            let outer = Leaf::stitched(
                vec![mixed.clone(), Leaf::nulls(1)],
                Rc::from([(0, 0), (1, 0)]),
            );
            assert!(!raw.any_records(|_| true));
            let owner = Rc::new(());
            assert!(child.native_receivers().is_some());
            let held = child.lane_rows(&owner, None);
            let second = held[1].as_array().unwrap();
            second.borrow_mut().clear();
            assert_eq!(held[0].as_array().unwrap().borrow().len(), 2);
            for source in [joined, mixed, outer] {
                inspect::record_columns();
                let rows = source.lane_rows(&owner, Some(&[0]));
                let log = inspect::columns();
                assert!(Rc::ptr_eq(&rows[0].as_array().unwrap(), &second));
                assert_eq!(work(&log, "record item objects"), 0);
                assert_eq!(work(&log, "packed list rows"), 0);
            }
        }
    }

    #[test]
    fn selected_structural_parent_repetitions_are_owned_by_the_original_view() {
        let capture = entries(&[
            ("all", "rec.items"),
            ("a", "rec.items[0]"),
            ("b", "rec.items[0]"),
        ]);
        let length = Expression::from(LaneProgram::standard("len(rec.items)").unwrap());
        let parent = Data::one("items".into(), ranked(false))
            .history_object()
            .pick(&Rc::from([0, 0, 2]));
        let input = Data::one("rec".into(), parent.clone());
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new().with_graph_inputs(true, false);
        let mut faults = Faults::empty(input.rows);
        let mut kernel = Kernel::new(&context, &mut runner, &mut faults, false, false);
        let result = kernel.eval(&capture, &input, None, 0, false);
        let first = result[0].materialize(0).as_array().unwrap();
        let second = result[0].materialize(1).as_array().unwrap();
        assert!(!Rc::ptr_eq(&first, &second));
        second.borrow_mut().clear();
        let mixed = Leaf::stitched(
            vec![
                parent.clone(),
                Leaf::Any(Rc::from([json!({"items":[1,2]}).into()])),
            ],
            Rc::from([(0, 1), (1, 0), (0, 0)]),
        );
        let data = Data::one("rec".into(), mixed.clone());
        inspect::record_columns();
        let sizes = kernel.eval(&length, &data, Some(&[0, 2]), 0, false);
        let log = inspect::columns();
        assert_eq!(sizes[0].materialize(0).to_value(), 0);
        assert_eq!(sizes[0].materialize(1).to_value(), 4);
        assert_eq!(work(&log, "packed live lengths"), 2, "{log:?}");
        unopened_length_payloads(&log);
        drop(kernel);
        assert!(!faults.any(), "{faults:?}");
        let rows = mixed.lane_rows(runner.packed_owner(), Some(&[0, 2]));
        for (row, expected) in [(0, &second), (2, &first)] {
            assert!(Rc::ptr_eq(
                &rows[row].dot("items").unwrap().as_array().unwrap(),
                expected
            ));
        }
    }

    #[test]
    fn date_winner_projections_retain_original_member_occurrences() {
        use crate::compiled::shred::Normalizer;

        let dates = [zen_expression::DateValue::from_text("2025-03-22T13:15:00+02:00").unwrap()];
        let fields = [("v", Column::new(Values::I64(&[2, 4])))];
        let child = Column::new(Values::Struct {
            fields: &fields,
            len: 2,
        });
        let fields = [
            (
                "items",
                Column::new(Values::List {
                    offsets: &[0, 2],
                    child: (&child).into(),
                }),
            ),
            ("when", Column::new(Values::Any(&dates))),
        ];
        let native = Leaf::input(
            Column::new(Values::Struct {
                fields: &fields,
                len: 1,
            }),
            1,
        );
        let packed = Leaf::Records(Rc::new(Records::new(
            1,
            vec![0, 2],
            vec![1],
            vec![(
                "v".into(),
                Leaf::input(Column::new(Values::I64(&[2, 4])), 2),
                Rc::from([3]),
            )],
            None,
        )));
        let object = Data::from_fields(
            1,
            vec![
                ("items".into(), packed.pick(&Rc::from([0]))),
                ("when".into(), Leaf::Any(Rc::from(dates.as_slice()))),
            ],
        )
        .history_object();
        for record in [object, native] {
            let owner = Rc::new(());
            let parent = record.pick(&Rc::from([0, 0]));
            let field = Data::materialize_member(&parent, "items");
            let _ = field.native_receivers();
            let lent = field.lane_rows(&owner, None);
            let second = lent[1].as_array().unwrap();
            second.borrow_mut().clear();
            inspect::record_columns();
            let selected = Normalizer::child(parent.pick(&Rc::from([1, 0])));
            let log = inspect::columns();
            assert_eq!(work(&log, "date receiver rows projected"), 2, "{log:?}");
            unopened_length_payloads(&log);
            let member = Data::materialize_member(&selected, "items");
            let values = member.lane_rows(&owner, None);
            let rows = selected.lane_rows(&owner, None);
            for (i, source) in [1, 0].into_iter().enumerate() {
                let expected = lent[source].as_array().unwrap();
                assert!(Rc::ptr_eq(&values[i].as_array().unwrap(), &expected));
                assert!(Rc::ptr_eq(
                    &rows[i].dot("items").unwrap().as_array().unwrap(),
                    &expected
                ));
            }
        }
    }

    #[test]
    fn nested_dictionary_date_projections_keep_live_arrays_and_separate_conversions() {
        use crate::compiled::shred::Normalizer;

        let text = "2025-03-22T13:15:00+02:00";
        let dated = Variable::empty_object();
        dated.dot_insert("day", zen_expression::DateValue::from_text(text).unwrap());
        let cells = [dated.clone()];
        let items = [("v", Column::new(Values::I64(&[2, 4])))];
        let item = Column::new(Values::Struct {
            fields: &items,
            len: 2,
        });
        let fields = [
            (
                "items",
                Column::new(Values::List {
                    offsets: &[0, 1],
                    child: (&item).into(),
                }),
            ),
            ("on", Column::new(Values::Any(&cells))),
            (
                "items",
                Column::new(Values::List {
                    offsets: &[0, 2],
                    child: (&item).into(),
                }),
            ),
            ("on", Column::with_validity(Values::Any(&cells), &[0], 0)),
        ];
        let detail = Column::new(Values::Struct {
            fields: &fields,
            len: 1,
        });
        let coded = Column::new(Values::Dict {
            keys: &[0],
            values: (&detail).into(),
        });
        let fields = [("detail", coded)];
        let parent = Column::new(Values::Struct {
            fields: &fields,
            len: 1,
        });
        let single = Column::new(Values::Dict {
            keys: &[0, 0],
            values: (&parent).into(),
        });
        let multiple = Column::new(Values::Dict {
            keys: &[0, 0],
            values: (&single).into(),
        });
        for column in [single, multiple] {
            for repeat in [false, true] {
                let raw = Leaf::input(column, 2);
                let parent = if repeat {
                    raw.pick(&Rc::from([0, 0]))
                } else {
                    raw
                };
                let first = Normalizer::child(parent.clone());
                let on = first.stored_member("detail.on").unwrap();
                let before = on.materialize(1);
                before.dot_insert("day", Variable::Null);
                assert_eq!(on.materialize(0).dot("day").unwrap().to_value(), text);
                assert!(zen_expression::DateValue::is(&dated.dot("day").unwrap()));

                let owner = Rc::new(());
                let list = first.stored_member("detail.items").unwrap();
                assert!(list.native_receivers().is_some());
                let held = list.lane_rows(&owner, None);
                let second = held[1].as_array().unwrap();
                second.borrow_mut().clear();
                assert_eq!(held[0].as_array().unwrap().borrow().len(), 2);
                let reverse = parent.pick(&Rc::from([1, 0]));
                inspect::record_columns();
                let next = Normalizer::child(reverse.clone());
                let log = inspect::columns();
                assert_eq!(work(&log, "date member positions bound"), 0, "{log:?}");
                assert_eq!(work(&log, "date receiver plans bound"), 0, "{log:?}");
                assert_eq!(work(&log, "date receiver rows projected"), 4, "{log:?}");
                unopened_length_payloads(&log);
                let after = next.stored_member("detail.on").unwrap().materialize(0);
                assert!(!Rc::ptr_eq(
                    &before.as_object().unwrap(),
                    &after.as_object().unwrap()
                ));
                assert_eq!(after.dot("day").unwrap().to_value(), text);
                let values = next
                    .stored_member("detail.items")
                    .unwrap()
                    .lane_rows(&owner, None);
                let raw_rows = reverse.lane_rows(&owner, None);
                let lengths = reverse
                    .project_lengths("detail.items")
                    .lane_rows(&owner, None);
                for (i, source) in [1, 0].into_iter().enumerate() {
                    let expected = held[source].as_array().unwrap();
                    let raw = raw_rows[i].dot("detail.items").unwrap().as_array().unwrap();
                    assert!(Rc::ptr_eq(&values[i].as_array().unwrap(), &expected));
                    assert!(Rc::ptr_eq(&lengths[i].as_array().unwrap(), &expected));
                    assert!(Rc::ptr_eq(&raw, &expected));
                }
            }
        }
    }

    #[test]
    fn mixed_scalar_fallback_observes_lent_elements_and_replacements() {
        let capture = entries(&[("all", "out"), ("a", "out[0]"), ("b", "out[0]")]);
        let count = Expression::from(LaneProgram::standard("count(out, # == null)").unwrap());
        // Equality is scalar in both VMs. Even two empty arrays compare
        // false. Test emptiness through a whole-element consumer so the
        // length-only adapter cannot conceal a stale scalar operand.
        let equal = Expression::from(LaneProgram::standard("out == []").unwrap());
        let empty = Expression::from(
            LaneProgram::standard("count(out, # == null or # != null) == 0").unwrap(),
        );
        assert!(!empty.length_only(0) && empty.packed(0).is_none());
        let whole = Expression::from(LaneProgram::standard("out").unwrap());
        let projected = entries(&[("values", "map(out, #.v)")]);
        for trace in [false, true] {
            let source = ranked(false);
            let direct = Data::one("out".into(), source.clone());
            let mixed = Data::one(
                "out".into(),
                Leaf::stitched(
                    vec![source, Leaf::Any(Rc::from([json!([{"v":6}]).into()]))],
                    Rc::from([(0, 2), (1, 0), (0, 0)]),
                ),
            );
            let context = EvaluationContext::default();
            let mut runner = LaneRunner::new().with_graph_inputs(true, trace);
            let mut faults = Faults::empty(3);
            let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, trace);
            let lent = kernel.eval(&capture, &direct, None, 0, false);
            let current = lent[0].materialize(0).as_array().unwrap();
            *current.borrow_mut() = vec![Variable::Null];
            let counts = kernel.eval(&count, &mixed, Some(&[2, 1, 2]), 0, false);
            for (row, n) in [1, 0, 1].into_iter().enumerate() {
                assert_eq!(counts[0].materialize(row).to_value(), n);
            }
            current.borrow_mut().clear();
            let comparison = kernel.eval(&equal, &mixed, None, 0, false);
            assert_eq!(comparison[0].materialize(2).to_value(), false);
            assert_eq!(comparison[0].materialize(0).to_value(), false);
            let result = kernel.eval(&empty, &mixed, None, 0, false);
            assert_eq!(result[0].materialize(2).to_value(), true);
            assert_eq!(result[0].materialize(0).to_value(), false);
            current.borrow_mut().push(json!({"v":41}).into());
            let returned = kernel.eval(&whole, &mixed, Some(&[2]), 0, false);
            assert!(Rc::ptr_eq(
                &returned[0].materialize(0).as_array().unwrap(),
                &current
            ));
            inspect::record_columns();
            let changed = kernel.eval(&projected, &mixed, Some(&[2]), 0, false);
            let log = inspect::columns();
            assert_eq!(changed[0].materialize(0).to_value(), json!([41]));
            assert_eq!(work(&log, "packed live fields"), 1, "{log:?}");
            assert_eq!(work(&log, "packed object adapter"), 0, "{log:?}");
            assert_eq!(work(&log, "record item objects"), 0, "{log:?}");
            drop(kernel);
            assert!(!faults.any(), "{faults:?}");
            let (fresh, errors, log) = evaluate(&count, &mixed, None, trace);
            assert!(!errors.any(), "{errors:?}");
            assert_eq!(fresh[0].materialize(2).to_value(), 0);
            assert_eq!(work(&log, "packed live fields"), 0);
        }
    }

    #[test]
    fn native_point_reads_and_nested_length_views_reopen_the_same_live_array() {
        let fields = [("n", Column::new(Values::I64(&[4, 5, 6])))];
        let child = Column::new(Values::Struct {
            fields: &fields,
            len: 3,
        });
        let items = Column::new(Values::List {
            offsets: &[0, 2, 3],
            child: (&child).into(),
        });
        let nested = [("items", items)];
        let fields = [(
            "box",
            Column::new(Values::Struct {
                fields: &nested,
                len: 2,
            }),
        )];
        let envelope = Leaf::input(
            Column::with_validity(
                Values::Struct {
                    fields: &fields,
                    len: 2,
                },
                &[1],
                0,
            ),
            2,
        );
        let nested = Data::one("parent".into(), envelope.clone());
        let direct = Data::one(
            "items".into(),
            Data::materialize_member(&envelope, "box.items"),
        );
        let capture = entries(&[("head", "items[0]")]);
        let read = entries(&[
            ("n", "parent.box.items[0].n"),
            ("bonus", "map(parent.box.items ?? [], #.bonus)"),
        ]);
        let lend = entries(&[("all", "items"), ("a", "items[0]"), ("b", "items[0]")]);
        let length =
            Expression::from(LaneProgram::standard("len(parent.box.items ?? [])").unwrap());
        for trace in [false, true] {
            let context = EvaluationContext::default();
            let mut runner = LaneRunner::new().with_graph_inputs(true, trace);
            let mut faults = Faults::empty(2);
            let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, trace);
            let head = kernel.eval(&capture, &direct, Some(&[0]), 0, false)[0].materialize(0);
            assert_eq!(head.to_value()["n"], 4);
            head.dot_insert("n", json!(12).into());
            head.dot_insert("bonus", json!(13).into());
            let current = kernel.eval(&read, &nested, None, 0, false);
            assert_eq!(current[0].materialize(0).to_value(), 12);
            assert_eq!(current[1].materialize(0).to_value(), json!([13, null]));
            assert_eq!(current[1].materialize(1).to_value(), json!([]));
            let all = kernel.eval(&lend, &direct, Some(&[0]), 0, false);
            let live = all[0].materialize(0).as_array().unwrap();
            assert!(Rc::ptr_eq(
                &head.as_object().unwrap(),
                &live.borrow()[0].as_object().unwrap()
            ));
            live.borrow_mut().remove(0);
            inspect::record_columns();
            let result = kernel.eval(&length, &nested, None, 0, false);
            let log = inspect::columns();
            assert_eq!(result[0].materialize(0).to_value(), 1);
            assert_eq!(result[0].materialize(1).to_value(), 0);
            assert_eq!(work(&log, "packed live lengths"), 1, "{log:?}");
            unopened_length_payloads(&log);
            let sizes = kernel.eval(&length, &nested, Some(&[0, 0, 1]), 0, false);
            for (i, expected) in [1, 1, 0].into_iter().enumerate() {
                assert_eq!(sizes[0].materialize(i).to_value(), expected);
            }
            let after = kernel.eval(&read, &nested, Some(&[0]), 0, false);
            assert_eq!(after[0].materialize(0).to_value(), 5);
            drop(kernel);
            assert!(!faults.any(), "{faults:?}");
        }
    }

    #[test]
    fn duplicate_item_captures_survive_interleaved_owners_and_sparse_replay() {
        let capture = entries(&[("a", "out[0]")]);
        let check = entries(&[("a", "out[0].v"), ("b", "map(out, #.v)")]);
        let input = Data::one("out".into(), ranked(false).pick(&Rc::from([0, 0])));
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new().with_graph_inputs(true, false);
        let mut other = LaneRunner::new().with_graph_inputs(true, true);
        let mut faults = Faults::empty(2);
        let mut errors = Faults::empty(2);
        let mut first = Kernel::new(&context, &mut runner, &mut faults, false, false);
        let mut second = Kernel::new(&context, &mut other, &mut errors, true, true);
        let captures = first.eval(&capture, &input, Some(&[0, 1]), 0, false);
        captures[0].materialize(1).dot_insert("v", json!(17).into());
        let other = second.eval(&capture, &input, Some(&[1]), 0, false);
        assert_eq!(other[0].materialize(0).to_value()["v"], 2);
        other[0].materialize(0).dot_insert("v", json!(19).into());
        for rows in [&[1usize, 0][..], &[1][..], &[1, 0, 1][..]] {
            let one = first.eval(&check, &input, Some(rows), 0, false);
            let two = second.eval(&check, &input, Some(rows), 0, false);
            for (i, &row) in rows.iter().enumerate() {
                for (out, value) in [(&one, 17), (&two, 19)] {
                    let expected = if row == 1 { value } else { 2 };
                    assert_eq!(out[0].materialize(i).to_value(), expected);
                    assert_eq!(out[1].materialize(i).to_value()[0], expected);
                }
            }
        }
        drop(first);
        drop(second);
        assert!(!faults.any() && !errors.any());
    }

    #[test]
    fn nested_scalar_paths_skip_siblings_and_member_reads_share_only_reached_items() {
        let scalar = entries(&[
            ("direct", "out[0].box.inner.v"),
            ("computed", "out[index].box.inner.v"),
            ("inside", "map(out, #.box.inner.v)"),
            (
                "selected",
                "map(filter(out, #.box.inner.k > 1), #.box.inner.v)",
            ),
        ]);
        let receiver = entries(&[
            ("inner", "out[index].box.inner"),
            ("outer", "out[0].box"),
            ("other", "out[0].box.inner"),
            ("item", "out[0]"),
            ("all", "map(out, #.box.inner)"),
        ]);
        for reversed in [false, true] {
            let numbers = Leaf::input(Column::new(Values::I64(&[1, 2, 3, 4])), 4);
            let mut fields: Vec<Field<'static>> = (0..64)
                .map(|i| {
                    (
                        format!("box.cold{i}").into(),
                        numbers.clone(),
                        Rc::<[u64]>::from([15]),
                    )
                })
                .collect();
            fields.push(("box.inner.v".into(), numbers.clone(), Rc::from([7])));
            fields.push(("box.inner.k".into(), numbers, Rc::from([15])));
            if reversed {
                fields.reverse();
            }
            let out = Leaf::Records(Rc::new(Records::new(
                2,
                vec![0, 2, 4],
                vec![3],
                fields,
                None,
            )));
            let input = Data::from_fields(
                3,
                vec![
                    ("out".into(), out.pick(&Rc::from([1, 0, 1]))),
                    (
                        "index".into(),
                        Leaf::input(Column::new(Values::I64(&[0, 0, 0])), 3),
                    ),
                ],
            );
            for trace in [false, true] {
                let (columns, errors, log) = evaluate(&scalar, &input, Some(&[1, 0]), trace);
                assert!(!errors.any(), "{errors:?}");
                assert!(work(&log, "packed projected column") != 0, "{log:?}");
                for op in [
                    "packed member receivers",
                    "record item objects",
                    "record member cells",
                    "packed list fallback",
                    "list dense records",
                ] {
                    assert_eq!(work(&log, op), 0, "{log:?}");
                }
                for (row, want) in [
                    json!([1, 1, [1, 2], [2]]),
                    json!([3, 3, [3, null], [3, null]]),
                ]
                .into_iter()
                .enumerate()
                {
                    for (i, result) in columns.iter().enumerate() {
                        assert_eq!(result.materialize(row).to_value(), want[i]);
                    }
                }
                let (values, errors, log) = evaluate(&receiver, &input, None, trace);
                assert!(!errors.any(), "{errors:?}");
                assert_eq!(work(&log, "packed indexed item"), 3, "{log:?}");
                assert_eq!(work(&log, "packed member receivers"), 9, "{log:?}");
                assert_eq!(work(&log, "list dense records"), 0);
                for row in 0..3 {
                    let inner = values[0].materialize(row);
                    let other = values[2].materialize(row);
                    let outer = values[1].materialize(row);
                    let item = values[3].materialize(row);
                    let sampled = values[4].materialize(row).as_array().unwrap();
                    for alias in [
                        other,
                        outer.dot("inner").unwrap(),
                        item.dot("box.inner").unwrap(),
                        sampled.borrow()[0].clone(),
                    ] {
                        assert!(Rc::ptr_eq(
                            &inner.as_object().unwrap(),
                            &alias.as_object().unwrap()
                        ));
                    }
                    assert!(Rc::ptr_eq(
                        &outer.as_object().unwrap(),
                        &item.dot("box").unwrap().as_object().unwrap()
                    ));
                    assert_eq!(outer.as_object().unwrap().borrow().len(), 65);
                }
                let mut output = Data::from_fields(
                    3,
                    ["inner", "outer", "other", "item", "all"]
                        .into_iter()
                        .zip(values)
                        .map(|(name, value)| (name.into(), value))
                        .collect(),
                );
                output.isolate_output(&[]);
                let first = output.materialize_row(0);
                first.dot_insert("outer.inner.v", json!(42).into());
                assert_eq!(first.dot("item.box.inner.v").unwrap().to_value(), 42);
                assert_eq!(first.dot("other.v").unwrap().to_value(), 42);
                assert_eq!(output.materialize_row(2).to_value()["inner"]["v"], 3);
            }
        }
    }

    #[test]
    fn a_native_struct_payload_probes_only_the_requested_descendant() {
        let program = entries(&[("v", "out[0].box.v"), ("all", "map(out, #.box.v)")]);
        let leaf = Column::new(Values::I64(&[2, 3, 4]));
        let names: Vec<_> = (0..64).map(|i| format!("cold{i}")).collect();
        let mut fields: Vec<_> = names.iter().map(|key| (key.as_str(), leaf)).collect();
        fields.push(("v", leaf));
        let native = Column::with_validity(
            Values::Struct {
                fields: &fields,
                len: 3,
            },
            &[5],
            0,
        );
        let out = Records::new(
            2,
            vec![0, 2, 3],
            vec![3],
            vec![("box".into(), Leaf::input(native, 3), Rc::from([3]))],
            None,
        );
        let input = Data::one("out".into(), Leaf::Records(Rc::new(out)));
        for trace in [false, true] {
            let (values, errors, log) = evaluate(&program, &input, None, trace);
            assert!(!errors.any());
            assert_eq!(values[0].materialize(0).to_value(), 2);
            assert_eq!(values[1].materialize(0).to_value(), json!([2, null]));
            assert_eq!(values[0].materialize(1).to_value(), Value::Null);
            assert_eq!(values[1].materialize(1).to_value(), json!([null]));
            assert_eq!(work(&log, "native object materialized"), 0, "{log:?}");
            assert_eq!(work(&log, "packed member receivers"), 0);
            assert_eq!(work(&log, "record item objects"), 0);
        }
    }

    #[test]
    fn discarded_native_parents_do_not_break_inner_object_or_list_aliases() {
        let data = [("v", Column::new(Values::I64(&[4])))];
        let inner = Column::new(Values::Struct {
            fields: &data,
            len: 1,
        });
        let nested = [
            ("inner", inner),
            (
                "items",
                Column::new(Values::List {
                    offsets: &[0, 1],
                    child: zen_expression::lane::Dictionary::Column(&inner),
                }),
            ),
        ];
        let native = Column::new(Values::Struct {
            fields: &nested,
            len: 1,
        });
        let out = Records::new(
            1,
            vec![0, 1],
            vec![1],
            vec![("box".into(), Leaf::input(native, 1), Rc::from([1]))],
            None,
        );
        let input = Data::one("out".into(), Leaf::Records(Rc::new(out)));
        let code = entries(&[
            ("inner", "out[0].box.inner"),
            ("item", "out[0].box.items[0]"),
            ("again", "out[0].box.inner"),
            ("all", "out[0].box"),
        ]);
        for trace in [false, true] {
            let (columns, errors, _) = evaluate(&code, &input, None, trace);
            assert!(!errors.any(), "{errors:?}");
            let inner = columns[0].materialize(0).as_object().unwrap();
            let item = columns[1].materialize(0).as_object().unwrap();
            let all = columns[3].materialize(0);
            let items = all.dot("items").unwrap().as_array().unwrap();
            assert!(Rc::ptr_eq(
                &inner,
                &columns[2].materialize(0).as_object().unwrap()
            ));
            assert!(Rc::ptr_eq(
                &inner,
                &all.dot("inner").unwrap().as_object().unwrap()
            ));
            assert!(Rc::ptr_eq(&item, &items.borrow()[0].as_object().unwrap()));
            assert!(!Rc::ptr_eq(&inner, &item));
        }
    }

    #[test]
    fn selected_and_stitched_rebindings_share_captures_only_within_one_invocation() {
        let point = entries(&[("head", "out[0]")]);
        let whole = entries(&[("all", "map(filter(out, #.v > 0), #)")]);
        let source = ranked(false);
        let original = Data::one("out".into(), source.clone());
        let order = Rc::<[usize]>::from([2, 0, 1]);
        let selected = Data::one("out".into(), source.pick(&order));
        let stitched = Leaf::stitched(
            vec![source.clone(), source.pick(&order)],
            Rc::from([(1, 0), (0, 0), (0, 1)]),
        );
        let rejoined = Data::one("out".into(), stitched.clone());
        let mixed = Data::one(
            "out".into(),
            Leaf::stitched(
                vec![source.clone(), Leaf::nulls(1)],
                Rc::from([(0, 2), (0, 0), (1, 0)]),
            ),
        );
        let context = EvaluationContext::default();
        let mut retained: Option<Variable> = None;
        for trace in [false, true] {
            let mut runner = LaneRunner::new().with_graph_inputs(true, trace);
            let mut faults = Faults::empty(3);
            let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, trace);
            let head = kernel.eval(&point, &original, None, 0, false).remove(0);
            let all = kernel.eval(&whole, &selected, None, 0, false).remove(0);
            let joined = kernel.eval(&point, &rejoined, None, 0, false).remove(0);
            let partial = kernel.eval(&point, &mixed, None, 0, false).remove(0);
            drop(kernel);
            assert!(!faults.any());
            let mut output = Data::from_fields(
                3,
                vec![
                    ("b".into(), stitched.clone()),
                    ("keep".into(), head.pick(&order)),
                ],
            );
            output.bind_escaped_lists(runner.packed_owner());
            for row in 0..2 {
                let capture = head.materialize(order[row]).as_object().unwrap();
                for other in [&joined, &partial] {
                    assert!(Rc::ptr_eq(
                        &capture,
                        &other.materialize(row).as_object().unwrap()
                    ));
                }
                for list in [
                    all.materialize(row),
                    output.materialize_row(row).dot("b").unwrap(),
                ] {
                    let items = list.as_array().unwrap();
                    assert!(Rc::ptr_eq(
                        &capture,
                        &items.borrow()[0].as_object().unwrap()
                    ));
                }
            }
            let first = head.materialize(0);
            assert_eq!(first.to_value()["v"], 2);
            if let Some(older) = &retained {
                assert_eq!(older.to_value()["v"], 99);
            }
            first.dot_insert("v", json!(99).into());
            assert_eq!(output.materialize_row(1).to_value()["b"][0]["v"], 99);
            assert_eq!(output.materialize_row(2).to_value()["b"], json!([]));
            retained = Some(first);
        }
    }

    #[test]
    fn mutation_through_a_retired_capture_survives_inside_a_returned_list() {
        let mut first = compute(Slot(0), Slot(1), "out[0]", "captured");
        first.action.publish.mode = Write::Patch;
        let next = Step::compute(
            Slot(1),
            Slot(2),
            LaneProgram::compile_many(
                &[
                    ("modified", "t = captured; t.v = 9; true"),
                    ("later", "out"),
                ],
                true,
            )
            .unwrap(),
            vec!["modified".into(), "later".into()],
        );
        let program = Program::link(vec![body(vec![
            first,
            next,
            compute(Slot(2), Slot(3), "later[0].v", "result"),
        ])]);
        let input = Data::one("out".into(), ranked(false).pick(&Rc::from([0, 2])));
        for trace in [false, true] {
            let run = program.run_sync(
                Id::ROOT,
                input.clone(),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
            );
            assert!(run.failures.iter().all(Option::is_none));
            for row in [0, 1] {
                assert_eq!(run.data.materialize_row(row).to_value()["result"], 9);
            }
            assert_eq!(input.materialize_row(0).to_value()["out"][0]["v"], 2);
        }
    }

    #[test]
    fn fused_list_reads_keep_selected_rows_and_reject_an_escaping_filter() {
        use zen_expression::lane::{Hints, Kind, Region, Wire};
        let mut region = Region::default();
        for (key, source) in [
            (
                "positive",
                "len(filter(filter(left, #.v > 1), #.kind == 'pos'))",
            ),
            ("sum", "sum(map(right, #.v))"),
            ("selected", "sum(map(filter(right, #.kind == 'pos'), #.v))"),
        ] {
            region.embed(
                key,
                &LaneProgram::standard(source).unwrap(),
                0,
                vec![
                    ("left".into(), Wire::Column("out".into())),
                    ("right".into(), Wire::Column("out".into())),
                ],
            );
        }
        let fused = region.compile(&[true, true, true]).unwrap();
        let mut hints = Hints::default();
        hints.insert("out[].v".into(), Kind::Num);
        let specialized = fused.recompile(&hints).unwrap();
        let input = Data::one("out".into(), ranked(false));
        for code in [fused, specialized] {
            let code = Expression::from(code);
            for trace in [false, true] {
                let (values, faults, log) = evaluate(&code, &input, Some(&[2, 1, 0]), trace);
                assert!(!faults.any(), "{faults:?}");
                for event in [
                    "packed list fallback",
                    "list dense records",
                    "record item objects",
                ] {
                    assert_eq!(work(&log, event), 0, "{log:?}");
                }
                for (i, want) in [[2, 18, 15], [0, 0, 0], [1, 16, 2]].into_iter().enumerate() {
                    for (field, value) in values.iter().zip(want) {
                        assert_eq!(field.materialize(i).to_value(), value);
                    }
                }
            }
        }
        let escaping = entries(&[
            ("keep", "filter(out, #.v > 1)"),
            ("sum", "sum(map(out, #.v))"),
        ]);
        let (values, faults, log) = evaluate(&escaping, &input, None, false);
        assert!(!faults.any(), "{faults:?}");
        assert_eq!(work(&log, "packed list fallback"), 3, "{log:?}");
        assert_eq!(
            values[0].materialize(0).to_value(),
            json!([
                {"v":2,"kind":"pos"}, {"v":4}, {"v":9,"kind":"neg"},
            ])
        );
    }

    #[test]
    fn one_index_builds_only_live_items_with_either_field_spelling_and_both_trace_modes() {
        for field in ["#.v", "#['v']"] {
            let source = format!("sum(map(out, {field}))");
            let code = entries(&[
                ("total", &source),
                ("pos", "len(filter(out, #['kind'] == 'pos'))"),
                ("at", "out[50]"),
            ]);
            for size in [1usize, 8, 64, 100] {
                let rows = 81;
                let n = rows * size;
                let values = vec![1i64; n];
                let v = Leaf::input(Column::new(Values::I64(&values)), n);
                let kind = Leaf::Any(vec![Variable::from(json!("pos")); n].into());
                let fields: Vec<Field<'_>> = vec![
                    ("v".into(), v, Bits::ones(n).into()),
                    ("kind".into(), kind.clone(), Bits::ones(n).into()),
                ];
                let order = vec![
                    (
                        "kind".into(),
                        kind.clone(),
                        Bits::of(n, |i| i % 2 == 1).into(),
                    ),
                    fields[0].clone(),
                    ("kind".into(), kind, Bits::of(n, |i| i % 2 == 0).into()),
                ];
                let offsets: Vec<_> = (0..=rows).map(|i| (i * size) as i32).collect();
                let records = Records::new(rows, offsets, Bits::ones(rows), fields, None)
                    .with_order(Some(order));
                let input = Data::one("out".into(), Leaf::Records(Rc::new(records)));
                for trace in [false, true] {
                    let (result, failures, log) = evaluate(&code, &input, None, trace);
                    assert!(!failures.any(), "{failures:?}");
                    let seen = if size > 50 { rows } else { 0 };
                    assert_eq!(work(&log, "packed indexed item"), seen, "{log:?}");
                    assert_eq!(work(&log, "record item objects"), seen);
                    assert_eq!(work(&log, "packed Lane fields"), 2);
                    assert_eq!(work(&log, "list dense records"), 0);
                    assert_eq!(
                        work(&log, "packed projection bound"),
                        if trace { 0 } else { 2 }
                    );
                    for row in 0..rows {
                        assert_eq!(result[0].materialize(row).to_value(), size);
                        assert_eq!(result[1].materialize(row).to_value(), size);
                        let expected = if seen == 0 {
                            Value::Null
                        } else {
                            json!({"v":1,"kind":"pos"})
                        };
                        assert_eq!(result[2].materialize(row).to_value(), expected);
                    }
                }
            }
        }
    }

    #[test]
    fn packed_fields_and_rejoined_lists_use_the_same_normalized_elements() {
        use crate::compiled::leaf::{Array, Store};
        use rust_decimal::Decimal;

        let mant = [9, 9, 19, -9, 123, 77, i64::MAX, i64::MIN];
        let scale = [29, 29, 29, 29, 2, 2, 255, 255];
        let values = Column::new(Values::Scaled {
            mant: &mant,
            scale: &scale,
        });
        let keep = Column::new(Values::Bool {
            bits: &[0b0101_0111],
            offset: 0,
        });
        let fields: Vec<Field<'_>> = vec![
            ("v".into(), Leaf::input(values, 8), Rc::from([255])),
            ("keep".into(), Leaf::input(keep, 8), Rc::from([255])),
        ];
        let records = Leaf::Records(Rc::new(Records::new(
            4,
            vec![0, 2, 4, 6, 8],
            vec![15],
            fields,
            None,
        )));
        let rows: Rc<[usize]> = Rc::from([3, 0, 2, 1, 0]);
        let input = Data::one("out".into(), records.pick(&rows));
        let packed = entries(&[
            ("total", "sum(map(out, #.v))"),
            ("kept", "sum(map(filter(out, #.keep), #.v))"),
            ("mapped", "map(out, #.v)"),
            ("head", "out[0].v"),
        ]);

        // Two waves supply alternating parents. Their list payloads
        // cross a structural join before the same reduction is issued.
        let wave = |indices: [usize; 4]| {
            let child = Array::parts(
                Store::Scaled {
                    mant: indices.iter().map(|&i| mant[i]).collect(),
                    scale: indices.iter().map(|&i| scale[i]).collect(),
                },
                None,
                4,
            );
            Data::one("xs".into(), Leaf::typed(Array::lists(vec![0, 2, 4], child)))
        };
        let joined = Data::weave(
            4,
            vec![
                (Rc::from([0, 2]), wave([0, 1, 4, 5])),
                (Rc::from([1, 3]), wave([2, 3, 6, 7])),
            ],
        );
        let plain = entries(&[("total", "sum(xs)"), ("mapped", "map(xs, # * 10)")]);
        let zero = Decimal::ZERO;
        let expected = [
            [zero, zero],
            [Decimal::new(1, 28), zero],
            [Decimal::new(123, 2), Decimal::new(77, 2)],
            [zero, zero],
        ];
        for trace in [false, true] {
            let (values, faults, log) = evaluate(&packed, &input, None, trace);
            assert!(!faults.any(), "{faults:?}");
            assert_eq!(work(&log, "packed selected parents"), rows.len(), "{log:?}");
            assert_eq!(work(&log, "record item objects"), 0, "{log:?}");
            let (lists, faults, _) = evaluate(&plain, &joined, Some(rows.as_ref()), trace);
            assert!(!faults.any(), "{faults:?}");
            for (i, &row) in rows.iter().enumerate() {
                let [a, b] = expected[row];
                let total = Variable::Number(a + b);
                assert_eq!(values[0].materialize(i), total);
                assert_eq!(values[1].materialize(i), Variable::Number(a));
                assert_eq!(
                    values[2].materialize(i),
                    Variable::from_array(vec![Variable::Number(a), Variable::Number(b)]),
                );
                assert_eq!(values[3].materialize(i), Variable::Number(a));
                assert_eq!(lists[0].materialize(i), total);
                let times_ten = |x: Decimal| Variable::Number(x * Decimal::from(10));
                assert_eq!(
                    lists[1].materialize(i),
                    Variable::from_array(vec![times_ten(a), times_ten(b)]),
                );
            }
        }
    }

    #[test]
    fn dictionary_parents_preserve_masks_null_keys_and_order_through_filters_and_nested_reads() {
        let code = entries(&[
            ("values", "map(out ?? [], #.kind)"),
            ("total", "sum(map(out ?? [], #.v))"),
            ("kept", "map(filter(out ?? [], #.kind == 'pos'), #.v)"),
            ("nested", "map(out ?? [], #.v + sum(map(out ?? [], #.v)))"),
            ("at", "out[2]"),
            ("again", "map(out ?? [], out[2])"),
            ("first", "out[0].kind"),
        ]);
        let pick = ranked(false).pick(&Rc::from([2, 1, 0, 2]));
        let input = Data::one("out".into(), Leaf::masked(pick, &Rc::from([7])));
        for trace in [false, true] {
            let (result, failures, log) = evaluate(&code, &input, Some(&[2, 3, 0, 1]), trace);
            assert!(!failures.any(), "{failures:?}");
            assert_eq!(work(&log, "packed selected parents"), 4, "{log:?}");
            assert_eq!(work(&log, "packed indexed item"), 2, "{log:?}");
            assert_eq!(work(&log, "list dense records"), 0);
            assert_eq!(work(&log, "packed Lane fields"), 2);
            for (i, expected) in [
                json!([["pos",null,null,"neg"], 16, [2], [18,20,17,25], {"v":1,"kind":null}]),
                json!([[], 0, [], [], null]),
                json!([[null,"pos","pos"], 18, [7,8], [21,25,26], {"v":8,"kind":"pos"}]),
                json!([[], 0, [], [], null]),
            ]
            .into_iter()
            .enumerate()
            {
                for column in 0..5 {
                    assert_eq!(result[column].materialize(i).to_value(), expected[column]);
                }
                let repeated = result[5].materialize(i).to_value();
                for item in repeated.as_array().unwrap() {
                    assert_eq!(item, &expected[4]);
                }
                assert_eq!(
                    result[6].materialize(i).to_value(),
                    if i == 0 { json!("pos") } else { Value::Null }
                );
            }
        }
    }

    #[test]
    fn null_items_missing_keys_and_dynamic_subscript_faults_are_distinct() {
        let code = entries(&[
            ("n", "out[index].v"),
            ("value", "out[index]"),
            ("kind", "out[index].kind"),
        ]);
        let rows: Rc<[usize]> = Rc::from([0, 0, 0, 2, 0, 1, 0, 2]);
        let keys = [
            json!(1),
            json!(2),
            json!(3),
            json!(2),
            json!("1"),
            json!(0),
            json!(-1),
            json!(20),
        ];
        let input = Data::from_fields(
            rows.len(),
            vec![
                ("out".into(), ranked(true).pick(&rows)),
                (
                    "index".into(),
                    Leaf::Any(keys.into_iter().map(Variable::from).collect()),
                ),
            ],
        );
        let (result, faults, log) = evaluate(&code, &input, Some(&[7, 6, 4, 0, 2, 1, 3, 5]), false);
        assert_eq!(faults.count(), 1);
        assert_eq!(faults[6].as_ref().unwrap().stage, 0);
        assert_eq!(work(&log, "packed selected parents"), 8, "{log:?}");
        assert_eq!(work(&log, "packed indexed item"), 3);
        assert_eq!(work(&log, "list dense records"), 0);
        assert_eq!(result[1].materialize(3).to_value(), json!({"v":4}));
        assert_eq!(
            result[1].materialize(5).to_value(),
            json!({"v":1,"kind":null})
        );
        let object = result[1].materialize(4).as_object().unwrap();
        assert!(object.borrow().keys().map(|k| k.as_str()).eq(["kind", "v"]));
        assert_eq!(result[2].materialize(4).to_value(), "neg");
        for i in [0, 1, 2, 6, 7] {
            assert_eq!(result[1].materialize(i).to_value(), Value::Null);
        }
    }

    #[test]
    fn a_return_and_one_index_share_the_reached_receiver_and_mask_failed_exports() {
        let input = Data::one("out".into(), ranked(true));
        let code = entries(&[
            ("all", "out"),
            ("head", "out[0]"),
            ("ok", "len(out) == 3 ? 1 + {} : 1"),
        ]);
        for trace in [false, true] {
            let (result, faults, log) = evaluate(&code, &input, None, trace);
            assert_eq!(faults.count(), 1);
            assert_eq!(faults[2].as_ref().unwrap().stage, 2);
            assert_eq!(work(&log, "indexed list forwarded"), 3, "{log:?}");
            assert_eq!(work(&log, "packed list rows"), 0);
            assert_eq!(work(&log, "list dense records"), 0);
            assert_eq!(result[0].materialize(2).to_value(), Value::Null);
            assert_eq!(result[0].materialize(1).to_value(), json!([]));
            assert_eq!(result[1].materialize(1).to_value(), Value::Null);
            let list = result[0].materialize(0).as_array().unwrap();
            let head = result[1].materialize(0);
            head.dot_insert("v", json!(75).into());
            assert_eq!(list.borrow()[0].to_value()["v"], 75);
            assert_eq!(input.materialize_row(0).to_value()["out"][0]["v"], 2);
        }
        let shared = entries(&[("all", "out"), ("a", "out[0]"), ("b", "out[0]")]);
        let (values, faults, log) = evaluate(&shared, &input, None, false);
        assert!(!faults.any());
        assert_eq!(work(&log, "indexed list forwarded"), 0, "{log:?}");
        values[1].materialize(0).dot_insert("v", json!(77).into());
        assert_eq!(values[2].materialize(0).to_value()["v"], 77);
        assert_eq!(values[0].materialize(0).to_value()[0]["v"], 77);
    }

    #[test]
    fn partially_existing_parent_only_forwards_the_exact_returned_list_member() {
        let list = List::leaf(ranked(false), Rc::from([0, 1, 3]), Rc::from([3]));
        let base = |first| {
            let values = Leaf::Any(Rc::from([first, Variable::Null]));
            Data::one("dst".into(), Leaf::masked(values, &Rc::from([1])))
        };
        let patch = Data::one("dst.hits".into(), list.clone());
        let fresh = base(Variable::from(json!({"old":true}))).patch(&patch);
        assert!(fresh.materialize_field("dst.hits").same(&list));
        assert_eq!(fresh.materialize_row(0).to_value()["dst"]["old"], true);
        assert!(fresh.materialize_row(1).to_value()["dst"]
            .get("old")
            .is_none());

        // Changing a sibling does not prove that an equal member lost
        // its old receiver. The new and old handles must remain distinct.
        let prior = list.materialize(0);
        let first = Variable::from(json!({"other":0}));
        first.dot_insert("hits", prior.clone());
        let changed = base(first).patch(&Data::from_fields(
            2,
            vec![
                ("dst.hits".into(), list.clone()),
                (
                    "dst.other".into(),
                    Leaf::input(Column::new(Values::I64(&[1, 2])), 2),
                ),
            ],
        ));
        let result = changed.materialize_row(0);
        assert_eq!(result.to_value()["dst"]["other"], 1);
        assert!(Rc::ptr_eq(
            &result.dot("dst.hits").unwrap().as_array().unwrap(),
            &prior.as_array().unwrap(),
        ));
        assert!(!changed.materialize_field("dst.hits").same(&list));
    }

    #[test]
    fn joined_returns_keep_span_validity_separate_from_field_presence() {
        use crate::compiled::leaf::ListMask;

        let left = List::leaf(ranked(false), Rc::from([0, 2, 2, 3]), Rc::from([5]));
        let right = List::packed(
            ranked(false),
            Rc::from([0, 1, 1, 3]),
            ListMask::bind(vec![5], &Leaf::nulls(3)),
        );
        let input = Data::weave(
            6,
            vec![
                (Rc::from([0, 2, 5]), Data::one("out".into(), left)),
                (Rc::from([1, 3, 4]), Data::one("out".into(), right)),
            ],
        );
        let original = input.materialize_field("out");
        assert!(!original.present_at(2));
        assert!(original.present_at(3));
        let whole = entries(&[("all", "out")]);
        let pair = entries(&[("head", "out[0]"), ("all", "out")]);
        for trace in [false, true] {
            let (values, faults, log) = evaluate(&whole, &input, None, trace);
            assert!(!faults.any(), "{faults:?}");
            assert_eq!(work(&log, "joined list results forwarded"), 6, "{log:?}");
            assert_eq!(work(&log, "record item objects"), 0, "{log:?}");
            assert_eq!(work(&log, "list items materialized"), 0, "{log:?}");
            assert!(values[0].present_at(2));
            let (values, faults, log) = evaluate(&pair, &input, None, trace);
            assert!(!faults.any(), "{faults:?}");
            assert_eq!(work(&log, "indexed joined parents"), 6, "{log:?}");
            assert_eq!(work(&log, "indexed list receivers"), 4, "{log:?}");
            // The four first arrays contain 4 + 4 + 0 + 3 records.
            assert_eq!(work(&log, "record item objects"), 11, "{log:?}");
            assert_eq!(work(&log, "list items materialized"), 0, "{log:?}");
            for row in 0..6 {
                let all = values[1].materialize(row);
                assert_eq!(all, original.materialize(row));
                assert!(values[1].present_at(row));
                let head = values[0].materialize(row);
                if matches!(row, 2 | 3) {
                    assert_eq!(head, Variable::Null);
                    assert_eq!(all, Variable::Null);
                } else {
                    let items = all.as_array().unwrap();
                    let first = head.as_array().unwrap();
                    assert!(Rc::ptr_eq(&first, &items.borrow()[0].as_array().unwrap()));
                    first.borrow_mut().clear();
                    assert_eq!(values[1].materialize(row).to_value()[0], json!([]));
                }
            }
            assert!(!original.present_at(2));
            assert_eq!(original.materialize(0).to_value()[0][0]["v"], 2);
        }
    }

    #[test]
    fn joined_index_requires_unique_cold_pieces_and_a_dense_issue() {
        let lists = || List::leaf(ranked(false), Rc::from([0, 2, 2, 3]), Rc::from([7]));
        let weave = |a, b| {
            Data::weave(
                6,
                vec![
                    (Rc::from([0, 2, 4]), Data::one("out".into(), a)),
                    (Rc::from([1, 3, 5]), Data::one("out".into(), b)),
                ],
            )
        };
        let code = entries(&[("all", "out"), ("head", "out[0]")]);
        let shared = lists();
        let picked = lists().pick(&Rc::from([0, 0, 1]));
        for (input, selected) in [
            (weave(shared.clone(), shared), None),
            (weave(picked, lists()), None),
            (weave(Leaf::masked(lists(), &Rc::from([5])), lists()), None),
            (weave(lists(), lists()), Some(&[1, 0, 1][..])),
        ] {
            let (values, faults, log) = evaluate(&code, &input, selected, false);
            assert!(!faults.any(), "{faults:?}");
            assert_eq!(work(&log, "indexed joined parents"), 0, "{log:?}");
            let first = values[1].materialize(0).as_array().unwrap();
            first.borrow_mut().clear();
            assert_eq!(values[0].materialize(0).to_value()[0], json!([]));
            assert_eq!(values[0].materialize(1).to_value()[0][0]["v"], 2);
        }

        let left = lists();
        let input = weave(left.clone(), lists());
        let fail = entries(&[
            ("all", "out"),
            ("head", "out[0]"),
            ("ok", "len(out) == 1 ? 1 + {} : 1"),
        ]);
        let (values, faults, log) = evaluate(&fail, &input, None, true);
        assert_eq!(work(&log, "indexed joined parents"), 6, "{log:?}");
        assert_eq!(faults.count(), 2);
        for row in [4, 5] {
            assert_eq!(faults[row].as_ref().unwrap().stage, 2);
            assert_eq!(values[0].materialize(row), Variable::Null);
            assert_eq!(values[1].materialize(row), Variable::Null);
        }
        // A loan made through a piece after joining it has to win
        // over the physical offsets and the original first item.
        let left = left.lane_rows(&Rc::new(()), Some(&[0]));
        let loan = left[0].as_array().unwrap();
        loan.borrow_mut().reverse();
        for program in [code, entries(&[("all", "out")])] {
            let (values, faults, log) = evaluate(&program, &input, None, false);
            assert!(!faults.any(), "{faults:?}");
            assert_eq!(work(&log, "indexed joined parents"), 0, "{log:?}");
            assert_eq!(work(&log, "joined list results forwarded"), 0, "{log:?}");
            let all = values[0].materialize(0).as_array().unwrap();
            assert!(Rc::ptr_eq(&loan, &all));
            if values.len() == 2 {
                assert_eq!(values[1].materialize(0).to_value(), json!([]));
            }
        }
    }

    #[test]
    fn joined_whole_and_indexed_returns_restore_late_inner_loans_below_cold_parents() {
        for code in [
            entries(&[("all", "out")]),
            entries(&[("all", "out"), ("head", "out[0]")]),
        ] {
            let child = ranked(false);
            let left = List::leaf(child.clone(), Rc::from([0, 1, 2, 3]), Rc::from([7]));
            let right = List::leaf(Leaf::nulls(0), Rc::from([0, 0]), Rc::from([1]));
            let input = Data::weave(
                4,
                vec![
                    (Rc::from([0, 2, 3]), Data::one("out".into(), left.clone())),
                    (Rc::from([1]), Data::one("out".into(), right)),
                ],
            );
            let mut runner = LaneRunner::new().with_graph_inputs(true, false);
            let owner = runner.packed_owner().clone();
            let inner = child.lane_value(&owner, 0, None).as_array().unwrap();
            inner.borrow_mut().clear();
            let mut faults = Faults::empty(4);
            let context = EvaluationContext::default();
            let mut kernel = Kernel::new(&context, &mut runner, &mut faults, false, false);
            inspect::record_columns();
            let first = kernel.eval(&code, &input, None, 0, false);
            let log = inspect::columns();
            assert_eq!(work(&log, "indexed joined parents"), 0, "{log:?}");
            assert_eq!(work(&log, "joined list results forwarded"), 0, "{log:?}");
            // Only the last parent still needs its three records.
            assert_eq!(work(&log, "record item objects"), 3, "{log:?}");
            let all = first[0].materialize(0).as_array().unwrap();
            assert!(Rc::ptr_eq(&all.borrow()[0].as_array().unwrap(), &inner));
            if first.len() == 2 {
                assert!(Rc::ptr_eq(
                    &first[1].materialize(0).as_array().unwrap(),
                    &inner
                ));
            }
            // Another parent already owns a replacement for its first
            // array. Its old packed child's later edit cannot win.
            let outer = left.lane_value(&owner, 2, None).as_array().unwrap();
            let replacement = Variable::from(json!([{"v":101}]));
            outer.borrow_mut()[0] = replacement.clone();
            let stale = child.lane_value(&owner, 2, None).as_array().unwrap();
            stale.borrow_mut().clear();
            inspect::record_columns();
            let values = kernel.eval(&code, &input, None, 0, false);
            let log = inspect::columns();
            drop(kernel);
            assert!(!faults.any(), "{faults:?}");
            assert_eq!(work(&log, "indexed joined parents"), 0, "{log:?}");
            assert_eq!(work(&log, "joined list results forwarded"), 0, "{log:?}");
            assert_eq!(work(&log, "record item objects"), 0, "{log:?}");
            let all = values[0].materialize(0).as_array().unwrap();
            assert!(Rc::ptr_eq(&all.borrow()[0].as_array().unwrap(), &inner));
            assert!(Rc::ptr_eq(
                &values[0].materialize(3).as_array().unwrap(),
                &outer
            ));
            if values.len() == 2 {
                assert!(Rc::ptr_eq(
                    &values[1].materialize(0).as_array().unwrap(),
                    &inner
                ));
                assert_eq!(values[1].materialize(3), replacement);
            }
            inner.borrow_mut().push(json!(9).into());
            assert_eq!(values[0].materialize(0).to_value(), json!([[9]]));
            assert_eq!(left.materialize(0).to_value()[0][0]["v"], 2);
        }
    }

    #[test]
    fn an_earlier_capture_prevents_an_independent_indexed_return() {
        let point = entries(&[("first", "out[0]")]);
        let pair = entries(&[("first", "out[0]"), ("all", "out")]);
        for source in [
            ranked(false),
            List::leaf(ranked(false), Rc::from([0, 2, 2, 3]), Rc::from([7])),
        ] {
            let input = Data::one("out".into(), source);
            let context = EvaluationContext::default();
            let mut runner = LaneRunner::new().with_graph_inputs(true, false);
            let mut faults = Faults::empty(3);
            let mut kernel = Kernel::new(&context, &mut runner, &mut faults, false, false);
            let prior = kernel.eval(&point, &input, None, 0, false);
            inspect::record_columns();
            let both = kernel.eval(&pair, &input, None, 0, false);
            let log = inspect::columns();
            drop(kernel);
            assert!(!faults.any(), "{faults:?}");
            assert_eq!(work(&log, "indexed list forwarded"), 0, "{log:?}");
            let first = prior[0].materialize(0);
            let all = both[1].materialize(0).as_array().unwrap();
            match &first {
                Variable::Array(items) => items.borrow_mut().clear(),
                Variable::Object(_) => {
                    first.dot_insert("v", json!(90).into());
                }
                _ => panic!("missing captured receiver"),
            }
            assert_eq!(both[0].materialize(0), first);
            assert_eq!(all.borrow()[0], first);
        }
    }

    #[test]
    fn item_aliases_survive_publication_in_either_order_and_do_not_cross_requests() {
        for list in ["out", "map(filter(out, #.v > 0), #)"] {
            for head_first in [false, true] {
                let mut parts = [("all", list), ("head", "out[0]")];
                if head_first {
                    parts.reverse();
                }
                let code = entries(&parts);
                let input = Data::one("out".into(), ranked(false).pick(&Rc::from([0, 0, 1])));
                let (result, faults, log) = evaluate(&code, &input, None, true);
                assert!(!faults.any());
                if list == "out" {
                    assert_eq!(work(&log, "packed list rows"), 3, "{log:?}");
                    assert_eq!(work(&log, "record item objects"), 8);
                    assert_eq!(
                        work(&log, "packed indexed item"),
                        if head_first { 2 } else { 0 }
                    );
                    assert_eq!(work(&log, "list dense records"), 0);
                } else {
                    assert_eq!(work(&log, "packed list fallback"), 3, "{log:?}");
                }
                let mut output = Data::from_fields(
                    3,
                    parts
                        .into_iter()
                        .zip(result)
                        .map(|((name, _), value)| (Key::from(name), value))
                        .collect(),
                );
                output.isolate_output(&[]);
                let row = output.materialize_row(0);
                let head = row.dot("head").unwrap();
                let values = row.dot("all").unwrap().as_array().unwrap();
                let items = values.borrow();
                assert!(Rc::ptr_eq(
                    &items[0].as_object().unwrap(),
                    &head.as_object().unwrap()
                ));
                assert!(items[3]
                    .as_object()
                    .unwrap()
                    .borrow()
                    .keys()
                    .map(|k| k.as_str())
                    .eq(["kind", "v"]));
                head.dot_insert("v", json!(99).into());
                assert_eq!(items[0].to_value()["v"], 99);
                assert_eq!(output.materialize_row(1).to_value()["all"][0]["v"], 2);
            }
        }
    }

    #[test]
    fn projected_siblings_forward_the_list_but_a_failed_parent_cannot_publish_it() {
        let input = Data::one("out".into(), ranked(false));
        let code = entries(&[
            ("total", "sum(map(out, #.v))"),
            ("all", "out"),
            ("ok", "len(out) == 0 ? 1 + {} : 1"),
        ]);
        let (result, faults, log) = evaluate(&code, &input, Some(&[2, 1, 0]), true);
        assert_eq!(faults.count(), 1);
        assert_eq!(faults[1].as_ref().unwrap().stage, 2);
        assert_eq!(work(&log, "packed list forwarded"), 3, "{log:?}");
        assert_eq!(work(&log, "record item objects"), 0);
        assert_eq!(work(&log, "packed list rows"), 0);
        assert_eq!(result[1].materialize(1).to_value(), Value::Null);
        assert_eq!(
            result[1].materialize(2).to_value(),
            input.fields[0].1.materialize(0).to_value()
        );
        assert_eq!(result[0].materialize(0).to_value(), 18);
    }

    #[test]
    fn mixed_item_projections_read_live_handles_and_forward_the_original_selection() {
        let keep = Variable::from(json!({"v":1}));
        keep.dot_insert("v", Variable::Number(rust_decimal::Decimal::new(100, 2)));
        let source = Leaf::Any(Rc::from([
            Variable::from_array(vec![keep.clone(), json!({"v":0}).into()]),
            json!([]).into(),
            json!([{"v":8}]).into(),
        ]));
        let mut parent = Data::one("items".into(), source.clone());
        let records = Records::new(
            3,
            vec![0, 2, 2, 3],
            vec![7],
            vec![(
                "v".into(),
                Leaf::input(Column::new(Values::I64(&[1, 9, 777])), 3),
                Rc::from([3]),
            )],
            None,
        );
        let mut output = Data::one("out".into(), Leaf::Records(Rc::new(records)));
        crate::compiled::runtime::Domain::restore_shells(
            &mut parent,
            None,
            source,
            &effects::ItemShells::Exposed,
            None,
            &mut output,
        );
        let list = output.materialize_field("out");
        let first = list.materialize(0).as_array().unwrap();
        let decimal = first.borrow()[0].dot("v").unwrap();
        assert_eq!(decimal.as_number().unwrap().scale(), 2);
        assert_eq!(list.materialize(2).to_value(), json!([{}]));
        let selected = list.pick(&Rc::from([2, 0, 1, 0]));
        let input = Data::one("out".into(), selected);
        let code = entries(&[("values", "map(out, #.v)"), ("all", "out")]);
        for (trace, next) in [
            (false, json!("two")),
            (true, json!(null)),
            (false, json!(4)),
        ] {
            keep.dot_insert("v", next.clone().into());
            let (values, errors, log) = evaluate(&code, &input, None, trace);
            assert!(!errors.any(), "{errors:?}");
            assert_eq!(work(&log, "list receiver fields read"), 1, "{log:?}");
            assert_eq!(work(&log, "packed list forwarded"), 4, "{log:?}");
            assert_eq!(work(&log, "list items materialized"), 0, "{log:?}");
            assert_eq!(work(&log, "structural receiver materialized"), 0, "{log:?}");
            assert_eq!(values[0].materialize(0).to_value(), json!([null]));
            assert_eq!(values[0].materialize(2).to_value(), json!([]));
            for row in [1, 3] {
                assert_eq!(values[0].materialize(row).to_value(), json!([next, 9]));
                let array = values[1].materialize(row).as_array().unwrap();
                assert!(Rc::ptr_eq(
                    &array.borrow()[0].as_object().unwrap(),
                    &keep.as_object().unwrap()
                ));
            }
        }
        let (values, errors, log) = evaluate(&code, &input, Some(&[0, 2]), false);
        assert!(!errors.any(), "{errors:?}");
        assert_eq!(work(&log, "list receiver fields read"), 0, "{log:?}");
        assert_eq!(work(&log, "list item fields projected"), 1, "{log:?}");
        assert_eq!(values[0].materialize(0).to_value(), json!([null]));
        assert_eq!(values[0].materialize(1).to_value(), json!([]));
        let escape = entries(&[("head", "out[0]")]);
        let (head, errors, log) = evaluate(&escape, &input, Some(&[1]), false);
        assert!(!errors.any(), "{errors:?}");
        assert_eq!(work(&log, "list item fields projected"), 0);
        assert!(Rc::ptr_eq(
            &head[0].materialize(0).as_object().unwrap(),
            &keep.as_object().unwrap()
        ));
    }

    #[test]
    fn woven_counter_measures_the_actual_route_count() {
        let source = Leaf::stitched(
            vec![Leaf::Any(Rc::from([Variable::Bool(true), Variable::Null]))],
            Rc::from([(0, 0), (0, 1), (0, 0)]),
        );
        inspect::record_columns();
        let physical = source.materialize_column();
        // A packed boolean has word-sized capacity. Only the logical
        // routes count as work, including the explicit null.
        assert_eq!(source.len(), 3);
        assert_eq!(physical.len(), 64);
        assert_eq!(physical.variable(0), Variable::Bool(true));
        assert_eq!(physical.variable(1), Variable::Null);
        assert_eq!(physical.variable(2), Variable::Bool(true));
        assert_eq!(work(&inspect::columns(), "woven cells"), 3);
    }

    // The large parent alternates live and structural items. Parent 1
    // contains a live item, a structural one, and a masked structural key.
    // Parents 2 and 3 are respectively empty and entirely structural.
    fn mixed_source(bulk: usize, cold: &Variable, hot: &Variable, reverse: bool) -> Leaf<'static> {
        let rows = bulk + 4;
        let repeat = Rc::<[usize]>::from(vec![0; rows]);
        let values = Leaf::stitched(
            vec![Leaf::input(Column::new(Values::I64(&[9])), 1)],
            vec![(0, 0); rows].into(),
        );
        let values = Leaf::masked(values, &Bits::of(rows, |row| row != bulk + 2).into());
        let mut fields = vec![
            ("v".into(), values),
            (
                zen_types::path::DotPath::escape("tag.x").as_ref().into(),
                Leaf::Any(Rc::from([json!("S").into()])).pick(&repeat),
            ),
            (
                "box".into(),
                Leaf::Any(Rc::from([json!({"n":37}).into()])).pick(&repeat),
            ),
        ];
        if reverse {
            fields.reverse();
        }
        let record = Data::from_fields(rows, fields).history_object();
        let mut live = vec![cold.clone(); bulk / 2];
        live.push(hot.clone());
        let mut routes: Vec<_> = (0..bulk)
            .map(|i| if i % 2 == 0 { (1, i / 2) } else { (0, i) })
            .collect();
        routes.extend([(1, bulk / 2), (0, bulk + 1), (0, bulk + 2), (0, bulk + 3)]);
        let child = Leaf::stitched(vec![record, Leaf::Any(live.into())], routes.into());
        let b = bulk as i32;
        List::leaf(child, Rc::from([0, b, b + 3, b + 3, b + 4]), Rc::from([15]))
    }

    #[test]
    fn absent_structural_members_follow_current_live_keys_without_opening_other_spans() {
        let code = entries(&[("values", "map(out, #.bonus)"), ("all", "out")]);
        let cold = Variable::from(json!({"bonus":"cold"}));
        let hot = Variable::from(json!({"extra.info":{"n":7}}));
        let hidden = cold.as_object().unwrap();
        let input = Data::one("out".into(), mixed_source(4096, &cold, &hot, false));
        for trace in [false, true] {
            for (issue, next) in [Value::Null, json!("new"), Value::Null]
                .into_iter()
                .enumerate()
            {
                if next.is_null() {
                    hot.as_object().unwrap().borrow_mut().remove_str("bonus");
                } else {
                    hot.dot_insert("bonus", next.clone().into());
                }
                let held = hidden.borrow_mut();
                let (values, faults, log) = evaluate(&code, &input, Some(&[1]), trace);
                drop(held);
                assert!(!faults.any(), "{faults:?}");
                assert_eq!(work(&log, "list receiver fields read"), 1, "{log:?}");
                assert_eq!(work(&log, "list projected item cells"), 3, "{log:?}");
                assert_eq!(
                    work(&log, "packed projection bound"),
                    usize::from(!trace && issue == 0)
                );
                assert_eq!(work(&log, "packed list forwarded"), 1);
                for op in ["list dense cells", "list items materialized", "woven cells"] {
                    assert_eq!(work(&log, op), 0, "{log:?}");
                }
                assert_eq!(
                    values[0].materialize(0).to_value(),
                    json!([next, null, null])
                );
                let all = values[1].materialize(0).as_array().unwrap();
                let items = all.borrow();
                assert!(Rc::ptr_eq(
                    &items[0].as_object().unwrap(),
                    &hot.as_object().unwrap()
                ));
                assert!(!items[1]
                    .as_object()
                    .unwrap()
                    .borrow()
                    .contains_key_str("bonus"));
            }
        }
        let escaped = entries(&[
            ("nested", "map(out, #['extra.info'].n)"),
            ("stored", "map(out, #.v)"),
        ]);
        let (values, faults, log) = evaluate(&escaped, &input, Some(&[1, 1]), true);
        assert!(!faults.any(), "{faults:?}");
        assert_eq!(work(&log, "list projected item cells"), 6);
        assert_eq!(work(&log, "list receiver fields read"), 2);
        assert_eq!(work(&log, "list items materialized"), 0);
        for row in 0..2 {
            assert_eq!(
                values[0].materialize(row).to_value(),
                json!([7, null, null])
            );
            assert_eq!(
                values[1].materialize(row).to_value(),
                json!([null, 9, null])
            );
        }
    }

    #[test]
    fn successive_indexed_captures_keep_live_pieces_and_null_items_projectable() {
        let capture = [
            entries(&[("all", "out"), ("head", "out[0]")]),
            entries(&[("all", "out"), ("head", "out[1]")]),
        ];
        let read = entries(&[("values", "map(out, #.v)"), ("all", "out")]);
        let mut values = vec![Variable::from(json!(9)); 4096];
        values.extend([json!(3), json!(7), json!(99)].map(Variable::from));
        let large = Leaf::Records(Rc::new(Records::new(
            2,
            vec![0, 4096, 4099],
            vec![3],
            vec![(
                "v".into(),
                Leaf::Any(values.into()),
                Bits::ones(4099).into(),
            )],
            Some(Bits::of(4099, |i| i == 4098).into()),
        )));
        for (source, row) in [(ranked(true), 2), (large, 1)] {
            let mut input = Data::one("out".into(), source);
            let mut handles = Vec::new();
            for (issue, step) in capture.iter().enumerate() {
                let (result, faults, log) = evaluate(step, &input, None, issue == 0);
                assert!(!faults.any(), "{faults:?}");
                assert_eq!(work(&log, "indexed list forwarded"), input.rows, "{log:?}");
                assert_eq!(work(&log, "list items materialized"), 0);
                handles.push(result[1].materialize(row));
                input = Data::one("out".into(), result[0].clone());
                for trace in [false, true] {
                    if trace {
                        handles[issue].dot_insert("v", json!(10 + issue).into());
                    }
                    let (result, faults, log) = evaluate(&read, &input, Some(&[row]), trace);
                    assert!(!faults.any(), "{faults:?}");
                    assert_eq!(
                        work(&log, "list receiver fields read"),
                        issue + 1,
                        "{log:?}"
                    );
                    assert_eq!(work(&log, "list projected item cells"), 3);
                    assert_eq!(work(&log, "list dense cells"), 0);
                    assert_eq!(work(&log, "list items materialized"), 0);
                    assert_eq!(work(&log, "woven cells"), 0);
                    let first = if issue == 0 && !trace { 3 } else { 10 };
                    let second = if issue == 1 && trace { 11 } else { 7 };
                    assert_eq!(
                        result[0].materialize(0).to_value(),
                        json!([first, second, null])
                    );
                    let all = result[1].materialize(0).as_array().unwrap();
                    for (i, handle) in handles.iter().enumerate() {
                        assert!(Rc::ptr_eq(
                            &all.borrow()[i].as_object().unwrap(),
                            &handle.as_object().unwrap()
                        ));
                    }
                }
            }
        }
    }

    #[test]
    fn mixed_projections_bind_by_layout_and_only_visit_distinct_selected_spans() {
        let code = entries(&[
            ("values", "map(out, #.v)"),
            ("tags", "map(out, #['tag.x'])"),
            ("nested", "map(out, #.box.n)"),
            ("head", "out[0].box.n"),
            ("all", "out"),
        ]);
        let cold = Variable::from(json!({"v":2,"tag.x":"C","box":{"n":17}}));
        let hot = Variable::from(json!({"v":1,"tag.x":"H","box":{"n":42}}));
        let hidden = cold.as_object().unwrap();
        for (bulk, reverse, initial) in [(2, false, 3), (4096, true, 3), (4096, false, 0)] {
            let input = Data::one("out".into(), mixed_source(bulk, &cold, &hot, reverse));
            for (issue, next) in [Some(json!(3)), Some(json!("four")), None, Some(json!(8))]
                .into_iter()
                .enumerate()
            {
                if let Some(value) = &next {
                    hot.dot_insert("v", value.clone().into());
                } else {
                    hot.as_object().unwrap().borrow_mut().remove_str("v");
                }
                let held = hidden.borrow_mut();
                let (values, faults, log) = evaluate(&code, &input, Some(&[1]), issue % 2 != 0);
                drop(held);
                assert!(!faults.any(), "{faults:?}");
                assert_eq!(work(&log, "list receiver fields read"), 3, "{log:?}");
                assert_eq!(work(&log, "list projected item cells"), 9, "{log:?}");
                assert_eq!(
                    work(&log, "packed projection bound"),
                    if issue == 0 { initial } else { 0 }
                );
                assert_eq!(
                    work(&log, "list projected storage checked"),
                    if issue == 0 { 3 } else { 0 }
                );
                assert_eq!(work(&log, "list parent keys selected"), 1, "{log:?}");
                if issue != 0 {
                    assert_eq!(work(&log, "list parent keys initialized"), 0, "{log:?}");
                }
                assert_eq!(work(&log, "woven cells"), 0, "{log:?}");
                assert_eq!(work(&log, "packed list forwarded"), 1, "{log:?}");
                assert!(work(&log, "packed projected column") > 0, "{log:?}");
                assert_eq!(work(&log, "list items materialized"), 0);
                assert_eq!(values[0].materialize(0).to_value(), json!([next, 9, null]));
                assert_eq!(values[1].materialize(0).to_value(), json!(["H", "S", "S"]));
                assert_eq!(values[2].materialize(0).to_value(), json!([42, 37, 37]));
                assert_eq!(values[3].materialize(0).to_value(), 42);
                let all = values[4].materialize(0).as_array().unwrap();
                let first = all.borrow()[0].as_object().unwrap();
                assert!(Rc::ptr_eq(&first, &hot.as_object().unwrap()));
                assert_eq!(first.borrow().contains_key_str("v"), next.is_some());
            }
            for trace in [false, true] {
                let (values, faults, log) = evaluate(&code, &input, None, trace);
                assert!(!faults.any(), "{faults:?}");
                assert_eq!(work(&log, "list receiver fields read"), 3 * (bulk / 2 + 1));
                assert_eq!(work(&log, "list projected item cells"), 3 * (bulk + 4));
                assert_eq!(work(&log, "packed projection bound"), 0);
                assert_eq!(work(&log, "list parent keys selected"), 0);
                assert_eq!(work(&log, "woven cells"), 0);
                assert_eq!(values[3].materialize(0).to_value(), 17);
                assert_eq!(values[0].materialize(1).to_value(), json!([8, 9, null]));
                assert_eq!(values[0].materialize(2).to_value(), json!([]));
                assert_eq!(values[3].materialize(3).to_value(), 37);
                let large = values[0].materialize(0).as_array().unwrap();
                assert_eq!(large.borrow().len(), bulk);
                assert!(large
                    .borrow()
                    .iter()
                    .enumerate()
                    .all(|(i, v)| { v.to_value() == if i % 2 == 0 { 2 } else { 9 } }));
            }
        }
    }

    #[test]
    fn mixed_wide_hints_refresh_live_kinds_and_limit_reused_keys_to_this_issue() {
        let code = entries(&[
            ("v", "out[0].v"),
            ("a", "out[0].a"),
            ("b", "out[0].b"),
            ("c", "out[0].c"),
            ("d", "out[0].d"),
        ]);
        let record = Data::from_fields(
            1,
            ["b", "v", "a", "d", "c"]
                .into_iter()
                .map(|key| (key.into(), Leaf::nulls(1)))
                .collect(),
        )
        .history_object();
        let hot = Variable::from(json!({"a":1,"b":2,"c":3,"d":4,"v":0}));
        let child = Leaf::stitched(
            vec![record, Leaf::Any(Rc::from([hot.clone()]))],
            Rc::from([(0, 0), (1, 0)]),
        );
        let list = List::leaf(child, Rc::from([0, 1, 2]), Rc::from([3]));
        for (issue, (rows, next)) in [(2048, json!(6)), (4, json!("new")), (17, json!(true))]
            .into_iter()
            .enumerate()
        {
            hot.dot_insert("v", next.clone().into());
            let mut picks = vec![0; rows];
            picks[1] = 1;
            picks[rows - 1] = 1;
            let input = Data::one("out".into(), list.pick(&picks.into()));
            let (values, faults, log) = evaluate(&code, &input, Some(&[rows - 1, 1]), issue != 0);
            assert!(!faults.any(), "{faults:?}");
            assert_eq!(work(&log, "list receiver fields read"), 5, "{log:?}");
            assert_eq!(work(&log, "list projected item cells"), 5);
            assert_eq!(
                work(&log, "packed projection bound"),
                if issue == 0 { 5 } else { 0 }
            );
            assert_eq!(work(&log, "Lane mixed field kinds"), 5, "{log:?}");
            assert_eq!(work(&log, "packed selected parents"), rows);
            assert_eq!(work(&log, "list parent keys selected"), 2);
            assert_eq!(work(&log, "woven cells"), 0);
            if issue != 0 {
                assert_eq!(work(&log, "list parent keys initialized"), 0);
            }
            for row in 0..2 {
                assert_eq!(values[0].materialize(row).to_value(), next);
                for (at, value) in values.iter().enumerate().skip(1) {
                    assert_eq!(value.materialize(row).to_value(), at);
                }
            }
        }
    }

    #[test]
    fn mixed_slot_plans_recheck_structural_storage_on_each_new_source() {
        let code = entries(&[("nested", "out[0].box.n")]);
        let opaque = Leaf::Any(Rc::from([json!({"n":11}).into()]));
        let rebuilt =
            Data::one("n".into(), Leaf::Any(Rc::from([json!(23).into()]))).history_object();
        for (issue, (member, expected, projected)) in
            [(opaque.clone(), 11, 2), (rebuilt, 23, 0), (opaque, 11, 2)]
                .into_iter()
                .enumerate()
        {
            let structural = Data::one("box".into(), member).history_object();
            let live = Leaf::Any(Rc::from([json!({"box":{"n":8}}).into()]));
            let child = Leaf::stitched(vec![structural, live], Rc::from([(0, 0), (1, 0)]));
            let list = List::leaf(child, Rc::from([0, 1, 2]), Rc::from([3]));
            let input = Data::one("out".into(), list);
            for trace in [false, true] {
                let (values, faults, log) = evaluate(&code, &input, None, trace);
                assert!(!faults.any(), "{faults:?}");
                assert_eq!(values[0].materialize(0).to_value(), expected);
                assert_eq!(values[0].materialize(1).to_value(), 8);
                assert_eq!(work(&log, "list projected item cells"), projected);
                assert_eq!(
                    work(&log, "list projected storage checked"),
                    usize::from(!trace)
                );
                assert_eq!(
                    work(&log, "packed projection bound"),
                    usize::from(issue == 0 && !trace)
                );
            }
        }
    }

    #[test]
    fn rejected_mixed_slots_only_build_selected_receivers_and_lend_them_to_dense_reads() {
        let read = entries(&[("nested", "out[0].box.n"), ("all", "out")]);
        let check = entries(&[("values", "map(out, #.bonus)")]);
        let length = entries(&[("size", "len(out)")]);
        let member =
            Data::one("n".into(), Leaf::Any(Rc::from([json!(23).into()]))).history_object();
        let structural = Data::one("box".into(), member).history_object();
        let cold = Variable::from(json!({"box":{"n":5}}));
        let hot = Variable::from(json!({"box":{"n":8}}));
        let mut routes = vec![(1, 0); 4096];
        routes.extend([(0, 0), (1, 1), (0, 0)]);
        let child = Leaf::stitched(
            vec![structural, Leaf::Any(Rc::from([cold.clone(), hot.clone()]))],
            routes.into(),
        );
        let list = List::leaf(child, Rc::from([0, 4096, 4099]), Rc::from([3]));
        let input = Data::one("out".into(), list.clone());
        let hidden = cold.as_object().unwrap();
        let held = hidden.borrow_mut();
        let (result, faults, log) = evaluate(&read, &input, Some(&[1, 1]), false);
        assert!(!faults.any(), "{faults:?}");
        assert_eq!(work(&log, "list projected storage checked"), 1);
        assert_eq!(work(&log, "list projected item cells"), 0);
        assert_eq!(work(&log, "list dense cells"), 0);
        assert_eq!(work(&log, "list items materialized"), 3);
        assert_eq!(result[0].materialize(0).to_value(), 23);
        let all = result[1].materialize(0).as_array().unwrap();
        assert!(Rc::ptr_eq(
            &all,
            &result[1].materialize(1).as_array().unwrap()
        ));
        assert!(Rc::ptr_eq(
            &all.borrow()[1].as_object().unwrap(),
            &hot.as_object().unwrap()
        ));
        all.borrow()[0].dot_insert("box.n", json!(37).into());
        all.borrow()[0].dot_insert("bonus", json!(19).into());
        all.borrow_mut().pop();
        let (again, faults, log) = evaluate(&read, &input, Some(&[1]), true);
        assert!(!faults.any(), "{faults:?}");
        assert_eq!(work(&log, "list items materialized"), 0);
        assert_eq!(work(&log, "list dense cells"), 0);
        assert_eq!(again[0].materialize(0).to_value(), 37);
        assert!(Rc::ptr_eq(
            &all,
            &again[1].materialize(0).as_array().unwrap()
        ));
        for (code, expected) in [(&check, json!([19, null])), (&length, json!(2))] {
            let (result, faults, log) = evaluate(code, &input, Some(&[1]), true);
            assert!(!faults.any(), "{faults:?}");
            assert_eq!(work(&log, "list items materialized"), 0);
            assert_eq!(result[0].materialize(0).to_value(), expected);
        }
        for trace in [false, true] {
            let (sizes, faults, log) = evaluate(&length, &input, None, trace);
            assert!(!faults.any(), "{faults:?}");
            assert_eq!(sizes[0].materialize(0).to_value(), 4096);
            assert_eq!(sizes[0].materialize(1).to_value(), 2);
            assert_eq!(work(&log, "Lane length rows"), 2, "{log:?}");
            assert_eq!(work(&log, "list dense cells"), 0);
            assert_eq!(work(&log, "list items materialized"), 0);
            assert_eq!(work(&log, "woven cells"), 0);
        }
        drop(held);
        let (dense, faults, log) = evaluate(&read, &input, None, false);
        assert!(!faults.any(), "{faults:?}");
        assert_eq!(work(&log, "list items materialized"), 4096);
        assert_eq!(dense[0].materialize(0).to_value(), 5);
        assert_eq!(dense[0].materialize(1).to_value(), 37);
        assert!(Rc::ptr_eq(
            &all,
            &dense[1].materialize(1).as_array().unwrap()
        ));
        all.borrow_mut().clear();
        let (sizes, faults, _) = evaluate(&length, &input, None, false);
        assert!(!faults.any(), "{faults:?}");
        assert_eq!(sizes[0].materialize(1).to_value(), 0);
    }

    #[test]
    fn sparse_list_fallback_keeps_gathered_shells_distinct_through_masks_and_weaves() {
        let cold = Variable::from(json!({"v":1}));
        let hot = Variable::from(json!({"v":2}));
        let source = mixed_source(4096, &cold, &hot, false);
        let joined = Leaf::stitched(vec![source.clone()], Rc::from([(0, 1), (0, 0)]));
        let picked = Leaf::masked(joined, &Rc::from([1])).pick(&Rc::from([0, 0, 1]));
        let woven = Leaf::stitched(vec![source], Rc::from([(0, 1), (0, 1)]));
        let read = entries(&[("head", "out[1]"), ("all", "out")]);
        let length = entries(&[("n", "len(out ?? [])")]);
        for (list, woven_cells) in [(picked, 0), (woven, 2)] {
            let input = Data::one("out".into(), list);
            let (result, faults, log) = evaluate(&read, &input, Some(&[1, 0, 1]), false);
            assert!(!faults.any(), "{faults:?}");
            assert_eq!(work(&log, "list items materialized"), 6, "{log:?}");
            assert_eq!(work(&log, "list dense cells"), 0);
            assert_eq!(work(&log, "woven cells"), 0);
            let head = result[0].materialize(0);
            head.dot_insert("v", json!(77).into());
            assert_eq!(result[0].materialize(1).to_value()["v"], 9);
            assert_eq!(result[0].materialize(2).to_value()["v"], 77);
            let shortened = result[1].materialize(0).as_array().unwrap();
            shortened.borrow_mut().pop();
            let (sizes, faults, log) = evaluate(&length, &input, None, false);
            assert!(!faults.any(), "{faults:?}");
            assert_eq!(sizes[0].materialize(0).to_value(), 3);
            assert_eq!(sizes[0].materialize(1).to_value(), 2);
            assert_eq!(work(&log, "list items materialized"), 0, "{log:?}");
            assert_eq!(work(&log, "woven cells"), 0);
            let (dense, faults, log) = evaluate(&read, &input, None, true);
            assert!(!faults.any(), "{faults:?}");
            assert_eq!(work(&log, "list items materialized"), 0, "{log:?}");
            assert_eq!(work(&log, "woven cells"), woven_cells);
            assert_eq!(dense[0].materialize(0).to_value()["v"], 9);
            let items = dense[1].materialize(1).as_array().unwrap();
            assert!(Rc::ptr_eq(&shortened, &items));
            assert!(Rc::ptr_eq(
                &head.as_object().unwrap(),
                &items.borrow()[1].as_object().unwrap()
            ));
            if input.rows == 3 {
                assert_eq!(dense[1].materialize(2).to_value(), Value::Null);
            }
        }
    }

    #[test]
    fn mixed_and_stored_operands_keep_parent_faults_and_forwarding_in_caller_order() {
        let code = entries(&[
            ("prior", "stored[0].v"),
            ("nested", "map(out ?? [], #.box.n)"),
            ("head", "out[0].box.n"),
            ("all", "out"),
            ("reject", "bad ? 1 + {} : 1"),
            ("later", "bad ? 2 + {} : 2"),
        ]);
        let cold = Variable::from(json!({"box":{"n":7}}));
        let hot = Variable::from(json!({"box":{"n":8}}));
        let hidden = cold.as_object().unwrap();
        let stored = ranked(false).pick(&Rc::from([0, 2, 0, 2, 0, 2, 0]));
        for (issue, reverse) in [false, true, false].into_iter().enumerate() {
            hot.dot_insert("box.n", json!(8 + issue).into());
            let list = mixed_source(1024, &cold, &hot, reverse);
            let picked = list.pick(&Rc::from([0, 1, 2, 3, 1, 0, 0]));
            let input = Data::from_fields(
                7,
                vec![
                    ("stored".into(), stored.clone()),
                    ("out".into(), Leaf::masked(picked, &Rc::from([0b11110]))),
                    (
                        "bad".into(),
                        Leaf::Any((0..7).map(|i| Variable::Bool(i == 1)).collect()),
                    ),
                ],
            );
            let held = hidden.borrow_mut();
            let (values, faults, log) = evaluate(&code, &input, Some(&[4, 5, 1, 2, 4]), issue != 0);
            drop(held);
            assert_eq!(faults.count(), 1, "{log:?}");
            assert_eq!(faults[1].as_ref().unwrap().stage, 4);
            assert_eq!(work(&log, "list receiver fields read"), 1);
            assert_eq!(work(&log, "list projected item cells"), 3);
            assert_eq!(work(&log, "packed projection bound"), [2, 1, 0][issue]);
            assert_eq!(work(&log, "woven cells"), 0);
            assert_eq!(work(&log, "packed list forwarded"), 5);
            assert!(work(&log, "packed projected column") > 0, "{log:?}");
            for i in [0, 4] {
                assert_eq!(values[0].materialize(i).to_value(), 2);
                assert_eq!(
                    values[1].materialize(i).to_value(),
                    json!([8 + issue, 37, 37])
                );
                assert_eq!(values[2].materialize(i).to_value(), 8 + issue);
                let all = values[3].materialize(i).as_array().unwrap();
                assert!(Rc::ptr_eq(
                    &all.borrow()[0].as_object().unwrap(),
                    &hot.as_object().unwrap()
                ));
            }
            assert_eq!(values[0].materialize(1).to_value(), 3);
            assert_eq!(values[1].materialize(1).to_value(), json!([]));
            assert_eq!(values[3].materialize(1).to_value(), Value::Null);
            assert_eq!(values[3].materialize(2).to_value(), Value::Null);
            assert_eq!(values[3].materialize(3).to_value(), json!([]));
        }
    }

    #[test]
    fn ordinary_and_packed_reads_interleave_without_retaining_kinds_or_receiver_identity() {
        let select = entries(&[
            ("pick", "take ? out[idx] : null"),
            ("values", "map(out, #.v)"),
        ]);
        let text = Leaf::Records(Rc::new(Records::new(
            3,
            vec![0, 1, 1, 2],
            vec![7],
            vec![(
                "v".into(),
                Leaf::input(Column::new(Values::Strs(&["a", "b"])), 2),
                Rc::from([3]),
            )],
            None,
        )));
        let mixed = Leaf::Any(Rc::from([
            json!([{"v":1},7]).into(),
            json!([]).into(),
            json!(["s",{"v":3}]).into(),
        ]));
        for (out, expected, packed) in [
            (ranked(false), json!({"v":2,"kind":"pos"}), true),
            (text, json!({"v":"a"}), true),
            (mixed, json!({"v":1}), false),
            (ranked(false), json!({"v":2,"kind":"pos"}), true),
        ] {
            let input = Data::from_fields(
                3,
                vec![
                    ("out".into(), out),
                    (
                        "idx".into(),
                        Leaf::input(Column::new(Values::I64(&[0, -1, -1])), 3),
                    ),
                    (
                        "take".into(),
                        Leaf::Any(Rc::from([
                            Variable::Bool(true),
                            Variable::Bool(false),
                            Variable::Bool(false),
                        ])),
                    ),
                ],
            );
            let (result, faults, log) = evaluate(&select, &input, None, true);
            assert!(!faults.any(), "{faults:?}");
            assert_eq!(work(&log, "packed indexed item"), usize::from(packed));
            assert_eq!(result[0].materialize(0).to_value(), expected);
            assert_eq!(result[0].materialize(2).to_value(), Value::Null);
            assert_eq!(result[1].materialize(0).to_value()[0], expected["v"]);
        }
        let same = ranked(false);
        let input = Data::from_fields(
            3,
            vec![("left".into(), same.clone()), ("right".into(), same)],
        );
        let (result, faults, log) = evaluate(
            &entries(&[("all", "left"), ("head", "right[0]")]),
            &input,
            None,
            false,
        );
        assert!(!faults.any());
        assert_eq!(work(&log, "packed list alias fallback"), 6);
        let values = result[0].materialize(0).as_array().unwrap();
        let head = result[1].materialize(0).as_object().unwrap();
        assert!(Rc::ptr_eq(&values.borrow()[0].as_object().unwrap(), &head));
    }

    #[test]
    fn masked_parent_validity_combines_with_offsets_before_and_after_a_pick() {
        let leaf = Leaf::Records(Rc::new(Records::new(
            3,
            vec![0, 1, 2, 3],
            vec![5],
            vec![(
                "v".into(),
                Leaf::input(Column::new(Values::I64(&[7, 99, 4])), 3),
                Rc::from([7]),
            )],
            None,
        )));
        let pick: Rc<[usize]> = Rc::from([2, 1, 0, 2]);
        let code = entries(&[
            ("sum", "sum(map(out ?? [], #.v))"),
            ("len", "len(out ?? [])"),
            ("head", "out[0]"),
        ]);
        for out in [
            Leaf::masked(leaf.clone(), &Rc::from([3])).pick(&pick),
            Leaf::masked(leaf.pick(&pick), &Rc::from([6])),
            Leaf::scattered(leaf.clone(), Rc::from([2, 3, 7]), 8).pick(&Rc::from([0, 3, 2, 4])),
        ] {
            let (result, faults, log) = evaluate(&code, &Data::one("out".into(), out), None, false);
            assert!(!faults.any(), "{faults:?}");
            assert_eq!(work(&log, "packed selected parents"), 4);
            assert_eq!(work(&log, "packed indexed item"), 1);
            for i in 0..4 {
                assert_eq!(
                    result[0].materialize(i).to_value(),
                    if i == 2 { 7 } else { 0 }
                );
                assert_eq!(result[1].materialize(i).to_value(), usize::from(i == 2));
            }
        }
    }

    #[test]
    fn linked_trace_keeps_original_item_handles_private_and_preserves_date_spelling() {
        let date = zen_expression::DateValue::from_text("2025-03-22").unwrap();
        let item = Variable::from(json!({"n":1}));
        let input = Data::one(
            "out".into(),
            Leaf::Records(Rc::new(Records::new(
                2,
                vec![0, 1, 2],
                vec![3],
                vec![
                    (
                        "when".into(),
                        Leaf::Any(Rc::from([date.clone(), date])),
                        Rc::from([3]),
                    ),
                    (
                        "ref".into(),
                        Leaf::Any(Rc::from([item.clone(), item.clone()])),
                        Rc::from([3]),
                    ),
                ],
                None,
            ))),
        );
        let code = LaneProgram::compile_many(
            &[
                ("years", "map(out, year(date(#.when)))"),
                ("head", "out[0]"),
            ],
            true,
        )
        .unwrap();
        let mut step = Step::compute(Slot(0), Slot(1), code, vec!["years".into(), "head".into()]);
        step.observation = Observation::Transition(Site(1));
        let program = Program::link(vec![body(vec![step])]);
        for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
            inspect::record_columns();
            let mut run = program.run_sync(
                Id::ROOT,
                input.clone(),
                &EvaluationContext::default(),
                Options {
                    trace,
                    enhanced,
                    ..Default::default()
                },
            );
            let log = inspect::columns();
            assert!(run.failures.iter().all(Option::is_none));
            assert_eq!(work(&log, "packed indexed item"), 2, "{log:?}");
            assert_eq!(work(&log, "list dense records"), 0);
            run.data.isolate_output(&[]);
            let first = run.data.materialize_row(0);
            assert_eq!(first.to_value()["years"], json!([2025]));
            assert_eq!(first.to_value()["head"]["when"], "2025-03-22");
            first.dot_insert("head.ref.n", json!(99).into());
            assert_eq!(item.to_value()["n"], 1);
            assert_eq!(
                run.data.materialize_row(1).to_value()["head"]["ref"]["n"],
                1
            );
            if trace {
                assert_eq!(run.events[0].len(), 1);
                assert_eq!(run.events[0][0].output.to_value()["head"]["ref"]["n"], 1);
            }
        }
    }

    #[test]
    fn field_only_siblings_and_lengths_share_native_dates_without_decoding_list_rows() {
        let instant = chrono::DateTime::parse_from_rfc3339("2025-03-22T12:34:56Z")
            .unwrap()
            .with_timezone(&chrono_tz::UTC);
        let dates = [Some(instant), None, Some(instant)];
        let native = Column::with_validity(Values::Date(&dates), &[3], 0);
        let source = Leaf::Records(Rc::new(Records::new(
            3,
            vec![0, 1, 2, 3],
            vec![7],
            vec![("day".into(), Leaf::input(native, 3), Rc::from([7]))],
            None,
        )))
        .pick(&Rc::from([1, 0, 2]));
        let input = Data::from_fields(
            3,
            vec![
                ("left".into(), source.clone()),
                ("right".into(), source.clone()),
                ("total".into(), source),
            ],
        );
        let code = entries(&[
            ("dates", "map(left, #.day)"),
            ("day", "right[0].day"),
            ("n", "len(total)"),
        ]);
        let (result, faults, log) = evaluate(&code, &input, None, true);
        assert!(!faults.any());
        assert_eq!(work(&log, "packed list alias fallback"), 0, "{log:?}");
        assert_eq!(work(&log, "packed selected parents"), 9);
        assert_eq!(work(&log, "record item objects"), 0);
        assert_eq!(work(&log, "list dense records"), 0);
        for (row, at) in [1, 0, 2].into_iter().enumerate() {
            let expected = native.variable(at);
            let actual = result[1].materialize(row);
            assert_eq!(zen_expression::DateValue::is(&actual), at < 2);
            assert_eq!(actual.to_value(), expected.to_value());
            assert_eq!(
                result[0].materialize(row).to_value()[0],
                expected.to_value()
            );
            assert_eq!(result[2].materialize(row).to_value(), 1);
        }
    }

    #[test]
    fn length_sites_follow_mixed_parents_masks_and_live_closure_rows() {
        let child = Column::new(Values::I64(&[5, 6]));
        let list = Column::new(Values::List {
            offsets: &[0, 2, 2],
            child: (&child).into(),
        });
        let coded = Column::new(Values::Dict {
            keys: &[0, -1, 1],
            values: (&list).into(),
        });
        let native = Leaf::input(coded, 3);
        let packed = List::leaf(Leaf::nulls(3), Rc::from([0, 3]), Rc::from([1]));
        let records = Leaf::Records(Rc::new(Records::new(
            1,
            vec![0, 4],
            vec![1],
            vec![("x".into(), Leaf::nulls(4), Rc::from([15]))],
            None,
        )));
        let text = "2025-03-22T13:15:00+02:00";
        let live = Variable::from(json!([1]));
        let values = Leaf::Any(Rc::from([
            live.clone(),
            Variable::Null,
            json!("é").into(),
            zen_expression::DateValue::from_text(text).unwrap(),
            json!(17).into(),
            Variable::Bool(false),
        ]));
        let object = Data::one("inner".into(), native.clone()).history_object();
        let joined = Leaf::stitched(
            vec![native, packed, records, values, object],
            Rc::from([
                (0, 0),
                (1, 0),
                (2, 0),
                (0, 2),
                (0, 1),
                (3, 1),
                (3, 2),
                (3, 3),
                (3, 4),
                (3, 5),
                (4, 0),
                (3, 0),
                (1, 0),
            ]),
        );
        let picked = joined.pick(&Rc::from([11, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 12]));
        let source = Leaf::masked(picked, &Rc::from([0xfff]));
        assert!(source.present_at(5) && source.present_at(6) && !source.present_at(12));
        let expected = [
            Some(1),
            Some(2),
            Some(3),
            Some(4),
            Some(0),
            None,
            None,
            Some("é".len()),
            Some(text.len()),
            None,
            None,
            None,
            None,
        ];
        let bonus = Leaf::input(Column::new(Values::I64(&[9; 13])), 13);
        let input = Data::from_fields(
            13,
            vec![("out".into(), source.clone()), ("bonus".into(), bonus)],
        );
        let strict = Expression::from(LaneProgram::standard("len(out)").unwrap());
        let guarded = entries(&[
            ("twice", "len(out ?? []) + bonus + len(out ?? [])"),
            ("mapped", "map([1, 2], # + len(out ?? []))"),
        ]);
        assert!(guarded.length_only(0));
        let sparse = [8, 5, 12, 1, 6, 3, 8, 11, 2];
        for trace in [false, true] {
            for selected in [None, Some(sparse.as_slice()), Some(&[2][..])] {
                // A sparse issue must not even borrow the unselected array.
                let cell = live.as_array().unwrap();
                let _held = selected.map(|_| cell.borrow_mut());
                for code in [&strict, &guarded] {
                    let (result, faults, log) = evaluate(code, &input, selected, trace);
                    let count = selected.map_or(input.rows, <[usize]>::len);
                    assert_eq!(work(&log, "Lane length rows"), count, "{log:?}");
                    for op in [
                        "woven cells",
                        "native list materialized",
                        "list items materialized",
                        "record item objects",
                        "structural receiver materialized",
                    ] {
                        assert_eq!(work(&log, op), 0, "{op} {log:?}");
                    }
                    for at in 0..count {
                        let row = selected.map_or(at, |rows| rows[at]);
                        let mut n = expected[row];
                        if result.len() == 2 && matches!(row, 5 | 6 | 12) {
                            n = Some(0);
                        }
                        assert_eq!(faults[row].is_none(), n.is_some(), "row {row} {faults:?}");
                        if let Some(n) = n {
                            if result.len() == 1 {
                                assert_eq!(result[0].materialize(at).to_value(), n);
                            } else {
                                assert_eq!(result[0].materialize(at).to_value(), 9 + n * 2);
                                assert_eq!(
                                    result[1].materialize(at).to_value(),
                                    json!([1 + n, 2 + n])
                                );
                            }
                        }
                    }
                }
            }
        }
        live.as_array().unwrap().borrow_mut().push(Variable::Null);
        let (out, faults, _) = evaluate(&strict, &input, Some(&[0]), false);
        assert!(!faults.any());
        assert_eq!(out[0].materialize(0).to_value(), 2);
        assert!(source.present_at(5) && source.present_at(6) && !source.present_at(12));
    }

    #[test]
    fn nested_lengths_bind_only_reached_members_and_preserve_duplicate_precedence() {
        use zen_types::path::DotPath;

        let numbers = vec![7; 4097];
        let child = Column::new(Values::I64(&numbers));
        let items = Column::new(Values::List {
            offsets: &[0, 4096, 4097, 4097, 4097],
            child: (&child).into(),
        });
        let replacement = [
            Variable::Null,
            Variable::from(json!("é")),
            Variable::Null,
            Variable::from(json!(17)),
        ];
        let later = Column::with_validity(Values::Any(&replacement), &[0b1110], 0);
        let fields = [
            ("items", items),
            ("x.y", items),
            ("items", later),
            ("x.y", later),
            ("spare", items),
        ];
        let record = Column::with_validity(
            Values::Struct {
                fields: &fields,
                len: 4,
            },
            &[15],
            0,
        );
        let source = Leaf::input(
            Column::new(Values::Dict {
                keys: &[0, 1, 2, -1, 3],
                values: (&record).into(),
            }),
            5,
        );
        let hidden = Variable::from(json!({"items":[8,9]}));
        let woven = Leaf::stitched(
            vec![source.clone(), Leaf::Any(Rc::from([hidden.clone()]))],
            Rc::from([(0, 0), (0, 1), (0, 2), (0, 3), (0, 4), (1, 0)]),
        );
        let mixed = Leaf::masked(
            woven.pick(&Rc::from([5, 1, 0, 2, 3, 4, 5])),
            &Rc::from([63]),
        );
        let parent = Leaf::scattered(mixed, Rc::from([0, 2, 3, 4, 5, 6, 7]), 9);
        let input = Data::from_fields(
            9,
            vec![
                ("parent".into(), parent),
                (
                    "bonus".into(),
                    Leaf::input(Column::new(Values::I64(&[1; 9])), 9),
                ),
            ],
        );
        let code = Expression::from(
            LaneProgram::standard("len(parent.items ?? []) + bonus + len(parent.items ?? [])")
                .unwrap(),
        );
        assert!(code.length_only(0) && !code.length_only(1));
        let object = hidden.as_object().unwrap();
        for picked in [&[4, 2, 3, 7, 1, 3, 5][..], &[3][..], &[2, 3, 4, 5, 6][..]] {
            let _hold = object.borrow_mut();
            let (out, faults, log) = evaluate(&code, &input, Some(picked), false);
            assert_eq!(work(&log, "length member rows"), picked.len(), "{log:?}");
            assert_eq!(
                work(&log, "length member fields bound"),
                fields.len(),
                "{log:?}"
            );
            for event in [
                "native object materialized",
                "native list materialized",
                "woven cells",
            ] {
                assert_eq!(work(&log, event), 0, "{event} {log:?}");
            }
            for (at, &row) in picked.iter().enumerate() {
                assert_eq!(faults[row].is_some(), row == 6, "{faults:?}");
                if row != 6 {
                    let n = match row {
                        2 => "é".len(),
                        3 => 4096,
                        _ => 0,
                    };
                    assert_eq!(out[0].materialize(at).to_value(), 2 * n + 1);
                }
            }
        }
        let escaped = DotPath::escape("x.y");
        let scattered = Leaf::scattered(source, Rc::from([0, 1, 2, 4, 5]), 7);
        let view = Data::bind_member(&scattered, &escaped, data::MemberUse::Length);
        assert_eq!(
            view.read().shape(0),
            crate::compiled::leaf::Shape::List(4096)
        );
        assert_eq!(view.materialize(1).to_value(), "é");
        assert!(view.present_at(2));
        assert!(matches!(view.materialize(2), Variable::Null));
        assert!(!view.present_at(3));
        assert!(!view.present_at(4));

        // An ordinary site for this same operand must still obtain the
        // actual array. No projected member escapes to that read.
        let values = entries(&[("n", "len(parent.items)"), ("payload", "parent.items")]);
        assert!(!values.length_only(0));
        let (result, faults, log) = evaluate(&values, &input, Some(&[3]), false);
        assert!(!faults.any());
        assert_eq!(work(&log, "length member rows"), 0);
        assert_eq!(result[0].materialize(0).to_value(), 4096);
        let payload = result[1].materialize(0).as_array().unwrap();
        assert_eq!(payload.borrow().len(), 4096);
        assert_eq!(payload.borrow()[4095].to_value(), 7);
    }

    fn unopened_length_payloads(log: &[ColumnEvent]) {
        for op in [
            "list items materialized",
            "record item objects",
            "list dense cells",
            "list dense records",
            "packed Lane fields",
            "packed object adapter",
            "native list materialized",
            "native object materialized",
            "woven cells",
            "structural receiver materialized",
            "record row materialized",
        ] {
            assert_eq!(work(log, op), 0, "{op} {log:?}");
        }
    }

    #[test]
    fn selected_structural_lengths_route_packed_fields_through_masks_and_scatters() {
        use crate::compiled::leaf::{Dated, Dating};

        struct Pending;
        impl Dating for Pending {
            fn convert(&self, _: &Variable) -> Option<Variable> {
                panic!("a container length must not force its date declaration")
            }

            fn within(&self, _: &str) -> Option<Rc<dyn Dating>> {
                None
            }
        }

        let values = Leaf::nulls(4097);
        let list = List::leaf(values.clone(), Rc::from([0, 4096, 4097]), Rc::from([3]));
        let records = Leaf::Records(Rc::new(Records::new(
            2,
            vec![0, 4096, 4097],
            vec![3],
            vec![("x".into(), values, Bits::ones(4097).into())],
            None,
        )));
        let code = Expression::from(LaneProgram::standard("len(parent.items)").unwrap());
        assert!(code.length_only(0));
        for items in [list, records] {
            let object = Data::one("items".into(), items).history_object();
            let masked = Leaf::masked(object.clone(), &Rc::from([1]));
            let scattered = Leaf::scattered(object.clone(), Rc::from([2, 66]), 68);
            for (parent, selected, expected) in [
                (masked.clone(), &[0usize][..], &[Some(4096usize)][..]),
                (masked, &[1, 0, 0][..], &[None, Some(4096), Some(4096)][..]),
                (
                    scattered,
                    &[66, 0, 2, 2][..],
                    &[Some(1), None, Some(4096), Some(4096)][..],
                ),
            ] {
                let input = Data::one("parent".into(), parent);
                for trace in [false, true] {
                    let (out, faults, log) = evaluate(&code, &input, Some(selected), trace);
                    assert_eq!(work(&log, "list length view"), selected.len(), "{log:?}");
                    assert_eq!(work(&log, "length member rows"), 0, "{log:?}");
                    unopened_length_payloads(&log);
                    for (at, &row) in selected.iter().enumerate() {
                        assert_eq!(faults[row].is_none(), expected[at].is_some(), "{faults:?}");
                        if let Some(n) = expected[at] {
                            assert_eq!(out[0].materialize(at).to_value(), n);
                        }
                    }
                }
            }
            let dated = Data::one("parent".into(), Dated::leaf(object, 2, Rc::new(Pending)));
            let (out, faults, log) = evaluate(&code, &dated, Some(&[0]), false);
            assert!(!faults.any(), "{faults:?}");
            assert_eq!(out[0].materialize(0).to_value(), 4096);
            assert_eq!(work(&log, "length member rows"), 1, "{log:?}");
            unopened_length_payloads(&log);
        }
    }

    #[test]
    fn mixed_nested_lengths_keep_packed_coordinates_and_rebind_live_values() {
        use crate::compiled::leaf::ListMask;

        // Row one has a physical payload and a present key, but no valid span.
        let list = List::packed(
            Leaf::nulls(4097),
            Rc::from([0, 4096, 4097]),
            ListMask::bind(vec![1], &Leaf::nulls(2)),
        );
        let records = Leaf::Records(Rc::new(Records::new(
            2,
            vec![0, 3, 3],
            vec![3],
            vec![("x".into(), Leaf::nulls(3), Rc::from([7]))],
            None,
        )));
        let nested = Data::one("items".into(), list).history_object();
        let live = Variable::from(json!({"box":{"items":[1,2]}}));
        let hidden = Variable::from(json!({"box":{"items":[1]}}));
        let opaque = Leaf::Any(Rc::from([
            live.clone(),
            hidden.clone(),
            Variable::empty_object(),
        ]));
        let object = Data::one("child".into(), records.clone()).history_object();
        let text = "2025-03-22T13:15:00+02:00";
        let date = Leaf::Any(Rc::from([
            zen_expression::DateValue::from_text(text).unwrap()
        ]));
        let parent = Leaf::stitched(
            vec![
                Data::one("box".into(), nested).history_object(),
                Data::one("box.items".into(), records).history_object(),
                opaque,
                Data::one("box.items".into(), object).history_object(),
                Data::one("box.items".into(), date).history_object(),
                Data::one(
                    "box.items.child".into(),
                    List::leaf(Leaf::nulls(4096), Rc::from([0, 4096]), Rc::from([1])),
                )
                .history_object(),
            ],
            Rc::from([
                (0, 0),
                (0, 1),
                (1, 0),
                (1, 1),
                (2, 0),
                (2, 1),
                (2, 2),
                (3, 0),
                (4, 0),
                (5, 0),
            ]),
        );
        let parent = Leaf::masked(parent, &Rc::from([0b1111011111]));
        let hidden = hidden.as_object().unwrap();
        let _held = hidden.borrow_mut();
        let view = Data::bind_member(&parent, "box.items", data::MemberUse::Length);
        assert!(view.present_at(1) && view.null(1));
        assert!(!view.present_at(5) && !view.present_at(6));
        assert!(view.present_at(3) && !view.null(3));
        let input = Data::one("parent".into(), parent);
        let code = Expression::from(LaneProgram::standard("len(parent.box.items ?? [])").unwrap());
        assert!(code.length_only(0));
        let picks = [4, 5, 0, 7, 8, 2, 3, 6, 1, 0, 9];
        for (next, size) in [
            (json!([1, 2]), 2),
            (json!("éλ"), "éλ".len()),
            (json!([]), 0),
        ] {
            live.dot_insert("box.items", next.into());
            let expected = [4096, 0, 3, 0, size, 0, 0, 0, text.len(), 0];
            for trace in [false, true] {
                for selected in [None, Some(picks.as_slice()), Some(&[0, 2][..])] {
                    let (out, faults, log) = evaluate(&code, &input, selected, trace);
                    let count = selected.map_or(input.rows, <[usize]>::len);
                    assert_eq!(work(&log, "length member rows"), count, "{log:?}");
                    unopened_length_payloads(&log);
                    for at in 0..count {
                        let row = selected.map_or(at, |rows| rows[at]);
                        assert_eq!(faults[row].is_some(), matches!(row, 7 | 9), "{faults:?}");
                        if !matches!(row, 7 | 9) {
                            assert_eq!(out[0].materialize(at).to_value(), expected[row]);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn selected_member_lengths_follow_the_lending_view_after_mutation() {
        let list = List::leaf(Leaf::nulls(4099), Rc::from([0, 4096, 4099]), Rc::from([3]));
        let gather = list.pick(&Rc::from([1, 1]));
        // The source and both occurrences of the same parent own separate shells.
        let owner = Rc::new(());
        let source = list.lane_rows(&owner, Some(&[1]))[1].as_array().unwrap();
        let lent = gather.lane_rows(&owner, Some(&[0, 1]));
        let first = lent[0].as_array().unwrap();
        let second = lent[1].as_array().unwrap();
        source.borrow_mut().clear();
        first.borrow_mut().pop();
        second.borrow_mut().push(Variable::Null);
        let parent = Data::one("items".into(), gather.clone()).history_object();
        let uniform = Data::from_fields(
            2,
            vec![
                (
                    "parent".into(),
                    Leaf::masked(parent.clone(), &Rc::from([3])),
                ),
                ("other".into(), gather.clone()),
            ],
        );
        let mixed = Data::one(
            "parent".into(),
            Leaf::stitched(
                vec![
                    parent,
                    Data::one("items".into(), list).history_object(),
                    Leaf::Any(Rc::from([json!({"items":"abc"}).into()])),
                ],
                Rc::from([(0, 0), (0, 1), (1, 1), (1, 0), (2, 0)]),
            ),
        );
        let code = Expression::from(LaneProgram::standard("len(parent.items)").unwrap());
        assert!(code.length_only(0));
        let pair =
            Expression::from(LaneProgram::standard("len(parent.items) + len(other)").unwrap());
        assert!(pair.length_only(0) && pair.length_only(1));
        for trace in [false, true] {
            let expected = [first.borrow().len(), second.borrow().len(), 0, 4096, 3];
            for (input, selected) in [(&uniform, &[1, 0, 1][..]), (&mixed, &[4, 2, 1, 3, 0][..])] {
                let (out, faults, log) = evaluate(&code, input, Some(selected), trace);
                assert!(!faults.any(), "{faults:?}");
                unopened_length_payloads(&log);
                for (at, &row) in selected.iter().enumerate() {
                    assert_eq!(out[0].materialize(at).to_value(), expected[row]);
                }
            }
            let (out, faults, log) = evaluate(&pair, &uniform, Some(&[1]), trace);
            assert!(!faults.any(), "{faults:?}");
            assert_eq!(out[0].materialize(0).to_value(), 2 * expected[1]);
            assert_eq!(work(&log, "length argument rows"), 1, "{log:?}");
            unopened_length_payloads(&log);
            // Promote the same sparse handles to the dense cache, then
            // change both arrays again before the next length issue.
            let dense = gather.materialize_column();
            assert!(Rc::ptr_eq(&first, &dense.variable(0).as_array().unwrap()));
            first.borrow_mut().push(Variable::Null);
            second.borrow_mut().clear();
        }
    }

    #[test]
    fn mixed_lengths_do_not_sum_unrelated_offset_spaces() {
        let values = vec![7; 65_536];
        let child = Column::new(Values::I64(&values));
        let native = Leaf::input(
            Column::new(Values::List {
                offsets: &[0, 65_536],
                child: (&child).into(),
            }),
            1,
        );
        let mut positions = vec![(0, 0); 32_770];
        positions[65] = (1, 0);
        let source = Leaf::stitched(
            vec![native, Leaf::Any(Rc::from([Variable::empty_array()]))],
            positions.into(),
        );
        // Check the binding before entering a domain whose combined
        // child count exceeds i32::MAX. No large backing array is needed.
        assert!(matches!(
            source.lengths(false),
            crate::compiled::leaf::LengthBinding::Rows(_)
        ));
        let input = Data::one("out".into(), source);
        let code = Expression::from(LaneProgram::standard("len(out)").unwrap());
        assert!(code.length_only(0));
        let (out, faults, log) = evaluate(&code, &input, None, false);
        assert!(!faults.any(), "{faults:?}");
        assert_eq!(work(&log, "native list materialized"), 0, "{log:?}");
        assert_eq!(work(&log, "woven cells"), 0);
        for row in [0, 64, 65, 66, 32_769] {
            assert_eq!(
                out[0].materialize(row).to_value(),
                if row == 65 { 0 } else { 65_536 }
            );
        }
    }

    #[test]
    fn standalone_lengths_use_selected_offsets_without_reading_value_or_record_children() {
        let guarded = Expression::from(LaneProgram::standard("len(out ?? [])").unwrap());
        let strict = Expression::from(LaneProgram::standard("len(out)").unwrap());
        let mixed = entries(&[("n", "len(out ?? [])"), ("first", "out[0]")]);
        assert!(!mixed.length_only(0));
        let values = Leaf::input(Column::new(Values::I64(&[7, 8, 9, 10])), 4);
        // The empty list has a valid zero-width range. The null list
        // has a non-empty physical range that must stay invisible.
        let records = Leaf::Records(Rc::new(Records::new(
            4,
            vec![0, 2, 2, 3, 4],
            vec![11],
            vec![("a.v".into(), values.clone(), Rc::from([15]))],
            None,
        )));
        let list = List::leaf(values, Rc::from([0, 2, 2, 3, 4]), Rc::from([11]));
        let picks: Rc<[usize]> = Rc::from([3, 1, 2, 0, 3]);
        let two = Some((0, 2));
        let empty = Some((2, 2));
        let one = Some((3, 4));
        for (base, first) in [(list, json!(10)), (records, json!({"a":{"v":10}}))] {
            let masked = Leaf::masked(base.clone(), &Rc::from([7]));
            let picked = base.pick(&picks);
            let sparse = Leaf::scattered(base, Rc::from([0, 2, 3, 6]), 7);
            for (source, expected) in [
                (masked.clone(), vec![two, empty, None, None]),
                (picked.clone(), vec![one, empty, None, two, one]),
                (masked.pick(&picks), vec![None, empty, None, two, None]),
                (
                    Leaf::masked(picked.clone(), &Rc::from([15])),
                    vec![one, empty, None, two, None],
                ),
                (
                    sparse.pick(&Rc::from([6, 5, 0, 2, 3])),
                    vec![one, None, two, empty, None],
                ),
                (sparse, vec![two, None, empty, None, None, None, one]),
            ] {
                {
                    let parents = ListParents::bind(&source).unwrap();
                    let items = parents.empty_items();
                    let spans = parents.list(&items);
                    let selected = parents.selected(&spans);
                    let ranges: Vec<_> =
                        (0..source.len()).map(|i| selected.list_range(i)).collect();
                    assert_eq!(ranges, expected);
                }
                let input = Data::one("out".into(), source);
                for (code, null_is_error) in [(&guarded, false), (&strict, true)] {
                    assert!(code.length_only(0));
                    assert!(code.packed(0).is_none());
                    let reversed: Vec<_> = (0..input.rows).rev().collect();
                    for (selection, trace) in [(None, false), (Some(reversed.as_slice()), true)] {
                        let (result, faults, log) = evaluate(code, &input, selection, trace);
                        assert_eq!(work(&log, "list length view"), input.rows, "{log:?}");
                        assert!(
                            !log.iter().any(|e| matches!(
                                e,
                                Domain(
                                    "packed projection bound"
                                        | "packed Lane fields"
                                        | "nested record view"
                                        | "list dense records"
                                        | "list dense cells"
                                        | "list items materialized"
                                        | "record item objects"
                                        | "record member cells",
                                    _
                                )
                            )),
                            "{log:?}"
                        );
                        for at in 0..input.rows {
                            let row = selection.map_or(at, |indices| indices[at]);
                            let range = expected[row];
                            assert_eq!(faults[row].is_some(), null_is_error && range.is_none());
                            if faults[row].is_none() {
                                let n = range.map_or(0, |(start, end)| end - start);
                                assert_eq!(result[0].materialize(at).to_value(), json!(n));
                            }
                        }
                    }
                }
            }
            let input = Data::one("out".into(), picked);
            let (result, faults, log) = evaluate(&mixed, &input, None, false);
            assert!(!faults.any(), "{faults:?}");
            assert_eq!(work(&log, "list length view"), 0);
            assert_eq!(result[0].materialize(0).to_value(), 1);
            assert_eq!(result[1].materialize(0).to_value(), first);
            assert_eq!(result[1].materialize(1).to_value(), Value::Null);
        }
    }
}

fn compute(src: Slot, dst: Slot, expr: &str, key: &str) -> Step {
    let mut step = Step::compute(
        src,
        dst,
        LaneProgram::standard(expr).unwrap(),
        vec![key.into()],
    );
    step.observation = Observation::Transition(Site(dst.0));
    step
}
fn body(steps: Vec<Step>) -> Body {
    Body {
        result: steps.last().unwrap().action.dst,
        steps,
    }
}
fn run(p: &Program, rows: Vec<Value>, trace: bool) -> Run<'static> {
    let data = Data::whole(rows.into_iter().map(Variable::from).collect());
    p.run_sync(
        Id::ROOT,
        data,
        &EvaluationContext::default(),
        Options {
            trace,
            ..Default::default()
        },
    )
}

#[test]
fn lane_workspace_releases_receivers_and_faults_between_root_invocations() {
    let program = Program::link(vec![body(vec![compute(
        Slot(0),
        Slot(1),
        "n == 0 ? 1 + {} : payload",
        "out",
    )])]);
    for (generation, (width, trace, reject)) in [
        (1, true, false),
        (65, false, false),
        (1, false, true),
        (65, true, true),
        (1, true, false),
        (65, false, false),
    ]
    .into_iter()
    .enumerate()
    {
        let previous = {
            let payloads: Vec<_> = (0..width)
                .map(|i| Variable::from(json!({"version": generation, "item": i})))
                .collect();
            let weak = Rc::downgrade(&payloads[0].as_object().unwrap());
            let mut ns = vec![1i64; width];
            if reject {
                ns[width - 1] = 0;
            }
            let input = Columns::new(width)
                .column("n", Column::new(Values::I64(&ns)))
                .column("payload", Column::new(Values::Any(&payloads)));
            inspect::RETAINED_BYTES.set(0);
            let result = program.run_sync(
                Id::ROOT,
                Data::input(&input),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
            );
            assert_eq!(inspect::RETAINED_BYTES.take() > 0, !reject);
            assert_eq!(result.failures.count(), usize::from(reject));
            for (row, &n) in ns.iter().enumerate() {
                assert_eq!(result.failures[row].is_some(), n == 0);
                if n != 0 {
                    assert_eq!(
                        result.data.materialize_row(row).to_value()["out"],
                        json!({"version": generation, "item": row})
                    );
                    if trace {
                        assert_eq!(result.events[row].len(), 1);
                    }
                }
            }
            weak
        };
        assert!(
            previous.upgrade().is_none(),
            "retained request {generation}"
        );
    }
}

#[test]
fn linked_columns_retire_after_last_read() {
    let mut a = compute(Slot(0), Slot(1), "x + 1", "a");
    let mut b = compute(Slot(1), Slot(2), "a * 3", "b");
    a.action.publish.mode = Write::Patch;
    b.action.publish.mode = Write::Patch;
    let p = Program::link(vec![body(vec![
        a,
        b,
        compute(Slot(2), Slot(3), "b - a", "v"),
    ])]);
    let code = &p.functions[0].code;
    assert_eq!(code[0].stages().len(), 2);
    assert!(code[0].schedule.linear() && code[0].schedule.masked());
    assert!(code[0].stages().iter().all(|s| s.proof.fusion()));
    assert!(!code[0].step.proof.fusion());
    assert!(code[0].release.contains(&Slot(0)));
    assert_eq!(code[0].step.plan.input.direct().1, plan::Ownership::Take);
    assert_eq!(code[0].fusion.as_ref().unwrap().guard, plan::Forward::Patch);
    assert_eq!(
        code[0].step.plan.publication,
        plan::Publication::PatchStages
    );
    for stage in code[0].stages() {
        assert_eq!(stage.plan.input.direct().1, plan::Ownership::Share);
        assert_eq!(stage.plan.publication, plan::Publication::Patch);
    }
    assert!(code[1].release.contains(&Slot(2)));
    let cols = Columns::new(2).column("x", Column::new(Values::I64(&[3, 7])));
    for trace in [false, true] {
        let r = p.run_sync(
            Id::ROOT,
            Data::input(&cols),
            &EvaluationContext::default(),
            Options {
                trace,
                ..Default::default()
            },
        );
        assert!(r.failures.iter().all(Option::is_none));
        assert_eq!(r.data.materialize_row(0).to_value(), json!({"v":8}));
        assert_eq!(r.data.materialize_row(1).to_value(), json!({"v":16}));
        if trace {
            assert_eq!(
                r.events[0].iter().map(|e| e.site).collect::<Vec<_>>(),
                vec![Site(1), Site(2), Site(3)]
            );
        }
    }
}

#[test]
fn fused_qualified_list_inputs_keep_the_indexed_receiver_and_row_path() {
    let mut a = compute(Slot(0), Slot(1), "cart.n[0] + 1", "head");
    let mut b = compute(Slot(1), Slot(2), "head + len(cart.n ?? [])", "total");
    a.action.publish.mode = Write::Patch;
    b.action.publish.mode = Write::Patch;
    let p = Program::link(vec![body(vec![
        a,
        b,
        compute(Slot(2), Slot(3), "total", "v"),
    ])]);
    let fused = &p.functions[0].code[0];
    assert_eq!(fused.stages().len(), 2);
    let Op::Compute(c) = &fused.step.action.op else {
        panic!()
    };
    assert!(c.program.reads().eq(["cart.n"]));
    let lane = c.program.lane();
    let child = Column::new(Values::I64(&[5, 8, 3]));
    let n = Column::new(Values::List {
        offsets: &[0, 2, 3],
        child: (&child).into(),
    });
    let fields = [("n", n)];
    let cart = Column::new(Values::Struct {
        fields: &fields,
        len: 2,
    });
    let context = EvaluationContext::default();
    for input in [
        Columns::new(2).column("cart", cart),
        Columns::new(2).column("cart.n", n),
    ] {
        // Exercise the actual connected program on both public Lane
        // bindings, independently of the engine's input projection.
        let mut runner = zen_expression::lane::LaneRunner::new();
        let mut outputs = Vec::new();
        for code in [lane, &lane.specialize_columns(&input).unwrap()] {
            runner.evaluate_columns_many(code, &context, &input, &mut outputs, |_, _, _| panic!());
            for (row, [head, total]) in [[6, 8], [4, 5]].into_iter().enumerate() {
                assert_eq!(outputs[0].variable(row).unwrap().unwrap().to_value(), head);
                assert_eq!(outputs[1].variable(row).unwrap().unwrap().to_value(), total);
            }
        }
        for trace in [false, true] {
            let result = p.run_sync(
                Id::ROOT,
                Data::input(&input),
                &context,
                Options {
                    trace,
                    ..Default::default()
                },
            );
            assert!(result.failures.iter().all(Option::is_none));
            for (row, total) in [8, 5].into_iter().enumerate() {
                assert_eq!(
                    result.data.materialize_row(row).to_value(),
                    json!({"v": total})
                );
                if trace {
                    assert!(result.events[row].iter().map(|event| event.site).eq([
                        Site(1),
                        Site(2),
                        Site(3)
                    ]));
                }
            }
        }
    }
}

#[test]
fn mapped_program_reuses_interleaved_item_layouts_without_freezing_cells() {
    use inspect::ColumnEvent::Domain as Movement;
    use zen_types::variable::VariableMap;

    let mut call = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    call.observation = Observation::Transition(Site(0));
    call.action.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    let program = Program::link(vec![
        body(vec![call]),
        body(vec![compute(Slot(0), Slot(1), "price ?? 17", "answer")]),
    ]);
    for width in [2, 32] {
        let build = |last: bool, value: Value| {
            let mut map = VariableMap::new();
            if !last {
                map.insert_new_str("price", value.clone().into());
            }
            for i in 1..width {
                map.insert_new_str(&format!("unused{i}"), Variable::Bool(false));
            }
            if last {
                map.insert_new_str("price", value.into());
            }
            assert!(map.shape_id().is_some());
            Variable::from_object(map)
        };
        // Keep both shapes alive while building fresh objects on each run.
        let first = build(false, json!(1));
        let last = build(true, json!(2));
        for (item, answer, trace, warm) in [
            (first.clone(), json!(1), false, false),
            (last.clone(), json!(2), false, false),
            (build(false, json!("x")), json!("x"), true, true),
            (build(true, Value::Null), json!(17), true, true),
            (first.clone(), json!(1), false, true),
        ] {
            let lists = [
                Variable::from_array(vec![item.clone(), item]),
                Variable::from_array(vec![]),
            ];
            let input = Columns::new(2).column("items", Column::new(Values::Any(&lists)));
            layout::record();
            inspect::record_columns();
            let run = program.run_sync(
                Id::ROOT,
                Data::input(&input),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
            );
            let work = layout::counts();
            let log = inspect::columns();
            assert!(run.failures.iter().all(Option::is_none));
            assert_eq!(
                run.data.materialize_row(0).to_value(),
                json!([{"answer": answer}, {"answer": answer}])
            );
            assert_eq!(run.data.materialize_row(1).to_value(), json!([]));
            assert!(log.contains(&Movement("list bound slots", 1)), "{log:?}");
            assert!(log.contains(&Movement("list field issue", 2)), "{log:?}");
            if warm {
                assert!(work.contains(&("list projection hit", 1)), "{work:?}");
                assert!(
                    !work.iter().any(|(key, _)| matches!(
                        *key,
                        "list shape keys scanned"
                            | "list projection keys scanned"
                            | "list general packing"
                    )),
                    "{work:?}"
                );
            } else {
                for op in ["list shape keys scanned", "list projection keys scanned"] {
                    assert_eq!(work.iter().filter(|(k, _)| *k == op).count(), 1, "{work:?}");
                    assert!(work.contains(&(op, width)), "{work:?}");
                }
            }
        }
    }
}

#[test]
fn three_map_frames_keep_parent_and_item_coordinates() {
    use inspect::ColumnEvent::Domain as Movement;
    let mut functions = Vec::new();
    for (i, key) in ["groups", "orders", "items"].into_iter().enumerate() {
        let mut call = Step::new(Slot(0), Slot(1), Op::Call(Id(i + 1)));
        call.observation = Observation::Transition(Site(i));
        call.action.map = Some(Map {
            path: key.into(),
            ..Default::default()
        });
        call.action.publish.path = Some(key.into());
        functions.push(body(vec![call]));
    }
    functions.push(body(vec![compute(
        Slot(0),
        Slot(1),
        "(p ?? 0) * 2",
        "amount",
    )]));
    let p = Program::link(functions);
    for trace in [false, true] {
        inspect::record_columns();
        let result = run(
            &p,
            vec![
                json!({"groups":[{"orders":[{"items":[{"p":4},{"p":2},{}]},{"items":[]}]},{"orders":[]}]}),
                json!({"groups":[]}),
                json!({"groups":null}),
                json!({"groups":[{"orders":[{"items":[{"p":9}]}]}]}),
            ],
            trace,
        );
        let log = inspect::columns();
        let issued: Vec<_> = log
            .iter()
            .filter_map(|e| match e {
                Movement("list field issue", n) => Some(*n),
                _ => None,
            })
            .collect();
        assert_eq!(issued, [3, 3, 4], "{log:?}");
        assert!(log.contains(&Movement("register child", 4)), "{log:?}");
        assert_eq!(
            log.iter()
                .filter(|event| matches!(
                    event,
                    Movement("synchronous child" | "boxed large child", 1)
                ))
                .count(),
            2,
            "{log:?}"
        );
        let moved: Vec<_> = log
            .iter()
            .filter_map(|event| match event {
                Movement("call transferred items", count) => Some(*count),
                _ => None,
            })
            .collect();
        assert_eq!(moved, [3, 3, 4], "{log:?}");
        assert_eq!(
            log.iter()
                .filter(|e| matches!(e, Movement("list offsets", _)))
                .count(),
            3
        );
        assert_eq!(
            log.iter()
                .filter(|e| matches!(e, Movement("list record output", _)))
                .count(),
            3
        );
        assert!(
            !log.iter().any(|e| matches!(
                e,
                Movement(
                    "list item streams"
                        | "list parent streams"
                        | "list item handles"
                        | "list dense indices"
                        | "list cell output"
                        | "list parent partition",
                    _
                )
            )),
            "{log:?}"
        );
        assert_eq!(
            result
                .failures
                .iter()
                .map(Option::is_some)
                .collect::<Vec<_>>(),
            vec![false, false, true, false]
        );
        assert_eq!(
            result.data.materialize_row(0).to_value(),
            json!({"groups":[{"orders":[{"items":[{"amount":8},{"amount":4},{"amount":0}]},{"items":[]}]},{"orders":[]}]})
        );
        assert_eq!(
            result.data.materialize_row(1).to_value(),
            json!({"groups":[]})
        );
        assert_eq!(
            result.data.materialize_row(3).to_value(),
            json!({"groups":[{"orders":[{"items":[{"amount":18}]}]}]})
        );
        if trace {
            assert_eq!(result.events[0][0].facts.len(), 2);
        }
    }
}

#[test]
fn sibling_reuse_requires_unchanged_input_and_repeatable_code() {
    let sibling = |dst| {
        let mut s = Step::new(Slot(0), dst, Op::Call(Id(1)));
        s.observation = Observation::Transition(Site(dst.0));
        s
    };
    for (expr, reuse) in [("price * 2", true), ("rand(100)", false)] {
        let p = Program::link(vec![
            body(vec![sibling(Slot(1)), sibling(Slot(2))]),
            body(vec![compute(Slot(0), Slot(1), expr, "out")]),
        ]);
        assert_eq!(p.functions[0].code[1].step.memo.source().is_some(), reuse);
        for trace in [false, true] {
            let r = run(&p, vec![json!({"price":5})], trace);
            assert!(r.failures[0].is_none());
            assert_eq!(r.laned, if reuse { 1 } else { 2 });
            if trace {
                assert_eq!(r.events[0][1].facts[0].reused, reuse);
                assert_eq!(r.events[0][1].facts[0].children.len(), 1);
                let row = r.events.row(0);
                let left = row.at(0).facts.first().unwrap().children.unwrap();
                let right = row.at(1).facts.first().unwrap().children.unwrap();
                assert_eq!(left == right, reuse);
            }
        }
    }
    let mut rewrite = compute(Slot(0), Slot(0), "price + 1", "price");
    rewrite.action.publish.mode = Write::Patch;
    let p = Program::link(vec![
        body(vec![sibling(Slot(1)), rewrite, sibling(Slot(2))]),
        body(vec![compute(Slot(0), Slot(1), "price*2", "out")]),
    ]);
    assert_eq!(
        run(&p, vec![json!({"price":5})], true)
            .data
            .materialize_row(0)
            .to_value(),
        json!({"out":12})
    );
}

#[test]
fn memo_admission_skips_typed_buffers_and_checks_only_selected_receivers() {
    use crate::compiled::leaf::{Array, Leaf};
    use inspect::ColumnEvent::Domain;

    let numbers = [4; 1024];
    let column = Column::new(Values::I64(&numbers));
    let typed = Data::one("n".into(), Leaf::input(column, numbers.len()));
    let output = Data::one("value".into(), Leaf::input(column, numbers.len()));
    let Leaf::Input(arg) = &typed.fields[0].1 else {
        panic!("native argument")
    };
    let count = Rc::strong_count(arg);
    inspect::record_columns();
    let cached = identity::MemoInput::bind(&typed).admit(&output).unwrap();
    assert_eq!(Rc::strong_count(arg), count);
    assert_eq!(cached.rows(), numbers.len());
    assert!(cached.replay().1.is_none());
    assert!(inspect::columns().is_empty());

    // The same two identities occur on each side, but borrowing one
    // from the wrong row is not a valid forwarding proof.
    let a = Variable::from(json!({"n":4}));
    let b = a.deep_clone();
    let input = Data::whole(vec![
        Variable::from_array(vec![a.clone()]),
        Variable::from_array(vec![b.clone()]),
    ]);
    let mut values = vec![Variable::Null; numbers.len()];
    values[700] = a;
    values[900] = b;
    let field = Leaf::typed(Array::from_values(values));
    let shell = Data::one("nested".into(), field).history_object();
    let selected = |order: [usize; 2]| Data::one("out".into(), shell.pick(&Rc::from(order)));
    let right = selected([700, 900]);
    let wrong = selected([900, 700]);
    inspect::record_columns();
    assert!(identity::MemoInput::bind(&input).admit(&right).is_some());
    let log = inspect::columns();
    assert_eq!(
        log.iter()
            .filter(|e| **e == Domain("identity row cells inspected", 1))
            .count(),
        4
    );
    assert!(
        !log.iter().any(|e| matches!(
            e,
            Domain(
                "identity dynamic cells inspected"
                    | "structural receiver materialized"
                    | "dense gather",
                _
            )
        )),
        "{log:?}"
    );
    assert!(identity::MemoInput::bind(&input).admit(&wrong).is_none());
}

#[test]
fn branch_masks_reconverge_in_caller_order() {
    for first in [true, false] {
        let mut branch = Step::new(
            Slot(0),
            Slot(1),
            Op::Choose(Choice {
                tests: vec![
                    Test::Expr(LaneProgram::standard("x > 0").unwrap().into()),
                    Test::Always,
                ],
                first,
                suppress: false,
                values: vec![],
                invalid_values: vec![],
                output: None,
            }),
        );
        branch.observation = Observation::Transition(Site(0));
        let arm = |i, dst, key| {
            let mut s = compute(Slot(1), dst, "x + 1", key);
            s.action.src = Source::Join(vec![Edge {
                rank: 0,
                slot: Slot(1),
                arm: Some(i),
            }]);
            s
        };
        let mut output = Step::new(Slot(2), Slot(4), Op::Copy);
        output.action.src = Source::Ending(vec![Slot(2).into(), Slot(3).into()]);
        let p = Program::link(vec![body(vec![
            branch,
            arm(0, Slot(2), "p"),
            arm(1, Slot(3), "q"),
            output,
        ])]);
        let r = run(
            &p,
            vec![json!({"x":2}), json!({"x":-5}), json!({"x":8})],
            true,
        );
        assert_eq!(
            r.data.materialize_row(0).to_value(),
            if first {
                json!({"p":3})
            } else {
                json!({"p":3,"q":3})
            }
        );
        assert_eq!(r.data.materialize_row(1).to_value(), json!({"q":-4}));
        assert_eq!(
            r.data.materialize_row(2).to_value(),
            if first {
                json!({"p":9})
            } else {
                json!({"p":9,"q":9})
            }
        );
    }
}

#[test]
fn writes_follow_aliases_and_stop_at_the_request_boundary() {
    let mut alias = compute(Slot(0), Slot(1), "customer", "copy");
    alias.action.publish.mode = Write::Assign;
    alias.shared.push("customer".into());
    let mut update = compute(Slot(1), Slot(2), "n + 3", "copy.score");
    update.action.publish.mode = Write::Assign;
    let p = Program::link(vec![body(vec![
        alias,
        update,
        compute(Slot(2), Slot(3), "customer.score", "observed"),
    ])]);
    let shared = Variable::from(json!({"customer":{},"n":4}));
    let r = p.run_sync(
        Id::ROOT,
        Data::whole(vec![shared.clone(), shared.clone()]),
        &EvaluationContext::default(),
        Options {
            trace: true,
            ..Default::default()
        },
    );
    assert_eq!(r.data.materialize_row(0).to_value(), json!({"observed":7}));
    assert_eq!(
        r.events[0][0].output.to_value(),
        json!({"customer":{},"n":4,"copy":{}})
    );
    assert_eq!(shared.to_value(), json!({"customer":{},"n":4}));
}

#[test]
fn depth_is_checked_before_child_entry() {
    let p = Program::link(vec![body(vec![Step::new(
        Slot(0),
        Slot(1),
        Op::Call(Id(0)),
    )])]);
    let f = &p.functions[0];
    assert!(!f.effects.repeatable && !f.effects.frozen && f.effects.barrier);
    let bindings::Binding::Call(call) = &f.code[0].step.binding else {
        unreachable!()
    };
    assert!(call.arguments.is_none() && call.registers.is_none());
    let r = p.run_sync(
        Id::ROOT,
        Data::empty(1),
        &EvaluationContext::default(),
        Options {
            max_depth: 2,
            ..Default::default()
        },
    );
    assert!(matches!(
        r.failures[0].as_ref().unwrap().reason,
        Reason::Depth
    ));
    assert!(r.failures[0].as_ref().unwrap().child.is_some());
}

#[test]
fn an_anonymous_call_can_produce_a_later_observation() {
    let mut visible = Step::new(Slot(0), Slot(2), Op::Call(Id(1)));
    visible.observation = Observation::Transition(Site(2));
    let p = Program::link(vec![
        body(vec![Step::new(Slot(0), Slot(1), Op::Call(Id(1))), visible]),
        body(vec![compute(Slot(0), Slot(1), "price * 2", "value")]),
    ]);
    let r = run(&p, vec![json!({"price":9})], true);
    assert_eq!(r.events[0].len(), 1);
    assert!(r.events[0][0].facts[0].reused);
    assert_eq!(
        r.events[0][0].facts[0].children[0].output.to_value(),
        json!({"value":18})
    );
}

#[test]
fn partial_in_place_updates_do_not_revive_inactive_rows() {
    let predicate = Step::new(
        Slot(0),
        Slot(1),
        Op::Choose(Choice {
            tests: vec![Test::Expr(LaneProgram::standard("x > 0").unwrap().into())],
            first: true,
            suppress: false,
            values: vec![],
            invalid_values: vec![],
            output: None,
        }),
    );
    let mut arm = Step::new(Slot(1), Slot(2), Op::Copy);
    arm.action.src = Source::Join(vec![Edge {
        rank: 0,
        slot: Slot(1),
        arm: Some(0),
    }]);
    let mut patch = compute(Slot(2), Slot(2), "x + 1", "y");
    patch.action.publish.mode = Write::Patch;
    let p = Program::link(vec![body(vec![
        predicate,
        arm,
        patch,
        compute(Slot(2), Slot(3), "y + 1", "z"),
    ])]);
    let r = run(&p, vec![json!({"x":1}), json!({"x":-1})], true);
    assert_eq!(r.data.materialize_row(0).to_value(), json!({"z":3}));
    assert_eq!(r.events[0].len(), 2);
    assert!(r.events[1].is_empty());
}

#[test]
fn list_default_is_distinct_from_an_invalid_receiver() {
    let mut mapped = compute(Slot(0), Slot(1), "x + 1", "value");
    mapped.action.select = Some(Selector::List {
        path: "items".into(),
        empty: true,
        fields: vec![],
        program: LaneProgram::standard("items ?? []").unwrap().into(),
    });
    mapped.action.map = Some(Map::default());
    mapped.action.publish.path = Some("out".into());
    let p = Program::link(vec![body(vec![mapped])]);
    let r = run(
        &p,
        vec![
            json!({"items":null}),
            json!({"items":5}),
            json!({}),
            json!({"items":[{"x":3}]}),
        ],
        false,
    );
    assert_eq!(
        r.failures.iter().map(Option::is_some).collect::<Vec<_>>(),
        vec![false, true, false, false]
    );
    assert_eq!(r.data.materialize_row(0).to_value(), json!({"out":[]}));
    assert_eq!(r.data.materialize_row(2).to_value(), json!({"out":[]}));
    assert_eq!(
        r.data.materialize_row(3).to_value(),
        json!({"out":[{"value":4}]})
    );
}

#[test]
fn writes_to_a_gate_are_visible_before_the_next_step() {
    let mut clear = compute(Slot(0), Slot(0), "null", "x");
    let mut mark = compute(Slot(0), Slot(0), "1", "marker");
    for op in [&mut clear, &mut mark] {
        op.action.gate = Some("x".into());
        op.action.publish.mode = Write::Patch;
    }
    let p = Program::link(vec![body(vec![clear, mark])]);
    assert_eq!(p.functions[0].code.len(), 2);
    for trace in [false, true] {
        let r = run(&p, vec![json!({"x":1})], trace);
        assert!(r.data.materialize_row(0).to_value().get("marker").is_none());
    }
}

#[test]
fn demand_is_shared_per_activation_and_distinct_per_mapped_item() {
    let mut call = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    call.action.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    call.action.publish.path = Some("items".into());
    let mut writer = compute(Slot(0), Slot(0), "x + 1", "x");
    writer.action.publish.mode = Write::Assign;
    let p = Program::link(vec![
        body(vec![call]),
        body(vec![Step::new(
            Slot(0),
            Slot(0),
            Op::Demand(vec![Id(2), Id(2)]),
        )]),
        body(vec![writer]),
    ]);
    inspect::record_columns();
    let r = run(&p, vec![json!({"items":[{"x":1},{"x":7}]})], true);
    let log = inspect::columns();
    assert_eq!(
        log.iter()
            .filter(|event| matches!(
                event,
                inspect::ColumnEvent::Domain("synchronous writer" | "boxed large writer", 1)
            ))
            .count(),
        1,
        "{log:?}"
    );
    assert_eq!(
        r.data.materialize_row(0).to_value(),
        json!({"items":[{"x":2},{"x":8}]})
    );
}

#[test]
fn patch_dependencies_read_the_published_object() {
    let mut a = compute(Slot(0), Slot(0), "delta", "a");
    let mut b = compute(Slot(0), Slot(0), "a", "snapshot");
    a.action.publish.mode = Write::Patch;
    b.action.publish.mode = Write::Patch;
    let p = Program::link(vec![body(vec![a.clone(), b.clone()])]);
    for trace in [false, true] {
        let r = run(
            &p,
            vec![json!({"a":{"base":1},"delta":{"change":2}})],
            trace,
        );
        assert_eq!(
            r.data.materialize_row(0).to_value()["snapshot"],
            json!({"base":1,"change":2})
        );
    }
    for step in [&mut a, &mut b] {
        step.action.map = Some(Map {
            path: "items".into(),
            ..Default::default()
        });
    }
    let p = Program::link(vec![body(vec![a, b])]);
    assert_eq!(p.functions[0].code.len(), 2);
}

#[test]
fn a_scalar_ancestor_blocks_the_same_writes_in_both_layouts() {
    let mut step = compute(Slot(0), Slot(0), "42", "a.b");
    step.action.publish.mode = Write::Assign;
    let p = Program::link(vec![body(vec![step])]);
    let cols = Columns::new(1).column("a", Column::new(Values::I64(&[7])));
    for data in [Data::input(&cols), Data::whole(vec![json!({"a":7}).into()])] {
        let r = p.run_sync(
            Id::ROOT,
            data,
            &EvaluationContext::default(),
            Options::default(),
        );
        assert!(r.failures[0].is_none());
        assert_eq!(r.data.materialize_row(0).to_value(), json!({"a":7}));
    }
    let r = run(&p, vec![json!({"a":null}), json!({})], true);
    assert_eq!(r.data.materialize_row(0).to_value(), json!({"a":null}));
    assert_eq!(r.data.materialize_row(1).to_value(), json!({"a":{"b":42}}));
}

#[test]
fn selected_calls_and_loop_bodies_bind_their_callers_history() {
    let mut remember = Step::new(Slot(0), Slot(1), Op::Copy);
    remember.action.remember = Some(Snapshot::Whole("input".into()));
    let split = Step::new(
        Slot(1),
        Slot(2),
        Op::Choose(Choice {
            tests: vec![Test::Expr(LaneProgram::standard("ok").unwrap().into())],
            first: true,
            suppress: false,
            values: vec![],
            invalid_values: vec![],
            output: None,
        }),
    );
    let mut select = Step::new(Slot(2), Slot(3), Op::Call(Id(1)));
    select.action.src = Source::Join(vec![Edge {
        rank: 0,
        slot: Slot(2),
        arm: Some(0),
    }]);
    select.action.history.selector = HistoryRead::Whole;
    select.action.select = Some(Selector::Expr(
        LaneProgram::standard("$nodes.input.customer")
            .unwrap()
            .into(),
    ));
    let mut mapped = compute(Slot(3), Slot(4), "x + $nodes.input.rate", "price");
    mapped.action.history.body = HistoryRead::Whole;
    mapped.action.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    mapped.action.publish.path = Some("items".into());
    let p = Program::link(vec![
        body(vec![remember, split, select, mapped]),
        body(vec![Step::new(Slot(0), Slot(1), Op::Copy)]),
    ]);
    let r = run(
        &p,
        vec![
            json!({"ok":false}),
            json!({"ok":true,"rate":3,"customer":{"items":[{"x":1},{"x":4}]}}),
        ],
        true,
    );
    assert_eq!(
        r.data.materialize_row(1).to_value(),
        json!({"items":[{"price":4},{"price":7}]})
    );
}

#[test]
fn a_blocked_assignment_cannot_be_forwarded_as_a_successful_write() {
    let mut assign = compute(Slot(0), Slot(0), "42", "a.b");
    let mut read = compute(Slot(0), Slot(0), "a.b ?? 0", "observed");
    for op in [&mut assign, &mut read] {
        op.action.publish.mode = Write::Assign;
    }
    let p = Program::link(vec![body(vec![assign, read])]);
    let cols = Columns::new(1).column("a", Column::new(Values::I64(&[7])));
    for trace in [false, true] {
        for data in [Data::input(&cols), Data::whole(vec![json!({"a":7}).into()])] {
            let r = p.run_sync(
                Id::ROOT,
                data,
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
            );
            assert!(r.failures[0].is_none());
            assert_eq!(
                r.data.materialize_row(0).to_value(),
                json!({"a":7,"observed":0})
            );
        }
    }
}

#[test]
fn private_locals_do_not_cross_demand_boundaries() {
    let mut writer = compute(Slot(0), Slot(0), "work = n * 2; work", "amount");
    let mut use_it = compute(Slot(0), Slot(0), "work + amount", "total");
    for op in [&mut writer, &mut use_it] {
        op.action.publish.mode = Write::Assign;
    }
    let p = Program::link(vec![
        body(vec![
            Step::new(Slot(0), Slot(0), Op::Demand(vec![Id(1)])),
            use_it,
        ]),
        body(vec![writer]),
    ]);
    for trace in [false, true] {
        let r = run(
            &p,
            vec![json!({"n":5,"work":7}), json!({"n":13,"work":3})],
            trace,
        );
        assert!(r.failures.iter().all(Option::is_none));
        assert_eq!(
            r.data.materialize_row(0).to_value(),
            json!({"n":5,"work":7,"amount":10,"total":17})
        );
        assert_eq!(
            r.data.materialize_row(1).to_value(),
            json!({"n":13,"work":3,"amount":26,"total":29})
        );
    }
}

#[test]
fn a_terminal_arm_suppresses_later_faults_only_for_its_rows() {
    let split = Step::new(
        Slot(0),
        Slot(1),
        Op::Choose(Choice {
            tests: vec![Test::Expr(LaneProgram::standard("ready").unwrap().into())],
            first: true,
            suppress: false,
            values: vec![],
            invalid_values: vec![],
            output: None,
        }),
    );
    let mut done = Step::new(Slot(1), Slot(2), Op::Copy);
    done.action.src = Source::Join(vec![Edge {
        rank: 0,
        slot: Slot(1),
        arm: Some(0),
    }]);
    done.action.terminal = true;
    let mut finish = Step::new(Slot(2), Slot(4), Op::Copy);
    finish.action.src = Source::Ending(vec![Slot(2).into(), Slot(3).into()]);
    let p = Program::link(vec![body(vec![
        split,
        done,
        Step::new(Slot(1), Slot(3), Op::Fail("late".into())),
        finish,
    ])]);
    let r = run(
        &p,
        vec![json!({"ready":false}), json!({"ready":true})],
        false,
    );
    assert!(r.failures[0].is_some());
    assert!(r.failures[1].is_none());
    assert_eq!(r.data.materialize_row(1).to_value(), json!({"ready":true}));
}

#[test]
fn mapped_chains_share_one_domain_only_for_independent_receivers() {
    let member = |expr: &str, key: &str| {
        let mut step = compute(Slot(0), Slot(0), expr, key);
        step.action.publish.mode = Write::Assign;
        step.action.map = Some(Map {
            path: "cart.items".into(),
            name: Some("item".into()),
            owner: Some(("cart".into(), "cart".into())),
            singleton: true,
        });
        step
    };
    let program = Program::link(vec![body(vec![
        member("item.n + cart.k", "item.cost"),
        member("item.cost * 2", "item.total"),
    ])]);
    let fused = &program.functions[0].code[0];
    assert_eq!(fused.stages().len(), 2);
    assert!(fused.step.proof.member.is_some());
    assert_eq!(fused.fusion.as_ref().unwrap().guard, plan::Forward::Promote);
    assert_eq!(fused.step.plan.partition, plan::Partition::Members);
    assert!(matches!(
        fused.step.plan.protection,
        plan::Protection::Members(_)
    ));
    assert!(fused.stages().iter().all(|s| s.proof.member.is_some()));
    let item = Variable::from(json!({"n":3}));
    for shared in [false, true] {
        for trace in [false, true] {
            let other = if shared {
                item.clone()
            } else {
                Variable::from(json!({"n":4}))
            };
            let list = Variable::from_array(vec![item.clone(), other]);
            let mut data = Data::from_fields(
                2,
                vec![
                    (
                        "cart.items".into(),
                        crate::compiled::leaf::Leaf::Any(Rc::from([
                            list,
                            Variable::from(json!([])),
                        ])),
                    ),
                    (
                        "cart.k".into(),
                        crate::compiled::leaf::Leaf::Any(Rc::from([
                            Variable::from(json!(2)),
                            Variable::Null,
                        ])),
                    ),
                ],
            );
            if shared {
                data.write(
                    "copy".into(),
                    crate::compiled::leaf::Leaf::Any(Rc::from([item.clone(), Variable::Null])),
                );
            }
            inspect::record();
            let result = program.run_sync(
                Id::ROOT,
                data,
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
            );
            assert!(result.failures.iter().all(Option::is_none));
            assert_eq!(inspect::instructions().len(), if shared { 2 } else { 1 });
            let first = result.data.materialize_row(0).to_value();
            assert_eq!(
                first["cart"]["items"][0],
                json!({"n":3,"cost":5,"total":10})
            );
            assert_eq!(
                first["cart"]["items"][1]["total"],
                if shared { 10 } else { 12 }
            );
            assert_eq!(
                result.data.materialize_row(1).to_value()["cart"]["items"],
                json!([])
            );
            if shared {
                assert_eq!(first["copy"]["total"], 10);
            } else {
                assert!(result
                    .data
                    .materialize_field("cart.items")
                    .records()
                    .is_some());
            }
            if trace {
                assert_eq!(result.events[0].len(), 2);
                assert!(result.events[0][0].output.to_value()["cart"]["items"][0]
                    .get("total")
                    .is_none());
            }
            assert_eq!(item.to_value(), json!({"n":3}));
        }
    }
    let mut first = member("item.n == 1 ? 1 + {} : 1", "item.cost");
    first.observation = Observation::Transition(Site(11));
    let mut second = member("item.n == 0 ? 1 + {} : item.cost", "item.total");
    second.observation = Observation::Transition(Site(12));
    let faults = Program::link(vec![body(vec![first, second])]);
    assert_eq!(faults.functions[0].code[0].stages().len(), 2);
    for trace in [false, true] {
        let data = Data::one(
            "cart.items".into(),
            crate::compiled::leaf::Leaf::Any(Rc::from([Variable::from(json!([{"n":0},{"n":1}]))])),
        );
        inspect::record();
        let result = faults.run_sync(
            Id::ROOT,
            data,
            &EvaluationContext::default(),
            Options {
                trace,
                ..Default::default()
            },
        );
        assert_eq!(inspect::instructions().len(), 1);
        assert_eq!(result.failures[0].as_ref().unwrap().site, Some(Site(11)));
    }
    let owner = Program::link(vec![body(vec![member("item.cart.k", "item.cost")])]);
    let row = json!({"cart":{"items":[{"cart":{"k":7}},{"n":3}],"k":9}});
    let result = run(&owner, vec![row], true);
    assert_eq!(
        result.data.materialize_row(0).to_value()["cart"]["items"],
        json!([{"cart":{"k":7},"cost":7},{"n":3,"cost":9}])
    );
}

fn member_writer(expr: &str, key: &str) -> Step {
    let mut step = compute(Slot(0), Slot(0), expr, key);
    step.action.publish.mode = Write::Assign;
    step.observation = Observation::Project(Site(0), vec!["item.n".into()].into());
    step.action.map = Some(Map {
        path: "cart.items".into(),
        name: Some("item".into()),
        owner: Some(("cart".into(), "cart".into())),
        singleton: true,
    });
    step
}

#[test]
fn native_nullable_parent_versions_keep_list_lengths_and_logical_trace_snapshots() {
    use inspect::ColumnEvent::Domain;
    let mut a = member_writer("item.n + 1", "item.a");
    a.observation = Observation::Transition(Site(1));
    let mut b = member_writer("item.a * 2", "item.b");
    b.observation = Observation::Transition(Site(2));
    let mut len = compute(Slot(0), Slot(1), "len(cart.items ?? [])", "size");
    len.observation = Observation::Transition(Site(3));
    len.action.publish.mode = Write::Patch;
    let program = Program::link(vec![body(vec![a, b, len])]);
    let fields = [("n", Column::new(Values::I64(&[2, 4])))];
    let items = Column::new(Values::Struct {
        fields: &fields,
        len: 2,
    });
    let lists = Column::new(Values::List {
        offsets: &[0, 2, 2],
        child: (&items).into(),
    });
    let columns = Columns::new(5)
        .column("cart.keep", Column::new(Values::I64(&[1; 5])))
        .column(
            "cart.items",
            Column::with_validity(
                Values::Dict {
                    keys: &[0, -1, 1, 0, 0],
                    values: (&lists).into(),
                },
                &[0b10111],
                0,
            ),
        );
    for separate_blocks in [false, true] {
        for trace in [false, true] {
            inspect::record_columns();
            let run = crate::compiled::controls::Controls {
                separate_blocks,
                ..Default::default()
            }
            .run(|| {
                program.run_sync(
                    Id::ROOT,
                    Data::input(&columns),
                    &EvaluationContext::default(),
                    Options {
                        trace,
                        ..Default::default()
                    },
                )
            });
            let log = inspect::columns();
            assert!(!run.failures.any(), "{log:?}");
            assert!(log.contains(&Domain("list length view", 5)), "{log:?}");
            assert!(log.contains(&Domain("list field issue", 4)), "{log:?}");
            assert!(log.contains(&Domain("list record output", 4)), "{log:?}");
            assert!(
                !log.iter().any(|e| matches!(
                    e,
                    Domain(
                        "list cell output"
                            | "record row materialized"
                            | "record item objects"
                            | "list receiver issue"
                            | "list dense records",
                        _
                    )
                )),
                "{log:?}"
            );
            let field = run.data.materialize_field("cart.items");
            assert_eq!(field.presence(5), Some(vec![0b10111]));
            assert_eq!(field.records().unwrap().validity(), &[0b10101]);
            for row in 0..5 {
                let value = run.data.materialize_row(row).to_value();
                let full = row == 0 || row == 4;
                assert_eq!(value["size"], if full { 2 } else { 0 });
                assert_eq!(
                    value["cart"].as_object().unwrap().contains_key("items"),
                    row != 3
                );
                let expected = match row {
                    0 | 4 => json!([{"n":2,"a":3,"b":6},{"n":4,"a":5,"b":10}]),
                    2 => json!([]),
                    _ => Value::Null,
                };
                assert_eq!(value["cart"]["items"], expected);
                if trace {
                    let events = &run.events[row];
                    assert_eq!(events.len(), 3);
                    for (stage, event) in events[..2].iter().enumerate() {
                        let snapshot = event.output.to_value();
                        let cart = snapshot["cart"].as_object().unwrap();
                        assert_eq!(cart.contains_key("items"), row != 3);
                        if stage == 0 && full {
                            assert_eq!(cart["items"], json!([{"n":2,"a":3},{"n":4,"a":5}]));
                        } else {
                            assert_eq!(snapshot["cart"]["items"], expected);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn nullable_members_keep_offsets_presence_and_hidden_payloads_across_layouts() {
    use inspect::ColumnEvent::Domain;
    use zen_expression::lane::Dictionary;

    let mut store = member_writer("(item.n ?? -1) + 1", "item.answer");
    store.observation =
        Observation::Project(Site(0), vec!["item.n".into(), "item.answer".into()].into());
    let local = Program::link(vec![body(vec![store])]);
    let peers = Program::link(vec![body(vec![member_writer(
        "count(cart.items as p, p.n == null) + (item.n ?? 0)",
        "item.answer",
    )])]);
    let flat = [
        Variable::from(json!([{"n":2},{},null,{"n":null}])),
        Variable::from(json!([])),
        Variable::from(json!([null, {}])),
    ];
    let live = Variable::from(json!({"n":2}));
    // An alias under a false child bit is not an occurrence of the object.
    let objects = [
        live.clone(),
        Variable::empty_object(),
        live.clone(),
        json!({"n":null}).into(),
        live.clone(),
        Variable::empty_object(),
    ];
    let mut values = [2, 0, 50, 0, 60, 0].map(|n| Variable::from(json!(n)));
    values[3] = Variable::Null;
    let fields = [(
        "n",
        Column::with_validity(Values::Any(&values), &[0b011101], 0),
    )];
    let records = Column::with_validity(
        Values::Struct {
            fields: &fields,
            len: 6,
        },
        &[0b1010110],
        1,
    );
    let cells = Column::with_validity(Values::Any(&objects), &[0b1010110], 1);
    let list = |child| {
        Column::new(Values::List {
            offsets: &[0, 4, 4, 6],
            child: Dictionary::Column(child),
        })
    };
    for (program, peer) in [(&local, false), (&peers, true)] {
        for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
            for (column, native) in [
                (Column::new(Values::Any(&flat)), false),
                (list(&records), true),
                (list(&cells), false),
            ] {
                let input = Columns::new(3).column("cart.items", column);
                inspect::record_columns();
                let result = program.run_sync(
                    Id::ROOT,
                    Data::input(&input),
                    &EvaluationContext::default(),
                    Options {
                        trace,
                        enhanced,
                        ..Default::default()
                    },
                );
                let log = inspect::columns();
                assert!(!result.failures.any(), "{log:?}");
                let work = |key: &str| {
                    log.iter()
                        .map(|e| match e {
                            Domain(op, n) if *op == key => *n,
                            _ => 0,
                        })
                        .sum::<usize>()
                };
                assert_eq!(work("independent member rows"), 6, "{log:?}");
                assert_eq!(work("list dynamic fields"), if native { 0 } else { 6 });
                assert_eq!(work("list record output"), 6);
                assert_eq!(work("peer field rows"), if peer { 6 } else { 0 });
                for key in [
                    "private receiver",
                    "list item handles",
                    "ordered peer parents",
                    "record row materialized",
                    "native object materialized",
                ] {
                    assert_eq!(work(key), 0, "{key} {log:?}");
                }
                let answer = if peer { 3 } else { 0 };
                let first = if peer { 5 } else { 3 };
                let last = if peer { 2 } else { 0 };
                let expected = [
                    json!([{"n":2,"answer":first},{"answer":answer},null,{"n":null,"answer":answer}]),
                    json!([]),
                    json!([null,{"answer":last}]),
                ];
                for (row, expected) in expected.iter().enumerate() {
                    assert_eq!(
                        &result.data.materialize_row(row).to_value()["cart"]["items"],
                        expected
                    );
                    if trace {
                        let facts = &result.events[row][0].facts;
                        assert_eq!(facts.len(), expected.as_array().unwrap().len());
                        for (index, fact) in facts.iter().enumerate() {
                            assert_eq!(fact.ordinal, Some(index));
                        }
                    }
                }
                if enhanced && !peer {
                    let facts = &result.events[0][0].facts;
                    assert_eq!(facts[1].operands.len(), 1);
                    assert!(facts[2].operands.is_empty());
                    assert_eq!(facts[2].writes[0].1.to_value(), 0);
                    assert_eq!(facts[3].operands.len(), 2);
                    assert_eq!(facts[3].operands[0].1, Variable::Null);
                }
                if enhanced && peer {
                    let facts = &result.events[0][0].facts;
                    assert_eq!(facts[0].operands[0].1.to_value(), 2);
                    assert!(facts[1].operands.is_empty());
                    assert!(facts[2].operands.is_empty());
                    assert_eq!(facts[2].writes[0].1.to_value(), 3);
                    assert_eq!(facts[3].operands.len(), 1);
                    assert_eq!(facts[3].operands[0].1, Variable::Null);
                }
                assert_eq!(live.to_value(), json!({"n":2}));
                assert_eq!(flat[0].to_value(), json!([{"n":2},{},null,{"n":null}]));
            }
        }
    }
}

#[test]
fn nullable_member_stores_mask_forwarded_stages_and_repeated_writes() {
    use inspect::ColumnEvent::Domain;
    let mut first = member_writer("1", "item.a");
    first.observation = Observation::Project(Site(0), vec!["item.a".into()].into());
    let mut second = member_writer("item.a ?? 9", "item.b");
    second.observation =
        Observation::Project(Site(1), vec!["item.a".into(), "item.missing".into()].into());
    let again = member_match(
        2,
        "item.a",
        &[("item.a == null", "100"), ("", "item.b + 5")],
    );
    let program = Program::link(vec![body(vec![first, second, again])]);
    let lists = [Variable::from(json!([{},null,{"a":7,"x":null}]))];
    let columns = Columns::new(1).column("cart.items", Column::new(Values::Any(&lists)));
    for separate_blocks in [false, true] {
        for trace in [false, true] {
            inspect::record_columns();
            let result = crate::compiled::controls::Controls {
                separate_blocks,
                ..Default::default()
            }
            .run(|| {
                program.run_sync(
                    Id::ROOT,
                    Data::input(&columns),
                    &EvaluationContext::default(),
                    Options {
                        trace,
                        enhanced: trace,
                        ..Default::default()
                    },
                )
            });
            let log = inspect::columns();
            assert!(!result.failures.any(), "{log:?}");
            assert_eq!(
                log.contains(&Domain("member interval items", 3)),
                !separate_blocks
            );
            assert!(!log
                .iter()
                .any(|e| matches!(e, Domain("private receiver" | "list item handles", _))));
            let items = result.data.materialize_field("cart.items").materialize(0);
            assert_eq!(
                serde_json::to_string(&items).unwrap(),
                r#"[{"a":6,"b":1},null,{"a":6,"x":null,"b":1}]"#
            );
            if trace {
                let events = &result.events[0];
                assert_eq!(events.len(), 3);
                for (event, raw) in events.iter().zip([1, 9, 100]) {
                    assert_eq!(event.facts[1].writes[0].1.to_value(), raw);
                    assert!(event.facts[1].operands.is_empty());
                }
                assert_eq!(events[2].facts[1].hits, [0]);
            }
        }
    }
}

#[test]
fn nullable_tables_rebase_store_masks_after_a_parent_fault() {
    use inspect::ColumnEvent::Domain;
    use lookup::{Cell, Mode, Rule};
    let cell = |s, stage| Some(Cell::new(LaneProgram::standard(s).unwrap(), stage));
    let mut table = member_writer("0", "item.a");
    table.action.op = Op::Lookup(Arc::new(Lookup::new(
        Mode::Ordered,
        vec![None],
        vec![("item.a".into(), false), ("item.b".into(), false)],
        vec![Rule {
            tests: vec![cell("10 / (item.n ?? 2) > 0", 0)],
            values: vec![cell("7", 1), cell("item.a ?? 9", 2)],
        }],
    )));
    let program = Program::link(vec![body(vec![table])]);
    let lists = [json!([{"n":0},null]), json!([null,{},{"n":2}])].map(Variable::from);
    let columns = Columns::new(2).column("cart.items", Column::new(Values::Any(&lists)));
    for trace in [false, true] {
        inspect::record_columns();
        let result = program.run_sync(
            Id::ROOT,
            Data::input(&columns),
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced: trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert_eq!(result.failures.count(), 1);
        assert_eq!(result.failures[0].as_ref().unwrap().stage, 0);
        assert!(log.contains(&Domain("list field issue", 3)), "{log:?}");
        assert_eq!(
            result.data.materialize_row(1).to_value()["cart"]["items"],
            json!([null,{"a":7,"b":7},{"n":2,"a":7,"b":7}])
        );
        if trace {
            let null = &result.events[1][0].facts[0];
            assert_eq!(null.writes[0].1.to_value(), 7);
            assert_eq!(null.writes[1].1.to_value(), 9);
        }
    }
}

#[test]
fn repeated_empty_receivers_reject_only_the_aliased_parent() {
    use inspect::ColumnEvent::Domain;
    let program = Program::link(vec![body(vec![member_writer(
        "(item.n ?? 0) + 1",
        "item.n",
    )])]);
    let item = Variable::empty_object();
    let lists = [
        Variable::from(json!([null,{},{"n":4}])),
        Variable::from_array(vec![item.clone(), Variable::Null, item.clone()]),
    ];
    let visible = [Variable::Null, item.clone()];
    let columns = Columns::new(2)
        .column("cart.items", Column::new(Values::Any(&lists)))
        .column("visible", Column::new(Values::Any(&visible)));
    for trace in [false, true] {
        inspect::record_columns();
        let result = program.run_sync(
            Id::ROOT,
            Data::input(&columns),
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced: trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(!result.failures.any(), "{log:?}");
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("private receiver", 1))
                .count(),
            1
        );
        assert!(log.contains(&Domain("list field issue", 3)), "{log:?}");
        assert!(log.contains(&Domain("list item handles", 3)), "{log:?}");
        assert_eq!(
            result.data.materialize_row(0).to_value()["cart"]["items"],
            json!([null,{"n":1},{"n":5}])
        );
        let row = result.data.materialize_row(1);
        assert_eq!(
            row.to_value()["cart"]["items"],
            json!([{"n":2},null,{"n":2}])
        );
        let list = row.dot("cart.items").unwrap().as_array().unwrap();
        let shared = row.dot("visible").unwrap().as_object().unwrap();
        for index in [0, 2] {
            assert!(Rc::ptr_eq(
                &shared,
                &list.borrow()[index].as_object().unwrap()
            ));
        }
        assert_eq!(item.to_value(), json!({}));
    }
}

#[test]
fn peer_reads_require_every_lane_site_to_hide_the_item_store() {
    for source in [
        "count(cart.items as p, p.n == null) + (item.n ?? 0)",
        "count(cart.items as p, p.n != item.n) + 1",
        "count(cart.items as p, p.n >= item.n) + 1",
        "count(cart.items as p, item.n > 0 ? p.n > 1 : p.n == 0)",
        "count(other as q, count(cart.items as p, p.n > item.n) > 1)",
    ] {
        let step = member_writer(source, "item.answer");
        let Op::Compute(c) = &step.action.op else {
            unreachable!()
        };
        let slot = c
            .program
            .reads()
            .position(|key| key == "cart.items")
            .unwrap();
        assert!(c.program.scalar(), "{source}");
        assert_eq!(
            c.program.item_fields(slot),
            Some(&[Key::from("n")][..]),
            "{source}"
        );
        let plan = Program::link(vec![body(vec![step])]);
        let instruction = &plan.functions[0].code[0];
        assert!(!instruction.step.access.ordered, "{source}");
        assert!(instruction.step.proof.member.as_ref().unwrap().peers());
        assert!(instruction.block.is_none() && instruction.fusion.is_none());
    }
    for source in [
        "count(cart.items as p, p.answer == null) + (item.n ?? 0)",
        "count(cart.items as p, p.answer != item.n)",
        "item.n > 0 ? count(cart.items as p, p.n > 0) : count(cart.items as p, p.answer > 0)",
        "count(other as q, count(cart.items as p, p.answer > item.n) > 1)",
        "count(cart.items as p, p.cart != null)",
        "count(cart.items as p, p != null)",
        "map(cart.items as p, p.n)",
        "cart.items[0]",
        "cart.items",
        "count(cart.items as p, p.n > 0) + rand(5)",
    ] {
        let plan = Program::link(vec![body(vec![member_writer(source, "item.answer")])]);
        let step = &plan.functions[0].code[0].step;
        assert!(
            step.proof.member.is_none() && step.access.ordered,
            "{source}"
        );
        assert_eq!(step.plan.partition, plan::Partition::Whole);
    }
}

#[test]
fn overlapping_peer_reads_see_every_previous_commit() {
    use inspect::ColumnEvent::Domain;
    let source = "count(cart.items as p, p.answer > 0) + 1";
    let step = member_writer(source, "item.answer");
    let plan = Program::link(vec![body(vec![step])]);
    let list = json!([{"answer":0},{"answer":0},{"answer":0}]);
    let values = [Variable::from(list.clone())];
    let parents = Columns::new(1).column("cart.items", Column::new(Values::Any(&values)));
    for trace in [false, true] {
        inspect::record_columns();
        let run = plan.run_sync(
            Id::ROOT,
            Data::input(&parents),
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced: trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(!run.failures.any(), "{log:?}");
        assert_eq!(
            run.data.materialize_row(0).to_value()["cart"]["items"],
            json!([{"answer":1},{"answer":2},{"answer":3}])
        );
        assert_eq!(values[0].to_value(), list);
        assert!(!log
            .iter()
            .any(|e| matches!(e, Domain("peer field rows", _))));
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("list receiver issue", 1))
                .count(),
            3,
            "{log:?}"
        );
    }
}

#[test]
fn peer_admission_rechecks_receiver_identity_and_observation_before_any_wave() {
    use inspect::ColumnEvent::Domain;
    let mut writer = member_writer(
        "count(cart.items as p, p.n != item.answer) + 1",
        "item.answer",
    );
    writer.observation = Observation::Project(Site(0), vec!["cart.items".into()].into());
    let plan = Program::link(vec![body(vec![writer])]);
    let make = || Variable::from(json!({"n":3,"answer":0}));
    for (shared, enhanced) in [(false, false), (true, false), (false, true), (false, false)] {
        let first = make();
        let second = if shared { first.clone() } else { make() };
        let lists = [Variable::from_array(vec![first.clone(), second])];
        let columns = Columns::new(1)
            .column("cart.items", Column::new(Values::Any(&lists)))
            .column("cold", Column::new(Values::I64(&[51])));
        inspect::record_columns();
        let run = plan.run_sync(
            Id::ROOT,
            Data::input(&columns),
            &EvaluationContext::default(),
            Options {
                trace: true,
                enhanced,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(!run.failures.any());
        let ordered = shared || enhanced;
        assert_eq!(
            log.contains(&Domain("ordered peer parents", 1)),
            ordered,
            "{log:?}"
        );
        assert_eq!(
            log.contains(&Domain("peer field rows", 2)),
            !ordered,
            "{log:?}"
        );
        if !ordered {
            assert!(
                log.iter().any(|event| matches!(event,
                    inspect::ColumnEvent::Operand { reads, rows: 2 } if reads.len() == 2)),
                "{log:?}"
            );
            assert!(
                log.contains(&Domain("packed selected parents", 2)),
                "{log:?}"
            );
            assert!(log.contains(&Domain("list field issue", 2)), "{log:?}");
            assert!(!log
                .iter()
                .any(|e| matches!(e, Domain("record item objects", _))));
        }
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("list receiver issue", 1))
                .count(),
            if ordered { 2 } else { 0 },
            "{log:?}"
        );
        assert!(!log
            .iter()
            .any(|e| matches!(e, Domain("list parent partition", _))));
        let row = run.data.materialize_row(0).to_value();
        for i in 0..2 {
            assert_eq!(
                row["cart"]["items"][i]["answer"],
                if shared { 1 } else { 3 }
            );
        }
        assert_eq!(row["cold"], 51);
        assert_eq!(first.to_value()["answer"], 0);
        let facts = &run.events[0][0].facts;
        assert_eq!(facts.len(), 2);
        if enhanced {
            assert_eq!(facts[0].operands[0].1.to_value()[0]["answer"], 0);
            assert_eq!(facts[1].operands[0].1.to_value()[0]["answer"], 3);
            assert_eq!(facts[1].operands[0].1.to_value()[1]["answer"], 0);
        }
    }
}

#[test]
fn mixed_peer_groups_share_only_the_independent_item_spans() {
    use inspect::ColumnEvent::Domain;
    let mut writer = member_writer(
        "count(cart.items as p, p.n != item.answer + (item.info.offset ?? 0)) + 1",
        "item.answer",
    );
    writer.observation =
        Observation::Project(Site(0), vec!["item.n".into(), "probe.extra".into()].into());
    let plan = Program::link(vec![
        body(vec![Step::new(Slot(0), Slot(0), Op::Demand(vec![Id(1)]))]),
        body(vec![writer]),
    ]);
    let cell = Variable::from(json!({"n":3,"answer":0}));
    let lists = [
        json!([{"n":3,"answer":0},{"n":3,"answer":0}]).into(),
        Variable::from_array(vec![cell.clone(), cell.clone()]),
        json!([{"n":3,"answer":0}]).into(),
    ];
    let hidden = [Variable::Null, cell.clone(), Variable::Null];
    let parents = Columns::new(3)
        .column("cart.items", Column::new(Values::Any(&lists)))
        .column("hidden", Column::new(Values::Any(&hidden)))
        .column("item.answer", Column::new(Values::I64(&[3, 3, 3])))
        .column("item.info.offset", Column::new(Values::I64(&[3, 3, 3])))
        .column("probe.cold", Column::new(Values::I64(&[8, 9, 10])))
        .column(
            "probe.extra",
            Column::with_validity(Values::I64(&[4, 5, 6]), &[0b100], 0),
        )
        .column("item.cold", Column::new(Values::I64(&[7, 8, 9])));
    for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
        inspect::record_columns();
        let run = plan.run_sync(
            Id::ROOT,
            Data::input(&parents),
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(!run.failures.any(), "{log:?}");
        assert!(
            log.iter().any(
                |e| matches!(e, inspect::ColumnEvent::WriterInput { keys, rows: 3 }
                if keys.iter().all(|k| matches!(k.as_ref(), "cart.items" | "probe.extra")))
            ),
            "{log:?}"
        );
        assert!(log.contains(&Domain("peer field rows", 3)), "{log:?}");
        assert!(
            log.contains(&Domain(
                "member parent fields",
                if enhanced { 2 } else { 1 }
            )),
            "{log:?}"
        );
        assert!(log.contains(&Domain("ordered peer parents", 1)), "{log:?}");
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("list receiver issue", 1))
                .count(),
            2,
            "{log:?}"
        );
        for (row, value) in [3, 1, 2].into_iter().enumerate() {
            let result = run.data.materialize_row(row).to_value();
            for item in result["cart"]["items"].as_array().unwrap() {
                assert_eq!(item["answer"], value);
            }
            assert_eq!(result["item"]["answer"], 3);
            assert_eq!(result["item"]["info"]["offset"], 3);
            assert_eq!(result["item"]["cold"], 7 + row);
            if row == 1 {
                assert_eq!(result["hidden"]["answer"], 1);
            }
            if enhanced {
                for fact in &run.events[row][0].facts {
                    assert_eq!(fact.operands.len(), if row == 2 { 2 } else { 1 });
                    assert_eq!(fact.operands[0].1.to_value(), 3);
                    if row == 2 {
                        assert_eq!(fact.operands[1].1.to_value(), 6);
                    }
                }
            }
        }
        assert_eq!(cell.to_value()["answer"], 0);
    }
}

#[test]
fn peer_layout_guards_reject_an_opaque_parent_or_layered_item() {
    use inspect::ColumnEvent::Domain;
    use zen_expression::lane::Dictionary;
    let writer = member_writer("count(cart.items as p, p.n >= item.n)", "item.answer");
    let program = Program::link(vec![body(vec![writer])]);
    let row = json!({"cart":{"items":[{"n":1},{"n":2}]}});
    let original = Variable::from(row.clone());
    let fields = [
        ("n", Column::new(Values::I64(&[1, 2]))),
        ("n", Column::with_validity(Values::I64(&[1, 3]), &[1], 0)),
    ];
    let items = Column::new(Values::Struct {
        fields: &fields,
        len: 2,
    });
    let columns = Columns::new(1).column(
        "cart.items",
        Column::new(Values::List {
            offsets: &[0, 2],
            child: Dictionary::Column(&items),
        }),
    );
    for input in [Data::whole(vec![original.clone()]), Data::input(&columns)] {
        inspect::record_columns();
        let result = program.run_sync(
            Id::ROOT,
            input,
            &EvaluationContext::default(),
            Options::default(),
        );
        let log = inspect::columns();
        assert!(!result.failures.any(), "{log:?}");
        assert!(log.contains(&Domain("ordered peer parents", 1)), "{log:?}");
        assert!(!log
            .iter()
            .any(|e| matches!(e, Domain("peer field rows", _))));
        assert_eq!(
            result.data.materialize_row(0).to_value()["cart"]["items"],
            json!([{"n":1,"answer":2},{"n":2,"answer":1}])
        );
        assert_eq!(original.to_value(), row);
    }
}

#[test]
fn member_positions_recheck_arity_duplicate_labels_and_aliases_per_parent() {
    use zen_types::symbol::Symbol;
    use zen_types::variable::{Shape, VariableMap};

    let program = Program::link(vec![body(vec![member_writer("item.n + 1", "item.answer")])]);
    let proof = program.functions[0].code[0]
        .step
        .proof
        .member
        .as_ref()
        .unwrap();
    let n = Symbol::from("n");
    let one = Shape::of([&n]);
    let item = |value: i64| {
        Variable::from_object(VariableMap::from_shape(one.clone(), [json!(value).into()]))
    };
    let short = Variable::from_object(VariableMap::from_shape(one.clone(), []));
    let duplicate = Variable::from_object(VariableMap::from_shape(
        Shape::of([&n, &n]),
        [json!(1).into(), json!(9).into()],
    ));
    let shared = item(7);
    let lists = [
        Variable::from_array((0..65).map(item).collect()),
        Variable::from_array(vec![short]),
        Variable::from_array(vec![duplicate.clone()]),
        Variable::from_array(vec![shared.clone(), shared]),
        json!([{"n":4,"bad.key":false}]).into(),
        Variable::from_array(vec![item(88)]),
    ];
    let columns = Columns::new(lists.len()).column("cart.items", Column::new(Values::Any(&lists)));
    let data = Data::input(&columns);
    let target = proof.bind(&data).unwrap();
    inspect::record_columns();
    let promoted = Domain::promote(&target, |_, _| false).unwrap();
    let work = inspect::columns();
    let resolved = work
        .iter()
        .filter_map(|e| match e {
            inspect::ColumnEvent::Domain("member field positions resolved", n) => Some(*n),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(resolved, [1], "{work:?}");
    for i in 0..lists.len() {
        let (base, _) = promoted.origin(i).unwrap();
        assert_eq!(Domain::fields_only(base), i == 0 || i == 5);
        if !Domain::fields_only(base) {
            assert!(Rc::ptr_eq(
                &promoted.materialize(i).as_array().unwrap(),
                &lists[i].as_array().unwrap()
            ));
        }
    }
    assert_eq!(duplicate.dot("n").unwrap().to_value(), json!(1));
    assert_eq!(promoted.materialize(5).to_value(), json!([{"n":88}]));
}

#[test]
fn promotion_reuses_small_alias_sets_without_retaining_other_parents() {
    use inspect::ColumnEvent::Domain as Work;
    use zen_expression::lane::Dictionary;

    let program = Program::link(vec![body(vec![member_writer("item.n + 1", "item.answer")])]);
    let proof = program.functions[0].code[0]
        .step
        .proof
        .member
        .as_ref()
        .unwrap();
    let item = |tag: Variable| {
        let value = Variable::from(json!({"n":1}));
        value.dot_insert("tag", tag);
        value
    };
    let b = item(Variable::empty_object());
    let a = item(b.clone());
    let mut items: Vec<_> = (0..256).map(|_| item(Variable::empty_object())).collect();
    // The child of one parent is a legal target in another. Only the
    // joint span contains a back reference to a current target.
    items.extend([
        a.clone(),
        b.clone(),
        a,
        b.clone(),
        b.clone(),
        Variable::Null,
        b.clone(),
    ]);
    let lists = Column::new(Values::List {
        offsets: &[0, 256, 257, 258, 260, 261, 262, 263, 263],
        child: Dictionary::Any(&items),
    });
    let mut siblings = vec![Variable::Null; 8];
    siblings[6] = b;
    let columns = Columns::new(8)
        .column("cart.items", lists)
        .column("primitive", Column::new(Values::I64(&[3; 8])))
        .column("sibling", Column::new(Values::Any(&siblings)));
    let data = Data::input(&columns);
    let target = proof.bind(&data).unwrap();
    inspect::record_columns();
    let promoted = Domain::promote(&target, |row, ids| {
        // A reference pool can reject an unadmitted null-only span even
        // when there are no handles for the sibling search.
        assert_eq!(ids.is_empty(), row == 5);
        identity::observes(&data, row, Some("cart.items"), ids) || row == 5
    })
    .unwrap();
    let work = inspect::columns();
    assert!(
        work.contains(&Work("member alias sets retired", 2)),
        "{work:?}"
    );
    assert!(
        work.contains(&Work("member alias sets reused", 8)),
        "{work:?}"
    );
    for row in 0..8 {
        let (base, _) = promoted.origin(row).unwrap();
        assert_eq!(
            Domain::fields_only(base),
            matches!(row, 0 | 1 | 2 | 4 | 7),
            "row {row}"
        );
    }
    assert_eq!(
        promoted.materialize(4).to_value(),
        json!([{"n":1,"tag":{}}])
    );
}

#[test]
fn promoted_member_alias_search_is_local_to_each_parent() {
    use inspect::ColumnEvent::Domain;

    let first = member_writer("item.n * 2", "item.answer");
    let mut second = member_writer("item.n + 1", "item.next");
    second.action.map.as_mut().unwrap().path = "cart.other".into();
    second.observation = Observation::Project(Site(1), vec!["item.n".into()].into());
    let program = Program::link(vec![body(vec![first, second])]);
    for (rows, alias) in [(8, false), (128, false), (1024, false), (129, true)] {
        let mut items = Vec::new();
        let mut others = Vec::new();
        for row in 0..rows {
            let item = Variable::from(json!({"n":1,"tag":null}));
            let other = Variable::from(json!({"n":2}));
            if alias && row + 1 == rows {
                item.dot_insert("tag", other.clone());
            } else if alias && row == 0 {
                // Equal fields, independent receiver.
                item.dot_insert("tag", Variable::from(json!({"n":2})));
            }
            items.push(Variable::from_array(vec![item]));
            others.push(Variable::from_array(vec![other]));
        }
        let columns = Columns::new(rows)
            .column("cart.items", Column::new(Values::Any(&items)))
            .column("cart.other", Column::new(Values::Any(&others)));
        for trace in [false, true] {
            layout::record();
            inspect::record_columns();
            let run = program.run_sync(
                Id::ROOT,
                Data::input(&columns),
                &EvaluationContext::default(),
                Options {
                    trace,
                    enhanced: trace,
                    ..Default::default()
                },
            );
            let log = inspect::columns();
            let work = |op: &str| {
                log.iter()
                    .map(|event| match event {
                        Domain(name, n) if *name == op => *n,
                        _ => 0,
                    })
                    .sum::<usize>()
            };
            let promoted: usize = layout::counts()
                .into_iter()
                .filter_map(|(op, n)| (op == "list promoted fields").then_some(n))
                .sum();
            assert!(run.failures.iter().all(Option::is_none));
            assert_eq!(promoted, 3 * rows - usize::from(alias));
            assert_eq!(work("member field positions resolved"), 3, "{log:?}");
            assert_eq!(work("private receiver"), usize::from(alias));
            if !alias {
                // Includes boundary admission and, if needed, a single
                // whole-column check of the packed tag. Never one per parent.
                assert!(work("identity dynamic cells inspected") <= rows + 2);
                assert!((rows..=4 * rows).contains(&work("identity row cells inspected")));
                assert_eq!(work("record item objects"), 0);
            }
            for row in [0, rows - 1] {
                let hidden = alias && row + 1 == rows;
                let result = run.data.materialize_row(row);
                let out = result.to_value();
                let original = if alias { json!({"n":2}) } else { Value::Null };
                let tag = if hidden {
                    json!({"n":2,"next":3})
                } else {
                    original.clone()
                };
                assert_eq!(out["cart"]["items"], json!([{"n":1,"tag":tag,"answer":2}]));
                assert_eq!(out["cart"]["other"], json!([{"n":2,"next":3}]));
                if alias {
                    let first =
                        |path| result.dot(path).unwrap().as_array().unwrap().borrow()[0].clone();
                    let through_tag = first("cart.items").dot("tag").unwrap().as_object().unwrap();
                    let other = first("cart.other").as_object().unwrap();
                    assert_eq!(Rc::ptr_eq(&through_tag, &other), hidden);
                }
                assert_eq!(items[row].to_value(), json!([{"n":1,"tag":original}]));
                assert_eq!(others[row].to_value(), json!([{"n":2}]));
                if trace {
                    let events = &run.events[row];
                    assert_eq!(events.len(), 2);
                    for (i, event) in events.iter().enumerate() {
                        assert_eq!(event.site, Site(i));
                        assert_eq!(event.facts.len(), 1);
                        assert_eq!(event.facts[0].ordinal, Some(0));
                        assert_eq!(event.facts[0].operands[0].1.to_value(), i + 1);
                    }
                }
            }
        }
    }
}

#[test]
fn demanded_member_writes_reach_open_items_and_pack_unrelated_lists() {
    use inspect::ColumnEvent::Domain;

    let mut choice = member_writer("item.n", "item.answer");
    choice.action.op = Op::Choose(Choice {
        tests: vec![
            Test::Expr(LaneProgram::standard("item.n > 2").unwrap().into()),
            Test::Always,
        ],
        first: true,
        suppress: false,
        values: vec![
            Some(LaneProgram::standard("item.doubled + 1").unwrap().into()),
            Some(LaneProgram::standard("0").unwrap().into()),
        ],
        invalid_values: vec![],
        output: Some("item.answer".into()),
    });
    choice.shared.push("cart.items".into());
    choice.action.needs.push(Need {
        any: vec![Condition::Hit(0)],
        targets: vec![Id(1), Id(2)],
    });
    let mut other = member_writer("item.n + 1", "item.next");
    other.action.map.as_mut().unwrap().path = "cart.other".into();
    let p = Program::link(vec![
        body(vec![choice]),
        body(vec![member_writer("item.n * 2", "item.doubled")]),
        body(vec![other]),
    ]);
    let items = [
        Variable::from(json!([{"n":1}])),
        Variable::from(json!([{"n":3},{"n":2}])),
    ];
    let others = [Variable::Null, Variable::from(json!([{"n":8}]))];
    let columns = Columns::new(2)
        .column("cart.items", Column::new(Values::Any(&items)))
        .column("cart.other", Column::new(Values::Any(&others)));
    for trace in [false, true] {
        inspect::record_columns();
        let run = p.run_sync(
            Id::ROOT,
            Data::input(&columns),
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced: trace,
                ..Options::default()
            },
        );
        let log = inspect::columns();
        assert!(run.failures.iter().all(Option::is_none));
        assert_eq!(
            run.data.materialize_row(0).to_value()["cart"]["items"],
            json!([{"n":1,"answer":0}])
        );
        let out = run.data.materialize_row(1).to_value();
        assert_eq!(
            out["cart"]["items"],
            json!([{"n":3,"doubled":6,"answer":7},{"n":2,"doubled":4,"answer":0}])
        );
        assert_eq!(out["cart"]["other"], json!([{"n":8,"next":9}]));
        assert!(log.contains(&Domain("list field issue", 1)), "{log:?}");
        assert_eq!(items[1].to_value(), json!([{"n":3},{"n":2}]));
    }
}

#[test]
fn selected_member_writes_separate_hidden_aliases_and_repeated_items() {
    use inspect::ColumnEvent::*;
    let mut step = member_writer("item.n + 1", "item.n");
    step.action.gate = Some("active".into());
    let p = Program::link(vec![
        body(vec![Step::new(Slot(0), Slot(0), Op::Demand(vec![Id(1)]))]),
        body(vec![step.clone(), step]),
    ]);
    let cold = Variable::from(json!({"other":[{"x":9}]}));
    let item = Variable::from(json!({"n":4}));
    item.dot_insert("cold", cold.clone());
    let other = Variable::from(json!({"n":7}));
    other.dot_insert("cold", cold.clone());
    let independent = Variable::from_array(vec![item.clone(), other]);
    let repeated = Variable::from_array(vec![item.clone(), item.clone()]);
    let hidden = Variable::from_array(vec![item.clone()]);
    let lists = [
        independent.clone(),
        repeated.clone(),
        repeated,
        hidden.clone(),
        independent,
    ];
    let pool = [
        Variable::Null,
        Variable::Null,
        Variable::Null,
        hidden,
        Variable::Null,
    ];
    let gates = [true, false, true, true, true].map(|live| {
        if live {
            Variable::Bool(true)
        } else {
            Variable::Null
        }
    });
    let columns = Columns::new(5)
        .column("cart.items", Column::new(Values::Any(&lists)))
        .column("active", Column::new(Values::Any(&gates)))
        .column("hidden", Column::new(Values::Any(&pool)));
    for trace in [false, true] {
        inspect::record_columns();
        let run = p.run_sync(
            Id::ROOT,
            Data::input(&columns),
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced: trace,
                ..Options::default()
            },
        );
        let log = inspect::columns();
        assert!(run.failures.iter().all(Option::is_none));
        assert!(log.contains(&Domain("list field issue", 4)), "{log:?}");
        assert!(
            log.contains(&Domain("independent member rows", 4)),
            "{log:?}"
        );
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("private receiver", 1))
                .count(),
            2,
            "{log:?}"
        );
        assert!(log.iter().any(|e| matches!(e, WriterInput { keys, .. }
            if keys.iter().all(|k| k.as_ref() != "hidden"))));
        for (row, expected) in [6, 4, 8, 6, 6].into_iter().enumerate() {
            let out = run.data.materialize_row(row).to_value();
            assert_eq!(out["cart"]["items"][0]["n"], expected);
            assert_eq!(out["cart"]["items"][0]["cold"], cold.to_value());
        }
        assert_eq!(run.data.materialize_row(3).to_value()["hidden"][0]["n"], 6);
        assert_eq!(item.to_value()["n"], 4);
    }
}

#[test]
fn prior_alias_reads_see_ordered_member_commits_including_native_any_children() {
    use zen_expression::lane::Dictionary;
    let mut alias = compute(Slot(0), Slot(0), "cart.items[0]", "first");
    alias.action.publish.mode = Write::Assign;
    let p = Program::link(vec![body(vec![
        alias,
        member_writer("first.n + 1", "item.n"),
    ])]);
    let items: [Variable; 2] = [json!({"n":3}).into(), json!({"n":8}).into()];
    let columns = Columns::new(1).column(
        "cart.items",
        Column::new(Values::List {
            offsets: &[0, 2],
            child: Dictionary::Any(&items),
        }),
    );
    for trace in [false, true] {
        let run = p.run_sync(
            Id::ROOT,
            Data::input(&columns),
            &EvaluationContext::default(),
            Options {
                trace,
                ..Options::default()
            },
        );
        assert!(run.failures[0].is_none());
        let out = run.data.materialize_row(0).to_value();
        assert_eq!(out["cart"]["items"], json!([{"n":4},{"n":5}]));
        assert_eq!(out["first"]["n"], 4);
        assert_eq!(items[0].to_value()["n"], 3);
    }
}

#[test]
fn projected_nested_values_remain_live_across_direct_and_descendant_writes() {
    for expression in ["cart.items[0].addr", "cart.items[len(cart.items) - 1].addr"] {
        let mut selected = compute(Slot(0), Slot(0), expression, "copy");
        selected.action.publish.mode = Write::Assign;
        let p = Program::link(vec![body(vec![
            selected,
            member_writer("item.n * 2", "item.total"),
            member_writer("item.n + 1", "item.addr.n"),
        ])]);
        assert!(p.functions[0].code.iter().all(|op| op.fusion.is_none()));
        let lists: [Variable; 1] = [json!([{"n":3,"addr":{"n":1}}]).into()];
        let columns = Columns::new(1).column("cart.items", Column::new(Values::Any(&lists)));
        for trace in [false, true] {
            let run = p.run_sync(
                Id::ROOT,
                Data::input(&columns),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Options::default()
                },
            );
            assert!(run.failures[0].is_none());
            let out = run.data.materialize_row(0).to_value();
            assert_eq!(out["copy"]["n"], 4);
            assert_eq!(
                out["cart"]["items"][0],
                json!({"n":3,"total":6,"addr":{"n":4}})
            );
            assert_eq!(lists[0].to_value()[0]["addr"]["n"], 1);
        }
    }
}

#[test]
fn named_maps_evaluate_null_items_without_creating_receivers() {
    let program = |expr: &str| {
        let mut op = compute(Slot(0), Slot(0), expr, "item.rate");
        op.action.publish.mode = Write::Assign;
        op.action.map = Some(Map {
            path: "cart.items".into(),
            name: Some("item".into()),
            owner: Some(("cart".into(), "cart".into())),
            singleton: true,
        });
        Program::link(vec![body(vec![op])])
    };
    let row = json!({"cart":{"items":[null,{"n":3},null,{"n":4}]}});
    let safe = program("item == null ? 0 : 12 / item.n");
    let r = run(&safe, vec![row.clone()], true);
    assert!(r.failures[0].is_none());
    assert_eq!(
        r.data.materialize_row(0).to_value(),
        json!({"cart":{"items":[null,{"n":3,"rate":4},null,{"n":4,"rate":3}]}})
    );
    assert_eq!(
        r.events[0][0]
            .facts
            .iter()
            .map(|f| f.ordinal)
            .collect::<Vec<_>>(),
        vec![Some(0), Some(1), Some(2), Some(3)]
    );
    let strict = program("12 / item.n");
    for trace in [false, true] {
        let r = run(
            &strict,
            vec![row.clone(), json!({"cart":{"items":null}})],
            trace,
        );
        assert!(r.failures[0].is_some());
        assert!(r.failures[1].is_none());
        assert_eq!(
            r.data.materialize_row(1).to_value(),
            json!({"cart":{"items":null}})
        );
    }
}

#[test]
fn an_invalid_later_assertion_does_not_replace_an_earlier_fault() {
    let checks = Assertion {
        tests: vec![
            Ok(LaneProgram::standard("10 / n > 1").unwrap().into()),
            Err("invalid condition".into()),
        ],
        reduce: vec![Reduce::Input(0), Reduce::Input(1), Reduce::All],
        output: "ok".into(),
    };
    let p = Program::link(vec![body(vec![Step::new(
        Slot(0),
        Slot(1),
        Op::Assert(checks),
    )])]);
    let r = run(&p, vec![json!({"n":0}), json!({"n":5})], false);
    assert_eq!(r.failures[0].as_ref().unwrap().stage, 0);
    assert_eq!(r.failures[1].as_ref().unwrap().stage, 1);
}

#[test]
fn shredding_keeps_repeated_object_identity_inside_one_request() {
    let row = Variable::from(json!({"original":{"price":3}}));
    row.dot_insert("alias", row.dot("original").unwrap());
    let inputs = vec![row.clone(), row.clone()];
    let mut write = compute(Slot(0), Slot(0), "price ?? 7", "alias.price");
    write.action.publish.mode = Write::Assign;
    let program = Program::link(vec![body(vec![
        write,
        compute(Slot(0), Slot(1), "original.price", "observed"),
    ])]);
    for rows in [&inputs[..1], &inputs[..]] {
        let boundary = crate::compiled::input::policy(rows);
        let columns = boundary.columns();
        let r = program.run_sync(
            Id::ROOT,
            Data::input(&columns),
            &EvaluationContext::default(),
            Options::default(),
        );
        assert_eq!(r.data.materialize_row(0).to_value(), json!({"observed":7}));
        assert_eq!(row.to_value()["original"]["price"], 3);
    }
}

#[test]
fn a_literal_projection_promotes_missing_fields_only_in_the_constructed_item() {
    let mut call = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    call.observation = Observation::Transition(Site(0));
    call.action.select = Some(Selector::List {
        path: "items".into(),
        empty: true,
        fields: vec![("x".into(), "missing".into())],
        program: LaneProgram::standard("map(items ?? [], {x: #.missing})")
            .unwrap()
            .into(),
    });
    call.action.map = Some(Map::default());
    call.action.publish.path = Some("out".into());
    let mut identity = Step::new(Slot(0), Slot(1), Op::Copy);
    identity.observation = Observation::Transition(Site(1));
    let p = Program::link(vec![body(vec![call]), body(vec![identity])]);
    for trace in [false, true] {
        let r = run(
            &p,
            vec![json!({"items":[{},{"missing":null},{"missing":1},{}]})],
            trace,
        );
        assert!(r.failures[0].is_none());
        let expected = json!([{"x":null},{"x":null},{"x":1},{"x":null}]);
        assert_eq!(
            r.data.materialize_row(0).to_value(),
            json!({"out":expected})
        );
        if trace {
            let e = &r.events[0][0];
            assert_eq!(e.input.to_value()["items"][0], json!({}));
            for (i, f) in e.facts.iter().enumerate() {
                assert_eq!(f.children[0].input.to_value(), expected[i]);
            }
        }
    }
}

#[test]
fn one_irregular_selector_allocates_one_scope_slot() {
    use inspect::ColumnEvent::Domain;

    let mut step = Step::new(Slot::INPUT, Slot(1), Op::Copy);
    step.action.select = Some(Selector::Path(LaneProgram::standard("x").unwrap().into()));
    let program = Program::link(vec![body(vec![step])]);
    let mut rows = vec![json!({"x": 3}); 1024];
    rows[1019] = json!([]);
    for trace in [false, true] {
        inspect::record_columns();
        let result = run(&program, rows.clone(), trace);
        let log = inspect::columns();
        let slots: Vec<_> = log
            .iter()
            .filter_map(|event| match event {
                Domain("scope slots", n) => Some(*n),
                _ => None,
            })
            .collect();
        assert_eq!(slots, [1], "{log:?}");
        assert_eq!(result.failures.count(), 1);
        assert!(result.failures[1019].is_some());
        assert_eq!(result.data.materialize_row(1023).to_value(), json!(3));
    }
}

#[test]
fn compact_lane_operands_keep_caller_order_validity_and_draw_streams() {
    use crate::compiled::leaf::{Array, Leaf, Store};
    use inspect::ColumnEvent::Domain;
    use zen_expression::context::Pinned;
    use zen_expression::lane::LaneRunner;

    let expr = Expression::from(
        LaneProgram::standard("x == null ? 1 + {} : x + (y ?? 50) + rand(100)").unwrap(),
    );
    let site = expr
        .lane()
        .program()
        .steps
        .iter()
        .find_map(|step| match &step.op {
            zen_expression::lane::Op::Call { draw, .. } => Some(*draw),
            _ => None,
        })
        .unwrap();
    let fresh = || {
        EvaluationContext::batch(Pinned {
            seed: Some(316),
            ..Default::default()
        })
        .rows(&[12, 7, 4])
        .items(&[(2, 0), (2, 1), (0, 0), (0, 1), (1, 0), (0, 2)])
        .nested(5)
        .located(9)
    };
    let selected: Rc<[usize]> = Rc::from([1, 3, 5]);
    for trace in [false, true] {
        let x = Leaf::typed(Array::parts(
            Store::Scaled {
                mant: vec![10, 99, 20],
                scale: vec![0; 3],
            },
            Some(vec![0b101]),
            3,
        ));
        let scattered = Leaf::scattered(x, selected.clone(), 6);
        let y = Leaf::input(
            Column::with_validity(Values::I64(&[1, 2, 3, 4, 5, 6]), &[0b0011111], 1),
            6,
        );
        let data = Data::from_fields(6, vec![("x".into(), scattered.clone()), ("y".into(), y)]);
        let context = fresh();
        let reference = fresh();
        let mut runner = LaneRunner::new().with_graph_inputs(true, trace);
        let mut failures = Faults::empty(6);
        let mut kernel = Kernel::new(&context, &mut runner, &mut failures, trace, trace);
        inspect::record_columns();
        // Equal ordinals supplied by a separate predicate buffer.
        let out = kernel.eval(&expr, &data, Some(&[1, 3, 5]), 14, false);
        let log = inspect::columns();
        assert!(log.contains(&Domain("compact operand rows", 3)), "{log:?}");
        assert!(!log.iter().any(|e| matches!(e, Domain("full scatter", _))));
        assert!(scattered.native_storage().is_none());
        for (local, row, base) in [(0, 1, 12), (2, 5, 70)] {
            let expected = reference.random_int(row, site, 100).unwrap() + base;
            assert_eq!(out[0].materialize(local).to_value(), json!(expected));
        }
        kernel.eval(&expr, &data, Some(&selected), 15, false);
        assert_eq!(failures.count(), 1);
        assert_eq!(failures[3].as_ref().unwrap().stage, 14);
        for row in 0..6 {
            if row == 1 || row == 5 {
                reference.random_int(row, site, 100).unwrap();
            }
            assert_eq!(context.next_u64(row, site), reference.next_u64(row, site));
        }
    }
}

#[test]
fn masked_compact_cells_keep_the_alias_of_a_deferred_member() {
    use crate::compiled::leaf::Leaf;
    use inspect::ColumnEvent::{Domain, Issue};

    let mut pair = compute(
        Slot(1),
        Slot(2),
        "peer.item == null ? 1 + {} : [held, peer.item]",
        "pair",
    );
    pair.action.src = Source::Join(vec![route(Slot(1), 0)]);
    let mut skip = compute(Slot(1), Slot(3), "0", "pair");
    skip.action.src = Source::Join(vec![route(Slot(1), 1)]);
    let program = Program::link(vec![body(vec![
        split(Slot(0), Slot(1), true, &["active", ""]),
        pair,
        skip,
        joined(vec![Slot(2).into(), Slot(3).into()], Slot(4)),
    ])]);
    for trace in [false, true] {
        let originals: Vec<Variable> = (0..6).map(|row| json!({"row":row}).into()).collect();
        let selected: Rc<[usize]> = Rc::from([1, 3, 5]);
        let cells = Leaf::Any(selected.iter().map(|&row| originals[row].clone()).collect());
        let held = Leaf::scattered(cells, selected, 6);
        // The middle selected caller lacks the member. Other callers
        // reach the same mutable object by two differently indexed paths.
        let peers = Leaf::Any(
            originals
                .iter()
                .enumerate()
                .map(|(row, value)| {
                    let peer = Variable::empty_object();
                    if row != 3 {
                        peer.dot_insert("item", value.clone());
                    }
                    peer
                })
                .collect(),
        );
        let active = Leaf::input(
            Column::new(Values::Bool {
                bits: &[0b101010],
                offset: 0,
            }),
            6,
        );
        let input = Data::from_fields(
            6,
            vec![
                ("held".into(), held.clone()),
                ("peer".into(), peers),
                ("active".into(), active),
            ],
        );
        inspect::record_columns();
        let run = program.run_sync(
            Id::ROOT,
            input,
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced: trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(
            log.iter()
                .any(|e| matches!(e, Issue { reads, rows: 3, .. } if reads.len() == 2)),
            "{log:?}"
        );
        assert!(log.contains(&Domain("compact operand rows", 3)), "{log:?}");
        assert!(log.contains(&Domain("register member rows", 3)), "{log:?}");
        assert!(held.native_storage().is_none());
        assert_eq!(run.failures.count(), 1);
        assert_eq!(run.failures[3].as_ref().unwrap().site, Some(Site(2)));
        let output = run.data.materialize_field("pair");
        for row in [0, 2, 4] {
            assert_eq!(output.materialize(row).to_value(), 0);
        }
        for row in [1, 5] {
            let pair = output.materialize(row).as_array().unwrap();
            let pair = pair.borrow();
            assert_eq!(pair.len(), 2);
            for value in pair.iter() {
                assert!(Rc::ptr_eq(
                    &value.as_object().unwrap(),
                    &originals[row].as_object().unwrap()
                ));
            }
            pair[0].dot_insert("seen", json!(row).into());
            assert_eq!(pair[1].dot("seen").unwrap().to_value(), row);
        }
        assert!(originals[3].dot("seen").is_none());
        if trace {
            let failed = run.events[3].last().unwrap();
            assert!(failed.failed);
            assert_eq!(failed.site, Site(2));
        }
    }
}

#[test]
fn compact_operands_reject_changed_masks_repeats_and_short_siblings() {
    use crate::compiled::leaf::{Array, Leaf, OrderedRows, Store};
    use inspect::ColumnEvent::Domain;
    use zen_expression::lane::{Decimal128, LaneRunner};

    assert!(OrderedRows::checked(Rc::from([1, 1]), 5).is_none());
    assert!(OrderedRows::checked(Rc::from([3, 1]), 5).is_none());
    assert!(OrderedRows::checked(Rc::from([1, 5]), 5).is_none());
    let selected = OrderedRows::checked(Rc::from([1, 3]), 5).unwrap();
    let decimals = Decimal128::new(&[3], 0);
    let x = selected.scatter(Leaf::Any(Rc::from([json!(4).into(), json!(7).into()])));
    let expr = Expression::from(LaneProgram::standard("x ?? 12").unwrap());
    let ctx = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    let mut failures = Faults::empty(5);
    let mut kernel = Kernel::new(&ctx, &mut runner, &mut failures, false, false);
    let input = Data::one("x".into(), x.clone());
    for (at, expected, count) in [
        ([0, 3], [12, 7], 0),
        ([3, 1], [7, 4], 0),
        ([3, 3], [7, 7], 0),
        ([1, 3], [4, 7], 1),
    ] {
        inspect::record_columns();
        let out = kernel.eval(&expr, &input, Some(&at), 0, false);
        let log = inspect::columns();
        assert_eq!(
            log.iter()
                .filter(|e| matches!(e, Domain("compact operand rows", _)))
                .count(),
            count,
            "{log:?}"
        );
        for (i, value) in expected.into_iter().enumerate() {
            assert_eq!(out[0].materialize(i).to_value(), value);
        }
    }
    let masked = Data::one("x".into(), Leaf::masked(x.clone(), &Rc::from([2])));
    let out = kernel.eval(&expr, &masked, Some(&[1, 3]), 0, false);
    assert_eq!(out[0].materialize(1).to_value(), 12);
    let expr = Expression::from(LaneProgram::standard("x + (y ?? 2)").unwrap());
    for (positions, expected, reads) in [([1, 3], [8, 16], 2), ([0, 1], [13, 9], 0)] {
        let other = Leaf::scattered(
            Leaf::Any(Rc::from([json!(4).into(), json!(9).into()])),
            Rc::from(positions),
            5,
        );
        let data = Data::from_fields(5, vec![("x".into(), x.clone()), ("y".into(), other)]);
        inspect::record_columns();
        let out = kernel.eval(&expr, &data, Some(&[1, 3]), 0, false);
        let log = inspect::columns();
        assert_eq!(
            log.iter()
                .filter(|e| matches!(e, Domain("compact operand rows", 2)))
                .count(),
            reads,
            "{log:?}"
        );
        for (i, value) in expected.into_iter().enumerate() {
            assert_eq!(out[0].materialize(i).to_value(), value);
        }
    }
    for short in [
        Leaf::Any(Rc::from([json!(3).into()])),
        Leaf::typed(Array::parts(Store::Any(vec![json!(3).into()]), None, 5)),
        Leaf::input(Column::new(Values::I64(&[3])), 5),
        Leaf::input(Column::new(Values::Decimal128(&decimals)), 5),
        Leaf::input(
            Column::new(Values::Scaled {
                mant: &[3; 5],
                scale: &[0],
            }),
            5,
        ),
    ] {
        let data = Data::from_fields(5, vec![("y".into(), short), ("x".into(), x.clone())]);
        inspect::record_columns();
        let out = kernel.eval(&expr, &data, Some(&[1, 3]), 0, false);
        assert!(!inspect::columns()
            .iter()
            .any(|e| matches!(e, Domain("compact operand rows", _))));
        assert_eq!(out[0].materialize(0).to_value(), 6);
        assert_eq!(out[0].materialize(1).to_value(), 9);
    }
    assert!(!failures.any());
}

#[test]
fn blank_and_supplied_scopes_keep_draw_coordinates_and_dollar_locals() {
    use crate::compiled::leaf::Leaf;
    use scratch::Bound;
    use zen_expression::context::Pinned;
    use zen_expression::lane::{LaneRunner, Op, RecordScopes};

    let code = LaneProgram::compile_many(&[("x", "rand(100)"), ("seen", "$.seed")], true).unwrap();
    let site = code
        .program()
        .steps
        .iter()
        .find_map(|step| match &step.op {
            Op::Call { draw, .. } => Some(*draw),
            _ => None,
        })
        .unwrap();
    let expr = Expression::from(code);
    let fresh = || {
        EvaluationContext::batch(Pinned {
            seed: Some(730),
            ..Default::default()
        })
    };
    let picked = [2, 0, 2, 1];
    for trace in [false, true] {
        let context = fresh();
        let reference = fresh();
        let mut runner = LaneRunner::new().with_graph_inputs(true, trace);
        let mut failures = Faults::empty(3);
        let mut kernel = Kernel::new(&context, &mut runner, &mut failures, trace, trace);
        for (scopes, expected) in [
            (Bound::blank(3, None), &[0, 1, 2][..]),
            (Bound::blank(3, Some(&picked)), &picked[..]),
            (Bound::gathered(&picked), &picked[..]),
        ] {
            assert!(matches!(scopes.records(), RecordScopes::Blank(n) if n == scopes.len()));
            let out = kernel
                .evaluate(&expr, kernel::Inputs::Rows, &scopes, 0, &Capture::Commit)
                .columns();
            for (i, &row) in expected.iter().enumerate() {
                let draw = reference.random_int(row, site, 100).unwrap();
                assert_eq!(out[0].materialize(i).to_value(), json!(draw));
                assert_eq!(out[1].materialize(i).to_value(), json!(null));
            }
        }
        let locals = Leaf::Any((0..3).map(|i| json!({"seed":i}).into()).collect());
        let data = Data::whole((0..3).map(|_| Variable::empty_object()).collect())
            .local("$".into(), locals);
        let out = kernel
            .bind_eval(&expr, &data, Some(&picked), 0, &Capture::Commit, true)
            .columns();
        for (i, row) in picked.into_iter().enumerate() {
            let draw = reference.random_int(row, site, 100).unwrap();
            assert_eq!(out[0].materialize(i).to_value(), json!(draw));
            assert_eq!(out[1].materialize(i).to_value(), json!(row));
        }
        assert_eq!(failures.count(), 0);
    }
}

#[test]
fn compact_scopes_keep_repeated_faults_and_draws_in_the_parent_domain() {
    use inspect::ColumnEvent::Domain;
    use zen_expression::context::Pinned;
    use zen_expression::lane::LaneRunner;

    let expr = Expression::from(LaneProgram::standard("x == 0 ? 1 + {} : rand(100)").unwrap());
    let site = expr
        .lane()
        .program()
        .steps
        .iter()
        .find_map(|step| match &step.op {
            zen_expression::lane::Op::Call { draw, .. } => Some(*draw),
            _ => None,
        })
        .unwrap();
    let fresh = || {
        EvaluationContext::batch(Pinned {
            seed: Some(730),
            ..Default::default()
        })
        .rows(&[9, 1, 6])
        .items(&[(2, 1), (0, 0), (2, 2), (1, 0), (0, 1), (2, 3)])
        .nested(7)
        .located(4)
    };
    let data = Data::whole((0..6).map(|i| json!({"x": i % 3}).into()).collect());
    for trace in [false, true] {
        let context = fresh();
        let reference = fresh();
        let mut runner = LaneRunner::new().with_graph_inputs(true, trace);
        let mut failures = Faults::empty(6);
        let mut kernel = Kernel::new(&context, &mut runner, &mut failures, trace, trace);
        inspect::record_columns();
        for rows in [&[5, 3, 5, 2, 3][..], &[4], &[]] {
            let result = kernel
                .bind_eval(&expr, &data, Some(rows), 17, &Capture::Commit, true)
                .columns();
            assert_eq!(result[0].len(), rows.len());
            for (i, &row) in rows.iter().enumerate() {
                if row != 3 {
                    let value = reference.random_int(row, site, 100).unwrap();
                    assert_eq!(result[0].materialize(i).to_value(), json!(value));
                }
            }
        }
        // A suppressed probe cannot commit a fresh fault. A later failed
        // evaluation of the same receiver cannot replace the first fault.
        kernel.bind_eval(&expr, &data, Some(&[0]), 21, &Capture::Ignore, true);
        kernel.bind_eval(&expr, &data, Some(&[3]), 23, &Capture::Commit, true);
        let slots: Vec<_> = inspect::columns()
            .into_iter()
            .filter_map(|event| match event {
                Domain("scope slots", n) => Some(n),
                _ => None,
            })
            .collect();
        assert_eq!(slots, [3, 1, 1, 1]);
        assert_eq!(failures.count(), 1);
        assert_eq!(failures[3].as_ref().unwrap().stage, 17);
        for row in 0..6 {
            assert_eq!(context.next_u64(row, site), reference.next_u64(row, site));
        }
    }
}

#[test]
fn root_operands_rebind_columns_and_keep_opaque_selections_in_caller_coordinates() {
    use inspect::ColumnEvent::Domain;
    use zen_expression::lane::LaneRunner;

    let expression = Expression::from(
        LaneProgram::compile_many(
            &[
                ("first", "$root.user.x ?? -1"),
                ("last", "$root.tag"),
                ("year", "year(date($root.day))"),
                ("again", "$.first == 7 ? $.last : $.first"),
            ],
            true,
        )
        .unwrap(),
    );
    assert!(expression.record_roots());
    assert_eq!(
        expression.reads().collect::<Vec<_>>(),
        ["user.x", "tag", "day"]
    );
    let day = Column::new(Values::Strs(&["2022-03-04", "2023-04-05"]));
    let tag = Column::new(Values::Strs(&["left", "right"]));
    let n = Column::new(Values::I64(&[7, 8]));
    let text = Column::new(Values::Strs(&["a", "b"]));
    let original = Columns::new(2)
        .column("tag", tag)
        .column("user.x", n)
        .column("day", day);
    let reordered = Columns::new(2)
        .column("day", day)
        .column("user.x", text)
        .column("tag", tag);
    let changed = Columns::new(2)
        .column("tag", tag)
        .column("user.x", text)
        .column("day", day);
    let missing = Columns::new(2).column("day", day).column("tag", tag);
    for trace in [false, true] {
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new().with_graph_inputs(true, trace);
        let mut faults = Faults::empty(2);
        let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, trace);
        for (base, expected) in [
            (&original, json!([7, 8])),
            (&reordered, json!(["a", "b"])),
            (&changed, json!(["a", "b"])),
            (&missing, json!([-1, -1])),
            (&original, json!([7, 8])),
        ] {
            let mut data = Data::input(base);
            for i in 0..64 {
                data.fields.push((
                    format!("extra{i}").into(),
                    crate::compiled::leaf::Leaf::nulls(2),
                ));
            }
            inspect::record_columns();
            let result = kernel.eval(&expression, &data, None, 0, false);
            let work = inspect::columns();
            assert!(work.contains(&Domain("root operand fields", 3)), "{work:?}");
            assert!(!work
                .iter()
                .any(|e| matches!(e, Domain("record row materialized" | "scope slots", _))));
            for row in 0..2 {
                assert_eq!(result[0].materialize(row).to_value(), expected[row]);
                assert_eq!(
                    result[1].materialize(row).to_value(),
                    ["left", "right"][row]
                );
                assert_eq!(result[2].materialize(row).to_value(), 2022 + row);
                let again = if expected[row] == 7 {
                    json!("left")
                } else {
                    expected[row].clone()
                };
                assert_eq!(result[3].materialize(row).to_value(), again);
            }
        }
        assert!(!faults.any());
    }

    let draw =
        Expression::from(LaneProgram::standard("$root.o.x == 0 ? 1 + {} : rand(100)").unwrap());
    let site = draw
        .lane()
        .program()
        .steps
        .iter()
        .find_map(|step| match &step.op {
            zen_expression::lane::Op::Call { draw, .. } => Some(*draw),
            _ => None,
        })
        .unwrap();
    let fresh = || {
        EvaluationContext::batch(zen_expression::context::Pinned {
            seed: Some(423),
            ..Default::default()
        })
        .rows(&[3, 6, 1, 4, 7, 2])
    };
    let (context, expected) = (fresh(), fresh());
    let data = Data::whole((0..6).map(|i| json!({"o":{"x":i % 3}}).into()).collect());
    let mut runner = LaneRunner::new();
    let mut faults = Faults::empty(data.rows);
    let mut kernel = Kernel::new(&context, &mut runner, &mut faults, false, false);
    let rows = [5, 3, 5, 2, 3];
    inspect::record_columns();
    let output = kernel.eval(&draw, &data, Some(&rows), 12, false);
    let work = inspect::columns();
    assert!(work.contains(&Domain("root gathered rows", 5)), "{work:?}");
    assert!(!work.iter().any(|e| matches!(e, Domain("scope slots", _))));
    assert_eq!(faults.count(), 1);
    assert_eq!(faults[3].as_ref().unwrap().stage, 12);
    for (index, row) in rows.into_iter().enumerate() {
        if row != 3 {
            assert_eq!(
                output[0].materialize(index).to_value(),
                json!(expected.random_int(row, site, 100).unwrap())
            );
        }
    }
    for row in 0..6 {
        assert_eq!(context.next_u64(row, site), expected.next_u64(row, site));
    }
}

#[test]
fn root_chains_stop_failed_rows_before_later_draws_on_mixed_selections() {
    use inspect::ColumnEvent::Domain;
    use zen_expression::context::Pinned;
    use zen_expression::lane::{LaneRunner, Op as Lane};

    let expr = Expression::from(
        LaneProgram::compile_writes(
            &[
                ("v", "$root.v ?? -1"),
                ("checked", "$.v == 0 ? 1 + {} : $.v"),
                ("draw", "$.checked > 0 ? rand(100) : 0"),
            ],
            &[],
        )
        .unwrap(),
    );
    assert!(expr.record_roots());
    let site = expr
        .lane()
        .program()
        .steps
        .iter()
        .find_map(|step| match &step.op {
            Lane::Call { draw, .. } => Some(*draw),
            _ => None,
        })
        .unwrap();
    let data = Data::whole(vec![
        json!({"v":2}).into(),
        json!({"v":0}).into(),
        json!(42).into(),
        json!({"v":5}).into(),
        Variable::Null,
    ]);
    let fresh = || {
        EvaluationContext::batch(Pinned {
            seed: Some(708),
            ..Default::default()
        })
    };
    let selection = [3, 1, 2, 3, 4];
    for trace in [false, true] {
        let (ctx, reference) = (fresh(), fresh());
        let mut runner = LaneRunner::new().with_graph_inputs(true, trace);
        let mut faults = Faults::empty(data.rows);
        let mut kernel = Kernel::new(&ctx, &mut runner, &mut faults, trace, trace);
        inspect::record_columns();
        let output = kernel.eval(&expr, &data, Some(&selection), 23, false);
        let log = inspect::columns();
        // Objects and a null receiver support the field binding. Only
        // the numeric root at row 2 needs a separate scope.
        assert!(log.contains(&Domain("root gathered rows", 4)), "{log:?}");
        assert!(log.contains(&Domain("root column rows", 4)), "{log:?}");
        assert!(log.contains(&Domain("scope slots", 1)), "{log:?}");
        assert_eq!(faults.count(), 1);
        assert_eq!(faults[1].as_ref().unwrap().stage, 24);
        for i in [0, 3] {
            assert_eq!(
                output[2].materialize(i).to_value(),
                json!(reference.random_int(3, site, 100).unwrap())
            );
        }
        for i in [2, 4] {
            assert_eq!(output[0].materialize(i).to_value(), -1);
            assert_eq!(output[2].materialize(i).to_value(), 0);
        }
        for row in 0..data.rows {
            assert_eq!(ctx.next_u64(row, site), reference.next_u64(row, site));
        }
    }
}

#[test]
fn root_prior_links_recheck_shadowed_and_supplied_dollar_layouts() {
    use crate::compiled::leaf::Leaf;
    use inspect::ColumnEvent::Domain;
    use zen_expression::lane::LaneRunner;

    let expr = Expression::from(
        LaneProgram::compile_writes(
            &[
                ("a.b", "$root.x"),
                ("seen", "$.a.b"),
                ("chosen", "$.prior ?? $.a.b"),
                ("after", "$root.a.b"),
            ],
            &[],
        )
        .unwrap(),
    );
    assert!(expr.record_roots());
    assert_eq!(expr.reference(), expression::ReferenceRead::Scope);
    let rows: Vec<Variable> = (1..=3)
        .map(|x| json!({"x":x, "a":{"b":19}, "$":{"prior":41}}).into())
        .collect();
    let input = Data::whole(rows.clone());
    let supplied = input.local(
        "$".into(),
        Leaf::Any(Rc::from([
            json!({"a":false, "prior":9}).into(),
            json!(false).into(),
            rows[2].clone(),
        ])),
    );
    for trace in [false, true] {
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new().with_graph_inputs(false, trace);
        let mut faults = Faults::empty(3);
        let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, trace);
        for data in [&input, &supplied, &input] {
            inspect::record_columns();
            let actual = kernel.eval(&expr, data, Some(&[2, 0, 1]), 0, false);
            let log = inspect::columns();
            let guarded = std::ptr::eq(data, &supplied);
            for event in [Domain("root scope guard", 3), Domain("scope slots", 3)] {
                assert_eq!(log.contains(&event), guarded, "{log:?}");
            }
            let values = |index: usize| {
                (0..3)
                    .map(|row| actual[index].materialize(row).to_value())
                    .collect::<Vec<_>>()
            };
            assert_eq!(values(0), [json!(3), json!(1), json!(2)]);
            if guarded {
                assert_eq!(values(1), [json!(3), json!(null), json!(2)]);
                assert_eq!(values(2), [json!(3), json!(9), json!(2)]);
                assert_eq!(values(3), [json!(3), json!(19), json!(19)]);
            } else {
                assert_eq!(values(1), values(0));
                assert_eq!(values(2), values(0));
                assert_eq!(values(3), [json!(19), json!(19), json!(19)]);
            }
        }
        assert!(!faults.any());
        assert_eq!(rows[2].to_value()["a"]["b"], 19);
    }
}

#[test]
fn root_member_keeps_scope_overrides_reserved_names_and_lexical_aliases_distinct() {
    use crate::compiled::leaf::Leaf;
    use inspect::ColumnEvent::Domain;
    use zen_expression::lane::LaneRunner;

    let values = vec![
        json!({"x":1, "items":[{"n":1}]}).into(),
        json!({"x":2, "items":[{"n":3}]}).into(),
        json!(42).into(),
        Variable::Null,
    ];
    let overlay = Leaf::masked(
        Leaf::Any(vec![json!(9).into(); 4].into()),
        &Rc::from([0b1101]),
    );
    let mut data = Data::whole(values);
    data.fields.push(("x".into(), overlay));
    let context = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    let mut faults = Faults::empty(4);
    let mut kernel = Kernel::new(&context, &mut runner, &mut faults, false, false);
    let expression = Expression::from(LaneProgram::standard("[$root.x, x]").unwrap());
    inspect::record_columns();
    let result = kernel.eval(&expression, &data, None, 0, false);
    let work = inspect::columns();
    assert!(
        work.iter()
            .any(|e| matches!(e, Domain("root scope guard", _))),
        "{work:?}"
    );
    for (row, expected) in [
        json!([9, 9]),
        json!([2, 2]),
        json!([null, 9]),
        json!([null, 9]),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(result[0].materialize(row).to_value(), expected);
    }
    let closure =
        Expression::from(LaneProgram::standard("map($root.items as x, x.n + $root.x)").unwrap());
    assert!(closure.record_roots());
    let result = kernel.eval(&closure, &data, Some(&[1, 0]), 0, false);
    assert_eq!(result[0].materialize(0).to_value(), json!([5]));
    assert_eq!(result[0].materialize(1).to_value(), json!([10]));
    let data = Data::whole(vec![json!({
        "x": {"y": 6}, "x.y": 12, "$root":{"x":90}, "$nodes":{"input":{"g":7}}, "which":"x.y"
    })
    .into()]);
    for (source, expected) in [
        ("$root.x.y", json!(6)),
        ("$root['x.y']", json!(12)),
        ("$root[which]", json!(12)),
        ("$root['$root'].x", json!(90)),
        ("$root['$nodes'].input.g", json!(7)),
        ("[$root.x.y, len(keys($root))]", json!([6, 5])),
        ("x = 42; [$root.x.y, x]", json!([6, 42])),
    ] {
        let expression = Expression::from(LaneProgram::standard(source).unwrap());
        let result = kernel.eval(&expression, &data, None, 0, false);
        assert_eq!(result[0].materialize(0).to_value(), expected, "{source}");
    }
    assert!(!faults.any());
}

#[test]
fn root_key_queries_keep_the_injected_key_for_selectors_and_bodies() {
    for (source, keep) in [("keys($root)", true), ("$root.v", false)] {
        let mut step = compute(Slot(0), Slot(1), source, "result");
        step.action.select = Some(Selector::Expr(
            LaneProgram::standard(source).unwrap().into(),
        ));
        step.action.history.selector = HistoryRead::Fields(Vec::new());
        step.action.history.body = HistoryRead::Fields(Vec::new());
        step.action.resolve_history();
        assert_eq!(step.action.history.selector.needed(), keep);
        assert_eq!(step.action.history.body.needed(), keep);
    }
}

#[test]
fn selected_root_and_named_operands_share_scope_coordinates() {
    use inspect::ColumnEvent::Domain;
    use zen_expression::lane::LaneRunner;

    let numbers = [4, 2, 5, 8, 3, 9];
    let x = Column::new(Values::I64(&numbers));
    let objects: Vec<Variable> = numbers.iter().map(|n| json!({"n": n}).into()).collect();
    let columns = Columns::new(numbers.len())
        .column("x", x)
        .column("obj", Column::new(Values::Any(&objects)))
        .column("rec.v", x)
        .column("unused", x);
    let data = Data::input(&columns);
    let expression = Expression::from(
        LaneProgram::standard(
            "len(keys($root ?? {})) + x + obj.n + len(keys(rec)) + (missing ?? 1)",
        )
        .unwrap(),
    );
    assert!(expression.materialize() && !expression.mutable());
    let context = EvaluationContext::default();
    let mut runner = LaneRunner::new().with_graph_inputs(true, false);
    let mut failures = Faults::empty(data.rows);
    let mut kernel = Kernel::new(&context, &mut runner, &mut failures, false, false);
    let rows = [5, 1, 5, 4];
    let typed = Expression::from(LaneProgram::standard("x").unwrap());
    inspect::record_columns();
    let values = kernel.eval(&typed, &data, Some(&rows), 0, false);
    assert!(!inspect::columns()
        .iter()
        .any(|e| matches!(e, Domain("scope slots", _))));
    for (i, row) in rows.into_iter().enumerate() {
        assert_eq!(values[0].materialize(i).to_value(), json!(numbers[row]));
    }
    inspect::record_columns();
    let values = kernel.eval(&expression, &data, Some(&rows), 0, false);
    let work = inspect::columns();
    assert!(work.contains(&Domain("scope slots", 3)), "{work:?}");
    assert!(work.contains(&Domain("record aggregate", 3)), "{work:?}");
    for (i, row) in rows.into_iter().enumerate() {
        assert_eq!(
            values[0].materialize(i).to_value(),
            json!(6 + 2 * numbers[row])
        );
    }
    let root = Expression::from(LaneProgram::standard("$root").unwrap());
    let values = kernel.eval(&root, &data, Some(&rows), 0, false);
    let Variable::Object(first) = values[0].materialize(0) else {
        unreachable!()
    };
    let Variable::Object(repeated) = values[0].materialize(2) else {
        unreachable!()
    };
    assert!(Rc::ptr_eq(&first, &repeated));
    assert!(!failures.any());
}

#[test]
fn repeated_predicates_only_classify_selected_rows_once() {
    use inspect::ColumnEvent::Domain;
    let p = Program::link(vec![body(vec![split(
        Slot::INPUT,
        Slot(1),
        false,
        &["x > 0", "x < 10"],
    )])]);
    let data = Data::whole(vec![
        json!({"x": 3}).into(),
        Variable::Null,
        json!([1]).into(),
        json!(42).into(),
    ]);
    let changed = Data::whole(vec![
        Variable::Null,
        json!([]).into(),
        Variable::empty_object(),
        Variable::Null,
    ]);
    let context = EvaluationContext::default();
    let mut runner = zen_expression::lane::LaneRunner::new();
    let mut faults = Faults::empty(4);
    let mut scratch = registers::Scratch::default();
    let mut kernel = Kernel::new(&context, &mut runner, &mut faults, false, false);
    kernel.bind(&p.functions[0].code[0].step, &data, &mut scratch);
    inspect::record_columns();
    for _ in 0..3 {
        let guard = kernel.receivers(&data).unwrap();
        assert!(!guard.irregular(0));
        assert!(guard.irregular(2));
        assert!(!guard.irregular(1));
    }
    let other = kernel.receivers(&changed).unwrap();
    assert!(other.irregular(1));
    assert!(!other.irregular(2));
    kernel.refresh(&data);
    assert!(kernel.receivers(&data).unwrap().irregular(2));
    assert!(kernel.receivers(&data).unwrap().irregular(2));
    kernel.release(&mut scratch);
    let log = inspect::columns();
    let masks: Vec<_> = log
        .iter()
        .filter_map(|event| match event {
            Domain("receiver mask", n) => Some(*n),
            _ => None,
        })
        .collect();
    // Only the second source visits two distinct non-prefix rows.
    assert_eq!(masks, [4]);
    let work: Vec<_> = log
        .into_iter()
        .filter_map(|event| {
            if let Domain("receiver rows classified", n) = event {
                Some(n)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(work, [3, 2, 1]);
}

#[test]
fn lane_decides_when_an_irregular_receiver_faults() {
    let rows = vec![
        json!({"items":[{"x":1}]}),
        json!({"items":[null]}),
        json!({"items":[7]}),
        json!({"items":[[]]}),
        json!({"items":[{"x":9}]}),
    ];
    for (expr, bad) in [("x", true), ("x.foo", false), ("false ? x : 1", false)] {
        let mut step = compute(Slot(0), Slot(1), expr, "v");
        step.action.map = Some(Map {
            path: "items".into(),
            ..Default::default()
        });
        let p = Program::link(vec![body(vec![step])]);
        for trace in [false, true] {
            let r = run(&p, rows.clone(), trace);
            assert_eq!(
                r.failures.iter().map(Option::is_some).collect::<Vec<_>>(),
                [false, false, bad, bad, false],
                "{expr}"
            );
            if bad {
                assert_eq!(r.data.materialize_row(4).to_value(), json!([{"v":9}]));
            }
        }
    }
    for (expr, bad) in [("x", true), ("x.y", false)] {
        let mut step = Step::new(Slot(0), Slot(1), Op::Copy);
        step.action.select = Some(Selector::Path(LaneProgram::standard(expr).unwrap().into()));
        let p = Program::link(vec![body(vec![step])]);
        let r = run(&p, vec![json!([]), json!({"x":2}), json!(7)], false);
        assert_eq!(
            r.failures.iter().map(Option::is_some).collect::<Vec<_>>(),
            [bad, false, bad]
        );
    }
}

#[test]
fn fused_sibling_patches_keep_their_publication_boundaries() {
    let mut a = compute(Slot(0), Slot(1), "seed", "new.a");
    let mut b = compute(Slot(1), Slot(2), "null", "new.b");
    a.action.publish.mode = Write::Patch;
    b.action.publish.mode = Write::Patch;
    let p = Program::link(vec![body(vec![a, b])]);
    assert_eq!(p.functions[0].code[0].stages().len(), 2);
    for sibling in [false, true] {
        let mut cols = Columns::new(1).column("seed", Column::new(Values::I64(&[1])));
        let mut expected = json!({"seed":1,"new":{"a":1}});
        if sibling {
            cols = cols.column("new.c", Column::new(Values::I64(&[8])));
            expected["new"]["c"] = json!(8);
        }
        for trace in [false, true] {
            let r = p.run_sync(
                Id::ROOT,
                Data::input(&cols),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
            );
            assert!(r.failures[0].is_none());
            assert_eq!(r.data.materialize_row(0).to_value(), expected);
        }
    }
}

#[tokio::test]
async fn a_transitive_host_call_stops_at_the_first_failed_item_per_parent() {
    #[derive(Default)]
    struct Counter(Vec<Value>);
    impl Host for Counter {
        fn invoke(&mut self, site: Site, request: External) -> Pending<'_> {
            assert_eq!(site, Site(73));
            let key = request.input.to_value()["id"].clone();
            self.0.push(key.clone());
            Box::pin(async move {
                if key == "a0" {
                    Err(Reason::Message("stopped".into()))
                } else {
                    Ok((request.input, None))
                }
            })
        }
    }
    let mut call = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    call.action.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    let p = Program::link(vec![
        body(vec![call]),
        body(vec![Step::new(Slot(0), Slot(1), Op::Call(Id(2)))]),
        body(vec![Step::new(Slot(0), Slot(4), Op::Host(Site(73)))]),
    ]);
    for trace in [false, true] {
        let mut host = Counter::default();
        let input = Data::whole(vec![
            json!({"items":[{"id":"a0"},{"id":"a1"}]}).into(),
            json!({"items":[{"id":"b0"},{"id":"b1"}]}).into(),
        ]);
        let r = p
            .run(
                Id::ROOT,
                input,
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
                &mut host,
            )
            .await;
        assert!(r.failures[0].is_some() && r.failures[1].is_none());
        assert_eq!(host.0, [json!("a0"), json!("b0"), json!("b1")]);
        assert_eq!(
            r.data.materialize_row(1).to_value(),
            json!([{"id":"b0"},{"id":"b1"}])
        );
    }
}

#[tokio::test]
async fn opaque_writes_reach_siblings_without_modifying_the_native_input() {
    struct Writer;
    impl Host for Writer {
        fn invoke(&mut self, _: Site, request: External) -> Pending<'_> {
            request.input.dot_insert("base.rate", json!(9).into());
            Box::pin(async { Ok((Variable::empty_object(), None)) })
        }
    }
    let p = Program::link(vec![body(vec![
        Step::new(Slot(0), Slot(1), Op::Host(Site(0))),
        compute(Slot(0), Slot(2), "base.rate", "observed"),
    ])]);
    let input = Columns::new(1).column("base.rate", Column::new(Values::I64(&[-1])));
    for trace in [false, true] {
        let r = p
            .run(
                Id::ROOT,
                Data::input(&input),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
                &mut Writer,
            )
            .await;
        assert_eq!(r.data.materialize_row(0).to_value(), json!({"observed":9}));
        assert_eq!(input.row(0).to_value(), json!({"base":{"rate":-1}}));
    }
}

#[test]
fn a_failed_item_prevents_later_draws_on_the_same_parent() {
    use zen_expression::context::Pinned;
    let mut step = compute(Slot(0), Slot(1), "x > 0 ? rand(100) : 0", "result");
    step.action.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    let Op::Compute(c) = &step.action.op else {
        unreachable!()
    };
    let site = c
        .program
        .lane()
        .program()
        .steps
        .iter()
        .find_map(|s| match &s.op {
            zen_expression::lane::Op::Call { draw, .. } => Some(*draw),
            _ => None,
        })
        .expect("draw site");
    let p = Program::link(vec![body(vec![step])]);
    let fresh = || {
        EvaluationContext::new(Pinned {
            seed: Some(1701),
            ..Default::default()
        })
    };
    let reference = fresh().item(1).next_u64(0, site);
    for trace in [false, true] {
        for fail in [false, true] {
            let first = if fail { json!(7) } else { json!({"x":0}) };
            let data = Data::whole(vec![json!({"items":[first,{"x":1}]}).into()]);
            let ctx = fresh();
            let r = p.run_sync(
                Id::ROOT,
                data,
                &ctx,
                Options {
                    trace,
                    ..Default::default()
                },
            );
            assert_eq!(r.failures[0].is_some(), fail);
            assert_eq!(ctx.item(1).next_u64(0, site) == reference, fail);
        }
    }
}

#[test]
fn named_maps_stop_selection_and_commit_effects_per_owner() {
    use super::lookup::{Cell, Mode, Rule};
    use zen_expression::context::Pinned;
    let expr = LaneProgram::standard("item.n == 0 ? 10 / item.n > 0 : rand(100) >= 0").unwrap();
    let site = expr
        .program()
        .steps
        .iter()
        .find_map(|s| match &s.op {
            zen_expression::lane::Op::Call { draw, .. } => Some(*draw),
            _ => None,
        })
        .expect("draw site");
    let value = LaneProgram::standard("1").unwrap();
    let ops = [
        Op::Compute(Compute {
            program: expr.clone().into(),
            outputs: vec!["item.rate".into()],
        }),
        Op::Choose(Choice {
            tests: vec![Test::Expr(expr.clone().into())],
            first: true,
            suppress: false,
            values: vec![Some(value.clone().into())],
            invalid_values: vec![],
            output: Some("item.rate".into()),
        }),
        Op::Lookup(Arc::new(Lookup::new(
            Mode::Ordered,
            vec![None],
            vec![("item.rate".into(), false)],
            vec![Rule {
                tests: vec![Some(Cell::new(expr, 0))],
                values: vec![Some(Cell::new(value, 1))],
            }],
        ))),
    ];
    let fresh = || {
        EvaluationContext::batch(Pinned {
            seed: Some(203),
            ..Default::default()
        })
    };
    for op in ops {
        let mut step = Step::new(Slot(0), Slot(0), op);
        step.action.publish.mode = Write::Assign;
        step.action.map = Some(Map {
            path: "items".into(),
            name: Some("item".into()),
            singleton: true,
            ..Default::default()
        });
        let p = Program::link(vec![body(vec![step])]);
        for trace in [false, true] {
            let ctx = fresh();
            let data = Data::whole(vec![
                json!({"items":[{"n":0},{"n":1}]}).into(),
                json!({"items":[{"n":1},{"n":2}]}).into(),
            ]);
            let r = p.run_sync(
                Id::ROOT,
                data,
                &ctx,
                Options {
                    trace,
                    ..Default::default()
                },
            );
            assert!(r.failures[0].is_some() && r.failures[1].is_none());
            let reference = fresh();
            assert_eq!(ctx.next_u64(0, site), reference.next_u64(0, site));
            for _ in 0..2 {
                reference.next_u64(1, site);
            }
            assert_eq!(ctx.next_u64(1, site), reference.next_u64(1, site));
        }
    }
}

#[test]
fn column_versions_retire_on_the_issuing_instruction() {
    use inspect::ColumnEvent::*;
    // Replace cannot be fused. The first replacement also hides the old
    // input even when a later expression references it by name.
    let p = Program::link(vec![body(vec![
        compute(Slot(0), Slot(1), "x + 1", "v"),
        compute(Slot(1), Slot(2), "v * 2", "v"),
        compute(Slot(2), Slot(3), "v + (x ?? 10)", "answer"),
    ])]);
    let cols = Columns::new(2).column("x", Column::new(Values::I64(&[1, 4])));
    inspect::record_columns();
    let r = p.run_sync(
        Id::ROOT,
        Data::input(&cols),
        &EvaluationContext::default(),
        Options::default(),
    );
    assert!(r.failures.iter().all(Option::is_none));
    let executed = inspect::columns();
    assert_eq!(r.data.materialize_row(1).to_value(), json!({"answer":20}));
    assert_eq!(
        executed,
        vec![
            Domain("borrowed frame arguments", 2),
            Domain("vm frame", 2),
            Domain("frame storage allocated", 4),
            Domain("failure domain", 2),
            Domain("register storage allocated", 5),
            Bind("x".into(), Reg(0)),
            Domain("Lane inline descriptors", 1),
            Issue {
                reads: vec![Reg(0)],
                writes: vec![Reg(1)],
                rows: 2
            },
            Retire(Reg(0)),
            Domain("Lane inline descriptors", 1),
            Issue {
                reads: vec![Reg(1)],
                writes: vec![Reg(2)],
                rows: 2
            },
            Retire(Reg(1)),
            Issue {
                reads: vec![Reg(2), Reg(3)],
                writes: vec![Reg(4)],
                rows: 2
            },
            Retire(Reg(2)),
            Retire(Reg(3)),
            Publish(1),
        ]
    );
}

#[test]
fn a_fault_removes_only_its_rows_from_following_issues() {
    use inspect::ColumnEvent::*;
    let p = Program::link(vec![body(vec![
        compute(Slot(0), Slot(1), "divisor == 0 ? 1 + {} : divisor", "v"),
        compute(Slot(1), Slot(2), "v == 4 ? 1 + {} : v", "answer"),
    ])]);
    for divisors in [[0, 4, 2], [0, 0, 0]] {
        let cols = Columns::new(3).column("divisor", Column::new(Values::I64(&divisors)));
        inspect::record_columns();
        let r = p.run_sync(
            Id::ROOT,
            Data::input(&cols),
            &EvaluationContext::default(),
            Options::default(),
        );
        let issued: Vec<_> = inspect::columns()
            .into_iter()
            .filter_map(|event| match event {
                Issue { rows, .. } => Some(rows),
                _ => None,
            })
            .collect();
        let sites: Vec<_> = r
            .failures
            .iter()
            .map(|error| error.as_ref().and_then(|f| f.site))
            .collect();
        if divisors[1] == 0 {
            assert_eq!(sites, vec![Some(Site(1)); 3]);
            assert_eq!(issued, [3]);
        } else {
            assert_eq!(sites, [Some(Site(1)), Some(Site(2)), None]);
            assert_eq!(issued, [3, 2]);
            assert_eq!(r.data.materialize_row(2).to_value(), json!({"answer":2}));
        }
    }
}

#[test]
fn sparse_overwrite_reinserts_after_the_surviving_fields() {
    let mut clear = compute(Slot(0), Slot(0), "flag ? null : 3", "x");
    clear.action.publish.mode = Write::Patch;
    let mut append = compute(Slot(0), Slot(0), "4", "y");
    append.action.publish.mode = Write::Assign;
    let mut restore = compute(Slot(0), Slot(0), "x ?? 5", "x");
    restore.action.publish.mode = Write::Assign;
    let p = Program::link(vec![body(vec![clear, append, restore])]);
    let cols = Columns::new(2)
        .column("x", Column::new(Values::I64(&[1, 2])))
        .column(
            "flag",
            Column::new(Values::Bool {
                bits: &[1],
                offset: 0,
            }),
        );
    let run = |trace| {
        p.run_sync(
            Id::ROOT,
            Data::input(&cols),
            &EvaluationContext::default(),
            Options {
                trace,
                ..Default::default()
            },
        )
    };
    inspect::record_columns();
    let actual = run(false);
    assert!(matches!(
        inspect::columns().last(),
        Some(inspect::ColumnEvent::Publish(2))
    ));
    let observed = run(true);
    let reference = crate::compiled::controls::Controls {
        separate_blocks: true,
        ..Default::default()
    }
    .run(|| run(true));
    for i in 0..2 {
        assert!(actual.failures[i].is_none());
        assert_eq!(
            actual.data.materialize_row(i).to_string(),
            reference.data.materialize_row(i).to_string()
        );
        assert_eq!(observed.events[i].len(), 3);
        for (a, b) in observed.events[i].iter().zip(&reference.events[i]) {
            let mut reader = Reader::default();
            assert_eq!(
                reader.get(&a.output).to_string(),
                reader.get(&b.output).to_string()
            );
        }
    }
    assert_eq!(actual.data.materialize_row(0).to_value()["x"], 5);
    assert_eq!(actual.data.materialize_row(1).to_value()["x"], 3);
}

#[test]
fn guard_a_dynamic_receiver_before_forwarding() {
    let mut assign = compute(Slot(0), Slot(0), "42", "a.b");
    let mut read = compute(Slot(0), Slot(0), "a.b ?? 0", "answer");
    for op in [&mut assign, &mut read] {
        op.action.publish.mode = Write::Assign;
    }
    let p = Program::link(vec![body(vec![assign, read])]);
    for field in ["a.seed", "a", "a.seed"] {
        let cols = Columns::new(1).column(field, Column::new(Values::I64(&[7])));
        inspect::record_columns();
        let r = p.run_sync(
            Id::ROOT,
            Data::input(&cols),
            &EvaluationContext::default(),
            Options::default(),
        );
        let log = inspect::columns();
        assert_eq!(
            log.iter()
                .any(|e| matches!(e, inspect::ColumnEvent::Issue { .. })),
            field != "a",
            "{log:?}"
        );
        assert_eq!(
            log.contains(&inspect::ColumnEvent::Domain(
                "assignment fallback fields",
                1
            )),
            field == "a",
            "{log:?}"
        );
        assert_eq!(
            r.data.materialize_row(0).to_value()["answer"],
            if field == "a" { 0 } else { 42 }
        );
    }
}

#[test]
fn a_folded_subtree_ranks_later_registers_by_their_final_presence() {
    use crate::compiled::leaf::Bits;
    let program = Program::link(vec![body(vec![
        patch(Slot(0).into(), Slot(1), "1", "o.s"),
        patch(Slot(1).into(), Slot(2), "x > 0 ? null : false", "n"),
        patch(Slot(2).into(), Slot(3), "7", "last"),
    ])]);
    let input = Columns::new(2)
        .column("x", Column::new(Values::I64(&[1, -1])))
        .column("o.r", Column::new(Values::I64(&[4, 5])));
    for trace in [false, true] {
        inspect::record_columns();
        let run = program.run_sync(
            Id::ROOT,
            Data::input(&input),
            &EvaluationContext::default(),
            Options {
                trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(log.contains(&inspect::ColumnEvent::Publish(3)), "{log:?}");
        assert!(!run.failures.any());
        let ranks = run.data.order.as_ref().expect("collapsed subtree");
        for (row, expected) in [
            json!({"x":1,"o":{"r":4,"s":1},"last":7}),
            json!({"x":-1,"o":{"r":5,"s":1},"n":false,"last":7}),
        ]
        .into_iter()
        .enumerate()
        {
            let keys: Vec<_> = ranks
                .iter()
                .filter(|(_, bits)| Bits::get(bits, row))
                .map(|(key, _)| key.as_ref())
                .collect();
            if row == 0 {
                assert_eq!(keys, ["x", "o", "last"]);
            } else {
                assert_eq!(keys, ["x", "o", "n", "last"]);
            }
            assert_eq!(run.data.materialize_row(row).to_value(), expected);
            if trace {
                assert_eq!(run.events[row].last().unwrap().output.to_value(), expected);
            }
        }
    }
}

#[test]
fn a_mixed_patch_cannot_repeat_an_earlier_store_in_the_same_register_block() {
    let mut mixed = Step::compute(
        Slot(1),
        Slot(2),
        LaneProgram::compile_many(&[("o.s", "1"), ("a", "null")], true).unwrap(),
        vec!["o.s".into(), "a".into()],
    );
    mixed.action.publish.mode = Write::Patch;
    let program = Program::link(vec![body(vec![
        patch(Slot(0).into(), Slot(1), "2", "a"),
        mixed,
        patch(Slot(2).into(), Slot(3), "false", "n"),
    ])]);
    let code = &program.functions[0].code;
    assert_eq!(code[0].block.as_ref().unwrap().issues.len(), 1);
    let input = Columns::new(1).column("o.r", Column::new(Values::I64(&[9])));
    let run = program.run_sync(
        Id::ROOT,
        Data::input(&input),
        &EvaluationContext::default(),
        Options::default(),
    );
    assert!(!run.failures.any());
    assert_eq!(
        run.data.materialize_row(0).to_value(),
        json!({"o":{"r":9,"s":1},"n":false})
    );
}

#[test]
fn occupied_members_merge_before_the_next_issue_and_keep_the_original_positions() {
    use inspect::ColumnEvent::*;
    let mut write = Step::compute(
        Slot(0),
        Slot(1),
        LaneProgram::compile_many(&[("o.r", "0.10"), ("o.s", "o.s + 1")], true).unwrap(),
        vec!["o.r".into(), "o.s".into()],
    );
    write.action.src = Source::Join(vec![Slot(0).into()]);
    write.action.publish.mode = Write::Patch;
    write.observation = Observation::Transition(Site(1));
    let program = Program::link(vec![body(vec![
        write,
        patch(Slot(1).into(), Slot(2), "string(o.r)", "seen"),
    ])]);
    let r = Column::new(Values::Scaled {
        mant: &[1, 100, 9],
        scale: &[1, 3, 1],
    });
    let s = Column::new(Values::I64(&[5, 6, 7]));
    let fields = [("s", s), ("keep", s), ("r", r)];
    let flat = Columns::new(3)
        .column("o.s", s)
        .column("o.keep", s)
        .column("o.r", r);
    let native = Columns::new(3).column(
        "o",
        Column::new(Values::Struct {
            fields: &fields,
            len: 3,
        }),
    );
    for input in [&flat, &native] {
        let execute = |trace| {
            program.run_sync(
                Id::ROOT,
                Data::input(input),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
            )
        };
        let reference = crate::compiled::controls::Controls {
            separate_blocks: true,
            ..Default::default()
        }
        .run(|| execute(true));
        for trace in [false, true] {
            inspect::record_columns();
            let run = execute(trace);
            let log = inspect::columns();
            assert!(!run.failures.any());
            assert_eq!(
                log.iter()
                    .filter(|e| matches!(e, Domain("register member merge", 3)))
                    .count(),
                2,
                "{log:?}"
            );
            assert!(log.contains(&Publish(3)), "{log:?}");
            assert!(!log
                .iter()
                .any(|e| matches!(e, Domain("structural object merges", _))));
            for row in 0..3 {
                let result = run.data.materialize_row(row);
                assert_eq!(
                    result.to_string(),
                    reference.data.materialize_row(row).to_string()
                );
                if row < 2 {
                    let n = result.dot("o.r").unwrap().as_number().unwrap();
                    assert_eq!(n.scale(), [1, 3][row]);
                }
                if trace {
                    let mut reader = Reader::default();
                    assert_eq!(run.events[row].len(), 2);
                    for (a, b) in run.events[row].iter().zip(&reference.events[row]) {
                        assert_eq!(
                            reader.get(&a.input).to_string(),
                            reader.get(&b.input).to_string()
                        );
                        assert_eq!(
                            reader.get(&a.output).to_string(),
                            reader.get(&b.output).to_string()
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn member_removal_keeps_empty_parents_and_rechecks_warm_storage() {
    use inspect::ColumnEvent::*;
    let mut write = Step::compute(
        Slot(0),
        Slot(1),
        LaneProgram::compile_many(&[("q", "1"), ("o.r", "x == 1 ? null : 8")], true).unwrap(),
        vec!["q".into(), "o.r".into()],
    );
    write.action.src = Source::Join(vec![Slot(0).into()]);
    write.action.publish.mode = Write::Patch;
    let program = Program::link(vec![body(vec![
        write,
        patch(Slot(1).into(), Slot(2), "o.r ?? 7", "seen"),
    ])]);
    let old = Values::I64(&[4, 5]);
    let dynamic = [Variable::from(json!({"tag":2})), Variable::Null];
    let dense = Column::new(old);
    for (r, nullable, admit) in [
        (dense, false, true),
        (Column::with_validity(old, &[1], 0), false, false),
        (Column::new(Values::Any(&dynamic)), false, false),
        (dense, true, false),
        (dense, false, true),
    ] {
        let input = Columns::new(2)
            .column("o.r", r)
            .column("x", Column::new(Values::I64(&[1, 2])));
        let execute = || {
            let mut data = Data::input(&input);
            if nullable {
                data.nulls = Some(Rc::from([2]));
            }
            program.run_sync(
                Id::ROOT,
                data,
                &EvaluationContext::default(),
                Options::default(),
            )
        };
        let reference = crate::compiled::controls::Controls {
            separate_blocks: true,
            ..Default::default()
        }
        .run(execute);
        inspect::record_columns();
        let run = execute();
        let log = inspect::columns();
        assert!(!run.failures.any());
        assert_eq!(
            log.contains(&Domain("register member merge", 2)),
            admit,
            "{log:?}"
        );
        assert_eq!(
            log.contains(&Domain("register member patch replay", 2)),
            admit,
            "{log:?}"
        );
        for row in 0..2 {
            assert_eq!(
                run.data.materialize_row(row).to_string(),
                reference.data.materialize_row(row).to_string()
            );
        }
        assert_eq!(run.data.materialize_row(0).to_value()["o"], json!({}));
        assert_eq!(run.data.materialize_row(0).to_value()["seen"], 7);
    }
}

#[test]
fn exact_patch_collision_uses_the_merged_register() {
    use crate::compiled::leaf::Leaf;
    let mut a = compute(Slot(0), Slot(1), "delta", "account");
    let mut b = compute(Slot(1), Slot(2), "account", "copy");
    a.action.publish.mode = Write::Patch;
    b.action.publish.mode = Write::Patch;
    let p = Program::link(vec![body(vec![a, b])]);
    assert_eq!(p.functions[0].code[0].stages().len(), 2);
    for collision in [false, true] {
        let mut data = Data::one("delta".into(), Leaf::Any(Rc::from([json!({"y":2}).into()])));
        if collision {
            data.write(
                "account".into(),
                Leaf::Any(Rc::from([json!({"x":1}).into()])),
            );
        }
        inspect::record_columns();
        let r = p.run_sync(
            Id::ROOT,
            data,
            &EvaluationContext::default(),
            Options::default(),
        );
        let events = inspect::columns();
        assert_eq!(
            r.data.materialize_row(0).to_value()["copy"],
            if collision {
                json!({"x":1,"y":2})
            } else {
                json!({"y":2})
            }
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, inspect::ColumnEvent::Issue { .. }))
                .count(),
            if collision { 2 } else { 1 }
        );
        assert_eq!(events.last(), Some(&inspect::ColumnEvent::Publish(2)));
    }
}

#[test]
fn trace_keeps_the_exact_committed_register_when_a_patch_aliases_its_target() {
    use crate::compiled::leaf::Leaf;
    let mut a = compute(Slot(0), Slot(1), "account", "account");
    let mut b = compute(Slot(1), Slot(2), "account", "copy");
    a.action.publish.mode = Write::Patch;
    b.action.publish.mode = Write::Patch;
    let p = Program::link(vec![body(vec![a, b])]);
    let original: Variable = json!({"empty":null,"keep":5}).into();
    let data = Data::one("account".into(), Leaf::Any(Rc::from([original.clone()])));
    inspect::record_columns();
    let run = p.run_sync(
        Id::ROOT,
        data,
        &EvaluationContext::default(),
        Options {
            trace: true,
            ..Default::default()
        },
    );
    let log = inspect::columns();
    assert_eq!(
        log.iter()
            .filter(|e| matches!(e, inspect::ColumnEvent::Issue { .. }))
            .count(),
        2
    );
    let committed = run.data.materialize_row(0).to_value();
    original.dot_insert("keep", Variable::Null);
    assert_eq!(
        run.events[0][0].output.to_value()["account"],
        committed["account"]
    );
    assert_eq!(
        run.events[0][1].input.to_value()["account"],
        committed["account"]
    );
    assert_eq!(run.events[0][1].output.to_value(), committed);
}

#[test]
fn collect_tables_keep_all_live_positions_when_programs_and_layouts_alternate() {
    use crate::compiled::leaf::Leaf;
    use lookup::{Cell, Mode, Rule};

    let build = |tables: usize| {
        let cell = |text: &str, stage| Some(Cell::new(LaneProgram::standard(text).unwrap(), stage));
        let mut steps = vec![Step::new(Slot(0), Slot(1), Op::Copy)];
        for i in 0..tables {
            let src = Slot(i + 1);
            let dst = Slot(i + 2);
            let table = Lookup::new(
                Mode::Collect,
                vec![cell("n", 0)],
                vec![("v".into(), false)],
                vec![
                    Rule {
                        tests: vec![Some(Cell::new(
                            LaneProgram::unary(&format!("> {}", i % 4)).unwrap(),
                            1,
                        ))],
                        values: vec![cell(&i.to_string(), 2)],
                    },
                    Rule {
                        tests: vec![None],
                        values: vec![cell("s", 4)],
                    },
                ],
            );
            let mut step = Step::new(src, dst, Op::Lookup(Arc::new(table)));
            step.action.src = Source::Join(vec![src.into()]);
            step.action.publish = Publish {
                mode: Write::Patch,
                path: Some(format!("c{}", i % 5).into()),
            };
            step.observation = Observation::Transition(Site(dst.0));
            steps.push(step);
        }
        terminal_join(steps, vec![Slot(tables + 1).into()])
    };
    let wide = build(600);
    let other = build(10);
    let context = EvaluationContext::default();
    for trace in [false, true] {
        for warm in [false, true] {
            for (program, tables, reverse) in
                [(&wide, 600, false), (&other, 10, false), (&wide, 600, true)]
            {
                let n = Column::new(Values::I64(&[4, 0]));
                let s = Column::new(Values::Strs(if warm { &["c", "d"] } else { &["a", "b"] }));
                let columns = if reverse {
                    Columns::new(2).column("s", s).column("n", n)
                } else {
                    Columns::new(2).column("n", n).column("s", s)
                };
                layout::record();
                let result = program.run_sync(
                    Id::ROOT,
                    Data::input(&columns),
                    &context,
                    Options {
                        trace,
                        ..Default::default()
                    },
                );
                let log = layout::counts();
                let work = |label: &str| {
                    log.iter()
                        .filter_map(|&(op, n)| (op == label).then_some(n))
                        .sum::<usize>()
                };
                assert!(result.failures.iter().all(Option::is_none));
                assert_eq!(work("record inline symbols published"), tables);
                assert_eq!(work("record layout fields bound"), 0);
                if warm {
                    assert_eq!(work("layout binding miss"), 0);
                    assert_eq!(work("layout bindings retired"), 0);
                    assert_eq!(work("layout transition miss"), 0);
                    // Only the first three inputs fit the inline comparison.
                    assert!(work("Lane positions bound") <= 6);
                    if tables == 600 {
                        assert!(work("layout binding hit") > 1024);
                    }
                } else if !trace && tables == 600 {
                    assert!(work("layout binding miss") > 1024);
                }
                let first = result.data.materialize_row(0).to_value();
                let last = result.data.materialize_row(1).to_value();
                for column in 0..5 {
                    let key = format!("c{column}");
                    let value = tables - 5 + column;
                    let a = if warm { "c" } else { "a" };
                    let b = if warm { "d" } else { "b" };
                    assert_eq!(first[&key], json!([{"v":value},{"v":a}]));
                    assert_eq!(last[&key], json!([{"v":b}]));
                }
                if trace {
                    let mut reader = Reader::default();
                    let events = &result.events[0];
                    assert_eq!(events.len(), tables + 2);
                    assert_eq!(reader.get(&events[1].output).to_value()["c0"][0]["v"], 0);
                    assert_eq!(reader.get(&events[tables].output).to_value(), first);
                }
            }
        }

        // The exact same layouts can arrive as dynamic singleton cells.
        // The typed header probe now falls through to a real Lane issue.
        // It must supply that issue's operand without binding it twice.
        for (reverse, n, s) in [
            (false, 4, "e"),
            (true, 0, "f"),
            (false, 0, "g"),
            (true, 4, "h"),
        ] {
            let mut fields = vec![
                (Key::from("n"), Leaf::Any(Rc::from([json!(n).into()]))),
                (Key::from("s"), Leaf::Any(Rc::from([json!(s).into()]))),
            ];
            if reverse {
                fields.reverse();
            }
            layout::record();
            let result = wide.run_sync(
                Id::ROOT,
                Data::from_fields(1, fields),
                &context,
                Options {
                    trace,
                    ..Default::default()
                },
            );
            let log = layout::counts();
            let work = |label: &str| {
                log.iter()
                    .filter_map(|&(op, n)| (op == label).then_some(n))
                    .sum::<usize>()
            };
            assert_eq!(result.failures.count(), 0);
            assert!(work("Lane positions bound") <= 6);
            assert_eq!(work("layout binding miss"), 0);
            assert_eq!(work("layout bindings retired"), 0);
            assert_eq!(work("record layout fields bound"), 0);
            assert_eq!(work("record inline symbols published"), 600);
            assert!(work("layout binding hit") > 1024);
            let row = result.data.materialize_row(0).to_value();
            for column in 0..5 {
                let key = format!("c{column}");
                let expected = if n == 4 {
                    json!([{"v":595 + column},{"v":s}])
                } else {
                    json!([{"v":s}])
                };
                assert_eq!(row[&key], expected);
            }
            if trace {
                let events = &result.events[0];
                assert_eq!(events.len(), 602);
                assert_eq!(Reader::default().get(&events[600].output).to_value(), row);
            }
        }
    }
}

#[test]
fn graph_first_hits_share_one_trace_column_across_distinct_rows_and_misses() {
    use inspect::ColumnEvent::Domain;
    use lookup::{Cell, Mode, Rule};
    let table = Arc::new(Lookup::new(
        Mode::First,
        vec![Some(Cell::new(LaneProgram::standard("flag").unwrap(), 0))],
        vec![("answer".into(), false)],
        vec![Rule {
            tests: vec![Some(Cell::new(LaneProgram::unary("true").unwrap(), 1))],
            values: vec![Some(Cell::new(LaneProgram::standard("1").unwrap(), 2))],
        }],
    ));
    for project in [false, true] {
        let mut step = Step::new(Slot(0), Slot(1), Op::Lookup(table.clone()));
        step.observation = if project {
            Observation::Project(Site(1), vec!["flag".into()].into())
        } else {
            Observation::Transition(Site(1))
        };
        let p = Program::link(vec![body(vec![step])]);
        for width in [1, 128] {
            let input = Columns::new(width).column(
                "flag",
                Column::new(Values::Bool {
                    bits: &[0x5555555555555555; 2],
                    offset: 0,
                }),
            );
            for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
                inspect::record_columns();
                let result = p.run_sync(
                    Id::ROOT,
                    Data::input(&input),
                    &EvaluationContext::default(),
                    Options {
                        trace,
                        enhanced,
                        ..Default::default()
                    },
                );
                let log = inspect::columns();
                assert!(!result.failures.any(), "{log:?}");
                let compact = trace && !project && !enhanced;
                assert_eq!(
                    trace_units(&log, "trace compact table rows"),
                    if compact { width } else { 0 }
                );
                let detailed = trace && !compact;
                assert_eq!(
                    trace_units(&log, "trace fact allocations"),
                    usize::from(detailed)
                );
                assert_eq!(
                    log.contains(&Domain("distinct first-hit rows", width)),
                    width == 128
                );
                let slots = width.min(2);
                assert_eq!(
                    log.contains(&Domain("table first-hit slots", slots)),
                    compact
                );
                assert_eq!(log.contains(&Domain("table rule ids", slots)), detailed);
                assert_eq!(log.contains(&Domain("table cell ids", slots)), detailed);
                if trace {
                    for row in 0..width {
                        let winner = (row % 2 == 0).then_some(0);
                        let event = result.events.row(row).at(0);
                        assert_eq!(event.hits(), winner.as_slice());
                        let fact = event.facts.first().unwrap();
                        assert_eq!(fact.hits, winner.as_slice());
                        assert_eq!(fact.detail.is_some(), detailed);
                        assert!(fact.ordinal.is_none() && !fact.skipped);
                        let snapshot = &result.events[row][0].facts[0];
                        assert_eq!(snapshot.hits, winner.as_slice());
                        assert_eq!(snapshot.cells, winner.map(|r| (r, 0)).as_slice());
                    }
                }
            }
        }
    }
}

#[test]
fn mapped_table_hits_keep_no_hit_positions_and_expand_partial_waves() {
    use crate::compiled::controls::Controls;
    use lookup::{Cell, Mode, Rule};
    let table = Arc::new(Lookup::new(
        Mode::First,
        vec![None],
        vec![("n".into(), false)],
        ["1 + {}", "v"]
            .map(|expr| Rule {
                tests: vec![Some(Cell::new(LaneProgram::standard("v > 0").unwrap(), 0))],
                values: vec![Some(Cell::new(LaneProgram::standard(expr).unwrap(), 1))],
            })
            .into(),
    ));
    let mut step = mapped_sibling();
    step.action.op = Op::Lookup(table);
    let p = Program::link(vec![body(vec![step])]);
    for row_loops in [false, true] {
        inspect::record_columns();
        let rows = vec![
            json!({"items":[{"v":0},{"v":3}]}),
            json!({"items":[]}),
            json!({"items":[{"v":1},{"v":0},{"v":2}]}),
        ];
        let result = Controls {
            row_loops,
            ..Default::default()
        }
        .run(|| run(&p, rows, true));
        let log = inspect::columns();
        assert!(!result.failures.any(), "{log:?}");
        assert_eq!(
            trace_units(&log, "trace compact table rows"),
            if row_loops { 0 } else { 5 }
        );
        assert_eq!(
            trace_units(&log, "trace fact slots"),
            if row_loops { 5 } else { 0 }
        );
        let expected: [&[bool]; 3] = [&[false, true], &[], &[true, false, true]];
        for (row, expected) in expected.into_iter().enumerate() {
            let event = result.events.row(row).at(0);
            assert_eq!(event.facts.len(), expected.len());
            let first = expected.first().copied().unwrap_or(false).then_some(1);
            assert_eq!(event.hits(), first.as_slice());
            for (ordinal, fact) in event.facts.iter().enumerate() {
                assert_eq!(fact.ordinal, Some(ordinal));
                assert_eq!(fact.hits, expected[ordinal].then_some(1).as_slice());
                assert_eq!(fact.detail.is_some(), row_loops);
                assert!(!fact.skipped);
            }
        }
    }
}

#[test]
fn tests_and_table_cells_issue_linked_operands() {
    use lookup::{Cell, Mode, Rule};
    let lane = |s| LaneProgram::standard(s).unwrap();
    let cell = |s, stage| Some(Cell::new(lane(s), stage));
    let columns = Columns::new(2).column("x", Column::new(Values::I64(&[2, -3])));
    let choose = Op::Choose(Choice {
        tests: vec![Test::Expr(lane("x > 0").into()), Test::Always],
        values: vec![Some(lane("x + 1").into()), Some(lane("x - 1").into())],
        invalid_values: vec![],
        first: true,
        suppress: false,
        output: Some("y".into()),
    });
    let table = Op::Lookup(Arc::new(Lookup::new(
        Mode::First,
        vec![None],
        vec![("y".into(), false)],
        vec![
            Rule {
                tests: vec![cell("x > 0", 0)],
                values: vec![cell("x + 1", 1)],
            },
            Rule {
                tests: vec![None],
                values: vec![cell("x - 1", 2)],
            },
        ],
    )));
    for op in [choose, table] {
        let p = Program::link(vec![body(vec![Step::new(Slot(0), Slot(1), op)])]);
        inspect::record_columns();
        let r = p.run_sync(
            Id::ROOT,
            Data::input(&columns),
            &EvaluationContext::default(),
            Options::default(),
        );
        assert!(r.failures.iter().all(Option::is_none));
        assert_eq!(r.data.materialize_row(0).to_value()["y"], 3);
        assert_eq!(r.data.materialize_row(1).to_value()["y"], -4);
        let issued: Vec<_> = inspect::columns()
            .into_iter()
            .filter_map(|event| match event {
                inspect::ColumnEvent::Operand { reads, rows } => Some((reads, rows)),
                _ => None,
            })
            .collect();
        assert_eq!(
            issued,
            [(vec![Reg(0)], 2), (vec![Reg(0)], 1), (vec![Reg(0)], 1)]
        );
    }

    let mut step = Step::new(
        Slot(0),
        Slot(0),
        Op::Lookup(Arc::new(Lookup::new(
            Mode::Ordered,
            vec![],
            vec![("x".into(), false), ("y".into(), false)],
            vec![Rule {
                tests: vec![],
                values: vec![cell("x + 1", 0), cell("x * 2", 1)],
            }],
        ))),
    );
    step.action.publish.mode = Write::Assign;
    let p = Program::link(vec![body(vec![step])]);
    inspect::record_columns();
    let r = p.run_sync(
        Id::ROOT,
        Data::input(&columns),
        &EvaluationContext::default(),
        Options::default(),
    );
    assert_eq!(r.data.materialize_row(0).to_value(), json!({"x":3, "y":6}));
    let log = inspect::columns();
    use inspect::ColumnEvent::{Domain, Operand, Trace};
    assert_eq!(
        log.iter()
            .filter(|e| matches!(e, Operand { rows: 2, .. }))
            .count(),
        2
    );
    assert_eq!(
        log.iter()
            .filter(|e| matches!(e, Domain("ordered table cell", 2)))
            .count(),
        2
    );
    assert!(!log.iter().any(|e| matches!(
        e,
        Trace(..) | Domain("table rule ids" | "table cell ids", _)
    )));
}

fn route(slot: Slot, arm: usize) -> Edge {
    Edge {
        rank: arm,
        slot,
        arm: Some(arm),
    }
}

fn split(input: Slot, dst: Slot, first: bool, tests: &[&str]) -> Step {
    let mut step = Step::new(
        input,
        dst,
        Op::Choose(Choice {
            tests: tests
                .iter()
                .map(|s| {
                    if s.is_empty() {
                        Test::Always
                    } else {
                        Test::Expr(LaneProgram::standard(s).unwrap().into())
                    }
                })
                .collect(),
            first,
            suppress: false,
            values: vec![],
            invalid_values: vec![],
            output: None,
        }),
    );
    step.observation = Observation::Transition(Site(dst.0));
    step
}

fn patch(edge: Edge, dst: Slot, expr: &str, key: &str) -> Step {
    let mut step = compute(edge.slot, dst, expr, key);
    step.action.src = Source::Join(vec![edge]);
    step.action.publish.mode = Write::Patch;
    step
}

fn joined(edges: Vec<Edge>, dst: Slot) -> Step {
    let mut step = Step::new(Slot(0), dst, Op::Copy);
    step.action.src = Source::Join(edges);
    step
}

fn terminal_join(mut steps: Vec<Step>, mut leaves: Vec<Edge>) -> Program {
    steps[0].action.inherit = true;
    steps[0].observation = Observation::Transition(Site(1));
    let dst = Slot(steps.last().unwrap().action.dst.0 + 1);
    leaves.reverse();
    let mut output = joined(leaves, dst);
    output.action.terminal = true;
    output.observation = Observation::Transition(Site(dst.0));
    let mut finish = Step::new(Slot(0), Slot(dst.0 + 1), Op::Copy);
    finish.action.src = Source::Ending(vec![dst.into()]);
    steps.extend([output, finish]);
    Program::link(vec![body(steps)])
}

#[test]
fn a_first_hit_route_needs_one_guarded_consumer_per_arm_to_omit_the_fork() {
    let route_pair = |first, right| {
        body(vec![
            split(Slot(0), Slot(1), first, &["flag", ""]),
            joined(vec![route(Slot(1), 0)], Slot(2)),
            joined(vec![right], Slot(3)),
            joined(vec![Slot(2).into(), Slot(3).into()], Slot(4)),
        ])
    };
    let retains = |b| {
        effects::Effects::link(vec![b]).0[0].1.steps[0]
            .fork
            .is_some()
    };
    let split_arms = || route_pair(true, route(Slot(1), 1));
    assert!(!retains(split_arms()));
    assert!(retains(route_pair(false, route(Slot(1), 1))));
    assert!(retains(route_pair(true, route(Slot(1), 0))));
    assert!(retains(route_pair(true, Slot(1).into())));
    for source in [Source::Slot(Slot(1)), Source::Ending(vec![Slot(1).into()])] {
        let mut b = split_arms();
        let mut extra = Step::new(Slot(1), Slot(5), Op::Copy);
        extra.action.src = source;
        b.steps.push(extra);
        assert!(retains(b));
    }
    let mut returned = split_arms();
    returned.result = Slot(1);
    assert!(retains(returned));
    let mut mutable = split_arms();
    let mut write = compute(Slot(4), Slot(4), "1", "inside.changed");
    write.action.publish.mode = Write::Assign;
    mutable.steps.push(write);
    assert!(retains(mutable));
}

#[test]
fn a_fork_of_reconverging_copies_keeps_the_original_root_and_explicit_nulls() {
    use inspect::ColumnEvent::Domain;
    let program = Program::link(vec![body(vec![
        Step::new(Slot(0), Slot(1), Op::Copy),
        joined(vec![Slot(1).into()], Slot(2)),
        joined(vec![Slot(1).into()], Slot(3)),
        joined(vec![Slot(2).into(), Slot(3).into()], Slot(4)),
    ])]);
    assert!(program.functions[0].code[0]
        .step
        .fork
        .as_ref()
        .unwrap()
        .fields
        .is_none());
    let nullable = [Variable::Null, Variable::from(json!(7))];
    let cols = Columns::new(2).column("extra", Column::new(Values::Any(&nullable)));
    for trace in [false, true] {
        inspect::record_columns();
        let run = crate::compiled::controls::Controls {
            separate_blocks: true,
            ..Default::default()
        }
        .run(|| {
            program.run_sync(
                Id::ROOT,
                Data::input(&cols),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
            )
        });
        let log = inspect::columns();
        assert!(log.contains(&Domain("nullable fork root", 2)), "{log:?}");
        assert!(!run.failures.any());
        // Compare before a graph ending would delete the null.
        for i in 0..2 {
            assert_eq!(
                run.data.materialize_row(i).to_value(),
                cols.row(i).to_value()
            );
        }
    }
}

#[test]
fn a_fused_branch_contributes_reads_patch_roots_and_enhanced_operands_to_the_fork() {
    let first = patch(Slot(1).into(), Slot(2), "x * 2", "double");
    let mut second = patch(Slot(2).into(), Slot(3), "double + 1", "next");
    second.observation = Observation::Project(Site(3), Arc::from([Key::from("probe")]));
    let mut left = compute(Slot(3), Slot(4), "next", "left");
    left.action.src = Source::Join(vec![Slot(3).into()]);
    let mut right = compute(Slot(1), Slot(5), "y", "right");
    right.action.src = Source::Join(vec![Slot(1).into()]);
    let program = terminal_join(
        vec![
            Step::new(Slot(0), Slot(1), Op::Copy),
            first,
            second,
            left,
            right,
        ],
        vec![Slot(4).into(), Slot(5).into()],
    );
    let code = &program.functions[0].code;
    assert_eq!(code[1].stages().len(), 2);
    let fields = code[0].step.fork.as_ref().unwrap().fields.as_ref().unwrap();
    for key in ["x", "y", "probe", "double", "next"] {
        assert!(fields.includes(key), "{key}");
    }
    assert!(!fields.includes("extra"));
    let absent = [Variable::Null];
    let input = Columns::new(1)
        .column("x", Column::new(Values::I64(&[2])))
        .column("y", Column::new(Values::I64(&[3])))
        .column("probe", Column::new(Values::I64(&[8])))
        .column("extra", Column::new(Values::Any(&absent)));
    for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
        inspect::record_columns();
        let run = program.run_sync(
            Id::ROOT,
            Data::input(&input),
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(
            !log.contains(&inspect::ColumnEvent::Domain("nullable fork root", 1)),
            "{log:?}"
        );
        assert!(!run.failures.any());
        assert_eq!(
            run.data.materialize_row(0).to_value(),
            json!({"left":5,"right":3})
        );
        if enhanced {
            let event = run.events[0].iter().find(|e| e.site == Site(3)).unwrap();
            let operands = &event.facts[0].operands;
            assert_eq!(operands[0].1.to_value(), json!(8));
        }
    }
}

#[test]
fn independent_switches_share_one_masked_join_including_faults_and_nulls() {
    use inspect::ColumnEvent::*;
    let mut steps = vec![Step::new(Slot(0), Slot(1), Op::Copy)];
    let mut leaves = Vec::new();
    for i in 0..12 {
        let dst = Slot(2 + 3 * i);
        let mut choose = split(Slot(1), dst, true, &[&format!("x > {i}"), ""]);
        choose.action.src = Source::Join(vec![Edge {
            rank: i,
            ..Slot(1).into()
        }]);
        steps.push(choose);
        for arm in 0..2 {
            let key = if i < 2 {
                "shared".to_string()
            } else {
                format!("k{i}_{arm}")
            };
            let expr = match (i, arm) {
                (0, _) => "x == 4 ? null : 10",
                (5 | 7, 0) => "x == 8 ? 1 + {} : x",
                (11, 1) => "null",
                _ => "x",
            };
            let mut step = compute(dst, Slot(dst.0 + arm + 1), expr, &key);
            step.action.src = Source::Join(vec![route(dst, arm)]);
            leaves.push(step.action.dst.into());
            steps.push(step);
        }
    }
    let p = terminal_join(steps, leaves);
    let fun = &p.functions[0];
    assert!(fun.flow.is_none());
    assert!(fun.code[0].branch.is_some());
    assert!(fun.code[0].step.fork.is_some());
    assert_eq!(
        fun.code[1].step.plan.input.direct().1,
        plan::Ownership::Share
    );
    assert!(matches!(
        fun.code[2].step.plan.input,
        plan::Input::Arm(Slot(2), 0, plan::Ownership::Share)
    ));
    assert!(matches!(
        fun.code[3].step.plan.input,
        plan::Input::Arm(Slot(2), 1, plan::Ownership::Take)
    ));
    assert_eq!(
        fun.code[34].step.plan.input.direct().1,
        plan::Ownership::Take
    );
    assert!(fun.code[34].release.contains(&Slot(1)));
    assert!(fun.code[37].release.contains(&Slot(37)));
    let xs: Vec<i64> = (0..70).map(|i| i % 15).collect();
    let input = Columns::new(xs.len()).column("x", Column::new(Values::I64(&xs)));
    for trace in [false, true] {
        let run = || {
            p.run_sync(
                Id::ROOT,
                Data::input(&input),
                &EvaluationContext::default(),
                Options {
                    trace,
                    enhanced: trace,
                    ..Default::default()
                },
            )
        };
        inspect::record_columns();
        let actual = run();
        let log = inspect::columns();
        assert_eq!(
            log.iter()
                .filter(|e| matches!(e, Join { fields: 21, .. }))
                .count(),
            1
        );
        assert!(!log.iter().any(|e| matches!(
            e,
            Domain(
                "branch partition rows"
                    | "join groups"
                    | "branch route boundary"
                    | "branch shape boundary"
                    | "route pruning",
                _
            )
        )));
        assert_eq!(
            log.iter()
                .filter(|e| matches!(e, Domain("branch failure rows", _)))
                .count(),
            1
        );
        assert_eq!(
            log.iter()
                .any(|e| matches!(e, Trace("trace branch hits", _))),
            trace
        );
        inspect::record_columns();
        let reference = crate::compiled::controls::Controls {
            separate_blocks: true,
            ..Default::default()
        }
        .run(run);
        let ordinary = inspect::columns();
        assert!(ordinary.contains(&Domain("first choice rows", xs.len())));
        assert!(!ordinary
            .iter()
            .any(|e| matches!(e, Join { .. } | Domain("branch route boundary", _))));
        assert!(!ordinary
            .iter()
            .any(|e| matches!(e, Domain("branch input transferred", _))));
        // A whole row rejects the masked file. Each switch takes only
        // its second arm, which now owns the complete last-use selection.
        inspect::record_columns();
        let single = p.run_sync(
            Id::ROOT,
            Data::whole(vec![json!({"x":0}).into()]),
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced: trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(log.contains(&Domain("branch shape boundary", 1)));
        assert!(!log
            .iter()
            .any(|e| matches!(e, Domain("branch route boundary" | "route pruning", _))));
        assert_eq!(
            log.iter()
                .filter(|e| matches!(e, Domain("branch input transferred", 1)))
                .count(),
            12
        );
        assert!(single.failures[0].is_none());
        assert_eq!(
            single.data.materialize_row(0).to_value(),
            actual.data.materialize_row(0).to_value()
        );
        if trace {
            let sites =
                |row: &[events::Snapshot<'_>]| row.iter().map(|e| e.site).collect::<Vec<_>>();
            assert_eq!(sites(&single.events[0]), sites(&actual.events[0]));
        }
        assert_eq!(actual.failures[8].as_ref().unwrap().site, Some(Site(18)));
        assert!(actual
            .data
            .materialize_row(4)
            .to_value()
            .get("shared")
            .is_none());
        for row in 0..xs.len() {
            let fault = |e: &Option<Failure>| e.as_ref().map(|f| (f.site, f.stage));
            assert_eq!(
                fault(&actual.failures[row]),
                fault(&reference.failures[row])
            );
            if actual.failures[row].is_none() {
                assert_eq!(
                    actual.data.materialize_row(row).to_string(),
                    reference.data.materialize_row(row).to_string()
                );
            }
            if trace {
                let events = &actual.events[row];
                assert_eq!(events.len(), reference.events[row].len());
                for (a, b) in events.iter().zip(&reference.events[row]) {
                    assert_eq!((a.site, a.failed), (b.site, b.failed));
                    assert_eq!(a.input.to_value(), b.input.to_value());
                    if !a.failed {
                        assert_eq!(a.output.to_value(), b.output.to_value());
                    }
                }
            }
        }
    }
}

#[test]
fn ordered_switch_keeps_its_schedule_on_a_layout_miss() {
    use inspect::ColumnEvent::{Domain, Join};
    let mut choice = split(Slot(1), Slot(2), false, &["x > 0", "x < 2"]);
    choice.action.src = Source::Join(vec![Slot(1).into()]);
    let p = terminal_join(
        vec![
            Step::new(Slot(0), Slot(1), Op::Copy),
            choice,
            patch(route(Slot(2), 0), Slot(3), "x == 1 ? 1 + {} : x", "left"),
            patch(Slot(3).into(), Slot(4), "left + 1", "added"),
            patch(Slot(4).into(), Slot(5), "added + 1", "next"),
            patch(route(Slot(2), 1), Slot(6), "x == 1 ? 1 + {} : x", "right"),
        ],
        vec![Slot(5).into(), Slot(6).into()],
    );
    let fun = &p.functions[0];
    assert!(fun.flow.is_none());
    assert!(fun.code[0].branch.is_some());
    assert_eq!(fun.code[3].stages().len(), 2);
    for trace in [false, true] {
        for existing in [false, true, false] {
            // The fused wire assumes a new destination. An existing
            // field rejects that layout before any predicate executes.
            let mut input = Columns::new(3).column("x", Column::new(Values::I64(&[0, 1, 2])));
            if existing {
                input = input.column("added", Column::new(Values::I64(&[80, 81, 82])));
            }
            inspect::record_columns();
            layout::record();
            let r = p.run_sync(
                Id::ROOT,
                Data::input(&input),
                &EvaluationContext::default(),
                Options {
                    trace,
                    enhanced: trace,
                    ..Default::default()
                },
            );
            let log = inspect::columns();
            assert_eq!(
                layout::counts().contains(&("branch layout rejected", 1)),
                existing
            );
            assert_eq!(log.contains(&Domain("branch shape boundary", 3)), existing);
            assert_eq!(log.contains(&Domain("collect choice rows", 3)), existing);
            assert_eq!(log.iter().any(|e| matches!(e, Join { .. })), !existing);
            assert!(!log
                .iter()
                .any(|e| matches!(e, Domain("branch route boundary" | "route pruning", _))));
            assert_eq!(r.failures.iter().flatten().count(), 1);
            assert_eq!(r.failures[1].as_ref().unwrap().site, Some(Site(3)));
            let right = if existing {
                json!({"x":0,"added":80,"right":0})
            } else {
                json!({"x":0,"right":0})
            };
            assert_eq!(r.data.materialize_row(0).to_value(), right);
            assert_eq!(
                r.data.materialize_row(2).to_value(),
                json!({"x":2,"left":2,"added":3,"next":4})
            );
            if trace {
                let events =
                    |row: usize| r.events[row].iter().map(|e| e.site.0).collect::<Vec<_>>();
                assert_eq!(events(0), [1, 2, 6, 7]);
                assert_eq!(events(1), [1, 2, 3]);
                assert!(r.events[1][2].failed);
                assert_eq!(events(2), [1, 2, 3, 4, 5, 7]);
                assert_eq!(r.events[2][4].input.to_value()["added"], 3);
            } else {
                assert!(r.events.is_empty());
            }
        }
    }
}

#[test]
fn pruning_a_shortcut_changes_the_first_fault() {
    use inspect::ColumnEvent::{Domain, Join};
    // The stack at PC 0 is [1, 3, 2]. Visiting 2 pulls in its parent 1.
    // Without 0 -> 2 the next visit goes to 3, before that same parent.
    let choice = split(Slot(0), Slot(1), false, &["x == 0 or x == 2", "", ""]);
    let left = patch(route(Slot(1), 2), Slot(2), "x < 2 ? 1 + {} : x", "left");
    let mut middle = joined(vec![Slot(2).into(), route(Slot(1), 0)], Slot(3));
    middle.observation = Observation::Transition(Site(3));
    let right = patch(route(Slot(1), 1), Slot(4), "x < 2 ? 1 + {} : x", "right");
    let p = terminal_join(
        vec![choice, left, middle, right],
        vec![Slot(3).into(), Slot(4).into()],
    );
    let fun = &p.functions[0];
    assert!(fun.flow.is_some());
    assert!(fun
        .code
        .iter()
        .all(|op| op.branch.is_none() && op.block.is_none()));
    let inputs: Vec<_> = fun.code[..5]
        .iter()
        .map(|op| match &op.step.action.src {
            Source::Join(edges) => edges.clone(),
            _ => Vec::new(),
        })
        .collect();
    assert!(sequence(&inputs, Site(0)).eq((0..5).map(Site)));
    let input = Columns::new(4).column("x", Column::new(Values::I64(&[0, 1, 2, 3])));
    for trace in [false, true] {
        inspect::record_columns();
        let r = p.run_sync(
            Id::ROOT,
            Data::input(&input),
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced: trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(log.contains(&Domain("branch route boundary", 4)));
        assert_eq!(
            log.iter()
                .filter(|e| matches!(e, Domain("route pruning", _)))
                .count(),
            1
        );
        assert!(log.contains(&Domain("route pruning", 2)));
        assert!(!log.iter().any(|e| matches!(e, Join { .. })));
        assert_eq!(r.failures[0].as_ref().unwrap().site, Some(Site(2)));
        assert_eq!(r.failures[1].as_ref().unwrap().site, Some(Site(4)));
        for row in [2, 3] {
            assert!(r.failures[row].is_none());
            assert_eq!(
                r.data.materialize_row(row).to_value(),
                json!({"x":row,"left":row,"right":row})
            );
        }
        if trace {
            let events = |row: usize| r.events[row].iter().map(|e| e.site.0).collect::<Vec<_>>();
            assert_eq!(events(0), [1, 2]);
            assert_eq!(events(1), [1, 4]);
            assert!(r.events[0][1].failed && r.events[1][1].failed);
            assert_eq!(events(2), [1, 2, 3, 4, 5]);
            assert_eq!(events(3), [1, 4, 2, 3, 5]);
        }
    }
}

#[test]
fn an_early_terminal_keeps_routing_even_when_the_fork_order_is_stable() {
    use inspect::ColumnEvent::Domain;
    let choice = split(Slot(0), Slot(1), false, &["x > 0", ""]);
    let mut stop = joined(vec![route(Slot(1), 0)], Slot(2));
    stop.action.terminal = true;
    stop.observation = Observation::Transition(Site(2));
    let mut fault = Step::new(Slot(1), Slot(3), Op::Fail("late".into()));
    fault.action.src = Source::Join(vec![route(Slot(1), 1)]);
    fault.observation = Observation::Transition(Site(3));
    let p = terminal_join(
        vec![choice, stop, fault],
        vec![Slot(2).into(), Slot(3).into()],
    );
    assert!(p.functions[0].flow.is_some());
    for trace in [false, true] {
        inspect::record_columns();
        let r = run(&p, vec![json!({"x":1}), json!({"x":0})], trace);
        assert!(inspect::columns().contains(&Domain("branch route boundary", 2)));
        assert!(r.failures[0].is_none());
        assert_eq!(r.failures[1].as_ref().unwrap().site, Some(Site(3)));
        if trace {
            assert_eq!(
                r.events[0].iter().map(|e| e.site.0).collect::<Vec<_>>(),
                [1, 2]
            );
            assert_eq!(
                r.events[1].iter().map(|e| e.site.0).collect::<Vec<_>>(),
                [1, 3]
            );
        }
    }
}

#[test]
fn a_pruned_route_hides_a_previous_sink_behind_the_new_terminal() {
    use inspect::ColumnEvent::Domain;
    let edge = |source, rank| Edge {
        slot: Slot(source),
        rank,
        arm: None,
    };
    let mut entry = Step::new(Slot(0), Slot(1), Op::Copy);
    entry.action.inherit = true;
    let parent = joined(vec![edge(1, 2)], Slot(2));
    let mut old = compute(Slot(2), Slot(3), "1", "old");
    old.action.src = Source::Join(vec![edge(2, 0)]);
    let merge = joined(vec![edge(2, 1), edge(1, 0)], Slot(4));
    let mut choice = split(Slot(4), Slot(5), true, &["x > 0"]);
    choice.action.src = Source::Join(vec![Slot(4).into()]);
    let mut first = compute(Slot(5), Slot(6), "2", "first");
    first.action.src = Source::Join(vec![route(Slot(5), 0)]);
    first.action.terminal = true;
    let mut other = compute(Slot(1), Slot(7), "3", "other");
    other.action.src = Source::Join(vec![edge(1, 1)]);
    other.action.terminal = true;
    let mut finish = Step::new(Slot(0), Slot(8), Op::Copy);
    finish.action.src = Source::Ending(vec![Slot(3).into(), Slot(6).into(), Slot(7).into()]);
    let p = Program::link(vec![body(vec![
        entry, parent, old, merge, choice, first, other, finish,
    ])]);
    assert!(p.functions[0].flow.is_some());
    for trace in [false, true] {
        // The merge pulls its other parent and its sink ahead of the
        // switch. Pruning the merge puts the other terminal ahead of both.
        inspect::record_columns();
        let r = run(
            &p,
            vec![json!({"x":0}), json!({"x":1}), json!({"x":0})],
            trace,
        );
        assert!(inspect::columns().contains(&Domain("route pruning", 2)));
        assert!(r.failures.iter().all(Option::is_none));
        assert_eq!(
            r.data.materialize_row(1).to_value(),
            json!({"old":1,"first":2})
        );
        for row in [0, 2] {
            assert_eq!(r.data.materialize_row(row).to_value(), json!({"other":3}));
            if trace {
                assert_eq!(
                    r.events[row].iter().map(|e| e.site.0).collect::<Vec<_>>(),
                    [3, 5, 7]
                );
            }
        }
    }
}

#[tokio::test]
async fn ordered_arms_share_a_host_write_through_a_child_only_on_selected_rows() {
    use inspect::ColumnEvent::{CallInput, Domain};
    #[derive(Default)]
    struct Writer(Vec<Value>);
    impl Host for Writer {
        fn invoke(&mut self, site: Site, request: External) -> Pending<'_> {
            assert_eq!(site, Site(9));
            self.0.push(request.input.to_value()["x"].clone());
            request.input.dot_insert("base.rate", json!(9).into());
            Box::pin(async { Ok((json!({"done":true}).into(), None)) })
        }
    }
    let mut choice = split(Slot(0), Slot(1), false, &["x > 0", "x < 2"]);
    choice.action.inherit = true;
    let mut call = Step::new(Slot(1), Slot(2), Op::Call(Id(1)));
    call.action.src = Source::Join(vec![route(Slot(1), 0)]);
    call.observation = Observation::Transition(Site(2));
    let mut read = compute(Slot(1), Slot(3), "x == 2 ? 1 + {} : base.rate", "observed");
    read.action.src = Source::Join(vec![route(Slot(1), 1)]);
    let mut output = joined(vec![Slot(3).into(), Slot(2).into()], Slot(4));
    output.action.terminal = true;
    output.observation = Observation::Transition(Site(4));
    let mut finish = Step::new(Slot(0), Slot(5), Op::Copy);
    finish.action.src = Source::Ending(vec![Slot(4).into()]);
    let mut write = Step::new(Slot(0), Slot(1), Op::Host(Site(9)));
    write.observation = Observation::Transition(Site(9));
    let p = Program::link(vec![
        body(vec![choice, call, read, output, finish]),
        body(vec![write]),
    ]);
    let fun = &p.functions[0];
    assert!(fun.flow.is_none());
    assert!(fun.code.iter().all(|op| op.branch.is_none()));
    assert!(fun.code[0].step.fork.is_some());
    assert!(!fun.code[1].release.contains(&Slot(1)));
    assert!(fun.code[2].release.contains(&Slot(1)));
    let input = Columns::new(3)
        .column("x", Column::new(Values::I64(&[0, 1, 2])))
        .column("base.rate", Column::new(Values::I64(&[-1; 3])));
    for trace in [false, true] {
        let mut host = Writer::default();
        inspect::record_columns();
        let r = p
            .run(
                Id::ROOT,
                Data::input(&input),
                &EvaluationContext::default(),
                Options {
                    trace,
                    enhanced: trace,
                    ..Default::default()
                },
                &mut host,
            )
            .await;
        let log = inspect::columns();
        assert!(log.iter().any(|e| matches!(e, CallInput { rows: 2, .. })));
        assert!(!log
            .iter()
            .any(|e| matches!(e, Domain("branch route boundary" | "route pruning", _))));
        assert!(r.failures.iter().all(Option::is_none));
        assert_eq!(host.0, [json!(1), json!(2)]);
        assert_eq!(r.hosted, 2);
        assert_eq!(r.data.materialize_row(0).to_value(), json!({"observed":-1}));
        assert_eq!(
            r.data.materialize_row(1).to_value(),
            json!({"done":true,"observed":9})
        );
        assert_eq!(r.data.materialize_row(2).to_value(), json!({"done":true}));
        assert_eq!(input.row(1).to_value()["base"]["rate"], -1);
        if trace {
            assert_eq!(
                r.events[1].iter().map(|e| e.site.0).collect::<Vec<_>>(),
                [1, 2, 3, 4]
            );
            let call = &r.events[1][1];
            assert_eq!(call.facts[0].children[0].site, Site(9));
            assert_eq!(call.input.to_value()["base"]["rate"], -1);
            assert_eq!(r.events[1][2].input.to_value()["base"]["rate"], 9);
        }
    }
}

#[test]
fn permuted_collect_preserves_first_fault_and_weaves_disjoint_join_groups() {
    use inspect::ColumnEvent::Domain;
    let tests: Vec<String> = (0..67)
        .map(|arm| match arm {
            1 => "x == 1 or x < 0".into(),
            66 => String::new(),
            _ => format!("x == {arm}"),
        })
        .collect();
    let mut sw = split(
        Slot(1),
        Slot(2),
        false,
        &tests.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    sw.action.src = Source::Join(vec![Slot(1).into()]);
    let mut steps = vec![Step::new(Slot(0), Slot(1), Op::Copy), sw];
    let mut leaves = Vec::new();
    for i in 0..67 {
        let arm = i * 3 % 67;
        let expr = if arm == 1 || arm == 66 {
            "x < 0 ? 1 + {} : x"
        } else {
            "x"
        };
        steps.push(patch(
            route(Slot(2), arm),
            Slot(i + 3),
            expr,
            &format!("k{arm}"),
        ));
        leaves.push(Slot(i + 3).into());
    }
    let p = terminal_join(steps, leaves);
    assert!(p.functions[0].code[0].branch.is_none());
    let xs: Vec<i64> = (-1..67).collect();
    let input = Columns::new(xs.len()).column("x", Column::new(Values::I64(&xs)));
    inspect::record_columns();
    let run = p.run_sync(
        Id::ROOT,
        Data::input(&input),
        &EvaluationContext::default(),
        Options {
            trace: true,
            ..Default::default()
        },
    );
    let log = inspect::columns();
    assert!(log.contains(&Domain("join groups", 67)), "{log:?}");
    assert!(log.contains(&Domain("join order slots", 69)), "{log:?}");
    // Arm 1 occurs after arm 66 in the linked order but wins by edge rank.
    assert_eq!(run.failures[0].as_ref().unwrap().site, Some(Site(48)));
    assert_eq!(run.events[0].last().unwrap().site, Site(48));
    assert_eq!(
        run.events[2].iter().map(|e| e.site).collect::<Vec<_>>(),
        [Site(1), Site(2), Site(48), Site(25), Site(70)]
    );
    for (row, &x) in xs.iter().enumerate().skip(1) {
        assert!(run.failures[row].is_none());
        let value = run.data.materialize_row(row);
        assert_eq!(value.to_value()["k66"], x);
        assert_eq!(value.to_value()[format!("k{x}")], x);
        if x != 66 {
            let text = value.to_string();
            let first = text.find(&format!("\"k{x}\"")).unwrap();
            let other = text.find("\"k66\"").unwrap();
            assert_eq!(first < other, x * 45 % 67 > 22);
        }
    }
}

#[test]
fn nested_masks_keep_a_direct_edge_a_missing_exit_and_the_first_fault() {
    use inspect::ColumnEvent::*;
    let mut inner = split(Slot(1), Slot(2), true, &["x == 1", ""]);
    inner.action.src = Source::Join(vec![route(Slot(1), 0)]);
    let mut finish = Step::new(Slot(0), Slot(9), Op::Copy);
    finish.action.src = Source::Ending(vec![Slot(8).into()]);
    let p = Program::link(vec![body(vec![
        split(Slot(0), Slot(1), true, &["x > 0", "x == 0", "x == -1"]),
        inner,
        patch(route(Slot(2), 0), Slot(3), "10", "obj.n"),
        patch(route(Slot(2), 1), Slot(4), "x == 2 ? 1 + {} : x", "obj.n"),
        joined(vec![Slot(3).into(), Slot(4).into()], Slot(5)),
        patch(route(Slot(1), 3), Slot(6), "x > 0 ? 1 + {} : 0", "bad"),
        joined(
            vec![Slot(6).into(), route(Slot(1), 1), Slot(5).into()],
            Slot(7),
        ),
        patch(Slot(7).into(), Slot(8), "(obj.n ?? 0) + 1", "answer"),
        finish,
    ])]);
    let input = Columns::new(6)
        .column("x", Column::new(Values::I64(&[1, 0, 2, -1, 3, -2])))
        .column("obj.old", Column::new(Values::I64(&[9; 6])));
    inspect::record_columns();
    let result = p.run_sync(
        Id::ROOT,
        Data::input(&input),
        &EvaluationContext::default(),
        Options::default(),
    );
    let log = inspect::columns();
    let counts: Vec<_> = log
        .iter()
        .filter_map(|op| match op {
            Issue { rows, .. } => Some(*rows),
            _ => None,
        })
        .collect();
    assert_eq!(counts, [1, 2, 3]);
    assert_eq!(log.iter().filter(|e| matches!(e, Join { .. })).count(), 2);
    assert_eq!(result.failures[2].as_ref().unwrap().site, Some(Site(4)));
    assert_eq!(result.failures.iter().flatten().count(), 1);
    for (i, expected) in [
        (0, json!({"x":1,"obj":{"old":9,"n":10},"answer":11})),
        (1, json!({"x":0,"obj":{"old":9},"answer":1})),
        (3, json!({})),
        (4, json!({"x":3,"obj":{"old":9,"n":3},"answer":4})),
        (5, json!({})),
    ] {
        assert_eq!(result.data.materialize_row(i).to_value(), expected);
    }
}

#[test]
fn competing_edges_restore_inherited_values_and_keep_their_insertion_order() {
    use inspect::ColumnEvent::*;
    let input = Columns::new(3)
        .column("x", Column::new(Values::I64(&[1, 0, 2])))
        .column("keep", Column::new(Values::I64(&[8, 9, 10])));
    let original = Data::input(&input);
    for reverse in [false, true] {
        let mut edges = vec![Slot(3).into(), Slot(4).into()];
        if reverse {
            edges.reverse();
        }
        let p = Program::link(vec![body(vec![
            split(Slot(0), Slot(1), false, &["x > 0", ""]),
            patch(route(Slot(1), 0), Slot(2), "x == 1 ? null : 55", "x"),
            patch(Slot(2).into(), Slot(3), "1", "left"),
            patch(route(Slot(1), 1), Slot(4), "2", "right"),
            joined(edges, Slot(5)),
        ])]);
        inspect::record_columns();
        let result = p.run_sync(
            Id::ROOT,
            original.clone(),
            &EvaluationContext::default(),
            Options::default(),
        );
        assert!(inspect::columns()
            .iter()
            .any(|e| matches!(e, Join { fields: 3, rows: 3 })));
        let reference = crate::compiled::controls::Controls {
            separate_blocks: true,
            ..Default::default()
        }
        .run(|| {
            p.run_sync(
                Id::ROOT,
                original.clone(),
                &EvaluationContext::default(),
                Options::default(),
            )
        });
        for i in 0..3 {
            assert_eq!(
                result.data.materialize_row(i).to_string(),
                reference.data.materialize_row(i).to_string()
            );
        }
        assert!(result
            .data
            .materialize_field("keep")
            .same(&original.materialize_field("keep")));
        assert_eq!(
            result.data.materialize_row(2).to_value()["x"],
            if reverse { 55 } else { 2 }
        );
        assert_eq!(
            result.data.materialize_row(1).to_value(),
            json!({"x":0,"keep":9,"right":2})
        );
    }
}

#[test]
fn an_explicit_null_is_preserved_on_the_first_live_edge_only() {
    let mut a = compute(Slot(1), Slot(2), "null", "v");
    a.action.src = Source::Join(vec![route(Slot(1), 0)]);
    let mut b = compute(Slot(1), Slot(3), "10", "v");
    b.action.src = Source::Join(vec![route(Slot(1), 1)]);
    let p = Program::link(vec![body(vec![
        split(Slot(0), Slot(1), false, &["x > 0", "x < 2"]),
        a,
        b,
        joined(vec![Slot(3).into(), Slot(2).into()], Slot(4)),
    ])]);
    let input = Columns::new(3).column("x", Column::new(Values::I64(&[0, 1, 2])));
    inspect::record_columns();
    let r = p.run_sync(
        Id::ROOT,
        Data::input(&input),
        &EvaluationContext::default(),
        Options::default(),
    );
    assert!(inspect::columns()
        .iter()
        .any(|e| matches!(e, inspect::ColumnEvent::Join { fields: 1, .. })));
    assert_eq!(r.data.materialize_row(0).to_value(), json!({"v":10}));
    assert_eq!(r.data.materialize_row(1).to_value(), json!({}));
    assert_eq!(r.data.materialize_row(2).to_value(), json!({"v":null}));
}

#[test]
fn dense_conditional_writers_share_one_projected_environment() {
    use inspect::ColumnEvent::*;
    // A request can reach the same writer from a dependency and a later
    // goal. Both visits share the original activation's visitation bits.
    const DEPTH: usize = 64;
    let mut functions = vec![body(vec![Step::new(
        Slot(0),
        Slot(0),
        Op::Demand(vec![Id(1), Id(DEPTH)]),
    )])];
    for i in (1..DEPTH).rev() {
        let previous = format!("customer.c{}", i - 1);
        let mut step = Step::new(
            Slot(0),
            Slot(0),
            Op::Choose(Choice {
                tests: vec![
                    Test::Expr(LaneProgram::standard("customer.n > 1").unwrap().into()),
                    Test::Always,
                ],
                first: true,
                suppress: false,
                values: ["+", "-"]
                    .into_iter()
                    .map(|op| {
                        Some(
                            LaneProgram::standard(&format!("{previous} {op} 1"))
                                .unwrap()
                                .into(),
                        )
                    })
                    .collect(),
                invalid_values: vec![],
                output: Some(format!("customer.c{i}").into()),
            }),
        );
        step.action.publish.mode = Write::Assign;
        step.observation = Observation::Project(Site(i), vec![previous.into()].into());
        step.action.needs.push(Need {
            any: vec![Condition::Hit(0), Condition::Hit(1)],
            targets: vec![Id(functions.len() + 1)],
        });
        functions.push(body(vec![step]));
    }
    let mut initial = compute(Slot(0), Slot(0), "customer.n", "customer.c0");
    initial.action.publish.mode = Write::Assign;
    initial.observation = Observation::Project(Site(0), vec!["customer.n".into()].into());
    functions.push(body(vec![initial]));
    let program = Program::link(functions);
    let consumer = &program.functions[1].code[0].step;
    assert_eq!(consumer.plan.predicates, plan::Predicates::Demand);
    assert!(matches!(
        consumer.binding,
        bindings::Binding::Writer(bindings::WriterSelection::Sparse, _)
    ));
    let cold: Vec<_> = (0..256).map(|i| format!("customer.unused{i}")).collect();
    let mut columns = Columns::new(2).column("customer.n", Column::new(Values::I64(&[2, 1])));
    for key in &cold {
        columns = columns.column(key, Column::new(Values::I64(&[8, 9])));
    }
    for trace in [false, true] {
        layout::record();
        inspect::record_columns();
        let run = program.run_sync(
            Id::ROOT,
            Data::input(&columns),
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced: trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        let mut visits = 0;
        let mut transfers = 0;
        let mut indexed = 0;
        let mut probes = 0;
        let mut resumes = 0;
        let mut frames = 0;
        let mut allocated = 0;
        let mut inputs = vec![];
        let mut returns = vec![];
        for event in &log {
            match event {
                WriterInput { keys, .. } => inputs.push(keys.as_slice()),
                WriterReturn { keys, .. } => returns.push(keys.as_slice()),
                Visit { rows, .. } => {
                    assert_eq!(rows, &[0, 1]);
                    visits += 1;
                }
                Domain("writer transfer", 2) => transfers += 1,
                Domain("writer indexed fields", n) => indexed += n,
                Domain("writer position probes", n) => probes += n,
                Domain("writer register resume", 2) => resumes += 1,
                Domain("vm frame", _) => frames += 1,
                Domain("frame storage allocated", _) => allocated += 1,
                Domain("writer kernel fields", n) => assert!(*n <= 3),
                Domain("writer scanned fields", _) => panic!("repeated field scan: {log:?}"),
                _ => {}
            }
        }
        assert_eq!(visits, DEPTH);
        assert_eq!(transfers, DEPTH - 1);
        assert_eq!(resumes, DEPTH - 1);
        assert_eq!(frames, 2);
        assert_eq!(allocated, 2);
        assert!(probes <= DEPTH + 2, "{probes}");
        assert!(log.contains(&Domain("writer register entry", 2)));
        assert!(!layout::counts()
            .iter()
            .any(|&(name, n)| name == "Lane positions bound" && n > 0));
        // The entry and its one projected activation each bind the seed
        // and the returned fields once. Cold keys occupy no index slots.
        assert_eq!(indexed, 2 * (DEPTH + 1));
        assert_eq!(inputs, vec![&[Key::from("customer.n")][..]]);
        assert_eq!(returns.len(), 1);
        assert_eq!(returns[0].len(), DEPTH);
        assert!(run.failures.iter().all(Option::is_none));
        for row in 0..2 {
            let direction = if row == 0 { 1 } else { -1 };
            let seed = if row == 0 { 2 } else { 1 };
            let result = run.data.materialize_row(row).to_value();
            assert_eq!(result["customer"]["unused255"], 8 + row);
            for i in 0..DEPTH {
                let expected = seed + direction * i as i64;
                assert_eq!(result["customer"][format!("c{i}")], expected);
                if trace {
                    let event = &run.events[row][i];
                    assert_eq!(event.site, Site(i));
                    if i > 0 {
                        assert_eq!(
                            event.facts[0].operands[0].1.to_value(),
                            expected - direction
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn independent_choices_bind_sparse_writers_once_across_split_order_slots() {
    use crate::compiled::leaf::Bits;
    use inspect::ColumnEvent::*;
    const GROUPS: usize = 32;
    let mut functions = vec![Body::default()];
    for i in 0..GROUPS {
        let x = format!("c.x{i}");
        let y = format!("c.y{i}");
        let mut choice = Step::new(
            Slot(0),
            Slot(0),
            Op::Choose(Choice {
                tests: vec![
                    Test::Expr(
                        LaneProgram::standard(&format!("c.b{i} > 0"))
                            .unwrap()
                            .into(),
                    ),
                    Test::Always,
                ],
                first: true,
                suppress: false,
                values: [&x, &y]
                    .into_iter()
                    .map(|path| Some(LaneProgram::standard(path).unwrap().into()))
                    .collect(),
                invalid_values: vec![],
                output: Some(format!("c.m{i}").into()),
            }),
        );
        choice.action.publish.mode = Write::Assign;
        choice.observation =
            Observation::Project(Site(i), vec![x.as_str().into(), y.as_str().into()].into());
        for (arm, key) in [&x, &y].into_iter().enumerate() {
            let expr = match (arm, i) {
                (0, _) => format!("c.v + {i}"),
                (_, 0) => "null".to_owned(),
                _ => "c.v * 2".to_owned(),
            };
            let mut writer = compute(Slot(0), Slot(0), &expr, key);
            writer.action.publish.mode = Write::Assign;
            writer.observation =
                Observation::Project(Site(GROUPS + functions.len()), vec!["c.v".into()].into());
            choice.action.needs.push(Need {
                any: vec![Condition::Hit(arm)],
                targets: vec![Id(functions.len())],
            });
            functions.push(body(vec![writer]));
        }
        functions[0].steps.push(choice);
        if i == 0 {
            // Fill the opposite subsets *after* m0. The first three keys
            // now occur in different orders, with further choices to come.
            functions[0]
                .steps
                .push(Step::new(Slot(0), Slot(0), Op::Demand(vec![Id(1), Id(2)])));
        }
    }
    let sum = (1..GROUPS)
        .map(|i| format!("c.m{i}"))
        .collect::<Vec<_>>()
        .join(" + ");
    let mut total = compute(Slot(0), Slot(0), &sum, "c.total");
    total.observation = Observation::Project(Site(0), vec![].into());
    total.action.publish.mode = Write::Assign;
    functions[0].steps.push(total);
    let program = Program::link(functions);
    let consumer = &program.functions[0].code[0].step;
    assert_eq!(consumer.plan.predicates, plan::Predicates::Demand);
    assert!(matches!(
        consumer.binding,
        bindings::Binding::Writer(bindings::WriterSelection::Sparse, _)
    ));
    let cold: Vec<_> = (0..256).map(|i| format!("c.unused{i}")).collect();
    let flags: Vec<_> = (0..GROUPS).map(|i| format!("c.b{i}")).collect();
    let mut columns = Columns::new(4).column("c.v", Column::new(Values::I64(&[2, 3, 4, 5])));
    for key in &cold {
        columns = columns.column(key, Column::new(Values::I64(&[6, 7, 8, 9])));
    }
    for key in &flags {
        columns = columns.column(key, Column::new(Values::I64(&[1, 0, 1, 0])));
    }
    for trace in [false, true] {
        inspect::record_columns();
        let run = program.run_sync(
            Id::ROOT,
            Data::input(&columns),
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced: trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(run.failures.iter().all(Option::is_none));
        let mut inputs = 0;
        let mut returns = 0;
        let mut inspected = 0;
        let mut reused = 0;
        let mut indexed = 0;
        let mut probes = 0;
        let mut stores = 0;
        let mut imports = 0;
        let mut constant_inputs = Vec::new();
        for event in &log {
            match event {
                WriterInput { keys, rows } => {
                    assert_eq!(*rows, 2);
                    // The constant y0 writer only observes c.v in an
                    // enhanced trace. Its second wave sees the earlier y0.
                    if keys.first().is_none_or(|k| k.as_ref() != "c.v") {
                        constant_inputs
                            .push(keys.iter().map(|k| k.as_ref()).collect::<Vec<&str>>());
                    }
                    assert!(keys.len() <= 2);
                    inputs += keys.len();
                }
                WriterReturn { keys, rows } => {
                    assert_eq!(*rows, 2);
                    assert_eq!(keys.len(), 1);
                    returns += keys.len();
                }
                Domain("writer layout fields", n) => inspected += n,
                Domain("writer layout reused", n) => reused += n,
                Domain("writer indexed fields", n) => indexed += n,
                Domain("writer position probes", n) => probes += n,
                Domain("writer direct stores", n) => stores += n,
                Domain("writer register imports", n) => imports += n,
                Domain("writer kernel fields", n) => assert!(*n <= 3),
                Domain("writer scanned fields", _) => panic!("unexpected full scan: {event:?}"),
                _ => {}
            }
        }
        let initial = 1 + cold.len() + GROUPS;
        assert_eq!(inspected + reused, initial);
        if !trace {
            assert_eq!(inspected, initial);
        }
        assert_eq!(indexed, 2 + 4 * GROUPS);
        if trace {
            assert!(constant_inputs.is_empty());
        } else {
            assert_eq!(constant_inputs, vec![vec![], vec!["c.y0"]]);
        }
        let extra = if trace { 4 } else { 2 };
        assert_eq!(inputs, 2 * GROUPS + extra);
        assert_eq!(returns, 2 * GROUPS + 2);
        assert_eq!(probes, 4 * GROUPS + extra);
        assert_eq!(stores, 3 * GROUPS + 3);
        assert_eq!(imports, GROUPS - 1);
        assert_eq!(
            log.iter()
                .filter(|e| matches!(e, Domain("frame storage allocated", _)))
                .count(),
            2
        );
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("writer register resume", 4))
                .count(),
            GROUPS
        );
        inspect::record_columns();
        let reference = crate::compiled::controls::Controls {
            separate_blocks: true,
            ..Default::default()
        }
        .run(|| {
            program.run_sync(
                Id::ROOT,
                Data::input(&columns),
                &EvaluationContext::default(),
                Options {
                    trace,
                    enhanced: trace,
                    ..Default::default()
                },
            )
        });
        let control = inspect::columns();
        let probes: usize = control
            .iter()
            .filter_map(|e| match e {
                Domain("writer position probes", n) => Some(*n),
                _ => None,
            })
            .sum();
        assert_eq!(probes, 12 * GROUPS + extra);
        let visits = |events: &[inspect::ColumnEvent]| {
            events
                .iter()
                .filter_map(|e| match e {
                    Visit { target, rows } => Some((*target, rows.clone())),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(visits(&log), visits(&control));
        let slots = run.data.slots();
        for row in 0..4 {
            let first: Vec<_> = slots
                .iter()
                .skip(initial)
                .filter(|(_, bits)| Bits::get(bits, row))
                .take(3)
                .map(|(key, _)| key.as_ref())
                .collect();
            let left = row % 2 == 0;
            let expected = if left {
                ["c.x0", "c.m0", "c.y0"]
            } else {
                ["c.y0", "c.m0", "c.x0"]
            };
            assert_eq!(first, expected);
            let result = run.data.materialize_row(row).to_value();
            let c = result["c"].as_object().unwrap();
            assert_eq!(result, reference.data.materialize_row(row).to_value());
            assert_eq!(c["unused255"], 6 + row);
            assert_eq!(c.get("y0"), Some(&Value::Null));
            assert_eq!(c.contains_key("x1"), left);
            assert_eq!(c.contains_key("y1"), !left);
            assert_eq!(c["m1"], if left { row + 3 } else { (row + 2) * 2 });
            let sum: usize = (1..GROUPS)
                .map(|i| if left { row + 2 + i } else { (row + 2) * 2 })
                .sum();
            assert_eq!(c["total"], sum);
            if trace {
                let event = &run.events[row][1];
                assert_eq!(event.site, Site(0));
                let operands = &event.facts[0].operands;
                assert_eq!(operands.len(), 1);
                assert_eq!(operands[0].0.as_ref(), expected[0]);
                assert_eq!(operands[0].1.to_value(), c["m0"]);
            }
        }
    }

    // A single request cannot split across disjoint targets. Alternate
    // arms between evaluations, keeping the explicit repeat of both goals.
    for (trace, reverse) in [(false, false), (true, true), (false, true)] {
        let mut input = Columns::new(1).column("c.v", Column::new(Values::I64(&[2])));
        for (i, key) in flags.iter().enumerate() {
            let yes = (i % 2 == 0) != reverse;
            input = input.column(key, Column::new(Values::I64(if yes { &[1] } else { &[0] })));
        }
        inspect::record_columns();
        let actual = program.run_sync(
            Id::ROOT,
            Data::input(&input),
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced: trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        let mut probes = 0;
        let mut visits = 0;
        let mut resumed = 0;
        let mut frames = 0;
        let mut allocated = 0;
        for e in &log {
            match e {
                Domain("writer position probes", n) => probes += n,
                Domain("writer register resume", 1) => resumed += 1,
                Domain("vm frame", _) => frames += 1,
                Domain("frame storage allocated", _) => allocated += 1,
                Visit { rows, .. } => {
                    assert_eq!(rows, &[0]);
                    visits += 1;
                }
                _ => {}
            }
        }
        assert!(actual.failures[0].is_none());
        assert_eq!(resumed, GROUPS);
        assert_eq!(visits, GROUPS + 1);
        assert!(probes <= 2 * (GROUPS + 1), "{probes}");
        assert_eq!(frames, 2);
        assert_eq!(allocated, 2);
        let result = actual.data.materialize_row(0).to_value();
        let fields = result["c"].as_object().unwrap();
        for i in 1..GROUPS {
            let yes = (i % 2 == 0) != reverse;
            assert_eq!(fields.contains_key(&format!("x{i}")), yes);
            assert_eq!(fields.contains_key(&format!("y{i}")), !yes);
            assert_eq!(fields[&format!("m{i}")], if yes { 2 + i } else { 4 });
            if trace {
                let event = &actual.events[0][2 * i + 2];
                assert_eq!(event.site, Site(i));
                assert_eq!(event.facts[0].hits, [usize::from(!yes)]);
                assert_eq!(event.facts[0].operands.len(), 1);
            }
        }
    }
}

#[test]
fn resumed_choices_keep_predicate_then_writer_then_value_faults_in_root_order() {
    use crate::compiled::controls::Controls;
    use inspect::ColumnEvent::{Domain, Visit};
    let choice = |site, predicate: &str, values: [&str; 2], key: &str, target| {
        let mut step = Step::new(
            Slot(0),
            Slot(0),
            Op::Choose(Choice {
                tests: vec![
                    Test::Expr(LaneProgram::standard(predicate).unwrap().into()),
                    Test::Always,
                ],
                first: true,
                suppress: false,
                values: values
                    .into_iter()
                    .map(|v| Some(LaneProgram::standard(v).unwrap().into()))
                    .collect(),
                invalid_values: Vec::new(),
                output: Some(key.into()),
            }),
        );
        step.action.publish.mode = Write::Assign;
        step.action.needs.push(Need {
            any: vec![Condition::Hit(0), Condition::Hit(1)],
            targets: vec![Id(target)],
        });
        step.observation = Observation::Project(Site(site), vec!["x".into(), key.into()].into());
        step
    };
    let outer = choice(0, "x > 3", ["a + 1", "a - 1"], "answer", 1);
    let inner = choice(
        1,
        "x == 0 ? 1 + {} : x > 1",
        ["x == 2 ? 1 + {} : v", "v + 1"],
        "a",
        2,
    );
    let mut seed = compute(Slot(0), Slot(0), "x < 2 ? 1 + {} : x * 2", "v");
    seed.action.publish.mode = Write::Assign;
    seed.observation = Observation::Project(Site(2), vec!["x".into()].into());
    let program = Program::link(vec![body(vec![outer]), body(vec![inner]), body(vec![seed])]);
    let input = Columns::new(5).column("x", Column::new(Values::I64(&[0, 1, 2, 3, 4])));
    for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
        let evaluate = || {
            program.run_sync(
                Id::ROOT,
                Data::input(&input),
                &EvaluationContext::default(),
                Options {
                    trace,
                    enhanced,
                    ..Default::default()
                },
            )
        };
        inspect::record_columns();
        let run = evaluate();
        let log = inspect::columns();
        let control = Controls {
            separate_blocks: true,
            ..Default::default()
        }
        .run(evaluate);
        let visits = log
            .iter()
            .filter_map(|e| match e {
                Visit { target, rows } => Some((*target, rows.as_slice())),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            visits,
            [(Id(1), &[0, 1, 2, 3, 4][..]), (Id(2), &[1, 2, 3, 4][..])]
        );
        assert!(
            log.contains(&Domain("writer register resume", 3)),
            "{log:?}"
        );
        assert!(
            log.contains(&Domain("writer register resume", 2)),
            "{log:?}"
        );
        for (i, site) in [Some(1), Some(2), Some(1), None, None]
            .into_iter()
            .enumerate()
        {
            let failure = |run: &Run<'_>| run.failures[i].as_ref().map(|f| (f.site, f.stage));
            assert_eq!(failure(&run), failure(&control));
            assert_eq!(
                run.failures[i].as_ref().and_then(|f| f.site),
                site.map(Site)
            );
            if site.is_none() {
                assert_eq!(
                    run.data.materialize_row(i).to_value(),
                    control.data.materialize_row(i).to_value()
                );
            }
            if trace {
                assert_eq!(run.events[i].len(), control.events[i].len());
                for (a, b) in run.events[i].iter().zip(&control.events[i]) {
                    assert_eq!((a.site, a.failed), (b.site, b.failed));
                    assert_eq!(a.facts.len(), b.facts.len());
                    for (x, y) in a.facts.iter().zip(&b.facts) {
                        assert_eq!(x.skipped, y.skipped);
                        assert_eq!(x.hits, y.hits);
                        assert_eq!(x.passes, y.passes);
                        assert_eq!(x.operands, y.operands);
                        if !x.skipped {
                            assert_eq!(x.writes, y.writes);
                        }
                    }
                }
            }
        }
    }

    // Even a shared predecessor may draw only after its predicate.
    // Neither the gated-out first row nor the failed second row visits it.
    let mut gate = choice(0, "x > 0", ["a", "-1"], "answer", 1);
    gate.action.needs[0].any = vec![Condition::Hit(0)];
    let inner = choice(1, "x == 1 ? 1 + {} : x > 2", ["v + 1", "v - 1"], "a", 2);
    let mut draw = compute(Slot(0), Slot(0), "rand(100)", "v");
    draw.action.publish.mode = Write::Assign;
    draw.observation = Observation::Project(Site(2), vec![].into());
    let Op::Compute(c) = &draw.action.op else {
        unreachable!()
    };
    let site = c
        .program
        .lane()
        .program()
        .steps
        .iter()
        .find_map(|s| match &s.op {
            zen_expression::lane::Op::Call { draw, .. } => Some(*draw),
            _ => None,
        })
        .unwrap();
    let program = Program::link(vec![body(vec![gate]), body(vec![inner]), body(vec![draw])]);
    let fresh = || {
        EvaluationContext::batch(zen_expression::context::Pinned {
            seed: Some(139),
            ..Default::default()
        })
    };
    for trace in [false, true] {
        inspect::record_columns();
        let ctx = fresh();
        let expected = fresh();
        let run = program.run_sync(
            Id::ROOT,
            Data::input(&input),
            &ctx,
            Options {
                trace,
                enhanced: trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(!log
            .iter()
            .any(|e| matches!(e, Domain("writer register resume", _))));
        assert!(log.contains(&Visit {
            target: Id(2),
            rows: vec![2, 3, 4]
        }));
        assert_eq!(run.failures[1].as_ref().unwrap().site, Some(Site(1)));
        for i in 0..5 {
            if i >= 2 {
                let value = expected.random_int(i, site, 100).unwrap();
                assert_eq!(run.data.materialize_row(i).to_value()["v"], value);
            }
            assert_eq!(ctx.next_u64(i, site), expected.next_u64(i, site));
        }
    }

    // The same layout can carry a scalar or a structural receiver.
    // The latter rejects a borrowed leaf issue. Bind and return the
    // retained alias only for the visited row before resuming the arm.
    use crate::compiled::leaf::Leaf;
    let mut gate = choice(0, "x > 0", ["v", "null"], "answer", 1);
    gate.action.needs[0].any = vec![Condition::Hit(0)];
    let mut capture = compute(Slot(0), Slot(0), "obj", "v");
    capture.action.publish.mode = Write::Assign;
    capture.observation = Observation::Project(Site(1), vec!["obj".into()].into());
    let program = Program::link(vec![body(vec![gate]), body(vec![capture])]);
    let numeric = Column::new(Values::I64(&[5, 6]));
    let members = [("n", numeric)];
    let record = Column::new(Values::Struct {
        fields: &members,
        len: 2,
    });
    for (value, scalar) in [(numeric, true), (record, false), (numeric, true)] {
        let data = Data::from_fields(
            2,
            vec![
                ("obj".into(), Leaf::input(value, 2)),
                (
                    "x".into(),
                    Leaf::input(Column::new(Values::I64(&[0, 1])), 2),
                ),
            ],
        );
        inspect::record_columns();
        let mut run = program.run_sync(
            Id::ROOT,
            data,
            &EvaluationContext::default(),
            Options {
                trace: true,
                enhanced: true,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert_eq!(log.contains(&Domain("writer register entry", 1)), scalar);
        assert!(log.contains(&Visit {
            target: Id(1),
            rows: vec![1]
        }));
        assert!(!run.failures.any());
        run.data.isolate_output(&[]);
        assert!(run.data.materialize_row(0).to_value().get("v").is_none());
        let output = run.data.materialize_row(1);
        if scalar {
            assert_eq!(output.to_value()["answer"], 6);
        } else {
            output
                .dot("answer")
                .unwrap()
                .dot_insert("n", json!(81).into());
            assert_eq!(output.to_value()["obj"]["n"], 81);
            assert_eq!(output.to_value()["v"]["n"], 81);
            assert_eq!(run.events[1][1].facts[0].writes[0].1.to_value()["n"], 6);
        }
    }
}

#[test]
fn a_conditional_capture_stays_shared_without_an_in_program_write() {
    use inspect::ColumnEvent::*;
    let mut selected = Step::new(Slot(0), Slot(0), Op::Demand(vec![Id(1), Id(1)]));
    selected.action.gate = Some("keep".into());
    let mut capture = compute(Slot(0), Slot(0), "acct.target", "acct.copy");
    capture.action.publish.mode = Write::Assign;
    capture.observation = Observation::Project(Site(10), vec![].into());
    let program = Program::link(vec![body(vec![selected]), body(vec![capture])]);
    let input = Columns::new(3)
        .column("acct.target.n", Column::new(Values::I64(&[4, 5, 6])))
        .column("acct.unused", Column::new(Values::I64(&[7, 8, 9])))
        .column(
            "keep",
            Column::with_validity(Values::I64(&[1, 1, 1]), &[2], 0),
        );
    for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
        inspect::record_columns();
        let mut run = program.run_sync(
            Id::ROOT,
            Data::input(&input),
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced,
                ..Options::default()
            },
        );
        run.data.isolate_output(&[]);
        let log = inspect::columns();
        assert!(run.failures.iter().all(Option::is_none));
        let visit = Visit {
            target: Id(1),
            rows: vec![1],
        };
        assert_eq!(log.iter().filter(|e| **e == visit).count(), 1, "{log:?}");
        assert!(
            !log.iter().any(|e| matches!(e,
                Domain("record aggregate" | "receiver cells owned", n) if *n > 1
            )),
            "{log:?}"
        );
        let row = run.data.materialize_row(1);
        assert_eq!(row.to_value()["acct"]["copy"], json!({"n":5}));
        row.dot("acct.copy")
            .unwrap()
            .dot_insert("n", json!(90).into());
        assert_eq!(row.to_value()["acct"]["target"]["n"], 90);
        for i in [0, 2] {
            let inactive = run.data.materialize_row(i).to_value();
            assert!(inactive["acct"].get("copy").is_none());
            assert_eq!(inactive["acct"]["target"]["n"], 4 + i);
        }
        if trace {
            assert_eq!(
                run.events[1][0].facts[0].writes[0].1.to_value(),
                json!({"n":5})
            );
        }
    }
}

#[test]
fn repeated_native_members_use_the_last_live_value_when_binding_a_receiver() {
    use crate::compiled::leaf::Leaf;
    let n = Column::new(Values::I64(&[4, 5]));
    let child = [("n", n)];
    let record = Column::with_validity(
        Values::Struct {
            fields: &child,
            len: 2,
        },
        &[2],
        0,
    );
    let members = [("x", n), ("x", record), ("a", n), ("b", n), ("c", n)];
    for fields in [&members[..2], &members[..]] {
        let column = Column::new(Values::Struct { fields, len: 2 });
        let leaf = Leaf::input(column, 2);
        assert!(leaf.reconstructs_at("x"));
        assert!(!leaf.reconstructs_at("a"));
        let read = Data::materialize_member(&leaf, "x");
        assert_eq!(read.materialize(0).to_value(), 4);
        assert_eq!(read.materialize(1).to_value(), json!({"n":5}));
        let mut data = Data::one("base".into(), leaf);
        data.retain_object("base.x");
        let x = data.materialize_field("base.x").materialize(1);
        x.dot_insert("n", json!(99).into());
        assert_eq!(data.materialize_row(1).to_value()["base"]["x"]["n"], 99);
    }
}

#[test]
fn a_native_point_capture_preserves_item_identity_without_owning_every_list() {
    use inspect::ColumnEvent::Domain;
    use zen_expression::lane::Dictionary;
    let fields = [("n", Column::new(Values::I64(&[4, 5, 6, 7])))];
    let child = Column::new(Values::Struct {
        fields: &fields,
        len: 4,
    });
    let items = Column::new(Values::List {
        offsets: &[0, 2, 4],
        child: Dictionary::Column(&child),
    });
    let input = Columns::new(2).column("items", items);
    for expression in ["items[0]", "items[0].n", "len(items)", "map(items, #.n)"] {
        let mut capture = compute(Slot(0), Slot(1), expression, "a");
        capture.action.publish.mode = Write::Patch;
        let program = Program::link(vec![body(vec![capture])]);
        for trace in [false, true] {
            inspect::record_columns();
            let mut run = program.run_sync(
                Id::ROOT,
                Data::input(&input),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Options::default()
                },
            );
            run.data.isolate_output(&[]);
            let log = inspect::columns();
            assert!(run.failures.iter().all(Option::is_none), "{expression}");
            assert!(
                !log.iter()
                    .any(|e| matches!(e, Domain("receiver cells owned", _))),
                "{expression} {log:?}"
            );
            let point = expression == "items[0]";
            assert_eq!(
                log.contains(&Domain("native item receivers", 2)),
                point,
                "{expression} {log:?}"
            );
            if point {
                let row = run.data.materialize_row(1);
                row.dot("a").unwrap().dot_insert("n", json!(90).into());
                assert_eq!(row.to_value()["items"][0]["n"], 90);
                assert_eq!(input.row(1).to_value()["items"][0]["n"], 6);
            }
        }
    }
}

#[test]
fn demanded_siblings_preserve_an_earlier_capture_only_on_active_rows() {
    use inspect::ColumnEvent::*;
    let mut selected = Step::new(Slot(0), Slot(0), Op::Demand(vec![Id(1), Id(1)]));
    selected.action.gate = Some("keep".into());
    let siblings = Step::new(Slot(0), Slot(0), Op::Demand(vec![Id(2), Id(3), Id(3)]));
    let mut capture = compute(Slot(0), Slot(0), "acct.target", "acct.copy");
    capture.action.publish.mode = Write::Assign;
    capture.observation = Observation::Project(Site(10), vec![].into());
    let mut change = compute(
        Slot(0),
        Slot(0),
        "v = acct.target; v.n = acct.seed; v.n",
        "acct.fee",
    );
    change.action.publish.mode = Write::Assign;
    change.observation = Observation::Project(Site(20), vec![].into());
    let program = Program::link(vec![
        body(vec![selected]),
        body(vec![siblings]),
        body(vec![capture]),
        body(vec![change]),
    ]);
    let nulls = vec![Variable::Null; 4];
    let input = Columns::new(4)
        .column(
            "acct.target.code",
            Column::with_validity(Values::I64(&[4, 5, 6, 7]), &[3], 0),
        )
        .column("acct.seed", Column::new(Values::I64(&[1, 2, 3, 4])))
        .column(
            "acct.target.n",
            Column::with_validity(Values::Any(&nulls), &[7], 0),
        )
        .column(
            "keep",
            Column::with_validity(Values::I64(&[1, 1, 1, 1]), &[2], 0),
        );
    for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
        inspect::record_columns();
        let mut run = program.run_sync(
            Id::ROOT,
            Data::input(&input),
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced,
                ..Options::default()
            },
        );
        run.data.isolate_output(&[]);
        let log = inspect::columns();
        assert!(run.failures.iter().all(Option::is_none));
        for target in [Id(1), Id(2), Id(3)] {
            let visit = Visit {
                target,
                rows: vec![1],
            };
            assert_eq!(log.iter().filter(|e| **e == visit).count(), 1, "{log:?}");
        }
        assert!(
            !log.iter().any(
                |e| matches!(e, Domain("record aggregate" | "receiver cells owned", n) if *n > 1)
            ),
            "{log:?}"
        );
        let row = run.data.materialize_row(1);
        assert_eq!(row.to_value()["acct"]["copy"], json!({"code":5,"n":2}));
        row.dot_insert("acct.copy.n", json!(90).into());
        assert_eq!(row.to_value()["acct"]["target"], json!({"code":5,"n":90}));
        let render = |i| serde_json::to_string(&run.data.materialize_row(i)).unwrap();
        assert_eq!(
            render(0),
            r#"{"acct":{"target":{"code":4,"n":null},"seed":1}}"#
        );
        assert_eq!(render(2), r#"{"acct":{"seed":3,"target":{"n":null}}}"#);
        assert_eq!(render(3), r#"{"acct":{"seed":4}}"#);
        if trace {
            assert!(
                run.events[0].is_empty() && run.events[2].is_empty() && run.events[3].is_empty()
            );
            let before = &run.events[1][0];
            assert_eq!(before.site, Site(10));
            assert_eq!(
                before.facts[0].writes[0].1.to_value(),
                json!({"code":5,"n":null})
            );
        }
    }
}

#[test]
fn nested_demand_preserves_sparse_insertion_order_and_explicit_null() {
    use inspect::ColumnEvent::*;
    let mut selected = Step::new(Slot(0), Slot(0), Op::Demand(vec![Id(1), Id(1)]));
    selected.action.gate = Some("keep".into());
    let mut fee = compute(Slot(0), Slot(0), "null", "fee");
    fee.action.publish.mode = Write::Assign;
    fee.observation = Observation::Project(Site(10), vec![].into());
    let mut double = compute(Slot(0), Slot(0), "v * 2", "res");
    double.action.publish.mode = Write::Assign;
    double.observation = Observation::Project(Site(20), vec!["v".into()].into());
    let program = Program::link(vec![
        body(vec![selected]),
        body(vec![
            Step::new(Slot(0), Slot(0), Op::Demand(vec![Id(2)])),
            fee,
        ]),
        body(vec![double]),
    ]);
    let input = Columns::new(3)
        .column(
            "fee",
            Column::with_validity(Values::I64(&[8, 8, 8]), &[1], 0),
        )
        .column("v", Column::new(Values::I64(&[1, 2, 3])))
        .column("cold", Column::new(Values::I64(&[4, 5, 6])))
        .column(
            "keep",
            Column::with_validity(Values::I64(&[1, 1, 1]), &[5], 0),
        );
    for trace in [false, true] {
        let data = Data::input(&input);
        let cold = data.materialize_field("cold");
        inspect::record_columns();
        let run = program.run_sync(
            Id::ROOT,
            data,
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced: trace,
                ..Options::default()
            },
        );
        let events = inspect::columns();
        assert!(run.failures.iter().all(Option::is_none));
        assert!(cold.same(&run.data.materialize_field("cold")));
        for target in [Id(1), Id(2)] {
            let visit = Visit {
                target,
                rows: vec![0, 2],
            };
            assert_eq!(
                events.iter().filter(|e| *e == &visit).count(),
                1,
                "{events:?}"
            );
        }
        assert!(events.contains(&WriterInput {
            keys: vec!["v".into()],
            rows: 2
        }));
        assert!(!events
            .iter()
            .any(|e| matches!(e, Domain("writer scanned fields", _))));
        let render = |row| serde_json::to_string(&run.data.materialize_row(row)).unwrap();
        assert_eq!(render(0), r#"{"fee":null,"v":1,"cold":4,"keep":1,"res":2}"#);
        assert_eq!(render(1), r#"{"v":2,"cold":5}"#);
        assert_eq!(render(2), r#"{"v":3,"cold":6,"keep":1,"res":6,"fee":null}"#);
        if trace {
            assert!(run.events[1].is_empty());
            assert_eq!(
                run.events[2].iter().map(|e| e.site).collect::<Vec<_>>(),
                [Site(20), Site(10)]
            );
            assert_eq!(run.events[2][0].facts[0].operands[0].1.to_value(), 3);
        }
    }
}

#[test]
fn sparse_member_partitions_return_only_the_collection_to_the_writer() {
    use crate::compiled::leaf::Leaf;
    use inspect::ColumnEvent::*;
    use zen_expression::lane::Dictionary;

    let mut first = Step::new(Slot(0), Slot(0), Op::Demand(vec![Id(1)]));
    first.action.gate = Some("first".into());
    let mut member = compute(Slot(0), Slot(0), "cap.n * 2", "cap.rate");
    member.observation = Observation::Project(Site(0), vec![].into());
    member.action.publish.mode = Write::Assign;
    member.action.map = Some(Map {
        path: "caps".into(),
        name: Some("cap".into()),
        singleton: true,
        ..Default::default()
    });
    let program = Program::link(vec![
        body(vec![
            first,
            Step::new(Slot(0), Slot(0), Op::Demand(vec![Id(1)])),
        ]),
        body(vec![member]),
    ]);
    let fields = [("n", Column::new(Values::I64(&[0, 85, 86])))];
    let items = Column::new(Values::Struct {
        fields: &fields,
        len: 3,
    });
    let input = Columns::new(3)
        .column(
            "first",
            Column::with_validity(Values::I64(&[1, 1, 1]), &[1], 0),
        )
        .column(
            "caps",
            Column::new(Values::List {
                offsets: &[0, 1, 1, 3],
                child: Dictionary::Column(&items),
            }),
        );
    for mixed in [false, true] {
        let mut data = Data::input(&input);
        // The same empty list arrives either from the original column
        // or from a different source after an earlier sparse store.
        if mixed {
            data.write_rows("caps".into(), &[1], Leaf::Any(Rc::from([json!([]).into()])));
        }
        let result = Leaf::Any(Rc::from([
            json!([0]).into(),
            json!([]).into(),
            json!([]).into(),
        ]));
        data.write("probe.result".into(), result.clone());
        data.order = Some(vec![
            ("first".into(), Rc::from([1])),
            ("probe.result".into(), Rc::from([5])),
            ("caps".into(), Rc::from([7])),
            ("probe.result".into(), Rc::from([2])),
        ]);
        inspect::record_columns();
        let run = program.run_sync(
            Id::ROOT,
            data,
            &EvaluationContext::default(),
            Options::default(),
        );
        let events = inspect::columns();
        assert!(run.failures.iter().all(Option::is_none));
        let visits: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Visit {
                    target: Id(1),
                    rows,
                } => Some(rows.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(visits, [vec![0], vec![1, 2]]);
        let parts: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Domain("list parent partition", n) => Some(*n),
                _ => None,
            })
            .collect();
        assert_eq!(parts, if mixed { vec![1, 1] } else { vec![] }, "{events:?}");
        assert!(
            events.contains(&WriterReturn {
                keys: vec!["caps".into()],
                rows: 2
            }),
            "{events:?}"
        );
        assert!(result.same(&run.data.materialize_field("probe.result")));
        let render = |row| serde_json::to_string(&run.data.materialize_row(row)).unwrap();
        assert_eq!(
            render(0),
            r#"{"first":1,"probe":{"result":[0]},"caps":[{"n":0,"rate":0}]}"#
        );
        assert_eq!(render(1), r#"{"caps":[],"probe":{"result":[]}}"#);
        assert_eq!(
            render(2),
            r#"{"probe":{"result":[]},"caps":[{"n":85,"rate":170},{"n":86,"rate":172}]}"#
        );
    }
}

#[test]
fn projected_observations_follow_parent_selections_child_masks_and_wave_returns() {
    use crate::compiled::controls::Controls;
    use inspect::ColumnEvent::*;
    let mut call = Step::new(Slot(1), Slot(2), Op::Call(Id(1)));
    call.observation = Observation::Transition(Site(2));
    call.action.src = Source::Join(vec![route(Slot(1), 0)]);
    call.action.publish.path = Some("result.box".into());
    let mut merge = joined(vec![Slot(2).into(), Slot(3).into()], Slot(4));
    merge.observation = Observation::Transition(Site(4));
    let program = Program::link(vec![
        body(vec![
            split(Slot(0), Slot(1), true, &["x != 0"]),
            call,
            compute(Slot(2), Slot(3), "result.box.score", "total"),
        ]),
        body(vec![
            split(Slot(0), Slot(1), true, &["x > 0", ""]),
            patch(route(Slot(1), 0), Slot(2), "x + 10", "score"),
            patch(route(Slot(1), 1), Slot(3), "x - 10", "score"),
            merge,
        ]),
    ]);
    let nulls = [
        Variable::Null,
        Variable::Null,
        Variable::Null,
        Variable::Null,
    ];
    let input = Columns::new(4)
        .column("first", Column::new(Values::I64(&[10, 11, 12, 13])))
        .column("x", Column::new(Values::I64(&[-1, 0, 2, -3])))
        .column(
            "last",
            Column::with_validity(Values::Any(&nulls), &[0b1001], 0),
        );
    for settings in [
        Controls::default(),
        Controls {
            separate_blocks: true,
            ..Default::default()
        },
        Controls {
            row_children: true,
            ..Default::default()
        },
    ] {
        settings.run(|| {
            for trace in [false, true] {
                inspect::record_columns();
                let run = program.run_sync(
                    Id::ROOT,
                    Data::input(&input),
                    &EvaluationContext::default(),
                    Options {
                        trace,
                        ..Default::default()
                    },
                );
                let log = inspect::columns();
                let mut bound = 0usize;
                for event in &log {
                    match event {
                        CallInput { keys, rows } => {
                            assert_eq!(keys, &vec![Key::from("x")]);
                            bound += rows;
                        }
                        CallReturn { keys, rows: 3 } => {
                            assert_eq!(keys, &vec![Key::from("result.box.score")]);
                        }
                        _ => {}
                    }
                }
                assert_eq!(bound, 3, "{log:?}");
                assert!(run.failures.iter().all(Option::is_none));
                for (row, score) in [(0, -11), (2, 12), (3, -13)] {
                    assert_eq!(
                        run.data.materialize_row(row).to_value(),
                        json!({"total":score})
                    );
                    if trace {
                        let mut reader = Reader::default();
                        let call = &run.events[row][1];
                        let child = &call.facts[0].children;
                        let source = input.row(row);
                        let render = |v: &Variable| serde_json::to_string(v).unwrap();
                        assert_eq!(render(&reader.get(&call.input)), render(&source));
                        assert_eq!(render(&reader.get(&child[0].input)), render(&source));
                        source.dot_insert("score", json!(score).into());
                        assert_eq!(
                            render(&reader.get(&child.last().unwrap().input)),
                            render(&source)
                        );
                        let expected = Variable::empty_object();
                        expected.dot_insert("result.box", source);
                        assert_eq!(render(&reader.get(&call.output)), render(&expected));
                        assert_eq!(
                            render(&reader.get(&run.events[row][2].input)),
                            render(&expected)
                        );
                    }
                }
                if trace {
                    assert_eq!(run.events[1].len(), 1);
                }
            }
        });
    }
}

#[test]
fn mixed_siblings_share_one_selector_and_keep_observations_in_parent_order() {
    use inspect::ColumnEvent::*;
    let call = |dst| Step::new(Slot(0), Slot(dst), Op::Call(Id(1)));
    let mut second = call(2);
    second.observation = Observation::Transition(Site(2));
    let mut last = call(3);
    last.observation = Observation::Project(Site(3), vec!["answer".into()].into());
    let p = Program::link(vec![
        body(vec![call(1), second, last]),
        body(vec![compute(
            Slot(0),
            Slot(1),
            "flag > 0 ? record : {v: record.v + 100}",
            "answer",
        )]),
    ]);
    let flags = [0, 1, 1, 0, 1];
    let cells: Vec<_> = (0..5).map(|i| Variable::from(json!({"v":i}))).collect();
    let input = Columns::new(5)
        .column("flag", Column::new(Values::I64(&flags)))
        .column("record", Column::new(Values::Any(&cells)));
    for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
        inspect::record_columns();
        let run = p.run_sync(
            Id::ROOT,
            Data::input(&input),
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        let work: Vec<_> = log
            .iter()
            .filter_map(|e| match e {
                CallInput { rows, .. } => Some(*rows),
                _ => None,
            })
            .collect();
        assert_eq!(work, [5, 2, 2], "{log:?}");
        assert_eq!(log.iter().filter(|e| **e == Reuse(3)).count(), 2);
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("child return positions", 5))
                .count(),
            1
        );
        assert!(!run.failures.any(), "{:?}", run.failures);
        for (row, flag) in flags.into_iter().enumerate() {
            let answer = json!({"v": if flag == 0 {row + 100} else {row}});
            let expected = json!({"answer":answer});
            assert_eq!(run.data.materialize_row(row).to_value(), expected);
            if trace {
                let events = &run.events[row];
                assert_eq!(events.len(), 2);
                assert_eq!(events[0].output.to_value(), expected);
                for (index, event) in events.iter().enumerate() {
                    assert_eq!(event.site, Site(index + 2));
                    let f = &event.facts[0];
                    assert_eq!(f.reused, flag != 0);
                    assert_eq!(f.children.len(), 1);
                    assert_eq!(f.children[0].output.to_value(), expected);
                }
                let captured = &events[1].facts[0].operands;
                assert_eq!(captured.len(), usize::from(enhanced));
                if enhanced {
                    assert_eq!(captured[0].1.to_value(), answer);
                }
            }
        }
    }
}

#[test]
fn a_cached_sibling_never_substitutes_a_different_wave() {
    use crate::compiled::controls::Controls;
    let program = Program::link(vec![
        body(vec![
            Step::new(Slot(0), Slot(1), Op::Call(Id(1))),
            Step::new(Slot(0), Slot(2), Op::Call(Id(1))),
        ]),
        body(vec![compute(Slot(0), Slot(1), "price * 2", "answer")]),
    ]);
    let input = Columns::new(2).column("price", Column::new(Values::I64(&[3, 9])));
    for row_children in [false, true] {
        Controls {
            row_children,
            ..Controls::default()
        }
        .run(|| {
            let run = program.run_sync(
                Id::ROOT,
                Data::input(&input),
                &EvaluationContext::default(),
                Options::default(),
            );
            assert_eq!(run.laned, if row_children { 4 } else { 1 });
            assert_eq!(run.data.materialize_row(0).to_value(), json!({"answer":6}));
            assert_eq!(run.data.materialize_row(1).to_value(), json!({"answer":18}));
        });
    }
}

#[test]
fn ordered_stitched_lists_with_identical_offsets_keep_their_own_children() {
    use crate::compiled::leaf::{Leaf, Records};
    use inspect::ColumnEvent::Domain as Movement;
    let list = |x| {
        Leaf::Records(Rc::new(Records::new(
            1,
            vec![0, 2],
            vec![1],
            vec![(
                "x".into(),
                Leaf::Any(Rc::from([json!(x).into(), json!(x + 1).into()])),
                Rc::from([3]),
            )],
            None,
        )))
    };
    for ordered in [false, true] {
        let mut step = compute(Slot(0), Slot(1), "x + 1", "result");
        step.ordered = ordered;
        step.action.map = Some(Map {
            path: "items".into(),
            ..Default::default()
        });
        let program = Program::link(vec![body(vec![step])]);
        let input = Data::one(
            "items".into(),
            Leaf::stitched(vec![list(3), list(100)], Rc::from([(1, 0), (0, 0), (1, 0)])),
        );
        inspect::record_columns();
        let run = program.run_sync(
            Id::ROOT,
            input,
            &EvaluationContext::default(),
            Options::default(),
        );
        assert!(run.failures.iter().all(Option::is_none));
        for (row, x) in [100, 3, 100].into_iter().enumerate() {
            assert_eq!(
                run.data.materialize_row(row).to_value(),
                json!([{"result":x + 1},{"result":x + 2}])
            );
        }
        let log = inspect::columns();
        let calls: Vec<_> = log
            .iter()
            .filter_map(|e| match e {
                Movement("list field issue", rows) => Some(*rows),
                _ => None,
            })
            .collect();
        if ordered {
            assert_eq!(calls, [3, 3], "{log:?}");
            assert!(!log
                .iter()
                .any(|e| matches!(e, Movement("list parent partition", _))));
        } else {
            assert_eq!(calls, [4, 2], "{log:?}");
            assert!(log.contains(&Movement("list parent partition", 2)));
            assert!(!log
                .iter()
                .any(|e| matches!(e, Movement("list dynamic fields", _))));
        }
    }
}

#[test]
fn short_native_struct_spans_draw_once_and_stop_at_the_first_logical_fault() {
    use inspect::ColumnEvent::Domain as Work;
    use zen_expression::context::Pinned;

    // The second struct lies beyond len but still has x. The third
    // decodes to {x:null} and faults. Never draw for the fourth.
    let fields = [("x", Column::new(Values::I64(&[1, 1])))];
    let item = Column::new(Values::Struct {
        fields: &fields,
        len: 1,
    });
    let list = Column::new(Values::List {
        offsets: &[0, 1, 4, 4],
        child: (&item).into(),
    });
    let coded = Column::new(Values::Dict {
        keys: &[1, 0, 2, -1, 6],
        values: (&list).into(),
    });
    let groups = [("items", coded)];
    let group = Column::new(Values::Struct {
        fields: &groups,
        len: 5,
    });
    let input = Columns::new(5).column(
        "groups",
        Column::new(Values::List {
            offsets: &[0, 1, 2, 3, 4, 5],
            child: (&group).into(),
        }),
    );
    let mut outer = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    outer.observation = Observation::Transition(Site(0));
    outer.action.map = Some(Map {
        path: "groups".into(),
        ..Default::default()
    });
    let mut inner = compute(Slot(0), Slot(1), "x == null ? 1 + {} : rand(100)", "result");
    inner.action.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    let Op::Compute(code) = &inner.action.op else {
        unreachable!()
    };
    let site = code
        .program
        .lane()
        .program()
        .steps
        .iter()
        .find_map(|s| match &s.op {
            zen_expression::lane::Op::Call { draw, .. } => Some(*draw),
            _ => None,
        })
        .expect("draw site");
    let program = Program::link(vec![body(vec![outer]), body(vec![inner])]);
    let fresh = || {
        EvaluationContext::batch(Pinned {
            seed: Some(43),
            ..Default::default()
        })
    };
    for trace in [false, true] {
        let context = fresh();
        let reference = fresh();
        let rows = [5, 1, 8, 3, 7];
        inspect::record_columns();
        let run = program.run_sync(
            Id::ROOT,
            Data::input(&input),
            &context.rows(&rows),
            Options {
                trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(
            log.contains(&Work("list ordinals beyond child", 3)),
            "{log:?}"
        );
        assert_eq!(
            run.failures.iter().map(Option::is_some).collect::<Vec<_>>(),
            [true, false, false, true, false],
            "trace={trace}, result={:?}, events={log:?}",
            run.data.materialize_row(0).to_value()
        );
        assert_eq!(
            run.failures[0]
                .as_ref()
                .unwrap()
                .child
                .as_ref()
                .unwrap()
                .site,
            Some(Site(1))
        );
        assert!(matches!(
            &run.failures[3].as_ref().unwrap().reason,
            Reason::InvalidList
        ));
        let issued: usize = log
            .iter()
            .filter_map(|event| match event {
                Work("list item streams", n) => Some(*n),
                _ => None,
            })
            .sum();
        assert_eq!(issued, 5 + 3, "{log:?}");
        for (row, root) in rows.into_iter().enumerate() {
            for i in 0..3 {
                let expected = reference.at(root).item(0).item(i);
                if row < 2 && i == 0 {
                    expected.next_u64(0, site);
                }
                assert_eq!(
                    context.at(root).item(0).item(i).next_u64(0, site),
                    expected.next_u64(0, site),
                    "parent {row}, item {i}"
                );
            }
        }
    }
}

#[test]
fn mapped_draws_keep_sparse_ancestors_and_stop_at_a_failed_ordinal() {
    use inspect::ColumnEvent::Domain as Movement;
    use zen_expression::context::Pinned;
    let mut outer = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    outer.action.map = Some(Map {
        path: "groups".into(),
        ..Default::default()
    });
    let mut inner = Step::new(Slot(0), Slot(1), Op::Call(Id(2)));
    inner.action.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    let draw = compute(Slot(0), Slot(1), "x > 0 ? rand(100) : 1 + {}", "result");
    let Op::Compute(code) = &draw.action.op else {
        unreachable!()
    };
    let site = code
        .program
        .lane()
        .program()
        .steps
        .iter()
        .find_map(|s| match &s.op {
            zen_expression::lane::Op::Call { draw, .. } => Some(*draw),
            _ => None,
        })
        .unwrap();
    let program = Program::link(vec![body(vec![outer]), body(vec![inner]), body(vec![draw])]);
    for f in &program.functions[..2] {
        let plan = &f.code[0].step.plan;
        assert_eq!(plan.waves, plan::Waves::ItemStreams);
        assert_eq!(plan.partition, plan::Partition::Whole);
    }
    let fresh = || {
        EvaluationContext::batch(Pinned {
            seed: Some(42),
            ..Default::default()
        })
    };
    for trace in [true, false] {
        let context = fresh();
        let expected = fresh();
        let rows = Data::whole(vec![
            json!({"groups":[{"items":[]},{"items":[{"x":1},{"x":1}]}]}).into(),
            json!({"groups":[{"items":[{"x":1},{"x":0},{"x":1}]},{"items":[{"x":1}]}]}).into(),
            json!({"groups":[]}).into(),
        ]);
        inspect::record_columns();
        let output = program.run_sync(
            Id::ROOT,
            rows,
            &context.rows(&[5, 3, 9]),
            Options {
                trace,
                ..Default::default()
            },
        );
        assert_eq!(
            output
                .failures
                .iter()
                .map(Option::is_some)
                .collect::<Vec<_>>(),
            [false, true, false]
        );
        let log = inspect::columns();
        let streams: usize = log
            .iter()
            .filter_map(|e| match e {
                Movement("list item streams", rows) => Some(*rows),
                _ => None,
            })
            .sum();
        // Three outer calls, two inner items per active list. The third
        // item and second group of the failed request never execute.
        assert_eq!(streams, 7, "{log:?}");
        for (row, group, item, drew) in [
            (5, 1, 0, true),
            (5, 1, 1, true),
            (3, 0, 0, true),
            (3, 0, 1, false),
            (3, 0, 2, false),
            (3, 1, 0, false),
        ] {
            let reference = expected.at(row).item(group).item(item);
            if drew {
                reference.next_u64(0, site);
            }
            assert_eq!(
                context.at(row).item(group).item(item).next_u64(0, site),
                reference.next_u64(0, site),
                "request {row} group {group} item {item}"
            );
        }
    }
}

#[test]
fn sparse_native_map_issues_one_shared_lane_index_for_two_projected_fields() {
    use inspect::ColumnEvent::Domain as Movement;
    use zen_expression::lane::Dictionary;
    let fields = [
        ("x", Column::new(Values::I64(&[5, 10, 999, 30]))),
        ("y", Column::new(Values::I64(&[1, 2, 999, 4]))),
    ];
    let items = Column::new(Values::Struct {
        fields: &fields,
        len: 4,
    });
    let rows = Columns::new(3).column(
        "items",
        Column::new(Values::List {
            offsets: &[0, 2, 3, 4],
            child: Dictionary::Column(&items),
        }),
    );
    let mut step = compute(Slot(0), Slot(1), "x + y", "sum");
    step.action.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    let program = Program::link(vec![body(vec![step])]);
    for sparse in [false, true] {
        let mut data = Data::input(&rows);
        if sparse {
            data = data.pick(&Rc::from([2, 0, 2]));
        }
        inspect::record_columns();
        let output = program.run_sync(
            Id::ROOT,
            data,
            &EvaluationContext::default(),
            Options::default(),
        );
        let events = inspect::columns();
        assert!(output.failures.iter().all(Option::is_none));
        assert!(events.contains(&Movement("list field issue", 4)));
        for op in ["list source starts", "list lane keys"] {
            assert_eq!(
                events
                    .iter()
                    .filter(|e| matches!(e, Movement(name, _) if *name == op))
                    .count(),
                usize::from(sparse),
                "{events:?}"
            );
        }
        assert!(
            !events.iter().any(|e| matches!(
                e,
                Movement(
                    "list dense indices"
                        | "list dense records"
                        | "list item streams"
                        | "list cell output"
                        | "list item handles",
                    _
                )
            )),
            "{events:?}"
        );
        if sparse {
            assert_eq!(
                output.data.materialize_row(0).to_value(),
                json!([{"sum":34}])
            );
            assert_eq!(
                output.data.materialize_row(1).to_value(),
                json!([{"sum":6},{"sum":12}])
            );
            assert_eq!(
                output.data.materialize_row(2).to_value(),
                json!([{"sum":34}])
            );
        }
    }
}

#[test]
fn reordered_members_reopen_as_columns_before_a_second_map() {
    use crate::compiled::leaf::Leaf;
    use inspect::ColumnEvent::Domain as Movement;
    let item = |keys: [&str; 2]| {
        let obj = Variable::empty_object();
        for key in keys {
            obj.dot_insert(key, json!(if key == "a" { 3 } else { 7 }).into());
        }
        obj
    };
    let input = Data::one(
        "items".into(),
        Leaf::Any(Rc::from([
            Variable::from_array(vec![item(["a", "b"]), item(["b", "a"])]),
            Variable::from_array(vec![item(["a", "b"])]),
        ])),
    );
    let mut first = Step::new(Slot(0), Slot(1), Op::Copy);
    first.action.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    first.action.publish.path = Some("items".into());
    let mut second = compute(Slot(1), Slot(2), "a + b", "sum");
    second.action.map = first.action.map.clone();
    second.action.publish.mode = Write::Patch;
    second.action.publish.path = first.action.publish.path.clone();
    let program = Program::link(vec![body(vec![first, second])]);
    inspect::record_columns();
    let result = program.run_sync(
        Id::ROOT,
        input,
        &EvaluationContext::default(),
        Options::default(),
    );
    let log = inspect::columns();
    assert!(result.failures.iter().all(Option::is_none));
    assert_eq!(
        log.iter()
            .filter(|e| matches!(e, Movement("list field issue", 3)))
            .count(),
        2
    );
    assert_eq!(
        log.iter()
            .filter(|e| matches!(e, Movement("list dynamic fields", 3)))
            .count(),
        1
    );
    assert!(!log
        .iter()
        .any(|e| matches!(e, Movement("list item handles", _))));
    assert_eq!(
        serde_json::to_string(&result.data.materialize_row(0)).unwrap(),
        r#"{"items":[{"a":3,"b":7,"sum":10},{"b":7,"a":3,"sum":10}]}"#
    );
}

#[test]
fn unwrapped_nested_results_retain_offsets_until_consumption() {
    use inspect::ColumnEvent::Domain as Movement;
    let mut outer = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    outer.action.map = Some(Map {
        path: "groups".into(),
        ..Default::default()
    });
    let mut inner = compute(Slot(0), Slot(1), "x + 1", "total");
    inner.action.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    let program = Program::link(vec![body(vec![outer]), body(vec![inner])]);
    inspect::record_columns();
    let result = run(
        &program,
        vec![
            json!({"groups":[{"items":[{"x":4}]},{"items":[]}]}),
            json!({"groups":[]}),
        ],
        false,
    );
    let log = inspect::columns();
    assert!(result.failures.iter().all(Option::is_none));
    assert!(log.contains(&Movement("list value output", 2)), "{log:?}");
    assert!(!log
        .iter()
        .any(|e| matches!(e, Movement("list cell output" | "list dense cells", _))));
    let (groups, failures) = Domain::open(&result.data, "", false);
    assert!(failures.is_empty());
    assert!(groups.items.materialize_field("").records().is_some());
    assert_eq!(
        result.data.materialize_row(0).to_value(),
        json!([[{"total":5}], []])
    );
    assert_eq!(result.data.materialize_row(1).to_value(), json!([]));
}

#[test]
fn segment_length_only_skips_record_payloads_until_an_item_is_read() {
    use crate::compiled::leaf::{Leaf, List, Records};
    use inspect::ColumnEvent::Domain as Movement;
    let records = Leaf::Records(Rc::new(Records::new(
        3,
        vec![0, 1, 1, 3],
        vec![7],
        vec![(
            "x".into(),
            Leaf::input(Column::new(Values::I64(&[3, 5, 7])), 3),
            Rc::from([7]),
        )],
        None,
    )));
    let list = List::leaf(records, Rc::from([0, 2, 2, 3, 3]), Rc::from([7]));
    let data = Data::one("xs".into(), list);
    let program = Program::link(vec![body(vec![compute(
        Slot(0),
        Slot(1),
        "len(xs ?? [])",
        "n",
    )])]);
    inspect::record_columns();
    let result = program.run_sync(
        Id::ROOT,
        data.clone(),
        &EvaluationContext::default(),
        Options::default(),
    );
    let log = inspect::columns();
    assert!(result.failures.iter().all(Option::is_none));
    assert!(log.contains(&Movement("list length view", 4)), "{log:?}");
    assert!(!log
        .iter()
        .any(|e| matches!(e, Movement("list dense cells" | "list dense records", _))));
    for (i, n) in [2, 0, 1, 0].into_iter().enumerate() {
        assert_eq!(result.data.materialize_row(i).to_value(), json!({"n":n}));
    }
    let both = Program::link(vec![body(vec![compute(
        Slot(0),
        Slot(1),
        "len(xs) + xs[0][0].x",
        "n",
    )])]);
    inspect::record_columns();
    let read = both.run_sync(
        Id::ROOT,
        data,
        &EvaluationContext::default(),
        Options::default(),
    );
    assert_eq!(read.data.materialize_row(0).to_value(), json!({"n":5}));
    assert_eq!(read.data.materialize_row(2).to_value(), json!({"n":6}));
    assert!(!inspect::columns()
        .iter()
        .any(|e| matches!(e, Movement("list length view", _))));
}

#[test]
fn mapped_patches_keep_records_when_an_item_acquires_a_field() {
    use crate::compiled::leaf::Leaf;
    use inspect::ColumnEvent::Domain as Movement;
    let mut step = compute(Slot(0), Slot(1), "x + 1", "n");
    step.action.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    step.action.publish = Publish {
        mode: Write::Patch,
        path: Some("items".into()),
    };
    let program = Program::link(vec![body(vec![step])]);
    let source: [Variable; 2] = [json!([{"x":1,"n":2},{"x":4}]).into(), json!([]).into()];
    inspect::record_columns();
    let result = program.run_sync(
        Id::ROOT,
        Data::one("items".into(), Leaf::Any(source.into())),
        &EvaluationContext::default(),
        Options::default(),
    );
    let log = inspect::columns();
    assert!(result.failures.iter().all(Option::is_none));
    assert!(log.contains(&Movement("packed list return", 2)), "{log:?}");
    assert!(result.data.materialize_field("items").records().is_some());
    assert_eq!(
        result.data.materialize_row(0).to_value(),
        json!({"items":[{"x":1,"n":2},{"x":4,"n":5}]})
    );
    assert_eq!(
        result.data.materialize_row(1).to_value(),
        json!({"items":[]})
    );
}

fn mapped_sibling() -> Step {
    let mut map = compute(Slot(0), Slot(1), "a ?? 0", "b");
    map.action.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    map.action.publish = Publish {
        mode: Write::Patch,
        path: Some("out".into()),
    };
    map
}

#[test]
fn compact_patch_results_classify_parents_without_opening_facts() {
    let mut step = mapped_sibling();
    step.action.op = compute(Slot(0), Slot(1), "7", "b").action.op;
    let program = Program::link(vec![body(vec![step])]);
    for (width, mixed, words) in [(66, false, 0), (4, true, 1), (68, true, 2)] {
        let mut rows = vec![json!({"items":[{"a":1},{"a":2}]}); width];
        rows[1] = json!({"items":[]});
        if mixed {
            rows[0] = json!({"items":[{"a":1},null]});
            // The two ordinary parents partition separately. The last
            // exceptional parent still reaches local index 65.
            for row in &mut rows[3..] {
                *row = json!({"items":[3,{"a":2}]});
            }
        }
        for trace in [true, false] {
            inspect::record_columns();
            let result = run(&program, rows.clone(), trace);
            let log = inspect::columns();
            assert!(!result.failures.any(), "{log:?}");
            assert_eq!(trace_units(&log, "trace fact allocations"), 0);
            assert_eq!(trace_units(&log, "trace fact slots"), 0);
            assert_eq!(
                trace_units(&log, "trace compact patch items"),
                if trace { 2 * (width - 1) } else { 0 }
            );
            assert_eq!(
                trace_units(&log, "trace patch mask words"),
                if trace { words } else { 0 }
            );
            if !trace {
                continue;
            }
            inspect::record_columns();
            for parent in 0..width {
                let event = result.events.row(parent).at(0);
                assert_eq!(event.facts.is_empty(), parent == 1);
                let exceptional = mixed && (parent == 0 || parent >= 3);
                assert_eq!(event.facts.all_records(), !exceptional);
            }
            assert!(!inspect::columns()
                .iter()
                .any(|e| matches!(e, inspect::ColumnEvent::Domain("trace fact reads", _))));
            let event = result.events.row(width - 1).at(0);
            let mut reader = Reader::default();
            for (ordinal, fact) in event.facts.iter().enumerate() {
                assert_eq!(fact.ordinal, Some(ordinal));
                assert!(fact.detail.is_none() && !fact.skipped);
                assert_eq!(
                    fact.values.observed(&mut reader).next().unwrap().to_value(),
                    7
                );
            }
        }
    }
}

#[test]
fn failed_and_ordered_patch_items_keep_their_individual_skip_flags() {
    for (expr, skipped) in [
        ("a == 0 ? 1 + {} : a", [false, true, false]),
        ("a == 0 ? 1 + {} : rand(10)", [false, true, true]),
    ] {
        let mut step = mapped_sibling();
        step.action.op = compute(Slot(0), Slot(1), expr, "b").action.op;
        let program = Program::link(vec![body(vec![step])]);
        inspect::record_columns();
        let result = run(
            &program,
            vec![json!({"items":[{"a":1},{"a":0},{"a":2}]})],
            true,
        );
        let log = inspect::columns();
        assert!(result.failures[0].is_some());
        assert!(trace_units(&log, "trace fact allocations") > 0);
        assert_eq!(trace_units(&log, "trace fact slots"), 3);
        assert_eq!(trace_units(&log, "trace compact patch items"), 0);
        let event = result.events.row(0).at(0);
        assert!(event.failed && event.facts.all_records());
        for (i, fact) in event.facts.iter().enumerate() {
            assert_eq!(fact.ordinal, Some(i));
            assert_eq!(fact.skipped, skipped[i]);
            assert!(fact.detail.is_some());
        }
    }
}

#[test]
fn prefixed_maps_reuse_the_receiver_before_collecting_the_item_patch() {
    use inspect::ColumnEvent::Domain;
    let mut map = compute(Slot(0), Slot(1), "o.k + 1", "o.k");
    map.action.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    map.action.publish = Publish {
        mode: Write::Patch,
        path: Some("out".into()),
    };
    let program = Program::link(vec![body(vec![map])]);
    let items = [
        Variable::from(json!([{"o":{"k":1,"keep":null}},{"o":{"k":4,"keep":7}}])),
        Variable::from(json!([])),
    ];
    let columns = Columns::new(2).column("items", Column::new(Values::Any(&items)));
    for trace in [false, true] {
        inspect::record_columns();
        let run = program.run_sync(
            Id::ROOT,
            Data::input(&columns),
            &EvaluationContext::default(),
            Options {
                trace,
                ..Default::default()
            },
        );
        let work = inspect::columns();
        assert!(!run.failures.any(), "{work:?}");
        assert!(
            work.contains(&Domain("member receiver merges reused", 2)),
            "{work:?}"
        );
        assert!(
            !work
                .iter()
                .any(|e| matches!(e, Domain("mapped change mask words", _))),
            "{work:?}"
        );
        assert!(
            !work
                .iter()
                .any(|e| matches!(e, Domain("object receivers opened", _))),
            "{work:?}"
        );
        let first = run.data.materialize_row(0).to_value();
        assert_eq!(first["items"], items[0].to_value());
        assert_eq!(
            first["out"],
            json!([{"o":{"k":2,"keep":null}},{"o":{"k":5,"keep":7}}])
        );
        assert_eq!(run.data.materialize_row(1).to_value()["out"], json!([]));
    }
}

#[test]
fn mapped_siblings_keep_changed_items_structural_through_folds_and_output_isolation() {
    use crate::compiled::leaf::{Json, Leaf};
    use inspect::ColumnEvent::Domain as Work;

    let mut read = Step::compute(
        Slot(1),
        Slot(2),
        LaneProgram::compile_many(
            &[
                ("n", "len(out)"),
                ("nn", "count(out, #.a == null)"),
                ("s", "sum(map(out, type(#.a) == 'number' ? #.a : 0))"),
            ],
            true,
        )
        .unwrap(),
        vec!["n".into(), "nn".into(), "s".into()],
    );
    read.action.publish.mode = Write::Patch;
    read.observation = Observation::Transition(Site(2));
    let program = Program::link(vec![body(vec![mapped_sibling(), read])]);
    assert!(program.functions[0].code[0].step.plan.item_return.is_some());
    for trace in [false, true] {
        let keep = Variable::from(json!({"a":2,"b":2}));
        let original = Variable::from_array(vec![
            keep.clone(),
            json!({"a":7,"b":90}).into(),
            json!({}).into(),
            json!({"a":null,"b":"x"}).into(),
        ]);
        let reversed = Variable::empty_object();
        reversed.dot_insert("b", json!(4).into());
        reversed.dot_insert("a", json!(3).into());
        let input = Leaf::Any(Rc::from([
            original.clone(),
            json!([]).into(),
            Variable::from_array(vec![keep.clone(), reversed]),
        ]));
        inspect::record_columns();
        let mut run = program.run_sync(
            Id::ROOT,
            Data::one("items".into(), input),
            &EvaluationContext::default(),
            Options {
                trace,
                ..Default::default()
            },
        );
        run.data.isolate_output(&["$nodes"]);
        let log = inspect::columns();
        assert!(!run.failures.any(), "{log:?}");
        assert!(
            log.contains(&Work("mapped source items forwarded", 4)),
            "{log:?}"
        );
        assert!(log.contains(&Work("mapped change bits", 4)), "{log:?}");
        assert!(
            log.contains(&Work("mapped change mask words", 1)),
            "{log:?}"
        );
        assert!(
            !log.iter().any(|e| matches!(
                e,
                Work("mapped items compared" | "list comparison items", _)
            )),
            "{log:?}"
        );
        assert!(log.contains(&Work("mapped items retained", 2)), "{log:?}");
        assert!(
            log.contains(&Work("list receiver fields read", 2)),
            "{log:?}"
        );
        if !trace {
            assert_eq!(
                log.iter()
                    .filter(|e| matches!(e, Work("transfer captured items", 2)))
                    .count(),
                2,
                "{log:?}"
            );
            assert!(
                log.contains(&Work("output containers copied", 2)),
                "{log:?}"
            );
            assert!(
                log.contains(&Work("output container slots copied", 4)),
                "{log:?}"
            );
            assert!(
                !log.iter().any(|e| matches!(
                    e,
                    Work(
                        "record item objects"
                            | "structural receiver materialized"
                            | "list items materialized"
                            | "list dense cells"
                            | "transfer routed rows",
                        _
                    )
                )),
                "{log:?}"
            );
        }
        let list = run.data.materialize_field("out");
        assert!(matches!(&list, Leaf::List(_)), "{log:?}");
        for (row, (n, nn, sum)) in [(4, 2, 9), (0, 0, 0), (2, 0, 5)].into_iter().enumerate() {
            let value = run.data.materialize_row(row).to_value();
            assert_eq!(value["n"], n);
            assert_eq!(value["nn"], nn);
            assert_eq!(value["s"], sum);
        }
        let before = if trace {
            Some(run.events[0][0].output.to_value())
        } else {
            None
        };
        let first = run.data.materialize_row(0);
        let source = first.dot("items").unwrap().as_array().unwrap();
        source.borrow()[0].dot_insert("a", json!(42).into());
        source.borrow()[1].dot_insert("a", json!(43).into());
        let expected = json!([{"a":42,"b":2},{"a":7,"b":7},{"b":0},{"a":null,"b":0}]);
        assert_eq!(first.to_value()["out"], expected);
        let other = list.materialize(2).as_array().unwrap();
        assert_eq!(other.borrow()[0].to_value()["a"], 2);
        let changed = other.borrow()[1].as_object().unwrap();
        assert!(changed
            .borrow()
            .keys()
            .map(|key| key.as_str())
            .eq(["b", "a"]));
        assert_eq!(original.to_value()[0]["a"], 2);
        assert_eq!(original.to_value()[1]["a"], 7);
        if let Some(before) = before {
            assert_eq!(run.events[0][0].output.to_value(), before);
        }
        let mut bytes = Vec::new();
        inspect::record_columns();
        Json::of(&list).write(0, &mut bytes);
        let log = inspect::columns();
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), expected);
        assert!(
            !log.iter().any(|e| matches!(
                e,
                Work(
                    "structural receiver materialized" | "list items materialized",
                    _
                )
            )),
            "{log:?}"
        );
    }
}

#[test]
fn sibling_merge_mask_preserves_equal_items_across_unaligned_parent_spans() {
    use crate::compiled::leaf::Leaf;
    use inspect::ColumnEvent::Domain as Work;

    let mut map = mapped_sibling();
    map.action.op = compute(Slot(0), Slot(1), "a", "b").action.op;
    let program = Program::link(vec![body(vec![map])]);
    // The second nonempty span starts at item 3 and crosses bit 64.
    // A null deletes an occupied field, but does nothing to a missing one.
    let equal = [0, 3, 5, 63, 64, 69];
    let items: Vec<Variable> = (0..70)
        .map(|at| match at {
            4 => json!({"a":null,"b":null}),
            5 => json!({"a":null}),
            _ => json!({"a":2,"b":if equal.contains(&at) { 2 } else { 1 }}),
        })
        .map(Variable::from)
        .collect();
    let input = Leaf::Any(Rc::from([
        Variable::from_array(items[..3].to_vec()),
        json!([]).into(),
        Variable::from_array(items[3..].to_vec()),
    ]));
    for trace in [false, true] {
        inspect::record_columns();
        let mut run = program.run_sync(
            Id::ROOT,
            Data::one("items".into(), input.clone()),
            &EvaluationContext::default(),
            Options {
                trace,
                ..Default::default()
            },
        );
        run.data.isolate_output(&[]);
        let log = inspect::columns();
        assert!(!run.failures.any(), "{log:?}");
        assert!(
            log.contains(&Work("mapped change mask words", 2)),
            "{log:?}"
        );
        assert!(log.contains(&Work("mapped change bits", 64)), "{log:?}");
        assert!(log.contains(&Work("mapped items retained", 6)), "{log:?}");
        assert!(
            !log.iter()
                .any(|e| matches!(e, Work("mapped items compared", _))),
            "{log:?}"
        );
        for (row, start) in [(0, 0), (1, 3), (2, 3)] {
            let value = run.data.materialize_row(row);
            let before = value.dot("items").unwrap().as_array().unwrap();
            let after = value.dot("out").unwrap().as_array().unwrap();
            assert_eq!(before.borrow().len(), after.borrow().len());
            for (offset, item) in after.borrow().iter().enumerate() {
                let at = start + offset;
                if matches!(at, 4 | 5) {
                    assert!(item.dot("b").is_none());
                } else {
                    assert_eq!(item.dot("b").unwrap().to_value(), 2);
                }
                before.borrow()[offset].dot_insert("mark", json!(true).into());
                assert_eq!(item.dot("mark").is_some(), equal.contains(&at), "{at}");
                assert!(items[at].dot("mark").is_none());
            }
        }
    }
}

#[test]
fn mapped_sibling_columns_preserve_unread_slots_and_share_only_retained_items() {
    use inspect::ColumnEvent::Domain as Work;
    let program = Program::link(vec![body(vec![mapped_sibling()])]);
    for trace in [false, true] {
        let changed = Variable::empty_object();
        changed.dot_insert(
            "unread",
            Variable::Number(rust_decimal::Decimal::new(120, 2)),
        );
        changed.dot_insert("optional", Variable::Null);
        let keep = Variable::from(json!({"a":1, "b":1}));
        let input = [Variable::from_array(vec![changed.clone(), keep.clone()])];
        let original = input[0].to_value();
        let columns = Columns::new(1).column("items", Column::new(Values::Any(&input)));
        inspect::record_columns();
        let mut run = program.run_sync(
            Id::ROOT,
            Data::input(&columns),
            &EvaluationContext::default(),
            Options {
                trace,
                ..Default::default()
            },
        );
        run.data.isolate_output(&["$nodes"]);
        let log = inspect::columns();
        assert!(!run.failures.any(), "{log:?}");
        assert!(
            log.contains(&Work("mapped source items forwarded", 1)),
            "{log:?}"
        );
        let raw = |name| {
            run.data
                .materialize_field(name)
                .materialize_column()
                .variable(0)
                .as_array()
                .unwrap()
        };
        let source = raw("items");
        let result = raw("out");
        for list in [&source, &result] {
            let cells = list.borrow();
            assert_eq!(
                cells[0].dot("unread").unwrap().as_number().unwrap().scale(),
                2
            );
            assert_eq!(cells[0].dot("optional"), Some(Variable::Null));
            assert!(cells[1].dot("optional").is_none());
        }
        let first = source.borrow()[0].as_object().unwrap();
        let updated = result.borrow()[0].as_object().unwrap();
        assert!(first
            .borrow()
            .keys()
            .map(|k| k.as_str())
            .eq(["unread", "optional"]));
        assert!(updated
            .borrow()
            .keys()
            .map(|k| k.as_str())
            .eq(["unread", "optional", "b"]));
        assert!(source.borrow()[0].dot("b").is_none());
        assert_eq!(result.borrow()[0].dot("b").unwrap().to_value(), 0);
        source.borrow()[0].dot_insert("unread", json!(7).into());
        result.borrow()[0].dot_insert("optional", json!(8).into());
        assert_eq!(source.borrow()[0].dot("optional"), Some(Variable::Null));
        assert_eq!(result.borrow()[0].dot("unread"), changed.dot("unread"));
        result.borrow()[1].dot_insert("b", json!(9).into());
        assert_eq!(source.borrow()[1].dot("b").unwrap().to_value(), 9);
        assert_eq!(input[0].to_value(), original);
    }
}

#[test]
fn unread_item_aliases_reject_structural_sibling_publication_on_a_warm_layout() {
    use inspect::ColumnEvent::Domain as Work;
    let program = Program::link(vec![body(vec![mapped_sibling()])]);
    for alias in [false, true, false] {
        let item = Variable::from(json!({"unread":1}));
        let items = [Variable::from_array(vec![item.clone()])];
        let old = [if alias {
            item.clone()
        } else {
            item.deep_clone()
        }];
        let columns = Columns::new(1)
            .column("items", Column::new(Values::Any(&items)))
            .column("old", Column::new(Values::Any(&old)));
        inspect::record_columns();
        let mut run = program.run_sync(
            Id::ROOT,
            Data::input(&columns),
            &EvaluationContext::default(),
            Options::default(),
        );
        run.data.isolate_output(&[]);
        let log = inspect::columns();
        assert!(!run.failures.any(), "{log:?}");
        assert_eq!(
            log.contains(&Work("packed list return rejected", 1)),
            alias,
            "{log:?}"
        );
        assert_eq!(
            log.contains(&Work("mapped source items forwarded", 1)),
            !alias,
            "{log:?}"
        );
        assert_eq!(
            log.contains(&Work("mapped change bits", 1)),
            !alias,
            "{log:?}"
        );
        assert_eq!(
            log.contains(&Work("mapped items compared", 1)),
            alias,
            "{log:?}"
        );
        let row = run.data.materialize_row(0);
        row.dot("old")
            .unwrap()
            .dot_insert("unread", json!(4).into());
        assert_eq!(
            row.to_value()["items"][0]["unread"],
            if alias { 4 } else { 1 }
        );
        assert_eq!(row.to_value()["out"], json!([{"unread":1,"b":0}]));
        assert_eq!(item.to_value(), json!({"unread":1}));
    }
}

#[test]
fn another_patch_can_keep_an_item_of_a_fully_retained_mapped_list() {
    use crate::compiled::leaf::Leaf;
    use inspect::ColumnEvent::Domain as Work;

    let mut patch = compute(Slot(1), Slot(2), "a == 1 ? b : b + 1", "b");
    patch.action.map = Some(Map {
        path: "out".into(),
        ..Default::default()
    });
    patch.action.publish = Publish {
        mode: Write::Patch,
        path: Some("out".into()),
    };
    let program = Program::link(vec![body(vec![mapped_sibling(), patch])]);
    for trace in [false, true] {
        let original = Variable::from(json!([{"a":1,"b":1},{"a":2,"b":2}]));
        let input = Leaf::Any(Rc::from([original.clone(), json!([]).into()]));
        inspect::record_columns();
        let mut run = program.run_sync(
            Id::ROOT,
            Data::one("items".into(), input),
            &EvaluationContext::default(),
            Options {
                trace,
                ..Default::default()
            },
        );
        run.data.isolate_output(&[]);
        let log = inspect::columns();
        assert!(!run.failures.any(), "{log:?}");
        assert!(log.contains(&Work("mapped items retained", 2)), "{log:?}");
        assert!(log.contains(&Work("mapped items retained", 1)), "{log:?}");
        let row = run.data.materialize_row(0);
        let old = row.dot("items").unwrap().as_array().unwrap();
        old.borrow()[0].dot_insert("b", json!(11).into());
        old.borrow()[1].dot_insert("b", json!(12).into());
        assert_eq!(row.to_value()["out"], json!([{"a":1,"b":11},{"a":2,"b":3}]));
        assert_eq!(run.data.materialize_row(1).to_value()["out"], json!([]));
        assert_eq!(original.to_value(), json!([{"a":1,"b":1},{"a":2,"b":2}]));
    }
}

#[test]
fn member_writes_after_a_mapped_patch_reach_only_retained_item_aliases() {
    use crate::compiled::leaf::Leaf;

    let mut write = compute(Slot(1), Slot(1), "item.b + 10", "item.b");
    write.action.publish.mode = Write::Assign;
    write.observation = Observation::Project(Site(2), vec!["item.b".into()].into());
    write.action.map = Some(Map {
        path: "out".into(),
        name: Some("item".into()),
        singleton: true,
        ..Default::default()
    });
    let program = Program::link(vec![body(vec![mapped_sibling(), write])]);
    let original = Variable::from(json!([{"a":1,"b":1},{"a":3,"b":4}]));
    for trace in [false, true] {
        let input = Leaf::Any(Rc::from([original.clone(), original.clone()]));
        let run = program.run_sync(
            Id::ROOT,
            Data::one("items".into(), input),
            &EvaluationContext::default(),
            Options {
                trace,
                ..Default::default()
            },
        );
        assert!(!run.failures.any(), "{:?}", run.failures);
        for row in 0..2 {
            assert_eq!(
                run.data.materialize_row(row).to_value(),
                json!({
                    "items":[{"a":1,"b":11},{"a":3,"b":4}],
                    "out":[{"a":1,"b":11},{"a":3,"b":13}]
                })
            );
        }
        assert_eq!(original.to_value(), json!([{"a":1,"b":1},{"a":3,"b":4}]));
    }
}

#[test]
fn fused_member_operands_follow_each_publication_and_each_parent() {
    use inspect::ColumnEvent::*;
    let member = |site: Site, expr: &str, key: &str, reads: &[&str]| {
        let mut step = compute(Slot(0), Slot(0), expr, key);
        step.observation =
            Observation::Project(site, reads.iter().copied().map(Key::from).collect());
        step.action.publish.mode = Write::Assign;
        step.action.map = Some(Map {
            path: "cart.items".into(),
            name: Some("item".into()),
            singleton: true,
            ..Default::default()
        });
        step
    };
    let p = Program::link(vec![body(vec![
        member(Site(41), "item.n + 1", "item.a", &["item.n", "item.b"]),
        member(Site(42), "item.a * 2", "item.b", &["item.a", "item.b"]),
    ])]);
    let context = EvaluationContext::default();
    let evaluate = || {
        let arrays: [Variable; 3] = [
            json!([{"n":2,"b":9},{"n":4}]).into(),
            json!([]).into(),
            json!([{"n":5}]).into(),
        ];
        let data = Data::one(
            "cart.items".into(),
            crate::compiled::leaf::Leaf::Any(Rc::from(arrays)),
        );
        p.run_sync(
            Id::ROOT,
            data,
            &context,
            Options {
                trace: true,
                enhanced: true,
                ..Default::default()
            },
        )
    };
    inspect::record_columns();
    let run = evaluate();
    let log = inspect::columns();
    assert!(log.contains(&Trace("trace fused stages", 2)), "{log:?}");
    assert_eq!(
        log.iter()
            .filter(|e| matches!(e, Domain("list field issue", 3)))
            .count(),
        1
    );
    assert!(!log
        .iter()
        .any(|e| matches!(e, Trace("trace base fields" | "trace materialized row", _))));
    inspect::record_columns();
    let control = crate::compiled::controls::Controls {
        separate_blocks: true,
        ..Default::default()
    }
    .run(evaluate);
    let log = inspect::columns();
    assert!(!log
        .iter()
        .any(|e| matches!(e, Trace("trace fused stages", _))));
    assert_eq!(
        log.iter()
            .filter(|e| matches!(e, Domain("list field issue", 3)))
            .count(),
        2,
        "{log:?}"
    );
    for (row, count) in [2, 0, 1].into_iter().enumerate() {
        assert_eq!(
            run.data.materialize_row(row).to_value(),
            control.data.materialize_row(row).to_value()
        );
        assert_eq!(
            run.events[row].iter().map(|e| e.site).collect::<Vec<_>>(),
            [Site(41), Site(42)]
        );
        for (event, expected) in run.events[row].iter().zip(&control.events[row]) {
            assert_eq!(event.facts.len(), count);
            for (i, (fact, reference)) in event.facts.iter().zip(&expected.facts).enumerate() {
                assert_eq!(fact.ordinal, Some(i));
                assert_eq!(fact.operands, reference.operands);
                assert_eq!(fact.writes, reference.writes);
            }
        }
    }
    let early = &run.events[0][0].facts;
    assert_eq!(early[0].operands[1].1.to_value(), 9);
    assert_eq!(early[1].operands.len(), 1);
    assert_eq!(run.events[2][1].facts[0].operands[0].1.to_value(), 6);
    assert_eq!(run.events[2][1].facts[0].writes[0].1.to_value(), 12);
}

#[test]
fn interleaved_branch_chains_borrow_each_previous_lane_output() {
    use inspect::ColumnEvent::*;
    let mut steps = vec![split(
        Slot(0),
        Slot(1),
        true,
        &["x % 3 == 0", "x % 3 == 1", ""],
    )];
    // Deliberately interleave arms. Each replaces the prior record,
    // forbidding fusion and giving every source a separate logical event.
    let mut ends = [Slot(1); 3];
    for depth in 0..5 {
        for (arm, src) in ends.iter_mut().enumerate() {
            let dst = Slot(steps.len() + 1);
            let expression = if depth == 0 {
                format!("x + {}", arm + 1)
            } else {
                "v + 1".to_owned()
            };
            let mut stage = compute(*src, dst, &expression, "v");
            if depth == 0 {
                stage.action.src = Source::Join(vec![route(*src, arm)]);
            }
            steps.push(stage);
            *src = dst;
        }
    }
    let mut join = joined(ends.into_iter().map(Edge::from).collect(), Slot(17));
    join.observation = Observation::Transition(Site(17));
    steps.push(join);
    let program = Program::link(vec![body(steps)]);
    assert!(program.functions[0].code[0].branch.is_some());
    for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
        for start in [0, 1] {
            let numbers: Vec<i64> = (start..start + 195).collect();
            let columns = Columns::new(195).column("x", Column::new(Values::I64(&numbers)));
            let run = || {
                program.run_sync(
                    Id::ROOT,
                    Data::input(&columns),
                    &EvaluationContext::default(),
                    Options {
                        trace,
                        enhanced,
                        ..Default::default()
                    },
                )
            };
            inspect::record_columns();
            let actual = run();
            let result = actual.data.materialize_field("v");
            assert!(matches!(
                result.materialize_lane_column().values,
                Values::Scaled { .. }
            ));
            let log = inspect::columns();
            let work = |name| {
                log.iter()
                    .filter_map(|event| match event {
                        Domain(op, n) if *op == name => Some(*n),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(work("branch selection built"), [65; 3], "{log:?}");
            assert_eq!(work("branch selection reused"), [65; 12]);
            assert_eq!(work("branch rank mask reused"), [65; 15]);
            assert_eq!(work("branch partition rows"), [195], "{log:?}");
            assert_eq!(work("choice scaled destination"), [195], "{log:?}");
            for op in ["field routed rows", "woven cells", "join output mapping"] {
                assert!(work(op).is_empty(), "{op}: {log:?}");
            }
            assert_eq!(work("compact operand rows"), [65; 12]);
            assert!(work("full scatter").is_empty(), "{log:?}");
            assert_eq!(
                log.iter()
                    .filter(|e| matches!(e, Issue { rows: 65, .. }))
                    .count(),
                15
            );
            assert!(!actual.failures.any());
            let control = crate::compiled::controls::Controls {
                separate_blocks: true,
                ..Default::default()
            }
            .run(run);
            assert!(!control.failures.any());
            for (row, &n) in numbers.iter().enumerate() {
                let expected = json!({"v":n + n % 3 + 5});
                assert_eq!(actual.data.materialize_row(row).to_value(), expected);
                assert_eq!(control.data.materialize_row(row).to_value(), expected);
                if trace {
                    let observed = &actual.events[row];
                    assert_eq!(observed.len(), 7);
                    assert_eq!(control.events[row].len(), observed.len());
                    for (event, previous) in observed.iter().zip(&control.events[row]) {
                        assert_eq!(event.site, previous.site);
                        assert_eq!(event.input.to_value(), previous.input.to_value());
                        assert_eq!(event.output.to_value(), previous.output.to_value());
                        if event.site == Site(1) {
                            assert_eq!(event.facts[0].hits, previous.facts[0].hits);
                            assert_eq!(event.facts[0].passes, previous.facts[0].passes);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn masked_observations_match_separate_stages_including_failures_and_empty_arms() {
    use inspect::ColumnEvent::*;
    let mut join = joined(
        vec![Slot(2).into(), Slot(4).into(), Slot(5).into()],
        Slot(6),
    );
    join.observation = Observation::Transition(Site(6));
    let p = Program::link(vec![body(vec![
        split(Slot(0), Slot(1), true, &["x < 0", "x < 8", ""]),
        patch(route(Slot(1), 0), Slot(2), "x", "neg"),
        patch(route(Slot(1), 1), Slot(3), "x + 1", "a"),
        patch(Slot(3).into(), Slot(4), "x == 0 ? 1 + {} : a", "b"),
        patch(
            route(Slot(1), 2),
            Slot(5),
            "x > 7 ? 1 + {} : 0",
            "unreachable",
        ),
        join,
    ])]);
    let input = Columns::new(4).column("x", Column::new(Values::I64(&[1, -1, 0, 7])));
    let evaluate = || {
        p.run_sync(
            Id::ROOT,
            Data::input(&input),
            &EvaluationContext::default(),
            Options {
                trace: true,
                enhanced: true,
                ..Default::default()
            },
        )
    };
    inspect::record_columns();
    let actual = evaluate();
    let log = inspect::columns();
    assert!(log.iter().any(|e| matches!(e, Join { .. })));
    assert_eq!(log.iter().filter(|e| matches!(e, Issue { .. })).count(), 3);
    inspect::record_columns();
    let expected = crate::compiled::controls::Controls {
        separate_blocks: true,
        ..Default::default()
    }
    .run(evaluate);
    assert!(!inspect::columns()
        .iter()
        .any(|e| matches!(e, Join { .. } | Issue { .. })));
    assert_eq!(actual.failures[2].as_ref().unwrap().site, Some(Site(4)));
    assert_eq!(
        actual.events[2].iter().map(|e| e.site).collect::<Vec<_>>(),
        [Site(1), Site(3), Site(4)]
    );
    assert_eq!(actual.events[1][0].facts[0].passes, [1, 1, 1]);
    assert_eq!(actual.events[1][0].facts[0].hits, [0]);
    for (events, reference) in actual.events.iter().zip(expected.events.iter()) {
        assert_eq!(events.len(), reference.len());
        for (a, b) in events.iter().zip(reference) {
            assert_ne!(a.site, Site(5));
            assert_eq!((a.site, a.failed), (b.site, b.failed));
            assert_eq!(a.input.to_value(), b.input.to_value());
            if !a.failed {
                assert_eq!(a.output.to_value(), b.output.to_value());
            }
            assert_eq!(a.facts[0].hits, b.facts[0].hits);
            assert_eq!(a.facts[0].passes, b.facts[0].passes);
        }
    }
}

#[test]
fn traced_projection_preserves_a_linked_argument_when_the_child_only_observes_facts() {
    use inspect::ColumnEvent::*;
    let mut call = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    call.observation = Observation::Transition(Site(3));
    let mut calc = compute(Slot(0), Slot(1), "x * 2", "out");
    calc.observation = Observation::Project(Site(1), vec![].into());
    let p = Program::link(vec![body(vec![call]), body(vec![calc])]);
    let input = Columns::new(2)
        .column("x", Column::new(Values::I64(&[4, 7])))
        .column("cold", Column::new(Values::I64(&[8, 5])));
    inspect::record_columns();
    let run = p.run_sync(
        Id::ROOT,
        Data::input(&input),
        &EvaluationContext::default(),
        Options {
            trace: true,
            ..Default::default()
        },
    );
    let log = inspect::columns();
    assert!(
        log.contains(&CallInput {
            keys: vec!["x".into()],
            rows: 2
        }),
        "{log:?}"
    );
    assert_eq!(run.events[1][0].input.to_value(), json!({"x":7, "cold":5}));
    let child = &run.events[1][0].facts[0].children[0];
    assert_eq!(child.facts[0].writes[0].1.to_value(), 14);
}

#[test]
fn a_sparse_writer_redirects_hidden_aliases_only_on_visited_rows() {
    use inspect::ColumnEvent::*;
    let mut demand = Step::new(Slot(0), Slot(0), Op::Demand(vec![Id(1), Id(1)]));
    demand.action.gate = Some("selected".into());
    let mut write = compute(Slot(0), Slot(0), "amount", "a.n");
    write.action.publish.mode = Write::Assign;
    write.observation = Observation::Project(Site(0), vec![].into());
    let program = Program::link(vec![body(vec![demand]), body(vec![write])]);
    let gate = &program.functions[0].code[0].step;
    assert_eq!(gate.plan.input.direct().1, plan::Ownership::Partial);
    assert!(matches!(
        gate.binding,
        bindings::Binding::Writer(bindings::WriterSelection::Selected, _)
    ));
    let shared = Variable::from(json!({"n":0, "cold":{"keep":1}}));
    let pool = Variable::from_array(vec![shared.clone(), shared.clone()]);
    let a = vec![shared.clone(); 4];
    let lists = vec![pool.clone(); 4];
    let cold = vec![Variable::from(json!({"n":0})); 4];
    let columns = Columns::new(4)
        .column("a", Column::new(Values::Any(&a)))
        .column("pool", Column::new(Values::Any(&lists)))
        .column("other", Column::new(Values::Any(&cold)))
        .column("amount", Column::new(Values::I64(&[1, 2, 3, 4])))
        .column(
            "selected",
            Column::with_validity(Values::I64(&[1, 1, 1, 1]), &[10], 0),
        );
    for trace in [true, false] {
        let data = Data::input(&columns);
        let other = data.materialize_field("other");
        inspect::record_columns();
        let run = program.run_sync(
            Id::ROOT,
            data,
            &EvaluationContext::default(),
            Options {
                trace,
                ..Options::default()
            },
        );
        let events = inspect::columns();
        assert!(run.failures.iter().all(Option::is_none));
        assert_eq!(
            events.iter().filter(|e| matches!(e, Visit { .. })).count(),
            1
        );
        assert!(events.contains(&Visit {
            target: Id(1),
            rows: vec![1, 3]
        }));
        assert_eq!(
            events
                .iter()
                .filter(|e| **e == Domain("private receiver", 1))
                .count(),
            2
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| **e == Domain("alias ancestor", 1))
                .count(),
            2
        );
        assert!(other.same(&run.data.materialize_field("other")));
        for (row, n) in [0, 2, 0, 4].into_iter().enumerate() {
            let value = run.data.materialize_row(row);
            assert_eq!(value.to_value()["a"]["n"], n);
            let actual = value.dot("a").unwrap();
            let list = value.dot("pool").unwrap();
            let array = list.as_array().unwrap();
            let array = array.borrow();
            for member in array.iter() {
                assert!(Rc::ptr_eq(
                    &actual.as_object().unwrap(),
                    &member.as_object().unwrap()
                ));
            }
            assert_eq!(
                Rc::ptr_eq(&actual.as_object().unwrap(), &shared.as_object().unwrap()),
                n == 0
            );
            assert!(Rc::ptr_eq(
                &actual.dot("cold").unwrap().as_object().unwrap(),
                &shared.dot("cold").unwrap().as_object().unwrap()
            ));
        }
        assert_eq!(shared.to_value()["n"], 0);
    }
}

#[test]
fn intervening_alias_writes_invalidate_only_dependent_cached_calls() {
    use inspect::ColumnEvent::*;
    let program = |expr: &str| {
        let mut reader = compute(Slot(0), Slot(1), expr, "answer");
        reader.observation = Observation::Silent;
        let mut after = Step::new(Slot(0), Slot(3), Op::Call(Id(1)));
        after.observation = Observation::Project(Site(3), vec![].into());
        Program::link(vec![
            body(vec![
                Step::new(Slot(0), Slot(1), Op::Call(Id(1))),
                compute(Slot(0), Slot(2), "v = a; v.n = 9; v.n", "changed"),
                after,
            ]),
            body(vec![reader]),
        ])
    };
    let value = program("price.n + 1");
    let fault = program("price.n == 9 ? 1 + {} : price.n + 1");
    let original = Variable::from(json!({"n":3}));
    // Share one physical handle across requests. Its aliases are local
    // to each request. Retire exactly the dependent rows, even in a mix.
    for aliases in [&[false][..], &[true], &[false, true, false]] {
        let a = vec![original.clone(); aliases.len()];
        let price: Vec<_> = aliases
            .iter()
            .map(|&shared| {
                if shared {
                    original.clone()
                } else {
                    original.deep_clone()
                }
            })
            .collect();
        let columns = Columns::new(aliases.len())
            .column("a", Column::new(Values::Any(&a)))
            .column("price", Column::new(Values::Any(&price)));
        for (p, fail, trace) in [
            (&value, false, true),
            (&value, false, false),
            (&fault, true, true),
            (&fault, true, false),
        ] {
            inspect::record_columns();
            let r = p.run_sync(
                Id::ROOT,
                Data::input(&columns),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Options::default()
                },
            );
            let events = inspect::columns();
            for (row, &shared) in aliases.iter().enumerate() {
                assert_eq!(r.failures[row].is_some(), shared && fail);
                if let Some(error) = &r.failures[row] {
                    assert_eq!(error.site, Some(Site(3)));
                    assert!(error.child.is_some());
                } else {
                    assert_eq!(
                        r.data.materialize_row(row).to_value()["answer"],
                        if shared { 10 } else { 4 }
                    );
                }
                if trace {
                    let event = r.events[row].last().unwrap();
                    assert_eq!(event.site, Site(3));
                    assert_eq!(event.failed, shared && fail);
                    assert_eq!(event.facts[0].reused, !shared);
                }
            }
            let hits = aliases.iter().filter(|&&shared| !shared).count();
            assert_eq!(events.contains(&Reuse(hits)), hits != 0, "{events:?}");
            assert_eq!(
                events
                    .iter()
                    .filter(|e| **e == Domain("invalidated child", 1))
                    .count(),
                aliases.len() - hits,
                "{events:?}"
            );
            assert_eq!(original.to_value()["n"], 3);
        }
    }
}

#[test]
fn a_read_only_shared_sibling_does_not_order_mutating_child_items() {
    use inspect::ColumnEvent::*;
    let mut call = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    call.action.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    let p = Program::link(vec![
        body(vec![call]),
        body(vec![Step::new(Slot(0), Slot(1), Op::Call(Id(2)))]),
        body(vec![compute(
            Slot(0),
            Slot(1),
            "v = base; v.n = v.n + 1; v.n",
            "value",
        )]),
    ]);
    let original = Variable::from(json!({"n":1}));
    let cold = Variable::from(json!({"n":100}));
    for repeated in [false, true] {
        let make = |base: Variable| {
            let item = Variable::empty_object();
            item.dot_insert("base", base);
            item.dot_insert("cold", cold.clone());
            item
        };
        let input = Variable::from_array(vec![
            make(original.clone()),
            make(if repeated {
                original.clone()
            } else {
                original.deep_clone()
            }),
        ]);
        let inputs = [input.clone(), input];
        let columns = Columns::new(2).column("items", Column::new(Values::Any(&inputs)));
        for trace in [false, true] {
            inspect::record_columns();
            let run = p.run_sync(
                Id::ROOT,
                Data::input(&columns),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Options::default()
                },
            );
            let log = inspect::columns();
            assert!(run.failures.iter().all(Option::is_none));
            let count = |name: &'static str| log.iter().filter(|e| **e == Domain(name, 1)).count();
            assert_eq!(
                count("private receiver"),
                if repeated { 2 } else { 4 },
                "{log:?}"
            );
            assert_eq!(log.contains(&Domain("alias waves", 2)), repeated, "{log:?}");
            assert_eq!(
                log.contains(&Domain("list receiver issue", 4)),
                !repeated,
                "{log:?}"
            );
            assert!(!log
                .iter()
                .any(|e| matches!(e, Domain("list item streams", _))));
            for row in 0..2 {
                let out = run.data.materialize_row(row).to_value();
                assert_eq!(out[0]["value"], 2);
                assert_eq!(out[1]["value"], if repeated { 3 } else { 2 });
            }
            assert_eq!(original.to_value()["n"], 1);
        }
    }
}

#[test]
fn a_gate_in_the_grandchild_redirects_only_the_rows_that_issue_the_store() {
    use inspect::ColumnEvent::*;
    let mut call = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    call.action.publish.mode = Write::Patch;
    call.action.publish.path = Some("out".into());
    let mut update = compute(Slot(0), Slot(0), "amount", "a.n");
    update.action.publish.mode = Write::Assign;
    update.action.gate = Some("active".into());
    let program = Program::link(vec![
        body(vec![call]),
        body(vec![Step::new(Slot(0), Slot(1), Op::Call(Id(2)))]),
        body(vec![update, compute(Slot(0), Slot(1), "a.n", "observed")]),
    ]);
    let caller = &program.functions[0].code[0].step;
    let bindings::Binding::Call(call) = &caller.binding else {
        unreachable!()
    };
    assert_eq!(call.argument, bindings::Argument::Fork);
    assert_eq!(call.access, bindings::Access::Receiver);
    assert!(matches!(
        caller.plan.protection,
        plan::Protection::Child {
            selector: plan::Targets::None,
            callee: plan::Targets::Fields
        }
    ));
    let source = Variable::from(json!({"n":0}));
    let targets = vec![source.clone(); 4];
    let hidden = vec![Variable::from_array(vec![source.clone()]); 4];
    for (mask, expected) in [(0, [0, 0, 0, 0]), (10, [0, 2, 0, 4])] {
        let bits = [mask];
        let columns = Columns::new(4)
            .column("a", Column::new(Values::Any(&targets)))
            .column("hidden", Column::new(Values::Any(&hidden)))
            .column("amount", Column::new(Values::I64(&[1, 2, 3, 4])))
            .column(
                "active",
                Column::with_validity(Values::I64(&[1, 1, 1, 1]), &bits, 0),
            );
        for trace in [false, true] {
            inspect::record_columns();
            let run = program.run_sync(
                Id::ROOT,
                Data::input(&columns),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Options::default()
                },
            );
            let log = inspect::columns();
            assert!(run.failures.iter().all(Option::is_none));
            let changed = expected.iter().filter(|&&v| v != 0).count();
            assert_eq!(
                log.iter()
                    .filter(|e| **e == Domain("private receiver", 1))
                    .count(),
                changed
            );
            assert_eq!(
                log.iter()
                    .filter(|e| **e == Domain("alias ancestor", 1))
                    .count(),
                changed
            );
            for (row, value) in expected.iter().enumerate() {
                let out = run.data.materialize_row(row).to_value();
                assert_eq!(out["a"]["n"], *value);
                assert_eq!(out["hidden"][0]["n"], *value);
                assert_eq!(out["out"]["observed"], *value);
            }
            assert_eq!(source.to_value()["n"], 0);
        }
    }
}

#[test]
fn deep_and_wide_record_results_keep_the_original_leaves_until_consumed() {
    use crate::compiled::leaf::{Bits, Json, Leaf};
    use crate::compiled::output::OutputColumn;
    use inspect::ColumnEvent::Domain as Movement;
    let values = [3, 5, 8];
    let column = Column::new(Values::I64(&values));
    let source = Data::one(
        "xs".into(),
        Leaf::input(
            Column::new(Values::List {
                offsets: &[0, 2, 2, 3],
                child: zen_expression::lane::Dictionary::Column(&column),
            }),
            3,
        ),
    );
    let (domain, errors) = Domain::open(&source, "xs", false);
    assert!(errors.is_empty());
    let leaf = domain.items.materialize_field("");
    let deep = vec!["part"; 120].join(".");
    let mut fields = Data::from_fields(
        3,
        (0..96)
            .map(|i| (Key::from(format!("group{}.value{i}", i % 32)), leaf.clone()))
            .collect(),
    );
    fields.write(Key::from(deep.as_str()), leaf.clone());
    inspect::record_columns();
    let list = domain.collect(fields);
    let output = OutputColumn::exact(list.clone());
    let records = output.records().unwrap();
    assert_eq!(records.offsets, [0, 2, 2, 3]);
    let (_, group, mask) = &records.fields[0];
    assert!(Bits::full(mask, 0, 3));
    let Values::I64(payload) = group.field("value64").unwrap().values else {
        panic!("lost the borrowed scalar buffer")
    };
    assert!(std::ptr::eq(payload, values.as_slice()));
    let input = Data::one("items".into(), list.clone());
    let (reopened, errors) = Domain::open(&input, "items", false);
    assert!(errors.is_empty());
    assert!(reopened.items.materialize_field(&deep).same(&leaf));
    assert!(reopened
        .items
        .materialize_field("group0.value64")
        .same(&leaf));
    let lane = Program::link(vec![body(vec![compute(
        Slot(0),
        Slot(1),
        "map(items, #.group0.value64 + 1)",
        "plus",
    )])]);
    let mapped = lane.run_sync(
        Id::ROOT,
        input.clone(),
        &EvaluationContext::default(),
        Options::default(),
    );
    assert!(
        mapped.failures.iter().all(Option::is_none),
        "{:?}",
        mapped.failures
    );
    assert_eq!(
        mapped.data.materialize_row(0).to_value(),
        json!({"plus":[4, 6]})
    );
    let mut next = compute(Slot(0), Slot(1), "group0.value64 * 2", "cost.value");
    next.action.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    let program = Program::link(vec![body(vec![next])]);
    let result = program.run_sync(
        Id::ROOT,
        input.pick(&Rc::from([2, 0, 2, 1])),
        &EvaluationContext::default(),
        Options::default(),
    );
    assert!(result.failures.iter().all(Option::is_none));
    let mut bytes = Vec::new();
    Json::of(&list).write(2, &mut bytes);
    let log = inspect::columns();
    assert!(log.contains(&Movement("list field issue", 4)), "{log:?}");
    assert!(log.contains(&Movement("nested record view", 3)), "{log:?}");
    assert!(
        !log.iter().any(|e| matches!(
            e,
            Movement(
                "record aggregate"
                    | "record item objects"
                    | "record member cells"
                    | "list dense records"
                    | "list item handles",
                _
            )
        )),
        "{log:?}"
    );
    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        serde_json::to_string(&list.materialize(2)).unwrap()
    );
    assert_eq!(
        list.materialize(0).as_array().unwrap().borrow()[1]
            .dot(&deep)
            .unwrap()
            .to_value(),
        5
    );
    let values = result.data.materialize_field("");
    assert_eq!(values.records().unwrap().offsets(), [0, 1, 3, 4, 4]);
    assert_eq!(
        values.materialize(1).to_value(),
        json!([{"cost":{"value":6}},{"cost":{"value":10}}])
    );
    assert_eq!(
        values.materialize(2).to_value(),
        json!([{"cost":{"value":16}}])
    );
}

#[test]
fn nested_arithmetic_maps_keep_assignments_columnar_and_captures_live() {
    use inspect::ColumnEvent::Domain;
    let assign = |site, expr, key| {
        let mut step = compute(Slot(0), Slot(0), expr, key);
        step.action.publish.mode = Write::Assign;
        step.observation = Observation::Project(Site(site), Default::default());
        step
    };
    let map = "flatMap(root.groups as g, map(g.values as x, x * g.bias + root.bias))";
    let p = Program::link(vec![body(vec![
        assign(0, map, "root.values"),
        assign(1, "filter(root.values as x, x > 5)", "root.selected"),
        assign(2, "sum(root.selected)", "root.total"),
    ])]);
    assert!(!p.functions[0].receivers.iter().any(|key| key.is_empty()));
    for trace in [false, true] {
        let groups = [Variable::from(json!([{"values":[1,3],"bias":2}]))];
        let columns = Columns::new(1)
            .column("root.groups", Column::new(Values::Any(&groups)))
            .column("root.bias", Column::new(Values::I64(&[1])));
        inspect::record_columns();
        let result = p.run_sync(
            Id::ROOT,
            Data::input(&columns),
            &EvaluationContext::default(),
            Options {
                trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(!result.failures.any());
        assert_eq!(
            result.data.materialize_row(0).to_value()["root"]["total"],
            7
        );
        assert!(
            !log.iter().any(|event| matches!(
                event,
                Domain("receiver rows classified" | "decoded member rows", _)
            )),
            "{log:?}"
        );
    }

    let capture = "flatMap(root.groups as g, map(g.values as x, g.box))";
    let p = Program::link(vec![body(vec![assign(0, capture, "root.values")])]);
    let row = json!({"root":{"groups":[{"values":[1],"box":{"n":2}}]}});
    let result = run(&p, vec![row], false);
    assert!(!result.failures.any());
    let output = result.data.materialize_row(0);
    let groups = output.dot("root.groups").unwrap().as_array().unwrap();
    let values = output.dot("root.values").unwrap().as_array().unwrap();
    assert!(Rc::ptr_eq(
        &groups.borrow()[0].dot("box").unwrap().as_object().unwrap(),
        &values.borrow()[0].as_object().unwrap()
    ));
}

#[test]
fn lane_maps_keep_nested_sources_live_through_field_register_reuse() {
    use crate::compiled::leaf::{Bits, Leaf, Records};
    use inspect::ColumnEvent::Domain as Movement;

    // Every intermediate field is dynamic. Reading its child must finish
    // before the destination can overwrite the source register's view.
    for rows in [1usize, 73] {
        let count = rows * 4;
        let x: Vec<_> = (0..count as i64).collect();
        let y = vec![7; count];
        let mixed: Rc<[Variable]> = (0..rows)
            .flat_map(|i| {
                [
                    json!(i).into(),
                    json!("text").into(),
                    Variable::Null,
                    Variable::Bool(true),
                ]
            })
            .collect();
        let offsets: Vec<_> = (0..=rows).map(|i| (4 * i) as i32).collect();
        let present: Rc<[u64]> = Bits::ones(count).into();
        let numbers = |values| Leaf::input(Column::new(Values::I64(values)), count);
        let records = Records::new(
            rows,
            offsets,
            Bits::ones(rows),
            vec![
                ("a.b.c.d.x".into(), numbers(&x), present.clone()),
                ("a.b.c.d.y".into(), numbers(&y), present.clone()),
                ("a.b.c.d.mixed".into(), Leaf::Any(mixed), present),
            ],
            None,
        );
        let input = Data::one("items".into(), Leaf::Records(Rc::new(records)));
        for (expr, dynamic) in [
            ("map(items, #.a.b.c.d.mixed)", true),
            ("map(items, #.a.b.c.d.x + #.a.b.c.d.y)", false),
        ] {
            let program = Program::link(vec![body(vec![compute(Slot(0), Slot(1), expr, "out")])]);
            inspect::record_columns();
            let mapped = program.run_sync(
                Id::ROOT,
                input.clone(),
                &EvaluationContext::default(),
                Options::default(),
            );
            let log = inspect::columns();
            assert!(
                mapped.failures.iter().all(Option::is_none),
                "{expr}, {rows} rows, {:?}",
                mapped.failures
            );
            assert!(
                log.contains(&Movement("nested record view", count)),
                "{log:?}"
            );
            assert!(
                !log.iter().any(|e| matches!(
                    e,
                    Movement(
                        "list length view"
                            | "record aggregate"
                            | "record item objects"
                            | "record member cells"
                            | "list dense records"
                            | "list item handles",
                        _
                    )
                )),
                "{log:?}"
            );
            for row in 0..rows {
                let expected = if dynamic {
                    json!([row, "text", null, true])
                } else {
                    let n = 4 * row + 7;
                    json!([n, n + 1, n + 2, n + 3])
                };
                assert_eq!(
                    mapped.data.materialize_row(row).to_value(),
                    json!({"out": expected})
                );
            }
        }
    }
}

#[test]
fn literal_and_nested_members_keep_distinct_masks_and_order_across_selection() {
    use crate::compiled::leaf::{Json, Leaf};
    use crate::compiled::output::OutputColumn;
    use zen_expression::lane::Dictionary;
    use zen_types::path::DotPath;
    let values = Column::new(Values::I64(&[4, 9]));
    let fields = [("a.b", values), (r"a\:b", values), ("", values)];
    let child = Column::new(Values::Struct {
        fields: &fields,
        len: 2,
    });
    let input = Columns::new(2).column(
        "items",
        Column::new(Values::List {
            offsets: &[0, 1, 2],
            child: Dictionary::Column(&child),
        }),
    );
    let (domain, errors) = Domain::open(&Data::input(&input), "items", false);
    assert!(errors.is_empty());
    let mut fields = domain.items.clone();
    fields.write("a.b".into(), data::masked(Leaf::nulls(2), vec![1]));
    fields.write("middle".into(), Leaf::input(values, 2));
    fields.write("a.c".into(), Leaf::input(values, 2));
    fields.write("a.b".into(), Leaf::nulls(2));
    let list = domain.collect(fields);
    let selected = list.pick(&Rc::from([1, 0, 1])).records().unwrap();
    let output = OutputColumn::exact(Leaf::Records(selected.clone()));
    let view = output.records().unwrap();
    assert_eq!(view.offsets, [0, 1, 2, 3]);
    for name in ["a.b", r"a\:b", "", "a", "middle"] {
        assert!(view.fields.iter().any(|(key, _, _)| *key == name));
    }
    let input = Data::one("items".into(), Leaf::Records(selected));
    let (again, _) = Domain::open(&input, "items", false);
    assert_eq!(
        again
            .items
            .materialize_field(&DotPath::escape("a.b"))
            .materialize(0)
            .to_value(),
        9
    );
    assert_eq!(
        again
            .items
            .materialize_field(&DotPath::escape(r"a\:b"))
            .materialize(1)
            .to_value(),
        4
    );
    assert_eq!(
        again.items.materialize_field("a.b").materialize(0),
        Variable::Null
    );
    assert!(again.items.materialize_field("a.b").present_at(0));
    assert!(!again.items.materialize_field("a.missing").present_at(0));
    let expected = [
        r#"[{"a.b":9,"a\\:b":9,"":9,"middle":9,"a":{"c":9,"b":null}}]"#,
        r#"[{"a.b":4,"a\\:b":4,"":4,"a":{"b":null,"c":4},"middle":4}]"#,
    ];
    let list = input.materialize_field("items");
    let json = Json::of(&list);
    for (row, want) in [expected[0], expected[1], expected[0]].iter().enumerate() {
        let mut bytes = Vec::new();
        json.write(row, &mut bytes);
        assert_eq!(bytes, want.as_bytes());
        assert_eq!(serde_json::to_string(&output.get(row)).unwrap(), *want);
    }
}

#[test]
fn layered_record_paths_collapse_only_the_conflicting_receiver() {
    use crate::compiled::leaf::Leaf;
    let source = Data::whole(vec![json!({"items":[{}]}).into()]);
    let (domain, _) = Domain::open(&source, "items", false);
    let scalar = Leaf::input(Column::new(Values::I64(&[4])), 1);
    let root = Leaf::Any(Rc::from([json!({"old":1}).into()]));
    for reverse in [false, true] {
        let mut fields = vec![
            ("a".into(), root.clone()),
            ("a.b".into(), scalar.clone()),
            ("untouched.b".into(), scalar.clone()),
        ];
        if reverse {
            fields.swap(0, 1);
        }
        let list = domain.collect(Data::from_fields(1, fields));
        let input = Data::one("items".into(), list.clone());
        let (reopened, _) = Domain::open(&input, "items", false);
        assert!(reopened
            .items
            .materialize_field("untouched.b")
            .same(&scalar));
        let want = if reverse {
            json!({"old":1})
        } else {
            json!({"old":1,"b":4})
        };
        assert_eq!(list.materialize(0).to_value()[0]["a"], want);
        assert_eq!(reopened.items.materialize_row(0).to_value()["a"], want);
    }
    assert_eq!(root.materialize(0).to_value(), json!({"old":1}));
}

#[test]
fn expression_guarantees_distinguish_scope_projection_replay_and_streams() {
    for (source, columns, finite, diagnostic, repeatable, draw) in [
        ("x + 1", true, true, true, true, false),
        ("d().timestamp()", true, true, true, false, false),
        ("x > 0 ? rand(100) : 0", true, true, false, false, true),
        ("v = x; v", false, true, false, false, false),
        ("v = base; v.n = x; v", false, true, false, false, false),
        ("$root", false, false, true, true, false),
    ] {
        let p = Program::link(vec![body(vec![compute(Slot(0), Slot(1), source, "value")])]);
        let f = &p.functions[0];
        let op = &f.code[0];
        let Op::Compute(c) = &op.step.action.op else {
            unreachable!()
        };
        assert_eq!(c.program.columns().is_some(), columns, "{source}");
        assert_eq!(op.step.proof.projectable, finite, "{source}");
        assert_eq!(c.program.diagnostic(), diagnostic, "{source}");
        assert_eq!(f.effects.repeatable, repeatable, "{source}");
        assert_eq!(f.effects.barrier, draw, "{source}");
        assert_eq!(op.schedule.linear(), columns && repeatable, "{source}");
        assert_eq!(op.schedule.masked(), columns && repeatable, "{source}");
        assert_eq!(op.block.is_some(), columns && repeatable, "{source}");
    }
}

#[test]
fn selector_writes_and_draws_stay_in_the_callers_coordinates() {
    for (source, writes, draw) in [
        ("v = base; v", false, false),
        ("v = base; v.n = 7; v", true, false),
        ("rand(100)", false, true),
    ] {
        let mut call = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
        call.action.select = Some(Selector::Expr(
            LaneProgram::standard(source).unwrap().into(),
        ));
        call.action.map = Some(Map::default());
        let p = Program::link(vec![
            body(vec![call]),
            body(vec![Step::new(Slot(0), Slot(1), Op::Copy)]),
        ]);
        let f = &p.functions[0];
        let step = &f.code[0].step;
        assert_eq!(f.effects.barrier, draw, "{source}");
        assert!(!step.access.barrier);
        assert!(step.access.items.is_empty());
        assert_eq!(step.access.selector, step.access.writes.len());
        assert_eq!(!step.access.writes.is_empty(), writes);
        assert_eq!(step.inputs.is_some(), draw);
        assert!(!f.effects.repeatable);
    }
}

#[test]
fn every_table_operand_and_observation_must_hide_the_member_owner() {
    use lookup::{Cell, Mode, Rule};

    let cell = |source: &str| Some(Cell::new(LaneProgram::standard(source).unwrap(), 0));
    for (input, test, value, observation, eligible) in [
        (None, "item.n > 0", "item.n", "item.n", true),
        (Some("item.cart.n"), "true", "item.n", "item.n", false),
        (None, "item.cart.n > 0", "item.n", "item.n", false),
        (None, "true", "item.cart.n", "item.n", false),
        (None, "true", "item.n", "item.cart.n", false),
        (None, "true", "item", "item.n", false),
        (
            Some("count(cart.items as p, p.n > item.n)"),
            "true",
            "1",
            "cart.items",
            true,
        ),
        (
            None,
            "count(cart.items as p, p.answer > 0) > 0",
            "1",
            "item.n",
            false,
        ),
        (
            None,
            "true",
            "count(cart.items as p, p.answer > item.n)",
            "item.n",
            false,
        ),
        (None, "true", "rand(100)", "item.n", false),
        (None, "true", "v = item; v.n = 1; v.n", "item.n", false),
    ] {
        let mut step = member_writer("0", "item.answer");
        step.observation = Observation::Project(Site(0), vec![Key::from(observation)].into());
        step.action.op = Op::Lookup(Arc::new(Lookup::new(
            Mode::Ordered,
            vec![input.and_then(cell)],
            vec![("item.answer".into(), false)],
            vec![Rule {
                tests: vec![cell(test)],
                values: vec![cell(value)],
            }],
        )));
        let p = Program::link(vec![body(vec![step])]);
        let op = &p.functions[0].code[0];
        assert_eq!(
            op.step.proof.member.is_some(),
            eligible,
            "{input:?} {test} {value} {observation}"
        );
        assert!(!op.schedule.linear() && !op.schedule.masked());
    }
}

#[test]
fn block_and_masked_schedules_share_transitive_receiver_exclusions() {
    for (receiver, eligible) in [("base", false), ("other", true)] {
        let first = compute(Slot(0), Slot(1), "x + 1", "base.n");
        let child = compute(
            Slot(0),
            Slot(1),
            &format!("v = {receiver}; v.n = 2; v.n"),
            "out",
        );
        let call = Step::new(Slot(1), Slot(2), Op::Call(Id(1)));
        let p = Program::link(vec![body(vec![first, call]), body(vec![child])]);
        let op = &p.functions[0].code[0];
        assert_eq!(op.schedule.linear(), eligible, "{receiver}");
        assert_eq!(op.schedule.masked(), eligible, "{receiver}");
        assert_eq!(op.block.is_some(), eligible, "{receiver}");
    }
}

#[test]
fn copy_only_opens_operand_capture_for_enhanced_observation() {
    let mut copy = Step::new(Slot(0), Slot(1), Op::Copy);
    copy.observation = Observation::Project(Site(0), vec![Key::from("x")].into());
    let p = Program::link(vec![body(vec![copy])]);
    let step = &p.functions[0].code[0].step;
    assert_eq!(step.plan.publication, plan::Publication::PassUnlessEnhanced);
    assert!(matches!(step.plan.protection, plan::Protection::Read));
    let input = Columns::new(1).column("x", Column::new(Values::I64(&[6])));
    for enhanced in [false, true] {
        let r = p.run_sync(
            Id::ROOT,
            Data::input(&input),
            &EvaluationContext::default(),
            Options {
                trace: true,
                enhanced,
                ..Default::default()
            },
        );
        assert_eq!(r.data.materialize_row(0).to_value(), json!({"x":6}));
        let operands = &r.events[0][0].facts[0].operands;
        assert_eq!(operands.len(), usize::from(enhanced));
        if enhanced {
            assert_eq!(operands[0].1.to_value(), 6);
        }
    }
}

#[test]
fn simple_assignments_forward_without_an_input_shape_guard() {
    let mut first = compute(Slot(0), Slot(0), "x + 1", "a");
    let mut second = compute(Slot(0), Slot(0), "a * 2", "b");
    first.action.publish.mode = Write::Assign;
    second.action.publish.mode = Write::Assign;
    let p = Program::link(vec![body(vec![first, second])]);
    let op = &p.functions[0].code[0];
    assert_eq!(op.fusion.as_ref().unwrap().guard, plan::Forward::Direct);
    assert_eq!(op.step.plan.input.direct().1, plan::Ownership::Update);
    // A whole object rejects the linear register block. The direct
    // instruction still issues once, with two distinct observed stages.
    inspect::record();
    let result = run(&p, vec![json!({"x":3})], true);
    assert_eq!(inspect::instructions(), vec![inspect::Issued::Compute]);
    assert_eq!(
        result.data.materialize_row(0).to_value(),
        json!({"x":3,"a":4,"b":8})
    );
    assert_eq!(result.events[0].len(), 2);
}

#[test]
fn projected_observations_use_only_their_own_transitive_arguments() {
    use inspect::ColumnEvent::*;
    let mut outer = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    outer.action.publish.path = Some("box".into());
    outer.observation = Observation::Project(Site(4), vec!["box.audit".into()].into());
    let mut inner = Step::new(Slot(0), Slot(1), Op::Call(Id(2)));
    inner.observation = Observation::Transition(Site(5));
    let mut patch = compute(Slot(0), Slot(1), "x + 1", "score");
    patch.action.publish.mode = Write::Patch;
    let calls = Program::link(vec![
        body(vec![outer, compute(Slot(1), Slot(2), "box.score", "value")]),
        body(vec![inner]),
        body(vec![patch]),
    ]);
    let mut writer = compute(Slot(0), Slot(0), "x + 1", "score");
    writer.action.publish.mode = Write::Assign;
    writer.observation = Observation::Project(Site(6), vec!["audit".into()].into());
    let demands = Program::link(vec![
        body(vec![Step::new(
            Slot(0),
            Slot(0),
            Op::Demand(vec![Id(1), Id(1)]),
        )]),
        body(vec![writer]),
    ]);
    let input = Columns::new(1)
        .column("x", Column::new(Values::I64(&[2])))
        .column("audit", Column::new(Values::I64(&[9])))
        .column("cold", Column::new(Values::I64(&[17])));
    for (trace, enhanced) in [(false, false), (true, true), (true, false), (false, true)] {
        let options = Options {
            trace,
            enhanced,
            ..Default::default()
        };
        let keys: Vec<Key> = if trace && enhanced {
            vec!["x".into(), "audit".into()]
        } else {
            vec!["x".into()]
        };
        for (program, expected) in [(&calls, 2), (&demands, 1)] {
            inspect::record_columns();
            let run = program.run_sync(
                Id::ROOT,
                Data::input(&input),
                &EvaluationContext::default(),
                options,
            );
            let log = inspect::columns();
            let inputs: Vec<_> = log
                .iter()
                .filter_map(|e| match e {
                    CallInput { keys, .. } | WriterInput { keys, .. } => Some(keys),
                    _ => None,
                })
                .collect();
            assert_eq!(inputs, vec![&keys; expected], "{log:?}");
            assert!(run.failures[0].is_none());
            if expected == 2 {
                assert_eq!(run.data.materialize_row(0).to_value(), json!({"value":3}));
                if trace {
                    let nested = &run.events[0][0].facts[0].children[0];
                    assert_eq!(nested.input.to_value(), input.row(0).to_value());
                }
            } else {
                assert_eq!(run.data.materialize_row(0).to_value()["score"], 3);
            }
            if trace {
                let operands = &run.events[0][0].facts[0].operands;
                assert_eq!(operands.len(), usize::from(enhanced));
                if enhanced {
                    assert_eq!(operands[0].1.to_value(), 9);
                }
            }
        }
    }
}

fn wide_call_result() -> Body {
    let mut entry = Step::new(Slot(0), Slot(1), Op::Copy);
    entry.action.inherit = true;
    entry.observation = Observation::Transition(Site(10));
    let mut score = compute(Slot(1), Slot(2), "x == 0 ? null : x", "score");
    score.action.src = Source::Join(vec![Slot(1).into()]);
    score.observation = Observation::Transition(Site(11));
    let mut audit = compute(Slot(2), Slot(3), "score == -1 ? 1 + {} : 7", "audit");
    audit.action.src = Source::Join(vec![Slot(2).into()]);
    audit.action.publish.mode = Write::Patch;
    audit.observation = Observation::Transition(Site(12));
    let mut terminal = Step::new(Slot(3), Slot(4), Op::Copy);
    terminal.action.src = Source::Join(vec![Slot(3).into()]);
    terminal.action.terminal = true;
    terminal.observation = Observation::Transition(Site(13));
    let mut sink = Step::new(Slot(4), Slot(5), Op::Copy);
    sink.action.src = Source::Ending(vec![Slot(4).into()]);
    body(vec![entry, score, audit, terminal, sink])
}

#[test]
fn projected_call_chain_issues_unused_faults_before_the_ending_and_keeps_observations() {
    use inspect::ColumnEvent::*;
    let mut outer = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    outer.action.select = Some(Selector::Path(
        LaneProgram::standard("payload").unwrap().into(),
    ));
    outer.action.publish.path = Some("result".into());
    outer.observation = Observation::Transition(Site(3));
    let mut inner = Step::new(Slot(0), Slot(1), Op::Call(Id(2)));
    inner.action.publish.path = Some("box".into());
    inner.observation = Observation::Transition(Site(4));
    let result = compute(Slot(1), Slot(2), "result.box.score ?? 9", "answer");
    let program = Program::link(vec![
        body(vec![outer, result]),
        body(vec![inner]),
        wide_call_result(),
    ]);
    let input = Columns::new(3)
        .column("payload.x", Column::new(Values::I64(&[0, 5, -1])))
        .column("payload.cold", Column::new(Values::I64(&[40, 41, 42])));
    for trace in [false, true] {
        inspect::record_columns();
        let run = program.run_sync(
            Id::ROOT,
            Data::input(&input),
            &EvaluationContext::default(),
            Options {
                trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(log.contains(&Domain("register child", 3)), "{log:?}");
        assert_eq!(
            log.contains(&Domain("relayed return", 3)),
            !trace,
            "{log:?}"
        );
        assert_eq!(
            log.contains(&Domain("register exports omitted", 1)),
            !trace,
            "{log:?}"
        );
        assert_eq!(
            log.contains(&Domain("observed full return", 3)),
            trace,
            "{log:?}"
        );
        assert!(run.failures[0].is_none() && run.failures[1].is_none());
        assert_eq!(run.data.materialize_row(0).to_value(), json!({"answer":9}));
        assert_eq!(run.data.materialize_row(1).to_value(), json!({"answer":5}));
        let error = run.failures[2].as_ref().unwrap();
        assert_eq!(error.site, Some(Site(3)));
        let nested = error.child.as_ref().unwrap();
        assert_eq!(nested.site, Some(Site(4)));
        assert_eq!(nested.child.as_ref().unwrap().site, Some(Site(12)));
        if trace {
            let event = &run.events[0][0];
            assert_eq!(
                event.output.to_value(),
                json!({"result":{"box":{"audit":7}}})
            );
            let child = &event.facts[0].children[0];
            let terminal = child.facts[0].children.last().unwrap();
            assert_eq!(terminal.output.to_value(), json!({"score":null, "audit":7}));
        }
    }
}

#[test]
fn a_general_sole_ending_projects_before_null_deletion_but_a_memo_keeps_both_fields() {
    use crate::compiled::controls::Controls;
    use inspect::ColumnEvent::*;
    let call = |dst| Step::new(Slot(0), dst, Op::Call(Id(1)));
    let p = Program::link(vec![
        body(vec![
            call(Slot(1)),
            compute(Slot(1), Slot(2), "score ?? 9", "v"),
        ]),
        wide_call_result(),
    ]);
    inspect::record_columns();
    let r = Controls {
        separate_blocks: true,
        ..Default::default()
    }
    .run(|| run(&p, vec![json!({"x":0}), json!({"x":5})], false));
    assert_eq!(r.data.materialize_row(0).to_value(), json!({"v":9}));
    assert_eq!(r.data.materialize_row(1).to_value(), json!({"v":5}));
    let log = inspect::columns();
    assert!(log.contains(&Domain("ending fields omitted", 1)), "{log:?}");
    let memo = Program::link(vec![
        body(vec![call(Slot(1)), call(Slot(2))]),
        wide_call_result(),
    ]);
    inspect::record_columns();
    let r = run(&memo, vec![json!({"x":5})], false);
    let log = inspect::columns();
    assert!(log.contains(&Reuse(1)), "{log:?}");
    assert!(!log
        .iter()
        .any(|e| matches!(e, Domain("projected child return", _))));
    assert_eq!(
        r.data.materialize_row(0).to_value(),
        json!({"score":5,"audit":7})
    );
}

fn sibling_reads(left: &str, right: &str) -> Body {
    let call = |dst, name: &str| {
        let mut step = Step::new(Slot(0), Slot(dst), Op::Call(Id(1)));
        step.action.publish.path = Some(name.into());
        step.observation = Observation::Transition(Site(dst));
        step
    };
    body(vec![
        call(1, "left"),
        compute(Slot(1), Slot(2), left, "a"),
        call(3, "right"),
        compute(Slot(3), Slot(4), right, "b"),
        joined(vec![Slot(2).into(), Slot(4).into()], Slot(5)),
    ])
}

#[test]
fn shared_returns_union_inherited_fields_through_relays_but_publish_local_names() {
    use crate::compiled::controls::Controls;
    use inspect::ColumnEvent::*;
    let mut relay = Step::new(Slot(0), Slot(1), Op::Call(Id(2)));
    relay.action.publish.path = Some("inner".into());
    relay.observation = Observation::Transition(Site(8));
    let p = Program::link(vec![
        sibling_reads("left.inner.first", "right.inner.last"),
        body(vec![relay]),
        inherited_result("{v:x}", "unused"),
    ]);
    let input = Columns::new(2)
        .column("first", Column::new(Values::I64(&[1, 2])))
        .column("last", Column::new(Values::I64(&[3, 4])))
        .column("x", Column::new(Values::I64(&[5, 6])))
        .column("cold", Column::new(Values::I64(&[7, 8])));
    for separate_blocks in [false, true] {
        Controls {
            separate_blocks,
            ..Default::default()
        }
        .run(|| {
            for trace in [false, true] {
                inspect::record_columns();
                let actual = p.run_sync(
                    Id::ROOT,
                    Data::input(&input),
                    &EvaluationContext::default(),
                    Options {
                        trace,
                        ..Default::default()
                    },
                );
                let log = inspect::columns();
                assert!(!actual.failures.any(), "{:?}", actual.failures);
                assert_eq!(
                    actual.data.materialize_row(0).to_value(),
                    json!({"a":1,"b":3})
                );
                assert_eq!(
                    actual.data.materialize_row(1).to_value(),
                    json!({"a":2,"b":4})
                );
                for key in ["left.inner.first", "right.inner.last"] {
                    assert!(
                        log.contains(&CallReturn {
                            keys: vec![key.into()],
                            rows: 2
                        }),
                        "{log:?}"
                    );
                }
                if trace {
                    let child = &actual.events[0][0].facts[0].children[0];
                    assert_eq!(child.output.to_value()["inner"]["unused"], json!({"v":5}));
                    assert_eq!(child.output.to_value()["inner"]["cold"], 7);
                    assert!(!log.contains(&Reuse(2)), "{log:?}");
                } else {
                    assert_eq!(
                        argument_fields(&log),
                        vec![(2, vec!["first", "last", "x"]); 2]
                    );
                    assert!(log.contains(&Reuse(2)), "{log:?}");
                    assert!(log.contains(&Domain("relayed return", 2)), "{log:?}");
                    // The ending receives first, last, x and unused. A register
                    // block exports only its computed field, unused.
                    let omitted = if separate_blocks {
                        Domain("ending fields omitted", 2)
                    } else {
                        Domain("register exports omitted", 1)
                    };
                    assert!(log.contains(&omitted), "{log:?}");
                }
            }
        });
    }
}

#[test]
fn shared_returns_check_live_fresh_handles_and_scatter_only_the_requested_fields() {
    use inspect::ColumnEvent::*;
    let expressions = [
        ("score", "x + 1"),
        ("answer", "flag > 0 ? record : {v: record.v + 100}"),
        ("unused", "{v:x}"),
    ];
    let child = Step::compute(
        Slot(0),
        Slot(1),
        LaneProgram::compile_many(&expressions, true).unwrap(),
        expressions.iter().map(|(key, _)| Key::from(*key)).collect(),
    );
    let p = Program::link(vec![
        sibling_reads("left.score", "right.answer"),
        body(vec![child]),
    ]);
    let cells: Vec<_> = (0..3).map(|i| Variable::from(json!({"v":i}))).collect();
    let input = Columns::new(3)
        .column("x", Column::new(Values::I64(&[7, 8, 9])))
        .column("flag", Column::new(Values::I64(&[1, 0, 1])))
        .column("record", Column::new(Values::Any(&cells)));
    inspect::record_columns();
    let actual = p.run_sync(
        Id::ROOT,
        Data::input(&input),
        &EvaluationContext::default(),
        Options::default(),
    );
    let log = inspect::columns();
    assert!(!actual.failures.any(), "{:?}", actual.failures);
    assert!(log.contains(&Reuse(2)), "{log:?}");
    assert!(log.contains(&Domain("fresh child result", 1)), "{log:?}");
    assert!(log.contains(&Domain("child residual rows", 1)), "{log:?}");
    assert!(
        log.contains(&CallReturn {
            keys: vec!["right.answer".into()],
            rows: 3
        }),
        "{log:?}"
    );
    for (row, v) in [0, 101, 2].into_iter().enumerate() {
        assert_eq!(
            actual.data.materialize_row(row).to_value(),
            json!({"a":row+8,"b":{"v":v}})
        );
    }
}

#[test]
fn shared_return_projection_does_not_skip_an_unused_failure() {
    let p = Program::link(vec![
        sibling_reads("left.score", "right.score"),
        wide_call_result(),
    ]);
    let input = Columns::new(2).column("x", Column::new(Values::I64(&[5, -1])));
    let result = p.run_sync(
        Id::ROOT,
        Data::input(&input),
        &EvaluationContext::default(),
        Options::default(),
    );
    assert!(result.failures[0].is_none());
    assert_eq!(
        result.data.materialize_row(0).to_value(),
        json!({"a":5,"b":5})
    );
    let error = result.failures[1].as_ref().unwrap();
    assert_eq!(error.site, Some(Site(1)));
    assert_eq!(error.child.as_ref().unwrap().site, Some(Site(12)));
}

#[test]
fn mapped_return_demand_uses_literal_source_names_and_requires_a_sole_consumer() {
    use inspect::ColumnEvent::*;
    let mut first = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    first.action.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    first.action.publish.path = Some("stage".into());
    first.observation = Observation::Transition(Site(6));
    let mut second = Step::new(Slot(1), Slot(2), Op::Call(Id(2)));
    second.action.map = Some(Map::default());
    second.action.select = Some(Selector::List {
        path: "stage".into(),
        empty: true,
        fields: vec![
            ("n".into(), "score".into()),
            ("ignored".into(), "audit".into()),
        ],
        program: LaneProgram::standard("map(stage ?? [], {n: #.score, ignored: #.audit})")
            .unwrap()
            .into(),
    });
    second.action.publish.path = Some("out".into());
    second.observation = Observation::Transition(Site(7));
    for consumer in ["n + 1", "8"] {
        for escaped in [0, 1, 2] {
            let mut parent = body(vec![first.clone(), second.clone()]);
            if escaped == 1 {
                parent.steps.push(Step::new(Slot(1), Slot(3), Op::Copy));
                parent.result = Slot(3);
            } else if escaped == 2 {
                parent.result = Slot(1);
            }
            let p = Program::link(vec![
                parent,
                wide_call_result(),
                body(vec![compute(Slot(0), Slot(1), consumer, "v")]),
            ]);
            for trace in [true, false] {
                inspect::record_columns();
                let r = run(
                    &p,
                    vec![
                        json!({"items":[{"x":2},{"x":3}]}),
                        json!({"items":[]}),
                        json!({"items":[{"x":6}]}),
                    ],
                    trace,
                );
                let log = inspect::columns();
                let omitted = if consumer == "8" { 2 } else { 1 };
                assert_eq!(
                    log.contains(&Domain("register exports omitted", omitted)),
                    !trace && escaped == 0,
                    "{log:?}"
                );
                assert!(r.failures.iter().all(Option::is_none), "{log:?}");
                let expected = if escaped != 0 {
                    json!({"stage":[{"score":2,"audit":7},{"score":3,"audit":7}]})
                } else if consumer == "8" {
                    json!({"out":[{"v":8},{"v":8}]})
                } else {
                    json!({"out":[{"v":3},{"v":4}]})
                };
                assert_eq!(r.data.materialize_row(0).to_value(), expected);
                let empty = if escaped != 0 {
                    json!({"stage":[]})
                } else {
                    json!({"out":[]})
                };
                assert_eq!(r.data.materialize_row(1).to_value(), empty);
                if trace {
                    let input = &r.events[0][1].facts[0].children[0].input;
                    assert_eq!(input.to_value(), json!({"n":2,"ignored":7}));
                }
            }
        }
    }
}

fn mapped_child(src: usize, dst: usize, target: usize, path: &str, output: &str) -> Step {
    let mut call = Step::new(Slot(src), Slot(dst), Op::Call(Id(target)));
    call.action.src = Source::Join(vec![Slot(src).into()]);
    call.action.select = Some(Selector::Path(LaneProgram::standard(path).unwrap().into()));
    call.action.map = Some(Map::default());
    call.action.publish.path = Some(output.into());
    call.observation = Observation::Transition(Site(dst));
    call
}

#[test]
fn direct_and_mapped_replacements_bind_only_distinct_addressed_members() {
    use inspect::ColumnEvent::Domain;
    for mapped in [false, true] {
        let mut value = Step::compute(
            Slot(0),
            Slot(if mapped { 2 } else { 1 }),
            LaneProgram::compile_many(
                &[("prior", "o.k"), ("next", "o.k + 1"), ("size", "len(o.l)")],
                false,
            )
            .unwrap(),
            vec!["prior".into(), "next".into(), "size".into()],
        );
        value.observation = Observation::Transition(Site(1));
        let program = if mapped {
            Program::link(vec![
                body(vec![mapped_child(0, 1, 1, "v", "out")]),
                single_graph(value, 10),
            ])
        } else {
            Program::link(vec![body(vec![value])])
        };
        for trace in [false, true] {
            let objects = [
                Variable::from(json!({"k":3,"l":[7],"unused":null})),
                Variable::from(json!({"k":5,"l":[],"unused":{"nested":1}})),
            ];
            let packed = [Variable::from_array(
                objects
                    .iter()
                    .map(|o| Variable::from(json!({"o":o})))
                    .collect(),
            )];
            let columns = if mapped {
                Columns::new(1).column("v", Column::new(Values::Any(&packed)))
            } else {
                Columns::new(2)
                    .column("o", Column::new(Values::Any(&objects)))
                    .column("other", Column::new(Values::Any(&objects)))
            };
            inspect::record_columns();
            inspect::take_vectors();
            let run = program.run_sync(
                Id::ROOT,
                Data::input(&columns),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
            );
            let work = inspect::columns();
            assert!(!run.failures.any(), "{work:?}");
            assert_eq!(inspect::take_vectors(), (1, 2), "{work:?}");
            for event in [
                Domain("member receivers bound", 2),
                Domain("member columns bound", 2),
            ] {
                assert_eq!(work.iter().filter(|e| **e == event).count(), 1, "{work:?}");
            }
            if !mapped {
                assert!(
                    work.contains(&Domain("member register reads", 2)),
                    "{work:?}"
                );
            }
            assert!(
                !work.iter().any(|e| matches!(
                    e,
                    Domain(
                        "decoded member rows"
                            | "object receivers opened"
                            | "member receiver merges reused",
                        _
                    )
                )),
                "{work:?}"
            );
            for (row, k) in [3, 5].into_iter().enumerate() {
                let result = if mapped {
                    run.data.materialize_row(0).to_value()["out"][row].clone()
                } else {
                    run.data.materialize_row(row).to_value()
                };
                assert_eq!(result, json!({"prior":k,"next":k+1,"size":1-row}));
            }
        }
    }
}

fn inherited_result(expr: &str, key: &str) -> Body {
    let mut entry = Step::new(Slot(0), Slot(1), Op::Copy);
    entry.action.inherit = true;
    entry.observation = Observation::Transition(Site(10));
    let mut value = compute(Slot(1), Slot(2), expr, key);
    value.action.src = Source::Join(vec![Slot(1).into()]);
    value.action.publish.mode = Write::Patch;
    let mut terminal = Step::new(Slot(2), Slot(3), Op::Copy);
    terminal.action.src = Source::Join(vec![Slot(2).into()]);
    terminal.action.terminal = true;
    terminal.observation = Observation::Transition(Site(12));
    let mut sink = Step::new(Slot(3), Slot(4), Op::Copy);
    sink.action.src = Source::Ending(vec![Slot(3).into()]);
    body(vec![entry, value, terminal, sink])
}

fn argument_fields(log: &[inspect::ColumnEvent]) -> Vec<(usize, Vec<&str>)> {
    log.iter()
        .filter_map(|event| {
            let inspect::ColumnEvent::CallInput { keys, rows } = event else {
                return None;
            };
            let mut names: Vec<_> = keys.iter().map(Key::as_ref).collect();
            names.sort_unstable();
            Some((*rows, names))
        })
        .collect()
}

#[test]
fn mapped_return_demand_binds_only_live_inherited_items_on_changing_native_layouts() {
    use inspect::ColumnEvent::*;
    use zen_expression::lane::Dictionary;

    let p = Program::link(vec![
        body(vec![
            mapped_child(0, 1, 1, "items", "stage"),
            mapped_child(1, 2, 2, "stage", "out"),
        ]),
        inherited_result("x + 1", "score"),
        body(vec![compute(Slot(0), Slot(1), "score * 2", "v")]),
    ]);
    for (width, collision) in [(0, false), (256, true), (256, false), (0, true)] {
        let names: Vec<_> = (0..width).map(|i| format!("cold{i}")).collect();
        let mut fields: Vec<_> = names
            .iter()
            .map(|name| (name.as_str(), Column::new(Values::I64(&[6, 7, 8]))))
            .collect();
        if collision {
            fields.insert(0, ("score", Column::new(Values::I64(&[1, 2, 3]))));
        }
        fields.push(("x", Column::new(Values::I64(&[2, 4, 5]))));
        let child = Column::new(Values::Struct {
            fields: &fields,
            len: 3,
        });
        let input = Columns::new(3).column(
            "items",
            Column::new(Values::List {
                offsets: &[0, 2, 2, 3],
                child: Dictionary::Column(&child),
            }),
        );
        for trace in [false, true] {
            inspect::record_columns();
            let r = p.run_sync(
                Id::ROOT,
                Data::input(&input),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
            );
            let log = inspect::columns();
            let first = if collision {
                vec!["score", "x"]
            } else {
                vec!["x"]
            };
            assert_eq!(
                argument_fields(&log),
                [(3, first), (3, vec!["score"])],
                "{log:?}"
            );
            assert!(!log
                .iter()
                .any(|e| matches!(e, Trace("trace materialized row", _))));
            assert_eq!(
                log.contains(&Trace("trace collected items", 3)),
                trace,
                "{log:?}"
            );
            assert!(r.failures.iter().all(Option::is_none));
            assert_eq!(
                r.data.materialize_row(0).to_value(),
                json!({"out":[{"v":6},{"v":10}]})
            );
            assert_eq!(r.data.materialize_row(1).to_value(), json!({"out":[]}));
            assert_eq!(
                r.data.materialize_row(2).to_value(),
                json!({"out":[{"v":12}]})
            );
            if trace {
                for row in 0..3 {
                    let mut source = input.row(row).to_value()["items"].clone();
                    for item in source.as_array_mut().unwrap() {
                        item["score"] = json!(item["x"].as_i64().unwrap() + 1);
                    }
                    let stage = json!({"stage":source});
                    assert_eq!(r.events[row][0].output.to_value(), stage);
                    assert_eq!(r.events[row][1].input.to_value(), stage);
                    for (i, fact) in r.events[row][1].facts.iter().enumerate() {
                        assert_eq!(fact.children[0].input.to_value(), stage["stage"][i]);
                    }
                }
            }
        }
    }
}

#[test]
fn mapped_return_demand_crosses_literal_renames_direct_relays_and_enhanced_reads() {
    let mut relay = Step::new(Slot(0), Slot(1), Op::Call(Id(4)));
    relay.observation = Observation::Transition(Site(8));
    let mut middle = mapped_child(2, 3, 2, "stage", "next");
    middle.action.select = Some(Selector::List {
        path: "stage".into(),
        empty: true,
        fields: vec![
            ("n".into(), "score".into()),
            ("plus".into(), "carry".into()),
            ("probe".into(), "audit".into()),
            ("ignored".into(), "cold".into()),
        ],
        program: LaneProgram::standard(
            "map(stage ?? [], {n: #.score, plus: #.carry, probe: #.audit, ignored: #.cold})",
        )
        .unwrap()
        .into(),
    });
    let mut probe = Step::new(Slot(0), Slot(1), Op::Copy);
    probe.observation = Observation::Project(Site(9), vec!["probe".into()].into());
    let p = Program::link(vec![
        body(vec![
            mapped_child(0, 1, 1, "items", "stage"),
            Step::new(Slot(1), Slot(2), Op::Copy),
            middle,
            mapped_child(3, 4, 3, "next", "out"),
        ]),
        body(vec![relay]),
        inherited_result("n * 2", "m"),
        body(vec![probe, compute(Slot(1), Slot(2), "m + plus", "v")]),
        inherited_result("x + 1", "score"),
    ]);
    for (trace, enhanced) in [(true, true), (true, false), (false, true), (false, false)] {
        let input = json!({"items":[{"x":2,"carry":3,"cold":7,"audit":9}]});
        inspect::record_columns();
        let r = p.run_sync(
            Id::ROOT,
            Data::whole(vec![input.into()]),
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        let expected = if trace && enhanced {
            vec![
                (1, vec!["audit", "carry", "x"]),
                (1, vec!["audit", "carry", "x"]),
                (1, vec!["n", "plus", "probe"]),
                (1, vec!["m", "plus", "probe"]),
            ]
        } else {
            vec![
                (1, vec!["carry", "x"]),
                (1, vec!["carry", "x"]),
                (1, vec!["n", "plus"]),
                (1, vec!["m", "plus"]),
            ]
        };
        assert_eq!(argument_fields(&log), expected, "{log:?}");
        assert!(r.failures[0].is_none());
        assert_eq!(
            r.data.materialize_row(0).to_value(),
            json!({"out":[{"v":9}]})
        );
        if trace {
            let renamed = json!({"n":3,"plus":3,"probe":9,"ignored":7});
            let events = &r.events[0];
            assert_eq!(events[1].facts[0].children[0].input.to_value(), renamed);
            assert_eq!(
                events[2].input.to_value(),
                json!({"next":[{"n":3,"plus":3,"probe":9,"ignored":7,"m":6}]})
            );
            let operands = &events[2].facts[0].children[0].facts[0].operands;
            assert_eq!(operands.len(), usize::from(enhanced));
            if enhanced {
                assert_eq!(operands[0].1.to_value(), 9);
            }
        }
    }
}

#[test]
fn relay_demand_translates_nested_selectors_observations_and_whole_wrappers() {
    let selected = |id, path: &str, output: &str| {
        let mut call = Step::new(Slot(0), Slot(1), Op::Call(Id(id)));
        call.action.select = Some(Selector::Path(LaneProgram::standard(path).unwrap().into()));
        call.action.publish.path = Some(output.into());
        call.observation = Observation::Transition(Site(id));
        call
    };
    let input = Columns::new(1)
        .column("profile.account.arg.x", Column::new(Values::I64(&[3])))
        .column("profile.account.arg.bonus", Column::new(Values::I64(&[5])))
        .column("profile.account.arg.audit", Column::new(Values::I64(&[7])))
        .column("profile.account.arg.cold", Column::new(Values::I64(&[11])))
        .column("profile.account.noise", Column::new(Values::I64(&[13])))
        .column("profile.other", Column::new(Values::I64(&[17])))
        .column("irrelevant", Column::new(Values::I64(&[19])));
    for case in ["narrow", "escape", "dynamic"] {
        let mut inner = selected(3, "arg", "wrapped");
        inner.observation = Observation::Project(Site(3), vec!["wrapped.audit".into()].into());
        if case == "dynamic" {
            inner.action.select = Some(Selector::Expr(
                LaneProgram::standard("arg ?? {}").unwrap().into(),
            ));
        }
        let expr = if case == "escape" {
            "result.outer.wrapped"
        } else {
            "result.outer.wrapped.score + result.outer.wrapped.bonus"
        };
        let p = Program::link(vec![
            body(vec![
                selected(1, "profile", "result"),
                compute(Slot(1), Slot(2), expr, "v"),
            ]),
            body(vec![selected(2, "account", "outer")]),
            body(vec![inner]),
            inherited_result("x + 1", "score"),
        ]);
        for (trace, enhanced) in [(false, false), (true, true), (true, false), (false, true)] {
            inspect::record_columns();
            let r = p.run_sync(
                Id::ROOT,
                Data::input(&input),
                &EvaluationContext::default(),
                Options {
                    trace,
                    enhanced,
                    ..Default::default()
                },
            );
            let log = inspect::columns();
            let calls = argument_fields(&log);
            assert_eq!(calls.len(), 3, "{case} {log:?}");
            if case == "dynamic" {
                assert!(calls[0].1.contains(&"account.arg.cold"), "{log:?}");
                assert_eq!(calls[2].1, [""], "{log:?}");
            } else {
                let mut live = vec!["bonus", "x"];
                if case == "escape" || trace && enhanced {
                    live.insert(0, "audit");
                }
                if case == "escape" {
                    live.insert(2, "cold");
                }
                for ((rows, keys), prefix) in calls.iter().zip(["account.arg.", "arg.", ""]) {
                    let expected: Vec<_> = live.iter().map(|k| format!("{prefix}{k}")).collect();
                    assert_eq!(*rows, 1);
                    assert_eq!(*keys, expected, "{case} {log:?}");
                }
            }
            assert!(r.failures[0].is_none(), "{case} {log:?}");
            let full = json!({"x":3,"bonus":5,"audit":7,"cold":11,"score":4});
            let expected = if case == "escape" {
                full.clone()
            } else {
                json!(9)
            };
            assert_eq!(r.data.materialize_row(0).to_value(), json!({"v":expected}));
            if trace {
                let root = &r.events[0][0];
                assert_eq!(root.output.to_value()["result"]["outer"]["wrapped"], full);
                let middle = &root.facts[0].children[0];
                assert_eq!(middle.input.to_value()["other"], 17);
                let inner = &middle.facts[0].children[0];
                let probes = &inner.facts[0].operands;
                assert_eq!(probes.len(), usize::from(enhanced));
                if enhanced {
                    assert_eq!(probes[0].1.to_value(), 7);
                }
            }
        }
    }
}

#[test]
fn relay_demand_keeps_the_selected_receiver_even_without_named_reads() {
    let mut relay = Step::new(Slot(0), Slot(1), Op::Call(Id(2)));
    relay.action.select = Some(Selector::Path(LaneProgram::standard("arg").unwrap().into()));
    relay.action.publish.path = Some("wrapped".into());
    let mut read = Step::new(Slot(1), Slot(2), Op::Call(Id(3)));
    read.action.select = Some(Selector::Path(
        LaneProgram::standard("wrapped").unwrap().into(),
    ));
    let p = Program::link(vec![
        body(vec![Step::new(Slot(0), Slot(1), Op::Call(Id(1))), read]),
        body(vec![relay]),
        body(vec![Step::new(Slot(0), Slot(1), Op::Copy)]),
        body(vec![compute(Slot(0), Slot(1), "8", "v")]),
    ]);
    let values = [json!([1, 2]).into(), json!(3).into()];
    let input = Columns::new(2)
        .column("arg", Column::new(Values::Any(&values)))
        .column("cold", Column::new(Values::I64(&[5, 8])));
    for trace in [true, false] {
        inspect::record_columns();
        let r = p.run_sync(
            Id::ROOT,
            Data::input(&input),
            &EvaluationContext::default(),
            Options {
                trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        let args = argument_fields(&log);
        assert_eq!(args[0], (2, vec!["arg"]), "{log:?}");
        assert_eq!(args[1], (2, vec![""]), "{log:?}");
        assert!(r.failures.iter().all(Option::is_none));
        for row in 0..2 {
            assert_eq!(r.data.materialize_row(row).to_value(), json!({"v":8}));
        }
    }
}

#[test]
fn mapped_return_demand_preserves_patch_collisions_and_inline_consumer_reads() {
    use lookup::{Cell, Mode, Rule};
    let first = mapped_child(0, 1, 1, "items", "stage");
    let mut read = compute(Slot(1), Slot(2), "score.keep", "v");
    read.action.map = Some(Map {
        path: "stage".into(),
        ..Default::default()
    });
    let mut table = read.clone();
    table.action.op = Op::Lookup(Arc::new(Lookup::new(
        Mode::First,
        vec![None],
        vec![("v".into(), false)],
        vec![Rule {
            tests: vec![None],
            values: vec![Some(Cell::new(
                LaneProgram::standard("score.keep").unwrap(),
                0,
            ))],
        }],
    )));
    table.observation = Observation::Project(Site(2), vec!["audit".into()].into());
    for (consumer, probe) in [(read, false), (table, true)] {
        let p = Program::link(vec![
            body(vec![first.clone(), consumer]),
            inherited_result("delta", "score"),
        ]);
        for (trace, enhanced) in [(true, false), (true, true), (false, true)] {
            let item = Variable::from(json!({
                "score":{"keep":4,"remove":null},"audit":7,"cold":8,
                "delta":{"keep":4,"remove":null}
            }));
            let same = item.depth_clone(1);
            same.dot_insert("delta", item.dot("score").unwrap());
            let row = Variable::empty_object();
            row.dot_insert("items", Variable::from_array(vec![item, same]));
            inspect::record_columns();
            let r = p.run_sync(
                Id::ROOT,
                Data::whole(vec![row]),
                &EvaluationContext::default(),
                Options {
                    trace,
                    enhanced,
                    ..Default::default()
                },
            );
            let log = inspect::columns();
            let keys = if probe && trace && enhanced {
                vec!["audit", "delta", "score"]
            } else {
                vec!["delta", "score"]
            };
            assert_eq!(argument_fields(&log), [(2, keys)], "{log:?}");
            assert!(r.failures[0].is_none());
            assert_eq!(
                r.data.materialize_row(0).to_value(),
                json!([{"v":4},{"v":4}])
            );
            if trace {
                let stage = r.events[0][0].output.to_value();
                assert_eq!(stage["stage"][0]["score"], json!({"keep":4}));
                assert_eq!(stage["stage"][1]["score"], json!({"keep":4,"remove":null}));
                assert_eq!(stage["stage"][1]["cold"], 8);
                if !probe {
                    assert_eq!(r.events[0][1].input.to_value(), stage);
                }
            }
        }
    }
}

#[test]
fn mapped_return_demand_stops_at_whole_list_readers_history_and_mutation() {
    for case in ["root", "selector", "patch", "reader", "history", "mutation"] {
        let mut first = mapped_child(0, 1, 1, "items", "stage");
        let mut read = mapped_child(1, 2, 2, "stage", "out");
        let mut consumer = "score";
        match case {
            "root" => consumer = "len(keys($root))",
            "selector" => {
                read.action.select = Some(Selector::Expr(
                    LaneProgram::standard("stage ?? []").unwrap().into(),
                ));
            }
            "patch" => read.action.publish.mode = Write::Patch,
            "history" => first.action.remember = Some(Snapshot::Whole("snapshot".into())),
            "mutation" => consumer = "v = cold; v.n = score; v.n",
            _ => {}
        }
        let mut parent = body(vec![first, read]);
        if case == "reader" {
            parent.steps.push(Step::new(Slot(1), Slot(3), Op::Copy));
            parent.result = Slot(3);
        }
        let p = Program::link(vec![
            parent,
            inherited_result("x + 1", "score"),
            body(vec![compute(Slot(0), Slot(1), consumer, "v")]),
        ]);
        let bindings::Binding::Call(call) = &p.functions[0].code[0].step.binding else {
            unreachable!()
        };
        for trace in [true, false] {
            let binding = call.binding(trace, false);
            assert!(
                binding.opening().is_none() && binding.demand.is_empty(),
                "{case}"
            );
            let row = json!({"items":[{"x":4,"cold":{"n":7}}]});
            let r = run(&p, vec![row], trace);
            assert!(r.failures[0].is_none(), "{case}");
            let value = r.data.materialize_row(0).to_value();
            if case == "reader" || case == "patch" {
                assert_eq!(value["stage"][0], json!({"x":4,"cold":{"n":7},"score":5}));
            }
            if case != "reader" {
                assert_eq!(
                    value["out"][0]["v"],
                    if case == "root" { 3 } else { 5 },
                    "{case}"
                );
            }
            if case == "patch" {
                assert_eq!(value["out"][0]["cold"]["n"], 7);
            }
        }
    }
}

#[test]
fn mapped_return_demand_keeps_unused_draws_errors_and_wave_coordinates() {
    use zen_expression::context::Pinned;
    let child = inherited_result("x > 0 ? rand(100) : 1 + {}", "unused");
    let Op::Compute(code) = &child.steps[1].action.op else {
        unreachable!()
    };
    let draw = code
        .program
        .lane()
        .program()
        .steps
        .iter()
        .find_map(|s| match &s.op {
            zen_expression::lane::Op::Call { draw, .. } => Some(*draw),
            _ => None,
        })
        .unwrap();
    let p = Program::link(vec![
        body(vec![
            mapped_child(0, 1, 1, "items", "stage"),
            mapped_child(1, 2, 2, "stage", "out"),
        ]),
        child,
        body(vec![compute(Slot(0), Slot(1), "8", "v")]),
    ]);
    let fresh = || {
        EvaluationContext::batch(Pinned {
            seed: Some(7),
            ..Default::default()
        })
    };
    for trace in [true, false] {
        let context = fresh();
        let expected = fresh();
        inspect::record_columns();
        let r = p.run_sync(
            Id::ROOT,
            Data::whole(vec![
                json!({"items":[{"x":1,"cold":2},{"x":2,"cold":3}]}).into(),
                json!({"items":[{"x":0,"cold":4},{"x":1,"cold":5}]}).into(),
            ]),
            &context.rows(&[4, 7]),
            Options {
                trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        let args = argument_fields(&log);
        let issued = args
            .iter()
            .filter(|(_, keys)| !keys.is_empty())
            .map(|(n, _)| *n)
            .sum::<usize>();
        assert_eq!(issued, 3, "{log:?}");
        assert!(
            args.iter()
                .all(|(_, keys)| keys.is_empty() || keys.as_slice() == ["x"]),
            "{log:?}"
        );
        assert!(r.failures[0].is_none());
        let failure = r.failures[1].as_ref().unwrap();
        assert_eq!(failure.site, Some(Site(1)));
        assert_eq!(failure.child.as_ref().unwrap().site, Some(Site(2)));
        assert_eq!(
            r.data.materialize_row(0).to_value(),
            json!({"out":[{"v":8},{"v":8}]})
        );
        if trace {
            let stage = r.events[0][0].output.to_value();
            assert_eq!(stage["stage"][0]["cold"], 2);
            assert_eq!(stage["stage"][1]["cold"], 3);
            assert_eq!(r.events[0][1].input.to_value(), stage);
        }
        for row in [4, 7] {
            for i in 0..2 {
                let reference = expected.at(row).item(i);
                if row == 4 {
                    reference.next_u64(0, draw);
                }
                assert_eq!(
                    context.at(row).item(i).next_u64(0, draw),
                    reference.next_u64(0, draw)
                );
            }
        }
    }
}

#[test]
fn synchronous_activation_is_bounded_across_calls_and_demands() {
    use effects::Activation;
    let mut bodies: Vec<_> = (0..6)
        .map(|id| {
            let op = if id % 2 == 0 {
                Op::Call(Id(id + 1))
            } else {
                Op::Demand(vec![Id(id + 1)])
            };
            body(vec![Step::new(Slot(0), Slot(0), op)])
        })
        .collect();
    bodies.push(body(vec![Step::new(Slot(0), Slot(1), Op::Copy)]));
    let p = Program::link(bodies);
    assert_eq!(p.functions[0].effects.activation, Activation::Deep);
    assert_eq!(p.functions[3].effects.activation, Activation::Ready(4));
    assert_eq!(p.functions[6].effects.activation, Activation::Ready(1));
    let recursive = Program::link(vec![body(vec![Step::new(
        Slot(0),
        Slot(1),
        Op::Call(Id(0)),
    )])]);
    assert_eq!(
        recursive.functions[0].effects.activation,
        Activation::Recursive
    );
}

#[tokio::test]
async fn validation_can_suspend_below_a_tileable_call_without_reissuing_the_host() {
    use inspect::ColumnEvent::*;
    struct Validator(usize);
    impl Host for Validator {
        fn invoke(&mut self, _: Site, request: External) -> Pending<'_> {
            self.0 += 1;
            Box::pin(async move {
                tokio::task::yield_now().await;
                Ok((request.input, None))
            })
        }
    }
    let p = Program::link(vec![
        body(vec![Step::new(Slot(0), Slot(1), Op::Call(Id(1)))]),
        body(vec![Step::new(Slot(0), Slot(1), Op::Call(Id(2)))]),
        body(vec![Step::new(Slot(0), Slot(1), Op::Validate(Site(7)))]),
    ]);
    assert!(p.tileable(Id::ROOT));
    assert_eq!(
        p.functions[0].effects.activation,
        effects::Activation::External
    );
    let mut host = Validator(0);
    inspect::record_columns();
    let result = p
        .run(
            Id::ROOT,
            Data::whole(vec![json!({"x":1}).into()]),
            &EvaluationContext::default(),
            Options::default(),
            &mut host,
        )
        .await;
    assert_eq!(host.0, 1);
    assert_eq!(result.data.materialize_row(0).to_value(), json!({"x":1}));
    assert_eq!(
        inspect::columns()
            .iter()
            .filter(|e| **e == Domain("boxed external activation", 1))
            .count(),
        2
    );
}

fn trace_units(log: &[inspect::ColumnEvent], operation: &str) -> usize {
    log.iter()
        .map(|event| match event {
            inspect::ColumnEvent::Trace(key, n) if *key == operation => *n,
            _ => 0,
        })
        .sum()
}

mod mapped;

fn replacing_graph(expr: &str, key: &str, site: usize) -> Body {
    single_graph(compute(Slot(1), Slot(2), expr, key), site)
}

fn single_graph(mut op: Step, site: usize) -> Body {
    let mut entry = Step::new(Slot(0), Slot(1), Op::Copy);
    entry.action.inherit = true;
    entry.observation = Observation::Transition(Site(site));
    op.action.src = Source::Join(vec![Slot(1).into()]);
    op.observation = Observation::Transition(Site(site + 1));
    let mut output = Step::new(Slot(2), Slot(3), Op::Copy);
    output.action.src = Source::Join(vec![Slot(2).into()]);
    output.action.terminal = true;
    output.observation = Observation::Transition(Site(site + 2));
    let mut sink = Step::new(Slot(3), Slot(4), Op::Copy);
    sink.action.src = Source::Ending(vec![Slot(3).into()]);
    body(vec![entry, op, output, sink])
}

fn masked_call(edges: Vec<Edge>, dst: usize, target: usize) -> Step {
    let mut step = Step::new(Slot(0), Slot(dst), Op::Call(Id(target)));
    step.action.src = Source::Join(edges);
    step.observation = Observation::Transition(Site(dst));
    step
}

fn masked_pair(predicate: &str, child: Body, skip: &str) -> Program {
    let mut other = compute(Slot(1), Slot(3), skip, "answer");
    other.action.src = Source::Join(vec![route(Slot(1), 1)]);
    let mut exit = joined(vec![Slot(3).into(), Slot(2).into()], Slot(4));
    exit.action.terminal = true;
    exit.observation = Observation::Transition(Site(4));
    let mut sink = Step::new(Slot(4), Slot(5), Op::Copy);
    sink.action.src = Source::Ending(vec![Slot(4).into()]);
    Program::link(vec![
        body(vec![
            split(Slot(0), Slot(1), true, &[predicate, ""]),
            masked_call(vec![route(Slot(1), 0)], 2, 1),
            other,
            exit,
            sink,
        ]),
        child,
    ])
}

#[test]
fn linked_root_fields_use_the_latest_version_in_calls_and_masks() {
    use inspect::ColumnEvent::Domain;
    let input = Columns::new(3)
        .column("seed", Column::new(Values::I64(&[2, 4, 6])))
        .column("x", Column::new(Values::I64(&[30, 40, 50])));
    let mut update = compute(Slot(0), Slot(1), "seed + 1", "x");
    update.action.publish.mode = Write::Patch;
    let mut call = Step::new(Slot(1), Slot(2), Op::Call(Id(1)));
    call.observation = Observation::Transition(Site(2));
    let caller = Program::link(vec![
        body(vec![
            update,
            call,
            compute(Slot(2), Slot(3), "$root.score + 1", "v"),
        ]),
        replacing_graph("$root.x * 2", "score", 10),
    ]);
    let branch = masked_pair(
        "$root.x == 40",
        replacing_graph("$root.x * 2", "answer", 10),
        "$root.x + 1",
    );
    for trace in [false, true] {
        let run = |program: &Program| {
            program.run_sync(
                Id::ROOT,
                Data::input(&input),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
            )
        };
        inspect::record_columns();
        let actual = run(&caller);
        let log = inspect::columns();
        assert!(!actual.failures.any());
        assert!(log.contains(&Domain("root column rows", 3)), "{log:?}");
        assert!(log.contains(&Domain("inline child", 3)), "{log:?}");
        if trace {
            let call = &actual.events[1][1];
            assert_eq!(call.input.to_value(), json!({"seed":4,"x":5}));
            assert_eq!(
                call.facts[0].children[0].input.to_value(),
                call.input.to_value()
            );
            assert_eq!(call.output.to_value(), json!({"score":10}));
        }
        for (row, v) in [7, 11, 15].into_iter().enumerate() {
            assert_eq!(actual.data.materialize_row(row).to_value(), json!({"v":v}));
        }
        inspect::record_columns();
        let actual = run(&branch);
        let log = inspect::columns();
        assert!(!actual.failures.any());
        assert!(log.contains(&Domain("masked child", 1)), "{log:?}");
        assert!(log.contains(&Domain("root column rows", 1)), "{log:?}");
        for (row, v) in [31, 80, 51].into_iter().enumerate() {
            assert_eq!(
                actual.data.materialize_row(row).to_value(),
                json!({"answer":v})
            );
        }
    }
}

#[test]
fn a_sparse_child_and_its_sibling_share_one_register_join() {
    use inspect::ColumnEvent::*;
    let xs = (0..1024).collect::<Vec<i64>>();
    let input = Columns::new(xs.len())
        .column("x", Column::new(Values::I64(&xs)))
        .column("cold", Column::new(Values::I64(&xs)));
    for stride in [2, 97] {
        let mut child = replacing_graph("x == 0 ? null : x * 2", "answer", 10);
        child.steps[1].observation = Observation::Project(Site(11), vec!["answer".into()].into());
        let program = masked_pair(&format!("x % {stride} == 0"), child, "x + 1");
        assert!(program.functions[0].code[0].branch.is_some());
        for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
            inspect::record_columns();
            let actual = program.run_sync(
                Id::ROOT,
                Data::input(&input),
                &EvaluationContext::default(),
                Options {
                    trace,
                    enhanced,
                    ..Default::default()
                },
            );
            let log = inspect::columns();
            let selected = xs.len().div_ceil(stride);
            assert!(log.contains(&Domain("masked child", selected)), "{log:?}");
            assert!(log.contains(&Join {
                rows: xs.len(),
                fields: 1
            }));
            assert_eq!(log.iter().filter(|e| matches!(e, Publish(_))).count(), 1);
            let sizes: Vec<_> = log
                .iter()
                .filter_map(|e| match e {
                    Issue { rows, .. } => Some(*rows),
                    _ => None,
                })
                .collect();
            assert_eq!(sizes, [selected, xs.len() - selected]);
            assert!(actual.failures.iter().all(Option::is_none));
            assert_eq!(actual.data.materialize_row(0).to_value(), json!({}));
            for row in 1..xs.len() {
                let value = if row % stride == 0 { row * 2 } else { row + 1 };
                assert_eq!(
                    actual.data.materialize_row(row).to_value(),
                    json!({"answer":value})
                );
            }
            if trace {
                let call = &actual.events[0][1];
                assert_eq!(call.site, Site(2));
                assert_eq!(call.output.to_value(), json!({}));
                let nested = &call.facts[0].children;
                assert_eq!(
                    nested.iter().map(|e| e.site).collect::<Vec<_>>(),
                    [Site(10), Site(11), Site(12)]
                );
                assert_eq!(nested[0].input.to_value(), input.row(0).to_value());
                assert_eq!(nested[2].output.to_value(), json!({"answer":null}));
                let sample = &actual.events[stride][1].facts[0].children[1].facts[0];
                assert_eq!(sample.writes[0].1.to_value(), stride * 2);
                assert_eq!(sample.operands.len(), usize::from(enhanced));
                assert_eq!(actual.events[1][1].site, Site(3));
                assert_eq!(actual.events[1][2].output.to_value(), json!({"answer":2}));
            }
        }
    }
}

#[test]
fn masked_enhanced_call_operands_follow_the_ending_at_selected_positions() {
    use inspect::ColumnEvent::*;
    let mut call = masked_call(vec![route(Slot(1), 0)], 2, 1);
    call.observation = Observation::Project(Site(2), vec!["answer".into(), "hidden".into()].into());
    let mut other = compute(Slot(1), Slot(3), "x + 10", "answer");
    other.action.src = Source::Join(vec![route(Slot(1), 1)]);
    let mut exit = joined(vec![Slot(3).into(), Slot(2).into()], Slot(4));
    exit.action.terminal = true;
    exit.observation = Observation::Transition(Site(4));
    let mut sink = Step::new(Slot(4), Slot(5), Op::Copy);
    sink.action.src = Source::Ending(vec![Slot(4).into()]);
    let program = Program::link(vec![
        body(vec![
            split(Slot(0), Slot(1), true, &["x % 2 == 1", ""]),
            call,
            other,
            exit,
            sink,
        ]),
        replacing_graph("x == 3 ? null : (x == 5 ? 1 + {} : x + 1)", "answer", 10),
    ]);
    let input = Columns::new(6)
        .column("x", Column::new(Values::I64(&[0, 1, 2, 3, 4, 5])))
        .column(
            "hidden",
            Column::new(Values::I64(&[30, 31, 32, 33, 34, 35])),
        );
    for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
        inspect::record_columns();
        let actual = program.run_sync(
            Id::ROOT,
            Data::input(&input),
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(log.contains(&Domain("masked child", 3)), "{log:?}");
        for (row, answer) in [(0, 10), (1, 2), (2, 12), (4, 14)] {
            assert_eq!(
                actual.data.materialize_row(row).to_value(),
                json!({"answer":answer})
            );
        }
        assert_eq!(actual.data.materialize_row(3).to_value(), json!({}));
        let failed = actual.failures[5].as_ref().unwrap();
        assert_eq!(failed.site, Some(Site(2)));
        assert_eq!(failed.child.as_ref().unwrap().site, Some(Site(11)));
        if !trace {
            continue;
        }
        assert!(log.contains(&Trace("trace child event slots", 3)));
        let known = &actual.events[1][1].facts[0];
        assert_eq!(known.children[0].input.to_value(), input.row(1).to_value());
        assert_eq!(known.operands.len(), usize::from(enhanced));
        if enhanced {
            assert_eq!(known.operands[0].0.as_ref(), "answer");
            assert_eq!(known.operands[0].1.to_value(), 2);
        }
        let empty = &actual.events[3][1].facts[0];
        assert!(empty.operands.is_empty());
        assert_eq!(empty.children[2].output.to_value(), json!({"answer":null}));
        assert_eq!(actual.events[3][2].output.to_value(), json!({}));
        let error = &actual.events[5][1].facts[0];
        assert!(error.skipped && error.operands.is_empty());
        assert!(error.children[1].failed);
    }
}

#[test]
fn masked_child_chains_keep_caller_sites_after_a_fault_in_each_stage() {
    use crate::compiled::controls::Controls;
    use inspect::ColumnEvent::*;
    let mut skip = compute(Slot(1), Slot(4), "x + 100", "y");
    skip.action.src = Source::Join(vec![route(Slot(1), 1)]);
    let mut first = compute(Slot(0), Slot(1), "x == 2 ? 1 + {} : x + 1", "n");
    first.observation = Observation::Transition(Site(11));
    let mut second = compute(Slot(1), Slot(2), "n == 5 ? 1 + {} : n + 1", "y");
    second.observation = Observation::Transition(Site(12));
    let program = Program::link(vec![
        body(vec![
            split(Slot(0), Slot(1), true, &["x % 2 == 0", ""]),
            masked_call(vec![route(Slot(1), 0)], 2, 1),
            masked_call(vec![Slot(2).into()], 3, 2),
            skip,
            masked_call(vec![Slot(3).into(), Slot(4).into()], 5, 3),
            masked_call(vec![Slot(5).into()], 6, 4),
            patch(Slot(6).into(), Slot(7), "score + 10", "marker"),
        ]),
        body(vec![first, second]),
        replacing_graph("y == 8 ? 1 + {} : y", "y", 20),
        replacing_graph("y == 10 ? 1 + {} : y + 1", "z", 30),
        replacing_graph("z == 13 ? 1 + {} : z * 2", "score", 40),
    ]);
    let xs = (0..11).collect::<Vec<i64>>();
    let input = Columns::new(xs.len()).column("x", Column::new(Values::I64(&xs)));
    for trace in [false, true] {
        let run = || {
            program.run_sync(
                Id::ROOT,
                Data::input(&input),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
            )
        };
        inspect::record_columns();
        let actual = run();
        let log = inspect::columns();
        let active: Vec<_> = log
            .iter()
            .filter_map(|e| match e {
                Domain("masked child", rows) => Some(*rows),
                _ => None,
            })
            .collect();
        assert_eq!(active, [6, 4, 8, 7], "{log:?}");
        let issued = log
            .iter()
            .filter_map(|e| match e {
                Trace("trace child result rows", len) => Some(*len),
                _ => None,
            })
            .collect::<Vec<_>>();
        if trace {
            assert_eq!(issued, [6, 5, 4, 8, 7]);
            assert!(log.contains(&Trace("trace child survivors", 5)));
            let nested = &actual.events[8][1].facts[0].children;
            assert_eq!(nested[1].input.to_value(), json!({"n":9}));
            assert_eq!(nested[1].output.to_value(), json!({"y":10}));
        } else {
            assert!(issued.is_empty());
        }
        assert_eq!(log.iter().filter(|e| matches!(e, Publish(_))).count(), 1);
        let separate = Controls {
            separate_blocks: true,
            ..Default::default()
        }
        .run(run);
        for (row, outer, inner) in [(2, 2, 11), (4, 2, 12), (6, 3, 21), (8, 5, 31), (10, 6, 41)] {
            for result in [&actual, &separate] {
                let fault = result.failures[row].as_ref().unwrap();
                assert_eq!(fault.site, Some(Site(outer)));
                assert_eq!(fault.child.as_ref().unwrap().site, Some(Site(inner)));
                if trace {
                    let event = result.events[row].last().unwrap();
                    assert!(event.failed && event.facts[0].skipped);
                    assert_eq!(event.site, Site(outer));
                    let nested = event.facts[0].children.last().unwrap();
                    assert!(nested.failed);
                    assert_eq!(nested.site, Site(inner));
                }
            }
        }
        for row in [0, 1, 3, 5, 7, 9] {
            let expected = if row == 0 { 6 } else { (row + 101) * 2 };
            let output = json!({"score":expected, "marker":expected + 10});
            for result in [&actual, &separate] {
                assert!(result.failures[row].is_none());
                assert_eq!(result.data.materialize_row(row).to_value(), output);
                if trace {
                    assert_eq!(result.events[row].last().unwrap().output.to_value(), output);
                }
            }
        }
    }
}

#[test]
fn masked_child_admission_precedes_routing_and_respects_depth_and_draws() {
    use inspect::ColumnEvent::*;
    let program = masked_pair("x == 0", replacing_graph("x + 1", "answer", 10), "x + 2");
    let input = Columns::new(2).column("x", Column::new(Values::I64(&[1, 0])));
    inspect::record_columns();
    let result = program.run_sync(
        Id::ROOT,
        Data::input(&input),
        &EvaluationContext::default(),
        Options {
            max_depth: 1,
            trace: true,
            ..Default::default()
        },
    );
    assert!(!inspect::columns()
        .iter()
        .any(|e| matches!(e, Domain("masked child", _))));
    assert_eq!(
        result.data.materialize_row(0).to_value(),
        json!({"answer":3})
    );
    assert!(result.failures[0].is_none());
    let fault = result.failures[1].as_ref().unwrap();
    assert!(matches!(fault.reason, Reason::Depth));
    assert_eq!(fault.site, Some(Site(2)));
    assert!(fault.child.is_none());
    assert_eq!(
        result.events[1]
            .iter()
            .filter(|e| e.site == Site(1))
            .count(),
        1
    );
    let random = masked_pair("x == 0", replacing_graph("rand(100)", "answer", 10), "x");
    assert!(!random.functions[0].code[1].schedule.masked());
    assert!(random.functions[0].code[0].branch.is_none());

    // A sibling that reads the same direct input still owns a memo
    // dependency, even when both calls occur after a branch selection.
    let mut arm = compute(Slot(1), Slot(2), "x", "x");
    arm.action.src = Source::Join(vec![route(Slot(1), 0)]);
    let shared = Program::link(vec![
        body(vec![
            split(Slot(0), Slot(1), true, &["x == 0", ""]),
            arm,
            masked_call(vec![Slot(2).into()], 3, 1),
            masked_call(vec![Slot(2).into()], 4, 1),
            joined(vec![Slot(3).into(), Slot(4).into()], Slot(5)),
        ]),
        replacing_graph("x + 1", "answer", 10),
    ]);
    let code = &shared.functions[0].code;
    assert_eq!(code[2].step.memo, plan::Memo::Save);
    assert_eq!(code[3].step.memo, plan::Memo::Reuse(Slot(3)));
    assert!(!code[2].schedule.masked() && !code[3].schedule.masked());
}

#[test]
fn replacing_children_keep_repeated_native_reads_shared_across_layouts() {
    use inspect::ColumnEvent::Domain;
    let child = || replacing_graph("[x, flag > 0 ? x : null]", "answer", 10);
    let direct = Program::link(vec![
        body(vec![Step::new(Slot(0), Slot(1), Op::Call(Id(1)))]),
        child(),
    ]);
    let masked = masked_pair("flag > 0", child(), "0");
    for trace in [false, true] {
        for structured in [false, true, false] {
            let input = Columns::new(2)
                .column("flag", Column::new(Values::I64(&[1, 0])))
                .column(
                    if structured { "x.v" } else { "x" },
                    Column::new(Values::I64(&[3, 5])),
                );
            for (program, routed) in [(&direct, false), (&masked, true)] {
                inspect::record_columns();
                let result = program.run_sync(
                    Id::ROOT,
                    Data::input(&input),
                    &EvaluationContext::default(),
                    Options {
                        trace,
                        ..Default::default()
                    },
                );
                let log = inspect::columns();
                assert!(!result.failures.any(), "{log:?}");
                assert_eq!(log.contains(&Domain("masked child", 1)), routed, "{log:?}");
                assert_eq!(
                    log.contains(&Domain("inline child", 2)),
                    !routed && !structured,
                    "{log:?}"
                );
                let answer = result.data.materialize_row(0).dot("answer").unwrap();
                if structured {
                    assert_eq!(answer.to_value(), json!([{"v":3},{"v":3}]));
                    let values = answer.as_array().unwrap();
                    let values = values.borrow();
                    assert!(Rc::ptr_eq(
                        &values[0].as_object().unwrap(),
                        &values[1].as_object().unwrap(),
                    ));
                } else {
                    assert_eq!(answer.to_value(), json!([3, 3]));
                }
                if routed {
                    assert_eq!(
                        result.data.materialize_row(1).to_value(),
                        json!({"answer":0})
                    );
                }
            }
        }
    }
}

#[test]
fn normalizing_a_masked_child_does_not_change_the_sibling_import() {
    use crate::compiled::leaf::Leaf;
    use inspect::ColumnEvent::*;
    let program = masked_pair("x == 0", replacing_graph("on", "answer", 10), "on");
    let date = zen_expression::DateValue::from_text("2025-03-22").unwrap();
    let input = Data::from_fields(
        2,
        vec![
            (
                "x".into(),
                Leaf::input(Column::new(Values::I64(&[0, 1])), 2),
            ),
            ("on".into(), Leaf::Any(Rc::from([date.clone(), date]))),
        ],
    );
    inspect::record_columns();
    let run = program.run_sync(
        Id::ROOT,
        input,
        &EvaluationContext::default(),
        Options::default(),
    );
    assert!(inspect::columns().contains(&Domain("masked child", 1)));
    let output = run.data.materialize_field("answer");
    assert!(matches!(output.materialize(0), Variable::String(_)));
    assert!(zen_expression::DateValue::is(&output.materialize(1)));
}

#[test]
fn composed_calls_locate_each_fault_after_compaction() {
    use crate::compiled::controls::Controls;
    use inspect::ColumnEvent::*;
    let mut a = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    a.observation = Observation::Transition(Site(5));
    let local = compute(Slot(1), Slot(2), "score == 4 ? 1 + {} : score + 1", "x");
    let mut b = Step::new(Slot(2), Slot(3), Op::Call(Id(2)));
    b.observation = Observation::Transition(Site(7));
    let program = Program::link(vec![
        body(vec![a, local, b]),
        replacing_graph("x == 1 ? 1 + {} : x + 1", "score", 10),
        replacing_graph("x == 9 ? 1 + {} : x + 1", "answer", 20),
    ]);
    let input = Columns::new(9).column("x", Column::new(Values::I64(&[0, 1, 2, 3, 4, 5, 6, 7, 8])));
    for trace in [false, true] {
        let evaluate = || {
            program.run_sync(
                Id::ROOT,
                Data::input(&input),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
            )
        };
        inspect::record_columns();
        let actual = evaluate();
        let log = inspect::columns();
        assert!(log.contains(&Domain("inline child", 9)), "{log:?}");
        assert!(log.contains(&Domain("inline child", 7)), "{log:?}");
        assert_eq!(log.iter().filter(|e| matches!(e, Publish(_))).count(), 1);
        let sizes = log
            .iter()
            .filter_map(|e| match e {
                Issue { rows, .. } => Some(*rows),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(sizes, [9, 8, 7]);
        if trace {
            assert!(log.contains(&Trace("trace child event slots", 7)));
            assert_eq!(trace_units(&log, "trace event owners"), 2);
            assert_eq!(trace_units(&log, "trace event allocations"), 3);
            assert_eq!(trace_units(&log, "trace event growth"), 0);
            assert_eq!(trace_units(&log, "trace fact allocations"), 0);
            let called = &actual.events[7][2].facts[0].children;
            assert_eq!(
                called.iter().map(|e| e.site).collect::<Vec<_>>(),
                [Site(20), Site(21)]
            );
            assert!(called[1].failed);
            let success = &actual.events[8][2].facts[0].children;
            assert_eq!(success[0].input.to_value(), json!({"x":10}));
            assert_eq!(success[2].output.to_value(), json!({"answer":11}));
        }
        let separate = Controls {
            separate_blocks: true,
            ..Default::default()
        }
        .run(evaluate);
        for (row, outer, inner) in [(1, 5, Some(11)), (3, 2, None), (7, 7, Some(21))] {
            for run in [&actual, &separate] {
                let fault = run.failures[row].as_ref().unwrap();
                assert_eq!(fault.site, Some(Site(outer)));
                assert_eq!(fault.child.as_ref().and_then(|f| f.site), inner.map(Site));
            }
        }
        for row in [0, 2, 4, 5, 6, 8] {
            assert!(actual.failures[row].is_none());
            assert_eq!(
                actual.data.materialize_row(row).to_value(),
                json!({"answer":row + 3})
            );
        }
    }
}

#[test]
fn repeated_calls_keep_graph_deletions_and_admit_depth_before_work() {
    use inspect::ColumnEvent::*;
    let program = Program::link(vec![
        body(vec![
            Step::new(Slot(0), Slot(1), Op::Call(Id(1))),
            Step::new(Slot(1), Slot(2), Op::Call(Id(1))),
        ]),
        replacing_graph("x == 1 ? null : (x ?? 0) + 1", "x", 10),
    ]);
    let input = Columns::new(3).column("x", Column::new(Values::I64(&[0, 1, 2])));
    for depth in [usize::MAX, 0] {
        inspect::record_columns();
        let run = program.run_sync(
            Id::ROOT,
            Data::input(&input),
            &EvaluationContext::default(),
            Options {
                depth,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        if depth != 0 {
            assert!(!log
                .iter()
                .any(|e| matches!(e, Domain("inline child", _) | Issue { .. })));
            assert!(run.failures.iter().all(|f| f
                .as_ref()
                .is_some_and(|e| matches!(e.reason, Reason::Depth))));
        } else {
            assert!(run.failures.iter().all(Option::is_none));
            assert_eq!(
                log.iter()
                    .filter(|e| **e == Domain("inline child", 3))
                    .count(),
                2,
                "{log:?}"
            );
            assert_eq!(run.data.materialize_row(0).to_value(), json!({}));
            assert_eq!(run.data.materialize_row(1).to_value(), json!({"x":1}));
            assert_eq!(run.data.materialize_row(2).to_value(), json!({"x":4}));
        }
    }
}

#[test]
fn selected_child_preserves_sparse_records_and_empty_wrappers() {
    use inspect::ColumnEvent::*;
    let mut call = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    call.observation = Observation::Transition(Site(5));
    call.action.select = Some(Selector::Path(
        LaneProgram::standard("source").unwrap().into(),
    ));
    call.action.publish.path = Some("out".into());
    let program = Program::link(vec![
        body(vec![call]),
        replacing_graph("x == 1 ? null : (x ?? 0) + 1", "value", 10),
    ]);
    let input = Columns::new(3)
        .column("source.x", Column::new(Values::I64(&[1, 3, 6])))
        .column("other", Column::new(Values::I64(&[99, 99, 99])));
    for trace in [false, true] {
        inspect::record_columns();
        let r = program.run_sync(
            Id::ROOT,
            Data::input(&input),
            &EvaluationContext::default(),
            Options {
                trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(
            log.contains(&Domain("inline projected child", 3)),
            "{log:?}"
        );
        assert!(log.contains(&Domain("inline child", 3)), "{log:?}");
        assert_eq!(argument_fields(&log), [(3, vec!["x"])]);
        assert!(log.contains(&Domain("call field issue", 3)), "{log:?}");
        assert!(!log
            .iter()
            .any(|e| matches!(e, Bind(..) | Retire(_) | Publish(_))));
        assert!(r.failures.iter().all(Option::is_none));
        assert_eq!(r.data.materialize_row(0).to_value(), json!({"out":{}}));
        assert_eq!(
            r.data.materialize_row(2).to_value(),
            json!({"out":{"value":7}})
        );
        if trace {
            let child = &r.events[0][0].facts[0].children;
            assert_eq!(child[0].input.to_value(), json!({"x":1}));
            assert_eq!(child[2].output.to_value(), json!({"value":null}));
        }
    }
}

#[test]
fn mapped_register_body_preserves_irregular_item_order_and_faults() {
    use inspect::ColumnEvent::*;
    let program = Program::link(vec![
        body(vec![mapped_child(0, 1, 1, "items", "out")]),
        replacing_graph("x == 9 ? 1 + {} : (x ?? 0) + 1", "score", 10),
    ]);
    for trace in [false, true] {
        inspect::record_columns();
        let r = run(
            &program,
            vec![
                json!({"items":[{"x":2},7,{},{"x":5}]}),
                json!({"items":[]}),
                json!({"items":[{"x":9},{"x":4}]}),
            ],
            trace,
        );
        let log = inspect::columns();
        let rows: usize = log
            .iter()
            .filter_map(|event| match event {
                Domain("selected register child", n) => Some(*n),
                _ => None,
            })
            .sum();
        assert_eq!(rows, 6, "{log:?}");
        let issued: usize = log
            .iter()
            .filter_map(|event| match event {
                FieldIssue { rows, .. } => Some(*rows),
                _ => None,
            })
            .sum();
        assert_eq!(issued, rows, "{log:?}");
        assert!(r.failures[0].is_none() && r.failures[1].is_none());
        assert_eq!(
            r.data.materialize_row(0).to_value(),
            json!({"out":[{"score":3},{"score":1},{"score":1},{"score":6}]})
        );
        assert_eq!(r.data.materialize_row(1).to_value(), json!({"out":[]}));
        let err = r.failures[2].as_ref().unwrap();
        assert_eq!(err.site, Some(Site(1)));
        assert_eq!(err.child.as_ref().unwrap().site, Some(Site(11)));
        if trace {
            let items = &r.events[0][0].facts;
            assert_eq!(items[1].ordinal, Some(1));
            assert_eq!(items[1].children[0].input.to_value(), json!(7));
            assert_eq!(items[1].children[1].input.to_value(), json!({}));
            assert_eq!(items[3].children[2].output.to_value(), json!({"score":6}));
        }
    }
}

#[test]
fn child_register_interval_keeps_unused_faults_and_the_graph_exit() {
    use inspect::ColumnEvent::*;
    let mut entry = Step::new(Slot(0), Slot(1), Op::Copy);
    entry.action.inherit = true;
    entry.observation = Observation::Transition(Site(10));
    let mut check = compute(Slot(1), Slot(2), "x == 0 ? 1 + {} : x", "unused");
    check.action.src = Source::Join(vec![Slot(1).into()]);
    check.action.publish.mode = Write::Patch;
    check.observation = Observation::Transition(Site(11));
    let mut value = compute(Slot(2), Slot(3), "x + 1", "value");
    value.action.src = Source::Join(vec![Slot(2).into()]);
    value.observation = Observation::Transition(Site(12));
    let mut terminal = Step::new(Slot(3), Slot(4), Op::Copy);
    terminal.action.src = Source::Join(vec![Slot(3).into()]);
    terminal.action.terminal = true;
    terminal.observation = Observation::Transition(Site(13));
    let mut sink = Step::new(Slot(4), Slot(5), Op::Copy);
    sink.action.src = Source::Ending(vec![Slot(4).into()]);
    let mut outer = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    outer.observation = Observation::Transition(Site(7));
    let program = Program::link(vec![
        body(vec![outer]),
        body(vec![entry, check, value, terminal, sink]),
    ]);
    let bindings::Binding::Call(call) = &program.functions[0].code[0].step.binding else {
        unreachable!()
    };
    let interval = call.registers.unwrap();
    assert_eq!((interval.start(), interval.end()), (1, 3));
    let input = Columns::new(2).column("x", Column::new(Values::I64(&[0, 3])));
    for trace in [true, false] {
        for depth in [usize::MAX, 0] {
            inspect::record_columns();
            let r = program.run_sync(
                Id::ROOT,
                Data::input(&input),
                &EvaluationContext::default(),
                Options {
                    trace,
                    depth,
                    ..Default::default()
                },
            );
            let log = inspect::columns();
            if depth != 0 {
                assert!(!log
                    .iter()
                    .any(|e| matches!(e, Domain("register child", _) | Issue { .. })));
                assert_eq!(r.laned, 0);
                assert!(r
                    .failures
                    .iter()
                    .flatten()
                    .all(|e| matches!(e.reason, Reason::Depth)));
                assert!(r.failures.iter().all(Option::is_some));
                continue;
            }
            assert!(log.contains(&Domain("register child", 2)), "{log:?}");
            assert!(
                log.iter().any(|e| matches!(e, Issue { rows: 1, .. })),
                "{log:?}"
            );
            let err = r.failures[0].as_ref().unwrap();
            assert_eq!(err.site, Some(Site(7)));
            assert_eq!(err.child.as_ref().unwrap().site, Some(Site(11)));
            assert!(r.failures[1].is_none());
            assert_eq!(r.data.materialize_row(1).to_value(), json!({"value":4}));
            if trace {
                for (row, sites) in [
                    (0, vec![Site(10), Site(11)]),
                    (1, vec![Site(10), Site(11), Site(12), Site(13)]),
                ] {
                    let events = &r.events[row][0].facts[0].children;
                    assert_eq!(events.iter().map(|e| e.site).collect::<Vec<_>>(), sites);
                }
            }
        }
    }
}

#[test]
fn register_child_ending_deletes_null_after_its_visible_terminal() {
    use inspect::ColumnEvent::*;
    let mut entry = Step::new(Slot(0), Slot(1), Op::Copy);
    entry.action.inherit = true;
    entry.observation = Observation::Transition(Site(8));
    let mut score = compute(Slot(1), Slot(2), "x == 0 ? null : x", "score");
    score.action.src = Source::Join(vec![Slot(1).into()]);
    score.observation = Observation::Project(Site(9), vec!["score".into()].into());
    let mut terminal = Step::new(Slot(2), Slot(3), Op::Copy);
    terminal.action.src = Source::Join(vec![Slot(2).into()]);
    terminal.action.terminal = true;
    terminal.observation = Observation::Transition(Site(10));
    let mut ending = Step::new(Slot(3), Slot(4), Op::Copy);
    ending.action.src = Source::Ending(vec![Slot(3).into()]);
    let mut call = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    call.observation = Observation::Transition(Site(7));
    let program = Program::link(vec![
        body(vec![call]),
        body(vec![entry, score, terminal, ending]),
    ]);
    let input = Columns::new(2)
        .column("x", Column::new(Values::I64(&[0, 4])))
        .column("cold", Column::new(Values::I64(&[3, 5])));
    for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
        inspect::record_columns();
        let result = program.run_sync(
            Id::ROOT,
            Data::input(&input),
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(log.contains(&Domain("register child", 2)), "{log:?}");
        assert!(
            log.contains(&CallInput {
                keys: vec!["x".into()],
                rows: 2
            }),
            "{log:?}"
        );
        assert!(result.failures.iter().all(Option::is_none));
        assert_eq!(result.data.materialize_row(0).to_value(), json!({}));
        assert_eq!(
            result.data.materialize_row(1).to_value(),
            json!({"score":4})
        );
        if trace {
            let outer = &result.events[0][0];
            assert_eq!(outer.output.to_value(), json!({}));
            let children = &outer.facts[0].children;
            assert_eq!(children[0].input.to_value(), input.row(0).to_value());
            assert_eq!(children[2].output.to_value(), json!({"score":null}));
            let operands = &result.events[1][0].facts[0].children[1].facts[0].operands;
            assert_eq!(operands.len(), usize::from(enhanced));
            if enhanced {
                assert_eq!(operands[0].1.to_value(), 4);
            }
        }
    }
}

#[test]
fn register_child_uses_only_live_selector_rows_and_preserves_both_failure_sites() {
    use inspect::ColumnEvent::*;
    let mut call = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    call.action.select = Some(Selector::Expr(
        LaneProgram::standard("x == 0 ? 1 + {} : {x: x}")
            .unwrap()
            .into(),
    ));
    call.observation = Observation::Transition(Site(4));
    let mut child = compute(Slot(0), Slot(1), "x == 4 ? 1 + {} : x + 1", "score");
    child.observation = Observation::Transition(Site(9));
    let program = Program::link(vec![body(vec![call]), body(vec![child])]);
    let input = Columns::new(3).column("x", Column::new(Values::I64(&[0, 3, 4])));
    for trace in [false, true] {
        inspect::record_columns();
        let result = program.run_sync(
            Id::ROOT,
            Data::input(&input),
            &EvaluationContext::default(),
            Options {
                trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(log.contains(&Domain("register child", 2)), "{log:?}");
        assert!(log.contains(&Domain("call field issue", 2)), "{log:?}");
        let selector = result.failures[0].as_ref().unwrap();
        assert_eq!(selector.site, Some(Site(4)));
        assert!(selector.child.is_none());
        assert!(result.failures[1].is_none());
        assert_eq!(
            result.data.materialize_row(1).to_value(),
            json!({"score":4})
        );
        let fault = result.failures[2].as_ref().unwrap();
        assert_eq!(fault.site, Some(Site(4)));
        assert_eq!(fault.child.as_ref().unwrap().site, Some(Site(9)));
        if trace {
            assert!(result.events[0][0].facts[0].children.is_empty());
            let child = &result.events[1][0].facts[0].children[0];
            assert_eq!(child.input.to_value(), json!({"x":3}));
            assert_eq!(child.output.to_value(), json!({"score":4}));
            assert!(result.events[2][0].facts[0].children[0].failed);
        }
    }
}

#[test]
fn child_shape_guard_precedes_graph_entry_and_never_retries_a_fault() {
    use crate::compiled::controls::Controls;
    use inspect::ColumnEvent::*;
    let mut entry = Step::new(Slot(0), Slot(1), Op::Copy);
    entry.action.inherit = true;
    entry.observation = Observation::Transition(Site(7));
    let mut call = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    call.observation = Observation::Transition(Site(5));
    let program = Program::link(vec![
        body(vec![call]),
        body(vec![entry, compute(Slot(1), Slot(2), "x + 1", "score")]),
    ]);
    for irregular in [false, true, false] {
        let other = if irregular {
            json!([1])
        } else {
            json!({"x":2})
        };
        let evaluate = || run(&program, vec![json!({"x":5}), other.clone()], true);
        inspect::record_columns();
        let actual = evaluate();
        let log = inspect::columns();
        assert_eq!(
            log.contains(&Domain("register child shape rejected", 2)),
            irregular,
            "{log:?}"
        );
        assert_eq!(
            log.contains(&Domain("register child", 2)),
            !irregular,
            "{log:?}"
        );
        assert_eq!(
            log.contains(&Domain("call field issue", 2)),
            !irregular,
            "{log:?}"
        );
        inspect::record_columns();
        let separate = Controls {
            separate_blocks: true,
            ..Default::default()
        }
        .run(evaluate);
        assert!(inspect::columns().contains(&Domain("separate child", 2)));
        for row in 0..2 {
            assert_eq!(
                actual.failures[row].is_some(),
                separate.failures[row].is_some()
            );
            if actual.failures[row].is_none() {
                assert_eq!(
                    actual.data.materialize_row(row).to_value(),
                    separate.data.materialize_row(row).to_value()
                );
            }
            let events = &actual.events[row][0].facts[0].children;
            assert_eq!(
                events.iter().map(|e| e.site).collect::<Vec<_>>(),
                [Site(7), Site(2)]
            );
            assert_eq!(events[1].failed, actual.failures[row].is_some());
        }
    }
}

#[test]
fn register_waves_reuse_cleared_storage_after_all_rows_fail() {
    use crate::compiled::controls::Controls;
    use inspect::ColumnEvent::*;
    let mut call = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    call.observation = Observation::Transition(Site(4));
    let program = Program::link(vec![
        body(vec![call]),
        body(vec![
            compute(Slot(0), Slot(1), "x == 0 ? 1 + {} : x", "v"),
            compute(Slot(1), Slot(2), "v * 2", "score"),
        ]),
    ]);
    let width = program.functions[1].scratch.registers;
    assert!(width >= 3);
    let input = Columns::new(3).column("x", Column::new(Values::I64(&[0, 4, 9])));
    for trace in [false, true] {
        inspect::record_columns();
        let actual = Controls {
            row_children: true,
            ..Default::default()
        }
        .run(|| {
            program.run_sync(
                Id::ROOT,
                Data::input(&input),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
            )
        });
        let log = inspect::columns();
        let count = |event| log.iter().filter(|e| **e == event).count();
        assert_eq!(count(Domain("register child", 1)), 3, "{log:?}");
        assert_eq!(
            count(Domain("register storage reused", width)),
            2,
            "{log:?}"
        );
        // Only the first wave fails. The two successful waves may hold
        // spare capacity, but never initialize a fault row.
        assert_eq!(count(Domain("failure domain", 1)), 3, "{log:?}");
        assert_eq!(count(Domain("failure storage allocated", 1)), 1, "{log:?}");
        assert_eq!(count(Domain("failure storage reused", 1)), 0, "{log:?}");
        assert_eq!(
            trace_units(&log, "trace event allocations"),
            if trace { 4 } else { 0 }
        );
        assert_eq!(
            trace_units(&log, "trace event owners"),
            if trace { 3 } else { 0 }
        );
        assert_eq!(trace_units(&log, "trace event growth"), 0);
        assert_eq!(trace_units(&log, "trace fact growth"), 0);
        assert!(!log
            .iter()
            .any(|e| matches!(e, Domain("frame storage reused", _))));
        assert_eq!(
            actual.failures[0]
                .as_ref()
                .unwrap()
                .child
                .as_ref()
                .unwrap()
                .site,
            Some(Site(1))
        );
        for (row, score) in [(1, 8), (2, 18)] {
            assert!(actual.failures[row].is_none());
            assert_eq!(
                actual.data.materialize_row(row).to_value(),
                json!({"score":score})
            );
            if trace {
                let nested = &actual.events[row][0].facts[0].children;
                assert_eq!(nested.len(), 2);
                assert_eq!(nested[1].output.to_value(), json!({"score":score}));
            }
        }
        if trace {
            assert_eq!(actual.events[0][0].facts[0].children.len(), 1);
        }
    }
}

#[test]
fn writer_frames_reuse_capacity_across_sparse_visits_without_reusing_bindings() {
    use inspect::ColumnEvent::*;
    let mut first = compute(Slot(0), Slot(0), "x == 0 ? 1 + {} : x", "v");
    let mut second = compute(Slot(0), Slot(0), "v * 2", "score");
    first.action.publish.mode = Write::Assign;
    second.action.publish.mode = Write::Assign;
    first.observation = Observation::Project(Site(1), vec!["x".into()].into());
    second.observation = Observation::Project(Site(2), vec!["v".into()].into());
    let program = Program::link(vec![
        body(vec![Step::new(
            Slot(0),
            Slot(0),
            Op::Demand(vec![Id(1), Id(2), Id(1)]),
        )]),
        body(vec![first]),
        body(vec![second]),
    ]);
    let input = Columns::new(3).column("x", Column::new(Values::I64(&[0, 3, 8])));
    for trace in [false, true] {
        inspect::record_columns();
        let result = program.run_sync(
            Id::ROOT,
            Data::input(&input),
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced: trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(log.contains(&Domain("frame storage reused", 1)), "{log:?}");
        assert!(
            log.contains(&Domain("failure storage allocated", 3)),
            "{log:?}"
        );
        assert!(log.contains(&Domain("failure domain", 2)), "{log:?}");
        assert!(
            !log.iter().any(|event| matches!(
                event,
                Domain("failure storage allocated" | "failure storage reused", 2)
            )),
            "{log:?}"
        );
        assert!(
            log.contains(&Visit {
                target: Id(2),
                rows: vec![1, 2]
            }),
            "{log:?}"
        );
        assert_eq!(log.iter().filter(|e| matches!(e, Visit { .. })).count(), 2);
        assert_eq!(result.failures[0].as_ref().unwrap().site, Some(Site(1)));
        for (row, x) in [(1, 3), (2, 8)] {
            assert!(result.failures[row].is_none());
            assert_eq!(
                result.data.materialize_row(row).to_value(),
                json!({"x":x,"v":x,"score":x * 2})
            );
            if trace {
                assert_eq!(result.events[row].len(), 2);
                assert_eq!(result.events[row][1].facts[0].operands[0].1.to_value(), x);
            }
        }
    }
}

#[test]
fn mutable_callers_keep_their_fork_and_full_observation_of_a_register_child() {
    use inspect::ColumnEvent::*;
    let mut call = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    call.action.publish.mode = Write::Patch;
    call.observation = Observation::Transition(Site(7));
    let mut write = compute(Slot(1), Slot(1), "n", "copy.x");
    write.action.publish.mode = Write::Assign;
    let program = Program::link(vec![
        body(vec![call, write]),
        body(vec![compute(Slot(0), Slot(1), "a", "copy")]),
    ]);
    let bindings::Binding::Call(call) = &program.functions[0].code[0].step.binding else {
        unreachable!()
    };
    assert_eq!(call.argument, bindings::Argument::Fork);
    assert!(call.binding(true, false).registers.is_some());
    let shared = Variable::from(json!({"x":0}));
    let aliases = [shared.clone(), shared.clone()];
    let input = Columns::new(2)
        .column("a", Column::new(Values::Any(&aliases)))
        .column("hidden", Column::new(Values::Any(&aliases)))
        .column("n", Column::new(Values::I64(&[3, 8])));
    for trace in [false, true] {
        inspect::record_columns();
        let result = program.run_sync(
            Id::ROOT,
            Data::input(&input),
            &EvaluationContext::default(),
            Options {
                trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(log.contains(&Domain("register child", 2)), "{log:?}");
        for (row, x) in [(0, 3), (1, 8)] {
            assert!(result.failures[row].is_none());
            assert_eq!(
                result.data.materialize_row(row).to_value(),
                json!({
                    "a":{"x":x}, "hidden":{"x":x}, "copy":{"x":x}, "n":x
                })
            );
            if trace {
                let event = &result.events[row][0];
                assert_eq!(event.output.to_value()["copy"]["x"], 0);
                let child = &event.facts[0].children[0];
                assert_eq!(child.input.to_value(), input.row(row).to_value());
                assert_eq!(child.output.to_value(), json!({"copy":{"x":0}}));
            }
        }
        assert_eq!(shared.to_value(), json!({"x":0}));
    }
}

#[test]
fn conditional_import_faults_and_draws_reach_the_enclosing_map() {
    use zen_expression::context::Pinned;
    let mut outer = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    outer.action.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    outer.observation = Observation::Transition(Site(10));
    let mut choice = Step::new(
        Slot(0),
        Slot(0),
        Op::Choose(Choice {
            tests: vec![
                Test::Expr(LaneProgram::standard("x > 0").unwrap().into()),
                Test::Always,
            ],
            first: true,
            suppress: false,
            values: ["sample", "0"]
                .into_iter()
                .map(|expr| Some(LaneProgram::standard(expr).unwrap().into()))
                .collect(),
            invalid_values: vec![],
            output: Some("answer".into()),
        }),
    );
    choice.action.publish.mode = Write::Assign;
    choice.action.needs.push(Need {
        any: vec![Condition::Hit(0)],
        targets: vec![Id(2)],
    });
    let mut draw = compute(Slot(0), Slot(0), "x == 2 ? 1 + {} : rand(100)", "sample");
    draw.action.publish.mode = Write::Assign;
    draw.observation = Observation::Project(Site(11), vec!["x".into()].into());
    let Op::Compute(c) = &draw.action.op else {
        unreachable!()
    };
    let site = c
        .program
        .lane()
        .program()
        .steps
        .iter()
        .find_map(|s| match &s.op {
            zen_expression::lane::Op::Call { draw, .. } => Some(*draw),
            _ => None,
        })
        .unwrap();
    let program = Program::link(vec![
        body(vec![outer]),
        body(vec![choice]),
        body(vec![Step::new(
            Slot(0),
            Slot(0),
            Op::Demand(vec![Id(3), Id(3)]),
        )]),
        body(vec![draw]),
    ]);
    for f in &program.functions {
        assert!(f.effects.barrier && !f.effects.repeatable);
    }
    let step = &program.functions[0].code[0].step;
    let bindings::Binding::Call(call) = &step.binding else {
        unreachable!()
    };
    assert!(call.registers.is_none());
    assert!(call.inline.is_none() && call.selected.is_none());
    assert_eq!(step.plan.waves, plan::Waves::ItemStreams);
    let fresh = || {
        EvaluationContext::new(Pinned {
            seed: Some(42),
            ..Default::default()
        })
    };
    for trace in [true, false] {
        let ctx = fresh();
        let expected = fresh();
        let data = Data::whole(vec![
            json!({"items":[{"x":0},{"x":1},{"x":2},{"x":3}]}).into()
        ]);
        let r = program.run_sync(
            Id::ROOT,
            data,
            &ctx,
            Options {
                trace,
                enhanced: trace,
                ..Default::default()
            },
        );
        let failure = r.failures[0].as_ref().unwrap();
        assert_eq!(failure.site, Some(Site(10)));
        assert_eq!(failure.child.as_ref().unwrap().site, Some(Site(11)));
        // The unselected writer, failing item and skipped tail never
        // advance a stream. Duplicate demands share the one successful draw.
        expected.item(1).next_u64(0, site);
        for item in 0..4 {
            assert_eq!(
                ctx.item(item).next_u64(0, site),
                expected.item(item).next_u64(0, site)
            );
        }
    }
}

#[test]
fn repeated_lane_bindings_follow_current_types_and_values_across_paths() {
    use scratch::Bound;
    use zen_expression::lane::{Kind, LaneRunner};

    let step = compute(Slot(0), Slot(1), "x + y + x", "v");
    let Op::Compute(op) = &step.action.op else {
        unreachable!()
    };
    let expression = op.program.clone();
    let p = Program::link(vec![body(vec![step])]);
    let number = Column::new(Values::I64(&[1, 4]));
    let other = Column::new(Values::I64(&[7, 10]));
    let text = Column::new(Values::Strs(&["A", "B"]));
    let first = Columns::new(2).column("x", number).column("y", other);
    let reordered = Columns::new(2)
        .column("y", number)
        .column("unused", text)
        .column("x", other);
    let strings = Columns::new(2).column("x", text).column("y", text);
    let context = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    for (columns, expected) in [
        (&first, json!(9)),
        (&strings, json!("AAA")),
        (&reordered, json!(15)),
        (&first, json!(9)),
    ] {
        for trace in [false, true] {
            let result = p.run_sync(
                Id::ROOT,
                Data::input(columns),
                &context,
                Options {
                    trace,
                    enhanced: trace,
                    ..Default::default()
                },
            );
            assert!(result.failures.iter().all(Option::is_none));
            assert_eq!(result.data.materialize_row(0).to_value()["v"], expected);
            let mut failures = Faults::empty(2);
            let mut kernel = Kernel::new(&context, &mut runner, &mut failures, trace, trace);
            let values = kernel
                .bind_eval(
                    &expression,
                    &Data::input(columns),
                    Some(&[1, 0]),
                    0,
                    &Capture::Commit,
                    false,
                )
                .columns();
            assert_eq!(values[0].materialize(1).to_value(), expected);
            assert!(failures.iter().all(Option::is_none));
        }
    }
    // Direct probes use compact argument order. Changing only a dynamic
    // payload cannot seed a sampled type in the next invocation.
    let id = |cols: &Columns<'_>| {
        Bound::specialized_over(cols, &expression, |_| None)
            .unwrap()
            .program()
            .id
    };
    let swapped = Columns::new(2).column("x", other).column("y", number);
    assert_eq!(id(&first), id(&swapped));
    assert_ne!(id(&first), id(&strings));
    let values: [Variable; 2] = [json!("a").into(), json!("b").into()];
    let dynamic = Columns::new(2)
        .column("x", Column::new(Values::Any(&values)))
        .column("y", other);
    let mut kinds = expression::Signature::new();
    expression.signature(&dynamic, &mut kinds, |_| None);
    assert_eq!(kinds.as_slice(), &[Kind::Dyn, Kind::Num]);
}

#[test]
fn prepared_positions_follow_the_current_order_and_never_freeze_values_or_kinds() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<Program>();
    let p = Program::link(vec![body(vec![compute(
        Slot(0),
        Slot(1),
        "amount ?? 73",
        "seen",
    )])]);
    assert!(p.functions[0].code[0].block.is_some());
    let cold = Column::new(Values::I64(&[997, 998]));
    let numbers = Column::new(Values::I64(&[11, 12]));
    let text = Column::new(Values::Strs(&["red", "blue"]));
    let build = |field: Option<Column<'static>>, last: bool, extra: bool| {
        let mut columns = Columns::new(2);
        if let Some(value) = field.filter(|_| !last) {
            columns = columns.column("amount", value);
        }
        for name in ["left", "unused", "right", "tail", "fifth"] {
            columns = columns.column(name, cold);
        }
        if extra {
            columns = columns.column("added", cold);
        }
        if let Some(value) = field.filter(|_| last) {
            columns = columns.column("amount", value);
        }
        columns
    };
    for (value, last, extra, trace, expected, warm) in [
        (Some(numbers), false, false, false, json!(11), false),
        (Some(numbers), true, false, true, json!(11), false),
        (Some(text), false, false, true, json!("red"), true),
        (None, false, false, true, json!(73), false),
        (Some(numbers), true, true, false, json!(11), false),
        (Some(text), true, false, false, json!("red"), true),
        (Some(numbers), false, false, false, json!(11), true),
    ] {
        layout::record();
        let columns = build(value, last, extra);
        let run = p.run_sync(
            Id::ROOT,
            Data::input(&columns),
            &EvaluationContext::default(),
            Options {
                trace,
                ..Default::default()
            },
        );
        let work = layout::counts();
        assert!(run.failures.iter().all(Option::is_none));
        assert_eq!(
            run.data.materialize_row(0).to_value(),
            json!({"seen": expected})
        );
        assert_eq!(
            work.contains(&("register positions bound", 1)),
            !warm,
            "{work:?}"
        );
        if warm {
            assert!(work.contains(&("external layout hit", 1)), "{work:?}");
            assert!(work.contains(&("layout binding hit", 1)), "{work:?}");
            assert!(!work.iter().any(|(op, _)| *op == "linear fields scanned"));
        }
    }
}

#[test]
fn linked_record_operands_bind_suffixes_once_per_ordered_layout() {
    use crate::compiled::leaf::Leaf;
    use inspect::ColumnEvent::{Bind, Domain};
    use zen_expression::lane::LaneRunner;

    let mut step = compute(Slot(0), Slot(1), "rec", "seen");
    step.observation = Observation::Project(
        Site(1),
        vec!["rec".into(), "keep".into(), "missing".into()].into(),
    );
    let program = Program::link(vec![body(vec![step])]);
    let linked = &program.functions[0].code[0].step;
    let Op::Compute(calc) = &linked.action.op else {
        unreachable!()
    };
    let selector = layout::Site::default();
    let context = EvaluationContext::default();
    let n = Column::new(Values::I64(&[1, 2]));
    let columns = Columns::new(2)
        .column("rec.z", n)
        .column("keep", n)
        .column("rec.a.x", Column::new(Values::I64(&[3, 4])))
        .column("rec!unrelated", n)
        .column("other.x", n);
    let base = Data::input(&columns);
    let mut reordered = base.clone();
    reordered.fields.swap(0, 2);
    let mut left = base.clone();
    let mut right = base.clone();
    left.fields.push(("rec.b".into(), Leaf::input(n, 2)));
    right.fields.push(("rec.c".into(), Leaf::input(n, 2)));
    let mut changed = base.clone();
    *changed.fields.leaf_mut(0) = Leaf::nulls(2);
    let first = json!({"z":1,"a":{"x":3}});
    for (data, expected, cold) in [
        (base.clone(), first.clone(), true),
        (reordered.clone(), first.clone(), true),
        (left.clone(), json!({"z":1,"a":{"x":3},"b":1}), true),
        (changed, json!({"z":null,"a":{"x":3}}), false),
        (right, json!({"z":1,"a":{"x":3},"c":1}), true),
        (
            reordered.pick(&Rc::from([1, 0, 1])),
            json!({"z":2,"a":{"x":4}}),
            false,
        ),
        (
            left.pick(&Rc::from([1])),
            json!({"z":2,"a":{"x":4},"b":2}),
            false,
        ),
        (base, first, false),
    ] {
        // Four independent linked sites share the same structural binder.
        inspect::record_columns();
        let mut runner = LaneRunner::new().with_graph_inputs(true, false);
        let mut faults = Faults::empty(data.rows);
        let mut kernel = Kernel::new(&context, &mut runner, &mut faults, false, false);
        let lane = kernel.eval(&calc.program, &data, None, 0, false);
        assert_eq!(lane[0].materialize(0).to_value(), expected);
        assert!(!kernel.failures.any());
        let observed = linked.observed(&data, None);
        assert_eq!(observed[0].1.materialize(0).to_value(), expected);
        assert!(!observed[2].1.present_at(0));
        let projected = data.select_path("rec", Some(&selector));
        assert_eq!(projected.materialize_row(0).to_value(), expected);
        let run = program.run_sync(Id::ROOT, data, &context, Options::default());
        assert!(run.failures.iter().all(Option::is_none));
        assert_eq!(run.data.materialize_row(0).to_value()["seen"], expected);
        let log = inspect::columns();
        assert!(log
            .iter()
            .any(|e| matches!(e, Bind(key, _) if key.as_ref() == "rec")));
        let bindings: Vec<_> = log
            .iter()
            .filter_map(|e| match e {
                Domain("record fields bound", n) => Some(*n),
                _ => None,
            })
            .collect();
        assert_eq!(
            bindings,
            vec![projected.fields.len(); if cold { 4 } else { 0 }],
            "{log:?}"
        );
    }
}

#[test]
fn structural_date_conversion_keeps_unrelated_fields_and_original_spelling() {
    use crate::compiled::leaf::Leaf;
    use crate::compiled::shred::Normalizer;
    use inspect::ColumnEvent::Domain;

    let day = zen_expression::DateValue::from_text("2025-03-22").unwrap();
    let date = Leaf::Any(Rc::from([day]));
    let sibling = Leaf::input(Column::new(Values::I64(&[7])), 1);
    let version = Data::from_fields(
        1,
        vec![
            ("rec.day".into(), date.clone()),
            ("other".into(), sibling.clone()),
        ],
    )
    .history_object();
    inspect::record_columns();
    let converted = Normalizer::child(version);
    let seen = converted.stored_member("rec.day").unwrap();
    assert_eq!(seen.materialize(0).to_value(), "2025-03-22");
    assert!(matches!(seen.materialize(0), Variable::String(_)));
    assert!(zen_expression::DateValue::is(&date.materialize(0)));
    assert!(converted.stored_member("other").unwrap().same(&sibling));
    assert!(!inspect::columns().iter().any(|e| matches!(
        e,
        Domain(
            "structural receiver materialized" | "record row materialized",
            _
        )
    )));
}

#[test]
fn record_results_follow_the_live_rank_and_kind_without_skipping_lane_stages() {
    use crate::compiled::leaf::Leaf;
    use inspect::ColumnEvent::Domain;
    use zen_expression::lane::LaneRunner;

    let outputs = Expression::from(
        LaneProgram::compile_many(&[("seen", "rec"), ("value", "x")], false).unwrap(),
    );
    let failing = Expression::from(
        LaneProgram::compile_many(&[("seen", "rec"), ("bad", "x == 2 ? 1 + {} : 0")], false)
            .unwrap(),
    );
    let snapped = Expression::from(
        LaneProgram::compile_many(&[("seen", "$root.rec"), ("value", "$root.x")], true).unwrap(),
    );
    assert!(snapped.lane().detached_output(0));
    let numbers = Column::new(Values::I64(&[1, 2, 3]));
    let text = Column::new(Values::Strs(&["one", "two", "three"]));
    let handles: Vec<Variable> = (0..3).map(|i| json!({"n":i}).into()).collect();
    let context = EvaluationContext::default();
    for trace in [false, true] {
        let mut runner = LaneRunner::new().with_graph_inputs(true, trace);
        for x in [numbers, text, numbers] {
            let columns = Columns::new(3).column("x", x);
            let mut data = Data::input(&columns);
            for key in ["rec.z", "rec.a"] {
                let field = Leaf::Any(handles.clone().into());
                data.fields
                    .push((key.into(), Leaf::masked(field, &Rc::from([0b011]))));
            }
            data.order = Some(vec![
                ("rec.a".into(), Rc::from([0b010])),
                ("x".into(), Rc::from([0b111])),
                ("rec.z".into(), Rc::from([0b011])),
                ("rec.a".into(), Rc::from([0b001])),
            ]);
            let mut faults = Faults::empty(3);
            let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, trace);
            inspect::record_columns();
            let result = kernel.eval(&outputs, &data, Some(&[1, 2, 0, 1]), 0, false);
            let log = inspect::columns();
            assert!(
                log.contains(&Domain("record results forwarded", 4)),
                "{log:?}"
            );
            assert!(
                !log.iter().any(|e| matches!(
                    e,
                    Domain(
                        "record aggregate"
                            | "record row materialized"
                            | "structural receiver materialized",
                        _
                    )
                )),
                "{log:?}"
            );
            assert!(result[0].present_at(1));
            assert_eq!(result[0].materialize(1).to_value(), Value::Null);
            for (out, row, keys) in [(0, 1, ["a", "z"]), (2, 0, ["z", "a"]), (3, 1, ["a", "z"])] {
                let seen = result[0].materialize(out);
                let object = seen.as_object().unwrap();
                assert!(object.borrow().keys().map(|k| k.as_str()).eq(keys));
                assert_eq!(seen.to_value()["a"], handles[row].to_value());
                assert_eq!(
                    result[1].materialize(out).to_value(),
                    columns.row(row).to_value()["x"]
                );
            }
            inspect::record_columns();
            let detached = kernel.eval(&snapped, &data, None, 0, false);
            let log = inspect::columns();
            assert!(log.contains(&Domain("root column rows", 3)), "{log:?}");
            assert!(!log
                .iter()
                .any(|e| matches!(e, Domain("record results forwarded", _))));
            detached[0]
                .materialize(0)
                .dot("a")
                .unwrap()
                .dot_insert("n", json!(99).into());
            assert_eq!(handles[0].to_value()["n"], 0);
            assert!(!kernel.failures.any());
            if matches!(x.values, Values::I64(_)) {
                let failed = kernel.eval(&failing, &data, None, 0, false);
                assert!(kernel.failures[1].is_some());
                assert!(kernel.failures[0].is_none() && kernel.failures[2].is_none());
                assert_eq!(failed[0].materialize(1).to_value(), Value::Null);
            }
        }
    }
}

#[test]
fn computed_record_keys_preserve_literal_segments_masks_and_nested_order() {
    use crate::compiled::leaf::Leaf;
    use inspect::ColumnEvent::Domain;
    use zen_expression::lane::LaneRunner;
    use zen_types::path::DotPath;

    let key = DotPath::escape("a.b");
    let empty = DotPath::escape("");
    let mut record = Data::from_fields(
        4,
        vec![
            (format!("{key}.v.z").into(), Leaf::nulls(4)),
            (
                format!("{empty}.v").into(),
                Leaf::masked(Leaf::nulls(4), &Rc::from([0b1011])),
            ),
            ("other.v".into(), Leaf::nulls(4)),
        ],
    );
    record.order = Some(vec![
        ("other.v".into(), Rc::from([0b0101])),
        (format!("{key}.v.z").into(), Rc::from([0b1111])),
        (format!("{empty}.v").into(), Rc::from([0b1011])),
        ("other.v".into(), Rc::from([0b1010])),
    ]);
    let columns = Columns::new(4).column(
        "which",
        Column::new(Values::Strs(&["a.b", "", "absent", "a.b"])),
    );
    let data = Data::input(&columns).local("$nodes".into(), record.history_object());
    let expression = Expression::from(
        LaneProgram::standard(
            "[$nodes[which].v, keys($nodes), $nodes[which] != null, (null) == $nodes[which]]",
        )
        .unwrap(),
    );
    let context = EvaluationContext::default();
    let mut runner = LaneRunner::new().with_graph_inputs(true, false);
    let mut faults = Faults::empty(4);
    let mut kernel = Kernel::new(&context, &mut runner, &mut faults, false, false);
    inspect::record_columns();
    let values = kernel.eval(&expression, &data, None, 0, false);
    let log = inspect::columns();
    assert!(log.contains(&Domain("Lane record view", 4)), "{log:?}");
    assert!(
        !log.iter()
            .any(|e| matches!(e, Domain("structural receiver materialized", _))),
        "{log:?}"
    );
    assert!(!kernel.failures.any());
    for (row, expected) in [
        json!([{"z":null}, ["other","a.b",""], true, false]),
        json!([null, ["a.b", "", "other"], true, false]),
        json!([null, ["other", "a.b"], false, true]),
        json!([{"z":null}, ["a.b","","other"], true, false]),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(values[0].materialize(row).to_value(), expected);
    }
}

#[test]
fn inactive_choice_members_stay_unread_and_partial_members_decode_only_hits() {
    use inspect::ColumnEvent::Domain;
    let expr = |source| Some(Expression::from(LaneProgram::standard(source).unwrap()));
    let choice = Step::new(
        Slot(0),
        Slot(1),
        Op::Choose(Choice {
            tests: vec![Test::Expr(expr("active").unwrap()), Test::Always],
            values: vec![expr("account.target"), expr("0")],
            invalid_values: Vec::new(),
            first: true,
            suppress: false,
            output: Some("seen".into()),
        }),
    );
    let p = Program::link(vec![body(vec![choice])]);
    let objects: Vec<Variable> = (0..4).map(|i| json!({"target":i + 10}).into()).collect();
    let account = Column::new(Values::Any(&objects));
    for trace in [false, true] {
        for mask in [0u64, 0b1010, 0, 0b0101] {
            let bits = [mask];
            let input = Columns::new(4)
                .column(
                    "active",
                    Column::new(Values::Bool {
                        bits: &bits,
                        offset: 0,
                    }),
                )
                .column("account", account);
            inspect::record_columns();
            let result = p.run_sync(
                Id::ROOT,
                Data::input(&input),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
            );
            let log = inspect::columns();
            let decoded: usize = log
                .iter()
                .filter_map(|e| match e {
                    Domain("register member rows", n) => Some(*n),
                    _ => None,
                })
                .sum();
            assert_eq!(decoded, mask.count_ones() as usize, "{log:?}");
            assert!(result.failures.iter().all(Option::is_none));
            for i in 0..4 {
                let want = if (mask >> i) & 1 == 1 { i + 10 } else { 0 };
                assert_eq!(result.data.materialize_row(i).to_value()["seen"], want);
            }
        }
    }
}

#[test]
fn record_reads_keep_current_masks_ranks_and_aliases_on_repeated_selections() {
    use crate::compiled::leaf::Leaf;
    use inspect::ColumnEvent::Domain;

    let expr = Expression::from(LaneProgram::standard("rec").unwrap());
    let mut data = Data::from_fields(
        3,
        vec![
            ("rec.z".into(), Leaf::nulls(3)),
            ("rec.a".into(), Leaf::nulls(3)),
            ("unrelated".into(), Leaf::nulls(3)),
            ("sibling.rec".into(), Leaf::nulls(3)),
            ("extra".into(), Leaf::nulls(3)),
        ],
    );
    inspect::record_columns();
    assert!(!data.read("rec").null(0));
    assert!(inspect::columns().is_empty());
    let first = expr.positions(&data);
    assert_eq!(
        data.materialize_operand("rec", &first[0])
            .materialize(1)
            .to_value(),
        json!({"z":null,"a":null})
    );
    let shared = Variable::empty_object();
    let field = Leaf::Any(vec![shared.clone(); 3].into());
    for index in [0, 1] {
        *data.fields.leaf_mut(index) = Leaf::masked(field.clone(), &Rc::from([0b011]));
    }
    data.order = Some(vec![
        ("rec.a".into(), Rc::from([0b010])),
        ("unrelated".into(), Rc::from([0b111])),
        ("rec.z".into(), Rc::from([0b011])),
        ("rec.a".into(), Rc::from([0b001])),
    ]);
    let picks: Rc<[usize]> = Rc::from([1, 2, 0, 1]);
    inspect::record_columns();
    let warm = expr.positions(&data);
    let record = data.selected_operand("rec", &warm[0], Some(&picks));
    let log = inspect::columns();
    assert!(!log
        .iter()
        .any(|e| matches!(e, Domain("record fields bound", _))));
    assert!(log.contains(&Domain("record aggregate", 4)));
    assert!(!record.present_at(1));
    for (row, order) in [(0, ["a", "z"]), (2, ["z", "a"]), (3, ["a", "z"])] {
        let value = record.materialize(row);
        let object = value.as_object().unwrap();
        let names = object.borrow();
        assert!(names.keys().map(|key| key.as_str()).eq(order));
        for key in order {
            assert!(Rc::ptr_eq(
                &value.dot(key).unwrap().as_object().unwrap(),
                &shared.as_object().unwrap()
            ));
        }
    }
}

#[test]
fn selections_share_positions_but_reordered_fields_and_diverging_appends_do_not() {
    use crate::compiled::leaf::Leaf;
    let numbers = Column::new(Values::I64(&[8, 11]));
    let columns = Columns::new(2)
        .column("nested.z", numbers)
        .column("nested!other", numbers)
        .column("nested.a", numbers)
        .column("nestedX", numbers)
        .column("nested.b", numbers)
        .column("keep", Column::new(Values::I64(&[21, 22])));
    let base = Data::input(&columns);
    let mut projected = bindings::Projection::default();
    projected.add("nested");
    let selected = projected.bind(&base, None);
    assert_eq!(
        selected
            .fields
            .iter()
            .map(|(k, _)| k.as_ref())
            .collect::<Vec<_>>(),
        ["nested.z", "nested.a", "nested.b"]
    );
    assert_eq!(base.fields.descendants("nested").as_slice(), &[0, 2, 4]);
    let prefix = base.fields.prefix();
    layout::record();
    let mut picked = base.pick(&Rc::from([1]));
    assert!(prefix.matches(&picked.fields, 6));
    let restricted = projected.bind(&picked, None);
    assert_eq!(
        restricted
            .materialize_field("nested.a")
            .materialize(0)
            .to_value(),
        11
    );
    let work = layout::counts();
    assert!(work.contains(&("layout binding hit", 1)), "{work:?}");
    assert!(!work.iter().any(|(op, _)| *op == "layout names hashed"));
    picked.fields.swap(0, 5);
    assert!(!prefix.matches(&picked.fields, 6));
    assert_eq!(
        picked.materialize_field("keep").materialize(0).to_value(),
        22
    );
    assert_eq!(projected.bind(&picked, None).fields.len(), 3);

    let mut left = base.clone();
    let mut right = base.clone();
    layout::record();
    for i in 0..128 {
        let key = Key::from(format!("out.c{i}"));
        left.write(key.clone(), Leaf::input(numbers, 2));
        assert_eq!(left.fields.last_slot(&key), Some(6 + i));
        assert!(left.root().is_none());
        assert_eq!(left.materialize_field("keep").materialize(0).to_value(), 21);
    }
    let work = layout::counts();
    assert_eq!(
        work.iter()
            .filter(|(op, _)| *op == "layout appended fields")
            .count(),
        128
    );
    assert!(
        !work.iter().any(|(op, _)| *op == "layout names hashed"),
        "{work:?}"
    );
    assert_eq!(left.fields.descendants("out").len(), 128);
    assert!(prefix.matches(&left.fields, 6));
    let left_prefix = left.fields.prefix();
    for i in 0..128 {
        right.write(Key::from(format!("other.c{i}")), Leaf::input(numbers, 2));
    }
    assert!(!left_prefix.matches(&right.fields, left.fields.len()));
    assert!(!right.materialize_field("out.c4").present_at(0));
    assert_eq!(
        left.materialize_field("out.c4").materialize(1).to_value(),
        11
    );
}

#[test]
fn native_structure_changes_guard_flattening_and_live_member_projection() {
    let first = Column::new(Values::I64(&[5, 6]));
    let last = Column::new(Values::I64(&[9, 10]));
    let text = Column::new(Values::Strs(&["a", "b"]));
    let old = [
        ("k", first),
        ("a", last),
        ("b", last),
        ("c", last),
        ("z", last),
    ];
    let changed = [
        ("z", last),
        ("b", first),
        ("k", text),
        ("a", first),
        ("c", first),
    ];
    let missing = [
        ("a", first),
        ("b", last),
        ("c", first),
        ("d", last),
        ("z", first),
    ];
    let duplicate = [
        ("k", first),
        ("k", last),
        ("b", first),
        ("c", last),
        ("z", last),
    ];
    for (fields, opaque, expected) in [
        (&old, false, json!(5)),
        (&changed, false, json!("a")),
        (&old, true, json!(5)),
        (&missing, true, Value::Null),
        // Whole-row decoding keeps the last present declaration.
        (&duplicate, true, json!(9)),
        (&changed, true, json!("a")),
        (&old, false, json!(5)),
    ] {
        let values = Values::Struct { fields, len: 2 };
        let root = if opaque {
            Column::with_validity(values, &[1], 0)
        } else {
            Column::new(values)
        };
        let columns = Columns::new(2).column("record", root);
        let data = Data::input(&columns);
        assert_eq!(data.fields.len(), if opaque { 1 } else { fields.len() });
        assert_eq!(columns.row(0).to_value()["record"]["k"], expected);
        assert_eq!(
            data.materialize_field("record.k").materialize(0).to_value(),
            expected
        );
        layout::record();
        let read = data.materialize_field("record.k");
        let work = layout::counts();
        assert_eq!(read.materialize(0).to_value(), expected);
        assert!(
            !work.iter().any(|(op, _)| *op == "layout names hashed"),
            "{work:?}"
        );
        if opaque {
            assert!(!read.present_at(1));
        }
    }
}

#[test]
fn warm_assignment_guard_rejects_an_inserted_ancestor_before_issue() {
    use inspect::ColumnEvent::Issue;
    let mut assign = compute(Slot(0), Slot(0), "42", "a.b");
    let mut read = compute(Slot(0), Slot(0), "a.b ?? 0", "answer");
    for step in [&mut assign, &mut read] {
        step.action.publish.mode = Write::Assign;
    }
    let p = Program::link(vec![body(vec![assign, read])]);
    let field = Column::new(Values::I64(&[7]));
    for (key, trace) in [
        ("a.seed", false),
        ("a", false),
        ("a", true),
        ("a.seed", true),
    ] {
        let columns = Columns::new(1)
            .column(key, field)
            .column("padding1", field)
            .column("padding2", field)
            .column("padding3", field)
            .column("padding4", field);
        layout::record();
        inspect::record_columns();
        let r = p.run_sync(
            Id::ROOT,
            Data::input(&columns),
            &EvaluationContext::default(),
            Options {
                trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        let work = layout::counts();
        assert_eq!(
            r.data.materialize_row(0).to_value()["answer"],
            if key == "a" { 0 } else { 42 }
        );
        assert_eq!(
            log.iter().any(|e| matches!(e, Issue { .. })),
            key != "a",
            "{log:?}"
        );
        assert_eq!(
            work.contains(&("linear layout rejected", 1)),
            key == "a",
            "{work:?}"
        );
        if key == "a" {
            assert!(work.contains(&("forwarding rejected", 1)), "{work:?}");
        }
    }
}

#[test]
fn duplicate_receivers_keep_first_write_and_last_read_precedence() {
    use crate::compiled::leaf::Leaf;
    let base = |v: Value| Leaf::Any(Rc::from([Variable::from(v)]));
    for extra in [0, 7] {
        let mut data = Data::from_fields(
            1,
            vec![
                ("".into(), base(json!({"a":{"x":1}}))),
                ("a".into(), base(json!({"x":2}))),
                ("".into(), base(json!({"a":{"x":3}}))),
            ],
        );
        for i in 0..extra {
            data.fields
                .push((Key::from(format!("other{i}")), base(json!(true))));
        }
        assert_eq!(data.fields.root(), Some(0));
        assert_eq!(data.fields.ancestor("a.x", false), Some(0));
        assert_eq!(data.fields.ancestor("a.x", true), Some(2));
        assert_eq!(data.materialize_field("a.x").materialize(0).to_value(), 3);
        assert_eq!(
            data.materialize_field("a").materialize(0).to_value(),
            json!({"x":2})
        );
    }
}

#[test]
fn structural_probes_do_not_construct_rows_or_decode_unselected_siblings() {
    use crate::compiled::leaf::{Leaf, Shape};
    use inspect::ColumnEvent::Domain;
    use zen_expression::lane::Dictionary;

    let values = [Variable::Null, Variable::Null];
    let fields = [
        ("x", Column::new(Values::I64(&[1, 2]))),
        ("x", Column::with_validity(Values::Any(&values), &[1], 0)),
        (
            "unused",
            Column::new(Values::List {
                offsets: &[0, 1, 2],
                child: Dictionary::Any(&values),
            }),
        ),
    ];
    let native = Column::new(Values::Struct {
        fields: &fields,
        len: 2,
    });
    let direct = Leaf::input(native, 2);
    let coded = Leaf::input(
        Column::new(Values::Dict {
            keys: &[0, 1, 0],
            values: Dictionary::Column(&native),
        }),
        3,
    );
    let selected = Leaf::masked(coded.pick(&Rc::from([1, 0, 2])), &Rc::from([3]));
    let data = Data::from_fields(
        3,
        vec![
            ("a.b".into(), selected.clone()),
            ("direct".into(), direct.pick(&Rc::from([0, 1, 0]))),
        ],
    );
    inspect::record_columns();
    assert_eq!(data.read("a").shape(0), Shape::Object);
    assert!(data.read("a").null(2));
    assert_eq!(data.read("direct.x").shape(0), Shape::Number);
    assert_eq!(data.read("a.b.x").shape(0), Shape::Number);
    assert!(data.read("a.b.x").null(1));
    assert!(data.read("a.b.x").null(2));
    assert_eq!(data.read("a.b.unused").shape(0), Shape::List(1));
    let x = data.materialize_field("a.b.x");
    assert_eq!(x.materialize(0).to_value(), json!(2));
    assert!(x.present_at(1) && x.null(1));
    assert!(!x.present_at(2));
    let moves = inspect::columns();
    assert!(
        !moves.iter().any(|event| matches!(
            event,
            Domain(
                "record row materialized"
                    | "native list materialized"
                    | "native object materialized",
                _
            )
        )),
        "{moves:?}"
    );
    inspect::record_columns();
    assert_eq!(data.materialize_row(0).to_value()["a"]["b"]["x"], json!(2));
    let moves = inspect::columns();
    assert!(moves.contains(&Domain("record row materialized", 1)));
    assert!(moves.contains(&Domain("native object materialized", 1)));
}

#[test]
fn whole_row_probe_respects_present_roots_locals_and_row_nulls() {
    use crate::compiled::leaf::{Leaf, Shape};
    let root = Leaf::Any(Rc::from([
        Variable::Bool(false),
        Variable::Null,
        Variable::Null,
        Variable::empty_object(),
    ]));
    let mut data = Data::from_fields(
        4,
        vec![
            ("".into(), Leaf::masked(root, &Rc::from([0b1011]))),
            ("local".into(), Leaf::nulls(4)),
        ],
    );
    data.nulls = Some(Rc::from([0b1000]));
    let probe = data.read("");
    assert_eq!(probe.shape(0), Shape::Boolean);
    assert_eq!(probe.shape(1), Shape::Null);
    assert_eq!(probe.shape(2), Shape::Object);
    assert_eq!(probe.shape(3), Shape::Null);
    for row in 0..data.rows {
        assert_eq!(
            probe.null(row),
            matches!(data.materialize_row(row), Variable::Null)
        );
    }
}

#[test]
fn identity_reads_only_the_selected_converted_values() {
    use crate::compiled::leaf::{Dated, Dating, Leaf};

    struct Convert;
    impl Dating for Convert {
        fn convert(&self, value: &Variable) -> Option<Variable> {
            Some(
                value
                    .dot("converted")
                    .expect("unselected row was converted"),
            )
        }
        fn within(&self, _: &str) -> Option<Rc<dyn Dating>> {
            None
        }
    }

    let target = Variable::from(json!({"n":9}));
    let other = Variable::empty_object();
    other.dot_insert("converted", target.clone());
    let raw = Leaf::Any(Rc::from([
        Variable::Null,
        Variable::from(json!({"converted":null})),
        other,
    ]));
    let value = Dated::leaf(raw, 3, Rc::new(Convert)).pick(&Rc::from([1, 2]));
    let data = Data::one("tag".into(), value.clone());
    let ids = identity::handles(&Data::whole(vec![target]), 0);
    assert!(!identity::stores_handle(&value, 0));
    assert!(!identity::observes(&data, 0, None, &ids));
    assert!(identity::stores_handle(&value, 1));
    assert_eq!(identity::handles(&data, 1), ids);
}

#[test]
fn pending_redirects_follow_unsorted_and_repeated_destinations() {
    let mut data = Data::whole((0..3).map(|n| Variable::from(json!({"n":n}))).collect());
    let boundary = identity::Boundary::new(&data, None).unwrap();
    let (child, _) = boundary.child(&[0, 1, 2], &[0, 1, 2]);
    let mut changes = identity::Changes::default();
    let destinations = [2, 0, 2];
    for (local, original) in destinations.into_iter().enumerate() {
        changes.add(local, original, identity::handles(&data, local));
    }
    changes.apply(&mut data, true);
    child.record(changes);
    for (local, original) in destinations.into_iter().enumerate() {
        let ids = identity::handles(&data, local);
        for row in 0..3 {
            assert_eq!(child.pending(row, &ids), row == original);
        }
    }
}

#[test]
fn hidden_alias_probe_follows_only_selected_native_children() {
    use crate::compiled::leaf::Leaf;
    use inspect::ColumnEvent::Domain;
    use zen_expression::lane::Dictionary;

    let item = Variable::from(json!({"n": 3}));
    let values = [item.clone(), Variable::empty_object()];
    let fields = [(
        "child",
        Column::new(Values::List {
            offsets: &[0, 1, 2],
            child: Dictionary::Any(&values),
        }),
    )];
    let native = Leaf::input(
        Column::new(Values::Struct {
            fields: &fields,
            len: 2,
        }),
        2,
    );
    let input = Data::one("hidden".into(), native.pick(&Rc::from([1, 0])));
    let ids = identity::handles(&Data::whole(vec![item]), 0);
    inspect::record_columns();
    assert!(!identity::observes(&input, 0, None, &ids));
    assert!(identity::observes(&input, 1, None, &ids));
    assert!(!inspect::columns().iter().any(|event| matches!(
        event,
        Domain("native object materialized" | "native list materialized", _)
    )));
}

#[test]
fn member_bindings_need_the_same_receiver_for_reads_and_writes() {
    use crate::compiled::leaf::Leaf;

    let program = Program::link(vec![body(vec![member_writer("item.n + 1", "item.n")])]);
    let member = program.functions[0].code[0]
        .step
        .proof
        .member
        .as_ref()
        .unwrap();
    let data = |keys: &[&str]| {
        Data::from_fields(
            1,
            keys.iter()
                .map(|key| (Key::from(*key), Leaf::nulls(1)))
                .collect(),
        )
    };
    assert!(member.bind(&data(&["cart.items"])).is_some());
    assert!(member.bind(&data(&["cart.items", "cart.items"])).is_none());
    assert!(member.bind(&data(&["cart", "cart.items"])).is_none());
    assert!(member.bind(&data(&["cart.items", ""])).is_none());
}

#[test]
fn only_new_faults_compact_a_live_register_selection() {
    use inspect::ColumnEvent::*;
    let program = Program::link(vec![body(vec![
        compute(Slot(0), Slot(1), "x == 0 ? 1 + {} : x", "a"),
        compute(Slot(1), Slot(2), "a + 1", "b"),
        compute(Slot(2), Slot(3), "b == 3 ? 1 + {} : b", "c"),
        compute(Slot(3), Slot(4), "c * 2", "value"),
    ])]);
    assert_eq!(
        program.functions[0].code[0]
            .block
            .as_ref()
            .unwrap()
            .issues
            .len(),
        4
    );
    for trace in [false, true] {
        for fault in [false, true, false] {
            let mut xs = vec![4i64; 131];
            if fault {
                xs[1] = 0;
                xs[65] = 2;
                xs[129] = 0;
            }
            let columns = Columns::new(xs.len()).column("x", Column::new(Values::I64(&xs)));
            inspect::record_columns();
            let run = program.run_sync(
                Id::ROOT,
                Data::input(&columns),
                &EvaluationContext::default(),
                Options {
                    trace,
                    enhanced: true,
                    ..Default::default()
                },
            );
            let log = inspect::columns();
            let compact: Vec<_> = log
                .iter()
                .filter_map(|e| match e {
                    Domain("register failure rows", rows) => Some(*rows),
                    _ => None,
                })
                .collect();
            assert_eq!(
                compact,
                if fault { vec![131, 129] } else { vec![] },
                "{log:?}"
            );
            assert_eq!(run.failures.count(), if fault { 3 } else { 0 });
            assert!(!log
                .iter()
                .any(|e| matches!(e, Domain("failure location rows", _))));
            if !trace {
                assert!(run.events.is_empty());
                assert!(!log.iter().any(|e| matches!(e, Trace(..))));
            }
            for (row, x) in xs.iter().copied().enumerate() {
                let expected = match x {
                    0 => Some(Site(1)),
                    2 => Some(Site(3)),
                    _ => None,
                };
                assert_eq!(run.failures[row].as_ref().and_then(|f| f.site), expected);
                if trace {
                    assert_eq!(run.events[row].len(), expected.map_or(4, |s| s.0));
                    assert_eq!(run.events[row].last().unwrap().failed, expected.is_some());
                }
                if expected.is_none() {
                    assert_eq!(
                        run.data.materialize_row(row).to_value(),
                        json!({"value":10})
                    );
                }
            }
        }
    }
}

#[test]
fn choice_values_keep_unmatched_and_empty_cells_distinct_from_masked_rows() {
    use inspect::ColumnEvent::Domain;
    use zen_expression::lane::LaneRunner;
    let lane = |source| LaneProgram::standard(source).unwrap().into();
    let choice = Choice {
        tests: vec![
            Test::Expr(lane("x == 0")),
            Test::Expr(lane("x == 1")),
            Test::Expr(lane("x == 2")),
            Test::Expr(lane("x == 3")),
        ],
        values: vec![
            Some(lane("x + 10")),
            None,
            Some(lane("null")),
            Some(lane("x * 10")),
        ],
        first: true,
        suppress: false,
        output: Some("v".into()),
        invalid_values: Vec::new(),
    };
    let values: Vec<i64> = (0..131).map(|i| i % 5).collect();
    let columns = Columns::new(values.len()).column("x", Column::new(Values::I64(&values)));
    let data = Data::input(&columns);
    let mut picks = kernel::Hits::empty(true, values.len());
    for (row, &x) in values.iter().enumerate() {
        if x != 4 {
            picks.push(row, x as usize);
        }
    }
    for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new().with_graph_inputs(true, trace);
        let mut faults = Faults::empty(values.len());
        let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, enhanced);
        let mut facts = vec![Facts::default(); values.len()];
        let mask: Rc<[u64]> = crate::compiled::leaf::Bits::of(values.len(), |i| i != 65).into();
        inspect::record_columns();
        let (_, result) = kernel
            .finish_choice(&choice, &data, &picks, vec![], &mut facts, Some(&mask))
            .unwrap();
        drop(kernel);
        let column = result.materialize_lane_column();
        assert!(matches!(column.values, Values::Scaled { .. }));
        let log = inspect::columns();
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("choice scaled destination", 131))
                .count(),
            1
        );
        assert!(
            !log.iter()
                .any(|e| matches!(e, Domain("woven cells" | "choice output mapping", _))),
            "{log:?}"
        );
        assert!(!faults.any());
        for (row, &x) in values.iter().enumerate() {
            let value = match x {
                0 if row != 65 => json!(10),
                3 => json!(30),
                _ => Value::Null,
            };
            assert_eq!(result.present_at(row), row != 65);
            assert_eq!(column.variable(row).to_value(), value);
            if trace && row != 65 {
                assert_eq!(facts[row].hits, picks.row(row));
                assert_eq!(facts[row].writes[0].1.to_value(), value);
            } else {
                assert!(facts[row].hits.is_empty() && facts[row].writes.is_empty());
            }
        }
    }
}

#[test]
fn first_choice_and_assertion_only_publish_requested_diagnostics() {
    use inspect::ColumnEvent::*;
    use zen_expression::context::Pinned;
    let lane = |source| LaneProgram::standard(source).unwrap();
    let skipped = lane("rand(100) > 0");
    let site = skipped
        .program()
        .steps
        .iter()
        .find_map(|s| match &s.op {
            zen_expression::lane::Op::Call { draw, .. } => Some(*draw),
            _ => None,
        })
        .unwrap();
    let mut choice = Step::new(
        Slot(0),
        Slot(1),
        Op::Choose(Choice {
            tests: vec![
                Test::Expr(lane("x > 0").into()),
                Test::Always,
                Test::Expr(lane("x == 0 ? 1 + {} : true").into()),
                Test::Expr(skipped.into()),
            ],
            values: vec![
                Some(lane("x + 2").into()),
                Some(lane("1").into()),
                None,
                None,
            ],
            invalid_values: Vec::new(),
            first: true,
            suppress: false,
            output: Some("v".into()),
        }),
    );
    choice.observation = Observation::Project(Site(1), vec!["v".into()].into());
    let mut assertion = Step::new(
        Slot(1),
        Slot(2),
        Op::Assert(Assertion {
            tests: ["v == 1", "v > 3", "v < 7"]
                .into_iter()
                .map(|s| Ok(lane(s).into()))
                .collect(),
            reduce: vec![
                Reduce::Input(0),
                Reduce::Input(1),
                Reduce::Input(2),
                Reduce::All,
                Reduce::Any,
            ],
            output: "ok".into(),
        }),
    );
    assertion.observation = Observation::Project(Site(2), vec!["ok".into()].into());
    let p = Program::link(vec![body(vec![choice, assertion])]);
    let xs: Vec<i64> = (0..131).map(|i| i % 6).collect();
    let columns = Columns::new(xs.len()).column("x", Column::new(Values::I64(&xs)));
    for (trace, enhanced) in [(false, true), (true, false), (true, true), (false, false)] {
        let fresh = || {
            EvaluationContext::new(Pinned {
                seed: Some(42),
                ..Default::default()
            })
        };
        let context = fresh();
        inspect::record_columns();
        let run = p.run_sync(
            Id::ROOT,
            Data::input(&columns),
            &context,
            Options {
                trace,
                enhanced,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert_eq!(context.next_u64(0, site), fresh().next_u64(0, site));
        assert_eq!(run.failures.count(), 0);
        assert_eq!(log.contains(&Domain("first choice rows", 131)), trace);
        assert_eq!(log.contains(&Domain("choice grouped rows", 131)), !trace);
        assert!(log.contains(&Domain("choice dense rows", 131)));
        assert!(log.contains(&Domain("choice survivor rows", 22)));
        assert_eq!(log.contains(&Domain("choice selected rows", 109)), !trace);
        if !enhanced {
            // One choice test and three full-width assertion tests.
            assert_eq!(
                log.iter()
                    .filter(|e| **e == Domain("predicate boolean bits", 131))
                    .count(),
                4,
                "{log:?}"
            );
        }
        for op in ["choice typed rows", "choice scaled destination"] {
            assert_eq!(
                log.iter().filter(|e| **e == Domain(op, 131)).count(),
                1,
                "{op}: {log:?}"
            );
        }
        assert!(
            !log.iter()
                .any(|e| matches!(e, Domain("choice output mapping" | "woven cells", _))),
            "{log:?}"
        );
        assert_eq!(
            log.contains(&Trace("trace choice passes", 131)),
            trace && enhanced
        );
        assert_eq!(log.contains(&Trace("trace assertion passes", 131)), trace);
        assert!(!log
            .iter()
            .any(|e| matches!(e, Domain("failure location rows", _))));
        if !trace {
            assert!(run.events.is_empty());
            assert!(!log.iter().any(|e| matches!(e, Trace(..))));
        }
        for (row, &x) in xs.iter().enumerate() {
            let ok = x == 0 || (2..=4).contains(&x);
            assert_eq!(run.data.materialize_row(row).to_value(), json!({"ok":ok}));
            if trace {
                let choice = &run.events[row][0].facts[0];
                assert_eq!(choice.hits, [usize::from(x == 0)]);
                if enhanced {
                    assert_eq!(choice.passes, [u8::from(x > 0), 1, u8::from(x > 0), 0]);
                } else {
                    assert!(choice.passes.is_empty());
                }
                assert_eq!(
                    run.events[row][1].facts[0].passes,
                    [u8::from(x == 0), u8::from(x > 1), u8::from(x < 5)]
                );
            }
        }
    }
}

#[test]
fn static_history_preserves_missing_fields_shadowed_names_and_non_object_roots() {
    use inspect::ColumnEvent::Domain;

    let mut first = Step::new(Slot(0), Slot(1), Op::Copy);
    first.action.remember = Some(Snapshot::Fields("prev".into(), Arc::from([Key::from("x")])));
    let mut read = compute(Slot(1), Slot(2), "$nodes.prev.x ?? 42", "seen");
    read.action.history.body = HistoryRead::Fields(vec!["prev.x".into()]);
    let narrow = Program::link(vec![body(vec![first.clone(), read.clone()])]);
    let mut whole = first.clone();
    whole.action.remember = Some(Snapshot::Whole("prev".into()));
    let mut full_read = read.clone();
    full_read.action.history.body = HistoryRead::Whole;
    let reference = Program::link(vec![body(vec![whole, full_read])]);
    let mut replace = compute(Slot(1), Slot(2), "1", "other");
    replace.action.remember = first.action.remember.clone();
    read.action.src = Source::Slot(Slot(2));
    read.action.dst = Slot(3);
    let shadow = Program::link(vec![body(vec![first, replace, read])]);
    for trace in [false, true] {
        let values = vec![
            json!({}),
            json!({"x":null}),
            json!({"x":7}),
            json!(null),
            json!(false),
            json!(3),
            json!([1, 2]),
        ];
        let expected = run(&reference, values.clone(), trace);
        inspect::record_columns();
        let actual = run(&narrow, values, trace);
        let log = inspect::columns();
        assert!(
            log.iter()
                .any(|event| matches!(event, Domain("history full rows", _))),
            "{log:?}"
        );
        for row in 0..actual.data.rows {
            assert_eq!(
                actual.failures[row].is_some(),
                expected.failures[row].is_some()
            );
            assert_eq!(
                actual.data.materialize_row(row).to_value(),
                expected.data.materialize_row(row).to_value()
            );
        }
        let reset = run(&shadow, vec![json!({"x":7}), json!({"x":null})], trace);
        assert!(reset.failures.iter().all(Option::is_none));
        for row in 0..2 {
            assert_eq!(
                reset.data.materialize_row(row).to_value(),
                json!({"seen":42})
            );
        }
    }
}

#[test]
fn nullable_mapped_table_keeps_flat_and_native_records_across_layout_changes() {
    use crate::compiled::leaf::Leaf;
    use inspect::ColumnEvent::Domain as Work;
    use lookup::{Cell, Mode, Rule};
    use zen_expression::lane::Dictionary;

    let names: Vec<_> = (0..64).map(|i| format!("cold{i}")).collect();
    let scores = [1_i64, 2, 3, 4];
    let flat: Vec<_> = scores
        .iter()
        .map(|&score| {
            let item = Variable::from(json!({"x":score}));
            for key in &names {
                item.dot_insert(key, Variable::from(json!(score)));
            }
            item
        })
        .collect();
    let arrays = [
        Variable::from_array(flat[..2].to_vec()),
        Variable::from_array(flat[2..].to_vec()),
        Variable::from_array(Vec::new()),
    ];
    let mut fields = vec![("x", Column::new(Values::I64(&scores)))];
    fields.extend(
        names
            .iter()
            .map(|name| (name.as_str(), Column::new(Values::I64(&scores)))),
    );
    let child = Column::new(Values::Struct {
        fields: &fields,
        len: 4,
    });
    let native = Column::new(Values::List {
        offsets: &[0, 2, 4, 4],
        child: Dictionary::Column(&child),
    });
    let dynamic = Column::new(Values::Any(&arrays));
    for limit in [0, 1, 2, 4] {
        let mut table = Step::new(
            Slot(1),
            Slot(2),
            Op::Lookup(Arc::new(Lookup::new(
                Mode::First,
                vec![None],
                vec![("grade".into(), false)],
                vec![Rule {
                    tests: vec![Some(Cell::new(
                        LaneProgram::standard(&format!("x > {limit}")).unwrap(),
                        0,
                    ))],
                    values: vec![Some(Cell::new(LaneProgram::standard("'A'").unwrap(), 1))],
                }],
            ))),
        );
        table.action.src = Source::Join(vec![Slot(1).into()]);
        table.action.map = Some(Map::default());
        table.action.select = Some(Selector::Path(
            LaneProgram::standard("items").unwrap().into(),
        ));
        table.action.publish = Publish {
            mode: Write::Patch,
            path: Some("items".into()),
        };
        table.observation = Observation::Transition(Site(2));
        let program = terminal_join(
            vec![Step::new(Slot(0), Slot(1), Op::Copy), table],
            vec![Slot(2).into()],
        );
        for (column, slot) in [(native, 0), (dynamic, 0), (native, 4), (dynamic, 1)] {
            for trace in [false, true] {
                let mut inputs = (0..5)
                    .map(|i| {
                        (
                            Key::from(format!("label{i}")),
                            Leaf::input(Column::new(Values::I64(&[7; 3])), 3),
                        )
                    })
                    .collect::<Vec<_>>();
                inputs.insert(slot, ("items".into(), Leaf::input(column, 3)));
                inspect::record_columns();
                let mut run = program.run_sync(
                    Id::ROOT,
                    Data::from_fields(3, inputs),
                    &EvaluationContext::default(),
                    Options {
                        trace,
                        ..Default::default()
                    },
                );
                run.data.isolate_output(&["$nodes"]);
                let log = inspect::columns();
                assert!(run.failures.iter().all(Option::is_none));
                assert!(log.contains(&Work("packed list return", 3)), "{log:?}");
                assert!(
                    !log.iter().any(|e| matches!(
                        e,
                        Work(
                            "output containers copied"
                                | "whole value merge"
                                | "field value comparisons",
                            _
                        )
                    )),
                    "{log:?}"
                );
                if !trace {
                    assert!(
                        !log.iter().any(|e| matches!(
                            e,
                            Work(
                                "record row materialized"
                                    | "native list materialized"
                                    | "record item objects",
                                _
                            )
                        )),
                        "{log:?}"
                    );
                }
                for row in 0..3 {
                    let output = run.data.materialize_row(row);
                    let expected = arrays[row].deep_clone();
                    for (index, item) in expected.as_array().unwrap().borrow().iter().enumerate() {
                        if row * 2 + index + 1 > limit {
                            item.dot_insert("grade", json!("A").into());
                        }
                    }
                    assert_eq!(output.dot("items").unwrap(), expected);
                    if trace {
                        let mut reader = Reader::default();
                        let table = &run.events[row][1];
                        assert_eq!(reader.get(&table.input).dot("items").unwrap(), arrays[row]);
                        assert_eq!(reader.get(&table.output).dot("items").unwrap(), expected);
                    }
                }
            }
        }
    }
}

fn defaulted_patch(expr: &str, key: &str) -> Step {
    let mut map = compute(Slot(0), Slot(1), expr, key);
    map.action.map = Some(Map::default());
    map.action.select = Some(Selector::List {
        path: "items".into(),
        fields: Vec::new(),
        empty: true,
        program: LaneProgram::standard("items ?? []").unwrap().into(),
    });
    map.action.publish = Publish {
        mode: Write::Patch,
        path: Some("items".into()),
    };
    map
}

#[test]
fn scalar_readers_keep_the_live_item_guard_across_fusion_and_layout_changes() {
    use crate::compiled::leaf::Leaf;
    use inspect::ColumnEvent::Domain as Work;

    let program = Program::link(vec![body(vec![
        defaulted_patch("v == 2 ? v : v + 1", "v"),
        patch(Slot(1).into(), Slot(2), "len(items)", "n"),
        patch(Slot(2).into(), Slot(3), "n > 0", "seen"),
    ])]);
    assert_eq!(program.functions[0].code[1].stages().len(), 2);
    for trace in [false, true] {
        for collision in [false, true] {
            for live in [false, true, false] {
                let item = Variable::from(json!({"v":2}));
                let old = if live {
                    item.clone()
                } else {
                    item.deep_clone()
                };
                let list = Variable::from_array(vec![item, json!({"v":4}).into()]);
                let mut input = Data::from_fields(
                    1,
                    vec![
                        ("items".into(), Leaf::Any(Rc::from([list]))),
                        ("old".into(), Leaf::Any(Rc::from([old]))),
                    ],
                );
                if collision {
                    input = input.local("n".into(), Leaf::nulls(1));
                }
                inspect::record_columns();
                let result = program.run_sync(
                    Id::ROOT,
                    input,
                    &EvaluationContext::default(),
                    Options {
                        trace,
                        ..Default::default()
                    },
                );
                let log = inspect::columns();
                assert!(!result.failures.any(), "{log:?}");
                assert_eq!(
                    log.contains(&Work("packed list return", 1)),
                    !live,
                    "{log:?}"
                );
                assert_eq!(
                    log.contains(&Work("mapped item receivers", 1)),
                    live,
                    "{log:?}"
                );
                let output = result.data.materialize_row(0);
                output.dot("old").unwrap().dot_insert("v", json!(9).into());
                let first = if live { 9 } else { 2 };
                assert_eq!(
                    output.to_value(),
                    json!({"items":[{"v":first},{"v":5}],"old":{"v":9},"n":2,"seen":true})
                );
            }
        }
    }
}

#[test]
fn list_return_stops_at_a_retained_version_or_effectful_consumer() {
    let map = defaulted_patch("v", "v");
    let read = |expr| patch(Slot(1).into(), Slot(2), expr, "n");
    for expr in ["items[0]", "v = items[0]; v.x = 1; v.x", "rand(100)"] {
        let program = Program::link(vec![body(vec![map.clone(), read(expr)])]);
        assert!(
            program.functions[0].code[0].step.plan.item_return.is_none(),
            "{expr}"
        );
    }
    let mut history = read("len($nodes.prior.items)");
    history.action.history.body = HistoryRead::Fields(vec!["prior.items".into()]);
    let mut saved = map.clone();
    saved.action.remember = Some(Snapshot::Whole("prior".into()));
    let scalar = read("len(items)");
    let branch = body(vec![
        map.clone(),
        scalar.clone(),
        compute(Slot(1), Slot(3), "items[0]", "old"),
        joined(vec![Slot(2).into(), Slot(3).into()], Slot(4)),
    ]);
    for entry in [body(vec![saved, history]), branch] {
        let program = Program::link(vec![entry]);
        assert!(program.functions[0].code[0].step.plan.item_return.is_none());
    }
    // The caller can keep the source array even if the child sees only
    // the selected record and its own final scalar reader.
    let mut call = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    call.action.select = Some(Selector::Path(
        LaneProgram::standard("child").unwrap().into(),
    ));
    call.action.publish.mode = Write::Patch;
    let program = Program::link(vec![body(vec![call]), body(vec![map, scalar])]);
    assert!(program.functions[1].code[0].step.plan.item_return.is_none());
}

#[test]
fn defaulted_map_fills_missing_ranks_without_unpacking_present_lists() {
    use crate::compiled::leaf::Leaf;
    use inspect::ColumnEvent::Domain as Work;
    use zen_expression::lane::Dictionary;

    let program = Program::link(vec![body(vec![defaulted_patch("v + 1", "v")])]);
    let fields = [("v", Column::new(Values::I64(&[2, 99])))];
    let child = Column::new(Values::Struct {
        fields: &fields,
        len: 2,
    });
    let native = Column::new(Values::List {
        offsets: &[0, 1, 2, 2],
        child: Dictionary::Column(&child),
    });
    for (trace, missing) in [(false, true), (false, false), (true, true), (true, false)] {
        // A missing span acquires a rank after "id". An explicit null
        // and a real empty list both retain the original insertion rank.
        let list = if missing {
            Leaf::masked(Leaf::input(native, 3), &Rc::from([5]))
        } else {
            Leaf::Any(Rc::from([
                json!([{"v":2}]).into(),
                Variable::Null,
                json!([]).into(),
            ]))
        };
        let ids = Leaf::input(Column::new(Values::I64(&[1, 2, 3])), 3);
        let mut input = Data::from_fields(3, vec![("items".into(), list), ("id".into(), ids)]);
        input.order = Some(vec![
            ("items".into(), Rc::from([if missing { 5 } else { 7 }])),
            ("id".into(), Rc::from([7])),
        ]);
        inspect::record_columns();
        let result = program.run_sync(
            Id::ROOT,
            input,
            &EvaluationContext::default(),
            Options {
                trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(!result.failures.any(), "{log:?}");
        assert!(log.contains(&Work("packed list return", 3)), "{log:?}");
        assert!(!log
            .iter()
            .any(|e| matches!(e, Work("native list materialized", _))));
        for row in 0..3 {
            let items = if row == 0 {
                json!([{"v":3}])
            } else {
                json!([])
            };
            let output = result.data.materialize_row(row);
            assert_eq!(output.to_value(), json!({"id":row + 1,"items":items}));
            let inserted = missing && row == 1;
            let keys = if inserted {
                ["id", "items"]
            } else {
                ["items", "id"]
            };
            let object = output.as_object().unwrap();
            assert!(object.borrow().keys().map(|k| k.as_str()).eq(keys));
            if trace {
                let mut reader = Reader::default();
                let event = &result.events[row][0];
                assert_eq!(reader.get(&event.input).dot("items").is_some(), !inserted);
                assert_eq!(reader.get(&event.output).to_value()["items"], items);
            }
        }
    }
}

#[test]
fn defaulted_map_keeps_invalid_rows_separate() {
    let program = Program::link(vec![body(vec![defaulted_patch("v + 1", "v")])]);
    for trace in [false, true] {
        let rows = vec![
            json!({"items":[{"v":1}]}),
            json!({"items":null}),
            json!({"items":42}),
            json!({}),
            json!({"items":[]}),
            json!({"items":[{"v":4}]}),
        ];
        let result = run(&program, rows, trace);
        for row in 0..6 {
            assert_eq!(result.failures[row].is_some(), row == 2);
            if row != 2 {
                let items = match row {
                    0 => json!([{"v":2}]),
                    5 => json!([{"v":5}]),
                    _ => json!([]),
                };
                assert_eq!(
                    result.data.materialize_row(row).to_value(),
                    json!({"items":items})
                );
            }
        }
    }
}

#[test]
fn defaulted_map_restores_only_the_live_row_of_a_stitched_source() {
    use crate::compiled::leaf::Leaf;
    use inspect::ColumnEvent::Domain as Work;
    use zen_expression::lane::Dictionary;

    let map = defaulted_patch("v == 2 ? v : v + 1", "v");
    let program = Program::link(vec![body(vec![map])]);
    let fields = [("v", Column::new(Values::I64(&[2, 5, 5])))];
    let child = Column::new(Values::Struct {
        fields: &fields,
        len: 3,
    });
    let list = Column::new(Values::List {
        offsets: &[0, 2, 3],
        child: Dictionary::Column(&child),
    });
    for live in [false, true, false] {
        let mut input = Data::one("items".into(), Leaf::input(list, 2));
        if live {
            let old = Variable::from(json!({"v":2}));
            let first = Variable::from_array(vec![old.clone(), json!({"v":5}).into()]);
            input.bind_lists(0, vec![0], vec![first]);
            input = input.local("old".into(), Leaf::Any(Rc::from([old, Variable::Null])));
        }
        inspect::record_columns();
        let result = program.run_sync(
            Id::ROOT,
            input,
            &EvaluationContext::default(),
            Options::default(),
        );
        let log = inspect::columns();
        assert!(!result.failures.any(), "{log:?}");
        assert_eq!(
            log.contains(&Work("mapped item receivers", 1)),
            live,
            "{log:?}"
        );
        assert!(!log.contains(&Work("mapped item receivers", 2)), "{log:?}");
        let first = result.data.materialize_row(0);
        if live {
            first.dot("old").unwrap().dot_insert("v", json!(9).into());
        }
        assert_eq!(first.to_value()["items"][0]["v"], if live { 9 } else { 2 });
        assert_eq!(first.to_value()["items"][1]["v"], 6);
        assert_eq!(
            result.data.materialize_row(1).to_value()["items"][0]["v"],
            6
        );
    }
}

#[test]
fn equal_mapped_and_empty_lists_retain_visible_aliases() {
    use crate::compiled::leaf::Leaf;
    use inspect::ColumnEvent::Domain as Work;
    let mut map = compute(Slot(0), Slot(1), "x + 1", "answer");
    map.action.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    map.action.publish = Publish {
        mode: Write::Patch,
        path: Some("items".into()),
    };
    let program = Program::link(vec![body(vec![map])]);
    // Both columns borrow one physical leaf. Counting array handles alone
    // would report just one owner and lose the visible second reference.
    for trace in [false, true] {
        for inverted in [false, true] {
            let arrays = if inverted {
                [json!([]), json!([{"x":1,"answer":2}])]
            } else {
                [json!([{"x":1,"answer":2}]), json!([])]
            };
            let values = Leaf::Any(arrays.into_iter().map(Variable::from).collect());
            let input = Data::from_fields(
                2,
                vec![("items".into(), values.clone()), ("other".into(), values)],
            );
            inspect::record_columns();
            let run = program.run_sync(
                Id::ROOT,
                input,
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
            );
            let log = inspect::columns();
            assert!(
                log.contains(&Work("list return alias guard rejected", 1)),
                "{log:?}"
            );
            assert!(!log.contains(&Work("packed list return", 2)));
            for row in 0..2 {
                let result = run.data.materialize_row(row);
                assert!(Rc::ptr_eq(
                    &result.dot("items").unwrap().as_array().unwrap(),
                    &result.dot("other").unwrap().as_array().unwrap(),
                ));
            }
        }
    }
}

#[test]
fn mapped_return_checks_nested_paths_to_other_items_on_every_invocation() {
    use crate::compiled::leaf::Leaf;
    use inspect::ColumnEvent::Domain as Work;

    let mut map = compute(Slot(0), Slot(1), "x + 1", "answer");
    map.action.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    map.action.publish = Publish {
        mode: Write::Patch,
        path: Some("items".into()),
    };
    let plain = Program::link(vec![body(vec![map])]);
    let defaulted = Program::link(vec![body(vec![defaulted_patch("x + 1", "answer")])]);
    for (program, trace) in [
        (&plain, false),
        (&plain, true),
        (&defaulted, false),
        (&defaulted, true),
    ] {
        for shared in [false, true, false] {
            let first = Variable::from(json!({"x":1,"answer":2}));
            let second = Variable::from(json!({"x":2,"answer":3}));
            first.dot_insert(
                "other",
                if shared {
                    second.clone()
                } else {
                    second.deep_clone()
                },
            );
            let list = Variable::from_array(vec![first, second]);
            let input = Data::one("items".into(), Leaf::Any(Rc::from([list])));
            inspect::record_columns();
            let run = program.run_sync(
                Id::ROOT,
                input,
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
            );
            let log = inspect::columns();
            assert!(!run.failures.any(), "{log:?}");
            assert_eq!(
                log.contains(&Work("packed list return", 1)),
                !shared,
                "{log:?}"
            );
            assert_eq!(
                log.contains(&Work("list return alias guard rejected", 1)),
                shared,
                "{log:?}"
            );
            let items = run
                .data
                .materialize_row(0)
                .dot("items")
                .unwrap()
                .as_array()
                .unwrap();
            let items = items.borrow();
            assert_eq!(
                Rc::ptr_eq(
                    &items[0].dot("other").unwrap().as_object().unwrap(),
                    &items[1].as_object().unwrap(),
                ),
                shared
            );
        }
    }
}

#[test]
fn overlapping_switch_routes_reuse_the_same_selected_packed_cells() {
    use crate::compiled::leaf::{Bits, Leaf, Records};
    use inspect::ColumnEvent::Domain as Work;
    use zen_types::symbol::Symbol;
    let mut seen = patch(route(Slot(2), 0), Slot(3), "len(items)", "n");
    seen.action.src = Source::Join(vec![route(Slot(2), 0), route(Slot(2), 1)]);
    // Match graph lowering so the switch is reachable from the input
    // even when pruning removes one of its routes.
    let mut choice = split(Slot(1), Slot(2), false, &["x > 1", "x > 3", ""]);
    choice.action.src = Source::Join(vec![Slot(1).into()]);
    let program = terminal_join(
        vec![Step::new(Slot(0), Slot(1), Op::Copy), choice, seen],
        vec![Slot(3).into(), route(Slot(2), 2)],
    );
    let numbers = [0_i64, 2, 4, 1, 5, 3];
    let lists = Leaf::Records(Rc::new(Records::new(
        6,
        vec![0, 1, 2, 3, 4, 5, 6],
        Bits::ones(6),
        vec![(
            Symbol::from("v"),
            Leaf::input(Column::new(Values::I64(&numbers)), 6),
            Bits::ones(6).into(),
        )],
        None,
    )));
    for trace in [false, true] {
        for separate_blocks in [true, false] {
            let input = Data::from_fields(
                6,
                vec![
                    ("items".into(), lists.clone()),
                    (
                        "x".into(),
                        Leaf::input(Column::new(Values::I64(&numbers)), 6),
                    ),
                ],
            );
            inspect::record_columns();
            let run = crate::compiled::controls::Controls {
                separate_blocks,
                ..Default::default()
            }
            .run(|| {
                program.run_sync(
                    Id::ROOT,
                    input,
                    &EvaluationContext::default(),
                    Options {
                        trace,
                        ..Default::default()
                    },
                )
            });
            let log = inspect::columns();
            assert!(run.failures.iter().all(Option::is_none));
            assert!(
                !log.iter().any(|e| matches!(
                    e,
                    Work(
                        "record item objects" | "whole value merge" | "field value comparisons",
                        _
                    )
                )),
                "{log:?}"
            );
            if separate_blocks {
                assert!(
                    log.iter()
                        .any(|e| matches!(e, Work("field shared cells", _))),
                    "{log:?}"
                );
            }
            for (row, x) in numbers.into_iter().enumerate() {
                let output = run.data.materialize_row(row);
                assert_eq!(output.dot("items").unwrap().to_value(), json!([{"v":x}]));
                assert_eq!(output.dot("n").is_some(), x > 1);
                if trace {
                    let mut reader = Reader::default();
                    let events = &run.events[row];
                    assert_eq!(reader.get(&events.last().unwrap().input), output);
                }
            }
        }
    }
}

fn member_match(site: usize, key: &str, arms: &[(&str, &str)]) -> Step {
    let mut step = member_writer("item.n", key);
    let lane = |s| LaneProgram::standard(s).unwrap().into();
    step.action.op = Op::Choose(Choice {
        first: true,
        suppress: false,
        tests: arms
            .iter()
            .map(|&(test, _)| {
                if test.is_empty() {
                    Test::Always
                } else {
                    Test::Expr(lane(test))
                }
            })
            .collect(),
        values: arms
            .iter()
            .map(|&(_, value)| (!value.is_empty()).then(|| lane(value)))
            .collect(),
        invalid_values: Vec::new(),
        output: Some(key.into()),
    });
    step.observation = Observation::Project(Site(site), vec![Key::from(key)].into());
    step
}

#[test]
fn dependent_matches_forward_dotted_versions_in_one_submission() {
    let mut seed = compute(Slot(0), Slot(0), "acct.seed", "acct.c0");
    seed.action.publish.mode = Write::Assign;
    seed.observation = Observation::Project(Site(0), vec!["acct.seed".into()].into());
    let mut steps = vec![seed];
    for i in 1..=599 {
        let previous = format!("acct.c{}", i - 1);
        let mut choice = member_match(
            i,
            &format!("acct.c{i}"),
            &[
                (&format!("{previous} > 0"), &format!("{previous} + 1")),
                ("", &format!("{previous} - 1")),
            ],
        );
        choice.action.map = None;
        steps.push(choice);
    }
    let program = Program::link(vec![body(steps)]);
    let code = &program.functions[0].code;
    assert_eq!(code.len(), 1);
    assert_eq!(code[0].stages().len(), 600);
    let Op::Compute(op) = &code[0].step.action.op else {
        panic!("expected one linked region");
    };
    assert_eq!(op.program.reads().collect::<Vec<_>>(), ["acct.seed"]);
    let seeds: Vec<i64> = (-65..66).collect();
    for width in [1, seeds.len(), 1] {
        let input =
            Columns::new(width).column("acct.seed", Column::new(Values::I64(&seeds[..width])));
        inspect::take_vectors();
        let run = program.run_sync(
            Id::ROOT,
            Data::input(&input),
            &EvaluationContext::default(),
            Options::default(),
        );
        assert!(!run.failures.any());
        assert_eq!(run.laned, 600);
        assert_eq!(inspect::take_vectors(), (1, width));
        let last = run.data.materialize_field("acct.c599");
        for (i, &n) in seeds[..width].iter().enumerate() {
            assert_eq!(
                last.materialize(i).to_value(),
                n + if n > 0 { 599 } else { -599 }
            );
        }
    }
}

#[test]
fn forwarded_match_checks_the_actual_receiver_after_register_rejection() {
    use crate::compiled::leaf::Leaf;
    let mut choice = member_match(0, "v", &[("", "7")]);
    choice.action.map = None;
    let mut reader = compute(Slot(0), Slot(0), "v + 1", "seen");
    reader.action.publish.mode = Write::Assign;
    let program = Program::link(vec![body(vec![choice, reader])]);
    assert_eq!(program.functions[0].code[0].stages().len(), 2);
    let cell = |n: i64| Leaf::Any(Rc::from([Variable::from(json!(n))]));
    for (fields, seen) in [
        (vec![("v".into(), cell(1))], 8),
        (vec![("v".into(), cell(1)), ("v".into(), cell(3))], 4),
        (vec![("v".into(), cell(1))], 8),
    ] {
        let run = program.run_sync(
            Id::ROOT,
            Data::from_fields(1, fields),
            &EvaluationContext::default(),
            Options::default(),
        );
        assert!(!run.failures.any());
        assert_eq!(
            run.data.materialize_field("seen").materialize(0).to_value(),
            seen
        );
    }
}

#[test]
fn choice_values_keep_sparse_file_destinations_and_move_uniform_selections() {
    use inspect::ColumnEvent::Domain;
    let mut start = compute(Slot(0), Slot(0), "n == 0 ? 1 + {} : 12 / n", "safe");
    start.action.publish.mode = Write::Assign;
    start.observation = Observation::Project(Site(0), vec!["n".into()].into());
    let mut choice = member_match(
        1,
        "v",
        &[
            ("n < 0", "1 + {}"),
            ("n == 3", "safe + 10"),
            ("n > 6", "n + 20"),
            ("", "n + 30"),
        ],
    );
    choice.action.map = None;
    let p = Program::link(vec![body(vec![start, choice])]);
    for trace in [false, true] {
        for (ns, mixed) in [
            ([3; 9], false),
            ([0, 3, 0, 3, 3, 0, 0, 3, 3], false),
            ([0, 1, 0, 3, 4, 0, 0, 7, 8], true),
        ] {
            let n = ns.iter().filter(|&&v| v != 0).count();
            let columns = Columns::new(ns.len()).column("n", Column::new(Values::I64(&ns)));
            inspect::record_columns();
            let run = p.run_sync(
                Id::ROOT,
                Data::input(&columns),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
            );
            let log = inspect::columns();
            let sparse = n != ns.len();
            let initial = if sparse {
                "choice borrowed rows"
            } else {
                "choice dense rows"
            };
            assert_eq!(log.contains(&Domain(initial, n)), trace, "{log:?}");
            assert_eq!(log.contains(&Domain("first choice rows", ns.len())), trace);
            assert_eq!(
                log.contains(&Domain("fused choice sites", ns.len())),
                !trace
            );
            let issues = |label| {
                log.iter()
                    .filter_map(|e| match e {
                        Domain(op, rows) if *op == label => Some(*rows),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            if !trace {
                assert!(issues("register choice predicate").is_empty());
                assert!(issues("register choice value").is_empty());
                assert!(issues("choice selected rows").is_empty());
            } else if mixed {
                assert_eq!(issues("register choice predicate"), [5, 5, 4]);
                assert_eq!(issues("register choice value"), [1, 2, 2]);
                assert_eq!(issues("choice survivor rows"), [4]);
            } else {
                assert_eq!(issues("register choice predicate"), [n, n]);
                assert_eq!(issues("register choice value"), [n]);
                assert!(issues("choice selected rows").is_empty());
                assert!(issues("choice survivor rows").is_empty());
                assert_eq!(log.contains(&Domain("choice uniform rows", n)), !sparse);
            }
            for (row, x) in ns.into_iter().enumerate() {
                assert_eq!(run.failures[row].is_some(), x == 0);
                if x == 0 {
                    continue;
                }
                let (arm, value) = match x {
                    3 => (1, 14),
                    7 | 8 => (2, x + 20),
                    _ => (3, x + 30),
                };
                assert_eq!(run.data.materialize_row(row).to_value()["v"], value);
                if trace {
                    assert_eq!(run.events[row][1].facts[0].hits, [arm]);
                }
            }
        }
    }
}

#[test]
fn choice_invalid_cells_preserve_stage_errors_and_row_hits() {
    use inspect::ColumnEvent::Domain;
    let lane = |s| LaneProgram::standard(s).unwrap().into();
    let choice = Choice {
        first: true,
        suppress: false,
        tests: vec![
            Test::Expr(lane("n == 1")),
            Test::Expr(lane("n == 2")),
            Test::Invalid("bad predicate".into()),
        ],
        values: vec![None, Some(lane("n + 8")), None],
        invalid_values: vec![(0, "bad value".into())],
        output: Some("v".into()),
    };
    let mut step = Step::new(Slot(0), Slot(1), Op::Choose(choice));
    step.observation = Observation::Project(Site(0), vec!["n".into()].into());
    let p = Program::link(vec![body(vec![step])]);
    let columns = Columns::new(3).column("n", Column::new(Values::I64(&[1, 2, 3])));
    for trace in [false, true] {
        inspect::record_columns();
        let run = p.run_sync(
            Id::ROOT,
            Data::input(&columns),
            &EvaluationContext::default(),
            Options {
                trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(log.contains(&Domain("first choice rows", 3)));
        assert!(!log.contains(&Domain("choice grouped rows", 3)));
        assert_eq!(run.failures[0].as_ref().unwrap().stage, 3);
        assert_eq!(run.failures[2].as_ref().unwrap().stage, 2);
        assert_eq!(run.data.materialize_row(1).to_value(), json!({"v":10}));
        if trace {
            assert_eq!(run.events[1][0].facts[0].hits, [1]);
        }
    }
}

#[test]
fn member_choices_share_one_item_layout_and_only_issue_selected_values() {
    use inspect::ColumnEvent::*;
    use zen_expression::lane::Dictionary;

    let mut steps = vec![member_writer("item.n", "item.z0")];
    for i in 1..32 {
        let prev = format!("item.z{}", i - 1);
        steps.push(member_match(
            i,
            &format!("item.z{i}"),
            &[
                (&format!("{prev} % 2 == 0"), &format!("{prev} + 1")),
                ("", &format!("{prev} + 3")),
            ],
        ));
    }
    let program = Program::link(vec![body(steps)]);
    let code = &program.functions[0].code;
    assert_eq!(code[0].block.as_ref().unwrap().issues.len(), 1);
    assert_eq!(code[0].stages().len(), 32);
    let context = EvaluationContext::default();
    let offsets: Vec<i32> = (0..=32).map(|i| i * 6).collect();
    let ns: Vec<i64> = (0..192).map(|i| i % 6).collect();
    let fields = [("n", Column::new(Values::I64(&ns)))];
    let child = Column::new(Values::Struct {
        fields: &fields,
        len: ns.len(),
    });
    let lists: Vec<_> = (0..32)
        .map(|_| Variable::from_array((0..6).map(|n| Variable::from(json!({"n":n}))).collect()))
        .collect();
    let native = Column::new(Values::List {
        offsets: &offsets,
        child: Dictionary::Column(&child),
    });
    for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
        for (field, promoted) in [
            (native, false),
            (Column::new(Values::Any(&lists)), true),
            (native, false),
        ] {
            let columns = Columns::new(32).column("cart.items", field);
            inspect::record_columns();
            let run = program.run_sync(
                Id::ROOT,
                Data::input(&columns),
                &context,
                Options {
                    trace,
                    enhanced,
                    ..Default::default()
                },
            );
            let log = inspect::columns();
            assert_eq!(run.laned, 32);
            assert!(!run.failures.any());
            let counts = |name| {
                log.iter()
                    .filter_map(|e| match e {
                        Domain(op, rows) if *op == name => Some(*rows),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(counts("member interval items"), [192]);
            assert_eq!(counts("list record output"), [192]);
            assert_eq!(
                counts("list dynamic fields"),
                if promoted { vec![192] } else { vec![] }
            );
            if trace {
                assert_eq!(counts("register choice rows"), [192; 31]);
                assert_eq!(counts("register choice predicate"), [192; 31]);
                assert_eq!(counts("choice dense rows"), [192; 31]);
                assert_eq!(counts("choice survivor rows"), [96; 31]);
                assert_eq!(counts("first choice rows"), [192; 31]);
                assert_eq!(counts("predicate boolean bits"), [192; 31]);
                assert_eq!(counts("register choice value"), [96; 62]);
                assert_eq!(counts("choice typed rows"), [192; 31], "{log:?}");
                let destinations = counts("choice scaled destination");
                assert!((30..=31).contains(&destinations.len()), "{log:?}");
                assert!(destinations.iter().all(|&n| n == 192), "{log:?}");
            } else {
                assert_eq!(counts("fused choice sites"), [192 * 31]);
                assert!(counts("register choice rows").is_empty());
                assert!(counts("first choice rows").is_empty());
                assert!(counts("choice selected rows").is_empty());
            }
            assert!(counts("choice grouped rows").is_empty());
            assert!(counts("choice output mapping").is_empty(), "{log:?}");
            assert!(counts("woven cells").is_empty(), "{log:?}");
            assert!(counts("list parent view").is_empty());
            assert_eq!(log.iter().filter(|e| matches!(e, Bind(..))).count(), 1);
            assert_eq!(log.iter().filter(|e| matches!(e, Publish(32))).count(), 1);
            for row in [0, 31] {
                let result = run.data.materialize_row(row).to_value();
                for i in 0..6 {
                    let mut n = i;
                    for j in 0..32 {
                        let value = &result["cart"]["items"][i][format!("z{j}")];
                        assert_eq!(value, n);
                        if trace {
                            let event = &run.events[row][j];
                            assert_eq!(event.site, Site(j));
                            let fact = &event.facts[i];
                            assert_eq!(fact.ordinal, Some(i));
                            assert_eq!(fact.writes[0].1.to_value(), n);
                            if enhanced {
                                assert_eq!(fact.operands[0].1.to_value(), n);
                            }
                        }
                        n += if n % 2 == 0 { 1 } else { 3 };
                    }
                }
            }
            assert!(lists[0].to_value()[0].get("z0").is_none());
        }
    }
}

#[test]
fn member_choices_cancel_siblings_before_values_and_rejoin_survivors() {
    use inspect::ColumnEvent::Domain;
    let mut next = member_writer("item.value + cart.k", "item.next");
    next.observation =
        Observation::Project(Site(2), vec!["item.value".into(), "cart.k".into()].into());
    let program = Program::link(vec![body(vec![
        member_writer("item.n", "item.x"),
        member_match(
            1,
            "item.value",
            &[
                ("item.x == 1", "10 / (item.x - 1) > 0"),
                ("10 / item.x > 0", "item.x + 1"),
                ("", "item.x - 1"),
            ],
        ),
        next,
    ])]);
    let mut bad = vec![Variable::from(json!({"n":1}))];
    bad.extend((0..255).map(|_| Variable::from(json!({"n":0}))));
    let lists = [
        Variable::from_array(bad),
        json!([{"n":1}]).into(),
        json!([]).into(),
        json!([{"n":2},{"n":-2}]).into(),
    ];
    let columns = Columns::new(4)
        .column("cart.items", Column::new(Values::Any(&lists)))
        .column("cart.k", Column::new(Values::I64(&[90, 60, 40, 10])));
    for (trace, enhanced) in [(true, true), (false, false), (true, false)] {
        inspect::record_columns();
        let run = program.run_sync(
            Id::ROOT,
            Data::input(&columns),
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert_eq!(run.failures.count(), 2);
        for (row, stage) in [(0, 1), (1, 3)] {
            let failure = run.failures[row].as_ref().unwrap();
            assert_eq!(failure.site, Some(Site(1)));
            assert_eq!(failure.stage, stage);
            if trace {
                assert_eq!(run.events[row].len(), 2);
                assert!(run.events[row][1].failed);
            }
        }
        assert_eq!(
            log.iter()
                .filter(|e| matches!(e, Domain("choice cancelled items", _)))
                .count(),
            usize::from(trace)
        );
        assert_eq!(log.contains(&Domain("choice cancelled items", 256)), trace);
        assert_eq!(log.contains(&Domain("fused choice sites", 259)), !trace);
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("first choice rows", 259))
                .count(),
            usize::from(trace)
        );
        assert_eq!(log.contains(&Domain("list field issue", 2)), trace);
        assert!(log.contains(&Domain("list parent view", 259)));
        assert_eq!(
            run.data.materialize_row(2).to_value()["cart"]["items"],
            json!([])
        );
        let output = run.data.materialize_row(3).to_value();
        assert_eq!(output["cart"]["items"][0]["next"], 13);
        assert_eq!(output["cart"]["items"][1]["next"], 7);
        if trace {
            assert_eq!(run.events[2].len(), 3);
            assert!(run.events[2].iter().all(|e| e.facts.is_empty()));
            let facts = &run.events[3][1].facts;
            assert_eq!(facts[0].hits, [1]);
            assert_eq!(facts[1].hits, [2]);
            if enhanced {
                assert_eq!(facts[0].passes, [0, 1, 1]);
                assert_eq!(run.events[3][2].facts[1].operands[0].1.to_value(), -3);
            }
        }
    }
}

#[test]
fn member_intervals_exclude_repeated_and_aliased_shells_for_every_issue() {
    use inspect::ColumnEvent::Domain;

    let step = |site| member_match(site, "item.n", &[("item.n > 0", "item.n + 1"), ("", "0")]);
    let mut after = compute(Slot(0), Slot(0), "5", "done");
    after.action.publish.mode = Write::Assign;
    after.observation = Observation::Project(Site(3), Arc::default());
    let program = Program::link(vec![body(vec![step(0), step(1), step(2), after])]);
    let hidden = Variable::from(json!({"n":6}));
    let repeated = Variable::from(json!({"n":10}));
    let lists = [
        Variable::from(json!([{"n":4}])),
        Variable::from_array(vec![hidden.clone()]),
        Variable::from(json!([])),
        Variable::from_array(vec![repeated.clone(), repeated.clone()]),
        Variable::from(json!([{"n":2},{"n":3}])),
        Variable::from(json!({"n":8})),
    ];
    let other = [
        Variable::Null,
        hidden.clone(),
        Variable::Null,
        Variable::Null,
        Variable::Null,
        Variable::Null,
    ];
    let columns = Columns::new(6)
        .column("cart.items", Column::new(Values::Any(&lists)))
        .column("hidden", Column::new(Values::Any(&other)));
    for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
        let evaluate = || {
            program.run_sync(
                Id::ROOT,
                Data::input(&columns),
                &EvaluationContext::default(),
                Options {
                    trace,
                    enhanced,
                    ..Default::default()
                },
            )
        };
        inspect::record_columns();
        let run = evaluate();
        let log = inspect::columns();
        let reference = crate::compiled::controls::Controls {
            separate_blocks: true,
            ..Default::default()
        }
        .run(evaluate);
        assert_eq!(run.failures.count(), 0);
        assert!(log.contains(&Domain("member interval items", 3)), "{log:?}");
        assert_eq!(
            log.iter()
                .filter(|e| matches!(e, Domain("register choice rows", 3)))
                .count(),
            if trace { 3 } else { 0 }
        );
        for row in 0..6 {
            let result = run.data.materialize_row(row).to_value();
            assert_eq!(result["done"], 5);
            assert_eq!(result, reference.data.materialize_row(row).to_value());
            if trace {
                assert_eq!(run.events[row].len(), 4);
                for (site, event) in run.events[row].iter().enumerate() {
                    assert_eq!(event.site, Site(site));
                    let expected = &reference.events[row][site].facts;
                    assert_eq!(event.facts.len(), expected.len());
                    for (fact, expected) in event.facts.iter().zip(expected) {
                        assert_eq!(fact.ordinal, expected.ordinal);
                        assert_eq!(fact.singleton, expected.singleton);
                        assert_eq!(fact.hits, expected.hits);
                        assert_eq!(fact.passes, expected.passes);
                        assert_eq!(fact.writes[0].1.to_value(), expected.writes[0].1.to_value());
                    }
                }
            }
        }
        let out = run.data.materialize_row(1);
        let list = out.dot("cart.items").unwrap().as_array().unwrap();
        let item = list.borrow()[0].as_object().unwrap();
        assert!(Rc::ptr_eq(
            &item,
            &out.dot("hidden").unwrap().as_object().unwrap()
        ));
        assert_eq!(out.to_value()["hidden"]["n"], 9);
        assert_eq!(
            run.data.materialize_row(3).to_value()["cart"]["items"][0]["n"],
            16
        );
        assert_eq!(hidden.to_value()["n"], 6);
        assert_eq!(repeated.to_value()["n"], 10);
    }
}

#[test]
fn assignment_choices_rebind_layouts_and_keep_opaque_receiver_fallback_narrow() {
    use inspect::ColumnEvent::*;
    let mut start = compute(Slot(0), Slot(0), "seed", "acct.a");
    start.action.publish.mode = Write::Assign;
    start.observation = Observation::Project(Site(0), vec!["seed".into()].into());
    let mut steps = vec![start];
    for i in 1..=48 {
        let prev = if i == 1 {
            "acct.a".to_owned()
        } else {
            format!("acct.b{}", i - 1)
        };
        let mut choice = member_match(
            i,
            &format!("acct.b{i}"),
            &[
                (&format!("({prev} ?? 0) > 0"), &format!("{prev} + 1")),
                ("", ""),
            ],
        );
        choice.action.map = None;
        steps.push(choice);
    }
    let program = Program::link(vec![body(steps)]);
    let context = EvaluationContext::default();
    let names: Vec<_> = (0..64).map(|i| format!("other{i}")).collect();
    for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
        for (opaque, reversed, value) in [
            (false, false, 7),
            (false, true, 4),
            (true, false, 9),
            (false, false, -3),
        ] {
            let seeds = [value];
            let field = Column::new(Values::I64(&seeds));
            let mut columns = Columns::new(1);
            if !reversed {
                columns = columns.column("seed", field);
            }
            for name in &names {
                columns = columns.column(name, Column::new(Values::I64(&[77])));
            }
            if reversed {
                columns = columns.column("seed", field);
            }
            if opaque {
                columns = columns.column("acct", field);
            }
            inspect::record_columns();
            let run = program.run_sync(
                Id::ROOT,
                Data::input(&columns),
                &context,
                Options {
                    trace,
                    enhanced,
                    ..Default::default()
                },
            );
            let log = inspect::columns();
            assert_eq!(run.failures.count(), 0);
            let output = run.data.materialize_row(0).to_value();
            assert_eq!(output["other63"], 77);
            if opaque {
                assert_eq!(output["acct"], value);
                assert!(!log
                    .iter()
                    .any(|e| matches!(e, Domain("register choice rows", _))));
                assert_eq!(
                    log.iter()
                        .filter(|e| matches!(e, Domain("assignment fallback fields", 1)))
                        .count(),
                    49
                );
            } else {
                assert_eq!(log.iter().filter(|e| matches!(e, Bind(..))).count(), 1);
                assert_eq!(log.iter().filter(|e| matches!(e, Publish(49))).count(), 1);
                assert_eq!(
                    log.iter()
                        .filter(|e| matches!(e, Domain("register choice rows", 1)))
                        .count(),
                    if trace { 48 } else { 0 }
                );
                assert_eq!(log.contains(&Domain("fused choice sites", 48)), !trace);
                assert_eq!(output["acct"].as_object().unwrap().len(), 49);
                let expected = if value > 0 {
                    json!(value + 48)
                } else {
                    Value::Null
                };
                assert_eq!(output["acct"]["b48"], expected);
                if trace {
                    assert_eq!(run.events[0].len(), 49);
                    let last = &run.events[0][48].facts[0];
                    assert_eq!(last.writes[0].1.to_value(), expected);
                    if enhanced {
                        assert_eq!(last.operands[0].1.to_value(), expected);
                    }
                }
            }
        }
    }
}

#[test]
fn empty_member_sources_visit_only_live_owners_without_running_lane() {
    use inspect::ColumnEvent::Domain;
    let choose = member_match(0, "item.x", &[("10 / item.n > 0", "1"), ("", "0")]);
    let mut next = member_writer("item.x + 2", "item.next");
    next.observation = Observation::Project(Site(1), Arc::default());
    let program = Program::link(vec![body(vec![choose, next])]);
    for (trace, enhanced) in [(false, false), (true, true)] {
        for (first, second, visits) in [
            (json!([]), json!([]), vec![2, 2]),
            (json!([{"n":0}]), json!([]), vec![1]),
            (json!([{"n":0}]), json!([{"n":0}]), vec![]),
        ] {
            let lists = [Variable::from(first), Variable::from(second)];
            let columns = Columns::new(2).column("cart.items", Column::new(Values::Any(&lists)));
            inspect::record_columns();
            let run = program.run_sync(
                Id::ROOT,
                Data::input(&columns),
                &EvaluationContext::default(),
                Options {
                    trace,
                    enhanced,
                    ..Default::default()
                },
            );
            let log = inspect::columns();
            let actual: Vec<_> = log
                .iter()
                .filter_map(|event| match event {
                    Domain("empty member source", n) => Some(*n),
                    _ => None,
                })
                .collect();
            assert_eq!(actual, visits, "{log:?}");
            assert_eq!(run.laned, usize::from(visits.len() != 2));
            for row in 0..2 {
                let empty = lists[row].to_value() == json!([]);
                assert_eq!(run.failures[row].is_none(), empty);
                if empty {
                    assert_eq!(
                        run.data.materialize_row(row).to_value()["cart"]["items"],
                        json!([])
                    );
                    if trace {
                        assert_eq!(run.events[row].len(), 2);
                        assert!(run.events[row].iter().all(|e| e.facts.is_empty()));
                    }
                }
            }
        }
    }
}

#[test]
fn a_single_sparse_date_operand_keeps_selected_coordinates_and_private_spelling() {
    use crate::compiled::leaf::{Dated, Dating, Leaf};
    use inspect::ColumnEvent::*;
    use std::cell::Cell;

    struct Date(Rc<Cell<usize>>);
    impl Dating for Date {
        fn convert(&self, value: &Variable) -> Option<Variable> {
            self.0.set(self.0.get() + 1);
            let Variable::String(text) = value else {
                return None;
            };
            zen_expression::DateValue::from_text(text)
        }
        fn within(&self, _: &str) -> Option<Rc<dyn Dating>> {
            None
        }
    }

    let xs: Vec<i64> = (0..1024).collect();
    let width = xs.len();
    let row = 1009;
    let original = "2025-03-22T13:15:00+02:00";
    let mut days = vec![zen_expression::DateValue::from_text("2024-04-17").unwrap(); width];
    days[row] = zen_expression::DateValue::from_text(original).unwrap();
    let days: Rc<[Variable]> = days.into();
    let fields = [("on", Column::new(Values::Any(&days)))];
    let mut texts = vec!["2024-04-17"; width];
    texts[row] = original;
    let direct = masked_pair("x == 1009", replacing_graph("on", "answer", 10), "x + 1");
    let nested = masked_pair(
        "x == 1009",
        replacing_graph("bag.on", "answer", 10),
        "x + 1",
    );
    for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
        let visits = Rc::new(Cell::new(0));
        for (name, leaf, lazy) in [
            ("on", Leaf::Any(days.clone()), false),
            (
                "on",
                Leaf::input(Column::new(Values::Any(&days)), width),
                false,
            ),
            (
                "bag",
                Leaf::input(
                    Column::new(Values::Struct {
                        fields: &fields,
                        len: width,
                    }),
                    width,
                ),
                false,
            ),
            (
                "on",
                Dated::leaf(
                    Leaf::input(Column::new(Values::Strs(&texts)), width),
                    width,
                    Rc::new(Date(visits.clone())),
                ),
                true,
            ),
        ] {
            let program = if name == "bag" { &nested } else { &direct };
            let input = Data::from_fields(
                width,
                vec![
                    (
                        "x".into(),
                        Leaf::input(Column::new(Values::I64(&xs)), width),
                    ),
                    (name.into(), leaf),
                ],
            );
            inspect::record_columns();
            let actual = program.run_sync(
                Id::ROOT,
                input,
                &EvaluationContext::default(),
                Options {
                    trace,
                    enhanced,
                    ..Default::default()
                },
            );
            let log = inspect::columns();
            assert!(!actual.failures.any(), "{name} {log:?}");
            assert!(log.contains(&Domain("masked child", 1)), "{log:?}");
            assert_eq!(visits.get(), usize::from(lazy), "{log:?}");
            if name == "bag" {
                assert!(log.contains(&Domain("register member rows", 1)), "{log:?}");
            } else {
                assert!(
                    log.contains(&Domain("child argument rows bypassed", width - 1)),
                    "{log:?}"
                );
            }
            assert!(log.contains(&Domain("child date conversion", 1)), "{log:?}");
            assert!(
                !log.iter().any(|e| matches!(e,
                    Domain("date source cells inspected" | "register member rows" |
                        "child date rows inspected" | "child date conversion", n) if *n > 1
                )),
                "{log:?}"
            );
            let result = actual.data.materialize_field("answer");
            assert!(matches!(result.materialize(row), Variable::String(_)));
            assert_eq!(result.materialize(row).to_value(), original);
            assert_eq!(result.materialize(row - 1).to_value(), row);
            assert_eq!(result.materialize(width - 1).to_value(), width);
            assert!(zen_expression::DateValue::is(&days[row]));
            let scratch = log
                .iter()
                .filter_map(|e| match e {
                    Trace("trace child event slots" | "trace child result rows", n) => Some(*n),
                    _ => None,
                })
                .collect::<Vec<_>>();
            if trace {
                assert_eq!(scratch, [1, 1], "{log:?}");
                assert!(log.contains(&Domain("trace graph argument rows", width)));
                let call = &actual.events[row][1];
                assert_eq!(call.site, Site(2));
                assert_eq!(call.input.to_value()["x"], row);
                assert_eq!(call.output.to_value(), json!({"answer":original}));
                let child = &call.facts[0].children;
                let entry = child[0].input.to_value();
                let selected = if name == "bag" { &entry["bag"] } else { &entry };
                assert_eq!(selected["on"], original);
                assert_eq!(child[1].output.to_value(), json!({"answer":original}));
                assert_eq!(actual.events[row - 1][1].site, Site(3));
            } else {
                assert!(scratch.is_empty());
            }
        }
    }
}

fn wrapped_call(src: usize, dst: usize, path: &str, wrapper: &str) -> Step {
    let mut s = Step::new(Slot(src), Slot(dst), Op::Call(Id(1)));
    s.action.select = Some(Selector::Path(LaneProgram::standard(path).unwrap().into()));
    s.action.publish.path = Some(wrapper.into());
    s.observation = Observation::Transition(Site(dst));
    s
}

#[test]
fn wrapped_graph_patches_lend_flat_records_to_the_same_register_child() {
    use inspect::ColumnEvent::Domain;
    let calls = [("p", "rp"), ("q", "rq")];
    let steps = calls.iter().enumerate().map(|(i, &(key, output))| {
        let mut call = wrapped_call(i, i + 1, key, output);
        call.action.publish.mode = Write::Patch;
        call
    });
    let fields = [
        ("c", "contains(t, 'b')"),
        ("l", "len(t)"),
        ("s", "startsWith(t, 'a')"),
        ("u", "upper(t)"),
        ("x", "t + '!'"),
    ];
    let mut child = Step::compute(
        Slot(1),
        Slot(2),
        LaneProgram::compile_many(&fields, true).unwrap(),
        fields.iter().map(|&(key, _)| key.into()).collect(),
    );
    child.action.publish.mode = Write::Patch;
    let program = Program::link(vec![body(steps.collect()), single_graph(child, 10)]);
    let lists = [Variable::from(json!([{"t":"a"}])), json!([]).into()];
    let p = Column::new(Values::Utf8 {
        offsets: &[0, 1, 3],
        data: b"abc",
    });
    let q = Column::new(Values::Strs(&["bb", "ax"]));
    let keep = Column::new(Values::I64(&[7, 9]));
    for trace in [false, true] {
        for reverse in [false, true] {
            let input = Columns::new(2)
                .column("lp", Column::new(Values::Any(&lists)))
                .column("lq", Column::new(Values::Any(&lists)))
                .column("q.t", q);
            let input = if reverse {
                input.column("p.keep", keep).column("p.t", p)
            } else {
                input.column("p.t", p).column("p.keep", keep)
            };
            inspect::record_columns();
            let result = program.run_sync(
                Id::ROOT,
                Data::input(&input),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
            );
            let log = inspect::columns();
            assert!(!result.failures.any(), "{log:?}");
            for name in ["call record borrowed", "register child"] {
                assert_eq!(
                    log.iter().filter(|e| **e == Domain(name, 2)).count(),
                    2,
                    "{log:?}"
                );
            }
            if !trace {
                assert!(
                    !log.iter().any(|e| matches!(
                        e,
                        Domain(
                            "whole value merge"
                                | "record aggregate"
                                | "record row materialized"
                                | "decoded member rows"
                                | "register child shape rejected",
                            _
                        )
                    )),
                    "{log:?}"
                );
            }
            for row in 0..2 {
                let value = result.data.materialize_row(row);
                let result_row = value.to_value();
                let keys = value.dot("rp").unwrap().as_object().unwrap();
                let first = if reverse {
                    ["keep", "t"]
                } else {
                    ["t", "keep"]
                };
                assert!(keys.borrow().keys().take(2).map(|k| k.as_str()).eq(first));
                assert_eq!(result_row["rp"]["keep"], [7, 9][row]);
                assert_eq!(result_row["lp"], lists[row].to_value());
                for (index, (key, output)) in calls.into_iter().enumerate() {
                    let text = [["a", "bc"], ["bb", "ax"]][index][row];
                    let returned = &result_row[output];
                    assert_eq!(result_row[key]["t"], text);
                    assert_eq!(returned["t"], text);
                    assert_eq!(returned["c"], text.contains('b'));
                    assert_eq!(returned["l"], text.len());
                    assert_eq!(returned["s"], text.starts_with('a'));
                    assert_eq!(returned["u"], text.to_uppercase());
                    assert_eq!(returned["x"], format!("{text}!"));
                    if trace {
                        let child = &result.events[row][index].facts[0].children;
                        assert_eq!(child.len(), 3);
                        assert_eq!(child[0].input.to_value(), result_row[key]);
                        assert_eq!(child[2].output.to_value(), *returned);
                    }
                }
            }
        }
    }
}

#[test]
fn a_record_fork_rechecks_unread_siblings_and_preserves_real_aliases() {
    use inspect::ColumnEvent::Domain;
    let mut call = wrapped_call(0, 1, "p", "rp");
    call.action.publish.mode = Write::Patch;
    let mut child = compute(Slot(1), Slot(2), "n + 1", "v");
    child.action.publish.mode = Write::Patch;
    let program = Program::link(vec![body(vec![call]), single_graph(child, 10)]);
    for live in [false, true, false] {
        let hidden = [Variable::from(json!({"a":1}))];
        let number = Column::new(Values::I64(&[4]));
        let keep = if live {
            Column::new(Values::Any(&hidden))
        } else {
            number
        };
        let input = Columns::new(1).column("p.n", number).column("p.keep", keep);
        inspect::record_columns();
        let mut result = program.run_sync(
            Id::ROOT,
            Data::input(&input),
            &EvaluationContext::default(),
            Options::default(),
        );
        result.data.isolate_output(&[]);
        let log = inspect::columns();
        assert!(!result.failures.any(), "{log:?}");
        assert_eq!(
            log.contains(&Domain("call record rejected", 1)),
            live,
            "{log:?}"
        );
        assert_eq!(
            log.contains(&Domain("call record borrowed", 1)),
            !live,
            "{log:?}"
        );
        assert_eq!(
            log.contains(&Domain("register child shape rejected", 1)),
            live,
            "{log:?}"
        );
        let value = result.data.materialize_row(0);
        assert_eq!(value.to_value()["rp"]["v"], 5);
        if live {
            value
                .dot("rp.keep")
                .unwrap()
                .dot_insert("a", json!(8).into());
            assert_eq!(value.to_value()["p"]["keep"]["a"], 8);
            assert_eq!(hidden[0].to_value(), json!({"a":1}));
        }
    }
}

#[test]
fn an_equal_patch_without_a_graph_ending_can_return_the_selected_receiver() {
    use inspect::ColumnEvent::Domain;
    let mut call = wrapped_call(0, 1, "p", "rp");
    call.action.publish.mode = Write::Patch;
    let mut child = compute(Slot(0), Slot(1), "n", "n");
    child.action.publish.mode = Write::Patch;
    let program = Program::link(vec![body(vec![call]), body(vec![child])]);
    let input = Columns::new(1).column("p.n", Column::new(Values::I64(&[4])));
    inspect::record_columns();
    let mut result = program.run_sync(
        Id::ROOT,
        Data::input(&input),
        &EvaluationContext::default(),
        Options::default(),
    );
    result.data.isolate_output(&[]);
    let log = inspect::columns();
    assert!(!result.failures.any(), "{log:?}");
    assert!(!log.contains(&Domain("call record borrowed", 1)));
    let row = result.data.materialize_row(0);
    row.dot("rp").unwrap().dot_insert("n", json!(8).into());
    assert_eq!(row.to_value(), json!({"p":{"n":8},"rp":{"n":8}}));
}

#[test]
fn native_projected_calls_bind_live_members_and_keep_the_full_entry_view() {
    use crate::compiled::controls::Controls;
    use inspect::ColumnEvent::Domain;
    let program = Program::link(vec![
        body(vec![
            wrapped_call(0, 1, "cart.first", "stage.item"),
            wrapped_call(1, 2, "stage.item", "wrapped.result"),
        ]),
        replacing_graph("(x ?? 12) + 1", "x", 10),
    ]);
    let cold: Vec<_> = (0..64).map(|i| format!("other{i}")).collect();
    let sibling = Column::new(Values::I64(&[90, 91, 92, 93]));
    for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
        for (round, (values, masked, reverse)) in [
            ([1, 2, 3, 4], false, false),
            ([4, 5, 6, 7], true, true),
            ([8, 9, 10, 11], true, false),
            ([11, 10, 9, 8], false, false),
        ]
        .into_iter()
        .enumerate()
        {
            let mut members: Vec<_> = cold.iter().map(|k| (k.as_str(), sibling)).collect();
            members.push((
                "x",
                Column::with_validity(Values::I64(&values), &[0b0111], 0),
            ));
            if reverse {
                members.reverse();
            }
            let record = Values::Struct {
                fields: &members,
                len: 4,
            };
            let inner = if masked {
                Column::with_validity(record, &[0b1101], 0)
            } else {
                Column::new(record)
            };
            let parent = [("first", inner), ("extra", sibling)];
            let cart = Values::Struct {
                fields: &parent,
                len: 4,
            };
            let input = Columns::new(4).column(
                "cart",
                if masked {
                    Column::with_validity(cart, &[0b1011], 0)
                } else {
                    Column::new(cart)
                },
            );
            let run = || {
                program.run_sync(
                    Id::ROOT,
                    Data::input(&input),
                    &EvaluationContext::default(),
                    Options {
                        trace,
                        enhanced,
                        ..Default::default()
                    },
                )
            };
            inspect::record_columns();
            layout::record();
            let result = run();
            let log = inspect::columns();
            let positions = layout::counts();
            assert!(!result.failures.any(), "{log:?}");
            assert_eq!(
                log.iter()
                    .filter(|e| **e == Domain("inline child", 4))
                    .count(),
                2,
                "{log:?}"
            );
            assert!(
                log.contains(&Domain("native selector fields", 1)),
                "{log:?}"
            );
            assert!(
                !log.iter().any(|e| matches!(
                    e,
                    Domain(
                        "inline selector rejected"
                            | "native object materialized"
                            | "register member rows",
                        _
                    )
                )),
                "{log:?}"
            );
            // Same receiver labels, new buffers and masks. The selector
            // binds ordinals just once for each of the two field orders.
            assert_eq!(
                positions.contains(&("item projection fields scanned", 65)),
                !trace && round < 2,
                "{positions:?}"
            );
            let reference = Controls {
                separate_blocks: true,
                ..Default::default()
            }
            .run(run);
            assert!(!reference.failures.any());
            for (row, x) in values.into_iter().enumerate() {
                let expected = if row == 3 || masked && row > 0 {
                    14
                } else {
                    x + 2
                };
                let actual = result.data.materialize_row(row).to_value();
                assert_eq!(actual, json!({"wrapped":{"result":{"x":expected}}}));
                assert_eq!(actual, reference.data.materialize_row(row).to_value());
                if trace {
                    let calls = &result.events[row];
                    assert_eq!(calls.len(), 2);
                    assert_eq!(calls[0].input.to_value(), input.row(row).to_value());
                    for (call, original) in calls.iter().zip(&reference.events[row]) {
                        let children = &call.facts[0].children;
                        let prior = &original.facts[0].children;
                        assert_eq!(children.len(), 3);
                        assert_eq!(children.len(), prior.len());
                        for (event, want) in children.iter().zip(prior.iter()) {
                            assert_eq!(event.site, want.site);
                            assert_eq!(event.input.to_value(), want.input.to_value());
                            assert_eq!(event.output.to_value(), want.output.to_value());
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn native_selector_validity_is_relative_to_the_active_arm() {
    use inspect::ColumnEvent::Domain;
    let mut call = masked_call(vec![route(Slot(1), 0)], 2, 1);
    call.action.select = Some(Selector::Path(
        LaneProgram::standard("cart.first").unwrap().into(),
    ));
    let mut other = compute(Slot(1), Slot(3), "0", "answer");
    other.action.src = Source::Join(vec![route(Slot(1), 1)]);
    let program = Program::link(vec![
        body(vec![
            split(Slot(0), Slot(1), true, &["flag > 0", ""]),
            call,
            other,
            joined(vec![Slot(2).into(), Slot(3).into()], Slot(4)),
        ]),
        replacing_graph("x ?? 10", "answer", 10),
    ]);
    let text = "2025-03-22T13:15:00+02:00";
    let dates = vec![zen_expression::DateValue::from_text(text).unwrap(); 4];
    let fields = [("x", Column::new(Values::Any(&dates)))];
    let nested = [(
        "first",
        Column::new(Values::Struct {
            fields: &fields,
            len: 4,
        }),
    )];
    let cart = Column::with_validity(
        Values::Struct {
            fields: &nested,
            len: 4,
        },
        &[0b1010],
        0,
    );
    for flags in [[0, 1, 0, 1], [1, 0, 0, 1]] {
        let columns = Columns::new(4)
            .column("flag", Column::new(Values::I64(&flags)))
            .column("cart", cart);
        inspect::record_columns();
        let result = program.run_sync(
            Id::ROOT,
            Data::input(&columns),
            &EvaluationContext::default(),
            Options {
                trace: true,
                enhanced: true,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(!result.failures.any(), "{log:?}");
        assert!(log.contains(&Domain("inline child", 2)), "{log:?}");
        assert!(
            !log.iter().any(|event| matches!(
                event,
                Domain(
                    "fork field candidates" | "native object materialized" | "receiver cells owned",
                    _
                )
            )),
            "{log:?}"
        );
        for (i, flag) in flags.into_iter().enumerate() {
            let value = if flag == 0 {
                json!(0)
            } else if i == 0 {
                json!(10)
            } else {
                json!(text)
            };
            assert_eq!(
                result.data.materialize_row(i).to_value(),
                json!({"answer":value})
            );
            let event = result.events[i].iter().find(|e| e.site == Site(2));
            assert_eq!(event.is_some(), flag != 0);
            if let Some(event) = event {
                let children = &event.facts[0].children;
                let selected = if i == 0 {
                    Value::Null
                } else {
                    json!({"x":text})
                };
                assert_eq!(children[0].input.to_value(), selected);
                assert_eq!(
                    children[1].input.to_value(),
                    if i == 0 { json!({}) } else { selected }
                );
            }
            assert!(zen_expression::DateValue::is(&dates[i]));
        }
    }
}

#[test]
fn native_selector_reuses_structural_receivers_and_rejects_ambiguous_inputs() {
    use crate::compiled::leaf::Leaf;
    use zen_types::path::DotPath;
    let value = Column::new(Values::I64(&[2, 3]));
    let fields = [("v", value)];
    let nested = Column::new(Values::Struct {
        fields: &fields,
        len: 2,
    });
    let members = [
        ("a", value),
        ("b", value),
        ("", value),
        ("x.y", nested),
        ("x", value),
    ];
    let source = Leaf::input(
        Column::new(Values::Struct {
            fields: &members,
            len: 2,
        }),
        2,
    );
    let name = DotPath::escape("x.y");
    let old = Data::materialize_member(&source, &name);
    let mut projection = bindings::Projection::default();
    projection.add(&name);
    let argument = Data::native_argument(&source, "", &projection, None).unwrap();
    assert_eq!(argument.fields.len(), 1);
    assert!(old.same(&argument.materialize_field(&name)));
    let reordered = source.pick(&Rc::from([1, 0, 1]));
    let sparse = Leaf::masked(reordered, &Rc::from([0b011]));
    let at = Rc::from([2, 0, 1, 0]);
    let selected = Data::native_argument(&sparse, "", &projection, Some(&at)).unwrap();
    assert_eq!(selected.materialize_row(0).to_value(), Value::Null);
    assert_eq!(
        selected.materialize_row(1).to_value(),
        json!({"x.y":{"v":3}})
    );
    assert_eq!(
        selected.materialize_row(2).to_value(),
        json!({"x.y":{"v":2}})
    );

    let later = Column::with_validity(Values::I64(&[9, 8]), &[1], 0);
    let repeated = [("x", value), ("x", later)];
    let ambiguous = Column::new(Values::Struct {
        fields: &repeated,
        len: 2,
    });
    let mixed = [Variable::from(json!({"x":4})), Variable::Null];
    let program = Program::link(vec![
        body(vec![wrapped_call(0, 1, "cart.first", "out")]),
        replacing_graph("x ?? 10", "answer", 10),
    ]);
    for (receiver, expected) in [
        (ambiguous, [9, 3]),
        (Column::new(Values::Any(&mixed)), [4, 10]),
        (value, [10, 10]),
    ] {
        let parent = [("first", receiver)];
        let cart = Column::new(Values::Struct {
            fields: &parent,
            len: 2,
        });
        let source = Leaf::input(cart, 2);
        assert!(Data::native_argument(&source, "first", &projection, None).is_none());
        let columns = Columns::new(2).column("cart", cart);
        inspect::record_columns();
        let result = program.run_sync(
            Id::ROOT,
            Data::input(&columns),
            &EvaluationContext::default(),
            Options::default(),
        );
        let log = inspect::columns();
        assert!(!result.failures.any(), "{log:?}");
        assert!(
            log.contains(&inspect::ColumnEvent::Domain("inline selector rejected", 1)),
            "{log:?}"
        );
        for (row, answer) in expected.into_iter().enumerate() {
            assert_eq!(
                result.data.materialize_row(row).to_value(),
                json!({"out":{"answer":answer}})
            );
        }
    }
}

#[test]
fn adjacent_wrappers_cancel_only_on_the_exact_path_and_keep_logical_events() {
    use crate::compiled::controls::Controls;
    use inspect::ColumnEvent::*;
    let chain = |selector: &str| {
        Program::link(vec![
            body(vec![
                wrapped_call(0, 1, "payload", "box.inner"),
                wrapped_call(1, 2, selector, "out"),
            ]),
            replacing_graph("x == 1 ? null : (x ?? 9) + 1", "x", 10),
        ])
    };
    let matched = chain("box.inner");
    let other = chain("box.missing");
    let payloads = [
        Variable::from(json!({"x":1})),
        Variable::from(json!({"x":3})),
    ];
    let regular = Columns::new(2)
        .column("payload.x", Column::new(Values::I64(&[1, 3])))
        .column("payload.cold", Column::new(Values::I64(&[7, 9])))
        .column("outside", Column::new(Values::I64(&[11, 13])));
    let opaque = Columns::new(2).column("payload", Column::new(Values::Any(&payloads)));
    let missing = Columns::new(2).column("outside", Column::new(Values::I64(&[11, 13])));
    for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
        for (program, columns, composed) in [
            (&matched, &regular, true),
            (&matched, &opaque, false),
            (&other, &regular, false),
            (&matched, &missing, false),
            (&matched, &regular, true),
        ] {
            let evaluate = || {
                program.run_sync(
                    Id::ROOT,
                    Data::input(columns),
                    &EvaluationContext::default(),
                    Options {
                        trace,
                        enhanced,
                        ..Default::default()
                    },
                )
            };
            inspect::record_columns();
            let actual = evaluate();
            let log = inspect::columns();
            let reference = Controls {
                separate_blocks: true,
                ..Default::default()
            }
            .run(evaluate);
            assert!(
                !actual.failures.any() && !reference.failures.any(),
                "{log:?}"
            );
            if composed {
                assert_eq!(
                    log.iter()
                        .filter(|e| **e == Domain("inline child", 2))
                        .count(),
                    2
                );
                assert_eq!(log.iter().filter(|e| matches!(e, Publish(_))).count(), 1);
                assert_eq!(
                    actual.data.materialize_row(0).to_value(),
                    json!({"out":{"x":10}})
                );
                assert_eq!(
                    actual.data.materialize_row(1).to_value(),
                    json!({"out":{"x":5}})
                );
                if trace {
                    let calls = &actual.events[0];
                    assert_eq!(calls.len(), 2);
                    assert_eq!(calls[0].input.to_value(), regular.row(0).to_value());
                    assert_eq!(
                        calls[0].facts[0].children[0].input.to_value(),
                        json!({"x":1,"cold":7})
                    );
                    assert_eq!(
                        calls[0].facts[0].children[2].output.to_value(),
                        json!({"x":null})
                    );
                    assert_eq!(calls[0].output.to_value(), json!({"box":{"inner":{}}}));
                    assert_eq!(calls[1].input.to_value(), calls[0].output.to_value());
                    assert_eq!(calls[1].facts[0].children[0].input.to_value(), json!({}));
                }
            } else {
                assert!(
                    log.contains(&Domain("inline selector rejected", 1)),
                    "{log:?}"
                );
            }
            for row in 0..2 {
                assert_eq!(
                    actual.data.materialize_row(row).to_value(),
                    reference.data.materialize_row(row).to_value(),
                    "{log:?}"
                );
                if trace {
                    assert_eq!(actual.events[row].len(), reference.events[row].len());
                    for (a, b) in actual.events[row].iter().zip(&reference.events[row]) {
                        assert_eq!(a.site, b.site);
                        assert_eq!(a.input.to_value(), b.input.to_value());
                        assert_eq!(a.output.to_value(), b.output.to_value());
                    }
                }
            }
        }
    }
}

#[test]
fn direct_returns_filter_top_level_nulls_once_and_keep_split_ranks() {
    use crate::compiled::leaf::Leaf;
    use inspect::ColumnEvent::Domain;
    let delegate = |id, site| single_graph(Step::new(Slot(1), Slot(2), Op::Call(Id(id))), site);
    let pass = single_graph(Step::new(Slot(1), Slot(2), Op::Copy), 20);
    let program = Program::link(vec![delegate(1, 0), delegate(2, 10), pass]);
    let shared = Leaf::Any((0..4).map(|_| Variable::empty_object()).collect());
    let values = [json!(null), json!(6), json!(7), json!(null)];
    let mut data = Data::from_fields(
        4,
        vec![
            (
                "x".into(),
                Leaf::Any(values.into_iter().map(Variable::from).collect()),
            ),
            ("a".into(), shared.clone()),
            ("nested.x".into(), Leaf::nulls(4)),
            ("b".into(), shared),
        ],
    );
    data.order = Some(vec![
        ("x".into(), Rc::from([0b0011])),
        ("a".into(), Rc::from([0b1111])),
        ("nested.x".into(), Rc::from([0b1111])),
        ("x".into(), Rc::from([0b1100])),
        ("b".into(), Rc::from([0b1111])),
    ]);
    for trace in [false, true] {
        inspect::record_columns();
        let actual = program.run_sync(
            Id::ROOT,
            data.clone(),
            &EvaluationContext::default(),
            Options {
                trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        let calls = |name: &'static str| log.iter().filter(|e| **e == Domain(name, 4)).count();
        assert_eq!(calls("ended record forwarded"), 2, "{log:?}");
        assert_eq!(calls("field merge masks"), 1, "{log:?}");
        assert!(!actual.failures.any());
        for row in 0..4 {
            let value = actual.data.materialize_row(row);
            let names: &[&str] = match row {
                1 => &["x", "a", "nested", "b"],
                2 => &["a", "nested", "x", "b"],
                _ => &["a", "nested", "b"],
            };
            let object = value.as_object().unwrap();
            let actual_names = object.borrow();
            assert!(actual_names
                .keys()
                .map(|k| k.as_str())
                .eq(names.iter().copied()));
            assert_eq!(value.to_value()["nested"], json!({"x":null}));
            assert!(Rc::ptr_eq(
                &value.dot("a").unwrap().as_object().unwrap(),
                &value.dot("b").unwrap().as_object().unwrap(),
            ));
            if trace {
                let outer = &actual.events[row];
                let middle = &outer[1].facts[0].children;
                let child = &middle[1].facts[0].children;
                assert_eq!(
                    child[2].output.to_value(),
                    data.materialize_row(row).to_value()
                );
                assert_eq!(middle[2].output.to_value(), value.to_value());
                assert_eq!(outer[2].output.to_value(), value.to_value());
            }
        }
    }
}

#[test]
fn projected_ending_retains_only_the_selected_rows_and_their_order() {
    use inspect::ColumnEvent::Domain;
    let outer = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    let read = compute(Slot(1), Slot(2), "score ?? 9", "answer");
    let mut relay = single_graph(Step::new(Slot(1), Slot(2), Op::Call(Id(2))), 20);
    relay.steps[0] = split(Slot(0), Slot(1), true, &["x >= 0", ""]);
    relay.steps[1].action.src = Source::Join(vec![route(Slot(1), 0)]);
    let program = Program::link(vec![body(vec![outer, read]), relay, wide_call_result()]);
    let input = Columns::new(4).column("x", Column::new(Values::I64(&[2, -1, 0, 4])));
    for trace in [false, true] {
        inspect::record_columns();
        let actual = program.run_sync(
            Id::ROOT,
            Data::input(&input),
            &EvaluationContext::default(),
            Options {
                trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(
            log.contains(&Domain("ended record forwarded", 4)),
            "{log:?}"
        );
        assert!(!actual.failures.any());
        for (row, answer) in [2, 9, 9, 4].into_iter().enumerate() {
            assert_eq!(
                actual.data.materialize_row(row).to_value(),
                json!({"answer":answer})
            );
        }
    }
}

#[test]
fn ending_forwarding_requires_an_ended_record_and_a_replacing_call() {
    use inspect::ColumnEvent::Domain;
    let call = || Step::new(Slot(1), Slot(2), Op::Call(Id(1)));
    let pass = || single_graph(Step::new(Slot(1), Slot(2), Op::Copy), 10);
    let mut patch = call();
    patch.action.publish.mode = Write::Patch;
    for (outer, child, input, expected) in [
        // Without a child sink the first deletion belongs to the parent.
        (
            call(),
            body(vec![compute(Slot(0), Slot(1), "null", "x")]),
            json!({}),
            json!({}),
        ),
        // A patch can preserve an unrelated explicit null from its parent.
        (patch, pass(), json!({"x":null,"v":2}), json!({"v":2})),
        (call(), pass(), json!([null, 2]), json!([null, 2])),
        (call(), pass(), json!(4), json!({})),
    ] {
        let program = Program::link(vec![single_graph(outer, 0), child]);
        for trace in [false, true] {
            inspect::record_columns();
            let actual = run(&program, vec![input.clone()], trace);
            let log = inspect::columns();
            assert!(!actual.failures.any());
            assert_eq!(actual.data.materialize_row(0).to_value(), expected);
            assert!(
                !log.contains(&Domain("ended record forwarded", 1)),
                "{log:?}"
            );
        }
    }
}

#[test]
fn observed_repeated_ending_is_deleted_before_the_parent_terminal() {
    use inspect::ColumnEvent::*;
    let mut ending = Step::new(Slot(3), Slot(4), Op::Copy);
    ending.action.src = Source::Ending(vec![Slot(3).into()]);
    let mut terminal = joined(vec![Slot(2).into()], Slot(3));
    terminal.action.terminal = true;
    terminal.observation = Observation::Transition(Site(3));
    let program = Program::link(vec![
        body(vec![
            masked_call(vec![Slot(0).into()], 1, 1),
            masked_call(vec![Slot(1).into()], 2, 1),
            terminal,
            ending,
        ]),
        replacing_graph("x == 1 ? null : (x ?? 0) + 1", "x", 10),
    ]);
    let input = Columns::new(3).column("x", Column::new(Values::I64(&[0, 1, 2])));
    for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
        inspect::record_columns();
        let actual = program.run_sync(
            Id::ROOT,
            Data::input(&input),
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("inline child", 3))
                .count(),
            2
        );
        assert_eq!(log.iter().filter(|e| matches!(e, Publish(_))).count(), 1);
        assert!(!log.contains(&Domain("ended record forwarded", 3)));
        assert!(!actual.failures.any());
        for (row, value) in [json!({}), json!({"x":1}), json!({"x":4})]
            .into_iter()
            .enumerate()
        {
            assert_eq!(actual.data.materialize_row(row).to_value(), value);
            if trace {
                let events = &actual.events[row];
                assert_eq!(
                    events.iter().map(|e| e.site).collect::<Vec<_>>(),
                    [Site(1), Site(2), Site(3)]
                );
                assert_eq!(events[1].input.to_value(), events[0].output.to_value());
                assert_eq!(events[1].output.to_value(), value);
                assert_eq!(events[2].input.to_value(), value);
                assert_eq!(events[2].output.to_value(), value);
            }
        }
        if trace {
            let last = &actual.events[0][1].facts[0].children;
            assert_eq!(last[2].output.to_value(), json!({"x":null}));
            let first = &actual.events[1][0].facts[0].children;
            assert_eq!(first[2].output.to_value(), json!({"x":null}));
            let second = &actual.events[1][1].facts[0].children;
            assert_eq!(second[0].input.to_value(), json!({}));
            assert_eq!(trace_units(&log, "trace event"), 27);
            assert_eq!(trace_units(&log, "trace event slots"), 9);
            assert_eq!(trace_units(&log, "trace event owners"), 2);
            assert_eq!(trace_units(&log, "trace event allocations"), 3);
            assert_eq!(trace_units(&log, "trace event growth"), 0);
            assert_eq!(trace_units(&log, "trace fact allocations"), 0);
            assert_eq!(trace_units(&log, "trace index allocations"), 0);
        }
    }
}

#[test]
fn enhanced_replacing_probes_read_only_post_publication_versions() {
    use inspect::ColumnEvent::*;
    let mut call = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    call.action.select = Some(Selector::Path(
        LaneProgram::standard("payload").unwrap().into(),
    ));
    call.action.publish.path = Some("box".into());
    call.observation = Observation::Project(
        Site(5),
        vec!["box.audit".into(), "box.hidden".into(), "box.score".into()].into(),
    );
    let mut child = replacing_graph("x", "score", 10);
    let mut values = Step::compute(
        Slot(1),
        Slot(2),
        LaneProgram::compile_many(&[("score", "x == 0 ? null : x"), ("audit", "7")], true).unwrap(),
        vec!["score".into(), "audit".into()],
    );
    values.action.src = Source::Join(vec![Slot(1).into()]);
    values.observation = Observation::Project(
        Site(11),
        vec!["audit".into(), "hidden".into(), "score".into()].into(),
    );
    child.steps[1] = values;
    let program = Program::link(vec![
        body(vec![
            call,
            compute(Slot(1), Slot(2), "box.score ?? 99", "result"),
        ]),
        child,
    ]);
    let input = Columns::new(2)
        .column("payload.audit", Column::new(Values::I64(&[88, 89])))
        .column("payload.hidden", Column::new(Values::I64(&[77, 78])))
        .column("payload.x", Column::new(Values::I64(&[0, 2])));
    for (trace, enhanced) in [(false, false), (true, false), (true, true), (false, true)] {
        inspect::record_columns();
        let actual = program.run_sync(
            Id::ROOT,
            Data::input(&input),
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(
            log.contains(&Domain("inline projected child", 2)),
            "{log:?}"
        );
        assert_eq!(argument_fields(&log), [(2, vec!["x"])]);
        assert!(!actual.failures.any());
        assert_eq!(
            actual.data.materialize_row(0).to_value(),
            json!({"result":99})
        );
        assert_eq!(
            actual.data.materialize_row(1).to_value(),
            json!({"result":2})
        );
        if !trace {
            continue;
        }
        for row in 0..2 {
            let outer = &actual.events[row][0].facts[0];
            let child = &outer.children;
            assert_eq!(child[0].input.to_value()["hidden"], 77 + row);
            let inner = &child[1].facts[0].operands;
            if enhanced {
                assert_eq!(inner.len(), 2);
                assert_eq!(inner[0].0.as_ref(), "audit");
                assert_eq!(inner[0].1.to_value(), 7);
                assert_eq!(inner[1].0.as_ref(), "score");
                assert_eq!(
                    inner[1].1.to_value(),
                    if row == 0 { Value::Null } else { json!(2) }
                );
                assert_eq!(outer.operands.len(), row + 1);
                assert_eq!(outer.operands[0].0.as_ref(), "box.audit");
                assert_eq!(outer.operands[0].1.to_value(), 7);
                if row != 0 {
                    assert_eq!(outer.operands[1].0.as_ref(), "box.score");
                    assert_eq!(outer.operands[1].1.to_value(), 2);
                }
            } else {
                assert!(outer.operands.is_empty() && inner.is_empty());
            }
        }
    }
}

#[tokio::test]
async fn replacing_calls_keep_normalized_versions_across_raw_and_public_entries() {
    use crate::compiled::shred::Normalizer;
    use inspect::ColumnEvent::*;
    let mut leaf = replacing_graph("x", "x", 10);
    leaf.steps[1].action.op = Op::Compute(Compute {
        program: LaneProgram::compile_writes(&[("x", "x * 2 + y"), ("y", "y")], &[31, 32])
            .unwrap()
            .into(),
        outputs: vec!["x".into(), "y".into()],
    });
    let steps = (0..4)
        .map(|i| masked_call(vec![Slot(i).into()], i + 1, 1))
        .collect();
    let program = Program::link(vec![body(steps), leaf]);
    for (n, normalized, trace) in [
        (1, true, false),
        (1, false, true),
        (1024, true, false),
        (1024, false, false),
        (1, true, true),
    ] {
        let xs: Vec<_> = (1..=n).map(|i| Variable::from(json!(i))).collect();
        let ys = vec![Variable::from(json!(2)); n];
        let columns = Columns::new(n)
            .column("x", Column::new(Values::Any(&xs)))
            .column("y", Column::new(Values::Any(&ys)));
        let mut data = Data::input(&columns);
        if normalized {
            for (_, field) in data.fields.values_mut() {
                Normalizer::input(field);
            }
        }
        inspect::record_columns();
        let actual = program
            .run_with_history(
                Id::ROOT,
                data,
                &EvaluationContext::default(),
                Options {
                    trace,
                    enhanced: trace,
                    ..Default::default()
                },
                &mut Closed,
                None,
                normalized,
            )
            .await;
        let log = inspect::columns();
        assert!(!actual.failures.any(), "{log:?}");
        assert_eq!(actual.laned, 4);
        let count = |event| log.iter().filter(|e| **e == event).count();
        assert_eq!(count(Domain("inline child", n)), 4, "{log:?}");
        assert_eq!(count(Domain("register child", n)), 4);
        assert_eq!(count(Publish(2)), 1);
        assert_eq!(
            count(Domain("call normalized view", 2)),
            if normalized { 4 } else { 3 }
        );
        for op in [
            "child argument rows normalized",
            "date source cells inspected",
        ] {
            let units: usize = log
                .iter()
                .filter_map(|e| match e {
                    Domain(label, rows) if *label == op => Some(*rows),
                    _ => None,
                })
                .sum();
            assert_eq!(units, if normalized { 0 } else { 2 * n }, "{log:?}");
        }
        if normalized {
            assert!(!log
                .iter()
                .any(|e| matches!(e, Domain("call normalize fields", _))));
        }
        assert_eq!(
            actual.data.materialize_row(n - 1).to_value(),
            json!({"x":16*n+30,"y":2})
        );
        if trace {
            assert_eq!(actual.events[0].len(), 4);
            for pair in actual.events[0].windows(2) {
                assert_eq!(
                    pair[0].output.to_value(),
                    pair[1].facts[0].children[0].input.to_value()
                );
            }
        }
    }
}

#[tokio::test]
async fn schema_dates_invalidate_only_the_forwarded_operands_of_a_mixed_replacement() {
    use inspect::ColumnEvent::*;
    struct Schema;
    impl Host for Schema {
        fn invoke(&mut self, _: Site, request: External) -> Pending<'_> {
            Box::pin(async move {
                let value = request.input.deep_clone();
                let date = zen_expression::DateValue::from_text("2025-03-22").unwrap();
                value.dot_insert("payload.day", date);
                Ok((value, None))
            })
        }
    }
    let mut stage = Step::compute(
        Slot(1),
        Slot(2),
        LaneProgram::compile_writes(&[("known", "7"), ("raw", "day")], &[3, 4]).unwrap(),
        vec!["known".into(), "raw".into()],
    );
    stage.action.select = Some(Selector::Path(
        LaneProgram::standard("payload").unwrap().into(),
    ));
    stage.observation = Observation::Transition(Site(2));
    // The child reads the two fields in the opposite order from their definitions.
    let mut child = replacing_graph("raw", "out", 11);
    child.steps[1].action.op = Op::Compute(Compute {
        program: LaneProgram::compile_writes(&[("out", "raw"), ("v", "known")], &[8, 9])
            .unwrap()
            .into(),
        outputs: vec!["out".into(), "v".into()],
    });
    for masked in [false, true] {
        let mut steps = vec![
            Step::new(Slot(0), Slot(1), Op::Validate(Site(1))),
            stage.clone(),
        ];
        if masked {
            steps.push(split(Slot(2), Slot(3), true, &["known == 7", ""]));
            steps.push(masked_call(vec![route(Slot(3), 0)], 4, 1));
        } else {
            steps.push(masked_call(vec![Slot(2).into()], 3, 1));
        }
        let program = Program::link(vec![body(steps), body(child.steps.clone())]);
        for trace in [false, true] {
            inspect::record_columns();
            let actual = program
                .run_with_history(
                    Id::ROOT,
                    Data::whole(vec![Variable::from(json!({"payload":{}}))]),
                    &EvaluationContext::default(),
                    Options {
                        trace,
                        enhanced: trace,
                        ..Default::default()
                    },
                    &mut Schema,
                    None,
                    true,
                )
                .await;
            let log = inspect::columns();
            assert!(!actual.failures.any(), "{log:?}");
            let strategy = if masked {
                "masked child"
            } else {
                "inline child"
            };
            assert!(log.contains(&Domain(strategy, 1)), "{log:?}");
            assert!(log.contains(&Domain("call normalized view", 1)), "{log:?}");
            assert!(log.contains(&Domain("call normalize fields", 1)), "{log:?}");
            assert!(log.contains(&Domain("child date conversion", 1)), "{log:?}");
            let result = actual.data.materialize_field("out").materialize(0);
            assert!(matches!(result, Variable::String(_)));
            assert_eq!(result.to_value(), "2025-03-22");
            assert_eq!(actual.data.materialize_row(0).to_value()["v"], 7);
            if trace {
                let call = actual.events[0].last().unwrap();
                let entry = &call.facts[0].children[0];
                assert_eq!(
                    entry.input.to_value(),
                    json!({"known":7,"raw":"2025-03-22"})
                );
            }
        }
    }
}

#[test]
fn a_forwarded_missing_name_is_null_inside_lane_and_absent_at_both_endings() {
    use inspect::ColumnEvent::*;
    let program = Program::link(vec![
        body(vec![
            masked_call(vec![Slot(0).into()], 1, 1),
            masked_call(vec![Slot(1).into()], 2, 2),
        ]),
        replacing_graph("x == 1 ? null : x", "x", 10),
        replacing_graph("x", "x", 20),
    ]);
    let columns = Columns::new(1).column("x", Column::new(Values::I64(&[1])));
    for trace in [false, true] {
        inspect::record_columns();
        let actual = program.run_sync(
            Id::ROOT,
            Data::input(&columns),
            &EvaluationContext::default(),
            Options {
                trace,
                enhanced: trace,
                ..Default::default()
            },
        );
        let log = inspect::columns();
        assert!(!actual.failures.any());
        assert_eq!(actual.data.materialize_row(0).to_value(), json!({}));
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("inline child", 1))
                .count(),
            2
        );
        if trace {
            let calls = &actual.events[0];
            assert_eq!(calls[1].facts[0].children[0].input.to_value(), json!({}));
            for call in calls {
                assert_eq!(call.output.to_value(), json!({}));
                assert_eq!(
                    call.facts[0].children[2].output.to_value(),
                    json!({"x":null})
                );
            }
        } else {
            assert_eq!(
                log.iter()
                    .filter(|e| **e == Domain("field merge masks", 1))
                    .count(),
                1
            );
        }
    }
}

#[test]
fn mapped_replacement_consumes_the_current_selector_and_publishes_from_one_issue() {
    use inspect::ColumnEvent::*;
    let program = Program::link(vec![
        body(vec![mapped_child(0, 1, 1, "items", "out")]),
        replacing_graph("x * 2 + y", "answer", 10),
    ]);
    for trace in [false, true] {
        // Revisit the first order with fresh storage after a reordered
        // layout, a missing selector, and the inline-width layout.
        for (x, order) in [
            (2, Some(true)),
            (4, Some(false)),
            (6, None),
            (8, Some(true)),
            (10, Some(true)),
        ] {
            let item = json!({"x":x,"y":1,"cold":x+2});
            let list = [Variable::from(json!([item]))];
            let mut columns = Columns::new(1);
            if order == Some(true) {
                columns = columns.column("items", Column::new(Values::Any(&list)));
            }
            if x != 8 {
                for key in ["a", "b", "c", "d", "e"] {
                    columns = columns.column(key, Column::new(Values::I64(&[9])));
                }
            }
            if order == Some(false) {
                columns = columns.column("items", Column::new(Values::Any(&list)));
            }
            inspect::record_columns();
            inspect::take_vectors();
            layout::record();
            let actual = program.run_sync(
                Id::ROOT,
                Data::input(&columns),
                &EvaluationContext::default(),
                Options {
                    trace,
                    enhanced: trace,
                    ..Default::default()
                },
            );
            let log = inspect::columns();
            let work = layout::counts();
            if order.is_none() {
                assert!(matches!(
                    &actual.failures[0].as_ref().unwrap().reason,
                    Reason::InvalidList
                ));
                assert!(!log.contains(&Domain("selected register child", 1)));
                assert_eq!(inspect::take_vectors(), (0, 0), "{log:?}");
                continue;
            }
            assert_eq!(inspect::take_vectors(), (1, 1), "{log:?}");
            assert!(!actual.failures.any(), "{log:?}");
            assert_eq!(
                actual.data.materialize_row(0).to_value(),
                json!({"out":[{"answer":2*x+1}]})
            );
            assert!(
                !log.iter().any(|event| matches!(
                    event,
                    Domain(
                        "failure storage allocated" | "failure storage reused" | "failure recorded",
                        _
                    )
                )),
                "{log:?}"
            );
            for name in [
                "transferred list selector",
                "transferred selector field",
                "selected register child",
                "call field issue",
                "item failure storage borrowed",
            ] {
                assert!(log.contains(&Domain(name, 1)), "{name} {log:?}");
            }
            assert!(
                log.contains(&FieldIssue {
                    reads: 2,
                    writes: 1,
                    rows: 1
                }),
                "{log:?}"
            );
            assert!(
                !log.iter().any(|event| matches!(
                    event,
                    Bind(..)
                        | Retire(_)
                        | Publish(_)
                        | Issue { .. }
                        | Domain("register storage allocated" | "register storage reused", _)
                )),
                "{log:?}"
            );
            assert!(
                !work.iter().any(|(op, _)| matches!(
                    *op,
                    "projection fields scanned" | "register positions bound"
                )),
                "{work:?}"
            );
            if trace {
                let call = &actual.events[0][0];
                assert_eq!(call.input.to_value()["items"], json!([item]));
                if x != 8 {
                    assert_eq!(call.input.to_value()["a"], 9);
                }
                let fact = &call.facts[0];
                assert_eq!(fact.ordinal, Some(0));
                assert_eq!(fact.children[0].input.to_value(), item);
                assert_eq!(fact.children[2].output.to_value(), json!({"answer":2*x+1}));
            }
        }
    }
}

#[test]
fn sparse_list_selector_keeps_empty_parents_and_maps_equal_width_faults_by_offsets() {
    use inspect::ColumnEvent::Domain;
    let mut call = mapped_child(1, 2, 1, "items", "out");
    call.action.src = Source::Join(vec![route(Slot(1), 0)]);
    let mut skip = compute(Slot(1), Slot(3), "0", "skip");
    skip.action.src = Source::Join(vec![route(Slot(1), 1)]);
    let program = Program::link(vec![
        body(vec![
            split(Slot(0), Slot(1), true, &["live == 1", ""]),
            call,
            skip,
            joined(vec![Slot(2).into(), Slot(3).into()], Slot(4)),
        ]),
        replacing_graph("x == 9 ? 1 + {} : (x ?? 0) + 1", "answer", 10),
    ]);
    for trace in [false, true] {
        for (first, mixed) in [(2, false), (9, false), (2, true)] {
            // The regular selection has 0, 2, 1 children. A scalar
            // sibling partitions the last parent on the third visit.
            // The invalid list on the other arm must stay unobserved.
            let last = if mixed {
                json!([7, {"x":3}])
            } else {
                json!([{"x":3}])
            };
            let lists = [
                Variable::from(json!([])),
                Variable::from(json!(7)),
                Variable::from(json!([{"x":first,"cold":6},{}])),
                Variable::from(last),
            ];
            let columns = Columns::new(4)
                .column("live", Column::new(Values::I64(&[1, 0, 1, 1])))
                .column("items", Column::new(Values::Any(&lists)))
                .column("hidden", Column::new(Values::I64(&[5, 6, 7, 8])));
            inspect::record_columns();
            let actual = program.run_sync(
                Id::ROOT,
                Data::input(&columns),
                &EvaluationContext::default(),
                Options {
                    trace,
                    enhanced: trace,
                    ..Default::default()
                },
            );
            let log = inspect::columns();
            assert!(!log
                .iter()
                .any(|event| matches!(event, Domain("transferred list selector", _))));
            assert!(
                log.contains(&Domain("transferred selector field", 3)),
                "{log:?}"
            );
            if mixed {
                assert!(log.contains(&Domain("list parent partition", 1)), "{log:?}");
            } else {
                assert!(
                    log.contains(&Domain("item failure storage borrowed", 3)),
                    "{log:?}"
                );
            }
            assert_eq!(
                actual
                    .failures
                    .iter()
                    .map(Option::is_some)
                    .collect::<Vec<_>>(),
                [false, false, first == 9, false],
                "{log:?}"
            );
            assert_eq!(actual.data.materialize_row(0).to_value(), json!({"out":[]}));
            assert_eq!(actual.data.materialize_row(1).to_value(), json!({"skip":0}));
            let expected = if mixed {
                json!({"out":[{"answer":1},{"answer":4}]})
            } else {
                json!({"out":[{"answer":4}]})
            };
            assert_eq!(actual.data.materialize_row(3).to_value(), expected);
            if first == 9 {
                assert!(log.contains(&Domain("failure recorded", 1)), "{log:?}");
                assert!(
                    log.contains(&Domain("failure storage allocated", 3)),
                    "{log:?}"
                );
                let err = actual.failures[2].as_ref().unwrap();
                assert_eq!(err.site, Some(Site(2)));
                assert_eq!(err.child.as_ref().unwrap().site, Some(Site(11)));
            } else {
                assert!(
                    !log.iter().any(|event| matches!(
                        event,
                        Domain(
                            "failure storage allocated"
                                | "failure storage reused"
                                | "failure recorded",
                            _
                        )
                    )),
                    "{log:?}"
                );
                assert_eq!(
                    actual.data.materialize_row(2).to_value(),
                    json!({"out":[{"answer":3},{"answer":1}]})
                );
            }
            if trace {
                assert!(actual.events[1].iter().all(|e| e.site != Site(2)));
                let empty = actual.events[0].iter().find(|e| e.site == Site(2)).unwrap();
                assert!(empty.facts.is_empty());
                let event = actual.events[2].iter().find(|e| e.site == Site(2)).unwrap();
                assert_eq!(event.input.to_value()["hidden"], 7);
                assert_eq!(event.facts[0].ordinal, Some(0));
                assert_eq!(
                    event.facts[0].children[0].input.to_value(),
                    json!({"x":first,"cold":6})
                );
                if first != 9 {
                    assert_eq!(event.facts[1].ordinal, Some(1));
                    assert_eq!(event.facts[1].children[0].input.to_value(), json!({}));
                }
                if mixed {
                    let last = actual.events[3].iter().find(|e| e.site == Site(2)).unwrap();
                    assert_eq!(last.facts[0].children[0].input.to_value(), 7);
                    assert_eq!(last.facts[1].ordinal, Some(1));
                    assert_eq!(last.facts[1].children[0].input.to_value(), json!({"x":3}));
                }
            }
        }
    }
}

#[tokio::test]
async fn a_schema_patch_preserves_untouched_fields_and_rebinds_mixed_call_layouts() {
    use crate::compiled::shred::Normalizer;
    use inspect::ColumnEvent::Domain;
    struct Schema;
    impl Host for Schema {
        fn invoke(&mut self, _: Site, _: External) -> Pending<'_> {
            Box::pin(async {
                let date = zen_expression::DateValue::from_text("2025-05-01").unwrap();
                Ok((date, None))
            })
        }
    }

    let mut patch = masked_call(vec![Slot(0).into()], 1, 1);
    patch.action.select = Some(Selector::Path(LaneProgram::standard("box").unwrap().into()));
    patch.action.publish.mode = Write::Patch;
    patch.action.publish.path = Some("box".into());
    let mut copy = Step::new(Slot(0), Slot(1), Op::Copy);
    copy.observation = Observation::Transition(Site(20));
    let program = Program::link(vec![
        body(vec![patch, masked_call(vec![Slot(1).into()], 2, 2)]),
        body(vec![Step::new(Slot(0), Slot(1), Op::Validate(Site(10)))]),
        body(vec![copy]),
    ]);

    let entries = [(false, true), (true, false), (true, true), (false, false)];
    for (round, (reverse, normalized)) in entries.into_iter().enumerate() {
        let original = "2025-03-22T13:15:00+02:00";
        let date = [zen_expression::DateValue::from_text(original).unwrap()];
        let mut fields = ["keep", "a", "b", "c", "d", "box"];
        if reverse {
            fields.reverse();
        }
        let mut columns = Columns::new(1);
        for name in fields {
            let values = match name {
                "keep" => Values::Any(&date),
                _ => Values::I64(&[3]),
            };
            columns = columns.column(name, Column::new(values));
        }
        let mut input = Data::input(&columns);
        if normalized {
            for (_, field) in input.fields.values_mut() {
                Normalizer::input(field);
            }
        }
        inspect::record_columns();
        layout::record();
        let actual = program
            .run_with_history(
                Id::ROOT,
                input,
                &EvaluationContext::default(),
                Options {
                    trace: true,
                    enhanced: true,
                    ..Default::default()
                },
                &mut Schema,
                None,
                normalized,
            )
            .await;
        let log = inspect::columns();
        assert!(!actual.failures.any(), "{log:?}");
        let work = layout::counts();
        assert_eq!(
            work.contains(&("date argument positions bound", 6)),
            round < 2,
            "{work:?}"
        );
        let conversions: usize = log
            .iter()
            .filter_map(|event| match event {
                Domain("call normalize fields", n) => Some(*n),
                _ => None,
            })
            .sum();
        assert_eq!(conversions, if normalized { 1 } else { 2 }, "{log:?}");
        let entry = actual.events[0][1].facts[0].children[0].input.to_value();
        for (key, text) in [("keep", original), ("box", "2025-05-01")] {
            let value = actual.data.materialize_field(key).materialize(0);
            assert!(matches!(value, Variable::String(_)), "{log:?}");
            assert_eq!(value.to_value(), text);
            assert_eq!(entry[key], text);
        }
    }
}

#[test]
fn traced_linked_calls_store_source_columns_once_for_dense_requests() {
    use crate::compiled::controls::Controls;
    use inspect::ColumnEvent::*;
    let program = Program::link(vec![
        body(vec![
            masked_call(vec![Slot(0).into()], 1, 1),
            masked_call(vec![Slot(1).into()], 2, 1),
        ]),
        replacing_graph("x + 1", "x", 10),
    ]);
    for count in [1, 1024] {
        let xs: Vec<_> = (0..count as i64).collect();
        let input = Columns::new(count).column("x", Column::new(Values::I64(&xs)));
        for separate_blocks in [false, true] {
            for (trace, enhanced) in [(false, true), (true, false), (true, true)] {
                inspect::record_columns();
                let run = Controls {
                    separate_blocks,
                    ..Default::default()
                }
                .run(|| {
                    program.run_sync(
                        Id::ROOT,
                        Data::input(&input),
                        &EvaluationContext::default(),
                        Options {
                            trace,
                            enhanced,
                            ..Default::default()
                        },
                    )
                });
                let log = inspect::columns();
                assert!(!run.failures.any());
                assert_eq!(
                    run.data.materialize_row(count - 1).to_value(),
                    json!({"x":count + 1})
                );
                if !trace {
                    assert!(!log.iter().any(|e| matches!(e, Trace(..))));
                    assert!(run.events.is_empty());
                    continue;
                }
                assert_eq!(trace_units(&log, "trace event"), 8 * count);
                assert_eq!(trace_units(&log, "trace facts"), 4 * count);
                assert_eq!(trace_units(&log, "trace event slots"), 8);
                assert_eq!(trace_units(&log, "trace event shared rows"), 8 * count);
                assert_eq!(trace_units(&log, "trace fact shared rows"), 4 * count);
                assert_eq!(trace_units(&log, "trace fact slots"), 0);
                assert_eq!(trace_units(&log, "trace fact allocations"), 0);
                assert_eq!(trace_units(&log, "trace event allocations"), 3);
                assert_eq!(trace_units(&log, "trace event owners"), 2);
                assert_eq!(trace_units(&log, "trace event growth"), 0);
                assert_eq!(trace_units(&log, "trace index allocations"), 0);
                for row in [0, count - 1] {
                    let calls = run.events.row(row);
                    for (i, event) in calls.iter().enumerate() {
                        let child = event.facts.first().unwrap().children.unwrap();
                        assert_eq!(
                            child.iter().map(|e| e.site).collect::<Vec<_>>(),
                            [Site(10), Site(11), Site(12)]
                        );
                        assert_eq!(child.at(0).input.to_value(), json!({"x":row + i}));
                        assert_eq!(child.at(1).output.to_value(), json!({"x":row + i + 1}));
                        assert_eq!(
                            child.last().unwrap().output.to_value(),
                            event.output.to_value()
                        );
                        if !separate_blocks {
                            assert_eq!(event.ns, child.at(1).ns);
                            assert_eq!(child.at(0).ns, 0);
                            assert_eq!(child.last().unwrap().ns, 0);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn mapped_child_projection_keys_distinguish_items_and_preserve_empty_offsets() {
    let program = Program::link(vec![
        body(vec![mapped_child(0, 1, 1, "items", "out")]),
        replacing_graph("x * 2", "answer", 10),
    ]);
    let fields = [("x", Column::new(Values::I64(&[2, 4, 2, 8])))];
    let items = Column::new(Values::Struct {
        fields: &fields,
        len: 4,
    });
    let input = Columns::new(3).column(
        "items",
        Column::new(Values::List {
            offsets: &[0, 3, 3, 4],
            child: (&items).into(),
        }),
    );
    inspect::record_columns();
    let run = program.run_sync(
        Id::ROOT,
        Data::input(&input),
        &EvaluationContext::default(),
        Options {
            trace: true,
            ..Default::default()
        },
    );
    let log = inspect::columns();
    assert!(!run.failures.any(), "{log:?}");
    assert_eq!(trace_units(&log, "trace event slots"), 4);
    assert_eq!(trace_units(&log, "trace event"), 15);
    assert_eq!(trace_units(&log, "trace facts"), 8);
    assert_eq!(trace_units(&log, "trace fact allocations"), 0);
    assert_eq!(trace_units(&log, "trace event owners"), 1);
    assert!(run.events.row(1).at(0).facts.is_empty());
    let first = run.events.row(0).at(0);
    let mut children = ahash::HashSet::default();
    for (i, fact) in first.facts.iter().enumerate() {
        assert_eq!(fact.ordinal, Some(i));
        let child = fact.children.unwrap();
        assert!(children.insert(child));
        assert_eq!(
            child.at(1).output.to_value(),
            json!({"answer":([4, 8, 4][i])})
        );
    }
    assert_eq!(children.len(), 3);
    assert!(children.contains(&first.facts.first().unwrap().children.unwrap()));
    let last = run.events.row(2).at(0).facts.first().unwrap();
    assert_eq!(last.ordinal, Some(0));
    assert_eq!(
        last.children.unwrap().at(0).input.to_value(),
        json!({"x":8})
    );
}
