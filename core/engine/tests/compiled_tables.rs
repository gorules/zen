use serde_json::{json, Value};
use std::sync::Arc;
use zen_engine::{
    compiled::Program, loader::MemoryLoader, model::DecisionContent, DecisionEngine,
    EvaluationOptions,
};
use zen_expression::lane;

struct Random(u64);
impl Random {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15))
    }
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n
    }
    fn pick<'a>(&mut self, list: &[&'a str]) -> &'a str {
        list[self.below(list.len())]
    }
    /// Rules with blank cells, failing cells, and outputs inside each other.
    fn table(&mut self, prefix: &str) -> Value {
        let tests = [
            "", "", "1", "2", "> 1", "[0..2]", "1, 3", "$ > 0", "\"a\"", "null",
        ];
        let fields = ["x", "", "y", "x + 1", "o.n"];
        let cells = [
            "",
            "",
            "1",
            "2.5",
            "true",
            "\"s\"",
            "null",
            "x",
            "x + 1",
            "x + 1",
            "o",
            "o.n",
            "[x, y]",
            "{k: x}",
            "number(y)",
            "10 / x",
            "t = x * 2; t + 1",
            "$",
        ];
        let paths = [
            "a", "b", "c", "r.p", "r.q", "r", "r.q.z", "a[]", "b[]", "r.l[]",
        ];
        let field = |f: &str| match f {
            "" | "x + 1" => f.replace("x", &format!("{prefix}x")),
            _ => format!("{prefix}{f}"),
        };
        let cell = |c: &str| {
            let mut out = String::new();
            let mut quoted = false;
            let bytes: Vec<char> = c.chars().collect();
            for (i, &ch) in bytes.iter().enumerate() {
                quoted ^= ch == '"';
                let alone = |j: Option<usize>| {
                    let ch = j.and_then(|j| bytes.get(j));
                    ch.is_none_or(|c| !c.is_alphanumeric())
                };
                let name = "xyo".contains(ch) && alone(i.checked_sub(1)) && alone(Some(i + 1));
                if name && !quoted {
                    out.push_str(prefix)
                }
                out.push(ch)
            }
            out
        };
        let own = |c: &&str| prefix.is_empty() || !["o", "o.n"].contains(c);
        let fields: Vec<_> = fields.into_iter().filter(own).collect();
        let cells: Vec<_> = cells.into_iter().filter(own).collect();
        let mut outputs = vec![];
        for _ in 0..1 + self.below(4) {
            let path = self.pick(&paths);
            if !outputs.contains(&path) {
                outputs.push(path)
            }
        }
        let inputs: Vec<_> = (0..1 + self.below(3)).map(|_| self.pick(&fields)).collect();
        let few = self.below(2) == 0;
        let size = 1 + self.below(if few { 4 } else { 20 });
        let rules: Vec<_> = (0..size)
            .map(|k| {
                let mut rule = json!({ "_id": format!("r{k}") });
                for (i, input) in inputs.iter().enumerate() {
                    let test = match (*input, self.pick(&tests)) {
                        ("", test) if !test.is_empty() => cell(self.pick(&["x > 1", "x == 2"])),
                        (_, test) => test.to_string(),
                    };
                    rule[format!("i{i}")] = json!(test)
                }
                for i in 0..outputs.len() {
                    rule[format!("o{i}")] = json!(cell(self.pick(&cells)))
                }
                rule
            })
            .collect();
        let column = |kind: &str, i: usize, field: String| json!({"id": format!("{kind}{i}"), "name": field, "field": field});
        json!({
            "hitPolicy": self.pick(&["first", "first", "collect"]),
            "inputs": inputs.iter().enumerate().map(|(i, f)| column("i", i, field(f))).collect::<Vec<_>>(),
            "outputs": outputs.iter().enumerate().map(|(i, f)| column("o", i, field(f))).collect::<Vec<_>>(),
            "rules": rules,
        })
    }
    /// Many rules with constants of their own, of which few suit one row.
    fn wide(&mut self, prefix: &str, size: usize) -> Value {
        let fields = [("x", 0), ("y", 1), ("x", 2), ("", 3), ("10 / x", 4)];
        let inputs: Vec<_> = (0..1 + self.below(4))
            .map(|_| fields[self.below(5)])
            .collect();
        let (blank, computed) = (self.below(4), self.below(3) == 0);
        let spread = [size, size / 20 + 1, 5][self.below(3)];
        let rules = (0..size).map(|k| {
            let mut rule = json!({"_id": format!("r{k}")});
            for (i, (_, kind)) in inputs.iter().enumerate() {
                let n = [k % spread, self.below(spread)][self.below(2)];
                let test = match (kind, self.below(8)) {
                    _ if self.below(8) < blank => String::new(),
                    (0, 0) => format!("> {}", size - size / 40),
                    (0, 1) => format!("{n}, {}", n + 7),
                    (0, 2) => format!("not in [{n}, 3]"),
                    (0 | 2, 3) => format!("$ >= {n} and $ < {}.5", n + 2),
                    (0 | 2, 4 | 5) => format!("[{n}..{})", n + 3),
                    (0 | 2, _) => format!("{n}"),
                    (1, 0) => format!("\"K{n}\", \"a\""),
                    (1, 1) => format!("len($) > {}", n % 9),
                    (1, _) => format!("\"K{n}\""),
                    (4, 0..=3) => format!("$ > {} and {prefix}y == \"K{n}\"", n % 9),
                    (4, _) => format!("> {n}"),
                    (_, 0..=3) => format!("{prefix}x == {n} and {prefix}y == \"K{n}\""),
                    (_, 4) => format!("{prefix}y != \"K{n}\" and {prefix}x > {}", size / 2),
                    (_, 5) => format!("{prefix}x > {n} and {prefix}x + 1 > {n}"),
                    (_, _) => format!("{prefix}x > {n} and {prefix}y == \"K{}\"", k % 9),
                };
                rule[format!("i{i}")] = json!(test)
            }
            let cell = match self.below(4) {
                0 if computed => format!("{prefix}x + {k}"),
                1 => String::new(),
                _ => format!("\"R{k}\""),
            };
            rule["o0"] = json!(cell);
            rule["o1"] = json!(k.to_string());
            rule
        });
        let rules: Vec<_> = rules.collect();
        let input = |(i, (f, _)): (usize, &(&str, _))| {
            let field = match *f {
                "" => String::new(),
                f => f.replace(['x', 'y'], &format!("{prefix}{}", &f[f.len() - 1..])),
            };
            json!({"id": format!("i{i}"), "name": f, "field": field})
        };
        json!({
            "hitPolicy": self.pick(&["first", "first", "collect"]),
            "inputs": inputs.iter().enumerate().map(input).collect::<Vec<_>>(),
            "outputs": [{"id": "o0", "name": "a", "field": "a"}, {"id": "o1", "name": "b", "field": "b"}],
            "rules": rules,
        })
    }
    /// One field of a kind for the rows of a wide table.
    fn suited(&mut self, size: usize) -> Value {
        let n = self.below(size + 2);
        let x = match self.below(12) {
            0 => json!(null),
            1 => json!("K1"),
            3 => json!(0),
            2 => json!(n as f64 + 0.5),
            _ => json!(n),
        };
        let y = [
            json!(format!("K{n}")),
            json!(format!("K{}", n % 9)),
            json!("a"),
            json!(null),
        ];
        json!({"x": x, "y": y[self.below(4).min(self.below(4))]})
    }
    fn graph(&mut self) -> Value {
        let mut table = self.table("");
        table["passThrough"] = json!(self.below(2) == 0);
        if self.below(2) == 0 {
            table["inputField"] = json!("items");
            table["executionMode"] = json!("loop")
        }
        table["outputPath"] = [json!(null), json!("out")][self.below(2)].clone();
        let keys = "[keys($root), type(a), type(r) == 'object' ? keys(r) : r]";
        Case::line(vec![
            Case::node("t", "decisionTableNode", table),
            Case::expression("k", &[("k", keys)], json!({"passThrough": true})),
        ])
    }
    fn policy(&mut self) -> Value {
        let table = self.table("order.");
        Case::policy(json!({"id": "t", "type": "decisionTable", "props": {"data": table}}))
    }
    fn record(&mut self) -> Value {
        let mut record = json!({});
        for key in ["x", "y", "o"] {
            let value = match (key, self.below(12)) {
                (_, 0) => continue,
                (_, 1) => json!(null),
                ("o", n) => json!({"n": n % 4, "m": 1}),
                ("y", n) => [json!("a"), json!("7"), json!(1), json!(2.5)][n % 4].clone(),
                (_, n) => json!(n % 4),
            };
            record[key] = value
        }
        record
    }
}

