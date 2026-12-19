use super::{rows, Document, TraceBatch, TraceDocument};
use crate::compiled::composition::{chain, expression};
use crate::compiled::graph::columnar::Traced;
use crate::compiled::runtime::inspect::{self, ColumnEvent};
use crate::loader::MemoryLoader;
use crate::model::{DecisionContent, GraphContent};
use crate::{Decision, EvaluationOptions};
use serde_json::{json, Value};
use std::sync::Arc;
use zen_expression::lane::{Column, Columns, Values};
use zen_expression::Variable;

fn traced() -> EvaluationOptions {
    EvaluationOptions {
        trace: true,
        ..Default::default()
    }
}

// Both formats must consume the same frozen execution (including timing,
// reuse and draws). The script reader deliberately retains every record.
fn explicit(batch: &TraceBatch<'_>, row: usize) -> String {
    let level = batch.recorded(row);
    assert!(level.inherited.is_none());
    let mut writer = rows::RowWriter::new(&level.template);
    let mut out = String::new();
    writer.begin(batch.header(), batch.context.row_seed(row), &mut out);
    assert!(writer.records(
        &level,
        &batch.requests.materialize_row(row),
        batch.failures[row].as_deref().map(Some),
        batch.mixed(),
        &mut out,
    ));
    writer.finish(&mut out);
    out
}

fn count(events: &[ColumnEvent], name: &str) -> usize {
    events
        .iter()
        .map(|e| match e {
            ColumnEvent::Trace(key, n) | ColumnEvent::Domain(key, n) if *key == name => *n,
            _ => 0,
        })
        .sum()
}

fn switch_chain(len: usize) -> Arc<GraphContent> {
    let mut nodes = vec![json!({"id":"input","name":"input","type":"inputNode"})];
    let mut edges = Vec::new();
    let mut parent = String::from("input");
    let mut link = |src: &str, dst: &str, arm: Option<&str>| {
        let id = edges.len().to_string();
        edges.push(json!({"id":id, "sourceId":src,"targetId":dst,"sourceHandle":arm}));
    };
    for i in 0..len {
        let split = format!("split{i}");
        let join = format!("join{i}");
        nodes.push(
            json!({"id":split,"name":split,"type":"switchNode","content":{
            "hitPolicy":"first","statements":[
                {"id":"yes","condition":"active == true"},
                {"id":"other","condition":""}
            ]}}),
        );
        link(&parent, &split, None);
        let patch = |id: &str, source: &str| {
            let mut node = expression(id, source);
            node["content"]["passThrough"] = json!(true);
            node
        };
        for (arm, source) in [("yes", "x + 1"), ("other", "x + 2")] {
            let id = format!("{arm}{i}");
            nodes.push(patch(&id, source));
            link(&split, &id, Some(arm));
            link(&id, &join, None);
        }
        nodes.push(patch(&join, "x + 1"));
        parent = join;
    }
    nodes.push(json!({"id":"output","name":"output","type":"outputNode"}));
    link(&parent, "output", None);
    Arc::new(serde_json::from_value(json!({"nodes":nodes,"edges":edges})).unwrap())
}

#[tokio::test]
async fn selected_ranked_versions_do_not_reopen_all_earlier_joins() {
    let width = 24;
    let decision = Decision::from(switch_chain(width)).compiled_engine();
    let x = Column::new(Values::I64(&[3, 5]));
    let active = Column::new(Values::Bool {
        bits: &[1],
        offset: 0,
    });
    for input in [
        Columns::new(2).column("x", x).column("active", active),
        Columns::new(2)
            .column("active", active)
            .column("cold", x)
            .column("x", x),
    ] {
        let out = decision.evaluate_columns(&input, traced()).await;
        let Some(Traced::Columns(batch)) = &out.traces else {
            panic!("column trace")
        };
        for row in 0..input.rows {
            assert_eq!(out.row(row).to_value()["x"], [51, 77][row]);
            inspect::record_columns();
            let doc = batch.document(row).unwrap();
            let events = inspect::columns();
            assert_eq!(
                count(&events, "trace inherited transitions"),
                width * 3 + 1,
                "{events:?}"
            );
            assert!(
                count(&events, "trace ranked ancestors") <= width * 3,
                "{events:?}"
            );
            assert_eq!(count(&events, "trace deferred documents"), 1);
            assert_eq!(count(&events, "trace encoded edits"), 0);
            let expected = explicit(batch, row);
            assert_eq!(batch.json(row).unwrap(), expected);
            inspect::record_columns();
            assert_eq!(doc.json(), expected);
            assert_eq!(doc.clone().json(), expected);
            let read = inspect::columns();
            assert_eq!(count(&read, "trace deferred encodings"), 1);
            assert_eq!(count(&read, "trace encoded edits"), width * 3 + 1);
            assert_eq!(count(&read, "trace materialized row"), 0);
        }
        let plain = decision.evaluate_columns(&input, Default::default()).await;
        assert!(plain.traces().is_none());
        assert_eq!(plain.row(0).to_value(), out.row(0).to_value());
    }
}

