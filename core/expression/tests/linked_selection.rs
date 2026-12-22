use serde_json::json;
use zen_expression::{compile_expression, lane::*};

#[test]
fn linked_selection_and_conditional_publication() {
    let code = Program::standard("sum(map(items, #.n)) + prior").unwrap();
    let mut slots = Slots::new();
    let map = slots.link(code.slots());
    let prior = slots.intern("prior");
    let items = slots.intern("items");
    let child = Columns::new(3).with("n", Column::I64(&[1, 2, 3]));
    let list = Column::Struct(&child);
    let mut store = Storage::new(&slots, 3);
    store.bind(items, Column::List(&[0, 2, 2, 3], &list));
    store.bind(prior, Column::I64(&[1, 2, 3]));
    let mut runner = Runner::new();
    let mut out = Output::new();
    runner.run(&code.link(&map, &store), &mut out);
    assert_eq!(out.at(1).materialize().to_string(), "2");
    let rows = [2, 0, 2];
    runner.run(&code.link(&map, &store).select(&rows), &mut out);
    assert!(runner.failed_rows().is_empty());
    store.publish_selected(prior, &rows, &out);
    for (i, v) in [4, 2, 6].iter().enumerate() {
        assert_eq!(store.at(prior, i).materialize().to_string(), v.to_string())
    }
}
#[test]
fn selected_parent_and_child_preserve_versions_and_linear_work() {
    let mut layout = Slots::new();
    let p = layout.intern("p");
    let child = layout.intern("p.child.n");
    let root = serde_json::json!({"child":{"n":5,"keep":true}});
    let mut data = Storage::new(&layout, 1024);
    let mut out = Output::new();
    out.integers().push(1);
    let mut visited = 0;
    for r in 0..1024 {
        visited += data.publish_selected(child, &[r], &out)
    }
    assert_eq!(visited, 2048);
    out.values().push((&root).into());
    data.publish_selected(p, &[0], &out);
    assert_eq!(data.at(child, 0).number(), Some(5.into()));
    out.integers().extend([6, 8]);
    data.publish_selected(child, &[0, 0], &out);
    assert_eq!(data.at(child, 1).number(), Some(1.into()));
    assert_eq!(
        data.at(p, 0).materialize().to_value(),
        serde_json::json!({"child":{"n":8,"keep":true}})
    );
}

#[test]
fn composed_selection_and_dictionary_predicates() {
    let dict = Column::Utf8(&[0, 2, 4, 5], b"okno\xff");
    let c = Columns::new(6).with("state", Column::Dictionary(&[1, 1, 0, 2, 99, 0], &dict));
    let mut scratch = Vec::new();
    let view = View::from(&c)
        .select(&[5, 3, 4, 1, 2])
        .select_relative(&[4, 0, 2, 3, 1, 4], &mut scratch);
    let mut vm = Runner::new();
    vm.enable_diagnostics(true);
    let mut out = Output::new();
    for (src, flags) in [
        ("state == 'ok'", [true, true, false, false, false, true]),
        ("'ok' != state", [false, false, true, true, true, false]),
    ] {
        let p = Program::standard(src).unwrap();
        vm.run(&p.bind(view), &mut out);
        assert!(matches!(out.column(),Column::Bool(v) if v==flags));
        let stats = vm.diagnostics().unwrap();
        assert_eq!(stats.path, ExecutionPath::Columns);
        assert_eq!((stats.dictionary_tests, stats.scalar_cells), (3, 0));
        let mut slots = Slots::new();
        let mapping = slots.link(p.slots());
        let mut vm = Runner::new();
        vm.enable_diagnostics(true);
        let mut out = Output::new();
        let mut data = Storage::new(&slots, view.len());
        data.bind_view(Slot::ROOT, view);
        vm.run(&p.link(&mapping, &data).select(&[1, 3, 0, 2, 3]), &mut out);
        assert_eq!(vm.diagnostics().unwrap().dictionary_tests, 2);
        for (i, j) in [1, 3, 0, 2, 3].into_iter().enumerate() {
            assert!(matches!(out.at(i),ValueRef::Bool(b) if b==flags[j]))
        }
    }
}

