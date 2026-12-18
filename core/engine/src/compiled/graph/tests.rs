use super::call::Call;
use super::Content;
use crate::compiled::composition::{chain, expression};
use crate::compiled::leaf::{Array, Leaf, Store as Buffer};
use crate::compiled::runtime::inspect::{instructions, record, Issued};
use crate::compiled::runtime::{Data, Domain, Op, Selector};
use crate::{
    loader::MemoryLoader,
    model::{DecisionContent, GraphContent},
    Decision, EvaluationOptions,
};
use serde_json::{json, Value};
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::{Column, Columns, Dictionary, Values};
use zen_expression::Variable;

fn graph(kind: &str, content: Value) -> Arc<Content> {
    let graph: GraphContent = serde_json::from_value(json!({
        "nodes": [
            {"id":"i", "name":"input", "type":"inputNode"},
            {"id":"op", "name":"op", "type":kind, "content":content},
            {"id":"o", "name":"output", "type":"outputNode"}
        ],
        "edges":[
            {"id":"a", "type":"edge", "sourceId":"i", "targetId":"op"},
            {"id":"b", "type":"edge", "sourceId":"op", "targetId":"o"}
        ]
    }))
    .unwrap();
    let mut content = Content::of(&graph);
    content.prepare();
    Arc::new(content)
}

fn program(source: &str) -> Arc<Content> {
    graph(
        "expressionNode",
        json!({
            "expressions": [{"id":"field", "key":"v", "value":source}]
        }),
    )
}

#[test]
fn only_escaping_snapshots_require_the_invoker_history() {
    for (source, expected) in [
        ("$nodes.input.o.k", false),
        ("$nodes.input", true),
        ("$nodes.input.$nodes.outer.x", true),
        ("keys($nodes)", true),
    ] {
        let child = program(source);
        let graph = Call::compiled(&child).unwrap();
        assert_eq!(
            graph.body.steps.iter().any(super::link::needs_parent),
            expected,
            "{source}"
        );
    }
}

#[test]
fn only_forwarded_input_lists_can_inherit_normalization() {
    for (selector, forwarded) in [
        ("items", true),
        ("items ?? []", true),
        ("map(items ?? [], {x: #.v})", false),
    ] {
        let parent = graph(
            "decisionNode",
            json!({
                "key":"leaf", "executionMode":"loop", "inputField":selector, "outputPath":"out"
            }),
        );
        let body = &Call::compiled(&parent).unwrap().body;
        let call = body
            .steps
            .iter()
            .find(|s| matches!(s.op, Op::Call(_)))
            .unwrap();
        assert!(call.map.is_some());
        match &call.select {
            Some(Selector::Path(path)) => assert_eq!(path.path(), Some(selector)),
            Some(Selector::List { fields, empty, .. }) => {
                assert!(*empty);
                assert_eq!(fields.is_empty(), forwarded, "{selector}");
            }
            _ => panic!("missing physical list selector"),
        }
    }
}

#[test]
fn selector_effects_belong_to_the_caller_even_without_a_target() {
    for (selector, writes) in [
        ("base.rate == 2", false),
        ("v = base; v", false),
        ("v = base; v.rate = 2; v", true),
    ] {
        let caller = graph(
            "decisionNode",
            json!({"key":"missing","inputField":selector}),
        );
        let body = &Call::compiled(&caller).unwrap().body;
        let call = body
            .steps
            .iter()
            .find(|s| matches!(s.op, Op::Call(_)))
            .unwrap();
        let Some(Selector::Expr(program)) = &call.select else {
            panic!("computed selector")
        };
        assert_eq!(program.program().shared_writes, writes, "{selector}");
    }
}

