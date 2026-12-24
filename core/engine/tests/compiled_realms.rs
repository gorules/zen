//! The realm of function nodes belongs to one run.
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use zen_engine::{
    compiled::{Diagnostics, Program, Session},
    loader::MemoryLoader,
    model::DecisionContent,
    DecisionEngine,
};

const COUNT: &str =
    "export const handler = async (input) => ({ ...input, n: (input.n ?? 0) + 1 });";
const COUNT_OLD: &str = "const handler = (input) => ({ ...input, n: (input.n || 0) + 1 })";

/// Ways to leave something behind, and to look for it.
const STATE: [(&str, &str); 14] = [
    ("Object.prototype.left = 1", "({}).left"),
    ("Object.getPrototypeOf([]).left = 1", "[].left"),
    (
        "const f = 'constructor'; (() => {})[f].left = 1",
        "(() => {}).constructor.left",
    ),
    (
        "(async () => {}).__proto__.left = 1",
        "(async () => {}).left",
    ),
    (
        "Object.getPrototypeOf([].values()).left = 1",
        "[].values().left",
    ),
    ("Math.left = 1", "Math.left"),
    (
        "Object.defineProperty(JSON, 'left', { value: 1 })",
        "JSON.left",
    ),
    (
        "Array.prototype.map = () => 1",
        "typeof [1].map((x) => x) === 'number' ? 1 : undefined",
    ),
    ("globalThis.left = 1", "globalThis.left"),
    ("handler.left = 1", "handler.left"),
    ("kept.push(1)", "kept[0]"),
    (
        "dayjs.left = 1; dayjs.prototype.left = 1",
        "dayjs.left ?? dayjs().left",
    ),
    (
        "dayjs.extend((_, type) => { type.prototype.left = 1; })",
        "dayjs().left",
    ),
    (
        "Big.left = 1; Big.DP = 1; Big.prototype.left = 1",
        "Big.left ?? Big(1).left ?? (Big.DP === 1 ? 1 : undefined)",
    ),
];

async fn plan(nodes: &[Value], child: &[Value]) -> Program {
    let graph = |nodes: &[Value]| {
        let ends = ["input", "output"].map(
            |end| json!({"id": end, "name": end, "type": format!("{end}Node"), "content": {}}),
        );
        let [input, output] = ends;
        let nodes: Vec<_> = [&[input], nodes, &[output]].concat();
        let edges = nodes.windows(2).map(|pair| {
            let (from, to) = (&pair[0]["id"], &pair[1]["id"]);
            json!({"id": from, "sourceId": from, "targetId": to})
        });
        let edges: Vec<_> = edges.collect();
        serde_json::from_value::<DecisionContent>(json!({"contentType": "application/vnd.gorules.decision", "nodes": nodes, "edges": edges})).unwrap()
    };
    let loader = Arc::new(MemoryLoader::default());
    loader.add("main", graph(nodes));
    loader.add("child", graph(child));
    let engine = DecisionEngine::default().with_loader(loader);
    engine.prepare("main", &[]).await.unwrap()
}

fn new(id: &str, source: &str) -> Value {
    json!({"id": id, "name": id, "type": "functionNode", "content": {"source": source}})
}
fn old(id: &str, source: &str) -> Value {
    json!({"id": id, "name": id, "type": "functionNode", "content": source})
}

async fn run(
    session: &mut Session<'_>,
    rows: Vec<Value>,
) -> (Vec<Result<Value, String>>, Diagnostics) {
    let rows: &'static [Value] = rows.leak();
    session.enable_diagnostics(true);
    session.run(rows, Default::default()).await;
    let results = (0..rows.len()).map(|row| match session.result(row) {
        Ok(value) => Ok(json!(value)),
        Err(e) => Err(e.to_string()),
    });
    (results.collect(), session.diagnostics().unwrap().clone())
}

