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
    switches(len, false, false, "first")
}

fn switches(len: usize, disjoint: bool, reverse: bool, policy: &str) -> Arc<GraphContent> {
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
        let condition = if disjoint && i % 2 == 1 {
            "active == false"
        } else {
            "active == true"
        };
        nodes.push(
            json!({"id":split,"name":split,"type":"switchNode","content":{
            "hitPolicy":policy,"statements":[
                {"id":"yes","condition":condition},
                {"id":"other","condition":""}
            ]}}),
        );
        link(&parent, &split, None);
        let patch = |id: &str, source: &str| {
            let mut node = expression(id, source);
            node["content"]["passThrough"] = json!(true);
            node
        };
        let mut arms = [("yes", "x + 1", "p", "1"), ("other", "x + 2", "q", "2")];
        if reverse {
            arms.reverse();
        }
        for (arm, source, key, value) in arms {
            let id = format!("{arm}{i}");
            let mut node = patch(&id, if disjoint { value } else { source });
            if disjoint {
                node["content"]["expressions"][0]["key"] = json!(format!("{key}{i}"));
            }
            nodes.push(node);
            link(&split, &id, Some(arm));
            link(&id, &join, None);
        }
        let mut node = patch(&join, if disjoint { "(c ?? 0) + 1" } else { "x + 1" });
        if disjoint {
            node["content"]["expressions"][0]["key"] = json!("c");
        }
        nodes.push(node);
        parent = join;
    }
    nodes.push(json!({"id":"output","name":"output","type":"outputNode"}));
    link(&parent, "output", None);
    Arc::new(serde_json::from_value(json!({"nodes":nodes,"edges":edges})).unwrap())
}

#[tokio::test]
async fn disjoint_switches_inherit_the_selected_committed_scope_in_either_edge_order() {
    for reverse in [false, true] {
        for (width, rows) in [(120, 1), (120, 23), (8, 65)] {
            let graph = Decision::from(switches(width, true, reverse, "first")).compiled_engine();
            let old: Vec<_> = (0..rows)
                .map(|i| Variable::from(json!({"keep":i,"empty":null})))
                .collect();
            let numbers = vec![11; rows];
            let active = Column::new(Values::Bool {
                bits: &[0x5555_5555_5555_5555, 1],
                offset: 0,
            });
            let input = if reverse {
                Columns::new(rows)
                    .column("c", Column::new(Values::I64(&numbers)))
                    .column("q0", Column::new(Values::I64(&numbers)))
                    .column("p0", Column::new(Values::Any(&old)))
                    .column("active", active)
            } else {
                Columns::new(rows)
                    .column("active", active)
                    .column("p0", Column::new(Values::Any(&old)))
                    .column("q0", Column::new(Values::I64(&numbers)))
            };
            inspect::record_columns();
            let out = graph.evaluate_columns(&input, traced()).await;
            let Some(Traced::Columns(batch)) = &out.traces else {
                panic!("column trace")
            };
            let docs: Vec<_> = (0..rows)
                .map(|row| batch.document(row).unwrap().json().to_owned())
                .collect();
            let log = inspect::columns();
            let events = count(&log, "trace event");
            assert_eq!(events, rows * (3 * width + 2));
            assert_eq!(count(&log, "trace selected transitions"), rows * width);
            assert_eq!(count(&log, "trace inherited transitions"), events - rows);
            assert_eq!(count(&log, "trace encoded edits"), events - rows);
            assert_eq!(count(&log, "trace ranked slots copied"), 0);
            assert!(count(&log, "trace ranked ancestors") <= events);
            assert!(count(&log, "trace materialized row") <= rows * 3);
            assert_eq!(
                log.iter()
                    .filter(|e| matches!(e, ColumnEvent::Join { fields: 2, rows: n } if *n == rows))
                    .count(),
                width
            );
            inspect::record_columns();
            for (row, doc) in docs.iter().enumerate() {
                let result = out.row(row).to_value();
                assert_eq!(result["c"], width + if reverse { 11 } else { 0 });
                for i in 0..width {
                    let yes = (row + i) % 2 == 0;
                    let p = format!("p{i}");
                    let q = format!("q{i}");
                    if yes {
                        assert_eq!(result[&p], 1);
                    } else if i == 0 {
                        assert_eq!(result[&p], old[row].to_value());
                    } else {
                        assert!(result.get(&p).is_none());
                    }
                    if !yes {
                        assert_eq!(result[&q], 2);
                    } else if i == 0 {
                        assert_eq!(result[&q], 11);
                    } else {
                        assert!(result.get(&q).is_none());
                    }
                }
                assert_eq!(doc, &explicit(batch, row));
            }
            let full = inspect::columns();
            assert_eq!(count(&full, "trace selected versions reused"), width * rows);
            assert!(count(&full, "trace ranked ancestors") <= events);
            inspect::record_columns();
            let plain = graph.evaluate_columns(&input, Default::default()).await;
            assert!(!inspect::columns()
                .iter()
                .any(|e| matches!(e, ColumnEvent::Trace(..))));
            for row in 0..rows {
                assert_eq!(plain.row(row).to_value(), out.row(row).to_value());
            }
        }
    }
}

