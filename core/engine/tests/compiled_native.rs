use serde_json::{json, Value};
use std::sync::Arc;
use zen_engine::{
    compiled::{Buffer, Column, Columns, Native, Program, TimeUnit, ValueRef, View},
    loader::MemoryLoader,
    model::DecisionContent,
    DecisionEngine, EvaluationOptions, Variable,
};
use zen_expression::lane::rows::ByRow;

struct Case;
impl Case {
    const FLOATS: [f64; 8] = [
        12.5,
        0.1,
        f64::NAN,
        -1e-7,
        1e28,
        f64::MAX,
        f64::INFINITY,
        700.0,
    ];
    const MONEY: [i128; 8] = [
        1999,
        -1,
        i128::MAX,
        0,
        100,
        i64::MAX as i128,
        i128::MIN,
        70000,
    ];
    const DAYS: [i32; 8] = [19813, -1, 0, -719528, 2932896, i32::MAX, 19814, 19905];
    const TIMES: [i64; 8] = [
        1711846799999,
        1711846800000,
        -1,
        1729990800000,
        1729994400000,
        i64::MIN,
        0,
        1719792000000,
    ];
    const VALID: [bool; 8] = [true, true, true, true, false, true, true, true];

    async fn prepare(document: Value) -> Program {
        let document: DecisionContent = serde_json::from_value(document).unwrap();
        let loader = MemoryLoader::default();
        loader.add("main", document);
        let engine = DecisionEngine::default().with_loader(Arc::new(loader));
        engine.prepare("main", &[]).await.unwrap()
    }

    fn graph(schema: Value) -> Value {
        let fields = [
            ("sum", "f * 3 + 1"),
            ("total", "m + 0.05"),
            ("large", "f > 100 ? 'large' : 'small'"),
            ("bucket", "m in [0..100]"),
            ("month", "day != null ? d(day).month() : null"),
            ("late", "at != null and d(at) >= d('2024-03-31T01:00:00Z')"),
            ("hour", "at != null ? d(at).hour() : null"),
            ("next", "day != null ? d(day).add('1d') : null"),
            ("same", "day == '2024-03-31'"),
            ("kind", "[type(f), type(m), type(day), type(at)]"),
            ("each", "map(items, # * 2)"),
        ];
        let fields = fields.map(|(key, value)| json!({"id": key, "key": key, "value": value}));
        let rules = [
            json!({"_id": "a", "f": "> 100", "m": "", "day": "", "o": "'high'"}),
            json!({"_id": "b", "f": "", "m": "[0..20]", "day": "'2024-03-31'", "o": "f"}),
            json!({"_id": "c", "f": "", "m": "", "day": "", "o": "m"}),
        ];
        let input = |field: &str| json!({"id": field, "name": field, "field": field});
        let inputs = ["f", "m", "day"].map(input);
        let edges = [["i", "x"], ["x", "t"], ["t", "js"], ["js", "o"]]
            .map(|[a, b]| json!({"id": a, "sourceId": a, "targetId": b}));
        json!({
            "contentType": "application/vnd.gorules.decision",
            "nodes": [
                {"id": "i", "name": "i", "type": "inputNode", "content": {"schema": schema.to_string()}},
                {"id": "x", "name": "x", "type": "expressionNode", "content": {"passThrough": true, "expressions": fields}},
                {"id": "t", "name": "t", "type": "decisionTableNode", "content": {"passThrough": true, "hitPolicy": "first", "rules": rules, "inputs": inputs, "outputs": [{"id": "o", "name": "o", "field": "band"}]}},
                {"id": "js", "name": "js", "type": "functionNode", "content": {"source": "export const handler = async (input) => ({ ...input, js: [input.f, input.m, input.day, input.at] });"}},
                {"id": "o", "name": "o", "type": "outputNode"},
            ],
            "edges": edges,
        })
    }

    async fn agree(program: &Program, columns: &Columns<'_>) -> Vec<Value> {
        let view = View::from(columns);
        let rows: Vec<Value> = (0..view.len())
            .map(|r| view.at(r).materialize().to_value())
            .collect();
        let mut all = vec![];
        for zone in ["Europe/Berlin", "America/New_York"] {
            let options = EvaluationOptions {
                timezone: Some(zone.parse().unwrap()),
                now: Some("2024-03-31T00:30:00Z".parse().unwrap()),
                ..Default::default()
            };
            let read = |run: &zen_engine::compiled::Session, r| match run.result(r) {
                Ok(value) => json!(value),
                Err(error) => json!({ "error": error.to_string() }),
            };
            let mut native = program.session();
            native.run(columns, options).await;
            let mut json = program.session();
            json.run(&rows, options).await;
            let traced = EvaluationOptions {
                trace: true,
                ..options
            };
            for r in 0..rows.len() {
                let expected = read(&native, r);
                assert_eq!(expected, read(&json, r), "json row {r} {zone}");
                let only = [r];
                let mut alone = program.session();
                alone.run(view.select(&only), traced).await;
                assert_eq!(expected, read(&alone, 0), "native row {r} {zone}");
                let single = program.evaluate((&rows[r]).into(), traced).await;
                let single = match single {
                    Ok(response) => json!(response.result),
                    Err(error) => json!({ "error": error.to_string() }),
                };
                assert_eq!(expected, single, "single row {r} {zone}");
                all.push(expected);
            }
        }
        all
    }
}

