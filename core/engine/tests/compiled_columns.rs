use serde_json::{json, Value};
use std::sync::Arc;
use zen_engine::{
    compiled::{Buffer, Column, Columns, Entry, Native, Program, Session, View},
    loader::MemoryLoader,
    model::DecisionContent,
    DecisionEngine, EvaluationError,
};

#[path = "support/rows.rs"]
mod rows;
use rows::Tree;

struct Case;
impl Case {
    async fn prepare(documents: &[(&str, Value)], goals: &[Arc<str>]) -> Program {
        let loader = MemoryLoader::default();
        for (key, document) in documents {
            let document: DecisionContent = serde_json::from_value(document.clone()).unwrap();
            loader.add(*key, document);
        }
        let engine = DecisionEngine::default().with_loader(Arc::new(loader));
        engine.prepare("main", goals).await.unwrap()
    }
    fn graph(nodes: Value, edges: &[(&str, &str, Option<&str>)]) -> Value {
        let edges: Vec<_> = (edges.iter().enumerate())
            .map(|(i, (a, b, handle))| {
                json!({"id": i.to_string(), "sourceId": a, "targetId": b, "sourceHandle": handle})
            })
            .collect();
        json!({"contentType": "application/vnd.gorules.decision", "nodes": nodes, "edges": edges})
    }
    fn expression(id: &str, pass: bool, fields: &[(&str, &str)]) -> Value {
        let fields = fields.iter().enumerate();
        let fields: Vec<_> = fields
            .map(|(i, (key, value))| json!({"id": i.to_string(), "key": key, "value": value}))
            .collect();
        json!({"id": id, "name": id, "type": "expressionNode", "content": {"passThrough": pass, "expressions": fields}})
    }
    fn node(id: &str, kind: &str) -> Value {
        json!({"id": id, "name": id, "type": kind})
    }
    fn table(id: &str, hit: &str, rules: &[(&str, &str)]) -> Value {
        let rules: Vec<_> = (rules.iter().enumerate())
            .map(|(i, (test, value))| json!({"_id": i.to_string(), "in": test, "out": value}))
            .collect();
        json!({"id": id, "name": id, "type": "decisionTableNode", "content": {
            "passThrough": true, "hitPolicy": hit, "outputPath": "picked", "rules": rules,
            "inputs": [{"id": "in", "name": "in", "field": "amount"}],
            "outputs": [{"id": "out", "name": "out", "field": "band"}],
        }})
    }
    fn entry<'j>(session: &'j Session, path: &[&str]) -> &'j Entry {
        let entries = session.journal().unwrap().entries();
        let mut found = None;
        for id in path {
            let child = |e: &Entry| e.caller == found && *e.id == **id;
            found = Some(entries.iter().position(child).unwrap());
        }
        &entries[found.unwrap()]
    }
}

#[tokio::test]
async fn passed_columns_are_borrowed_and_written_fields_are_typed() {
    let nodes = json!([
        Case::node("i", "inputNode"),
        Case::expression(
            "x",
            true,
            &[("total", "price * 2"), ("adult", "customer.age >= 18")]
        ),
        Case::node("o", "outputNode"),
    ]);
    let graph = Case::graph(nodes, &[("i", "x", None), ("x", "o", None)]);
    let program = Case::prepare(&[("main", graph)], &[]).await;
    let ages = [17, 40, 18];
    let customer = Columns::new(3)
        .with("age", Column::I64(&ages))
        .with("name", Column::Text(&["a", "b", "c"]));
    let customer = Column::Struct(&customer);
    let rate = Native::from(Buffer::Float64(&[0.5, f64::NAN, 2.0]));
    let codes = ["x", "y", "z"];
    let codes = Column::Text(&codes);
    let input = Columns::new(3)
        .with("price", Column::I64(&[1, 2, 3]))
        .with("$nodes", Column::I64(&[9, 9, 9]))
        .with("rate", Column::Native(&rate))
        .with("note", Column::Nullable(&customer, &[true, false, true]))
        .with("codes", Column::List(&[0, 2, 2, 3], &codes))
        .with("customer", customer);
    let mut session = program.session();
    session.run(&input, Default::default()).await;
    Tree::check(&session).unwrap();
    assert!(session.column("$nodes").is_none());
    assert!(matches!(
        session.column("total"),
        Some(Column::I64([2, 4, 6]))
    ));
    let Some(Column::I64(passed)) = session.column("customer.age") else {
        panic!("borrowed")
    };
    assert!(std::ptr::eq(passed, &ages));
    assert!(matches!(session.column("rate"), Some(Column::Native(n))
        if matches!(n.buffer(), Buffer::Float64([_, _, _]))));
    let (offsets, items) = session.columns().field("codes").unwrap().items();
    assert_eq!(*offsets, [0, 2, 2, 3]);
    assert!(matches!(
        items.borrowed().and_then(View::whole),
        Some(Column::Text(_))
    ));
    session
        .run(View::from(&input).select(&[2, 0, 2]), Default::default())
        .await;
    Tree::check(&session).unwrap();
}

