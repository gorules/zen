use serde_json::{json, Value};
use std::{
    collections::{BTreeSet, HashMap},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
};
use zen_engine::{
    compiled::{Program, Version, View},
    loader::{ClosureLoader, DynamicLoader, LoaderError, MemoryLoader},
    model::DecisionContent,
    Decision, DecisionEngine, EvaluationOptions, Variable,
};
use zen_expression::lane;

#[path = "support/pack.rs"]
mod pack;
use pack::pack;
#[path = "support/replay.rs"]
#[allow(dead_code)]
mod replay;
use replay::Node;

struct Case;
impl Case {
    fn node(id: &str, kind: &str, content: Value) -> Value {
        json!({"id": id, "name": id, "type": kind, "content": content})
    }
    fn expression(id: &str, value: &str) -> Value {
        let content =
            json!({"passThrough": true, "expressions": [{"id": "x", "key": id, "value": value}]});
        Self::node(id, "expressionNode", content)
    }
    fn switch(id: &str, hit: &str, conditions: &[&str]) -> Value {
        let arms = conditions.iter().enumerate();
        let arms: Vec<_> = arms
            .map(|(i, test)| json!({"id": format!("h{i}"), "condition": test}))
            .collect();
        Self::node(
            id,
            "switchNode",
            json!({"hitPolicy": hit, "statements": arms}),
        )
    }
    fn edge(from: &str, to: &str, arm: Option<usize>) -> Value {
        let arm = arm.map(|i| format!("h{i}"));
        json!({"id": format!("{from}-{to}"), "sourceId": from, "targetId": to, "sourceHandle": arm})
    }
    fn order(kind: &str, content: Value) -> Value {
        json!({"blocks": [
            {"id": "m", "type": "dataModel", "props": {"data": {"name": "order", "scope": "entity", "properties": [
                {"id": "s", "name": "s", "type": "string"}, {"id": "k", "name": "k", "type": "string"}]}}},
            {"id": "b", "type": kind, "props": {"data": content}},
        ]})
    }
    fn loader(document: Value) -> Arc<MemoryLoader> {
        let loader = MemoryLoader::default();
        let document: DecisionContent = serde_json::from_value(document).unwrap();
        loader.add("main", document);
        Arc::new(loader)
    }
    async fn prepare(document: Value) -> Program {
        let engine = DecisionEngine::default().with_loader(Self::loader(document));
        engine
            .prepare("main", &[])
            .await
            .unwrap_or_else(|e| panic!("{e:#?}"))
    }
    /// Whatever V1 answers, single rows, batches and columns answer too,
    /// after running the same nodes.
    async fn agrees(document: Value, rows: &[Value]) {
        let v1 = DecisionEngine::default().with_loader(Self::loader(document.clone()));
        let program = Self::prepare(document.clone()).await;
        Self::matches_v1(&v1, &program, &document, rows).await
    }
    /// As above, and every record lists its keys in the same order.
    async fn keys_agree(document: Value, rows: &[Value]) {
        Self::agrees(document.clone(), rows).await;
        let v1 = DecisionEngine::default().with_loader(Self::loader(document.clone()));
        let program = Self::prepare(document.clone()).await;
        let mut session = program.session();
        session.run(rows, Default::default()).await;
        for (i, row) in rows.iter().enumerate() {
            let Ok(expected) = v1.evaluate("main", row.into()).await else {
                continue;
            };
            let text = |v: &Variable| serde_json::to_string(v).unwrap();
            let result = session.result(i).unwrap();
            if json!(result) == json!(expected.result) {
                assert_eq!(text(&result), text(&expected.result), "{row} {document}")
            }
        }
    }
    /// The decisions a graph calls are linked, or loaded while it runs.
    async fn calls_agree(document: Value, children: &Value, rows: &[Value]) {
        let mut known = HashMap::new();
        for (key, child) in children.as_object().unwrap() {
            let child: DecisionContent = serde_json::from_value(child.clone()).unwrap();
            known.insert(key.clone(), Arc::new(child));
        }
        let main: DecisionContent = serde_json::from_value(document.clone()).unwrap();
        known.insert("main".into(), Arc::new(main));
        let linked = MemoryLoader::default();
        for (key, child) in &known {
            linked.add(key.clone(), child.as_ref().clone())
        }
        let late = ClosureLoader::new(move |key: String| {
            let found = known.get(&key).cloned();
            async move { found.ok_or_else(|| LoaderError::NotFound(key).into()) }
        });
        let loaders: [DynamicLoader; 2] = [Arc::new(linked), Arc::new(late)];
        for loader in loaders {
            let engine = DecisionEngine::default().with_loader(loader);
            let program = engine.prepare("main", &[]).await.unwrap();
            let whole = json!({"main": document, "children": children});
            Self::matches_v1(&engine, &program, &whole, rows).await
        }
    }
    /// Whether two values are equal but for the nulls in their records.
    fn alike(old: &Value, new: &Value) -> bool {
        match (old, new) {
            (Value::Object(a), Value::Object(b)) => {
                let same = |k| match (a.get(k), b.get(k)) {
                    (Some(v), Some(w)) => Self::alike(v, w),
                    (one, other) => one.or(other).is_none_or(Value::is_null),
                };
                a.keys().chain(b.keys()).all(same)
            }
            (Value::Array(a), Value::Array(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(v, w)| Self::alike(v, w))
            }
            _ => old == new,
        }
    }
    /// V1 keeps the nulls of a record merged over itself, where V2 goes by its
    /// value and origin. Is such a null the first thing in which two runs differ?
    fn only_nulls(v1: &Value, nodes: &[Node]) -> bool {
        let first = nodes.iter().find_map(|node| {
            let old = &v1[&node.id];
            let differs = |key: &str, v: &Value| !old[key].is_null() && old[key] != *v;
            if differs("input", &node.input) {
                return Some(Self::alike(&old["input"], &node.input));
            }
            let output = node.output.as_ref().filter(|v| differs("output", v))?;
            let runs = match &old["traceData"] {
                Value::Array(runs) => runs.iter().collect(),
                run => vec![run],
            };
            let mut runs = runs.into_iter().zip(&node.calls);
            let below = runs.any(|(v1, call)| Self::only_nulls(v1, &call.nodes));
            Some(below || Self::alike(&old["output"], output))
        });
        first == Some(true)
    }
    async fn matches_v1(v1: &DecisionEngine, program: &Program, document: &Value, rows: &[Value]) {
        let options = |trace| EvaluationOptions {
            trace,
            ..Default::default()
        };
        let mut expected = vec![];
        for row in rows {
            let answer = v1.evaluate_with_opts("main", row.into(), options(true));
            let Ok(answer) = answer.await else {
                expected.push(None);
                continue;
            };
            let (mut result, mut trace) = (json!(answer.result), json!(answer.trace));
            let mut session = program.session();
            session.run(row, options(true)).await;
            let own = session.result(0).map(|v| json!(v)).ok();
            if let Some(own) = own.filter(|own| *own != result) {
                let nodes = Node::read(&session.trace(0).unwrap().document(true), row);
                if Self::alike(&result, &own) || Self::only_nulls(&trace, &nodes) {
                    trace = nodes.iter().map(|n| (n.id.clone(), json!({}))).collect();
                    result = own
                }
            }
            let nodes = trace.as_object().into_iter().flat_map(|nodes| nodes.keys());
            expected.push(Some((result, nodes.cloned().collect::<BTreeSet<_>>())))
        }
        let variables: Vec<_> = rows.iter().map(Variable::from).collect();
        let columns = pack(rows.iter().map(Some).collect());
        let single = variables.iter().map(View::from).enumerate();
        let batches = [(0, View::from(rows)), (0, View::from(columns))];
        for (first, view) in single.chain(batches) {
            for trace in [false, true] {
                let mut session = program.session();
                session.run(view, options(trace)).await;
                for (i, row) in rows[first..][..view.len()].iter().enumerate() {
                    let Some((expected, reached)) = &expected[first + i] else {
                        continue;
                    };
                    let result = session.result(i).map(|v| json!(v));
                    let result = result.map_err(|e| e.to_string());
                    let mode = format!("{:?} trace {trace}", view.base());
                    assert_eq!(result, Ok(expected.clone()), "{row} {document} {mode}");
                    let trace = session.trace(i).map(|trace| trace.document(true));
                    let Some(nodes) = trace.as_ref().and_then(|v| v["nodes"].as_array()) else {
                        continue;
                    };
                    let ran = nodes.iter().map(|n| n["id"].as_str().unwrap().to_string());
                    let ran: BTreeSet<_> = ran.collect();
                    assert_eq!(ran, *reached, "{row} {document} {mode}");
                }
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
        (self.0 >> 11) as usize % n
    }
    fn seeds(count: u64) -> std::ops::Range<u64> {
        let own = std::env::var("GRAPH_SEEDS");
        1..own.map_or(count, |n| n.parse().unwrap())
    }
    /// V1 ends in place, so no key may hold different records in one graph.
    fn graph(&mut self, calls: &[&str]) -> Value {
        let size = 3 + self.below(8);
        let id = |i: usize| format!("n{i}");
        let mut nodes = vec![Case::node("n0", "inputNode", json!({}))];
        let mut edges = vec![];
        for i in 1..size {
            let node = match self.below(11) {
                _ if !calls.is_empty() && self.below(4) == 0 => {
                    let content = json!({"key": self.pick(calls), "passThrough": self.below(3) > 0,
                        "outputPath": (self.below(4) == 0).then(|| format!("r{i}"))});
                    Case::node(&id(i), "decisionNode", content)
                }
                0..=2 => {
                    let tests = ["true", "false", "a > 1", "a <= 1", ""];
                    let tests = [0; 3].map(|_| tests[self.below(5)]);
                    let hit = ["first", "collect", "collect"][self.below(3)];
                    Case::switch(&id(i), hit, &tests[..2 + self.below(2)])
                }
                3..=5 => Case::node(&id(i), "outputNode", json!({})),
                6 => {
                    let mut keys = ["x", "y", "a"];
                    keys.swap(0, self.below(3));
                    let fields = keys[..2].iter().enumerate().map(|(j, key)| {
                        let value = self.pick(&["flag + 1", "a", "null", "5"]);
                        json!({"id": j.to_string(), "key": key, "value": value})
                    });
                    let fields: Value = fields.collect();
                    let content = json!({"expressions": fields, "passThrough": self.below(2) == 0});
                    Case::node(&id(i), "expressionNode", content)
                }
                7 => Case::expression(&id(i), "len(keys($nodes))"),
                9 => Case::expression(&id(i), "[type($root), len(keys($root))]"),
                8 => {
                    let other = self.below(size);
                    Case::expression(&id(i), &format!("$nodes.n{other}.a ?? 0"))
                }
                _ => Case::expression(&id(i), "a + 1"),
            };
            nodes.push(node);
            let open: Vec<_> = (0..i)
                .filter(|&j| nodes[j]["type"] != "outputNode")
                .collect();
            let mut from = vec![];
            for _ in 0..[0, 1, 1, 1, 1, 2, 2, 3][self.below(8)] {
                from.push(open[self.below(open.len())])
            }
            from.sort_unstable();
            from.dedup();
            for j in from {
                let arm = (nodes[j]["type"] == "switchNode").then(|| self.below(2));
                edges.push(Case::edge(&id(j), &id(i), arm))
            }
        }
        if self.below(4) == 0 {
            nodes.push(match self.below(4) {
                0 => Case::switch("early", "first", &["a == null", "true"]),
                1 => Case::expression("early", "$nodes.n0.a ?? 5"),
                _ => Case::expression("early", "5"),
            });
            let arm = (nodes[size]["type"] == "switchNode").then(|| self.below(2));
            edges.push(Case::edge("early", "n0", arm));
            if self.below(2) == 0 {
                edges.push(Case::edge("early", &id(1 + self.below(size - 1)), arm))
            }
        }
        for i in (1..edges.len()).rev() {
            edges.swap(i, self.below(i + 1))
        }
        json!({"nodes": nodes, "edges": edges})
    }
    fn pick<'t>(&mut self, from: &[&'t str]) -> &'t str {
        from[self.below(from.len())]
    }
    fn value(&mut self, depth: usize) -> Value {
        let nested = if depth < 2 { 9 } else { 5 };
        match self.below(nested) {
            0 | 1 => Value::Null,
            2 => json!(self.below(3)),
            3 => json!("x"),
            4 => json!(true),
            5 | 6 => (0..self.below(3)).map(|_| self.value(depth + 1)).collect(),
            _ => self.record(depth + 1),
        }
    }
    fn record(&mut self, depth: usize) -> Value {
        let mut fields = serde_json::Map::new();
        for key in ["a", "b", "k"] {
            let value = match self.below(4) {
                0 => continue,
                1 if key == "k" => (0..self.below(4)).map(|_| self.record(1)).collect(),
                _ => self.value(depth),
            };
            fields.insert(key.into(), value);
        }
        fields.into()
    }
    fn companies(&mut self) -> Value {
        let company = |random: &mut Self| match random.below(8) {
            0 => random.value(1),
            _ => {
                let mut company = random.record(1);
                company["n"] = json!(random.below(3));
                match random.below(3) {
                    0 => company["staff"] = random.value(0),
                    _ => company["staff"] = (0..random.below(3)).map(|i| json!({"n": i})).collect(),
                }
                company
            }
        };
        match self.below(6) {
            0 => self.value(0),
            1 => company(self),
            _ => (0..self.below(4)).map(|_| company(self)).collect(),
        }
    }
    /// Nodes that write, wrap, repeat and join whatever the row holds. V1
    /// writes and ends in place, so nothing the row holds may reach a dotted
    /// key or two results more than once.
    fn shapes(&mut self, joined: bool, calls: Option<&[&str]>) -> Value {
        const VALUES: [&str; 14] = [
            "null",
            "1",
            "'x'",
            "[1, null]",
            "{k: null}",
            "{k: {n: null}}",
            "{k: {m: 1}, a: 2}",
            "a",
            "b",
            "k",
            "[a, b]",
            "map(k ?? [], #)",
            "$nodes.n0.k",
            "$root",
        ];
        let values = &VALUES[..if joined { 14 } else { 7 }];
        let size = if joined { 3 + self.below(5) } else { 3 };
        let id = |i: usize| format!("n{i}");
        let mut nodes = vec![Case::node("n0", "inputNode", json!({}))];
        let mut edges = vec![];
        for i in 1..size {
            let call = calls.filter(|keys| !keys.is_empty() && self.below(2) == 0);
            let node = match self.below(6) {
                0 => Case::switch(&id(i), "collect", &["type(a) == 'null'", "true"]),
                1 if i > 2 && !joined => Case::node(&id(i), "outputNode", json!({})),
                kind => {
                    let fields = (0..1 + self.below(2)).map(|j| {
                        let key =
                            self.pick(&["a", "b", "k", "k.a", "b.k"][..if joined { 3 } else { 5 }]);
                        json!({"id": j.to_string(), "key": key, "value": self.pick(values)})
                    });
                    let fields: Value = fields.collect();
                    let looped = kind > 3;
                    let input = match (joined, looped) {
                        _ if calls.is_some() && looped => "[{k: k}, {a: b, k: null}]",
                        _ if calls.is_some() => self.pick(&["", "", "", "{k: b}"]),
                        (true, true) => {
                            self.pick(&["k", "k", "k", "[a, b]", "map(k ?? [], #)", "[k]"])
                        }
                        (true, false) => self.pick(&["", "", "", "a", "{k: b}"]),
                        (false, true) => "[{k: {n: null}}, {a: 1}, null]",
                        (false, false) => "",
                    };
                    let output = self.pick(&["", "", "k", "k", "b.k"]);
                    let path = |path: &str| (!path.is_empty()).then(|| path.to_string());
                    let mut content = json!({
                        "passThrough": self.below(3) > 0,
                        "executionMode": if looped { "loop" } else { "single" },
                        "inputField": path(input), "outputPath": path(output),
                    });
                    if let Some(keys) = call {
                        content["key"] = json!(self.pick(keys));
                        Case::node(&id(i), "decisionNode", content)
                    } else {
                        content["expressions"] = fields;
                        Case::node(&id(i), "expressionNode", content)
                    }
                }
            };
            nodes.push(node);
            let open = (0..i).filter(|&j| nodes[j]["type"] != "outputNode");
            let open: Vec<_> = open.collect();
            let from = (0..1 + self.below(3))
                .map(|_| open[open.len() - 1 - self.below(open.len().min(3))]);
            for j in from.collect::<BTreeSet<_>>() {
                let arm = (nodes[j]["type"] == "switchNode").then(|| self.below(2));
                edges.push(Case::edge(&id(j), &id(i), arm))
            }
        }
        if joined {
            let ends = (0..size).filter(|&i| edges.iter().all(|e| e["sourceId"] != id(i)));
            let ends = ends.map(|i| (i, (nodes[i]["type"] == "switchNode").then_some(1)));
            let ends: Vec<_> = ends
                .map(|(i, arm)| Case::edge(&id(i), "end", arm))
                .collect();
            edges.extend(ends);
            nodes.push(Case::node("end", "outputNode", json!({})))
        }
        json!({"nodes": nodes, "edges": edges})
    }
    /// A value which mostly fits a schema.
    fn fitting(&mut self, schema: &Value) -> Value {
        if self.below(40) == 0 {
            return self.value(1);
        }
        match schema["type"].as_str() {
            Some("object") => {
                let mut value = json!({});
                for (key, field) in schema["properties"].as_object().unwrap() {
                    let required = schema["required"].as_array().unwrap().contains(&json!(key));
                    if required || self.below(4) > 0 {
                        value[key] = self.fitting(field)
                    }
                }
                value
            }
            Some("array") => {
                let least = schema["minItems"].as_u64().unwrap() as usize;
                let len = least + self.below(3);
                (0..len).map(|_| self.fitting(&schema["items"])).collect()
            }
            Some("integer") => json!(1 + self.below(5)),
            Some("number") => json!([2.5, 3.0][self.below(2)]),
            Some("boolean") => json!(true),
            _ if schema.to_string().contains("date") => {
                json!(self.pick(&["2024-01-15", "2024/01/15", "2023-02-01"]))
            }
            _ => json!("x"),
        }
    }
    /// A schema for most values of one kind.
    fn schema(&mut self, depth: usize) -> Value {
        match self.below(if depth < 3 { 12 } else { 8 }) {
            0 => json!({"type": "integer"}),
            1 => json!({"type": "number", "default": 1}),
            2 => json!({"type": "string"}),
            3 => json!({"type": "boolean", "title": "t"}),
            4 => json!({"type": ["string", "null"], "maxLength": 1}),
            5 => json!({"type": "integer", "minimum": 1}),
            6 | 7 => {
                let date = json!({"type": "string", "format": "date"});
                match self.below(3) {
                    0 => json!({"anyOf": [date, {"type": "null"}]}),
                    1 => json!({"anyOf": [date, {"type": "integer"}]}),
                    _ => date,
                }
            }
            8..=9 => self.fields(depth + 1),
            _ => {
                let items = match self.below(12) {
                    0 => json!({"$ref": "#"}),
                    _ => self.schema(depth + 1),
                };
                json!({"type": "array", "items": items, "minItems": self.below(2)})
            }
        }
    }
    fn fields(&mut self, depth: usize) -> Value {
        let mut properties = json!({});
        let mut required = vec![];
        for key in ["a", "b", "d"] {
            if self.below(6) > 0 {
                properties[key] = self.schema(depth);
                if self.below(3) == 0 {
                    required.push(key)
                }
            }
        }
        let mut schema = json!({"type": "object", "properties": properties, "required": required});
        if self.below(6) == 0 {
            schema["additionalProperties"] = json!(false)
        }
        schema
    }
    /// A chain that reads, overwrites and hands on the dates its schema names.
    fn dated(&mut self, schema: Option<&Value>, calls: bool) -> Value {
        const VALUES: [&str; 12] = [
            "d",
            "e",
            "type(d)",
            "type(e)",
            "type(o.d)",
            "d == e",
            "string(d)",
            "'2024-01-15'",
            "[d, e]",
            "{d: e, z: null}",
            "map(k ?? [], type(#.d))",
            "o",
        ];
        let schema = schema.map(Value::to_string);
        let mut nodes = vec![Case::node("n0", "inputNode", json!({"schema": schema}))];
        let size = 2 + self.below(4);
        for i in 1..size {
            let looped = self.below(4) == 0;
            let mut content = json!({
                "passThrough": self.below(4) > 0,
                "executionMode": if looped { "loop" } else { "single" },
                "inputField": looped.then_some("k"),
                "outputPath": looped.then_some("k"),
            });
            let kind = if calls && self.below(2) == 0 {
                content["key"] = json!(self.pick(&["c0", "c1"]));
                "decisionNode"
            } else {
                let fields = (0..1 + self.below(2)).map(|j| {
                    let key = self.pick(&["d", "e", "o", "x", "y"]);
                    json!({"id": j.to_string(), "key": key, "value": self.pick(&VALUES)})
                });
                let mark = json!({"id": "id", "key": format!("n{i}"), "value": "1"});
                content["expressions"] = fields.chain([mark]).collect();
                "expressionNode"
            };
            nodes.push(Case::node(&format!("n{i}"), kind, content))
        }
        let edges = (1..size).map(|i| Case::edge(&format!("n{}", i - 1), &format!("n{i}"), None));
        json!({"edges": edges.collect::<Vec<_>>(), "nodes": nodes})
    }
}

