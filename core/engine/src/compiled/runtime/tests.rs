//! These programs deliberately have no graph or policy representation.
use super::*;
use serde_json::{json, Value};
use zen_expression::context::EvaluationContext;
use zen_expression::lane::{Column, Columns, Values};

fn compute(src: Slot, dst: Slot, expr: &str, key: &str) -> Step {
    let mut step = Step::compute(
        src,
        dst,
        LaneProgram::standard(expr).unwrap(),
        vec![key.into()],
    );
    step.site = Some(dst);
    step
}
fn body(steps: Vec<Step>) -> Body {
    Body {
        result: steps.last().unwrap().dst,
        steps,
    }
}
fn run(p: &Program, rows: Vec<Value>, trace: bool) -> Run<'static> {
    let data = Data::whole(rows.into_iter().map(Variable::from).collect());
    p.run_sync(
        0,
        data,
        &EvaluationContext::default(),
        Options {
            trace,
            ..Default::default()
        },
    )
}

#[test]
fn linked_columns_retire_after_last_read() {
    let mut a = compute(0, 1, "x + 1", "a");
    let mut b = compute(1, 2, "a * 3", "b");
    a.publish.mode = Write::Patch;
    b.publish.mode = Write::Patch;
    let p = Program::link(vec![body(vec![a, b, compute(2, 3, "b - a", "v")])]);
    let code = &p.functions[0].code;
    assert_eq!(code[0].stages.len(), 2);
    assert!(code[0].release.contains(&0));
    assert!(code[1].release.contains(&2));
    let cols = Columns::new(2).column("x", Column::new(Values::I64(&[3, 7])));
    for trace in [false, true] {
        let r = p.run_sync(
            0,
            Data::input(&cols),
            &EvaluationContext::default(),
            Options {
                trace,
                ..Default::default()
            },
        );
        assert!(r.failures.iter().all(Option::is_none));
        assert_eq!(r.data.row(0).to_value(), json!({"v":8}));
        assert_eq!(r.data.row(1).to_value(), json!({"v":16}));
        if trace {
            assert_eq!(
                r.events[0].iter().map(|e| e.site).collect::<Vec<_>>(),
                vec![1, 2, 3]
            );
        }
    }
}

#[test]
fn three_map_frames_keep_parent_and_item_coordinates() {
    use inspect::ColumnEvent::Domain as Movement;
    let mut functions = Vec::new();
    for (i, key) in ["groups", "orders", "items"].into_iter().enumerate() {
        let mut call = Step::new(0, 1, Op::Call(i + 1));
        call.site = Some(i);
        call.map = Some(Map {
            path: key.into(),
            ..Default::default()
        });
        call.publish.path = Some(key.into());
        functions.push(body(vec![call]));
    }
    functions.push(body(vec![compute(0, 1, "(p ?? 0) * 2", "amount")]));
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
            result.data.row(0).to_value(),
            json!({"groups":[{"orders":[{"items":[{"amount":8},{"amount":4},{"amount":0}]},{"items":[]}]},{"orders":[]}]})
        );
        assert_eq!(result.data.row(1).to_value(), json!({"groups":[]}));
        assert_eq!(
            result.data.row(3).to_value(),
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
        let mut s = Step::new(0, dst, Op::Call(1));
        s.site = Some(dst);
        s
    };
    for (expr, reuse) in [("price * 2", true), ("rand(100)", false)] {
        let p = Program::link(vec![
            body(vec![sibling(1), sibling(2)]),
            body(vec![compute(0, 1, expr, "out")]),
        ]);
        assert_eq!(p.functions[0].code[1].reuse.is_some(), reuse);
        for trace in [false, true] {
            let r = run(&p, vec![json!({"price":5})], trace);
            assert!(r.failures[0].is_none());
            assert_eq!(r.laned, if reuse { 1 } else { 2 });
            if trace {
                assert_eq!(r.events[0][1].facts[0].reused, reuse);
                assert_eq!(r.events[0][1].facts[0].children.len(), 1);
            }
        }
    }
    let mut rewrite = compute(0, 0, "price + 1", "price");
    rewrite.publish.mode = Write::Patch;
    let p = Program::link(vec![
        body(vec![sibling(1), rewrite, sibling(2)]),
        body(vec![compute(0, 1, "price*2", "out")]),
    ]);
    assert_eq!(
        run(&p, vec![json!({"price":5})], true)
            .data
            .row(0)
            .to_value(),
        json!({"out":12})
    );
}

