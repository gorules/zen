use super::{FunctionKind, InternalFunction, Op};
use crate::context::{EvaluationContext, Pinned};
use crate::lane::{Binding, Column, Columns, LaneProgram, LaneRunner, Region, Term, Values, Wire};
use crate::Scope;
use serde_json::json;

fn wired(entries: &[&str]) -> LaneProgram {
    let mut region = Region::default();
    for source in entries {
        region.push(
            Term::text(source),
            vec![("xs.n".into(), Wire::Column("y".into()))],
        );
    }
    region.observed().unwrap()
}

fn sources(plan: &LaneProgram) -> Vec<u32> {
    plan.program()
        .steps
        .iter()
        .filter_map(|step| match &step.op {
            Op::Closure(c) => c.source.as_ref().map(|(_, site)| *site),
            _ => None,
        })
        .collect()
}

fn repeated(source: &str) -> [LaneProgram; 2] {
    let entries = [("a", source), ("between", "1"), ("b", source)];
    let mut region = Region::default();
    for (_, text) in entries {
        region.push(Term::text(text), vec![]);
    }
    [
        LaneProgram::compile_many(&entries, false).unwrap(),
        region.observed().unwrap(),
    ]
}

fn call_count(plan: &LaneProgram, target: InternalFunction) -> usize {
    let target = FunctionKind::Internal(target);
    plan.program()
        .steps
        .iter()
        .filter(|step| match &step.op {
            Op::Call { kind, .. } => *kind == target,
            Op::LoadCall(call) => call.kind == target,
            _ => false,
        })
        .count()
}

#[test]
fn repeated_calls_produce_independent_receivers_even_after_scalar_specialization() {
    use std::rc::Rc;

    let context = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    let samples = [Scope::new(json!({"s":"a,b", "words":"a"}).into())];
    let row = Scope::new(
        json!({
            "s":"a,b", "words":["a","b"], "matrix":[[1],[2]], "record":{"k":1}, "gate":true,
        })
        .into(),
    );
    for source in [
        "split(s, ',')",
        "split('a,b', ',')",
        "extract(s, '(a)')",
        "fuzzyMatch(words, 'a')",
        "keys(record)",
        "values(record)",
        "flatten(matrix)",
        "merge(matrix)",
        "map(words, upper(#))",
        "filter(words, # == 'a')",
        "flatMap(matrix, #)",
        "gate ? split(s, ',') : []",
        "absent ?? [1, 2]",
        "[1, 2]",
    ] {
        for program in repeated(source) {
            for plan in [&program, &program.specialize(&samples).unwrap()] {
                for _ in 0..2 {
                    runner.evaluate_many(
                        plan,
                        &context,
                        std::slice::from_ref(&row),
                        None,
                        |_, result| {
                            let out = result.unwrap().unwrap();
                            let first = out[0].as_array().unwrap();
                            let second = out[2].as_array().unwrap();
                            let expected = out[2].to_value();
                            assert!(!second.borrow().is_empty(), "{source}");
                            assert!(!Rc::ptr_eq(&first, &second), "{source}");
                            first.borrow_mut().clear();
                            assert_eq!(out[2].to_value(), expected, "{source}");
                        },
                    );
                }
            }
        }
    }
}

#[test]
fn fresh_outer_merges_keep_their_borrowed_children_on_graph_writes() {
    let scope = Scope::new(json!({"payload":[{"v":1, "child":{"k":2}}]}).into());
    let context = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    for source in ["merge(payload)", "mergeDeep(payload)"] {
        let program = LaneProgram::compile_object(
            &[
                ("a", source),
                ("b", source),
                ("a.z", "5"),
                ("a.child.z", "9"),
            ],
            &[],
        )
        .unwrap();
        for plan in [
            &program,
            &program.specialize(std::slice::from_ref(&scope)).unwrap(),
        ] {
            let out = runner.evaluate_one(plan, &context, &scope).unwrap();
            assert_eq!(
                out.to_value(),
                json!({
                    "a":{"v":1, "z":5, "child":{"k":2, "z":9}},
                    "b":{"v":1, "child":{"k":2, "z":9}}
                })
            );
            assert_eq!(
                scope.base().to_value(),
                json!({"payload":[{"v":1, "child":{"k":2}}]})
            );
        }
    }
}

#[test]
fn native_merges_keep_fresh_parents_and_shared_children_on_bound_writes() {
    let fields = [("k", Column::new(Values::I64(&[2])))];
    let child = Column::new(Values::Struct {
        fields: &fields,
        len: 1,
    });
    let items = [("v", Column::new(Values::I64(&[1]))), ("child", child)];
    let item = Column::new(Values::Struct {
        fields: &items,
        len: 1,
    });
    let payload = Column::new(Values::List {
        offsets: &[0, 1],
        child: (&item).into(),
    });
    let columns = Columns::new(2).column(
        "payload",
        Column::new(Values::Dict {
            keys: &[0, 0],
            values: (&payload).into(),
        }),
    );
    let scopes = [Scope::default(), Scope::default()];
    let context = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    let mut outputs = Vec::new();
    for source in ["merge(payload)", "mergeDeep(payload)"] {
        let many = LaneProgram::compile_many(&[("a", source), ("b", source)], false).unwrap();
        for plan in [&many, &many.specialize_columns(&columns).unwrap()] {
            runner.evaluate_columns_many(
                plan,
                &context,
                &columns,
                &mut outputs,
                |_, _, _| panic!(),
            );
            for row in 0..2 {
                let a = outputs[0].variable(row).unwrap().unwrap();
                let b = outputs[1].variable(row).unwrap().unwrap();
                assert_eq!(a.to_value(), json!({"v":1,"child":{"k":2}}));
                let crate::Variable::Object(parent) = &a else {
                    panic!()
                };
                parent.borrow_mut().insert_str("z", json!(5).into());
                let Some(crate::Variable::Object(child)) = a.dot("child") else {
                    panic!()
                };
                child.borrow_mut().insert_str("z", json!(9).into());
                assert_eq!(b.to_value(), json!({"v":1,"child":{"k":2,"z":9}}));
            }
        }
        let assembled = LaneProgram::compile_object(
            &[
                ("a", source),
                ("b", source),
                ("a.z", "5"),
                ("a.child.z", "9"),
            ],
            &[],
        )
        .unwrap();
        for plan in [&assembled, &assembled.specialize_columns(&columns).unwrap()] {
            let sites: Vec<_> = plan
                .program()
                .read_sites()
                .map(|name| {
                    if name == Some("payload") {
                        Binding::Column(0)
                    } else {
                        Binding::Row
                    }
                })
                .collect();
            runner.evaluate_sites(
                plan,
                &context,
                &scopes,
                &columns,
                &sites,
                None,
                &mut outputs,
                |_, _, _| panic!(),
            );
            for row in 0..2 {
                assert_eq!(
                    outputs
                        .last()
                        .unwrap()
                        .variable(row)
                        .unwrap()
                        .unwrap()
                        .to_value(),
                    json!({
                        "a":{"v":1, "z":5, "child":{"k":2, "z":9}},
                        "b":{"v":1, "child":{"k":2, "z":9}}
                    })
                );
            }
        }
    }
}

#[test]
fn native_reads_keep_disjoint_paths_separate_and_snapshots_detached() {
    use crate::lane::Context;

    let numbers = Column::new(Values::I64(&[1, 2]));
    let list = Column::new(Values::List {
        offsets: &[0, 1, 2],
        child: (&numbers).into(),
    });
    let fields = [("n", list), ("other", list)];
    let data = Column::new(Values::Struct {
        fields: &fields,
        len: 2,
    });
    let columns = Columns::new(2).column("literal..head", data);
    let scopes = [Scope::default(), Scope::default()];
    let context = EvaluationContext::default();
    let wire = || vec![("x".into(), Wire::Column("literal..head".into()))];
    let mut region = Region::default();
    for text in ["x.n", "x.other", "len(x.n ?? [])"] {
        region.push(Term::text(text), wire());
    }
    let plan = region.observed().unwrap();
    let p = plan.program();
    let bound: Vec<_> = p.read_sites().map(|_| Binding::Column(0)).collect();
    let ctx = Context::columnar(p, &scopes, &columns, &bound, 0, &context);
    assert!(ctx.shared.is_empty());
    let mut runner = LaneRunner::new();
    let mut outputs = Vec::new();
    runner.evaluate_columns_many(&plan, &context, &columns, &mut outputs, |_, _, _| panic!());
    outputs[0]
        .variable(0)
        .unwrap()
        .unwrap()
        .as_array()
        .unwrap()
        .borrow_mut()
        .clear();
    assert_eq!(
        outputs[1].variable(0).unwrap().unwrap().to_value(),
        json!([1])
    );
    assert_eq!(outputs[2].variable(0).unwrap().unwrap().to_value(), 1);

    let source = LaneProgram::compile_writes(&[("a", "x ?? '$'"), ("b", "x")], &[]).unwrap();
    let mut region = Region::default();
    region.embed("", &source, 0, wire());
    region.embed("", &source, 1, wire());
    region.push(Term::text("x.n"), wire());
    let plan = region.observed().unwrap();
    assert!(plan.detached_output(0));
    runner.evaluate_columns_many(&plan, &context, &columns, &mut outputs, |_, _, _| panic!());
    outputs[2]
        .variable(0)
        .unwrap()
        .unwrap()
        .as_array()
        .unwrap()
        .borrow_mut()
        .clear();
    let n = |slot: usize| {
        outputs[slot]
            .variable(0)
            .unwrap()
            .unwrap()
            .dot("n")
            .unwrap()
            .to_value()
    };
    assert_eq!(n(0), json!([1]));
    assert_eq!(n(1), json!([]));
}