struct Case;
impl Case {
    fn node(id: &str, kind: &str, content: Value) -> Value {
        json!({"id": id, "name": id, "type": kind, "content": content})
    }
    fn expression(id: &str, list: &[(&str, &str)], mut attributes: Value) -> Value {
        let list = list.iter().enumerate();
        let list: Vec<_> = list
            .map(|(i, (key, value))| json!({"id": i.to_string(), "key": key, "value": value}))
            .collect();
        attributes["expressions"] = json!(list);
        Self::node(id, "expressionNode", attributes)
    }
    fn table(outputs: &[&str], rules: &[(&str, &[&str])], mut attributes: Value) -> Value {
        let columns = outputs.iter().enumerate();
        let columns: Vec<_> = columns
            .map(|(i, f)| json!({"id": format!("o{i}"), "name": f, "field": f}))
            .collect();
        let rules = rules.iter().enumerate().map(|(k, (test, cells))| {
            let mut rule = json!({"_id": k.to_string(), "in": test});
            for (i, cell) in cells.iter().enumerate() {
                rule[format!("o{i}")] = json!(cell)
            }
            rule
        });
        attributes["rules"] = rules.collect();
        attributes["outputs"] = json!(columns);
        attributes["inputs"] = json!([{"id": "in", "name": "x", "field": "x"}]);
        if attributes["hitPolicy"].is_null() {
            attributes["hitPolicy"] = json!("first")
        }
        Self::node("t", "decisionTableNode", attributes)
    }
    fn line(mut nodes: Vec<Value>) -> Value {
        nodes.insert(0, Self::node("i", "inputNode", json!({})));
        let edges = nodes.windows(2).enumerate();
        let edges: Vec<_> = edges
            .map(|(i, w)| json!({"id": i.to_string(), "sourceId": w[0]["id"], "targetId": w[1]["id"]}))
            .collect();
        json!({"nodes": nodes, "edges": edges})
    }
    fn policy(block: Value) -> Value {
        json!({"blocks": [
            {"id": "m", "type": "dataModel", "props": {"data": {"name": "order", "scope": "entity", "properties": [
                {"id": "x", "name": "x", "type": "number"},
                {"id": "y", "name": "y", "type": "string"}]}}},
            block,
        ]})
    }
    fn engine(document: Value) -> DecisionEngine {
        let document: DecisionContent = serde_json::from_value(document).unwrap();
        let loader = MemoryLoader::default();
        loader.add("main", document);
        DecisionEngine::default().with_loader(Arc::new(loader))
    }
    async fn program(document: Value) -> Program {
        Self::engine(document).prepare("main", &[]).await.unwrap()
    }
    async fn answers(
        program: &Program,
        rows: &[Value],
        options: EvaluationOptions,
    ) -> Vec<Result<String, String>> {
        let mut session = program.session();
        session.run(rows, options).await;
        let result = |i| session.result(i).map_err(|e| e.to_string());
        (0..rows.len())
            .map(|i| result(i).map(|v| serde_json::to_string(&v).unwrap()))
            .collect()
    }
    /// One request and a batch answer alike, key order included, traced or
    /// not. What V1 answers, they answer too.
    async fn agrees(document: Value, rows: &[Value], ordered: bool) {
        let engine = Self::engine(document.clone());
        let Ok(program) = engine.prepare("main", &[]).await else {
            return;
        };
        for trace in [false, true] {
            let options = || EvaluationOptions {
                trace,
                ..Default::default()
            };
            let many = Self::answers(&program, rows, options()).await;
            for (row, many) in rows.iter().zip(many) {
                let one = Self::answers(&program, std::slice::from_ref(row), options()).await;
                assert_eq!(one[0], many, "{row} {document}");
                let expected = engine.evaluate_with_opts("main", row.into(), options());
                let Ok(expected) = expected.await else {
                    // Another cell can rule out a case whose own cell fails.
                    let hidden = many.is_ok() && document.to_string().contains("\"10 / ");
                    assert!(many.is_err() || hidden, "{many:?} {row} {document}");
                    continue;
                };
                let expected = serde_json::to_string(&expected.result).unwrap();
                let many = many.unwrap_or_else(|e| panic!("{e} {expected} {row} {document}"));
                if ordered {
                    assert_eq!(many, expected, "{row} {trace} {document}")
                } else {
                    let parse = |v: &str| serde_json::from_str::<Value>(v).unwrap();
                    assert_eq!(parse(&many), parse(&expected), "{row} {trace} {document}")
                }
            }
        }
    }
}

