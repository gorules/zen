mod support;

use rust_decimal::Decimal;
use serde_json::{json, Value};
use support::Place;
use zen_expression::lane::rows::{ByRow, BySlot};
use zen_expression::lane::{
    Bound, Column, Columns, Literal, Output, Program, Runner, RuntimeOptions, Slot, Slots, Storage,
    Test, ValueRef, View,
};
use zen_expression::{compile_expression, compile_unary_expression, Variable};

fn check(source: &str, env: Value) {
    let expected = compile_expression(source)
        .unwrap()
        .evaluate(Variable::from(&env));
    let program = Program::standard(source).unwrap();
    let var = Variable::from(&env);
    for view in [View::from(&env), View::from(&var)] {
        let actual = program.evaluate(view);
        assert_eq!(
            actual.map(|v| v.to_value()).map_err(|e| e.to_string()),
            expected
                .as_ref()
                .map(Variable::to_value)
                .map_err(|e| e.to_string()),
            "{source}"
        );
    }
}

fn run_into<'a>(vm: &mut Runner<'a>, p: &Program, storage: &mut Storage<'a>, dst: Slot) {
    let mut out = storage.buffer();
    vm.run(&p.link(storage), &mut out);
    storage.set(dst, out);
}

#[test]
fn programs_on_the_same_slots() {
    let mut layout = Slots::new();
    let scope = layout.scope();
    let line = "customer.price * customer.quantity";
    let mut at = |root, source| Place(&mut layout, root).standard(source);
    let a = at(Slot::ROOT, line);
    let b = at(Slot::ROOT, "customer.total + customer.price");
    let c = at(Slot::ROOT, "useTotal ? customer[key] : customer.price");
    let d = at(scope, line);
    let [total, price, quantity] =
        ["total", "price", "quantity"].map(|key| layout.intern(&format!("customer.{key}")));
    assert!(a.reads().eq([price, quantity]) && b.reads().eq([total, price]));
    let other: Vec<_> = d.reads().collect();
    assert!(!other.contains(&price) && !other.contains(&quantity));
    let (key, choice) = (layout.intern("key"), layout.intern("useTotal"));
    let final_slot = layout.intern("result");
    let mut data = Storage::new(&layout, 2);
    data.bind(price, Column::I64(&[3, 5]));
    data.bind(quantity, Column::I64(&[2, 4]));
    data.bind(other[0], Column::I64(&[100, 200]));
    data.bind(other[1], Column::I64(&[2, 3]));
    data.bind(key, Column::Text(&["total", "quantity"]));
    data.bind(choice, Column::Bool(&[true, false]));
    let mut vm = Runner::new();
    run_into(&mut vm, &a, &mut data, total);
    assert!(matches!(
        data.view(total).whole(),
        Some(Column::I64([6, 20]))
    ));
    run_into(&mut vm, &b, &mut data, final_slot);
    assert!(matches!(
        data.view(final_slot).whole(),
        Some(Column::I64([9, 25]))
    ));
    run_into(&mut vm, &c, &mut data, final_slot);
    assert_eq!(data.at(final_slot, 0).number(), Some(6.into()));
    assert_eq!(data.at(final_slot, 1).number(), Some(5.into()));
    run_into(&mut vm, &d, &mut data, final_slot);
    assert_eq!(data.at(final_slot, 0).number(), Some(200.into()));
    run_into(&mut vm, &b, &mut data, total);
    assert_eq!(data.at(total, 1).number(), Some(25.into()));
    assert_eq!(data.at(price, 1).number(), Some(5.into()));
}

#[test]
fn link_to_unary_and_track_guarded_writes() {
    let mut slots = Slots::new();
    let source = slots.intern("x");
    let reference = slots.intern("$");
    let answer = slots.intern("matched");
    let value = Place(&mut slots, Slot::ROOT).standard("x + 3");
    let condition = Place(&mut slots, Slot::ROOT).unary("> 5");
    let mut storage = Storage::new(&slots, 2);
    storage.bind(source, Column::I64(&[1, 4]));
    let mut runner = Runner::new();
    run_into(&mut runner, &value, &mut storage, reference);
    run_into(&mut runner, &condition, &mut storage, answer);
    assert_eq!(storage.at(answer, 0).materialize(), Variable::Bool(false));
    assert_eq!(storage.at(answer, 1).materialize(), Variable::Bool(true));

    let src = "r = map([1,2] as x, map([10,20] as z, (y = x * z; y))); r";
    assert!(!Program::standard(src).unwrap().in_turn());
    check(src, json!({}));
}

#[test]
fn rebind_without_specialized_programs() {
    let p = Program::standard("a * b + 1").unwrap();
    let oracle = compile_expression("a * b + 1").unwrap();
    let dec = [Decimal::new(25, 1), Decimal::new(45, 1)];
    let mixed = [Variable::from(json!(7)), Variable::from(json!("x"))];
    let make = |x| Columns::new(2).with("a", x).with("b", Column::I64(&[4, 7]));
    let ints = make(Column::I64(&[2, i64::MAX]));
    let decimals = make(Column::Decimal(&dec));
    let dynamic = make(Column::Any(&mixed));
    let mut vm = Runner::new();
    let mut out = Output::new();
    for cols in [&ints, &decimals, &dynamic, &ints] {
        let bound = p.bind(cols);
        assert!(std::ptr::eq(bound.program(), &p));
        vm.run(&bound, &mut out);
        for i in 0..2 {
            let expected = oracle
                .evaluate(View::from(cols).at(i).materialize())
                .map_err(|e| e.to_string());
            let got = vm
                .error(i)
                .map_or_else(|| Ok(out.at(i).materialize()), |e| Err(e.to_string()));
            assert_eq!(got, expected);
        }
    }
    assert_eq!(View::from(&out).at(0).number(), Some(9.into()));
}

