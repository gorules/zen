use super::*;
use crate::compiled::leaf::{List, Records};
use crate::compiled::runtime::inspect::ColumnEvent::{Domain, Trace};
use serde_json::json;
use std::cell::Cell;
use zen_expression::lane::{Column, Values};
use zen_types::symbol::Symbol;
use zen_types::variable::Shape;

#[derive(Default)]
struct History {
    context: Variable,
    projections: Cell<usize>,
    checks: Cell<usize>,
}

impl Host for History {
    fn invoke(&mut self, _: Site, _: External) -> Pending<'_> {
        unreachable!()
    }

    fn injected(&self, history: &Variable) -> bool {
        self.checks.set(self.checks.get() + 1);
        matches!((&self.context, history),
            (Variable::Object(a), Variable::Object(b)) if Rc::ptr_eq(a, b))
    }

    fn project_trace(&self, value: Variable) -> Variable {
        self.projections.set(self.projections.get() + 1);
        if value
            .dot("$nodes")
            .is_some_and(|nodes| self.injected(&nodes))
        {
            let result = value.depth_clone(1);
            result
                .as_object()
                .unwrap()
                .borrow_mut()
                .remove_str("$nodes");
            return result;
        }
        value
    }
}

#[test]
fn shared_results_require_fresh_roots_in_the_complete_trace() {
    let host = History::default();
    let mut step = Step::compute(
        Slot(0),
        Slot(1),
        LaneProgram::standard("payload").unwrap(),
        vec!["a".into()],
    );
    step.action.publish.mode = Write::Patch;
    step.observation = Observation::Transition(Site(1));
    let program = Program::link(vec![Body {
        result: Slot(1),
        steps: vec![step],
    }]);
    let step = &program.functions[0].code[0].step;
    assert!(matches!(step.plan.view, plan::ResultView::Results));

    let value = Variable::from(json!({"b":[[]],"long_deleted_one":null,"long_deleted_two":null}));
    let leaf = Leaf::Any(Rc::from([value.clone()]));
    let raw = Data::one("a".into(), leaf.clone());
    let columns = Results::columns(&[leaf]);
    let prior = View::capture(&Data::one("x".into(), Leaf::nulls(1)), &host);
    fn prefix<'a>(base: &View<'a>, key: &str) -> View<'a> {
        View::new(Source::Columns(Data::empty(1))).publish(
            base,
            &Publish {
                mode: Write::Patch,
                path: Some(key.into()),
            },
        )
    }
    let first = prefix(&prior, "earlier").child(true);
    let second = prefix(&first, "sibling").child(true);
    let shared = second.results(step, &raw, &columns);
    assert!(shared.present());
    assert!(!prefix(&second, "next")
        .results(step, &raw, &columns)
        .present());
    for name in ["a", "a.other", "z.other", "$nodes"] {
        assert!(!prefix(&prior, name).results(step, &raw, &columns).present());
    }
    for wide in [
        Data::one("a".into(), Leaf::nulls(1)),
        Data::one("a.old".into(), Leaf::nulls(1)),
        Data::whole(vec![json!({"x":1}).into()]),
        Data::from_fields(
            1,
            vec![("x".into(), Leaf::nulls(1)), ("x".into(), Leaf::nulls(1))],
        ),
    ] {
        // The execution argument could omit the colliding key. Only
        // the full observation establishes that it is absent.
        let base = View::capture(&wide, &host);
        assert!(!base.results(step, &raw, &columns).present());
    }
    let wrong_rows = Results::columns(&[Leaf::nulls(2)]);
    assert!(!prior.results(step, &raw, &wrong_rows).present());
    assert!(!prior.results(step, &raw, &[]).present());

    let published = shared.publish(&second, &step.action.publish);
    value.dot_insert("b", json!([3]).into());
    let mut reader = Reader::default();
    let fact = Results::at(&columns, 0);
    let observed = fact.observed(&mut reader).next().unwrap();
    let output = reader.get(&published.at(0));
    assert_eq!(observed.to_value()["b"], json!([[]]));
    assert_eq!(observed.to_value(), output.to_value()["a"]);
    assert_eq!(raw.materialize_row(0).to_value()["a"]["b"], json!([3]));
}

#[test]
fn collected_facts_keep_sibling_aliases_and_separate_adjacent_parents() {
    let mut step = Step::compute(
        Slot(0),
        Slot(1),
        LaneProgram::standard("payload").unwrap(),
        vec!["value".into()],
    );
    step.action.map = Some(Map::default());
    step.action.publish.mode = Write::Replace;
    step.observation = Observation::Transition(Site(1));
    let program = Program::link(vec![Body {
        result: Slot(1),
        steps: vec![step],
    }]);
    let step = &program.functions[0].code[0].step;
    assert!(matches!(step.plan.view, plan::ResultView::Collected));
    let offsets = Offsets::new(Rc::from([0, 2, 2, 3]));
    let held = Variable::from(json!({"a": [], "b": {}}));
    let values = [Leaf::Any(vec![held.clone(); 3].into())];
    let output = |key: &str| {
        let records = Records::new(
            3,
            offsets.ends.clone(),
            vec![7],
            vec![(Symbol::from(key), values[0].clone(), Rc::from([7]))],
            None,
        );
        Data::one("".into(), Leaf::Records(Rc::new(records)))
    };
    let mut shared = None;
    inspect::record_columns();
    let columns = Collected::capture(&values, &offsets, &mut shared).unwrap();
    let payload = Payload::Results(columns.clone());
    let view = shared
        .unwrap()
        .view(step, &output("value"), &payload)
        .unwrap();
    let log = inspect::columns();
    assert!(log.contains(&Trace("trace rows isolated", 2)), "{log:?}");
    assert!(
        log.contains(&Trace("trace containers copied", 6)),
        "{log:?}"
    );
    assert!(log.contains(&Trace("trace shared mapped result fields", 1)));
    assert!(Collected(0)
        .view(step, &output("other"), &payload)
        .is_none());
    let object = |i| columns[0].materialize(i).as_object().unwrap();
    assert!(Rc::ptr_eq(&object(0), &object(1)));
    assert!(!Rc::ptr_eq(&object(0), &object(2)));
    assert!(!Rc::ptr_eq(&object(0), &held.as_object().unwrap()));
    held.dot_insert("a", json!([42]).into());
    let expected = json!({"value":{"a": [],"b": {}}});
    assert_eq!(view.at(0).to_value(), json!([expected, expected]));
    assert_eq!(view.at(1).to_value(), json!([]));
    assert_eq!(view.at(2).to_value(), json!([expected]));
}

#[test]
fn collected_results_reject_opaque_descendants_and_ambiguous_storage() {
    let offsets = Offsets::new(Rc::from([0, 2]));
    let held = Variable::from(json!([]));
    let date = zen_expression::DateValue::from_text("2025-03-22").unwrap();
    let opaque = Variable::from_array(vec![Variable::from_array(vec![date])]);
    let mixed = Leaf::Any(Rc::from([held, opaque]));
    let mut shared = None;
    let columns = Collected::capture(&[mixed.clone()], &offsets, &mut shared).unwrap();
    assert!(shared.is_none());
    assert!(!columns[0].same(&mixed));
    let scalar = Leaf::input(Column::new(Values::I64(&[1, 2])), 2);
    assert!(Collected::capture(&[scalar], &offsets, &mut shared).is_none());
    assert!(Collected::capture(&[mixed.clone(), mixed], &offsets, &mut shared).is_none());
    assert!(Collected::capture(&[Leaf::nulls(1)], &offsets, &mut shared).is_none());
    assert!(shared.is_none());
}

#[test]
fn inheritance_tracks_the_selected_cell_and_stops_at_a_join() {
    let input = Data::whole(vec![json!(2).into(), json!(5).into(), json!(8).into()]);
    let base = View::capture(&input, &History::default());
    let rows: Rc<[usize]> = Rc::from([0, 2]);
    let part = base.pick(Some(&rows));
    let mut restored = View::default();
    restored.scatter(&rows, part.clone());
    assert!(restored.at(2).inherits(&base.at(2)));
    assert!(restored.at(2).inherits(&part.at(1)));
    assert!(!part.at(1).inherits(&base.at(1)));
    assert!(!restored.at(1).inherits(&base.at(1)));
    assert_eq!(restored.at(1).to_value(), json!({}));
    let joined = restored.joined(false).pick(Some(&rows));
    assert!(!joined.at(1).inherits(&part.at(1)));
    assert_eq!(part.at(1).to_value(), json!(8));
    assert_eq!(joined.at(1).to_value(), json!({}));
}

#[test]
fn separate_list_snapshots_share_only_unedited_occurrences() {
    let host = History::default();
    let capture = |leaf| View::capture(&Data::one("items".into(), leaf), &host);
    let numbers = Leaf::input(Column::new(Values::I64(&[1, 2, 3])), 3);
    let offsets: Rc<[i32]> = Rc::from([0, 1, 3]);
    let valid: Rc<[u64]> = Rc::from([3]);
    let raw = List::leaf(numbers, offsets.clone(), valid.clone());
    let before = capture(raw.clone());
    let repeated = capture(raw.pick(&Rc::from([1, 1, 0])));
    let other = capture(List::leaf(
        Leaf::input(Column::new(Values::I64(&[4, 5, 6])), 3),
        offsets,
        valid,
    ));
    assert!(repeated.at(0).shares_columns(&before.at(1)));
    assert!(repeated.at(1).shares_columns(&before.at(1)));
    assert!(!repeated.at(0).shares_columns(&before.at(0)));
    assert!(!other.at(1).shares_columns(&before.at(1)));

    // A first loan after both captures must leave their values intact.
    let held = raw.lane_value(&Rc::new(()), 1, None).as_array().unwrap();
    held.borrow_mut().reverse();
    let edited = capture(raw.clone());
    let revived = raw.lane_value(&Rc::new(()), 1, None).as_array().unwrap();
    assert!(Rc::ptr_eq(&held, &revived));
    revived.borrow_mut().clear();
    assert!(edited.at(0).shares_columns(&before.at(0)));
    assert!(!edited.at(1).shares_columns(&before.at(1)));
    assert_eq!(edited.at(1).to_value()["items"], json!([3, 2]));
    assert_eq!(before.at(1).to_value()["items"], json!([2, 3]));
    assert_eq!(raw.materialize(1).to_value(), json!([]));

    // Exercise a local loan on a pick. Its two positions have identical
    // physical coordinates even after one of them has been reordered.
    let Some(Source::Columns(data)) = repeated.0.as_deref() else {
        panic!("column snapshot")
    };
    let picked = &data.fields[0].1;
    picked
        .lane_value(&Rc::new(()), 0, None)
        .as_array()
        .unwrap()
        .borrow_mut()
        .reverse();
    assert!(!repeated.at(0).shares_columns(&before.at(1)));
    assert!(!before.at(1).shares_columns(&repeated.at(0)));
    assert!(repeated.at(1).shares_columns(&before.at(1)));
    assert_eq!(repeated.at(0).to_value()["items"], json!([3, 2]));
    assert_eq!(repeated.at(1).to_value()["items"], json!([2, 3]));
}