#[test]
fn dictionary_calls_separate_both_repeated_keys_and_repeated_outputs() {
    use crate::lane::Dictionary;
    use std::rc::Rc;

    let columns = Columns::new(4).column(
        "s",
        Column::new(Values::Dict {
            keys: &[0, 1, 0, 1],
            values: Dictionary::Text {
                offsets: &[0, 3, 6],
                data: "a,bc,d",
                valid: None,
            },
        }),
    );
    let mut runner = LaneRunner::new();
    let mut outputs = Vec::new();
    let context = EvaluationContext::default();
    for program in repeated("split(s, ',')") {
        for plan in [&program, &program.specialize_columns(&columns).unwrap()] {
            assert_eq!(call_count(plan, InternalFunction::Split), 2);
            for _ in 0..2 {
                runner.evaluate_columns_many(
                    plan,
                    &context,
                    &columns,
                    &mut outputs,
                    |_, _, _| panic!(),
                );
                let mut handles = Vec::new();
                for slot in [0, 2] {
                    for row in 0..4 {
                        let value = outputs[slot].variable(row).unwrap().unwrap();
                        let expected = if row % 2 == 0 {
                            json!(["a", "b"])
                        } else {
                            json!(["c", "d"])
                        };
                        assert_eq!(value.to_value(), expected);
                        let array = value.as_array().unwrap();
                        assert!(handles.iter().all(|prior| !Rc::ptr_eq(prior, &array)));
                        handles.push(array);
                    }
                }
                handles[0].borrow_mut().clear();
                assert_eq!(handles[4].borrow().len(), 2);
                assert_eq!(handles[2].borrow().len(), 2);
            }
        }
    }
}

#[test]
fn scalar_consumers_still_share_and_repeated_reads_preserve_input_identity() {
    let context = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    let rows = [Scope::new(json!({"s":"a,b", "items":[1, 2]}).into())];
    for (source, kind, expected) in [
        ("upper(s)", InternalFunction::Upper, json!("A,B")),
        ("len(split(s, ','))", InternalFunction::Len, json!(2)),
        (
            "fuzzyMatch(upper(s), 'A,B')",
            InternalFunction::FuzzyMatch,
            json!(1),
        ),
    ] {
        for program in repeated(source) {
            for plan in [&program, &program.specialize(&rows).unwrap()] {
                assert_eq!(call_count(plan, kind), 1, "{source}");
                runner.evaluate_many(plan, &context, &rows, None, |_, result| {
                    let out = result.unwrap().unwrap();
                    assert_eq!(out[0].to_value(), expected);
                    assert_eq!(out[2].to_value(), expected);
                });
            }
        }
    }
    for plan in repeated("items") {
        let scope = Scope::new(json!({"items":[1,2]}).into());
        assert!(plan.program().reads().eq(["items"]));
        runner.evaluate_many(
            &plan,
            &context,
            std::slice::from_ref(&scope),
            None,
            |_, result| {
                let out = result.unwrap().unwrap();
                out[0].as_array().unwrap().borrow_mut().clear();
                assert_eq!(out[2].to_value(), json!([]));
                assert_eq!(scope.base().to_value()["items"], json!([]));
            },
        );
    }
}

#[test]
fn a_repeated_list_read_keeps_one_handle_per_selected_row() {
    use crate::lane::{Cell, Kind};
    use crate::Variable;

    fn check(a: &Variable, b: &Variable) {
        assert_eq!(a.to_value(), json!([5, 7]));
        a.as_array().unwrap().borrow_mut().clear();
        assert_eq!(b.to_value(), json!([]));
    }

    let numbers = Column::new(Values::I64(&[5, 7]));
    let list = Column::new(Values::List {
        offsets: &[0, 2],
        child: (&numbers).into(),
    });
    let columns = Columns::new(1).column("xs", list);
    let scopes = [Scope::default()];
    let context = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    let mut outputs = Vec::new();
    let indices = vec![0usize; crate::lane::LANES + 3];
    let bind = |_: &str| Binding::Column(0);
    let pairs = LaneProgram::compile_many(&[("a", "xs"), ("b", "xs")], false).unwrap();
    let specialized = pairs.specialize_columns(&columns).unwrap();
    assert_eq!(specialized.program().reads().collect::<Vec<_>>(), ["xs"]);
    assert!(specialized
        .program()
        .output_kinds()
        .all(|k| k == Kind::List));
    assert_eq!(
        specialized
            .program()
            .steps
            .iter()
            .filter(|s| matches!(s.op, Op::ListHandle { .. }))
            .count(),
        1
    );
    for plan in [
        &pairs,
        &specialized,
        &pairs.specialize_bound(&columns, &bind).unwrap(),
    ] {
        runner.evaluate_bound(
            plan,
            &context,
            &scopes,
            &columns,
            &bind,
            Some(&indices),
            |_, result| {
                let values = result.unwrap();
                check(&values[0], &values[1]);
            },
        );
        runner.evaluate_bound_into(
            plan,
            &context,
            &scopes,
            &columns,
            &bind,
            Some(&[0, 0]),
            &mut outputs,
            |_, _, _| panic!(),
        );
        for row in 0..2 {
            assert!(matches!(outputs[0].get(row), Some(Cell::Value(_))));
            check(
                &outputs[0].variable(row).unwrap().unwrap(),
                &outputs[1].variable(row).unwrap().unwrap(),
            );
        }
    }
    let mut region = Region::default();
    region.push(Term::text("{a: xs, b: xs}"), vec![]);
    let child = region.observed().unwrap();
    let mut region = Region::default();
    region.embed("", &child, 0, vec![]);
    let parent = region.observed().unwrap();
    for program in [&child, &parent] {
        for plan in [program, &program.specialize_columns(&columns).unwrap()] {
            runner.evaluate_columns_many(
                plan,
                &context,
                &columns,
                &mut outputs,
                |_, _, _| panic!(),
            );
            let value = outputs[0].variable(0).unwrap().unwrap();
            check(&value.dot("a").unwrap(), &value.dot("b").unwrap());
        }
    }

    // An existing array remains the caller's own handle. Changing
    // layouts must never reuse the preceding row's materialization.
    let existing = [Variable::from(json!([5, 7]))];
    let dynamic = Columns::new(1).column("xs", Column::new(Values::Any(&existing)));
    runner.evaluate_bound(
        &specialized,
        &context,
        &scopes,
        &dynamic,
        &bind,
        None,
        |_, result| {
            let values = result.unwrap();
            check(&values[0], &values[1]);
        },
    );
    assert_eq!(existing[0].to_value(), json!([]));
    runner.evaluate_columns_many(
        &specialized,
        &context,
        &columns,
        &mut outputs,
        |_, _, _| panic!(),
    );
    check(
        &outputs[0].variable(0).unwrap().unwrap(),
        &outputs[1].variable(0).unwrap().unwrap(),
    );
}

