use serde_json::{json, Value};
use std::sync::Arc;
use zen_engine::{
    loader::MemoryLoader,
    model::{DecisionContent, GraphContent},
    Decision, EvaluationOptions,
};

struct Rows {
    decision: Decision,
    rows: Vec<Value>,
}

impl Rows {
    const KEYS: &str = "export const handler = async (input) => { [].length; return { k: Object.keys(input.o), a: input.o.a }; };";

    fn new(source: &str, rows: Vec<Value>) -> Self {
        let js = json!({"id": "js", "name": "js", "type": "functionNode", "content": {"source": source}});
        Self {
            decision: Decision::from(Self::graph::<GraphContent>(js)),
            rows,
        }
    }

    /// The same script in a decision which runs once for each item of a list.
    fn looped(source: &str, rows: Vec<Value>) -> Self {
        let js = json!({"id": "js", "name": "js", "type": "functionNode", "content": {"source": source}});
        let each = json!({"id": "js", "name": "js", "type": "decisionNode", "content": {
            "key": "child", "executionMode": "loop", "inputField": "items", "outputPath": "items",
        }});
        let loader = MemoryLoader::default();
        loader.add("child", Self::graph::<DecisionContent>(js));
        Self {
            decision: Decision::from(Self::graph::<GraphContent>(each))
                .with_loader(Arc::new(loader)),
            rows,
        }
    }

    fn graph<T: serde::de::DeserializeOwned>(node: Value) -> T {
        serde_json::from_value(json!({
            "nodes": [
                {"id": "i", "name": "i", "type": "inputNode"},
                node,
                {"id": "o", "name": "o", "type": "outputNode"},
            ],
            "edges": [
                {"id": "a", "sourceId": "i", "targetId": "js"},
                {"id": "b", "sourceId": "js", "targetId": "o"},
            ],
        }))
        .unwrap()
    }

    async fn run(&self, rows: &[Value]) -> (Vec<Value>, usize) {
        let plan = self.decision.prepare().await.unwrap();
        let mut run = plan.session();
        run.enable_diagnostics(true);
        let options = EvaluationOptions {
            trace: true,
            ..Default::default()
        };
        run.run(rows, options).await;
        let results = (0..rows.len()).map(|r| {
            let trace = run.trace(r).unwrap().document(false);
            let trace = trace["nodes"][1].get("log").cloned().unwrap_or_default();
            let result = run.result(r).map(|v| json!(v)).map_err(|e| e.to_string());
            json!([result, Self::untimed(trace)])
        });
        (results.collect(), run.diagnostics().unwrap().runtimes)
    }

    fn caught(body: &str) -> String {
        format!("export const handler = async (input) => {{ let r = 'ok'; try {{ {body} }} catch (e) {{ r = String(e); }} return {{ r, n: ({{}}).n, k: input.k }}; }};")
    }

    fn untimed(mut log: Value) -> Value {
        for log in log.as_array_mut().into_iter().flatten() {
            log["msSinceRun"].take();
        }
        log
    }

    async fn v1(&self, row: &Value) -> Value {
        let options = EvaluationOptions {
            trace: true,
            ..Default::default()
        };
        match self.decision.evaluate_with_opts(row.into(), options).await {
            Ok(v) => {
                let trace = json!(v.trace);
                let log = trace["js"]["traceData"].get("log").cloned();
                let log = Self::untimed(log.unwrap_or_default());
                let logged = log.as_array().is_some_and(|log| !log.is_empty());
                json!([{"Ok": json!(v.result)}, if logged { log } else { Value::Null }])
            }
            Err(e) => json!([{"Err": e.to_string()}, null]),
        }
    }

    async fn warm() {
        let rows = Self::new(
            "export const handler = async () => { return [].length; };",
            vec![json!({}); 40],
        );
        let (_, runtimes) = rows.run(&rows.rows).await;
        assert!(runtimes < 40);
    }