#[test]
fn indexed_list_observations_check_source_parent_and_captured_slot() {
    let offsets: Rc<[i32]> = Rc::from([0, 2, 4]);
    let held = Variable::from(json!([{"n":1}]));
    let segment = |numbers: &'static [i64]| {
        let records = Records::new(
            4,
            vec![0, 1, 2, 3, 4],
            vec![15],
            vec![(
                Symbol::from("n"),
                Leaf::input(Column::new(Values::I64(numbers)), 4),
                Rc::from([15]),
            )],
            None,
        );
        let items = Leaf::Records(Rc::new(records))
            .captured_items(vec![0, 2], vec![held.clone(), json!([{"n":1}]).into()]);
        List::leaf(items, offsets.clone(), Rc::from([3]))
    };
    // The two pieces have the very same offsets and captured prefixes.
    let joined = Leaf::borrowed_route(
        vec![segment(&[1, 2, 1, 4]), segment(&[1, 6, 1, 8])],
        Rc::from([(0, 0), (1, 0), (0, 1), (1, 1)]),
    );
    let data = Data::one("".into(), joined.clone());
    let before = View::capture(&data, &History::default());
    let raw = Results::columns(&[joined]);
    held.as_array().unwrap().borrow()[0].dot_insert("n", json!(99).into());
    let after = View::capture(&data, &History::default());
    let mut reader = Reader::for_calls(true);
    inspect::record_columns();
    let first = reader.get(&before.at(0));
    let repeat = Results::at(&raw, 0).observed(&mut reader).next().unwrap();
    let changed = reader.get(&after.at(0));
    let log = inspect::columns();
    assert_eq!(
        log.iter()
            .filter(|e| **e == Domain("list items materialized", 2))
            .count(),
        2,
        "{log:?}"
    );
    assert!(
        log.contains(&Trace("trace list items reused", 2)),
        "{log:?}"
    );
    assert_eq!(first.to_value(), json!([[{"n":1}], [{"n":2}]]));
    assert_eq!(repeat.to_value(), first.to_value());
    assert_eq!(changed.to_value(), json!([[{"n":99}], [{"n":2}]]));
    for (row, n) in [(1, 6), (2, 4), (3, 8)] {
        assert_eq!(
            reader.get(&before.at(row)).to_value(),
            json!([[{"n":1}], [{"n":n}]])
        );
    }
    let separate = Reader::for_calls(true).get(&before.at(0));
    assert!(!Rc::ptr_eq(
        &first.as_array().unwrap(),
        &separate.as_array().unwrap()
    ));
}

#[test]
fn indexed_list_reuse_checks_the_base_span_and_both_patch_positions() {
    let source = Leaf::Records(Rc::new(Records::new(
        3,
        vec![0, 1, 2, 3],
        vec![7],
        vec![(
            Symbol::from("n"),
            Leaf::input(Column::new(Values::I64(&[1, 2, 3])), 3),
            Rc::from([7]),
        )],
        None,
    )));
    let list = |items, end| List::leaf(items, Rc::from([0, end, 3]), Rc::from([3]));
    let base = list(source.clone(), 2);
    let short = list(source.clone(), 1);
    let patch = |position, value: Variable| {
        let items = source.captured_items(vec![position], vec![value]);
        let routed = Leaf::borrowed_route(
            vec![list(items, 2), short.clone()],
            Rc::from([(0, 0), (1, 1)]),
        );
        freeze(&routed)
    };
    let same = patch(0, source.materialize(0));
    let changed = patch(0, json!([{"n":7}]).into());
    let other = patch(1, json!([{"n":8}]).into());
    let mut reader = Reader::for_calls(true);
    let original = reader.cell(&base, 0);
    let next = reader.cell(&same, 0);
    assert!(Rc::ptr_eq(
        &original.as_array().unwrap(),
        &next.as_array().unwrap()
    ));
    let first = reader.cell(&changed, 0);
    let second = reader.cell(&other, 0);
    assert_eq!(first.to_value(), json!([[{"n":7}], [{"n":2}]]));
    assert_eq!(second.to_value(), json!([[{"n":1}], [{"n":8}]]));
    assert_eq!(reader.cell(&base, 0).to_value(), original.to_value());
    assert_eq!(reader.cell(&short, 0).to_value(), json!([[{"n":1}]]));
    assert_eq!(original.to_value(), json!([[{"n":1}], [{"n":2}]]));
}

#[test]
fn list_reuse_preserves_wire_identity_for_empty_and_ambiguous_subtrees() {
    let key = Symbol::from("duplicate");
    let ambiguous = Variable::from_object(VariableMap::from_shape(
        Shape::of([&key, &key]),
        [Variable::Null, Variable::Bool(true)],
    ));
    let short = Variable::from_object(VariableMap::from_shape(Shape::of([&key]), []));
    let inner = List::leaf(
        Leaf::Any(vec![ambiguous, short, Variable::Null].into()),
        Rc::from([0, 0, 1, 2, 3]),
        Rc::from([15]),
    );
    let outer = List::leaf(inner, Rc::from([0, 0, 1, 2, 3, 4]), Rc::from([31]));
    let mut reader = Reader::for_calls(true);
    for row in 0..5 {
        let first = reader.cell(&outer, row);
        let repeat = reader.cell(&outer, row);
        // Only [[null]] keeps a definite scalar. Empty and nested empty
        // lists, duplicate keys and short maps must remain distinct.
        assert_eq!(
            crate::compiled::trace::native::same_prim(&first, &repeat),
            row == 4
        );
    }
}

#[test]
fn snapshot_comparison_limits_total_work_on_shared_subtrees() {
    let mut tree = Variable::Null;
    for _ in 0..20 {
        tree = Variable::from_array(vec![tree.clone(), tree]);
    }
    let mut remaining = 64;
    assert!(!same_snapshot(&tree, &tree, &mut remaining));
    assert_eq!(remaining, 0);
}

#[test]
fn scalar_request_proof_checks_origins_order_holes_and_captured_columns() {
    let raw = Leaf::input(Column::new(Values::I64(&[1, 2])), 2);
    let masked = Leaf::input(Column::with_validity(Values::I64(&[5, 6]), &[1], 0), 2);
    let data = Data::from_fields(
        2,
        vec![
            ("o.amount".into(), masked.clone()),
            ("keep".into(), raw.clone()),
        ],
    );
    let requests = Requests::capture(&data, &RequestSharing::Separate);
    let frozen = View::capture(&data, &History::default());
    let keys = [Key::from("o.amount")];
    assert!(requests.scalar_receivers(0, &frozen.at(0), &keys));
    assert!(!requests.scalar_receivers(1, &frozen.at(1), &keys));
    assert!(requests.scalar_field(0, 2, 0, "keep").is_some());
    assert!(requests.scalar_field(0, 1, 0, "keep").is_none());
    assert!(requests.scalar_field(0, 2, 0, "o").is_none());
    assert!(requests.scalar_field(1, 2, 0, "o.amount").is_none());
    assert!(requests.scalar_record(1, &frozen.at(1)));
    assert!(!requests.scalar_record(1, &frozen.at(0)));
    assert!(!requests.scalar_record(0, &View::capture(&data, &History::default()).at(0)));
    for fields in [
        vec![
            ("keep".into(), raw.clone()),
            ("o.amount".into(), masked.clone()),
        ],
        vec![
            ("o.amount".into(), raw.clone()),
            ("keep".into(), raw.clone()),
        ],
        vec![("o.amount".into(), masked.clone())],
    ] {
        let other = View::new(Source::Columns(Data::from_fields(2, fields)));
        assert!(!Requests::capture(&data, &RequestSharing::Separate).scalar_record(0, &other.at(0)));
    }
    for fields in [
        vec![
            ("o".into(), raw.clone()),
            ("o.amount".into(), masked.clone()),
        ],
        vec![
            ("o.amount".into(), masked.clone()),
            ("o.amount".into(), raw.clone()),
        ],
        vec![("$nodes".into(), raw.clone())],
        vec![("".into(), raw)],
        vec![(
            "o".into(),
            Leaf::Any(vec![json!({"amount":1}).into(); 2].into()),
        )],
    ] {
        let input = Data::from_fields(2, fields);
        let view = View::new(Source::Columns(input.clone()));
        assert!(!Requests::capture(&input, &RequestSharing::Separate).scalar_record(0, &view.at(0)));
    }
}

#[test]
fn scalar_return_inheritance_rechecks_the_frozen_row_and_version() {
    let raw = Leaf::input(Column::new(Values::I64(&[7, 7])), 2);
    let data = Data::from_fields(2, vec![("x".into(), raw.clone())]);
    let first = View::capture(&data, &History::default());
    let record = first.at(0);
    assert!(first.joined(false).at(0).ends_record(&record));
    assert!(!first.at(1).ends_record(&record));
    assert!(!View::capture(&data, &History::default())
        .at(0)
        .ends_record(&record));
    assert!(!first.clone().child(true).at(0).ends_record(&record));
    assert!(!first.path("x").at(0).ends_record(&record));
    assert!(!first.joined(true).at(0).ends_record(&record));
    let updated = first.committed(vec![("x".into(), raw)]);
    assert!(!updated.at(0).ends_record(&record));
}

