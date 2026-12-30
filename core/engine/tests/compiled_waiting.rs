use serde_json::{json, Value};
use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use zen_engine::{
    compiled::Program,
    loader::{DecisionLoader, LoaderResponse, MemoryLoader},
    model::{DecisionContent, GraphContent},
    nodes::{custom, http_handler, NodeResponse, NodeResult},
    Decision, EvaluationOptions,
};

/// Answers requests and custom nodes, and notes what it saw in which order.
#[derive(Debug, Default)]
struct World {
    seen: Mutex<Vec<(String, u64)>>,
    now: AtomicUsize,
    most: AtomicUsize,
    /// Nobody gets an answer before so many asked at once.
    gate: AtomicUsize,
    /// More asked at once than before. Who waits for it must not look again and
    /// again, or on a slow machine the others never get their turn to ask.
    more: Notify,
    /// Row 0 gets its answer after so many requests.
    slow: AtomicUsize,
    decisions: MemoryLoader,
}
impl World {
    fn note(&self, what: impl Into<String>, row: &Value) {
        let row = row.as_u64().unwrap_or(u64::MAX);
        self.seen.lock().unwrap().push((what.into(), row))
    }
    fn take(&self) -> (Vec<(String, u64)>, usize) {
        let seen = std::mem::take(&mut *self.seen.lock().unwrap());
        (seen, self.most.swap(0, Ordering::SeqCst))
    }
}
impl http_handler::HttpHandler for World {
    fn handle(
        &self,
        request: http_handler::HttpHandlerRequest,
    ) -> Pin<Box<dyn Future<Output = Result<http_handler::HttpHandlerResponse, String>> + Send + '_>>
    {
        Box::pin(async move {
            let body = request.body.unwrap_or_default();
            self.note(request.url, &body["r"]);
            let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
            if self.most.fetch_max(now, Ordering::SeqCst) < now {
                self.more.notify_waiters()
            }
            let row = body["r"].as_u64().unwrap();
            tokio::time::sleep(Duration::from_millis(1 + (row * 7) % 3)).await;
            loop {
                let more = self.more.notified();
                if self.most.load(Ordering::SeqCst) >= self.gate.load(Ordering::SeqCst) {
                    break;
                }
                more.await
            }
            while row == 0 && self.seen.lock().unwrap().len() < self.slow.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(1)).await
            }
            self.now.fetch_sub(1, Ordering::SeqCst);
            Ok(http_handler::HttpHandlerResponse {
                status: 200,
                headers: json!({}),
                data: json!({"twice": row * 2}),
            })
        })
    }
}
impl custom::CustomNodeAdapter for World {
    fn handle(
        &self,
        request: custom::CustomNodeRequest,
    ) -> Pin<Box<dyn Future<Output = NodeResult> + '_>> {
        let input = json!(request.input);
        self.note(format!("custom {}", request.node.id), &input["r"]);
        Box::pin(async move {
            Ok(NodeResponse {
                output: input.into(),
                trace_data: None,
            })
        })
    }
}
impl DecisionLoader for World {
    fn load<'a>(
        &'a self,
        key: &'a str,
    ) -> Pin<Box<dyn Future<Output = LoaderResponse> + 'a + Send>> {
        if key.starts_with("late") {
            self.note(format!("load {key}"), &json!(null))
        }
        self.decisions.load(key)
    }
    fn load_sync(&self, key: &str) -> Option<LoaderResponse> {
        (!key.starts_with("late")).then(|| self.decisions.load_sync(key))?
    }
}

type Node = (&'static str, &'static str, Value);

fn graph(nodes: &[Node], edges: &[(&str, &str)]) -> GraphContent {
    let nodes = nodes
        .iter()
        .map(|(id, kind, content)| json!({"id": id, "name": id, "type": kind, "content": content}));
    let nodes: Vec<_> = [json!({"id": "i", "name": "i", "type": "inputNode"})]
        .into_iter()
        .chain(nodes)
        .chain([json!({"id": "o", "name": "o", "type": "outputNode"})])
        .collect();
    let chain = nodes.windows(2).map(|pair| (&pair[0], &pair[1]));
    let chain = chain.map(|(a, b)| (a["id"].as_str().unwrap(), b["id"].as_str().unwrap()));
    let edges = match edges.is_empty() {
        true => chain.collect(),
        false => edges.to_vec(),
    };
    let edges = edges.iter().map(|(from, to)| {
        let (source, handle) = from
            .split_once(':')
            .map_or((*from, None), |(a, b)| (a, Some(b)));
        json!({"id": format!("{from}-{to}"), "sourceId": source, "targetId": to, "sourceHandle": handle})
    });
    let edges: Vec<_> = edges.collect();
    serde_json::from_value(json!({"nodes": nodes, "edges": edges})).unwrap()
}

