use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::rc::Rc;
use zen_types::variable::{DynamicVariable, Variable};
use zen_types::view::rows::{ByRow, BySlot, Observe};
use zen_types::view::{
    Buffer, Column, Columns, Kinds, Native, Output, Scan, Series, Slot, Slots, Storage, TimeUnit,
    ValueRef, View, Zone,
};

#[test]
fn validity_and_offsets_survive_selection() {
    let data = Column::Utf8(&[0, 2, 3, 4], "éab");
    let nullable = Column::Nullable(&data, &[true, false, true]);
    let present = Column::Present(&nullable, &[true, true, false]);
    let v = View::from(present).select(&[2, 1, 0, 0, 9]);
    assert!(matches!(v.at(0), ValueRef::Missing));
    assert!(matches!(v.at(1), ValueRef::Null));
    assert_eq!(v.at(2).text(), Some("é"));
    assert_eq!(v.at(3).text(), Some("é"));
    assert!(matches!(v.at(4), ValueRef::Missing));
    let list = Column::List(&[0, 2, 2, 3], &present);
    assert_eq!(list.at(0).materialize().to_value(), json!(["é", null]));
    assert_eq!(list.at(1).list_len(), Some(0));
    assert!(matches!(list.at(2).element(0), ValueRef::Missing));
    assert!(matches!(
        Column::List(&[3, 1], &data).at(0),
        ValueRef::Missing
    ));
}

#[test]
fn publishing_a_parent_invalidates_its_descendants() {
    let mut slots = Slots::new();
    let obj = slots.intern("a");
    let field = slots.intern("a.b");
    let first = [json!({"b":1,"c":2})];
    let next = [json!({"b":3})];
    let mut data = Storage::new(&slots, 1);
    data.bind(obj, Column::Json(&first));
    data.bind(field, Column::I64(&[9]));
    assert_eq!(
        data.at(obj, 0).materialize().to_value(),
        json!({"b":9,"c":2})
    );
    data.bind(obj, Column::Json(&next));
    assert_eq!(data.at(field, 0).number(), Some(3.into()));
    assert_eq!(first[0]["b"], 1);
}

#[test]
fn exceptions_are_logical_cells_and_reset_on_reuse() {
    let mut out = Output::new();
    out.collect_numeric(5, |i| match i {
        0 => ValueRef::Missing,
        1 => ValueRef::Null,
        3 => ValueRef::Text("other"),
        _ => ValueRef::Number(i.into()),
    });
    assert!(matches!(out.base(), Column::I64(_)));
    let selected = View::from(&out).select(&[3, 1, 3, 4, 0]);
    assert_eq!(selected.at(0).text(), Some("other"));
    assert!(matches!(selected.at(1), ValueRef::Null));
    assert_eq!(selected.at(2).text(), Some("other"));
    assert_eq!(selected.at(3).number(), Some(4.into()));
    assert!(matches!(selected.at(4), ValueRef::Missing));
    out.replace(3, ValueRef::Missing);
    assert!(matches!(out.at(3), ValueRef::Missing));
    out.collect_numeric(4, |i| match i {
        0 => ValueRef::Null,
        1 => ValueRef::Number(i.into()),
        _ => ValueRef::Number(Decimal::new(25, 1)),
    });
    assert!(matches!(out.base(), Column::Decimal(_)));
    let cells = (0..4).map(|i| out.at(i).materialize().to_value());
    assert_eq!(cells.collect::<Value>(), json!([null, 1, 2.5, 2.5]));
    out.collect_integers(2, |i| Ok(i as i64));
    assert!(matches!(out.column(), Column::I64([0, 1])));
    assert!(matches!(out.at(3), ValueRef::Missing));
}

