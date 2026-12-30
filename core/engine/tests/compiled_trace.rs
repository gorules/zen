#[path = "../../types/tests/support/shown.rs"]
mod shown;
use shown::shown;
#[path = "support/envelope.rs"]
mod envelope;
#[path = "support/replay.rs"]
mod replay;

use replay::{Execution, Node};
use serde_json::{json, Value};
use std::{collections::BTreeMap, future::Future, pin::Pin, sync::Arc};
use zen_engine::{
    compiled::Program,
    loader::{DecisionLoader, LoaderResponse, MemoryLoader},
    model::DecisionContent,
    nodes::{custom, NodeError, NodeResponse, NodeResult},
    DecisionEngine, EvaluationOptions, Variable,
};

/// Finds `late` only while the decision runs.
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
        (key != "late").then(|| self.0.load_sync(key))?
    }
}

/// Answers with the kind of value its configuration asks for.
#[derive(Debug)]
struct Custom;
impl custom::CustomNodeAdapter for Custom {
    fn handle(
        &self,
        request: custom::CustomNodeRequest,
    ) -> Pin<Box<dyn Future<Output = NodeResult> + '_>> {
        let mut input = json!(request.input);
        input.as_object_mut().and_then(|o| o.remove("$nodes"));
        let output = match request.node.config["answer"].as_str().unwrap() {
            "record" => json!({"a": input["r"], "$d": {"$literal": input["a"]}, "k": 1}),
            "list" => json!([input["a"], {"k": input["b"]}]),
            "scalar" => json!("text"),
            "null" => Value::Null,
            "same" => input,
            _ => Value::Bool(false),
        };
        let failed = output == false;
        Box::pin(async move {
            let details = Some(Variable::from(json!({"$redacted": 1})));
            if failed {
                let node_id = request.node.id.clone();
                return Err(NodeError {
                    node_id,
                    trace: details,
                    source: "no answer".into(),
                });
            }
            Ok(NodeResponse {
                output: output.into(),
                trace_data: details,
            })
        })
    }
}

fn traced() -> EvaluationOptions {
    EvaluationOptions {
        trace: true,
        ..Default::default()
    }
}

