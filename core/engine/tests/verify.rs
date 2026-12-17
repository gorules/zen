#[allow(dead_code)]
mod latest;
mod support;

use latest::Latest;
use serde_json::{json, Value};
use std::sync::Arc;
use support::columns::Built;
use zen_engine::model::GraphContent;
use zen_engine::policy::{EvaluateRequest, EvaluationResult, PolicyWorkspace};
use zen_engine::{Decision, DecisionGraphResponse, EvaluationError};
use zen_expression::Variable;

struct Graphs;

impl Graphs {
    fn chain(nodes: Vec<Value>) -> Value {
        let mut all = vec![json!({ "id": "in", "name": "in", "type": "inputNode" })];
        all.extend(nodes);
        all.push(json!({ "id": "out", "name": "out", "type": "outputNode" }));
        let edges: Vec<Value> = all
            .windows(2)
            .enumerate()
            .map(|(i, w)| json!({ "id": format!("e{i}"), "type": "edge", "sourceId": w[0]["id"], "targetId": w[1]["id"] }))
            .collect();
        json!({ "nodes": all, "edges": edges })
    }

    fn expression(id: &str, pairs: &[(&str, &str)]) -> Value {
        let expressions: Vec<Value> = pairs
            .iter()
            .enumerate()
            .map(|(i, (key, value))| json!({ "id": format!("{id}-{i}"), "key": key, "value": value }))
            .collect();
        json!({ "id": id, "name": id, "type": "expressionNode", "content": { "expressions": expressions, "passThrough": true } })
    }

    fn table(id: &str, outputs: &[(&str, &str)]) -> Value {
        let columns: Vec<Value> = outputs
            .iter()
            .enumerate()
            .map(|(i, (field, _))| json!({ "id": format!("o{i}"), "name": field, "field": field, "type": "expression" }))
            .collect();
        let mut rule = serde_json::Map::new();
        rule.insert("_id".into(), json!("r1"));
        rule.insert("i1".into(), json!(""));
        for (i, (_, cell)) in outputs.iter().enumerate() {
            rule.insert(format!("o{i}"), json!(cell));
        }
        json!({ "id": id, "name": id, "type": "decisionTableNode", "content": {
            "hitPolicy": "first",
            "inputs": [ { "id": "i1", "name": "x", "field": "x", "type": "expression" } ],
            "outputs": columns,
            "rules": [ Value::Object(rule) ],
            "passThrough": true
        } })
    }

    fn content(graph: &Value) -> GraphContent {
        serde_json::from_value(graph.clone()).unwrap()
    }

    fn decision(graph: &Value) -> Decision {
        Decision::from(Arc::new(Self::content(graph))).latest()
    }

    fn text(result: Result<DecisionGraphResponse, Box<EvaluationError>>) -> String {
        match result {
            Ok(response) => serde_json::to_string(&response.result).unwrap(),
            Err(error) => format!("ERR {error}"),
        }
    }

    fn unchanged(first: &str, second: &str) -> Vec<String> {
        let fields = |text: &str| match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(map)) => map.into_iter().filter(|(key, _)| key != "x").collect(),
            _ => serde_json::Map::from_iter([("?".to_string(), Value::from(text))]),
        };
        let second = fields(second);
        fields(first)
            .into_iter()
            .filter(|(key, value)| second.get(key) == Some(value))
            .map(|(key, _)| key)
            .collect()
    }
}

struct Stripped;

impl Stripped {
    const SOURCE: &'static str =
        "export const handler = (input: { x: number }) => ({ via: 'strip' });";
    const CACHED: &'static str = "export const handler = (input) => ({ via: 'cache' });";

    fn graph() -> Value {
        Graphs::chain(vec![
            json!({ "id": "f", "name": "f", "type": "functionNode", "content": { "source": Self::SOURCE } }),
        ])
    }

    fn primed() -> GraphContent {
        let mut content = Graphs::content(&Self::graph());
        content.compile();
        let stripped: ahash::HashMap<Arc<str>, Arc<str>> =
            [(Arc::from(Self::SOURCE), Arc::from(Self::CACHED))]
                .into_iter()
                .collect();
        content.stripped_functions = Some(Arc::new(stripped));
        content
    }
}

// Object key order can vary across execution modes. Arrays remain ordered.
type PolicyOutcome = Result<Value, String>;

struct Policies;

impl Policies {
    fn workspace(doc: Value) -> PolicyWorkspace {
        let mut ws = PolicyWorkspace::new().latest();
        ws.set_policy("p", serde_json::from_value(doc).unwrap());
        ws
    }

    fn request(input: &Value, trace: bool) -> EvaluateRequest {
        EvaluateRequest {
            policy_path: Arc::from("p"),
            input: Variable::from(input.clone()),
            goals: Vec::new(),
            trace: match trace {
                true => true,
                false => false,
            },
        }
    }

    fn outcome(
        result: Result<EvaluationResult, zen_engine::policy::EvaluationError>,
    ) -> PolicyOutcome {
        result
            .map(|r| serde_json::to_value(r.output).unwrap())
            .map_err(|error| format!("{error:?}"))
    }

    fn columnar(
        ws: &PolicyWorkspace,
        columns: &zen_expression::lane::Columns,
        rows: usize,
    ) -> Vec<PolicyOutcome> {
        let output = ws
            .evaluate_columns_pinned(
                &Arc::from("p"),
                &[],
                columns,
                &crate::support::Clock::options(),
            )
            .unwrap();
        (0..rows)
            .map(|row| match output.errors[row].as_deref() {
                Some(EvaluationError::Policy(error)) => Err(format!("{error:?}")),
                Some(error) => Err(format!("{error:?}")),
                None => Ok(serde_json::to_value(output.row(row)).unwrap()),
            })
            .collect()
    }