#[test]
fn computed_views_borrow_fields_lists_and_repeated_logical_positions() {
    let mut slots = Slots::new();
    let a = slots.intern("a");
    let root = slots.scope();
    let next = slots.field(root, "a");
    let list = slots.field(root, "items");
    slots.collection(list, ["x"]);
    let mut data = Storage::new(&slots, 3);
    let input = [json!({"a":1}), json!({"a":2}), json!({"a":3})];
    data.bind(Slot::ROOT, Column::Json(&input));
    data.forward(root, Slot::ROOT);
    data.write(next, &[2, 1, 2], |_, r| ValueRef::Number((10 + r).into()));
    let mut values = data.buffer();
    values.integers().extend([7, 9, 11]);
    data.commit(next, &[2, 0, 2], values);
    assert_eq!(data.at(a, 2).number(), Some(3.into()));
    data.group(list, &[0, 1, 2], &[2, 0, 2], |child, order, fields| {
        assert_eq!(child.layout().len(), 2);
        child.write(fields[0], &[0, 1, 2], |_, i| {
            ValueRef::Number(order[i].into())
        });
    });
    let view = data.view(root).select(&[2, 1, 2, 0]);
    let row = view.at(0);
    assert!(matches!(row, ValueRef::Computed(..)));
    assert_eq!(row.field("a").number(), Some(11.into()));
    let items = row.field("items");
    assert_eq!(items.list_len(), Some(2));
    assert_eq!(view.at(1).field("items").list_len(), Some(0));
    assert_eq!(items.element(1).field("x").number(), Some(2.into()));
    assert_eq!(
        row.materialize().to_value(),
        json!({"a":11,"items":[{"x":0},{"x":2}]})
    );
    let keys: Vec<_> = (row.fields().iter().map(|(k, _)| k.to_string())).collect();
    assert_eq!(keys, ["a", "items"]);
    data.clear(1);
    assert!(matches!(data.observe(root, 0), ValueRef::Missing));
    data.bind(a, Column::I64(&[21]));
    data.forward(root, Slot::ROOT);
    assert_eq!(data.view(root).at(0).field("a").number(), Some(21.into()));
}

#[test]
fn borrowed_and_owned_reads_agree_on_masked_and_absent_rows() {
    let mut slots = Slots::new();
    let source = slots.intern("a");
    let root = slots.scope();
    let whole = slots.field(root, "x");
    let nested = slots.field(whole, "a");
    let list = slots.field(root, "list");
    let extra = slots.field(list, "extra");
    let item = slots.scope();
    let input = [json!({"b":1}), json!({"b":2})];
    let next = [json!({"a":7})];
    let mut data = Storage::new(&slots, 2);
    data.bind(source, Column::Json(&input));
    data.forward(nested, source);
    data.write(whole, &[1], |_, _| (&next[0]).into());
    let mut items = Storage::new(&slots, 1);
    items.bind(item, Column::I64(&[5]));
    data.publish_list(list, vec![0, 1, 1], &mut items, item);
    data.list_exceptions(list, vec![(1, ValueRef::Null)]);
    data.bind(extra, Column::I64(&[3, 4]));
    assert_eq!(data.observe(nested, 0).field("b").number(), Some(1.into()));
    assert_eq!(data.observe(nested, 1).number(), Some(7.into()));
    assert!(matches!(data.at(list, 1), ValueRef::Null));
    assert!(matches!(data.observe(list, 1), ValueRef::Null));
}

#[test]
fn a_masked_parent_stops_inherited_reads_of_the_forwarded_version() {
    let mut slots = Slots::new();
    let source = slots.intern("s");
    let source_leaf = slots.intern("s.c");
    let whole = slots.intern("a");
    let nested = slots.intern("a.b");
    let leaf = slots.intern("a.b.c");
    let next = [json!({"b":{"c":7}})];
    let mut data = Storage::new(&slots, 2);
    data.bind(source_leaf, Column::I64(&[1, 2]));
    data.forward(nested, source);
    data.write(whole, &[1], |_, _| (&next[0]).into());
    assert_eq!(data.at(leaf, 0).number(), Some(1.into()));
    assert_eq!(data.at(leaf, 1).number(), Some(7.into()));
    assert_eq!(data.observe(leaf, 0).number(), Some(1.into()));
    assert_eq!(data.observe(leaf, 1).number(), Some(7.into()));
}

