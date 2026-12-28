use serde_json::{json, Value};
use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use zen_engine::{
    compiled::{Version, View},
    loader::{DecisionLoader, LoaderResponse, MemoryLoader},
    model::{DecisionContent, GraphContent},
    nodes::{custom, NodeResponse, NodeResult},
    Decision, DecisionEngine, EvaluationOptions, Variable,
};

#[path = "../../types/tests/support/shown.rs"]
mod shown;
use shown::shown;
#[path = "support/pack.rs"]
mod pack;
#[path = "support/replay.rs"]
#[allow(dead_code)]
mod replay;
use pack::pack;

/// Finds the decisions whose name starts with `late` only while running.
#[derive(Debug, Default)]
struct Loader(MemoryLoader);
impl DecisionLoader for Loader {
    fn load<'a>(
        &'a self,
        key: &'a str,
    ) -> Pin<Box<dyn Future<Output = LoaderResponse> + 'a + Send>> {
        self.0.load(key)
    }
    fn load_sync(&self, key: &str) -> Option<LoaderResponse> {
        (!key.starts_with("late")).then(|| self.0.load_sync(key))?
    }
}

fn change(v: &Variable) {
    match v {
        Variable::Array(items) => {
            items.borrow().iter().for_each(change);
            items.borrow_mut().push(json!(7).into())
        }
        Variable::Object(fields) => {
            fields.borrow().values().for_each(change);
            let mut fields = fields.borrow_mut();
            fields.insert_str("x", json!(99).into());
            fields.remove_str("sub");
        }
        _ => {}
    }
}

thread_local! {
    static KEPT: RefCell<Vec<Variable>> = const { RefCell::new(vec![]) };
}

/// Answers from its input. The greedy one then changes the input, which others
/// see as in V1, and at the next call what it had traced before.
#[derive(Debug)]
struct Node {
    greedy: bool,
}
impl custom::CustomNodeAdapter for Node {
    fn handle(
        &self,
        request: custom::CustomNodeRequest,
    ) -> Pin<Box<dyn Future<Output = NodeResult> + '_>> {
        let output = request.input.deep_clone();
        output.dot_remove("$nodes");
        let trace = output.deep_clone();
        if self.greedy {
            if let Some(inp @ Variable::Object(_)) = request.input.dot("inp") {
                inp.dot_insert("x", json!(99).into());
                inp.dot_remove("sub");
            }
            KEPT.replace(vec![trace.clone()]).iter().for_each(change)
        }
        Box::pin(async move {
            Ok(NodeResponse {
                output,
                trace_data: Some(trace),
            })
        })
    }
}

const CHANGE: &str = "const change = v => {
    if (!v || typeof v !== 'object') return;
    for (const k of Object.keys(v)) if (k !== '$nodes') change(v[k]);
    if (Array.isArray(v)) return void v.push(7);
    v.x = 99;
    delete v.sub;
};";
const COPY: &str = "const copy = v => JSON.parse(JSON.stringify(v ?? null));";

struct Graph {
    nodes: Vec<Value>,
    edges: Vec<Value>,
}
impl Graph {
    fn new() -> Self {
        Self {
            nodes: vec![json!({"id":"i","name":"i","type":"inputNode"})],
            edges: vec![],
        }
    }
    fn add(&mut self, id: &str, kind: &str, content: Value, from: &[&str]) {
        self.nodes
            .push(json!({"id": id, "name": id, "type": kind, "content": content}));
        for source in from {
            let id = format!("{source}-{id}");
            self.edges.push(
                json!({"id": id, "sourceId": source, "targetId": self.nodes.last().unwrap()["id"]}),
            )
        }
    }
    fn assign(&mut self, id: &str, pass: bool, fields: &[(&str, &str)], from: &[&str]) {
        let fields = fields.iter().enumerate();
        let fields: Vec<_> = fields
            .map(|(i, (key, value))| json!({"id": format!("{id}{i}"), "key": key, "value": value}))
            .collect();
        let content = json!({"passThrough": pass, "expressions": fields});
        self.add(id, "expressionNode", content, from)
    }
    fn host(&mut self, id: &str, host: &str, greedy: bool, from: &[&str]) {
        let (change, nodes) = match greedy {
            true => (CHANGE, "change(input); change(input.$nodes?.i);"),
            false => ("", ""),
        };
        let own = if greedy {
            "if (typeof inp === 'object') { inp.x = 99; delete inp.sub; }"
        } else {
            ""
        };
        let (kind, content) = match host {
            "custom" => ("customNode", json!({"kind": "k", "config": {}})),
            "script" => {
                let body = format!("const {{ $nodes, ...rest }} = input; const out = copy(rest); {nodes} return out;");
                let source =
                    format!("{COPY} {change} export const handler = input => {{ {body} }};");
                ("functionNode", json!({ "source": source }))
            }
            "field" => {
                let source = format!("export const handler = input => {{ const inp = input.inp ?? {{}}; const out = {{ inp: {{ ...inp }}, n: input.n }}; {own} return out; }};");
                ("functionNode", json!({ "source": source }))
            }
            _ => {
                let body = format!("const {{ $nodes, ...rest }} = input; const out = copy(rest); {nodes} return out;");
                let source = format!("{COPY} {change} const handler = (input) => {{ {body} }}");
                ("functionNode", json!(source))
            }
        };
        self.add(id, kind, content, from)
    }
    fn finish(mut self, from: &[&str]) -> GraphContent {
        self.add("o", "outputNode", json!({}), from);
        serde_json::from_value(json!({"nodes": self.nodes, "edges": self.edges})).unwrap()
    }
}

