use super::*;
use crate::compiled::controls::Controls;
use inspect::ColumnEvent::Domain;
use zen_expression::lane::Dictionary;

fn call(target: usize) -> Step {
    Step::new(Slot(1), Slot(2), Op::Call(Id(target)))
}

fn inner(expr: &str) -> Step {
    let mut step = compute(Slot(1), Slot(2), expr, "score");
    step.action.select = Some(Selector::Path(
        LaneProgram::standard("items").unwrap().into(),
    ));
    step.action.map = Some(Map::default());
    step.action.publish.path = Some("out".into());
    step
}

// The outer call and each item call are transparent graph wrappers.
fn chain(expr: &str) -> Program {
    Program::link(vec![
        single_graph(call(1), 0),
        single_graph(mapped_child(1, 2, 2, "items", "out"), 10),
        single_graph(call(3), 20),
        single_graph(inner(expr), 30),
    ])
}

#[test]
fn nested_mapped_wrappers_submit_one_dense_vector_without_child_slots() {
    let p = chain("x * 2 + 1");
    let values: Vec<i64> = (0..1024).collect();
    let fields = [("x", Column::new(Values::I64(&values)))];
    let cells = Column::new(Values::Struct {
        fields: &fields,
        len: 1024,
    });
    let fields = [(
        "items",
        Column::new(Values::List {
            offsets: &[0, 512, 512, 1024],
            child: Dictionary::Column(&cells),
        }),
    )];
    let groups = Column::new(Values::Struct {
        fields: &fields,
        len: 3,
    });
    let input = Columns::new(2)
        .column("cold", Column::new(Values::I64(&[4, 7])))
        .column(
            "items",
            Column::new(Values::List {
                offsets: &[0, 3, 3],
                child: Dictionary::Column(&groups),
            }),
        );
    for trace in [false, true] {
        inspect::record_columns();
        inspect::take_vectors();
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
        let rows = |name: &str| {
            log.iter()
                .filter_map(|event| match event {
                    Domain(key, n) if *key == name => Some(*n),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert!(!result.failures.any(), "{:?}", result.failures);
        assert_eq!(inspect::take_vectors(), (1, 1024));
        assert_eq!(rows("mapped root"), [2], "{log:?}");
        assert_eq!(rows("folded mapped relay"), [2, 3]);
        assert_eq!(rows("ended record forwarded"), [3, 2], "{log:?}");
        assert_eq!(rows("mapped activation"), [2, 3]);
        assert!(rows("vm frame").is_empty());
        assert!(rows("frame storage allocated").is_empty());
        assert!(rows("frame storage reused").is_empty());
        assert_eq!(rows("failure domain"), [2, 3, 1024], "{log:?}");
        assert!(rows("failure storage allocated").is_empty());
        assert!(rows("failure storage reused").is_empty());
        assert!(rows("failure recorded").is_empty());
        assert_eq!(rows("mapped child"), [2, 3, 3]);
        assert!(rows("general child").is_empty());
        let outer = result.data.materialize_row(0).to_value();
        assert_eq!(outer["out"][0]["out"][0], json!({"score":1}));
        assert_eq!(outer["out"][1], json!({"out":[]}));
        assert_eq!(outer["out"][2]["out"][511], json!({"score":2047}));
        assert_eq!(result.data.materialize_row(1).to_value(), json!({"out":[]}));
        if trace {
            let first = &result.events[0][1].facts[0].children;
            assert_eq!(first[0].input.to_value()["cold"], 4);
            assert_eq!(first[2].output.to_value(), outer);
            let last = &first[1].facts[2];
            assert_eq!(last.ordinal, Some(2));
            let nested = &last.children[1].facts[0].children;
            assert_eq!(nested[1].site, Site(31));
            assert_eq!(nested[1].facts[511].ordinal, Some(511));
            assert_eq!(nested[2].output.to_value(), outer["out"][2]);
        }
    }
}

fn observations(row: &[events::Snapshot<'_>]) -> Vec<Value> {
    row.iter()
        .map(|event| {
            let facts: Vec<_> = event
                .facts
                .iter()
                .map(|f| json!([f.ordinal, f.skipped, observations(&f.children)]))
                .collect();
            json!([
                event.site.0,
                event.failed,
                event.input.to_value(),
                event.output.to_value(),
                facts
            ])
        })
        .collect()
}

#[test]
fn nested_replacing_call_issues_once_and_keeps_item_and_terminal_coordinates() {
    let p = Program::link(vec![
        single_graph(mapped_child(1, 2, 1, "items", "out"), 0),
        single_graph(mapped_child(1, 2, 2, "items", "out"), 10),
        replacing_graph("x == 4 ? 1 + {} : (x == 0 ? null : x + 1)", "score", 20),
    ]);
    let inputs = [
        json!({"items":[{"items":[{"x":2},{"x":0}]},{"items":[]},{"items":[{"x":1}]}]}),
        json!({"items":[]}),
        json!({"items":[{"items":[]},{"items":[{"x":4},{"x":3}]}]}),
        json!({"items":[{"items":[{"x":5}]}]}),
    ];
    for trace in [false, true] {
        let evaluate = || {
            p.run_sync(
                Id::ROOT,
                Data::whole(inputs.iter().cloned().map(Variable::from).collect()),
                &EvaluationContext::default(),
                Options {
                    trace,
                    enhanced: trace,
                    ..Default::default()
                },
            )
        };
        let reference = Controls {
            separate_blocks: true,
            ..Default::default()
        }
        .run(evaluate);
        inspect::take_vectors();
        inspect::record_columns();
        let actual = evaluate();
        let log = inspect::columns();
        assert_eq!(inspect::take_vectors(), (1, 6), "{log:?}");
        assert!(log.contains(&Domain("call field issue", 6)), "{log:?}");
        assert!(
            !log.iter().any(|e| matches!(
                e,
                Domain("register storage allocated" | "register storage reused", _)
            )),
            "{log:?}"
        );
        assert_eq!(actual.failures.count(), 1);
        let fault = actual.failures[2].as_ref().unwrap();
        let sites: Vec<_> = std::iter::successors(Some(fault), |e| e.child.as_deref())
            .map(|e| e.site.unwrap().0)
            .collect();
        assert_eq!(sites, [1, 11, 21]);
        for row in 0..inputs.len() {
            assert_eq!(
                actual.failures[row].is_some(),
                reference.failures[row].is_some()
            );
            if actual.failures[row].is_none() {
                assert_eq!(
                    actual.data.materialize_row(row).to_value(),
                    reference.data.materialize_row(row).to_value()
                );
            }
            if trace {
                assert_eq!(
                    observations(&actual.events[row]),
                    observations(&reference.events[row])
                );
            }
        }
        assert_eq!(
            actual.data.materialize_row(0).to_value(),
            json!({"out":[{"out":[{"score":3},{}]},{"out":[]},{"out":[{"score":2}]}]})
        );
        if trace {
            let inner = &actual.events[0][1].facts[0].children[1];
            let item = &inner.facts[1];
            assert_eq!(item.ordinal, Some(1));
            assert_eq!(item.children[2].output.to_value(), json!({"score":null}));
            assert_eq!(inner.output.to_value()["out"][1], json!({}));
        }
    }
}

fn wrapped_maps(levels: usize) -> Program {
    let mut functions = Vec::new();
    for level in 0..levels {
        let next = functions.len() + 1;
        let mut wrapper = call(next);
        wrapper.action.context = Some(next as u64);
        functions.push(single_graph(wrapper, 20 * level));
        let map = if level + 1 == levels {
            inner("x * 2 + 1")
        } else {
            mapped_child(1, 2, next + 1, "items", "out")
        };
        functions.push(single_graph(map, 20 * level + 10));
    }
    Program::link(functions)
}

#[test]
fn mapped_root_and_wrapper_issue_only_the_body_even_for_empty_lists() {
    let inline = Program::link(vec![single_graph(inner("x * 2 + 1"), 10)]);
    let wrapped = wrapped_maps(1);
    for (p, relay) in [(&inline, false), (&wrapped, true)] {
        for trace in [false, true] {
            for empty in [false, true] {
                let row = if empty {
                    json!({"items":[]})
                } else {
                    json!({"items":[{"x":2},{"x":3}]})
                };
                let evaluate = || {
                    p.run_sync(
                        Id::ROOT,
                        Data::whole(vec![Variable::from(row.clone())]),
                        &EvaluationContext::default(),
                        Options {
                            depth: 4,
                            max_depth: 6,
                            trace,
                            enhanced: trace,
                            clean_graph: true,
                        },
                    )
                };
                let ordinary = Controls {
                    separate_blocks: true,
                    ..Default::default()
                }
                .run(evaluate);
                inspect::take_vectors();
                inspect::record();
                inspect::record_columns();
                let actual = evaluate();
                let log = inspect::columns();
                assert_eq!(inspect::instructions(), [inspect::Issued::Compute]);
                assert_eq!(inspect::take_vectors(), if empty { (0, 0) } else { (1, 2) });
                assert_eq!(log.contains(&Domain("folded mapped relay", 1)), relay);
                assert!(log.contains(&Domain("mapped root", 1)), "{log:?}");
                assert!(
                    !log.iter().any(|e| matches!(
                        e,
                        Domain(
                            "vm frame"
                                | "frame storage allocated"
                                | "frame storage reused"
                                | "synchronous child"
                                | "boxed large child"
                                | "boxed deep activation",
                            _
                        )
                    )),
                    "{log:?}"
                );
                assert!(!actual.failures.any());
                assert_eq!(
                    actual.data.materialize_row(0).to_value(),
                    ordinary.data.materialize_row(0).to_value()
                );
                if trace {
                    assert_eq!(
                        observations(&actual.events[0]),
                        observations(&ordinary.events[0])
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn mapped_root_uses_entry_normalization_and_the_callers_depth() {
    use crate::compiled::shred::Normalizer;
    let p = Program::link(vec![single_graph(call(1), 0), single_graph(inner("x"), 10)]);
    let original = "2025-03-22T13:15:00+02:00";
    let item = Variable::empty_object();
    item.dot_insert("x", zen_expression::DateValue::from_text(original).unwrap());
    let items = [Variable::from_array(vec![item.clone()])];
    let cols = Columns::new(1).column("items", Column::new(Values::Any(&items)));
    for (normalized, max_depth) in [(false, 9), (true, 9), (false, 8)] {
        let mut data = Data::input(&cols);
        if normalized {
            for (_, field) in data.fields.values_mut() {
                Normalizer::input(field);
            }
        }
        inspect::record_columns();
        let result = p
            .run_with_history(
                Id::ROOT,
                data,
                &EvaluationContext::default(),
                Options {
                    trace: true,
                    depth: 7,
                    max_depth,
                    ..Default::default()
                },
                &mut Closed,
                None,
                normalized,
            )
            .await;
        let log = inspect::columns();
        assert!(log.contains(&Domain("mapped root", 1)), "{log:?}");
        assert_eq!(
            log.contains(&Domain("folded mapped relay", 1)),
            max_depth == 9
        );
        assert_eq!(
            log.contains(&Domain("call normalize fields", 1)),
            !normalized && max_depth == 9
        );
        assert!(zen_expression::DateValue::is(&item.dot("x").unwrap()));
        let call = &result.events[0][1];
        if max_depth == 8 {
            let error = result.failures[0].as_ref().unwrap();
            assert_eq!(error.site, Some(Site(1)));
            assert!(matches!(error.reason, Reason::Depth));
            assert!(error.child.is_none() && call.failed && call.facts[0].skipped);
            assert!(call.facts[0].children.is_empty());
        } else {
            assert!(!result.failures.any());
            let out = result
                .data
                .materialize_field("out")
                .materialize(0)
                .as_array()
                .unwrap();
            let score = out.borrow()[0].dot("score").unwrap();
            assert!(matches!(&score, Variable::String(_)));
            assert_eq!(score.to_value(), original);
            assert_eq!(
                call.facts[0].children[0].input.to_value()["items"][0]["x"],
                original
            );
        }
    }
}

#[test]
fn a_reference_schedule_keeps_the_root_intervals() {
    let p = wrapped_maps(1);
    let bound = references::Schedule::default().bind(Vec::new());
    inspect::record_columns();
    let actual = p.run_with_references(
        Id::ROOT,
        Data::whole(vec![Variable::from(json!({"items":[{"x":2}]}))]),
        &EvaluationContext::default(),
        Options::default(),
        Some(&bound),
    );
    let log = inspect::columns();
    assert!(log.contains(&Domain("vm frame", 1)));
    assert!(!log.contains(&Domain("mapped root", 1)));
    assert_eq!(
        actual.data.materialize_row(0).to_value(),
        json!({"out":[{"score":5}]})
    );
}

#[test]
fn four_wrapped_maps_share_four_activations_and_keep_seven_call_sites() {
    let p = wrapped_maps(4);
    let mut input = json!({"items":[{"x":1},{"x":2},{"x":3},{"x":4}]});
    for _ in 1..4 {
        input = json!({"items":[input]});
    }
    for trace in [false, true] {
        for max_depth in [64, 5] {
            let evaluate = || {
                p.run_sync(
                    Id::ROOT,
                    Data::whole(vec![
                        Variable::from(input.clone()),
                        Variable::from(json!({"items":[]})),
                    ]),
                    &EvaluationContext::default(),
                    Options {
                        trace,
                        max_depth,
                        ..Default::default()
                    },
                )
            };
            let ordinary = Controls {
                separate_blocks: true,
                ..Default::default()
            }
            .run(evaluate);
            inspect::record_columns();
            inspect::take_vectors();
            let folded = evaluate();
            let log = inspect::columns();
            let count = |name: &str| {
                log.iter()
                    .filter(|e| matches!(e, Domain(actual, _) if *actual == name))
                    .count()
            };
            assert_eq!(count("mapped root"), 1, "{log:?}");
            assert_eq!(count("vm frame"), 0, "{log:?}");
            assert_eq!(count("frame storage allocated"), 0, "{log:?}");
            assert_eq!(count("frame storage reused"), 0, "{log:?}");
            assert_eq!(count("boxed deep activation"), 0, "{log:?}");
            if max_depth == 64 {
                assert_eq!(count("mapped child"), 7, "{log:?}");
                assert_eq!(count("folded mapped relay"), 4, "{log:?}");
                assert_eq!(count("mapped activation"), 4, "{log:?}");
                assert_eq!(count("synchronous child"), 3, "{log:?}");
                assert_eq!(count("boxed large child"), 0, "{log:?}");
                assert_eq!(inspect::take_vectors(), (1, 4));
                assert!(!folded.failures.any());
                let row = folded.data.materialize_row(0).to_value();
                assert_eq!(row["out"][0]["out"][0]["out"][0]["out"][3]["score"], 9);
            } else {
                // The second item relay reaches the logical depth limit.
                // It has its own failed observation, but no child events.
                assert_eq!(count("folded mapped relay"), 2, "{log:?}");
                let fault = folded.failures[0].as_ref().unwrap();
                assert!(matches!(fault.reason, Reason::Depth));
                let sites: Vec<_> = std::iter::successors(Some(fault), |e| e.child.as_deref())
                    .map(|e| e.site.unwrap().0)
                    .collect();
                assert_eq!(sites, [1, 11, 21, 31, 41]);
                assert!(folded.failures[1].is_none());
            }
            for row in 0..2 {
                assert_eq!(
                    folded.failures[row].is_some(),
                    ordinary.failures[row].is_some()
                );
                if folded.failures[row].is_none() {
                    assert_eq!(
                        folded.data.materialize_row(row).to_value(),
                        ordinary.data.materialize_row(row).to_value()
                    );
                }
                if trace {
                    assert_eq!(
                        observations(&folded.events[row]),
                        observations(&ordinary.events[row])
                    );
                }
            }
        }
    }
}

#[test]
fn folded_relays_do_not_discount_a_fifth_map_or_a_guarded_call() {
    // The root lives in run_bound. Five further actual operations still
    // cross the synchronous poll limit, even when every relay folds.
    let deep = wrapped_maps(6);
    let mut input = json!({"x":1});
    for _ in 0..6 {
        input = json!({"items":[input]});
    }
    inspect::record_columns();
    let result = run(&deep, vec![input], false);
    let log = inspect::columns();
    assert!(!result.failures.any());
    assert_eq!(
        log.iter()
            .filter(|e| **e == Domain("boxed deep activation", 1))
            .count(),
        1
    );
    assert_eq!(
        log.iter()
            .filter(|e| **e == Domain("folded mapped relay", 1))
            .count(),
        6
    );
    let mut selected = call(2);
    selected.action.select = Some(Selector::Path(LaneProgram::standard("sub").unwrap().into()));
    let p = Program::link(vec![
        single_graph(call(1), 0),
        single_graph(selected, 10),
        single_graph(inner("x + 1"), 20),
    ]);
    let bindings::Binding::Call(root) = &p.functions[0].code[1].step.binding else {
        unreachable!()
    };
    let body = root.mapped.unwrap();
    assert!(!body.relay());
    assert_eq!(body.activation(), effects::Activation::Ready(2));
    inspect::record_columns();
    let r = run(&p, vec![json!({"sub":{"items":[{"x":3}]}})], true);
    // The outer entry transfers its input. The selector still issues its
    // own operation before scheduling the mapped child.
    let log = inspect::columns();
    assert_eq!(
        log.iter()
            .filter(|e| **e == Domain("folded mapped relay", 1))
            .count(),
        1
    );
    assert_eq!(
        log.iter()
            .filter(|e| **e == Domain("mapped activation", 1))
            .count(),
        2
    );
    assert_eq!(
        r.data.materialize_row(0).to_value(),
        json!({"out":[{"score":4}]})
    );
}

#[test]
fn mapped_entry_preserves_irregular_waves_failure_sites_and_depth() {
    let p = chain("x == 9 ? 1 + {} : (x ?? 0) + 1");
    let inputs = [
        json!({"items":[{"items":[{"x":1},7,{},{"x":3}]}]}),
        json!({"items":[{"items":[{"x":9},{"x":4}]},{"items":[]}]}),
        json!({"items":[]}),
        json!({"items":[{"items":false}]}),
        json!({"items":[{"items":[{"x":5}]}]}),
    ];
    for max_depth in [64, 3] {
        for trace in [false, true] {
            let evaluate = || {
                p.run_sync(
                    Id::ROOT,
                    Data::whole(inputs.iter().cloned().map(Variable::from).collect()),
                    &EvaluationContext::default(),
                    Options {
                        trace,
                        max_depth,
                        ..Default::default()
                    },
                )
            };
            let ordinary = Controls {
                separate_blocks: true,
                ..Default::default()
            }
            .run(evaluate);
            inspect::record_columns();
            let compact = evaluate();
            let log = inspect::columns();
            assert!(log.contains(&Domain("mapped child", inputs.len())));
            assert!(log.contains(&Domain("failure recorded", 1)), "{log:?}");
            assert!(
                log.contains(&Domain("failure storage allocated", inputs.len())),
                "{log:?}"
            );
            for row in 0..inputs.len() {
                let actual = &compact.failures[row];
                assert_eq!(actual.is_some(), ordinary.failures[row].is_some());
                if actual.is_none() {
                    assert_eq!(
                        compact.data.materialize_row(row).to_value(),
                        ordinary.data.materialize_row(row).to_value()
                    );
                }
                if trace {
                    assert_eq!(
                        observations(&compact.events[row]),
                        observations(&ordinary.events[row])
                    );
                }
            }
            let fault = compact.failures[1].as_ref().unwrap();
            let sites: Vec<_> = std::iter::successors(Some(fault), |e| e.child.as_deref())
                .map(|e| e.site.unwrap().0)
                .collect();
            if max_depth == 3 {
                assert!(matches!(fault.reason, Reason::Depth));
                assert_eq!(sites, [1, 11, 21]);
            } else {
                assert_eq!(sites, [1, 11, 21, 31]);
                assert!(compact.failures[4].is_none());
            }
            assert!(compact.failures[2].is_none());
        }
    }
}

#[test]
fn mapped_partition_uses_local_item_indices_for_faults() {
    let p = chain("x == 9 ? 1 + {} : (x ?? 0) + 1");
    // Parent 1 is the only object-list parent. Its only item has local index 0.
    let row = json!({"items":[{"items":[7]},{"items":[{"x":9}]}]});
    for trace in [false, true] {
        let evaluate = || run(&p, vec![row.clone()], trace);
        let ordinary = Controls {
            separate_blocks: true,
            ..Default::default()
        }
        .run(evaluate);
        inspect::record_columns();
        let compact = evaluate();
        let log = inspect::columns();
        assert!(log.contains(&Domain("mapped child", 2)), "{log:?}");
        assert!(log.contains(&Domain("list parent partition", 1)), "{log:?}");
        for result in [&ordinary, &compact] {
            let failure = result.failures[0].as_ref().unwrap();
            let sites: Vec<_> = std::iter::successors(Some(failure), |e| e.child.as_deref())
                .map(|e| e.site.unwrap().0)
                .collect();
            assert_eq!(sites, [1, 11, 21, 31]);
        }
        if trace {
            assert_eq!(
                observations(&compact.events[0]),
                observations(&ordinary.events[0])
            );
        }
    }
}

#[test]
fn direct_relay_projects_a_mapped_return_without_hiding_its_observation() {
    let mut enter = Step::new(Slot(0), Slot(1), Op::Call(Id(1)));
    enter.observation = Observation::Transition(Site(1));
    let p = Program::link(vec![
        body(vec![enter, compute(Slot(1), Slot(2), "len(out)", "n")]),
        single_graph(call(2), 10),
        single_graph(inner("x + 1"), 20),
    ]);
    for trace in [false, true] {
        inspect::record_columns();
        let r = run(
            &p,
            vec![json!({"items":[{"x":2}]}), json!({"items":[]})],
            trace,
        );
        let log = inspect::columns();
        assert!(!r.failures.any());
        assert_eq!(r.data.materialize_row(0).to_value(), json!({"n":1}));
        assert_eq!(r.data.materialize_row(1).to_value(), json!({"n":0}));
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("mapped child", 2))
                .count(),
            2
        );
        assert_eq!(
            log.contains(&Domain("relayed return", 2)),
            !trace,
            "{log:?}"
        );
        if trace {
            let child = &r.events[0][0].facts[0].children;
            assert_eq!(child[2].output.to_value(), json!({"out":[{"score":3}]}));
        }
    }
}

#[test]
fn mapped_entry_rejects_history_conditional_and_ordered_bodies() {
    let mut history = inner("x");
    history.action.history.body = HistoryRead::Whole;
    let mut gated = inner("x");
    gated.action.gate = Some("enabled".into());
    let mut ordered = inner("x");
    ordered.ordered = true;
    for op in [history, gated, ordered] {
        let p = Program::link(vec![single_graph(call(1), 0), single_graph(op, 10)]);
        let bindings::Binding::Call(binding) = &p.functions[0].code[1].step.binding else {
            unreachable!()
        };
        assert!(binding.mapped.is_none());
        assert!(p.functions[0].mapped_root.is_none());
        assert!(p.functions[1].mapped_root.is_none());
    }
}