#[test]
fn merged_results_keep_order_and_never_share_the_stored_version() {
    let mut slots = Slots::new();
    let names = ["r.b", "r.a", "r.$nodes", "r.n.deep", "r.n.$nodes"];
    let [b, a, nodes, deep, hidden] = names.map(|name| slots.intern(name));
    let record = slots.intern("r");
    let next = slots.intern("next");
    let extra = slots.intern("next.a");
    let mut data = Storage::new(&slots, 2);
    let nulls = [json!(null), json!([1, null])];
    data.bind(b, Column::I64(&[1, 2]));
    data.bind(a, Column::Json(&nulls));
    data.bind(nodes, Column::I64(&[7, 7]));
    data.bind(deep, Column::I64(&[3, 4]));
    data.bind(hidden, Column::I64(&[8, 8]));
    let text = |v: Variable| v.to_string();
    let omit = Some(&["$nodes"][..]);
    assert_eq!(
        text(data.merged(record, 0, omit)),
        r#"{"b":1,"n":{"deep":3}}"#
    );
    assert_eq!(
        text(data.merged(record, 1, omit)),
        r#"{"b":2,"a":[1,null],"n":{"deep":4}}"#
    );
    let kept = data.at(record, 0).materialize();
    data.merged(record, 0, None)
        .dot_insert("b", Variable::Null)
        .unwrap();
    assert_eq!(kept.dot("b"), Some(Variable::Number(1.into())));
    assert_eq!(kept.dot("a"), Some(Variable::Null));
    data.forward(next, record);
    data.bind(extra, Column::Bool(&[true, false]));
    assert_eq!(
        text(data.merged(next, 0, omit)),
        r#"{"b":1,"a":true,"n":{"deep":3}}"#
    );
    assert_eq!(kept.dot("a"), Some(Variable::Null));
    data.at(next, 1).materialize();
    data.merged(next, 1, None).dot_remove("b");
    assert_eq!(data.at(next, 1).field("b").number(), Some(2.into()));
}

#[test]
fn forwarded_lists_drop_reserved_keys_only_from_the_result() {
    let mut slots = Slots::new();
    let list = slots.intern("list");
    let out = slots.intern("out.items");
    let result = slots.intern("out");
    let rows = [json!([{"$nodes":1,"x":2}, null]), json!([])];
    let mut data = Storage::new(&slots, 2);
    data.bind(list, Column::Json(&rows));
    data.forward(out, list);
    assert_eq!(
        data.merged(result, 0, Some(&["$nodes"])).to_value(),
        json!({"items":[{"x":2}, null]})
    );
    assert_eq!(
        data.merged(result, 0, None).to_value(),
        json!({"items":[{"$nodes":1,"x":2}, null]})
    );
    assert_eq!(data.merged(result, 1, None).to_value(), json!({"items":[]}));
}

#[test]
fn a_column_answers_for_its_rows_what_each_row_answers() {
    let mut slots = Slots::new();
    let x = slots.intern("x");
    let [first, last, empty] = [(); 3].map(|_| slots.scope());
    let [a, b] = [first, last].map(|s| slots.field(s, "a"));
    let (list, item) = (slots.field(last, "list"), slots.scope());
    let input = Columns::new(3).with("x", Column::I64(&[1, 2, 3]));
    let cells = [json!({"n":1}), json!(null), json!([1])];
    let mut data = Storage::new(&slots, 3);
    data.bind_view(Slot::ROOT, (&input).into());
    data.forward(first, Slot::ROOT);
    data.bind(a, Column::Json(&cells));
    data.forward(last, first);
    data.write(b, &[1], |_, _| ValueRef::Bool(true));
    let mut items = Storage::new(&slots, 1);
    items.bind(item, Column::I64(&[5]));
    data.publish_list(list, vec![0, 1, 1, 1], &mut items, item);
    data.list_exceptions(list, vec![(2, ValueRef::Missing)]);
    for s in [Slot::ROOT, x, first, a, last, b, list, empty] {
        let reader = data.reader(s);
        for rows in [&[0, 1, 2][..], &[0, 1], &[2, 1], &[2]] {
            let each: Kinds = rows.iter().map(|&r| reader.observe(r).kind()).collect();
            assert_eq!(reader.kinds(rows), each, "{s:?} {rows:?}");
        }
    }
    assert_eq!(*data.flat(first, &[0, 1, 2], None), [0, 2]);
    assert_eq!(*data.flat(last, &[0, 1, 2], None), [0, 2]);
    assert_eq!(*data.flat(last, &[0, 1, 2], Some(first)), [2]);
    assert!(data.flat(first, &[0], Some(last)).is_empty());
    data.write(a, &[1], |_, _| ValueRef::Missing);
    let every = data.reader(first).kinds(&[0, 1, 2]);
    assert!(every == Kinds::RECORD && data.record_scope(first));
}