#[tokio::test]
async fn rows_with_records_of_their_own_are_collected() {
    let nodes = json!([
        Case::node("i", "inputNode"),
        Case::expression(
            "a",
            true,
            &[("a", "null"), ("b", "[{x: amount}, null, {y: [amount]}]")]
        ),
        Case::expression(
            "b",
            false,
            &[("c.d", "amount"), ("e", "amount > 1 ? null : amount")]
        ),
    ]);
    let graph = Case::graph(nodes, &[("i", "a", None), ("i", "b", None)]);
    let program = Case::prepare(&[("main", graph)], &[]).await;
    let rows = [
        json!({"amount": 1, "free": {"a": 1, "$nodes": 2, "n": null}}),
        json!({"amount": 2, "free": [1, {"$nodes": 1}], "more": null}),
        json!({"amount": 3, "$nodes": {}, "free": "text"}),
        json!({}),
    ];
    let mut session = program.session();
    session.run(&rows[..], Default::default()).await;
    Tree::check(&session).unwrap();
    let fields = session.columns().fields();
    assert!(fields.iter().all(|(key, _)| key.as_str() != "$nodes"));
}

#[tokio::test]
async fn the_journal_names_nodes_rules_calls_and_failures() {
    let child = Case::graph(
        json!([
            Case::node("ci", "inputNode"),
            Case::table("ct", "collect", &[("> 1", "1"), ("> 2", "2")]),
            Case::expression("ce", true, &[("bad", "amount > 8 ? date('no') : 1")]),
        ]),
        &[("ci", "ct", None), ("ct", "ce", None)],
    );
    let call = |mode: &str| {
        json!({"id": mode, "name": mode, "type": "decisionNode", "content": {
            "key": "child", "executionMode": mode, "outputPath": "child", "passThrough": true,
            "inputField": if mode == "loop" { json!("items") } else { Value::Null }}})
    };
    let switch = json!({"id": "s", "name": "s", "type": "switchNode", "content": {"statements": [
        {"id": "big", "condition": "amount > 2"}, {"id": "small", "condition": ""}]}});
    let main = Case::graph(
        json!([
            Case::node("i", "inputNode"),
            Case::table("t", "first", &[("> 5", "'high'"), ("> 1", "'mid'")]),
            switch,
            call("single"),
            call("loop"),
        ]),
        &[
            ("i", "t", None),
            ("t", "s", None),
            ("s", "single", Some("big")),
            ("s", "loop", Some("small")),
        ],
    );
    let program = Case::prepare(&[("main", main), ("child", child)], &[]).await;
    let rows = [
        json!({"amount": 1, "items": [{"amount": 3}, {"amount": 0}, {"amount": 2}]}),
        json!({"amount": 9}),
        json!({"amount": 3}),
    ];
    let mut session = program.session();
    session.run(&rows[..], Default::default()).await;
    assert!(session.journal().is_none());
    session.enable_journal(true);
    for _ in 0..2 {
        session.run(&rows[..], Default::default()).await;
        Tree::check(&session).unwrap();
        let table = Case::entry(&session, &["t"]);
        assert_eq!(table.rows, [0, 1, 2]);
        assert_eq!((&*table.matched, &*table.rules), (&[1, 2][..], &[0, 1][..]));
        let switch = Case::entry(&session, &["s"]);
        assert_eq!(switch.rules, [1, 0, 0]);
        let looped = Case::entry(&session, &["loop", "ct"]);
        assert_eq!(looped.rows, [0, 0, 0]);
        assert_eq!(
            (&*looped.matched, &*looped.rules),
            (&[0, 0, 0][..], &[0, 1, 0][..])
        );
        let single = Case::entry(&session, &["single", "ct"]);
        assert_eq!(
            (&*single.matched, &*single.rules),
            (&[1, 1, 2, 2][..], &[0, 1, 0, 1][..])
        );
        assert_eq!(Case::entry(&session, &["single", "ce"]).failed, [1]);
        assert_eq!(Case::entry(&session, &["single"]).failed, [1]);
        assert!(matches!(session.error(1),
            Some(EvaluationError::NodeError { node_id, .. }) if &**node_id == "single"));
    }
}