#[test]
fn a_generated_list_aliases_only_its_own_live_observers() {
    use crate::lane::Cell;

    let numbers = Column::new(Values::I64(&[5, 7, 5, 7]));
    let list = Column::new(Values::List {
        offsets: &[0, 2, 4],
        child: (&numbers).into(),
    });
    let columns = Columns::new(2).column("xs", list).column(
        "gate",
        Column::new(Values::Bool {
            bits: &[1],
            offset: 0,
        }),
    );
    let context = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    let mut outputs = Vec::new();
    for source in ["map(xs, # + 1)", "filter(xs, # > 0)"] {
        let mut region = Region::default();
        let original = region.push(Term::text(source), vec![]);
        let link = || vec![("prior".into(), Wire::Stage(original))];
        region.push(Term::text("gate ? prior : [99]"), link());
        region.push(Term::text("len(prior)"), link());
        region.push(Term::text(source), vec![]);
        let plan = region.observed().unwrap();
        let want = if source.starts_with("map") {
            json!([6, 8])
        } else {
            json!([5, 7])
        };
        for plan in [&plan, &plan.specialize_columns(&columns).unwrap()] {
            runner.evaluate_columns_many(
                plan,
                &context,
                &columns,
                &mut outputs,
                |_, _, _| panic!(),
            );
            for row in 0..2 {
                let value = |i: usize| outputs[i].variable(row).unwrap().unwrap();
                assert_eq!(value(0).to_value(), want);
                value(0).as_array().unwrap().borrow_mut().clear();
                assert_eq!(
                    value(1).to_value(),
                    if row == 0 { json!([]) } else { json!([99]) }
                );
                assert_eq!(value(2).to_value(), 2);
                assert_eq!(value(3).to_value(), want);
                assert!(matches!(outputs[3].get(row), Some(Cell::List(..))));
            }
        }
    }
    // Dynamic dollar publication and lexical stage reads both transfer
    // identity. A snapshot taken at a different write remains detached.
    let chained = LaneProgram::compile_many(&[("a", "map(xs, #)"), ("b", "$.a")], true).unwrap();
    let dynamic = LaneProgram::compile_object(&[("a", "xs"), ("b", "$.a")], &[]).unwrap();
    for (plan, detached) in [(&chained, false), (&dynamic, true)] {
        let plan = plan.specialize_columns(&columns).unwrap();
        let bound: Vec<_> = plan
            .program()
            .read_sites()
            .map(|key| {
                if key == Some("xs") {
                    Binding::Column(0)
                } else {
                    Binding::Row
                }
            })
            .collect();
        runner.evaluate_sites(
            &plan,
            &context,
            &[Scope::default(), Scope::default()],
            &columns,
            &bound,
            None,
            &mut outputs,
            |_, _, _| panic!(),
        );
        outputs[0]
            .variable(0)
            .unwrap()
            .unwrap()
            .as_array()
            .unwrap()
            .borrow_mut()
            .clear();
        if detached {
            let assembled = outputs[2].variable(0).unwrap().unwrap();
            assert_eq!(assembled.dot("a").unwrap().to_value(), json!([]));
            assert_eq!(
                outputs[1].variable(0).unwrap().unwrap().to_value(),
                json!([5, 7])
            );
            assert_eq!(assembled.dot("b").unwrap().to_value(), json!([5, 7]));
        } else {
            assert_eq!(
                outputs[1].variable(0).unwrap().unwrap().to_value(),
                json!([])
            );
        }
        assert_eq!(
            outputs[0].variable(1).unwrap().unwrap().to_value(),
            json!([5, 7])
        );
    }
}

#[test]
fn masked_empty_fallbacks_share_only_the_selected_definition() {
    let values = Column::new(Values::I64(&[5, 7]));
    let list = Column::with_validity(
        Values::List {
            offsets: &[0, 2, 2, 2],
            child: (&values).into(),
        },
        &[1],
        0,
    );
    let columns = Columns::new(3).column("xs", list).column(
        "gate",
        Column::new(Values::Bool {
            bits: &[3],
            offset: 0,
        }),
    );
    let mut region = Region::default();
    let selected = region.push(Term::text("gate ? (xs ?? []) : map([1], #)"), vec![]);
    region.push(
        Term::text("same"),
        vec![("same".into(), Wire::Stage(selected))],
    );
    region.push(Term::text("xs ?? []"), vec![]);
    let plan = region
        .commits()
        .unwrap()
        .specialize_columns(&columns)
        .unwrap();
    let mut outputs = Vec::new();
    LaneRunner::new().evaluate_columns_many(
        &plan,
        &EvaluationContext::default(),
        &columns,
        &mut outputs,
        |_, _, _| panic!(),
    );
    for row in 0..3 {
        let value = |i: usize| outputs[i].variable(row).unwrap().unwrap();
        let mut expected = [vec![5, 7], vec![], vec![1]][row].clone();
        assert_eq!(value(0).to_value(), json!(expected));
        value(0)
            .as_array()
            .unwrap()
            .borrow_mut()
            .push(json!(11).into());
        expected.push(11);
        assert_eq!(value(1).to_value(), json!(expected));
        // The same live input shares its array. Two separately evaluated
        // empty fallbacks are independent, even at identical list offsets.
        assert_eq!(
            value(2).to_value(),
            if row == 0 {
                json!([5, 7, 11])
            } else {
                json!([])
            }
        );
    }
}

#[test]
fn closure_elements_and_imports_keep_one_list_per_parent() {
    let numbers = Column::new(Values::I64(&[5, 7, 8]));
    let list = Column::new(Values::List {
        offsets: &[0, 2, 3],
        child: (&numbers).into(),
    });
    let groups = Column::new(Values::List {
        offsets: &[0, 2],
        child: (&list).into(),
    });
    let columns = Columns::new(1).column("groups", groups);
    let context = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    for source in [
        "map(groups, {left: #, right: #})",
        "map(groups as outer, {left: outer, right: map([1, 2], outer)})",
    ] {
        let program = LaneProgram::standard(source).unwrap();
        for plan in [&program, &program.specialize_columns(&columns).unwrap()] {
            runner.evaluate_columns(plan, &context, &columns, |_, value| {
                let value = value.unwrap();
                let items = value.as_array().unwrap();
                let items = items.borrow();
                let first = &items[0];
                first
                    .dot("left")
                    .unwrap()
                    .as_array()
                    .unwrap()
                    .borrow_mut()
                    .clear();
                let want = if source.contains("outer") {
                    json!([[], []])
                } else {
                    json!([])
                };
                assert_eq!(first.dot("right").unwrap().to_value(), want);
                assert_eq!(items[1].dot("left").unwrap().to_value(), json!([8]));
            });
        }
    }
    let columns = Columns::new(2).column("xs", list);
    let source = LaneProgram::compile_many(
        &[
            ("prior", "map(xs, #)"),
            ("repeated", "map([1,2], $.prior)"),
            ("sizes", "map([1,2], len($.prior))"),
        ],
        true,
    )
    .unwrap();
    for plan in [&source, &source.specialize_columns(&columns).unwrap()] {
        runner.evaluate_bound(
            plan,
            &context,
            &[Scope::default(), Scope::default()],
            &columns,
            &|_| Binding::Column(0),
            None,
            |row, result| {
                let values = result.unwrap();
                values[0].as_array().unwrap().borrow_mut().clear();
                assert_eq!(values[1].to_value(), json!([[], []]));
                assert_eq!(
                    values[2].to_value(),
                    if row == 0 {
                        json!([2, 2])
                    } else {
                        json!([1, 1])
                    }
                );
            },
        );
    }
}

#[test]
fn single_exports_and_scalar_consumers_keep_typed_lists() {
    use crate::lane::{Cell, PackedAccess};
    let numbers = Column::new(Values::I64(&[5, 7]));
    let list = Column::new(Values::List {
        offsets: &[0, 2],
        child: (&numbers).into(),
    });
    let columns = Columns::new(1).column("xs", list).column(
        "gate",
        Column::new(Values::Bool {
            bits: &[1],
            offset: 0,
        }),
    );
    let pair = LaneProgram::compile_many(&[("a", "xs"), ("b", "xs")], false).unwrap();
    let specialized = pair.specialize_columns(&columns).unwrap();
    let handles = |code: &crate::lane::Program| {
        code.steps
            .iter()
            .filter(|s| matches!(s.op, Op::ListHandle { .. }))
            .count()
    };
    let mut code = specialized.program().clone();
    let sites = code.sites;
    code.finish(sites);
    assert_eq!(handles(&code), 1);
    let other = code.outputs.pop().unwrap();
    code.out = code.outputs[0];
    code.finish(sites);
    assert_eq!(handles(&code), 0);
    code.outputs.push(other);
    code.out = other;
    code.finish(sites);
    assert_eq!(handles(&code), 1);

    let first = pair
        .project_outputs(&[0])
        .unwrap()
        .specialize_columns(&columns)
        .unwrap();
    let p = first.program();
    assert_eq!(handles(p), 0);
    let mut forwarded = None;
    p.borrowed_results(|site, output| forwarded = Some((site, output)));
    assert_eq!(forwarded, Some((0, 0)));
    let packed = p.packed_reads(&[Binding::Column(0)], 1, |_| Some(0));
    assert!(matches!(
        packed[0].as_ref().unwrap().access(),
        PackedAccess::Forward(0)
    ));

    let mut region = Region::default();
    let previous = region.push(Term::text("map(xs, #)"), vec![]);
    for text in ["gate ? prev : prev", "len(prev)", "sum(prev)"] {
        region.push(
            Term::text(text),
            vec![("prev".into(), Wire::Stage(previous))],
        );
    }
    let mask = region.compile(&[false, true, true, true]).unwrap();
    let sizes =
        LaneProgram::compile_many(&[("a", "map(xs, #)"), ("b", "map([1, 2], len($.a))")], true)
            .unwrap();
    let context = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    let mut outputs = Vec::new();
    for source in [&first, &mask, &sizes] {
        let plan = source.specialize_columns(&columns).unwrap();
        assert_eq!(handles(plan.program()), 0);
        runner.evaluate_columns_many(&plan, &context, &columns, &mut outputs, |_, _, _| panic!());
        assert!(matches!(outputs[0].get(0), Some(Cell::List(..))));
        assert_eq!(
            outputs[0].variable(0).unwrap().unwrap().to_value(),
            json!([5, 7])
        );
    }
    // The first list register retires after the length. Its successor
    // may have multiple observers without changing the first definition.
    let mut region = Region::default();
    let tmp = region.push(Term::text("map(xs, # + 1)"), vec![]);
    region.push(
        Term::text("len(tmp)"),
        vec![("tmp".into(), Wire::Stage(tmp))],
    );
    let kept = region.push(Term::text("map(xs, # + 2)"), vec![]);
    region.push(
        Term::text("value"),
        vec![("value".into(), Wire::Stage(kept))],
    );
    let plan = region.compile(&[false, true, true, true]).unwrap();
    assert_eq!(handles(plan.program()), 1);
    runner.evaluate_columns_many(&plan, &context, &columns, &mut outputs, |_, _, _| panic!());
    assert_eq!(outputs[0].variable(0).unwrap().unwrap().to_value(), 2);
    outputs[1]
        .variable(0)
        .unwrap()
        .unwrap()
        .as_array()
        .unwrap()
        .borrow_mut()
        .clear();
    assert_eq!(
        outputs[2].variable(0).unwrap().unwrap().to_value(),
        json!([])
    );
}