#[test]
fn assignments_aliases_and_paths() {
    for source in [
        "a = 1; a.b = 2",
        "a.b = 1; a.b.c = 2; a",
        "obj.x = 7; obj.y = obj.x + 1; [obj, $root.obj.x]",
        "x = 1; x = x + 1; [x, $root.x]",
        "customer[0].x + customer[i].x",
        "customer[i][key]",
        "customer[9].x",
        "customer[-1]",
        "false and (1 + null)",
        "true ? 2 : len(null)",
        "map(customer as c, map(c.lines as line, line + c.x))",
        "sum(map(customer, #.x * 2))",
    ] {
        check(
            source,
            json!({"x":55,"obj":{"x":1,"z":5},"i":1,"key":"x","customer":[{"x":3,"lines":[1,2]},{"x":8,"lines":[3]}]}),
        );
    }
    for (source, expected) in [
        (
            "a = obj; a.x = 2; [obj.x, a.x, obj]",
            json!([1, 2, {"x": 1}]),
        ),
        (
            "a = obj; b = a; a.x = 4; [b.x, a, obj.x]",
            json!([1, {"x": 4}, 1]),
        ),
        ("copy = $root; copy.x = 2; x", json!(55)),
        ("list.x = list[0]; list[0]", json!(null)),
    ] {
        let row = json!({"x": 55, "obj": {"x": 1}, "list": [42]});
        let value = Program::standard(source).unwrap().evaluate(&row).unwrap();
        assert_eq!(json!(value), expected, "{source}");
        assert_eq!(row, json!({"x": 55, "obj": {"x": 1}, "list": [42]}));
    }
}

#[test]
fn segmented_loops_and_selection() {
    let price = Column::I64(&[2, 5, 6, 4]);
    let items = Columns::new(4)
        .with(
            "price",
            Column::Nullable(&price, &[true, true, false, true]),
        )
        .with("quantity", Column::I64(&[1, 3, 0, 2]));
    let child = Column::Struct(&items);
    let columns = Columns::new(4).with("orders", Column::List(&[0, 2, 2, 3, 4], &child));
    for source in [
        "sum(map(orders, #.price * #.quantity))",
        "sum(map(orders, (#.price ?? 1) * #.quantity))",
        "map(orders, #.price)",
        "some(orders, #.quantity > 0)",
        "orders[0].price",
    ] {
        let p = Program::standard(source).unwrap();
        let oracle = compile_expression(source).unwrap();
        let mut vm = Runner::new();
        let mut out = Output::new();
        for view in [
            View::from(&columns),
            View::from(&columns).select(&[3, 2, 0, 3, 1]),
            View::from(&columns).select(&[]),
        ] {
            vm.run(&p.bind(view), &mut out);
            assert_eq!(out.len(), view.len());
            for i in 0..view.len() {
                let v = oracle
                    .evaluate(view.at(i).materialize())
                    .map_err(|e| e.to_string());
                let got = vm
                    .error(i)
                    .map_or_else(|| Ok(out.at(i).materialize()), |e| Err(e.to_string()));
                assert_eq!(got, v, "{source} at {i}");
            }
        }
    }
}

#[test]
fn a_changed_result_leaves_the_others_alone() {
    let input = json!({"obj":{"value":1}});
    let p = Program::standard("[obj, obj]").unwrap();
    let pair = p.evaluate(&input).unwrap().as_array().unwrap();
    pair.borrow()[0].dot_insert("value", Variable::Number(8.into()));
    assert_eq!(pair.borrow()[1].to_value(), json!({"value":1}));
    assert_eq!(
        p.evaluate(&input).unwrap().to_value(),
        json!([{"value":1},{"value":1}])
    );
}

#[test]
fn guarded_positions_keep_row_and_root_semantics() {
    check("$root[1]", json!([1, 2]));
    let a = Variable::empty_object();
    a.dot_insert("a", Variable::Number(3.into()));
    a.dot_insert("b", Variable::Number(4.into()));
    let b = Variable::empty_object();
    b.dot_insert("b", Variable::Number(5.into()));
    b.dot_insert("a", Variable::Number(6.into()));
    let rows = vec![
        a,
        b,
        Variable::from(json!({"b":1})),
        Variable::from(json!(9)),
    ];
    let p = Program::standard("a + b").unwrap();
    let mut out = Output::new();
    let mut vm = Runner::new();
    vm.run(&p.bind(&rows), &mut out);
    assert_eq!(out.at(0).number(), Some(7.into()));
    assert_eq!(out.at(1).number(), Some(11.into()));
    assert!(vm.error(2).unwrap().to_string().contains("Add"));
    assert!(vm.error(3).unwrap().to_string().contains("FetchEnv"));
}

#[test]
fn masked_arms_and_errors() {
    let c = Columns::new(4)
        .with("a", Column::I64(&[0, 1, 0, 3]))
        .with("b", Column::I64(&[3, 4, 7, 8]));
    for src in [
        "a > 0 ? b * a : 0",
        "a > 0 ? b / a : 'empty'",
        "a == 0 ? b : len(null)",
        "a > 0 ? (a == 1 ? b : 3) : 0",
        "a == 0 ? (b * b) : (a + 3)",
    ] {
        let mut r = Runner::new();
        let p = Program::standard(src).unwrap();
        let mut out = Output::new();
        r.run(&p.bind(&c), &mut out);
        let v1 = compile_expression(src).unwrap();
        for i in 0..4 {
            let got = r
                .error(i)
                .map_or_else(|| Ok(out.at(i).materialize()), |e| Err(e.to_string()));
            assert_eq!(
                got,
                v1.evaluate(View::from(&c).at(i).materialize())
                    .map_err(|e| e.to_string()),
                "{src} {i}"
            );
        }
    }
}