#[tokio::test]
async fn a_policy_reports_its_blocks() {
    let policy = json!({"blocks": [
        {"id": "m", "type": "dataModel", "props": {"data": {"name": "customer", "scope": "entity", "properties": [
            {"id": "l", "name": "companies", "type": "relationship", "target": "company", "optional": false, "array": true},
            {"id": "b", "name": "base", "type": "number"}]}}},
        {"id": "c", "type": "dataModel", "props": {"data": {"name": "company", "scope": "entity", "properties": [
            {"id": "v", "name": "revenue", "type": "number"}]}}},
        {"id": "total", "type": "expression", "props": {"data": {"key": "company.total", "value": "company.revenue + customer.base"}}},
        {"id": "count", "type": "expression", "props": {"data": {"key": "customer.n", "value": "len(filter(customer.companies, #.total > 4))"}}},
    ]});
    let program = Case::prepare(&[("main", policy)], &["customer.n".into()]).await;
    let rows = [
        json!({"customer": {"base": 2, "companies": [{"revenue": 5}, {"revenue": 1}]}}),
        json!({"customer": {"base": 2}}),
        json!({"customer": {"base": 1, "companies": []}}),
    ];
    let mut session = program.session();
    session.enable_journal(true);
    session.run(&rows[..], Default::default()).await;
    Tree::check(&session).unwrap();
    let live: Vec<_> = (0..3).filter(|&r| session.error(r).is_none()).collect();
    for id in ["total", "count"] {
        let entry = Case::entry(&session, &[id]);
        assert_eq!(entry.policy.as_deref(), Some("main"));
        assert_eq!(entry.rows, live);
    }
}

#[tokio::test]
async fn rules_belong_to_the_policy_table_that_matched_them() {
    let table = |id: &str, field: &str, output: &str, rules: [(&str, &str); 2]| {
        let rules = rules.map(|(test, value)| json!({"_id": test, "in": test, "out": value}));
        json!({"id": id, "type": "decisionTable", "props": {"data": {
            "hitPolicy": "first", "rules": rules,
            "inputs": [{"id": "in", "name": "in", "field": field}],
            "outputs": [{"id": "out", "name": "out", "field": output}],
        }}})
    };
    let policy = json!({"blocks": [
        {"id": "m", "type": "dataModel", "props": {"data": {"name": "order", "scope": "entity", "properties": [
            {"id": "x", "name": "x", "type": "number"}, {"id": "y", "name": "y", "type": "number"}]}}},
        table("outer", "order.x", "order.fee", [("> 5", "1"), ("", "order.rate")]),
        table("inner", "order.y", "order.rate", [("> 5", "10"), ("", "20")]),
    ]});
    let program = Case::prepare(&[("main", policy)], &["order.fee".into()]).await;
    let rows = [(9, 1), (1, 9), (1, 1)].map(|(x, y)| json!({"order": {"x": x, "y": y}}));
    let mut session = program.session();
    session.enable_journal(true);
    session.run(&rows[..], Default::default()).await;
    Tree::check(&session).unwrap();
    let outer = Case::entry(&session, &["outer"]);
    assert_eq!(
        (&*outer.matched, &*outer.rules),
        (&[0, 1, 2][..], &[0, 1, 1][..])
    );
    let inner = Case::entry(&session, &["inner"]);
    assert_eq!((&*inner.matched, &*inner.rules), (&[1, 2][..], &[0, 1][..]));
}

