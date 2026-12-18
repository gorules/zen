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
            assert_eq!(
                inspect::instructions().len(),
                if trace || shared { 2 } else { 1 }
            );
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
            } else if !trace {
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