#[test]
fn draws_of_a_row_follow_its_own_order() {
    let row = json!({"x": true, "xs": [1, 2, 3]});
    let rows = vec![row, json!({"x": false, "xs": [4]})];
    let view = View::from(&rows).select(&[1, 0, 1, 0, 0]);
    let seeded = |seed| RuntimeOptions {
        seed: Some(seed),
        ..Default::default()
    };
    for (source, in_turn) in [
        ("x ? rand(1000) + rand(100) : rand(10)", false),
        ("map(xs, rand(1000) + #)", false),
        ("map(xs, map(xs, rand(1000) + #))", false),
        ("map(xs, [rand(1000), rand(10)])", true),
        ("map(xs, map(xs, # > 1 ? rand(1000) : rand(10)))", true),
        ("[some(xs, rand(9) > 4), rand(1000)]", true),
        ("map(xs, some(xs, rand(9) > 4))", true),
        ("t = rand(9); [map(xs, (t = t + rand(1000); t)), t]", true),
    ] {
        let v1 = compile_expression(source).unwrap();
        let lane = Program::standard(source).unwrap();
        assert_eq!(lane.in_turn(), in_turn, "{source}");
        let evaluation = seeded(71).start();
        let mut out = Output::new();
        Runner::new().run(&lane.bind(view).with_context(&evaluation), &mut out);
        for i in 0..view.len() {
            let row = view.at(i).materialize();
            let alone = lane.evaluate_with(&row, seeded(71 + i as u64)).unwrap();
            assert_eq!(out.at(i).materialize(), alone, "{source} at {i}");
            fastrand::seed(i as u64);
            let expected = v1.evaluate(row.clone()).unwrap();
            fastrand::seed(i as u64);
            assert_eq!(lane.evaluate(&row).unwrap(), expected, "{source} at {i}");
        }
    }
}

#[test]
fn invalid_builtin_arguments_are_row_errors() {
    for (src, inputs, message, expected) in [
        (
            "median(x)",
            [json!([]), json!([1, 5]), json!([2])],
            "Index out of bounds",
            json!(3),
        ),
        (
            "rand(x)",
            [json!(-1), json!(-0.4), json!(0)],
            "Invalid upper range",
            json!(0),
        ),
        (
            "d('2024-02-29').format(x)",
            [json!("%Q"), json!("%Y-%%"), json!("%")],
            "Invalid date format",
            json!("2024-%"),
        ),
    ] {
        let values = inputs.iter().map(Variable::from).collect::<Vec<_>>();
        let cols = Columns::new(3).with("x", Column::Any(&values));
        let view = View::from(&cols).select(&[0, 1, 0, 2]);
        let lane = Program::standard(src).unwrap();
        let v1 = compile_expression(src).unwrap();
        let mut runner = Runner::new();
        let mut out = Output::new();
        runner.run(&lane.bind(view), &mut out);
        for i in 0..view.len() {
            let row = view.at(i).materialize();
            let want = v1
                .evaluate(row.clone())
                .map(|v| v.to_value())
                .map_err(|e| e.to_string());
            if i == 0 {
                assert!(want.as_ref().unwrap_err().contains(message), "{want:?}");
            }
            if i == 1 {
                assert_eq!(want, Ok(expected.clone()));
            }
            assert_eq!(
                lane.evaluate(&row)
                    .map(|v| v.to_value())
                    .map_err(|e| e.to_string()),
                want
            );
            let actual = match runner.error(i) {
                Some(e) => Err(e.to_string()),
                None => Ok(out.at(i).materialize().to_value()),
            };
            assert_eq!(actual, want, "{src} at {i}");
        }
    }
    let invalid = Program::standard("rand(-1)").unwrap();
    fastrand::seed(71);
    let seed = fastrand::get_seed();
    assert!(invalid.evaluate(&Variable::Null).is_err());
    assert_eq!(fastrand::get_seed(), seed);
}

#[test]
fn zoned_date_at_utc_boundary_remains_valid_and_renderable() {
    let src = "d(-8334601228800000, 'Pacific/Kiritimati')";
    let date = Program::standard(src)
        .unwrap()
        .evaluate(&Variable::Null)
        .unwrap();
    let rendered = date.to_value();
    assert!(rendered.as_str().unwrap().starts_with("-262144-12-31T"));
    let Variable::Dynamic(value) = &date else {
        panic!("expected a date")
    };
    assert_eq!(value.as_text(), rendered.as_str());
    assert_eq!(
        compile_expression(src)
            .unwrap()
            .evaluate(Variable::Null)
            .unwrap()
            .to_value(),
        rendered
    );
    let fields = Program::standard(&format!("x = {src}; [x.isValid(), x.year()]")).unwrap();
    assert_eq!(
        fields.evaluate(&json!({})).unwrap().to_value(),
        json!([true, -262144])
    );
}

