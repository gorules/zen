#[path = "support/envelope.rs"]
mod envelope;

use serde_json::{json, Map, Value};
use std::sync::Arc;
use zen_engine::{
    compiled::Trace, loader::MemoryLoader, model::DecisionContent, DecisionEngine,
    EvaluationOptions, Variable,
};

/// Rebuilds what every node returned from the text of a trace.
#[derive(Default)]
struct Reader {
    nodes: Vec<(String, Value)>,
}
impl Reader {
    fn plain(v: &Value) -> Value {
        match v {
            Value::Object(o) => {
                let o = o.get("$literal").and_then(Value::as_object).unwrap_or(o);
                o.iter().map(|(k, v)| (k.clone(), Self::plain(v))).collect()
            }
            Value::Array(list) => list.iter().map(Self::plain).collect(),
            v => v.clone(),
        }
    }
    fn merge(a: Value, b: Value) -> Value {
        json!(Variable::from(a).merge_clone(&Variable::from(b)))
    }
    /// Merges drop nulls, unless both sides are one and the same record.
    fn bare(v: Value) -> Value {
        match v {
            Value::Object(o) => {
                let fields = o.into_iter().filter(|(_, v)| !v.is_null());
                fields.map(|(k, v)| (k, Self::bare(v))).collect()
            }
            Value::Array(list) => list.into_iter().map(Self::bare).collect(),
            v => v,
        }
    }
    fn insert(target: &mut Value, path: &str, v: Value) {
        let mut keys = path.trim_start_matches('/').split('/').peekable();
        let mut at = target;
        while let Some(key) = keys.next() {
            let key = key.replace("~1", "/").replace("~0", "~");
            let next = match at {
                Value::Array(list) => &mut list[key.parse::<usize>().unwrap()],
                Value::Object(o) => o.entry(key).or_insert(Value::Null),
                other => {
                    *other = Value::Object(Map::new());
                    other
                        .as_object_mut()
                        .unwrap()
                        .entry(key)
                        .or_insert(Value::Null)
                }
            };
            if keys.peek().is_none() {
                *next = v;
                return;
            }
            at = next
        }
    }
    /// What one run of the expressions wrote.
    fn written(row: &Value) -> Value {
        let results = Variable::empty_object();
        for (k, v) in row.as_object().into_iter().flatten() {
            results.dot_insert(k, Self::plain(v).into());
        }
        for entry in row.as_array().into_iter().flatten() {
            results.dot_insert(
                entry["key"].as_str().unwrap(),
                Self::plain(&entry["value"]).into(),
            );
        }
        json!(results)
    }
    /// What a loop returned, on top of its items if it was told to.
    fn looped(node: &Value, input: &Value) -> Value {
        let items = match &node["items"] {
            Value::String(path) => input.pointer(path).unwrap().clone(),
            items => Self::plain(items),
        };
        let rows: Vec<_> = match &node["resultColumns"] {
            Value::Object(columns) => (0..items.as_array().unwrap().len())
                .map(|i| {
                    columns
                        .iter()
                        .map(|(k, v)| (k.clone(), v[i].clone()))
                        .collect()
                })
                .collect(),
            _ => node["results"].as_array().unwrap().clone(),
        };
        let items = items.as_array().unwrap().iter().zip(&rows);
        items
            .map(|(v, row)| Self::merge(v.clone(), Self::written(row)))
            .collect()
    }
    fn results(node: &Value) -> Value {
        Self::placed(node, Self::written(&node["results"]))
    }
    fn placed(node: &Value, mut results: Value) -> Value {
        if let Some(path) = node["resultsAt"].as_str() {
            let inner = std::mem::replace(&mut results, json!({}));
            Self::insert(&mut results, path, inner)
        }
        results
    }
    fn changed(mut output: Value, change: &Value) -> Value {
        for path in change["$delete"].as_array().into_iter().flatten() {
            let (parent, key) = path.as_str().unwrap().rsplit_once('/').unwrap();
            let parent = output.pointer_mut(parent).and_then(Value::as_object_mut);
            parent.and_then(|o| o.remove(&key.replace("~1", "/").replace("~0", "~")));
        }
        for (path, v) in change["$set"].as_object().into_iter().flatten() {
            Self::insert(&mut output, path, Self::plain(v))
        }
        output
    }
    fn output(&self, id: &Value) -> Value {
        let found = self.nodes.iter().rev().find(|(n, _)| *id == json!(n));
        found.unwrap().1.clone()
    }
    fn read(trace: &Trace, request: &Value) -> Self {
        let trace: Value = serde_json::from_str(trace.as_str()).unwrap();
        let mut reader = Self::default();
        for node in trace["nodes"].as_array().unwrap() {
            let previous = reader.nodes.last().map_or(request, |(_, v)| v).clone();
            let input = match node.get("input") {
                None => previous,
                Some(v) => match v["$merge"].as_array() {
                    Some(from) => {
                        let outputs = from.iter().map(|id| reader.output(id));
                        outputs.reduce(Self::merge).unwrap()
                    }
                    None => Self::plain(v),
                },
            };
            let results = || Self::results(node);
            let output = match node.get("output") {
                None if node.get("results").is_some() => results(),
                None => input,
                Some(v) => match v["$from"].as_str() {
                    Some("input") => input,
                    Some("input+results") => Self::merge(input, results()),
                    Some("items+results") => Self::placed(node, Self::looped(node, &input)),
                    Some("input+items+results") => {
                        let list = Self::placed(node, Self::looped(node, &input));
                        Self::merge(input, list)
                    }
                    Some(other) => panic!("{other}"),
                    None if v.get("$set").is_some() || v.get("$delete").is_some() => {
                        Self::changed(input, v)
                    }
                    None => Self::plain(v),
                },
            };
            let id = node["id"].as_str().unwrap().to_string();
            reader.nodes.push((id, output))
        }
        reader
    }
}