#[tokio::test]
async fn dynamic_selectors_keep_calls_and_transitive_draws_in_the_linked_program() {
    use crate::compiled::runtime::inspect::{capture, plans, Operands, Select};
    for available in [false, true] {
        let loader = Arc::new(MemoryLoader::default());
        loader.add(
            "middle",
            DecisionContent::Graph(chain(vec![map("leaf", "items ?? []")])),
        );
        if available {
            loader.add(
                "leaf",
                DecisionContent::Graph(chain(vec![expression("draw", "rand(100)")])),
            );
        }
        let root = chain(vec![
            json!({"type":"decisionNode","id":"load","name":"load",
            "content":{"key":"middle","inputField":"{items: xs}"}}),
        ]);
        let decision = Decision::from(root).with_loader(loader).compiled_engine();
        for trace in [false, true] {
            capture();
            let result = decision
                .evaluate_with_opts(
                    json!({"xs":[{},{}]}).into(),
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            assert_eq!(result.is_ok(), available);
            let plans = plans();
            let [program] = plans.as_slice() else {
                panic!("one linked invocation")
            };
            let steps = || {
                program
                    .functions
                    .iter()
                    .flat_map(|f| f.code.iter().map(|op| &op.step))
            };
            assert!(steps().all(|op| !matches!(op.operands, Operands::Host(_))));
            assert!(steps().any(|op| matches!(op.operands, Operands::Call(_))
                && matches!(op.select, Some(Select::Expr(_)))));
            assert!(steps().any(|op| op.map.is_some()
                && matches!(
                    (&op.operands, available),
                    (Operands::Call(_), true) | (Operands::Fail(_), false)
                )));
            assert_eq!(
                steps().any(|op| matches!(&op.operands,Operands::Compute(p) if p.code.0.draws)),
                available
            );
        }
    }
}

#[tokio::test]
async fn decision_selector_writes_stay_inside_their_column_row() {
    // All rows and both runs borrow the very same object. A different
    // amount in each row detects interference between successful calls.
    let shared = Variable::from(json!({"rate":-1}));
    let amounts: Vec<i64> = (1..=65).collect();
    let bases = vec![shared.clone(); amounts.len()];
    let rates = vec![-1_i64; amounts.len()];
    let rate = Column::new(Values::I64(&rates));
    let fields = [("rate", rate)];
    for (name, base) in [
        ("base", Column::new(Values::Any(&bases))),
        ("base.rate", rate),
        (
            "base",
            Column::new(Values::Struct {
                fields: &fields,
                len: amounts.len(),
            }),
        ),
    ] {
        let input = Columns::new(amounts.len())
            .column(name, base)
            .column("amount", Column::new(Values::I64(&amounts)));
        for available in [false, true] {
            let loader = Arc::new(MemoryLoader::default());
            if available {
                loader.add(
                    "read",
                    DecisionContent::Graph(chain(vec![expression("read", "rate")])),
                );
            }
            let call = json!({"type":"decisionNode","id":"call","name":"call","content":{
                "key":"read","inputField":"v = base; v.rate = amount; v",
                "passThrough":true,"outputPath":"after"
            }});
            let decision = Decision::from(chain(vec![call]))
                .with_loader(loader)
                .compiled_engine();
            for trace in [false, true] {
                record();
                let out = decision
                    .evaluate_columns(
                        &input,
                        EvaluationOptions {
                            trace,
                            ..Default::default()
                        },
                    )
                    .await;
                let ops = instructions();
                assert!(
                    ops.iter()
                        .any(|op| matches!(op, Issued::Call | Issued::Fail)),
                    "{ops:?}"
                );
                assert_eq!(shared.to_value(), json!({"rate":-1}));
                for (row, amount) in amounts.iter().enumerate() {
                    assert_eq!(out.errors[row].is_none(), available, "row {row}");
                    if available {
                        assert_eq!(
                            out.row(row).to_value(),
                            json!({
                                "base":{"rate":amount}, "amount":amount, "after":{"x":amount}
                            })
                        );
                    }
                }
            }
        }
        assert!(rates.iter().all(|&v| v == -1));
    }
}

#[tokio::test]
async fn a_nested_selector_updates_the_outer_loop_alias_only_in_its_private_row() {
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "read",
        DecisionContent::Graph(chain(vec![expression("read", "rate")])),
    );
    let selector = json!({"type":"decisionNode","id":"set","name":"set","content":{
        "key":"read","inputField":"v = base; v.rate = v.rate + 1; v"
    }});
    loader.add("update", DecisionContent::Graph(chain(vec![selector])));
    let map = json!({"type":"decisionNode","id":"map","name":"map","content":{
        "key":"update","inputField":"items","executionMode":"loop",
        "passThrough":true,"outputPath":"out"
    }});
    let decision = Decision::from(chain(vec![map]))
        .with_loader(loader)
        .compiled_engine();
    let shared = Variable::from(json!([{"base":{"rate":7}}]));
    let lists = vec![shared.clone(); 3];
    let input = Columns::new(lists.len()).column("items", Column::new(Values::Any(&lists)));
    for trace in [false, true] {
        let out = decision
            .evaluate_columns(
                &input,
                EvaluationOptions {
                    trace,
                    ..Default::default()
                },
            )
            .await;
        assert_eq!(shared.to_value(), json!([{"base":{"rate":7}}]));
        for row in 0..lists.len() {
            assert!(out.errors[row].is_none(), "{:?}", out.errors[row]);
            assert_eq!(
                out.row(row).to_value(),
                json!({
                    "items":[{"base":{"rate":8}}],
                    "out":[{"base":{"rate":8},"x":8}]
                })
            );
        }
    }
}