#[test]
fn reusable_scalar_results_still_require_equivalent_live_operands() {
    let rows = [Scope::new(
        json!({"left":"abc", "right":"z", "data":{"items":[1]}}).into(),
    )];
    let mut region = Region::default();
    let first = region.push(Term::text("left"), vec![]);
    let second = region.push(Term::text("right"), vec![]);
    for stage in [first, second] {
        region.push(
            Term::text("upper(src)"),
            vec![("src".into(), Wire::Stage(stage))],
        );
    }
    let linked = region.observed().unwrap();
    let written = LaneProgram::compile_object(
        &[
            ("saved", "data"),
            ("before", "len(data.items)"),
            ("saved.items", "[2,3]"),
            ("after", "len(data.items)"),
        ],
        &[],
    )
    .unwrap();
    let context = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    for plan in [&linked, &linked.specialize(&rows).unwrap()] {
        assert_eq!(call_count(plan, InternalFunction::Upper), 2);
        runner.evaluate_many(plan, &context, &rows, None, |_, result| {
            let out = result.unwrap().unwrap();
            assert_eq!(out[2].to_value(), "ABC");
            assert_eq!(out[3].to_value(), "Z");
        });
    }
    for plan in [&written, &written.specialize(&rows).unwrap()] {
        assert_eq!(call_count(plan, InternalFunction::Len), 2);
        let result = runner
            .evaluate_one(plan, &context, &rows[0])
            .unwrap()
            .to_value();
        assert_eq!(result["before"], 1);
        assert_eq!(result["after"], 2);
    }
}

#[test]
fn date_methods_and_deprecated_scalar_calls_keep_common_registers() {
    let rows = [Scope::new(
        json!({"stamp":"2024-06-15T12:00:00Z", "elapsed":"1h"}).into(),
    )];
    let context = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    for (source, expected) in [("d(stamp).year()", 2024), ("duration(elapsed)", 3600)] {
        for program in repeated(source) {
            for plan in [&program, &program.specialize(&rows).unwrap()] {
                let count = plan
                    .program()
                    .steps
                    .iter()
                    .filter(|step| match &step.op {
                        Op::Method { .. } => true,
                        Op::Call { kind, .. } => matches!(kind, FunctionKind::Deprecated(_)),
                        Op::LoadCall(call) => matches!(call.kind, FunctionKind::Deprecated(_)),
                        _ => false,
                    })
                    .count();
                assert_eq!(count, 1, "{source}");
                runner.evaluate_many(plan, &context, &rows, None, |_, result| {
                    let out = result.unwrap().unwrap();
                    assert_eq!(out[0].to_value(), expected);
                    assert_eq!(out[2].to_value(), expected);
                });
            }
        }
    }
}

#[test]
fn equalities_and_switches_require_the_same_row_operation() {
    let ctx = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    let mut local = Scope::new(json!(42).into());
    local.set_local("y".into(), json!("a").into());
    let rows = [
        Scope::new(json!(42).into()),
        Scope::new(json!([]).into()),
        local,
        Scope::new(json!({"y":"b"}).into()),
        Scope::default(),
    ];
    let columns = Columns::new(3).column("y", Column::new(Values::Strs(&["a", "b", "c"])));
    for (source, expected) in [
        ("xs.n == 'a' or y == 'b'", json!([true, true, false])),
        (
            "((xs.n) == 'a') or ((y) == 'b')",
            json!([true, true, false]),
        ),
        ("xs.n == 'a' ? 1 : y == 'b' ? 2 : 3", json!([1, 2, 3])),
    ] {
        let code = wired(&[source]);
        for plan in [
            &code,
            &code.specialize(&rows).unwrap(),
            &code.specialize_columns(&columns).unwrap(),
        ] {
            assert!(!plan
                .program()
                .steps
                .iter()
                .any(|s| matches!(s.op, Op::EqAny { .. } | Op::Switch(_))));
            runner.evaluate_many(plan, &ctx, &rows, None, |row, result| {
                if row < 2 {
                    assert_eq!(result.unwrap().unwrap_err().0, 0);
                } else {
                    assert_eq!(result.unwrap().unwrap()[0].to_value(), expected[row - 2]);
                }
            });
            runner.evaluate_columns(plan, &ctx, &columns, |row, result| {
                assert_eq!(result.unwrap().to_value(), expected[row]);
            });
        }
    }
}

#[test]
fn guarded_unpacks_do_not_hide_a_later_bare_lookup_failure() {
    let code = wired(&["map(xs.n ?? [], #)", "map(y ?? [], #)"]);
    let rows = [
        Scope::new(json!(42).into()),
        Scope::new(json!({"y":[1,2]}).into()),
        Scope::new(json!({"y":null}).into()),
    ];
    let ctx = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    let mut out = Vec::new();
    for plan in [&code, &code.specialize(&rows).unwrap()] {
        let sites = sources(plan);
        assert_eq!(sites.len(), 2);
        assert_ne!(sites[0], sites[1]);
        assert!(plan.program().reads().eq(["y", "y"]));
        let mut faults = Vec::new();
        runner.evaluate_bound_into(
            plan,
            &ctx,
            &rows,
            &Columns::new(3),
            &|_| Binding::Row,
            Some(&[0, 1, 2, 0]),
            &mut out,
            |row, site, _| faults.push((row, site)),
        );
        assert_eq!(faults, [(0, 1), (3, 1)]);
        for i in [0, 3] {
            assert_eq!(out[0].variable(i).unwrap().unwrap().to_value(), json!([]));
            assert!(out[1].variable(i).is_none());
        }
        for result in &out {
            assert_eq!(
                result.variable(1).unwrap().unwrap().to_value(),
                json!([1, 2])
            );
            assert_eq!(result.variable(2).unwrap().unwrap().to_value(), json!([]));
        }
    }
}