struct Random(u64);
impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n
    }
    fn pick<'t>(&mut self, of: &[&'t str]) -> &'t str {
        of[self.below(of.len())]
    }
    fn path(&mut self) -> Option<&'static str> {
        [None, None, Some("p"), Some("q.z")][self.below(4)]
    }
    /// V1 writes `m.x` into the object that `m` holds, which others may share,
    /// so nothing else is ever called `m`.
    fn entry(&mut self) -> (&'static str, &'static str) {
        const KEYS: [&str; 8] = ["a", "b", "k", "m.x", "m.y", "r", "~s", "$d"];
        const VALUES: [&str; 12] = [
            "a",
            "b",
            "1",
            "null",
            "{}",
            "[1, 2, 3, 4]",
            "'text'",
            "r.a",
            "r",
            "k",
            "{x: a, '$y': b}",
            "[r, r]",
        ];
        let key = self.pick(&KEYS);
        let values = if key.contains('.') {
            &VALUES[2..7]
        } else {
            &VALUES[..]
        };
        (key, self.pick(values))
    }
    fn node(&mut self, i: usize) -> Value {
        let (kind, content) = match self.below(9) {
            0 | 1 => (
                "switchNode",
                json!({"hitPolicy": self.pick(&["first", "collect"]), "statements": [
                    {"id": "h0", "condition": self.pick(&["a == 1", "true", "b == null"])},
                    {"id": "h1", "condition": ""}]}),
            ),
            2 => (
                "decisionNode",
                json!({"key": "child", "passThrough": self.below(2) == 0,
                    "outputPath": self.path()}),
            ),
            3 => ("decisionTableNode", {
                let ((key, one), (_, other)) = (self.entry(), self.entry());
                let other = if key.contains('.') { one } else { other };
                json!({"hitPolicy": "first", "passThrough": self.below(2) == 0,
                        "inputs": [{"id": "in", "field": "a"}], "outputs": [{"id": "o", "field": key}],
                        "rules": [{"_id": "x", "in": "1", "o": one}, {"_id": "y", "in": "", "o": other}]})
            }),
            _ => {
                let count = 1 + self.below(3);
                let list: Vec<_> = (0..count)
                    .map(|k| (k, self.entry())).map(|(k, (key, value))| json!({"id": format!("e{k}"), "key": key, "value": value}))
                    .collect();
                (
                    "expressionNode",
                    json!({"expressions": list, "passThrough": self.below(3) > 0,
                        "outputPath": self.path()}),
                )
            }
        };
        json!({"id": format!("n{i}"), "name": format!("n{i}"), "type": kind, "content": content})
    }
    fn graph(&mut self) -> Value {
        let size = 2 + self.below(6);
        let mut nodes = vec![json!({"id": "n0", "name": "n0", "type": "inputNode", "content": {}})];
        let mut edges = vec![];
        for i in 1..size {
            nodes.push(self.node(i));
            let mut from: Vec<_> = (0..1 + self.below(4) / 2).map(|_| self.below(i)).collect();
            from.sort_unstable();
            from.dedup();
            for j in from {
                let arm = (nodes[j]["type"] == "switchNode").then(|| ["h0", "h1"][self.below(2)]);
                edges.push(json!({"id": format!("e{j}-{i}"), "sourceId": format!("n{j}"), "targetId": format!("n{i}"), "sourceHandle": arm}))
            }
        }
        json!({"nodes": nodes, "edges": edges})
    }
}

/// The graph up to a node, which then returns what that node returns.
fn upto(graph: &Value, id: &str) -> Value {
    let edges = graph["edges"].as_array().unwrap();
    let mut keep = vec![json!(id)];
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
    let edges = within("edges", "targetId");
    json!({"nodes": within("nodes", "id"), "edges": edges})
}

