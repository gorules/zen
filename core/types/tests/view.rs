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
    out.mask(|i| i != 3);
    assert!(matches!(out.cells()[3], ValueRef::Missing));
    out.collect_integers(2, |i| Ok(i as i64));
    assert!(matches!(out.column(), Column::I64([0, 1])));
    assert!(matches!(out.at(3), ValueRef::Missing));
}