#[tokio::test]
async fn random_entity_lists_read_like_v1() {
    let relation = |name: &str, target: &str| json!({"id": name, "name": name, "type": "relationship", "target": target, "array": true, "optional": true});
    let model = |name: &str, relation: Value| {
        let number = json!({"id": "n", "name": "n", "type": "number", "optional": true});
        let data = json!({"name": name, "scope": "entity", "properties": [number, relation]});
        json!({"id": name, "type": "dataModel", "props": {"data": data}})
    };
    let models = [
        model("customer", relation("companies", "company")),
        model("company", relation("staff", "person")),
        model(
            "person",
            json!({"id": "a", "name": "a", "type": "number", "optional": true}),
        ),
    ];
    let expressions = [
        ("company.v", "(company.n ?? 0) + 1"),
        ("company.w", "[customer.n, company.n]"),
        ("company.t", "type(company)"),
        ("company.s", "map(company.staff ?? [], #.n)"),
        ("customer.numbers", "map(customer.companies ?? [], #.n)"),
        ("customer.count", "len(customer.companies ?? [])"),
        (
            "customer.kept",
            "filter(customer.companies ?? [], #.n != 1)",
        ),
        ("customer.seen", "customer.companies"),
    ];
    for seed in 1..2000u64 {
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut blocks = models.to_vec();
        let mut block = |key: &str, value: &str| {
            let data = json!({"key": key, "value": value});
            blocks.push(json!({"id": key, "type": "expression", "props": {"data": data}}))
        };
        for (key, value) in expressions {
            if random.below(2) == 0 {
                block(key, value)
            }
        }
        let rows = [0; 3].map(|_| {
            let list = random.companies();
            json!({"customer": {"n": random.below(3), "companies": list}})
        });
        let policy = json!({"blocks": blocks});
        Case::agrees(policy, &rows).await
    }
}