#[test]
fn a_table_lowers_to_a_lookup() {
    let table = graph(
        "decisionTableNode",
        json!({
            "hitPolicy":"first",
            "inputs":[{"id":"i","field":"x"}], "outputs":[{"id":"o","field":"rate"}],
            "rules":[{"_id":"r1", "i":"> 3", "o":"10"}, {"_id":"r2","i":"","o":"0"}]
        }),
    );
    let graph = Call::compiled(&table).unwrap();
    assert!(graph
        .body
        .steps
        .iter()
        .any(|s| matches!(s.op, Op::Lookup(_))));
    assert!(!graph.body.steps.iter().any(|s| matches!(s.op, Op::Host(_))));
}

#[test]
fn nested_maps_share_nullable_values_and_select_without_gathering() {
    let numbers = [7i64, 9, 11];
    let cells = Column::with_validity(Values::I64(&numbers), &[0b101], 0);
    let inner = Column::new(Values::List {
        offsets: &[0, 2, 2, 3],
        child: Dictionary::Column(&cells),
    });
    let outer = Column::new(Values::List {
        offsets: &[0, 2, 3],
        child: Dictionary::Column(&inner),
    });
    let input = Data::one("".into(), Leaf::input(outer, 2));
    let (first, invalid) = Domain::open(&input, "", false);
    assert!(invalid.is_empty());
    let (next, invalid) = Domain::open(&first.items, "", false);
    assert!(invalid.is_empty());
    assert_eq!(
        (next.range(0), next.range(1), next.range(2)),
        (0..2, 2..2, 2..3)
    );
    let field = &next.items.fields[0].1;
    let Values::I64(borrowed) = field.column().values else {
        panic!("a dense nested list lost its numeric storage");
    };
    assert!(std::ptr::eq(borrowed, numbers.as_slice()));
    assert!(matches!(field.get(1), Variable::Null));
    let (selected, _) = Domain::open(&first.items.pick(&Rc::from([1, 2])), "", false);
    assert_eq!((selected.range(0), selected.range(1)), (0..0, 0..1));
    assert!(matches!(&selected.items.fields[0].1, Leaf::Picked(_)));
    assert_eq!(selected.items.row(0).to_value(), json!(11));
    let (first, _) = Domain::open(&input.pick(&Rc::from([1])), "", false);
    let (second, _) = Domain::open(&first.items, "", false);
    assert_eq!(second.range(0), 0..1);
    assert_eq!(second.items.row(0).to_value(), json!(11));
}