/// Decisions which may call each other.
#[derive(Clone)]
struct Documents(BTreeMap<&'static str, Value>);
impl Documents {
    /// An input node and one other.
    fn one(kind: &str, content: Value) -> Self {
        let node = |id: &str, kind: &str, content: Value| json!({"id": id, "name": id, "type": kind, "content": content});
        let nodes = [node("i", "inputNode", json!({})), node("n", kind, content)];
        let edges = [json!({"id": "e", "sourceId": "i", "targetId": "n"})];
        Self([("main", json!({ "nodes": nodes, "edges": edges }))].into())
    }
    fn engine(&self, main: &Value) -> DecisionEngine {
        let loader = Loader::default();
        let add = |key: &str, v: &Value| {
            let document: DecisionContent = serde_json::from_value(v.clone()).unwrap();
            loader.0.add(key, document)
        };
        self.0.iter().for_each(|(key, v)| add(key, v));
        add("start", main);
        let engine = DecisionEngine::default().with_loader(Arc::new(loader));
        engine.with_adapter(Arc::new(Custom))
    }
    async fn prepare(&self, main: Value) -> Program {
        self.engine(&main).prepare("start", &[]).await.unwrap()
    }
    /// What every request returns, untraced.
    async fn results(&self, main: Value, rows: &[Value]) -> Vec<Option<Value>> {
        let program = self.prepare(main).await;
        let mut session = program.session();
        session.run(rows, Default::default()).await;
        let result = |i| session.result(i).ok().map(|v| shown(&v));
        (0..rows.len()).map(result).collect()
    }
    /// The graph up to a node, which then returns what that node returns,
    /// or what reaches it. What ran before it stays, as it can have written
    /// into records which the node holds as well, and returns nothing.
    fn upto(graph: &Value, id: &str, input: bool, before: &[String]) -> Value {
        let edges = graph["edges"].as_array().unwrap();
        let mut keep = vec![json!(id)];
        keep.extend(before.iter().map(|id| json!(id)));
        let mut at = 0;
        while at < keep.len() {
            let into = edges.iter().filter(|e| e["targetId"] == keep[at]);
            let from: Vec<_> = into.map(|e| e["sourceId"].clone()).collect();
            keep.extend(from);
            at += 1
        }
        let within = |list: &str, key: &str| -> Vec<Value> {
            let all = graph[list].as_array().unwrap().iter();
            all.filter(|v| keep.contains(&v[key])).cloned().collect()
        };
        let mut nodes = within("nodes", "id");
        for node in nodes.iter_mut().filter(|n| input && n["id"] == id) {
            *node = json!({"id": id, "name": id, "type": "outputNode", "content": {}})
        }
        let mut edges = within("edges", "targetId");
        if !input {
            nodes.push(json!({"id": "end", "name": "end", "type": "outputNode", "content": {}}));
            let node = nodes.iter().find(|n| n["id"] == id).unwrap();
            let arms = node["content"]["statements"].as_array();
            let arms = arms.map_or(vec![Value::Null], |list| {
                list.iter().map(|arm| arm["id"].clone()).collect()
            });
            edges.extend(arms.into_iter().map(|arm| {
                json!({"id": format!("end{arm}"), "sourceId": id, "targetId": "end", "sourceHandle": arm})
            }))
        }
        let last = if input { id } else { "end" };
        let ends = |n: &Value| n["id"] != last && edges.iter().all(|e| e["sourceId"] != n["id"]);
        let loose: Vec<_> = nodes.iter().filter(|n| ends(n)).cloned().collect();
        for node in loose {
            let sink = format!("sink {}", node["id"]);
            edges.push(json!({"id": sink, "sourceId": node["id"], "targetId": sink}));
            nodes.push(json!({"id": sink, "name": sink, "type": "customNode", "content": {"kind": "c", "config": {"answer": "null"}}}))
        }
        json!({"nodes": nodes, "edges": edges})
    }
    /// Every node received what the graph cut before it returns, and returned
    /// what the graph cut after it returns, where a scalar is an empty record.
    fn check<'f>(
        &'f self,
        graph: &'f Value,
        rows: Vec<(Value, Vec<Node>)>,
    ) -> Pin<Box<dyn Future<Output = usize> + 'f>> {
        Box::pin(async move {
            let (rows, read): (Vec<Value>, Vec<Vec<Node>>) = rows.into_iter().unzip();
            if rows.is_empty() {
                return 0;
            }
            let mut count = 0;
            for node in graph["nodes"].as_array().unwrap() {
                let id = node["id"].as_str().unwrap();
                let find = |nodes: &Vec<Node>| nodes.iter().find(|n| n.id == id).cloned();
                let found: Vec<_> = read.iter().map(find).collect();
                if found.iter().all(Option::is_none) {
                    continue;
                }
                let before = read.iter().filter(|nodes| find(nodes).is_some());
                let before = before.flat_map(|nodes| nodes.iter().take_while(|n| n.id != id));
                let mut before: Vec<_> = before.map(|n| n.id.clone()).collect();
                before.sort();
                before.dedup();
                let outputs = self
                    .results(Self::upto(graph, id, false, &before), &rows)
                    .await;
                let first = node["type"] == "inputNode";
                let inputs = match first {
                    true => rows.iter().cloned().map(Some).collect(),
                    false => {
                        self.results(Self::upto(graph, id, true, &before), &rows)
                            .await
                    }
                };
                let mut calls = vec![];
                for (i, node) in found.into_iter().enumerate() {
                    let Some(node) = node else { continue };
                    let context = || format!("{id} {} {graph}", rows[i]);
                    let input = match first {
                        true => node.input,
                        false => replay::merge(json!({}), node.input, &[]),
                    };
                    assert_eq!(Some(input), inputs[i], "input of {}", context());
                    let returned = node.output.map(|v| replay::merge(json!({}), v, &[]));
                    assert_eq!(returned, outputs[i], "output of {}", context());
                    calls.extend(node.calls.into_iter().map(|c| (c.input, c.nodes)));
                    count += 1
                }
                if let Some(child) = self.0.get(node["content"]["key"].as_str().unwrap_or("")) {
                    count += self.check(child, calls).await
                }
            }
            count
        })
    }
    /// Replays the traces of a graph, alone and in a batch.
    async fn replays(&self, rows: &[Value]) -> usize {
        let graph = &self.0["main"];
        let program = self.prepare(graph.clone()).await;
        let mut session = program.session();
        session.run(rows, traced()).await;
        let results = (0..rows.len()).map(|i| session.result(i).ok().map(|v| shown(&v)));
        let untraced = self.results(graph.clone(), rows).await;
        assert_eq!(results.collect::<Vec<_>>(), untraced, "{graph}");
        let mut alone = program.session();
        for (row, expected) in rows.iter().zip(untraced) {
            alone.run(row, Default::default()).await;
            let result = alone.result(0).ok().map(|v| shown(&v));
            assert_eq!(result, expected, "{row} alone {graph}")
        }
        let read = |(i, row): (usize, &Value)| {
            let text = session.trace(i).unwrap().as_str();
            let trace: Value = serde_json::from_str(text).unwrap();
            envelope::validate(&trace).unwrap_or_else(|e| panic!("{e} {trace}"));
            (row.clone(), Node::read(&trace, row))
        };
        let read = rows.iter().enumerate().map(read).collect();
        self.check(graph, read).await
    }
}