#[test]
fn singleton_trace_proof_distinguishes_scalars_from_opaque_or_normalized_cells() {
    for (cell, scalar) in [
        (Variable::Null, true),
        (json!("text").into(), true),
        (json!({"hidden":1}).into(), false),
        (json!([]).into(), false),
        (
            zen_expression::DateValue::from_text("2025-03-22").unwrap(),
            false,
        ),
    ] {
        let value = Leaf::Any(Rc::from([cell]));
        let data = Data::one("x.n".into(), value.clone());
        let requests = Requests::capture(&data, &RequestSharing::Separate);
        let view = View::capture(&data, &History::default());
        assert_eq!(requests.scalar_record(0, &view.at(0)), scalar);
        assert!(!requests.scalar_record(0, &view.clone().child(true).at(0)));
        assert!(!requests.scalar_record(0, &view.path("x").at(0)));
        if scalar {
            assert!(!requests.fresh_member("x"));
            assert!(requests.fresh_member("xy"));
        }
        let escaped = Data::one(Data::field_path("x\\n"), value);
        let frozen = View::capture(&escaped, &History::default());
        assert!(
            !Requests::capture(&escaped, &RequestSharing::Separate).scalar_record(0, &frozen.at(0))
        );
    }
}

#[test]
fn appended_results_require_the_exact_commit_in_the_same_row() {
    let kept = Leaf::input(Column::new(Values::I64(&[1, 2])), 2);
    let cell = Leaf::input(Column::with_validity(Values::I64(&[1, 2]), &[1], 0), 2);
    let original = Data::one("x.n".into(), kept.clone());
    let requests = Requests::capture(&original, &RequestSharing::Separate);
    let input = View::new(Source::Columns(original));
    let result = Results::columns(std::slice::from_ref(&cell));
    let keys = [("field".into(), "v".into())];
    let output = |old, key: &str, value| {
        View::new(Source::Columns(Data::from_fields(
            2,
            vec![("x.n".into(), old), (key.into(), value)],
        )))
    };
    let after = output(kept.clone(), "o.p.v", cell.clone());
    let raw = Results::at(&result, 0);
    inspect::record_columns();
    assert!(raw.appended(&requests, &after.at(0), &input.at(0), "o.p", &keys));
    assert!(!raw.appended(&requests, &after.at(0), &input.at(1), "o.p", &keys));
    assert!(!Results::at(&result, 1).appended(&requests, &after.at(1), &input.at(1), "o.p", &keys));
    assert_eq!(
        inspect::columns()
            .iter()
            .filter(|e| **e == Domain("trace wrapped prefix fields checked", 1))
            .count(),
        1
    );
    let other = View::new(Source::Columns(Data::one("x.n".into(), cell.clone())));
    assert!(!raw.appended(&requests, &after.at(0), &other.at(0), "o.p", &keys));
    for changed in [
        output(cell.clone(), "o.p.v", cell.clone()),
        output(kept.clone(), "o.p.v", kept.clone()),
        output(kept, "o.pp.v", cell),
    ] {
        assert!(!raw.appended(&requests, &changed.at(0), &input.at(0), "o.p", &keys));
    }
}

#[test]
fn empty_program_has_no_request_to_share() {
    let program = Program::link(Vec::new());
    assert!(matches!(program.request_sharing, RequestSharing::Separate));
}

#[test]
fn record_requests_freeze_order_presence_and_values_before_any_reader() {
    let a = Symbol::from("a");
    let b = Symbol::from("b");
    let amount = rust_decimal::Decimal::new(12300, 4);
    let held = Variable::from_object(VariableMap::from_shape(
        Shape::of([&b, &a]),
        [Variable::Null, Variable::Number(amount)],
    ));
    let first = Variable::from_array(vec![
        held.clone(),
        Variable::from_object(VariableMap::from_shape(
            Shape::of([&a, &b]),
            [Variable::Bool(true), json!("x").into()],
        )),
        json!({"b":null}).into(),
        Variable::Null,
        json!({}).into(),
    ]);
    let values = [
        first.clone(),
        json!([]).into(),
        Variable::Null,
        json!([{"hidden":[1]}]).into(),
        Variable::from_array(vec![held.clone()]),
    ];
    let column = Column::with_validity(Values::Any(&values), &[0b10111], 0);
    let data = Data::one("items".into(), Leaf::input(column, values.len()));
    let expected: Vec<_> = (0..data.rows)
        .map(|row| data.materialize_row(row).to_value())
        .collect();
    inspect::record_columns();
    let requests = Requests::capture(&data, &RequestSharing::AllowDetached);
    let log = inspect::columns();
    assert!(
        log.contains(&Trace("trace record items frozen", 6)),
        "{log:?}"
    );
    assert!(log.contains(&Trace("trace request rows shared", 5)));
    assert!(!log.iter().any(|event| matches!(
        event,
        Trace("trace containers copied", _)
            | Domain("snapshot containers copied" | "record item objects", _)
    )));
    let view = requests.view();
    assert!(requests.owns(0, &view.at(0)));
    assert!(!requests.owns(0, &view.at(4)));
    assert!(!requests.owns(0, &View::capture(&data, &History::default()).at(0)));
    held.dot_insert("a", json!([1]).into());
    first.as_array().unwrap().borrow_mut().clear();
    for (row, expected) in expected.into_iter().enumerate() {
        assert_eq!(requests.materialize_row(row).to_value(), expected);
        assert_eq!(view.at(row).to_value(), expected);
    }
    let list = requests
        .materialize_row(0)
        .dot("items")
        .unwrap()
        .as_array()
        .unwrap();
    let left = list.borrow()[0].as_object().unwrap();
    let right = list.borrow()[1].as_object().unwrap();
    assert!(left.borrow().keys().eq([&b, &a]));
    assert!(right.borrow().keys().eq([&a, &b]));
    let Variable::Number(value) = left.borrow().get_str("a").unwrap().clone() else {
        panic!("decimal")
    };
    assert_eq!(value.serialize(), amount.serialize());
    list.borrow_mut().clear();
    assert_eq!(view.at(0).to_value()["items"].as_array().unwrap().len(), 5);
}

#[test]
fn record_requests_stop_at_the_first_dictionary_width_or_rank() {
    let limit = (1..).find(|&width| Reader::dictionary(width)).unwrap() - 1;
    let keys: Vec<_> = (0..=limit)
        .map(|i| Symbol::from(format!("field{i}")))
        .collect();
    let record = |names: &[Symbol]| {
        Variable::from_object(VariableMap::from_shape(
            Shape::of(names),
            vec![Variable::Null; names.len()],
        ))
    };
    let first = record(&keys[..limit]);
    let accepted = Leaf::Any(Rc::from([Variable::from_array(vec![first])]));
    assert!(accepted.frozen_records().is_some());

    // A new name grows the union. Reversing names grows only the rank
    // directory, crossing the limit on the first or second extra slot.
    for (width, crossing) in [
        (limit, record(&keys[limit..])),
        (limit, record(&[keys[1].clone(), keys[0].clone()])),
        (
            limit - 1,
            record(&[keys[2].clone(), keys[1].clone(), keys[0].clone()]),
        ),
    ] {
        let list = Variable::from_array(vec![record(&keys[..width]), crossing, record(&keys[..4])]);
        let input = Data::one("items".into(), Leaf::Any(Rc::from([list.clone()])));
        let expected = input.materialize_row(0).to_value();
        inspect::record_columns();
        let requests = Requests::capture(&input, &RequestSharing::AllowDetached);
        let events = inspect::columns();
        assert!(requests.owns(0, &requests.view().at(0)));
        assert!(events.contains(&Trace("trace detached request rows shared", 1)));
        assert!(events.contains(&Domain("member field positions resolved", width)));
        assert!(!events.contains(&Domain("member field positions resolved", 4)));
        assert!(events.contains(&Domain("snapshot containers copied", 4)));
        list.as_array().unwrap().borrow_mut().clear();
        assert_eq!(requests.materialize_row(0).to_value(), expected);
    }
}

#[test]
fn detached_requests_keep_aliases_but_never_share_host_projections() {
    let held = Variable::from(json!({"n":1}));
    let twice = Variable::from_array(vec![held.clone(), held.clone()]);
    let data = Data::one("items".into(), Leaf::Any(Rc::from([twice])));
    inspect::record_columns();
    let requests = Requests::capture(&data, &RequestSharing::AllowDetached);
    let log = inspect::columns();
    assert!(requests.owns(0, &requests.view().at(0)));
    assert!(log.contains(&Trace("trace detached request rows shared", 1)));
    assert!(log.contains(&Domain("snapshot containers copied", 2)));
    let frozen = requests
        .materialize_row(0)
        .dot("items")
        .unwrap()
        .as_array()
        .unwrap();
    let a = frozen.borrow()[0].as_object().unwrap();
    let b = frozen.borrow()[1].as_object().unwrap();
    assert!(Rc::ptr_eq(&a, &b));
    assert!(!Rc::ptr_eq(&a, &held.as_object().unwrap()));
    let event = Reader::default().get(&requests.view().at(0));
    assert!(Rc::ptr_eq(
        &frozen,
        &event.dot("items").unwrap().as_array().unwrap()
    ));

    let host = History {
        context: held.clone(),
        ..Default::default()
    };
    let input = Data::from_fields(
        1,
        vec![
            (
                "items".into(),
                Leaf::Any(Rc::from([Variable::from_array(vec![held.clone()])])),
            ),
            ("$nodes".into(), Leaf::Any(Rc::from([held.clone()]))),
        ],
    );
    let requests = Requests::capture(&input, &RequestSharing::AllowDetached);
    assert!(!requests.view().present());
    let row = requests.materialize_row(0);
    let array = row.dot("items").unwrap().as_array().unwrap();
    assert!(Rc::ptr_eq(
        &array.borrow()[0].as_object().unwrap(),
        &row.dot("$nodes").unwrap().as_object().unwrap(),
    ));
    let projected = View::capture(&input, &host);
    held.dot_insert("n", json!(9).into());
    assert_eq!(projected.at(0).to_value(), json!({"items":[{"n":1}]}));
    assert_eq!(row.to_value()["$nodes"]["n"], 1);
    assert_eq!(event.to_value()["items"], json!([{"n":1},{"n":1}]));
}