#[test]
fn equivalent_inputs_keep_shared_loads_comparisons_switches_and_unpacks() {
    let code = wired(&[
        "xs.n",
        "xs.n",
        "y",
        "y",
        "xs.n == 'a'",
        "xs.n == 'a'",
        "y == 'a'",
        "y == 'a'",
        "map(xs.n ?? [], #)",
        "map(xs.n ?? [], #)",
        "map(y ?? [], #)",
        "map(y ?? [], #)",
    ]);
    let scope = Scope::new(json!({"y":[4,5]}).into());
    let ctx = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    for plan in [
        &code,
        &code.specialize(std::slice::from_ref(&scope)).unwrap(),
    ] {
        let steps = &plan.program().steps;
        assert_eq!(
            steps
                .iter()
                .filter(|s| matches!(s.op, Op::Path { .. }))
                .count(),
            1
        );
        assert_eq!(
            steps
                .iter()
                .filter(|s| matches!(s.op, Op::Env { .. }))
                .count(),
            1
        );
        assert_eq!(
            steps
                .iter()
                .filter(|s| matches!(s.op, Op::LoadEq { .. }))
                .count(),
            2
        );
        let sites = sources(plan);
        assert_eq!(sites.len(), 4);
        assert_eq!(sites[0], sites[1]);
        assert_eq!(sites[2], sites[3]);
        assert_ne!(sites[0], sites[2]);
        runner.evaluate_many(
            plan,
            &ctx,
            std::slice::from_ref(&scope),
            None,
            |_, result| {
                for (i, v) in result.unwrap().unwrap().iter().enumerate() {
                    let expected = if (4..8).contains(&i) {
                        json!(false)
                    } else {
                        json!([4, 5])
                    };
                    assert_eq!(v.to_value(), expected);
                }
            },
        );
    }
    let code = wired(&[
        "(xs.n) == 'a' or xs.n == 'b'",
        "xs.n == 'a' ? 1 : xs.n == 'b' ? 2 : 3",
    ]);
    let steps = &code.program().steps;
    assert!(steps.iter().any(|s| matches!(s.op, Op::EqAny { .. })));
    assert!(steps.iter().any(|s| matches!(s.op, Op::Switch(_))));
    let rows = [
        Scope::new(json!({"y":"b"}).into()),
        Scope::new(json!(42).into()),
    ];
    runner.evaluate_many(&code, &ctx, &rows, None, |i, result| {
        let values = result.unwrap().unwrap();
        assert_eq!(values[0].to_value(), i == 0);
        assert_eq!(values[1].to_value(), if i == 0 { 2 } else { 3 });
    });
}

#[test]
fn comparison_subjects_keep_element_depth_roots_and_literal_components() {
    let row = Scope::new(
        json!({
            "xs":[{"v":"b"},{"v":"z"}], "xs[]":{"v":"b"},
            "r":{"a.b":0,"a":{"b":2}}
        })
        .into(),
    );
    let mut local = Scope::new(json!(42).into());
    local.set_local("y".into(), json!("b").into());
    let ctx = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    for (text, scope) in [
        ("r['a.b'] == 1 or r.a.b == 2", &row),
        ("$root.y == 'a' or y == 'b'", &local),
    ] {
        let plan = LaneProgram::standard(text).unwrap().with_record_roots();
        assert!(!plan
            .program()
            .steps
            .iter()
            .any(|s| matches!(s.op, Op::EqAny { .. })));
        assert_eq!(
            runner.evaluate_one(&plan, &ctx, scope).unwrap().to_value(),
            true
        );
    }
    let nested =
        LaneProgram::standard("map(xs as outer, map(xs, outer.v == 'a' or #.v == 'b'))").unwrap();
    assert_eq!(
        runner.evaluate_one(&nested, &ctx, &row).unwrap().to_value(),
        json!([[true, false], [true, false]])
    );
    let mut region = Region::default();
    region.push(
        Term::text("map(xs, #.v == 'a' or other == 'b')"),
        vec![("other".into(), Wire::Column("xs[].v".into()))],
    );
    region.push(Term::text("map(xs, #.v == 'a' or (#.v) == 'b')"), vec![]);
    let code = region.observed().unwrap();
    let any: Vec<_> = code
        .program()
        .steps
        .iter()
        .filter_map(|s| match &s.op {
            Op::Closure(c) => Some(
                c.body
                    .steps
                    .iter()
                    .any(|step| matches!(step.op, Op::EqAny { .. })),
            ),
            _ => None,
        })
        .collect();
    assert_eq!(any, [false, true]);
    runner.evaluate_many(&code, &ctx, &[row], None, |_, result| {
        let out = result.unwrap().unwrap();
        assert_eq!(out[0].to_value(), json!([true, true]));
        assert_eq!(out[1].to_value(), json!([true, false]));
    });
}

#[test]
fn filter_hints_never_stand_in_for_execution() {
    let program = LaneProgram::standard("(xs == null) or (filter(xs, # > 0) == null)").unwrap();
    let rows = [
        Scope::new(json!({"xs":true}).into()),
        Scope::new(json!({"xs":null}).into()),
        Scope::new(json!({"xs":[-1,2]}).into()),
    ];
    let mut runner = LaneRunner::new();
    for plan in [&program, &program.specialize(&rows).unwrap()] {
        let steps = &plan.program().steps;
        assert!(!steps.iter().any(|s| matches!(s.op, Op::EqAny { .. })));
        assert!(steps.iter().any(|s| matches!(s.op, Op::Closure(_))));
        let out = runner.evaluate(plan, &EvaluationContext::default(), &rows);
        assert!(out[0].is_err());
        assert_eq!(out[1].as_ref().unwrap().to_value(), true);
        assert_eq!(out[2].as_ref().unwrap().to_value(), false);
    }
    let drawn = LaneProgram::standard("xs == null or filter(xs, # == rand(1)) == null").unwrap();
    let draw = drawn
        .program()
        .steps
        .iter()
        .find_map(|s| match &s.op {
            Op::Closure(c) => c.body.steps.iter().find_map(|step| match &step.op {
                Op::Call {
                    kind: FunctionKind::Internal(InternalFunction::Rand),
                    draw,
                    ..
                } => Some(*draw),
                _ => None,
            }),
            _ => None,
        })
        .unwrap();
    let fresh = || {
        EvaluationContext::batch(Pinned {
            seed: Some(42),
            ..Default::default()
        })
    };
    let ctx = fresh();
    let reference = fresh();
    assert_eq!(
        runner
            .evaluate_one(&drawn, &ctx, &rows[2])
            .unwrap()
            .to_value(),
        false
    );
    for _ in 0..2 {
        let _ = reference.random_int(0, draw, 1);
    }
    assert_eq!(ctx.next_u64(0, draw), reference.next_u64(0, draw));
}

#[test]
fn closure_sources_expire_on_dollar_replacement_and_writes_through_an_alias() {
    let rows = [Scope::new(json!({"data":{"items":[1]}}).into())];
    for (first, source, target, read) in [
        ("items", "data.items", "items", "map($.items, #)"),
        ("saved", "data", "saved.items", "map(data.items, #)"),
    ] {
        let code = LaneProgram::compile_object(
            &[
                (first, source),
                ("before", read),
                (target, "[2]"),
                ("after", read),
            ],
            &[],
        )
        .unwrap();
        for plan in [&code, &code.specialize(&rows).unwrap()] {
            let sites = sources(plan);
            assert_eq!(sites.len(), 2);
            assert_ne!(sites[0], sites[1]);
            let result = LaneRunner::new()
                .evaluate_one(plan, &EvaluationContext::default(), &rows[0])
                .unwrap()
                .to_value();
            assert_eq!(result["before"], json!([1]));
            assert_eq!(result["after"], json!([2]));
            assert_eq!(rows[0].base().to_value()["data"]["items"], json!([1]));
        }
    }
}

#[test]
fn projection_preserves_prior_member_dependencies_of_supplied_dollar_scopes() {
    use crate::Variable;
    let base: Variable = json!({"items":[1]}).into();
    let mut same = Scope::new(base.clone());
    same.set_local(Variable::dollar_key(), base.clone());
    let mut runner = LaneRunner::new();
    let ctx = EvaluationContext::default();
    let p =
        LaneProgram::compile_many(&[("items", "[2,3]"), ("after", "len(items)")], true).unwrap();
    for plan in [&p, &p.specialize(std::slice::from_ref(&same)).unwrap()] {
        assert_eq!(
            runner.evaluate_one(plan, &ctx, &same).unwrap().to_value(),
            2
        );
        assert!(plan.project_outputs(&[1]).is_none());
        assert!(plan.project_outputs(&[0]).is_some());
    }
    let parent = Variable::empty_object();
    parent.dot_insert("another", base.clone());
    let mut nested = Scope::new(parent);
    nested.set_local(Variable::dollar_key(), base.clone());
    for (read, scope) in [
        ("items", &same),
        ("another.items", &nested),
        ("another.items ?? 0", &nested),
    ] {
        let p = LaneProgram::compile_many(&[("items", "[2,3]"), ("after", read)], true).unwrap();
        assert_eq!(
            runner.evaluate_one(&p, &ctx, scope).unwrap().to_value(),
            json!([2, 3])
        );
        assert!(p.output_read(1).is_none(), "{read}");
        assert!(p.project_outputs(&[1]).is_none(), "{read}");
    }
    for read in [
        "other.items",
        "cart.nested",
        "other[key]",
        "keys(other)",
        "key in other",
        "map(xs, #.items)",
    ] {
        let p = LaneProgram::compile_many(&[("nested.items", "1"), ("after", read)], true).unwrap();
        assert!(p.project_outputs(&[1]).is_none(), "{read}");
    }
    assert_eq!(base.to_value(), json!({"items":[1]}));
    let ordinary = LaneProgram::compile_many_located(
        &[("skip", "items"), ("fee", "tax ?? 2"), ("size", "len(xs)")],
        true,
        &[11, 22, 33],
    )
    .unwrap();
    assert_eq!(ordinary.output_read(1).unwrap().0, "tax");
    let retained = ordinary.project_outputs(&[1, 2]).unwrap();
    assert_eq!(retained.labels(), &[22, 33]);
    assert!(retained.program().reads().eq(["tax", "xs"]));
    let separate = LaneProgram::compile_many(&[("items", "1"), ("after", "items")], false).unwrap();
    assert_eq!(separate.output_read(1).unwrap().0, "items");
    assert!(separate.project_outputs(&[1]).is_some());
}