#[tokio::test]
async fn native_columns_answer_like_json_and_single_requests() {
    let stamps = [Some("UTC"), None, Some("Europe/Berlin")].map(|zone| {
        let zone = zone.and_then(|name| name.parse().ok());
        Native::from(Buffer::Timestamp(&Case::TIMES, TimeUnit::Millisecond, zone))
    });
    let buffers = [
        Buffer::Float64(&Case::FLOATS),
        Buffer::Decimal128(&Case::MONEY, 2),
        Buffer::Date32(&Case::DAYS),
    ]
    .map(Native::from);
    let [floats, money, days] = buffers.each_ref().map(Column::Native);
    let schema = json!({"type": "object", "properties": {"day": {"type": ["string", "null"], "format": "date"}, "f": {"type": ["number", "null"]}}});
    for schema in [json!({}), schema] {
        let program = Case::prepare(Case::graph(schema)).await;
        for at in stamps.each_ref().map(Column::Native) {
            let columns = Columns::new(8)
                .with("f", Column::Nullable(&floats, &Case::VALID))
                .with("m", Column::Nullable(&money, &Case::VALID))
                .with("day", Column::Nullable(&days, &Case::VALID))
                .with("at", Column::Present(&at, &Case::VALID))
                .with("items", Column::List(&[0, 1, 1, 3, 4, 5, 6, 7, 8], &floats));
            let results = Case::agree(&program, &columns).await;
            assert!(results.iter().any(|row| row.get("error").is_none()));
        }
    }
}

#[tokio::test]
async fn native_policy_entities_answer_like_json_and_single_requests() {
    let property = |name: &str, kind: &str| json!({"id": name, "name": name, "type": kind});
    let block = |key: &str, value: &str| json!({"id": key, "type": "expression", "props": {"data": {"key": key, "value": value}}});
    let properties = [
        property("price", "number"),
        property("fee", "number"),
        property("due", "date"),
    ];
    let program = Case::prepare(json!({
        "contentType": "application/vnd.gorules.policy",
        "blocks": [
            {"id": "m", "type": "dataModel", "props": {"data": {"name": "loan", "properties": properties}}},
            block("loan.cost", "loan.price * 1.2 + loan.fee"),
            block("loan.end", "loan.due.add('30d')"),
            block("loan.month", "loan.due.month()"),
        ],
    }))
    .await;
    let buffers = [
        Buffer::Float64(&[12.5, 0.1, -1e-7, 700.0]),
        Buffer::Decimal128(&[1999, -1, 0, 70000], 2),
        Buffer::Date32(&[19813, -1, 0, 19905]),
    ]
    .map(Native::from);
    let loan = ["price", "fee", "due"]
        .iter()
        .zip(&buffers)
        .fold(Columns::new(4), |loan, (key, native)| {
            loan.with(key, Column::Native(native))
        });
    let columns = Columns::new(4).with("loan", Column::Struct(&loan));
    let results = Case::agree(&program, &columns).await;
    assert_eq!(results[0]["loan"]["cost"], json!(34.99));
    assert_eq!(results[0]["loan"]["end"], "2024-04-30T01:00:00+02:00");
}

