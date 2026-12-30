use serde_json::{json, Value};
use std::sync::Arc;
use zen_engine::{
    compiled::Program,
    context::{parse_instant, parse_timezone, Timezone},
    loader::MemoryLoader,
    model::DecisionContent,
    DecisionEngine, EvaluationOptions,
};

struct Replay(Program);
impl Replay {
    async fn new(documents: Value) -> Self {
        let loader = Arc::new(MemoryLoader::default());
        for (key, document) in documents.as_object().unwrap() {
            let document: DecisionContent = serde_json::from_value(document.clone()).unwrap();
            loader.add(key.as_str(), document);
        }
        let engine = DecisionEngine::default().with_loader(loader);
        Self(engine.prepare("main", &[]).await.unwrap())
    }

    fn graph(nodes: &[(&str, Value)]) -> Value {
        let id = |i: usize| format!("n{i}");
        let ends = |kind: &str| json!({"type": kind});
        let mut all = vec![ends("inputNode")];
        all.extend(
            nodes
                .iter()
                .map(|(kind, content)| json!({"type": kind, "content": content})),
        );
        all.push(ends("outputNode"));
        for (i, node) in all.iter_mut().enumerate() {
            node["id"] = json!(id(i));
            node["name"] = json!(id(i));
        }
        let edges = (1..all.len())
            .map(|i| json!({"id": format!("e{i}"), "sourceId": id(i - 1), "targetId": id(i)}));
        json!({"contentType": "application/vnd.gorules.decision", "edges": edges.collect::<Vec<_>>(), "nodes": all})
    }

    fn assign(pass: bool, fields: &[(&str, &str)]) -> (&'static str, Value) {
        let fields = fields
            .iter()
            .map(|(key, value)| json!({"id": key, "key": key, "value": value}));
        let content = json!({"passThrough": pass, "expressions": fields.collect::<Vec<_>>()});
        ("expressionNode", content)
    }

    fn options(zone: Timezone) -> EvaluationOptions {
        EvaluationOptions {
            now: Some("2024-03-31T00:30:00Z".parse().unwrap()),
            timezone: Some(zone),
            seed: Some(u64::MAX - 1),
            ..Default::default()
        }
    }

    async fn check(&self, rows: &[Value], zone: Timezone) -> Vec<Value> {
        let options = Self::options(zone);
        let mut run = self.0.session();
        run.run(rows, options).await;
        let batch: Vec<_> = (0..rows.len())
            .map(|r| json!(run.result(r).map_err(|e| e.to_string()).unwrap()))
            .collect();
        for (i, row) in rows.iter().enumerate() {
            for trace in [false, true] {
                let seed = options.seed.map(|seed| seed.wrapping_add(i as u64));
                let options = EvaluationOptions {
                    trace,
                    seed,
                    ..options
                };
                let alone = self.0.evaluate(row.into(), options).await.unwrap();
                assert_eq!(batch[i], json!(alone.result), "row {i} trace {trace}");
            }
        }
        batch
    }

    async fn repeat_from_trace(&self, rows: &[Value], given: EvaluationOptions) -> Vec<Value> {
        let text = |trace: &Value, key: &str| trace[key].as_str().unwrap().to_owned();
        let traced = EvaluationOptions {
            trace: true,
            ..given
        };
        let mut run = self.0.session();
        run.run(rows, traced).await;
        let mut heads = vec![];
        for (i, row) in rows.iter().enumerate() {
            let result = json!(run.result(i).map_err(|e| e.to_string()).unwrap());
            let trace = json!(run.trace(i).unwrap());
            assert_eq!(trace["engine"], zen_engine::ENGINE_VERSION);
            let options = EvaluationOptions {
                now: Some(parse_instant(&text(&trace, "at")).unwrap()),
                timezone: Some(parse_timezone(&text(&trace, "timezone")).unwrap()),
                seed: Some(text(&trace, "seed").parse().unwrap()),
                ..Default::default()
            };
            let again = self.0.evaluate(row.into(), options).await.unwrap();
            assert_eq!(result, json!(again.result));
            heads.push(json!([trace["at"], trace["timezone"], trace["seed"]]));
        }
        heads
    }
}

#[tokio::test]
async fn a_trace_says_how_to_repeat_the_evaluation() {
    let drawn = "export const handler = async (input) => ({ ...input, r: Math.random() });";
    let draws = [("a", "rand(1000000)"), ("t", "d().timestamp()")];
    let graph = Replay::new(json!({"main": Replay::graph(&[
        Replay::assign(true, &draws),
        ("functionNode", json!({"source": drawn})),
        ("functionNode", json!("const handler = (input) => ({ ...input, v1: Math.random() });")),
        Replay::assign(true, &[("b", "rand(1000000)"), ("h", "d('2024-07-01').timestamp()")]),
    ])}));
    let block = |key: &str, value: &str| json!({"id": key, "type": "expression", "props": {"data": {"key": key, "value": value}}});
    let property = json!({"id": "p", "name": "day", "type": "date"});
    let policy = Replay::new(json!({"main": {
        "contentType": "application/vnd.gorules.policy",
        "blocks": [
            json!({"id": "m", "type": "dataModel", "props": {"data": {"name": "person", "properties": [property]}}}),
            block("person.r", "rand(1000000)"),
            block("person.t", "d().timestamp()"),
        ],
    }}));
    let rows = vec![json!({"person": {"day": "2024-07-01"}}); 5];
    for replay in [graph.await, policy.await] {
        let free = replay.repeat_from_trace(&rows, Default::default()).await;
        let next = replay.repeat_from_trace(&rows, Default::default()).await;
        assert_ne!(free[0][2], next[0][2]);
        let given = Replay::options(Timezone::Europe__Berlin);
        let heads = replay.repeat_from_trace(&rows, given).await;
        let seeds = [
            "18446744073709551614",
            "18446744073709551615",
            "0",
            "1",
            "2",
        ];
        for (head, seed) in heads.iter().zip(seeds) {
            assert_eq!(
                *head,
                json!(["2024-03-31T00:30:00Z", "Europe/Berlin", seed])
            );
        }
    }
}

