use serde_json::json;
use zen_types::view::*;

#[test]
fn validity_and_offsets_survive_selection() {
    let data = Column::Utf8(&[0, 2, 3, 4], "éab".as_bytes());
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
    assert!(matches!(out.base(), Column::Decimal(_)));
    let selected = View::from(&out).select(&[3, 1, 3, 4, 0]);
    assert_eq!(selected.at(0).text(), Some("other"));
    assert!(matches!(selected.at(1), ValueRef::Null));
    assert_eq!(selected.at(2).text(), Some("other"));
    assert_eq!(selected.at(3).number(), Some(4.into()));
    assert!(matches!(selected.at(4), ValueRef::Missing));
    out.replace(3, ValueRef::Missing);
    assert!(matches!(out.at(3), ValueRef::Missing));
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
    let mut keys = vec![];
    row.for_each_key(|k| keys.push(k.to_owned()));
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
    data.list_absences(list, vec![(1, true)]);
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
