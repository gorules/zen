//! Run with --release --test distributions -- --ignored --nocapture.
//! REPS controls samples per case. FILTER selects a substring of a case ID.
#[allow(dead_code)]
#[path = "support/stream.rs"]
mod stream;
use serde_json::{json, Value};
use std::sync::Arc;
use std::{hint::black_box, time::Instant};
use zen_engine::{
    diagnostics,
    loader::MemoryLoader,
    model::{DecisionContent, GraphContent},
    policy::{EvaluateRequest, PolicyWorkspace},
    Decision, EngineVersion, EvaluationOptions, Selection, View,
};
use zen_expression::lane::{Column, Columns, Values};
fn measure<T>(name: &str, mode: &str, rows: usize, trace: bool, mut run: impl FnMut() -> T) {
    let filter = std::env::var("FILTER").unwrap_or_default();
    let id = format!("{name}/{mode}/{trace}/{rows}");
    if !id.contains(&filter) {
        return;
    }
    for _ in 0..8 {
        drop(black_box(run()));
    }
    let (allocs, bytes, live, blocks) = stream::footprint(&mut run);
    if !trace
        && matches!(mode, "columns" | "wide")
        && matches!(
            name,
            "inline" | "nested" | "policy" | "imported" | "identity"
        )
    {
        assert_eq!(allocs as isize, blocks, "temporary allocation in {id}");
        assert_eq!(bytes as isize, live, "temporary bytes in {id}");
    }
    diagnostics::set_census(true);
    drop(black_box(run()));
    diagnostics::set_census(false);
    let moves: Vec<_> = diagnostics::movement()
        .iter()
        .map(|m| (m.operation, m.calls, m.rows, m.bytes))
        .collect();
    let census = diagnostics::census();
    let mut samples = vec![];
    let reps = std::env::var("REPS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(51)
        .max(1);
    for _ in 0..reps {
        let now = Instant::now();
        drop(black_box(run()));
        samples.push(now.elapsed().as_nanos());
    }
    samples.sort_unstable();
    println!(
        "ZEN {}",
        json!({"id":id,"p50":samples[reps/2],"p95":samples[reps*95/100],"allocs":allocs,"bytes":bytes,"live":live,"blocks":blocks,"moves":moves,"census":census})
    );
}
fn graph(kind: &str, body: Value) -> GraphContent {
    serde_json::from_value(json!({"nodes":[{"id":"in","name":"in","type":"inputNode"},{"id":"f","name":"f","type":kind,"content":body},{"id":"out","name":"out","type":"outputNode"}],"edges":[{"id":"e","sourceId":"in","targetId":"f"},{"id":"o","sourceId":"f","targetId":"out"}]})).unwrap()
}
fn projection(x: &str, y: &str) -> GraphContent {
    graph(
        "expressionNode",
        json!({"expressions":[{"id":"s","key":"customer.status","value":x},{"id":"t","key":"customer.eligible","value":y}]}),
    )
}
#[test]
#[ignore]
fn distributions() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let calc = Arc::new(projection("a + b + c", "$.customer.status > 100"));
    let loader = Arc::new(MemoryLoader::default());
    loader.add("child", DecisionContent::Graph(calc.clone()));
    let policy = policies();
    let path: Arc<str> = Arc::from("p");
    for n in [1usize, 17, 256, 1025] {
        let a: Vec<_> = (0..n).map(|i| ((i * 13 + 51) % 113) as i64).collect();
        let b: Vec<_> = (0..n).map(|i| ((i * 53) % 77) as i64).collect();
        let c: Vec<_> = (0..n).map(|i| ((i * i) % 201) as i64 - 87).collect();
        let cols = Columns::new(n)
            .column("a", Column::new(Values::I64(&a)))
            .column("b", Column::new(Values::I64(&b)))
            .column("c", Column::new(Values::I64(&c)));
        let mut valid = vec![u64::MAX; n.div_ceil(64)];
        for i in (3..n).step_by(23) {
            valid[i / 64] &= !(1u64 << (i % 64));
        }
        let nullable = Columns::new(n)
            .column("a", Column::with_validity(Values::I64(&a), &valid, 0))
            .column("b", Column::new(Values::I64(&b)))
            .column("c", Column::new(Values::I64(&c)));
        let descriptions = vec!["unrelated"; n];
        let wide = wide_columns(&a, &b, &c)
            .column("extra", Column::new(Values::I64(&c)))
            .column(
                "description",
                Column::with_validity(Values::Strs(&descriptions), &valid, 0),
            );
        let rows: Vec<_> = (0..n).map(|i| cols.row(i)).collect();
        for trace in [false, true] {
            let options = EvaluationOptions {
                trace,
                ..Default::default()
            };
            for name in ["policy", "imported"] {
                let path = if name == "imported" {
                    Arc::from(name)
                } else {
                    path.clone()
                };
                let requests: Vec<_> = rows
                    .iter()
                    .map(|r| EvaluateRequest {
                        policy_path: path.clone(),
                        input: r.clone(),
                        goals: vec![],
                        trace,
                    })
                    .collect();
                if n == 1 {
                    measure(name, "single", n, trace, || {
                        policy.evaluate_pinned(&requests[0], &options).unwrap()
                    })
                }
                measure(name, "batch", n, trace, || {
                    policy.evaluate_batch_pinned(&requests, &options)
                });
                measure(name, "columns", n, trace, || {
                    policy
                        .evaluate_columns_pinned(&path, &[], &cols, &options)
                        .unwrap()
                });

                measure(name, "nullable", n, trace, || {
                    policy
                        .evaluate_columns_pinned(&path, &[], &nullable, &options)
                        .unwrap()
                });
                measure(name, "wide", n, trace, || {
                    policy
                        .evaluate_columns_pinned(&path, &[], &wide, &options)
                        .unwrap()
                });
            }
            for (name, doc) in [
                ("inline", calc.clone()),
                (
                    "nested",
                    Arc::new(graph("decisionNode", json!({"key":"child"}))),
                ),
                (
                    "holdout",
                    Arc::new(projection("a > b ? a * b : c", "a + c >= b")),
                ),
                ("identity", Arc::new(projection("a", "b"))),
            ] {
                let v1 = Decision::from(doc)
                    .with_loader(loader.clone())
                    .with_version(EngineVersion::V1);
                let d = v1.compiled_engine();
                if n == 1 {
                    measure(name, "v1", n, trace, || {
                        rt.block_on(v1.evaluate_with_opts(rows[0].clone(), options))
                            .unwrap()
                    });
                    measure(name, "single", n, trace, || {
                        rt.block_on(d.evaluate_with_opts(rows[0].clone(), options))
                            .unwrap()
                    });
                }
                let result = rt.block_on(d.evaluate_columns(&cols, options));
                assert!(
                    result.errors.iter().all(Option::is_none),
                    "{name}: {:?}",
                    result.errors[0]
                );
                let reference = rt
                    .block_on(v1.evaluate_with_opts(rows[n - 1].clone(), options))
                    .unwrap();
                assert_eq!(
                    reference.result.to_value(),
                    result.row(n - 1).to_value(),
                    "{name} {n}"
                );
                measure(name, "batch", n, trace, || {
                    rt.block_on(d.evaluate_batch(&rows, options))
                });
                if matches!(name, "inline" | "nested") {
                    measure(name, "wide", n, trace, || {
                        rt.block_on(d.evaluate_columns(&wide, options))
                    });
                }
                measure(name, "nullable", n, trace, || {
                    rt.block_on(d.evaluate_columns(&nullable, options))
                });
                measure(name, "columns", n, trace, || {
                    rt.block_on(d.evaluate_columns(&cols, options))
                });
                if trace && n == 256 {
                    measure(name, "json", n, trace, || {
                        let out = rt.block_on(d.evaluate_columns(&cols, options));
                        let mut text = String::new();
                        out.traces().unwrap().write_all(&mut text);
                        text
                    });
                }
            }
        }
    }
}