#[tokio::test]
async fn a_row_alone_repeats_its_place_in_a_batch() {
    let draws = ("a", "rand(1000000)");
    let looped = |key: &str, field: &str| {
        let content = json!({"key": key, "executionMode": "loop", "inputField": field, "outputPath": field, "passThrough": true});
        ("decisionNode", content)
    };
    let v2 = "export const handler = async (input) => ({ ...input, now: Date.now(), at: new Date(), text: typeof Date(), is: new Date(0) instanceof Date, r: Math.random() });";
    let imported = "import zen from 'zen'; export const handler = async (input) => ({ ...input, e: zen.evaluateExpression('[rand(1000000), d().timestamp(), d(\"2024-07-01\").timestamp()]', {}), u: zen.evaluateUnaryExpression('> 5', { $: 6 }) });";
    let v1 = "const handler = (input, { dayjs }) => ({ ...input, day: dayjs().valueOf(), v1: Math.random() });";
    let replay = Replay::new(json!({
        "main": Replay::graph(&[
            Replay::assign(true, &[draws, ("b", "map(items, rand(1000000))")]),
            looped("child", "items"),
            looped("one", "other"),
            ("functionNode", json!({"source": v2})),
            ("functionNode", json!({"source": imported})),
            ("functionNode", json!(v1)),
            Replay::assign(true, &[("z", "rand(1000000)")]),
        ]),
        "child": Replay::graph(&[
            Replay::assign(true, &[draws, ("c", "rand(1000000)")]),
            looped("one", "deep"),
        ]),
        "one": Replay::graph(&[Replay::assign(true, &[draws])]),
    }))
    .await;
    let rows: Vec<_> = (0..24)
        .map(|i| {
            let items = (0..i % 4).map(|k| json!({"k": k, "deep": vec![json!({}); k % 3]}));
            json!({"items": items.collect::<Vec<_>>(), "other": vec![json!({}); i % 3]})
        })
        .collect();
    let batch = replay.check(&rows, Timezone::Europe__Berlin).await;
    let now = 1711845000000i64;
    for row in &batch {
        assert_eq!(row["now"], now);
        assert_eq!(row["day"], now);
        assert_eq!(row["e"][1], now);
        assert_eq!(row["e"][2], 1719784800000i64);
        assert_eq!(row["is"], true);
        assert_eq!(row["text"], "string");
        assert_eq!(row["u"], true);
    }
    for key in ["a", "r", "v1", "z"] {
        let mut drawn: Vec<_> = batch.iter().map(|row| row[key].to_string()).collect();
        drawn.sort();
        drawn.dedup();
        assert_eq!(drawn.len(), rows.len(), "{key}");
    }
}

#[tokio::test]
async fn dates_without_a_zone_belong_to_the_given_one() {
    let expressions = [
        ("today", "string(d().startOf('day'))"),
        ("night", "d('2024-03-31T02:30').timestamp()"),
        ("number", "d(0).hour()"),
        ("shown", "d(day)"),
        ("over", "d('2024-03-30T23:30:00Z') >= '2024-03-31'"),
        ("same", "d('2024-03-30T23:00:00Z') == '2024-03-31'"),
        (
            "within",
            "contains(['2024-03-31'], d('2024-03-30T23:00:00Z'))",
        ),
        ("is", "d('2024-03-30T23:30:00Z').isToday()"),
        ("fixed", "d('2024-01-01', 'Asia/Tokyo').timestamp()"),
    ];
    let property = json!({"id": "p", "name": "day", "type": "date"});
    let replay =
        Replay::new(json!({"main": Replay::graph(&[Replay::assign(false, &expressions)])}));
    let model = json!({"id": "m", "type": "dataModel", "props": {"data": {"name": "person", "properties": [property]}}});
    let block = |key: &str, value: &str| json!({"id": key, "type": "expression", "props": {"data": {"key": key, "value": value}}});
    let policy = Replay::new(json!({"main": {
        "contentType": "application/vnd.gorules.policy",
        "blocks": [model, block("person.at", "person.day.timestamp()"), block("person.r", "rand(1000000) + d().hour()")],
    }}));
    let (graph, policy) = (replay.await, policy.await);
    let rows = vec![json!({"day": "2024-07-01", "person": {"day": "2024-07-01"}}); 3];
    let berlin = json!({"today": "2024-03-31T00:00:00+01:00", "night": 1711848600000i64, "number": 1, "shown": "2024-07-01T00:00:00+02:00", "over": true, "same": true, "within": true, "is": true, "fixed": 1704034800000i64});
    let york = json!({"today": "2024-03-30T00:00:00-04:00", "night": 1711866600000i64, "number": 19, "shown": "2024-07-01T00:00:00-04:00", "over": false, "same": false, "within": false, "is": true, "fixed": 1704034800000i64});
    for (zone, expected, at) in [
        (Timezone::Europe__Berlin, berlin, 1719784800000i64),
        (Timezone::America__New_York, york, 1719806400000),
    ] {
        for row in graph.check(&rows, zone).await {
            assert_eq!(row, expected);
        }
        for row in policy.check(&rows, zone).await {
            assert_eq!(row["person"]["at"], at);
        }
    }
}