#[test]
fn nested_short_circuits_skip_errors_and_keep_order() {
    let text = Column::Text(&["yes", "no", "no", "yes", "no", "no"]);
    let c = Columns::new(6)
        .with(
            "state",
            Column::Nullable(&text, &[true, true, false, true, true, false]),
        )
        .with("x", Column::I64(&[1, 0, 2, 0, 2, 0]))
        .with(
            "flag",
            Column::Bool(&[true, false, true, false, true, true]),
        );
    for expr in [
        "(state == 'yes' and flag) or (x != 0 and 6 / x > 1)",
        "flag ? (state ?? (x == 0 ? len(null) : 'ok')) : 'no'",
        "state == 'yes' ? (flag ? x + 2 : 1 / x) : (flag ? len(null) : 7)",
        "flag and (x == 0 or (state != 'no' and 10 / x == 5))",
        "(state == 'yes' ? flag : null) ?? (x == 2)",
    ] {
        let p = Program::standard(expr).unwrap();
        let scalar = compile_expression(expr).unwrap();
        let mut vm = Runner::new();
        vm.enable_diagnostics(true);
        let mut out = Output::new();
        for v in [View::from(&c), View::from(&c).select(&[5, 3, 3, 0, 2, 1])] {
            vm.run(&p.bind(v), &mut out);
            let stats = vm.diagnostics().unwrap();
            assert_eq!(stats.path, ExecutionPath::Columns);
            assert!(stats.conditional_rows > 0);
            for i in 0..v.len() {
                let expected = scalar
                    .evaluate(v.at(i).materialize())
                    .map_err(|e| e.to_string());
                let got = vm
                    .error(i)
                    .map_or_else(|| Ok(out.at(i).materialize()), |e| Err(e.to_string()));
                assert_eq!(got, expected, "{expr} at {i}")
            }
        }
    }
}

#[test]
fn unary_context_faults_precede_predicate_faults() {
    let vals = Column::I64(&[0, 1, 2, 3]);
    let c = Columns::new(4).with("$", Column::Present(&vals, &[true, false, true, true]));
    let p = Program::unary("> 1").unwrap();
    let mut vm = Runner::new();
    vm.enable_diagnostics(true);
    let mut out = Output::new();
    vm.run_unary(&p.bind(View::from(&c).select(&[3, 1, 2, 0, 1])), &mut out);
    assert!(matches!(out.base(), Column::Bool(_)));
    for (i, expected) in [Some(true), None, Some(true), Some(false), None]
        .into_iter()
        .enumerate()
    {
        if let Some(x) = expected {
            assert!(matches!(out.at(i),ValueRef::Bool(b) if b==x))
        } else {
            assert!(matches!(
                vm.error(i),
                Some(zen_expression::IsolateError::MissingContextReference)
            ))
        }
    }
    assert!(vm.diagnostics().unwrap().unary);
    let rows = [json!({}), json!({"$":null}), json!({"$":2})];
    let mut vm = Runner::new();
    let mut out = Output::new();
    for src in ["$ + 1", "$ > 1", "$ == null"] {
        let p = Program::unary(src).unwrap();
        vm.run_unary(&p.bind(&rows[..]), &mut out);
        for (i, row) in rows.iter().enumerate() {
            let expected = p
                .evaluate(row)
                .map(|v| v.to_value())
                .map_err(|e| e.to_string());
            let got = vm.error(i).map_or_else(
                || Ok(out.at(i).materialize().to_value()),
                |e| Err(e.to_string()),
            );
            assert_eq!(got, expected, "{src} at {i}");
        }
    }
}