struct Random {
    state: u64,
    /// Whether decisions may hold JavaScript and call one that is only found
    /// while they run.
    open: bool,
}
impl Random {
    fn new(seed: u64) -> Self {
        let state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let open = seed % 3 == 0;
        Self { state, open }
    }
    fn below(&mut self, n: usize) -> usize {
        self.state ^= self.state << 13;
        self.state ^= self.state >> 7;
        self.state ^= self.state << 17;
        (self.state >> 11) as usize % n
    }
    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len())]
    }
    fn chance(&mut self, of: usize) -> bool {
        self.below(of) == 0
    }
    fn entry(&mut self) -> (&'static str, &'static str) {
        const KEYS: [&str; 18] = [
            "a",
            "b",
            "k",
            "m",
            "m.x",
            "m.y",
            "m.x.y",
            "r",
            "r.a",
            "~s",
            "$d",
            "x/y",
            "id",
            "key",
            "value",
            "list",
            "basket.items",
            "$redacted",
        ];
        const VALUES: [&str; 28] = [
            "a",
            "b",
            "1",
            "null",
            "{}",
            "[]",
            "[1, 2, 3, 4]",
            "'text'",
            "'/a'",
            "r.a",
            "r",
            "k",
            "m",
            "list",
            "basket",
            "{x: a, '$y': b}",
            "{'$literal': r}",
            "{'$from': 'input', n: null}",
            "[r, r]",
            "[{k: a}, {k: null}]",
            "$nodes.n0.r",
            "a + 1",
            "d('2024-01-01')",
            "$root.r",
            "r.a = 7; r",
            "z.w = a; z",
            "z.w = r; z.v = 2",
            "z = r; z.a = 9; z",
        ];
        let key = self.pick(&KEYS);
        (key, self.pick(&VALUES))
    }
    /// What a transform works on and where its results go.
    fn attributes(&mut self) -> Value {
        const LISTS: [&str; 14] = [
            "list",
            "list",
            "basket.items",
            "at[0].list",
            "$nodes.n0.list",
            "$root.list",
            "[{k: 1}, {k: 2}]",
            "[{k: 1}]",
            "[]",
            "[r, r, 3]",
            "map(list, {v: #})",
            "r.z",
            "none.list",
            "a",
        ];
        const PARTS: [&str; 10] = [
            "r",
            "basket",
            "at[0]",
            "r.a",
            "none.x",
            "'/a'",
            "{a: b, r: r}",
            "$nodes.n0.r",
            "a",
            "a + 1",
        ];
        const PATHS: [&str; 8] = ["p", "q.z", "basket.items", "list", "x/y", "r", "m.x", "$d"];
        let looped = self.below(5) < 2;
        let field = match (looped, self.chance(8)) {
            (true, false) => Some(self.pick(&LISTS)),
            (false, _) if self.chance(3) => Some(self.pick(&PARTS)),
            _ => None,
        };
        let path = self.chance(2).then(|| self.pick(&PATHS));
        json!({"executionMode": if looped { "loop" } else { "single" }, "inputField": field,
            "outputPath": path, "passThrough": self.below(3) > 0})
    }
    fn node(&mut self, i: usize, calls: &[&str]) -> Value {
        let (kind, own) = match self.below(12) {
            0 | 1 => {
                const TESTS: [&str; 5] = ["a == 1", "true", "b == null", "false", "a + 1 > 2"];
                let id = self.pick(&["h1", "$h1"]);
                let content = json!({"hitPolicy": self.pick(&["first", "collect"]), "statements": [
                    {"id": "h0", "condition": self.pick(&TESTS)}, {"id": id, "condition": ""}]});
                ("switchNode", content)
            }
            2 | 3 if !calls.is_empty() => ("decisionNode", json!({"key": self.pick(calls)})),
            4 | 5 => ("decisionTableNode", self.table()),
            6 => {
                const ANSWERS: [&str; 6] = ["record", "list", "scalar", "null", "same", "fail"];
                let answer = self.pick(&ANSWERS);
                (
                    "customNode",
                    json!({"kind": "c", "config": {"answer": answer}}),
                )
            }
            7 if self.open && self.chance(2) => {
                const RETURNS: [&str; 5] = [
                    "({ ...input, a: input.b })",
                    "({ r: input.r, $d: [input.a] })",
                    "[input.a]",
                    "null",
                    "input.r.a.x.y",
                ];
                let value = self.pick(&RETURNS);
                let source = format!(
                    "export const handler = async (input) => {{ console.log(1); return {value}; }};"
                );
                ("functionNode", json!({ "source": source }))
            }
            _ => {
                let count = self.below(4);
                let entries = (0..count).map(|k| {
                    let (key, value) = self.entry();
                    json!({"id": format!("e{k}"), "key": key, "value": value})
                });
                let entries: Vec<_> = entries.collect();
                ("expressionNode", json!({ "expressions": entries }))
            }
        };
        let mut content = own;
        if !matches!(kind, "switchNode" | "customNode" | "functionNode") {
            let attributes = self.attributes();
            let fields = content.as_object_mut().unwrap();
            fields.extend(attributes.as_object().unwrap().clone())
        }
        json!({"id": format!("n{i}"), "name": format!("n{i}"), "type": kind, "content": content})
    }
    fn table(&mut self) -> Value {
        let count = 1 + self.below(2);
        let outputs: Vec<_> = (0..count).map(|_| self.entry().0).collect();
        let hit = self.pick(&["first", "first", "collect"]);
        let input = self.pick(&["in", "$redacted", "$literal"]);
        let field = self.pick(&["a", "k", "len(keys($root))"]);
        let rule = |random: &mut Self, i: usize| {
            let mut rule = json!({"_id": format!("r{i}"), "_description": "text",
                input: random.pick(&["1", "2", "> 1", "", ""])});
            for j in 0..count {
                rule[format!("o{j}")] = json!(random.entry().1)
            }
            rule
        };
        let size = 1 + self.below(3);
        let rules: Vec<_> = (0..size).map(|i| rule(self, i)).collect();
        let outputs = outputs.iter().enumerate();
        let outputs: Vec<_> = outputs
            .map(|(j, field)| json!({"id": format!("o{j}"), "field": field}))
            .collect();
        json!({"hitPolicy": hit, "inputs": [{"id": input, "field": field}], "outputs": outputs, "rules": rules})
    }
    fn graph(&mut self, most: usize, calls: &[&str]) -> Value {
        let size = 2 + self.below(most);
        let mut nodes = vec![json!({"id": "n0", "name": "n0", "type": "inputNode", "content": {}})];
        let mut edges = vec![];
        for i in 1..size {
            nodes.push(self.node(i, calls));
            let mut from: Vec<_> = (0..1 + self.below(4) / 2).map(|_| self.below(i)).collect();
            from.sort_unstable();
            from.dedup();
            for j in from {
                let arms = &nodes[j]["content"]["statements"];
                let arm = arms.get(self.below(2)).map(|arm| arm["id"].clone());
                edges.push(
                    json!({"id": format!("e{j}-{i}"), "sourceId": format!("n{j}"),
                    "targetId": format!("n{i}"), "sourceHandle": arm}),
                )
            }
        }
        json!({"nodes": nodes, "edges": edges})
    }
    fn documents(&mut self) -> Documents {
        let leaf = self.graph(3, &[]);
        let child = self.graph(4, &["leaf"]);
        let late = self.graph(4, &["leaf"]);
        let calls = ["child", "leaf", "late"];
        let main = self.graph(6, if self.open { &calls } else { &calls[..2] });
        Documents(
            [
                ("leaf", leaf),
                ("child", child),
                ("late", late),
                ("main", main),
            ]
            .into(),
        )
    }
}