#[test]
fn a_computed_list_lends_its_child_buffer_to_the_next_map() {
    let cells = Array::from_values(vec![json!(7).into(), Variable::Null, json!(11).into()]);
    let list = Leaf::typed(Array::lists(vec![0, 1, 3], cells));
    let Leaf::Typed(parent) = &list else {
        unreachable!()
    };
    let Buffer::List { child, .. } = parent.store() else {
        unreachable!()
    };
    let (binding, _) = Domain::open(&Data::one("".into(), list.clone()), "", false);
    let Leaf::Typed(bound) = &binding.items.fields[0].1 else {
        panic!("the computed child buffer was converted to rows");
    };
    assert!(Rc::ptr_eq(child, bound));
}

fn map(key: &str, path: &str) -> Value {
    json!({"type":"decisionNode","id":"map","name":"map","content":{
        "key":key,"inputField":path,"executionMode":"loop","outputPath":"out"
    }})
}

#[tokio::test]
async fn nullable_typed_maps_keep_the_original_item_ranges() {
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "sub",
        DecisionContent::Graph(chain(vec![map("leaf", "xs ?? []")])),
    );
    loader.add(
        "leaf",
        DecisionContent::Graph(chain(vec![expression("inc", "x + 1")])),
    );
    let graph = Decision::from(chain(vec![map("sub", "items ?? []")]))
        .with_loader(loader)
        .compiled_engine();
    let cells = [("x", Column::new(Values::I64(&[4, 99, 2])))];
    let inner = Column::new(Values::Struct {
        fields: &cells,
        len: 3,
    });
    let lists = [(
        "xs",
        Column::with_validity(
            Values::List {
                offsets: &[0, 1, 2, 3],
                child: Dictionary::Column(&inner),
            },
            &[0b101],
            0,
        ),
    )];
    let outer = Column::new(Values::Struct {
        fields: &lists,
        len: 3,
    });
    let input = zen_expression::lane::Columns::new(3).column(
        "items",
        Column::with_validity(
            Values::List {
                offsets: &[0, 2, 2, 3],
                child: Dictionary::Column(&outer),
            },
            &[0b101],
            0,
        ),
    );
    for trace in [true, false] {
        record();
        let result = graph
            .evaluate_columns(
                &input,
                EvaluationOptions {
                    trace,
                    ..Default::default()
                },
            )
            .await;
        let ops = instructions();
        assert_eq!(
            ops.iter()
                .filter(|op| matches!(op, Issued::MapCall))
                .count(),
            2,
            "{ops:?}"
        );
        assert_eq!(
            ops.iter()
                .filter(|op| matches!(op, Issued::Compute))
                .count(),
            1,
            "{ops:?}"
        );
        assert!(result.errors.iter().all(Option::is_none));
        assert_eq!(
            result.row(0).to_value(),
            json!({"out":[{"out":[{"x":5}]},{"out":[]}]})
        );
        assert_eq!(result.row(1).to_value(), json!({"out":[]}));
        assert_eq!(result.row(2).to_value(), json!({"out":[{"out":[{"x":3}]}]}));
    }
}