#[tokio::test]
async fn a_failure_belongs_to_the_block_that_caused_it() {
    let policy = json!({"blocks": [
        {"id": "m", "type": "dataModel", "props": {"data": {"name": "order", "scope": "entity", "properties": [
            {"id": "x", "name": "x", "type": "number"}, {"id": "s", "name": "s", "type": "string"},
            {"id": "t", "name": "t", "type": "string"}]}}},
        {"id": "rate", "type": "expression", "props": {"data": {"key": "order.rate", "value": "number(order.s)"}}},
        {"id": "fee", "type": "decisionTable", "props": {"data": {
            "hitPolicy": "first",
            "rules": [{"_id": "a", "in": "> 5", "out": "number(order.t)"}, {"_id": "b", "in": "", "out": "order.rate"}],
            "inputs": [{"id": "in", "name": "in", "field": "order.x"}],
            "outputs": [{"id": "out", "name": "out", "field": "order.fee"}],
        }}},
    ]});
    let program = Case::prepare(&[("main", policy)], &["order.fee".into()]).await;
    let rows = [(1, "1", "-"), (1, "-", "1"), (9, "-", "-"), (9, "-", "2")];
    let rows = rows.map(|(x, s, t)| json!({"order": {"x": x, "s": s, "t": t}}));
    let mut session = program.session();
    session.enable_journal(true);
    session.run(&rows[..], Default::default()).await;
    let failed: Vec<_> = (0..4).map(|row| session.error(row).is_some()).collect();
    assert_eq!(failed, [false, true, true, false]);
    assert_eq!(Case::entry(&session, &["rate"]).failed, [1]);
    assert_eq!(Case::entry(&session, &["fee"]).failed, [2]);
}

/// Columns by type, with gaps and nulls around them, as a table would give them.
struct Packed;
impl Packed {
    fn column(rows: &[Option<&Value>]) -> Column<'static> {
        fn leak<T>(rows: impl IntoIterator<Item = T>) -> &'static [T] {
            Box::leak(rows.into_iter().collect())
        }
        let given = leak(rows.iter().map(Option::is_some));
        let valid = leak(rows.iter().map(|v| v.is_some_and(|v| !v.is_null())));
        let held: Vec<_> = rows.iter().map(|v| v.filter(|v| !v.is_null())).collect();
        let all = |test: fn(&Value) -> bool| held.iter().flatten().all(|v| test(v));
        let column = if all(Value::is_string) {
            let text = |v: &Option<&Value>| Some(&*v.as_ref()?.as_str()?.to_owned().leak());
            Column::Text(leak(held.iter().map(|v| text(v).unwrap_or(""))))
        } else if all(Value::is_i64) {
            let number = |v: &Option<&Value>| v.and_then(Value::as_i64).unwrap_or(0);
            Column::I64(leak(held.iter().map(number)))
        } else if all(Value::is_array) {
            let lists = held.iter().map(|v| v.and_then(Value::as_array));
            let ends = lists.clone().scan(0, |end, list| {
                *end += list.map_or(0, Vec::len);
                Some(*end)
            });
            let items: Vec<_> = lists.flatten().flatten().map(Some).collect();
            let offsets = leak(std::iter::once(0).chain(ends));
            Column::List(offsets, Box::leak(Self::column(&items).into()))
        } else if all(Value::is_object) {
            let mut columns = Columns::new(rows.len());
            for key in held
                .iter()
                .flatten()
                .flat_map(|v| v.as_object().unwrap().keys())
            {
                if columns.get(key).is_none() {
                    let field: Vec<_> = held.iter().map(|v| v.and_then(|v| v.get(key))).collect();
                    columns = columns.with(key, Self::column(&field))
                }
            }
            Column::Struct(Box::leak(columns.into()))
        } else {
            Column::Json(leak(held.iter().map(|v| v.cloned().unwrap_or(Value::Null))))
        };
        let column = match valid.contains(&false) {
            true => Column::Nullable(Box::leak(column.into()), valid),
            false => column,
        };
        match given.contains(&false) {
            true => Column::Present(Box::leak(column.into()), given),
            false => column,
        }
    }
}