#[test]
fn detached_request_sharing_respects_masks_row_boundaries_and_opaque_values() {
    let list = Variable::from(json!([{"value":[null, 3]}, null, {}]));
    let date = zen_expression::DateValue::from_text("2025-03-22").unwrap();
    let opaque = Variable::from_array(vec![Variable::from_array(vec![date.clone()])]);
    let cells = [
        list.clone(),
        list.clone(),
        opaque.clone(),
        json!([]).into(),
        Variable::Null,
    ];
    let raw = Column::with_validity(Values::Any(&cells), &[0b11011], 0);
    let input = Data::from_fields(
        5,
        vec![
            ("payload".into(), Leaf::input(raw, 5)),
            (
                "code".into(),
                Leaf::input(Column::new(Values::I64(&[1, 2, 3, 4, 5])), 5),
            ),
        ],
    );
    let before: Vec<_> = (0..5)
        .map(|i| input.materialize_row(i).to_value())
        .collect();
    assert!(!Requests::capture(&input, &RequestSharing::Separate)
        .view()
        .present());
    inspect::record_columns();
    let requests = Requests::capture(&input, &RequestSharing::AllowDetached);
    let log = inspect::columns();
    assert!(
        log.contains(&Trace("trace detached request rows shared", 5)),
        "{log:?}"
    );
    assert!(
        log.contains(&Domain("snapshot containers copied", 9)),
        "{log:?}"
    );
    let view = requests.view();
    let row = |i| {
        requests
            .materialize_row(i)
            .dot("payload")
            .unwrap()
            .as_array()
            .unwrap()
    };
    assert!(!Rc::ptr_eq(&row(0), &row(1)));
    assert!(!Rc::ptr_eq(&row(0), &list.as_array().unwrap()));
    for cell in [opaque, date] {
        let input = Data::one("payload".into(), Leaf::Any(Rc::from([list.clone(), cell])));
        let requests = Requests::capture(&input, &RequestSharing::AllowDetached);
        assert!(!requests.view().present());
        assert_eq!(
            requests.materialize_row(0).to_value()["payload"],
            list.to_value()
        );
    }
    for name in ["", "$nodes", "parent.child"] {
        let input = Data::one(name.into(), Leaf::Any(Rc::from([list.clone()])));
        assert!(!Requests::capture(&input, &RequestSharing::AllowDetached)
            .view()
            .present());
    }
    list.as_array().unwrap().borrow_mut().clear();
    for (i, expected) in before.into_iter().enumerate() {
        assert!(requests.owns(i, &view.at(i)));
        assert_eq!(requests.materialize_row(i).to_value(), expected);
        assert_eq!(view.at(i).to_value(), expected);
    }
}

#[test]
fn native_columns_and_scalar_any_do_not_need_detached_request_sharing() {
    let items = Column::new(Values::I64(&[1, 2, 3]));
    let lists = Column::new(Values::List {
        offsets: &[0, 3],
        child: (&items).into(),
    });
    for (leaf, scalar) in [
        (Leaf::input(lists, 1), false),
        (Leaf::Any(Rc::from([json!(7).into()])), true),
    ] {
        let input = Data::one("payload".into(), leaf);
        inspect::record_columns();
        let requests = Requests::capture(&input, &RequestSharing::AllowDetached);
        let log = inspect::columns();
        assert!(!requests.view().present());
        assert!(!log.iter().any(|v| matches!(
            v,
            Domain("snapshot cells adapted" | "snapshot containers copied", _)
                | Trace("trace detached request rows shared", _)
        )));
        let view = View::capture(&input, &History::default());
        assert_eq!(
            requests.materialize_row(0).to_value(),
            view.at(0).to_value()
        );
        assert_eq!(requests.scalar_record(0, &view.at(0)), scalar);
    }
}

#[test]
fn record_requests_recheck_descendants_arity_and_keys_for_each_item() {
    let key = Symbol::from("n");
    let shape = Shape::of([&key]);
    let plain = Variable::from_object(VariableMap::from_shape(shape.clone(), [Variable::Null]));
    let child: Variable = json!([1, 2]).into();
    let nested = Variable::from_object(VariableMap::from_shape(shape.clone(), [child.clone()]));
    for item in [
        nested,
        Variable::from_object(VariableMap::from_shape(shape, [])),
        Variable::from_object(VariableMap::from_shape(
            Shape::of([&key, &key]),
            [Variable::Null, Variable::Bool(true)],
        )),
        json!({"a.b":1}).into(),
        json!({"n":{"nested":true}}).into(),
        json!(1).into(),
    ] {
        let list = Variable::from_array(vec![plain.clone(), item]);
        let leaf = Leaf::Any(Rc::from([list]));
        assert!(leaf.frozen_records().is_none());
    }
    let list = Variable::from_array(vec![
        json!({"n":null}).into(),
        Variable::from_object(VariableMap::from_shape(Shape::of([&key]), [child.clone()])),
    ]);
    let input = Data::one("items".into(), Leaf::Any(Rc::from([list])));
    let view = View::capture(&input, &History::default());
    child.as_array().unwrap().borrow_mut().clear();
    assert_eq!(
        view.at(0).to_value(),
        json!({"items":[{"n":null},{"n":[1,2]}]})
    );
}

#[test]
fn observations_keep_list_offsets_and_scalar_fields_until_read() {
    let host = History {
        context: json!({"v":1}).into(),
        ..Default::default()
    };
    let numbers = Leaf::input(Column::new(Values::I64(&[3, 5, 8])), 3);
    let handles = Leaf::Any(vec![host.context.clone(); 3].into());
    let rows = Records::new(
        3,
        vec![0, 2, 2, 3],
        vec![0b101],
        vec![
            (Symbol::from("n"), numbers.clone(), Rc::from([7])),
            (Symbol::from("$nodes"), handles, Rc::from([7])),
        ],
        None,
    );
    let offsets: Rc<[i32]> = Rc::from([0, 2, 3]);
    let lists = List::leaf(Leaf::Records(Rc::new(rows)), offsets.clone(), Rc::from([3]));
    inspect::record_columns();
    assert!(freeze(&numbers).same(&numbers));
    let raw = Results::columns(std::slice::from_ref(&lists));
    let whole = View::capture(&Data::one("".into(), lists.clone()), &host);
    let named = View::capture(&Data::one("$nodes".into(), lists.clone()), &host);
    let committed = View::default().committed(vec![("out".into(), lists.clone())]);
    let ranked = View::default().ranked(vec![("out".into(), lists, vec![(0, Rc::from([3]))])]);
    let log = inspect::columns();
    assert_eq!(host.projections.get(), 0);
    assert_eq!(host.checks.get(), 0);
    for event in [
        Trace("trace frozen cells", 3),
        Trace("trace rows isolated", 2),
        Trace("trace containers copied", 2),
        Trace("trace container slots copied", 2),
    ] {
        assert_eq!(log.iter().filter(|e| **e == event).count(), 5, "{log:?}");
    }
    assert!(
        !log.iter().any(|e| matches!(
            e,
            Domain(
                "list items materialized"
                    | "record item objects"
                    | "list dense records"
                    | "list dense cells"
                    | "record row materialized",
                _
            )
        )),
        "{log:?}"
    );

    let Some(Source::Columns(data)) = whole.0.as_deref() else {
        panic!("base")
    };
    for frozen in [&data.fields[0].1, &raw[0]] {
        let Leaf::List(list) = frozen else {
            panic!("outer list")
        };
        assert!(Rc::ptr_eq(&list.offsets, &offsets));
        let Leaf::Records(records) = &list.child else {
            panic!("inner records")
        };
        assert!(records.fields()[0].1.same(&numbers));
        assert_eq!(records.validity(), [0b101]);
    }
    host.context.dot_insert("v", json!(42).into());
    let expected = json!([[{"n":3,"$nodes":{"v":1}},{"n":5,"$nodes":{"v":1}}],null]);
    assert_eq!(
        Results::at(&raw, 0)
            .observed(&mut Reader::default())
            .next()
            .unwrap()
            .to_value(),
        expected
    );
    assert_eq!(whole.at(0).to_value(), expected);
    assert_eq!(named.at(0).to_value()["$nodes"], expected);
    assert_eq!(committed.at(0).to_value()["out"], expected);
    assert_eq!(ranked.at(0).to_value()["out"], expected);
}

#[test]
fn native_list_observations_preserve_member_masks_and_dictionary_nulls() {
    let host = History::default();
    let shared = Variable::from(json!({"v":1}));
    let values = [shared.clone(), Variable::Null, shared.clone()];
    let numbers = [3, 5, 8];
    let fields = [
        ("n", Column::new(Values::I64(&numbers))),
        (
            "value",
            Column::with_validity(Values::Any(&values), &[7], 0),
        ),
    ];
    let items = Column::new(Values::Struct {
        fields: &fields,
        len: 3,
    });
    let lists = Column::with_validity(
        Values::List {
            offsets: &[0, 2, 2, 4],
            child: (&items).into(),
        },
        &[5],
        0,
    );
    let native = Leaf::input(lists, 3);
    let repeated = Leaf::input(
        Column::new(Values::Dict {
            keys: &[2, 0, 0],
            values: (&lists).into(),
        }),
        3,
    );
    inspect::record_columns();
    let trace = View::capture(&Data::one("".into(), native), &host);
    let selected = freeze(&repeated);
    let events = inspect::columns();
    assert_eq!(host.projections.get(), 0);
    assert!(
        events.contains(&Trace("trace frozen cells", 4)),
        "{events:?}"
    );
    assert!(
        events.contains(&Trace("trace frozen cells", 6)),
        "{events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(
            e,
            Domain(
                "native list materialized" | "native object materialized" | "record item objects",
                _
            )
        )),
        "{events:?}"
    );
    let Some(Source::Columns(data)) = trace.0.as_deref() else {
        panic!("base")
    };
    let Leaf::Records(records) = &data.fields[0].1 else {
        panic!("records")
    };
    assert_eq!(records.offsets(), [0, 2, 2, 4]);
    assert_eq!(records.validity(), [5]);
    let Values::I64(buffer) = records.fields()[0].1.materialize_column().values else {
        panic!("lost scalar field");
    };
    assert!(std::ptr::eq(buffer, numbers.as_slice()));
    assert!(matches!(&selected, Leaf::Records(_)));

    let with_null = Leaf::input(
        Column::with_validity(
            Values::Dict {
                keys: &[0, -1, 1, 0],
                values: (&lists).into(),
            },
            &[7],
            0,
        ),
        4,
    );
    let parent = Data::from_fields(
        4,
        vec![
            (
                "customer.keep".into(),
                Leaf::input(Column::new(Values::I64(&[1; 4])), 4),
            ),
            ("customer.items".into(), with_null.clone()),
        ],
    );
    inspect::record_columns();
    let saved = freeze(&with_null);
    let snapshot = View::capture(&parent, &host);
    let events = inspect::columns();
    assert_eq!(saved.records().unwrap().validity(), &[1]);
    assert_eq!(saved.presence(4), Some(vec![7]));
    assert!(
        events.contains(&Domain("list record output", 2)),
        "{events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(
            e,
            Domain(
                "native list materialized"
                    | "native object materialized"
                    | "record item objects"
                    | "record row materialized"
                    | "list cell output",
                _
            )
        )),
        "{events:?}"
    );
    shared.dot_insert("v", json!(2).into());
    let first = json!([{"n":3,"value":{"v":1}},{"n":5,"value":null}]);
    let last = json!([{"n":8,"value":{"v":1}},{"n":null}]);
    assert_eq!(trace.at(0).to_value(), first);
    assert_eq!(trace.at(2).to_value(), last);
    assert_eq!(selected.materialize(0).to_value(), last);
    assert_eq!(selected.materialize(1).to_value(), first);
    assert_eq!(selected.materialize(2).to_value(), first);
    assert_eq!(saved.materialize(0).to_value(), first);
    assert_eq!(snapshot.at(0).to_value()["customer"]["items"], first);
    for row in 1..4 {
        assert_eq!(saved.present_at(row), row != 3);
        assert_eq!(saved.materialize(row), Variable::Null);
        let value = snapshot.at(row).to_value();
        assert_eq!(
            value["customer"].as_object().unwrap().contains_key("items"),
            row != 3
        );
        assert_eq!(value["customer"]["items"], json!(null));
    }
}