#[tokio::test]
async fn a_run_never_finds_what_another_left() {
    for (leave, find) in STATE {
        let libraries = "import dayjs from 'dayjs'; import Big from 'big.js'; ";
        let body =
            |code: &str| format!("const kept = []; const handler = (input) => {{ {code} }};");
        let leaves = body(&format!(
            "try {{ {leave}; }} catch {{}} return {{ found: {find} ?? 'nothing' }};"
        ));
        let finds = body(&format!("return {{ found: {find} ?? 'nothing' }};"));
        let scripts = [&leaves, &finds].map(|source| {
            let exported = source.replace("const handler", "export const handler");
            [
                old("js", source),
                new("js", &format!("{libraries}{exported}")),
            ]
        });
        for (leaving, finding) in scripts[0].iter().zip(&scripts[1]) {
            let leaving = plan(std::slice::from_ref(leaving), &[]).await;
            let finding = plan(std::slice::from_ref(finding), &[]).await;
            for rows in [1, 3] {
                let rows = vec![json!({}); rows];
                let (mut left, mut found) = (leaving.session(), finding.session());
                for _ in 0..2 {
                    let (own, _) = run(&mut left, rows.clone()).await;
                    if own.len() == 1 {
                        assert_eq!(own[0], Ok(json!({"found": 1})), "{leave}")
                    }
                    let (results, _) = run(&mut found, rows.clone()).await;
                    for result in results {
                        assert_eq!(result, Ok(json!({"found": "nothing"})), "{leave}")
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn a_run_makes_one_realm_for_its_rows_nodes_and_decisions() {
    let child = [new("a", COUNT), old("b", COUNT_OLD)];
    let call = |id: &str, content: Value| json!({"id": id, "name": id, "type": "decisionNode", "content": content});
    let each = json!({"key": "child", "inputField": "items", "outputPath": "items", "executionMode": "loop", "passThrough": true});
    let nodes = [
        new("one", COUNT),
        old("two", COUNT_OLD),
        call("call", json!({"key": "child"})),
        call("loop", each),
        new("three", COUNT),
    ];
    let plan = plan(&nodes, &child).await;
    let row = |k: usize| json!({"k": k, "items": vec![json!({}); k]});
    let mut session = plan.session();
    for rows in [2, 20, 3] {
        let rows: Vec<_> = (0..rows).map(row).collect();
        let (results, realms) = run(&mut session, rows).await;
        for (k, result) in results.into_iter().enumerate() {
            let items = vec![json!({"n": 2}); k];
            assert_eq!(result, Ok(json!({"k": k, "n": 5, "items": items})))
        }
        assert_eq!((realms.shared, realms.runtimes), (1, 0));
    }
    let (_, realms) = run(&mut session, vec![row(1)]).await;
    assert_eq!(realms.shared, 0);
    let (results, realms) = run(&mut session, vec![row(100)]).await;
    assert_eq!(realms.shared, 1);
    assert_eq!(results[0].as_ref().unwrap()["items"][99], json!({"n": 2}));
}

#[tokio::test]
async fn a_run_which_fails_or_is_dropped_leaves_nothing() {
    let source = "const kept = []; export const handler = async (input) => {
        Object.prototype.left ??= 0;
        kept.push(1);
        if (input.wait) await console.sleep(60000);
        if (input.fail) throw new Error('fail');
        if (input.fill) { const all = []; while (true) all.push(new Array(1000).fill(1)); }
        return { kept: kept.length };
    };";
    let source =
        [source, &source.replace("Object.prototype.left ??= 0;", "")].map(|s| new("js", s));
    for script in source {
        let plan = plan(&[script, new("next", COUNT)], &[]).await;
        for count in [1, 3] {
            let mut session = plan.session();
            for stop in ["wait", "fail", "fill", "wait"] {
                let mut rows = vec![json!({}); count];
                rows[count - 1] = json!({stop: true});
                let patience = Duration::from_millis(if stop == "wait" { 30 } else { 60_000 });
                let ended = tokio::time::timeout(patience, run(&mut session, rows)).await;
                match ended {
                    Ok((results, _)) => assert!(results[count - 1].is_err()),
                    Err(_) => assert_eq!(stop, "wait"),
                }
                let (results, _) = run(&mut session, vec![json!({}); count]).await;
                assert_eq!(
                    results,
                    vec![Ok(json!({"kept": 1, "n": 1})); count],
                    "{stop}"
                );
            }
        }
    }
}