    async fn check(source: &str, rows: Vec<Value>, refused: usize) {
        let (batch, runtimes) = Self::check_results(source, rows).await;
        assert_eq!(runtimes, refused, "{source}\n{batch:?}");
    }

    async fn check_results(source: &str, rows: Vec<Value>) -> (Vec<Value>, usize) {
        Self::warm().await;
        let this = Self::new(source, rows);
        let (batch, runtimes) = this.run(&this.rows).await;
        for (row, got) in this.rows.iter().zip(&batch) {
            let (single, _) = this.run(std::slice::from_ref(row)).await;
            assert_eq!(got, &single[0], "{source}\n{row}");
            let mut got = got.clone();
            if got[0].get("Err").is_some() {
                got[1].take();
            }
            assert_eq!(got, this.v1(row).await, "{source}\n{row}");
        }
        (batch, runtimes)
    }
}

#[tokio::test]
async fn rows_share_a_realm_but_no_state() {
    for source in [
        "let n = 0; export const handler = async () => { n++; return { n }; };",
        "export const handler = async (input) => input.k.map((x) => x);",
        "export const handler = async (input) => { if (input.k === 1) throw new Error('bad'); return { k: input.k }; };",
        "export const handler = async () => { (async () => { for (;;) await null; })(); return { ok: 1 }; };",
        "export const handler = async () => { const o = {}; o.toString = () => 'x'; return { v: `${o}` }; };",
        "export const handler = async (input) => { handler.n = (handler.n || 0) + 1; return { n: handler.n, q: input.k }; };",
        "export const handler = async (input) => { [].length; return { importKwh: input.k }; };",
        "export const { handler = (() => { let n = 0; return () => ({ n: ++n }); })() } = () => {};",
        "const seen = {}; export const handler = async (input) => { const was = seen.k; seen.k = input.k; return { was }; };",
        "export const handler = async (input) => { console.log('k', input.k, [1]); return { ...input, k: [input.k].map((k) => k + 1) }; };",
        "export const handler = async (input) => { await null; return { all: Object.keys(input), v: input.$nodes.i.k, has: 'x' in input.$nodes, keys: Object.keys(input.$nodes) }; };",
        "class Item { constructor(k) { this.k = k; } get twice() { return this.k * 2; } }\nexport const handler = (input) => ({ v: new Item(input.k).twice, d: new Date(0).toISOString(), s: `${/k(.)/.exec('k' + input.k)[1]}` });",
        "export const handler = (input) => { config.extra = (config.extra || 0) + 1; console.extra = (console.extra || 0) + 1; return { a: config.extra, b: console.extra, c: JSON.parse(JSON.stringify(input)).k }; };",
    ] {
        let rows = (0..5).map(|k| json!({"k": k})).collect();
        Rows::check(source, rows, 0).await;
    }
    for body in [
        "undefinedName;",
        "null.x;",
        "await null; for (let i = 0; i < 1e6; i++) r = i;",
        "await console.sleep(1);",
    ] {
        let rows = (0..5).map(|k| json!({"k": k})).collect();
        Rows::check(&Rows::caught(body), rows, 0).await;
    }
    for key in ["constructor", "toString"] {
        let rows = vec![json!({"o": {key: {"a": 1}}}); 5];
        Rows::check(Rows::KEYS, rows, 0).await;
    }
}

