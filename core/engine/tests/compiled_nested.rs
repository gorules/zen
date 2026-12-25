use serde_json::{json, Value};
use std::sync::Arc;
use zen_engine::{
    compiled::{Column, Columns, Version, View},
    loader::{ClosureLoader, DecisionLoader, DynamicLoader, MemoryLoader},
    model::GraphContent,
    DecisionEngine, EvaluationOptions, Variable,
};

#[path = "support/pack.rs"]
mod pack;
use pack::pack;

type Doc<'a> = (&'a str, &'a str, Vec<Value>);

fn graph(edges: &str, nodes: &[Value]) -> GraphContent {
    let ends = [("i", "inputNode"), ("o", "outputNode")];
    let ends = ends.map(|(id, kind)| json!({"id":id,"name":id,"type":kind}));
    let nodes = [&ends, nodes].concat();
    let edge = |(i, edge): (usize, &str)| {
        let (source, target) = edge.split_once('>').unwrap();
        let mut source = source.split(':');
        json!({
            "id":i.to_string(),"targetId":target,
            "sourceId":source.next(),"sourceHandle":source.next()
        })
    };
    let edges: Vec<_> = edges.split_whitespace().enumerate().map(edge).collect();
    serde_json::from_value(json!({"nodes":nodes,"edges":edges})).unwrap()
}
fn node(id: &str, kind: &str, attrs: Value, content: Value) -> Value {
    let mut content = content;
    let fields = content.as_object_mut().unwrap();
    fields.extend(attrs.as_object().unwrap().clone());
    json!({"id":id,"name":id,"type":kind,"content":content})
}
fn sets(id: &str, attrs: Value, fields: &[(&str, &str)]) -> Value {
    let field = |(key, value): &(&str, &str)| json!({"id":key,"key":key,"value":value});
    let fields: Vec<_> = fields.iter().map(field).collect();
    node(id, "expressionNode", attrs, json!({"expressions":fields}))
}
fn call(id: &str, key: &str, attrs: Value) -> Value {
    node(id, "decisionNode", attrs, json!({"key":key}))
}
fn switch(id: &str, mode: &str, arms: &[(&str, &str)]) -> Value {
    let arm = |(id, condition): &(&str, &str)| json!({"id":id,"condition":condition});
    let arms: Vec<_> = arms.iter().map(arm).collect();
    let content = json!({"hitPolicy":mode,"statements":arms});
    node(id, "switchNode", json!({}), content)
}
fn table(id: &str, mode: &str, target: &str, test: &str, value: &str) -> Value {
    let content = json!({
        "hitPolicy":mode,
        "inputs":[{"id":"in","name":"in","field":"a"}],
        "outputs":[{"id":"out","name":"out","field":target}],
        "rules":[{"_id":"1","in":test,"out":value}]
    });
    node(id, "decisionTableNode", json!({}), content)
}
fn pass() -> Value {
    json!({"passThrough":true})
}
async fn agree(docs: &[Doc<'_>], rows: &[Value], expected: &[Value]) {
    let loader = Arc::new(MemoryLoader::default());
    for (key, edges, nodes) in docs {
        loader.add(*key, graph(edges, nodes))
    }
    let inner = loader.clone();
    let unlinked = ClosureLoader::new(move |key: String| {
        let inner = inner.clone();
        async move { inner.load(&key).await }
    });
    let loaders: [DynamicLoader; 2] = [loader, Arc::new(unlinked)];
    for loader in loaders {
        agree_with(loader, rows, expected).await
    }
}
async fn agree_with(loader: DynamicLoader, rows: &[Value], expected: &[Value]) {
    let engine = DecisionEngine::default().with_loader(loader);
    let v1 = engine.get_decision("main").await.unwrap().unwrap();
    let plan = v1.prepare().await.unwrap();
    let v2 = v1.clone().with_version(Version::V2);
    let mut run = plan.session();
    let Column::Struct(columns) = pack(rows.iter().map(Some).collect()) else {
        panic!("records")
    };
    for trace in [false, true] {
        let options = || EvaluationOptions {
            trace,
            ..Default::default()
        };
        for (i, row) in rows.iter().enumerate() {
            for decision in [&v1, &v2] {
                let response = decision.evaluate_with_opts(row.into(), options()).await;
                let v2 = std::ptr::eq(decision, &v2);
                assert_eq!(
                    json!(response.unwrap().result),
                    expected[i],
                    "V2 {v2} {row}"
                )
            }
        }
        for view in [View::from(rows), View::from(columns)] {
            run.run(view, options()).await;
            for (i, expected) in expected.iter().enumerate() {
                assert_eq!(&json!(run.result(i).unwrap()), expected)
            }
        }
    }
}

#[tokio::test]
async fn switches_prune_unselected_branches_both_ways() {
    let one = |id| sets(id, json!({}), &[("z", "1")]);
    let edges = "i>n1 n0>o n1:y>o";
    let nodes = vec![one("n0"), switch("n1", "first", &[("x", "")])];
    agree(&[("main", edges, nodes)], &[json!({})], &[json!({})]).await;
    let edges = "i>n0 i>n1 n0:z>n1 n0:y>o";
    let faulty = sets("n1", json!({}), &[("a", "a > 3 ? 1 : 2")]);
    let nodes = vec![switch("n0", "collect", &[("y", "")]), faulty];
    agree(&[("main", edges, nodes)], &[json!({})], &[json!({})]).await;
}

#[tokio::test]
async fn every_reader_sees_one_version_of_a_value() {
    let empty = ("empty", "", vec![]);
    let nodes = vec![
        sets("n0", pass(), &[("p.q", "a")]),
        call("n1", "empty", json!({})),
    ];
    let child = ("child", "i>n0 n0>n1 i>o n0>o", nodes);
    let main = ("main", "i>n2", vec![call("n2", "child", json!({}))]);
    let rows = [json!({}), json!({"p":{}})];
    let expected = [json!({"p":{"q":null}}), json!({"p":{}})];
    agree(&[main, child, empty], &rows, &expected).await;
    let nodes = vec![
        sets("n0", json!({}), &[("r.a", "a")]),
        sets("n1", pass(), &[("r", "r")]),
    ];
    let expected = [json!({"r":{"a":null}})];
    agree(&[("main", "i>n0 n0>n1", nodes)], &[json!({})], &expected).await;
}

#[tokio::test]
async fn overlapping_writes_leave_other_fields_alone() {
    let nodes = vec![
        sets("n0", json!({}), &[("r.b", "a")]),
        sets("n1", pass(), &[("p", "{}"), ("p.q", "1")]),
    ];
    let expected = [json!({"p":{"q":1},"r":{"b":null}})];
    agree(
        &[("main", "i>n0 n0>n1 n0>o", nodes)],
        &[json!({})],
        &expected,
    )
    .await;
}

#[tokio::test]
async fn history_and_table_cells_are_copies() {
    let nodes = |last| {
        let first = json!({"outputPath":"r.a","passThrough":true});
        vec![sets("n0", first, &[("c", "b")]), last]
    };
    let mut cell = table("n1", "first", "r", "", "r");
    cell["content"]["passThrough"] = json!(true);
    for last in [sets("n1", pass(), &[("r", "$nodes.n0.r")]), cell] {
        let child = ("child", "i>n0 n0>n1", nodes(last));
        let main = ("main", "i>n0", vec![call("n0", "child", json!({}))]);
        agree(&[main, child], &[json!({})], &[json!({"r":{"a":{}}})]).await;
    }
}

#[tokio::test]
async fn calls_without_a_result_keep_the_callers_fields() {
    let empty = || ("empty", "", vec![]);
    let nodes = vec![
        sets("n0", json!({}), &[("r.b", "a")]),
        call("n1", "empty", pass()),
    ];
    let main = ("main", "i>n0", vec![call("n0", "child", pass())]);
    let child = ("child", "i>n0 n0>n1", nodes);
    let rows = [json!({"r":{"b":1}}), json!({})];
    let expected = [json!({"r":{}}), json!({"r":{"b":null}})];
    agree(&[main, child, empty()], &rows, &expected).await;
    let attrs = json!({"inputField":"r","passThrough":true});
    let main = ("main", "i>n0", vec![call("n0", "empty", attrs)]);
    agree(&[main, empty()], &[json!({})], &[json!({})]).await;
    let list = |field: &str, path: &str, pass: bool| {
        json!({
            "inputField":field,"outputPath":path,"passThrough":pass,"executionMode":"loop"
        })
    };
    let nodes = vec![
        sets("n0", list("[1, {}]", "p", false), &[("a", "1")]),
        call("n1", "empty", list("p", "r.a", true)),
    ];
    let items = json!([{"a":1},{"a":1}]);
    let expected = [json!({"p":items,"r":{"a":items}})];
    let main = ("main", "i>n0 n0>n1", nodes);
    agree(&[main, empty()], &[json!({})], &expected).await;
}

#[tokio::test]
async fn merged_results_are_not_stripped_again() {
    let nodes = vec![
        sets("n0", json!({}), &[("b", "a")]),
        table("n1", "collect", "c", "", "null"),
        call("n2", "empty", pass()),
    ];
    let main = ("main", "i>n0 n0>n1 n0>n2", nodes);
    let expected = [json!({"b":null})];
    agree(&[main, ("empty", "", vec![])], &[json!({})], &expected).await;
}

#[tokio::test]
async fn untouched_records_keep_their_nested_nulls() {
    let rows = [
        json!({"b":null,"p":{"c":{"b":1},"r":null}}),
        json!({"p":{"a":{"b":null}}}),
    ];
    let expected = [json!({"p":{"c":{"b":1},"r":null}}), rows[1].clone()];
    let main = ("main", "i>n n>o", vec![call("n", "inner", pass())]);
    let docs = [main, ("inner", "i>o", vec![])];
    agree(&docs, &rows, &expected).await;
}

#[tokio::test]
async fn one_nested_null_leaves_the_other_rows_alone() {
    let docs = [
        (
            "main",
            "i>n n>m m>o",
            vec![call("n", "inner", pass()), call("m", "inner", pass())],
        ),
        ("inner", "i>o", vec![]),
    ];
    let loader = Arc::new(MemoryLoader::default());
    for (key, edges, nodes) in &docs {
        loader.add(*key, graph(edges, nodes))
    }
    let engine = DecisionEngine::default().with_loader(loader);
    let plan = engine.prepare("main", &[]).await.unwrap();
    let valid = [true, true, false, true];
    let numbers = Column::I64(&[1, 2, 3, 4]);
    let deep = Columns::new(4).with("y", Column::Nullable(&numbers, &valid));
    let nested = Columns::new(4)
        .with("x", numbers)
        .with("deep", Column::Struct(&deep));
    let input = Columns::new(4).with("p", Column::Struct(&nested));
    let rows: Vec<_> = (0..4)
        .map(|i| json!({"p": {"x": i + 1, "deep": {"y": valid[i].then_some(i + 1)}}}))
        .collect();
    let mut run = plan.session();
    run.enable_diagnostics(true);
    for _ in 0..2 {
        run.run(&input, Default::default()).await;
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(&json!(run.result(i).unwrap()), row)
        }
        run.run(&rows, Default::default()).await;
        assert_eq!(run.diagnostics().unwrap().records, 0);
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(&json!(run.result(i).unwrap()), row)
        }
    }
}