#[tokio::test]
async fn every_row_lists_its_outputs_in_the_order_of_the_table() {
    let rows = [json!({"x": 1}), json!({"x": 2}), json!({"x": 3})];
    for cell in ["x", "7"] {
        let table = Case::table(
            &["a", "b"],
            &[("1", &["", cell]), ("2", &[cell, cell])],
            json!({}),
        );
        let keys = Case::expression("k", &[("k", "keys($root)")], json!({"passThrough": true}));
        Case::agrees(Case::line(vec![table, keys]), &rows, true).await
    }
}

#[tokio::test]
async fn outputs_inside_each_other_are_written_in_turn() {
    let rows = [json!({"x": 1}), json!({"x": 2}), json!({"x": 3})];
    let rules: [(&str, &[&str]); 3] = [
        ("1", &["{q: x, w: 1}", "x + 1", "5"]),
        ("2", &["", "x + 1", ""]),
        ("", &["{q: x}", "", "x"]),
    ];
    for outputs in [["o", "o.q", "s"], ["o.q", "o", "s"], ["o.p", "s", "o.q"]] {
        for policy in ["first", "collect"] {
            let table = Case::table(&outputs, &rules, json!({"hitPolicy": policy}));
            Case::agrees(Case::line(vec![table]), &rows, true).await
        }
    }
}