#[test]
fn whole_results_overlay_like_v1() {
    let cells = [
        json!(null),
        json!(1),
        json!([1, null]),
        json!({}),
        json!({"a": null, "b": {"c": null, "d": 1}}),
        json!({"a": {"c": null}, "b": {"c": 2}}),
        json!({"a": 1, "b": null}),
        json!({"b": [null], "c": {"d": null}}),
    ];
    let v1 = |base: &Variable, next: &Variable| base.clone().merge_clone(next).to_value();
    for base in &cells {
        for next in &cells.clone() {
            let expected = v1(&base.into(), &next.into());
            let result = ValueRef::from(base).overlay(next.into(), &|| None);
            assert_eq!(result.materialize().to_value(), expected, "{base} {next}");
        }
        let expected = v1(&Variable::empty_object(), &base.into());
        let result = ValueRef::EmptyRecord.overlay(base.into(), &|| None);
        assert_eq!(result.materialize().to_value(), expected, "{base}");
        let alone = ValueRef::from(base).overlay(ValueRef::Missing, &|| None);
        assert_eq!(alone.materialize().to_value(), *base);
    }
    let list = |digits| Variable::from_array(vec![Variable::Number(Decimal::new(digits, 2))]);
    let (short, long) = (Variable::from(json!([2.5])), list(250));
    for (base, next) in [(&short, &long), (&long, &short)] {
        let expected = base.clone().merge_clone(next).to_string();
        let (base, next) = (ValueRef::from(base.clone()), next.clone().into());
        let result = base.overlay(next, &|| None);
        assert_eq!(result.materialize().to_string(), expected);
    }
}