#[test]
fn projection_removes_only_identical_top_level_history_before_freezing() {
    let host = History {
        context: json!({"v":1}).into(),
        ..Default::default()
    };
    let user = host.context.deep_clone();
    let echo = Variable::empty_object();
    echo.dot_insert("$nodes", host.context.clone());
    let ordinary = Variable::empty_object();
    ordinary.dot_insert("$nodes", user.clone());
    let whole = Data::whole(vec![
        echo.clone(),
        ordinary,
        Variable::from_array(vec![echo.clone()]),
    ]);
    let captured = View::capture(&whole, &host);
    assert_eq!(host.projections.get(), 2);
    let field = Leaf::Any(Rc::from([
        host.context.clone(),
        user.clone(),
        Variable::Null,
        host.context.clone(),
    ]));
    let mut named = Data::one("$nodes".into(), Leaf::masked(field, &Rc::from([7])));
    named.order = Some(vec![("$nodes".into(), Rc::from([15]))]);
    let projected = View::capture(&named, &host);
    assert_eq!(host.checks.get(), 4);
    assert_eq!(echo.to_value(), json!({"$nodes":{"v":1}}));
    user.dot_insert("v", json!(8).into());
    host.context.dot_insert("v", json!(9).into());
    assert_eq!(captured.at(0).to_value(), json!({}));
    assert_eq!(captured.at(1).to_value(), json!({"$nodes":{"v":1}}));
    assert_eq!(captured.at(2).to_value(), json!([{"$nodes":{"v":1}}]));
    assert_eq!(projected.at(0).to_value(), json!({}));
    assert_eq!(projected.at(1).to_value(), json!({"$nodes":{"v":1}}));
    assert_eq!(projected.at(2).to_value(), json!({"$nodes":null}));
    assert_eq!(projected.at(3).to_value(), json!({}));
}

#[test]
fn a_structural_root_projects_only_the_injected_top_level_history_before_freezing() {
    for exposed in [false, true] {
        let host = History {
            context: json!({"id":7}).into(),
            ..Default::default()
        };
        let user = host.context.deep_clone();
        let values = Leaf::input(Column::new(Values::I64(&[1, 2, 3])), 3);
        let items = List::leaf(values, Rc::from([0, 2, 3]), Rc::from([3]));
        let loan = exposed.then(|| items.lane_value(&Rc::new(()), 0, None).as_array().unwrap());
        if let Some(array) = &loan {
            array.borrow_mut().reverse();
        }
        let root = Data::from_fields(
            2,
            vec![
                (
                    "$nodes".into(),
                    Leaf::Any(Rc::from([host.context.clone(), user.clone()])),
                ),
                (
                    "child.$nodes".into(),
                    Leaf::Any(vec![host.context.clone(); 2].into()),
                ),
                ("items".into(), items),
            ],
        )
        .history_object();
        let source = Data::one("".into(), root);
        let captured = View::capture(&source, &host);
        assert_eq!(host.projections.get(), 2);
        assert_eq!(host.checks.get(), 2);
        assert_eq!(
            source.materialize_row(0).to_value()["$nodes"],
            json!({"id":7})
        );
        if let Some(array) = loan {
            array.borrow_mut().clear();
        }
        host.context.dot_insert("id", json!(8).into());
        user.dot_insert("id", json!(9).into());
        let expected = if exposed {
            json!([2, 1])
        } else {
            json!([1, 2])
        };
        assert_eq!(
            captured.at(0).to_value(),
            json!({
                "child":{"$nodes":{"id":7}}, "items":expected
            })
        );
        assert_eq!(
            captured.at(1).to_value(),
            json!({
                "$nodes":{"id":7}, "child":{"$nodes":{"id":7}}, "items":[3]
            })
        );
    }
}

#[test]
fn cached_ranked_deletions_restore_wire_order_before_a_single_edge_join() {
    let numbers = Leaf::input(Column::new(Values::I64(&[42])), 1);
    let fields = (0..33)
        .rev()
        .map(|i| (Key::from(format!("k{i:02}")), numbers.clone()))
        .collect();
    let wide = View::capture(&Data::from_fields(1, fields), &History::default());
    let narrow = wide.stored(vec![("k00".into(), Leaf::nulls(1), vec![])]);
    let joined = View::ranked_join(
        [(narrow.clone(), Rc::<[u64]>::from([1]))].into_iter(),
        vec![],
        33,
    );
    // A single store can temporarily grow past the limit before deleting.
    let swapped = joined.stored(vec![
        ("new".into(), numbers.clone(), vec![(33, Rc::from([1]))]),
        ("k01".into(), Leaf::nulls(1), vec![]),
    ]);
    for mut reader in [Reader::default(), Reader::for_calls(true)] {
        inspect::record_columns();
        let root = reader.get(&wide.at(0)).as_object().unwrap();
        assert!(root.borrow().shape().is_none());
        for view in [&narrow, &joined, &swapped] {
            let cached = reader.get(&view.at(0)).as_object().unwrap();
            let cold = Reader::default().get(&view.at(0)).as_object().unwrap();
            let cached = cached.borrow();
            assert_eq!(cached.len(), 32);
            assert_eq!(cached.keys().next().unwrap().as_str(), "k32");
            assert!(cached.shape().is_some());
            assert_eq!(cached.shape_id(), cold.borrow().shape_id());
        }
        let events = inspect::columns();
        assert_eq!(
            events
                .iter()
                .filter(|e| **e == Trace("trace ranked dictionary entries visited", 32))
                .count(),
            2,
            "{events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| **e == Trace("trace ranked dictionary rebuilds", 1))
                .count(),
            2,
            "{events:?}"
        );
        assert!(events.contains(&Trace("trace selected versions reused", 1)));
    }
}

#[test]
fn the_first_wide_ranked_deletion_stops_at_the_actual_spill() {
    // Isolate a cold binding even if another test already shrank a
    // dictionary in the shared reader. Exercise it again after warming.
    let spill = OnceLock::new();
    let mut result = VariableMap::new();
    for i in (0..1024).rev() {
        result.insert_new(Symbol::from(format!("k{i:04}")), Variable::Bool(true));
    }
    for i in 0usize..4 {
        assert!(result.remove_str(&format!("k{i:04}")).is_some());
        inspect::record_columns();
        restore_ranked_shape(&mut result, &spill);
        let events = inspect::columns();
        if i == 0 {
            assert_eq!(
                events,
                vec![Trace("trace ranked dictionary entries visited", 33)]
            );
            assert_eq!(spill.get(), Some(&33));
        } else {
            assert!(events.is_empty(), "{events:?}");
        }
        assert!(result.shape().is_none());
        assert_eq!(result.len(), 1023 - i);
        assert_eq!(result.keys().next().unwrap().as_str(), "k1023");
    }
    // The wide binding must still admit a later conversion to a shape.
    let mut narrow = VariableMap::new();
    for i in (0..33).rev() {
        narrow.insert_new(Symbol::from(format!("k{i:02}")), Variable::Bool(true));
    }
    assert!(narrow.remove_str("k00").is_some());
    inspect::record_columns();
    restore_ranked_shape(&mut narrow, &spill);
    assert!(narrow.shape().is_some());
    assert_eq!(narrow.keys().next().unwrap().as_str(), "k32");
    assert_eq!(
        inspect::columns(),
        vec![
            Trace("trace ranked dictionary entries visited", 32),
            Trace("trace ranked dictionary rebuilds", 1),
        ]
    );
}

#[test]
fn cached_wide_deletions_keep_the_dictionary_without_revisiting_survivors() {
    let mut first = true;
    for (width, removals) in [(1024usize, 8), (34, 1)] {
        let fields = (0..width)
            .rev()
            .map(|i| {
                let value = Variable::Number((i as i64).into());
                (Key::from(format!("k{i:04}")), Leaf::Any(vec![value].into()))
            })
            .collect();
        let base = View::capture(&Data::from_fields(1, fields), &History::default());
        for mut reader in [Reader::default(), Reader::for_calls(true)] {
            let mut current = base.clone();
            reader.get(&current.at(0));
            for i in 0..removals {
                current = current.stored(vec![(
                    Key::from(format!("k{i:04}")),
                    Leaf::nulls(1),
                    vec![],
                )]);
                inspect::record_columns();
                let cached = reader.get(&current.at(0)).as_object().unwrap();
                let events = inspect::columns();
                let cold = Reader::default().get(&current.at(0)).as_object().unwrap();
                let (cached, cold) = (cached.borrow(), cold.borrow());
                assert_eq!(cached.len(), width - i - 1);
                assert!(cached.shape().is_none() && cold.shape().is_none());
                assert!(cached.iter().eq(cold.iter()));
                assert!(events.contains(&Trace("trace ranked slots copied", width - i)));
                assert!(
                    !events
                        .iter()
                        .any(|e| matches!(e, Trace("trace ranked dictionary rebuilds", _))),
                    "{events:?}"
                );
                let visited: Vec<_> = events
                    .iter()
                    .filter_map(|e| match e {
                        Trace("trace ranked dictionary entries visited", n) => Some(*n),
                        _ => None,
                    })
                    .collect();
                // The shared binding may already be warm in this process.
                assert!(
                    visited.is_empty() || (first && visited == [33]),
                    "{events:?}"
                );
                first = false;
            }
        }
    }
}

