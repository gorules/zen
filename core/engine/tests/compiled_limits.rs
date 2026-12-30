use serde_json::{json, Value};
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use zen_engine::{
    compiled::{Column, Columns, View},
    loader::MemoryLoader,
    model::GraphContent,
    Decision, EvaluationOptions, ZEN_CONFIG,
};

const TIME: &str = "interrupted";
const GROWTH: &str = "memory|interrupted";
const NESTED: &str = "nested too deeply";
const PENDING: &str = "never settles";
const OK: &str = "";

const ROWS: &[(&str, &str)] = &[
    (TIME, "for (;;) {}"),
    (TIME, "await null; for (;;) {}"),
    (TIME, "await console.sleep(1); for (;;) {}"),
    (TIME, "await Promise.resolve().then(() => { for (;;) {} })"),
    (TIME, "for (;;) await null"),
    (TIME, "for (;;) try { for (;;) {} } catch {}"),
    (TIME, "for (;;) try { null.x } catch {}"),
    (TIME, "for (;;) try { null.x } catch { try { null.y } catch {} }"),
    (TIME, "for (;;) new Error('x')"),
    (TIME, "const f = () => { new Error('x'); new Error('y'); }; for (;;) f()"),
    (TIME, "for (;;) try { JSON.parse('{') } catch {}"),
    (TIME, "for (;;) { await null; try { null.x } catch {} }"),
    (TIME, "const f = () => { Promise.resolve().then(f); Promise.resolve().then(f); }; await console.sleep(1); f(); await new Promise(() => {})"),
    (TIME, "const f = () => { Promise.resolve().then(f); Promise.resolve().then(f); }; return { get v() { f(); return new Promise(() => {}); } }"),
    (TIME, "return { get v() { for (;;) {} } }"),
    (TIME, "return { v: JSON.stringify({ toJSON() { for (;;) {} } }) }"),
    (TIME, "/^(a+)+$/.test('a'.repeat(40) + 'b')"),
    (PENDING, "await new Promise(() => {})"),
    (NESTED, "const o = {}; o.o = o; return o"),
    (NESTED, "const o = []; o.push({ o }); return o"),
    (NESTED, "input.o = input; return input"),
    (NESTED, "const o = {}; o.o = Promise.resolve(o); return o"),
    (NESTED, "const zen = await import('zen'); const o = {}; o.o = o; zen.evaluateExpression('1', o)"),
    ("nested|stack size", "const p = () => new Proxy({ a: 1 }, { get: p }); return p()"),
    (NESTED, "let o = {}; for (let i = 0; i < 2e4; i++) o = { o }; return o"),
    (NESTED, "const http = await import('http'); const o = {}; o.o = o; await http.get('http://127.0.0.1:1', { data: o })"),
    ("quickjs", "const o = {}; o.o = o; throw o"),
    (GROWTH, "let o = [1]; for (let i = 0; i < 60; i++) o = [o, o]; return o"),
    (GROWTH, "let s = 'x'.repeat(1e6); const all = []; for (;;) all.push(s += 'x')"),
    (GROWTH, "return new Array(4294967295)"),
    (GROWTH, "return new Array(1e9).fill(0)"),
    (GROWTH, "return new Array(1e5).fill('x'.repeat(1e6))"),
    (GROWTH, "return new Uint8Array(1e9)"),
    (GROWTH, "const all = []; for (;;) all.push({ a: all.length })"),
    (GROWTH, "const all = []; for (;;) { await null; for (let i = 0; i < 1e4; i++) all.push({ i: [i] }); }"),
    (OK, "for (let i = 0; i < 3; i++) await console.sleep(150)"),
    (OK, "let o = { ok: true }; for (let i = 0; i < 100; i++) o = [o]; return o.flat(200)[0]"),
];

const MODULES: &[(&str, &str)] = &[
    (PENDING, "await import('node:js')"),
    (PENDING, "await new Promise(() => {})"),
    (TIME, "for (;;) {}"),
    (TIME, "await null; for (;;) {}"),
    (TIME, "for (;;) try { null.x } catch {}"),
    ("no", "await null; throw new Error('no')"),
];

struct Case {
    decision: Decision,
    expected: [&'static str; 3],
}

impl Case {
    fn all() -> Vec<Self> {
        let rows = ROWS.iter().map(|&(error, body)| {
            let source = format!("export const handler = async (input) => {{ if (input.k === 1) {{ {body} }}; return {{ ok: true }}; }};");
            (json!({ "source": source }), [OK, error, OK])
        });
        let modules = MODULES.iter().map(|&(error, body)| {
            let source = format!("{body}; export const handler = () => ({{ ok: true }});");
            (json!({ "source": source }), [error; 3])
        });
        let legacy = json!("const handler = (input) => { if (input.k === 1) { const o = {}; o.o = o; throw o; } return { ok: true }; }");
        let call = "import zen from 'zen'; export const handler = async (input) => (await zen.evaluate('sub', input)).result;";
        let others = [
            (legacy, [OK, "quickjs: Object", OK]),
            (json!({ "source": call }), [OK, "never", OK]),
        ];
        let cases = rows.chain(modules).chain(others);
        let cases = cases.map(|(content, expected)| Self {
            decision: Self::decision(content),
            expected,
        });
        cases.collect()
    }