#[tokio::test]
async fn a_policy_checks_columns_like_single_requests() {
    let property = |name: &str, kind: &str, more: Value| {
        let mut p = json!({"id": name, "name": name, "type": kind, "optional": true});
        p.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        p
    };
    let model = |name: &str, properties: Value| json!({"id": name, "type": "dataModel", "props": {"data": {"name": name, "scope": "entity", "properties": properties}}});
    let block = |key: &str, value: &str| json!({"id": key, "type": "expression", "props": {"data": {"key": key, "value": value}}});
    let policy = |written: bool| {
        let mut blocks = vec![
            model(
                "order",
                json!([
                    property("day", "date", json!({})),
                    property("size", "number", json!({"optional": false})),
                    property("stops", "date", json!({"array": true})),
                    property(
                        "lines",
                        "relationship",
                        json!({"target": "line", "array": true})
                    ),
                    property("owner", "relationship", json!({"target": "person"})),
                ]),
            ),
            model(
                "line",
                json!([
                    property("due", "date", json!({})),
                    property("price", "number", json!({}))
                ]),
            ),
            model(
                "person",
                json!([
                    property("born", "date", json!({})),
                    property("name", "string", json!({}))
                ]),
            ),
            block(
                "order.next",
                "order.day == null ? 'none' : d(order.day).add(1, 'day').format('%Y-%m-%d')",
            ),
            block(
                "order.total",
                "sum(map(order.lines ?? [], #.price ?? 0)) + order.size",
            ),
            block(
                "order.dues",
                "map(order.lines ?? [], #.due == null ? 'none' : d(#.due).format('%d.%m.%Y'))",
            ),
            block("order.ends", "map(order.stops ?? [], #.format('%d.%m.%Y'))"),
            block(
                "order.age",
                "order.owner.born == null ? 0 : d(order.owner.born).year()",
            ),
        ];
        if written {
            blocks.push(block(
                "line.month",
                "line.due == null ? 0 : d(line.due).month()",
            ))
        }
        json!({ "blocks": blocks })
    };
    let mut state = 11u64;
    let mut random = move |n: usize| {
        state = state
            .wrapping_mul(0x5851F42D4C957F2D)
            .wrapping_add(0x14057B7EF767814F);
        (state >> 33) as usize % n
    };
    let programs = [
        Case::prepare(&[("main", policy(false))], &[]).await,
        Case::prepare(&[("main", policy(true))], &[]).await,
    ];
    let (mut failed, mut passed) = (0, 0);
    for round in 0..300 {
        let odd = [0, 0, 30, 6][round % 4];
        let mut date = |random: &mut dyn FnMut(usize) -> usize| match random(12) {
            0 => json!(null),
            _ if odd > 0 && random(odd) == 0 => {
                [json!(""), json!("soon"), json!(7)][random(3)].clone()
            }
            n => json!(format!("2025-{:02}-{:02}", n % 12 + 1, random(28) + 1)),
        };
        let rows: Vec<Value> = (0..1 + random(7))
            .map(|_| {
                let lines = (0..random(4)).map(|_| match random(9) {
                    0 => json!({"price": random(9)}),
                    1 if odd > 0 => json!(null),
                    _ => json!({"due": date(&mut random), "price": random(9)}),
                });
                let lines: Vec<_> = lines.collect();
                let stops: Vec<_> = (0..random(3)).map(|_| date(&mut random)).collect();
                let stops: Vec<_> = stops.into_iter().filter(|v| !v.is_null()).collect();
                let mut order = json!({"day": date(&mut random), "lines": lines, "stops": stops,
                    "size": random(9), "owner": {"born": date(&mut random), "name": "a"}});
                let fields = order.as_object_mut().unwrap();
                for key in ["day", "size", "stops", "lines", "owner"] {
                    match random(40) {
                        0 => drop(fields.remove(key)),
                        1 => drop(fields.insert(key.into(), json!(null))),
                        2 if odd > 0 => drop(fields.insert(key.into(), json!("text"))),
                        _ => {}
                    }
                }
                json!({ "order": order })
            })
            .collect();
        for program in &programs {
            let whole: Vec<_> = rows.iter().map(Some).collect();
            let mut columns = program.session();
            columns
                .run(View::from(Packed::column(&whole)), Default::default())
                .await;
            for (r, row) in rows.iter().enumerate() {
                let mut single = program.session();
                single
                    .run(std::slice::from_ref(row), Default::default())
                    .await;
                let answer = |s: &Session, r| match s.error(r) {
                    Some(e) => json!(format!("{e:?}")),
                    None => s.result(r).unwrap().to_value(),
                };
                let (want, got) = (answer(&single, 0), answer(&columns, r));
                assert_eq!(got, want, "round {round}, row {r}: {row}");
                match want.is_string() {
                    true => failed += 1,
                    false => passed += 1,
                }
            }
        }
    }
    assert!(
        passed > 1000 && failed > 200,
        "{passed} passed, {failed} failed"
    );
}