#[test]
fn selected_masks_preserve_holes_nulls_and_the_actual_predecessor_order() {
    let numbers = Leaf::input(Column::new(Values::I64(&[1, 2, 3, 4])), 4);
    let mut data = Data::from_fields(
        4,
        vec![
            ("x".into(), numbers.clone()),
            ("keep".into(), numbers.clone()),
        ],
    );
    data.order = Some(vec![
        ("x".into(), Rc::from([5])),
        ("keep".into(), Rc::from([15])),
        ("x".into(), Rc::from([10])),
    ]);
    let base = View::capture(&data, &History::default());
    let value = Variable::from(json!({"n":2,"nullable":null}));
    let handle = Leaf::Any(vec![value.clone(); 4].into());
    let left = base.stored(vec![
        ("p".into(), Leaf::nulls(4), vec![(3, Rc::from([1]))]),
        ("r".into(), numbers.clone(), vec![(4, Rc::from([5]))]),
    ]);
    let right = base.stored(vec![("q".into(), handle.clone(), vec![(5, Rc::from([6]))])]);
    let joined = View::ranked_join(
        [
            (left.clone(), Rc::<[u64]>::from([5])),
            (right.clone(), Rc::<[u64]>::from([6])),
        ]
        .into_iter(),
        vec![
            (
                "q".into(),
                handle,
                vec![(5, Rc::from([2])), (6, Rc::from([4]))],
            ),
            ("p".into(), Leaf::nulls(4), vec![(3, Rc::from([1]))]),
            ("r".into(), numbers.clone(), vec![(4, Rc::from([5]))]),
        ],
        6,
    );
    value.dot_insert("n", json!(9).into());
    let selected = joined.pick(Some(&Rc::from([1, 0, 2, 3])));
    assert!(selected.at(0).inherits(&right.at(1)));
    assert!(selected.at(1).inherits(&left.at(0)));
    assert!(!selected.at(0).inherits(&right.at(0)));
    assert!(!selected.at(0).inherits(&left.at(1)));
    for parent in [&left, &right] {
        for row in [2, 3] {
            assert!(!selected.at(row).inherits(&parent.at(row)));
        }
    }
    for row in 0..4 {
        let mut reader = Reader::default();
        reader.get(&base.at(row));
        reader.get(&left.at(row));
        reader.get(&right.at(row));
        let result = reader.get(&joined.at(row));
        let cold = Reader::default().get(&joined.at(row));
        assert_eq!(result.to_string(), cold.to_string());
        match row {
            0 => assert_eq!(result.to_value(), json!({"x":1,"keep":1,"p":null,"r":1})),
            1 => assert_eq!(
                result.to_value(),
                json!({"keep":2,"x":2,"q":{"n":2,"nullable":null}})
            ),
            2 => assert_eq!(
                result.to_value(),
                json!({"x":3,"keep":3,"r":3,"q":{"n":2,"nullable":null}})
            ),
            _ => assert_eq!(result.to_value(), json!({"keep":4,"x":4})),
        }
    }
    // An equal value can move after a deletion and reinsertion.
    let before = base.ranked(vec![(
        "x".into(),
        numbers.clone(),
        vec![(0, Rc::from([1]))],
    )]);
    let restored = base.ranked(vec![("x".into(), numbers, vec![(7, Rc::from([1]))])]);
    assert_eq!(before.at(0).to_value(), restored.at(0).to_value());
    assert!(!restored.at(0).inherits(&before.at(0)));
    assert!(!restored.at(0).comparable());
    let projected = base.committed(Vec::new());
    assert!(!projected.at(0).inherits(&base.at(0)));
    assert!(!projected.at(0).comparable());
}

#[test]
fn shadowed_stores_use_the_direct_parent_without_retaining_the_entire_chain() {
    let field = Leaf::input(Column::new(Values::I64(&[5])), 1);
    let base = View::capture(
        &Data::from_fields(
            1,
            vec![("x".into(), field.clone()), ("tail".into(), field.clone())],
        ),
        &History::default(),
    );
    let store = |prior: &View<'static>, rank| {
        prior.stored(vec![(
            "x".into(),
            field.clone(),
            vec![(rank, Rc::from([1]))],
        )])
    };
    let first = store(&base, 0);
    let deleted = first.stored(vec![("x".into(), Leaf::nulls(1), Vec::new())]);
    let restored = store(&deleted, 2);
    let mut reader = Reader::default();
    reader.get(&base.at(0));
    reader.get(&first.at(0));
    assert_eq!(reader.get(&deleted.at(0)).to_value(), json!({"tail":5}));
    let ordered = reader.get(&restored.at(0));
    let map = ordered.as_object().unwrap();
    let keys = map
        .borrow()
        .keys()
        .map(|k| k.as_str().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(keys, ["tail", "x"]);
    assert!(!restored.at(0).inherits(&first.at(0)));
    assert!(restored.at(0).publishes(
        &deleted.at(0),
        &[("x".into(), "x".into())],
        &[json!(5).into()],
        true,
    ));
    let mut current = restored;
    inspect::record_columns();
    for _ in 0..512 {
        let old = Rc::downgrade(current.0.as_ref().unwrap());
        current = store(&current, 2);
        assert!(old.upgrade().is_none());
    }
    let last = Reader::default().get(&current.at(0));
    assert_eq!(ordered.to_string(), last.to_string());
    let log = inspect::columns();
    assert_eq!(
        log.iter()
            .filter(|e| **e == Trace("trace shadowed rank versions", 1))
            .count(),
        512
    );
    assert!(log.contains(&Trace("trace ranked ancestors", 1)));
}

#[test]
fn shadowed_rank_versions_keep_prior_masks_and_literal_key_order() {
    let column = Leaf::input(Column::new(Values::I64(&[2, 3])), 2);
    let base = Data::from_fields(
        2,
        vec![
            ("x".into(), column.clone()),
            ("keep".into(), column.clone()),
            (DotPath::escape("a.b").as_ref().into(), column.clone()),
            (DotPath::escape("").as_ref().into(), column.clone()),
            ("last".into(), column.clone()),
        ],
    );
    let initial = View::capture(&base, &History::default());
    let prior = initial.ranked(vec![("x".into(), column.clone(), vec![(0, Rc::from([3]))])]);
    inspect::record_columns();
    // Delete x in the first row, reinsert it at the end of the second.
    let later = prior.ranked(vec![("x".into(), column, vec![(5, Rc::from([2]))])]);
    assert!(matches!(
        later.0.as_deref(),
        Some(Source::Ranked(_, _, Ranks::Ordered))
    ));
    assert!(!later.at(1).inherits(&prior.at(1)));
    assert_eq!(
        later.at(0).to_value(),
        json!({"keep":2, "a.b":2, "":2, "last":2})
    );
    let events = inspect::columns();
    assert!(
        events.contains(&Trace("trace shadowed rank versions", 1)),
        "{events:?}"
    );
    assert!(
        events.contains(&Trace("trace ranked ancestors", 1)),
        "{events:?}"
    );
    assert!(
        events.contains(&Trace("trace ranked fields consulted", 6)),
        "{events:?}"
    );
    assert_eq!(prior.at(0).to_value()["x"], 2);
    let keys = |view: &View<'_>| {
        let Variable::Object(map) = Reader::default().get(&view.at(1)) else {
            panic!("record")
        };
        let result = map
            .borrow()
            .keys()
            .map(|k| k.as_str().to_owned())
            .collect::<Vec<_>>();
        result
    };
    assert_eq!(keys(&prior), ["x", "keep", "a.b", "", "last"]);
    assert_eq!(keys(&later), ["keep", "a.b", "", "last", "x"]);
}

#[test]
fn projected_joins_require_the_same_cell_and_every_committed_root() {
    let leaf =
        |cells: &[i64; 4]| Leaf::Any(cells.iter().map(|&n| Variable::Number(n.into())).collect());
    let base = View::default().committed(vec![("n".into(), leaf(&[1, 2, 3, 4]))]);
    let other = View::default().committed(vec![("n".into(), leaf(&[11, 12, 13, 14]))]);
    let join = View::join(
        vec![
            (base.clone(), Some(Rc::from([5]))),
            (other.clone(), Some(Rc::from([6]))),
        ],
        false,
    );
    let projected = join.committed(vec![("n".into(), leaf(&[1, 12, 13, 4]))]);
    let picked = projected.pick(Some(&Rc::from([1, 0, 2, 3])));
    let mut reader = Reader::for_calls(true);
    assert!(reader.selected_input(&picked.at(0), &other.at(1)));
    assert!(reader.selected_input(&picked.at(1), &base.at(0)));
    assert!(!reader.selected_input(&picked.at(0), &other.at(0)));
    assert!(!reader.selected_input(&picked.at(1), &other.at(0)));
    // Both sources, or no source, are distinct from the one live case.
    assert!(!reader.selected_input(&picked.at(2), &other.at(2)));
    assert!(!reader.selected_input(&picked.at(3), &base.at(3)));
    let duplicate = View::join(vec![(base.clone(), None), (base.clone(), None)], false);
    assert!(!reader.selected_input(&duplicate.at(0), &base.at(0)));

    let changed = join.committed(vec![("n".into(), leaf(&[7, 12, 13, 4]))]);
    let null = join.committed(vec![("n".into(), Leaf::nulls(4))]);
    let scaled = join.committed(vec![(
        "n".into(),
        Leaf::Any(vec![Variable::Number("1.00".parse().unwrap()); 4].into()),
    )]);
    for value in [&changed, &null, &scaled] {
        assert!(!reader.selected_input(&value.at(0), &base.at(0)));
        assert_eq!(
            reader.get(&value.at(0)).to_string(),
            Reader::default().get(&value.at(0)).to_string()
        );
    }
    assert_eq!(reader.get(&changed.at(0)).to_value(), json!({"n":7}));
    assert_eq!(reader.get(&base.at(0)).to_value(), json!({"n":1}));
    for row in 0..4 {
        assert_eq!(
            reader.get(&picked.at(row)).to_value(),
            picked.at(row).to_value()
        );
    }
}