#[test]
fn csv_oracle() {
    let mut count = 0;
    for (unary, csv) in [
        (false, include_str!("data/standard.csv")),
        (false, include_str!("data/date.csv")),
        (true, include_str!("data/unary.csv")),
    ] {
        let mut reader = csv::ReaderBuilder::new()
            .flexible(true)
            .delimiter(b';')
            .comment(Some(b'#'))
            .from_reader(csv.as_bytes());
        for record in reader.records() {
            let r = record.unwrap();
            let source = r[0].trim();
            let input = r.get(1).unwrap_or_default().trim();
            let v = if input.is_empty() {
                Variable::Null
            } else {
                Variable::from(serde_json5::from_str::<Value>(input).unwrap())
            };
            fastrand::seed(42);
            let expected = if unary {
                compile_unary_expression(source)
                    .and_then(|e| e.evaluate(v.deep_clone()))
                    .map(Variable::Bool)
            } else {
                compile_expression(source).and_then(|e| e.evaluate(v.deep_clone()))
            };
            fastrand::seed(42);
            let actual = if unary {
                Program::unary(source)
            } else {
                Program::standard(source)
            }
            .and_then(|p| p.evaluate(&v));
            assert_eq!(
                actual.map(|v| v.to_value()).map_err(|e| e.to_string()),
                expected.map(|v| v.to_value()).map_err(|e| e.to_string()),
                "{source}"
            );
            count += 1;
        }
    }
    println!("{count} expression CSV cases");
}

fn verify_rows<'a>(src: &str, view: View<'_, 'a>) -> Output<'a> {
    let v1 = compile_expression(src).unwrap();
    let p = Program::standard(src).unwrap();
    let mut r = Runner::new();
    let mut out = Output::new();
    r.run(&p.bind(view), &mut out);
    assert_eq!(out.len(), view.len());
    for i in 0..view.len() {
        let got = r.error(i).map_or_else(
            || Ok(out.at(i).materialize()),
            |e| {
                assert!(matches!(out.at(i), ValueRef::Missing));
                Err(e.to_string())
            },
        );
        let expected = v1
            .evaluate(view.at(i).materialize())
            .map_err(|e| e.to_string());
        if let (Ok(Variable::Number(actual)), Ok(Variable::Number(want))) = (&got, &expected) {
            assert_eq!(actual.scale(), want.scale(), "{src} scale at {i}");
            assert_eq!(actual.to_string(), want.to_string(), "{src} render at {i}");
        }
        assert_eq!(got, expected, "{src} at {i}");
    }
    out
}

#[test]
fn guarded_operands_keep_numeric_neighbors_and_first_faults() {
    let mixed: Vec<_> = [
        json!(5),
        json!(null),
        json!(true),
        json!("left"),
        json!({"x":1}),
        json!(9),
    ]
    .into_iter()
    .map(Variable::from)
    .collect();
    let other: Vec<_> = [
        json!(3),
        json!(2),
        json!(0),
        json!("right"),
        json!([]),
        json!(1),
    ]
    .into_iter()
    .map(Variable::from)
    .collect();
    let data = Column::I64(&[1, 2, 3, 4, 5, 6]);
    let nullable = Column::Nullable(&data, &[true, true, false, true, false, true]);
    let c = Columns::new(6)
        .with("x", Column::Any(&mixed))
        .with("y", Column::Any(&other))
        .with(
            "z",
            Column::Present(&nullable, &[true, false, true, true, true, true]),
        )
        .with(
            "active",
            Column::Bool(&[true, false, false, true, false, true]),
        );
    for src in [
        "x + y",
        "x * y + z",
        "x * 2 + (z - 1)",
        "z * 3 + 1",
        "x == y",
        "x >= y",
        "active ? x + y : 4",
        "(active ? x * y : 3) + 1",
        "(z / 0) ?? 4",
        "x == null ? 5 : x * 2",
    ] {
        let out = verify_rows(src, (&c).into());
        if matches!(src, "z * 3 + 1" | "x + y" | "x * y + z") {
            assert!(matches!(out.base(), Column::I64(_)))
        }
        verify_rows(src, View::from(&c).select(&[4, 3, 0, 1, 3, 2, 5, 0]));
    }
}

#[test]
fn dense_tails_and_signed_widening() {
    for n in [0usize, 1, 2, 7, 8, 15, 16, 17, 31, 32, 33, 63, 64, 65, 513] {
        let x: Vec<_> = (0..n)
            .map(|i| [i64::MAX, i64::MIN, 0, -1, 7, -3, i64::MAX][i % 7])
            .collect();
        let y: Vec<_> = (0..n)
            .map(|i| [1, 1, i64::MIN, -1, 4, i64::MAX, i64::MAX][i % 7])
            .collect();
        let c = Columns::new(n)
            .with("x", Column::I64(&x))
            .with("y", Column::I64(&y));
        for src in [
            "x + y",
            "x - y",
            "x * y",
            "x + 1",
            "1 - x",
            "x - 1",
            "x * 2",
            "x + x",
            "(x + y) - 1",
            "x * y + 1",
        ] {
            let out = verify_rows(src, (&c).into());
            assert!(matches!(out.base(), Column::I64(_)), "{src} {n}");
        }
    }
}