#[tokio::test]
async fn a_called_decision_shares_records_with_its_caller() {
    let write = |name: &str| sets("w", pass(), &[("x", &format!("v = {name}; v.k = 9; 0"))]);
    let copy = || sets("c", pass(), &[("copy", "r")]);
    let row = json!({"r": {"k": 1}});
    let expected = json!({"r": {"k": 9}, "copy": {"k": 9}, "x": 0});
    let called = || call("d", "child", pass());
    for (edges, step, child) in [
        ("i>c c>d", copy(), write("copy")),
        ("i>d d>w", write("copy"), copy()),
    ] {
        let within = format!("i>{0} {0}>o", child["id"].as_str().unwrap());
        let edges = format!("{edges} {}>o", &edges[edges.len() - 1..]);
        let docs = [
            ("main", edges.as_str(), vec![step, called()]),
            ("child", within.as_str(), vec![child]),
        ];
        agree(&docs, &[row.clone()], &[expected.clone()]).await
    }
}

#[tokio::test]
async fn a_written_null_removes_the_field() {
    let rows = [
        json!({"r":{"a":null,"b":{"c":null}},"list":[{"k":{"n":null}},{"k":{"n":1}}]}),
        json!({"r":{"a":1,"b":{"c":null}},"list":[{"k":{"n":2}}]}),
        json!({"r":{"a":null,"b":{"c":3}},"list":[]}),
    ];
    let same = "{a: r.a, b: {c: r.b.c}}";
    let bare = |id, value| sets(id, json!({}), &[("r", value)]);
    let keep = |id, value| sets(id, pass(), &[("r", value)]);
    let joined = "i>n0 i>n1 n0>o n1>o";
    let given: Vec<_> = rows.iter().map(|row| json!({"r":row["r"]})).collect();
    let expected = [
        json!({"r":{"b":{}}}),
        json!({"r":{"a":1,"b":{}}}),
        json!({"r":{"b":{"c":3}}}),
    ];

    for (edges, nodes) in [
        (joined, vec![bare("n0", same), bare("n1", same)]),
        (joined, vec![keep("n0", same), keep("n1", same)]),
        ("i>n0", vec![keep("n0", same)]),
        (
            "i>n0",
            vec![sets("n0", pass(), &[("r.a", "r.a"), ("r.b.c", "r.b.c")])],
        ),
    ] {
        agree(&[("main", edges, nodes)], &given, &expected).await
    }
    let child = ("child", "i>n0", vec![keep("n0", same)]);
    let nodes = vec![call("n0", "child", pass()), call("n1", "child", pass())];
    agree(&[("main", "i>n0 n0>n1", nodes), child], &given, &given).await;

    let other = "{a: r.a, b: {c: r.b.c}, d: 1}";
    let nodes = vec![bare("n0", same), bare("n1", other)];
    let more = expected.clone().map(|mut v| {
        v["r"]["d"] = json!(1);
        v
    });
    agree(&[("main", joined, nodes)], &given, &more).await;

    let each =
        json!({"inputField":"list","executionMode":"loop","passThrough":true,"outputPath":"list"});
    let lists: Vec<_> = rows.iter().map(|r| json!({"list":r["list"]})).collect();
    let nodes = vec![sets("n0", each, &[("k", "{n: k.n}")])];
    let mut expected = lists.clone();
    expected[0]["list"][0] = json!({"k":{}});
    agree(&[("main", "i>n0", nodes)], &lists, &expected).await;
}