#[tokio::test]
async fn random_shapes_repeat_and_merge_like_v1() {
    for seed in Random::seeds(4000) {
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let rows = [0; 3].map(|_| random.record(0));
        Case::keys_agree(random.shapes(seed % 2 == 0, None), &rows).await
    }
}

#[tokio::test]
async fn random_nulls_cross_decisions_like_v1() {
    for seed in Random::seeds(2000) {
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let rows = [0; 3].map(|_| random.record(0));
        let children =
            json!({"c0": random.shapes(true, Some(&[])), "c1": random.shapes(true, Some(&[]))});
        let main = random.shapes(true, Some(&["c0", "c1"]));
        Case::calls_agree(main, &children, &rows).await
    }
}

#[tokio::test]
async fn steps_that_change_nothing_hand_on_what_they_got_like_v1() {
    let table = json!({"passThrough": true, "hitPolicy": "first", "inputs": [], "rules": [],
        "outputs": [{"id": "o", "field": "m"}]});
    let steps = [
        Case::node("s", "decisionTableNode", table),
        Case::expression("s", "gone"),
        Case::expression("s", "1"),
    ];
    let rows = [json!({"b": null}), json!({"b": 2, "q": null}), json!({})];
    for step in steps {
        let nodes = [
            Case::node("i", "inputNode", json!({})),
            step,
            Case::expression("keys", "len(keys($root))"),
        ];
        let edges = [("i", "s"), ("i", "keys"), ("s", "keys")];
        let joined = json!({"nodes": nodes, "edges": edges.map(|(a, b)| Case::edge(a, b, None))});
        let call = json!({"key": "joined", "passThrough": true});
        let nodes = [
            Case::node("i", "inputNode", json!({})),
            Case::node("c", "decisionNode", call),
        ];
        let main = json!({"nodes": nodes, "edges": [Case::edge("i", "c", None)]});
        Case::agrees(joined.clone(), &rows).await;
        Case::calls_agree(main, &json!({"joined": joined}), &rows).await
    }
}