#[test]
fn local_writes_do_not_publish_and_clocks_remain_observable() {
    let p = Program::standard("a = x+1; b = a*2; b").unwrap();
    assert!(p.local_stores() && !p.ordered());
    let c = Columns::new(3).with("x", Column::I64(&[1, 2, 3]));
    let mut vm = Runner::new();
    vm.enable_diagnostics(true);
    let mut out = Output::new();
    vm.run(&p.bind(&c), &mut out);
    for i in 0..3 {
        assert_eq!(out.at(i).number(), Some(((i as i64 + 2) * 2).into()))
    }
    let stats = vm.diagnostics().unwrap();
    assert_eq!(
        (stats.path, stats.local_writes, stats.numeric),
        (ExecutionPath::Columns, 2, 2)
    );
    for src in ["d()", "d('UTC')", "d(zone)", "rand(10)"] {
        assert!(Program::standard(src).unwrap().observable(), "{src}");
    }
    for src in ["d('2025-01-01')", "d(0)"] {
        assert!(!Program::standard(src).unwrap().observable(), "{src}");
    }
    assert!(Program::standard("a = obj; a.x = 2; a").unwrap().ordered())
}

#[test]
fn retention_and_invalidation_are_scoped_and_row_local() {
    let mut layout = Slots::new();
    let root = layout.scope();
    let obj = layout.field(root, "obj");
    let x = layout.field(obj, "x");
    let other = layout.intern("obj.x");
    let list = layout.field(obj, "list");
    let element = layout.element(list, 1);
    assert_eq!(layout.element(list, 1), element);
    assert_ne!(x, other);
    assert_eq!(
        layout.ancestors(element).collect::<Vec<_>>(),
        [list, obj, root]
    );
    assert_eq!(
        layout.descendants(root).collect::<Vec<_>>(),
        [obj, x, list, element]
    );
    let mut data = Storage::new(&layout, 3);
    data.bind(x, Column::I64(&[1, 2, 3]));
    data.retain(obj);
    let before = data.at(obj, 1).materialize();
    let mut out = Output::new();
    out.integers().extend([7, 8, 9]);
    data.publish_selected(x, &[2, 0, 2], &out);
    assert_eq!(
        json!(data.at(root, 2).materialize()),
        json!({"obj":{"x":9}})
    );
    let after = data.at(obj, 1).materialize();
    assert!(std::rc::Rc::ptr_eq(
        &before.as_object().unwrap(),
        &after.as_object().unwrap()
    ));
    data.bind(obj, Column::Bool(&[true, true, false]));
    assert!(matches!(data.at(x, 2), ValueRef::Missing));
}

#[test]
fn prepared_literal_patterns_keep_branch_and_type_errors_lazy() {
    let rows = vec![
        json!({"take":false,"s":"ok"}),
        json!({"take":true,"s":"x1"}),
        json!({"take":true,"s":7}),
    ];
    for src in [
        "take ? matches(s, '[') : false",
        "take ? extract(s, '[') : []",
        "matches(s, '^[a-z][0-9]$')",
        "extract(s, '([a-z])([0-9])')",
    ] {
        let p = Program::standard(src).unwrap();
        let v1 = compile_expression(src).unwrap();
        let mut out = Output::new();
        let mut vm = Runner::new();
        vm.run(&p.bind(&rows), &mut out);
        for (i, v) in rows.iter().enumerate() {
            assert_eq!(
                vm.error(i)
                    .map_or_else(|| Ok(out.at(i).materialize()), |e| Err(e.to_string())),
                v1.evaluate(v.into()).map_err(|e| e.to_string()),
                "{src} at {i}"
            );
        }
    }
}

#[test]
fn nested_result_checks_list_presence_without_reading_items() {
    let mut slots = Slots::new();
    let result = slots.scope();
    let field = slots.field(result, "items");
    let item = slots.scope();
    let mut parent = Storage::new(&slots, 3);
    let mut children = Storage::new(&slots, 1);
    children.bind(item, Column::I64(&[7]));
    parent.publish_list(field, vec![0, 0, 0, 1], &mut children, item);
    assert!(parent.normalized(result));
    assert_eq!(
        parent.at(result, 0).materialize().to_value(),
        json!({"items":[]})
    );
    parent.list_absences(field, vec![(0, true), (1, false)]);
    assert!(!parent.normalized(result));
    assert!(!parent.omit_null_fields(result, &[0, 1, 2]));
    assert!(matches!(parent.at(field, 0), ValueRef::Null));
    assert!(matches!(parent.at(field, 1), ValueRef::Missing));
    assert_eq!(
        parent.at(result, 2).materialize().to_value(),
        json!({"items":[7]})
    );
}