#[tokio::test]
async fn rows_which_could_notice_a_shared_realm_run_alone() {
    for source in [
        "export const handler = async (input) => { const byDate = {}; const day = byDate[input.date] || { hours: 0 }; day.hours = (day.hours || 0) + 1; return { hours: day.hours }; };",
        "export const handler = async () => { import.meta.n = (import.meta.n || 0) + 1; return { n: import.meta.n }; };",
        "import.meta.n = 1; export const handler = async () => { return { n: import.meta.n }; };",
        "export const handler = async () => { return { m: import.meta.url === undefined, k: Object.keys(import.meta) }; };",
        "export const handler = async () => { globalThis.n = (globalThis.n || 0) + 1; return { n }; };",
        "export function handler(input) { const p = Object.getPrototypeOf(handler); p.n = 1; return { n: input.k }; }",
        "export const handler = async () => { try { Array.prototype.n = (Array.prototype.n || 0) + 1; } catch {} return { n: [].n }; };",
        "export const handler = async () => { const p = Object.getPrototypeOf(Object.getPrototypeOf((function* () {})())); try { p.n = (p.n || 0) + 1; } catch {} return { n: (function* () {})().n }; };",
        "export const handler = async () => { const p = Object.getPrototypeOf([].values()); try { p.n = (p.n || 0) + 1; } catch {} return { n: new Map().values().n, m: [].values().n }; };",
        "export const handler = async () => { (async () => { for (let i = 0; i < 5; i++) await null; globalThis.late = 1; })(); return { g: globalThis.late || 0 }; };",
        "export const handler = async () => { (async () => { for (let i = 0; i < 5; i++) await null; globalThis.late = (globalThis.late || 0) + 1; })(); await null; await null; return { g: globalThis.late || 0 }; };",
        "export const handler = async () => { console.sleep(1).then(() => { globalThis.late = 1; }); return { g: globalThis.late || 0 }; };",
        "let n = 0; (async () => { for (let i = 0; i < 9; i++) { await null; n++; } })(); export const handler = async () => ({ n });",
        "let n = await Promise.resolve(3); export const handler = async () => ({ n });",
        "let f = () => { try { f(); } catch { try { Object.prototype.n = 1; } catch {} } }; export const handler = async () => { f(); return { n: ({}).n }; };",
        "export const handler = async () => { JSON.parse('{\"a\":1,\"b\":2}', function (k, v) { if (k === 'a') this.b = Object.getPrototypeOf(console); return typeof v === 'function' ? 1 : v; }); return { t: typeof console.log }; };",
        "export const handler = async () => { const v = (0, eval)('var n = 1; n'); return { v, n: globalThis.n }; };",
        "export const handler = async () => { (() => {}).constructor('Object.prototype.n = 1')(); return { n: ({}).n }; };",
        "export const handler = async () => { const d = await import('dayjs').catch(() => 1); return { t: typeof d.default }; };",
        "import dayjs from 'dayjs'; export const handler = async (input) => { const was = dayjs.locale(); dayjs.locale('x' + input.k, {}); return { was }; };",
        "export const handler = async () => ({ e: typeof __evaluate, p: Object.keys(globalThis).length });",
    ] {
        let rows = (0..5).map(|k| json!({"k": k, "date": "constructor"}));
        Rows::check(source, rows.collect(), 5).await;
    }
    for body in [
        "console = { n: 1 }; r = console.n;",
        "Object.prototype.n = 1;",
        "r = Reflect.set(Object.prototype, 'n', 1);",
        "r = Object.isFrozen(Math);",
        "r = Object.isExtensible(Object.assign);",
        "r = Object.getOwnPropertyDescriptor(Math, 'abs').writable;",
        "r = typeof globalThis.__lookupGetter__('config');",
        "delete Array.prototype.map;",
        "Object.setPrototypeOf(Math, null);",
        "Object.assign(Math, { n: 1 });",
        "Array.prototype.push(1); r = Array.prototype.length;",
        "Error.stackTraceLimit = 0; r = Error.stackTraceLimit;",
        "r = typeof Error.prepareStackTrace;",
        "Object.prototype.__proto__ = null;",
        "config = 1;",
        "Object.defineProperty(Object.prototype, 'n', { value: 1 });",
        "new Proxy(Math, {}).n = 1; r = Math.n;",
        "Error.captureStackTrace(Math); r = typeof Math.stack;",
        "r = typeof new WeakRef({}).deref();",
        "Object.freeze(new Proxy(Math, { defineProperty: () => true }));",
        "Object.preventExtensions(new Proxy(Math, { preventExtensions: () => true }));",
        "for (const _ of { [Symbol.iterator]: () => ({ next: () => ({ done: false }), return() { Math.n = 1; return {}; } }) }) throw 1;",
    ] {
        let rows = (0..5).map(|k| json!({"k": k})).collect();
        Rows::check(&Rows::caught(body), rows, 5).await;
    }
    let rows = vec![json!({"o": {"__proto__": {"a": 1}}}); 5];
    Rows::check(Rows::KEYS, rows, 5).await;
}

