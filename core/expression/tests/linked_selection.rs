use zen_expression::lane::*;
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