#[tokio::test]
async fn what_branches_leave_alone_keeps_its_nulls() {
    let rows = [
        json!({"o":{"p":null,"q":{"r":null}},"x":1}),
        json!({"o":{"p":2,"q":{"r":null}},"x":null}),
        json!({"o":null,"x":3}),
    ];
    let adds = |id, key| sets(id, pass(), &[(key, "1")]);
    let own = sets("n3", json!({}), &[("own", "1")]);
    let with = |rows: &[Value], keys: &[&str]| -> Vec<Value> {
        let row = |row: &Value| {
            let fields = row
                .as_object()
                .unwrap()
                .iter()
                .filter(|(_, v)| !v.is_null());
            let fields = fields.map(|(k, v)| (k.clone(), v.clone()));
            let added = keys.iter().map(|k| (k.to_string(), json!(1)));
            fields.chain(added).collect()
        };
        rows.iter().map(row).collect()
    };
    let nodes = vec![adds("n0", "a"), adds("n1", "b")];
    let docs = [("main", "i>n0 i>n1 n0>o n1>o", nodes.clone())];
    agree(&docs, &rows, &with(&rows, &["a", "b"])).await;

    let edges = "i>n0 i>n1 i>n3 n0>o n1>o n3>o";
    let docs = [("main", edges, [nodes.clone(), vec![own]].concat())];
    agree(&docs, &rows, &with(&rows, &["a", "b", "own"])).await;

    let child = ("child", "i>n0 i>n1 n0>o n1>o", nodes);
    let calls = vec![call("n0", "child", pass()), adds("n1", "c")];
    let main = ("main", "i>n0 i>n1 n0>o n1>o", calls);
    agree(&[main, child], &rows, &with(&rows, &["a", "b", "c"])).await;

    let inner = vec![adds("n0", "o.s"), adds("n1", "b")];
    let mut expected = with(&rows, &["b"]);
    expected[0]["o"] = json!({"q":{"r":null},"s":1});
    expected[1]["o"] = json!({"p":2,"q":{"r":null},"s":1});
    expected[2]["o"] = json!({"s":1});
    let docs = [("main", "i>n0 i>n1 n0>o n1>o", inner)];
    agree(&docs, &rows, &expected).await;
}