#[tokio::test]
async fn nested_patches_preserve_the_local_input_snapshot() {
    let loader = Arc::new(MemoryLoader::default());
    let update = json!({"type":"expressionNode","id":"patch","name":"patch","content":{
        "passThrough":true, "expressions":[{"id":"set","key":"base.n","value":"base.n + 1"}]
    }});
    let read = json!({"type":"expressionNode","id":"read","name":"read","content":{
        "expressions":[{"id":"before","key":"before","value":"$nodes.input.base.n"},
                       {"id":"after","key":"after","value":"base.n"}]
    }});
    loader.add("leaf", DecisionContent::Graph(chain(vec![update, read])));
    let graph = Decision::from(chain(vec![map("leaf", "items")]))
        .with_loader(loader)
        .compiled_engine();
    let rows: Vec<Variable> = (0..5)
        .map(|i| {
            json!({"items":[
                {"base":{"n":i,"other":[1]}},{"base":{"n":7,"other":[]}}
            ]})
            .into()
        })
        .collect();
    let reference = graph
        .interpreted()
        .evaluate_batch(&rows, Default::default())
        .await;
    for trace in [false, true] {
        record();
        let result = graph
            .evaluate_batch(
                &rows,
                EvaluationOptions {
                    trace,
                    ..Default::default()
                },
            )
            .await;
        let ops = instructions();
        assert!(!ops.iter().any(|op| matches!(op, Issued::Host)), "{ops:?}");
        for (row, expected) in result.iter().zip(&reference) {
            assert_eq!(
                row.as_ref().unwrap().result.to_value(),
                expected.as_ref().unwrap().result.to_value()
            );
        }
    }
}

#[tokio::test]
async fn invalid_selectors_preserve_neighboring_nested_maps() {
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "leaf",
        DecisionContent::Graph(chain(vec![expression("inc", "(x ?? 0) + 1")])),
    );
    loader.add(
        "sub",
        DecisionContent::Graph(chain(vec![map("leaf", "xs ?? []")])),
    );
    let graph = Decision::from(chain(vec![map("sub", "items ?? []")]))
        .with_loader(loader)
        .compiled_engine();
    let input = [
        json!({"items":[{"xs":[{"x":2}]}]}).into(),
        json!({"items":"invalid"}).into(),
        json!({"items":[null, 1, {}, {"xs":[]}]}).into(),
        json!({"items":[{"xs":4}]}).into(),
        json!({"items":[]}).into(),
        json!({"items":[{"xs":[{"x":0},{"x":-1}]}]}).into(),
    ];
    let baseline = graph
        .interpreted()
        .evaluate_batch(&input, Default::default())
        .await;
    assert!(baseline[0].is_ok() && baseline[1].is_err() && baseline[5].is_ok());
    for trace in [false, true] {
        record();
        let actual = graph
            .evaluate_batch(
                &input,
                EvaluationOptions {
                    trace,
                    ..Default::default()
                },
            )
            .await;
        let ops = instructions();
        assert_eq!(
            ops.iter()
                .filter(|op| matches!(op, Issued::MapCall))
                .count(),
            2,
            "{ops:?}"
        );
        assert!(!ops.iter().any(|op| matches!(op, Issued::Host)), "{ops:?}");
        for (at, (row, expected)) in actual.iter().zip(&baseline).enumerate() {
            assert_eq!(row.is_ok(), expected.is_ok(), "row {at}");
            if let (Ok(row), Ok(expected)) = (row, expected) {
                assert_eq!(
                    row.result.to_value(),
                    expected.result.to_value(),
                    "row {at}"
                );
                assert_eq!(row.trace.is_some(), trace);
            }
        }
    }
}

#[tokio::test]
async fn a_repeated_object_keeps_write_order_across_invocations() {
    let loader = Arc::new(MemoryLoader::default());
    let patch = json!({"type":"expressionNode","id":"patch","name":"patch","content":{
        "expressions":[
            {"id":"read","key":"before","value":"base.rate ?? -1"},
            {"id":"write","key":"after","value":"v = base; v.rate = step; v.rate"}
        ]
    }});
    loader.add("patch", DecisionContent::Graph(chain(vec![patch])));
    let graph = Decision::from(chain(vec![map(
        "patch",
        "[{base:a,step:1},{base:b,step:2},{base:a,step:3}]",
    )]))
    .with_loader(loader)
    .compiled_engine();
    let input = vec![Variable::from(json!({"a":{}, "b":{}})); 3];
    for trace in [false, true] {
        record();
        let batch = graph
            .evaluate_batch(
                &input,
                EvaluationOptions {
                    trace,
                    ..Default::default()
                },
            )
            .await;
        let ops = instructions();
        assert!(
            ops.iter().any(|op| matches!(op, Issued::MapCall)),
            "{ops:?}"
        );
        assert!(!ops.iter().any(|op| matches!(op, Issued::Host)), "{ops:?}");
        for row in batch {
            assert_eq!(
                row.unwrap().result.to_value(),
                json!({"out":[
                    {"before":-1,"after":1},
                    {"before":-1,"after":2},
                    {"before":1,"after":3}
                ]})
            );
        }
        assert_eq!(input[0].to_value(), json!({"a":{}, "b":{}}));
    }
}