#[tokio::test]
async fn result_columns_convert_to_native_buffers() {
    let program = Case::prepare(json!({
        "contentType": "application/vnd.gorules.decision",
        "nodes": [
            {"id": "i", "name": "i", "type": "inputNode"},
            {"id": "x", "name": "x", "type": "expressionNode", "content": {"passThrough": true, "expressions": [
                {"id": "a", "key": "double", "value": "f * 2"},
                {"id": "c", "key": "copy", "value": "f"},
                {"id": "e", "key": "due", "value": "day"},
                {"id": "b", "key": "next", "value": "d(day).add('1d')"},
            ]}},
            {"id": "o", "name": "o", "type": "outputNode"},
        ],
        "edges": [{"id": "a", "sourceId": "i", "targetId": "x"}, {"id": "b", "sourceId": "x", "targetId": "o"}],
    }))
    .await;
    let floats = Buffer::Float64(&[0.1, -2.5, 1e6]).into();
    let days = Buffer::Date32(&[19813, -1, 19905]).into();
    let columns = Columns::new(3)
        .with("f", Column::Native(&floats))
        .with("day", Column::Native(&days));
    let mut run = program.session();
    let options = EvaluationOptions {
        timezone: "Europe/Berlin".parse().ok(),
        ..Default::default()
    };
    run.run(&columns, options).await;
    let cells = |key: &str| -> Vec<ValueRef> {
        let column = run.column(key).unwrap();
        (0..3).map(|r| column.at(r)).collect()
    };
    let doubles: Vec<_> = cells("double").iter().map(ValueRef::float).collect();
    let copies: Vec<_> = cells("copy").iter().map(ValueRef::float).collect();
    assert_eq!(copies, [Some(0.1), Some(-2.5), Some(1e6)]);
    assert_eq!(doubles, [Some(0.2), Some(-5.0), Some(2e6)]);
    let due: Vec<_> = cells("due").iter().map(ValueRef::date).collect();
    assert_eq!(due, [Some(19813), Some(-1), Some(19905)]);
    let days: Vec<_> = cells("next").iter().map(ValueRef::date).collect();
    assert_eq!(days, [Some(19814), Some(0), Some(19906)]);
    let read = |cell: &ValueRef| cell.timestamp(TimeUnit::Microsecond);
    let stamps: Vec<_> = cells("next").iter().map(read).collect();
    assert_eq!(stamps[0], Some(1711926000000000));
    assert_eq!(stamps[1], Some(-3600000000));
}

#[test]
fn moments_past_the_calendar_are_null() {
    let last = 8_210_266_876_799;
    let first = -8_334_601_228_800;
    for zone in ["+02:00", "-02:00", "Asia/Tokyo", "America/New_York"] {
        let moments = [first, last, 0];
        let moments = Buffer::Timestamp(&moments, TimeUnit::Second, zone.parse().ok());
        let moments = Native::from(moments);
        let input = Columns::new(3).with("at", Column::Native(&moments));
        let at = |row| View::from(&input).at(row).field("at");
        assert!(at(0).is_null() && at(1).is_null() && at(2).text().is_some());
    }
}

#[test]
fn rows_past_the_parent_are_missing() {
    let columns = Columns::new(1).with("a", Column::I64(&[7, 99]));
    let program = zen_expression::lane::Program::standard("a ?? 0").unwrap();
    for (row, expected) in [(0, 7), (1, 0)] {
        let rows = [row];
        let result = program.evaluate(View::from(&columns).select(&rows));
        assert_eq!(json!(result.unwrap()), json!(expected));
    }
}

#[test]
fn wrapped_scalars_read_like_plain_ones() {
    let plain = [json!(false), json!(true), json!(0), json!(null)].map(Variable::from);
    let wrapped = plain.clone().map(ValueRef::from);
    let plain = Columns::new(4).with("a", Column::Any(&plain));
    let wrapped = Columns::new(4).with("a", Column::Refs(&wrapped));
    for source in ["bool(a)", "string(a)", "a ?? 5", "a == false", "a == 0"] {
        let program = zen_expression::lane::Program::standard(source).unwrap();
        for row in 0..4 {
            let rows = [row];
            let read = |c| json!(program.evaluate(View::from(c).select(&rows)).unwrap());
            assert_eq!(read(&wrapped), read(&plain), "{source} {row}");
        }
    }
}

#[tokio::test]
async fn wrapped_scalars_compute_like_plain_ones() {
    let plain = [3, 4, 5].map(|n| Variable::Number(n.into()));
    let wrapped = plain.clone().map(ValueRef::from);
    let expressions = ["a * 2", "a + a", "a % 2", "-a", "a > 3", "round(a)"];
    let expressions =
        expressions.map(|e| json!({"id": e, "key": format!("k{}", e.len()), "value": e}));
    let program = Case::prepare(json!({
        "nodes": [
            {"id": "i", "name": "i", "type": "inputNode", "content": {}},
            {"id": "e", "name": "e", "type": "expressionNode", "content": {"expressions": expressions}},
        ],
        "edges": [{"id": "x", "sourceId": "i", "targetId": "e"}],
    }))
    .await;
    let columns = [Column::Refs(&wrapped), Column::Any(&plain)];
    let [a, b] = columns.map(|column| Columns::new(3).with("a", column));
    let (mut left, mut right) = (program.session(), program.session());
    left.run(&a, Default::default()).await;
    right.run(&b, Default::default()).await;
    for i in 0..3 {
        assert_eq!(
            json!(left.result(i).unwrap()),
            json!(right.result(i).unwrap())
        )
    }
}