#[tokio::test]
async fn loops_run_as_one_batch() {
    let item = |i: i64, k: i64| json!({"x": (i + k) % 3, "o": {"n": k}});
    let rows: Vec<_> = (0..4)
        .map(|i| json!({"items": (0..5).map(|k| item(i, k)).collect::<Vec<_>>()}))
        .collect();
    let mode = json!({"executionMode": "loop", "inputField": "items", "outputPath": "r"});
    let nodes = [
        Case::expression("e", &[("v", "t = x > 1 ? 2 : 3; t + 1")], mode.clone()),
        Case::expression("e", &[("v", "rand(100) >= 0")], mode.clone()),
        Case::expression("e", &[("v", "{n: x}"), ("v.w", "x + 1")], mode.clone()),
        Case::table(
            &["a", "b"],
            &[("1", &["t = x; t + 1", "x"]), ("", &["rand(1)", ""])],
            mode,
        ),
    ];
    for node in nodes {
        let document = Case::line(vec![node]);
        let program = Case::program(document.clone()).await;
        let mut session = program.session();
        session.enable_diagnostics(true);
        session.run(&rows[..], Default::default()).await;
        let submissions = &session.diagnostics().unwrap().submissions;
        let widest = submissions.iter().map(|s| s.width).max();
        assert_eq!(widest, Some(20), "{document}");
        if !document.to_string().contains("rand(1)") {
            Case::agrees(document, &rows, true).await
        }
    }
}