#[tokio::test]
async fn collecting_switches_keep_multiple_live_edges_explicit() {
    let width = 12;
    for reverse in [false, true] {
        let graph = Decision::from(switches(width, true, reverse, "collect")).compiled_engine();
        let input = Columns::new(2).column(
            "active",
            Column::new(Values::Bool {
                bits: &[1],
                offset: 0,
            }),
        );
        let out = graph.evaluate_columns(&input, traced()).await;
        let Some(Traced::Columns(batch)) = &out.traces else {
            panic!("column trace")
        };
        for row in 0..2 {
            inspect::record_columns();
            let document = batch.document(row).unwrap();
            let log = inspect::columns();
            assert_eq!(count(&log, "trace inherited transitions"), 0);
            assert_eq!(count(&log, "trace selected versions reused"), width / 2);
            let events = count(&log, "trace explicit transitions");
            assert_eq!(events, 2 + 3 * width + width / 2);
            assert!(count(&log, "trace ranked ancestors") <= events);
            assert_eq!(document.json(), explicit(batch, row));
            let result = out.row(row).to_value();
            for i in 0..width {
                assert_eq!(result[format!("q{i}")], 2);
                assert_eq!(result.get(format!("p{i}")).is_some(), (row + i) % 2 == 0);
            }
        }
    }
}