struct Day(&'static str);
impl std::fmt::Display for Day {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl DynamicVariable for Day {
    fn type_name(&self) -> &'static str {
        "date"
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn to_value(&self) -> Value {
        self.0.into()
    }
}

#[test]
fn an_untouched_record_changes_nothing_at_any_depth() {
    let dated = |text: &'static str| {
        let record = Variable::from(json!({"gone": null}));
        record.dot_insert("day", Variable::Dynamic(Rc::new(Day(text))));
        ValueRef::from(record)
    };
    for (base, next, expected) in [
        (json!({"a": null}), json!({"a": null}), json!({"a": null})),
        (
            json!({"a": null, "b": 1}),
            json!({"a": null}),
            json!({"b": 1}),
        ),
        (
            json!({"a": null}),
            json!({"a": null, "b": 1}),
            json!({"b": 1}),
        ),
        (
            json!({"r": {"a": null, "s": {"b": null}}, "n": 1}),
            json!({"n": 2, "r": {"s": {"b": null}, "a": null}}),
            json!({"r": {"a": null, "s": {"b": null}}, "n": 2}),
        ),
        (
            json!({"r": {"a": null, "s": {"b": null}}}),
            json!({"r": {"a": null, "s": {"b": null}, "c": 1}}),
            json!({"r": {"s": {"b": null}, "c": 1}}),
        ),
        (
            json!({"a": null, "l": [{"b": null}]}),
            json!({"a": null, "l": [{"b": null}]}),
            json!({"a": null, "l": [{"b": null}]}),
        ),
    ] {
        let built = [&base, &next].map(Variable::from);
        for a in [ValueRef::from(&base), built[0].shallow_clone().into()] {
            for b in [ValueRef::from(&next), built[1].shallow_clone().into()] {
                let result = a.overlay(b, &|| Some(a.clone())).materialize();
                assert_eq!(result.to_value(), expected, "{base} {next}");
            }
        }
        assert_eq!(built.map(|v| v.to_value()), [base, next]);
    }
    let kept = |a, b| {
        dated(a)
            .overlay(dated(b), &|| Some(dated(a)))
            .fields()
            .len()
            == 2
    };
    assert!(kept("x", "x") && !kept("x", "y"));
    let scaled = |scale, other: i64| {
        let record = Variable::empty_object();
        record.dot_insert(
            "r.n",
            Variable::Number(Decimal::new(10_i64.pow(scale), scale)),
        );
        record.dot_insert("r.m", Variable::Number(other.into()));
        ValueRef::from(record)
    };
    let merged = scaled(2, 1).overlay(scaled(1, 2), &|| None).materialize();
    assert_eq!(merged.to_string(), r#"{"r":{"n":1.00,"m":2}}"#)
}

#[test]
fn spread_lists_are_lent_or_gathered_alike() {
    let mut slots = Slots::new();
    let [lists, cells] = ["lists", "cells"].map(|name| slots.intern(name));
    let item = slots.scope();
    let items = Column::I64(&[1, 2, 3]);
    let rows = [json!([1, 2]), json!([]), json!([3]), json!({"a": 1})];
    let mut data = Storage::new(&slots, 4);
    data.bind(lists, Column::List(&[0, 2, 2, 3, 3], &items));
    data.bind(cells, Column::Json(&rows));
    for (slot, rows, offsets, absent) in [
        (lists, vec![0, 1, 2, 3], vec![0, 2, 2, 3, 3], vec![]),
        (cells, vec![0, 1, 2, 3], vec![0, 2, 2, 3, 3], vec![3]),
        (lists, vec![0, 2], vec![0, 2, 3], vec![]),
        (cells, vec![0, 2], vec![0, 2, 3], vec![]),
    ] {
        let mut child = Storage::new(&slots, 0);
        let spread = data.spread(slot, &rows, false);
        assert_eq!(spread.offsets, offsets);
        assert_eq!(
            spread.absent.iter().map(|v| v.0).collect::<Vec<_>>(),
            absent
        );
        child.clear(3);
        child.adopt(item, &data, slot, spread);
        let read = [0, 1, 2].map(|i| child.at(item, i).number().unwrap());
        assert_eq!(read, [1.into(), 2.into(), 3.into()]);
        let lent = child.input(item).is_some();
        assert_eq!(lent, slot == lists && offsets.len() == 5);
    }
    assert_eq!(
        Column::parents(&[0, 2, 2, 3], [4, 5, 6].into_iter()),
        [4, 4, 6]
    );
}

#[test]
fn some_items_of_a_computed_list_keep_their_versions() {
    let mut slots = Slots::new();
    let lists = slots.intern("lists");
    let (item, inner) = (slots.scope(), slots.scope());
    let [a, b, prior] = ["a", "b", "prior"].map(|name| slots.field(item, name));
    let c = slots.field(a, "c");
    let mut below = Storage::new(&slots, 3);
    below.bind(inner, Column::I64(&[7, 8, 9]));
    let mut items = Storage::new(&slots, 4);
    let records: Vec<_> = (0..4).map(|i| json!({"a": {"c": i, "d": i}})).collect();
    items.bind(item, Column::Json(&records));
    items.write(c, &[0, 1, 2, 3], |_, i| ValueRef::Number((10 * i).into()));
    let whole = json!({"c": "whole"});
    items.write(a, &[2], |_, _| (&whole).into());
    items.publish_list(b, vec![0, 2, 2, 3, 3], &mut below, inner);
    items.list_exceptions(b, vec![(1, ValueRef::Null), (3, ValueRef::Bool(true))]);
    items.forward(prior, b);
    let mut data = Storage::new(&slots, 3);
    data.publish_list(lists, vec![0, 2, 2, 4], &mut items, item);
    let expected = |data: &Storage, r| data.at(lists, r).materialize().to_value();
    for rows in [
        vec![0, 2],
        vec![2, 0],
        vec![2],
        vec![0, 1],
        vec![2, 2],
        vec![1],
    ] {
        let spread = data.spread(lists, &rows, false);
        let offsets = spread.offsets.clone();
        let mut child = Storage::new(&slots, offsets[rows.len()]);
        child.adopt(item, &data, lists, spread);
        assert!(child.is_empty() || child.lists(b).is_some());
        for (k, &r) in rows.iter().enumerate() {
            let read = (offsets[k]..offsets[k + 1]).map(|i| child.at(item, i));
            let read = read.map(|v| v.materialize().to_value());
            assert_eq!(json!(read.collect::<Vec<_>>()), expected(&data, r))
        }
    }
}

#[test]
fn native_columns_read_as_the_same_json() {
    let check = |buffer: Buffer, expected: serde_json::Value| {
        let native = Native::from(buffer);
        let column = Column::Native(&native);
        let read = (0..column.len()).map(|i| column.at(i).materialize().to_value());
        assert_eq!(json!(read.collect::<Vec<_>>()), expected, "{column:?}");
    };
    let floats = [
        0.0,
        -0.0,
        0.1,
        -2.5,
        1e-7,
        123456789.125,
        9007199254740993.0,
        1e28,
        1e-28,
        5e-324,
        0.1 + 0.2,
        f64::MAX,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ];
    let same: Vec<_> = floats
        .iter()
        .map(|f| Variable::from(&json!(f)).to_value())
        .collect();
    check(Buffer::Float64(&floats), json!(same));

    let decimals = [0, 1, -12345, i128::MAX, i128::MIN];
    for scale in [-38, -2, 0, 2, 10, 28, 38, 127] {
        let reads = decimals.map(|n| {
            let digits = format!("{:0>1$}", n.unsigned_abs(), scale.max(0) as usize + 1);
            let (whole, rest) = digits.split_at(digits.len() - scale.max(0) as usize);
            let zeros = if n == 0 {
                0
            } else {
                usize::from((-scale).max(0) as u8)
            };
            let sign = if n < 0 { "-" } else { "" };
            let text = format!("{sign}{whole}{}.{rest}", "0".repeat(zeros));
            text.parse().map(Variable::Number).unwrap_or(Variable::Null)
        });
        for (i, expected) in reads.iter().enumerate() {
            let read = Column::Native(&Buffer::Decimal128(&decimals, scale).into())
                .at(i)
                .materialize();
            assert_eq!(&read, expected, "{} at {scale}", decimals[i]);
        }
    }

    let days = [
        0,
        19783,
        -1,
        -719528,
        2932896,
        -719529,
        2932897,
        i32::MIN,
        i32::MAX,
    ];
    check(
        Buffer::Date32(&days),
        json!([
            "1970-01-01",
            "2024-03-01",
            "1969-12-31",
            "0000-01-01",
            "9999-12-31",
            null,
            null,
            null,
            null
        ]),
    );
    let millis = [
        1711846799999,
        1711846800000,
        -1,
        -2524521600000,
        i64::MIN,
        i64::MAX,
    ];
    let stamps = |zone: Option<&str>| {
        let zone = zone.map(|name| name.parse().unwrap());
        Buffer::Timestamp(&millis, TimeUnit::Millisecond, zone)
    };
    check(
        stamps(None),
        json!([
            "2024-03-31T00:59:59.999",
            "2024-03-31T01:00:00",
            "1969-12-31T23:59:59.999",
            "1890-01-01T00:00:00",
            null,
            null
        ]),
    );
    check(
        stamps(Some("UTC")),
        json!([
            "2024-03-31T00:59:59.999Z",
            "2024-03-31T01:00:00Z",
            "1969-12-31T23:59:59.999Z",
            "1890-01-01T00:00:00Z",
            null,
            null
        ]),
    );
    check(
        stamps(Some("Europe/Berlin")),
        json!([
            "2024-03-31T01:59:59.999+01:00",
            "2024-03-31T03:00:00+02:00",
            "1970-01-01T00:59:59.999+01:00",
            "1890-01-01T00:00:00Z",
            null,
            null
        ]),
    );
    check(
        stamps(Some("-05:30")),
        json!([
            "2024-03-30T19:29:59.999-05:30",
            "2024-03-30T19:30:00-05:30",
            "1969-12-31T18:29:59.999-05:30",
            "1889-12-31T18:30:00-05:30",
            null,
            null
        ]),
    );
    assert!("Mars/Base".parse::<Zone>().is_err());
}

#[test]
fn cells_convert_back_to_the_native_value() {
    let floats = [0.1, -2.5, 1e-7, 123456789.125, 1e28, 4.35];
    for (i, f) in floats.iter().enumerate() {
        assert_eq!(
            Column::Native(&Buffer::Float64(&floats).into())
                .at(i)
                .float(),
            Some(*f)
        );
    }
    let days = [0, 19783, -1, -719528, 2932896];
    for (i, day) in days.iter().enumerate() {
        assert_eq!(
            Column::Native(&Buffer::Date32(&days).into()).at(i).date(),
            Some(*day)
        );
    }
    let counts = [0, 1711846799999, 1711846800001, -1, -2524521600000];
    let zones = [None, Some("UTC"), Some("Europe/Berlin"), Some("+05:45")];
    for unit in [
        TimeUnit::Second,
        TimeUnit::Millisecond,
        TimeUnit::Microsecond,
        TimeUnit::Nanosecond,
    ] {
        for zone in zones.map(|name| name.map(|name| name.parse().unwrap())) {
            let counts = counts.map(|n| {
                if unit == TimeUnit::Second {
                    n / 1000
                } else {
                    n
                }
            });
            for (i, count) in counts.iter().enumerate() {
                let native = Buffer::Timestamp(&counts, unit, zone).into();
                let cell = Column::Native(&native).at(i);
                assert_eq!(cell.timestamp(unit), Some(*count), "{cell:?}");
            }
        }
    }
    assert_eq!(
        ValueRef::Text("2024-07-01T00:00:00+02:00").date(),
        Some(19905)
    );
    assert_eq!(
        ValueRef::Text("2024-07-01").timestamp(TimeUnit::Second),
        Some(1719792000)
    );
    assert_eq!(ValueRef::Text("no date").date(), None);
    assert_eq!(ValueRef::Number(1.into()).timestamp(TimeUnit::Second), None);
}

#[test]
fn a_scan_reads_what_the_storage_reads() {
    let mut slots = Slots::new();
    let first = slots.scope();
    let changed = slots.field(first, "a");
    let nested = slots.field(first, "n");
    let inner = slots.field(nested, "x");
    let last = slots.scope();
    let added = slots.field(last, "b");
    let input = [
        json!({"a":1,"n":{"x":1,"y":null},"z":[1,{"q":2}]}),
        json!({"a":null,"c":"text"}),
        json!({}),
    ];
    let mut data = Storage::new(&slots, 3);
    data.bind(Slot::ROOT, Column::Json(&input));
    data.forward(first, Slot::ROOT);
    data.write(changed, &[2, 0], |_, r| ValueRef::Number((10 + r).into()));
    data.write(inner, &[0], |_, _| ValueRef::Null);
    data.forward(last, first);
    data.write(added, &[1], |_, _| ValueRef::Bool(true));
    let versions = [Slot::ROOT, first, nested, last];
    for rows in [&[0, 1, 2][..], &[1], &[]] {
        let scan = Scan::new(rows);
        for slot in versions {
            let column = scan.view(data.view(slot));
            for &row in rows {
                let (read, direct) = (column.at(row), data.observe(slot, row));
                assert_eq!(read.kind(), direct.kind());
                assert!(read.equals(&direct) && direct.equals(&read));
                let text = |v: &ValueRef| {
                    let fields = v.entries().into_iter();
                    let fields = fields.map(|(k, v)| (k.to_string(), v.materialize().to_value()));
                    fields.collect::<Vec<_>>()
                };
                assert_eq!(text(&read), text(&direct));
                assert_eq!(read.materialize(), direct.materialize());
                let mut keys = vec![];
                read.any_field(|k, v| {
                    assert!(v.equals(&direct.field(k)));
                    keys.push(k.to_owned());
                    false
                });
                assert_eq!(keys.len(), direct.entries().len());
            }
        }
    }
}

#[test]
fn a_scan_of_some_items_leaves_the_others_to_the_list() {
    let mut slots = Slots::new();
    let list = slots.scope();
    let item = slots.scope();
    let id = slots.field(item, "id");
    let fees = slots.field(item, "fees");
    let fee = slots.field(fees, "fee");
    let mut data = Storage::new(&slots, 1);
    let mut items = Storage::new(&slots, 2);
    items.write(id, &[0, 1], |_, r| ValueRef::Number(r.into()));
    items.write(fee, &[0, 1], |_, r| match r {
        0 => ValueRef::Missing,
        _ => ValueRef::Number(7.into()),
    });
    data.publish_list(list, vec![0, 2], &mut items, item);
    let (_, items, item) = data.list(list).unwrap();
    let scan = Scan::new(&[0]);
    let first = scan.view(items.view(fees)).at(0);
    assert!(matches!(first, ValueRef::Missing));
    let second = scan.view(data.view(list)).at(0).element(1);
    assert!(second.equals(&items.observe(item, 1)));
    assert_eq!(second.field("fees").field("fee").number(), Some(7.into()));
}

#[test]
fn pairs_hold_every_difference_in_key_order() {
    let mut slots = Slots::new();
    let next = slots.scope();
    let (b, a) = (slots.field(next, "b"), slots.field(next, "a"));
    let input = [json!({"b":1,"c":2,"d":null}), json!({"a":5,"b":1})];
    let mut data = Storage::new(&slots, 2);
    data.bind(Slot::ROOT, Column::Json(&input));
    data.forward(next, Slot::ROOT);
    data.write(b, &[0, 1], |_, _| ValueRef::Null);
    data.write(a, &[0], |_, _| ValueRef::Bool(true));
    let scan = Scan::new(&[0, 1]);
    let read = |slot| scan.view(data.view(slot));
    let owned = |v: &ValueRef| ValueRef::from(v.materialize());
    let present = |v: &ValueRef| !matches!(v, ValueRef::Missing);
    let expected = [&["a", "b"][..], &["b"]];
    for (row, expected) in expected.into_iter().enumerate() {
        let (v, w) = (read(Slot::ROOT).at(row), read(next).at(row));
        for (v, w) in [
            (v.clone(), w.clone()),
            (owned(&v), owned(&w)),
            (v.clone(), owned(&w)),
            (w, v),
        ] {
            let pairs = v.pairs(&w).into_iter();
            let changed = pairs.filter(|(_, v, w)| present(v) != present(w) || !v.equals(w));
            let keys: Vec<_> = changed.map(|(k, ..)| k.to_string()).collect();
            assert_eq!(keys, expected);
            assert!(!v.equals(&w));
        }
    }
}

#[test]
fn only_missing_values_become_records_when_a_field_is_written() {
    let mut slots = Slots::new();
    let a = slots.intern("a");
    let x = slots.field(a, "x");
    let input = [
        json!({"a": null}),
        json!({"a": [1]}),
        json!({"a": {}}),
        json!({}),
    ];
    let mut data = Storage::new(&slots, 4);
    data.bind(Slot::ROOT, Column::Json(&input));
    data.write(x, &[0, 1, 2, 3], |_, r| match r {
        0 | 1 => ValueRef::Missing,
        _ => ValueRef::Bool(true),
    });
    assert!(data.observe(a, 0).is_null() && data.observe(a, 1).list_len() == Some(1));
    assert!(!data.record_scope(a) && !data.reader(a).records(&[0, 1, 2, 3]));
    assert!(data.reader(a).records(&[2, 3]));
    let next = slots.scope();
    let y = slots.field(next, "y");
    let mut data = Storage::new(&slots, 1);
    data.write(y, &[0], |_, _| ValueRef::Bool(true));
    assert!(data.record_scope(next));
}

#[test]
fn merged_columns_hold_no_values_where_the_record_is_absent() {
    let mut slots = Slots::new();
    let record = slots.scope();
    let x = slots.field(record, "x");
    let fields = Columns::new(3).with("a", Column::I64(&[1, 2, 3]));
    let fields = Column::Struct(&fields);
    let set = [true, false, true];
    for column in [
        Column::Nullable(&fields, &set),
        Column::Present(&fields, &set),
    ] {
        let mut data = Storage::new(&slots, 3);
        data.bind(record, column);
        data.write(x, &[0, 1, 2], |_, r| match r {
            1 => ValueRef::Missing,
            _ => ValueRef::Bool(true),
        });
        for column in [column.into(), data.view(record)] {
            let series = Series::new(column, None, true);
            assert_eq!(series.value(1).to_value(), json!({}));
            let all = series
                .fields()
                .into_iter()
                .find(|(key, _)| key.as_str() == "a");
            for field in [series.field("a").unwrap(), all.unwrap().1] {
                assert_eq!(field.at(0).number(), Some(1.into()));
                assert!(matches!(field.at(1), ValueRef::Missing));
            }
        }
        assert!(matches!(
            Series::new(fields.into(), None, true)
                .field("a")
                .unwrap()
                .borrowed()
                .and_then(View::whole),
            Some(Column::I64(_))
        ));
    }
}

#[test]
fn a_record_held_by_reference_shows_a_write_under_all_its_names() {
    let mut slots = Slots::new();
    slots.references = true;
    let (item, copy) = (slots.scope(), slots.scope());
    let (x, y) = (slots.field(item, "x"), slots.field(copy, "y"));
    let input = [json!({"n": 1}), json!({"n": 2})].map(Variable::from);
    for rows in [&[0, 1][..], &[1]] {
        let mut data = Storage::new(&slots, 2);
        data.write(item, &[0, 1], |_, r| input[r].deep_clone().into());
        data.copy(copy, item, &[0, 1]);
        data.write(x, rows, |_, r| match r {
            0 => ValueRef::Missing,
            _ => ValueRef::Bool(true),
        });
        data.write(y, &[0, 1], |_, _| ValueRef::Bool(true));
        for slot in [item, copy] {
            let at = |r| data.at(slot, r).materialize().to_value();
            assert_eq!(at(0), json!({"n": 1, "y": true}));
            assert_eq!(at(1), json!({"n": 2, "x": true, "y": true}));
        }
        assert_eq!(input[0].to_value(), json!({"n": 1}));
    }
}