#[tokio::test]
async fn an_origin_lies_behind_what_joins_it() {
    let rows = [
        json!({"p":null,"r":{"a":null,"s":{"b":null}}}),
        json!({"p":1,"r":{"a":2,"s":{"b":null}}}),
    ];
    let with = |keys: &[&str]| {
        rows.clone().map(|mut row| {
            let fields = row.as_object_mut().unwrap();
            fields.retain(|_, v| !v.is_null());
            fields.extend(keys.iter().map(|k| (k.to_string(), json!(1))));
            row
        })
    };
    let route = vec![switch("n0", "collect", &[("x", "true")])];
    agree(&[("main", "i>n0 n0:x>o i>o", route)], &rows, &with(&[])).await;

    let nodes = vec![
        sets("n0", json!({}), &[("own", "1")]),
        sets("n1", pass(), &[("a", "1")]),
        sets("n2", pass(), &[("b", "1")]),
    ];
    let edges = "i>n0 i>n1 n0>n1 i>n2 n0>n2 n1>o n2>o";
    let expected = with(&["a", "b", "own"]);
    agree(&[("main", edges, nodes)], &rows, &expected).await;

    let nodes = vec![sets("n0", json!({}), &[("r", "r"), ("a", "1")])];
    let docs = [("main", "i>n0 n0>o i>o", nodes)];
    agree(&docs, &rows, &with(&["a"])).await;
}