#[test]
fn record_projection_and_nested_faults() {
    let rows = vec![
        json!({"a":{"x":2,"y":5},"orders":[{"x":1},{"x":2}]}),
        json!({"a":{"y":3,"x":4},"orders":[{"x":null},{"x":"bad"}]}),
        json!({"a":{"z":4},"orders":[]}),
        json!({"a":null,"orders":[{"x":10}]}),
    ];
    let vars: Vec<_> = rows.iter().map(Variable::from).collect();
    for view in [View::from(&rows), View::from(&vars)] {
        for src in [
            "a.x * a.y + a.x",
            "sum(map(orders, #.x * 2)) + 1",
            "a.x * 3 + sum(map(orders, #.x * 2))",
            "a.x == 2 ? sum(map(orders, #.x * 2)) : 1",
            "sum(map(orders, #.x > 0 ? #.x * 2 : 0))",
            "type(orders)",
            "bool(orders)",
            "isNumeric(orders)",
            "len(keys(orders))",
            "orders[0:]",
        ] {
            verify_rows(src, view.select(&[2, 3, 1, 0, 1, 2]));
        }
    }
}

#[test]
fn free_records_differ_in_shape_from_row_to_row() {
    let records = json!([
        {"id": 1, "who": {"name": "ann", "tags": ["a"], "age": 30}},
        {"who": {"age": "old", "name": "bob"}, "id": 2.50},
        {"extra": null, "who": {"tags": null, "name": null, "age": 7}, "id": "x"},
        {"who": "nobody"},
        {"who": null, "id": true},
        {},
        {"id": 3, "who": {"name": "cid", "tags": [1, {"name": "in"}], "age": false}}
    ]);
    let records: Vec<_> = (records.as_array().unwrap().iter())
        .map(Variable::from)
        .collect();
    for source in [
        "who.name",
        "who.name == 'bob'",
        "who.name ?? 'none'",
        "who.tags ?? []",
        "who.age",
        "who.age == 7 ? who.name : id",
        "id == id",
        "len(who.tags ?? [])",
    ] {
        verify_rows(source, Column::Any(&records).into());
        verify_rows(
            source,
            View::from(Column::Any(&records)).select(&[6, 3, 0, 0, 2]),
        );
    }
}

#[test]
fn decimal_and_dynamic_inputs_preserve_rendering() {
    let values = [
        Decimal::new(120, 2),
        Decimal::ZERO,
        Decimal::MAX,
        Decimal::MIN,
        Decimal::new(-75, 3),
        Decimal::new(5, 28),
        Decimal::from(i64::MAX),
    ];
    let dynamic = values.map(Variable::Number);
    for column in [Column::Decimal(&values), Column::Any(&dynamic)] {
        let cols = Columns::new(values.len()).with("x", column);
        for src in [
            "x + 1",
            "x - 1",
            "x * 2",
            "x * 0.5",
            "x * 3 - x",
            "(x + 1) * 2",
            "string(x * 0.0001)",
        ] {
            verify_rows(src, (&cols).into());
            verify_rows(src, View::from(&cols).select(&[2, 1, 3, 5, 6, 0, 4, 0]));
        }
    }
}

#[test]
fn decimal_outputs_reset_nulls_and_faults_between_runs() {
    let x = [
        Decimal::MAX,
        Decimal::new(-125, 2),
        Decimal::ONE,
        Decimal::ZERO,
    ];
    let y = [2, 0, 3, 0];
    let price = Column::Decimal(&x);
    let dense = Columns::new(4).with("x", price).with("y", Column::I64(&y));
    let guarded = Columns::new(4)
        .with("x", Column::Nullable(&price, &[true, true, true, false]))
        .with("y", Column::I64(&y));
    let mut runner = Runner::new();
    let mut out = Output::new();
    for src in [
        "x / y",
        "x % y",
        "x * y",
        "x * y + 1",
        "x - 1",
        "x / y",
        "x * 1",
    ] {
        let p = Program::standard(src).unwrap();
        for cols in [&guarded, &dense] {
            let expected = verify_rows(src, cols.into());
            runner.run(&p.bind(cols), &mut out);
            assert!(matches!(out.base(), Column::Decimal(_)));
            for i in 0..x.len() {
                let want = expected.at(i);
                assert_eq!(runner.error(i).is_some(), matches!(want, ValueRef::Missing));
                assert_eq!(out.at(i).materialize(), want.materialize());
            }
            if src == "x / y" {
                assert!(matches!(out.at(1), ValueRef::Null));
            }
        }
    }
    assert!(matches!(out.column(), Column::Decimal(_)));
}

#[test]
fn integer_results_with_dynamic_exceptions_are_reusable() {
    let values: Vec<_> = [
        json!(2),
        json!("a"),
        json!(null),
        json!(false),
        json!(1.25),
        json!(5),
    ]
    .into_iter()
    .map(Variable::from)
    .collect();
    let cols = Columns::new(values.len())
        .with("x", Column::Any(&values))
        .with("y", Column::Any(&values));
    for src in ["x+x", "x+y", "x*2+1", "x == null ? 7 : x + x", "x*y+1"] {
        let out = verify_rows(src, (&cols).into());
        if !src.contains('?') {
            assert!(matches!(out.base(), Column::I64(_)));
        }
        verify_rows(src, View::from(&cols).select(&[4, 1, 3, 1, 0, 5, 2, 4]));
    }
    let mut layout = Slots::new();
    let first = Place(&mut layout, Slot::ROOT).standard("x * 2");
    let second = Place(&mut layout, Slot::ROOT).standard("p + x");
    let x = layout.intern("x");
    let product = layout.intern("p");
    let sum = layout.intern("sum");
    let mut storage = Storage::new(&layout, values.len());
    storage.bind(x, Column::Any(&values));
    let mut r = Runner::new();
    run_into(&mut r, &first, &mut storage, product);
    assert!(r.error(1).is_some());
    assert!(
        matches!(storage.view(product).whole(),Some(Column::Overlay(o)) if matches!(o.base(),Column::I64(_)))
    );
    run_into(&mut r, &second, &mut storage, sum);
    assert_eq!(storage.at(sum, 0).number(), Some(6.into()));
    assert_eq!(storage.at(sum, 4).number(), Some(Decimal::new(375, 2)));
    assert!(matches!(storage.at(sum, 1), ValueRef::Missing));
    assert!(r.error(1).is_some());
}