#[tokio::test]
async fn rows_that_reach_a_join_later_leave_the_others_alone() {
    let nodes = [
        Case::node("i", "inputNode", json!({})),
        Case::switch("s", "collect", &["a == null", "true"]),
        Case::expression("b", "1"),
        Case::expression("k", "$root"),
        Case::expression("z", "2"),
    ];
    let edges = [
        Case::edge("i", "s", None),
        Case::edge("i", "b", None),
        Case::edge("s", "k", Some(0)),
        Case::edge("b", "k", None),
        Case::edge("s", "z", Some(1)),
    ];
    let rows = [json!({"a": null}), json!({"a": 1})];
    Case::agrees(json!({"nodes": nodes, "edges": edges}), &rows).await
}

#[tokio::test]
async fn a_decision_adds_no_field_to_what_it_works_on() {
    let source =
        "export const handler = async (input) => { console.log(1); return { ...input, n: 1 }; };";
    let call =
        json!({"key": "split", "inputField": "none.x", "outputPath": "r", "passThrough": true});
    let input = || Case::node("i", "inputNode", json!({}));
    let main = json!({
        "nodes": [input(), Case::expression("same", "a"), Case::node("c", "decisionNode", call),
            Case::node("f", "functionNode", json!({"source": source}))],
        "edges": [Case::edge("i", "same", None), Case::edge("same", "c", None), Case::edge("c", "f", None)],
    });
    let split = json!({
        "nodes": [input(), Case::expression("x", "1"), Case::expression("y", "2"),
            Case::node("end", "outputNode", json!({}))],
        "edges": [Case::edge("i", "x", None), Case::edge("i", "y", None),
            Case::edge("x", "end", None), Case::edge("y", "end", None)],
    });
    let rows = [
        json!({"a": {"b": 1}}),
        json!({"none": {"y": 1}}),
        json!({"none": 3}),
    ];
    Case::calls_agree(main, &json!({"split": split}), &rows).await
}

#[tokio::test]
async fn random_dates_cross_decisions_like_v1() {
    let date = json!({"type": "string", "format": "date"});
    let date = json!({"anyOf": [date, {"type": "null"}]});
    let inner = json!({"type": "object", "properties": {"d": date}});
    let schema = json!({"type": "object", "properties": {
        "d": date, "e": date, "o": inner, "k": {"type": "array", "items": inner}}});
    for seed in 1..2000u64 {
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let rows = [0; 3].map(|_| {
            let mut date = || match random.below(4) {
                0 => Value::Null,
                n => json!(["2024-01-15", "2024/01/15", "2023-05-01"][n - 1]),
            };
            json!({"d": date(), "e": date(), "o": {"d": date()}, "k": [{"d": date()}, {"d": date()}]})
        });
        let own = (random.below(3) == 0).then_some(&schema);
        let children = json!({"c0": random.dated(None, false), "c1": random.dated(own, false)});
        Case::calls_agree(random.dated(Some(&schema), true), &children, &rows).await
    }
}

#[tokio::test]
async fn random_schemas_accept_and_convert_like_v1() {
    const VALUES: [&str; 6] = [
        "[type(a), type(b), type(d)]",
        "d",
        "a",
        "b",
        "type(a) == 'array' ? map(a, type(#)) : a",
        "type(a) == 'object' ? [type(a.a), type(a.d)] : 1",
    ];
    for seed in Random::seeds(4000) {
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let input = random.fields(0);
        let child = match random.below(3) {
            0 => random.fields(0),
            _ => input.clone(),
        };
        let mut graph = |input: &Value, call: bool| {
            let output = match random.below(4) {
                0 => json!(random.fields(1).to_string()),
                1 => json!(input.to_string()),
                _ => Value::Null,
            };
            let content = json!({"passThrough": true, "expressions":
                [{"id": "0", "key": random.pick(&["x", "y", "z"]), "value": random.pick(&VALUES)}]});
            let content = Case::node("e", "expressionNode", content);
            let mut nodes = vec![
                Case::node("i", "inputNode", json!({"schema": input.to_string()})),
                content,
                Case::node("o", "outputNode", json!({"schema": output})),
            ];
            if call {
                let content = json!({"key": "child", "passThrough": true, "outputPath": "c"});
                nodes.insert(1, Case::node("call", "decisionNode", content))
            }
            let id = |node: &Value| node["id"].as_str().unwrap().to_string();
            let edges = nodes.windows(2);
            let edges: Value = edges
                .map(|w| Case::edge(&id(&w[0]), &id(&w[1]), None))
                .collect();
            json!({"nodes": nodes, "edges": edges})
        };
        let (main, child) = (graph(&input, true), graph(&child, false));
        let rows = [0; 6].map(|_| random.fitting(&input));
        Case::calls_agree(main, &json!({"child": child}), &rows).await
    }
}

#[tokio::test]
async fn called_decisions_keep_dates_and_nulls_like_v1() {
    let input = |schema: Value| {
        let schema = (!schema.is_null()).then(|| schema.to_string());
        Case::node("i", "inputNode", json!({"schema": schema}))
    };
    let write = |id: &str, pass: bool, key: &str, value: &str| {
        let fields = json!([{"id": "x", "key": key, "value": value}]);
        Case::node(
            id,
            "expressionNode",
            json!({"passThrough": pass, "expressions": fields}),
        )
    };
    let call = |id: &str, key: &str, more: Value| {
        let mut content = json!({"key": key, "passThrough": true});
        content
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        Case::node(id, "decisionNode", content)
    };
    let chain = |nodes: Vec<Value>| {
        let ids: Vec<_> = nodes.iter().map(|n| n["id"].as_str().unwrap()).collect();
        let edges: Vec<_> = ids
            .windows(2)
            .map(|w| Case::edge(w[0], w[1], None))
            .collect();
        json!({"nodes": nodes, "edges": edges})
    };
    let plain = || input(Value::Null);
    let children = json!({
        "mark": chain(vec![plain(), write("w", false, "z", "1")]),
        "kind": chain(vec![plain(), write("w", false, "t", "[type(d), d == '2024-01-15']")]),
        "out": chain(vec![plain(), write("w", false, "out.x", "w")]),
        "more": chain(vec![plain(), write("w", true, "k", "1")]),
    });
    let dated = || {
        input(json!({"type": "object", "properties": {
            "d": {"anyOf": [{"type": "string", "format": "date"}, {"type": "null"}]}}}))
    };
    let year = write("y", false, "y", "d == null ? 0 : d.year()");
    let step = write("s", true, "s", "1");
    let same = write("s", true, "x", "d");
    let kind = || call("c", "kind", json!({}));
    let rows = [
        json!({"d": null}),
        json!({"d": "2024-01-15"}),
        json!({"d": "2024/01/15"}),
    ];
    for nodes in [
        vec![dated(), call("c", "mark", json!({})), year],
        vec![dated(), kind()],
        vec![dated(), step, kind()],
        vec![dated(), same, kind()],
    ] {
        Case::calls_agree(chain(nodes), &children, &rows).await
    }
    let items = json!({"executionMode": "loop", "inputField": "items", "outputPath": "items"});
    let loops = chain(vec![
        plain(),
        call("a", "out", items.clone()),
        call("b", "more", items),
    ]);
    let rows = [
        json!({"items": [{"t": null}]}),
        json!({"items": [{"w": 1}, {}]}),
    ];
    Case::calls_agree(loops, &children, &rows).await
}