#[test]
fn active_dollar_guard_keeps_the_full_chain_across_a_shape_spill() {
    use crate::Variable;
    use zen_types::symbol::Symbol;
    use zen_types::variable::{Shape, VariableMap};

    let keys: Vec<_> = ["y", "y"]
        .into_iter()
        .map(Symbol::from)
        .chain((0..30).map(|n| Symbol::from(format!("k{n}"))))
        .collect();
    let values = [json!(1).into(), json!(9).into()]
        .into_iter()
        .chain(std::iter::repeat_n(Variable::Bool(true), 30));
    let base = Variable::from_object(VariableMap::from_shape(Shape::of(&keys), values));
    let mut local = Scope::new(base.clone());
    local.set_local(Variable::dollar_key(), base.clone());
    let rows = [Scope::new(base.clone()), local];
    let plan = LaneProgram::compile_many(&[("x", "1"), ("seen", "y")], true).unwrap();
    assert!(plan.for_rows(&rows, None, None).chain);
    assert!(!plan.for_rows(&rows, Some(&[0]), None).chain);
    let mut runner = LaneRunner::new();
    runner.evaluate_many(
        &plan,
        &EvaluationContext::default(),
        &rows,
        None,
        |row, result| {
            let values = result.unwrap().unwrap();
            assert_eq!(values[1].to_value(), [1, 9][row]);
        },
    );
    assert_eq!(base.dot("y").unwrap().to_value(), 1);
}

#[test]
fn a_guarded_missing_dollar_read_cannot_be_spliced_as_null() {
    use crate::Variable;
    let child = LaneProgram::compile_many(&[("x", "1"), ("seen", "$.seed")], true).unwrap();
    let mut scope = Scope::new(Variable::empty_object());
    scope.set_local(Variable::dollar_key(), json!({"seed":7}).into());
    let ctx = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    for p in [
        &child,
        &child.specialize(std::slice::from_ref(&scope)).unwrap(),
    ] {
        assert!(!p.program().chain);
        assert_eq!(runner.evaluate_one(p, &ctx, &scope).unwrap().to_value(), 7);
        let mut broken = Region::default();
        broken.embed("", p, 1, vec![]);
        assert!(broken.observed().is_err());
    }
    // Splicing an expression gives ordinary reads a fresh binding.
    let source =
        LaneProgram::compile_many(&[("items", "[1]"), ("after", "len(items)")], true).unwrap();
    let mut linked = Region::default();
    let previous = linked.push(Term::text("[4,5,6]"), vec![]);
    linked.embed(
        "",
        &source,
        1,
        vec![("items".into(), Wire::Stage(previous))],
    );
    let code = linked.observed().unwrap();
    assert_eq!(
        runner.evaluate_one(&code, &ctx, &scope).unwrap().to_value(),
        3
    );
}

#[test]
fn blank_records_skip_dollar_probes_but_supplied_scopes_still_guard_active_rows() {
    use crate::lane::{RecordScopes, SUPPLIED_PROBES};
    use crate::Variable;

    let plan = LaneProgram::compile_many(&[("x", "1"), ("seen", "$.seed")], true).unwrap();
    let ctx = EvaluationContext::default();
    let columns = Columns::new(129);
    for owned in [false, true] {
        let mut runner = LaneRunner::new().with_graph_inputs(owned, owned);
        let mut out = Vec::new();
        let mut rows = vec![Scope::default(); 129];
        rows[1] = Scope::new(Variable::empty_object());
        rows[1].set_local(Variable::dollar_key(), json!({"seed":7}).into());
        let picked = [2, 0, 1, 1];
        SUPPLIED_PROBES.take();
        for selected in [None, Some(picked.as_slice())] {
            runner.evaluate_record_scopes(
                &plan,
                &ctx,
                RecordScopes::Blank(rows.len()),
                &columns,
                &[],
                &[],
                selected,
                &mut out,
                |_, _, _| panic!(),
            );
            assert_eq!(SUPPLIED_PROBES.take(), 0);
            let last = selected.map_or(rows.len(), <[usize]>::len) - 1;
            let value = out[1].variable(last).unwrap().unwrap();
            assert_eq!(value.to_value(), json!(null));
            runner.evaluate_records(
                &plan,
                &ctx,
                &rows,
                &columns,
                &[],
                &[],
                Some(&picked),
                &mut out,
                |_, _, _| panic!(),
            );
            assert_eq!(SUPPLIED_PROBES.take(), 3);
            for (i, row) in picked.into_iter().enumerate() {
                let value = out[1].variable(i).unwrap().unwrap();
                let expected = if row == 1 { json!(7) } else { json!(null) };
                assert_eq!(value.to_value(), expected);
            }
        }
    }
}

#[test]
fn static_chains_guard_an_existing_dollar_without_changing_ordinary_reads() {
    use crate::Variable;
    let base: Variable = json!({"seed":7,"items":[1],"key":"seed","$":{"seed":99}}).into();
    let mut same = Scope::new(base.clone());
    same.set_local(Variable::dollar_key(), base.clone());
    let local: Variable = json!({"seed":8}).into();
    let mut distinct = Scope::new(base.clone());
    distinct.set_local(Variable::dollar_key(), local.clone());
    let rows = [Scope::new(base.clone()), same, distinct];
    let ctx = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    for seen in ["$.seed", "$[key]"] {
        let plan = LaneProgram::compile_many(
            &[("items", "[2,3]"), ("after", "len(items)"), ("seen", seen)],
            true,
        )
        .unwrap();
        for p in [&plan, &plan.specialize(&rows).unwrap()] {
            if seen == "$.seed" {
                assert!(!p.program().chain);
                assert!(!p
                    .program()
                    .steps
                    .iter()
                    .any(|s| matches!(s.op, Op::DollarInsert { .. })));
                assert!(std::ptr::eq(
                    p.for_rows(&rows, Some(&[0, 0]), None),
                    p.program()
                ));
                assert!(std::ptr::eq(
                    p.for_rows(&rows, None, Some(&[true, false, false])),
                    p.program()
                ));
                assert!(p.for_rows(&rows, Some(&[1]), None).chain);
            }
            for index in [1, 0, 2, 1] {
                let value = runner.evaluate_one(p, &ctx, &rows[index]).unwrap();
                assert_eq!(value.to_value(), [json!(null), json!(7), json!(8)][index]);
            }
            runner.evaluate_many(p, &ctx, &rows, None, |row, result| {
                let out = result.unwrap().unwrap();
                assert_eq!(out[0].to_value(), json!([2, 3]));
                assert_eq!(out[1].to_value(), [1, 2, 1][row]);
                assert_eq!(out[2].to_value(), [json!(null), json!(7), json!(8)][row]);
            });
            assert_eq!(base.to_value()["items"], json!([1]));
            assert_eq!(local.to_value(), json!({"seed":8}));
        }
    }
}