#[test]
fn sparse_and_dense_faults_survive_masks_and_reuse() {
    for n in [0usize, 1, 15, 16, 17, 31, 32, 33, 64, 65, 513] {
        let values: Vec<_> = (0..n)
            .map(|i| if i % 5 == 0 { i64::MAX } else { i as i64 })
            .collect();
        let base = Column::I64(&values);
        let active: Vec<_> = (0..n).map(|i| i % 3 != 0).collect();
        let prog = Program::standard("x * x + 1").unwrap();
        let inputs: Vec<Vec<bool>> = [1, 2, 31, 509, 0]
            .map(|period| {
                (0..n)
                    .map(|i| period == 0 || (i + 1) % period != 0)
                    .collect()
            })
            .into();
        let cols: Vec<_> = inputs
            .iter()
            .map(|mask| {
                Columns::new(n)
                    .with("x", Column::Nullable(&base, mask))
                    .with(
                        "y",
                        Column::Present(&base, &mask[..mask.len().saturating_sub(1)]),
                    )
                    .with("active", Column::Bool(&active))
            })
            .collect();
        let mut r = Runner::new();
        let mut out = Output::new();
        for c in &cols {
            for src in [
                "x * x + 1",
                "x+y",
                "x * 3 + (y - 2)",
                "active ? x * x : 4",
                "active ? 1 : x - y",
                "x == null ? 3 : x * 2",
            ] {
                verify_rows(src, c.into());
                if n > 0 {
                    verify_rows(src, View::from(c).select(&[n - 1, 0, n - 1, n / 2, 0]));
                }
            }
            r.run(&prog.bind(c), &mut out);
            for i in 0..n {
                assert_eq!(r.error(i).is_some(), matches!(out.at(i), ValueRef::Missing));
            }
        }
        for i in 0..n {
            assert_eq!(r.error(i).is_some(), i % 5 == 0);
        }
    }
}

#[test]
fn facts_follow_the_syntax() {
    use std::ops::Bound::{Excluded, Included, Unbounded};
    let of = |source: &str| Place(&mut Slots::new(), Slot::ROOT).standard(source).facts;
    let n = |n: i64| Decimal::from(n);
    assert_eq!(of("('a')").literal, Some(Literal::Text("a".into())));
    assert!(of("-5").literal.is_none() && of("(x)").projection.is_some());
    let tests = |source: &str| -> Option<Vec<Test>> {
        let tests = of(source).tests?;
        Some(tests.into_iter().map(|(_, test)| test).collect())
    };
    let equal = |n: i64| Test::Equal(Literal::Number(n.into()));
    let range = |source: &str| match tests(source)?.as_slice() {
        [Test::Range(range)] => Some(*range),
        _ => None,
    };
    assert_eq!(tests("5 == x"), Some(vec![equal(5)]));
    assert_eq!(
        tests("x == 5 or x == 6"),
        Some(vec![Test::Any(vec![equal(5), equal(6)])])
    );
    assert_eq!(
        tests("x == 5 and y != 6"),
        Some(vec![equal(5), Test::Not(Box::new(equal(6)))])
    );
    assert_eq!(tests("x == 5 or y == 6"), None);
    assert_eq!(tests("x and y == 6"), None);
    for (source, expected) in [
        ("x > -5", Some((Excluded(n(-5)), Unbounded))),
        ("5 >= x", Some((Unbounded, Included(n(5))))),
        ("x >= 1 and x < 3", Some((Included(n(1)), Excluded(n(3))))),
        ("x in (1..3]", Some((Excluded(n(1)), Included(n(3))))),
        ("x > 1 and y < 3", None),
        ("x > 1 and x > 3", None),
        ("x > --5", None),
        ("x > y", None),
    ] {
        assert_eq!(range(source), expected, "{source}");
    }
    let unary = Place(&mut Slots::new(), Slot::ROOT).unary("> 5").facts;
    let range = Test::Range((Excluded(n(5)), Unbounded));
    assert_eq!(unary.tests.unwrap()[0].1, range);
}