#[tokio::test]
async fn joins_list_keys_in_the_order_they_were_written() {
    let write = |id: &str, pass: bool, fields: &[(&str, &str)]| {
        let fields = fields.iter().enumerate();
        let fields = fields.map(|(i, (k, v))| json!({"id": i.to_string(), "key": k, "value": v}));
        let content = json!({"passThrough": pass, "expressions": fields.collect::<Value>()});
        Case::node(id, "expressionNode", content)
    };
    let rows = [
        json!({"a": 1, "x": 0}),
        json!({"a": 2}),
        json!({"x": 5, "a": 3}),
    ];
    for case in 0..8 {
        let [pass, first, end] = [1, 2, 4].map(|bit| case & bit > 0);
        let hit = if first { "first" } else { "collect" };
        let mut nodes = vec![
            Case::node("i", "inputNode", json!({})),
            Case::switch("s", hit, &["a > 1", "a > 0", "a == 3"]),
            write("n1", pass, &[("x", "1"), ("y", "2")]),
            write("n2", pass, &[("y", "3"), ("z", "4"), ("x", "5")]),
            write("n3", pass, &[("x", "null"), ("w", "a")]),
        ];
        let mut edges = vec![Case::edge("i", "s", None)];
        edges.extend((1..4).map(|n| Case::edge("s", &format!("n{n}"), Some(n - 1))));
        if end {
            nodes.push(Case::node("o", "outputNode", json!({})));
            edges.extend([3, 1, 2].map(|n| Case::edge(&format!("n{n}"), "o", None)))
        }
        Case::keys_agree(json!({"nodes": nodes, "edges": edges}), &rows).await
    }
}

#[tokio::test]
async fn random_writes_below_scalars_join_like_v1() {
    // V1 writes and ends in place, so no value is a record and all join.
    const KEYS: [&str; 8] = ["a", "a.x", "a.y", "a.b", "a.b.x", "b.a", "x", "y"];
    const VALUES: [&str; 6] = ["x", "y", "a.y", "a.b.y", "null", "1"];
    for seed in Random::seeds(4000) {
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let records = [
            json!({"a": {"b": 5}}),
            json!({"a": {"b": {"x": null, "y": 1}}, "x": null}),
            json!({"a": {"b": null, "y": 3}, "x": 1, "y": 4}),
            json!({"a": 5, "b": {"a": null}, "y": 2}),
            json!({"b": 1}),
        ];
        let rows = [0; 3].map(|_| records[random.below(5)].clone());
        let size = 2 + random.below(3);
        let id = |i: usize| format!("n{i}");
        let mut nodes = vec![Case::node("n0", "inputNode", json!({}))];
        let mut edges = vec![];
        for i in 1..=size {
            let fields = (0..1 + random.below(3)).map(|j| {
                json!({"id": j.to_string(), "key": random.pick(&KEYS), "value": random.pick(&VALUES)})
            });
            let content = json!({"expressions": fields.collect::<Value>(), "passThrough": true});
            nodes.push(Case::node(&id(i), "expressionNode", content));
            let from = if random.below(4) == 0 {
                random.below(i)
            } else {
                0
            };
            edges.push(Case::edge(&id(from), &id(i), None))
        }
        nodes.push(Case::node("end", "outputNode", json!({})));
        edges.extend((1..=size).map(|i| Case::edge(&id(i), "end", None)));
        for i in (1..edges.len()).rev() {
            edges.swap(i, random.below(i + 1))
        }
        Case::agrees(json!({"nodes": nodes, "edges": edges}), &rows).await
    }
}

#[tokio::test]
async fn nothing_runs_after_the_output_that_ends_a_row() {
    let nodes = json!([
        Case::node("i", "inputNode", json!({})),
        Case::switch("s", "collect", &["true", "true", "true"]),
        Case::node("a", "outputNode", json!({})),
        Case::expression("x", "amount + 1"),
        Case::node("b", "outputNode", json!({})),
        Case::expression("y", "1"),
    ]);
    let arms = [("a", 0), ("x", 1), ("y", 2)];
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let mut edges = vec![Case::edge("i", "s", None), Case::edge("x", "b", None)];
        edges.extend(order.map(|i| Case::edge("s", arms[i].0, Some(arms[i].1))));
        let graph = json!({"nodes": nodes, "edges": edges});
        Case::agrees(graph, &[json!({"amount": false}), json!({"amount": 1})]).await;
    }
}

#[tokio::test]
async fn an_input_node_reads_the_request_after_its_edges() {
    let rows = [json!({"a": 1}), json!({"a": {"x": 1}, "early": 2})];
    let nodes = json!([
        Case::node("i", "inputNode", json!({})),
        Case::expression("early", "9"),
        Case::expression("other", "[$nodes.early, a]"),
        Case::expression("r", "[a, early, $nodes.i, $nodes.early, keys($root)]"),
        Case::node("o", "outputNode", json!({})),
    ]);
    for edges in [
        &[("early", "i"), ("i", "r"), ("r", "o")][..],
        &[("early", "i"), ("i", "r"), ("early", "r"), ("r", "o")],
        &[("early", "i"), ("other", "i"), ("i", "r"), ("r", "o")],
        &[
            ("early", "other"),
            ("other", "i"),
            ("i", "o"),
            ("other", "o"),
        ],
        &[("early", "i"), ("i", "o")],
        &[("early", "i")],
    ] {
        let edges = edges.iter().map(|(a, b)| Case::edge(a, b, None));
        let graph = json!({"nodes": nodes, "edges": edges.collect::<Vec<_>>()});
        Case::agrees(graph, &rows).await
    }
}

#[tokio::test]
async fn a_null_is_not_an_environment_to_assign_in() {
    let table = |attributes: Value| {
        let mut content = json!({"hitPolicy": "first",
            "inputs": [{"id": "i", "name": "i", "field": "(q = 1; q)"}],
            "outputs": [{"id": "o", "name": "o", "field": "r"}],
            "rules": [{"_id": "1", "i": "1", "o": "(q = 2; q)"}]});
        let known = content.as_object_mut().unwrap();
        known.extend(attributes.as_object().unwrap().clone());
        let nodes = json!([
            Case::node("i", "inputNode", json!({})),
            Case::node("t", "decisionTableNode", content),
        ]);
        json!({"nodes": nodes, "edges": [Case::edge("i", "t", None)]})
    };
    let rows = [
        json!(null),
        json!({}),
        json!({"a": null}),
        json!({"a": [null, {}]}),
    ];
    for attributes in [
        json!({}),
        json!({"inputField": "a"}),
        json!({"inputField": "a", "executionMode": "loop"}),
    ] {
        Case::agrees(table(attributes), &rows).await
    }
}

#[tokio::test]
async fn random_graphs_end_where_v1_ends() {
    let rows = [(1, json!(false)), (2, json!(1)), (2, json!(false))]
        .map(|(a, b)| json!({"a": a, "flag": b}));
    for seed in Random::seeds(4000) {
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        Case::keys_agree(random.graph(&[]), &rows).await
    }
}

#[tokio::test]
async fn random_routes_through_decisions_end_where_v1_ends() {
    let rows = [
        (1, json!(false)),
        (2, json!(1)),
        (0, json!(null)),
        (3, json!(2)),
    ]
    .map(|(a, b)| json!({"a": a, "flag": b, "n": null}));
    for seed in Random::seeds(3000) {
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let children = json!({"c0": random.graph(&[]), "c1": random.graph(&[])});
        let main = random.graph(&["c0", "c1"]);
        Case::calls_agree(main, &children, &rows).await
    }
}

#[tokio::test]
async fn loops_read_the_lists_before_them() {
    let list = |id: &str, pass: bool, output: Value, key: &str, value: &str| {
        let content = json!({"executionMode": "loop", "inputField": "items", "outputPath": output,
            "passThrough": pass, "expressions": [{"id": "x", "key": key, "value": value}]});
        Case::node(id, "expressionNode", content)
    };
    let rows = [
        json!({"items": [{"price": 3}]}),
        json!({"items": []}),
        json!({"items": [{"price": 1}, {"price": 2}]}),
    ];
    for pass in [true, false] {
        for (seen, output) in [
            ("$nodes.a.items", json!("items")),
            ("[len($nodes.a.items), $nodes.i.items]", json!("items")),
            ("$nodes", json!("items")),
            ("$nodes.a.items[0].cost", json!("other")),
        ] {
            let nodes = [
                Case::node("i", "inputNode", json!({})),
                list("a", pass, json!("items"), "cost", "(price ?? 1) * 2"),
                list("b", pass, output, "seen", seen),
                Case::expression("c", "[$nodes.a.items, $nodes.b]"),
            ];
            let edges = [("i", "a"), ("a", "b"), ("b", "c")].map(|(a, b)| Case::edge(a, b, None));
            Case::agrees(json!({"nodes": nodes, "edges": edges}), &rows).await;
        }
    }
}