#[test]
fn projecting_a_silent_ending_reuses_only_an_intact_record() {
    let host = History::default();
    let input = Data::whole(vec![
        json!({"a":2,"cold":{"nullable":null}}).into(),
        json!({"a":null,"b":3}).into(),
        json!(9).into(),
    ]);
    let source = View::capture(&input, &host);
    let end = source.joined(true);
    let mut reader = Reader::for_calls(true);
    inspect::record_columns();
    for row in 0..3 {
        assert_eq!(reader.get(&end.at(row)).to_value(), end.at(row).to_value());
    }
    let events = inspect::columns();
    assert_eq!(
        events
            .iter()
            .filter(|e| **e == Trace("trace ending records reused", 1))
            .count(),
        1
    );
    assert_eq!(reader.get(&end.at(1)).to_value(), json!({"b":3}));
    assert_eq!(reader.get(&end.at(2)).to_value(), json!({}));
    assert_eq!(
        reader.get(&source.at(1)).to_value(),
        json!({"a":null,"b":3})
    );
}

#[test]
fn silent_ending_proves_the_actual_merge_layout_once_for_each_public_shape() {
    for (width, shaped, reused) in [(32usize, true, 3), (33, false, 0)] {
        // All these long keys collide in the shape's short fingerprint.
        let keys: Vec<_> = (0..width)
            .rev()
            .map(|i| Symbol::from(format!("ending-key-{i:02}")))
            .collect();
        let shape = Shape::of(&keys);
        let records = (0..3)
            .map(|row| {
                Variable::from_object(VariableMap::from_shape(
                    shape.clone(),
                    (0..width).map(|i| Variable::Number(((row + i) as i64).into())),
                ))
            })
            .collect();
        let source = View::new(Source::Columns(Data::whole(records)));
        let end = source.joined(true);
        let mut reader = Reader::for_calls(true);
        inspect::record_columns();
        for row in 0..3 {
            let original = reader.get(&source.at(row)).as_object().unwrap();
            assert_eq!(original.borrow().shape_id(), Some(shape.id()));
            let explicit = Reader::default().get(&end.at(row));
            let projected = reader.get(&end.at(row));
            assert_eq!(
                explicit.as_object().unwrap().borrow().shape().is_some(),
                shaped
            );
            let result = projected.as_object().unwrap();
            assert_eq!(result.borrow().shape().is_some(), shaped);
            assert_eq!(Rc::ptr_eq(&original, &result), shaped);
            assert_eq!(explicit.to_value(), projected.to_value());
        }
        let events = inspect::columns();
        let count = |name| events.iter().filter(|e| **e == Trace(name, 1)).count();
        assert_eq!(count("trace ending layouts bound"), 1, "{events:?}");
        assert_eq!(count("trace ending records reused"), reused, "{events:?}");
    }
}

#[test]
fn silent_ending_rechecks_mutable_values_and_arity_even_on_the_same_shape() {
    let key = Symbol::from("ending-guard");
    let shape = Shape::of([&key]);
    let mut map = VariableMap::from_shape(shape.clone(), [Variable::Bool(true)]);
    assert!(preserves_ending(&map));
    *map.get_mut(&key).unwrap() = Variable::Null;
    assert!(!preserves_ending(&map));
    *map.get_mut(&key).unwrap() =
        zen_expression::DateValue::read_in("2024-06-01", zen_expression::context::Timezone::UTC)
            .unwrap();
    assert!(!preserves_ending(&map));
    *map.get_mut(&key).unwrap() = Variable::Bool(false);
    assert!(preserves_ending(&map));
    for values in [vec![], vec![Variable::Bool(true); 2]] {
        let malformed = VariableMap::from_shape(shape.clone(), values);
        assert!(!preserves_ending(&malformed));
        assert!(!ordinary_commit(&malformed));
    }
    assert!(preserves_ending(&map));
}

#[test]
fn observed_merges_and_commits_read_the_same_visible_prefix() {
    let shape = Shape::of(&[Symbol::from("hole"), Symbol::from("x")]);
    let source = View::new(Source::Columns(Data::whole(vec![Variable::from_object(
        VariableMap::from_shape(shape, []),
    )])));
    let patch = View::new(Source::Columns(Data::whole(vec![json!({"x":2}).into()])));
    let joined = View::join(vec![(source.clone(), None), (patch, None)], false);
    let commit = source
        .joined(false)
        .committed(vec![("x".into(), Leaf::Any(vec![json!(2).into()].into()))]);
    for project in [false, true] {
        let mut reader = Reader::for_calls(project);
        assert_eq!(reader.get(&source.path("x").at(0)), Variable::Null);
        assert_eq!(reader.get(&joined.at(0)).to_value(), json!({"x":2}));
        assert_eq!(reader.get(&commit.at(0)).to_value(), json!({"x":2}));
        let original = reader.get(&source.at(0)).as_object().unwrap();
        assert_eq!(original.borrow().shape().unwrap().len(), 2);
        assert!(original.borrow().is_empty());
    }
}

#[test]
fn commits_replace_the_visible_slot_with_a_live_duplicate_child() {
    let x = Symbol::from("x");
    let duplicate = Shape::of([&x, &x]);
    let short = Variable::from_object(VariableMap::from_shape(
        duplicate.clone(),
        [json!(1).into()],
    ));
    let regular =
        Variable::from_object(VariableMap::from_shape(Shape::of([&x]), [json!(1).into()]));
    let both = Variable::from_object(VariableMap::from_shape(
        duplicate.clone(),
        [json!(1).into(), json!(9).into()],
    ));
    let triple = Shape::of([&x, &x, &x]);
    let source = View::new(Source::Columns(Data::whole(vec![
        short.clone(),
        regular,
        both,
    ])));
    let commit = source.joined(false).committed(vec![
        ("x".into(), Leaf::Any(vec![json!(2).into(); 3].into())),
        ("x".into(), Leaf::Any(vec![json!(3).into(); 3].into())),
    ]);
    for project in [false, true] {
        let mut reader = Reader::for_calls(project);
        for row in 0..3 {
            let result = reader.get(&commit.at(row));
            let fields = result.as_object().unwrap();
            assert_eq!(result.dot("x").unwrap().to_value(), json!(3));
            if row == 2 {
                assert!(fields.borrow().keys().eq([&x, &x]));
                assert_eq!(result.to_value(), json!({"x":9}));
            } else {
                assert!(fields.borrow().keys().eq([&x]));
                assert_eq!(result.to_value(), json!({"x":3}));
            }
        }
    }
    assert_eq!(triple.parent().unwrap().id(), duplicate.id());
    assert_eq!(
        short.as_object().unwrap().borrow().shape_id(),
        Some(duplicate.id())
    );
    assert_eq!(short.dot("x").unwrap().to_value(), json!(1));
}

#[test]
fn duplicate_shape_rejects_ending_reuse_but_its_parent_stays_eligible() {
    let key = Symbol::from("ending-duplicate");
    let map = VariableMap::from_shape(Shape::of([&key]), [Variable::Bool(true)]);
    let input = View::new(Source::Columns(Data::whole(vec![Variable::from_object(
        map,
    )])));
    let commit = input.joined(false).committed(vec![(
        key.as_str().into(),
        Leaf::Any(vec![Variable::Bool(true)].into()),
    )]);
    let selected = || Reader::for_calls(true).selected_input(&commit.at(0), &input.at(0));
    assert!(selected());
    {
        let duplicate = VariableMap::from_shape(
            Shape::of([&key, &key]),
            [Variable::Bool(true), Variable::Bool(false)],
        );
        assert!(!preserves_ending(&duplicate));
        assert!(selected());
        let result = Reader::for_calls(true).get(&commit.at(0));
        let expected = Reader::default().get(&commit.at(0));
        for value in [result, expected] {
            let fields = value.as_object().unwrap();
            assert!(fields.borrow().keys().eq([&key]));
            assert_eq!(value.dot(key.as_str()), Some(Variable::Bool(true)));
        }
        // A ranked field is a slot replacement. Its cold reader writes
        // only the final value into a fresh record with one key.
        let flag = |value| Leaf::Any(vec![Variable::Bool(value)].into());
        let before = View::capture(
            &Data::one(key.as_str().into(), flag(false)),
            &History::default(),
        );
        let after = before.stored(vec![(
            key.as_str().into(),
            flag(true),
            vec![(0, Rc::from([1]))],
        )]);
        let mut reader = Reader::for_calls(true);
        reader.get(&before.at(0));
        let updated = reader.get(&after.at(0));
        assert_eq!(updated.as_object().unwrap().borrow().len(), 1);
        assert_eq!(updated.dot(key.as_str()), Some(Variable::Bool(true)));
        assert_eq!(updated, Reader::default().get(&after.at(0)));
    }
    assert!(selected());
}