#[tokio::test]
async fn a_scalar_chain_shares_one_base_through_the_final_replacement() {
    let mut nodes = Vec::new();
    for (name, text) in [("a", "x+2"), ("b", "a+2"), ("c", "b+2"), ("d", "c+2")] {
        let mut node = expression(name, text);
        node["content"]["passThrough"] = json!(true);
        node["content"]["expressions"][0]["key"] = json!(name);
        nodes.push(node);
    }
    nodes.push(expression("replace", "d"));
    let decision = Decision::from(chain(nodes)).compiled_engine();
    let cold: Vec<_> = (0..64).map(|n| format!("cold{n}")).collect();
    for width in [0, cold.len()] {
        let mut input = Columns::new(2).column("x", Column::new(Values::I64(&[2, 7])));
        for key in &cold[..width] {
            input = input.column(key, Column::new(Values::I64(&[4, 9])));
        }
        inspect::record_columns();
        let out = decision.evaluate_columns(&input, traced()).await;
        let capture = inspect::columns();
        assert_eq!(
            count(&capture, "trace base fields"),
            width + 1,
            "{capture:?}"
        );
        assert_eq!(count(&capture, "trace event"), 14);
        assert_eq!(count(&capture, "trace materialized row"), 0);
        let Some(Traced::Columns(batch)) = &out.traces else {
            panic!("column trace")
        };
        for row in 0..input.rows {
            let value = [10, 15][row];
            assert_eq!(out.row(row).to_value(), json!({"x":value}));
            inspect::record_columns();
            let document = batch.document(row).unwrap();
            let events = inspect::columns();
            assert_eq!(count(&events, "trace materialized row"), 1, "{events:?}");
            assert_eq!(count(&events, "trace inherited transitions"), 6);
            assert_eq!(count(&events, "trace deferred documents"), 1);
            assert_eq!(count(&events, "trace encoded edits"), 0);
            let expected = explicit(batch, row);
            inspect::record_columns();
            assert_eq!(document.json(), expected);
            assert_eq!(document.clone().json(), expected);
            let read = inspect::columns();
            assert_eq!(count(&read, "trace encoded edits"), 6);
            assert_eq!(count(&read, "trace materialized row"), 0);
        }
        inspect::record_columns();
        let plain = decision.evaluate_columns(&input, Default::default()).await;
        let log = inspect::columns();
        assert!(!log.iter().any(|e| matches!(e, ColumnEvent::Trace(..))));
        assert!(plain.traces().is_none());
        assert_eq!(plain.row(0).to_value(), out.row(0).to_value());
    }
}