#[test]
fn patch_removes_explicit_null_and_retains_missing_cells() {
    let masked = |values: Vec<Variable>, mask: u64| {
        Leaf::masked(Leaf::Any(values.into()), &Rc::from([mask]))
    };
    let input = Data::from_fields(
        3,
        vec![
            ("x".into(), masked(vec![json!(1).into(); 3], 0b011)),
            ("y".into(), Leaf::nulls(3)),
        ],
    );
    let patch = Data::one(
        "x".into(),
        masked(
            vec![Variable::Null, json!(7).into(), json!(8).into()],
            0b101,
        ),
    );
    let result = input.patch(&patch);
    let rows = (0..3).map(|i| result.row(i)).collect::<Vec<_>>();
    assert_eq!(
        serde_json::to_string(&rows).unwrap(),
        r#"[{"y":null},{"x":1,"y":null},{"y":null,"x":8}]"#
    );
}

#[test]
fn deeply_nested_output_survives_a_join() {
    let path = "parent.".repeat(2048) + "value";
    let value = Leaf::Any(Rc::from([json!(7).into()]));
    let output = Data::join(
        &[Data::empty(1), Data::one(path.as_str().into(), value)],
        false,
    );
    assert_eq!(output.read(&path).get(0).to_value(), json!(7));
}