#[tokio::test]
async fn a_branching_child_keeps_the_callers_hidden_fields_before_a_later_failure() {
    use super::collect::Fact;
    let loader = Arc::new(MemoryLoader::default());
    let width = 8;
    loader.add(
        "child",
        DecisionContent::Graph(switches(width, true, false, "first")),
    );
    let call = json!({"id":"call","name":"call","type":"decisionNode","content":{"key":"child"}});
    let decision = Decision::from(chain(vec![
        call,
        expression("finish", "x == 0 ? 1 + {} : c"),
    ]))
    .with_loader(loader)
    .compiled_engine();
    let input = Columns::new(2)
        .column("cold", Column::new(Values::I64(&[15, 17])))
        .column("x", Column::new(Values::I64(&[0, 2])))
        .column(
            "active",
            Column::new(Values::Bool {
                bits: &[1],
                offset: 0,
            }),
        );
    let out = decision.evaluate_columns(&input, traced()).await;
    let Some(Traced::Columns(batch)) = &out.traces else {
        panic!("column trace")
    };
    assert!(out.errors[0].is_some() && out.errors[1].is_none());
    assert_eq!(out.row(1).to_value(), json!({"x":width}));
    for row in 0..2 {
        let recorded = batch.recorded(row);
        let Fact::Sub { level, .. } = &recorded.records[1].fact else {
            panic!("child trace")
        };
        assert_eq!(level.records.len(), 3 * width + 2);
        let last = level.records.last().unwrap().input.to_value();
        assert_eq!(last["cold"], [15, 17][row]);
        assert_eq!(last["c"], width);
        assert_eq!(last.get("p0").is_some(), row == 0);
        assert_eq!(last.get("q0").is_some(), row == 1);
        let doc = batch.document(row).unwrap();
        assert_eq!(doc.json(), explicit(batch, row));
        if row == 0 {
            assert_eq!(doc.to_value()["nodes"][2]["failed"], true);
        }
    }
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

#[tokio::test]
async fn prepared_table_paths_are_linked_once_and_shared_by_detached_documents() {
    let field = format!("{}answer", "level.".repeat(99));
    let table = json!({"id":"deep","name":"deep","type":"decisionTableNode","content":{
        "outputPath":"out.v","hitPolicy":"first",
        "inputs":[{"id":"i","field":"v"}],"outputs":[{"id":"o","field":field}],
        "rules":[{"_id":"hit","i":"","o":"v + 1"}]
    }});
    let graph = Decision::from(chain(vec![table])).compiled_engine();
    let cols = Columns::new(3).column("v", Column::new(Values::I64(&[1, 2, 3])));
    inspect::record_columns();
    let untraced = graph.evaluate_columns(&cols, Default::default()).await;
    assert!(untraced.traces.is_none());
    let off = inspect::columns();
    assert_eq!(count(&off, "trace table publication plans"), 0);
    assert_eq!(count(&off, "trace table path segments"), 0);
    inspect::record_columns();
    let output = graph.evaluate_columns(&cols, traced()).await;
    let Some(Traced::Columns(batch)) = &output.traces else {
        panic!("column trace")
    };
    let docs: Vec<_> = (0..3).map(|row| batch.document(row).unwrap()).collect();
    let linked = inspect::columns();
    assert_eq!(count(&linked, "trace table publication plans"), 1);
    assert_eq!(count(&linked, "trace table shapes bound"), 1);
    assert_eq!(count(&linked, "trace table path segments"), 102);
    assert_eq!(
        count(&linked, "trace table cells captured"),
        3,
        "{linked:?}"
    );
    assert_eq!(count(&linked, "trace table masks bound"), 0);
    let workers: Vec<_> = docs
        .into_iter()
        .map(|doc| {
            std::thread::spawn(move || {
                inspect::record_columns();
                let json = doc.json().to_owned();
                (json, count(&inspect::columns(), "trace table masks bound"))
            })
        })
        .collect();
    let mut bound = 0;
    for (row, worker) in workers.into_iter().enumerate() {
        let (json, masks) = worker.join().unwrap();
        bound += masks;
        assert_eq!(json, explicit(batch, row));
    }
    assert_eq!(bound, 1);

    inspect::record_columns();
    let inputs = [
        Variable::from(json!({"v":7})),
        Variable::from(json!({"v":9})),
    ];
    let single = graph
        .evaluate_with_opts(inputs[0].clone(), traced())
        .await
        .unwrap();
    let many = graph.evaluate_batch(&inputs, traced()).await;
    for reply in std::iter::once(single).chain(many.into_iter().map(Result::unwrap)) {
        assert!(reply
            .trace
            .unwrap()
            .as_v1()
            .unwrap()
            .json()
            .contains("\"answer\":"));
    }
    let again = graph.evaluate_columns(&cols, traced()).await;
    let Some(Traced::Columns(batch)) = &again.traces else {
        panic!("column trace")
    };
    let mut all = String::new();
    assert_eq!(batch.write_all(&mut all).len(), 3);
    for (row, text) in all.lines().enumerate() {
        assert_eq!(text, explicit(batch, row));
        assert_eq!(batch.json(row).unwrap(), text);
    }
    let warm = inspect::columns();
    assert_eq!(count(&warm, "trace table shapes reused"), 9, "{warm:?}");
    assert_eq!(count(&warm, "trace table publication plans"), 0);
    assert_eq!(count(&warm, "trace table shapes bound"), 0);
    assert_eq!(count(&warm, "trace table path segments"), 0);
    assert_eq!(count(&warm, "trace table masks bound"), 0);
}

#[tokio::test]
async fn dotted_tables_capture_cells_and_encode_only_the_selected_run() {
    let path = format!("{}result", "x.y.".repeat(24));
    let table = json!({"id":"lookup","name":"lookup","type":"decisionTableNode","content":{
        "executionMode":"loop","inputField":"items","outputPath":"out.answer","hitPolicy":"first",
        "inputs":[{"id":"i","field":"v"}],"outputs":[{"id":"o","field":path}],
        "rules":[{"_id":"first","i":"< 17","o":"v"},{"_id":"second","i":"","o":"v"}]
    }});
    let graph = Decision::from(chain(vec![table])).compiled_engine();
    let values: Vec<i64> = (0..73).collect();
    let fields = [("v", Column::new(Values::I64(&values)))];
    let records = Column::new(Values::Struct {
        fields: &fields,
        len: values.len(),
    });
    let input = Columns::new(3).column(
        "items",
        Column::new(Values::List {
            offsets: &[0, 64, 64, 73],
            child: (&records).into(),
        }),
    );
    let output = graph.evaluate_columns(&input, traced()).await;
    let Some(Traced::Columns(batch)) = &output.traces else {
        panic!("column trace")
    };
    inspect::record_columns();
    let doc = batch.document(0).unwrap();
    let captured = inspect::columns();
    assert_eq!(
        count(&captured, "trace table cells captured"),
        64,
        "{captured:?}"
    );
    assert_eq!(count(&captured, "trace table hits captured"), 64);
    assert_eq!(count(&captured, "record item objects"), 0);
    assert_eq!(count(&captured, "trace encoded table tuples"), 0);
    assert_eq!(count(&captured, "trace deferred documents"), 1);
    inspect::record_columns();
    let expected = explicit(batch, 0);
    assert!(count(&inspect::columns(), "record item objects") >= 64);
    inspect::record_columns();
    assert_eq!(doc.json(), expected);
    assert_eq!(doc.clone().json(), expected);
    let encoded = inspect::columns();
    assert_eq!(count(&encoded, "trace encoded table tuples"), 64);
    assert_eq!(count(&encoded, "trace table literal rows"), 2);
    assert_eq!(count(&encoded, "trace table masks bound"), 1);
    assert_eq!(count(&encoded, "record item objects"), 0);
    assert_eq!(count(&encoded, "trace materialized row"), 0);
    inspect::record_columns();
    let mut all = String::new();
    let ends = batch.write_all(&mut all);
    assert_eq!(ends.len(), 3);
    for (row, text) in all.lines().enumerate() {
        assert_eq!(text, explicit(batch, row));
        assert_eq!(batch.document(row).unwrap().json(), text);
        assert_eq!(batch.json(row).unwrap(), text);
    }
    let warm = inspect::columns();
    assert_eq!(count(&warm, "trace table shapes bound"), 0);
    assert_eq!(count(&warm, "trace table path segments"), 0);
    assert_eq!(count(&warm, "trace table masks bound"), 0);
}

#[tokio::test]
async fn expression_publication_uses_the_recorded_columns_at_each_output_path() {
    let path = format!("{}value", "deep.".repeat(48));
    let mut deep = expression("deep", "n + 1");
    deep["content"]["expressions"][0]["key"] = json!(path);
    let graph = Decision::from(chain(vec![deep])).compiled_engine();
    let cols = Columns::new(2).column("n", Column::new(Values::I64(&[1, 5])));
    let output = graph.evaluate_columns(&cols, traced()).await;
    let Some(Traced::Columns(batch)) = &output.traces else {
        panic!("column trace")
    };
    for row in 0..2 {
        let expected = explicit(batch, row);
        inspect::record_columns();
        assert_eq!(batch.document(row).unwrap().json(), expected);
        let log = inspect::columns();
        assert_eq!(count(&log, "trace projected results"), 1, "{log:?}");
        assert_eq!(batch.json(row).unwrap(), expected);
    }
    let mapped = json!({"type":"expressionNode","id":"map","name":"map","content":{
        "executionMode":"loop","inputField":"items","outputPath":"where.answers",
        "expressions":[{"id":"kind","key":"z","value":"type(k)"},
            {"id":"value","key":"a.b","value":"k ?? 'none'"}]
    }});
    let graph = Decision::from(chain(vec![mapped])).compiled_engine();
    let lists: [Variable; 4] = [
        json!([{"k":1},{"k":[1]},{"k":null},{"k":{"a":true}},{}]).into(),
        json!([]).into(),
        json!([{"k":false}]).into(),
        json!([1,null,"text",{"k":42}]).into(),
    ];
    let cols = Columns::new(4).column("items", Column::new(Values::Any(&lists)));
    let output = graph.evaluate_columns(&cols, traced()).await;
    let Some(Traced::Columns(batch)) = &output.traces else {
        panic!("column trace")
    };
    for row in 0..cols.rows {
        let expected = explicit(batch, row);
        assert_eq!(batch.document(row).unwrap().json(), expected);
        assert_eq!(batch.json(row).unwrap(), expected);
    }
}

#[tokio::test]
async fn table_projection_keeps_references_and_edits_distinct_from_new_paths() {
    let cells: Vec<i64> = (1..=32).collect();
    let fields = [("v", Column::new(Values::I64(&cells)))];
    let records = Column::new(Values::Struct {
        fields: &fields,
        len: cells.len(),
    });
    let col = Column::new(Values::List {
        offsets: &[0, 32],
        child: (&records).into(),
    });
    let cols = Columns::new(1).column("items", col);
    for (pass, path, key) in [
        (false, "result", "v"),
        (true, "dst.new", "extra"),
        (true, "items", "v"),
    ] {
        let table = json!({"id":"match","name":"match","type":"decisionTableNode","content":{
            "executionMode":"loop","inputField":"items","outputPath":path,"passThrough":pass,
            "hitPolicy":"first","inputs":[{"id":"i","field":"v"}],"outputs":[{"id":"o","field":key}],
            "rules":[{"_id":"hit","i":"","o":"v"}]
        }});
        let graph = Decision::from(chain(vec![table])).compiled_engine();
        let output = graph.evaluate_columns(&cols, traced()).await;
        let Some(Traced::Columns(batch)) = &output.traces else {
            panic!("column trace")
        };
        let expected = explicit(batch, 0);
        let document = batch.document(0).unwrap();
        assert_eq!(document.json(), expected);
        assert_eq!(batch.json(0).unwrap(), expected);
        if !pass {
            assert_eq!(
                document.to_value()["nodes"][1]["output"]["result"]["$ref"],
                "request/items"
            );
        }
    }
}

#[tokio::test]
async fn mapped_table_layouts_follow_inherited_names_order_and_actual_cell_values() {
    let table = json!({"id":"offers","name":"offers","type":"decisionTableNode","content":{
        "executionMode":"loop","inputField":"items","outputPath":"new/~","passThrough":true,
        "hitPolicy":"first","inputs":[{"id":"i","field":"v"}],"outputs":[{"id":"o","field":"cost"}],
        "rules":[{"_id":"one","i":"","o":"v + 1"}]
    }});
    let graph = Decision::from(chain(vec![table])).compiled_engine();
    for (iteration, (key, reverse)) in [
        ("before", false),
        ("before", true),
        ("after", false),
        ("$extra", false),
        ("before", true),
        ("$extra", false),
        ("before", false),
    ]
    .into_iter()
    .enumerate()
    {
        let values = [1, 2, 3, 4];
        let old = [iteration as i64, 1, 2, 3];
        let mut fields = [
            ("v", Column::new(Values::I64(&values))),
            (key, Column::new(Values::I64(&old))),
        ];
        if reverse {
            fields.reverse();
        }
        let records = Column::new(Values::Struct {
            fields: &fields,
            len: values.len(),
        });
        let input = Columns::new(2).column(
            "items",
            Column::new(Values::List {
                offsets: &[0, 2, 4],
                child: (&records).into(),
            }),
        );
        inspect::record_columns();
        let output = graph.evaluate_columns(&input, traced()).await;
        let Some(Traced::Columns(batch)) = &output.traces else {
            panic!("column trace")
        };
        for row in 0..2 {
            let expected = explicit(batch, row);
            let doc = batch.document(row).unwrap();
            assert_eq!(doc.json(), expected);
            assert_eq!(batch.json(row).unwrap(), expected);
            if !key.starts_with('$') {
                assert!(expected.contains("\"/new~1~0\""), "{expected}");
            }
        }
        let work = inspect::columns();
        if key.starts_with('$') {
            assert_eq!(count(&work, "trace table cells captured"), 0);
            assert_eq!(
                count(&work, "trace table shapes rejected"),
                usize::from(iteration == 3)
            );
        } else {
            assert_eq!(count(&work, "trace table cells captured"), 24, "{work:?}");
        }
        if iteration >= 4 {
            assert_eq!(count(&work, "trace table shapes bound"), 0, "{work:?}");
            assert_eq!(count(&work, "trace table path segments"), 0);
            assert_eq!(count(&work, "trace table masks bound"), 0);
        }
    }
}

#[tokio::test]
async fn projected_table_steps_respect_sparse_siblings_and_nested_hit_order() {
    use super::collect::Fact;
    let cells: Vec<i64> = (0..48).collect();
    let fields = [("v", Column::new(Values::I64(&cells)))];
    let records = Column::new(Values::Struct {
        fields: &fields,
        len: cells.len(),
    });
    let items = Column::new(Values::List {
        offsets: &[0, 32, 48, 48],
        child: (&records).into(),
    });
    let input = Columns::new(3).column("items", items);
    for policy in ["first", "collect"] {
        let table = json!({"id":"offers","name":"offers","type":"decisionTableNode","content":{
            "executionMode":"loop","inputField":"items","outputPath":"out.quotes",
            "hitPolicy":policy,"inputs":[{"id":"i","field":"v"}],
            "outputs":[
                {"id":"a","field":"quote.nested.fixed"},
                {"id":"b","field":"note"},
                {"id":"c","field":"quote.nested.rate"},
                {"id":"d","field":"quote.gross"}
            ],
            "rules":[
                {"_id":"one","i":"< 40","a":"1","b":"'q'","c":"v","d":"v + 1"},
                {"_id":"two","i":"< 44","a":"2","c":"v + 3","d":"null"}
            ]
        }});
        let graph = Decision::from(chain(vec![table])).compiled_engine();
        let output = graph.evaluate_columns(&input, traced()).await;
        let Some(Traced::Columns(batch)) = &output.traces else {
            panic!("column trace")
        };
        for row in 0..3 {
            let expected = explicit(batch, row);
            inspect::record_columns();
            let doc = batch.document(row).unwrap();
            assert_eq!(doc.json(), expected);
            let work = inspect::columns();
            if row == 0 {
                let hits = if policy == "first" { 32 } else { 64 };
                assert_eq!(count(&work, "trace table hits captured"), hits, "{work:?}");
                assert_eq!(count(&work, "trace encoded table tuples"), hits);
                assert!(count(&work, "trace table literal rows") < hits);
                assert_eq!(count(&work, "record item objects"), 0);
                assert!(expected.contains("\"$runs\""));
                if policy == "collect" {
                    let level = batch.recorded(0);
                    let Fact::Items(items) = &level.records[1].fact else {
                        panic!("items")
                    };
                    assert!(items
                        .iter()
                        .all(|f| matches!(f, Fact::Hits(h) if h.as_slice() == [0, 1])));
                }
            }
            inspect::record_columns();
            assert_eq!(batch.json(row).unwrap(), expected);
            let replay = inspect::columns();
            assert_eq!(count(&replay, "trace table masks bound"), 0);
            assert_eq!(count(&replay, "trace table path segments"), 0);
        }
    }
}

#[tokio::test]
async fn split_table_slots_pack_by_visible_order_and_keep_the_base_order_in_steps() {
    // The first match introduces an extra column. Subsequent first-hit
    // rules thus append separate insertion slots for identical destinations.
    // Both selected ranges cross bitmap words and begin at a nonzero offset.
    let values: Vec<i64> = std::iter::once(-1)
        .chain((0..64).map(|i| i % 2))
        .chain(2..66)
        .collect();
    let fields = [("v", Column::new(Values::I64(&values)))];
    let records = Column::new(Values::Struct {
        fields: &fields,
        len: values.len(),
    });
    let input = Columns::new(3).column(
        "items",
        Column::new(Values::List {
            offsets: &[0, 1, 65, 129],
            child: (&records).into(),
        }),
    );
    for policy in ["first", "collect"] {
        let table = json!({"id":"offers","name":"offers","type":"decisionTableNode","content":{
            "executionMode":"loop","inputField":"items","outputPath":"out.quotes",
            "hitPolicy":policy,"inputs":[{"id":"i","field":"v"}],
            "outputs":[{"id":"a","field":"quote.nested.fixed"},{"id":"b","field":"note"},
                {"id":"c","field":"quote.nested.rate"},{"id":"d","field":"extra"}],
            "rules":[
                {"_id":"other","i":"< 0","a":"1","b":"0","c":"0","d":"true"},
                {"_id":"zero","i":"0","a":"1","b":"2","c":"3"},
                {"_id":"one","i":"1","a":"1","b":"2","c":"3"},
                {"_id":"step","i":"> 1","a":"1","b":"v","c":"v + 1"}
            ]
        }});
        let graph = Decision::from(chain(vec![table])).compiled_engine();
        let output = graph.evaluate_columns(&input, traced()).await;
        let Some(Traced::Columns(batch)) = &output.traces else {
            panic!("column trace")
        };
        for (row, literals) in [(1, 1), (2, 2)] {
            let expected = explicit(batch, row);
            inspect::record_columns();
            let doc = batch.document(row).unwrap();
            assert_eq!(doc.json(), expected);
            let work = inspect::columns();
            assert_eq!(
                count(&work, "trace table literal rows"),
                literals,
                "{work:?}"
            );
            assert_eq!(count(&work, "trace table hits captured"), 64);
            assert_eq!(count(&work, "trace table cells captured"), 64 * 4);
            assert_eq!(count(&work, "record item objects"), 0);
            assert_eq!(count(&work, "trace table path segments"), 0);
            if row == 2 {
                // Although the fixed field disappears, quote still precedes note.
                assert!(expected.contains(r#"{"quote":{"nested":{"rate":1}},"note":1}"#));
            }
            inspect::record_columns();
            assert_eq!(batch.json(row).unwrap(), expected);
            let replay = inspect::columns();
            assert_eq!(count(&replay, "trace table masks bound"), 0);
            assert_eq!(count(&replay, "trace table path segments"), 0);
        }
    }
}

#[tokio::test]
async fn ambiguous_mapped_result_rows_keep_their_ids_and_requirement() {
    let mapped = json!({"type":"expressionNode","id":"rows","name":"rows","content":{
        "executionMode":"loop","inputField":"items","outputPath":"values",
        "expressions":[
            {"id":"one","key":"key","value":"'field'"},
            {"id":"two","key":"value","value":"v"},
            {"id":"three","key":"id","value":"'record'"}
        ]
    }});
    let graph = Decision::from(chain(vec![mapped])).compiled_engine();
    let lists: [Variable; 1] = [json!([{"v":2},{"v":3}]).into()];
    let cols = Columns::new(1).column("items", Column::new(Values::Any(&lists)));
    let output = graph.evaluate_columns(&cols, traced()).await;
    let Some(Traced::Columns(batch)) = &output.traces else {
        panic!("column trace")
    };
    let document = batch.document(0).unwrap();
    assert_eq!(document.json(), explicit(batch, 0));
    assert_eq!(document.to_value()["requires"], json!(["result-rows"]));
    assert_eq!(
        document.to_value()["nodes"][1]["results"][0][0]["id"],
        "one"
    );
}

fn mapped_call(key: &str, field: &str) -> Value {
    json!({"type":"decisionNode","id":"map","name":"map","content":{
        "key":key,"inputField":field,"outputPath":"answers","executionMode":"loop"
    }})
}

#[tokio::test]
async fn nested_documents_bind_actual_singleton_paths_under_a_long_loop() {
    // A many-item outer loop hoists the timings of every inner singleton.
    // The innermost selector has no wire pointer and needs an input edit.
    for depth in [2usize, 4] {
        let loader = Arc::new(MemoryLoader::default());
        loader.add(
            "leaf",
            DecisionContent::Graph(chain(vec![expression("calc", "x + 1")])),
        );
        let mut key = String::from("leaf");
        for i in 1..depth {
            let field = if i == 1 { "items ?? []" } else { "items" };
            let body = chain(vec![mapped_call(&key, field)]);
            key = format!("layer{i}");
            loader.add(key.as_str(), DecisionContent::Graph(body));
        }
        let decision = Decision::from(chain(vec![mapped_call(&key, "items")]))
            .with_loader(loader)
            .compiled_engine();
        let groups: Vec<_> = (1..=24)
            .map(|x| {
                let mut group = json!({"x":x});
                for _ in 1..depth {
                    group = json!({"items":[group]});
                }
                group
            })
            .collect();
        let data: [Variable; 2] = [json!(groups).into(), json!([]).into()];
        let input = Columns::new(2).column("items", Column::new(Values::Any(&data)));
        inspect::record_columns();
        let output = decision.evaluate_columns(&input, traced()).await;
        let events = inspect::columns();
        assert!(
            output.errors.iter().all(Option::is_none),
            "{:?}",
            output.errors
        );
        assert_eq!(count(&events, "trace materialized row"), 0);
        let Some(Traced::Columns(batch)) = &output.traces else {
            panic!("column trace")
        };
        inspect::record_columns();
        let expected = explicit(batch, 0);
        let full = inspect::columns();
        let plain = decision.evaluate_columns(&input, Default::default()).await;
        assert_eq!(plain.row(0).to_value(), output.row(0).to_value());
        inspect::record_columns();
        let document = batch.document(0).unwrap();
        let capture = inspect::columns();
        let calls = depth * 24;
        assert_eq!(
            count(&capture, "trace projected calls"),
            calls,
            "{capture:?}"
        );
        assert_eq!(count(&capture, "trace deferred children"), calls);
        assert_eq!(count(&capture, "trace child input overrides"), 24);
        assert!(
            count(&capture, "trace projected items") >= 24,
            "{capture:?}"
        );
        assert!(count(&capture, "trace materialized row") < count(&full, "trace materialized row"));
        assert_eq!(count(&capture, "trace explicit transitions"), 0);
        assert_eq!(count(&capture, "trace encoded edits"), 0);
        assert_eq!(count(&capture, "trace encoded children"), 0);
        inspect::record_columns();
        assert_eq!(document.json(), expected);
        assert_eq!(document.clone().json(), expected);
        let read = inspect::columns();
        assert_eq!(count(&read, "trace deferred encodings"), 1);
        assert_eq!(count(&read, "trace encoded children"), calls);
        assert_eq!(count(&read, "trace encoded edits"), 2 * (calls + 1));
        assert_eq!(count(&read, "trace materialized row"), 0);
        assert_eq!(count(&read, "trace captured literals"), 0);
        assert_eq!(batch.json(0).unwrap(), expected);
        assert_eq!(batch.document(1).unwrap().json(), explicit(batch, 1));
        let mut all = String::new();
        assert_eq!(batch.write_all(&mut all).len(), 2);
        assert_eq!(all.lines().next().unwrap(), expected);
        assert_eq!(batch.recorded(0).records.len(), 3);
        assert!(expected.contains("\"iterationPaths\""));
    }
}

#[tokio::test]
async fn nested_tables_keep_hits_history_and_null_results_in_the_selected_scope() {
    let loader = Arc::new(MemoryLoader::default());
    let table = json!({"id":"pick","name":"pick","type":"decisionTableNode","content":{
        "executionMode":"loop","inputField":"lines","outputPath":"quotes","hitPolicy":"collect",
        "inputs":[{"id":"i","field":"n"}],"outputs":[{"id":"o","field":"cost"}],
        "rules":[{"_id":"high","i":"> 2","o":"n + 1"},{"_id":"base","i":"","o":"n"}]
    }});
    let read = json!({"type":"expressionNode","id":"read","name":"read","content":{
        "expressions":[{"id":"a","key":"all","value":"quotes"},
            {"id":"b","key":"prior","value":"$nodes.input.tag"},
            {"id":"c","key":"empty","value":"null"}]
    }});
    loader.add("quote", DecisionContent::Graph(chain(vec![table, read])));
    let scoped = json!({"id":"call","name":"call","type":"decisionNode","content":{
        "key":"quote","inputField":"order","outputPath":"priced"
    }});
    loader.add("body", DecisionContent::Graph(chain(vec![scoped])));
    let graph = Decision::from(chain(vec![mapped_call("body", "items")]))
        .with_loader(loader)
        .compiled_engine();
    let data: [Variable; 1] = [json!([
        {"order":{"tag":"a","lines":[{"n":5},{"n":1}]}},
        {"order":{"tag":null,"lines":[]}}
    ])
    .into()];
    let input = Columns::new(1).column("items", Column::new(Values::Any(&data)));
    let output = graph.evaluate_columns(&input, traced()).await;
    assert!(output.errors.iter().all(Option::is_none));
    let Some(Traced::Columns(batch)) = &output.traces else {
        panic!("column trace")
    };
    let expected = explicit(batch, 0);
    inspect::record_columns();
    let doc = batch.document(0).unwrap();
    let captured = inspect::columns();
    assert_eq!(
        count(&captured, "trace nested table hits"),
        3,
        "{captured:?}"
    );
    assert_eq!(
        count(&captured, "trace deferred children"),
        4,
        "{captured:?}"
    );
    assert_eq!(count(&captured, "trace encoded edits"), 0);
    assert_eq!(doc.json(), expected);
    assert_eq!(batch.json(0).unwrap(), expected);
    assert!(expected.contains("\"scope\":\"/order\""));
    assert!(expected.contains("\"empty\":null"));
    assert!(expected.contains("\"rowsPerItem\""));
}

#[tokio::test]
async fn rejected_nested_result_rows_and_failures_preserve_the_explicit_trace() {
    let loader = Arc::new(MemoryLoader::default());
    let node = json!({"type":"expressionNode","id":"repeat","name":"repeat","content":{
        "expressions":[{"id":"one","key":"x","value":"x"},
            {"id":"two","key":"x","value":"x == 0 ? 1 + {} : x + 1"}]
    }});
    loader.add("leaf", DecisionContent::Graph(chain(vec![node])));
    loader.add(
        "body",
        DecisionContent::Graph(chain(vec![mapped_call("leaf", "lines")])),
    );
    let graph = Decision::from(chain(vec![mapped_call("body", "items")]))
        .with_loader(loader)
        .compiled_engine();
    let data: [Variable; 2] = [
        json!([{"lines":[{"x":2}]}]).into(),
        json!([{"lines":[{"x":0},{"x":1}]}]).into(),
    ];
    let input = Columns::new(2).column("items", Column::new(Values::Any(&data)));
    let output = graph.evaluate_columns(&input, traced()).await;
    assert!(output.errors[0].is_none());
    assert!(output.errors[1].is_some());
    let Some(Traced::Columns(batch)) = &output.traces else {
        panic!("column trace")
    };
    for row in 0..2 {
        let expected = explicit(batch, row);
        inspect::record_columns();
        let doc = batch.document(row).unwrap();
        let captured = inspect::columns();
        assert_eq!(count(&captured, "trace deferred children"), 0);
        assert_eq!(count(&captured, "trace projected calls"), 0);
        assert_eq!(doc.json(), expected);
        assert_eq!(batch.json(row).unwrap(), expected);
        if row == 0 {
            assert_eq!(doc.to_value()["requires"], json!(["result-rows"]));
        } else {
            assert!(expected.contains("\"failed\":true"));
        }
    }
}

#[tokio::test]
async fn repeated_arguments_share_one_projection_and_keep_the_consumers_timings() {
    let loader = Arc::new(MemoryLoader::default());
    let mut score = expression("score", "x + 1");
    score["content"]["passThrough"] = json!(true);
    score["content"]["expressions"][0]["key"] = json!("total");
    loader.add("score", DecisionContent::Graph(chain(vec![score])));
    let call = |id: &str, source: &str| {
        json!({
            "id":id,"name":id,"type":"decisionNode",
            "content":{"key":"score","inputField":source,"outputPath":id}
        })
    };
    let mut left = expression("l", "left.total");
    left["content"]["expressions"][0]["key"] = json!("a1");
    let mut right = expression("r", "right.y");
    right["content"]["expressions"][0]["key"] = json!("b1");
    let edges: Vec<_> = [
        ("input", "left"),
        ("input", "right"),
        ("left", "l"),
        ("right", "r"),
        ("l", "output"),
        ("r", "output"),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (from, to))| json!({"id":i.to_string(),"sourceId":from,"targetId":to}))
    .collect();
    let columns = Columns::new(2)
        .column("a.x", Column::new(Values::I64(&[1, 2])))
        .column("a.y", Column::new(Values::I64(&[7, 8])))
        .column("b.x", Column::new(Values::I64(&[3, 4])))
        .column("b.y", Column::new(Values::I64(&[9, 10])));
    for source in ["a", "b"] {
        let graph: GraphContent = serde_json::from_value(json!({"edges":edges,"nodes":[
            {"id":"input","name":"input","type":"inputNode"},
            call("left", "a"),call("right", source),left,right,
            {"id":"output","name":"output","type":"outputNode"}
        ]}))
        .unwrap();
        let decision = Decision::from(Arc::new(graph))
            .with_loader(loader.clone())
            .compiled_engine();
        inspect::record_columns();
        let output = decision.evaluate_columns(&columns, traced()).await;
        let execution = inspect::columns();
        assert_eq!(execution.contains(&ColumnEvent::Reuse(2)), source == "a");
        let Some(Traced::Columns(batch)) = &output.traces else {
            panic!("column trace")
        };
        let expected = explicit(batch, 0);
        inspect::record_columns();
        let doc = batch.document(0).unwrap();
        let captured = inspect::columns();
        assert_eq!(count(&captured, "trace deferred children"), 2);
        assert_eq!(
            count(&captured, "trace detached results"),
            if source == "a" { 1 } else { 2 }
        );
        assert_eq!(count(&captured, "trace encoded children"), 0);
        inspect::record_columns();
        assert_eq!(doc.json(), expected);
        let encoded = inspect::columns();
        assert_eq!(count(&encoded, "trace encoded children"), 2);
        assert_eq!(count(&encoded, "trace materialized row"), 0);
        if source == "a" {
            let value = doc.to_value();
            let reused = value["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|n| n["sub"]["nodes"].as_array())
                .any(|nodes| nodes.iter().all(|n| n["perf"] == 0));
            assert!(reused);
        }
    }
}

#[tokio::test]
async fn nested_deletions_keep_raw_nulls_without_detaching_an_unrelated_input() {
    let loader = Arc::new(MemoryLoader::default());
    let patch = json!({"id":"patch","name":"patch","type":"expressionNode","content":{
        "passThrough":true,"expressions":[
            {"id":"remove","key":"obsolete","value":"null"},
            {"id":"set","key":"total","value":"x + 1"}
        ]
    }});
    loader.add("patch", DecisionContent::Graph(chain(vec![patch])));
    let call = json!({"id":"call","name":"call","type":"decisionNode","content":{
        "key":"patch","passThrough":true,"inputField":"entry","outputPath":"updated"
    }});
    let decision = Decision::from(chain(vec![call]))
        .with_loader(loader)
        .compiled_engine();
    let old = [Variable::from(json!({"x":7,"obsolete":1}))];
    let cold = [Variable::from(json!({"unused":[1,2,3,4,5,6,7,8,9,10]}))];
    let columns = Columns::new(1)
        .column("entry", Column::new(Values::Any(&old)))
        .column("unrelated", Column::new(Values::Any(&cold)));
    let out = decision.evaluate_columns(&columns, traced()).await;
    let Some(Traced::Columns(batch)) = &out.traces else {
        panic!("column trace")
    };
    let expected = explicit(batch, 0);
    inspect::record_columns();
    let doc = batch.document(0).unwrap();
    let log = inspect::columns();
    assert_eq!(count(&log, "trace projected collisions"), 1, "{log:?}");
    assert_eq!(count(&log, "trace selected patches"), 1);
    assert_eq!(count(&log, "trace deferred children"), 1);
    assert_eq!(count(&log, "trace encoded edits"), 0);
    assert_eq!(doc.json(), expected);
    assert!(!doc.json().contains("unrelated"));
    let value = doc.to_value();
    let child = &value["nodes"][1]["sub"]["nodes"][1];
    assert_eq!(child["results"], json!({"obsolete":null,"total":8}));
    assert_eq!(out.row(0).to_value()["updated"], json!({"x":7,"total":8}));
}