#[cfg(not(target_family = "wasm"))]
#[tokio::test]
async fn a_detached_mapped_document_outlives_the_request_and_encodes_once() {
    fn require_send_sync<T: Send + Sync>() {}
    require_send_sync::<TraceDocument>();
    let (document, expected) = {
        let loader = Arc::new(MemoryLoader::default());
        loader.add(
            "child",
            DecisionContent::Graph(chain(vec![expression("double", "x * 2")])),
        );
        let map = json!({"id":"map","name":"map","type":"decisionNode","content":{
            "key":"child","executionMode":"loop","inputField":"items","outputPath":"out"
        }});
        let decision = Decision::from(chain(vec![map]))
            .with_loader(loader)
            .compiled_engine();
        let cells: Vec<i64> = (1..=40).collect();
        let fields = [("x", Column::new(Values::I64(&cells)))];
        let items = Column::new(Values::Struct {
            fields: &fields,
            len: cells.len(),
        });
        let lists = Column::new(Values::List {
            offsets: &[0, 40, 40],
            child: (&items).into(),
        });
        let input = Columns::new(2).column("items", lists);
        let result = decision.evaluate_columns(&input, traced()).await;
        let Some(Traced::Columns(batch)) = &result.traces else {
            panic!("column trace")
        };
        let expected = explicit(batch, 0);
        assert_eq!(batch.json(0).unwrap(), expected);
        assert_eq!(batch.json(1).unwrap(), explicit(batch, 1));
        inspect::record_columns();
        let document = batch.document(0).unwrap();
        let events = inspect::columns();
        assert_eq!(count(&events, "trace deferred children"), 40, "{events:?}");
        assert!(matches!(document.inner.as_ref(), Document::Deferred { .. }));
        (document, expected)
    };
    let a = document.clone();
    let b = document.clone();
    let one = std::thread::spawn(move || a.raw().unwrap().get().to_owned());
    let two = std::thread::spawn(move || serde_json::to_string(&b).unwrap());
    assert_eq!(one.join().unwrap(), expected);
    assert_eq!(two.join().unwrap(), expected);
    let value: Value = serde_json::from_str(&expected).unwrap();
    assert_eq!(document.to_value(), value);
    let rendered = TraceDocument::new(expected);
    assert_eq!(
        document.to_variable().to_value(),
        rendered.to_variable().to_value()
    );
    assert_eq!(serde_json::to_value(&document).unwrap(), value);
    assert_eq!(format!("{document:?}"), format!("{rendered:?}"));
}

#[tokio::test]
async fn deletes_and_nested_writes_require_explicit_committed_values() {
    let values = [Variable::from(json!({"old":true})), Variable::Null];
    let columns = Columns::new(2)
        .column("x", Column::new(Values::Any(&values)))
        .column(
            "spare",
            Column::with_validity(Values::I64(&[7, 8]), &[1], 0),
        );
    for (key, text) in [("x", "null"), ("result.v", "1")] {
        let mut node = expression("patch", text);
        node["content"]["expressions"][0]["key"] = json!(key);
        node["content"]["passThrough"] = json!(true);
        let decision = Decision::from(chain(vec![node])).compiled_engine();
        let result = decision.evaluate_columns(&columns, traced()).await;
        let Some(Traced::Columns(batch)) = &result.traces else {
            panic!("column trace")
        };
        for row in 0..columns.rows {
            inspect::record_columns();
            let document = batch.document(row).unwrap();
            let events = inspect::columns();
            assert_eq!(count(&events, "trace inherited transitions"), 0);
            assert_eq!(count(&events, "trace immediate documents"), 1);
            assert_eq!(document.json(), explicit(batch, row));
            let value = document.to_value();
            assert_eq!(
                value["nodes"][1]["results"][key],
                if key == "x" { json!(null) } else { json!(1) }
            );
        }
    }
}

#[tokio::test]
async fn single_and_batch_edits_are_detached_before_a_caller_mutates_inputs() {
    use crate::decision_graph::graph::EvaluationTrace;
    let decision = Decision::from(chain(vec![expression("echo", "x")])).compiled_engine();
    let inputs = [
        Variable::from(json!({"x":"original", "$nodes":true})),
        Variable::from(json!({"x":"second"})),
    ];
    inspect::record_columns();
    let first = decision
        .evaluate_with_opts(inputs[0].clone(), traced())
        .await
        .unwrap();
    let batch = decision.evaluate_batch(&inputs, traced()).await;
    let capture = inspect::columns();
    assert_eq!(count(&capture, "trace event"), 9);
    assert_eq!(count(&capture, "trace materialized row"), 3, "{capture:?}");
    assert_eq!(count(&capture, "trace encoded edits"), 0);
    inputs[0].dot_insert("x", json!("modified").into());
    let mut replies = std::iter::once(first).chain(batch.into_iter().map(Result::unwrap));
    for expected in ["original", "original", "second"] {
        let reply = replies.next().unwrap();
        let Some(EvaluationTrace::V1(document)) = reply.trace else {
            panic!("document")
        };
        assert_eq!(document.to_value()["nodes"][1]["results"]["x"], expected);
        assert!(!document.json().contains("modified"));
    }
}