#[tokio::test]
async fn traces_hold_what_every_node_returned() {
    let child = json!({
        "nodes": [
            {"id": "i", "name": "i", "type": "inputNode", "content": {}},
            {"id": "x", "name": "x", "type": "expressionNode", "content": {"expressions": [{"id": "e", "key": "c", "value": "a"}]}}],
        "edges": [{"id": "e", "sourceId": "i", "targetId": "x"}]});
    let document = |v: &Value| serde_json::from_value::<DecisionContent>(v.clone()).unwrap();
    let prepare = |graph: Value| {
        let loader = MemoryLoader::default();
        loader.add("main", document(&graph));
        loader.add("child", document(&child));
        async move {
            let engine = DecisionEngine::default().with_loader(Arc::new(loader));
            engine.prepare("main", &[]).await.unwrap()
        }
    };
    let rows = [
        json!({"a": 1, "b": null, "r": {"a": 5, "z": [1, {"q": 2}]}}),
        json!({"a": 2, "b": "text", "r": {"a": false}, "k": {"x": 1, "w": {"$v": 3}}}),
        json!({"a": {"x": 1}, "b": [1, 2], "r": 7}),
    ];
    let options = EvaluationOptions {
        trace: true,
        ..Default::default()
    };
    for seed in 1..800u64 {
        let graph = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15)).graph();
        let program = prepare(graph.clone()).await;
        let mut session = program.session();
        session.run(&rows[..], options.clone()).await;
        let read = |(i, row)| Reader::read(session.trace(i).unwrap(), row).nodes;
        let read: Vec<_> = rows.iter().enumerate().map(read).collect();
        for node in graph["nodes"].as_array().unwrap() {
            let id = node["id"].as_str().unwrap();
            let program = prepare(upto(&graph, id)).await;
            let mut part = program.session();
            part.run(&rows[..], Default::default()).await;
            for (i, nodes) in read.iter().enumerate() {
                let node = nodes.iter().find(|(n, _)| n == id);
                if let Some(((_, output), expected)) = node.zip(part.result(i).ok()) {
                    let expected = Reader::bare(json!(expected));
                    assert_eq!(
                        Reader::bare(output.clone()),
                        expected,
                        "{id} {} {graph}",
                        rows[i]
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn traces_keep_the_order_the_source_and_the_names_of_results() {
    let list = |entries: &[(&str, &str)]| -> Value {
        let entries = entries.iter().enumerate();
        entries
            .map(|(i, (k, v))| json!({"id": format!("e{i}"), "key": k, "value": v}))
            .collect()
    };
    let plain =
        |entries: &[(&str, &str)]| json!({"passThrough": true, "expressions": list(entries)});
    let each = |field: &str, output: Value, entries: &[(&str, &str)]| {
        json!({"passThrough": true, "executionMode": "loop", "inputField": field,
            "outputPath": output, "expressions": list(entries)})
    };
    let row = json!({"q": 1, "at": [{"list": [{"k": 5}, {"k": 6}]}], "list": [{"k": 7}, {"k": 8}]});
    for content in [
        plain(&[("a.b", "1"), ("a", "{}")]),
        plain(&[("a", "{c: 2}"), ("a.b", "1")]),
        plain(&[("a.b", "1"), ("a", "5")]),
        plain(&[("a", "{'$redacted': true, x: {'$omitted': 1}}")]),
        plain(&[("$redacted", "true"), ("b", "{'$literal': 1}")]),
        plain(&[("a", "1"), ("a", "{x: {'$redacted': true}}")]),
        each("[{k: 1}, {k: 2}]", Value::Null, &[("x", "k + 1")]),
        each("[{k: 1}]", json!("r"), &[("x", "k + 1"), ("x.y", "2")]),
        each("[{k: 1}, {k: 2}]", json!("r"), &[("$redacted", "true")]),
        each("at[0].list", json!("r"), &[("x", "k + 1")]),
        each("$nodes.i.list", json!("r"), &[("x", "k + 1")]),
        each("list", json!("list"), &[("x", "k + 1")]),
    ] {
        let graph = json!({
            "nodes": [
                {"id": "i", "name": "i", "type": "inputNode", "content": {}},
                {"id": "n", "name": "n", "type": "expressionNode", "content": content}],
            "edges": [{"id": "e", "sourceId": "i", "targetId": "n"}]});
        let loader = MemoryLoader::default();
        loader.add(
            "main",
            serde_json::from_value::<DecisionContent>(graph).unwrap(),
        );
        let engine = DecisionEngine::default().with_loader(Arc::new(loader));
        let program = engine.prepare("main", &[]).await.unwrap();
        for count in [1, 9] {
            let rows = vec![row.clone(); count];
            let mut session = program.session();
            let options = EvaluationOptions {
                trace: true,
                ..Default::default()
            };
            session.run(&rows[..], options).await;
            for i in 0..count {
                let trace = session.trace(i).unwrap();
                let document = serde_json::from_str(trace.as_str()).unwrap();
                envelope::validate(&document).unwrap();
                let read = Reader::read(trace, &row).nodes.pop().unwrap().1;
                assert_eq!(read, json!(session.result(i).unwrap()), "{document}");
            }
        }
    }
}
