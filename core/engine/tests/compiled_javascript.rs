use serde_json::{json, Value};
use zen_engine::{model::GraphContent, Decision, EvaluationOptions};

struct Rows {
    decision: Decision,
    rows: Vec<Value>,
}

impl Rows {
    fn new(source: &str, rows: Vec<Value>) -> Self {
        let graph: GraphContent = serde_json::from_value(json!({
            "nodes": [
                {"id": "i", "name": "i", "type": "inputNode"},
                {"id": "js", "name": "js", "type": "functionNode", "content": {"source": source}},
                {"id": "o", "name": "o", "type": "outputNode"},
            ],
            "edges": [
                {"id": "a", "sourceId": "i", "targetId": "js"},
                {"id": "b", "sourceId": "js", "targetId": "o"},
            ],
        }))
        .unwrap();
        Self {
            decision: Decision::from(graph),
            rows,
        }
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
            let mut trace = run.trace(r).unwrap().document(false)["nodes"][1]["log"].take();
            for log in trace.as_array_mut().into_iter().flatten() {
                log["msSinceRun"].take();
            }
            let result = run.result(r).map(|v| json!(v)).map_err(|e| e.to_string());
            json!([result, trace])
        });
        (results.collect(), run.diagnostics().unwrap().runtimes)
    }

    fn alone(&self, row: &Value) -> Value {
        let run = || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(self.run(std::slice::from_ref(row)))
        };
        let (mut results, runtimes) = std::thread::scope(|scope| scope.spawn(run).join().unwrap());
        assert_eq!(runtimes, 1);
        results.remove(0)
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
            let alone = this.alone(row);
            assert_eq!(got, &alone, "{source}\n{row}");
        }
        (batch, runtimes)
    }
}

#[tokio::test]
async fn rows_share_a_realm_but_no_state() {
    for source in [
        "let n = 0; export const handler = async () => { n++; return { n }; };",
        "export const handler = async () => { return { m: import.meta.url === undefined, k: Object.keys(import.meta) }; };",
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
}

#[tokio::test]
async fn rows_which_could_notice_a_shared_realm_run_alone() {
    let caught = |body: &str| {
        format!("export const handler = async (input) => {{ let r = 'ok'; try {{ {body} }} catch (e) {{ r = String(e); }} return {{ r, n: ({{}}).n, k: input.k }}; }};")
    };
    for source in [
        "export const handler = async (input) => { const byDate = {}; const day = byDate[input.date] || { hours: 0 }; day.hours = (day.hours || 0) + 1; return { hours: day.hours }; };",
        "export const handler = async () => { import.meta.n = (import.meta.n || 0) + 1; return { n: import.meta.n }; };",
        "import.meta.n = 1; export const handler = async () => { return { n: import.meta.n }; };",
        "export const handler = async () => { globalThis.n = (globalThis.n || 0) + 1; return { n }; };",
        "export const handler = async (input) => { handler.n = (handler.n || 0) + 1; return { n: handler.n, q: input.k }; };",
        "export function handler(input) { const p = Object.getPrototypeOf(handler); p.n = 1; return { n: input.k }; }",
        "export const handler = async () => { try { Array.prototype.n = (Array.prototype.n || 0) + 1; } catch {} return { n: [].n }; };",
        "export const handler = async () => { const o = {}; o.toString = () => 'x'; return { v: `${o}` }; };",
        "export const handler = async () => { const p = Object.getPrototypeOf(Object.getPrototypeOf((function* () {})())); try { p.n = (p.n || 0) + 1; } catch {} return { n: (function* () {})().n }; };",
        "export const handler = async () => { const p = Object.getPrototypeOf([].values()); try { p.n = (p.n || 0) + 1; } catch {} return { n: new Map().values().n, m: [].values().n }; };",
        "export const handler = async () => { (async () => { for (let i = 0; i < 5; i++) await null; globalThis.late = 1; })(); return { g: globalThis.late || 0 }; };",
        "export const handler = async () => { (async () => { for (let i = 0; i < 5; i++) await null; globalThis.late = (globalThis.late || 0) + 1; })(); await null; await null; return { g: globalThis.late || 0 }; };",
        "export const handler = async () => { (async () => { for (;;) await null; })(); return { ok: 1 }; };",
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
        "export const handler = async (input) => { if (input.k === 1) throw new Error('bad'); return { k: input.k }; };",
        "export const handler = async (input) => input.k.map((x) => x);",
    ] {
        let rows = (0..5).map(|k| json!({"k": k, "date": "constructor"}));
        let refused = if source.contains("k === 1") { 1 } else { 5 };
        Rows::check(source, rows.collect(), refused).await;
    }
    for body in [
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
        "console = { n: 1 }; r = console.n;",
        "Object.defineProperty(Object.prototype, 'n', { value: 1 });",
        "new Proxy(Math, {}).n = 1; r = Math.n;",
        "Error.captureStackTrace(Math); r = typeof Math.stack;",
        "undefinedName;",
        "null.x;",
        "r = typeof new WeakRef({}).deref();",
        "Object.freeze(new Proxy(Math, { defineProperty: () => true }));",
        "Object.preventExtensions(new Proxy(Math, { preventExtensions: () => true }));",
        "await null; for (let i = 0; i < 1e6; i++) r = i;",
        "await console.sleep(1);",
        "for (const _ of { [Symbol.iterator]: () => ({ next: () => ({ done: false }), return() { Math.n = 1; return {}; } }) }) throw 1;",
    ] {
        let rows = (0..5).map(|k| json!({"k": k})).collect();
        Rows::check(&caught(body), rows, 5).await;
    }
    for key in ["constructor", "__proto__", "toString"] {
        let rows = vec![json!({"o": {key: {"a": 1}}}); 5];
        let source =
            "export const handler = async (input) => { [].length; return { k: Object.keys(input.o), a: input.o.a }; };";
        Rows::check(source, rows, 5).await;
    }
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
async fn slow_rows_do_not_end_sharing() {
    let source = "export const handler = async (input) => { await null; let n = 0; for (let i = 0; i < input.k; i++) n = i; return { n }; };";
    let rows = (0..2_000).map(|r| json!({"k": if r < 8 { 1_000_000 } else { 1 }}));
    let rows = Rows::new(source, rows.collect());
    Rows::warm().await;
    let (batch, runtimes) = rows.run(&rows.rows).await;
    assert!(runtimes < 1_500, "{runtimes}");
    assert_eq!(batch[7], json!([{"Ok": {"n": 999_999}}, null]));
    assert_eq!(batch[1_999], json!([{"Ok": {"n": 0}}, null]));
}
