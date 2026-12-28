//! Function nodes in the old format: a plain script which declares a handler.
use serde_json::{json, Value};
use zen_engine::{
    compiled::{Version, View},
    model::GraphContent,
    Decision, EvaluationOptions, Variable,
};

#[path = "support/pack.rs"]
mod pack;
use pack::pack;

struct Script {
    decision: Decision,
    source: &'static str,
}
type Answer = (Option<Value>, Option<Value>);

impl Script {
    fn new(source: &'static str) -> Self {
        let assign = |id: &str, key: &str, value: &str| {
            json!({"id": id, "name": id, "type": "expressionNode", "content": {
                "passThrough": true, "expressions": [{"id": key, "key": key, "value": value}],
            }})
        };
        let nodes = json!([
            {"id": "i", "name": "i", "type": "inputNode"},
            assign("calc", "sum", "k + 1"),
            {"id": "js", "name": "js", "type": "functionNode", "content": source},
            assign("after", "seen", "[keys($), $nodes.js]"),
            {"id": "again", "name": "again", "type": "functionNode",
                "content": "const handler = (input) => ({ ...input, all: Object.keys(input).sort(), sum: input.$nodes.calc.sum })"},
            {"id": "o", "name": "o", "type": "outputNode"},
        ]);
        let edges = nodes.as_array().unwrap().windows(2).map(|pair| {
            let (from, to) = (&pair[0]["id"], &pair[1]["id"]);
            json!({"id": from, "sourceId": from, "targetId": to})
        });
        let edges: Vec<_> = edges.collect();
        let graph = json!({"nodes": nodes, "edges": edges});
        let graph: GraphContent = serde_json::from_value(graph).unwrap();
        Self {
            decision: Decision::from(graph),
            source,
        }
    }

    fn log(trace: Option<&Value>) -> Option<Value> {
        let mut log = trace?.get("log")?.clone();
        for entry in log.as_array_mut()? {
            entry["msSinceRun"].take();
        }
        Some(log)
    }

    async fn v1(&self, row: &Value) -> Answer {
        let v1 = self.decision.clone().with_version(Version::V1);
        let options = EvaluationOptions {
            trace: true,
            ..Default::default()
        };
        match v1.evaluate_with_opts(row.into(), options).await {
            Ok(v) => {
                let trace = json!(v.trace);
                (
                    Some(json!(v.result)),
                    Self::log(trace["js"].get("traceData")),
                )
            }
            Err(_) => (None, None),
        }
    }

    /// Every way to run the rows answers as V1. Gives how many realms a batch
    /// needed besides the shared one.
    async fn check(&self, rows: &[Value]) -> usize {
        let mut expected = vec![];
        for row in rows {
            expected.push(self.v1(row).await)
        }
        let plan = self.decision.prepare().await.unwrap();
        let columns = pack(rows.iter().map(Some).collect());
        let variables: Vec<_> = rows.iter().map(Variable::from).collect();
        let mut runtimes = 0;
        for trace in [false, true] {
            let options = EvaluationOptions {
                trace,
                ..Default::default()
            };
            let modes: [(&str, Vec<View>); 3] = [
                ("single", variables.iter().map(View::from).collect()),
                ("json", vec![View::from(rows)]),
                ("columns", vec![View::from(columns)]),
            ];
            for (mode, views) in modes {
                let mut found: Vec<Answer> = vec![];
                for view in views {
                    let mut run = plan.session();
                    run.enable_diagnostics(true);
                    run.run(view, options).await;
                    runtimes = run.diagnostics().unwrap().runtimes;
                    found.extend((0..view.len()).map(|row| {
                        let result = run.result(row).ok().map(|v| json!(v));
                        let trace = run.trace(row).map(|t| t.document(false));
                        let log = trace.and_then(|t| Self::log(t["nodes"].get(2)));
                        (result.clone(), log.filter(|_| result.is_some()))
                    }));
                }
                for (row, ((got, log), (want, logged))) in found.iter().zip(&expected).enumerate() {
                    let place = format!("{} {mode} {trace} {}", self.source, rows[row]);
                    assert_eq!(got, want, "{place}");
                    if trace {
                        assert_eq!(log, logged, "{place}")
                    }
                }
            }
        }
        runtimes
    }
}