#[tokio::test]
async fn one_refused_row_does_not_affect_the_others() {
    let rows = (0..40).map(|k| json!({"date": if k % 7 == 3 { "constructor" } else { "d" }}));
    let source = "export const handler = async (input) => { const by = {}; const day = by[input.date] || { n: 0 }; day.n = (day.n || 0) + 1; console.log(input.date); return { n: day.n }; };";
    let rows = Rows::new(source, rows.collect());
    Rows::warm().await;
    let (batch, runtimes) = rows.run(&rows.rows).await;
    assert_eq!(runtimes, 6);
    for (row, got) in rows.rows.iter().zip(&batch) {
        assert_eq!(
            got,
            &json!([{"Ok": {"n": 1}}, [{"lines": [row["date"].to_string()], "msSinceRun": null}]])
        );
    }
}

#[tokio::test]
async fn hidden_prototypes_do_not_leak() {
    for object in [
        "console.log",
        "console.sleep",
        "console",
        "config",
        "input.$nodes",
        "(() => {})",
        "(async () => {})",
        "(function* () {})",
        "(function* () {})()",
        "(async function* () {})",
        "(async function* () {})()",
        "[].values()",
        "[].values().map((x) => x)",
        "Iterator.from({ next() {} })",
        "Iterator.concat()",
        "''[Symbol.iterator]()",
        "'a'.matchAll(/a/g)",
        "new Map().entries()",
        "new Set().values()",
        "new Uint8Array(1)",
        "Promise.resolve()",
        "new Proxy({}, {})",
        "new DOMException('a')",
        "(function () { return arguments; })()",
        "import.meta",
        "Promise.withResolvers().resolve",
        "handler",
    ] {
        for level in 1..=4 {
            let source = format!(
                "export const handler = async (input) => {{ let p = {object}; for (let i = 0; p && i < {level}; i++) p = Object.getPrototypeOf(p); const seen = p?.x || 0; try {{ p.x = 1; }} catch {{}} return {{ seen }}; }};"
            );
            Rows::check_results(&source, vec![json!({"k": 1}); 5]).await;
        }
    }
    for callback in ["resolve", "reject"] {
        for (level, refused) in [(0, 0), (1, 5), (2, 5)] {
            let source = format!(
                "export const handler = (input) => {{ const out = {{}}; const p = (async () => {{ await null; return out; }})(); const then = function (resolve, reject) {{ let c = {callback}; for (let i = 0; i < {level}; i++) c = Object.getPrototypeOf(c); out.ran = typeof c; out.seen = c.x || 0; try {{ c.x = 1; }} catch {{}} return Promise.prototype.then.call(this, resolve, reject); }}; return Object.defineProperty(p, 'then', {{ value: then }}); }};"
            );
            let rows = vec![json!({"k": 1}); 5];
            let (batch, runtimes) = Rows::check_results(&source, rows).await;
            assert_eq!(
                batch[4][0],
                json!({"Ok": {"seen": 0, "ran": if level == 2 { "object" } else { "function" }}})
            );
            assert_eq!(runtimes, refused, "{source}");
        }
    }
}