// Irregular, nested physical arrays including empty parent and child spans.
#[tokio::test]
async fn nested_lists_borrow_their_offsets_and_execute_one_leaf_program() {
    use zen_expression::lane::Dictionary;
    let leaf = graph(
        "expressionNode",
        json!({"expressions":[{"id":"c","key":"net","value":"cost * 3"}]}),
    );
    let call = |name: &str| {
        graph(
            "decisionNode",
            json!({"key":name,"executionMode":"loop","inputField":"lines","outputPath":"totals"}),
        )
    };
    let loader = Arc::new(MemoryLoader::default());
    loader.add("leaf", DecisionContent::Graph(Arc::new(leaf)));
    loader.add("branch", DecisionContent::Graph(Arc::new(call("leaf"))));
    let d = Decision::from(call("branch"))
        .with_loader(loader)
        .compiled_engine();
    let prices = [9, 1, 2, 0, 3, 4];
    let leaves = [("cost", Column::new(Values::I64(&prices)))];
    let leaf = Column::new(Values::Struct {
        fields: &leaves,
        len: prices.len(),
    });
    let ends = [0, 2, 2, 3, 6];
    let inner = [(
        "lines",
        Column::new(Values::List {
            offsets: &ends,
            child: Dictionary::Column(&leaf),
        }),
    )];
    let branch = Column::new(Values::Struct {
        fields: &inner,
        len: 4,
    });
    let outer = [0, 0, 3, 4];
    let input = Columns::new(3).column(
        "lines",
        Column::new(Values::List {
            offsets: &outer,
            child: Dictionary::Column(&branch),
        }),
    );
    diagnostics::set_census(true);
    let result = d.evaluate_columns(&input, Default::default()).await;
    diagnostics::set_census(false);
    let counters = diagnostics::census();
    let moves = diagnostics::movement();
    assert!(moves.iter().all(|m| m.operation != "input record"));
    assert_eq!(counters.len(), 1);
    assert_eq!((counters[0].1, counters[0].2), (1, 6));
    let (p, child) = result.columns[0].1.items().unwrap();
    assert!(std::ptr::eq(p, outer.as_slice()));
    let (p, _) = child.columns[0].1.items().unwrap();
    assert!(std::ptr::eq(p, ends.as_slice()));
    assert_eq!(result.row(0).to_value(), json!({"totals":[]}));
    assert_eq!(
        result.row(1).to_value(),
        json!({"totals":[{"totals":[{"net":27},{"net":3}]},{"totals":[]},{"totals":[{"net":6}]}]})
    );
    let view = View::from(&input);
    let selected = view.select(Selection::Indices(&[2, 0, 2, 1])).unwrap();
    begin();
    let reordered = d.evaluate_view(selected, Default::default()).await;
    diagnostics::set_census(false);
    let calls = diagnostics::census();
    assert_eq!((calls.len(), calls[0].1, calls[0].2), (1, 1, 9));
    assert!(diagnostics::movement()
        .iter()
        .all(|m| m.operation != "input record"));
    for (i, j) in [2, 0, 2, 1].into_iter().enumerate() {
        assert_eq!(reordered.row(i).to_value(), result.row(j).to_value());
    }
    for i in 0..3 {
        let interpreted = d
            .with_version(EngineVersion::V1)
            .evaluate(input.row(i))
            .await
            .unwrap();
        assert_eq!(result.row(i).to_value(), interpreted.result.to_value());
    }
}
#[tokio::test]
async fn physical_aliases_do_not_copy_the_input_buffers() {
    let a = [11i64, 12, 13];
    let b = [true, false, true];
    let bits = [5u64];
    let input = Columns::new(3)
        .column("a", Column::new(Values::I64(&a)))
        .column(
            "b",
            Column::new(Values::Bool {
                bits: &bits,
                offset: 0,
            }),
        );
    let d = Decision::from(projection("a", "b")).compiled_engine();
    let result = d.evaluate_columns(&input, Default::default()).await;
    assert!(
        matches!(result.columns[0].1.column().values,Values::I64(v) if std::ptr::eq(v,a.as_slice()))
    );
    assert!(
        matches!(result.columns[1].1.column().values,Values::Bool{bits:v,..} if std::ptr::eq(v,bits.as_slice()))
    );
    for i in 0..3 {
        assert_eq!(
            result.row(i).to_value(),
            json!({"customer":{"status":a[i],"eligible":b[i]}})
        );
    }
}