struct Case {
    main: GraphContent,
    children: Vec<(String, GraphContent)>,
}
impl Case {
    fn document(&self) -> Value {
        json!({"main": self.main, "children": self.children})
    }
    fn decision(&self, greedy: bool) -> Decision {
        let loader = Loader::default();
        for (key, child) in &self.children {
            loader
                .0
                .add(key.as_str(), DecisionContent::from(child.clone()))
        }
        Decision::from(self.main.clone())
            .with_loader(Arc::new(loader))
            .with_adapter(Arc::new(Node { greedy }))
    }
}

type Answer = (Result<Value, String>, Option<Value>);

fn timeless(v: &mut Value) {
    match v {
        Value::Object(fields) => {
            fields.retain(|k, _| !matches!(k.as_str(), "perf" | "performance" | "timings"));
            fields.values_mut().for_each(timeless)
        }
        Value::Array(items) => items.iter_mut().for_each(timeless),
        _ => {}
    }
}

fn row(i: i64) -> Value {
    let item = |k: i64| json!({"x": k, "sub": {"y": k + i}});
    json!({
        "n": i,
        "inp": {"x": i, "sub": {"y": i * 2}, "list": [{"k": i}, {"k": 5}]},
        "items": (0..i % 3).map(item).collect::<Vec<_>>(),
    })
}

/// Every way to run the rows, each with the answers in the order of the rows.
async fn answers(decision: &Decision, len: i64) -> Vec<(String, Vec<Answer>)> {
    let rows: Vec<_> = (0..len).map(row).collect();
    let variables: Vec<_> = rows.iter().map(Variable::from).collect();
    let columns = pack(rows.iter().map(Some).collect());
    let plan = decision.prepare().await.unwrap();
    let mut out = vec![];
    for trace in [false, true] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        let modes: [(&str, Vec<View>); 4] = [
            ("single", variables.iter().map(View::from).collect()),
            ("json", vec![View::from(&rows)]),
            ("variables", vec![View::from(&variables)]),
            ("columns", vec![View::from(columns)]),
        ];
        for (mode, views) in modes {
            let mut list = vec![];
            for view in views {
                let mut run = plan.session();
                run.run(view, options).await;
                for i in 0..view.len() {
                    let result = run.result(i).map(|v| {
                        let first = shown(&v);
                        change(&v);
                        assert_eq!(shown(&run.result(i).unwrap()), first);
                        first
                    });
                    let trace = run.trace(i).map(|t| {
                        let mut trace = t.document(true);
                        timeless(&mut trace);
                        trace
                    });
                    list.push((result.map_err(|e| e.to_string()), trace));
                }
            }
            out.push((format!("{mode} {trace}"), list))
        }
    }
    assert_eq!(json!(variables), json!(rows));
    out
}

async fn check(case: impl Fn(bool) -> Case, name: &str) {
    let mut all = vec![];
    for greedy in [false, true] {
        let case = case(greedy);
        let found = answers(&case.decision(greedy), 5).await;
        let first = case.decision(greedy).with_version(Version::V1);
        for i in 0..5 {
            let v1 = first.evaluate(Variable::from(&row(i as i64))).await;
            let v1 = v1.map(|v| shown(&v.result));
            let one = v1.as_ref().ok().or(found[0].1[i].0.as_ref().ok());
            for (mode, list) in &found {
                let context = || format!("{name} {mode} row {i}: {:#}", case.document());
                assert_eq!(list[i].0.as_ref().ok(), one, "{}", context())
            }
        }
        all.push((case, found))
    }
    let [(modest, expected), (greedy, found)] = &all[..] else {
        unreachable!("two cases")
    };
    if modest.document().to_string().contains("customNode") {
        return;
    }
    for ((mode, a), (_, b)) in expected.iter().zip(found) {
        for (i, (a, b)) in a.iter().zip(b).enumerate() {
            let context = || format!("{name} {mode} row {i}: {:#}", greedy.document());
            assert_eq!(a.0, b.0, "{}", context());
            let nodes = |t: &Option<Value>| {
                let nodes = replay::Node::read(t.as_ref()?, &row(i as i64));
                Some(format!("{nodes:#?}"))
            };
            assert_eq!(nodes(&a.1), nodes(&b.1), "trace {}", context())
        }
    }
}