#[tokio::test]
async fn what_is_written_back_in_place_keeps_its_nulls() {
    let rows = [json!({"r":{"a":null,"s":{"b":null}},"list":[{"k":{"n":null}},{"k":{"n":1}}]})];
    let below = json!({"passThrough":true,"inputField":"r","outputPath":"r"});
    let each =
        json!({"inputField":"list","executionMode":"loop","passThrough":true,"outputPath":"list"});
    for (attrs, field) in [(pass(), "r"), (pass(), "r.s"), (below, "s"), (each, "k")] {
        let nodes = vec![sets("n0", attrs, &[(field, field)])];
        agree(&[("main", "i>n0", nodes)], &rows, &rows).await
    }
}

/// `2.50` and `2.5` are equal, and a merge keeps the older of two equal values.
#[tokio::test]
async fn equal_numbers_keep_the_form_they_had_first() {
    let below = json!({"passThrough":true,"outputPath":"o"});
    let own = |id, value| sets(id, json!({}), &[("n", value)]);
    let chain = "i>n0 n0>n1 n1>s s>o";
    let both = "i>n0 i>n1 n0>s n1>s s>o";
    let cases = [
        (
            chain,
            own("n0", "2.50"),
            sets("n1", pass(), &[("n", "2.5")]),
            "n",
        ),
        (
            chain,
            sets("n0", pass(), &[("o.n", "2.50")]),
            sets("n1", pass(), &[("o.n", "2.5")]),
            "o.n",
        ),
        (
            chain,
            sets("n0", pass(), &[("o.n", "2.50")]),
            sets("n1", below, &[("n", "2.5")]),
            "o.n",
        ),
        (
            chain,
            sets("n0", pass(), &[("o.l", "[2.50]")]),
            sets("n1", pass(), &[("o.l", "[2.5]")]),
            "o.l[0]",
        ),
        (both, own("n0", "2.5"), own("n1", "2.50"), "n"),
    ];
    let rows = [json!({})];
    for (edges, first, last, read) in cases {
        let nodes = vec![
            first,
            last,
            sets("s", json!({}), &[("s", &format!("string({read})"))]),
        ];
        agree(&[("main", edges, nodes)], &rows, &[json!({"s":"2.50"})]).await
    }
}

#[tokio::test]
async fn a_loop_keeps_the_equal_list_of_the_loop_before() {
    let each =
        json!({"inputField":"items","executionMode":"loop","passThrough":true,"outputPath":"res"});
    let set = |id, value| sets(id, each.clone(), &[("d", value)]);
    let read = || sets("s", json!({}), &[("s", "map(res, string(#.d))")]);
    let rows = [json!({"items":[{"v":1}]})];
    for (last, kept) in [("5", "5.00"), ("6", "6")] {
        let nodes = vec![set("n0", "5.00"), set("n1", last), read()];
        let expected = [json!({"s":[kept]})];
        agree(&[("main", "i>n0 n0>n1 n1>s s>o", nodes)], &rows, &expected).await
    }
}