#[tokio::test]
async fn hiding_nested_history_keeps_its_empty_parent_in_column_results() {
    let loader = Arc::new(MemoryLoader::default());
    let child = json!({"type":"expressionNode","id":"x","name":"x","content":{
        "expressions":[{"id":"a","key":"$nodes","value":"1"}]
    }});
    loader.add("inner", DecisionContent::Graph(chain(vec![child])));
    let call = json!({"type":"decisionNode","id":"call","name":"call","content":{
        "key":"inner", "outputPath":"res"
    }});
    let each = json!({"type":"expressionNode","id":"each","name":"each","content":{
        "executionMode":"loop", "inputField":"items", "outputPath":"out.$nodes", "passThrough":true,
        "expressions":[{"id":"a","key":"v","value":"a"}]
    }});
    let items: Vec<Variable> = vec![json!([{"a":1},{"a":2}]).into(), json!([]).into()];
    let columns = Columns::new(items.len()).column("items", Column::new(Values::Any(&items)));
    for (node, wanted) in [
        (call, vec![json!({"res":{}}); 2]),
        (
            each,
            items
                .iter()
                .map(|list| json!({"items":list, "out":{}}))
                .collect(),
        ),
    ] {
        let graph = Decision::from(chain(vec![node]))
            .with_loader(loader.clone())
            .compiled_engine();
        for trace in [false, true] {
            let result = graph
                .evaluate_columns(
                    &columns,
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            let mut json = String::new();
            result.write_rows(&mut json);
            for (row, expected) in wanted.iter().enumerate() {
                assert!(result.errors[row].is_none());
                assert_eq!(&result.row(row).to_value(), expected);
                assert_eq!(
                    &serde_json::from_str::<Value>(json.lines().nth(row).unwrap()).unwrap(),
                    expected
                );
                assert_eq!(result.trace_json(row).is_some(), trace);
            }
        }
    }
}

#[tokio::test]
async fn chained_sparse_table_patches_stay_in_columns_and_keep_key_order() {
    let table = |name: &str, target: &str, value: &str| {
        json!({"type":"decisionTableNode", "id":name, "name":name, "content":{
            "executionMode":"loop", "passThrough":true, "hitPolicy":"first",
            "inputField":"items", "outputPath":"items",
            "inputs":[{"id":"i","field":"v"}], "outputs":[{"id":"o","field":target}],
            "rules":[{"_id":"r1","i":"> 1","o":value},{"_id":"r2","i":"","o":"'d'"}]
        }})
    };
    let graph = Decision::from(chain(vec![
        table("set", "v", "v * 10"),
        table("copy", "v2", "v"),
    ]))
    .compiled_engine();
    let items: Vec<Variable> = vec![
        json!([{"v":1,"w":{"x":1}},{"v":2}]).into(),
        json!([{"v":3,"w":{}}]).into(),
        json!([]).into(),
        json!([{"w":{"x":null}}]).into(),
    ];
    let input = Columns::new(items.len()).column("items", Column::new(Values::Any(&items)));
    let mut expected = Vec::new();
    for list in &items {
        let result = graph
            .interpreted()
            .evaluate(json!({"items":list}).into())
            .await
            .unwrap();
        expected.push(serde_json::to_string(&result.result).unwrap());
    }
    for trace in [false, true] {
        let out = graph
            .evaluate_columns(
                &input,
                EvaluationOptions {
                    trace,
                    ..Default::default()
                },
            )
            .await;
        assert!(out.errors.iter().all(Option::is_none));
        let (_, list) = out
            .columns
            .iter()
            .find(|(key, _)| key.as_ref() == "items")
            .unwrap();
        let records = list
            .records()
            .expect("a sparse insertion must keep the list columnar");
        assert_eq!(records.offsets, &[0, 2, 3, 3, 4]);
        assert_eq!(records.fields.len(), 3);
        let mut rows = String::new();
        out.write_rows(&mut rows);
        for (row, want) in expected.iter().enumerate() {
            assert_eq!(serde_json::to_string(&out.row(row)).unwrap(), *want);
            assert_eq!(rows.lines().nth(row), Some(want.as_str()));
            assert_eq!(out.trace_json(row).is_some(), trace);
        }
    }
}

#[tokio::test]
async fn a_write_through_a_returned_child_alias_reaches_the_original_native_field() {
    let loader = Arc::new(MemoryLoader::default());
    let capture = json!({"type":"expressionNode","id":"alias","name":"alias","content":{
        "expressions":[{"id":"a","key":"alias","value":"base"}]
    }});
    loader.add("capture", DecisionContent::Graph(chain(vec![capture])));
    loader.add(
        "read",
        DecisionContent::Graph(chain(vec![expression("value", "rate")])),
    );
    let forward = json!({"type":"decisionNode","id":"forward","name":"forward",
        "content":{"key":"capture","passThrough":true}});
    let write = json!({"type":"decisionNode","id":"write","name":"write","content":{
        "key":"read","inputField":"v = alias; v.rate = amount; v",
        "passThrough":true,"outputPath":"after"
    }});
    let graph = Decision::from(chain(vec![forward, write])).with_loader(loader);
    let compiled = graph.compiled_engine();
    let columns = Columns::new(2)
        .column("base.rate", Column::new(Values::I64(&[-1, -1])))
        .column("amount", Column::new(Values::I64(&[9, 4])));
    for trace in [false, true] {
        let opts = EvaluationOptions {
            trace,
            ..Default::default()
        };
        let results = compiled.evaluate_columns(&columns, opts).await;
        for (row, amount) in [9, 4].into_iter().enumerate() {
            let expected = json!({"base":{"rate":amount},"alias":{"rate":amount},"amount":amount,"after":{"x":amount}});
            let input = json!({"base":{"rate":-1},"amount":amount});
            let reference = graph
                .evaluate_with_opts(input.clone().into(), opts)
                .await
                .unwrap();
            assert_eq!(reference.result.to_value(), expected);
            let single = compiled
                .evaluate_with_opts(input.into(), opts)
                .await
                .unwrap();
            assert_eq!(single.result.to_value(), expected);
            assert!(results.errors[row].is_none());
            assert_eq!(results.row(row).to_value(), expected);
        }
    }
}

#[tokio::test]
async fn schema_validation_keeps_missing_keys_distinct_from_explicit_null() {
    let schema = json!({
        "type":"object", "required":["tier"], "properties":{"tier":{"type":"string"}}
    });
    let content: GraphContent = serde_json::from_value(json!({
        "nodes":[
            {"type":"inputNode","id":"in","name":"in","content":{"schema":schema.to_string()}},
            {"type":"outputNode","id":"out","name":"out"}
        ],
        "edges":[{"id":"edge","sourceId":"in","targetId":"out"}]
    }))
    .unwrap();
    let graph = Decision::from(Arc::new(content)).compiled_engine();
    // The first batch can use a typed field. The second also contains a
    // present null and must still distinguish the missing field on row 1.
    let mut rows: Vec<Variable> = vec![json!({"tier":"VIP"}).into(), json!({}).into()];
    for size in [2, 3] {
        if size == 3 {
            rows.push(json!({"tier":null}).into());
        }
        let expected = graph
            .interpreted()
            .evaluate_batch(&rows, Default::default())
            .await;
        assert!(expected[1]
            .as_ref()
            .err()
            .unwrap()
            .to_string()
            .contains("required"));
        for trace in [false, true] {
            let actual = graph
                .evaluate_batch(
                    &rows,
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            assert_eq!(actual.len(), size);
            for (row, (got, want)) in actual.iter().zip(&expected).enumerate() {
                assert_eq!(
                    got.as_ref().err().map(ToString::to_string),
                    want.as_ref().err().map(ToString::to_string),
                    "row {row} of {size}, trace {trace}"
                );
            }
        }
    }
}

#[tokio::test]
async fn a_failed_field_does_not_bind_another_items_reference() {
    let lookup = json!({"type":"decisionTableNode","id":"table","name":"table","content":{
        "hitPolicy":"collect","executionMode":"loop","inputField":"lines","outputPath":"priced",
        "inputs":[{"id":"p","field":"price"},{"id":"g","field":"group"}],
        "outputs":[{"id":"o","field":"seen"}],
        "rules":[
            {"_id":"sale","p":"> 1","g":"'sale'","o":"99"},
            {"_id":"rest","p":"","g":"","o":"$ ?? 'unset'"}
        ]
    }});
    let graph = Decision::from(chain(vec![lookup])).compiled_engine();
    let rows: Vec<Variable> = [
        json!([2]),
        json!([{}, 2, {"price":3,"group":"other"}]),
        json!([{"price":3,"group":"sale"}, 2]),
    ]
    .map(|lines| json!({"lines":lines}).into())
    .into();
    let expected = graph
        .interpreted()
        .evaluate_batch(&rows, Default::default())
        .await;
    assert_eq!(
        expected[1].as_ref().unwrap().result.to_value(),
        json!({"priced":[[{"seen":"unset"}],[],[{"seen":"other"}]]})
    );
    for trace in [false, true] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        let batch = graph.evaluate_batch(&rows, options).await;
        assert_eq!(batch.len(), rows.len());
        for (i, row) in rows.iter().enumerate() {
            let single = graph
                .evaluate_with_opts(row.deep_clone(), options)
                .await
                .unwrap();
            let want = expected[i].as_ref().unwrap().result.to_value();
            assert_eq!(single.result.to_value(), want);
            assert_eq!(batch[i].as_ref().unwrap().result.to_value(), want);
        }
    }
}