#[test]
fn closures_and_constant_tests_agree_over_columns_and_rows() {
    let rows = [
        json!({"rate":2,"day":"2024-01-31","xs":[{"v":1,"ok":true},{"v":2.50,"ok":false}]}),
        json!({"rate":null,"day":null,"xs":[{"v":1,"ok":true}]}),
        json!({"rate":"text","day":"2024-02-29","xs":[]}),
        json!({"rate":1.0,"day":"2024-02-29T10:00:00Z","xs":[{"v":3,"ok":true},{"v":"bad","ok":"bad"}]}),
        json!({"rate":7,"day":"nope","xs":[{"v":null,"ok":false},{"ok":"bad"}]}),
        json!({"rate":true,"day":5,"xs":null}),
        json!({}),
    ];
    for source in [
        "map(xs, #.v * rate)",
        "sum(map(xs, #.v + rate))",
        "filter(xs, #.v >= rate)",
        "count(xs, #.v == rate)",
        "map(xs, map(xs, #.v == rate))",
        "map(xs, len(day))",
        "some(xs, #.ok)",
        "all(xs, #.ok)",
        "none(xs, #.ok)",
        "one(xs, #.ok)",
        "some(xs, #.v > rate)",
        "some(xs, #.v > 1)",
        "all(xs, #.v < 1)",
        "rate in [1, 2, 'text', null, true]",
        "rate not in [1, 2]",
        "rate in [1..5)",
        "rate not in (1..7]",
        "max([rate, 3, 2.50])",
        "min([rate, 1.0])",
        "sum([rate, 1.0])",
        "avg([rate, 1])",
        "round(rate / 3, 2)",
        "round(2.345, 2) + rate",
        "round(rate, -1)",
        "trunc(rate, 1)",
        "d(day).isBefore(d('2024-02-15'))",
        "d(day).diff(d('2024-01-01'), 'day')",
        "rate == 2 ? number('bad') : 1",
        "rate == 2 and number('bad') > 1",
        "rate == null ? 1 : rate",
        "(rate ?? 5) in [5]",
    ] {
        for rows in [&rows[..], &rows[..1], &rows[1..2], &rows[..0]] {
            verify_rows(source, rows.into());
        }
        let (v1, p) = (compile_expression(source), Program::standard(source));
        let (v1, p) = (v1.unwrap(), p.unwrap());
        for row in &rows {
            let expected = v1.evaluate(row.into()).map_err(|e| e.to_string());
            let mut runner = Runner::new();
            let actual = runner.one(&p.bind(View::from(row)));
            let actual = actual.map(|v| v.materialize()).map_err(|e| e.to_string());
            assert_eq!(actual, expected, "{source}");
        }
    }
}

#[test]
fn steps_name_the_whole_interval() {
    let row = json!({"score": 15});
    for test in [
        "score in [10..20]",
        "score not in (10..20)",
        "score in [ 1 .. len('ab') ]",
    ] {
        let source = format!("{test} ? 1 : 0");
        let program = Program::standard_with_steps(&source).unwrap();
        let (mut runner, mut out) = (Runner::new(), Output::new());
        runner.run_with_steps(&program.bind(&row), &mut out);
        let steps = runner.steps(&program, 0);
        let names: Vec<_> = steps.iter().map(|s| s.expression.to_string()).collect();
        assert!(names.iter().any(|name| name == test), "{names:?}");
    }
}

#[test]
fn steps_name_each_read_between_assignments() {
    let row = json!({"a": [1, 2]});
    for (source, expected) in [
        ("[a[0], a[0]]", 1),
        ("b = a[0]; a[0]", 2),
        ("b = a[0]; b = a[0]; b", 2),
        ("b = a; [a[0], b[0]]", 2),
        ("b = [1]; [b[0], b[0]]", 1),
        ("a.x = 1; [a[0], a[0]]", 1),
        ("a.x = 1; [a[0], a[1]]", 2),
    ] {
        let program = Program::standard_with_steps(source).unwrap();
        let (mut runner, mut out) = (Runner::new(), Output::new());
        runner.run_with_steps(&program.bind(&row), &mut out);
        let steps = runner.steps(&program, 0);
        let reads = steps.iter().filter(|s| s.expression.ends_with(']'));
        let reads = reads.filter(|s| !s.expression.starts_with('['));
        assert_eq!(reads.count(), expected, "{source}");
    }
}

fn answers<'a>(runner: &mut Runner<'a>, bound: &Bound<'_, 'a>) -> Vec<Value> {
    let mut out = Output::new();
    runner.run(bound, &mut out);
    let answer = |i| match runner.error(i) {
        Some(e) => json!([e.to_string()]),
        None => out.at(i).materialize().to_value(),
    };
    (0..bound.len()).map(answer).collect()
}

/// Registers keep what the last expression left in them, which may be of
/// another type, of other rows or behind the slots of another program.
#[test]
fn a_used_runner_works_like_a_new_one() {
    let mixed = [
        json!(5),
        json!(null),
        json!("a"),
        json!([1, "b"]),
        json!({"v": 1}),
        json!(true),
    ];
    let mixed: Vec<_> = mixed.into_iter().map(Variable::from).collect();
    let items = Columns::new(5)
        .with("v", Column::I64(&[4, 5, 6, 7, 8]))
        .with("ok", Column::Bool(&[true, false, true, true, false]));
    let (items, numbers) = (Column::Struct(&items), Column::I64(&[1, 2, 3, 4, 5, 6]));
    let decimals = [15, 25, 35, 45, 55, 65].map(|n| Decimal::new(n, 1));
    let columns = Columns::new(6)
        .with("n", numbers)
        .with("d", Column::Decimal(&decimals))
        .with("b", Column::Bool(&[true, false, false, true, false, true]))
        .with(
            "s",
            Column::Text(&["a", "b", "", "2024-01-31", "a", "zeta"]),
        )
        .with("m", Column::Any(&mixed))
        .with(
            "o",
            Column::Nullable(&numbers, &[false, true, true, false, true, true]),
        )
        .with("xs", Column::List(&[0, 2, 2, 3, 3, 5, 5], &items));
    let values = [
        "n",
        "d",
        "s",
        "m",
        "o",
        "b",
        "1",
        "'x'",
        "null",
        "n + 1",
        "n / 0",
        "upper(s)",
        "[n, m]",
        "{a: n}",
        "d(s)",
        "filter(xs, #.ok)",
        "map(xs, #.v * n)",
        "sum(map(xs, #.v))",
        "missing",
        "xs[0].v",
        "m ?? n",
        "o ?? d",
        "len(m)",
        "not m",
        "m ? n : s",
        "map(xs, m ? #.v : n)",
    ];
    let tests = [
        "b",
        "m",
        "s",
        "n > 3",
        "m == null",
        "not b",
        "m > 2",
        "missing",
        "true",
    ];
    let mut state = 7u64;
    let mut random = move |n: usize| {
        state = (state.wrapping_mul(0x5851F42D4C957F2D)).wrapping_add(0x14057B7EF767814F);
        (state >> 33) as usize % n
    };
    let mut programs = vec![];
    for _ in 0..600 {
        let (test, one, two) = (tests[random(9)], values[random(26)], values[random(26)]);
        let source = match random(6) {
            0 => one.to_owned(),
            1 => format!("({one}) ?? ({two})"),
            2 => format!("{test} and ({one})"),
            3 => format!("{test} ? ({one}) : ({test} ? 1 : ({two}))"),
            4 => format!("map(xs, {test} ? ({one}) : #.v)"),
            _ => format!("{test} ? ({one}) : ({two})"),
        };
        programs.push((Program::standard(&source).unwrap(), source));
    }
    let picks: Vec<Vec<usize>> = (0..40)
        .map(|_| (0..random(9)).map(|_| random(6)).collect())
        .collect();
    let mut used = Runner::new();
    for _ in 0..20_000 {
        let (program, source) = &programs[random(600)];
        let rows = &picks[random(40)];
        let view = View::from(&columns);
        let bound = match random(3) {
            0 => program.bind(view),
            1 => program.bind(view.select(rows)),
            _ => program.bind(view).select(rows),
        };
        assert_eq!(
            answers(&mut used, &bound),
            answers(&mut Runner::new(), &bound),
            "{source} {rows:?}"
        );
    }
}

