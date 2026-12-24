use serde_json::{json, Value};
use std::sync::Arc;
use zen_engine::{
    compiled::{Column, Columns, Version, View},
    loader::{ClosureLoader, DecisionLoader, DynamicLoader, MemoryLoader},
    model::GraphContent,
    DecisionEngine, EvaluationOptions,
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
    differ(docs, rows, expected, expected).await
}
/// V1 answers one thing, and all ways to run V2 the other.
async fn differ(docs: &[Doc<'_>], rows: &[Value], old: &[Value], new: &[Value]) {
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
        agree_with(loader, rows, old, new).await
    }
}
async fn agree_with(loader: DynamicLoader, rows: &[Value], old: &[Value], new: &[Value]) {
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
            for (decision, expected) in [(&v1, old), (&v2, new)] {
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
            for (i, expected) in new.iter().enumerate() {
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
        let (old, new) = (json!({"r":{"a":{}}}), json!({"r":{"a":{"c":null}}}));
        differ(&[main, child], &[json!({})], &[old], &[new]).await;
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
async fn a_record_over_an_equal_one_changes_nothing() {
    let rows = [
        json!({"r":{"a":null,"b":{"c":null}},"list":[{"k":{"n":null}},{"k":{"n":1}}]}),
        json!({"r":{"a":1,"b":{"c":null}},"list":[{"k":{"n":2}}]}),
        json!({"r":{"a":null,"b":{"c":3}},"list":[]}),
    ];
    let same = "{a: r.a, b: {c: r.b.c}}";
    let bare = |id, value| sets(id, json!({}), &[("r", value)]);
    let keep = |id, value| sets(id, pass(), &[("r", value)]);
    let joined = "i>n0 i>n1 n0>o n1>o";
    let kept = |i: usize| json!({"r":rows[i]["r"]});
    let expect = |old: [Value; 3], new: [Value; 3]| {
        let whole = |r| json!({"r":r});
        (old.map(whole), new.map(whole))
    };
    let stripped = [json!({"b":{}}), json!({"a":1,"b":{}}), json!({"b":{"c":3}})];
    let (old, _) = expect(stripped, Default::default());
    let new = [kept(0), kept(1), kept(2)];
    let given: Vec<_> = (0..3).map(kept).collect();

    let nodes = vec![bare("n0", same), bare("n1", same)];
    differ(&[("main", joined, nodes)], &given, &old, &new).await;
    let nodes = vec![keep("n0", same), keep("n1", same)];
    differ(&[("main", joined, nodes)], &given, &old, &new).await;
    let nodes = vec![keep("n0", same)];
    differ(&[("main", "i>n0", nodes)], &given, &old, &new).await;

    let child = ("child", "i>n0", vec![keep("n0", same)]);
    let nodes = vec![call("n0", "child", pass()), call("n1", "child", pass())];
    let main = ("main", "i>n0 n0>n1", nodes);
    agree(&[main, child], &given, &given).await;

    let other = "{a: r.a, b: {c: r.b.c}, d: 1}";
    let nodes = vec![bare("n0", same), bare("n1", other)];
    let (old, new) = expect(
        [
            json!({"b":{},"d":1}),
            json!({"a":1,"b":{},"d":1}),
            json!({"b":{"c":3},"d":1}),
        ],
        [
            json!({"b":{"c":null},"d":1}),
            json!({"a":1,"b":{"c":null},"d":1}),
            json!({"b":{"c":3},"d":1}),
        ],
    );
    differ(&[("main", joined, nodes)], &given, &old, &new).await;

    let each =
        json!({"inputField":"list","executionMode":"loop","passThrough":true,"outputPath":"list"});
    let lists: Vec<_> = rows.iter().map(|r| json!({"list":r["list"]})).collect();
    let nodes = vec![sets("n0", each, &[("k", "{n: k.n}")])];
    let mut old = lists.clone();
    old[0]["list"][0] = json!({"k":{}});
    differ(&[("main", "i>n0", nodes)], &lists, &old, &lists).await;
}

#[tokio::test]
async fn whole_results_which_are_equal_keep_their_nulls() {
    let rows = [json!({"a":null}), json!({"a":1}), json!({})];
    let nodes = |last: &str| {
        let own = |id, value| sets(id, json!({}), &[("x", value), ("y", "2")]);
        let seen = sets("n2", json!({}), &[("seen", "$root")]);
        vec![own("n0", "a"), own("n1", last), seen]
    };
    let joined = "i>n0 i>n1 n0>n2 n1>n2 n2>o";
    let seen = |v: Value| json!({"seen":v});
    let bare = || seen(json!({"y":2}));
    let null = || seen(json!({"x":null,"y":2}));
    let of = |x: i64| seen(json!({"x":x,"y":2}));
    let (old, new) = ([bare(), of(1), bare()], [null(), of(1), null()]);
    differ(&[("main", joined, nodes("a"))], &rows, &old, &new).await;
    let nodes = nodes("a == null ? null : 5");
    differ(&[("main", joined, nodes)], &rows, &old, &new).await;
}

#[tokio::test]
async fn a_loop_keeps_a_record_whose_only_field_is_null() {
    let each = json!({"inputField":"items","executionMode":"loop","passThrough":true,"outputPath":"items"});
    let rows = [json!({"items":[{"p":null},{"p":1}]})];
    let expected = [json!({"items":[{"p":null,"r":{"s":null}},{"p":1,"r":{"s":1}}]})];
    let first = sets("n0", each.clone(), &[("r.s", "p")]);
    let nodes = vec![first, sets("n1", each, &[("r", "r ?? 5")])];
    agree(&[("main", "i>n0 n0>n1 n1>o", nodes)], &rows, &expected).await;
}