#[tokio::test]
async fn items_of_a_request_see_the_state_of_earlier_ones() {
    for source in [
        "let n = 0; export const handler = async (input) => ({ n: ++n, k: input.k });",
        "const tick = function t() { t.n = (t.n ?? 0) + 1; return t.n; }; export const handler = async (input) => ({ n: tick() });",
        "const seen = { list: [] }; export const handler = async (input) => { const { list } = seen; if (input.k > 1) list.push(input.k); return { n: list.length }; };",
        "const local = (Math) => 0; export const handler = async (input) => { Math.n = (Math.n ?? 0) + 1; return { n: Math.n }; };",
        "export const handler = async (input) => { const by = {}; const e = by[input.s] || { n: 0 }; e.n = (e.n || 0) + 1; return { n: e.n }; };",
        "export const handler = async (input) => { globalThis.n = (globalThis.n || 0) + 1; return { n }; };",
        "export const handler = async (input) => ({ k: input.k * 2 });",
    ] {
        let item = |k: usize| json!({"k": k, "s": if k == 1 { "a" } else { "constructor" }});
        let row = |r: usize| json!({"items": (0..r + 2).map(item).collect::<Vec<_>>()});
        let this = Rows::looped(source, (0..4).map(row).collect());
        let (batch, _) = this.run(&this.rows).await;
        for (row, got) in this.rows.iter().zip(&batch) {
            let (single, _) = this.run(std::slice::from_ref(row)).await;
            assert_eq!(got[0], single[0][0], "{source}\n{row}");
            assert_eq!(got[0], this.v1(row).await[0], "{source}\n{row}");
        }
    }
}

#[tokio::test]
async fn a_refused_row_draws_the_same_numbers_again() {
    let mut drawn = vec![];
    for rest in ["", "Object.prototype.n = 1; delete Object.prototype.n;"] {
        let source = format!("export const handler = async (input) => {{ const r = Math.random(); {rest} return {{ r, s: Math.random() }}; }};");
        let rows = Rows::new(&source, vec![json!({}); 3]);
        let plan = rows.decision.prepare().await.unwrap();
        let mut run = plan.session();
        let options = EvaluationOptions {
            seed: Some(7),
            ..Default::default()
        };
        run.run(&rows.rows[..], options).await;
        drawn.push(
            (0..3)
                .map(|r| json!(run.result(r).unwrap()))
                .collect::<Vec<_>>(),
        );
    }
    assert_eq!(drawn[0], drawn[1]);
}

#[tokio::test]
async fn a_late_callback_does_not_log_into_another_row() {
    let source = "export const handler = async (input) => { console.sleep(5).then(() => console.log(input.k)); console.log(input.k); await console.sleep(3); return input; };";
    let rows = Rows::new(source, (0..9).map(|k| json!({"k": k})).collect());
    let (batch, _) = rows.run(&rows.rows).await;
    for (k, got) in batch.iter().enumerate() {
        let logs = got[1].as_array().unwrap();
        assert!(
            logs.iter()
                .all(|log| log["lines"] == json!([k.to_string()])),
            "{got}"
        );
    }
}

#[tokio::test]
async fn slow_rows_do_not_end_sharing() {
    let source = "export const handler = async (input) => { await null; let n = 0; for (let i = 0; i < input.k; i++) n = i; return { n }; };";
    let rows = (0..2_000).map(|r| json!({"k": if r < 8 { 1_000_000 } else { 1 }}));
    let rows = Rows::new(source, rows.collect());
    Rows::warm().await;
    let (batch, runtimes) = rows.run(&rows.rows).await;
    assert_eq!(runtimes, 0);
    assert_eq!(batch[7], json!([{"Ok": {"n": 999_999}}, null]));
    assert_eq!(batch[1_999], json!([{"Ok": {"n": 0}}, null]));
}