fn wide_columns<'a>(a: &'a [i64], b: &'a [i64], c: &'a [i64]) -> Columns<'a> {
    let mut input = Columns::new(a.len())
        .column("a", Column::new(Values::I64(a)))
        .column("b", Column::new(Values::I64(b)))
        .column("c", Column::new(Values::I64(c)));
    for name in [
        "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r",
    ] {
        input = input.column(name, Column::new(Values::I64(b)));
    }
    input
}
fn policies() -> PolicyWorkspace {
    let mut policy = PolicyWorkspace::new().with_version(EngineVersion::V2);
    let properties: Vec<_> = ["a", "b", "c"]
        .into_iter()
        .map(|name| json!({"id":name,"name":name,"type":"number","array":false,"optional":false}))
        .collect();
    policy.set_policy("p",serde_json::from_value(json!({"blocks":[
 {"id":"dm","type":"dataModel","props":{"data":{"name":"platform","scope":"global","properties":properties}}},
 {"id":"s","type":"expression","props":{"data":{"key":"status","value":"a + b + c"}}},
 {"id":"t","type":"expression","props":{"data":{"key":"eligible","value":"status > 100"}}}
 ]})).unwrap());
    policy.set_policy(
        "imported",
        serde_json::from_value(json!({"imports":["p"],"blocks":[]})).unwrap(),
    );
    policy
}
fn begin() {
    diagnostics::movement();
    diagnostics::census();
    diagnostics::set_census(true);
}
fn end(rows: usize, exceptions: usize) {
    diagnostics::set_census(false);
    let timing = diagnostics::census();
    let work = diagnostics::movement();
    assert_eq!(timing.len(), 1, "{timing:?} {work:?}");
    assert_eq!((timing[0].1, timing[0].2), (1, rows));
    assert_eq!(
        work.iter()
            .filter(|m| matches!(
                m.operation,
                "input record"
                    | "projected roots"
                    | "result record"
                    | "validate row"
                    | "validate layout"
                    | "isolate request"
            ))
            .map(|m| m.rows)
            .sum::<usize>(),
        exceptions,
        "{work:?}"
    );
    assert!(work.iter().all(|m| m.bytes == 0), "{work:?}");
}
#[tokio::test]
async fn fresh_buffers_and_masks_cross_boundaries_without_reconstructing_records() {
    let child = Arc::new(projection("a + b + c", "$.customer.status > 100"));
    let loader = Arc::new(MemoryLoader::default());
    loader.add("leaf", DecisionContent::Graph(child.clone()));
    let graphs = [
        Decision::from(child).compiled_engine(),
        Decision::from(graph("decisionNode", json!({"key":"leaf"})))
            .with_loader(loader)
            .compiled_engine(),
    ];
    let ws = policies();
    let values = [2i64, 7, 150];
    let fresh = [10i64, 25, 100];
    let all = [7u64];
    let sparse = [5u64];
    for wide in [false, true] {
        for trace in [false, true] {
            let options = EvaluationOptions {
                trace,
                ..Default::default()
            };
            for (a, bits, missing) in [(&values, &all, false), (&fresh, &sparse, true)] {
                let mut input = Columns::new(3)
                    .column("a", Column::with_validity(Values::I64(a), bits, 0))
                    .column("b", Column::new(Values::I64(&values)))
                    .column("c", Column::new(Values::I64(&values)));
                if wide {
                    input = input
                        .column("unrelated", Column::new(Values::I64(&fresh)))
                        .column(
                            "description",
                            Column::with_validity(Values::Strs(&["one", "", "three"]), &sparse, 0),
                        );
                }
                for d in &graphs {
                    if !missing {
                        let _ = d.evaluate_columns(&input, options).await;
                    }
                    let before = diagnostics::plans();
                    begin();
                    let out = d.evaluate_columns(&input, options).await;
                    end(3, 0);
                    assert_eq!(diagnostics::plans(), before);
                    assert_eq!(out.row(0).to_value()["customer"]["status"], json!(a[0] + 4));
                    assert_eq!(out.row(2).to_value()["customer"]["eligible"], true);
                    assert_eq!(out.trace_json(0).is_some(), trace);
                    let reference = d
                        .with_version(EngineVersion::V1)
                        .evaluate(input.row(1))
                        .await;
                    assert_eq!(out.errors[1].is_some(), reference.is_err());
                    if let Ok(reference) = reference {
                        assert_eq!(out.row(1).to_value(), reference.result.to_value());
                    }
                }
                for path in ["p", "imported"] {
                    let path = Arc::from(path);
                    if !missing {
                        let _ = ws
                            .evaluate_columns_pinned(&path, &[], &input, &options)
                            .unwrap();
                    }
                    begin();
                    let out = ws
                        .evaluate_columns_pinned(&path, &[], &input, &options)
                        .unwrap();
                    end(3, usize::from(missing));
                    assert_eq!(out.row(0).to_value()["status"], json!(a[0] + 4));
                    assert_eq!(out.errors[1].is_some(), missing);
                    assert_eq!(out.trace_json(0).is_some(), trace);
                }
            }
        }
    }
}