#[tokio::test]
async fn a_field_which_was_removed_comes_back_last() {
    let wide = |i: usize| format!("f{i}");
    for more in [0, 20] {
        let mut row = json!({"a":1,"b":2});
        for i in 0..more {
            row[wide(i)] = json!(i)
        }
        let kept = json!({"b":2});
        let nodes = vec![
            sets("n0", pass(), &[("a", "null")]),
            sets("n1", pass(), &[("a", "b > 2 ? null : 1")]),
            sets(
                "n2",
                json!({}),
                &[("first", "keys($root)[0]"), ("held", "a")],
            ),
        ];
        let rows = [row, kept];
        let expected = [json!({"first":"b","held":1}), json!({"first":"b","held":1})];
        agree(
            &[("main", "i>n0 n0>n1 n1>n2 n2>o", nodes)],
            &rows,
            &expected,
        )
        .await
    }
}

#[tokio::test]
async fn whole_results_lose_the_nulls_both_sides_write() {
    let rows = [json!({"a":null}), json!({"a":1}), json!({})];
    let nodes = |last: &str| {
        let own = |id, value| sets(id, json!({}), &[("x", value), ("y", "2")]);
        let seen = sets("n2", json!({}), &[("seen", "$root")]);
        vec![own("n0", "a"), own("n1", last), seen]
    };
    let joined = "i>n0 i>n1 n0>n2 n1>n2 n2>o";
    let bare = || json!({"seen":{"y":2}});
    let expected = [bare(), json!({"seen":{"x":1,"y":2}}), bare()];
    agree(&[("main", joined, nodes("a"))], &rows, &expected).await;
    let nodes = nodes("a == null ? null : 5");
    agree(&[("main", joined, nodes)], &rows, &expected).await;
}

#[tokio::test]
async fn a_loop_keeps_a_record_whose_only_field_is_null() {
    let each = json!({"inputField":"items","executionMode":"loop","passThrough":true,"outputPath":"items"});
    let rows = [json!({"items":[{"p":null},{"p":1}]})];
    let expected = [json!({"items":[{"p":null,"r":{"s":null}},{"p":1,"r":{"s":1}}]})];
    let first = sets("n0", each.clone(), &[("r.s", "p")]);
    let nodes = vec![first, sets("n1", each, &[("r", "r")])];
    agree(&[("main", "i>n0 n0>n1 n1>o", nodes)], &rows, &expected).await;
}

#[tokio::test]
async fn deep_values_do_not_end_the_process() {
    const DEPTH: usize = 2000;
    let path = vec!["a"; DEPTH].join(".");
    let list = format!("{}x{}", "[".repeat(DEPTH), "]".repeat(DEPTH));
    let record = format!("{}x{}", "{a: ".repeat(DEPTH), "}".repeat(DEPTH));
    let rows = [json!({"x": 1}), json!({"x": 2})];
    for (key, value, depth) in [
        (path.as_str(), "x", DEPTH),
        ("r", list.as_str(), DEPTH + 1),
        ("r", record.as_str(), DEPTH + 1),
        ("script", "", 4 * DEPTH + 1),
    ] {
        let nodes = ["n", "m"].map(|id| match (key, id) {
            ("script", "n") => {
                let body = format!("for (let i = 1; i < {depth}; i++) x = [x]; return {{r: x}}");
                let source = format!("export const handler = ({{x}}) => {{ {body} }}");
                node(id, "functionNode", json!({}), json!({"source": source}))
            }
            ("script", _) => {
                let source = "export const handler = input => input";
                node(id, "functionNode", json!({}), json!({"source": source}))
            }
            _ => sets(id, pass(), &[(key, value)]),
        });
        let loader = Arc::new(MemoryLoader::default());
        loader.add("main", graph("i>n n>m m>o", &nodes));
        let engine = DecisionEngine::default().with_loader(loader);
        let program = engine.prepare("main", &[]).await.unwrap();
        for trace in [false, true] {
            let options = EvaluationOptions {
                trace,
                ..Default::default()
            };
            let mut session = program.session();
            session.run(&rows[..], options).await;
            for (i, row) in rows.iter().enumerate() {
                let (mut value, mut found) = (session.result(i).unwrap().clone(), 0);
                loop {
                    value = match &value {
                        Variable::Object(fields) => {
                            fields.borrow().values().last().unwrap().clone()
                        }
                        Variable::Array(items) => items.borrow()[0].clone(),
                        _ => break,
                    };
                    found += 1
                }
                assert_eq!((json!(value), found), (row["x"].clone(), depth));
                assert_eq!(session.trace(i).is_some(), trace)
            }
        }
    }
}