fn requests() -> Vec<Value> {
    vec![
        json!({"a": 1, "b": null, "r": {"a": 5, "z": [1, {"q": 2}]}, "list": [{"k": 1}, {"k": 2}],
            "basket": {"currency": "EUR", "items": [{"k": 1, "a": 2}, {"a": 3}]},
            "at": [{"list": [{"k": 5}]}], "at[0]": {"list": [{"k": 6}, {"k": 7}]}}),
        json!({"a": 2, "b": "text", "r": {"a": false}, "k": {"x": 1, "w": {"$v": 3}}, "list": [],
            "basket": {"items": [], "$redacted": true}, "m": {"x": {"y": 1}, "w": 2}}),
        json!({"a": {"x": 1}, "b": [1, 2], "r": 7, "list": [{"k": 1, "r": {"a": 1}}, 5, null, [1]],
            "m": 4, "at": [{"list": []}], "x/y": {"~1": 2}, "none": 3}),
        json!({"a": 1, "list": [{"a": 1}, {"a": 1}, {"a": "x"}, {"a": 1}], "r": {"z": [{"a": 1}, {"a": 1}]}}),
        json!({}),
    ]
}

#[tokio::test]
async fn random_graphs_replay() {
    let rows = requests();
    let mut count = 0;
    for seed in seeds(1500) {
        let documents = Random::new(seed).documents();
        count += documents.replays(&rows).await
    }
    println!("{count} nodes")
}