#[tokio::test]
async fn some_rows_loop_over_computed_lists_like_v1() {
    for seed in Random::seeds(400) {
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut nodes = vec![Case::node("n0", "inputNode", json!({}))];
        let mut edges = vec![];
        for i in 1..4 + random.below(4) {
            let id = format!("n{i}");
            let (key, other) = (
                random.pick(&["p", "q", "r.s", "r"]),
                random.pick(&["q", "v"]),
            );
            let cell = random.pick(&[
                "p",
                "(q ?? 1) * 2",
                "p + -(q ?? 0)",
                "r ?? 5",
                "{s: p}",
                "[p, q]",
                "sum(map([p, 0.5, -3], # * 2))",
                "10 / p",
                "t = p; t = t + 1; t",
            ]);
            let place = json!({"executionMode": "loop", "inputField": "items",
                "outputPath": random.pick(&["items", "items", "items", "other"]),
                "passThrough": random.below(4) > 0});
            let mut node = match random.below(8) {
                0..=2 => {
                    let test = random.pick(&["on", "k > 1", "k < 4", "len(items) > 1"]);
                    Case::switch(&id, "first", &[test])
                }
                3 => Case::expression(
                    &id,
                    random.pick(&[
                        "sum(map(items, #.p ?? 0))",
                        "t = 0; [map(items, (t = t + (#.p ?? 1); t)), t]",
                        "[items, len(items)]",
                    ]),
                ),
                4 => {
                    let rules = [("> 1", cell), ("", "1")]
                        .map(|(test, cell)| json!({"_id": test, "a": test, "b": cell}));
                    let column = |id: &str, field| json!({"id": id, "name": id, "field": field});
                    let content = json!({"hitPolicy": "first", "rules": rules,
                        "inputs": [column("a", "p")], "outputs": [column("b", key)]});
                    Case::node(&id, "decisionTableNode", content)
                }
                _ => {
                    let fields = [(key, cell), (other, "p")]
                        .map(|(key, value)| json!({"id": key, "key": key, "value": value}));
                    Case::node(&id, "expressionNode", json!({"expressions": fields}))
                }
            };
            if node["type"] != "switchNode" && node["content"]["passThrough"].is_null() {
                let content = node["content"].as_object_mut().unwrap();
                content.extend(place.as_object().unwrap().clone())
            }
            let arm = (nodes.last().unwrap())["type"] == "switchNode";
            edges.push(Case::edge(&format!("n{}", i - 1), &id, arm.then_some(0)));
            nodes.push(node)
        }
        let long = random.below(9);
        let mut item = |i: usize| match random.below(9) {
            0 => json!({"p": null, "q": i}),
            1 => json!({"q": 2.5, "r": {"s": 1}}),
            _ => json!({"p": random.below(4), "q": random.below(30) as f64 / 10.0}),
        };
        let mut rows = vec![];
        for k in 0..9 {
            let size = if k == long { 40 } else { k * 7 % 5 };
            let items = (0..size).map(&mut item).collect::<Value>();
            rows.push(json!({"on": k % 2 == 0, "k": k, "items": items}))
        }
        let odd = [
            json!(5),
            json!(null),
            json!({"p": 1}),
            json!("a"),
            json!([]),
        ];
        if seed % 3 == 0 {
            rows[4]["items"] = odd[seed as usize % 5].clone();
            rows[seed as usize % 9]["items"] = odd[seed as usize / 5 % 5].clone()
        }
        if seed % 7 == 0 {
            rows[2].as_object_mut().unwrap().remove("items");
        }
        Case::agrees(json!({"nodes": nodes, "edges": edges}), &rows).await
    }
}

#[tokio::test]
async fn members_draw_in_turn() {
    let settings = lane::RuntimeOptions {
        seed: Some(42),
        ..Default::default()
    };
    let draws = format!("[{}]", ["rand(1000000)"; 5].join(","));
    let draws = lane::Program::standard(&draws).unwrap();
    let draws = draws.evaluate_with(&json!({}), settings).unwrap();
    let d = json!(draws);
    let arm = |test: &str, value: &str| json!({"id": test, "condition": test, "value": value});
    let choose = |arms: Vec<Value>| json!({"id": "b", "type": "match", "props": {"data": {"key": "company.v", "arms": arms}}});
    let draw = "rand(1000000)";
    let table = json!({"id": "b", "type": "decisionTable", "props": {"data": {
        "hitPolicy": "first",
        "inputs": [{"id": "in", "field": "company.revenue"}],
        "outputs": [{"id": "v", "field": "company.v"}, {"id": "w", "field": "company.w"}],
        "rules": [{"_id": "a", "in": "1", "v": draw, "w": draw}, {"_id": "b", "in": "", "v": draw, "w": draw}],
    }}});
    let second = format!("{draw} == {}", d[1]);
    let cases = [
        (
            choose(vec![arm("company.revenue == 1", draw), arm("", draw)]),
            json!([d[0], d[1], d[2]]),
        ),
        (table, json!([d[0], d[2], d[4]])),
        (
            choose(vec![
                arm(&format!("{draw} < 0"), "1"),
                arm(&second, "2"),
                arm("", "3"),
            ]),
            json!([2, 3, 3]),
        ),
    ];
    let rows = [json!({"companies": [{"revenue": 0}, {"revenue": 1}, {"revenue": 0}]})];
    for (block, expected) in cases {
        let policy = json!({"blocks": [
            {"id": "g", "type": "dataModel", "props": {"data": {"name": "globals", "scope": "global", "properties": [
                {"id": "c", "name": "companies", "type": "relationship", "target": "company", "array": true}]}}},
            {"id": "m", "type": "dataModel", "props": {"data": {"name": "company", "scope": "entity", "properties": [
                {"id": "r", "name": "revenue", "type": "number"}]}}},
            block,
        ]});
        let program = Case::prepare(policy).await;
        let mut session = program.session();
        let options = EvaluationOptions {
            seed: Some(42),
            ..Default::default()
        };
        session.run(&rows[..], options).await;
        let result = json!(session.result(0).unwrap());
        let members = result["companies"].as_array().unwrap().iter();
        assert_eq!(members.map(|m| m["v"].clone()).collect::<Value>(), expected);
    }
}

#[tokio::test]
async fn failed_cells_name_their_own_column() {
    let policy = json!({"blocks": [
        {"id": "m", "type": "dataModel", "props": {"data": {"name": "order", "scope": "entity", "properties": [
            {"id": "x", "name": "x", "type": "number"}]}}},
        {"id": "t", "type": "decisionTable", "props": {"data": {
            "hitPolicy": "first",
            "inputs": [{"id": "low", "field": "order.x"}, {"id": "high", "field": "order.x"}],
            "outputs": [{"id": "v", "field": "order.v"}],
            "rules": [{"_id": "a", "low": ">= 0", "high": "> 4", "v": "1"}, {"_id": "b", "low": "", "high": "", "v": "2"}],
        }}},
    ]});
    let program = Case::prepare(policy).await;
    let rows = [0, -1, 5].map(|x| json!({"order": {"x": x}}));
    let mut session = program.session();
    let options = EvaluationOptions {
        trace: true,
        ..Default::default()
    };
    session.run(&rows[..], options).await;
    for (i, failed) in [json!({"0": [1]}), json!({"0": [0, 1]}), Value::Null]
        .into_iter()
        .enumerate()
    {
        let trace = session.trace(i).unwrap().document(false);
        assert_eq!(trace["executions"][0]["failedCells"], failed);
    }
}

