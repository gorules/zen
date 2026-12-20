use super::*;
use crate::compiled::leaf::{List, Records};
use crate::compiled::runtime::inspect::ColumnEvent::{Domain, Trace};
use serde_json::json;
use std::cell::Cell;
use zen_expression::lane::{Column, Values};
use zen_types::symbol::Symbol;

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
        Results::at(&raw, 0).iter().next().unwrap().to_value(),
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