fn rows() -> Vec<Value> {
    let row = |k: i64| {
        json!({
            "k": k, "s": "aü\u{2028}\"".repeat(k as usize), "l": [{"x": k}, [k, null], 1.5], "o": {"b": 1, "a": {"n": k}},
            "at": "2024-02-29T10:00:00Z", "gone": null, "5": "five",
        })
    };
    (0..5).map(row).collect()
}

#[tokio::test]
async fn rows_share_a_realm() {
    for source in [
        "const handler = (input) => ({ v: input.k + 1, o: input.o, m: input.missing });",
        "function handler(input) { return input.l; }",
        "var handler = function (input) { return { ...input, own: 1 }; }",
        "let n = 0; const handler = (input) => { n++; return { n }; };",
        "const seen = []; const handler = (input) => { const was = [...seen]; return { was }; };",
        "const handler = (input) => { if (input.k === 2) throw new Error('two'); return { k: input.k }; };",
        "const handler = (input) => input.k === 2 ? undefined : null;",
        "const handler = (input) => ({ a: input.$nodes.calc.sum, b: Object.keys(input.$nodes), c: 'i' in input.$nodes, d: input.$nodes.none, all: input.$nodes });",
        "const handler = ({ k, $nodes }) => { $nodes.calc.sum = 9; $nodes.more = k; delete $nodes.i; return { $nodes, copy: { ...$nodes }, k }; };",
        "const handler = (input) => { input.k = 7; input.o.b = 8; return input; };",
        "const handler = (input) => ({ keys: Object.keys(input), text: JSON.stringify(input), twice: { inside: { ...input } } });",
        "const handler = (input) => ({ ...input, toJSON: () => ({ k: input.k }) });",
        "const handler = (input, { dayjs, moment, Big, env }) => { env.n = (env.n || 0) + 1; return { same: dayjs === moment, d: dayjs(input.at).add(1, 'day'), t: moment(input.at).format('dddd MMM D'), b: Big(1).div(3), n: env.n, i: dayjs(input.at).diff(dayjs('x'), 'month') }; };",
        "const handler = (input) => ({ t: dayjs(input.at).daysInMonth(), b: Big('0.1').plus(0.2) });",
        "const dayjs = (x) => 'own ' + x; const Big = 1; const handler = (input, { moment, Big }) => ({ m: moment(input.k), Big });",
        "const handler = (input) => ({ nan: 0 / 0, inf: 1 / 0, sum: 0.1 + 0.2, big: 2 ** 70, small: 1e-9, u: undefined, f: () => 1, d: new Date(0), m: new Map([[1, 2]]), h: [, 1], neg: -0 });",
        "const handler = async (input) => { console.log('before'); await null; return { k: input.k }; };",
        "const handler = (input) => Promise.resolve(input);",
        "const handler = (input) => { console.log('k', input.k, input.missing, () => 1, [undefined], new Date(0)); console.log(); return { ...input }; };",
        "const handler = (input) => { const f = function () { return this === undefined; }; return { strict: f() }; };",
        "module.exports = (input) => input;",
        "export const handler = (input) => input;",
        "const handler = (input: any) => input;",
        "const handler = (input) => ({ k: input.k }) // the end",
        "const handler = (input) => ({ k: input.k }) /* the end */;\n",
        "#!/usr/bin/env node\nconst handler = (input) => ({ k: input.k });",
        "<!-- a comment\nconst handler = (input) => ({ k: input.k });",
        "const other = (input) => input;",
        "const handler = 5;",
        "const Date = 'x'; const handler = (input) => ({ d: Date, k: input.k });",
        "",
    ] {
        let script = Script::new(source);
        let broken = ["export", "const handler = (input:", "module"];
        let alone = broken.iter().any(|start| source.starts_with(start));
        let runtimes = script.check(&rows()).await;
        assert!(alone || runtimes == 0, "{source}: {runtimes}");
    }
}