#[tokio::test]
async fn late_children_keep_their_steps_behind_a_plain_wrapper() {
    let call = |id: &str, key: &str| Case::node(id, "decisionNode", json!({ "key": key }));
    let input = Case::node("i", "inputNode", json!({}));
    let document = |v: Value| Arc::new(serde_json::from_value::<DecisionContent>(v).unwrap());
    let child = document(json!({
        "nodes": [input, Case::expression("v", "(a + 1) * 2")], "edges": [Case::edge("i", "v", None)]}));
    let wrapper = document(json!({
        "nodes": [input, call("c", "child")], "edges": [Case::edge("i", "c", None)]}));
    let ready = Arc::new(AtomicBool::new(false));
    let open = ready.clone();
    let loader = ClosureLoader::new(move |key: String| {
        let found = open.load(Ordering::Relaxed).then(|| match key.as_str() {
            "child" => child.clone(),
            _ => wrapper.clone(),
        });
        async move { found.ok_or_else(|| LoaderError::NotFound(key).into()) }
    });
    let main = json!({
        "nodes": [input, call("first", "wrapper"), call("second", "child")],
        "edges": [Case::edge("i", "first", None), Case::edge("i", "second", None)]});
    let DecisionContent::Graph(main) = serde_json::from_value(main).unwrap() else {
        panic!("graph")
    };
    let decision = Decision::from(main).with_loader(Arc::new(loader));
    let program = decision.prepare_with_steps().await.unwrap();
    ready.store(true, Ordering::Relaxed);
    let rows = [json!({"a": 1})];
    let mut session = program.session();
    let options = EvaluationOptions {
        trace: true,
        ..Default::default()
    };
    session.run(&rows[..], options).await;
    let trace = session.trace(0).unwrap().document(false);
    let steps = trace["steps"].as_array().unwrap().iter();
    let places: Vec<_> = steps.map(|step| step["in"].clone()).collect();
    assert_eq!(places, ["/first/c", "/second"]);
}

#[tokio::test]
async fn a_new_loader_failure_replaces_the_old_one() {
    let schema = json!({"type": "object", "properties": {"c": {"$dictionary": "colors"}}});
    let main: DecisionContent = serde_json::from_value(json!({
        "imports": ["colors"], "edges": [],
        "nodes": [Case::node("i", "inputNode", json!({"schema": schema.to_string()}))]}))
    .unwrap();
    let main = Arc::new(main);
    let offline = Arc::new(AtomicBool::new(false));
    let state = offline.clone();
    let loader = ClosureLoader::new(move |key: String| {
        let result = match (key.as_str(), state.load(Ordering::Relaxed)) {
            ("main", _) => Ok(main.clone()),
            (_, false) => Err(LoaderError::NotFound(key).into()),
            (_, true) => Err(LoaderError::Internal {
                key,
                source: anyhow::anyhow!("offline"),
            }
            .into()),
        };
        async move { result }
    });
    let engine = DecisionEngine::default()
        .with_loader(Arc::new(loader))
        .with_version(Version::V2);
    let error = || async {
        let input = json!({"c": "red"}).into();
        engine.evaluate("main", input).await.unwrap_err()
    };
    assert!(error().await.to_string().contains("NotFound"));
    offline.store(true, Ordering::Relaxed);
    assert!(error().await.to_string().contains("offline"));
}

#[tokio::test]
async fn a_missing_dictionary_fails_only_the_nodes_that_use_it() {
    let missing = json!({"type": "object", "properties": {"c": {"$dictionary": "missing"}}});
    let plain = json!({"type": "object", "properties": {"a": {"type": "number"}}});
    let schema = |schema: Value| json!({"schema": schema.to_string()});
    let graph = json!({
        "nodes": [
            Case::node("i", "inputNode", schema(plain)),
            Case::switch("s", "first", &["a > 0", ""]),
            Case::node("x", "outputNode", json!({})),
            Case::node("y", "outputNode", schema(missing)),
        ],
        "edges": [Case::edge("i", "s", None), Case::edge("s", "x", Some(0)), Case::edge("s", "y", Some(1))]});
    let rows = [json!({"a": 1}), json!({"a": 0})];
    Case::agrees(graph.clone(), &rows).await;
    let program = Case::prepare(graph).await;
    let mut session = program.session();
    session.run(&rows[..], Default::default()).await;
    let error = session.result(1).unwrap_err().to_string();
    assert!(error.contains("unknown dictionary 'missing'"), "{error}");
}

#[tokio::test]
async fn a_failing_cell_yields_to_one_that_rules_the_case_out() {
    let rule = |i: usize| json!({"_id": format!("r{i}"), "s": "number($) > 5", "k": format!("'k{i}'"), "v": i.to_string()});
    for (size, guard) in [(9, false), (9, true), (2, false), (2, true)] {
        let mut rules: Vec<_> = (0..size).map(rule).collect();
        if guard {
            rules[0]["k"] = json!("contains($, 'zz')")
        }
        rules.push(json!({"_id": "last", "s": "", "k": "'q'", "v": "77"}));
        let table = Case::order(
            "decisionTable",
            json!({
                "hitPolicy": "first",
                "inputs": [{"id": "s", "field": "order.s"}, {"id": "k", "field": "order.k"}],
                "outputs": [{"id": "v", "field": "order.v"}],
                "rules": rules,
            }),
        );
        let program = Case::prepare(table).await;
        let rows = ["q", "k1", "none"].map(|k| json!({"order": {"s": "-", "k": k}}));
        for trace in [false, true] {
            let options = EvaluationOptions {
                trace,
                ..Default::default()
            };
            let mut session = program.session();
            session.run(&rows[..], options).await;
            assert_eq!(json!(session.result(0).unwrap())["order"]["v"], 77);
            let error = session.result(1).unwrap_err().to_string();
            assert!(error.contains("number($) > 5"), "{error}");
            assert_eq!(json!(session.result(2).unwrap())["order"]["v"], Value::Null);
        }
    }
}

#[tokio::test]
async fn conditions_not_drawn_are_not_reported_as_met() {
    let arm = |test: &str| json!({"id": test, "condition": test, "value": "1"});
    let arms = [arm("order.s == 'x'"), arm("rand(100) < 0"), arm("")];
    let policy = Case::order("match", json!({"key": "order.v", "arms": arms}));
    let program = Case::prepare(policy).await;
    let rows = [json!({"order": {"s": "x"}})];
    let mut session = program.session();
    let options = EvaluationOptions {
        trace: true,
        ..Default::default()
    };
    session.run(&rows[..], options).await;
    let trace = session.trace(0).unwrap().document(false);
    assert_eq!(trace["executions"][0]["arms"], json!([true, false, true]));
}

#[tokio::test]
async fn one_request_sees_one_version_of_a_late_child() {
    let input = Case::node("i", "inputNode", json!({}));
    let version = Arc::new(AtomicUsize::new(0));
    let next = version.clone();
    let child = input.clone();
    let loader = ClosureLoader::new(move |key: String| {
        let found = match next.load(Ordering::Relaxed) {
            0 => Err(LoaderError::NotFound(key).into()),
            _ => {
                let v = next.fetch_add(1, Ordering::Relaxed).to_string();
                let graph = json!({"nodes": [child, Case::expression("v", &v)], "edges": [Case::edge("i", "v", None)]});
                Ok(Arc::new(serde_json::from_value(graph).unwrap()))
            }
        };
        async move { found }
    });
    let call =
        json!({"key": "late", "executionMode": "loop", "inputField": "xs", "outputPath": "ys"});
    let main = json!({
        "nodes": [input, Case::node("c", "decisionNode", call)], "edges": [Case::edge("i", "c", None)]});
    let DecisionContent::Graph(main) = serde_json::from_value(main).unwrap() else {
        panic!("graph")
    };
    let decision = Decision::from(main).with_loader(Arc::new(loader));
    let program = decision.prepare().await.unwrap();
    version.store(1, Ordering::Relaxed);
    let rows = [json!({"xs": [{}, {}, {}]}), json!({"xs": [{}, {}]})];
    let mut session = program.session();
    session.run(&rows[..], Default::default()).await;
    let results = [0, 1].map(|i| json!(session.result(i).unwrap())["ys"].clone());
    assert_eq!(
        results,
        [
            json!([{"v": 1}, {"v": 1}, {"v": 1}]),
            json!([{"v": 2}, {"v": 2}])
        ]
    );
}

