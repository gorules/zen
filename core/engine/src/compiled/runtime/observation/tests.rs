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
    let saved = freeze(&with_null);
    shared.dot_insert("v", json!(2).into());
    let first = json!([{"n":3,"value":{"v":1}},{"n":5,"value":null}]);
    let last = json!([{"n":8,"value":{"v":1}},{"n":null}]);
    assert_eq!(trace.at(0).to_value(), first);
    assert_eq!(trace.at(2).to_value(), last);
    assert_eq!(selected.materialize(0).to_value(), last);
    assert_eq!(selected.materialize(1).to_value(), first);
    assert_eq!(selected.materialize(2).to_value(), first);
    assert_eq!(saved.materialize(0).to_value(), first);
    for row in 1..4 {
        assert_eq!(saved.present_at(row), row != 3);
        assert_eq!(saved.materialize(row), Variable::Null);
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
