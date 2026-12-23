use serde_json::{json, Value};
use std::sync::Arc;
use zen_engine::{
    compiled::{Column, Columns, Version},
    loader::{ClosureLoader, DecisionLoader, DynamicLoader, MemoryLoader},
    model::GraphContent,
    DecisionEngine, EvaluationOptions,
};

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
    for trace in [false, true] {
        let options = || EvaluationOptions {
            trace,
            ..Default::default()
        };
        run.run(rows, options()).await;
        for (i, (row, expected)) in rows.iter().zip(expected).enumerate() {
            for decision in [&v1, &v2] {
                let response = decision.evaluate_with_opts(row.into(), options()).await;
                assert_eq!(&json!(response.unwrap().result), expected)
            }
            assert_eq!(&json!(run.result(i).unwrap()), expected)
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

    let loose = [json!({"r": {"x": null}}), json!({"r": {"x": 1}})];
    assert!(Column::Json(&loose).loose_nulls());
    assert!(!Column::Json(&loose[1..]).loose_nulls());
    let mixed = Columns::new(2).with("p", Column::Json(&loose));
    assert!(Column::Struct(&mixed).loose_nulls());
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
        assert_eq!(run.diagnostics().unwrap().records, 1);
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(&json!(run.result(i).unwrap()), row)
        }
    }
}