    fn graph(content: Value) -> GraphContent {
        serde_json::from_value(json!({
            "nodes": [
                {"id": "i", "name": "i", "type": "inputNode"},
                {"id": "js", "name": "js", "type": "functionNode", "content": content},
                {"id": "o", "name": "o", "type": "outputNode"},
            ],
            "edges": [
                {"id": "a", "sourceId": "i", "targetId": "js"},
                {"id": "b", "sourceId": "js", "targetId": "o"},
            ],
        }))
        .unwrap()
    }
    fn decision(content: Value) -> Decision {
        let loader = MemoryLoader::default();
        let sub = "export const handler = async (input) => { await null; if (input.k === 1) await new Promise(() => {}); return { ok: true }; };";
        loader.add("sub", Self::graph(json!({ "source": sub })));
        Decision::from(Self::graph(content)).with_loader(Arc::new(loader))
    }

    async fn run(
        decision: &Decision,
        input: &[View<'_, '_>],
        trace: bool,
    ) -> Vec<Result<Value, String>> {
        let plan = decision.prepare().await.unwrap();
        let mut run = plan.session();
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        let mut out = vec![];
        for view in input {
            run.run(view.clone(), options).await;
            out.extend((0..view.len()).map(|r| {
                let result = run.result(r).map(|v| json!(v));
                result.map_err(|e| e.to_string())
            }));
        }
        out
    }

    async fn check(&self) {
        let healthy = Self::decision(json!({
            "source": "export const handler = async () => ({ ok: true });"
        }));
        let rows = [0, 1, 2].map(|k| json!({ "k": k }));
        let warm = vec![json!({ "k": 0 }); 20];
        let columns = Columns::new(3).with("k", Column::I64(&[0, 1, 2]));
        let single: Vec<_> = rows.iter().map(View::from).collect();
        let batch = [View::from(&rows[..])];
        let columns = [View::from(&columns)];
        for trace in [false, true] {
            let warmed = Self::run(&healthy, &[View::from(&warm)], trace).await;
            assert!(warmed.iter().all(Result::is_ok));
            for input in [&single[..], &batch, &columns] {
                let out = Self::run(&self.decision, input, trace).await;
                assert_eq!(out.len(), 3);
                for (got, expected) in out.iter().zip(self.expected) {
                    match got {
                        Ok(v) => assert!(expected == OK && *v == json!({"ok": true}), "{v}"),
                        Err(e) => {
                            let known = expected.split('|').any(|text| e.contains(text));
                            assert!(expected != OK && known, "{e}")
                        }
                    }
                }
                let next = Self::run(&healthy, input, trace).await;
                assert!(next.iter().all(Result::is_ok), "{next:?}");
            }
        }
    }

    fn spawn(index: usize) -> Result<(), String> {
        let start = Instant::now();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["child", "--exact", "--nocapture"])
            .env("ZEN_LIMIT_CASE", index.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let status = loop {
            match child.try_wait().unwrap() {
                Some(status) if status.success() => return Ok(()),
                Some(status) => break status.to_string(),
                None if start.elapsed() > Duration::from_secs(30) => {
                    child.kill().unwrap();
                    child.wait().unwrap();
                    break "still running".into();
                }
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        };
        let mut text = String::new();
        let _ = child.stderr.take().unwrap().read_to_string(&mut text);
        Err(format!("case {index}: {status}\n{text}"))
    }
}

#[tokio::test]
async fn child() {
    let Ok(index) = std::env::var("ZEN_LIMIT_CASE") else {
        return;
    };
    let (time, memory) = (
        &ZEN_CONFIG.function_timeout_millis,
        &ZEN_CONFIG.function_memory_bytes,
    );
    let case = &Case::all()[index.parse::<usize>().unwrap()];
    // A slow machine takes a while to get as deep as a value may be.
    let deep = case.expected[1].contains("nested");
    time.store(if deep { 5_000 } else { 200 }, Ordering::Relaxed);
    memory.store(64 << 20, Ordering::Relaxed);
    case.check().await;
}

#[test]
fn failing_scripts_only_fail_their_row() {
    let next = AtomicUsize::new(0);
    let cases = Case::all().len();
    let work = || {
        let taken = std::iter::repeat_with(|| next.fetch_add(1, Ordering::Relaxed));
        let failed = taken
            .take_while(|i| *i < cases)
            .filter_map(|i| Case::spawn(i).err());
        failed.collect::<Vec<_>>()
    };
    let cores = std::thread::available_parallelism().unwrap().get();
    let failed: Vec<_> = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..cores.min(8)).map(|_| scope.spawn(work)).collect();
        threads
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect()
    });
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}