#[test]
fn sums_keep_the_digits_and_scale_of_adding_one_at_a_time() {
    let digits = [0, 1, 25, 1 << 40, i64::MAX];
    let mut cells: Vec<_> = [0, 1, 4, 28]
        .into_iter()
        .flat_map(|scale| digits.map(|v| [v, -v].map(|v| Decimal::new(v, scale))))
        .flatten()
        .collect();
    cells.extend([Decimal::MAX, Decimal::MIN]);
    let n = cells.len();
    let items: Vec<_> = (0..n * n * n)
        .flat_map(|i| [i / n / n, i / n % n, i % n].map(|i| cells[i]))
        .collect();
    for size in [3, 7, 64] {
        let ends: Vec<_> = (0..=items.len() / size).map(|r| r * size).collect();
        let column = Column::Decimal(&items);
        let rows = Columns::new(ends.len() - 1).with("items", Column::List(&ends, &column));
        for source in ["sum(items)", "sum(map(items, #))", "sum(map(items, -#))"] {
            let v1 = compile_expression(source).unwrap();
            let program = Program::standard(source).unwrap();
            let (mut vm, mut out) = (Runner::new(), Output::new());
            vm.run(&program.bind(&rows), &mut out);
            for (r, list) in items.chunks_exact(size).enumerate() {
                let list = list.iter().map(|v| Variable::Number(*v)).collect();
                let row = Variable::empty_object();
                row.dot_insert("items", Variable::from_array(list));
                let expected = v1.evaluate(row).map(|v| v.to_string());
                let got = match vm.error(r) {
                    Some(e) => Err(e.to_string()),
                    None => Ok(out.at(r).materialize().to_string()),
                };
                assert_eq!(got, expected.map_err(|e| e.to_string()), "{source} {r}")
            }
        }
    }
    let edges = [i64::MAX, i64::MIN, 1 << 31, -(1 << 31), -1, 0, 1];
    let items: Vec<_> = (0..7usize.pow(4))
        .flat_map(|i| [1, 7, 49, 343].map(|k| edges[i / k % 7]))
        .collect();
    let ends: Vec<_> = (0..=items.len() / 4).map(|r| r * 4).collect();
    let column = Column::I64(&items);
    let rows = Columns::new(ends.len() - 1).with("items", Column::List(&ends, &column));
    let mut out = Output::new();
    Runner::new().run(
        &Program::standard("sum(items)").unwrap().bind(&rows),
        &mut out,
    );
    for (r, list) in items.chunks_exact(4).enumerate() {
        let sum = list.iter().map(|&v| Decimal::from(v)).sum::<Decimal>();
        assert_eq!(out.at(r).number(), Some(sum), "{list:?}")
    }
}

#[test]
fn a_name_in_a_loop_holds_what_its_item_lacks() {
    for source in [
        "map(xs, (t = #.x; t))",
        "map(xs, (t = #.x; t ?? 0))",
        "map(xs, (t = #.x.y; [t, type(t)]))",
        "filter(xs, (t = #.x; t == null))",
        "map(xs, (t = #.x; map([1], t)))",
        "{x: map([1, 0], (a = #.sub; a)), y: a}",
    ] {
        for xs in [
            json!([{"x": 1}, "oops", null, 5, {"x": null}, [1]]),
            json!([1]),
        ] {
            check(source, json!({"xs": xs, "a": 7}))
        }
    }
}

#[test]
fn nested_calls_compile_in_one_pass() {
    for (open, close) in [
        ("merge([", ", {a: 1}])"),
        ("mergeDeep([", ", {a: 1}])"),
        ("flatten([", "])"),
        ("values({a: ", "})"),
        ("filter(", ", true)"),
    ] {
        let source = |n| format!("{}o{}", open.repeat(n), close.repeat(n));
        assert!(Program::standard(&source(60)).is_ok());
        check(&source(3), json!({"o": {"b": 1}}));
        check(&source(3), json!({"o": [1, [2]]}));
    }
}
