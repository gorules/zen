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
    for r in 0..1024 {
        data.publish_selected(child, &[r], &out)
    }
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
    let dict = Column::Utf8(&[0, 2, 4, 5], "oknoé");
    let c = Columns::new(6).with("state", Column::Dictionary(&[1, 1, 0, 2, 99, 0], &dict));
    let mut scratch = Vec::new();
    Selection::Indices(&[5, 3, 4, 1, 2]).compose(&[4, 0, 2, 3, 1, 4], &mut scratch);
    let view = View::from(&c).select(&scratch);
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
        assert_eq!(stats.scalar_cells, 0);
        let mut slots = Slots::new();
        let mapping = slots.link(p.slots());
        let mut vm = Runner::new();
        vm.enable_diagnostics(true);
        let mut out = Output::new();
        let mut data = Storage::new(&slots, view.len());
        data.bind_view(Slot::ROOT, view);
        vm.run(&p.link(&mapping, &data).select(&[1, 3, 0, 2, 3]), &mut out);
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
    vm.run(&p.bind(View::from(&c).select(&[3, 1, 2, 0, 1])), &mut out);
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
    let rows = [json!({}), json!({"$":null}), json!({"$":2})];
    let mut vm = Runner::new();
    let mut out = Output::new();
    for src in ["$ + 1", "$ > 1", "$ == null"] {
        let p = Program::unary(src).unwrap();
        vm.run(&p.bind(&rows[..]), &mut out);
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
fn local_writes_do_not_publish_and_clocks_do_not_order_rows() {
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
        (stats.path, stats.scalar_cells),
        (ExecutionPath::Columns, 0)
    );
    assert!(Program::standard("rand(10)").unwrap().draws());
    for src in ["d()", "d('UTC')", "d(zone)", "d('2025-01-01')", "d(0)"] {
        let p = Program::standard(src).unwrap();
        assert!(!p.draws() && !p.ordered(), "{src}");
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
    assert_eq!(parent.flat(result, &[0, 1, 2], None).len(), 3);
    assert_eq!(
        parent.at(result, 0).materialize().to_value(),
        json!({"items":[]})
    );
    parent.list_exceptions(field, vec![(0, ValueRef::Null), (1, ValueRef::Missing)]);
    assert_eq!(*parent.flat(result, &[0, 1, 2], None), [2]);
    assert!(matches!(parent.at(field, 0), ValueRef::Null));
    assert!(matches!(parent.at(field, 1), ValueRef::Missing));
    assert_eq!(
        parent.at(result, 2).materialize().to_value(),
        json!({"items":[7]})
    );
}

#[test]
fn mapped_parent_columns_keep_numeric_execution_and_selection_order() {
    let program = Program::standard("base + 2").unwrap();
    let mut slots = Slots::new();
    let map = slots.link(program.slots());
    let base = slots.intern("base");
    let list = slots.scope();
    let item = slots.scope();
    let mut parent = Storage::new(&slots, 3);
    let input = Columns::new(2).with("base", Column::I64(&[4, 9]));
    parent.bind_view(Slot::ROOT, View::from(&input).select(&[1, 0, 1]));
    let id = parent.publish_list(list, vec![0, 4, 4, 4], &mut Storage::new(&slots, 4), item);
    parent.bind_items(id, base, base, &std::rc::Rc::from([1, 2, 0, 1]));
    let items = &*parent.items(id);
    assert!(matches!(items.column(base), Some(Column::Dictionary(ids, _)) if ids == [0, 1, 1, 0]));
    let mut runner = Runner::new();
    let mut out = Output::new();
    runner.enable_diagnostics(true);
    runner.run(&program.link(&map, items), &mut out);
    assert!(matches!(out.column(), Column::I64(v) if v == [6,11,11,6]));
    assert_eq!(runner.diagnostics().unwrap().scalar_cells, 0);
    runner.run(&program.link(&map, items).select(&[1, 0, 1]), &mut out);
    assert!(matches!(out.column(), Column::I64(v) if v == [11,6,11]));
    assert_eq!(runner.diagnostics().unwrap().scalar_cells, 0);
}

#[test]
fn collection_buffers_cross_registers_and_resets() {
    let child = Column::I64(&[1, 4, 3, 7]);
    let cols = Columns::new(3)
        .with("xs", Column::List(&[0, 2, 2, 4], &child))
        .with("flag", Column::Bool(&[true, false, true]));
    let mut vm = Runner::new();
    vm.enable_diagnostics(true);
    let mut out = Output::new();
    let map = Program::standard("map(filter(map(xs, # + 1), # > 2), # * 2)").unwrap();
    vm.run(&map.bind(&cols), &mut out);
    assert_eq!(vm.diagnostics().unwrap().scalar_cells, 0);
    let (o, c) = out.grouped().unwrap();
    assert_eq!(o, [0, 1, 1, 3]);
    assert!(matches!(c.column(), Column::I64(_) | Column::Decimal(_)));
    let saved = out.at(2);
    let masked = Program::standard("flag ? map(xs, # + 1) : []").unwrap();
    vm.run(
        &masked.bind(View::from(&cols).select(&[2, 1, 0, 2])),
        &mut out,
    );
    for (i, expected) in [json!([4, 8]), json!([]), json!([2, 5]), json!([4, 8])]
        .into_iter()
        .enumerate()
    {
        assert_eq!(out.at(i).materialize().to_value(), expected);
    }
    assert_eq!(saved.materialize().to_value(), json!([8, 16]));
    let nested = Program::standard("map(xs, map(#, # * 3))").unwrap();
    let input = [json!({"xs":[[1,2],[],[5]]}), json!({"xs":[]})];
    let mut nested_vm = Runner::new();
    let mut result = Output::new();
    nested_vm.run(&nested.bind(&input[..]), &mut result);
    assert_eq!(
        result.at(0).materialize().to_value(),
        json!([[3, 6], [], [15]])
    );
    assert!(result.grouped().unwrap().1.grouped().is_some());
}

#[test]
fn sparse_linked_lists_keep_empty_and_absent_parents_separate() {
    let p = Program::standard("sum(map(xs, # + 1))").unwrap();
    let mut slots = Slots::new();
    let map = slots.link(p.slots());
    let s = slots.intern("xs");
    let item = slots.scope();
    let mut data = Storage::new(&slots, 5);
    let mut child = Storage::new(&slots, 3);
    child.bind(item, Column::I64(&[1, 4, 9]));
    data.publish_list(s, vec![0, 2, 2, 2, 3, 3], &mut child, item);
    data.list_exceptions(s, vec![(1, ValueRef::Null), (4, ValueRef::Missing)]);
    let mut vm = Runner::new();
    vm.enable_diagnostics(true);
    let mut out = Output::new();
    vm.run(&p.link(&map, &data).select(&[3, 1, 2, 4, 0, 3]), &mut out);
    assert_eq!(vm.diagnostics().unwrap().scalar_cells, 2);
    assert_eq!(vm.failed_rows(), [1, 3]);
    for (i, x) in [(0, 10), (2, 0), (4, 7), (5, 10)] {
        assert_eq!(out.at(i).number(), Some(x.into()))
    }
    assert!(matches!(data.observe(s, 1), ValueRef::Null));
    assert!(matches!(data.observe(s, 4), ValueRef::Missing));
}

#[test]
fn borrowed_aggregates_match_scalar_errors_and_dates() {
    let input = [
        json!({"xs":[1.125,-3,8]}),
        json!({"xs":[]}),
        json!({"xs":[3,null]}),
        json!({"xs":["bad"]}),
        json!({"xs":null}),
    ];
    for source in [
        "min(xs)",
        "max(xs)",
        "avg(xs)",
        "avg(map(xs, # + 1))",
        "min([d('2024-01-01'), d('2022-01-01')])",
        "max([d('2024-01-01'), d('2022-01-01')])",
        "avg([79228162514264337593543950335, 1, null])",
    ] {
        let mut vm = Runner::new();
        vm.enable_diagnostics(true);
        let mut out = Output::new();
        let p = Program::standard(source).unwrap();
        vm.run(&p.bind(&input[..]), &mut out);
        let expected = compile_expression(source).unwrap();
        for (i, row) in input.iter().enumerate() {
            let old = expected
                .evaluate(row.into())
                .map(|v| v.to_value())
                .map_err(|e| e.to_string());
            let new = vm.error(i).map_or_else(
                || Ok(out.at(i).materialize().to_value()),
                |e| Err(e.to_string()),
            );
            assert_eq!(old, new, "{source} row {i}");
        }
        if source == "avg(xs)" {
            assert_eq!(vm.diagnostics().unwrap().path, ExecutionPath::Columns)
        }
    }
}

#[test]
fn frozen_batch_reaches_date_builtins_and_selected_items() {
    let settings = RuntimeOptions {
        now: Some("2024-01-01T01:02:03Z".parse().unwrap()),
        ..Default::default()
    };
    let evaluation = settings.start();
    let row = json!({"zone":"America/New_York"});
    let p = Program::standard("[d().timestamp(), d(zone).hour(), date('now'), time('now'), year('now'), d().isToday(), d().sub(1, 'day').isYesterday(), d().add(1, 'day').isTomorrow(), d().isSame('UTC')]").unwrap();
    assert_eq!(
        json!(p.evaluate_with(&row, settings).unwrap()),
        json!([
            1704070923000i64,
            20,
            1704070923,
            3723,
            2024,
            true,
            true,
            true,
            true
        ])
    );
    let p = Program::standard("map(xs, d(#).timestamp())").unwrap();
    assert!(!p.draws() && !p.ordered());
    let zones = Column::Text(&["UTC", "Asia/Tokyo", "Europe/Berlin"]);
    let input = Columns::new(3).with("xs", Column::List(&[0, 2, 2, 3], &zones));
    let mut runner = Runner::new();
    let mut out = Output::new();
    runner.enable_diagnostics(true);
    runner.run(
        &p.bind(View::from(&input).select(&[2, 0, 2, 1]))
            .with_context(&evaluation),
        &mut out,
    );
    assert_eq!(runner.diagnostics().unwrap().path, ExecutionPath::Columns);
    let v = 1704070923000i64;
    for (i, expected) in [json!([v]), json!([v, v]), json!([v]), json!([])]
        .into_iter()
        .enumerate()
    {
        assert_eq!(json!(out.at(i).materialize()), expected);
    }
    let clock = Program::standard("d().timestamp()").unwrap();
    let input = vec![json!({}); 1024];
    let mut runner = Runner::new();
    let mut out = Output::new();
    runner.run(&clock.bind(&input), &mut out);
    assert!(runner.failed_rows().is_empty());
    assert!((1..1024).all(|i| out.at(i).number() == out.at(0).number()));
}

#[test]
fn seeded_stream_is_local_and_consumed_only_by_valid_draws() {
    let options = RuntimeOptions {
        seed: Some(73),
        ..Default::default()
    };
    let evaluation = options.start();
    let p = Program::standard("take ? rand(limit) : 0").unwrap();
    let data = [
        json!({"take":true,"limit":99}),
        json!({"take":false}),
        json!({"take":true,"limit":-1}),
    ];
    let mut runner = Runner::new();
    let mut out = Output::new();
    let before = fastrand::get_seed();
    let mut streams = [73, 76].map(|seed| fastrand::Rng::with_seed(seed).fork());
    for _ in 0..2 {
        runner.run(
            &p.bind(View::from(&data[..]).select(&[0, 2, 1, 0]))
                .with_context(&evaluation),
            &mut out,
        );
        assert_eq!(runner.failed_rows(), &[1]);
        let [first, last] = streams.each_mut().map(|s| Some(s.i64(0..=99).into()));
        assert_eq!(out.at(0).number(), first);
        assert_eq!(out.at(2).number(), Some(0.into()));
        assert_eq!(out.at(3).number(), last);
    }
    assert_eq!(before, fastrand::get_seed());
}

#[test]
fn neighbouring_rows_draw_independently() {
    let rows = vec![json!({}); 20_000];
    let options = RuntimeOptions {
        seed: Some(41),
        ..Default::default()
    };
    let evaluation = options.start();
    let p = Program::standard("rand(1000000)").unwrap();
    let mut out = Output::new();
    Runner::new().run(&p.bind(&rows).with_context(&evaluation), &mut out);
    let draw = |i| f64::try_from(out.at(i).number().unwrap()).unwrap() / 1e6 - 0.5;
    let draws: Vec<_> = (0..rows.len()).map(draw).collect();
    let product: f64 = draws.windows(2).map(|pair| pair[0] * pair[1]).sum();
    let correlation = product / rows.len() as f64 * 12.0;
    assert!(correlation.abs() < 0.03, "{correlation}");
}

#[test]
fn nested_loops_ignore_unused_items_of_a_longer_buffer() {
    let code = Program::standard("map(items, sum(map(items, #.n)))").unwrap();
    let mut slots = Slots::new();
    let map = slots.link(code.slots());
    let items = slots.intern("items");
    let item = slots.scope();
    let number = slots.field(item, "n");
    let mut child = Storage::new(&slots, 5);
    child.bind(number, Column::I64(&[1, 2, 3, 4, 5]));
    let mut data = Storage::new(&slots, 2);
    data.publish_list(items, vec![0, 1, 3], &mut child, item);
    let mut out = Output::new();
    Runner::new().run(&code.link(&map, &data), &mut out);
    let rows = [0, 1].map(|i| out.at(i).materialize().to_string());
    assert_eq!(rows, ["[1]", "[5,5]"]);
}

#[test]
fn grouped_items_must_fill_their_offsets() {
    let code = Program::standard("map(items, sum(map(items, #)))").unwrap();
    let mut slots = Slots::new();
    let map = slots.link(code.slots());
    let items = slots.intern("items");
    for (offsets, expected) in [
        ([0, 2, 5], ["[3,3]", "[12,12,12]"]),
        ([0, 1, 3], ["[1]", "[5,5]"]),
        ([1, 3, 5], ["[5,5]", "[9,9]"]),
    ] {
        let lists = || {
            let mut lists = Output::new();
            lists.lists(&offsets).integers().extend([1, 2, 3, 4, 5]);
            lists
        };
        let mut data = Storage::new(&slots, 2);
        data.publish_selected(items, &[0, 1], &lists());
        let mut whole = Storage::new(&slots, 2);
        whole.set(items, lists());
        for data in [&data, &whole] {
            let mut out = Output::new();
            Runner::new().run(&code.link(&map, data), &mut out);
            let rows = [0, 1].map(|i| out.at(i).materialize().to_string());
            assert_eq!(rows, expected, "{offsets:?}");
        }
    }
}

#[test]
fn computed_keys_and_flat_maps_run_per_column() {
    let rows = [
        json!({"items": [{"k": "a", "l": [1, 2]}, {"k": "b", "l": []}, {"k": "z", "l": 3}], "rates": {"a": 1, "b": 2}}),
        json!({"items": [], "rates": {"a": 4}}),
        json!({"items": [{"k": 1, "l": [[5], null]}, {"k": "a", "l": null}], "rates": {"a": 6}}),
        json!({"items": [{"k": "a", "l": [[7]]}, {"l": [8]}], "rates": null}),
        json!({"items": 5, "rates": {}}),
    ];
    for (src, columns) in [
        ("map(items, rates[#.k])", true),
        ("map(items, rates[#.k] ?? rates['a'])", true),
        ("flatMap(items, #.l)", true),
        ("flatMap(items, [#.k, rates[#.k]])", true),
        ("flatMap(items, map(items, #.k))", true),
        ("flatMap(items, filter(#.l, # > 1))", true),
        ("len(flatMap(items, #.l + 1))", true),
        ("rates = {a: 9}; map(items, rates[#.k])", false),
        ("rates.a = 9; map(items, rates[#.k])", false),
        ("map(items, (k = 'a'; rates[k]))", false),
    ] {
        let Ok(p) = Program::standard(src) else {
            assert!(compile_expression(src).is_err(), "{src}");
            continue;
        };
        let v1 = compile_expression(src).unwrap();
        let mut vm = Runner::new();
        vm.enable_diagnostics(true);
        let mut out = Output::new();
        vm.run(&p.bind(&rows[..]), &mut out);
        let path = vm.diagnostics().unwrap().path;
        assert_eq!(path == ExecutionPath::Columns, columns, "{src}");
        for (i, row) in rows.iter().enumerate() {
            let got = vm
                .error(i)
                .map_or_else(|| Ok(json!(out.at(i).materialize())), |_| Err(()));
            let expected = v1.evaluate(row.into()).map(|v| json!(v)).map_err(|_| ());
            assert_eq!(got, expected, "{src} at {i}");
        }
    }
}