#[tokio::test]
async fn a_handler_without_a_promise_answers_like_one_with() {
    let rows: Vec<_> = (0..5)
        .map(|n| json!({"n": n, "s": "aü".repeat(n), "l": [{"x": n}, [n, null]], "o": {"b": 1, "a": {"n": n}}}))
        .collect();
    for source in [
        "export async function handler(input) { return { v: input.n + 1 }; }",
        "export const handler = async function (input) { return { v: input.s }; };",
        "export const handler = async input => ({ l: input.l, same: input.l === input.l, o: input.o });",
        "export const handler = async (input) => { if (input.n === 2) throw new Error('two'); return input.o; };",
        "export const handler = async (input) => { if (input.n === 2) return input.x.y; return { n: input.n }; };",
        "export const handler = async (input) => ({ then: (done) => done({ n: input.n }) });",
        "export const handler = async (input) => Promise.resolve({ n: input.n });",
        "const then = (done) => done(1); export const handler = async (input) => ({ then });",
        "export const handler = async function again(input) { if (input.n > 2) return { n: 1 }; const p = again({ n: 9 }); return { p: p instanceof Promise }; };",
        "export async function handler(input) { if (input.n > 2) return { n: 1 }; const p = handler({ n: 9 }).catch(() => 1); return { p: p instanceof Promise }; }",
        "const next = async (n) => n + 1; export const handler = async (input) => ({ n: next(input.n) });",
        "const next = async (n) => n + 1; export const handler = async (input) => ({ n: await next(input.n) });",
        "export const handler = async (input) => { const o = {}; for await (const l of input.l) o.l = l; return o; };",
        "export const handler = async (input) => { const o = { n: input.n }; await null; Promise.resolve().then(() => { o.b = 2; }).then(() => { o.n = 3; }); return o; };",
        "export const handler = async (input) => { const o = { n: input.n }; Promise.resolve().then(() => { o.b = 2; }); return o; };",
        "export const handler = async (input) => { const o = { l: [] }; (async () => { await null; await null; o.l.push(input.n); })(); await null; return o; };",
        "export const handler = async (input) => { const o = {}; await null; o.p = new Promise((done) => { queueMicrotask(() => { o.n = 1; done(input.n); }); }); return o; };",
        "export const handler = (input) => { input.l.push(1); input.o.a.n = 9; return { l: input.l, o: input.o, m: input.missing }; };",
    ] {
        Rows::check(source, rows.clone(), 0).await;
    }
}

#[tokio::test]
async fn a_script_sees_what_earlier_nodes_computed_as_they_left_it() {
    let expressions = [
        (
            "z",
            "{ y: n, a: { q: s, b: null, c: [n, { z: 1, d: s }] } }",
        ),
        ("m", "n > 2 ? { b: n, a: 1 } : null"),
        ("k", "map(l, { v: #, a: n, o: { t: s, e: # > 1 } })"),
        ("a.y", "s"),
        ("a.b", "filter(l, # > n)"),
        ("e", "{}"),
    ];
    let expressions: Vec<_> = (expressions.iter())
        .map(|(key, value)| json!({"id": key, "key": key, "value": value}))
        .collect();
    for source in [
        "export const handler = async (input) => ({ s: JSON.stringify([input.z, input.m, input.k, input.a, input.e, input.n]) });",
        "export const handler = async (input) => { const { $nodes, ...rest } = input; return { s: JSON.stringify([rest, $nodes.e, $nodes.i]) }; };",
        "export const handler = async (input) => ({ s: JSON.stringify([input.$nodes.e, input.$nodes.i.s]), z: input.z });",
    ] {
        let graph: GraphContent = serde_json::from_value(json!({
            "nodes": [
                {"id": "i", "name": "i", "type": "inputNode"},
                {"id": "e", "name": "e", "type": "expressionNode", "content": {"expressions": expressions, "passThrough": true}},
                {"id": "js", "name": "js", "type": "functionNode", "content": {"source": source}},
                {"id": "o", "name": "o", "type": "outputNode"},
            ],
            "edges": [
                {"id": "a", "sourceId": "i", "targetId": "e"},
                {"id": "b", "sourceId": "e", "targetId": "js"},
                {"id": "c", "sourceId": "js", "targetId": "o"},
            ],
        }))
        .unwrap();
        let rows = Rows {
            decision: Decision::from(graph),
            rows: (0..5).map(|n| json!({"n": n, "s": "x".repeat(n), "l": [3, 1, 2]})).collect(),
        };
        let (batch, _) = rows.run(&rows.rows).await;
        for (row, got) in rows.rows.iter().zip(&batch) {
            assert!(got[0]["Ok"].is_object(), "{got}");
            assert_eq!(got[0], rows.v1(row).await[0], "{source}\n{row}");
        }
    }
}