#[test]
fn supplied_chain_reloads_shared_operands_with_their_original_sites() {
    use crate::Variable;
    let plan = LaneProgram::compile_many(
        &[
            ("before", "len(items)"),
            ("first", "map(items, #)"),
            ("items", "[2,3]"),
            ("again", "len(items)"),
            ("last", "map(items, #)"),
            ("missing", "$.seed"),
            ("raw", "items"),
            ("bound", "len(other)"),
        ],
        true,
    )
    .unwrap();
    let base: Variable = json!({"items":[1],"seed":7}).into();
    let mut same = Scope::new(base.clone());
    same.set_local(Variable::dollar_key(), base.clone());
    let rows = [Scope::new(base.clone()), same];
    let xs = [json!([9]).into(), json!([8]).into()];
    let ys = [json!([1, 2, 3]).into(), json!([4, 5]).into()];
    let columns = Columns::new(2)
        .column("raw", Column::new(Values::Any(&xs)))
        .column("other", Column::new(Values::Any(&ys)));
    let ctx = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    let mut outputs = Vec::new();
    for p in [&plan, &plan.specialize(&rows).unwrap()] {
        let code = p.program();
        assert_eq!(code.reads().filter(|&k| k == "items").count(), 3);
        let raw = code
            .site_keys
            .iter()
            .rposition(|k| k.as_deref() == Some("items"))
            .unwrap();
        let bindings = code
            .read_sites()
            .enumerate()
            .map(|(site, key)| match key {
                Some("items") if site == raw => Binding::Column(0),
                Some("other") => Binding::Column(1),
                _ => Binding::Row,
            })
            .collect::<Vec<_>>();
        for selected in [&[1, 0, 1][..], &[0][..], &[1][..]] {
            runner.evaluate_sites(
                p,
                &ctx,
                &rows,
                &columns,
                &bindings,
                Some(selected),
                &mut outputs,
                |_, _, _| panic!(),
            );
            for (i, &row) in selected.iter().enumerate() {
                let read = |at: usize| outputs[at].variable(i).unwrap().unwrap().to_value();
                assert_eq!(read(0), 1);
                assert_eq!(read(1), json!([1]));
                assert_eq!(read(3), [1, 2][row]);
                assert_eq!(read(4), [json!([1]), json!([2, 3])][row]);
                assert_eq!(read(5), [json!(null), json!(7)][row]);
                assert_eq!(read(6), xs[row].to_value());
                assert_eq!(read(7), [3, 2][row]);
            }
        }
        runner.evaluate_bound(
            p,
            &ctx,
            &rows,
            &columns,
            &|key| match key {
                "other" => Binding::Column(1),
                _ => Binding::Row,
            },
            Some(&[1, 1]),
            |row, result| {
                assert_eq!(row, 1);
                let out = result.unwrap();
                assert_eq!(out[3].to_value(), 2);
                assert_eq!(out[6].to_value(), json!([2, 3]));
            },
        );
        assert_eq!(base.to_value(), json!({"items":[1],"seed":7}));
    }
}

#[test]
fn supplied_chain_respects_masks_first_errors_and_owned_writes() {
    use crate::Variable;
    let base: Variable = json!({"i":-1, "items":[1]}).into();
    let mut same = Scope::new(base.clone());
    same.set_local(Variable::dollar_key(), base.clone());
    let rows = [same.clone(), Scope::new(base.clone()), same];
    let p = LaneProgram::compile_many(
        &[
            ("items", "[2,3]"),
            ("checked", "len(items) == 2 ? items[i] : null"),
            ("draw", "rand(1)"),
        ],
        true,
    )
    .unwrap();
    let draw = p
        .program()
        .steps
        .iter()
        .find_map(|step| match &step.op {
            Op::Call {
                kind: FunctionKind::Internal(InternalFunction::Rand),
                draw,
                ..
            } => Some(*draw),
            _ => None,
        })
        .unwrap();
    let fresh = || {
        EvaluationContext::batch(Pinned {
            seed: Some(42),
            ..Default::default()
        })
    };
    let ctx = fresh();
    let reference = fresh();
    let mut runner = LaneRunner::new();
    runner.evaluate_many(
        &p,
        &ctx,
        &rows,
        Some(&[false, true, true]),
        |row, result| match row {
            0 => assert!(result.is_none()),
            1 => assert!(result.unwrap().is_ok()),
            _ => assert_eq!(result.unwrap().unwrap_err().0, 1),
        },
    );
    let _ = reference.random_int(1, draw, 1);
    for row in 0..3 {
        assert_eq!(ctx.next_u64(row, draw), reference.next_u64(row, draw));
    }
    assert_eq!(base.to_value()["items"], json!([1]));
    let mut graph = LaneRunner::new().with_graph_inputs(true, true);
    assert!(graph.evaluate_one(&p, &ctx, &rows[0]).is_err());
    assert_eq!(base.to_value()["items"], json!([2, 3]));
}

#[test]
fn supplied_dollar_keeps_dotted_conflicts_and_graph_snapshots() {
    use crate::Variable;
    let base: Variable = json!({"x":{"v":1}}).into();
    let mut scope = Scope::new(base.clone());
    scope.set_local(Variable::dollar_key(), json!({"a":false}).into());
    let ctx = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    let p = LaneProgram::compile_writes(
        &[
            ("a.b", "1"),
            ("blocked", "$.a.b"),
            ("original", "x"),
            ("copy", "$.original"),
            ("capture", "map([0, 1], $.original.v)"),
        ],
        &[],
    )
    .unwrap();
    assert!(!p.program().chain);
    assert!(p.detached_output(3));
    runner.evaluate_many(&p, &ctx, &[scope], None, |_, result| {
        let out = result.unwrap().unwrap();
        assert_eq!(out[1].to_value(), json!(null));
        assert_eq!(out[4].to_value(), json!([1, 1]));
        out[2].dot_insert("v", json!(9).into());
        assert_eq!(out[3].to_value(), json!({"v":1}));
    });
    assert_eq!(base.to_value(), json!({"x":{"v":1}}));
}

#[test]
fn read_only_assembled_any_outputs_keep_borrowed_identity() {
    use crate::Variable;
    let ctx = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    let p = LaneProgram::compile_object(&[("a", "left"), ("b", "right")], &[]).unwrap();
    for automatic in [true, false] {
        for dictionary in [true, false] {
            let values: [Variable; 1] = [json!({"v":1}).into()];
            let left = Column::new(Values::Any(&values));
            let right = if dictionary {
                Column::new(Values::Dict {
                    keys: &[0],
                    values: (&left).into(),
                })
            } else {
                left
            };
            let columns = Columns::new(1).column("left", left).column("right", right);
            let mut outputs = Vec::new();
            if automatic {
                runner.evaluate_columns_many(&p, &ctx, &columns, &mut outputs, |_, _, _| panic!());
            } else {
                runner.evaluate_bound_into(
                    &p,
                    &ctx,
                    &[Scope::default()],
                    &columns,
                    &|key| columns.bind(key),
                    None,
                    &mut outputs,
                    |_, _, _| panic!(),
                );
            }
            let value = outputs.last().unwrap().variable(0).unwrap().unwrap();
            assert_eq!(values[0].to_value(), json!({"v":1}));
            value.dot_insert("a.v", json!(9).into());
            assert_eq!(value.to_value()["b"]["v"], 9);
            assert_eq!(values[0].to_value()["v"], 9);
        }
    }
}

#[test]
fn incoming_dollar_aliases_are_live_only_in_the_current_request() {
    use crate::Variable;
    let context = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    let base: Variable = json!({"items":[1]}).into();
    let local: Variable = json!({"seed":7}).into();
    let mut same = Scope::new(base.clone());
    same.set_local(Variable::dollar_key(), base.clone());
    let mut separate = Scope::new(base.clone());
    separate.set_local(Variable::dollar_key(), local.clone());
    let plain = Scope::new(base.clone());
    let scopes = [same.clone(), separate, same.clone(), plain];
    for after in ["len(items)", "len((items))"] {
        let p = LaneProgram::compile_object(
            &[
                ("before", "len(items)"),
                ("items", "[2,3]"),
                ("after", after),
                ("seen", "len($.items)"),
                ("root", "len($root.items)"),
            ],
            &[],
        )
        .unwrap();
        for program in [&p, &p.specialize(&scopes).unwrap()] {
            let result = runner.evaluate_one(program, &context, &same).unwrap();
            assert_eq!(
                result.to_value(),
                json!({"before":1,"items":[2,3],"after":2,"seen":2,"root":2})
            );
            let results = runner.evaluate(program, &context, &scopes);
            for (row, value) in results.iter().enumerate() {
                let value = value.as_ref().unwrap().to_value();
                assert_eq!(value["before"], 1);
                assert_eq!(value["after"], [2, 1, 2, 1][row]);
                assert_eq!(value["root"], value["after"]);
                assert_eq!(value["seen"], 2);
                assert_eq!(value["seed"], if row == 1 { json!(7) } else { json!(null) });
            }
            results[0]
                .as_ref()
                .unwrap()
                .dot_insert("before", json!(8).into());
            assert_eq!(results[2].as_ref().unwrap().to_value()["before"], 1);
            assert_eq!(base.to_value(), json!({"items":[1]}));
            assert_eq!(local.to_value(), json!({"seed":7}));
        }
    }

    let root = Variable::empty_object();
    root.dot_insert("nested", base.clone());
    root.dot_insert("another", base.clone());
    let mut scope = Scope::new(root);
    scope.set_local(Variable::dollar_key(), base.clone());
    scope.set_local("alias".into(), base.clone());
    let p = LaneProgram::compile_object(
        &[
            ("before", "len(nested.items)"),
            ("first", "another.items"),
            ("mapped", "map(alias.items, #)"),
            ("items", "[2,3]"),
            ("after", "len(nested.items)"),
            ("second", "another.items"),
            ("again", "map(alias.items, #)"),
        ],
        &[],
    )
    .unwrap();
    let scopes = [scope.clone(), scope];
    runner.evaluate_many(
        &p,
        &context,
        &scopes,
        Some(&[false, true]),
        |row, result| {
            if row == 0 {
                assert!(result.is_none());
                return;
            }
            let out = result.unwrap().unwrap();
            assert_eq!(
                out.last().unwrap().to_value(),
                json!({
                    "before":1,"first":[1],"mapped":[1],"items":[2,3],
                    "after":2,"second":[2,3],"again":[2,3],
                })
            );
        },
    );
    assert_eq!(base.to_value(), json!({"items":[1]}));
}