/// A policy over a customer and its companies. Later blocks may use what
/// earlier ones wrote.
fn policy(random: &mut Random) -> Value {
    let property = |name: &str, kind: &str, optional: bool| json!({"id": name, "name": name, "type": kind, "optional": optional, "array": false});
    let model = |name: &str, properties: Vec<Value>| {
        json!({"id": name, "type": "dataModel", "props": {"data":
            {"name": name, "scope": "entity", "properties": properties}}})
    };
    let companies = json!({"id": "l", "name": "companies", "type": "relationship",
        "target": "company", "optional": false, "array": true});
    let customer = [
        companies,
        property("base", "number", false),
        property("note", "string", true),
    ];
    let company = [
        property("revenue", "number", false),
        property("size", "number", true),
        property("tag", "string", true),
    ];
    let mut blocks = vec![
        model("customer", customer.into()),
        model("company", company.into()),
    ];
    let numbers = ["customer.base", "company.revenue", "company.size"];
    let texts = ["customer.note", "company.tag"];
    let mut known: Vec<(String, bool)> = numbers.map(|name| (name.into(), true)).into();
    known.extend(texts.map(|name| (name.into(), false)));
    for i in 0..1 + random.below(5) {
        let member = random.below(4) > 0;
        let entity = if member { "company" } else { "customer" };
        let within = known
            .iter()
            .filter(|(name, _)| member || name.starts_with("customer"));
        let (numbers, texts): (Vec<_>, Vec<_>) = within.cloned().partition(|k| k.1);
        let name = |random: &mut Random, number: bool| {
            let names = if number { &numbers } else { &texts };
            names[random.below(names.len())].0.clone()
        };
        let test = |random: &mut Random| {
            let number = random.chance(2);
            let (a, b) = (name(random, number), name(random, number));
            match random.below(4) {
                0 => format!("{a} == null"),
                1 if number => format!("{a} == 1"),
                1 => format!("{a} == 'x'"),
                2 => format!("{a} != {b}"),
                _ => format!("{a} == {b}"),
            }
        };
        let value = |random: &mut Random, form: usize| {
            let (number, text) = (name(random, true), name(random, false));
            match form {
                0 | 1 => match random.below(5) {
                    0 => "1".into(),
                    1 => format!("{number} == null ? 0 : {number}"),
                    2 => format!("{number} + 1"),
                    _ => number,
                },
                2 if random.chance(2) => "'text'".into(),
                2 => text,
                3 => format!("{{'$v': {number}, x: {text}}}"),
                4 => format!("[{number}, 1]"),
                _ => "null".into(),
            }
        };
        let form = random.below(5);
        let key = format!("{entity}.{}{i}", random.pick(&["f", "$g", "n.h", "~x/"]));
        let (kind, data) = match random.below(4) {
            0 => (
                "expression",
                json!({"key": key, "value": value(random, form)}),
            ),
            1 => {
                let count = 1 + random.below(3);
                let arms = (0..count).map(|k| {
                    json!({"id": format!("a{k}"), "condition": test(random), "value": value(random, form)})
                });
                let mut arms: Vec<_> = arms.collect();
                arms.push(json!({"id": "else", "condition": "", "value": value(random, form)}));
                ("match", json!({"key": key, "arms": arms}))
            }
            2 => {
                let condition =
                    json!({"id": "c", "expression": test(random), "operator": "and", "depth": 0});
                (
                    "assertion",
                    json!({"output": key, "conditions": [condition]}),
                )
            }
            _ => {
                let number = random.chance(2);
                let field = name(random, number);
                let tests = if number {
                    ["1", "> 1", "null", ""]
                } else {
                    ["'x'", "'y'", "null", ""]
                };
                let forms = [form, random.below(5)];
                let count = 1 + random.below(2);
                let outputs = (0..count).map(|k| {
                    let name = if k == 0 {
                        key.clone()
                    } else {
                        format!("{key}b")
                    };
                    json!({"id": format!("o{k}"), "field": name})
                });
                let outputs: Vec<_> = outputs.collect();
                let rules = (0..1 + random.below(3)).map(|k| {
                    let mut rule = json!({"_id": format!("r{k}"),
                        "in": random.pick(&tests)});
                    for k in 0..count {
                        if random.below(4) > 0 {
                            rule[format!("o{k}")] = json!(value(random, forms[k]))
                        }
                    }
                    rule
                });
                let rules: Vec<_> = rules.collect();
                (
                    "decisionTable",
                    json!({"hitPolicy": random.pick(&["first", "collect"]),
                    "inputs": [{"id": "in", "field": field}], "outputs": outputs, "rules": rules}),
                )
            }
        };
        let plain = key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.');
        if plain && matches!(kind, "expression" | "match") && form < 3 {
            known.push((key, form < 2))
        }
        blocks.push(json!({"id": format!("b{i}"), "type": kind, "props": {"data": data}}))
    }
    json!({ "blocks": blocks })
}