#[tokio::test]
async fn rows_which_change_their_realm_find_it_as_it_was() {
    for source in [
        "const handler = function self(input) { self.seen = self.seen || []; self.seen.push(input.k); return { seen: self.seen }; };",
        "const memo = {}; const handler = (input) => { memo.n = (memo.n || 0) + input.k; return { n: memo.n }; };",
        "const handler = (input) => { globalThis.n = (globalThis.n || 0) + 1; return { n, d: typeof globalThis.dayjs, c: Object.keys(console) }; };",
        "const handler = (input) => { log.push(input.k); return { n: log.length, now: typeof now }; };",
        "const handler = (input) => ({ c: typeof config, p: typeof process });",
        "const handler = (input) => ({ c: config.trace });",
        "const handler = (input) => ({ g: Object.keys(globalThis).filter((k) => k !== 'main').sort(), i: Object.getOwnPropertyNames(globalThis).filter((k) => k[0] === '_') });",
        "const handler = (input) => { globalThis.n = 1; return { n, sum: input.$nodes.calc.sum }; };",
        "const handler = (input) => { this.n = (this.n || 0) + 1; return { n: this.n }; };",
        "const handler = (input) => { Array.prototype.n = ([].n || 0) + 1; return { n: [].n }; };",
        "const handler = (input, { dayjs, Big }) => { dayjs.n = (dayjs.n || 0) + 1; Big.DP = Big.DP + 1; return { n: dayjs.n, p: Big(1).div(3) }; };",
        "const handler = (input, { dayjs }) => { const was = dayjs.locale(); dayjs.locale('x', { name: 'x' }); return { was, now: dayjs.locale() }; };",
        "const handler = (input) => { console.n = (console.n || 0) + 1; console.log(console.n); globalThis.console.log(1); return { n: console.n }; };",
        "const handler = (input) => { const o = { k: input.k }; o.o = o; console.log(o); if (o.k == 1) return o; return {}; };",
        "const handler = (input) => ({ v: (0, eval)('var n = 1; n'), n: globalThis.n });",
        "const handler = (input) => { if (input.k === 1) return { b: 1n }; return { b: typeof 1n }; };",
        "const handler = (input) => { const f = () => f(); if (input.k === 1) f(); return { k: input.k }; };",
        "const handler = (input) => { undeclared = input.k; return {}; };",
        "const handler = (input) => { while (input.k === 1); return { k: input.k }; };",
    ] {
        Script::new(source).check(&rows()).await;
    }
}

#[tokio::test]
async fn an_input_arrives_as_if_it_was_written_in_the_script() {
    let digits = [
        "9007199254740993",
        "0.1",
        "1234567890.123456789012345",
        "0.30000000000000004",
        "79228162514264337593543950335",
        "-0.0000001234567890123456789",
        "123456.7890123",
        "1.10",
        "1e20",
    ];
    let mut rows: Vec<Value> = digits
        .iter()
        .map(|n| serde_json::from_str(&format!("{{\"k\": {n}, \"o\": [{n}]}}")).unwrap())
        .collect();
    rows.extend([
        json!({"k": 1, "__proto__": {"s": 5, "k": 2}}),
        json!({"k": 1, "__proto__": null}),
        json!({"k": 1, "__proto__": 5, "constructor": 1, "o": {"__proto__": {"s": 6}, "toString": 1}}),
        json!({"k": 1, "$nodes": 5}),
    ]);
    for source in [
        "const handler = (input) => ({ k: input.k, s: input.s, t: String(input.k), u: input.o?.s });",
        "const handler = (input) => ({ ...input, n: input.k * 3, s: input.s });",
        "const handler = (input) => { const own = []; for (const key in input) own.push(key); return { own, p: Object.getPrototypeOf(input) === Object.prototype }; };",
    ] {
        Script::new(source).check(&rows).await;
    }
}