#[tokio::test]
async fn the_last_of_equal_lists_reaches_the_next_node() {
    let table = json!({"hitPolicy": "collect", "inputs": [], "outputs": [{"id": "x", "name": "x", "field": "x"}],
        "rules": [{"_id": "r", "x": "a"}]});
    let script = json!({"source": "export const handler = (input) => input;"});
    let texts = json!({"executionMode": "loop", "expressions": [
        {"id": "t", "key": "text", "value": "string(x)"},
        {"id": "n", "key": "n", "value": "len(string(x))"}]});
    let nodes = [
        Case::node("i", "inputNode", json!({})),
        Case::node("t", "decisionTableNode", table),
        Case::node("f", "functionNode", script),
        Case::node("s", "expressionNode", texts),
    ];
    let edges = [("i", "t"), ("t", "f"), ("t", "s"), ("f", "s")];
    let edges = edges.map(|(from, to)| Case::edge(from, to, None));
    let row = serde_json::from_str(r#"{"a": 2.50}"#).unwrap();
    Case::agrees(json!({"nodes": nodes, "edges": edges}), &[row]).await
}

/// A step written as `key = value; ...`, with where it reads and writes.
struct Step(&'static str, &'static str, &'static str, Value);
impl Case {
    fn steps(steps: &[Step], edges: &str) -> Value {
        let mut nodes = vec![Self::node("in", "inputNode", json!({}))];
        for Step(id, kind, fields, more) in steps {
            let mut content = json!({"passThrough": true});
            match *kind {
                "decisionNode" => content["key"] = json!(fields),
                _ => {
                    let list = fields.split("; ").enumerate().map(|(i, field)| {
                        let (key, value) = field.split_once(" = ").unwrap();
                        json!({"id": i.to_string(), "key": key, "value": value})
                    });
                    content["expressions"] = list.collect()
                }
            }
            for (key, value) in more.as_object().unwrap() {
                content[key] = value.clone()
            }
            nodes.push(Self::node(id, kind, content))
        }
        nodes.push(Self::node("end", "outputNode", json!({})));
        let edges = edges.split(' ').map(|edge| {
            let (from, to) = edge.split_once('>').unwrap();
            Self::edge(from, to, None)
        });
        json!({"nodes": nodes, "edges": edges.collect::<Vec<_>>()})
    }
    /// As V1 answers, nulls included, in every mode and as its trace is read.
    async fn nulls_agree(document: &Value, child: &Value, rows: &[Value]) {
        let loader = MemoryLoader::default();
        for (key, document) in [("main", document), ("child", child)] {
            let document: DecisionContent = serde_json::from_value(document.clone()).unwrap();
            loader.add(key, document)
        }
        let engine = DecisionEngine::default().with_loader(Arc::new(loader));
        let program = engine.prepare("main", &[]).await.unwrap();
        let mut expected = vec![];
        for row in rows {
            expected.push(json!(
                engine.evaluate("main", row.into()).await.unwrap().result
            ))
        }
        let variables: Vec<_> = rows.iter().map(Variable::from).collect();
        let single = variables.iter().map(View::from).enumerate();
        let columns = pack(rows.iter().map(Some).collect());
        let batches = [(0, View::from(rows)), (0, View::from(columns))];
        for (first, view) in single.chain(batches) {
            for trace in [false, true] {
                let mut session = program.session();
                let options = EvaluationOptions {
                    trace,
                    ..Default::default()
                };
                session.run(view, options).await;
                for (i, row) in rows[first..][..view.len()].iter().enumerate() {
                    let expected = &expected[first + i];
                    let result = json!(session.result(i).unwrap());
                    assert_eq!(result, *expected, "{row} {document}");
                    let Some(trace) = session.trace(i) else {
                        continue;
                    };
                    let nodes = Node::read(&trace.document(true), row);
                    let end = nodes.iter().find(|n| n.id == "end").unwrap();
                    let read = replay::merge(json!({}), end.output.clone().unwrap(), &[]);
                    assert_eq!(read, *expected, "{row} {document}")
                }
            }
        }
    }
}

#[tokio::test]
async fn a_record_keeps_its_nulls_under_another_name_like_v1() {
    let set = |id, fields| Step(id, "expressionNode", fields, json!({}));
    let call = |id| Step(id, "decisionNode", "child", json!({}));
    let two = "in>p in>q p>end q>end";
    let row = "in>p p>q q>end";
    let all = "in>p in>q p>q p>end q>end in>end";
    let looped = json!({"executionMode": "loop", "inputField": "items", "outputPath": "items"});
    let cases = [
        (
            vec![
                set("p", "c = customer; p = 1"),
                set("q", "c = customer; q = 1"),
            ],
            two,
        ),
        (
            vec![set("p", "c = customer"), set("q", "c = customer")],
            row,
        ),
        (
            vec![set("p", "c = customer"), set("q", "customer = c")],
            row,
        ),
        (
            vec![set("p", "c = customer; d = c"), set("q", "d = customer")],
            two,
        ),
        (
            vec![set("p", "c.of = customer"), set("q", "c.of = customer")],
            two,
        ),
        (
            vec![
                set("p", "c = {of: customer}"),
                set("q", "c = {of: customer}"),
            ],
            two,
        ),
        (
            vec![set("p", "c = customer.home"), set("q", "c = customer.home")],
            two,
        ),
        (
            vec![
                set("p", "c = vip ? customer : other"),
                set("q", "c = customer"),
            ],
            two,
        ),
        (
            vec![set("p", "other = customer"), set("q", "other = other")],
            row,
        ),
        (
            vec![
                set("p", "c = merge([customer, {}])"),
                set("q", "c = customer"),
            ],
            two,
        ),
        (
            vec![
                set("p", "customer = merge([customer, {}])"),
                set("q", "q = 1"),
            ],
            two,
        ),
        (
            vec![set("p", "c = $nodes.in.customer"), set("q", "c = customer")],
            two,
        ),
        (
            vec![
                set("p", "c = {email: customer.email, home: customer.home}"),
                set("q", "c = customer"),
            ],
            two,
        ),
        (vec![call("p"), set("q", "c = customer")], two),
        (vec![call("p"), set("q", "c = customer")], row),
        (vec![call("p"), call("q")], two),
        (
            vec![set("p", "customer.p = 1"), set("q", "customer.p = 1")],
            two,
        ),
        (vec![set("p", "customer.p = 1"), set("q", "q = 1")], all),
        (
            vec![
                Step(
                    "p",
                    "expressionNode",
                    "p = 1",
                    json!({"outputPath": "customer"}),
                ),
                set("q", "q = 1"),
            ],
            all,
        ),
        (vec![set("p", "other = customer"), set("q", "q = 1")], all),
        (vec![set("p", "c = customer"), call("q")], row),
        (
            vec![
                Step("p", "expressionNode", "c = of", looped.clone()),
                Step("q", "expressionNode", "c = of", looped),
            ],
            row,
        ),
    ];
    let person = json!({"name": "A", "email": null, "home": {"zip": null, "city": "B"}});
    let items = json!([{"of": {"n": null}}, {"of": {"m": 1}}]);
    let rows = [
        json!({"customer": person, "other": {"email": null, "x": 1}, "vip": true, "items": items}),
        json!({"customer": person, "other": {"name": "C", "email": null}, "vip": false, "items": items}),
        json!({"customer": {"name": "A"}, "other": {}, "vip": false, "items": []}),
        json!({"customer": null, "vip": true, "items": items}),
        json!({"customer": {"of": {"z": null}}, "other": {"b": null}, "vip": true, "items": []}),
    ];
    let children = [
        Case::steps(&[set("p", "c = customer")], "in>p p>end"),
        Case::steps(
            &[set("p", "c = customer"), set("q", "c = c")],
            "in>p in>q p>end q>end",
        ),
    ];
    for (steps, edges) in &cases {
        for child in &children {
            Case::nulls_agree(&Case::steps(steps, edges), child, &rows).await
        }
    }
}

#[tokio::test]
async fn a_long_chain_hands_on_a_record_like_v1() {
    let input = Case::node("in", "inputNode", json!({}));
    let steps = (0..150).map(|i| {
        let content = json!({"passThrough": true, "expressions": [
            {"id": "a", "key": "c", "value": "customer"},
            {"id": "b", "key": format!("k{i}"), "value": "customer.total + 1"}]});
        Case::node(&format!("n{i}"), "expressionNode", content)
    });
    let end = Case::node("end", "outputNode", json!({}));
    let nodes: Vec<_> = [input].into_iter().chain(steps).chain([end]).collect();
    let id = |i: usize| nodes[i]["id"].as_str().unwrap();
    let edges: Vec<_> = (1..nodes.len())
        .map(|i| Case::edge(id(i - 1), id(i), None))
        .collect();
    let document = json!({"nodes": nodes, "edges": edges});
    let row = json!({"customer": {"total": 1, "email": null}});
    Case::nulls_agree(&document, &json!({"nodes": [], "edges": []}), &[row]).await
}