/// The writes of a trace lead to the result, and every member of a list has
/// the reads, operands and values it has when it is the only one. A block runs
/// for the whole list if one member needs it, so others may add operands.
#[tokio::test]
async fn random_policies_replay() {
    let request =
        |base: Value, companies: Value| json!({"customer": {"base": base, "companies": companies}});
    let company = |revenue: i64, size: Value| json!({"revenue": revenue, "size": size});
    let rows = vec![
        request(
            json!(1),
            json!([company(1, json!(1)), company(2, Value::Null), {"revenue": 1},
            {"revenue": 3, "tag": "x", "size": 1}, {"revenue": 1, "tag": "y"}]),
        ),
        request(json!(2), json!([])),
        request(json!(3), json!([{"revenue": 1, "tag": "x"}])),
        json!({"customer": {"base": 1, "note": "x", "companies": [company(1, json!(1)), company(1, json!(1)),
            {"revenue": 2, "note": 1}]}}),
        request(
            json!(1),
            json!([company(1, json!(1)), {"revenue": "text", "tag": "x"}, company(3, Value::Null)]),
        ),
    ];
    let mut alone = vec![];
    for row in &rows {
        for (i, company) in row["customer"]["companies"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
        {
            let mut one = row.clone();
            one["customer"]["companies"] = json!([company]);
            alone.push((row, i, one))
        }
    }
    let (mut count, mut refused, mut failed) = (0, 0, 0);
    for seed in seeds(3000) {
        let document = policy(&mut Random::new(seed));
        let loader = MemoryLoader::default();
        loader.add(
            "start",
            serde_json::from_value::<DecisionContent>(document.clone()).unwrap(),
        );
        let engine = DecisionEngine::default().with_loader(Arc::new(loader));
        let program = match engine.prepare("start", &[]).await {
            Ok(program) => program,
            Err(_) => {
                refused += 1;
                continue;
            }
        };
        let read = |session: &zen_engine::compiled::Session, i: usize| {
            let trace: Value = serde_json::from_str(session.trace(i).unwrap().as_str()).unwrap();
            envelope::validate(&trace).unwrap_or_else(|e| panic!("{e} {trace}"));
            (Execution::read(&trace), trace)
        };
        let singles: Vec<_> = alone.iter().map(|v| v.2.clone()).collect();
        let mut single = program.session();
        single.run(&singles, traced()).await;
        let mut plain = program.session();
        plain.run(&rows, Default::default()).await;
        let mut session = program.session();
        session.run(&rows, traced()).await;
        for (i, row) in rows.iter().enumerate() {
            let (executions, trace) = read(&session, i);
            let result = plain.result(i).ok().map(|v| json!(v));
            assert_eq!(
                result,
                session.result(i).ok().map(|v| json!(v)),
                "{document}"
            );
            let Some(result) = result else {
                failed += 1;
                continue;
            };
            let mut replayed = row.clone();
            for (path, v) in executions.iter().flat_map(|e| e.writes.clone()) {
                replay::set(&mut replayed, &path, v)
            }
            assert_eq!(replayed, result, "{document} {row} {trace}");
            for (k, (_, member, _)) in alone.iter().enumerate().filter(|(_, v)| v.0 == row) {
                if single.result(k).is_err() {
                    continue;
                }
                let (lone, text) = read(&single, k);
                let own = |all: &[Execution], member: usize| -> Vec<Execution> {
                    let name = format!("/customer/companies/{member}");
                    all.iter()
                        .filter(|e| e.member.as_ref() == Some(&name))
                        .cloned()
                        .collect()
                };
                let (many, lone) = (own(&executions, *member), own(&lone, 0));
                for (at, b) in lone.iter().enumerate() {
                    let a = many.iter().find(|a| a.block == b.block).unwrap();
                    let context = || format!("{document} {row} {trace} {text}");
                    let extra = |k: &&String| {
                        b.operands.contains(k)
                            || lone[..at]
                                .iter()
                                .any(|l| l.writes.iter().any(|w| w.0.ends_with(&k[8..])))
                    };
                    let operands: Vec<_> = a.operands.iter().filter(extra).collect();
                    assert_eq!(a.reads, b.reads, "{}", context());
                    assert_eq!(
                        operands,
                        b.operands.iter().collect::<Vec<_>>(),
                        "{}",
                        context()
                    );
                    let field = |path: &str| path.splitn(5, '/').last().unwrap().to_string();
                    let values = |e: &Execution| {
                        e.writes
                            .iter()
                            .map(|w| (field(&w.0), w.1.clone()))
                            .collect::<BTreeMap<_, _>>()
                    };
                    assert_eq!(values(a), values(b), "{}", context());
                    count += 1
                }
            }
        }
    }
    println!("{count} members, {refused} policies refused, {failed} rows failed");
    assert!(count > 0 && failed > 0)
}

fn seeds(count: u64) -> std::ops::Range<u64> {
    let set = |name| std::env::var(name).ok().map(|v| v.parse().unwrap());
    let from = set("TRACE_SEED").unwrap_or(1);
    from..from + set("TRACE_SEEDS").unwrap_or(count)
}

fn entries(list: &[(&str, &str)]) -> Value {
    let list = list.iter().enumerate();
    let list = list.map(|(i, (k, v))| json!({"id": format!("e{i}"), "key": k, "value": v}));
    list.collect()
}

#[tokio::test]
async fn every_short_form_is_exact() {
    let plain = |list: &[(&str, &str)]| json!({"passThrough": true, "expressions": entries(list)});
    let each = |field: &str, path: Value, list: &[(&str, &str)]| {
        json!({"passThrough": true, "executionMode": "loop", "inputField": field,
            "outputPath": path, "expressions": entries(list)})
    };
    let x = [("x", "k + 1")];
    let expressions = [
        plain(&[("a.b", "1"), ("a", "{}")]),
        plain(&[("a", "{c: 2}"), ("a.b", "1")]),
        plain(&[("a.b", "1"), ("a", "5")]),
        plain(&[("a", "{'$redacted': true, x: {'$omitted': 1}}")]),
        plain(&[("$redacted", "true"), ("b", "{'$literal': 1}")]),
        plain(&[("a", "1"), ("a", "{x: {'$redacted': true}}")]),
        each("[{k: 1}, {k: 2}]", Value::Null, &x),
        each("[{k: 1}]", json!("r"), &[("x", "k + 1"), ("x.y", "2")]),
        each("[{k: 1}, {k: 2}]", json!("r"), &[("$redacted", "true")]),
        each("[{k: 1}, {k: 2}]", json!("r"), &[]),
        each("[{k: 1}, {k: 2}, {k: 3}]", json!("r"), &[]),
        each("at[0].list", json!("r"), &x),
        each("$nodes.i.list", json!("r"), &x),
        each("list", json!("list"), &x),
        each("basket.items", json!("basket.items"), &x),
    ];
    let row = json!({"q": 1, "at": [{"list": [{"k": 5}, {"k": 6}]}],
        "at[0]": {"list": [{"k": 9}]}, "list": [{"k": 7}, {"k": 8}],
        "basket": {"currency": "EUR", "items": [{"k": 1}, {"k": 2}]}});
    let table = json!({"hitPolicy": "first", "inputs": [{"id": "$redacted", "field": "q"}],
        "outputs": [{"id": "$omitted", "field": "$literal"}],
        "rules": [{"_id": "$r", "$redacted": "1", "$omitted": "{'$from': 2}"}]});
    let cases = expressions.map(|content| ("expressionNode", content));
    for (kind, content) in cases.into_iter().chain([("decisionTableNode", table)]) {
        for count in [1, 9] {
            let documents = Documents::one(kind, content.clone());
            assert_eq!(
                documents.replays(&vec![row.clone(); count]).await,
                2 * count
            )
        }
    }
}

#[tokio::test]
async fn deep_values_reach_the_trace_of_an_error() {
    let deep = (0..100).fold(json!(1), |v, _| json!({ "$a": v }));
    let content = json!({"expressions": entries(&[("x", "d"), ("y", "d + 1")])});
    let documents = Documents::one("expressionNode", content);
    let program = documents.prepare(documents.0["main"].clone()).await;
    let rows = vec![json!({"d": deep}), json!({"d": 1})];
    let mut session = program.session();
    session.run(&rows, traced()).await;
    assert!(session.result(0).is_err() && session.result(1).is_ok());
    let trace = serde_json::to_value(session.trace(0).unwrap()).unwrap();
    let nodes = Node::read(&trace, &rows[0]);
    assert_eq!((&nodes[1].input, &nodes[1].output), (&rows[0], &None));
}

/// Like V1, which only lists the fields it could read.
#[tokio::test]
async fn a_failing_field_is_no_reference() {
    let content = json!({"hitPolicy": "first", "inputs": [{"id": "a", "name": "a", "field": "len(k)"}],
        "outputs": [{"id": "o", "name": "o", "field": "o"}], "rules": [{"_id": "q", "a": "> 9", "o": "0"}, {"_id": "r", "a": "", "o": "1"}]});
    let documents = Documents::one("decisionTableNode", content);
    let program = documents.prepare(documents.0["main"].clone()).await;
    let rows = vec![json!({"k": 5}), json!({"k": [1, 2]})];
    let mut session = program.session();
    session.run(&rows, traced()).await;
    let references = |i| {
        let trace = serde_json::to_value(session.trace(i).unwrap()).unwrap();
        trace["nodes"][1]["rule"].get("references").cloned()
    };
    assert_eq!(references(0), None);
    assert_eq!(references(1), Some(json!({"len(k)": 2})));
}

/// Rows of a program with a custom node run one after the other.
#[tokio::test]
async fn a_trace_changes_no_result() {
    let mut documents = Documents::one(
        "decisionNode",
        json!({"key": "leaf", "inputField": "at[0]"}),
    );
    let custom = json!({"kind": "c", "config": {"answer": "same"}});
    let leaf = Documents::one("customNode", custom).0["main"].clone();
    documents.0.insert("leaf", leaf);
    let rows = [
        json!({"at": [{"list": 4}]}),
        json!({}),
        json!({"at": [{"list": 5}]}),
    ];
    assert!(documents.replays(&rows).await > 0);
}

/// A called decision gets dates as text, which stay dates outside.
#[tokio::test]
async fn dates_replay_across_called_decisions() {
    let list = [("d", "day"), ("deep.d", "day"), ("year", "day.year()")];
    let call = |field: Value| json!({"key": "leaf", "passThrough": true, "inputField": field});
    let node = |id: &str, kind: &str, content: Value| json!({"id": id, "name": id, "type": kind, "content": content});
    let schema = r#"{"type":"object","properties":{"day":{"type":"string","format":"date"}}}"#;
    let leaf = [("y", "d"), ("size", "len(string(d))")];
    let leaf = Documents::one("expressionNode", json!({"expressions": entries(&leaf)}));
    for field in [Value::Null, json!("deep")] {
        let nodes = [
            node("i", "inputNode", json!({ "schema": schema })),
            node(
                "e",
                "expressionNode",
                json!({"passThrough": true, "expressions": entries(&list)}),
            ),
            node("c", "decisionNode", call(field)),
        ];
        let edges = [("i", "e"), ("e", "c")]
            .map(|(a, b)| json!({"id": format!("{a}{b}"), "sourceId": a, "targetId": b}));
        let main = json!({"nodes": nodes, "edges": edges});
        let documents = Documents([("main", main), ("leaf", leaf.0["main"].clone())].into());
        for days in [
            vec!["2024-01-15"],
            vec!["2024-01-15", "2023-02-01", "2022-12-31"],
        ] {
            let rows: Vec<_> = days.iter().map(|day| json!({ "day": day })).collect();
            assert_eq!(documents.replays(&rows).await, 5 * rows.len());
        }
    }
}

/// A value which holds the history is written without it.
#[tokio::test]
async fn traces_do_not_repeat_the_history() {
    let content = json!({"expressions": entries(&[("a", "$root")])});
    let node = |i: usize, kind: &str, content: &Value| {
        let id = format!("n{i}");
        json!({"id": id, "name": id, "type": kind, "content": content})
    };
    let mut nodes = vec![node(0, "inputNode", &json!({}))];
    nodes.extend((1..13).map(|i| node(i, "expressionNode", &content)));
    let edge = |i: usize| json!({"id": format!("e{i}"), "sourceId": format!("n{i}"), "targetId": format!("n{}", i + 1)});
    let edges: Vec<_> = (0..12).map(edge).collect();
    let documents = Documents([("main", json!({"nodes": nodes, "edges": edges}))].into());
    let rows = [json!({"x": 1})];
    assert_eq!(documents.replays(&rows).await, 13);
    let program = documents.prepare(documents.0["main"].clone()).await;
    let mut session = program.session();
    session.run(&rows[..], traced()).await;
    assert!(session.trace(0).unwrap().as_str().len() < 5_000);
}

/// V1 keeps the records themselves, so its trace shows how they ended. What
/// comes after the last write is the same in both.
#[tokio::test]
async fn a_trace_shows_a_write_under_every_name() {
    let fields = |id: &str, key: &str, value: &str| {
        let list = [json!({"id": "f", "key": key, "value": value})];
        json!({"id": id, "name": id, "type": "expressionNode", "content": {"passThrough": true, "expressions": list}})
    };
    let nodes = [
        json!({"id": "i", "name": "i", "type": "inputNode"}),
        fields("a", "p", "x = o; x.k = 2; 0"),
        fields("b", "q", "$nodes.i.o.k + o.k"),
        fields("c", "l", "[o, $nodes.a.o]"),
    ];
    let edges = nodes
        .windows(2)
        .map(|n| json!({"id": n[1]["id"], "sourceId": n[0]["id"], "targetId": n[1]["id"]}));
    let graph = json!({"nodes": nodes, "edges": edges.collect::<Vec<_>>()});
    let documents = Documents([("main", graph.clone())].into());
    let row = json!({"o": {"k": 1}});
    let engine = documents.engine(&graph);
    let v1 = engine.evaluate_with_opts("start", (&row).into(), traced());
    let v1 = v1.await.unwrap().trace.unwrap().into_graph().unwrap();
    let program = documents.prepare(graph).await;
    let mut session = program.session();
    session.run(&row, traced()).await;
    let trace = serde_json::from_str(session.trace(0).unwrap().as_str()).unwrap();
    let nodes = Node::read(&trace, &row);
    assert_eq!(nodes[1].input, row);
    for node in &nodes[1..] {
        let old = &v1[node.id.as_str()];
        assert_eq!(node.output, Some(shown(&old.output)), "{}", node.id);
        if node.id != "a" {
            assert_eq!(node.input, shown(&old.input), "{}", node.id)
        }
    }
    assert_eq!(nodes[2].output.as_ref().unwrap()["q"], 4);
}

/// serde_json takes a record which starts with one of these keys for a number
/// or for a text of its own.
#[tokio::test]
async fn private_keys_of_the_parser_are_plain_keys() {
    for key in ["Number", "RawValue"] {
        let key = format!("$serde_json::private::{key}");
        let mut row = json!({"a": {"b": "s"}, "list": [{}]});
        row["a"][&key] = json!("x");
        row["list"][0][&key] = json!("\"{\"y\":");
        let content =
            json!({"expressions": entries(&[("x", "a"), ("y", "list"), ("z", "a.b + k")])});
        let documents = Documents::one("expressionNode", content);
        let mut good = row.clone();
        good["k"] = json!("t");
        let rows = vec![row, good.clone()];
        let program = documents.prepare(documents.0["main"].clone()).await;
        let mut session = program.session();
        session.run(&rows, traced()).await;
        assert!(session.result(0).is_err() && session.result(1).is_ok());
        for (i, row) in rows.iter().enumerate() {
            let trace = session.trace(i).unwrap();
            for trace in [serde_json::to_value(trace).unwrap(), trace.document(false)] {
                assert_eq!(Node::read(&trace, row)[1].input, *row)
            }
        }
        for row in &rows {
            let answer = program.evaluate(row.into(), traced()).await;
            assert_eq!(answer.is_ok(), *row == good);
            if let Ok(answer) = answer {
                let answer = serde_json::to_value(answer).unwrap();
                assert_eq!(answer["result"]["x"], row["a"])
            }
        }
    }
}