/// Asks for something, and draws before and after it had to wait.
fn ask(id: &'static str) -> Node {
    let source = format!(
        "import http from 'http'; export const handler = async ({{ $nodes, ...input }}) => {{
        const a = Math.random();
        console.log('before', input.r, Object.keys($nodes));
        const {{ data }} = await http.post('{id}', {{ r: input.r }});
        const b = Math.random();
        if (input.fail === '{id}') throw new Error('no {id}');
        console.log('after', input.r);
        return {{ ...input, {id}: [a, b, Math.random(), data.twice] }};
    }};"
    );
    (id, "functionNode", json!({"source": source}))
}
fn pause(id: &'static str) -> Node {
    let source = format!(
        "export const handler = async ({{ $nodes, ...input }}) => {{
        const a = Math.random();
        await console.sleep(1 + (input.r * 5) % 3);
        return {{ ...input, {id}: [a, Math.random()] }};
    }};"
    );
    (id, "functionNode", json!({"source": source}))
}
fn old(id: &'static str) -> Node {
    let source = format!(
        "const handler = ({{ $nodes, ...input }}) => ({{ ...input, {id}: Math.random() }})"
    );
    (id, "functionNode", json!(source))
}
fn assign(id: &'static str, value: &str) -> Node {
    let fields = json!([{"id": id, "key": id, "value": value}]);
    let content = json!({"passThrough": true, "expressions": fields});
    (id, "expressionNode", content)
}
fn custom(id: &'static str) -> Node {
    (id, "customNode", json!({"kind": "k", "config": {}}))
}
fn call(id: &'static str, key: &str, looped: bool) -> Node {
    let content = match looped {
        true => {
            json!({"key": key, "executionMode": "loop", "inputField": "items", "outputPath": "items", "passThrough": true})
        }
        false => json!({"key": key}),
    };
    (id, "decisionNode", content)
}
fn each(node: Node) -> Node {
    let (id, kind, mut content) = node;
    for (key, value) in [
        ("executionMode", "loop"),
        ("inputField", "items"),
        ("outputPath", "items"),
    ] {
        content[key] = json!(value)
    }
    content["passThrough"] = json!(true);
    (id, kind, content)
}

struct Case {
    name: &'static str,
    main: GraphContent,
    /// What a row alone never shows: how many requests may be under way.
    together: bool,
}
impl Case {
    const ROWS: usize = 15;