#[test]
fn branch_masks_reconverge_in_caller_order() {
    for first in [true, false] {
        let mut branch = Step::new(
            0,
            1,
            Op::Choose(Choice {
                tests: vec![
                    Test::Expr(LaneProgram::standard("x > 0").unwrap()),
                    Test::Always,
                ],
                first,
                suppress: false,
                values: vec![],
                invalid_values: vec![],
                output: None,
            }),
        );
        branch.site = Some(0);
        let arm = |i, dst, key| {
            let mut s = compute(1, dst, "x + 1", key);
            s.src = Source::Join(vec![Edge {
                rank: 0,
                slot: 1,
                arm: Some(i),
            }]);
            s
        };
        let mut output = Step::new(2, 4, Op::Copy);
        output.src = Source::Ending(vec![2.into(), 3.into()]);
        let p = Program::link(vec![body(vec![
            branch,
            arm(0, 2, "p"),
            arm(1, 3, "q"),
            output,
        ])]);
        let r = run(
            &p,
            vec![json!({"x":2}), json!({"x":-5}), json!({"x":8})],
            true,
        );
        assert_eq!(
            r.data.row(0).to_value(),
            if first {
                json!({"p":3})
            } else {
                json!({"p":3,"q":3})
            }
        );
        assert_eq!(r.data.row(1).to_value(), json!({"q":-4}));
        assert_eq!(
            r.data.row(2).to_value(),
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
    let mut alias = compute(0, 1, "customer", "copy");
    alias.publish.mode = Write::Assign;
    alias.expose.push("customer".into());
    let mut update = compute(1, 2, "n + 3", "copy.score");
    update.publish.mode = Write::Assign;
    let p = Program::link(vec![body(vec![
        alias,
        update,
        compute(2, 3, "customer.score", "observed"),
    ])]);
    let shared = Variable::from(json!({"customer":{},"n":4}));
    let r = p.run_sync(
        0,
        Data::whole(vec![shared.clone(), shared.clone()]),
        &EvaluationContext::default(),
        Options {
            trace: true,
            ..Default::default()
        },
    );
    assert_eq!(r.data.row(0).to_value(), json!({"observed":7}));
    assert_eq!(
        r.events[0][0].output.to_value(),
        json!({"customer":{},"n":4,"copy":{}})
    );
    assert_eq!(shared.to_value(), json!({"customer":{},"n":4}));
}

#[test]
fn depth_is_checked_before_child_entry() {
    let p = Program::link(vec![body(vec![Step::new(0, 1, Op::Call(0))])]);
    let r = p.run_sync(
        0,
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
    let mut visible = Step::new(0, 2, Op::Call(1));
    visible.site = Some(2);
    let p = Program::link(vec![
        body(vec![Step::new(0, 1, Op::Call(1)), visible]),
        body(vec![compute(0, 1, "price * 2", "value")]),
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
        0,
        1,
        Op::Choose(Choice {
            tests: vec![Test::Expr(LaneProgram::standard("x > 0").unwrap())],
            first: true,
            suppress: false,
            values: vec![],
            invalid_values: vec![],
            output: None,
        }),
    );
    let mut arm = Step::new(1, 2, Op::Copy);
    arm.src = Source::Join(vec![Edge {
        rank: 0,
        slot: 1,
        arm: Some(0),
    }]);
    let mut patch = compute(2, 2, "x + 1", "y");
    patch.publish.mode = Write::Patch;
    let p = Program::link(vec![body(vec![
        predicate,
        arm,
        patch,
        compute(2, 3, "y + 1", "z"),
    ])]);
    let r = run(&p, vec![json!({"x":1}), json!({"x":-1})], true);
    assert_eq!(r.data.row(0).to_value(), json!({"z":3}));
    assert_eq!(r.events[0].len(), 2);
    assert!(r.events[1].is_empty());
}

#[test]
fn list_default_is_distinct_from_an_invalid_receiver() {
    let mut mapped = compute(0, 1, "x + 1", "value");
    mapped.select = Some(Selector::List {
        path: "items".into(),
        empty: true,
        fields: vec![],
        program: LaneProgram::standard("items ?? []").unwrap(),
    });
    mapped.map = Some(Map::default());
    mapped.publish.path = Some("out".into());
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
    assert_eq!(r.data.row(0).to_value(), json!({"out":[]}));
    assert_eq!(r.data.row(2).to_value(), json!({"out":[]}));
    assert_eq!(r.data.row(3).to_value(), json!({"out":[{"value":4}]}));
}

#[test]
fn writes_to_a_gate_are_visible_before_the_next_step() {
    let mut clear = compute(0, 0, "null", "x");
    let mut mark = compute(0, 0, "1", "marker");
    for op in [&mut clear, &mut mark] {
        op.gate = Some("x".into());
        op.publish.mode = Write::Patch;
    }
    let p = Program::link(vec![body(vec![clear, mark])]);
    assert_eq!(p.functions[0].code.len(), 2);
    for trace in [false, true] {
        let r = run(&p, vec![json!({"x":1})], trace);
        assert!(r.data.row(0).to_value().get("marker").is_none());
    }
}

#[test]
fn demand_is_shared_per_activation_and_distinct_per_mapped_item() {
    let mut call = Step::new(0, 1, Op::Call(1));
    call.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    call.publish.path = Some("items".into());
    let mut writer = compute(0, 0, "x + 1", "x");
    writer.publish.mode = Write::Assign;
    let p = Program::link(vec![
        body(vec![call]),
        body(vec![Step::new(0, 0, Op::Demand(vec![2, 2]))]),
        body(vec![writer]),
    ]);
    let r = run(&p, vec![json!({"items":[{"x":1},{"x":7}]})], true);
    assert_eq!(r.data.row(0).to_value(), json!({"items":[{"x":2},{"x":8}]}));
}

#[test]
fn patch_dependencies_read_the_published_object() {
    let mut a = compute(0, 0, "delta", "a");
    let mut b = compute(0, 0, "a", "snapshot");
    a.publish.mode = Write::Patch;
    b.publish.mode = Write::Patch;
    let p = Program::link(vec![body(vec![a.clone(), b.clone()])]);
    for trace in [false, true] {
        let r = run(
            &p,
            vec![json!({"a":{"base":1},"delta":{"change":2}})],
            trace,
        );
        assert_eq!(
            r.data.row(0).to_value()["snapshot"],
            json!({"base":1,"change":2})
        );
    }
    for step in [&mut a, &mut b] {
        step.map = Some(Map {
            path: "items".into(),
            ..Default::default()
        });
    }
    let p = Program::link(vec![body(vec![a, b])]);
    assert_eq!(p.functions[0].code.len(), 2);
}

#[test]
fn a_scalar_ancestor_blocks_the_same_writes_in_both_layouts() {
    let mut step = compute(0, 0, "42", "a.b");
    step.publish.mode = Write::Assign;
    let p = Program::link(vec![body(vec![step])]);
    let cols = Columns::new(1).column("a", Column::new(Values::I64(&[7])));
    for data in [Data::input(&cols), Data::whole(vec![json!({"a":7}).into()])] {
        let r = p.run_sync(0, data, &EvaluationContext::default(), Options::default());
        assert!(r.failures[0].is_none());
        assert_eq!(r.data.row(0).to_value(), json!({"a":7}));
    }
    let r = run(&p, vec![json!({"a":null}), json!({})], true);
    assert_eq!(r.data.row(0).to_value(), json!({"a":null}));
    assert_eq!(r.data.row(1).to_value(), json!({"a":{"b":42}}));
}

#[test]
fn selected_calls_and_loop_bodies_bind_their_callers_history() {
    let mut remember = Step::new(0, 1, Op::Copy);
    remember.remember = Some("input".into());
    let split = Step::new(
        1,
        2,
        Op::Choose(Choice {
            tests: vec![Test::Expr(LaneProgram::standard("ok").unwrap())],
            first: true,
            suppress: false,
            values: vec![],
            invalid_values: vec![],
            output: None,
        }),
    );
    let mut select = Step::new(2, 3, Op::Call(1));
    select.src = Source::Join(vec![Edge {
        rank: 0,
        slot: 2,
        arm: Some(0),
    }]);
    select.history = true;
    select.select = Some(Selector::Expr(
        LaneProgram::standard("$nodes.input.customer").unwrap(),
    ));
    let mut mapped = compute(3, 4, "x + $nodes.input.rate", "price");
    mapped.history = true;
    mapped.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    mapped.publish.path = Some("items".into());
    let p = Program::link(vec![
        body(vec![remember, split, select, mapped]),
        body(vec![Step::new(0, 1, Op::Copy)]),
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
        r.data.row(1).to_value(),
        json!({"items":[{"price":4},{"price":7}]})
    );
}

#[test]
fn a_blocked_assignment_cannot_be_forwarded_as_a_successful_write() {
    let mut assign = compute(0, 0, "42", "a.b");
    let mut read = compute(0, 0, "a.b ?? 0", "observed");
    for op in [&mut assign, &mut read] {
        op.publish.mode = Write::Assign;
    }
    let p = Program::link(vec![body(vec![assign, read])]);
    let cols = Columns::new(1).column("a", Column::new(Values::I64(&[7])));
    for trace in [false, true] {
        for data in [Data::input(&cols), Data::whole(vec![json!({"a":7}).into()])] {
            let r = p.run_sync(
                0,
                data,
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
            );
            assert!(r.failures[0].is_none());
            assert_eq!(r.data.row(0).to_value(), json!({"a":7,"observed":0}));
        }
    }
}

#[test]
fn private_locals_do_not_cross_demand_boundaries() {
    let mut writer = compute(0, 0, "work = n * 2; work", "amount");
    let mut use_it = compute(0, 0, "work + amount", "total");
    for op in [&mut writer, &mut use_it] {
        op.publish.mode = Write::Assign;
    }
    let p = Program::link(vec![
        body(vec![Step::new(0, 0, Op::Demand(vec![1])), use_it]),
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
            r.data.row(0).to_value(),
            json!({"n":5,"work":7,"amount":10,"total":17})
        );
        assert_eq!(
            r.data.row(1).to_value(),
            json!({"n":13,"work":3,"amount":26,"total":29})
        );
    }
}

#[test]
fn a_terminal_arm_suppresses_later_faults_only_for_its_rows() {
    let split = Step::new(
        0,
        1,
        Op::Choose(Choice {
            tests: vec![Test::Expr(LaneProgram::standard("ready").unwrap())],
            first: true,
            suppress: false,
            values: vec![],
            invalid_values: vec![],
            output: None,
        }),
    );
    let mut done = Step::new(1, 2, Op::Copy);
    done.src = Source::Join(vec![Edge {
        rank: 0,
        slot: 1,
        arm: Some(0),
    }]);
    done.terminal = true;
    let mut finish = Step::new(2, 4, Op::Copy);
    finish.src = Source::Ending(vec![2.into(), 3.into()]);
    let p = Program::link(vec![body(vec![
        split,
        done,
        Step::new(1, 3, Op::Fail("late".into())),
        finish,
    ])]);
    let r = run(
        &p,
        vec![json!({"ready":false}), json!({"ready":true})],
        false,
    );
    assert!(r.failures[0].is_some());
    assert!(r.failures[1].is_none());
    assert_eq!(r.data.row(1).to_value(), json!({"ready":true}));
}

#[test]
fn mapped_chains_share_one_domain_only_for_independent_receivers() {
    let member = |expr: &str, key: &str| {
        let mut step = compute(0, 0, expr, key);
        step.publish.mode = Write::Assign;
        step.map = Some(Map {
            path: "cart.items".into(),
            name: Some("item".into()),
            owner: Some(("cart".into(), "cart".into())),
            singleton: true,
            ..Default::default()
        });
        step
    };
    let program = Program::link(vec![body(vec![
        member("item.n + cart.k", "item.cost"),
        member("item.cost * 2", "item.total"),
    ])]);
    assert_eq!(program.functions[0].code[0].stages.len(), 2);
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
                0,
                data,
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
            );
            assert!(result.failures.iter().all(Option::is_none));
            assert_eq!(inspect::instructions().len(), if shared { 2 } else { 1 });
            let first = result.data.row(0).to_value();
            assert_eq!(
                first["cart"]["items"][0],
                json!({"n":3,"cost":5,"total":10})
            );
            assert_eq!(
                first["cart"]["items"][1]["total"],
                if shared { 10 } else { 12 }
            );
            assert_eq!(result.data.row(1).to_value()["cart"]["items"], json!([]));
            if shared {
                assert_eq!(first["copy"]["total"], 10);
            } else {
                assert!(result.data.read("cart.items").records().is_some());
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
    first.site = Some(11);
    let mut second = member("item.n == 0 ? 1 + {} : item.cost", "item.total");
    second.site = Some(12);
    let faults = Program::link(vec![body(vec![first, second])]);
    assert_eq!(faults.functions[0].code[0].stages.len(), 2);
    for trace in [false, true] {
        let data = Data::one(
            "cart.items".into(),
            crate::compiled::leaf::Leaf::Any(Rc::from([Variable::from(json!([{"n":0},{"n":1}]))])),
        );
        inspect::record();
        let result = faults.run_sync(
            0,
            data,
            &EvaluationContext::default(),
            Options {
                trace,
                ..Default::default()
            },
        );
        assert_eq!(inspect::instructions().len(), 1);
        assert_eq!(result.failures[0].as_ref().unwrap().site, Some(11));
    }
    let owner = Program::link(vec![body(vec![member("item.cart.k", "item.cost")])]);
    let row = json!({"cart":{"items":[{"cart":{"k":7}},{"n":3}],"k":9}});
    let result = run(&owner, vec![row], true);
    assert_eq!(
        result.data.row(0).to_value()["cart"]["items"],
        json!([{"cart":{"k":7},"cost":7},{"n":3,"cost":9}])
    );
}

fn member_writer(expr: &str, key: &str) -> Step {
    let mut step = compute(0, 0, expr, key);
    step.publish.mode = Write::Assign;
    step.observe = Some(vec!["item.n".into()]);
    step.map = Some(Map {
        path: "cart.items".into(),
        name: Some("item".into()),
        owner: Some(("cart".into(), "cart".into())),
        singleton: true,
        ..Map::default()
    });
    step
}

#[test]
fn demanded_member_writes_reach_open_items_and_pack_unrelated_lists() {
    use inspect::ColumnEvent::Domain;

    let mut choice = member_writer("item.n", "item.answer");
    choice.op = Op::Choose(Choice {
        tests: vec![
            Test::Expr(LaneProgram::standard("item.n > 2").unwrap()),
            Test::Always,
        ],
        first: true,
        suppress: false,
        values: vec![
            Some(LaneProgram::standard("item.doubled + 1").unwrap()),
            Some(LaneProgram::standard("0").unwrap()),
        ],
        invalid_values: vec![],
        output: Some("item.answer".into()),
    });
    choice.expose.push("cart.items".into());
    choice.needs.push(Need {
        any: vec![Condition::Hit(0)],
        targets: vec![1, 2],
    });
    let mut other = member_writer("item.n + 1", "item.next");
    other.map.as_mut().unwrap().path = "cart.other".into();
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
            0,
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
            run.data.row(0).to_value()["cart"]["items"],
            json!([{"n":1,"answer":0}])
        );
        let out = run.data.row(1).to_value();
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
    step.gate = Some("active".into());
    let p = Program::link(vec![
        body(vec![Step::new(0, 0, Op::Demand(vec![1]))]),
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
            0,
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
            let out = run.data.row(row).to_value();
            assert_eq!(out["cart"]["items"][0]["n"], expected);
            assert_eq!(out["cart"]["items"][0]["cold"], cold.to_value());
        }
        assert_eq!(run.data.row(3).to_value()["hidden"][0]["n"], 6);
        assert_eq!(item.to_value()["n"], 4);
    }
}

#[test]
fn prior_alias_reads_see_ordered_member_commits_including_native_any_children() {
    use zen_expression::lane::Dictionary;
    let mut alias = compute(0, 0, "cart.items[0]", "first");
    alias.publish.mode = Write::Assign;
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
            0,
            Data::input(&columns),
            &EvaluationContext::default(),
            Options {
                trace,
                ..Options::default()
            },
        );
        assert!(run.failures[0].is_none());
        let out = run.data.row(0).to_value();
        assert_eq!(out["cart"]["items"], json!([{"n":4},{"n":5}]));
        assert_eq!(out["first"]["n"], 4);
        assert_eq!(items[0].to_value()["n"], 3);
    }
}

#[test]
fn projected_nested_values_remain_live_across_direct_and_descendant_writes() {
    for expression in ["cart.items[0].addr", "cart.items[len(cart.items) - 1].addr"] {
        let mut selected = compute(0, 0, expression, "copy");
        selected.publish.mode = Write::Assign;
        let p = Program::link(vec![body(vec![
            selected,
            member_writer("item.n * 2", "item.total"),
            member_writer("item.n + 1", "item.addr.n"),
        ])]);
        assert!(p.functions[0].code.iter().all(|op| op.stages.is_empty()));
        let lists: [Variable; 1] = [json!([{"n":3,"addr":{"n":1}}]).into()];
        let columns = Columns::new(1).column("cart.items", Column::new(Values::Any(&lists)));
        for trace in [false, true] {
            let run = p.run_sync(
                0,
                Data::input(&columns),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Options::default()
                },
            );
            assert!(run.failures[0].is_none());
            let out = run.data.row(0).to_value();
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
        let mut op = compute(0, 0, expr, "item.rate");
        op.publish.mode = Write::Assign;
        op.map = Some(Map {
            path: "cart.items".into(),
            name: Some("item".into()),
            owner: Some(("cart".into(), "cart".into())),
            singleton: true,
            ..Default::default()
        });
        Program::link(vec![body(vec![op])])
    };
    let row = json!({"cart":{"items":[null,{"n":3},null,{"n":4}]}});
    let safe = program("item == null ? 0 : 12 / item.n");
    let r = run(&safe, vec![row.clone()], true);
    assert!(r.failures[0].is_none());
    assert_eq!(
        r.data.row(0).to_value(),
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
        assert_eq!(r.data.row(1).to_value(), json!({"cart":{"items":null}}));
    }
}

#[test]
fn an_invalid_later_assertion_does_not_replace_an_earlier_fault() {
    let checks = Assertion {
        tests: vec![
            Ok(LaneProgram::standard("10 / n > 1").unwrap()),
            Err("invalid condition".into()),
        ],
        reduce: vec![Reduce::Input(0), Reduce::Input(1), Reduce::All],
        output: "ok".into(),
    };
    let p = Program::link(vec![body(vec![Step::new(0, 1, Op::Assert(checks))])]);
    let r = run(&p, vec![json!({"n":0}), json!({"n":5})], false);
    assert_eq!(r.failures[0].as_ref().unwrap().stage, 0);
    assert_eq!(r.failures[1].as_ref().unwrap().stage, 1);
}

#[test]
fn shredding_keeps_repeated_object_identity_inside_one_request() {
    let row = Variable::from(json!({"original":{"price":3}}));
    row.dot_insert("alias", row.dot("original").unwrap());
    let inputs = vec![row.clone(), row.clone()];
    let mut write = compute(0, 0, "price ?? 7", "alias.price");
    write.publish.mode = Write::Assign;
    let program = Program::link(vec![body(vec![
        write,
        compute(0, 1, "original.price", "observed"),
    ])]);
    for rows in [&inputs[..1], &inputs[..]] {
        let boundary = crate::compiled::input::policy(rows);
        let columns = boundary.columns();
        let r = program.run_sync(
            0,
            Data::input(&columns),
            &EvaluationContext::default(),
            Options::default(),
        );
        assert_eq!(r.data.row(0).to_value(), json!({"observed":7}));
        assert_eq!(row.to_value()["original"]["price"], 3);
    }
}

#[test]
fn a_literal_projection_promotes_missing_fields_only_in_the_constructed_item() {
    let mut call = Step::new(0, 1, Op::Call(1));
    call.site = Some(0);
    call.select = Some(Selector::List {
        path: "items".into(),
        empty: true,
        fields: vec![("x".into(), "missing".into())],
        program: LaneProgram::standard("map(items ?? [], {x: #.missing})").unwrap(),
    });
    call.map = Some(Map::default());
    call.publish.path = Some("out".into());
    let mut identity = Step::new(0, 1, Op::Copy);
    identity.site = Some(1);
    let p = Program::link(vec![body(vec![call]), body(vec![identity])]);
    for trace in [false, true] {
        let r = run(
            &p,
            vec![json!({"items":[{},{"missing":null},{"missing":1},{}]})],
            trace,
        );
        assert!(r.failures[0].is_none());
        let expected = json!([{"x":null},{"x":null},{"x":1},{"x":null}]);
        assert_eq!(r.data.row(0).to_value(), json!({"out":expected}));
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
fn lane_decides_when_an_irregular_receiver_faults() {
    let rows = vec![
        json!({"items":[{"x":1}]}),
        json!({"items":[null]}),
        json!({"items":[7]}),
        json!({"items":[[]]}),
        json!({"items":[{"x":9}]}),
    ];
    for (expr, bad) in [("x", true), ("x.foo", false), ("false ? x : 1", false)] {
        let mut step = compute(0, 1, expr, "v");
        step.map = Some(Map {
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
                assert_eq!(r.data.row(4).to_value(), json!([{"v":9}]));
            }
        }
    }
    for (expr, bad) in [("x", true), ("x.y", false)] {
        let mut step = Step::new(0, 1, Op::Copy);
        step.select = Some(Selector::Path(LaneProgram::standard(expr).unwrap()));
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
    let mut a = compute(0, 1, "seed", "new.a");
    let mut b = compute(1, 2, "null", "new.b");
    a.publish.mode = Write::Patch;
    b.publish.mode = Write::Patch;
    let p = Program::link(vec![body(vec![a, b])]);
    assert_eq!(p.functions[0].code[0].stages.len(), 2);
    for sibling in [false, true] {
        let mut cols = Columns::new(1).column("seed", Column::new(Values::I64(&[1])));
        let mut expected = json!({"seed":1,"new":{"a":1}});
        if sibling {
            cols = cols.column("new.c", Column::new(Values::I64(&[8])));
            expected["new"]["c"] = json!(8);
        }
        for trace in [false, true] {
            let r = p.run_sync(
                0,
                Data::input(&cols),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
            );
            assert!(r.failures[0].is_none());
            assert_eq!(r.data.row(0).to_value(), expected);
        }
    }
}

#[tokio::test]
async fn a_transitive_host_call_stops_at_the_first_failed_item_per_parent() {
    #[derive(Default)]
    struct Counter(Vec<Value>);
    impl Host for Counter {
        fn invoke(&mut self, _: usize, request: External) -> Pending<'_> {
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
    let mut call = Step::new(0, 1, Op::Call(1));
    call.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    let p = Program::link(vec![
        body(vec![call]),
        body(vec![Step::new(0, 1, Op::Call(2))]),
        body(vec![Step::new(0, 1, Op::Host(0))]),
    ]);
    for trace in [false, true] {
        let mut host = Counter::default();
        let input = Data::whole(vec![
            json!({"items":[{"id":"a0"},{"id":"a1"}]}).into(),
            json!({"items":[{"id":"b0"},{"id":"b1"}]}).into(),
        ]);
        let r = p
            .run(
                0,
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
        assert_eq!(r.data.row(1).to_value(), json!([{"id":"b0"},{"id":"b1"}]));
    }
}

#[tokio::test]
async fn opaque_writes_reach_siblings_without_modifying_the_native_input() {
    struct Writer;
    impl Host for Writer {
        fn invoke(&mut self, _: usize, request: External) -> Pending<'_> {
            request.input.dot_insert("base.rate", json!(9).into());
            Box::pin(async { Ok((Variable::empty_object(), None)) })
        }
    }
    let p = Program::link(vec![body(vec![
        Step::new(0, 1, Op::Host(0)),
        compute(0, 2, "base.rate", "observed"),
    ])]);
    let input = Columns::new(1).column("base.rate", Column::new(Values::I64(&[-1])));
    for trace in [false, true] {
        let r = p
            .run(
                0,
                Data::input(&input),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
                &mut Writer,
            )
            .await;
        assert_eq!(r.data.row(0).to_value(), json!({"observed":9}));
        assert_eq!(input.row(0).to_value(), json!({"base":{"rate":-1}}));
    }
}

#[test]
fn a_failed_item_prevents_later_draws_on_the_same_parent() {
    use zen_expression::context::Pinned;
    let mut step = compute(0, 1, "x > 0 ? rand(100) : 0", "result");
    step.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    let Op::Compute(c) = &step.op else {
        unreachable!()
    };
    let site = c
        .program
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
                0,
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
            program: expr.clone(),
            outputs: vec!["item.rate".into()],
        }),
        Op::Choose(Choice {
            tests: vec![Test::Expr(expr.clone())],
            first: true,
            suppress: false,
            values: vec![Some(value.clone())],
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
        let mut step = Step::new(0, 0, op);
        step.publish.mode = Write::Assign;
        step.map = Some(Map {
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
                0,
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
        compute(0, 1, "x + 1", "v"),
        compute(1, 2, "v * 2", "v"),
        compute(2, 3, "v + (x ?? 10)", "answer"),
    ])]);
    let cols = Columns::new(2).column("x", Column::new(Values::I64(&[1, 4])));
    inspect::record_columns();
    let r = p.run_sync(
        0,
        Data::input(&cols),
        &EvaluationContext::default(),
        Options::default(),
    );
    assert!(r.failures.iter().all(Option::is_none));
    assert_eq!(r.data.row(1).to_value(), json!({"answer":20}));
    assert_eq!(
        inspect::columns(),
        vec![
            Bind("x".into(), 0),
            Issue {
                reads: vec![0],
                writes: vec![1],
                rows: 2
            },
            Retire(0),
            Issue {
                reads: vec![1],
                writes: vec![2],
                rows: 2
            },
            Retire(1),
            Issue {
                reads: vec![2, 3],
                writes: vec![4],
                rows: 2
            },
            Retire(2),
            Retire(3),
            Publish(1),
        ]
    );
}

#[test]
fn a_fault_removes_only_its_rows_from_following_issues() {
    use inspect::ColumnEvent::*;
    let p = Program::link(vec![body(vec![
        compute(0, 1, "divisor == 0 ? 1 + {} : divisor", "v"),
        compute(1, 2, "v == 4 ? 1 + {} : v", "answer"),
    ])]);
    for divisors in [[0, 4, 2], [0, 0, 0]] {
        let cols = Columns::new(3).column("divisor", Column::new(Values::I64(&divisors)));
        inspect::record_columns();
        let r = p.run_sync(
            0,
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
            assert_eq!(sites, vec![Some(1); 3]);
            assert_eq!(issued, [3]);
        } else {
            assert_eq!(sites, [Some(1), Some(2), None]);
            assert_eq!(issued, [3, 2]);
            assert_eq!(r.data.row(2).to_value(), json!({"answer":2}));
        }
    }
}

#[test]
fn sparse_overwrite_reinserts_after_the_surviving_fields() {
    let mut clear = compute(0, 0, "flag ? null : 3", "x");
    clear.publish.mode = Write::Patch;
    let mut append = compute(0, 0, "4", "y");
    append.publish.mode = Write::Assign;
    let mut restore = compute(0, 0, "x ?? 5", "x");
    restore.publish.mode = Write::Assign;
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
            0,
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
            actual.data.row(i).to_string(),
            reference.data.row(i).to_string()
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
    assert_eq!(actual.data.row(0).to_value()["x"], 5);
    assert_eq!(actual.data.row(1).to_value()["x"], 3);
}

#[test]
fn guard_a_dynamic_receiver_before_forwarding() {
    let mut assign = compute(0, 0, "42", "a.b");
    let mut read = compute(0, 0, "a.b ?? 0", "answer");
    for op in [&mut assign, &mut read] {
        op.publish.mode = Write::Assign;
    }
    let p = Program::link(vec![body(vec![assign, read])]);
    for field in ["a.seed", "a", "a.seed"] {
        let cols = Columns::new(1).column(field, Column::new(Values::I64(&[7])));
        inspect::record_columns();
        let r = p.run_sync(
            0,
            Data::input(&cols),
            &EvaluationContext::default(),
            Options::default(),
        );
        let log = inspect::columns();
        assert_eq!(log.is_empty(), field == "a");
        assert_eq!(
            r.data.row(0).to_value()["answer"],
            if field == "a" { 0 } else { 42 }
        );
    }
}

#[test]
fn exact_patch_collision_uses_the_merged_register() {
    use crate::compiled::leaf::Leaf;
    let mut a = compute(0, 1, "delta", "account");
    let mut b = compute(1, 2, "account", "copy");
    a.publish.mode = Write::Patch;
    b.publish.mode = Write::Patch;
    let p = Program::link(vec![body(vec![a, b])]);
    assert_eq!(p.functions[0].code[0].stages.len(), 2);
    for collision in [false, true] {
        let mut data = Data::one("delta".into(), Leaf::Any(Rc::from([json!({"y":2}).into()])));
        if collision {
            data.write(
                "account".into(),
                Leaf::Any(Rc::from([json!({"x":1}).into()])),
            );
        }
        inspect::record_columns();
        let r = p.run_sync(0, data, &EvaluationContext::default(), Options::default());
        let events = inspect::columns();
        assert_eq!(
            r.data.row(0).to_value()["copy"],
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
    let mut a = compute(0, 1, "account", "account");
    let mut b = compute(1, 2, "account", "copy");
    a.publish.mode = Write::Patch;
    b.publish.mode = Write::Patch;
    let p = Program::link(vec![body(vec![a, b])]);
    let original: Variable = json!({"empty":null,"keep":5}).into();
    let data = Data::one("account".into(), Leaf::Any(Rc::from([original.clone()])));
    inspect::record_columns();
    let run = p.run_sync(
        0,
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
    let committed = run.data.row(0).to_value();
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
fn tests_and_table_cells_issue_linked_operands() {
    use lookup::{Cell, Mode, Rule};
    let lane = |s| LaneProgram::standard(s).unwrap();
    let cell = |s, stage| Some(Cell::new(lane(s), stage));
    let columns = Columns::new(2).column("x", Column::new(Values::I64(&[2, -3])));
    let choose = Op::Choose(Choice {
        tests: vec![Test::Expr(lane("x > 0")), Test::Always],
        values: vec![Some(lane("x + 1")), Some(lane("x - 1"))],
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
        let p = Program::link(vec![body(vec![Step::new(0, 1, op)])]);
        inspect::record_columns();
        let r = p.run_sync(
            0,
            Data::input(&columns),
            &EvaluationContext::default(),
            Options::default(),
        );
        assert!(r.failures.iter().all(Option::is_none));
        assert_eq!(r.data.row(0).to_value()["y"], 3);
        assert_eq!(r.data.row(1).to_value()["y"], -4);
        let issued: Vec<_> = inspect::columns()
            .into_iter()
            .filter_map(|event| match event {
                inspect::ColumnEvent::Operand { reads, rows } => Some((reads, rows)),
                _ => None,
            })
            .collect();
        assert_eq!(issued, [(vec![0], 2), (vec![0], 1), (vec![0], 1)]);
    }

    let mut step = Step::new(
        0,
        0,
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
    step.publish.mode = Write::Assign;
    let p = Program::link(vec![body(vec![step])]);
    inspect::record_columns();
    let r = p.run_sync(
        0,
        Data::input(&columns),
        &EvaluationContext::default(),
        Options::default(),
    );
    assert_eq!(r.data.row(0).to_value(), json!({"x":3, "y":6}));
    assert_eq!(inspect::columns().len(), 2);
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
                        Test::Expr(LaneProgram::standard(s).unwrap())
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
    step.site = Some(dst);
    step
}

fn patch(edge: Edge, dst: Slot, expr: &str, key: &str) -> Step {
    let mut step = compute(edge.slot, dst, expr, key);
    step.src = Source::Join(vec![edge]);
    step.publish.mode = Write::Patch;
    step
}

fn joined(edges: Vec<Edge>, dst: Slot) -> Step {
    let mut step = Step::new(0, dst, Op::Copy);
    step.src = Source::Join(edges);
    step
}

fn terminal_join(mut steps: Vec<Step>, mut leaves: Vec<Edge>) -> Program {
    steps[0].inherit = true;
    steps[0].site = Some(1);
    let dst = steps.last().unwrap().dst + 1;
    leaves.reverse();
    let mut output = joined(leaves, dst);
    output.terminal = true;
    output.site = Some(dst);
    let mut finish = Step::new(0, dst + 1, Op::Copy);
    finish.src = Source::Ending(vec![dst.into()]);
    steps.extend([output, finish]);
    Program::link(vec![body(steps)])
}

#[test]
fn independent_switches_share_one_masked_join_including_faults_and_nulls() {
    use inspect::ColumnEvent::*;
    let mut steps = vec![Step::new(0, 1, Op::Copy)];
    let mut leaves = Vec::new();
    for i in 0..12 {
        let dst = 2 + 3 * i;
        let mut choose = split(1, dst, true, &[&format!("x > {i}"), ""]);
        choose.src = Source::Join(vec![Edge {
            rank: i,
            ..1.into()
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
            let mut step = compute(dst, dst + arm + 1, expr, &key);
            step.src = Source::Join(vec![route(dst, arm)]);
            leaves.push(step.dst.into());
            steps.push(step);
        }
    }
    let p = terminal_join(steps, leaves);
    assert!(p.functions[0].flow.is_some());
    assert!(p.functions[0].code[0].branch.is_some());
    let xs: Vec<i64> = (0..70).map(|i| i % 15).collect();
    let input = Columns::new(xs.len()).column("x", Column::new(Values::I64(&xs)));
    for trace in [false, true] {
        let run = || {
            p.run_sync(
                0,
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
        assert!(!log.iter().any(|e| matches!(e, Domain("join groups", _))));
        let reference = crate::compiled::controls::Controls {
            separate_blocks: true,
            ..Default::default()
        }
        .run(run);
        assert_eq!(actual.failures[8].as_ref().unwrap().site, Some(18));
        assert!(actual.data.row(4).to_value().get("shared").is_none());
        for row in 0..xs.len() {
            let fault = |e: &Option<Failure>| e.as_ref().map(|f| (f.site, f.stage));
            assert_eq!(
                fault(&actual.failures[row]),
                fault(&reference.failures[row])
            );
            if actual.failures[row].is_none() {
                assert_eq!(
                    actual.data.row(row).to_string(),
                    reference.data.row(row).to_string()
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
        1,
        2,
        false,
        &tests.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    sw.src = Source::Join(vec![1.into()]);
    let mut steps = vec![Step::new(0, 1, Op::Copy), sw];
    let mut leaves = Vec::new();
    for i in 0..67 {
        let arm = i * 3 % 67;
        let expr = if arm == 1 || arm == 66 {
            "x < 0 ? 1 + {} : x"
        } else {
            "x"
        };
        steps.push(patch(route(2, arm), i + 3, expr, &format!("k{arm}")));
        leaves.push((i + 3).into());
    }
    let p = terminal_join(steps, leaves);
    assert!(p.functions[0].code[0].branch.is_none());
    let xs: Vec<i64> = (-1..67).collect();
    let input = Columns::new(xs.len()).column("x", Column::new(Values::I64(&xs)));
    inspect::record_columns();
    let run = p.run_sync(
        0,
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
    assert_eq!(run.failures[0].as_ref().unwrap().site, Some(48));
    assert_eq!(run.events[0].last().unwrap().site, 48);
    assert_eq!(
        run.events[2].iter().map(|e| e.site).collect::<Vec<_>>(),
        [1, 2, 48, 25, 70]
    );
    for (row, &x) in xs.iter().enumerate().skip(1) {
        assert!(run.failures[row].is_none());
        let value = run.data.row(row);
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
    let mut inner = split(1, 2, true, &["x == 1", ""]);
    inner.src = Source::Join(vec![route(1, 0)]);
    let mut finish = Step::new(0, 9, Op::Copy);
    finish.src = Source::Ending(vec![8.into()]);
    let p = Program::link(vec![body(vec![
        split(0, 1, true, &["x > 0", "x == 0", "x == -1"]),
        inner,
        patch(route(2, 0), 3, "10", "obj.n"),
        patch(route(2, 1), 4, "x == 2 ? 1 + {} : x", "obj.n"),
        joined(vec![3.into(), 4.into()], 5),
        patch(route(1, 3), 6, "x > 0 ? 1 + {} : 0", "bad"),
        joined(vec![6.into(), route(1, 1), 5.into()], 7),
        patch(7.into(), 8, "(obj.n ?? 0) + 1", "answer"),
        finish,
    ])]);
    let input = Columns::new(6)
        .column("x", Column::new(Values::I64(&[1, 0, 2, -1, 3, -2])))
        .column("obj.old", Column::new(Values::I64(&[9; 6])));
    inspect::record_columns();
    let result = p.run_sync(
        0,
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
    assert_eq!(result.failures[2].as_ref().unwrap().site, Some(4));
    assert_eq!(result.failures.iter().flatten().count(), 1);
    for (i, expected) in [
        (0, json!({"x":1,"obj":{"old":9,"n":10},"answer":11})),
        (1, json!({"x":0,"obj":{"old":9},"answer":1})),
        (3, json!({})),
        (4, json!({"x":3,"obj":{"old":9,"n":3},"answer":4})),
        (5, json!({})),
    ] {
        assert_eq!(result.data.row(i).to_value(), expected);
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
        let mut edges = vec![3.into(), 4.into()];
        if reverse {
            edges.reverse();
        }
        let p = Program::link(vec![body(vec![
            split(0, 1, false, &["x > 0", ""]),
            patch(route(1, 0), 2, "x == 1 ? null : 55", "x"),
            patch(2.into(), 3, "1", "left"),
            patch(route(1, 1), 4, "2", "right"),
            joined(edges, 5),
        ])]);
        inspect::record_columns();
        let result = p.run_sync(
            0,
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
                0,
                original.clone(),
                &EvaluationContext::default(),
                Options::default(),
            )
        });
        for i in 0..3 {
            assert_eq!(
                result.data.row(i).to_string(),
                reference.data.row(i).to_string()
            );
        }
        assert!(result.data.read("keep").same(&original.read("keep")));
        assert_eq!(
            result.data.row(2).to_value()["x"],
            if reverse { 55 } else { 2 }
        );
        assert_eq!(
            result.data.row(1).to_value(),
            json!({"x":0,"keep":9,"right":2})
        );
    }
}

#[test]
fn an_explicit_null_is_preserved_on_the_first_live_edge_only() {
    let mut a = compute(1, 2, "null", "v");
    a.src = Source::Join(vec![route(1, 0)]);
    let mut b = compute(1, 3, "10", "v");
    b.src = Source::Join(vec![route(1, 1)]);
    let p = Program::link(vec![body(vec![
        split(0, 1, false, &["x > 0", "x < 2"]),
        a,
        b,
        joined(vec![3.into(), 2.into()], 4),
    ])]);
    let input = Columns::new(3).column("x", Column::new(Values::I64(&[0, 1, 2])));
    inspect::record_columns();
    let r = p.run_sync(
        0,
        Data::input(&input),
        &EvaluationContext::default(),
        Options::default(),
    );
    assert!(inspect::columns()
        .iter()
        .any(|e| matches!(e, inspect::ColumnEvent::Join { fields: 1, .. })));
    assert_eq!(r.data.row(0).to_value(), json!({"v":10}));
    assert_eq!(r.data.row(1).to_value(), json!({}));
    assert_eq!(r.data.row(2).to_value(), json!({"v":null}));
}

#[test]
fn dense_conditional_writers_share_one_projected_environment() {
    use inspect::ColumnEvent::*;
    // A request can reach the same writer from a dependency and a later
    // goal. Both visits share the original activation's visitation bits.
    const DEPTH: usize = 64;
    let mut functions = vec![body(vec![Step::new(0, 0, Op::Demand(vec![1, DEPTH]))])];
    for i in (1..DEPTH).rev() {
        let previous = format!("customer.c{}", i - 1);
        let mut step = Step::new(
            0,
            0,
            Op::Choose(Choice {
                tests: vec![
                    Test::Expr(LaneProgram::standard("customer.n > 1").unwrap()),
                    Test::Always,
                ],
                first: true,
                suppress: false,
                values: ["+", "-"]
                    .into_iter()
                    .map(|op| Some(LaneProgram::standard(&format!("{previous} {op} 1")).unwrap()))
                    .collect(),
                invalid_values: vec![],
                output: Some(format!("customer.c{i}").into()),
            }),
        );
        step.publish.mode = Write::Assign;
        step.site = Some(i);
        step.observe = Some(vec![previous.into()]);
        step.needs.push(Need {
            any: vec![Condition::Hit(0), Condition::Hit(1)],
            targets: vec![functions.len() + 1],
        });
        functions.push(body(vec![step]));
    }
    let mut initial = compute(0, 0, "customer.n", "customer.c0");
    initial.publish.mode = Write::Assign;
    initial.observe = Some(vec!["customer.n".into()]);
    functions.push(body(vec![initial]));
    let program = Program::link(functions);
    let cold: Vec<_> = (0..256).map(|i| format!("customer.unused{i}")).collect();
    let mut columns = Columns::new(2).column("customer.n", Column::new(Values::I64(&[2, 1])));
    for key in &cold {
        columns = columns.column(key, Column::new(Values::I64(&[8, 9])));
    }
    for trace in [false, true] {
        inspect::record_columns();
        let run = program.run_sync(
            0,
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
                Domain("writer kernel fields", n) => assert!(*n <= 3),
                Domain("writer scanned fields", _) => panic!("repeated field scan: {log:?}"),
                _ => {}
            }
        }
        assert_eq!(visits, DEPTH);
        assert_eq!(transfers, DEPTH - 1);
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
            let result = run.data.row(row).to_value();
            assert_eq!(result["customer"]["unused255"], 8 + row);
            for i in 0..DEPTH {
                let expected = seed + direction * i as i64;
                assert_eq!(result["customer"][format!("c{i}")], expected);
                if trace {
                    let event = &run.events[row][i];
                    assert_eq!(event.site, i);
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
            0,
            0,
            Op::Choose(Choice {
                tests: vec![
                    Test::Expr(LaneProgram::standard(&format!("c.b{i} > 0")).unwrap()),
                    Test::Always,
                ],
                first: true,
                suppress: false,
                values: [&x, &y]
                    .into_iter()
                    .map(|path| Some(LaneProgram::standard(path).unwrap()))
                    .collect(),
                invalid_values: vec![],
                output: Some(format!("c.m{i}").into()),
            }),
        );
        choice.publish.mode = Write::Assign;
        choice.site = Some(i);
        choice.observe = Some(vec![x.as_str().into(), y.as_str().into()]);
        for (arm, key) in [&x, &y].into_iter().enumerate() {
            let expr = match (arm, i) {
                (0, _) => format!("c.v + {i}"),
                (_, 0) => "null".to_owned(),
                _ => "c.v * 2".to_owned(),
            };
            let mut writer = compute(0, 0, &expr, key);
            writer.publish.mode = Write::Assign;
            writer.observe = Some(vec!["c.v".into()]);
            writer.site = Some(GROUPS + functions.len());
            choice.needs.push(Need {
                any: vec![Condition::Hit(arm)],
                targets: vec![functions.len()],
            });
            functions.push(body(vec![writer]));
        }
        functions[0].steps.push(choice);
        if i == 0 {
            // Fill the opposite subsets *after* m0. The first three keys
            // now occur in different orders, with further choices to come.
            functions[0]
                .steps
                .push(Step::new(0, 0, Op::Demand(vec![1, 2])));
        }
    }
    let sum = (1..GROUPS)
        .map(|i| format!("c.m{i}"))
        .collect::<Vec<_>>()
        .join(" + ");
    let mut total = compute(0, 0, &sum, "c.total");
    total.observe = Some(vec![]);
    total.publish.mode = Write::Assign;
    functions[0].steps.push(total);
    let program = Program::link(functions);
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
            0,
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
        let mut indexed = 0;
        let mut probes = 0;
        let mut stores = 0;
        let mut imports = 0;
        for event in &log {
            match event {
                WriterInput { keys, rows } => {
                    assert_eq!(*rows, 2);
                    assert_eq!(keys[0].as_ref(), "c.v");
                    assert!(keys.len() <= 2);
                    inputs += keys.len();
                }
                WriterReturn { keys, rows } => {
                    assert_eq!(*rows, 2);
                    assert_eq!(keys.len(), 1);
                    returns += keys.len();
                }
                Domain("writer layout fields", n) => inspected += n,
                Domain("writer indexed fields", n) => indexed += n,
                Domain("writer position probes", n) => probes += n,
                Domain("writer direct stores", n) => stores += n,
                Domain("writer register imports", n) => imports += n,
                Domain("writer kernel fields", n) => assert!(*n <= 3),
                Domain("writer scanned fields", _) => panic!("unexpected full scan: {event:?}"),
                _ => {}
            }
        }
        assert_eq!(inspected, 1 + cold.len() + GROUPS);
        assert_eq!(indexed, 2 + 4 * GROUPS);
        assert_eq!(inputs, 2 * GROUPS + 4);
        assert_eq!(returns, 2 * GROUPS + 2);
        assert_eq!(probes, 12 * GROUPS + 4);
        assert_eq!(stores, 3 * GROUPS + 3);
        assert_eq!(imports, GROUPS - 1);
        let slots = run.data.slots();
        for row in 0..4 {
            let first: Vec<_> = slots
                .iter()
                .skip(inspected)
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
            let result = run.data.row(row).to_value();
            let c = result["c"].as_object().unwrap();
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
                assert_eq!(event.site, 0);
                let operands = &event.facts[0].operands;
                assert_eq!(operands.len(), 1);
                assert_eq!(operands[0].0.as_ref(), expected[0]);
                assert_eq!(operands[0].1.to_value(), c["m0"]);
            }
        }
    }
}

#[test]
fn nested_demand_preserves_sparse_insertion_order_and_explicit_null() {
    use inspect::ColumnEvent::*;
    let mut selected = Step::new(0, 0, Op::Demand(vec![1, 1]));
    selected.gate = Some("keep".into());
    let mut fee = compute(0, 0, "null", "fee");
    fee.publish.mode = Write::Assign;
    fee.observe = Some(vec![]);
    fee.site = Some(10);
    let mut double = compute(0, 0, "v * 2", "res");
    double.publish.mode = Write::Assign;
    double.observe = Some(vec!["v".into()]);
    double.site = Some(20);
    let program = Program::link(vec![
        body(vec![selected]),
        body(vec![Step::new(0, 0, Op::Demand(vec![2])), fee]),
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
        let cold = data.read("cold");
        inspect::record_columns();
        let run = program.run_sync(
            0,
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
        assert!(cold.same(&run.data.read("cold")));
        for target in [1, 2] {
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
        let render = |row| serde_json::to_string(&run.data.row(row)).unwrap();
        assert_eq!(render(0), r#"{"fee":null,"v":1,"cold":4,"keep":1,"res":2}"#);
        assert_eq!(render(1), r#"{"v":2,"cold":5}"#);
        assert_eq!(render(2), r#"{"v":3,"cold":6,"keep":1,"res":6,"fee":null}"#);
        if trace {
            assert!(run.events[1].is_empty());
            assert_eq!(
                run.events[2].iter().map(|e| e.site).collect::<Vec<_>>(),
                [20, 10]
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

    let mut first = Step::new(0, 0, Op::Demand(vec![1]));
    first.gate = Some("first".into());
    let mut member = compute(0, 0, "cap.n * 2", "cap.rate");
    member.observe = Some(vec![]);
    member.publish.mode = Write::Assign;
    member.map = Some(Map {
        path: "caps".into(),
        name: Some("cap".into()),
        singleton: true,
        ..Default::default()
    });
    let program = Program::link(vec![
        body(vec![first, Step::new(0, 0, Op::Demand(vec![1]))]),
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
        let run = program.run_sync(0, data, &EvaluationContext::default(), Options::default());
        let events = inspect::columns();
        assert!(run.failures.iter().all(Option::is_none));
        let visits: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Visit { target: 1, rows } => Some(rows.clone()),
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
        assert!(result.same(&run.data.read("probe.result")));
        let render = |row| serde_json::to_string(&run.data.row(row)).unwrap();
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
    let mut call = Step::new(1, 2, Op::Call(1));
    call.site = Some(2);
    call.src = Source::Join(vec![route(1, 0)]);
    call.publish.path = Some("result.box".into());
    let mut merge = joined(vec![2.into(), 3.into()], 4);
    merge.site = Some(4);
    let program = Program::link(vec![
        body(vec![
            split(0, 1, true, &["x != 0"]),
            call,
            compute(2, 3, "result.box.score", "total"),
        ]),
        body(vec![
            split(0, 1, true, &["x > 0", ""]),
            patch(route(1, 0), 2, "x + 10", "score"),
            patch(route(1, 1), 3, "x - 10", "score"),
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
                    0,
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
                    assert_eq!(run.data.row(row).to_value(), json!({"total":score}));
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
fn a_cached_sibling_never_substitutes_a_different_wave() {
    use crate::compiled::controls::Controls;
    let program = Program::link(vec![
        body(vec![
            Step::new(0, 1, Op::Call(1)),
            Step::new(0, 2, Op::Call(1)),
        ]),
        body(vec![compute(0, 1, "price * 2", "answer")]),
    ]);
    let input = Columns::new(2).column("price", Column::new(Values::I64(&[3, 9])));
    for row_children in [false, true] {
        Controls {
            row_children,
            ..Controls::default()
        }
        .run(|| {
            let run = program.run_sync(
                0,
                Data::input(&input),
                &EvaluationContext::default(),
                Options::default(),
            );
            assert_eq!(run.laned, if row_children { 4 } else { 1 });
            assert_eq!(run.data.row(0).to_value(), json!({"answer":6}));
            assert_eq!(run.data.row(1).to_value(), json!({"answer":18}));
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
        let mut step = compute(0, 1, "x + 1", "result");
        step.map = Some(Map {
            path: "items".into(),
            ordered,
            ..Default::default()
        });
        let program = Program::link(vec![body(vec![step])]);
        let input = Data::one(
            "items".into(),
            Leaf::stitched(vec![list(3), list(100)], Rc::from([(1, 0), (0, 0), (1, 0)])),
        );
        inspect::record_columns();
        let run = program.run_sync(0, input, &EvaluationContext::default(), Options::default());
        assert!(run.failures.iter().all(Option::is_none));
        for (row, x) in [100, 3, 100].into_iter().enumerate() {
            assert_eq!(
                run.data.row(row).to_value(),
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
fn mapped_draws_keep_sparse_ancestors_and_stop_at_a_failed_ordinal() {
    use inspect::ColumnEvent::Domain as Movement;
    use zen_expression::context::Pinned;
    let mut outer = Step::new(0, 1, Op::Call(1));
    outer.map = Some(Map {
        path: "groups".into(),
        ..Default::default()
    });
    let mut inner = Step::new(0, 1, Op::Call(2));
    inner.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    let draw = compute(0, 1, "x > 0 ? rand(100) : 1 + {}", "result");
    let Op::Compute(code) = &draw.op else {
        unreachable!()
    };
    let site = code
        .program
        .program()
        .steps
        .iter()
        .find_map(|s| match &s.op {
            zen_expression::lane::Op::Call { draw, .. } => Some(*draw),
            _ => None,
        })
        .unwrap();
    let program = Program::link(vec![body(vec![outer]), body(vec![inner]), body(vec![draw])]);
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
            0,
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
    let mut step = compute(0, 1, "x + y", "sum");
    step.map = Some(Map {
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
        let output = program.run_sync(0, data, &EvaluationContext::default(), Options::default());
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
            assert_eq!(output.data.row(0).to_value(), json!([{"sum":34}]));
            assert_eq!(output.data.row(1).to_value(), json!([{"sum":6},{"sum":12}]));
            assert_eq!(output.data.row(2).to_value(), json!([{"sum":34}]));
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
    let mut first = Step::new(0, 1, Op::Copy);
    first.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    first.publish.path = Some("items".into());
    let mut second = compute(1, 2, "a + b", "sum");
    second.map = first.map.clone();
    second.publish.mode = Write::Patch;
    second.publish.path = first.publish.path.clone();
    let program = Program::link(vec![body(vec![first, second])]);
    inspect::record_columns();
    let result = program.run_sync(0, input, &EvaluationContext::default(), Options::default());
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
        serde_json::to_string(&result.data.row(0)).unwrap(),
        r#"{"items":[{"a":3,"b":7,"sum":10},{"b":7,"a":3,"sum":10}]}"#
    );
}

#[test]
fn unwrapped_nested_results_retain_offsets_until_consumption() {
    use inspect::ColumnEvent::Domain as Movement;
    let mut outer = Step::new(0, 1, Op::Call(1));
    outer.map = Some(Map {
        path: "groups".into(),
        ..Default::default()
    });
    let mut inner = compute(0, 1, "x + 1", "total");
    inner.map = Some(Map {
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
    assert!(groups.items.read("").records().is_some());
    assert_eq!(result.data.row(0).to_value(), json!([[{"total":5}], []]));
    assert_eq!(result.data.row(1).to_value(), json!([]));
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
    let program = Program::link(vec![body(vec![compute(0, 1, "len(xs ?? [])", "n")])]);
    inspect::record_columns();
    let result = program.run_sync(
        0,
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
        assert_eq!(result.data.row(i).to_value(), json!({"n":n}));
    }
    let both = Program::link(vec![body(vec![compute(0, 1, "len(xs) + xs[0][0].x", "n")])]);
    inspect::record_columns();
    let read = both.run_sync(0, data, &EvaluationContext::default(), Options::default());
    assert_eq!(read.data.row(0).to_value(), json!({"n":5}));
    assert_eq!(read.data.row(2).to_value(), json!({"n":6}));
    assert!(!inspect::columns()
        .iter()
        .any(|e| matches!(e, Movement("list length view", _))));
}

#[test]
fn mapped_patches_keep_records_when_an_item_acquires_a_field() {
    use crate::compiled::leaf::Leaf;
    use inspect::ColumnEvent::Domain as Movement;
    let mut step = compute(0, 1, "x + 1", "n");
    step.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    step.publish = Publish {
        mode: Write::Patch,
        path: Some("items".into()),
    };
    let program = Program::link(vec![body(vec![step])]);
    let source: [Variable; 2] = [json!([{"x":1,"n":2},{"x":4}]).into(), json!([]).into()];
    inspect::record_columns();
    let result = program.run_sync(
        0,
        Data::one("items".into(), Leaf::Any(source.into())),
        &EvaluationContext::default(),
        Options::default(),
    );
    let log = inspect::columns();
    assert!(result.failures.iter().all(Option::is_none));
    assert_eq!(
        log.iter()
            .filter(|e| **e == Movement("list structural replacement", 1))
            .count(),
        2
    );
    assert!(result.data.read("items").records().is_some());
    assert_eq!(
        result.data.row(0).to_value(),
        json!({"items":[{"x":1,"n":2},{"x":4,"n":5}]})
    );
    assert_eq!(result.data.row(1).to_value(), json!({"items":[]}));
}

#[test]
fn fused_member_operands_follow_each_publication_and_each_parent() {
    use inspect::ColumnEvent::*;
    let member = |site: usize, expr: &str, key: &str, reads: &[&str]| {
        let mut step = compute(0, 0, expr, key);
        step.site = Some(site);
        step.observe = Some(reads.iter().copied().map(Key::from).collect());
        step.publish.mode = Write::Assign;
        step.map = Some(Map {
            path: "cart.items".into(),
            name: Some("item".into()),
            singleton: true,
            ..Default::default()
        });
        step
    };
    let p = Program::link(vec![body(vec![
        member(41, "item.n + 1", "item.a", &["item.n", "item.b"]),
        member(42, "item.a * 2", "item.b", &["item.a", "item.b"]),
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
            0,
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
            run.data.row(row).to_value(),
            control.data.row(row).to_value()
        );
        assert_eq!(
            run.events[row].iter().map(|e| e.site).collect::<Vec<_>>(),
            [41, 42]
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
fn masked_observations_match_separate_stages_including_failures_and_empty_arms() {
    use inspect::ColumnEvent::*;
    let mut join = joined(vec![2.into(), 4.into(), 5.into()], 6);
    join.site = Some(6);
    let p = Program::link(vec![body(vec![
        split(0, 1, true, &["x < 0", "x < 8", ""]),
        patch(route(1, 0), 2, "x", "neg"),
        patch(route(1, 1), 3, "x + 1", "a"),
        patch(3.into(), 4, "x == 0 ? 1 + {} : a", "b"),
        patch(route(1, 2), 5, "x > 7 ? 1 + {} : 0", "unreachable"),
        join,
    ])]);
    let input = Columns::new(4).column("x", Column::new(Values::I64(&[1, -1, 0, 7])));
    let evaluate = || {
        p.run_sync(
            0,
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
    assert_eq!(actual.failures[2].as_ref().unwrap().site, Some(4));
    assert_eq!(
        actual.events[2].iter().map(|e| e.site).collect::<Vec<_>>(),
        [1, 3, 4]
    );
    assert_eq!(actual.events[1][0].facts[0].passes, [1, 1, 1]);
    assert_eq!(actual.events[1][0].facts[0].hits, [0]);
    for (events, reference) in actual.events.iter().zip(&expected.events) {
        assert_eq!(events.len(), reference.len());
        for (a, b) in events.iter().zip(reference) {
            assert_ne!(a.site, 5);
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
    let mut call = Step::new(0, 1, Op::Call(1));
    call.site = Some(3);
    let mut calc = compute(0, 1, "x * 2", "out");
    calc.observe = Some(vec![]);
    let p = Program::link(vec![body(vec![call]), body(vec![calc])]);
    let input = Columns::new(2)
        .column("x", Column::new(Values::I64(&[4, 7])))
        .column("cold", Column::new(Values::I64(&[8, 5])));
    inspect::record_columns();
    let run = p.run_sync(
        0,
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
    let mut demand = Step::new(0, 0, Op::Demand(vec![1, 1]));
    demand.gate = Some("selected".into());
    let mut write = compute(0, 0, "amount", "a.n");
    write.publish.mode = Write::Assign;
    write.observe = Some(vec![]);
    let program = Program::link(vec![body(vec![demand]), body(vec![write])]);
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
        let other = data.read("other");
        inspect::record_columns();
        let run = program.run_sync(
            0,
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
            target: 1,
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
        assert!(other.same(&run.data.read("other")));
        for (row, n) in [0, 2, 0, 4].into_iter().enumerate() {
            let value = run.data.row(row);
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
    let mut reader = compute(0, 1, "price.n + 1", "answer");
    reader.site = None;
    let p = Program::link(vec![
        body(vec![
            Step::new(0, 1, Op::Call(1)),
            compute(0, 2, "v = a; v.n = 9; v.n", "changed"),
            Step::new(0, 3, Op::Call(1)),
        ]),
        body(vec![reader]),
    ]);
    let original = Variable::from(json!({"n":3}));
    for shared in [false, true] {
        let a = [original.clone()];
        let price = [if shared {
            original.clone()
        } else {
            original.deep_clone()
        }];
        let columns = Columns::new(1)
            .column("a", Column::new(Values::Any(&a)))
            .column("price", Column::new(Values::Any(&price)));
        for trace in [true, false] {
            inspect::record_columns();
            let r = p.run_sync(
                0,
                Data::input(&columns),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Options::default()
                },
            );
            let events = inspect::columns();
            assert!(r.failures[0].is_none());
            assert_eq!(
                r.data.row(0).to_value()["answer"],
                if shared { 10 } else { 4 }
            );
            assert_eq!(events.contains(&Reuse(1)), !shared, "{events:?}");
            assert_eq!(
                events.contains(&Domain("invalidated child", 1)),
                shared,
                "{events:?}"
            );
            assert_eq!(original.to_value()["n"], 3);
        }
    }
}

#[test]
fn a_read_only_shared_sibling_does_not_order_mutating_child_items() {
    use inspect::ColumnEvent::*;
    let mut call = Step::new(0, 1, Op::Call(1));
    call.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    let p = Program::link(vec![
        body(vec![call]),
        body(vec![Step::new(0, 1, Op::Call(2))]),
        body(vec![compute(0, 1, "v = base; v.n = v.n + 1; v.n", "value")]),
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
                0,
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
                let out = run.data.row(row).to_value();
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
    let mut call = Step::new(0, 1, Op::Call(1));
    call.publish.mode = Write::Patch;
    call.publish.path = Some("out".into());
    let mut update = compute(0, 0, "amount", "a.n");
    update.publish.mode = Write::Assign;
    update.gate = Some("active".into());
    let program = Program::link(vec![
        body(vec![call]),
        body(vec![Step::new(0, 1, Op::Call(2))]),
        body(vec![update, compute(0, 1, "a.n", "observed")]),
    ]);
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
                0,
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
                let out = run.data.row(row).to_value();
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
    let leaf = domain.items.read("");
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
    assert!(reopened.items.read(&deep).same(&leaf));
    assert!(reopened.items.read("group0.value64").same(&leaf));
    let lane = Program::link(vec![body(vec![compute(
        0,
        1,
        "map(items, #.group0.value64 + 1)",
        "plus",
    )])]);
    let mapped = lane.run_sync(
        0,
        input.clone(),
        &EvaluationContext::default(),
        Options::default(),
    );
    assert!(
        mapped.failures.iter().all(Option::is_none),
        "{:?}",
        mapped.failures
    );
    assert_eq!(mapped.data.row(0).to_value(), json!({"plus":[4, 6]}));
    let mut next = compute(0, 1, "group0.value64 * 2", "cost.value");
    next.map = Some(Map {
        path: "items".into(),
        ..Default::default()
    });
    let program = Program::link(vec![body(vec![next])]);
    let result = program.run_sync(
        0,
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
        serde_json::to_string(&list.get(2)).unwrap()
    );
    assert_eq!(
        list.get(0).as_array().unwrap().borrow()[1]
            .dot(&deep)
            .unwrap()
            .to_value(),
        5
    );
    let values = result.data.read("");
    assert_eq!(values.records().unwrap().offsets(), [0, 1, 3, 4, 4]);
    assert_eq!(
        values.get(1).to_value(),
        json!([{"cost":{"value":6}},{"cost":{"value":10}}])
    );
    assert_eq!(values.get(2).to_value(), json!([{"cost":{"value":16}}]));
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
            let program = Program::link(vec![body(vec![compute(0, 1, expr, "out")])]);
            inspect::record_columns();
            let mapped = program.run_sync(
                0,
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
                assert_eq!(mapped.data.row(row).to_value(), json!({"out": expected}));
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
        again.items.read(&DotPath::escape("a.b")).get(0).to_value(),
        9
    );
    assert_eq!(
        again
            .items
            .read(&DotPath::escape(r"a\:b"))
            .get(1)
            .to_value(),
        4
    );
    assert_eq!(again.items.read("a.b").get(0), Variable::Null);
    assert!(again.items.read("a.b").present_at(0));
    assert!(!again.items.read("a.missing").present_at(0));
    let expected = [
        r#"[{"a.b":9,"a\\:b":9,"":9,"middle":9,"a":{"c":9,"b":null}}]"#,
        r#"[{"a.b":4,"a\\:b":4,"":4,"a":{"b":null,"c":4},"middle":4}]"#,
    ];
    let list = input.read("items");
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
        assert!(reopened.items.read("untouched.b").same(&scalar));
        let want = if reverse {
            json!({"old":1})
        } else {
            json!({"old":1,"b":4})
        };
        assert_eq!(list.get(0).to_value()[0]["a"], want);
        assert_eq!(reopened.items.row(0).to_value()["a"], want);
    }
    assert_eq!(root.get(0).to_value(), json!({"old":1}));
}