#[tokio::test]
async fn items_draw_in_turn() {
    let seeded = || EvaluationOptions {
        seed: Some(42),
        ..Default::default()
    };
    let draw = "rand(1000000)";
    let draws = format!("[{}]", [draw; 6].join(","));
    let settings = lane::RuntimeOptions {
        seed: Some(42),
        ..Default::default()
    };
    let draws = lane::Program::standard(&draws).unwrap();
    let d = json!(draws.evaluate_with(&json!({}), settings).unwrap());
    let mode = json!({"executionMode": "loop", "inputField": "items"});
    let one = json!([{"v": d[0]}, {"v": d[1]}, {"v": d[2]}]);
    let two = json!([{"v": d[0], "w": d[1]}, {"v": d[2], "w": d[3]}, {"v": d[4], "w": d[5]}]);
    let stored = format!("t = {draw}; t");
    let mut late = Case::table(&["v"], &[("1", &["5"]), ("", &[draw])], mode.clone());
    late["content"]["inputs"][0]["field"] = json!(format!("x == 1 ? 1 : {draw}"));
    let cases = [
        (
            Case::expression("e", &[("v", draw)], mode.clone()),
            one.clone(),
        ),
        (Case::expression("e", &[("v", &stored)], mode.clone()), one),
        (
            Case::expression("e", &[("v", draw), ("w", &stored)], mode.clone()),
            two.clone(),
        ),
        (
            Case::table(&["v", "w"], &[("", &[draw, draw])], mode.clone()),
            two,
        ),
        (
            Case::table(&["v"], &[("1", &["5"]), ("", &[draw])], mode.clone()),
            json!([{"v": d[0]}, {"v": 5}, {"v": d[1]}]),
        ),
        (late, json!([{"v": d[1]}, {"v": 5}, {"v": d[3]}])),
    ];
    let row = json!({"items": [{"x": 0}, {"x": 1}, {"x": 2}]});
    for (node, expected) in cases {
        let document = Case::line(vec![node]);
        let program = Case::program(document.clone()).await;
        let rows = [row.clone(), row.clone(), row.clone()];
        let answers = Case::answers(&program, &rows, seeded()).await;
        let first = answers[0].as_ref().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(first).unwrap(),
            expected,
            "{document}"
        );
        let single = Case::answers(&program, &rows[..1], seeded()).await;
        assert_eq!(single[0], answers[0], "{document}")
    }
}

#[tokio::test]
async fn random_tables_answer_as_v1() {
    for seed in 1..1500 {
        let mut random = Random::new(seed);
        let document = random.graph();
        let rows: Vec<_> = (0..12)
            .map(|_| {
                let mut row = random.record();
                let items = (0..random.below(4)).map(|_| random.record()).collect();
                row["items"] = items;
                row
            })
            .collect();
        Case::agrees(document, &rows, true).await
    }
}

#[tokio::test]
async fn random_policy_tables_answer_as_v1() {
    for seed in 1..1500 {
        let mut random = Random::new(seed);
        let document = random.policy();
        let rows: Vec<_> = (0..12).map(|_| json!({"order": random.record()})).collect();
        Case::agrees(document, &rows, false).await
    }
}

#[tokio::test]
async fn wide_tables_answer_as_v1() {
    for seed in 1..240 {
        let mut random = Random::new(seed);
        let most = [5, 70, 400, 1500, 5000][seed as usize % 5];
        let size = 1 + random.below(most);
        let rows: Vec<_> = (0..24).map(|_| random.suited(size)).collect();
        if seed % 2 == 0 {
            let table = Case::node("t", "decisionTableNode", random.wide("", size));
            Case::agrees(Case::line(vec![table]), &rows, true).await
        } else {
            let table = random.wide("order.", size);
            let table = json!({"id": "t", "type": "decisionTable", "props": {"data": table}});
            let rows: Vec<_> = rows.iter().map(|row| json!({"order": row})).collect();
            Case::agrees(Case::policy(table), &rows, false).await
        }
    }
}

#[tokio::test]
async fn a_failing_field_is_not_hidden_by_the_rest_of_its_cell() {
    let rows = [(0, "b"), (0, "K1"), (1, "K1"), (1, "b")];
    let rows = rows.map(|(x, y)| json!({"order": {"x": x, "y": y}}));
    for size in [1, 100, 3000] {
        let rule = |k: usize| {
            let test = format!("$ > 5 and order.y == \"K{k}\"");
            json!({"_id": k.to_string(), "in": test, "out": k.to_string()})
        };
        let table = json!({"hitPolicy": "first", "rules": (1..=size).map(rule).collect::<Vec<_>>(),
            "inputs": [{"id": "in", "name": "in", "field": "10 / order.x"}],
            "outputs": [{"id": "out", "name": "out", "field": "out"}]});
        let table = json!({"id": "t", "type": "decisionTable", "props": {"data": table}});
        let program = Case::program(Case::policy(table)).await;
        let answers = Case::answers(&program, &rows, Default::default()).await;
        let failed: Vec<_> = answers.iter().map(Result::is_err).collect();
        assert_eq!(failed, [true, true, false, false], "{size}")
    }
}