    fn all() -> Vec<Self> {
        let case = |name, nodes: &[Node], together| Self {
            name,
            main: graph(nodes, &[]),
            together,
        };
        let evaluate = "import zen from 'zen'; import http from 'http'; export const handler = async ({ $nodes, ...input }) => {
            await http.post('zen', { r: input.r });
            const { result } = await zen.evaluate('plain', input);
            return result;
        };";
        let hits = json!({"statements": [{"id": "x", "condition": "r % 3 == 0"}, {"id": "y", "condition": "r % 3 == 1"}, {"id": "z", "condition": ""}], "hitPolicy": "first"});
        let routes = [
            ("i", "s"),
            ("s:x", "one"),
            ("s:y", "two"),
            ("s:z", "three"),
            ("one", "two"),
            ("two", "e"),
            ("three", "e"),
            ("e", "four"),
            ("four", "o"),
        ];
        let routed = [
            ("s", "switchNode", hits),
            ask("one"),
            ask("two"),
            pause("three"),
            assign("e", "r == 7 ? r.x.y : rand(1000)"),
            ask("four"),
        ];
        vec![
            case("one", &[ask("one")], true),
            case("sleep", &[pause("one"), ask("two")], true),
            case(
                "several",
                &[
                    ask("one"),
                    assign("e", "rand(1000)"),
                    old("v"),
                    ask("two"),
                    call("c", "pair", false),
                ],
                true,
            ),
            Self {
                name: "routes",
                main: graph(&routed, &routes),
                together: true,
            },
            case("items", &[each(ask("one")), ask("two")], true),
            case(
                "calls",
                &[call("c", "pair", true), assign("e", "rand(1000)")],
                true,
            ),
            case("nested", &[call("c", "deep", true), ask("four")], true),
            case("custom", &[ask("one"), custom("k"), ask("two")], false),
            case(
                "custom items",
                &[ask("one"), call("c", "host", true)],
                false,
            ),
            case(
                "late",
                &[ask("one"), call("c", "late", false), ask("two")],
                false,
            ),
            case("late items", &[call("c", "late", true)], false),
            case(
                "evaluate",
                &[("z", "functionNode", json!({"source": evaluate}))],
                false,
            ),
        ]
    }

    fn row(r: usize) -> Value {
        let fail = |k: usize| match (r * 3 + k) % 11 {
            0 => "one",
            1 => "two",
            2 => "e",
            _ => "",
        };
        let item = |k: usize| json!({"r": r, "k": k, "fail": fail(k), "items": (0..k % 3).map(|k| json!({"r": r, "k": k, "fail": fail(k + 2)})).collect::<Vec<_>>()});
        json!({"r": r, "fail": fail(9), "items": (0..r % 5).map(item).collect::<Vec<_>>()})
    }

    fn world() -> Arc<World> {
        let world = World::default();
        let check = || assign("e", "fail == 'e' ? r.x.y : rand(1000)");
        for (key, nodes) in [
            ("pair", vec![ask("one"), check(), ask("two")]),
            ("deep", vec![ask("one"), check(), call("c", "pair", true)]),
            ("host", vec![ask("one"), check(), custom("k")]),
            ("plain", vec![custom("k"), custom("l")]),
            ("late", vec![ask("one"), check(), pause("two")]),
        ] {
            world
                .decisions
                .add(key, DecisionContent::from(graph(&nodes, &[])))
        }
        Arc::new(world)
    }

    async fn answers(plan: &Program, rows: &[Value], options: EvaluationOptions) -> Vec<Value> {
        let mut run = plan.session();
        run.run(rows, options).await;
        let answer = |r| {
            let result = run.result(r).map(|v| json!(v)).map_err(|e| e.to_string());
            let trace = run.trace(r).map(|trace| {
                let mut trace = trace.document(true);
                Self::untimed(&mut trace);
                trace
            });
            json!([result, trace])
        };
        (0..rows.len()).map(answer).collect()
    }

    fn untimed(v: &mut Value) {
        match v {
            Value::Object(fields) => {
                fields.retain(|k, _| !matches!(k.as_str(), "perf" | "timings" | "msSinceRun"));
                fields.values_mut().for_each(Self::untimed)
            }
            Value::Array(items) => items.iter_mut().for_each(Self::untimed),
            _ => {}
        }
    }

    fn of(seen: &[(String, u64)], row: usize) -> Vec<&str> {
        let own = seen.iter().filter(|(_, r)| *r == row as u64);
        own.map(|(what, _)| what.as_str()).collect()
    }

    async fn check(self) {
        let world = Self::world();
        let decision = Decision::from(self.main)
            .with_loader(world.clone())
            .with_adapter(world.clone())
            .with_http_handler(Some(world.clone()));
        let plan = decision.prepare().await.unwrap();
        let rows: Vec<_> = (0..Self::ROWS).map(Self::row).collect();
        let options = |trace, limit| EvaluationOptions {
            trace,
            now: Some("2025-01-01T00:00:00Z".parse().unwrap()),
            seed: Some(5),
            network_concurrency: NonZeroUsize::new(limit).unwrap(),
            ..Default::default()
        };
        world.take();
        for trace in [false, true] {
            let first = Self::answers(&plan, &rows, options(trace, 1)).await;
            let (order, most) = world.take();
            assert_eq!(most, 1, "{}", self.name);
            assert!(first.iter().any(|row| row[0].get("Ok").is_some()));
            for limit in [3, 1_000] {
                let next = Self::answers(&plan, &rows, options(trace, limit)).await;
                let (seen, most) = world.take();
                for (r, (a, b)) in first.iter().zip(&next).enumerate() {
                    assert_eq!(a, b, "{} {limit} row {r}", self.name);
                    assert_eq!(Self::of(&order, r), Self::of(&seen, r), "{}", self.name)
                }
                if self.together {
                    assert!((2..=limit).contains(&most), "{} {limit}: {most}", self.name);
                } else {
                    assert_eq!(
                        (order.as_slice(), 1),
                        (&*seen, most),
                        "{} {limit}",
                        self.name
                    )
                }
            }
            for (r, row) in rows.iter().enumerate().filter(|_| trace) {
                let alone = EvaluationOptions {
                    seed: Some(5 + r as u64),
                    ..options(trace, 100)
                };
                let one = Self::answers(&plan, std::slice::from_ref(row), alone).await;
                assert_eq!(one[0], first[r], "{} row {r} alone", self.name);
                let (seen, _) = world.take();
                assert_eq!(Self::of(&order, r), Self::of(&seen, r), "{}", self.name);
                let _ = decision.evaluate(row.into()).await;
                let (seen, _) = world.take();
                assert_eq!(Self::of(&order, r), Self::of(&seen, r), "{} V1", self.name)
            }
        }
    }
}