const HOSTS: [&str; 4] = ["custom", "script", "field", "old"];

fn child(host: &str, greedy: bool) -> GraphContent {
    let mut g = Graph::new();
    g.assign(
        "a",
        true,
        &[("inp", "inp ?? $root"), ("same", "inp")],
        &["i"],
    );
    g.host("h", host, greedy, &["a"]);
    g.assign(
        "b",
        true,
        &[("kept", "[$nodes.i, $nodes.a, $nodes.h]")],
        &["h"],
    );
    g.finish(&["b"])
}

#[tokio::test]
async fn a_host_changes_what_it_changes_in_v1() {
    for host in HOSTS {
        for call in ["", "linked", "late"] {
            for looped in [false, true] {
                if call.is_empty() && looped {
                    continue;
                }
                let case = |greedy: bool| {
                    let mut g = Graph::new();
                    g.assign("a", true, &[("left", "inp"), ("right", "inp")], &["i"]);
                    if call.is_empty() {
                        g.host("h", host, greedy, &["a"])
                    } else {
                        let mode = if looped { "loop" } else { "single" };
                        let mut content = json!({"key": call, "executionMode": mode, "passThrough": true, "outputPath": "called"});
                        if looped {
                            content["inputField"] = json!("items")
                        }
                        g.add("h", "decisionNode", content, &["a"])
                    }
                    g.assign(
                        "s",
                        false,
                        &[("sibling", "[inp, items, left, right]")],
                        &["a"],
                    );
                    g.assign(
                        "t",
                        true,
                        &[("before", "$nodes.a"), ("first", "$nodes.i")],
                        &["h"],
                    );
                    Case {
                        main: g.finish(&["t", "s"]),
                        children: vec![(call.into(), child(host, greedy))],
                    }
                };
                check(case, &format!("{host} {call} {looped}")).await
            }
        }
    }
}

struct Random(u64);
impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 33) as usize % n
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

const KEYS: [&str; 9] = [
    "inp",
    "copy",
    "items",
    "n",
    "k",
    "inp.x",
    "inp.sub",
    "copy.x",
    "k.deep.er",
];
const VALUES: [&str; 18] = [
    "inp",
    "inp.sub",
    "items",
    "copy",
    "n",
    "(inp.x ?? 1) * 2",
    "[inp, inp]",
    "{a: inp, b: items}",
    "inp.list",
    "filter(items ?? [], (#.x ?? 0) > 0)",
    "map(items ?? [], {w: #, p: n})",
    "inp ?? {}",
    "$nodes.i.inp",
    "$nodes.i",
    "merge([inp ?? {}, {z: 1}])",
    "$root",
    "{x: 1, sub: {y: 2}}",
    "[{x: 1, sub: inp}, {x: 2}]",
];

