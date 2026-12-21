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
    explicit_level(batch, row, &batch.recorded(row))
}

fn explicit_level(batch: &TraceBatch<'_>, row: usize, level: &super::collect::Level) -> String {
    assert!(level.inherited.is_none());
    let mut writer = rows::RowWriter::new(&level.template);
    let mut out = String::new();
    writer.begin(batch.header(), batch.context.row_seed(row), &mut out);
    assert!(writer.records(
        level,
        &batch.requests.materialize_row(row),
        batch.failures[row].as_deref().map(Some),
        batch.mixed(),
        &mut out,
    ));
    writer.finish(&mut out);
    out
}

#[tokio::test]
async fn direct_child_results_freeze_once_and_preserve_independent_v1_edits() {
    use super::collect::Fact;
    for patch in [false, true] {
        let loader = Arc::new(MemoryLoader::default());
        let node = json!({"id":"read","name":"read","type":"expressionNode","content":{
            "passThrough":patch,"expressions":[
                {"id":"a","key":"a","value":"$nodes.input.payload"},
                {"id":"v","key":"v","value":"x + 1"}
            ]
        }});
        loader.add("child", DecisionContent::Graph(chain(vec![node])));
        let call = json!({"id":"call","name":"call","type":"decisionNode","content":{
            "key":"child","outputPath":"child"
        }});
        let decision = Decision::from(chain(vec![call]))
            .with_loader(loader)
            .compiled_engine();
        for collision in [false, true] {
            let payload = [
                Variable::from(json!({"b":[[]],"long_deleted_one":null,"long_deleted_two":null})),
                Variable::from(json!({"b":[[2]]})),
            ];
            let mut input = Columns::new(2)
                .column("payload", Column::new(Values::Any(&payload)))
                .column("x", Column::new(Values::I64(&[1, 2])));
            if collision {
                input = input
                    .column("a.long_deleted_one", Column::new(Values::I64(&[1, 2])))
                    .column("a.long_deleted_two", Column::new(Values::I64(&[3, 4])));
            }
            inspect::record_columns();
            let output = decision.evaluate_columns(&input, traced()).await;
            let capture = inspect::columns();
            assert_eq!(
                count(&capture, "trace shared result fields"),
                if patch && collision { 0 } else { 2 },
                "{patch} {collision} {capture:?}"
            );
            let Some(Traced::Columns(batch)) = &output.traces else {
                panic!("column trace")
            };
            payload[0].dot_insert("b", json!([99]).into());
            output.row(0).dot_insert("child.a.b", json!([88]).into());
            for row in 0..2 {
                let mut recorded = batch.recorded(row);
                let Fact::Sub { level, .. } = &mut recorded.records[1].fact else {
                    panic!("child")
                };
                let read = &mut std::rc::Rc::make_mut(level).records[1];
                let Fact::Results(values) = &mut read.fact else {
                    panic!("raw results")
                };
                let expected = if row == 0 { json!([[]]) } else { json!([[2]]) };
                assert_eq!(values[0].1.to_value()["b"], expected);
                assert_eq!(read.output.to_value()["a"]["b"], expected);
                assert_eq!(read.output.to_value()["v"], row + 2);
                if row == 0 && patch && collision {
                    assert!(values[0].1.to_value()["long_deleted_one"].is_null());
                    assert!(read.output.to_value()["a"]
                        .get("long_deleted_one")
                        .is_none());
                }
                // Price the same event and timestamps with independently
                // owned facts, including empty nested arrays and deletes.
                for (_, value) in values {
                    *value = value.deep_clone();
                }
                assert_eq!(
                    batch.json(row).unwrap(),
                    explicit_level(batch, row, &recorded)
                );
            }
            inspect::record_columns();
            let plain = decision.evaluate_columns(&input, Default::default()).await;
            assert!(plain.traces().is_none());
            assert_eq!(count(&inspect::columns(), "trace shared result fields"), 0);
        }
    }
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

#[tokio::test]
async fn repeated_result_bodies_keep_each_rows_seed_and_real_timestamps() {
    let mut write = expression("draw", "n + rand(1)");
    write["content"]["expressions"][0]["key"] = json!("result.v");
    let graph = Decision::from(chain(vec![write])).compiled_engine();
    let values: Vec<i64> = (0..32).map(|row| 10 * (row % 2)).collect();
    let columns = Columns::new(values.len()).column("n", Column::new(Values::I64(&values)));
    let output = graph
        .evaluate_columns(
            &columns,
            EvaluationOptions {
                seed: Some(217),
                ..traced()
            },
        )
        .await;
    let Some(Traced::Columns(batch)) = &output.traces else {
        panic!("column trace")
    };
    let mut out = String::from("prefix\n");
    inspect::record_columns();
    let ends = batch.write_all(&mut out);
    let work = inspect::columns();
    assert!(
        count(&work, "trace fragments reused") >= values.len() - 4,
        "{work:?}"
    );
    assert!(
        count(&work, "trace rows reused") >= values.len() - 4,
        "{work:?}"
    );
    assert_eq!(
        count(&work, "trace encoded edits") + count(&work, "trace reused edits"),
        2 * values.len()
    );
    let mut start = "prefix\n".len();
    let mut seeds = std::collections::HashSet::new();
    for (row, end) in ends.into_iter().enumerate() {
        let expected = explicit(batch, row);
        assert_eq!(&out[start..end], expected);
        start = end + 1;
        let seed = serde_json::from_str::<Value>(&expected).unwrap()["seed"]
            .as_u64()
            .unwrap();
        assert_eq!(Some(seed), batch.context.row_seed(row));
        assert!(seeds.insert(seed));
    }
    assert_eq!(start, out.len());
    for row in [13, 1, 31, 0] {
        let expected = explicit(batch, row);
        assert_eq!(batch.json(row).unwrap(), expected);
        assert_eq!(batch.document(row).unwrap().json(), expected);
    }
    inspect::record_columns();
    let plain = graph.evaluate_columns(&columns, Default::default()).await;
    assert!(plain.traces().is_none());
    assert_eq!(count(&inspect::columns(), "trace fragments cached"), 0);
}

#[tokio::test]
async fn repeated_mapped_fragments_survive_unique_rows_and_mutable_inputs() {
    let each = json!({"type":"expressionNode","id":"each","name":"each","content":{
        "executionMode":"loop","inputField":"items","outputPath":"out",
        "passThrough":true,"expressions":[{"id":"set","key":"b","value":"a ?? 0"}]
    }});
    let mut next = expression("read", "len(out) + g");
    next["content"]["passThrough"] = json!(true);
    let graph = Decision::from(chain(vec![each, next])).compiled_engine();
    let lists: Vec<Variable> = (0..32)
        .map(|row| json!([{"a":1},{"a":null},{"a":row % 2,"b":false},{"a":3}]).into())
        .collect();
    let ids: Vec<i64> = (0..32).collect();
    let columns = Columns::new(ids.len())
        .column("items", Column::new(Values::Any(&lists)))
        .column("g", Column::new(Values::I64(&ids)));
    let output = graph.evaluate_columns(&columns, traced()).await;
    let Some(Traced::Columns(batch)) = &output.traces else {
        panic!("column trace")
    };
    let expected: Vec<_> = (0..ids.len()).map(|row| explicit(batch, row)).collect();
    for list in &lists {
        list.as_array().unwrap().borrow_mut().clear();
    }
    inspect::record_columns();
    for (row, want) in expected.iter().enumerate() {
        assert_eq!(&batch.json(row).unwrap(), want);
    }
    let work = inspect::columns();
    assert_eq!(
        count(&work, "trace fragments reused"),
        ids.len() - 2,
        "{work:?}"
    );
    assert_eq!(count(&work, "trace rows reused"), 0);
    assert_eq!(count(&work, "trace reuse disabled"), 1);
    inspect::record_columns();
    let docs: Vec<_> = (0..ids.len())
        .map(|row| batch.document(row).unwrap())
        .collect();
    assert_eq!(
        count(&inspect::columns(), "trace fragments reused"),
        ids.len()
    );
    drop(output);
    #[cfg(not(target_family = "wasm"))]
    {
        let left = docs[0].clone();
        let right = docs[2].clone();
        let a = std::thread::spawn(move || left.json().to_owned());
        let b = std::thread::spawn(move || right.json().to_owned());
        assert_eq!(a.join().unwrap(), expected[0]);
        assert_eq!(b.join().unwrap(), expected[2]);
    }
    for (doc, want) in docs.iter().zip(expected).rev() {
        assert_eq!(doc.json(), want);
    }
}

#[tokio::test]
async fn a_failed_row_does_not_consume_or_replace_a_successful_body() {
    let graph = Decision::from(chain(vec![
        expression("check", "x == 0 ? 1 + {} : x"),
        expression("after", "x + 1"),
    ]))
    .compiled_engine();
    let values = [2, 2, 0, 2, 0, 2, 2, 2];
    let input = Columns::new(values.len()).column("x", Column::new(Values::I64(&values)));
    let output = graph.evaluate_columns(&input, traced()).await;
    let Some(Traced::Columns(batch)) = &output.traces else {
        panic!("column trace")
    };
    for row in [0, 1, 2, 7, 4, 0] {
        let failed = values[row] == 0;
        assert_eq!(output.errors[row].is_some(), failed);
        let expected = explicit(batch, row);
        inspect::record_columns();
        assert_eq!(batch.json(row).unwrap(), expected);
        let work = inspect::columns();
        if failed {
            assert_eq!(count(&work, "trace rows cached"), 0);
            assert_eq!(count(&work, "trace rows reused"), 0);
            let value: Value = serde_json::from_str(&expected).unwrap();
            assert_eq!(value["nodes"][1]["failed"], true);
            assert_eq!(value["nodes"].as_array().unwrap().len(), 2);
        }
    }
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
            assert_eq!(count(&log, "trace linked chain"), 0);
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
            assert_eq!(
                count(&events, "trace scalar request rows reused"),
                1,
                "{events:?}"
            );
            assert_eq!(count(&events, "trace materialized row"), 0, "{events:?}");
            assert_eq!(count(&events, "record row materialized"), 0, "{events:?}");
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
        inspect::record_columns();
        let plain = graph.evaluate_columns(&input, Default::default()).await;
        let untraced = inspect::columns();
        assert_eq!(count(&untraced, "trace compact table rows"), 0);
        assert_eq!(count(&untraced, "table cell ids"), 0);
        inspect::record_columns();
        let output = graph.evaluate_columns(&input, traced()).await;
        let issued = inspect::columns();
        let compact = policy == "first";
        assert_eq!(
            count(&issued, "trace compact table rows"),
            if compact { 48 } else { 0 }
        );
        assert_eq!(
            count(&issued, "table rule ids"),
            if compact { 0 } else { 48 }
        );
        assert_eq!(
            count(&issued, "table cell ids"),
            if compact { 0 } else { 48 }
        );
        assert_eq!(
            count(&issued, "trace fact slots"),
            if compact { 0 } else { 48 }
        );
        let Some(Traced::Columns(batch)) = &output.traces else {
            panic!("column trace")
        };
        for row in 0..3 {
            assert_eq!(output.row(row).to_value(), plain.row(row).to_value());
            if compact && row == 1 {
                let level = batch.recorded(row);
                let Fact::Items(items) = &level.records[1].fact else {
                    panic!("items")
                };
                assert_eq!(items.len(), 16);
                assert!(items[..8].iter().all(|item| matches!(item, Fact::Hit(0))));
                assert!(items[8..12].iter().all(|item| matches!(item, Fact::Hit(1))));
                assert!(items[12..].iter().all(|item| matches!(item, Fact::None)));
            }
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
async fn immutable_loop_sites_share_the_request_and_keep_each_actual_transition() {
    // A fresh sibling, a replacement of the input list, and a replacing
    // computation with a parent history read exercise distinct publishers.
    for (path, pass, fields, follow) in [
        ("out", true, vec![("b", "a ?? 0")], Some("len(out)")),
        (
            "items",
            true,
            vec![("w", "1")],
            Some("map(items, len(keys(#)))"),
        ),
        (
            "out",
            false,
            vec![
                ("x", "a * 2"),
                ("r", "$root.a"),
                ("g", "$nodes.input.g"),
                ("d", "$.x + 1"),
                ("k", "len(keys($root))"),
            ],
            None,
        ),
    ] {
        let expressions: Vec<_> = fields
            .into_iter()
            .map(|(key, value)| json!({"id":key,"key":key,"value":value}))
            .collect();
        let mut nodes = vec![
            json!({"type":"expressionNode","id":"each","name":"each","content":{
                "executionMode":"loop","inputField":"items","outputPath":path,
                "passThrough":pass,"expressions":expressions
            }}),
        ];
        if let Some(read) = follow {
            let mut node = expression("check", read);
            node["content"]["passThrough"] = json!(true);
            nodes.push(node);
        }
        let graph = Decision::from(chain(nodes)).compiled_engine();
        let items: Vec<_> = (0..24)
            .map(|i| {
                if pass && path == "out" && i % 3 == 0 {
                    json!({"a":null, "b":"old"})
                } else {
                    json!({"a":i, "b":false})
                }
            })
            .collect();
        let lists: [Variable; 2] = [json!(items).into(), json!([]).into()];
        let input = Columns::new(2)
            .column("items", Column::new(Values::Any(&lists)))
            .column("g", Column::new(Values::I64(&[9, 3])));
        let rows: Vec<_> = (0..2).map(|i| input.row(i).deep_clone()).collect();
        let expected = graph
            .interpreted()
            .evaluate_batch(&rows, Default::default())
            .await;
        let plain = graph.evaluate_columns(&input, Default::default()).await;
        inspect::record_columns();
        let output = graph.evaluate_columns(&input, traced()).await;
        let work = inspect::columns();
        assert!(
            output.errors.iter().all(Option::is_none),
            "{:?}",
            output.errors
        );
        assert_eq!(count(&work, "trace mapped inputs reused"), 2, "{work:?}");
        assert_eq!(count(&work, "trace event"), if pass { 8 } else { 6 });
        if pass && path == "out" {
            assert_eq!(count(&work, "trace request rows shared"), 2, "{work:?}");
            assert_eq!(
                count(&work, "trace record items frozen"),
                items.len(),
                "{work:?}"
            );
            assert_eq!(count(&work, "snapshot containers copied"), 0, "{work:?}");
            assert_eq!(count(&work, "trace containers copied"), 0, "{work:?}");
        }
        assert!(
            count(&work, "trace containers copied") <= 2 * (items.len() + 2),
            "{work:?}"
        );
        let Some(Traced::Columns(batch)) = &output.traces else {
            panic!("column trace")
        };
        for (row, result) in expected.iter().enumerate() {
            let want = result.as_ref().unwrap().result.to_value();
            assert_eq!(output.row(row).to_value(), want);
            assert_eq!(plain.row(row).to_value(), want);
        }
        let original = output.row(0).to_value();
        lists[0].as_array().unwrap().borrow()[0].dot_insert("a", json!([42]).into());
        lists[0].as_array().unwrap().borrow_mut().clear();
        output
            .row(0)
            .dot(path)
            .unwrap()
            .as_array()
            .unwrap()
            .borrow_mut()
            .clear();
        let mut level = batch.recorded(0);
        assert_eq!(level.records[1].input.to_value()["items"], json!(items));
        assert_eq!(level.records[1].output.to_value()[path], original[path]);
        // Price the identical events with independent before/after values.
        for record in &mut level.records {
            record.input = record.input.deep_clone();
            record.output = record.output.deep_clone();
        }
        let expected = explicit_level(batch, 0, &level);
        inspect::record_columns();
        let document = batch.document(0).unwrap();
        let encoded = inspect::columns();
        if pass && path == "out" {
            assert_eq!(
                count(&encoded, "trace request rows reused"),
                1,
                "{encoded:?}"
            );
            assert_eq!(
                count(&encoded, "record item objects"),
                items.len(),
                "{encoded:?}"
            );
        }
        assert_eq!(document.json(), expected);
        assert_eq!(batch.json(0).unwrap(), expected);
        assert_eq!(batch.json(1).unwrap(), explicit(batch, 1));
    }
}

#[tokio::test]
async fn mixed_loop_freezes_the_request_once_before_any_trace_reader() {
    let node = json!({"type":"expressionNode","id":"map","name":"map","content":{
        "executionMode":"loop","inputField":"payload","outputPath":"answers",
        "expressions":[{"id":"kind","key":"kind","value":"type(datum)"},
            {"id":"echo","key":"echo","value":"datum ?? 'none'"}]
    }});
    let graph = Decision::from(chain(vec![node])).compiled_engine();
    let lists: [Variable; 2] = [
        json!([{"datum":[1]}, {"datum":{"ok":false}}, {"datum":null}, {}]).into(),
        json!([{"datum":true}, {"datum":"plain"}]).into(),
    ];
    let input = Columns::new(2).column("payload", Column::new(Values::Any(&lists)));
    let plain = graph.evaluate_columns(&input, Default::default()).await;
    inspect::record_columns();
    let output = graph.evaluate_columns(&input, traced()).await;
    let log = inspect::columns();
    assert!(
        output.errors.iter().all(Option::is_none),
        "{:?}",
        output.errors
    );
    assert_eq!(count(&log, "trace event"), 6);
    assert_eq!(count(&log, "trace facts"), 6);
    assert_eq!(
        count(&log, "trace detached request rows shared"),
        2,
        "{log:?}"
    );
    assert_eq!(count(&log, "trace record items frozen"), 0);
    // Two arrays, six item objects and two nested containers. Each
    // nested container is detached once again for its result version.
    assert_eq!(count(&log, "snapshot containers copied"), 10, "{log:?}");
    assert_eq!(count(&log, "snapshot container slots copied"), 13);
    assert_eq!(
        count(&log, "trace shared mapped result fields"),
        1,
        "{log:?}"
    );
    assert_eq!(count(&log, "trace containers copied"), 2, "{log:?}");
    assert_eq!(count(&log, "trace frozen cells"), 6, "{log:?}");
    let Some(Traced::Columns(batch)) = &output.traces else {
        panic!("column trace")
    };
    for row in 0..2 {
        assert_eq!(output.row(row).to_value(), plain.row(row).to_value());
        let original = lists[row].to_value();
        let result = output.row(row).to_value();
        lists[row].as_array().unwrap().borrow()[0].dot_insert("datum", json!(99).into());
        lists[row].as_array().unwrap().borrow_mut().clear();
        let answers = output.row(row).dot("answers").unwrap();
        answers.as_array().unwrap().borrow_mut().clear();
        let mut level = batch.recorded(row);
        let crate::EvaluationTrace::Graph(script) = level.script_trace() else {
            panic!("script trace")
        };
        let exposed = script.get("map").unwrap().input.dot("payload").unwrap();
        exposed.as_array().unwrap().borrow_mut().clear();
        assert_eq!(level.records[1].input.to_value()["payload"], original);
        assert_eq!(level.records[1].output.to_value(), result);
        // Force the ordinary writer to compare separately owned records.
        for record in &mut level.records {
            record.input = record.input.deep_clone();
            record.output = record.output.deep_clone();
        }
        let expected = explicit_level(batch, row, &level);
        inspect::record_columns();
        assert_eq!(batch.document(row).unwrap().json(), expected);
        let encoded = inspect::columns();
        one_pass(&encoded, 3);
        assert_eq!(
            count(&encoded, "trace request rows reused"),
            1,
            "{encoded:?}"
        );
        assert_eq!(
            count(&encoded, "trace projected results"),
            2 * original.as_array().unwrap().len()
        );
        assert_eq!(count(&encoded, "trace materialized row"), 0, "{encoded:?}");
        assert_eq!(batch.json(row).unwrap(), expected);
    }
}

#[tokio::test]
async fn mapped_children_share_detached_requests_only_at_fresh_destinations() {
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "leaf",
        DecisionContent::Graph(chain(vec![expression("child", "(payload.x ?? 0) + 1")])),
    );
    let graph = Decision::from(chain(vec![mapped_call("leaf", "items")]))
        .with_loader(loader)
        .compiled_engine();
    // Reuse the linked call across a conflicting layout and back.
    for collision in [false, true, false] {
        let lists: [Variable; 3] = [
            json!([{"payload":{"x":3}},{"payload":{"x":4}}]).into(),
            json!([]).into(),
            json!([{"payload":{"x":1,"nested":[[]]}}, {"payload":null}]).into(),
        ];
        let mut input = Columns::new(3).column("items", Column::new(Values::Any(&lists)));
        if collision {
            input = input.column("answers", Column::new(Values::I64(&[1, 2, 3])));
        }
        let plain = graph.evaluate_columns(&input, Default::default()).await;
        inspect::record_columns();
        let output = graph.evaluate_columns(&input, traced()).await;
        let log = inspect::columns();
        assert!(
            output.errors.iter().all(Option::is_none),
            "{:?}",
            output.errors
        );
        assert_eq!(count(&log, "mapped root"), 3, "{log:?}");
        assert_eq!(
            count(&log, "trace detached request rows shared"),
            if collision { 0 } else { 3 },
            "{log:?}"
        );
        assert_eq!(count(&log, "trace graph argument rows"), 3);
        let Some(Traced::Columns(batch)) = &output.traces else {
            panic!("column trace")
        };
        for row in 0..3 {
            let expected = lists[row].to_value();
            assert_eq!(output.row(row).to_value(), plain.row(row).to_value());
            lists[row].as_array().unwrap().borrow_mut().clear();
            let mut level = batch.recorded(row);
            let crate::EvaluationTrace::Graph(script) = level.script_trace() else {
                panic!("script trace")
            };
            let exposed = script.get("map").unwrap().input.dot("items").unwrap();
            exposed.as_array().unwrap().borrow_mut().clear();
            assert_eq!(level.records[1].input.to_value()["items"], expected);
            assert_eq!(
                batch.requests.materialize_row(row).to_value()["items"],
                expected
            );
            // Compare prices and wire contents against independent snapshots.
            for record in &mut level.records {
                record.input = record.input.deep_clone();
                record.output = record.output.deep_clone();
            }
            let wire = explicit_level(batch, row, &level);
            assert_eq!(batch.document(row).unwrap().json(), wire);
            assert_eq!(batch.json(row).unwrap(), wire);
        }
    }
}

#[tokio::test]
async fn mapped_facts_share_only_intact_replacements_and_stay_private() {
    for (pass, key, fail) in [
        (false, "parts", false),
        (true, "parts", false),
        (false, "nested.parts", false),
        (false, "parts", true),
    ] {
        let value = if fail {
            "token == 'bad' ? 1 + {} : split(token, 'a')"
        } else {
            "split(token, 'a')"
        };
        let node = json!({"type":"expressionNode","id":"map","name":"map","content":{
            "executionMode":"loop","inputField":"payload","outputPath":"out","passThrough":pass,
            "expressions":[{"id":"parts","key":key,"value":value}]
        }});
        let graph = Decision::from(chain(vec![node])).compiled_engine();
        let lists: [Variable; 3] = [
            json!([{"token":"bad"}, {"token":"bad"}]).into(),
            json!([]).into(),
            json!([{"token":"hat"}]).into(),
        ];
        let input = Columns::new(3).column("payload", Column::new(Values::Any(&lists)));
        inspect::record_columns();
        let output = graph.evaluate_columns(&input, traced()).await;
        let log = inspect::columns();
        let shared = !pass && key == "parts" && !fail;
        assert_eq!(
            count(&log, "trace shared mapped result fields"),
            usize::from(shared),
            "{log:?}"
        );
        assert_eq!(output.errors[0].is_some(), fail, "{:?}", output.errors);
        assert!(output.errors[1..].iter().all(Option::is_none));
        let Some(Traced::Columns(batch)) = &output.traces else {
            panic!("column trace")
        };
        if shared {
            assert_eq!(count(&log, "trace facts"), 3);
            assert_eq!(count(&log, "trace frozen cells"), 3, "{log:?}");
            assert_eq!(count(&log, "trace containers copied"), 3);
            assert_eq!(count(&log, "trace rows isolated"), 2);
            let clear_parts = |value: &Variable| {
                let list = value.dot("out").unwrap().as_array().unwrap();
                let parts = list.borrow()[0].dot("parts").unwrap();
                parts.as_array().unwrap().borrow_mut().clear();
            };
            clear_parts(&output.row(0));
            lists[0].as_array().unwrap().borrow_mut().clear();
            let level = batch.recorded(0);
            let crate::EvaluationTrace::Graph(script) = level.script_trace() else {
                panic!("script trace")
            };
            clear_parts(&script.get("map").unwrap().output);
            assert_eq!(
                level.records[1].output.to_value()["out"][0]["parts"],
                json!(["b", "d"])
            );
        }
        for row in 0..3 {
            let mut level = batch.recorded(row);
            // Reprice against separate output handles. In particular,
            // an empty parent must keep its position and its empty list.
            if shared {
                for record in &mut level.records {
                    record.output = record.output.deep_clone();
                }
            }
            let expected = explicit_level(batch, row, &level);
            assert_eq!(batch.json(row).unwrap(), expected);
        }
    }
}

#[tokio::test]
async fn nonlinear_mapped_sites_keep_independent_request_and_event_handles() {
    let branch = |id: &str| {
        json!({"type":"expressionNode","id":id,"name":id,"content":{
            "executionMode":"loop","inputField":"payload","outputPath":id,
            "expressions":[{"id":"kind","key":"kind","value":"type(datum)"}]
        }})
    };
    let graph: GraphContent = serde_json::from_value(json!({
        "nodes":[{"type":"inputNode","id":"input","name":"input"},
                 branch("left"),branch("right"),{"type":"outputNode","id":"end","name":"end"}],
        "edges":[{"id":"0","sourceId":"input","targetId":"left"},
                 {"id":"1","sourceId":"input","targetId":"right"},
                 {"id":"2","sourceId":"left","targetId":"end"},
                 {"id":"3","sourceId":"right","targetId":"end"}]
    }))
    .unwrap();
    let graph = Decision::from(Arc::new(graph)).compiled_engine();
    let lists = [Variable::from(json!([{"datum": []}]))];
    let input = Columns::new(1).column("payload", Column::new(Values::Any(&lists)));
    inspect::record_columns();
    let output = graph.evaluate_columns(&input, traced()).await;
    let log = inspect::columns();
    assert!(output.errors[0].is_none(), "{:?}", output.errors);
    assert_eq!(count(&log, "trace detached request rows shared"), 0);
    assert_eq!(count(&log, "snapshot containers copied"), 3, "{log:?}");
    assert!(count(&log, "trace containers copied") >= 3, "{log:?}");
    let Some(Traced::Columns(batch)) = &output.traces else {
        panic!("column trace")
    };
    let request = batch.requests.materialize_row(0);
    let level = batch.recorded(0);
    let payload = |v: &Variable| v.dot("payload").unwrap().as_array().unwrap();
    assert!(!std::rc::Rc::ptr_eq(
        &payload(&request),
        &payload(&level.records[0].output)
    ));
    assert_eq!(batch.json(0).unwrap(), explicit_level(batch, 0, &level));
}

#[tokio::test]
async fn mapped_scalar_patches_prove_actual_items_and_keep_the_later_reference_pricer() {
    for (destination, write, read) in [
        ("out", ("b", "a ?? 0"), "len(out)"),
        ("items", ("w", "1"), "map(items, len(keys(#)))"),
    ] {
        let each = json!({"type":"expressionNode","id":"each","name":"each","content":{
            "executionMode":"loop","inputField":"items","outputPath":destination,
            "passThrough":true,"expressions":[{"id":"set","key":write.0,"value":write.1}]
        }});
        let mut next = expression("read", read);
        next["content"]["passThrough"] = json!(true);
        let graph = Decision::from(chain(vec![each, next])).compiled_engine();
        // Split insertion ranks, an equal old value, explicit nulls and
        // missing keys. The second list has different offsets and shapes.
        let items: [Variable; 2] = [
            json!([{"a":null,"b":"x"},{"a":null},{"b":"x"},{"a":4},{"a":2,"b":2},
                   {"a":1,"b":0},{},{"a":3.5},{"a":1}])
            .into(),
            json!([{"a":1,"c":true},{"b":null},{}]).into(),
        ];
        let widths: [Variable; 2] = [
            json!([3, 2, 2, 2, 3, 3, 1, 2, 2]).into(),
            json!([3, 2, 1]).into(),
        ];
        let columns = Columns::new(2)
            .column("items", Column::new(Values::Any(&items)))
            .column("widths", Column::new(Values::Any(&widths)));
        let output = graph.evaluate_columns(&columns, traced()).await;
        assert!(
            output.errors.iter().all(Option::is_none),
            "{:?}",
            output.errors
        );
        let Some(Traced::Columns(batch)) = &output.traces else {
            panic!("column trace")
        };
        for (row, len) in [9, 3].into_iter().enumerate() {
            let expected = explicit(batch, row);
            inspect::record_columns();
            let doc = batch.document(row).unwrap();
            let log = inspect::columns();
            assert_eq!(doc.json(), expected, "{destination} row {row}");
            assert_eq!(batch.json(row).unwrap(), expected);
            assert_eq!(
                count(&log, "trace verified record items")
                    + count(&log, "trace verified list items"),
                len,
                "{log:?}"
            );
            if destination == "out" {
                assert_eq!(count(&log, "trace explicit transitions"), 0, "{log:?}");
                assert_eq!(count(&log, "record item objects"), 0, "{log:?}");
                assert_eq!(count(&log, "list items materialized"), 0, "{log:?}");
            } else {
                assert_eq!(count(&log, "trace retained transitions"), 1, "{log:?}");
                assert_eq!(count(&log, "trace explicit transitions"), 2, "{log:?}");
                if row == 0 {
                    assert!(expected.contains("request/widths"), "{expected}");
                }
            }
        }
    }
}

#[tokio::test]
async fn dotted_scalar_overlays_keep_decimal_results_and_reuse_only_the_exact_input() {
    use rust_decimal::Decimal;

    let write = json!({"type":"expressionNode","id":"write","name":"write","content":{
        "passThrough":true,"expressions":[
            {"id":"rate","key":"o.rate","value":"1.10"},
            {"id":"net","key":"o.net","value":"o.net + 0"}
        ]
    }});
    let after = json!({"type":"expressionNode","id":"read","name":"read","content":{
        "passThrough":true,"expressions":[
            {"id":"equal","key":"equal","value":"o.rate == 1.1"},
            {"id":"value","key":"value","value":"string(o.net)"}
        ]
    }});
    let graph = Decision::from(chain(vec![write, after])).compiled_engine();
    let rate = [Decimal::new(11, 1); 24];
    let cold: Vec<i64> = (0..24).collect();
    for unique in [false, true] {
        let net: Vec<_> = cold
            .iter()
            .map(|&n| Decimal::new(if unique { n + 100 } else { 123 }, 2))
            .collect();
        let mut input = Columns::new(net.len());
        if unique {
            input = input.column("o.keep", Column::new(Values::I64(&cold)));
        }
        input = input
            .column("o.net", Column::new(Values::Dec(&net)))
            .column("o.rate", Column::new(Values::Dec(&rate)));
        if !unique {
            input = input.column("o.keep", Column::new(Values::I64(&cold)));
        }
        let answer = graph.evaluate_columns(&input, traced()).await;
        assert!(
            answer.errors.iter().all(Option::is_none),
            "{:?}",
            answer.errors
        );
        let Some(Traced::Columns(batch)) = &answer.traces else {
            panic!("column trace")
        };
        inspect::record_columns();
        let mut text = String::new();
        let ends = batch.write_all(&mut text);
        let log = inspect::columns();
        assert_eq!(
            count(&log, "trace request scalar fields bound"),
            3,
            "{log:?}"
        );
        assert_eq!(count(&log, "trace scalar request rows reused"), net.len());
        assert_eq!(count(&log, "trace published patch fields"), 2 * net.len());
        assert_eq!(count(&log, "trace verified patch fields"), 0);
        assert_eq!(count(&log, "trace materialized row"), 0, "{log:?}");
        assert_eq!(count(&log, "record row materialized"), 0, "{log:?}");
        assert_eq!(
            count(&log, "trace fragments reused"),
            if unique { 0 } else { net.len() - 1 }
        );
        let mut start = 0;
        for (row, end) in ends.into_iter().enumerate() {
            let expected = explicit(batch, row);
            assert_eq!(&text[start..end], expected);
            assert_eq!(batch.document(row).unwrap().json(), expected);
            start = end + 1;
        }
    }
}

#[tokio::test]
async fn wrapped_patches_inherit_only_the_exact_input_and_native_results() {
    use rust_decimal::Decimal;

    for (unique, path, pointer) in [(false, "o.p", "/o/p"), (true, "o/\".p~", "/o~1\"/p~0")] {
        let write = json!({"type":"expressionNode","id":"write","name":"write","content":{
            "passThrough":true,"outputPath":path,"expressions":[
                {"id":"date","key":"z","value":"d(x.s, 'Australia/Lord_Howe').tz('America/St_Johns')"},
                {"id":"amount","key":"a","value":"x.n + 0"},
                {"id":"label","key":"m","value":"x.label"}
            ]
        }});
        let graph = Decision::from(chain(vec![write])).compiled_engine();
        let net: Vec<_> = (0..24)
            .map(|n| Decimal::new(if unique { 110 + n } else { 110 }, 2))
            .collect();
        let dates = ["2024-02-29T12:34:56Z"; 24];
        let labels = ["a\"\\\nπ"; 24];
        let input = Columns::new(net.len())
            .column("x.n", Column::new(Values::Dec(&net)))
            .column("x.s", Column::new(Values::Strs(&dates)))
            .column("x.label", Column::new(Values::Strs(&labels)));
        let answer = graph.evaluate_columns(&input, traced()).await;
        assert!(
            answer.errors.iter().all(Option::is_none),
            "{:?}",
            answer.errors
        );
        let Some(Traced::Columns(batch)) = &answer.traces else {
            panic!("column trace")
        };
        inspect::record_columns();
        let mut text = String::new();
        let ends = batch.write_all(&mut text);
        let log = inspect::columns();
        assert_eq!(
            count(&log, "trace published patch fields"),
            3 * net.len(),
            "{log:?}"
        );
        assert_eq!(count(&log, "trace scalar request rows reused"), net.len());
        assert_eq!(count(&log, "trace materialized row"), 0, "{log:?}");
        assert_eq!(count(&log, "record row materialized"), 0, "{log:?}");
        assert_eq!(count(&log, "trace explicit transitions"), 0, "{log:?}");
        assert_eq!(
            count(&log, "trace fragments reused"),
            if unique { 0 } else { net.len() - 1 }
        );
        let mut start = 0;
        for (row, end) in ends.into_iter().enumerate() {
            let level = batch.recorded(row);
            let expected = explicit_level(batch, row, &level);
            assert_eq!(&text[start..end], expected);
            assert_eq!(batch.document(row).unwrap().json(), expected);
            assert_eq!(batch.json(row).unwrap(), expected);
            let decoded = unpacked(&expected);
            let event = &decoded["nodes"][1];
            assert_eq!(event["output"]["$from"], "input+results");
            assert_eq!(event["resultsAt"], pointer);
            let mut output = level.records[1].input.to_value();
            let (head, tail) = path.split_once('.').unwrap();
            output[head][tail] = event["results"].clone();
            assert!(super::native::veq(
                &Variable::from(output),
                &level.records[1].output
            ));
            start = end + 1;
        }
    }
}

#[tokio::test]
async fn fresh_wrapped_nulls_price_the_same_leaf_and_ancestor_edits_as_v1() {
    // A tie keeps separate leaf edits. One more byte in the prefix
    // makes the parent's replacement cheaper. V1 counts pointer escapes.
    let deep = format!("{}p", "o.".repeat(24));
    let deep_pointer = format!("{}/p", "/o".repeat(24));
    for (path, pointer, grouped) in [
        ("o", "/o", false),
        ("ab", "/ab", false),
        ("o.p", "/o/p", true),
        ("o/~.p", "/o~1~0/p", true),
        (deep.as_str(), deep_pointer.as_str(), true),
    ] {
        let node = json!({"id":"write","name":"write","type":"expressionNode","content":{
            "passThrough":true,"outputPath":path,"expressions":[
                {"id":"when","key":"z","value":"d(x.s).startOf('month')"},
                {"id":"bad","key":"a","value":"d(x.s).set('m', 60).diff(d(x.s), 'qtr')"}
            ]
        }});
        let graph = Decision::from(chain(vec![node])).compiled_engine();
        let dates = ["2024-01-31T12:00:00+05:30"; 16];
        let input = Columns::new(dates.len()).column("x.s", Column::new(Values::Strs(&dates)));
        let answer = graph.evaluate_columns(&input, traced()).await;
        assert!(
            answer.errors.iter().all(Option::is_none),
            "{:?}",
            answer.errors
        );
        let Some(Traced::Columns(batch)) = &answer.traces else {
            panic!("column trace")
        };
        inspect::record_columns();
        let mut text = String::new();
        batch.write_all(&mut text);
        let log = inspect::columns();
        one_pass(&log, dates.len() * 3);
        assert_eq!(count(&log, "trace fact reads"), dates.len());
        assert_eq!(count(&log, "trace wrapped entries checked"), 1);
        assert_eq!(
            count(&log, "trace added result subtrees priced"),
            1,
            "{log:?}"
        );
        assert_eq!(count(&log, "trace fragments reused"), dates.len() - 1);
        assert_eq!(count(&log, "record row materialized"), 0, "{log:?}");
        assert_eq!(count(&log, "trace materialized row"), 0, "{log:?}");
        for (row, line) in text.lines().enumerate() {
            let level = batch.recorded(row);
            assert_eq!(line, explicit_level(batch, row, &level), "{path} {row}");
            assert_eq!(batch.document(row).unwrap().json(), line);
            let wire = unpacked(line);
            let event = &wire["nodes"][1];
            assert_eq!(event["resultsAt"], pointer);
            assert_eq!(event["results"].get("a"), Some(&Value::Null));
            assert_eq!(event["output"]["$from"], "input");
            let sets = event["output"]["$set"].as_object().unwrap();
            if grouped {
                assert_eq!(sets.len(), 1);
                assert_eq!(sets[pointer], event["results"]);
            } else {
                assert_eq!(sets.len(), 2);
                assert_eq!(sets.get(&format!("{pointer}/a")), Some(&Value::Null));
            }
            let mut decoded = level.records[1].input.to_value();
            for (ptr, value) in sets {
                let mut cursor = &mut decoded;
                for part in ptr.split('/').skip(1) {
                    let name = part.replace("~1", "/").replace("~0", "~");
                    cursor = &mut cursor[name.as_str()];
                }
                *cursor = value.clone();
            }
            assert_eq!(decoded, level.records[1].output.to_value());
        }
    }
}

#[tokio::test]
async fn wrapped_patches_reject_non_scalar_requests_before_opening_the_stream() {
    let mut node = expression("write", "a");
    node["content"]["passThrough"] = json!(true);
    node["content"]["outputPath"] = json!("0.1");
    let graph = Decision::from(chain(vec![node])).compiled_engine();
    let lists: [Variable; 2] = [json!([1, 2]).into(), json!([]).into()];
    let input = Columns::new(2)
        .column("a", Column::with_validity(Values::I64(&[1, 2]), &[1], 0))
        .column("l", Column::new(Values::Any(&lists)));
    let answer = graph.evaluate_columns(&input, traced()).await;
    let Some(Traced::Columns(batch)) = &answer.traces else {
        panic!("column trace")
    };
    for row in 0..input.rows {
        let expected = explicit(batch, row);
        inspect::record_columns();
        assert_eq!(batch.json(row).unwrap(), expected);
        let log = inspect::columns();
        assert_eq!(count(&log, "trace cursor lookups"), 0, "{log:?}");
        assert_eq!(count(&log, "trace event reads"), 3);
        assert_eq!(count(&log, "trace fact reads"), 1);
        assert_eq!(
            count(&log, "trace wrapped entries checked"),
            usize::from(row == 0)
        );
        assert_eq!(count(&log, "trace wrapped prefix fields checked"), 0);
        assert_eq!(count(&log, "trace explicit transitions"), 3);
    }
}

#[tokio::test]
async fn wrapped_patches_leave_receivers_and_opaque_values_to_the_edit_pricer() {
    for (key, value) in [
        ("o.p.other", "1"),
        ("o.p.v", "1"),
        ("o", "1"),
        ("o.p.v", "null"),
        ("other", "payload"),
    ] {
        let mut node = expression("write", value);
        node["content"]["passThrough"] = json!(true);
        node["content"]["outputPath"] = json!("o.p");
        node["content"]["expressions"][0]["key"] = json!("v");
        let graph = Decision::from(chain(vec![node])).compiled_engine();
        let payload: [Variable; 2] = [json!({"a":[1]}).into(), json!({"a":null}).into()];
        let mut input = Columns::new(2)
            .column(key, Column::with_validity(Values::I64(&[1, 3]), &[1], 0))
            .column("keep", Column::new(Values::I64(&[4, 8])));
        if value == "payload" {
            input = input.column("payload", Column::new(Values::Any(&payload)));
        }
        let answer = graph.evaluate_columns(&input, traced()).await;
        let Some(Traced::Columns(batch)) = &answer.traces else {
            panic!("column trace")
        };
        payload[0].dot_insert("a", json!([99]).into());
        for row in 0..2 {
            let level = batch.recorded(row);
            if value == "payload" && row == 0 {
                let frozen = level.records[1].output.to_value();
                assert_eq!(frozen["payload"]["a"], json!([1]));
                assert_eq!(frozen["o"]["p"]["v"]["a"], json!([1]));
            }
            let expected = explicit_level(batch, row, &level);
            inspect::record_columns();
            assert_eq!(batch.json(row).unwrap(), expected, "{key} {value} {row}");
            let log = inspect::columns();
            assert_eq!(count(&log, "trace event reads"), 3, "{log:?}");
            assert_eq!(count(&log, "trace fact reads"), 1);
            assert_eq!(count(&log, "trace published patch fields"), 0, "{log:?}");
            assert_eq!(count(&log, "trace explicit transitions"), 3, "{log:?}");
        }
    }
}

#[tokio::test]
async fn dotted_patches_require_a_live_receiver_and_a_non_null_write() {
    for (key, value) in [("o.v", "1"), ("o", "1"), ("o.v", "null")] {
        let mut node = expression("write", value);
        node["content"]["passThrough"] = json!(true);
        node["content"]["expressions"][0]["key"] = json!("o.v");
        let graph = Decision::from(chain(vec![node])).compiled_engine();
        let input = Columns::new(2)
            .column(key, Column::with_validity(Values::I64(&[5, 7]), &[1], 0))
            .column("x", Column::new(Values::I64(&[4, 8])));
        let answer = graph.evaluate_columns(&input, traced()).await;
        let Some(Traced::Columns(batch)) = &answer.traces else {
            panic!("column trace")
        };
        for row in 0..2 {
            let expected = explicit(batch, row);
            inspect::record_columns();
            assert_eq!(batch.json(row).unwrap(), expected);
            let log = inspect::columns();
            let admitted = key == "o.v" && row == 0 && value == "1";
            assert_eq!(
                count(&log, "trace published patch fields"),
                usize::from(admitted),
                "{key} {value} {row} {log:?}"
            );
            if !admitted {
                assert!(count(&log, "trace explicit transitions") > 0, "{log:?}");
            }
        }
    }
}

#[tokio::test]
async fn direct_and_mapped_dotted_patches_keep_unchanged_members_and_wire_order() {
    let nested: [Variable; 2] = [
        json!({"k":1.5,"l":[1],"old":null}).into(),
        json!({"k":2,"l":[2,3],"old":"x"}).into(),
    ];
    let lists: [Variable; 2] = [
        json!([{"o":nested[0].to_value(),"s":"two"},{"o":nested[1].to_value(),"s":"one"}]).into(),
        json!([{"o":nested[1].to_value(),"s":"other"}]).into(),
    ];
    for mapped in [false, true] {
        let mut node = json!({"type":"expressionNode","id":"write","name":"write","content":{
            "passThrough":true,"expressions":[
                {"id":"save","key":"n","value":"o.k"},
                {"id":"write","key":"o.k","value":"o.k + 1"}
            ]
        }});
        let columns = if mapped {
            node["content"]["executionMode"] = json!("loop");
            node["content"]["inputField"] = json!("v");
            node["content"]["outputPath"] = json!("out");
            Columns::new(2).column("v", Column::new(Values::Any(&lists)))
        } else {
            Columns::new(2).column("o", Column::new(Values::Any(&nested)))
        };
        let graph = Decision::from(chain(vec![node])).compiled_engine();
        let output = graph.evaluate_columns(&columns, traced()).await;
        assert!(
            output.errors.iter().all(Option::is_none),
            "{:?}",
            output.errors
        );
        let Some(Traced::Columns(batch)) = &output.traces else {
            panic!("column trace")
        };
        for row in 0..2 {
            let expected = explicit(batch, row);
            inspect::record_columns();
            let doc = batch.document(row).unwrap();
            let log = inspect::columns();
            assert_eq!(doc.json(), expected, "{mapped} row {row}");
            assert_eq!(count(&log, "trace published patch fields"), 0);
            if !mapped {
                assert_eq!(count(&log, "trace verified patch fields"), 2);
            }
            assert_eq!(
                count(&log, "trace projected results"),
                if mapped { 2 * (2 - row) } else { 2 },
                "{log:?}"
            );
            assert_eq!(count(&log, "trace explicit transitions"), 0, "{log:?}");
        }
    }
}

#[tokio::test]
async fn mixed_items_and_null_writes_keep_the_general_item_pricer() {
    for (write, other) in [("1", json!([2, {"a":1}])), ("null", json!([{"b":0}]))] {
        let each = json!({"type":"expressionNode","id":"each","name":"each","content":{
            "executionMode":"loop","inputField":"items","outputPath":"items",
            "passThrough":true,"expressions":[{"id":"b","key":"b","value":write}]
        }});
        let graph = Decision::from(chain(vec![each])).compiled_engine();
        let items: [Variable; 2] = [json!([{"a":null,"b":true},{"a":1}]).into(), other.into()];
        let columns = Columns::new(2).column("items", Column::new(Values::Any(&items)));
        inspect::record_columns();
        let output = graph.evaluate_columns(&columns, traced()).await;
        let issued = inspect::columns();
        assert_eq!(
            count(&issued, "trace compact patch items"),
            if write == "1" { 4 } else { 3 }
        );
        assert_eq!(
            count(&issued, "trace patch mask words"),
            usize::from(write == "1")
        );
        assert!(
            output.errors.iter().all(Option::is_none),
            "{:?}",
            output.errors
        );
        let Some(Traced::Columns(batch)) = &output.traces else {
            panic!("column trace")
        };
        inspect::record_columns();
        assert_eq!(batch.mixed().iter().any(|&mixed| mixed), write == "1");
        assert_eq!(count(&inspect::columns(), "trace fact reads"), 0);
        for row in 0..2 {
            let expected = explicit(batch, row);
            inspect::record_columns();
            let doc = batch.document(row).unwrap();
            let log = inspect::columns();
            assert_eq!(count(&log, "trace projected results"), 0, "{log:?}");
            assert_eq!(count(&log, "trace explicit transitions"), 3, "{log:?}");
            assert_eq!(doc.json(), expected);
        }
    }
}

#[tokio::test]
async fn a_live_loop_receiver_is_sampled_before_and_after_the_write() {
    let each = json!({"type":"expressionNode","id":"each","name":"each","content":{
        "executionMode":"loop","inputField":"items","outputPath":"out","passThrough":true,
        "expressions":[{"id":"write","key":"after","value":"v = base; v.rate = step; v.rate"}]
    }});
    let graph = Decision::from(chain(vec![each])).compiled_engine();
    let items = [Variable::from(json!([{"base":{"rate":1},"step":8}]))];
    let input = Columns::new(1).column("items", Column::new(Values::Any(&items)));
    inspect::record_columns();
    let output = graph.evaluate_columns(&input, traced()).await;
    assert_eq!(count(&inspect::columns(), "trace mapped inputs reused"), 0);
    let Some(Traced::Columns(batch)) = &output.traces else {
        panic!("column trace")
    };
    let level = batch.recorded(0);
    assert_eq!(
        level.records[1].input.to_value()["items"][0]["base"]["rate"],
        1
    );
    assert_eq!(level.records[1].output.to_value()["out"][0]["after"], 8);
    assert_eq!(items[0].to_value()[0]["base"]["rate"], 1);
    assert_eq!(batch.json(0).unwrap(), explicit_level(batch, 0, &level));
}

#[tokio::test]
async fn nested_replacing_loops_collect_the_frozen_child_once_and_keep_leaf_results_packed() {
    for patch in [false, true] {
        let loader = Arc::new(MemoryLoader::default());
        loader.add(
            "leaf",
            DecisionContent::Graph(chain(vec![expression("calc", "x * 2")])),
        );
        loader.add(
            "middle",
            DecisionContent::Graph(chain(vec![mapped_call("leaf", "items")])),
        );
        let mut outer = mapped_call("middle", "groups");
        outer["content"]["passThrough"] = json!(patch);
        let graph = Decision::from(chain(vec![outer]))
            .with_loader(loader)
            .compiled_engine();
        let groups: [Variable; 2] = [
            json!([{"items":[{"x":1},{"x":2}]},{"items":[]}]).into(),
            json!([{"items":[{"x":7}]}]).into(),
        ];
        let input = Columns::new(2).column("groups", Column::new(Values::Any(&groups)));
        inspect::record_columns();
        let output = graph.evaluate_columns(&input, traced()).await;
        let log = inspect::columns();
        assert!(
            output.errors.iter().all(Option::is_none),
            "{:?}",
            output.errors
        );
        assert_eq!(
            count(&log, "trace collected items"),
            if patch { 0 } else { 3 },
            "{log:?}"
        );
        assert_eq!(count(&log, "trace event"), 24);
        let Some(Traced::Columns(batch)) = &output.traces else {
            panic!("column trace")
        };
        let value = output.row(0).to_value();
        assert_eq!(value["answers"][0]["answers"], json!([{"x":2},{"x":4}]));
        assert_eq!(value["answers"][1]["answers"], json!([]));
        assert_eq!(value["answers"][0].get("items").is_some(), patch);
        assert_eq!(
            output.row(1).to_value()["answers"][0]["answers"],
            json!([{"x":14}])
        );
        for row in [1, 0] {
            let expected = explicit(batch, row);
            inspect::record_columns();
            let document = batch.document(row).unwrap();
            let work = inspect::columns();
            assert_eq!(document.json(), expected);
            if !patch {
                assert_eq!(
                    count(&work, "trace ending records reused"),
                    2 - row,
                    "{work:?}"
                );
            }
        }
    }
}

fn returned_expression(width: usize) -> Value {
    let fields: Vec<_> = (0..width)
        .rev()
        .map(|n| {
            let key = format!("k{n:02}");
            json!({"id":key,"key":key,"value":format!("x * 2 + y + {n}")})
        })
        .collect();
    json!({"id":"calc","name":"calc","type":"expressionNode","content":{"expressions":fields}})
}

fn one_pass(log: &[ColumnEvent], events: usize) {
    assert_eq!(count(log, "trace linked chain"), events, "{log:?}");
    assert_eq!(count(log, "trace event reads"), events, "{log:?}");
    assert_eq!(count(log, "trace cursor lookups"), 0, "{log:?}");
}

#[tokio::test]
async fn nested_collect_publishes_the_frozen_results_without_rebuilding_the_patch() {
    let table = json!({"id":"pick","name":"pick","type":"decisionTableNode","content":{
        "hitPolicy":"collect","passThrough":true,"outputPath":"res",
        "inputs":[{"id":"a","field":"a"}],
        "outputs":[{"id":"k","field":"k"},{"id":"n","field":"n"}],
        "rules":[{"a":"> 0","k":"'first'","n":"1"},{"a":"","k":"'base'","n":"100"}]
    }});
    let read = json!({"id":"read","name":"read","type":"expressionNode","content":{
        "passThrough":true,"expressions":[
            {"id":"ln","key":"ln","value":"len(res ?? [])"},
            {"id":"ks","key":"ks","value":"map(res ?? [], #.k)"},
            {"id":"sm","key":"sm","value":"sum(map(res ?? [], #.n))"},
            {"id":"mix","key":"mix","value":"s + (len(res ?? []) > 1 ? 'many' : 'few')"}
        ]
    }});
    let loader = Arc::new(MemoryLoader::default());
    loader.add("body", DecisionContent::Graph(chain(vec![table, read])));
    let decision = Decision::from(chain(vec![mapped_call("body", "items")]))
        .with_loader(loader)
        .compiled_engine();
    let items: Vec<_> = (0..20).map(|a| json!({"a":a % 3,"s":"x"})).collect();
    let data: [Variable; 1] = [json!(items).into()];
    let columns = Columns::new(1).column("items", Column::new(Values::Any(&data)));
    let output = decision.evaluate_columns(&columns, traced()).await;
    assert!(output.errors[0].is_none(), "{:?}", output.errors);
    let Some(Traced::Columns(batch)) = &output.traces else {
        panic!("column trace")
    };
    let expected = explicit(batch, 0);
    inspect::record_columns();
    let doc = batch.document(0).unwrap();
    let log = inspect::columns();
    one_pass(&log, 3 + 4 * items.len());
    assert_eq!(count(&log, "trace detached results"), 4 * items.len());
    assert_eq!(
        count(&log, "trace frozen result publications"),
        items.len(),
        "{log:?}"
    );
    assert!(
        count(&log, "trace materialized row") <= 3 + 2 * items.len(),
        "{log:?}"
    );
    assert_eq!(doc.json(), expected);
    assert_eq!(batch.json(0).unwrap(), expected);
}

#[tokio::test]
async fn mapped_dotted_patches_skip_unusable_chains_only_on_reached_calls() {
    let update = json!({"id":"write","name":"write","type":"expressionNode","content":{
        "passThrough":true,"expressions":[
            {"id":"n","key":"n","value":"o.k"},
            {"id":"k","key":"o.k","value":"o.k + 1"},
            {"id":"l","key":"o.l","value":"len(o.l)"}
        ]
    }});
    let relay = json!({"id":"relay","name":"relay","type":"decisionNode",
        "content":{"key":"child"}});
    let loader = Arc::new(MemoryLoader::default());
    loader.add("child", DecisionContent::Graph(chain(vec![update])));
    loader.add("body", DecisionContent::Graph(chain(vec![relay])));
    let data: [Variable; 2] = [
        json!([{"o":{"k":1,"l":[1]}},{"o":{"k":2,"l":[2,3]}}]).into(),
        json!([]).into(),
    ];
    let columns = Columns::new(2).column("items", Column::new(Values::Any(&data)));
    for (key, destination, per_item) in [("child", "items", 3), ("body", "out", 6)] {
        let mut call = mapped_call(key, "items");
        call["content"]["outputPath"] = json!(destination);
        let decision = Decision::from(chain(vec![call]))
            .with_loader(loader.clone())
            .compiled_engine();
        let output = decision.evaluate_columns(&columns, traced()).await;
        assert!(
            output.errors.iter().all(Option::is_none),
            "{:?}",
            output.errors
        );
        let Some(Traced::Columns(batch)) = &output.traces else {
            panic!("column trace")
        };
        for row in 0..2 {
            let expected = explicit(batch, row);
            inspect::record_columns();
            let doc = batch.document(row).unwrap();
            let log = inspect::columns();
            if row == 0 {
                assert_eq!(count(&log, "trace mapped admission probes"), 1, "{log:?}");
                assert_eq!(
                    count(&log, "trace event reads"),
                    3 + 2 * per_item,
                    "{log:?}"
                );
                assert_eq!(count(&log, "trace explicit transitions"), 3 + 2 * per_item);
            } else {
                one_pass(&log, 3);
            }
            assert_eq!(doc.json(), expected);
        }
    }
}

#[tokio::test]
async fn mapped_barriers_probe_every_blocked_call_in_execution_order() {
    let loader = Arc::new(MemoryLoader::default());
    for (key, value) in [("child", "k + 1"), ("other", "k + 2")] {
        let mut write = expression("write", value);
        write["content"]["passThrough"] = json!(true);
        write["content"]["expressions"][0]["key"] = json!("o.k");
        loader.add(key, DecisionContent::Graph(chain(vec![write])));
    }
    let call = |key: &str, field: &str, path: &str, pass: bool| {
        json!({"id":path,"name":path,"type":"decisionNode","content":{
            "key":key,"executionMode":"loop","inputField":field,
            "outputPath":path,"passThrough":pass
        }})
    };
    let left: [Variable; 4] = [
        json!([]).into(),
        json!([{"k":1}]).into(),
        json!([]).into(),
        json!([{"k":3}]).into(),
    ];
    let right: [Variable; 4] = [
        json!([]).into(),
        json!([]).into(),
        json!([{"k":2}]).into(),
        json!([{"k":4}]).into(),
    ];
    let columns = Columns::new(4)
        .column("left", Column::new(Values::Any(&left)))
        .column("right", Column::new(Values::Any(&right)));
    for second in ["child", "other"] {
        let decision = Decision::from(chain(vec![
            call("child", "left", "first", true),
            call(second, "right", "second", false),
        ]))
        .with_loader(loader.clone())
        .compiled_engine();
        let output = decision.evaluate_columns(&columns, traced()).await;
        assert!(
            output.errors.iter().all(Option::is_none),
            "{:?}",
            output.errors
        );
        let Some(Traced::Columns(batch)) = &output.traces else {
            panic!("column trace")
        };
        for (row, (probes, items)) in [(2, 0), (1, 1), (2, 1), (1, 2)].into_iter().enumerate() {
            let expected = explicit(batch, row);
            inspect::record_columns();
            let doc = batch.document(row).unwrap();
            let log = inspect::columns();
            assert_eq!(
                count(&log, "trace mapped admission probes"),
                probes,
                "{log:?}"
            );
            if items == 0 {
                one_pass(&log, 4);
            } else {
                let events = 4 + 3 * items;
                assert_eq!(count(&log, "trace event reads"), events, "{log:?}");
                assert_eq!(count(&log, "trace explicit transitions"), events);
            }
            assert_eq!(doc.json(), expected, "{second}, row {row}");
        }
    }
}

#[tokio::test]
async fn short_literals_null_deletions_collisions_and_wide_arrays_keep_the_pricer() {
    for (name, value) in [
        ("x", "2"),
        ("a_long_enough_result", "null"),
        ("already_an_object", "{extra: 2}"),
        ("a_long_enough_result", "wide"),
    ] {
        let mut read = expression("read", value);
        read["content"]["passThrough"] = json!(true);
        read["content"]["expressions"][0]["key"] = json!(name);
        let loader = Arc::new(MemoryLoader::default());
        loader.add("body", DecisionContent::Graph(chain(vec![read])));
        let call = json!({"id":"call","name":"call","type":"decisionNode",
            "content":{"key":"body","outputPath":"result"}});
        let decision = Decision::from(chain(vec![call]))
            .with_loader(loader)
            .compiled_engine();
        let wide: [Variable; 1] = [json!([1, 2, 3, 4, 5, 6, 7, 8]).into()];
        let mut columns = Columns::new(1).column("v", Column::new(Values::I64(&[1])));
        if name == "already_an_object" {
            columns = columns.column("already_an_object.keep", Column::new(Values::I64(&[1])));
        } else if value == "wide" {
            columns = columns.column("wide", Column::new(Values::Any(&wide)));
        }
        let output = decision.evaluate_columns(&columns, traced()).await;
        assert!(output.errors[0].is_none(), "{:?}", output.errors);
        let Some(Traced::Columns(batch)) = &output.traces else {
            panic!("column trace")
        };
        let expected = explicit(batch, 0);
        inspect::record_columns();
        let doc = batch.document(0).unwrap();
        assert_eq!(
            count(&inspect::columns(), "trace frozen result publications"),
            0
        );
        assert_eq!(doc.json(), expected, "{name} = {value}");
    }
}

#[tokio::test]
async fn repeated_calls_stream_actual_sites_once_in_execution_order() {
    let leaf = json!({"id":"calc","name":"calc","type":"expressionNode","content":{
        "expressions":[{"id":"x","key":"x","value":"x * 2 + y"},
                       {"id":"y","key":"y","value":"y"}]
    }});
    let loader = Arc::new(MemoryLoader::default());
    loader.add("leaf", DecisionContent::Graph(chain(vec![leaf])));
    let mut nodes = vec![json!({"type":"outputNode","id":"out","name":"out"})];
    let mut edges = Vec::new();
    let mut from = String::from("in");
    for i in 0..4 {
        let id = format!("call{i}");
        nodes.push(json!({"type":"decisionNode","id":id,"name":id,"content":{"key":"leaf"}}));
        edges.push(json!({"id":id,"sourceId":from,"targetId":id}));
        from = id;
    }
    nodes.push(json!({"type":"inputNode","id":"in","name":"in"}));
    edges.push(json!({"id":"last","sourceId":from,"targetId":"out"}));
    let graph: GraphContent = serde_json::from_value(json!({"nodes":nodes,"edges":edges})).unwrap();
    let decision = Decision::from(Arc::new(graph))
        .with_loader(loader)
        .compiled_engine();
    let columns = Columns::new(2)
        .column("x", Column::new(Values::I64(&[1, 4])))
        .column("y", Column::new(Values::I64(&[3, 7])));
    let out = decision.evaluate_columns(&columns, traced()).await;
    assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
    let Some(Traced::Columns(batch)) = &out.traces else {
        panic!("column trace")
    };
    for row in 0..2 {
        let expected = explicit(batch, row);
        inspect::record_columns();
        let doc = batch.document(row).unwrap();
        assert_eq!(doc.json(), expected);
        let log = inspect::columns();
        one_pass(&log, 6 + 4 * 3);
        assert_eq!(count(&log, "trace fact reads"), 8, "{log:?}");
        assert_eq!(count(&log, "trace projected calls"), 4);
        // Only the parent has a long path. All four complete child
        // tails and their caller slots fit without separate vectors.
        assert_eq!(count(&log, "trace inline projection buffers"), 4);
        assert_eq!(count(&log, "trace projection heap slots"), 5);
        assert_eq!(count(&log, "trace inline call slots"), 4);
        assert_eq!(count(&log, "trace encoded children"), 4);
        assert_eq!(count(&log, "trace scalar child entries inherited"), 4);
        assert_eq!(count(&log, "trace scalar overlap returns"), 4);
        assert_eq!(count(&log, "trace scalar returns shared"), 4);
        assert_eq!(count(&log, "trace materialized row"), 0, "{log:?}");
        assert_eq!(count(&log, "record row materialized"), 0, "{log:?}");
    }
}

#[tokio::test]
async fn scalar_return_uses_the_terminal_and_prices_escaped_text_in_bytes() {
    let steps = (0..4)
        .map(|i| {
            let name = format!("step{i}");
            json!({"id":name,"name":name,"type":"expressionNode","content":{"expressions":[
                {"id":"y","key":"y","value":"y"},{"id":"x","key":"x","value":"x * 2"}
            ]}})
        })
        .collect();
    let loader = Arc::new(MemoryLoader::default());
    loader.add("leaf", DecisionContent::Graph(chain(steps)));
    let decision = Decision::from(chain(vec![json!({"id":"call","name":"call",
        "type":"decisionNode","content":{"key":"leaf"}})]))
    .with_loader(loader)
    .compiled_engine();
    let input = Columns::new(5)
        .column("x", Column::new(Values::I64(&[0, 1, 2, 3, 4])))
        .column(
            "y",
            Column::new(Values::Strs(&["unchanged", "ab", "a\n", "ab\n", "😊"])),
        );
    let out = decision.evaluate_columns(&input, traced()).await;
    assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
    let Some(Traced::Columns(batch)) = &out.traces else {
        panic!("column trace")
    };
    for row in 0..input.rows {
        let expected = explicit(batch, row);
        let decoded = unpacked(&expected);
        let call = &decoded["nodes"][1];
        match row {
            0 => assert!(call.get("output").is_none(), "{expected}"),
            1 | 2 => assert_eq!(call["output"]["x"], 16 * row, "{expected}"),
            _ => assert_eq!(call["output"]["$set"]["/x"], 16 * row, "{expected}"),
        }
        inspect::record_columns();
        assert_eq!(batch.document(row).unwrap().json(), expected);
        let log = inspect::columns();
        one_pass(&log, 9);
        assert_eq!(count(&log, "trace fact reads"), 5);
        // Here the parent is short and the child contains four edits.
        assert_eq!(count(&log, "trace inline projection buffers"), 1);
        assert_eq!(count(&log, "trace projection heap slots"), 5);
        assert_eq!(count(&log, "trace inline call slots"), 1);
        assert_eq!(count(&log, "trace encoded children"), 1);
        assert_eq!(
            count(&log, "trace scalar overlap returns"),
            usize::from(row < 3)
        );
        if row < 3 {
            assert_eq!(count(&log, "trace materialized row"), 0, "{log:?}");
            assert_eq!(count(&log, "record row materialized"), 0, "{log:?}");
        }
    }
}

#[tokio::test]
async fn consecutive_returns_compare_the_preceding_call_by_name() {
    let loader = Arc::new(MemoryLoader::default());
    let mut calls = Vec::new();
    for (name, fields) in [
        ("first", [("x", "x + 1"), ("y", "y + 1")]),
        ("second", [("y", "y"), ("x", "x + 1")]),
    ] {
        let expressions = fields.map(|(key, value)| json!({"id":key,"key":key,"value":value}));
        let calc = json!({"id":"calc","name":"calc","type":"expressionNode",
            "content":{"expressions":expressions}});
        loader.add(name, DecisionContent::Graph(chain(vec![calc])));
        calls.push(json!({"id":name,"name":name,"type":"decisionNode","content":{"key":name}}));
    }
    let decision = Decision::from(chain(calls))
        .with_loader(loader)
        .compiled_engine();
    let input = Columns::new(2)
        .column("x", Column::new(Values::I64(&[1, 2])))
        .column("y", Column::new(Values::I64(&[9998, 99999])));
    let out = decision.evaluate_columns(&input, traced()).await;
    assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
    let Some(Traced::Columns(batch)) = &out.traces else {
        panic!("column trace")
    };
    for row in 0..2 {
        let expected = explicit(batch, row);
        let decoded = unpacked(&expected);
        let second = &decoded["nodes"][2]["output"];
        if row == 0 {
            assert_eq!(second, &json!({"y":9999,"x":3}));
        } else {
            assert_eq!(second, &json!({"$set":{"/x":4}}));
        }
        inspect::record_columns();
        assert_eq!(batch.document(row).unwrap().json(), expected);
        let log = inspect::columns();
        one_pass(&log, 10);
        assert_eq!(count(&log, "trace scalar child entries inherited"), 2);
        assert_eq!(count(&log, "trace scalar overlap returns"), 2 - row);
        if row == 0 {
            assert_eq!(count(&log, "trace materialized row"), 0, "{log:?}");
            assert_eq!(count(&log, "record row materialized"), 0, "{log:?}");
        }
    }
}

#[tokio::test]
async fn direct_scalar_calls_bind_wide_input_once_without_reconstructing_rows() {
    use crate::decision_graph::graph::EvaluationTrace;

    let loader = Arc::new(MemoryLoader::default());
    let expression = returned_expression(1);
    loader.add(
        "leaf",
        DecisionContent::Graph(chain(vec![expression.clone()])),
    );
    let call = |key: &str| {
        json!({"id":"call","name":"call","type":"decisionNode",
        "content":{"key":key}})
    };
    loader.add("relay", DecisionContent::Graph(chain(vec![call("leaf")])));
    let cold: Vec<_> = (0..64).map(|n| format!("cold{n}")).collect();
    let x: Vec<i64> = (0..16).collect();
    let mut input = Columns::new(x.len())
        .column("x", Column::new(Values::I64(&x)))
        .column("y", Column::new(Values::I64(&x)));
    for name in &cold {
        input = input.column(name, Column::new(Values::I64(&x)));
    }
    let rows: Vec<_> = (0..input.rows).map(|i| input.row(i)).collect();
    for (depth, node) in [(0, expression), (1, call("leaf")), (2, call("relay"))] {
        let decision = Decision::from(chain(vec![node]))
            .with_loader(loader.clone())
            .compiled_engine();
        inspect::record_columns();
        let out = decision.evaluate_columns(&input, traced()).await;
        let Some(Traced::Columns(batch)) = &out.traces else {
            panic!("column trace")
        };
        let mut text = String::new();
        batch.write_all(&mut text);
        let log = inspect::columns();
        let calls = depth * input.rows;
        let events = 3 * (depth + 1) * input.rows;
        one_pass(&log, events);
        assert_eq!(count(&log, "trace event"), events);
        assert_eq!(count(&log, "trace request scalar fields bound"), 66);
        assert_eq!(
            count(&log, "trace scalar child entries inherited"),
            calls,
            "{log:?}"
        );
        assert_eq!(
            count(&log, "trace scalar returns bound by name"),
            calls,
            "{log:?}"
        );
        assert_eq!(count(&log, "trace scalar returns shared"), calls);
        assert_eq!(count(&log, "trace encoded children"), calls);
        assert_eq!(count(&log, "trace materialized row"), 0, "{log:?}");
        assert_eq!(count(&log, "record row materialized"), 0, "{log:?}");
        for (i, line) in text.lines().enumerate() {
            assert_eq!(line, explicit(batch, i));
            assert_eq!(batch.document(i).unwrap().json(), line);
        }
        if depth > 1 {
            continue;
        }
        for single in [true, false] {
            inspect::record_columns();
            let replies = if single {
                vec![decision.evaluate_with_opts(rows[0].clone(), traced()).await]
            } else {
                decision.evaluate_batch(&rows, traced()).await
            };
            let n = replies.len();
            for (i, reply) in replies.into_iter().enumerate() {
                let reply = reply.unwrap();
                assert_eq!(reply.result.to_value(), json!({"k00":3 * i}));
                let Some(EvaluationTrace::V1(document)) = reply.trace else {
                    panic!("column document")
                };
                assert_eq!(document.to_value()["nodes"].as_array().unwrap().len(), 3);
            }
            let log = inspect::columns();
            assert_eq!(
                count(&log, "trace scalar request rows reused"),
                n,
                "{log:?}"
            );
            assert_eq!(count(&log, "trace scalar returns bound by name"), depth * n);
            assert_eq!(count(&log, "trace materialized row"), 0, "{log:?}");
            assert_eq!(count(&log, "record row materialized"), n, "{log:?}");
        }
    }
}

#[tokio::test]
async fn scalar_child_results_reach_the_parent_in_wire_order_without_another_record() {
    let cols = Columns::new(2)
        .column("x", Column::new(Values::I64(&[1, 4])))
        .column("y", Column::new(Values::I64(&[3, 7])));
    for (width, first) in [
        (1, "k00"),
        (7, "k06"),
        (8, "k07"),
        (13, "k12"),
        (32, "k31"),
        (33, "k00"),
    ] {
        let loader = Arc::new(MemoryLoader::default());
        loader.add(
            "leaf",
            DecisionContent::Graph(chain(vec![returned_expression(width)])),
        );
        let mut nodes = vec![json!({"id":"call","name":"call","type":"decisionNode",
            "content":{"key":"leaf"}})];
        if width > 1 {
            nodes.push(expression("project", "k00 + 1"));
        }
        let decision = Decision::from(chain(nodes))
            .with_loader(loader)
            .compiled_engine();
        let out = decision.evaluate_columns(&cols, traced()).await;
        assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
        let Some(Traced::Columns(batch)) = &out.traces else {
            panic!("column trace")
        };
        for row in 0..2 {
            let expected = explicit(batch, row);
            assert!(
                expected.contains(&format!(r#""output":{{"{first}":"#)),
                "{expected}"
            );
            inspect::record_columns();
            let doc = batch.document(row).unwrap();
            let captured = inspect::columns();
            one_pass(&captured, if width == 1 { 6 } else { 7 });
            assert_eq!(
                count(&captured, "trace scalar returns shared"),
                1,
                "{captured:?}"
            );
            assert_eq!(
                count(&captured, "trace materialized row"),
                usize::from(width >= rows::REFERENCE_FROM),
                "{captured:?}"
            );
            assert_eq!(
                count(&captured, "trace scalar returns bound by name"),
                usize::from(width < rows::REFERENCE_FROM),
                "{captured:?}"
            );
            inspect::record_columns();
            assert_eq!(doc.json(), expected);
            assert_eq!(count(&inspect::columns(), "trace materialized row"), 0);
            assert_eq!(batch.json(row).unwrap(), expected);
        }
    }
}

#[tokio::test]
async fn scalar_child_results_defer_to_references_edits_and_null_deletion() {
    let saved = Variable::empty_object();
    for i in 0..8 {
        saved.dot_insert(&format!("k{i:02}"), Variable::Number((5i64 + i).into()));
    }
    let references = [saved];
    for mode in [
        "ref",
        "collision",
        "partial",
        "descendant",
        "null",
        "prefix",
        "pass",
        "reserved",
        "reserved_narrow",
    ] {
        let mut expr = returned_expression(match mode {
            "descendant" => 1,
            "partial" | "reserved_narrow" => 2,
            _ => 8,
        });
        let mut call = json!({"id":"call","name":"call","type":"decisionNode",
            "content":{"key":"leaf"}});
        let mut cols = Columns::new(1)
            .column("x", Column::new(Values::I64(&[1])))
            .column("y", Column::new(Values::I64(&[3])));
        match mode {
            "ref" => cols = cols.column("saved", Column::new(Values::Any(&references))),
            "collision" => cols = cols.column("k07", Column::new(Values::I64(&[42]))),
            "partial" => expr["content"]["expressions"][0]["key"] = json!("y"),
            "descendant" => cols = cols.column("k00.extra", Column::new(Values::I64(&[42]))),
            "null" => expr["content"]["expressions"][0]["value"] = json!("null"),
            "prefix" => call["content"]["outputPath"] = json!("answer"),
            "pass" => call["content"]["passThrough"] = json!(true),
            "reserved" => expr["content"]["expressions"][0]["key"] = json!("$special"),
            "reserved_narrow" => expr["content"]["expressions"][1]["key"] = json!("$other"),
            _ => unreachable!(),
        }
        let loader = Arc::new(MemoryLoader::default());
        loader.add("leaf", DecisionContent::Graph(chain(vec![expr])));
        let decision = Decision::from(chain(vec![call]))
            .with_loader(loader)
            .compiled_engine();
        let out = decision.evaluate_columns(&cols, traced()).await;
        assert!(out.errors[0].is_none(), "{:?}", out.errors);
        let Some(Traced::Columns(batch)) = &out.traces else {
            panic!("column trace")
        };
        let expected = explicit(batch, 0);
        if mode == "ref" {
            assert!(expected.contains(r#""$ref":"request/saved""#), "{expected}");
        }
        inspect::record_columns();
        let doc = batch.document(0).unwrap();
        assert_eq!(
            count(&inspect::columns(), "trace scalar returns shared"),
            0,
            "{mode}"
        );
        assert_eq!(doc.json(), expected, "{mode}");
        assert_eq!(batch.json(0).unwrap(), expected, "{mode}");
    }
}

#[tokio::test]
async fn child_ending_retains_the_explicit_wire_order_at_the_shape_spill_boundary() {
    use zen_types::symbol::Symbol;
    use zen_types::variable::{Shape, VariableMap};

    let loader = Arc::new(MemoryLoader::default());
    loader.add("echo", DecisionContent::Graph(chain(vec![])));
    let decision = Decision::from(chain(vec![json!({
        "id":"call","name":"call","type":"decisionNode",
        "content":{"key":"echo","inputField":"p.x","outputPath":"answer"}
    })]))
    .with_loader(loader)
    .compiled_engine();
    for (width, first) in [(32usize, "k31"), (33, "k00")] {
        // The selector is below the writer's shallow reference search.
        // This forces the child result into the wire as a literal object.
        let keys: Vec<_> = (0..width)
            .rev()
            .map(|n| Symbol::from(format!("k{n:02}")))
            .collect();
        let wide = Variable::from_object(VariableMap::from_shape(
            Shape::of(&keys),
            (0..width).map(|n| Variable::Number((n as i64).into())),
        ));
        let p = [Variable::empty_object()];
        p[0].dot_insert("x", wide);
        let input = Columns::new(1).column("p", Column::new(Values::Any(&p)));
        let out = decision.evaluate_columns(&input, traced()).await;
        assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
        let Some(Traced::Columns(batch)) = &out.traces else {
            panic!("column trace")
        };
        let expected = explicit(batch, 0);
        assert!(expected.contains(&format!("{{\"{first}\":")), "{expected}");
        assert_eq!(batch.json(0).unwrap(), expected);
        assert_eq!(batch.document(0).unwrap().json(), expected);
    }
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
        one_pass(&capture, 3 * (calls + 1));
        // Every tail is short, but the outer decision needs 24 calls.
        // Inner singleton maps retain their own timing and wire scope.
        assert_eq!(
            count(&capture, "trace inline projection buffers"),
            calls + 1
        );
        assert_eq!(count(&capture, "trace projection heap slots"), 0);
        assert_eq!(count(&capture, "trace inline call slots"), calls - 24);
        assert_eq!(
            count(&capture, "trace projected calls"),
            calls,
            "{capture:?}"
        );
        assert_eq!(count(&capture, "trace deferred children"), calls);
        assert_eq!(count(&capture, "trace child levels"), 0);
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
        // Two outer layers with identical site metadata and different
        // payloads may share a single wire template as well.
        assert!((1..=depth).contains(&count(&read, "trace item paths parsed")));
        assert!(count(&read, "trace path templates reused") >= 23);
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
async fn mixed_collections_reuse_indexed_lists_across_projected_calls_and_results() {
    let hi = json!({"v":3,"tag":"red","xs":[1,2]});
    let mid = json!({"v":4,"tag":"blue","xs":[]});
    let lo = json!({"v":2,"tag":"","xs":[null,4]});
    let group = |items: Value| json!({"items":items,"dst":{"old":true}});
    let values: [Variable; 4] = [
        json!([
            group(json!([])),
            group(json!([hi])),
            group(json!([mid, lo, hi]))
        ])
        .into(),
        json!([
            group(json!([{},{"v":null},mid])),
            group(json!([hi, hi, lo, hi])),
            group(json!([null,1,"red",{},{"v":[]}])),
        ])
        .into(),
        json!([group(json!([lo])), group(Value::Null), {}]).into(),
        json!([]).into(),
    ];
    let columns = Columns::new(4).column("group", Column::new(Values::Any(&values)));
    for (inner, outer) in [("dst", "dst"), ("dst.hits", "dst.result")] {
        let loader = Arc::new(MemoryLoader::default());
        let table = json!({"id":"score","name":"score","type":"decisionTableNode","content":{
            "executionMode":"loop","inputField":"items ?? []","outputPath":inner,
            "hitPolicy":"collect","passThrough":true,
            "inputs":[{"id":"v","field":"v"},{"id":"t","field":"tag"}],
            "outputs":[{"id":"m","field":"marks"},{"id":"i","field":"info.value"}],
            "rules":[{"_id":"a","v":">= 3","t":"","m":"'upper'","i":"v"},
                     {"_id":"b","v":"","t":"'red'","m":"'red'","i":"len(xs)"},
                     {"_id":"c","v":"null","t":"","m":"'empty'","i":"null"}]
        }});
        let after = json!({"id":"after","name":"after","type":"expressionNode","content":{
            "expressions":[{"id":"a","key":"all","value":inner},
                           {"id":"b","key":"first","value":format!("{inner}[0]")},
                           {"id":"c","key":"count","value":format!("len({inner})")}]
        }});
        loader.add("body", DecisionContent::Graph(chain(vec![table, after])));
        let mut call = mapped_call("body", "group");
        call["content"]["outputPath"] = json!(outer);
        call["content"]["passThrough"] = json!(true);
        let read = json!({"id":"read","name":"read","type":"expressionNode","content":{
            "expressions":[{"id":"a","key":"all","value":outer},
                           {"id":"b","key":"head","value":format!("{outer}[0]")}]
        }});
        let graph = Decision::from(chain(vec![call, read]))
            .with_loader(loader)
            .compiled_engine();
        let plain = graph.evaluate_columns(&columns, Default::default()).await;
        inspect::record_columns();
        let output = graph.evaluate_columns(&columns, traced()).await;
        let capture = inspect::columns();
        assert!(
            output.errors.iter().all(Option::is_none),
            "{:?}",
            output.errors
        );
        let Some(Traced::Columns(batch)) = &output.traces else {
            panic!("column trace")
        };
        let mut materialized = count(&capture, "list items materialized");
        let mut reused = 0;
        for row in 0..4 {
            let expected = explicit(batch, row);
            let value = plain.row(row).to_value();
            inspect::record_columns();
            assert_eq!(output.row(row).to_value(), value);
            assert_eq!(batch.json(row).unwrap(), expected);
            let work = inspect::columns();
            materialized += count(&work, "list items materialized");
            reused += count(&work, "trace list items reused");
            assert_eq!(batch.document(row).unwrap().json(), expected);
        }
        // Nine groups and seventeen inner items. Count actual assembly
        // across capture, row consumption and wire publication together.
        assert!(reused > 0, "{inner}");
        assert!(
            materialized <= 70,
            "{inner} {materialized} items, {reused} reused"
        );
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
        assert_eq!(
            count(&captured, "trace child projections reused"),
            usize::from(source == "a")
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

fn mapped_switch() -> Arc<GraphContent> {
    let branch = |id: &str, value: &str| {
        json!({"type":"expressionNode","id":id,"name":id,"content":{"expressions":[
            {"id":"magnitude","key":"abs","value":value},
            {"id":"which","key":"sign","value":format!("'{id}'")}
        ]}})
    };
    let mut edges = vec![json!({"id":"in","sourceId":"input","targetId":"s"})];
    for id in ["pos", "neg", "zero"] {
        edges.push(json!({"id":format!("in-{id}"),"sourceId":"s","sourceHandle":id,"targetId":id}));
        edges.push(json!({"id":format!("out-{id}"),"sourceId":id,"targetId":"output"}));
    }
    Arc::new(
        serde_json::from_value(json!({"edges":edges,"nodes":[
            {"type":"inputNode","id":"input","name":"input"},
            {"type":"switchNode","id":"s","name":"s","content":{"hitPolicy":"first","statements":[
                {"id":"pos","condition":"n > 0"},
                {"id":"neg","condition":"n < 0"},
                {"id":"zero","condition":""}
            ]}},
            branch("pos","n"),branch("neg","-n"),branch("zero","0"),
            {"type":"outputNode","id":"output","name":"output"}
        ]}))
        .unwrap(),
    )
}

fn unpacked(text: &str) -> Value {
    let tree = super::value::parse(text).unwrap();
    let mut plain = String::new();
    super::value::write_json(&super::core::unpack(&tree).unwrap(), &mut plain);
    serde_json::from_str(&plain).unwrap()
}

#[tokio::test]
async fn mapped_switch_paths_follow_actual_arms_and_only_parse_each_shape_once() {
    let loader = Arc::new(MemoryLoader::default());
    loader.add("leaf", DecisionContent::Graph(mapped_switch()));
    let decision = Decision::from(chain(vec![mapped_call("leaf", "items")]))
        .with_loader(loader)
        .compiled_engine();
    let inputs: Vec<Vec<i64>> = vec![
        (-50..=50).collect(),
        (0..65).map(|i| [0, -3, 5][i % 3]).collect(),
        (1..=16).map(|i| if i % 2 == 0 { i } else { -i }).collect(),
        (1..=15).collect(),
        vec![3; 64],
        vec![0],
        vec![],
    ];
    let mut offsets = vec![0i32];
    for items in &inputs {
        offsets.push(*offsets.last().unwrap() + items.len() as i32);
    }
    let cells: Vec<i64> = inputs.iter().flatten().copied().collect();
    let fields = [("n", Column::new(Values::I64(&cells)))];
    let records = Column::new(Values::Struct {
        fields: &fields,
        len: cells.len(),
    });
    let lists = Column::new(Values::List {
        offsets: &offsets,
        child: (&records).into(),
    });
    let columns = Columns::new(inputs.len()).column("items", lists);
    inspect::record_columns();
    let plain = decision
        .evaluate_columns(&columns, Default::default())
        .await;
    assert_eq!(count(&inspect::columns(), "trace event"), 0);
    inspect::record_columns();
    let out = decision.evaluate_columns(&columns, traced()).await;
    let log = inspect::columns();
    assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
    assert_eq!(
        count(&log, "trace event"),
        3 * inputs.len() + 4 * cells.len()
    );
    let Some(Traced::Columns(batch)) = &out.traces else {
        panic!("column trace")
    };
    for (row, items) in inputs.iter().enumerate() {
        assert_eq!(plain.row(row).to_value(), out.row(row).to_value());
        inspect::record_columns();
        let expected = explicit(batch, row);
        let full = inspect::columns();
        inspect::record_columns();
        let doc = batch.document(row).unwrap();
        let capture = inspect::columns();
        assert_eq!(
            count(&capture, "trace projected calls"),
            items.len(),
            "{capture:?}"
        );
        assert_eq!(count(&capture, "trace child levels"), 0);
        assert_eq!(count(&capture, "trace explicit transitions"), 0);
        assert_eq!(count(&capture, "trace deferred children"), items.len());
        assert_eq!(count(&capture, "trace item paths parsed"), 0);
        inspect::record_columns();
        assert_eq!(doc.json(), expected);
        let encode = inspect::columns();
        assert_eq!(count(&encode, "trace encoded children"), items.len());
        assert_eq!(count(&encode, "trace materialized row"), 0);
        let shapes = match row {
            0 => 3,
            2 => 2,
            _ => 0,
        };
        for events in [&full, &encode] {
            assert_eq!(
                count(events, "trace item paths parsed"),
                shapes,
                "row {row}"
            );
            if shapes > 0 {
                assert_eq!(
                    count(events, "trace path templates reused"),
                    items.len() - shapes
                );
            }
        }
        if row == 0 {
            assert!(
                count(&capture, "trace materialized row") < count(&full, "trace materialized row")
            );
        }
        assert_eq!(batch.json(row).unwrap(), expected);
        if items.len() <= 1 {
            continue;
        }
        let decoded = unpacked(doc.json());
        let group = &decoded["nodes"][1]["loop"];
        for (i, n) in items.iter().enumerate() {
            let path = group.get("path").unwrap_or(&group["iterationPaths"][i]);
            let nodes = path["nodes"].as_array().unwrap();
            let branch = if *n > 0 {
                "pos"
            } else if *n < 0 {
                "neg"
            } else {
                "zero"
            };
            assert_eq!(nodes.len(), 4);
            assert_eq!(nodes[1]["branches"], json!([branch]));
            assert_eq!(nodes[2]["id"], branch);
            assert_eq!(nodes[2]["results"], json!({"abs":n.abs(),"sign":branch}));
        }
    }
}

fn wide_table(width: usize, path: &str) -> Value {
    let mut full = json!({"_id":"full","i":"> 0"});
    let mut sparse = json!({"_id":"sparse","i":""});
    let mut outputs = Vec::new();
    for j in (0..width).rev() {
        let id = format!("c{j}");
        outputs.push(json!({"id":id,"field":format!("name{j}.amount")}));
        full[id.as_str()] = json!(format!("v + {j}"));
        if j % 64 == 0 {
            sparse[id.as_str()] = if j == 0 {
                json!("null")
            } else {
                json!(j.to_string())
            };
        }
    }
    json!({"id":"wide","name":"wide","type":"decisionTableNode","content":{
        "executionMode":"loop","inputField":"items","outputPath":path,
        "hitPolicy":"first","inputs":[{"id":"i","field":"v"}],
        "outputs":outputs,"rules":[full,sparse]
    }})
}

#[tokio::test]
async fn mapped_tables_pack_the_request_only_when_the_publisher_shares_it() {
    for pass in [false, true] {
        let path = if pass { "items" } else { "out" };
        let mut table = wide_table(3, path);
        table["content"]["passThrough"] = json!(pass);
        let graph = Decision::from(chain(vec![table])).compiled_engine();
        let lists: [Variable; 2] = [json!([{"v":1},{"v":0},{"v":3}]).into(), json!([]).into()];
        let input = Columns::new(2).column("items", Column::new(Values::Any(&lists)));
        let plain = graph.evaluate_columns(&input, Default::default()).await;
        inspect::record_columns();
        let answer = graph.evaluate_columns(&input, traced()).await;
        let work = inspect::columns();
        assert!(
            answer.errors.iter().all(Option::is_none),
            "{:?}",
            answer.errors
        );
        assert_eq!(
            count(&work, "trace request rows shared"),
            if pass { 2 } else { 0 },
            "{work:?}"
        );
        assert_eq!(
            count(&work, "trace record items frozen"),
            if pass { 3 } else { 0 }
        );
        let Some(Traced::Columns(batch)) = &answer.traces else {
            panic!("column trace")
        };
        for row in 0..2 {
            assert_eq!(answer.row(row).to_value(), plain.row(row).to_value());
            let expected = explicit(batch, row);
            inspect::record_columns();
            assert_eq!(batch.document(row).unwrap().json(), expected);
            assert_eq!(batch.json(row).unwrap(), expected);
            let reads = inspect::columns();
            if !pass {
                assert_eq!(count(&reads, "record item objects"), 0, "{reads:?}");
            }
        }
    }
}

#[tokio::test]
async fn mapped_table_edits_project_sparse_columns_without_rebuilding_the_shared_request() {
    let table = json!({"id":"rank","name":"rank","type":"decisionTableNode","content":{
        "executionMode":"loop","inputField":"items","outputPath":"items","passThrough":true,
        "hitPolicy":"first","inputs":[{"id":"v","field":"score"}],
        "outputs":[{"id":"o","field":"grade"}],
        "rules":[{"_id":"high","v":">= 90","o":"'A'"},{"_id":"mid","v":">= 50","o":"'B'"}]
    }});
    let graph = Decision::from(chain(vec![table])).compiled_engine();
    for existing in [false, true] {
        let mut items = json!([
            {"id":0,"score":null},{"id":1},{"id":2,"score":90},{"id":3,"score":51},
            {"id":4,"score":20},{"id":5},{"id":6,"score":1},{"id":7,"score":2},
            {"id":8,"score":10},{"id":9,"score":40},{"id":10,"score":92}
        ]);
        if existing {
            items[2]["grade"] = json!("A");
            items[3]["grade"] = json!(null);
            items[4]["grade"] = json!("untouched");
        }
        let lists: [Variable; 3] = [
            json!([{"id":-1,"score":42}]).into(),
            json!([]).into(),
            items.into(),
        ];
        let input = Columns::new(3).column("items", Column::new(Values::Any(&lists)));
        inspect::record_columns();
        let answer = graph.evaluate_columns(&input, traced()).await;
        assert!(
            answer.errors.iter().all(Option::is_none),
            "{:?}",
            answer.errors
        );
        assert_eq!(count(&inspect::columns(), "trace request rows shared"), 3);
        let Some(Traced::Columns(batch)) = &answer.traces else {
            panic!("column trace")
        };
        let expected: Vec<_> = (0..3).map(|row| explicit(batch, row)).collect();
        let edits = if existing { 2 } else { 3 };
        let first = expected[2].find("/items/10/grade").unwrap();
        assert!(first < expected[2].find("/items/3/grade").unwrap());
        assert_eq!(expected[2].contains("/items/2/grade"), !existing);
        lists[2].as_array().unwrap().borrow()[2].dot_insert("score", json!(0).into());
        lists[2].as_array().unwrap().borrow_mut().clear();
        answer
            .row(2)
            .dot("items")
            .unwrap()
            .as_array()
            .unwrap()
            .borrow_mut()
            .clear();
        for deferred in [true, false] {
            inspect::record_columns();
            for (row, want) in expected.iter().enumerate() {
                if deferred {
                    assert_eq!(batch.document(row).unwrap().json(), want);
                } else {
                    assert_eq!(&batch.json(row).unwrap(), want);
                }
            }
            let log = inspect::columns();
            assert_eq!(count(&log, "trace request rows reused"), 3, "{log:?}");
            assert_eq!(count(&log, "trace explicit transitions"), 0, "{log:?}");
            assert_eq!(count(&log, "record item objects"), 0, "{log:?}");
            assert_eq!(count(&log, "trace table grouped edits"), edits);
            assert_eq!(count(&log, "trace table cells captured"), edits);
            assert_eq!(count(&log, "trace table hits captured"), 3);
            assert_eq!(count(&log, "trace table item offsets"), 12);
        }
    }
}

#[test]
fn mapped_record_edits_keep_nulls_holes_and_escaped_pointers_distinct() {
    use super::publication::Payload;
    use crate::compiled::leaf::{Leaf, Records};
    use std::rc::Rc;

    let mut table = wide_table(1, "items");
    table["content"]["passThrough"] = json!(true);
    let template =
        super::collect::Template::new([Some(Arc::new(serde_json::from_value(table).unwrap()))]);
    let node = template.node(0).unwrap();
    let plan = node.table.as_deref().unwrap();
    let records = |mask: u64, nulls: u64, reversed: bool| -> Leaf<'static> {
        let mut fields = vec![
            (
                "unchanged".into(),
                Leaf::Any(vec![Variable::Bool(true); 4].into()),
                Rc::from([15u64]),
            ),
            (
                "v/~".into(),
                Leaf::Any(vec![Variable::Null; 4].into()),
                Rc::from([mask]),
            ),
        ];
        if reversed {
            fields.reverse();
        }
        Leaf::Records(Rc::new(Records::new(
            1,
            vec![0, 4],
            vec![1],
            fields,
            Some(Rc::from([nulls])),
        )))
    };
    let before = records(0b0110, 0b0100, false);
    let after = records(0b1000, 0b0100, true);
    let change = |list: &Leaf<'static>| Payload::list(plan, node, list, 0, Some((&before, 0)));
    let mut out = String::new();
    inspect::record_columns();
    change(&after).unwrap().write(node, &mut out);
    let log = inspect::columns();
    assert_eq!(count(&log, "trace table prior cell slots"), 8);
    assert_eq!(count(&log, "trace table cells inspected"), 6);
    assert_eq!(count(&log, "trace table scalar comparisons"), 3);
    assert_eq!(
        out,
        r#","output":{"$delete":["/items/1/v~1~0"],"$set":{"/items/3/v~1~0":null}}"#
    );
    assert!(change(&records(0b1000, 0, true)).is_none());
    assert!(matches!(
        change(&records(0b0010, 0b0100, true)),
        Some(Payload::Unchanged)
    ));
}

#[tokio::test]
async fn mapped_table_pricing_keeps_ties_and_defers_cheaper_containers_and_aliases() {
    // With two one-byte keys, /ab/0/v and /ab/1/v tie the literal list.
    // A fourth byte in the root pointer tips the choice to the whole list.
    // Two edits in one object without a retained member instead compete
    // against the object at /a/0, which wins by one byte.
    for (path, second, retained, alias, projected) in [
        ("ab", false, false, false, true),
        ("abc", false, false, false, false),
        ("a", true, false, false, false),
        ("a", true, true, false, true),
        ("ab", false, false, true, false),
    ] {
        let mut table = json!({"id":"set","name":"set","type":"decisionTableNode","content":{
            "executionMode":"loop","inputField":path,"outputPath":path,"passThrough":true,
            "hitPolicy":"first","inputs":[{"id":"i","field":"v"}],
            "outputs":[{"id":"o","field":"v"}],"rules":[{"_id":"all","i":"","o":"2"}]
        }});
        if second {
            table["content"]["outputs"]
                .as_array_mut()
                .unwrap()
                .push(json!({"id":"w","field":"w"}));
            table["content"]["rules"][0]["w"] = json!("3");
        }
        let graph = Decision::from(chain(vec![table])).compiled_engine();
        let shared = Variable::from(json!({"v":0}));
        let list = if alias {
            Variable::from_array(vec![shared.clone(), shared.clone()])
        } else if retained {
            json!([{"v":0,"w":1,"unchanged":true}]).into()
        } else if second {
            json!([{"v":0,"w":1}]).into()
        } else {
            json!([{"v":0},{"v":1}]).into()
        };
        let lists = [list];
        let input = Columns::new(1).column(path, Column::new(Values::Any(&lists)));
        inspect::record_columns();
        let answer = graph.evaluate_columns(&input, traced()).await;
        let capture = inspect::columns();
        assert!(answer.errors[0].is_none(), "{:?}", answer.errors);
        assert_eq!(count(&capture, "trace detached request rows shared"), 0);
        assert_eq!(
            count(&capture, "trace request rows shared"),
            usize::from(!alias)
        );
        let Some(Traced::Columns(batch)) = &answer.traces else {
            panic!("column trace")
        };
        let expected = explicit(batch, 0);
        if alias {
            shared.dot_insert("v", json!(99).into());
        } else if !projected {
            let pointer = if second { "/a/0" } else { "/abc" };
            assert!(expected.contains(&format!("\"{pointer}\":")), "{expected}");
        }
        inspect::record_columns();
        assert_eq!(batch.document(0).unwrap().json(), expected);
        let log = inspect::columns();
        assert_eq!(
            count(&log, "trace request rows reused"),
            usize::from(projected),
            "{log:?}"
        );
        assert_eq!(
            count(&log, "trace explicit transitions"),
            if projected { 0 } else { 3 },
            "{log:?}"
        );
        assert_eq!(batch.json(0).unwrap(), expected);
    }
}

#[tokio::test]
async fn wide_table_records_preserve_dictionary_order_masks_and_numeric_steps() {
    let cells = [1, 2, 3, 4, 5, 0, 1, 0, 1, 0];
    let fields = [("v", Column::new(Values::I64(&cells)))];
    let child = Column::new(Values::Struct {
        fields: &fields,
        len: cells.len(),
    });
    let items = Column::new(Values::List {
        offsets: &[0, 5, 10],
        child: (&child).into(),
    });
    let cols = Columns::new(2).column("items", items);
    for width in [8, 33, 65, 301] {
        let graph = Decision::from(chain(vec![wide_table(width, "box.out")])).compiled_engine();
        let plain = graph.evaluate_columns(&cols, Default::default()).await;
        assert!(plain.traces.is_none());
        let output = graph.evaluate_columns(&cols, traced()).await;
        let Some(Traced::Columns(batch)) = &output.traces else {
            panic!("column trace")
        };
        for row in 0..2 {
            assert_eq!(plain.row(row).to_value(), output.row(row).to_value());
            let expected = explicit(batch, row);
            inspect::record_columns();
            let document = batch.document(row).unwrap();
            let capture = inspect::columns();
            assert_eq!(count(&capture, "record item objects"), 0, "{capture:?}");
            assert_eq!(count(&capture, "trace table cells captured"), width * 5);
            assert_eq!(count(&capture, "trace table hits captured"), 5);
            assert_eq!(count(&capture, "trace encoded table tuples"), 0);
            inspect::record_columns();
            assert_eq!(document.json(), expected);
            let encoded = inspect::columns();
            assert_eq!(count(&encoded, "trace encoded table tuples"), 5);
            assert_eq!(count(&encoded, "record item objects"), 0);
            if row == 0 {
                assert!(expected.contains("\"$runs\""));
                assert_eq!(count(&encoded, "trace table literal rows"), 2);
            }
            inspect::record_columns();
            assert_eq!(batch.json(row).unwrap(), expected);
            let replay = inspect::columns();
            assert_eq!(count(&replay, "trace table masks bound"), 0);
            assert_eq!(count(&replay, "trace table path segments"), 0);
            assert_eq!(count(&replay, "record item objects"), 0);
        }
    }
}

fn collect_write(i: usize, width: usize) -> Value {
    let id = format!("table{i}");
    json!({"id":id,"name":id,"type":"decisionTableNode","content":{
        "passThrough":true,"outputPath":format!("c{}", i % width),
        "hitPolicy":"collect","inputs":[{"id":"n","field":"n"}],
        "outputs":[{"id":"value","field":"q.amount"}],
        "rules":[{"_id":"changed","n":"> 0","value":i.to_string()},
                 {"_id":"fixed","n":"","value":"s"}]
    }})
}

#[test]
fn table_edits_compare_only_live_cells_and_own_text_after_a_successful_proof() {
    use super::publication::Payload;
    use crate::compiled::leaf::{Leaf, Records};
    use std::rc::Rc;

    let mut table = collect_write(0, 1);
    table["content"]["outputPath"] = json!("r~/");
    table["content"]["outputs"][0]["field"] = json!("a/b.~c");
    let template =
        super::collect::Template::new([Some(Arc::new(serde_json::from_value(table).unwrap()))]);
    let node = template.node(0).unwrap();
    let plan = node.table.as_deref().unwrap();
    let records = |values: [&str; 4], mask: u64| -> Leaf<'static> {
        let leaf = Leaf::Any(
            values
                .into_iter()
                .map(|v| Variable::String(v.into()))
                .collect(),
        );
        Leaf::Records(Rc::new(Records::new(
            1,
            vec![0, 4],
            vec![1],
            vec![("a/b.~c".into(), leaf, Rc::from([mask]))],
            Some(Rc::from([4])),
        )))
    };
    let before = records(["same", "missing", "null", "old"], 13);
    let compare = |after: &Leaf<'static>| Payload::list(plan, node, after, 0, Some((&before, 0)));
    let after = records(["same", "changed", "changed", "π"], 13);
    inspect::record_columns();
    let edit = compare(&after).unwrap();
    let work = inspect::columns();
    assert_eq!(count(&work, "trace table prior cells compared"), 4);
    assert_eq!(count(&work, "trace table cells inspected"), 3);
    assert_eq!(count(&work, "trace table scalar comparisons"), 2);
    assert_eq!(count(&work, "trace table text bytes copied"), "π".len());
    let mut wire = String::new();
    edit.write(node, &mut wire);
    assert_eq!(wire, r#","output":{"$set":{"/r~0~1/3/a~1b/~0c":"π"}}"#);

    for (mask, comparisons) in [(13, 2), (15, 1)] {
        let rejected = records(["new", "now present", "null", "new"], mask);
        inspect::record_columns();
        assert!(compare(&rejected).is_none());
        let work = inspect::columns();
        assert_eq!(count(&work, "trace table prior cells compared"), 0);
        assert_eq!(count(&work, "trace table scalar comparisons"), comparisons);
        assert_eq!(count(&work, "trace table text bytes copied"), 0);
    }

    let days = [0; 128];
    let dates = zen_expression::lane::Temporal::date32(&days);
    let text = ["shared text"; 128];
    let shared = Leaf::input(Column::new(Values::Strs(&text)), text.len());
    let reversed = shared.pick(&(0..text.len()).rev().collect::<Rc<[usize]>>());
    let masked = Leaf::masked(shared.clone(), &Rc::from([1]));
    let foreign = Leaf::input(Column::new(Values::Temporal(&dates)), text.len());
    let values = [shared, reversed, masked, foreign];
    let fields = (0..256)
        .map(|i| {
            (
                format!("k{i}").as_str().into(),
                values[i % values.len()].clone(),
                Rc::from([u64::MAX; 2]),
            )
        })
        .collect();
    let wide = Leaf::Records(Rc::new(Records::new(
        1,
        vec![0, 128],
        vec![1],
        fields,
        None,
    )));
    inspect::record_columns();
    let same = Payload::list(plan, node, &wide, 0, Some((&wide, 0))).unwrap();
    assert!(matches!(same, Payload::Unchanged));
    let work = inspect::columns();
    assert_eq!(count(&work, "trace table prior cells compared"), 128 * 256);
    assert_eq!(count(&work, "trace table cells inspected"), 0);
    assert_eq!(count(&work, "trace table scalar comparisons"), 0);
    assert_eq!(count(&work, "trace table text bytes copied"), 0);
}

#[tokio::test]
async fn wide_repeated_collect_retains_only_the_first_table_and_one_cell_per_change() {
    const WIDTH: usize = 33;
    const ITEMS: usize = 16;
    let tables = (0..4)
        .map(|layer| {
            let id = format!("t{layer}");
            let outputs: Vec<_> = (0..WIDTH)
                .map(|j| json!({"id":format!("v{j}"),"field":format!("k{j}")}))
                .collect();
            let rules: Vec<_> = (0..ITEMS)
                .map(|i| {
                    let mut rule = json!({"_id":format!("r{i}"),"n":""});
                    for j in 0..WIDTH {
                        rule[format!("v{j}").as_str()] = match (i, j, layer) {
                            (0, 0, 2 | 3) => json!("99"),
                            (_, 0, _) => json!(i.to_string()),
                            (0, 32, 3) => json!("'changed'"),
                            _ => json!("s"),
                        };
                    }
                    rule
                })
                .collect();
            json!({"id":id,"name":id,"type":"decisionTableNode","content":{
                "passThrough":true,"outputPath":"result","hitPolicy":"collect",
                "inputs":[{"id":"n","field":"n"}],"outputs":outputs,"rules":rules
            }})
        })
        .collect();
    let graph = Decision::from(chain(tables)).compiled_engine();
    let input = Columns::new(1)
        .column("n", Column::new(Values::I64(&[1])))
        .column("s", Column::new(Values::Strs(&["π"])));
    let output = graph.evaluate_columns(&input, traced()).await;
    let Some(Traced::Columns(batch)) = &output.traces else {
        panic!("column trace")
    };
    let expected = explicit(batch, 0);
    for deferred in [true, false] {
        inspect::record_columns();
        if deferred {
            assert_eq!(batch.document(0).unwrap().json(), expected);
        } else {
            assert_eq!(batch.json(0).unwrap(), expected);
        }
        let work = inspect::columns();
        assert_eq!(count(&work, "trace table hits captured"), 4 * ITEMS);
        assert_eq!(
            count(&work, "trace table cells captured"),
            WIDTH * ITEMS + 2
        );
        assert_eq!(count(&work, "trace table scalar fallbacks"), 0);
        assert_eq!(
            count(&work, "trace table prior cells compared"),
            3 * WIDTH * ITEMS
        );
        assert_eq!(
            count(&work, "trace table text bytes copied"),
            (WIDTH - 1) * ITEMS * "π".len() + "changed".len()
        );
        assert_eq!(count(&work, "trace table unchanged lists"), 1);
        assert_eq!(count(&work, "trace table single edits"), 2);
        assert_eq!(count(&work, "trace encoded table tuples"), ITEMS);
        assert_eq!(count(&work, "record item objects"), 0);
    }
}

#[test]
fn wide_expression_results_use_linked_order_and_keep_the_last_unlinked_write() {
    let mut expr = expression("wide", "1");
    let fields: Vec<_> = (0..1024)
        .rev()
        .map(|i| json!({"id":format!("e{i}"),"key":format!("k{i:04}"),"value":"1"}))
        .collect();
    expr["content"]["expressions"] = json!(fields);
    let template =
        super::collect::Template::new([Some(Arc::new(serde_json::from_value(expr).unwrap()))]);
    let node = template.node(0).unwrap();
    let mut values: Vec<_> = node
        .exprs
        .iter()
        .map(|(_, key)| (key.clone(), Variable::Bool(false)))
        .collect();
    inspect::record_columns();
    let sorted = super::native::sorted_results(node, &values);
    assert_eq!(
        count(&inspect::columns(), "trace linked result fields"),
        values.len()
    );
    for (i, (key, _)) in sorted.iter().enumerate() {
        assert_eq!(key.as_ref(), format!("k{i:04}"));
        assert_eq!(node.result_slot(key), Some(values.len() - 1 - i));
    }
    assert_eq!(node.result_slot("missing"), None);
    values.reverse();
    let last = values.len() - 1;
    values[last] = (Arc::from("k0000"), Variable::Bool(true));
    inspect::record_columns();
    let fallback = super::native::sorted_results(node, &values);
    assert_eq!(
        count(&inspect::columns(), "trace sorted result fields"),
        values.len()
    );
    assert_eq!(fallback.len(), values.len() - 1);
    assert_eq!(fallback[0].0.as_ref(), "k0000");
    assert!(matches!(fallback[0].1, Variable::Bool(true)));
    assert!(super::native::result_rows(node, &values, true).is_none());
}

#[tokio::test]
async fn revisited_collect_roots_keep_only_actual_cell_edits_and_all_rule_ids() {
    let count_tables = 31;
    for width in [1, 5] {
        let tables = (0..count_tables).map(|i| collect_write(i, width)).collect();
        let graph = Decision::from(chain(tables)).compiled_engine();
        let input = Columns::new(2)
            .column("n", Column::new(Values::I64(&[1, 0])))
            .column("s", Column::new(Values::Strs(&["a", "b"])));
        let output = graph.evaluate_columns(&input, traced()).await;
        let Some(Traced::Columns(batch)) = &output.traces else {
            panic!("column trace")
        };
        for row in 0..2 {
            let expected = explicit(batch, row);
            inspect::record_columns();
            let doc = batch.document(row).unwrap();
            assert_eq!(doc.json(), expected);
            let work = inspect::columns();
            let hit_count = 2 - row;
            assert_eq!(
                count(&work, "trace table hits captured"),
                hit_count * count_tables,
                "{work:?}"
            );
            let revisits = count_tables - width;
            let edits = if row == 0 { revisits } else { 0 };
            assert_eq!(
                count(&work, "trace table cells captured"),
                width * hit_count + edits
            );
            assert_eq!(count(&work, "trace table text bytes copied"), width);
            assert_eq!(
                count(&work, "trace table prior cells compared"),
                revisits * hit_count
            );
            assert_eq!(count(&work, "record item objects"), 0, "{work:?}");
            assert_eq!(count(&work, "trace explicit transitions"), 0);
            assert_eq!(
                count(&work, "trace encoded table tuples"),
                hit_count * width
            );
            let signal = if row == 0 {
                "trace table single edits"
            } else {
                "trace table unchanged lists"
            };
            assert_eq!(count(&work, signal), count_tables - width);
            let value = doc.to_value();
            for i in 0..count_tables {
                let node = &value["nodes"][i + 1];
                assert_eq!(node["rows"][hit_count - 1]["id"], "fixed");
                if row == 1 && i >= width {
                    assert!(node.get("output").is_none());
                }
            }
            assert_eq!(batch.json(row).unwrap(), expected);
        }
        let rows: [Variable; 2] = [json!({"n":1,"s":"a"}).into(), json!({"n":0,"s":"b"}).into()];
        let single = graph
            .evaluate_with_opts(rows[0].clone(), traced())
            .await
            .unwrap();
        let many = graph.evaluate_batch(&rows, traced()).await;
        assert_eq!(single.result.to_value(), output.row(0).to_value());
        for (i, reply) in many.into_iter().enumerate() {
            let reply = reply.unwrap();
            assert_eq!(reply.result.to_value(), output.row(i).to_value());
            let doc = reply.trace.unwrap();
            let value = doc.as_v1().unwrap().to_value();
            assert_eq!(value["nodes"].as_array().unwrap().len(), count_tables + 2);
        }
    }
}

#[tokio::test]
async fn a_later_explicit_event_retains_the_projected_table_and_the_correct_frontier() {
    let mut later = expression("overwrite", "null");
    later["content"]["passThrough"] = json!(true);
    later["content"]["expressions"][0]["key"] = json!("box");
    let graph = Decision::from(chain(vec![wide_table(9, "box"), later])).compiled_engine();
    let fields = [("v", Column::new(Values::I64(&[1, 2, 3, 4])))];
    let child = Column::new(Values::Struct {
        fields: &fields,
        len: 4,
    });
    let cols = Columns::new(1).column(
        "items",
        Column::new(Values::List {
            offsets: &[0, 4],
            child: (&child).into(),
        }),
    );
    let output = graph.evaluate_columns(&cols, traced()).await;
    let Some(Traced::Columns(batch)) = &output.traces else {
        panic!("column trace")
    };
    let expected = explicit(batch, 0);
    inspect::record_columns();
    let doc = batch.document(0).unwrap();
    let log = inspect::columns();
    assert_eq!(count(&log, "trace retained transitions"), 1, "{log:?}");
    assert_eq!(count(&log, "trace table hits captured"), 4);
    assert_eq!(count(&log, "trace encoded table tuples"), 0);
    assert_eq!(doc.json(), expected);
    assert_eq!(batch.json(0).unwrap(), expected);
}

#[tokio::test]
async fn nested_table_returns_price_wrapper_deletions_and_share_the_frozen_payload() {
    let fields = [("v", Column::new(Values::I64(&[1, 2, 3, 4, 5])))];
    let child = Column::new(Values::Struct {
        fields: &fields,
        len: 5,
    });
    let cols = Columns::new(1)
        .column(
            "items",
            Column::new(Values::List {
                offsets: &[0, 5],
                child: (&child).into(),
            }),
        )
        .column("keep/~", Column::new(Values::I64(&[7])));
    for path in [
        "box.out",
        "a.b.c.d.e",
        "a/b.c~d.e.f.g.h.i.j.k.l.m.n.o.p.q.r",
    ] {
        let loader = Arc::new(MemoryLoader::default());
        loader.add(
            "leaf",
            DecisionContent::Graph(chain(vec![wide_table(65, path)])),
        );
        let call = json!({"id":"call","name":"call","type":"decisionNode","content":{
            "key":"leaf","outputPath":"quoted"
        }});
        let graph = Decision::from(chain(vec![call]))
            .with_loader(loader)
            .compiled_engine();
        let output = graph.evaluate_columns(&cols, traced()).await;
        let Some(Traced::Columns(batch)) = &output.traces else {
            panic!("column trace")
        };
        let expected = explicit(batch, 0);
        inspect::record_columns();
        let doc = batch.document(0).unwrap();
        let capture = inspect::columns();
        assert_eq!(count(&capture, "trace nested table hits"), 5, "{capture:?}");
        assert_eq!(
            count(&capture, "trace table returns shared"),
            1,
            "{capture:?}"
        );
        assert_eq!(count(&capture, "record item objects"), 0, "{capture:?}");
        assert_eq!(doc.json(), expected);
        assert_eq!(batch.json(0).unwrap(), expected);
    }
}

#[tokio::test]
async fn collect_before_multi_hit_route_keeps_the_table_and_actual_join_order() {
    let mut lookup = collect_write(0, 1);
    lookup["content"]["passThrough"] = json!(false);
    lookup["content"]["rules"] = Value::Array((0..24).map(|i| {
        json!({"_id":format!("r{i}"),"n":if i % 2 == 0 { "> 0" } else { "" },"value":i.to_string()})
    }).collect());
    for reverse in [false, true] {
        let mut edges = vec![
            json!({"id":"a","sourceId":"input","targetId":"table0"}),
            json!({"id":"b","sourceId":"table0","targetId":"s"}),
            json!({"id":"c","sourceId":"s","sourceHandle":"one","targetId":"count"}),
            json!({"id":"d","sourceId":"s","sourceHandle":"two","targetId":"count"}),
            json!({"id":"e","sourceId":"count","targetId":"output"}),
            json!({"id":"f","sourceId":"s","sourceHandle":"three","targetId":"output"}),
        ];
        if reverse {
            edges.swap(4, 5);
        }
        let graph: Arc<GraphContent> = Arc::new(
            serde_json::from_value(json!({
                "edges":edges,
                "nodes":[
                    {"id":"input","name":"input","type":"inputNode"},
                    lookup,
                    {"id":"s","name":"s","type":"switchNode","content":{
                        "hitPolicy":"collect","statements":[
                            {"id":"one","condition":"len(c0) > 20"},
                            {"id":"two","condition":"len(c0) > 10"},
                            {"id":"three","condition":"len(c0) > 0"}
                        ]
                    }},
                    {"id":"count","name":"count","type":"expressionNode","content":{
                        "passThrough":true,"expressions":[{"id":"a","key":"a","value":"len(c0)"}]
                    }},
                    {"id":"output","name":"output","type":"outputNode"}
                ]
            }))
            .unwrap(),
        );
        let graph = Decision::from(graph).compiled_engine();
        let cols = Columns::new(2).column("n", Column::new(Values::I64(&[1, 0])));
        let normal = graph.evaluate_columns(&cols, Default::default()).await;
        let traced = graph.evaluate_columns(&cols, traced()).await;
        let Some(Traced::Columns(batch)) = &traced.traces else {
            panic!("column trace")
        };
        for (row, hits) in [24, 12].into_iter().enumerate() {
            assert_eq!(normal.row(row).to_value(), traced.row(row).to_value());
            let expected = explicit(batch, row);
            inspect::record_columns();
            let doc = batch.document(row).unwrap();
            assert_eq!(doc.json(), expected);
            let work = inspect::columns();
            assert_eq!(count(&work, "trace table hits captured"), hits, "{work:?}");
            assert_eq!(count(&work, "trace encoded table tuples"), hits, "{work:?}");
            assert_eq!(count(&work, "trace table literal rows"), 2);
            assert_eq!(batch.json(row).unwrap(), expected);
        }
    }
}

#[tokio::test]
async fn a_wide_item_can_still_reference_an_actual_request_member() {
    let mut saved = json!({});
    for i in 0..8 {
        let name = format!("name{i}");
        saved[name.as_str()] = json!({"amount":i + 1});
    }
    let references: [Variable; 2] = [saved.into(), json!({"other":true}).into()];
    let fields = [("v", Column::new(Values::I64(&[1, 1])))];
    let child = Column::new(Values::Struct {
        fields: &fields,
        len: 2,
    });
    let cols = Columns::new(2)
        .column(
            "items",
            Column::new(Values::List {
                offsets: &[0, 1, 2],
                child: (&child).into(),
            }),
        )
        .column("saved", Column::new(Values::Any(&references)));
    let graph = Decision::from(chain(vec![wide_table(8, "quote")])).compiled_engine();
    let output = graph.evaluate_columns(&cols, traced()).await;
    let Some(Traced::Columns(batch)) = &output.traces else {
        panic!("column trace")
    };
    for row in [1, 0, 1] {
        let expected = explicit(batch, row);
        assert_eq!(expected.contains(r#""$ref":"request/saved""#), row == 0);
        inspect::record_columns();
        assert_eq!(batch.document(row).unwrap().json(), expected);
        let work = inspect::columns();
        assert_eq!(count(&work, "trace table hits captured"), row, "{work:?}");
        assert_eq!(batch.json(row).unwrap(), expected);
    }
}

#[tokio::test]
async fn nested_collect_additions_price_the_real_siblings_and_keep_them_on_return() {
    // A child patch has an inherited field outside the list. Only a
    // replacing child can lend the list as the caller's entire return.
    for (child_pass, extra) in [(true, false), (true, true), (false, true)] {
        let mut table = collect_write(0, 1);
        table["content"]["passThrough"] = json!(child_pass);
        table["content"]["rules"] = Value::Array(
            (0..64)
                .map(|i| json!({"_id":format!("r{i}"),"n":"","value":format!("n + {i}")}))
                .collect(),
        );
        let loader = Arc::new(MemoryLoader::default());
        loader.add("leaf", DecisionContent::Graph(chain(vec![table])));
        let call = json!({"id":"call","name":"call","type":"decisionNode","content":{
            "key":"leaf","outputPath":"quoted","passThrough":!child_pass
        }});
        let graph = Decision::from(chain(vec![call]))
            .with_loader(loader)
            .compiled_engine();
        let mut cols = Columns::new(1).column("n", Column::new(Values::I64(&[1])));
        if extra {
            cols = cols.column("another", Column::new(Values::I64(&[9])));
        }
        let normal = graph.evaluate_columns(&cols, Default::default()).await;
        let output = graph.evaluate_columns(&cols, traced()).await;
        assert_eq!(normal.row(0).to_value(), output.row(0).to_value());
        let result = output.row(0).to_value();
        let inherited = if child_pass {
            &result["quoted"]
        } else {
            &result
        };
        assert_eq!(inherited["n"], 1);
        if extra {
            assert_eq!(inherited["another"], 9);
        }
        assert_eq!(result["quoted"]["c0"].as_array().unwrap().len(), 64);
        let Some(Traced::Columns(batch)) = &output.traces else {
            panic!("column trace")
        };
        let expected = explicit(batch, 0);
        inspect::record_columns();
        let doc = batch.document(0).unwrap();
        let capture = inspect::columns();
        assert_eq!(
            count(&capture, "trace nested table hits"),
            64,
            "{capture:?}"
        );
        assert_eq!(
            count(&capture, "trace inherited table patches"),
            usize::from(extra)
        );
        assert_eq!(
            count(&capture, "trace inherited table literals"),
            usize::from(!extra)
        );
        assert_eq!(
            count(&capture, "trace inherited collection returns"),
            usize::from(child_pass)
        );
        assert_eq!(
            count(&capture, "trace table returns shared"),
            usize::from(!child_pass)
        );
        assert_eq!(count(&capture, "trace encoded table tuples"), 0);
        // The caller that retains the child's siblings still has to price
        // the entire returned object. Only this boundary builds records.
        assert_eq!(
            count(&capture, "record item objects"),
            64 * usize::from(child_pass),
            "{capture:?}"
        );
        inspect::record_columns();
        assert_eq!(doc.json(), expected);
        let encoded = inspect::columns();
        assert_eq!(count(&encoded, "trace encoded table tuples"), 64);
        assert_eq!(count(&encoded, "record item objects"), 0);
        assert_eq!(
            count(&encoded, "trace collection wire bytes copied") > 0,
            !child_pass
        );
        assert_eq!(batch.json(0).unwrap(), expected);
    }
}

#[test]
fn trace_membership_binds_unique_names_once_and_rechecks_the_actual_slot_count() {
    use super::native::{checked_equal, stable_equal, veq, Members};
    use zen_types::symbol::Symbol;
    use zen_types::variable::{Shape, VariableMap};

    // The names have identical length and the same short fingerprint.
    // A public shaped object can be wider than the normal spill point.
    let keys: Vec<_> = (0..41)
        .map(|i| Symbol::from(format!("guard-members-{i:02}")))
        .collect();
    let shape = Shape::of(&keys);
    let map = |count| VariableMap::from_shape(shape.clone(), vec![Variable::Bool(true); count]);
    inspect::record_columns();
    for count in [41, 0, 41, 40, 42, 41] {
        let value = map(count);
        let members = Members::bind(&value);
        assert_eq!(members.is_some(), count == 41);
        if let Some(members) = members {
            assert!(members.contains("guard-members-40"));
            assert!(!members.contains("guard-members-41"));
        }
    }
    let work = inspect::columns();
    assert_eq!(
        count(&work, "trace membership layouts bound"),
        1,
        "{work:?}"
    );
    assert_eq!(count(&work, "trace membership keys inspected"), 41);
    assert_eq!(count(&work, "trace membership arity rejected"), 3);

    let mut dup = keys.clone();
    dup[40] = keys[0].clone();
    let duplicate = VariableMap::from_shape(Shape::of(&dup), vec![Variable::Bool(true); 41]);
    inspect::record_columns();
    for _ in 0..4 {
        assert!(Members::bind(&duplicate).is_none());
    }
    let work = inspect::columns();
    assert_eq!(count(&work, "trace membership layouts bound"), 1);
    assert_eq!(count(&work, "trace membership keys inspected"), 41);
    let full = Variable::from_object(map(41));
    for other in [duplicate, map(40), map(42)] {
        let other = Variable::from_object(other);
        for (left, right) in [(&other, &full), (&full, &other)] {
            assert!(!veq(left, right));
            assert!(!stable_equal(left, right));
            assert_eq!(checked_equal(left, right), Some(false));
        }
    }
}

#[tokio::test]
async fn public_saved_arrays_cannot_hide_a_collect_result_or_index_a_missing_slot() {
    use zen_types::symbol::Symbol;
    use zen_types::variable::{Shape, VariableMap};

    // This value enters as an unrelated public column, through the same
    // snapshot and frozen observations as a real trace request.
    for width in [1, 2, 9] {
        let names: Vec<Symbol> = (0..width)
            .map(|i| match width {
                1 => Symbol::from("q"),
                2 => Symbol::from(if i == 0 { "a" } else { "b" }),
                _ => Symbol::from(format!("collision-name-{i:02}")),
            })
            .collect();
        let mut outputs = Vec::new();
        let mut expected_row = json!({});
        let mut rule = json!({"i":""});
        let mut values = Vec::new();
        for (i, name) in names.iter().enumerate() {
            let id = format!("v{i}");
            outputs.push(json!({"id":id,"field":name.as_str()}));
            rule[id.as_str()] = json!((i + 1).to_string());
            expected_row[name.as_str()] = json!(i + 1);
            values.push(Variable::from(json!(i + 1)));
        }
        let rules: Vec<_> = (0..8)
            .map(|i| {
                let mut rule = rule.clone();
                rule["_id"] = json!(format!("hit{i}"));
                rule
            })
            .collect();
        let table = json!({"id":"find","name":"find","type":"decisionTableNode","content":{
            "hitPolicy":"collect","inputs":[{"id":"i","field":"n"}],
            "outputPath":"found","outputs":outputs,"rules":rules
        }});
        let object = |keys: &[Symbol], cells: Vec<Variable>| {
            Variable::from_object(VariableMap::from_shape(Shape::of(keys), cells))
        };
        let valid = object(&names, values.clone());
        let mut reversed = names.clone();
        reversed.reverse();
        let mut longer = values.clone();
        longer.push(Variable::Null);
        let mut wrong = values.clone();
        wrong[0] = json!(99).into();
        let mut cases = vec![
            (valid.clone(), 0, true),
            (object(&names, values[..width - 1].to_vec()), 0, false),
            (object(&names, longer), 0, false),
            (object(&names, Vec::new()), 5, false),
            (object(&names, wrong), 0, false),
            (
                object(&reversed, values.iter().rev().cloned().collect()),
                0,
                true,
            ),
        ];
        if width > 1 {
            let mut duplicates = names.clone();
            let mut cells = values.clone();
            duplicates[width - 1] = names[0].clone();
            cells[width - 1] = values[0].clone();
            cases.push((object(&duplicates, cells), 0, false));
        }
        let saved: Vec<_> = cases
            .iter()
            .map(|(item, at, _)| {
                let mut items = vec![valid.clone(); 8];
                items[*at] = item.clone();
                Variable::from_array(items)
            })
            .collect();
        let n = vec![1; saved.len()];
        let input = Columns::new(saved.len())
            .column("n", Column::new(Values::I64(&n)))
            .column("saved", Column::new(Values::Any(&saved)));
        for nested in [false, true] {
            let loader = Arc::new(MemoryLoader::default());
            let graph = if nested {
                loader.add("child", DecisionContent::Graph(chain(vec![table.clone()])));
                chain(vec![
                    json!({"id":"call","name":"call","type":"decisionNode","content":{
                        "key":"child","outputPath":"wrapped"
                    }}),
                ])
            } else {
                chain(vec![table.clone()])
            };
            let graph = Decision::from(graph).with_loader(loader).compiled_engine();
            let output = graph.evaluate_columns(&input, traced()).await;
            assert!(
                output.errors.iter().all(Option::is_none),
                "{:?}",
                output.errors
            );
            let Some(Traced::Columns(batch)) = &output.traces else {
                panic!("column trace")
            };
            for (row, (_, _, reference)) in cases.iter().enumerate() {
                let result = output.row(row).to_value();
                let found = if nested {
                    &result["wrapped"]["found"]
                } else {
                    &result["found"]
                };
                assert_eq!(found, &json!(vec![expected_row.clone(); 8]));
                let expected = explicit(batch, row);
                assert_eq!(
                    expected.contains(r#""$ref":"request/saved""#),
                    *reference,
                    "width {width}, nested {nested}, row {row}: {expected}"
                );
                assert_eq!(batch.document(row).unwrap().json(), expected);
                assert_eq!(batch.json(row).unwrap(), expected);
                if !*reference {
                    let decoded = unpacked(&expected);
                    let returned = &decoded["nodes"][1]["output"];
                    let value = if nested {
                        &returned["wrapped"]["found"]
                    } else {
                        &returned["found"]
                    };
                    assert_eq!(value, found, "{expected}");
                }
            }
        }
    }
}

// Exercise the public shape constructor through Any columns. Keep the
// operand inside a list until the table actually selects its value.
fn saved_object(names: &[&str], values: Vec<Variable>) -> Variable {
    use zen_types::symbol::Symbol;
    use zen_types::variable::{Shape, VariableMap};

    let keys: Vec<_> = names
        .iter()
        .map(|s| Symbol::from((*s).to_owned()))
        .collect();
    Variable::from_object(VariableMap::from_shape(Shape::of(&keys), values))
}

fn saved_table(id: &str, field: &str, index: usize, pass: bool) -> Value {
    json!({"id":id,"name":id,"type":"decisionTableNode","content":{
        "hitPolicy":"first","passThrough":pass,"inputs":[{"id":"i","field":"n"}],
        "outputs":[{"id":"o","field":field}],
        "rules":[{"_id":"selected","i":"","o":format!("saved[{index}]")}]
    }})
}

// These examples use a single addition on an inherited object. Decode
// that actual edit, including escaped pointers and opaque wire literals.
fn add_member(mut base: Value, edit: &Value) -> Value {
    assert_eq!(edit.as_object().unwrap().len(), 1, "{edit}");
    let sets = edit["$set"].as_object().unwrap();
    assert_eq!(sets.len(), 1, "{edit}");
    let (pointer, value) = sets.iter().next().unwrap();
    let mut slot = &mut base;
    for name in pointer.strip_prefix('/').unwrap().split('/') {
        let key = name.replace("~1", "/").replace("~0", "~");
        slot = &mut slot[key.as_str()];
    }
    *slot = value.get("$literal").unwrap_or(value).clone();
    base
}

#[tokio::test]
async fn pass_through_table_sets_the_complete_irregular_subtree() {
    let extra = saved_object(&[], vec![Variable::Bool(true)]);
    let duplicate = saved_object(
        &["x", "x"],
        vec![json!({"a":1}).into(), json!({"b":2}).into()],
    );
    let cases = [
        (extra.clone(), "/copied", json!({})),
        (saved_object(&["unused"], vec![]), "/copied", json!({})),
        (
            saved_object(&["a", "b"], vec![json!(3).into()]),
            "/copied",
            json!({"a":3}),
        ),
        (duplicate.clone(), "/copied", json!({"x":{"b":2}})),
        (
            saved_object(&["a/~"], vec![extra]),
            "/copied/a~1~0",
            json!({"a/~":{}}),
        ),
        (
            saved_object(&["a/~"], vec![duplicate]),
            "/copied/a~1~0",
            json!({"a/~":{"x":{"b":2}}}),
        ),
        (
            saved_object(
                &["$ref", "$ref"],
                vec![json!("wrong").into(), json!("raw").into()],
            ),
            "/copied",
            json!({"$ref":"raw"}),
        ),
    ];
    let saved: Vec<_> = cases
        .iter()
        .map(|(v, _, _)| Variable::from_array(vec![v.clone()]))
        .collect();
    let n = vec![1; saved.len()];
    let cols = Columns::new(saved.len())
        .column("n", Column::new(Values::I64(&n)))
        .column("saved", Column::new(Values::Any(&saved)));
    let graph =
        Decision::from(chain(vec![saved_table("copy", "copied", 0, true)])).compiled_engine();
    let output = graph.evaluate_columns(&cols, traced()).await;
    assert!(
        output.errors.iter().all(Option::is_none),
        "{:?}",
        output.errors
    );
    let Some(Traced::Columns(batch)) = &output.traces else {
        panic!("column trace")
    };
    let requests: Vec<_> = saved
        .iter()
        .map(|v| saved_object(&["n", "saved"], vec![json!(1).into(), v.clone()]))
        .collect();
    let many = graph.evaluate_batch(&requests, traced()).await;
    for (row, ((_, path, visible), reply)) in cases.iter().zip(many).enumerate() {
        let expected = json!({"n":1, "saved":[visible], "copied":visible});
        let verify = |text: &str| {
            let decoded = unpacked(text);
            let edit = &decoded["nodes"][1]["output"];
            assert!(edit["$set"].get(*path).is_some(), "{text}");
            if visible.get("$ref").is_some() {
                assert_eq!(&edit["$set"][*path]["$literal"], visible);
            }
            assert_eq!(
                add_member(requests[row].to_value(), edit),
                expected,
                "{text}"
            );
        };
        assert_eq!(output.row(row).to_value(), expected);
        let exact = explicit(batch, row);
        assert_eq!(batch.document(row).unwrap().json(), exact);
        assert_eq!(batch.json(row).unwrap(), exact);
        verify(&exact);
        let single = graph
            .evaluate_with_opts(requests[row].clone(), traced())
            .await
            .unwrap();
        for result in [single, reply.unwrap()] {
            assert_eq!(result.result.to_value(), expected);
            verify(result.trace.unwrap().as_v1().unwrap().json());
        }
    }
}

fn saved_join(source: &str) -> Decision {
    let graph: Arc<GraphContent> = Arc::new(
        serde_json::from_value(json!({
            "nodes":[
                {"type":"inputNode","id":"input","name":"input"},
                saved_table("first", "z", 0, false),
                saved_table("second", "z", 1, false),
                expression("observe", source),
                {"type":"outputNode","id":"output","name":"output"}
            ],
            "edges":[
                {"id":"0","sourceId":"input","targetId":"first"},
                {"id":"1","sourceId":"input","targetId":"second"},
                // The walker visits incoming edges in reverse insertion order.
                // Merge the second table's patch into the first table's base.
                {"id":"2","sourceId":"second","targetId":"observe"},
                {"id":"3","sourceId":"first","targetId":"observe"},
                {"id":"4","sourceId":"observe","targetId":"output"}
            ]
        }))
        .unwrap(),
    );
    Decision::from(graph).compiled_engine()
}

#[tokio::test]
async fn merging_first_hit_tables_uses_the_visible_keys_of_public_objects() {
    // Read the whole joined receiver. Looking up a single field in the
    // expression would allow an unrelated projection to hide a bad slot.
    let graph = saved_join("z");
    let mut saved = Vec::new();
    let mut expected = Vec::new();
    for nested in [false, true] {
        let wrap = |v| {
            if nested {
                saved_object(&["inner"], vec![v])
            } else {
                v
            }
        };
        for (base, patch, result) in [
            (
                saved_object(&["x"], vec![]),
                json!({"x":null}).into(),
                json!({}),
            ),
            (
                saved_object(&["hole", "x"], vec![]),
                json!({"x":2}).into(),
                json!({"x":2}),
            ),
            (
                saved_object(&["a"], vec![json!(1).into(), json!(9).into()]),
                json!({"x":2}).into(),
                json!({"a":1,"x":2}),
            ),
            (
                json!({"a":1}).into(),
                saved_object(&["x", "hole"], vec![json!(2).into()]),
                json!({"a":1,"x":2}),
            ),
        ] {
            saved.push(Variable::from_array(vec![wrap(base), wrap(patch)]));
            expected.push(if nested {
                json!({"inner":result})
            } else {
                result
            });
        }
    }
    let n = vec![1; saved.len()];
    let cols = Columns::new(saved.len())
        .column("n", Column::new(Values::I64(&n)))
        .column("saved", Column::new(Values::Any(&saved)));
    let requests: Vec<_> = saved
        .iter()
        .map(|v| saved_object(&["n", "saved"], vec![json!(1).into(), v.clone()]))
        .collect();
    let original: Vec<_> = requests.iter().map(Variable::to_value).collect();
    for trace in [false, true] {
        let opts = || EvaluationOptions {
            trace,
            ..Default::default()
        };
        let output = graph.evaluate_columns(&cols, opts()).await;
        assert!(
            output.errors.iter().all(Option::is_none),
            "{:?}",
            output.errors
        );
        let many = graph.evaluate_batch(&requests, opts()).await;
        assert_eq!(many.len(), expected.len());
        for (row, reply) in many.into_iter().enumerate() {
            let result = json!({"x":expected[row]});
            assert_eq!(output.row(row).to_value(), result, "row {row}");
            let single = graph
                .evaluate_with_opts(requests[row].clone(), opts())
                .await
                .unwrap();
            for response in [single, reply.unwrap()] {
                assert_eq!(response.result.to_value(), result, "row {row}");
                assert_eq!(response.trace.is_some(), trace);
                if let Some(doc) = response.trace {
                    assert!(unpacked(doc.as_v1().unwrap().json())["nodes"].is_array());
                }
            }
            if trace {
                let Some(Traced::Columns(batch)) = &output.traces else {
                    panic!("column trace")
                };
                let level = batch.recorded(row);
                let observed = level
                    .records
                    .iter()
                    .find(|record| {
                        level.template.node(record.slot).unwrap().node.id.as_ref() == "observe"
                    })
                    .unwrap();
                assert_eq!(observed.input.to_value(), json!({"z":expected[row]}));
                let exact = explicit(batch, row);
                assert_eq!(batch.document(row).unwrap().json(), exact);
                assert_eq!(batch.json(row).unwrap(), exact);
            }
        }
        assert_eq!(
            requests.iter().map(Variable::to_value).collect::<Vec<_>>(),
            original
        );
    }
}

#[tokio::test]
async fn duplicate_merge_input_does_not_hide_the_childs_recorded_input() {
    let graph = saved_join("z.x.a");
    let duplicate = saved_object(&["x", "x"], vec![json!({"a":1}).into(), json!({}).into()]);
    let saved = [Variable::from_array(vec![
        json!({"x":{}}).into(),
        duplicate,
    ])];
    let cols = Columns::new(1)
        .column("n", Column::new(Values::I64(&[1])))
        .column("saved", Column::new(Values::Any(&saved)));
    let output = graph.evaluate_columns(&cols, traced()).await;
    assert!(output.errors[0].is_none(), "{:?}", output.errors);
    let Some(Traced::Columns(batch)) = &output.traces else {
        panic!("column trace")
    };
    let exact = explicit(batch, 0);
    assert_eq!(batch.document(0).unwrap().json(), exact);
    assert_eq!(batch.json(0).unwrap(), exact);
    let level = batch.recorded(0);
    let observed = level
        .records
        .iter()
        .find(|record| level.template.node(record.slot).unwrap().node.id.as_ref() == "observe")
        .unwrap();
    let actual = observed.input.to_value();
    let decoded = unpacked(&exact);
    let nodes = decoded["nodes"].as_array().unwrap();
    let find = |id: &str| nodes.iter().find(|node| node["id"] == id).unwrap();
    // Both parents decode to this same object. A merge of their wire
    // values cannot contribute the shadowed member from the second one.
    let inherited = json!({"z":{"x":{}}});
    assert_eq!(find("first")["output"], inherited);
    assert_eq!(find("second")["output"], inherited);
    assert_eq!(actual, json!({"z":{"x":{"a":1}}}));
    let edit = &find("observe")["input"];
    let reconstructed = if edit.get("$set").is_some() {
        add_member(inherited, edit)
    } else {
        edit.clone()
    };
    assert_eq!(reconstructed, actual, "{exact}");
}