#[test]
fn returning_an_incoming_dollar_via_an_alias_inserts_a_pre_write_snapshot() {
    use crate::Variable;
    let mut runner = LaneRunner::new();
    let context = EvaluationContext::default();
    for (source, expected) in [("alias", json!({})), ("container", json!([{}]))] {
        let dollar = Variable::empty_object();
        let base = Variable::empty_object();
        base.dot_insert("alias", dollar.clone());
        base.dot_insert("container", Variable::from_array(vec![dollar.clone()]));
        let mut scope = Scope::new(base);
        scope.set_local(Variable::dollar_key(), dollar.clone());
        let p = LaneProgram::compile_object(&[("saved", source), ("later", "1")], &[]).unwrap();
        let out = runner.evaluate_one(&p, &context, &scope).unwrap();
        assert_eq!(out.to_value(), json!({"saved":expected,"later":1}));
        assert_eq!(dollar.to_value(), json!({}));
    }
}

#[test]
fn live_native_slots_feed_indices_fields_folds_and_captured_reads_after_a_write() {
    let item_fields = [("v", Column::new(Values::I64(&[1])))];
    let items = Column::new(Values::Struct {
        fields: &item_fields,
        len: 1,
    });
    let payload = Column::new(Values::List {
        offsets: &[0, 1],
        child: (&items).into(),
    });
    let columns = Columns::new(2)
        .column(
            "physical",
            Column::new(Values::Dict {
                keys: &[0, 0],
                values: (&payload).into(),
            }),
        )
        .column("other", payload);
    let scopes = [Scope::default(), Scope::default()];
    let context = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    let mut outputs = Vec::new();
    let p = LaneProgram::compile_object(
        &[
            ("a", "payload[0]"),
            ("a.v", "5"),
            ("b", "payload[0].v"),
            ("a.new", "[2,3]"),
            ("c", "len(payload[0].new)"),
            ("mapped", "map(payload, #.v)"),
            ("total", "sum(map(payload, #.v))"),
            ("capture", "map([0,0], payload[#].v)"),
            ("again", "same[0].v"),
        ],
        &[],
    )
    .unwrap();
    let bind = |name: &str| match name {
        "payload" | "same" => Binding::Column(0),
        _ => Binding::Row,
    };
    for plan in [&p, &p.specialize_bound(&columns, &bind).unwrap()] {
        let bound = LaneRunner::bindings(plan.program(), &bind);
        let routes = |sites: &[Binding], records: &[(usize, crate::lane::RecordBinding<'_>)]| {
            crate::lane::Context::writable(plan.program(), &columns, sites, records)
        };
        assert!(!routes(&bound, &[]).is_empty());
        assert!(routes(&bound, &[(0, crate::lane::RecordBinding::Return)]).is_empty());
        assert!(routes(&vec![Binding::Row; bound.len()], &[]).is_empty());
        runner.evaluate_sites(
            plan,
            &context,
            &scopes,
            &columns,
            &bound,
            Some(&[1, 0, 1]),
            &mut outputs,
            |_, _, _| panic!(),
        );
        let want = json!({"a":{"v":5,"new":[2,3]},"b":5,"c":2,
            "mapped":[5],"total":5,"capture":[5,5],"again":5});
        let assembled = outputs.last().unwrap();
        for row in 0..3 {
            let value = assembled.variable(row).unwrap().unwrap();
            assert_eq!(value.to_value(), want);
            value.dot_insert("a.v", json!(7).into());
        }
        runner.evaluate_bound(
            plan,
            &context,
            &scopes,
            &columns,
            &bind,
            Some(&[1, 1]),
            |_, result| {
                assert_eq!(result.unwrap().last().unwrap().to_value(), want);
            },
        );
        let separate = |name: &str| {
            if name == "same" {
                Binding::Column(1)
            } else {
                bind(name)
            }
        };
        runner.evaluate_bound_into(
            plan,
            &context,
            &scopes,
            &columns,
            &separate,
            Some(&[0]),
            &mut outputs,
            |_, _, _| panic!(),
        );
        assert_eq!(
            outputs
                .last()
                .unwrap()
                .variable(0)
                .unwrap()
                .unwrap()
                .to_value()["again"],
            1
        );
    }

    let p = LaneProgram::compile_object(
        &[
            ("a", "payload[0]"),
            ("a.v", "5"),
            ("checked", "payload[0].v == 5 ? payload[i] : null"),
            ("draw", "rand(1)"),
        ],
        &[],
    )
    .unwrap();
    let scopes = [
        Scope::new(json!({"i":-1}).into()),
        Scope::new(json!({"i":0}).into()),
    ];
    let draw = p
        .program()
        .steps
        .iter()
        .find_map(|step| match &step.op {
            Op::Call {
                kind: FunctionKind::Internal(InternalFunction::Rand),
                draw,
                ..
            } => Some(*draw),
            _ => None,
        })
        .unwrap();
    let fresh = || {
        EvaluationContext::batch(Pinned {
            seed: Some(42),
            ..Default::default()
        })
    };
    let ctx = fresh();
    let reference = fresh();
    let mut failures = Vec::new();
    runner.evaluate_bound_into(
        &p,
        &ctx,
        &scopes,
        &columns,
        &bind,
        Some(&[1, 0]),
        &mut outputs,
        |row, stage, _| failures.push((row, stage)),
    );
    assert_eq!(failures, [(1, 2)]);
    assert_eq!(
        outputs
            .last()
            .unwrap()
            .variable(0)
            .unwrap()
            .unwrap()
            .to_value()["checked"]["v"],
        5
    );
    let _ = reference.random_int(1, draw, 1);
    for row in [0, 1] {
        assert_eq!(ctx.next_u64(row, draw), reference.next_u64(row, draw));
    }
}

#[test]
fn writable_any_aliases_cover_column_and_scope_reads_and_respect_graph_ownership() {
    use crate::Variable;
    let input: Variable = json!({"v":1}).into();
    let rows = [input.clone()];
    let values = Column::new(Values::Any(&rows));
    let coded = Column::new(Values::Dict {
        keys: &[0],
        values: (&values).into(),
    });
    let columns = Columns::new(1)
        .column("left", values)
        .column("right", coded);
    let mut scope = Scope::new(Variable::empty_object());
    scope.set_local("also".into(), input.clone());
    let scopes = [scope];
    let p = LaneProgram::compile_object(
        &[("a", "left"), ("a.v", "5"), ("b", "right"), ("c", "also.v")],
        &[],
    )
    .unwrap();
    let bind = |key: &str| columns.find(key).map_or(Binding::Row, Binding::Column);
    let context = EvaluationContext::default();
    let mut runner = LaneRunner::new();
    let mut outputs = Vec::new();
    let selection = vec![0; crate::lane::LANES + 1];
    runner.evaluate_bound_into(
        &p,
        &context,
        &scopes,
        &columns,
        &bind,
        Some(&selection),
        &mut outputs,
        |_, _, _| panic!(),
    );
    let assembled = outputs.last().unwrap();
    for row in 0..selection.len() {
        let value = assembled.variable(row).unwrap().unwrap();
        assert_eq!(value.to_value(), json!({"a":{"v":5},"b":{"v":5},"c":5}));
        value.dot_insert("a.v", json!(9).into());
        assert_eq!(value.to_value()["b"]["v"], 9);
    }
    assert_eq!(input.to_value(), json!({"v":1}));

    let fields = [("left", values), ("right", coded), ("also", values)];
    let automatic = Columns::borrowed(1, &fields);
    runner.evaluate_columns_many(&p, &context, &automatic, &mut outputs, |_, _, _| panic!());
    assert_eq!(
        outputs
            .last()
            .unwrap()
            .variable(0)
            .unwrap()
            .unwrap()
            .to_value(),
        json!({"a":{"v":5},"b":{"v":5},"c":5})
    );
    assert_eq!(input.to_value(), json!({"v":1}));
    let scope = Scope::new(Variable::empty_object());
    for key in ["left", "right", "also"] {
        scope.base().dot_insert(key, input.clone());
    }
    let mut graph = LaneRunner::new().with_graph_inputs(true, true);
    graph.evaluate_many(&p, &context, &[scope], None, |_, result| {
        let out = result.unwrap().unwrap();
        assert_eq!(out[0].to_value(), json!({"v":1}));
        assert_eq!(out.last().unwrap().to_value()["c"], 5);
    });
    assert_eq!(input.to_value(), json!({"v":5}));
}