    fn mismatches(label: &str, doc: Value, inputs: &[Value]) -> Vec<String> {
        let ws = Self::workspace(doc);
        let driver: Vec<PolicyOutcome> = inputs
            .iter()
            .map(|input| {
                Self::outcome(ws.evaluate_with_driver(
                    &Self::request(input, false),
                    crate::support::Clock::now(),
                ))
            })
            .collect();
        let single = inputs
            .iter()
            .map(|input| {
                Self::outcome(ws.evaluate_pinned(
                    &Self::request(input, false),
                    &crate::support::Clock::options(),
                ))
            })
            .collect();
        let requests: Vec<EvaluateRequest> = inputs
            .iter()
            .map(|input| Self::request(input, false))
            .collect();
        let batch = ws
            .evaluate_batch_pinned(&requests, &crate::support::Clock::options())
            .into_iter()
            .map(Self::outcome)
            .collect();
        let columns = match Built::nested(inputs) {
            Some(built) => {
                let fields = built.fields();
                let structs = built.structs(&fields);
                Self::columnar(&ws, &built.columns_with(&structs), inputs.len())
            }
            None => Self::columnar(&ws, &Built::new(inputs).unwrap().columns(), inputs.len()),
        };
        [("single", single), ("batch", batch), ("columns", columns)]
            .into_iter()
            .flat_map(|(path, got): (&str, Vec<PolicyOutcome>)| {
                driver
                    .iter()
                    .zip(got)
                    .enumerate()
                    .filter(|(_, (want, got))| *want != got)
                    .map(move |(row, (want, got))| {
                        format!("{label} {path} row {row}:\n  driver {want:?}\n  {path} {got:?}")
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }
}

#[tokio::test]
async fn compiled_table_cells_reread_the_clock() {
    let graph = Graphs::chain(vec![
        Graphs::expression(
            "ex",
            &[
                ("second", "startOf('now', 'second')"),
                ("end", "endOf('now', 'second')"),
            ],
        ),
        Graphs::table(
            "dt",
            &[
                ("cell", "startOf('now', 'second')"),
                ("cellEnd", "endOf('now', 'second')"),
            ],
        ),
    ]);
    let input = json!({ "x": 1 });
    let walker = Graphs::decision(&graph).interpreted();
    let single = Graphs::decision(&graph);
    let batch = Graphs::decision(&graph);
    let mut compiled = Graphs::decision(&graph);
    compiled.compile();
    let contexts = [Variable::from(input.clone()), Variable::from(input.clone())];
    let built = Built::new(&[input.clone(), input.clone()]).unwrap();
    let columns = built.columns();
    let first = |results: Vec<Result<DecisionGraphResponse, Box<EvaluationError>>>| {
        results.into_iter().map(Graphs::text).next().unwrap()
    };
    let run = || async {
        let columnar = compiled
            .evaluate_columns(&columns, crate::support::Clock::options())
            .await;
        [
            (
                "walker",
                Graphs::text(
                    walker
                        .evaluate_with_opts(
                            Variable::from(input.clone()),
                            crate::support::Clock::options(),
                        )
                        .await,
                ),
            ),
            (
                "single",
                Graphs::text(
                    single
                        .evaluate_with_opts(
                            Variable::from(input.clone()),
                            crate::support::Clock::options(),
                        )
                        .await,
                ),
            ),
            (
                "batch",
                first(
                    batch
                        .evaluate_batch(&contexts, crate::support::Clock::options())
                        .await,
                ),
            ),
            (
                "compiled-single",
                Graphs::text(
                    compiled
                        .evaluate_with_opts(
                            Variable::from(input.clone()),
                            crate::support::Clock::options(),
                        )
                        .await,
                ),
            ),
            (
                "compiled-batch",
                first(
                    compiled
                        .evaluate_batch(&contexts, crate::support::Clock::options())
                        .await,
                ),
            ),
            ("columnar", serde_json::to_string(&columnar.row(0)).unwrap()),
        ]
    };
    let before = run().await;
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let after = run().await;
    let stale: Vec<String> = before
        .iter()
        .zip(&after)
        .filter_map(|((path, a), (_, b))| {
            let unchanged = Graphs::unchanged(a, b);
            (!unchanged.is_empty()).then(|| format!("{path}: {unchanged:?}"))
        })
        .collect();
    assert!(stale.is_empty(), "values frozen at compile time: {stale:?}");
}

#[test]
fn policy_columnar_keeps_negative_zero() {
    let doc = json!({ "blocks": [
        { "id": "dm", "type": "dataModel", "props": { "data": {
            "name": "order",
            "properties": [
                { "id": "p1", "name": "amount", "type": "number", "array": false, "optional": false },
                { "id": "p2", "name": "items", "type": "number", "array": true, "optional": false }
            ]
        } } },
        { "id": "e1", "type": "expression", "props": { "data": { "key": "order.neg", "value": "-order.amount" } } },
        { "id": "e2", "type": "expression", "props": { "data": { "key": "order.list", "value": "map(order.items, -#)" } } },
        { "id": "m", "type": "match", "props": { "data": { "key": "order.matched", "arms": [
            { "id": "a1", "condition": "order.amount > 5", "value": "1" },
            { "id": "a2", "condition": "", "value": "-0" }
        ] } } },
        { "id": "dt", "type": "decisionTable", "props": { "data": {
            "inputs": [ { "id": "i1", "name": "", "field": "order.amount" } ],
            "outputs": [ { "id": "o1", "name": "", "field": "order.tneg" }, { "id": "o2", "name": "", "field": "order.tags[]" } ],
            "rules": [ { "i1": "", "o1": "-order.amount", "o2": "-order.amount" } ]
        } } },
        { "id": "s1", "type": "expression", "props": { "data": { "key": "order.sneg", "value": "string(order.neg)" } } },
        { "id": "s2", "type": "expression", "props": { "data": { "key": "order.slist", "value": "map(order.list, string(#))" } } },
        { "id": "s3", "type": "expression", "props": { "data": { "key": "order.smatched", "value": "string(order.matched)" } } },
        { "id": "s4", "type": "expression", "props": { "data": { "key": "order.stneg", "value": "string(order.tneg)" } } },
        { "id": "s5", "type": "expression", "props": { "data": { "key": "order.stags", "value": "map(order.tags, string(#))" } } }
    ] });
    let inputs = [
        json!({ "order": { "amount": 0, "items": [0, 2] } }),
        json!({ "order": { "amount": 0, "items": [0] } }),
        json!({ "order": { "amount": 7, "items": [1] } }),
    ];
    let mismatches = Policies::mismatches("negative zero", doc, &inputs);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn policy_dates_read_in_a_zone_keep_their_text() {
    let doc = json!({ "blocks": [
        { "id": "dm", "type": "dataModel", "props": { "data": {
            "name": "order",
            "properties": [
                { "id": "p1", "name": "due", "type": "date", "array": false, "optional": false },
                { "id": "p2", "name": "zone", "type": "string", "array": false, "optional": false },
                { "id": "p3", "name": "line", "type": "relationship", "target": "line", "array": true, "optional": false }
            ]
        } } },
        { "id": "dl", "type": "dataModel", "props": { "data": {
            "name": "line",
            "properties": [
                { "id": "l1", "name": "on", "type": "date", "array": false, "optional": false }
            ]
        } } },
        { "id": "e1", "type": "expression", "props": { "data": { "key": "order.fixed", "value": "d(order.due, 'America/New_York').timestamp()" } } },
        { "id": "e2", "type": "expression", "props": { "data": { "key": "order.named", "value": "d(order.due, order.zone).timestamp()" } } },
        { "id": "e3", "type": "expression", "props": { "data": { "key": "order.plain", "value": "d(order.due).timestamp()" } } },
        { "id": "e4", "type": "expression", "props": { "data": { "key": "order.moved", "value": "order.due.tz('America/New_York').format('%F %T')" } } },
        { "id": "e5", "type": "expression", "props": { "data": { "key": "order.lines", "value": "map(order.line, d(#.on, 'America/New_York').timestamp())" } } },
        { "id": "e6", "type": "expression", "props": { "data": { "key": "line.fixed", "value": "d(line.on, 'America/New_York').timestamp()" } } },
        { "id": "e7", "type": "expression", "props": { "data": { "key": "line.year", "value": "line.on.year()" } } },
        { "id": "e8", "type": "expression", "props": { "data": { "key": "order.both", "value": "order.due.year() + d(order.due, 'America/New_York').timestamp()" } } },
        { "id": "e9", "type": "expression", "props": { "data": { "key": "order.late", "value": "map(order.line, #.on.isAfter(order.due) ? #.on.timestamp() : 0)" } } }
    ] });
    let inputs = [
        json!({ "order": { "due": "2024-03-01", "zone": "Asia/Tokyo", "line": [ { "on": "2024-07-01" }, { "on": "2024-07-02 10:30:00" } ] } }),
        json!({ "order": { "due": "2024-03-01T10:00:00Z", "zone": "Europe/Berlin", "line": [] } }),
        json!({ "order": { "due": "2024-12-31 23:30:00", "zone": "America/New_York", "line": [ { "on": "2024-07-01T00:00:00+02:00" } ] } }),
    ];
    let mismatches = Policies::mismatches("zoned dates", doc, &inputs);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn policy_dates_match_when_other_values_follow_them() {
    let expression = |id: &str, key: &str, value: &str| json!({ "id": id, "type": "expression", "props": { "data": { "key": key, "value": value } } });
    let property = |id: &str, name: &str, kind: &str| json!({ "id": id, "name": name, "type": kind, "array": false, "optional": false });
    let blocks = |guarded: bool, last: Vec<Value>| {
        let mut all = vec![
            json!({ "id": "m1", "type": "dataModel", "props": { "data": { "name": "order", "properties": [
                json!({ "id": "p1", "name": "due", "type": "date", "array": false, "optional": true }), property("p2", "amount", "number"), property("p3", "held", "boolean")
            ] } } }),
            expression(
                "e1",
                "order.days",
                "order.amount <= 0 ? 0 : max([d().diff(order.due, 'day'), 0])",
            ),
            expression("e2", "order.open", "order.held or order.days > 30"),
            expression(
                "e3",
                "order.year",
                match guarded {
                    true => "order.amount > 0 ? order.due.year() + order.amount : 0",
                    false => "order.due.year() + order.amount",
                },
            ),
            expression(
                "e4",
                "order.late",
                match guarded {
                    true => {
                        "order.amount > 0 and order.due.isBefore(d('2024-06-01')) ? 'late' : 'due'"
                    }
                    false => "order.due.isBefore(d('2024-06-01')) ? 'late' : 'due'",
                },
            ),
        ];
        all.extend(last);
        json!({ "blocks": all })
    };
    let inputs: Vec<Value> = [
        ("2024-03-01", 10, true),
        ("2024-03-01", -1, false),
        ("2024-02-30", 10, false),
        ("2024-07-01T10:00:00Z", 10, false),
        ("2024-07-01 23:30:00", 0, true),
        ("2024-07-01T00:00:00+05:30", 3, false),
        ("2024-03-10 02:30", 3, false),
        ("20240301", 3, false),
        ("2024", 3, false),
        ("UTC", 3, false),
        ("", 3, false),
    ]
    .into_iter()
    .map(|(due, amount, held)| json!({ "order": { "due": due, "amount": amount, "held": held } }))
    .collect();
    let clean: Vec<Value> = inputs
        .iter()
        .filter(|input| {
            input["order"]["due"]
                .as_str()
                .is_some_and(|due| due.len() >= 10 && due != "2024-02-30")
        })
        .cloned()
        .collect();
    let empty = [
        json!({ "order": { "amount": 0, "held": true } }),
        json!({ "order": { "amount": -2, "held": false } }),
        json!({ "order": { "amount": 0, "held": false } }),
    ];
    let optional: Vec<Value> = clean.iter().chain(&empty).cloned().collect();
    let sets = [(false, &inputs), (false, &clean), (true, &optional)];
    let mut mismatches = Vec::new();
    for (guarded, inputs) in sets {
        mismatches.extend(Policies::mismatches(
            "dates",
            blocks(guarded, vec![]),
            inputs,
        ));
    }
    for value in [
        "order.due",
        "string(order.due)",
        "order.due == '2024-03-01'",
        "order.held ? order.due : order.late",
        "[order.due, order.late]",
        "`due ${order.due}`",
        "d(order.due, 'Asia/Tokyo').timestamp()",
        "string(order.due ?? 'none')",
        "string(order.due ?? order.late)",
        "(order.due ?? order.late) == '2024-03-01'",
        "string(order.held ? order.due : order.late)",
        "string(order.held ? order.late : order.due)",
        "(order.held ? order.due : order.late) == '2024-03-01'",
        "(order.held ? order.due : 'x') + '!'",
        "string(order.amount > 5 ? order.due : (order.held ? order.late : order.due))",
        "d(order.due ?? '2020-01-01', 'Asia/Tokyo').timestamp()",
        "d(order.held ? order.due : '2020-01-01', 'Asia/Tokyo').timestamp()",
        "order.held and order.due == '2024-03-01'",
        "[order.due ?? 'x', order.held ? order.due : 'y']",
        "{ a: order.due ?? 'x', b: order.held ? order.due : 'y' }",
        "order.due.year() > 2000 ? string(order.due) : 'old'",
        "order.held ? string(order.due) : string(order.due.year())",
        "order.due in ['2024-03-01', '2024']",
        "type(order.due ?? 'x')",
        "len(string(order.due ?? ''))",
        "order.due < '2024-06-01'",
        "order.due >= order.late",
        "'2024-06-01' > order.due",
        "order.due < d('2024-06-01')",
        "order.due <= order.due",
        "order.due < '2024-06-01' ? order.due : 'x'",
        "(order.due ?? '2024-01-01') < '2024-06-01'",
        "(order.held ? order.due : '2024-01-01') < '2024-06-01'",
        "(order.held ? order.due : order.late) < order.due",
        "(order.due ?? order.late) >= (order.held ? 'zzz' : order.due)",
        "order.due < d('2024-06-01') and string(order.due) < '2024-03-05'",
        "order.due > order.amount",
        "order.due in [d('2024-01-01')..d('2024-06-01')]",
    ] {
        for (guarded, inputs) in sets {
            let doc = blocks(guarded, vec![expression("e5", "order.read", value)]);
            mismatches.extend(Policies::mismatches(value, doc, inputs));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn policy_optional_dates_match_when_they_have_a_default() {
    let expression = |id: &str, key: &str, value: &str| json!({ "id": id, "type": "expression", "props": { "data": { "key": key, "value": value } } });
    let model = |id: &str, name: &str, properties: Vec<Value>| json!({ "id": id, "type": "dataModel", "props": { "data": { "name": name, "properties": properties } } });
    let until =
        json!({ "id": "p1", "name": "until", "type": "date", "array": false, "optional": true });
    let flag =
        json!({ "id": "p2", "name": "held", "type": "boolean", "array": false, "optional": false });
    let passes = json!({ "id": "p3", "name": "pass", "type": "relationship", "target": "pass", "array": true, "optional": false });
    let blocks = |last: Vec<Value>| {
        let mut all = vec![
            model(
                "m1",
                "card",
                vec![until.clone(), flag.clone(), passes.clone()],
            ),
            model("m2", "pass", vec![until.clone(), flag.clone()]),
            expression("e1", "card.valid", "(card.until ?? d('9999-12-31')) >= d()"),
            expression("e2", "card.open", "card.valid and not card.held"),
            expression("e3", "pass.late", "(pass.until ?? d('2020-01-01')) < d()"),
            expression("e4", "pass.ok", "not pass.held and not pass.late"),
            expression("e5", "card.usable", "count(card.pass, #.ok)"),
            expression(
                "e6",
                "card.same",
                "some(card.pass, (#.until ?? d('2020-01-01')) <= (card.until ?? d()))",
            ),
        ];
        all.extend(last);
        json!({ "blocks": all })
    };
    let dates = [
        "2099-03-01",
        "2020-01-01",
        "2020-01-01T00:00:00Z",
        "2024-07-01T00:00:00+05:30",
        "2024-03-10 02:30",
        "2024-02-30",
        "",
    ];
    let mut cards: Vec<Value> = vec![json!({ "held": false, "pass": [] })];
    for (at, date) in dates.iter().enumerate() {
        let next = dates[(at + 1) % 5];
        cards.push(json!({ "until": date, "held": at % 2 == 0, "pass": [
            { "held": false }, { "until": next, "held": false }, { "until": dates[at % 5], "held": true },
        ] }));
    }
    let inputs: Vec<Value> = cards
        .into_iter()
        .map(|card| json!({ "card": card }))
        .collect();
    let typed = &inputs[..inputs.len() - 1];
    let mut mismatches = Policies::mismatches("optional dates", blocks(vec![]), typed);
    for value in [
        "card.until ?? 'none'",
        "card.until ?? d('2020-01-01')",
        "(card.until ?? d('2020-01-01')) == '2020-01-01'",
        "(card.until ?? d('2020-01-01')) < '2024-06-01'",
        "(card.until ?? '2020-01-01') < d()",
        "(card.held ? card.until : d()) ?? 'x'",
        "[card.until ?? d('2020-01-01')]",
        "string(card.until ?? 'none')",
        "(card.until ?? d('2020-01-01')) in ['2020-01-01', '2099-03-01']",
        "d(card.until ?? '2020-01-01', 'Asia/Tokyo').timestamp()",
        "len(card.until ?? '')",
        "(card.until ?? 'a') + 'b'",
        "(card.until ?? 'a') + (card.until ?? 'b')",
        "card.held ? card.until + card.until : 'x'",
        "(card.until ?? 'a') in { '2020-01-01': 1, '2024-03-10 02:30': 2 }",
        "(card.until ?? 'a') == (card.held ? card.until : '2020-01-01')",
    ] {
        for inputs in [&inputs[..], typed] {
            let doc = blocks(vec![expression("e7", "card.read", value)]);
            mismatches.extend(Policies::mismatches(value, doc, inputs));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn policy_closures_over_untyped_fields_match_by_row() {
    let expression = |id: &str, key: &str, value: &str| json!({ "id": id, "type": "expression", "props": { "data": { "key": key, "value": value } } });
    let field = |id: &str, name: &str, kind: &str, array: bool| json!({ "id": id, "name": name, "type": kind, "array": array, "optional": true });
    let many = |id: &str, name: &str| json!({ "id": id, "name": name, "type": "relationship", "target": name, "array": true, "optional": true });
    let model = |id: &str, name: &str, properties: Vec<Value>| json!({ "id": id, "type": "dataModel", "props": { "data": { "name": name, "properties": properties } } });
    let part = |at: usize| {
        let all = [
            (
                "extra",
                json!({ "deep": { "code": at }, "list": [at, "x"] }),
            ),
            ("note", json!(["b", "a", ""][at % 3])),
            ("on", json!(["2024-03-01", "2024-07-01T10:00:00Z"][at % 2])),
            (
                "rates",
                json!((0..at % 3).map(|n| n as f64 + 0.5).collect::<Vec<_>>()),
            ),
            (
                "screw",
                json!((0..at % 4)
                    .map(|n| json!({ "size": n }))
                    .collect::<Vec<_>>()),
            ),
            ("size", json!([2.0, -0.0, 0.25, 99999999999.0][at % 4])),
            ("tags", json!(["a", "b", "c"][..at % 4])),
        ];
        let drop = match at % 7 {
            0 => "note",
            3 => "rates",
            5 => "size",
            _ => "",
        };
        all.into_iter()
            .filter(|(key, _)| *key != drop)
            .map(|(key, value)| (key.to_string(), value))
            .collect::<serde_json::Map<_, _>>()
    };
    let inputs: Vec<Value> = (0..40)
        .map(|row| {
            let lines: Vec<Value> = (0..row % 4)
                .map(|item| json!({ "part": (0..(row + item) % 5).map(|at| part(1 + (row + at) * usize::from(at > 0))).collect::<Vec<_>>(), "qty": item }))
                .collect();
            json!({ "order": { "line": lines, "part": (0..row % 3).map(|at| part(1 + (row + at) * usize::from(at > 0))).collect::<Vec<_>>() } })
        })
        .collect();
    let reads = [
        "map({}, #.size ?? 'none')",
        "map({}, #.note ?? 1)",
        "count({}, (#.size ?? 5) > 1)",
        "some({}, (#.note ?? 'z') in ['a', 'z'])",
        "map({}, len(#.tags ?? []))",
        "sum(map({}, sum(#.rates ?? [])))",
        "count({}, 'b' in (#.tags ?? []))",
        "flatMap({}, #.rates ?? [])",
        "map({}, #.tags)",
        "sum(map({}, sum(map(#.screw ?? [], #.size))))",
        "count({}, some(#.screw ?? [], #.size > 1))",
        "map({}, map(#.screw ?? [], #.size))",
        "map(filter({}, (#.size ?? 0) > 1), #.note ?? '')",
        "map({}, #.extra.deep.code)",
        "map({}, #.extra.list[1])",
        "map({}, #.extra)",
        "map({}, #.on)",
        "map({}, d(#.on).year())",
        "map({}, string(#.size ?? 0))",
        "filter({}, len(#.tags ?? []) > 1)",
        "sum(map({}, #.size))",
        "map({}, #.note + '!')",
    ];
    let properties = vec![
        field("p4", "size", "number", false),
        field("p5", "note", "string", false),
        field("p6", "on", "date", false),
        field("p7", "rates", "number", true),
        field("p8", "tags", "string", true),
        many("p9", "screw"),
    ];
    let mut mismatches = Vec::new();
    for read in reads {
        for (key, list) in [
            ("line.read", "line.part"),
            ("line.read", "order.part"),
            ("order.read", "order.part"),
        ] {
            let value = read.replace("{}", list);
            let doc = json!({ "blocks": [
                model("m1", "order", vec![many("p1", "line"), many("p2", "part")]),
                model("m2", "line", vec![many("p3", "part"), field("p0", "qty", "number", false)]),
                model("m3", "part", properties.clone()),
                model("m4", "screw", vec![field("p10", "size", "number", false)]),
                expression("e1", key, &value),
                expression("e2", "line.size", "len(line.part ?? [])"),
            ] });
            mismatches.extend(Policies::mismatches(&value, doc, &inputs));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn policy_closures_over_collected_objects_match_by_row() {
    let expression = |id: &str, key: &str, value: &str| json!({ "id": id, "type": "expression", "props": { "data": { "key": key, "value": value } } });
    let field = |id: &str, name: &str, kind: &str| json!({ "id": id, "name": name, "type": kind, "array": false, "optional": false });
    let table = |cells: &[(&str, &str)]| {
        let rules: Vec<Value> = cells
            .iter()
            .map(|(test, cell)| json!({ "i1": test, "o1": cell }))
            .collect();
        json!({ "id": "dt", "type": "decisionTable", "props": { "data": {
            "hitPolicy": "collect",
            "inputs": [ { "id": "i1", "name": "", "field": "order.amount" } ],
            "outputs": [ { "id": "o1", "name": "", "field": "order.hits[]" } ],
            "rules": rules,
        } } })
    };
    let tables = [
        table(&[
            ("> 2", "{code: 'a', w: 30}"),
            ("> 5", "{code: 'b', w: 10}"),
            ("", "{code: order.kind, w: order.amount * 2}"),
        ]),
        table(&[
            ("> 1", "{code: 'a', w: 30, deep: {a: order.amount}}"),
            ("> 4", "{code: 'b', w: null}"),
            ("> 6", "{code: order.kind, on: true}"),
            (
                "< 3",
                "{code: 'c', w: 0.5, deep: {a: 1}, tags: ['x', order.kind]}",
            ),
        ]),
        table(&[
            ("> 3", "{code: 'a', w: 1}"),
            ("> 5", "'text'"),
            ("< 2", "5"),
        ]),
    ];
    let reads = [
        "map(order.hits, #.code ?? 'none')",
        "sum(map(order.hits, #.w ?? 0))",
        "count(order.hits, (#.w ?? 0) > 1)",
        "map(filter(order.hits, (#.w ?? 0) > 0.5), #.code)",
        "map(order.hits, #.deep.a ?? 0)",
        "some(order.hits, #.code in ['a', 'x'])",
        "map(order.hits, len(#.tags ?? []))",
        "sum(map(order.hits ?? [], #.w ?? 0))",
        "len(order.hits) > 1 ? map(order.hits, #.w ?? 0) : order.hits",
        "map(order.hits, #)",
    ];
    let inputs: Vec<Value> = (0..40)
        .map(|row| json!({ "order": { "amount": row % 9, "kind": (["x", "y", "a"][row % 3]) } }))
        .collect();
    let mut mismatches = Vec::new();
    for (at, table) in tables.iter().enumerate() {
        for read in reads {
            let doc = json!({ "blocks": [
                { "id": "m1", "type": "dataModel", "props": { "data": { "name": "order", "properties": [
                    field("p1", "amount", "number"), field("p2", "kind", "string")
                ] } } },
                table,
                expression("e1", "order.read", read),
            ] });
            let label = format!("{read} on table {at}");
            mismatches.extend(Policies::mismatches(&label, doc, &inputs));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn policy_calls_over_lists_match_by_row() {
    let expression = |id: &str, key: &str, value: &str| json!({ "id": id, "type": "expression", "props": { "data": { "key": key, "value": value } } });
    let field = |id: &str, name: &str, kind: &str| json!({ "id": id, "name": name, "type": kind, "array": false, "optional": false });
    let many = |id: &str, name: &str| json!({ "id": id, "name": name, "type": "relationship", "target": name, "array": true, "optional": true });
    let model = |id: &str, name: &str, properties: Vec<Value>| json!({ "id": id, "type": "dataModel", "props": { "data": { "name": name, "properties": properties } } });
    let part = |at: usize| json!({ "size": ([2.0, 0.25, -3.0, 99999999999.0][at % 4]), "tag": (["b", "a", "c"][at % 3]) });
    let inputs: Vec<Value> = (0..40)
        .map(|row| {
            let lines: Vec<Value> = (0..row % 4)
                .map(|item| match (row + item) % 5 {
                    4 if item > 0 => json!({ "qty": item, "label": "b" }),
                    size => json!({ "qty": item, "label": (["a", "b"][item % 2]), "part": (0..size).map(|at| part(row + at)).collect::<Vec<_>>() }),
                })
                .collect();
            json!({ "order": { "line": lines } })
        })
        .collect();
    let blocks = |reader: Value| {
        json!({ "blocks": [
            model("m1", "order", vec![many("p1", "line")]),
            model("m2", "line", vec![field("p2", "qty", "number"), field("p3", "label", "string"), many("p4", "part")]),
            model("m3", "part", vec![field("p5", "size", "number"), field("p6", "tag", "string")]),
            expression("e1", "order.sizes", "map(order.line, #.qty)"),
            expression("e2", "order.labels", "map(order.line, #.label)"),
            expression("e3", "line.sizes", "map(line.part ?? [], #.size)"),
            expression("e4", "line.heavy", "count(line.part ?? [], #.size > 1)"),
            expression("e5", "line.double", "line.qty * 2"),
            reader,
        ] })
    };
    let numbers = ["len", "sum", "max", "min", "avg", "median", "mode", "type"];
    let mut reads: Vec<String> = Vec::new();
    for list in ["order.sizes", "line.sizes"] {
        reads.extend(numbers.map(|call| format!("len({list}) > 0 ? {call}({list}) : 0")));
        reads.extend(["len", "sum"].map(|call| format!("{call}({list} ?? [])")));
        reads.push(format!("contains({list}, 2)"));
        reads.push(format!("len({list})"));
        reads.push(list.to_string());
    }
    for list in ["order.labels", "line.part", "order.line"] {
        reads.push(format!("len({list} ?? [])"));
        reads.push(format!("type({list})"));
    }
    reads.push("contains(order.labels, 'b')".to_string());
    reads.push("len(order.labels)".to_string());
    reads.push("line.part == null ? 0 : len(line.part)".to_string());
    let mut mismatches = Vec::new();
    for read in &reads {
        let doc = blocks(expression("e6", "line.read", read));
        mismatches.extend(Policies::mismatches(read, doc, &inputs));
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn policy_lists_inside_members_match_by_row() {
    let field = |id: &str, name: &str, kind: &str, optional: bool| json!({ "id": id, "name": name, "type": kind, "array": false, "optional": optional });
    let many = |id: &str, name: &str| json!({ "id": id, "name": name, "type": "relationship", "target": name, "array": true, "optional": false });
    let model = |id: &str, name: &str, properties: Vec<Value>| json!({ "id": id, "type": "dataModel", "props": { "data": { "name": name, "properties": properties } } });
    let expression = |id: &str, key: &str, value: &str| json!({ "id": id, "type": "expression", "props": { "data": { "key": key, "value": value } } });
    let doc = json!({ "blocks": [
        model("m1", "firm", vec![field("p1", "since", "date", false), many("p2", "staff")]),
        model("m2", "staff", vec![field("p3", "pay", "number", false), many("p4", "kin")]),
        model("m3", "kin", vec![
            field("p5", "born", "date", false),
            field("p6", "kind", "string", true),
            field("p7", "share", "number", true),
        ]),
        expression("e1", "staff.young", "count(staff.kin, d().diff(#.born, 'year') < 26)"),
        expression("e2", "staff.child", "some(staff.kin, (#.kind ?? 'none') == 'child')"),
        expression("e3", "staff.years", "map(staff.kin, #.born.year())"),
        expression("e4", "staff.zoned", "map(staff.kin, d(#.born, 'America/New_York').timestamp())"),
        expression("e5", "staff.shares", "sum(map(staff.kin, #.share ?? 0))"),
        expression("e6", "staff.size", "len(staff.kin)"),
        expression("e7", "staff.older", "count(staff.kin, #.born.isBefore('2000-01-01'))"),
        expression("e8", "firm.all", "sum(map(firm.staff, #.shares))"),
        expression("e9", "firm.kin", "sum(map(filter(firm.staff, #.child), #.size))"),
        expression("e10", "firm.age", "d().diff(firm.since, 'year')"),
    ] });
    let mut whole = doc.clone();
    whole["blocks"]
        .as_array_mut()
        .unwrap()
        .push(expression("e11", "staff.copy", "staff.kin"));
    let inputs = [
        json!({ "firm": { "since": "2010-05-01", "staff": [
            { "pay": 10, "kin": [
                { "born": "2015-02-01", "kind": "child", "share": 1.5, "extra": { "a": 1 } },
                { "born": "1990-07-01T10:00:00Z" },
                { "born": "2001-07-01 23:30:00" },
            ] },
            { "pay": 20, "kin": [] },
            { "pay": 30, "kin": [{ "born": "1999-12-31", "kind": "spouse", "share": 0.25 }] },
        ] } }),
        json!({ "firm": { "since": "not a date", "staff": [] } }),
        json!({ "firm": { "since": "2024-02-29", "staff": [] } }),
        json!({ "firm": { "since": "2020-01-01", "staff": [{ "pay": 1, "kin": [{ "born": "soon" }] }] } }),
        json!({ "firm": { "since": "2020-01-01", "staff": [{ "pay": 1 }, { "pay": 2, "kin": [] }] } }),
        json!({ "firm": { "since": "2021-01-01T00:00:00+05:00", "staff": [
            { "pay": 5, "kin": [{ "born": "2004-01-01", "kind": "child" }] },
        ] } }),
    ];
    let mut mismatches = Policies::mismatches("nested lists", doc, &inputs);
    mismatches.extend(Policies::mismatches(
        "nested lists read whole",
        whole,
        &inputs,
    ));
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn policy_totals_of_wide_numbers_match_by_row() {
    let expression = |id: &str, key: &str, value: &str| json!({ "id": id, "type": "expression", "props": { "data": { "key": key, "value": value } } });
    let property = |id: &str, name: &str, kind: &str| json!({ "id": id, "name": name, "type": kind, "array": false, "optional": true });
    let doc = json!({ "blocks": [
        { "id": "m1", "type": "dataModel", "props": { "data": { "name": "cart", "properties": [
            { "id": "p1", "name": "item", "type": "relationship", "target": "item", "array": true, "optional": false }
        ] } } },
        { "id": "m2", "type": "dataModel", "props": { "data": { "name": "item", "properties": [
            property("p2", "price", "number"), property("p3", "qty", "number"), property("p4", "on", "boolean"), property("p5", "part", "number")
        ] } } },
        expression("e1", "item.total", "(item.price ?? 0) * (item.qty ?? 1) / (item.part ?? 1)"),
        expression("e2", "cart.sum", "sum(map(cart.item, #.total))"),
        expression("e3", "cart.kept", "sum(map(filter(cart.item, #.on ?? false), #.total))"),
        expression("e4", "cart.over", "sum(map(filter(cart.item, #.total > 1), #.total))"),
        expression("e5", "cart.top", "len(cart.item) == 0 ? 0 : max(map(cart.item, #.total))"),
        expression("e6", "cart.low", "len(cart.item) == 0 ? 0 : min(map(cart.item, #.total))"),
        expression("e7", "cart.mean", "len(cart.item) == 0 ? 0 : avg(map(cart.item, #.total))"),
        expression("e8", "cart.half", "sum(map(cart.item, #.total / 2))"),
        expression("e9", "cart.given", "sum(map(cart.item, #.price ?? 0.5))"),
        expression("e10", "cart.big", "some(cart.item, #.total >= 2.5)"),
    ] });
    let inputs = [
        json!({ "cart": { "item": [
            { "price": 19.99, "qty": 3, "on": true, "part": 7 },
            { "price": 0.1, "qty": 0.2, "on": false, "part": 3 },
        ] } }),
        json!({ "cart": { "item": [] } }),
        json!({ "cart": { "item": [
            { "price": 1.5, "qty": 2, "on": true },
            { "price": -1.5, "qty": 2, "on": true },
        ] } }),
        json!({ "cart": { "item": [{ "price": 0, "qty": 1, "on": true, "part": 3 }] } }),
        json!({ "cart": { "item": [
            { "qty": 2, "on": true, "part": 3 },
            { "price": 10, "on": false, "part": 3 },
            { "price": 20, "on": true, "part": 6 },
        ] } }),
        json!({ "cart": { "item": [
            { "price": 9007199254740993i64, "qty": 9007199254740993i64, "on": true },
            { "price": 1, "qty": 1, "on": true },
        ] } }),
        json!({ "cart": { "item": [
            { "price": 9007199254740993i64, "qty": 1000000, "on": true, "part": 1 },
            { "price": 9007199254740993i64, "qty": 1000000, "on": true, "part": 3 },
        ] } }),
        json!({ "cart": { "item": [
            { "price": 2.5, "qty": 1, "on": true, "part": 1 },
            { "price": 7.5, "qty": 1, "on": true, "part": 3 },
            { "price": 5, "qty": 1, "on": false, "part": 2 },
        ] } }),
    ];
    let mismatches = Policies::mismatches("wide totals", doc, &inputs);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn policy_columnar_entities_keep_field_order() {
    let inputs = [
        json!({ "customer": { "companies": [ { "revenue": 5 }, { "revenue": 50 } ] } }),
        json!({ "customer": { "companies": [ { "revenue": 20 } ] } }),
    ];
    let mismatches: Vec<String> = [false, true]
        .into_iter()
        .flat_map(|nested| {
            let mut blocks = vec![
                json!({ "id": "dm-customer", "type": "dataModel", "props": { "data": {
                    "name": "customer",
                    "properties": [ { "id": "p1", "name": "companies", "type": "relationship", "target": "company", "array": true, "optional": false } ]
                } } }),
                json!({ "id": "dm-company", "type": "dataModel", "props": { "data": {
                    "name": "company",
                    "properties": [ { "id": "p2", "name": "revenue", "type": "number", "array": false, "optional": false } ]
                } } }),
                json!({ "id": "e1", "type": "expression", "props": { "data": { "key": "company.meta.big", "value": "company.revenue > 10" } } }),
                json!({ "id": "e2", "type": "expression", "props": { "data": { "key": "company.flag", "value": "company.meta.big ? 'y' : 'n'" } } }),
                json!({ "id": "k1", "type": "expression", "props": { "data": { "key": "customer.keys", "value": "map(customer.companies, keys(#))" } } }),
            ];
            if nested {
                blocks.push(json!({ "id": "e3", "type": "expression", "props": { "data": { "key": "customer.info.count", "value": "len(customer.companies)" } } }));
                blocks.push(json!({ "id": "e4", "type": "expression", "props": { "data": { "key": "customer.info.first", "value": "customer.info.count > 0" } } }));
            }
            Policies::mismatches(&format!("key order nested={nested}"), json!({ "blocks": blocks }), &inputs)
        })
        .collect();
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn policy_collects_in_output_order() {
    let ws = Policies::workspace(json!({ "blocks": [
        { "id": "dm", "type": "dataModel", "props": { "data": {
            "name": "order",
            "properties": [ { "id": "p1", "name": "amount", "type": "number", "array": false, "optional": false } ]
        } } },
        { "id": "dt", "type": "decisionTable", "props": { "data": {
            "inputs": [ { "id": "i1", "name": "", "field": "order.amount" } ],
            "outputs": [
                { "id": "o1", "name": "", "field": "order.a[]" },
                { "id": "o2", "name": "", "field": "order.b[]" },
                { "id": "o3", "name": "", "field": "order.c[]" },
                { "id": "o4", "name": "", "field": "order.d[]" },
                { "id": "o5", "name": "", "field": "order.e[]" }
            ],
            "rules": [ { "i1": "", "o1": "1", "o2": "2", "o3": "3", "o4": "4", "o5": "5" } ]
        } } }
    ] }));
    let request = Policies::request(&json!({ "order": { "amount": 1 } }), true);
    let writes = |result: EvaluationResult| -> Vec<String> {
        let trace = serde_json::to_value(&result.trace).unwrap();
        trace["executions"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|execution| execution["writes"].as_array().into_iter().flatten())
            .filter_map(|write| write["path"].as_str())
            .map(|path| match path.starts_with('/') {
                true => path.to_string(),
                false => format!("/{}", path.replace('.', "/")),
            })
            .collect()
    };
    let ordered = || {
        let result = ws
            .evaluate_pinned(&request, &crate::support::Clock::options())
            .unwrap();
        serde_json::to_string(&result.output).unwrap()
    };
    let output = ordered();
    let log = writes(
        ws.enhance_trace_pinned(&request, &crate::support::Clock::options())
            .unwrap(),
    );
    assert_eq!(
        log,
        ["/order/a", "/order/b", "/order/c", "/order/d", "/order/e"]
    );
    let driven = || Policies::request(&json!({ "order": { "amount": 1 } }), true);
    let mut driver_log = writes(
        ws.enhance_trace_with_driver(&driven(), crate::support::Clock::now())
            .unwrap(),
    );
    driver_log.sort();
    assert_eq!(driver_log, log);
    assert_eq!(
        Policies::outcome(ws.evaluate_with_driver(&driven(), crate::support::Clock::now()))
            .unwrap(),
        serde_json::from_str::<Value>(&output).unwrap()
    );
    for run in 0..32 {
        assert_eq!(ordered(), output, "run {run}: output order");
        assert_eq!(
            writes(
                ws.enhance_trace_pinned(&request, &crate::support::Clock::options())
                    .unwrap()
            ),
            log,
            "run {run}: write log order"
        );
    }
}

#[tokio::test]
async fn sub_decisions_reuse_stripped_functions() {
    let loader = Arc::new(zen_engine::loader::MemoryLoader::default());
    loader.add("child", Stripped::primed());
    let graph = Graphs::chain(vec![
        json!({ "id": "d", "name": "d", "type": "decisionNode", "content": { "key": "child" } }),
    ]);
    let mut parent = Graphs::decision(&graph).with_loader(loader);
    parent.compile();
    let input = Variable::from(json!({ "x": 1 }));
    let top = Graphs::text(
        Decision::from(Arc::new(Stripped::primed()))
            .latest()
            .evaluate_with_opts(input.clone(), crate::support::Clock::options())
            .await,
    );
    assert!(
        top.contains("cache"),
        "top-level function must use the stripped cache: {top}"
    );
    let single = Graphs::text(
        parent
            .evaluate_with_opts(input.clone(), crate::support::Clock::options())
            .await,
    );
    let batch: Vec<String> = parent
        .evaluate_batch(&[input.clone(), input], crate::support::Clock::options())
        .await
        .into_iter()
        .map(Graphs::text)
        .collect();
    assert!(
        single.contains("cache") && batch.iter().all(|row| row.contains("cache")),
        "sub-decision re-stripped the source: single {single} batch {batch:?}"
    );
}