// Producer versions from two branches feed a third program. No input
// record, join object or intermediate export is needed on this path.
#[tokio::test]
async fn disjoint_branches_feed_lane_as_columns() {
    let mut doc = json!({"nodes":[{"id":"i","name":"i","type":"inputNode"},{"id":"o","name":"o","type":"outputNode"}],"edges":[]});
    for (id, key, expr) in [
        ("x", "x", "a + 1"),
        ("y", "y", "b * 2"),
        ("z", "sum", "x + y"),
    ] {
        doc["nodes"].as_array_mut().unwrap().push(json!({"id":id,"name":id,"type":"expressionNode","content":{"expressions":[{"id":id,"key":key,"value":expr}]}}));
    }
    for (a, b) in [("i", "x"), ("i", "y"), ("x", "z"), ("y", "z"), ("z", "o")] {
        doc["edges"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":format!("{a}-{b}"),"sourceId":a,"targetId":b}));
    }
    let d = Decision::from(serde_json::from_value::<GraphContent>(doc).unwrap()).compiled_engine();
    let input = Columns::new(3)
        .column("a", Column::new(Values::I64(&[1, 2, 3])))
        .column("b", Column::new(Values::I64(&[4, 5, 6])));
    begin();
    let output = d.evaluate_columns(&input, Default::default()).await;
    diagnostics::set_census(false);
    let calls = diagnostics::census();
    assert_eq!(calls.len(), 1);
    assert_eq!((calls[0].1, calls[0].2), (3, 9));
    assert!(diagnostics::movement().is_empty());
    for i in 0..3 {
        let expected = d
            .with_version(EngineVersion::V1)
            .evaluate(input.row(i))
            .await
            .unwrap();
        assert_eq!(expected.result.to_value(), output.row(i).to_value());
    }
}

#[tokio::test]
async fn borrowed_views_publish_reusable_values() {
    let a = Decision::from(graph(
        "expressionNode",
        json!({"expressions":[{"id":"n","key":"n","value":"x + 1"}]}),
    ))
    .compiled_engine();
    let b = Decision::from(graph(
        "expressionNode",
        json!({"expressions":[{"id":"z","key":"z","value":"n * 2"}]}),
    ))
    .compiled_engine();
    let doc = json!({"x":4,"irrelevant":[true,{"v":2}]});
    let var = zen_engine::Variable::from(&doc);
    let input = Columns::new(1).column("x", Column::new(Values::I64(&[4])));
    for view in [View::from(&doc), View::from(&var), View::from(&input)] {
        let first = a.evaluate_view(view, Default::default()).await;
        begin();
        let out = b
            .evaluate_view(View::from(&first), Default::default())
            .await;
        diagnostics::set_census(false);
        let calls = diagnostics::census();
        assert_eq!((calls.len(), calls[0].1, calls[0].2), (1, 1, 1));
        assert!(diagnostics::movement()
            .iter()
            .all(|m| !m.operation.contains("record")));
        assert_eq!(serde_json::to_value(&out).unwrap(), json!([{"z":10}]));
        assert_eq!(out.records().into_iter().len(), 1);
    }
    let workspace = policies();
    let json = json!({"a":10,"b":40,"c":55});
    let out = workspace
        .evaluate_view(
            &Arc::from("imported"),
            &[],
            View::from(&json),
            &Default::default(),
        )
        .unwrap();
    assert_eq!(out.row(0).to_value()["eligible"], true);
    assert_eq!(json.get("eligible"), None);
}

#[tokio::test]
async fn selections_preserve_order_and_layout_rebinding() {
    let calc = Decision::from(graph(
        "expressionNode",
        json!({"expressions":[{"id":"n","key":"n","value":"x * 3"}]}),
    ))
    .compiled_engine();
    let dynamic = vec![zen_engine::Variable::Null; 4];
    for x in [[3, 4, 5, 6], [4, 5, 6, 7]] {
        let columns = Columns::new(x.len())
            .column("other", Column::new(Values::Any(&dynamic)))
            .column("x", Column::new(Values::I64(&x)));
        let v = View::from(&columns);
        assert!(v.select(Selection::One(4)).is_none());
        for rows in [
            Selection::One(3),
            Selection::All(4),
            Selection::from(1..3),
            Selection::Indices(&[3, 0, 1, 3]),
            Selection::Indices(&[]),
        ] {
            let selected = v.select(rows).unwrap();
            begin();
            let out = calc.evaluate_view(selected, Default::default()).await;
            diagnostics::set_census(false);
            let calls = diagnostics::census();
            assert_eq!(calls[0].2, rows.len());
            assert!(diagnostics::movement()
                .iter()
                .all(|m| !m.operation.contains("record")));
            for (i, j) in rows.into_iter().enumerate() {
                assert_eq!(out.row(i).to_value(), json!({"n":x[j]*3}));
            }
        }
    }
}

#[tokio::test]
async fn selected_outputs_feed_policy_operands() {
    let decision = Decision::from(graph(
        "expressionNode",
        json!({"expressions":[
            {"id":"a","key":"a","value":"x+1"},
            {"id":"b","key":"b","value":"x*2"},
            {"id":"c","key":"c","value":"x-1"}
        ]}),
    ))
    .compiled_engine();
    let policy = policies();
    let path = Arc::from("imported");
    let rows = Selection::Indices(&[2, 0, 2, 1]);
    for (trace, numbers) in [(false, [2, 30, 40]), (true, [3, 12, 37])] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        let c = Columns::new(3).column("x", Column::new(Values::I64(&numbers)));
        let output = decision.evaluate_columns(&c, options).await;
        let v = View::from(&output);
        let selected = v.select(rows).unwrap();
        let _ = policy
            .evaluate_view(&path, &[], selected, &options)
            .unwrap();
        begin();
        let out = policy
            .evaluate_view(&path, &[], selected, &options)
            .unwrap();
        end(rows.len(), 0);
        for (i, j) in rows.into_iter().enumerate() {
            let x = numbers[j];
            assert_eq!(
                out.row(i).to_value(),
                json!({"a":x+1,"b":x*2,"c":x-1,"status":4*x,"eligible":4*x>100})
            );
            assert_eq!(
                out.columns[0].1.column().variable(i).to_value(),
                json!(x + 1)
            );
            assert_eq!(out.trace_json(i).is_some(), trace);
        }
    }
}