#[test]
fn only_a_valid_same_root_list_can_skip_a_superseded_overlay() {
    let host = History::default();
    let parent = View::capture(
        &Data::whole(vec![
            json!({"a":1,"items":[0],"b":2}).into(),
            json!({"a":1,"items":[0],"b":2}).into(),
        ]),
        &host,
    );
    let items = View::capture(&Data::whole(vec![json!(3).into()]), &host);
    let list = View::new(Source::Collected(
        items,
        Rc::new(Offsets::new(Rc::from([0, 1, 1]))),
        Rc::from([1]),
    ));
    let overlay = |name: &str| {
        let value = View::new(Source::Prefix(list.clone(), name.into()));
        View::new(Source::Overlay(parent.clone(), value))
    };
    let writes = vec![(
        "items".into(),
        Leaf::Any(vec![json!([8]).into(), json!([9]).into()].into()),
    )];
    let same = overlay("items").committed(writes.clone());
    let added = overlay("fresh").committed(writes.clone());
    let dotted = overlay("outer.items").committed(writes);
    let mut reader = Reader::for_calls(true);
    inspect::record_columns();
    for view in [&same, &added, &dotted] {
        for row in 0..2 {
            let compact = reader.get(&view.at(row));
            let full = Reader::default().get(&view.at(row));
            assert_eq!(compact.to_string(), full.to_string());
            let keys = |value: &Variable| {
                let fields = value.as_object().unwrap();
                let fields = fields.borrow();
                fields
                    .iter()
                    .map(|(key, _)| key.as_str().to_owned())
                    .collect::<Vec<_>>()
            };
            assert_eq!(keys(&compact), keys(&full));
        }
    }
    let events = inspect::columns();
    assert_eq!(
        events
            .iter()
            .filter(|e| **e == Trace("trace superseded list overlays", 1))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| **e == Trace("trace fresh observation roots", 1))
            .count(),
        1
    );
    assert_eq!(reader.get(&added.at(0)).to_value()["fresh"], json!([3]));
    assert_eq!(reader.get(&parent.at(0)).to_value()["items"], json!([0]));

    // Both the overlay and its projected replacement must produce just
    // one fresh field, even with a duplicate-key transition alive.
    let key = Symbol::from("fresh");
    let base = reader.get(&parent.at(0)).as_object().unwrap();
    let mut names: Vec<_> = base.borrow().keys().cloned().collect();
    names.extend([key.clone(), key]);
    let duplicate = Shape::of(&names);
    let repeated = overlay("fresh").committed(vec![(
        "fresh".into(),
        Leaf::Any(vec![json!([8]).into(), json!([9]).into()].into()),
    )]);
    let projected = Reader::for_calls(true).get(&repeated.at(0));
    let explicit = Reader::default().get(&repeated.at(0));
    for value in [projected, explicit] {
        let map = value.as_object().unwrap();
        assert_eq!(
            map.borrow().shape_id(),
            Some(duplicate.parent().unwrap().id())
        );
        assert_eq!(value.dot("fresh").unwrap().to_value(), json!([8]));
        assert_eq!(value.to_value()["fresh"], json!([8]));
    }
}

#[test]
fn a_mapped_column_collision_reads_only_the_input_and_committed_snapshot() {
    let host = History::default();
    let prior = Data::one(
        "items".into(),
        Leaf::Any(vec![json!([0]).into(), json!([1]).into()].into()),
    );
    let shared = Variable::from(json!({"n":3}));
    let result = Data::whole(vec![
        Variable::from_array(vec![shared.clone(), shared.clone()]),
        json!([]).into(),
    ]);
    let before = View::capture(&prior, &host);
    let raw = View::capture(&result, &host);
    let mut after = raw.clone().publish(
        &before,
        &Publish {
            mode: Write::Patch,
            path: Some("items".into()),
        },
    );
    after.patch(prior, &result.prefix("items"), None, &[]);
    shared.dot_insert("n", json!(7).into());

    for (project, rows, skipped) in [(true, 4, 2), (false, 10, 0)] {
        let mut reader = Reader::for_calls(project);
        inspect::record_columns();
        let first = reader.get(&after.at(0));
        let empty = reader.get(&after.at(1));
        let log = inspect::columns();
        let count = |name| log.iter().filter(|e| **e == Trace(name, 1)).count();
        assert_eq!(count("trace materialized row"), rows, "{log:?}");
        assert_eq!(count("trace superseded list overlays"), skipped);
        assert_eq!(first.to_value(), json!({"items":[{"n":3},{"n":3}]}));
        assert_eq!(empty.to_value(), json!({"items":[]}));
        let items = first.dot("items").unwrap().as_array().unwrap();
        let items = items.borrow();
        assert!(Rc::ptr_eq(
            &items[0].as_object().unwrap(),
            &items[1].as_object().unwrap()
        ));
        assert_eq!(reader.get(&before.at(0)).to_value(), json!({"items":[0]}));
        assert_eq!(reader.get(&raw.at(0)).to_value(), json!([{"n":3},{"n":3}]));
    }
}

#[test]
fn a_column_overlay_proves_a_live_array_at_the_selected_row_only() {
    let prior = Variable::empty_object();
    for key in ["a", "items", "b"] {
        prior.escaped_insert(key, json!([0]).into());
    }
    let parent = View::new(Source::Columns(Data::whole(vec![prior; 4])));
    let writes = vec![("items".into(), Leaf::Any(vec![json!([9]).into(); 4].into()))];
    let overlay = |data, key: &str| {
        let raw = View::new(Source::Columns(data));
        let patch = View::new(Source::Prefix(raw, key.into()));
        View::new(Source::Overlay(parent.clone(), patch))
    };
    let raw = Data::whole(vec![
        json!([3]).into(),
        Variable::Null,
        json!({"x":1}).into(),
        json!(2).into(),
    ]);
    let same = overlay(raw.clone(), "items").committed(writes.clone());
    let other = overlay(raw.clone(), "other").committed(writes.clone());
    for (view, same_root) in [(&same, true), (&other, false)] {
        for row in 0..4 {
            let expected = Reader::default().get(&view.at(row));
            inspect::record_columns();
            let actual = Reader::for_calls(true).get(&view.at(row));
            let log = inspect::columns();
            assert_eq!(
                log.contains(&Trace("trace superseded list overlays", 1)),
                same_root && row == 0
            );
            assert_eq!(actual.to_string(), expected.to_string());
        }
    }
    // Null deletes before the commit restores the field at its new rank.
    let restored = Reader::for_calls(true)
        .get(&same.at(1))
        .as_object()
        .unwrap();
    assert_eq!(restored.borrow().keys().last().unwrap().as_str(), "items");

    let array = raw.root().unwrap().clone();
    let mut missing = raw.clone();
    missing.nulls = Some(Rc::from([1]));
    let mut ranked = raw.clone();
    ranked.order = Some(vec![("".into(), Rc::from([15]))]);
    // No metadata probe may open a hidden array, even to read its length.
    let hidden = array.materialize(0).as_array().unwrap();
    let held = hidden.borrow_mut();
    for data in [
        missing,
        ranked,
        Data::one("member".into(), array.clone()),
        Data::one("".into(), Leaf::masked(array.clone(), &Rc::from([14]))),
        Data::from_fields(4, vec![("".into(), array.clone()), ("x".into(), array)]),
        Data::from_fields(4, vec![("".into(), Leaf::Any(Rc::from([])))]),
    ] {
        assert!(Reader::replaced_list(&overlay(data, "items"), &writes, 0).is_none());
    }
    for key in ["$nodes", "x.items", "\\items"] {
        let same_key = [(key.into(), writes[0].1.clone())];
        assert!(Reader::replaced_list(&overlay(raw.clone(), key), &same_key, 0).is_none());
    }
    drop(held);
    let list = List::leaf(
        Leaf::input(Column::new(Values::I64(&[1])), 1),
        Rc::from([0, 1]),
        Rc::from([1]),
    );
    let live_list = overlay(Data::one("".into(), list.clone()), "items");
    assert!(Reader::replaced_list(&live_list, &writes, 0).is_some());
    let _loan = list.lane_value(&Rc::new(()), 0, None);
    assert!(Reader::replaced_list(&live_list, &writes, 0).is_none());
    let live = overlay(raw, "items");
    let absent = [(
        "items".into(),
        Leaf::masked(writes[0].1.clone(), &Rc::from([14])),
    )];
    assert!(Reader::replaced_list(&live, &absent, 0).is_none());
    assert!(Reader::replaced_list(&live, &writes, 4).is_none());
}

#[test]
fn a_packed_column_skips_item_construction_only_with_an_ordinary_parent() {
    let shape = Shape::of(&[Symbol::from("a"), Symbol::from("items")]);
    let parent = View::new(Source::Columns(Data::whole(vec![
        json!({"a":1,"items":[0]}).into(),
        json!({"a":1,"items":[0]}).into(),
        Variable::from_object(VariableMap::from_shape(shape, [json!(1).into()])),
    ])));
    let records = Records::new(
        3,
        vec![0, 1, 1, 2],
        vec![5],
        vec![(
            Symbol::from("x"),
            Leaf::input(Column::new(Values::I64(&[2, 3])), 2),
            Rc::from([3]),
        )],
        None,
    );
    let raw = Data::one("".into(), Leaf::Records(Rc::new(records)));
    let value = View::capture(&raw, &History::default());
    let patch = View::new(Source::Prefix(value, "items".into()));
    let after = View::new(Source::Overlay(parent, patch)).committed(vec![(
        "items".into(),
        Leaf::Any(vec![json!([9]).into(); 3].into()),
    )]);
    for row in 0..3 {
        let expected = Reader::default().get(&after.at(row));
        inspect::record_columns();
        let actual = Reader::for_calls(true).get(&after.at(row));
        let log = inspect::columns();
        assert_eq!(actual.to_string(), expected.to_string());
        assert_eq!(
            log.contains(&Trace("trace superseded list overlays", 1)),
            row == 0
        );
        assert_eq!(log.contains(&Domain("record item objects", 1)), row == 2);
    }
}

#[test]
fn routed_record_checks_count_the_reached_item_masks_and_stop_at_the_first_difference() {
    let make = |value| {
        let column = Leaf::Any(Rc::from([
            json!(1).into(),
            json!(value).into(),
            json!(3).into(),
        ]));
        Records::new(
            1,
            vec![0, 3],
            vec![1],
            vec![("n".into(), column, Rc::from([7]))],
            None,
        )
    };
    let baseline = make(2);
    for (value, equal, visited) in [(2, true, 3), (9, false, 2)] {
        let incoming = make(value);
        inspect::record_columns();
        assert_eq!(same_records(&baseline, 0, &incoming, 0), equal);
        let work = inspect::columns();
        assert!(work.contains(&Domain("trace routed records compared", 1)));
        assert!(work.contains(&Domain("trace routed record items inspected", 3)));
        assert!(work.contains(&Domain("trace routed record cells inspected", visited)));
        assert!(!work
            .iter()
            .any(|e| matches!(e, Domain("record item objects", _))));
    }
}