fn random(seed: u64, greedy: bool) -> Case {
    let mut r = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    fn graph(
        r: &mut Random,
        keys: &[&str],
        size: usize,
        calls: &[&str],
        greedy: bool,
    ) -> GraphContent {
        let mut g = Graph::new();
        let mut ids = vec!["i".to_string()];
        let mut free = vec![true];
        for k in 0..size {
            let id = format!("n{k}");
            let mut from = vec![r.below(ids.len().min(3)) + ids.len() - ids.len().min(3)];
            if r.below(3) == 0 {
                from.push(r.below(ids.len()))
            }
            from.sort();
            from.dedup();
            from.iter().for_each(|&i| free[i] = false);
            let from: Vec<&str> = from.iter().map(|&i| ids[i].as_str()).collect();
            let pass = r.below(3) > 0;
            match r.below(10) {
                0..=3 => {
                    let mut fields: Vec<(&str, &str)> = vec![];
                    for _ in 0..1 + r.below(3) {
                        fields.push((r.pick(keys), r.pick(&VALUES)))
                    }
                    g.assign(&id, pass, &fields, &from)
                }
                4 => {
                    let mut cell = || json!(r.pick(&VALUES));
                    let rules = json!([
                        {"_id": "r1", "a": "> 2", "b": cell(), "c": cell()},
                        {"_id": "r2", "a": "", "b": cell(), "c": ""},
                    ]);
                    let policy = ["first", "collect"][usize::from(!pass)];
                    let content = json!({
                        "hitPolicy": policy,
                        "passThrough": pass && policy == "first",
                        "inputs": [{"id": "a", "name": "a", "field": "n ?? 0"}],
                        "outputs": [{"id": "b", "name": "b", "field": "copy"}, {"id": "c", "name": "c", "field": "k"}],
                        "rules": rules,
                    });
                    g.add(&id, "decisionTableNode", content, &from)
                }
                5..=7 if calls.is_empty() || r.below(2) == 0 => {
                    let host = [0, 0, 1, 1, 2, 2, 3][r.below(7)];
                    g.host(&id, HOSTS[host], greedy, &from)
                }
                5..=8 if !calls.is_empty() => {
                    let looped = r.below(2) == 0;
                    let mode = if looped { "loop" } else { "single" };
                    let mut content =
                        json!({"key": r.pick(calls), "executionMode": mode, "passThrough": pass});
                    if looped {
                        content["inputField"] = json!("items ?? []")
                    } else if r.below(2) == 0 {
                        content["inputField"] = json!("inp ?? {}")
                    }
                    if looped || r.below(2) == 0 {
                        content["outputPath"] = json!(r.pick(&["called", "items", "inp"]))
                    }
                    g.add(&id, "decisionNode", content, &from)
                }
                _ => g.assign(&id, true, &[("k", "inp")], &from),
            }
            ids.push(id);
            free.push(true)
        }
        let ends = ids.iter().zip(&free).filter(|(_, free)| **free);
        let ends: Vec<&str> = ends.map(|(id, _)| id.as_str()).collect();
        g.finish(&ends)
    }
    let keys = &KEYS[..if seed % 2 == 0 { 5 } else { 9 }];
    let leaf = 1 + r.below(3);
    let mut children = vec![];
    for key in ["leaf", "lateleaf"] {
        children.push((key.to_string(), graph(&mut r, keys, leaf, &[], greedy)))
    }
    for key in ["linked", "late"] {
        let size = 1 + r.below(3);
        children.push((
            key.to_string(),
            graph(&mut r, keys, size, &["leaf", "lateleaf"], greedy),
        ))
    }
    let size = 2 + r.below(5);
    Case {
        main: graph(&mut r, keys, size, &["linked", "late", "leaf"], greedy),
        children,
    }
}

#[tokio::test]
async fn hosts_in_random_graphs_change_what_they_change_in_v1() {
    let number = |key: &str, or| {
        let set = std::env::var(key).ok();
        set.and_then(|v| v.parse().ok()).unwrap_or(or)
    };
    let from: u64 = number("SEED", 0);
    for seed in from..from + number("GRAPHS", 60) {
        let case = |greedy| random(seed, greedy);
        check(case, &format!("seed {seed}")).await
    }
}

#[tokio::test]
async fn changing_a_policy_result_changes_neither_input_nor_session() {
    let property = |name: &str, kind: &str| json!({"id": name, "name": name, "type": kind});
    let block = |key: &str, value: &str| json!({"id": key, "type": "expression", "props": {"data": {"key": key, "value": value}}});
    let properties = [
        property("x", "number"),
        json!({"id": "tags", "name": "tags", "type": "string", "array": true}),
    ];
    let policy = json!({"blocks": [
        {"id": "m", "type": "dataModel", "props": {"data": {"name": "order", "scope": "entity", "properties": properties}}},
        block("order.y", "order.x + 1"),
        block("order.copy", "order.tags"),
    ]});
    let policy: DecisionContent = serde_json::from_value(policy).unwrap();
    let loader = MemoryLoader::default();
    loader.add("main", policy);
    let engine = DecisionEngine::default().with_loader(Arc::new(loader));
    let program = engine.prepare("main", &[]).await.unwrap();
    let row = json!({"order": {"x": 1, "tags": ["a", "b"]}});
    let input = Variable::from(&row);
    let mut run = program.session();
    run.run(&input, Default::default()).await;
    let result = run.result(0).unwrap();
    let first = json!(result);
    assert_eq!(first["order"]["copy"], row["order"]["tags"]);
    change(&result);
    assert_eq!(json!(run.result(0).unwrap()), first);
    assert_eq!(json!(input), row);
}