#[tokio::test]
async fn rows_wait_together_without_changing_what_anyone_sees() {
    for case in Case::all() {
        case.check().await
    }
}

#[tokio::test]
async fn as_many_rows_wait_as_the_run_allows() {
    let world = Case::world();
    let rows: Vec<_> = (0..600).map(|r| json!({"r": r})).collect();
    for nodes in [&[ask("one")][..], &[ask("one"), pause("two")]] {
        let decision = Decision::from(graph(nodes, &[])).with_http_handler(Some(world.clone()));
        let plan = decision.prepare().await.unwrap();
        for limit in [1, 100, 500] {
            let options = EvaluationOptions {
                network_concurrency: NonZeroUsize::new(limit).unwrap(),
                ..Default::default()
            };
            world.gate.store(limit, Ordering::SeqCst);
            let run = Case::answers(&plan, &rows[..limit + 100], options);
            let run = tokio::time::timeout(Duration::from_secs(60), run).await;
            run.expect("rows wait together");
            let (seen, most) = world.take();
            assert_eq!((seen.len(), most), (limit + 100, limit))
        }
    }
    assert_eq!(EvaluationOptions::default().network_concurrency.get(), 100);
}

#[tokio::test]
async fn a_slow_row_holds_up_no_other() {
    let world = Case::world();
    let rows: Vec<_> = (0..20).map(|r| json!({"r": r})).collect();
    world.slow.store(rows.len(), Ordering::SeqCst);
    let decision = Decision::from(graph(&[ask("one")], &[])).with_http_handler(Some(world.clone()));
    let plan = decision.prepare().await.unwrap();
    let options = EvaluationOptions {
        network_concurrency: const { NonZeroUsize::new(3).unwrap() },
        ..Default::default()
    };
    let run = Case::answers(&plan, &rows, options);
    let answers = tokio::time::timeout(Duration::from_secs(20), run).await;
    for (r, answer) in answers.expect("the others go on").iter().enumerate() {
        assert_eq!(answer[0]["Ok"]["one"][3], json!(r * 2))
    }
}

#[tokio::test]
async fn a_row_which_waits_too_long_fails_alone() {
    let wait = |call: &str| {
        format!("export const handler = async (input) => {{ if (input.r % 5 == 2) {call}; return {{ ...input, ok: true }}; }};")
    };
    let forever = format!(
        "import http from 'http'; {}",
        wait("await http.post('x', input)")
    );
    let caught = wait("try { await console.sleep(600000) } catch { return { ok: 1 } }");
    let script = |source: String| ("one", "functionNode", json!({"source": source}));
    let items = json!((0..3).map(|k| json!({"r": k + 1})).collect::<Vec<_>>());
    let row = |r| json!({"r": r, "items": if r == 1 { items.clone() } else { json!([]) }});
    let rows: Vec<_> = (0..12).map(row).collect();
    for (node, failing) in [
        (script(wait("await console.sleep(600000)")), &[2, 7][..]),
        (script(forever), &[2, 7]),
        (script(caught), &[2, 7]),
        (
            script(format!("await 0; {}", wait("await console.sleep(600000)"))),
            &[2, 7],
        ),
        (call("c", "pair", true), &[1]),
    ] {
        let world = Case::world();
        world.gate.store(usize::MAX, Ordering::SeqCst);
        let next = assign("next", "1");
        let decision = Decision::from(graph(&[node, next], &[]))
            .with_loader(world.clone())
            .with_http_handler(Some(world));
        let plan = decision.prepare().await.unwrap();
        for limit in [1, 100] {
            let options = EvaluationOptions {
                network_concurrency: NonZeroUsize::new(limit).unwrap(),
                network_timeout: Duration::from_millis(150),
                ..Default::default()
            };
            let run = Case::answers(&plan, &rows, options);
            let answers = tokio::time::timeout(Duration::from_secs(20), run).await;
            for (r, answer) in answers.expect("no row waits forever").iter().enumerate() {
                match failing.contains(&r) {
                    true => assert!(
                        answer[0]["Err"].to_string().contains("waited too long"),
                        "row {r}: {answer}"
                    ),
                    false => assert_eq!(answer[0]["Ok"]["next"], json!(1), "row {r}"),
                }
            }
        }
    }
}
