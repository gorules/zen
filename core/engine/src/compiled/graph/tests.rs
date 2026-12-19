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
            .find(|s| matches!(s.action.op, Op::Call(_)))
            .unwrap();
        assert!(call.action.map.is_some());
        match &call.action.select {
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
            .find(|s| matches!(s.action.op, Op::Call(_)))
            .unwrap();
        let Some(Selector::Expr(program)) = &call.action.select else {
            panic!("computed selector")
        };
        assert_eq!(program.shared(), writes, "{selector}");
    }
}

#[tokio::test]
async fn dynamic_selectors_keep_calls_and_transitive_draws_in_the_linked_program() {
    use crate::compiled::runtime::inspect::{capture, plans, Operands, Select};
    use crate::compiled::runtime::Id;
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
            // Both source graphs call their own first import, but their
            // linked call targets must be distinct.
            assert_eq!(program.entry, Id::ROOT);
            assert!(steps().all(|op| !matches!(op.operands, Operands::Host(_))));
            assert!(
                steps().any(|op| matches!(op.operands, Operands::Call(Id(1)))
                    && matches!(op.select, Some(Select::Expr(_))))
            );
            assert!(steps().any(|op| op.map.is_some()
                && matches!(
                    (&op.operands, available),
                    (Operands::Call(Id(2)), true) | (Operands::Fail(_), false)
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
        .any(|s| matches!(s.action.op, Op::Lookup(_))));
    assert!(!graph
        .body
        .steps
        .iter()
        .any(|s| matches!(s.action.op, Op::Host(_))));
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
    let Values::I64(borrowed) = field.materialize_column().values else {
        panic!("a dense nested list lost its numeric storage");
    };
    assert!(std::ptr::eq(borrowed, numbers.as_slice()));
    assert!(matches!(field.materialize(1), Variable::Null));
    let (selected, _) = Domain::open(&first.items.pick(&Rc::from([1, 2])), "", false);
    assert_eq!((selected.range(0), selected.range(1)), (0..0, 0..1));
    assert!(matches!(&selected.items.fields[0].1, Leaf::Picked(_)));
    assert_eq!(selected.items.materialize_row(0).to_value(), json!(11));
    let (first, _) = Domain::open(&input.pick(&Rc::from([1])), "", false);
    let (second, _) = Domain::open(&first.items, "", false);
    assert_eq!(second.range(0), 0..1);
    assert_eq!(second.items.materialize_row(0).to_value(), json!(11));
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
async fn native_labels_survive_graph_pass_through_and_logical_observation() {
    use super::columnar::Traced;

    let graph =
        Decision::from(chain(vec![writer("read", "seen", "payload.a.b", true)])).compiled_engine();
    let first = Column::new(Values::I64(&[4, 8, 9]));
    let second = Column::new(Values::I64(&[11, 12, 13]));
    let inner = [("b", second)];
    let nested = Column::new(Values::Struct {
        fields: &inner,
        len: 3,
    });
    let nulls = [Variable::Null, json!(5).into(), Variable::Null];
    let fields = [
        ("a.b", Column::with_validity(first.values, &[5], 0)),
        ("a", nested),
        (r"x\y", first),
        (r"\a\:b", second),
        ("", Column::with_validity(Values::Any(&nulls), &[3], 0)),
        (r"\", first),
        (".", second),
    ];
    let mut reversed = fields;
    reversed.reverse();
    let names: Vec<_> = (0..40).map(|i| format!("k{i}")).collect();
    for members in [&fields, &reversed, &fields] {
        let payload = Column::new(Values::Struct {
            fields: members,
            len: 3,
        });
        let list = Column::new(Values::List {
            offsets: &[0, 1, 1, 3],
            child: (&payload).into(),
        });
        let outer = [("record", payload)];
        for width in [0, 40] {
            let mut input = Columns::new(3)
                .column("payload", payload)
                .column("items", list)
                .column(
                    "box",
                    Column::new(Values::Struct {
                        fields: &outer,
                        len: 3,
                    }),
                );
            for name in &names[..width] {
                input = input.column(name, first);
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
                assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
                let mut lines = String::new();
                out.write_rows(&mut lines);
                assert_eq!(lines.lines().count(), input.rows);
                for (i, line) in lines.lines().enumerate() {
                    let source = input.row(i);
                    let expected = source.deep_clone();
                    expected.dot_insert("seen", second.variable(i));
                    let actual = out.row(i);
                    assert_eq!(actual.to_value(), expected.to_value());
                    assert_eq!(
                        serde_json::from_str::<Value>(line).unwrap(),
                        expected.to_value()
                    );
                    // Value equality ignores key order. Check the original
                    // member order separately, including masked nulls.
                    let order = serde_json::to_string(&payload.variable(i)).unwrap();
                    assert_eq!(
                        serde_json::to_string(&actual.dot("payload").unwrap()).unwrap(),
                        order
                    );
                    assert!(line.contains(&order), "{line}");
                    if trace {
                        let Some(Traced::Columns(batch)) = &out.traces else {
                            panic!("column trace")
                        };
                        let level = batch.recorded(i);
                        assert_eq!(level.records[0].output.to_value(), source.to_value());
                        assert_eq!(level.records[1].output.to_value(), expected.to_value());
                        let doc: Value = serde_json::from_str(&out.trace_json(i).unwrap()).unwrap();
                        assert_eq!(doc["nodes"][1]["results"]["seen"], i + 11);
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn native_column_paths_distinguish_empty_names_backslashes_and_true_nesting() {
    use super::columnar::Traced;
    let graph = Decision::from(chain(vec![])).compiled_engine();
    let reference = graph.interpreted();
    let first = Column::new(Values::I64(&[1, 2, 3]));
    let second = Column::new(Values::I64(&[4, 5, 6]));
    let dynamic = [Variable::Null, json!(7).into(), json!(8).into()];
    let empty = Column::with_validity(Values::Any(&dynamic), &[3], 0);
    let columns = Columns::new(3)
        .column(r"\a\:b", first)
        .column(r"x\y", first)
        .column(r"\", second)
        .column("a.b", first)
        .column("a..b", second)
        .column(r"a.\.b", first)
        .column(r"a.\child", second)
        .column("tail.", second);
    for input in [
        columns.clone(),
        columns.clone().column("", empty),
        columns.column(".child", second),
        Columns::new(3).column("", empty),
    ] {
        for trace in [false, true] {
            let mut out = graph
                .evaluate_columns(
                    &input,
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
            assert_eq!(
                out.columns
                    .iter()
                    .map(|(key, _)| key.as_ref())
                    .collect::<Vec<_>>(),
                input.iter().map(|(key, _)| *key).collect::<Vec<_>>()
            );
            for _ in 0..2 {
                let mut lines = String::new();
                out.write_rows(&mut lines);
                assert_eq!(lines.lines().count(), input.rows);
                for (row, line) in lines.lines().enumerate() {
                    let expected = reference
                        .evaluate(input.row(row))
                        .await
                        .unwrap()
                        .result
                        .to_value();
                    assert_eq!(out.row(row).to_value(), expected);
                    assert_eq!(serde_json::from_str::<Value>(line).unwrap(), expected);
                    if trace {
                        let Some(Traced::Columns(batch)) = &out.traces else {
                            panic!("column trace")
                        };
                        assert_eq!(
                            batch.recorded(row).records[0].output.to_value(),
                            input.row(row).to_value()
                        );
                    }
                }
                out.columns.reverse();
            }
        }
    }
}

#[tokio::test]
async fn native_loop_and_mapped_calls_keep_every_logical_item_in_output_and_trace() {
    use super::columnar::Traced;
    use crate::compiled::trace::collect::Fact;

    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "constant",
        DecisionContent::Graph(chain(vec![expression("one", "1")])),
    );
    let direct = json!({
        "id":"loop","name":"loop","type":"expressionNode","content":{
            "executionMode":"loop","inputField":"items","outputPath":"out",
            "expressions":[{"id":"x","key":"x","value":"1"}]
        }
    });
    let child = Column::new(Values::I64(&[5, 6]));
    let list = Column::new(Values::List {
        offsets: &[0, 1, 4, 4],
        child: (&child).into(),
    });
    let dict = Column::new(Values::Dict {
        keys: &[1, 0, 2, 8, -1],
        values: (&list).into(),
    });
    for (node, calls) in [(direct, false), (map("constant", "items ?? []"), true)] {
        let graph = Decision::from(chain(vec![node]))
            .with_loader(loader.clone())
            .compiled_engine();
        let reference = graph.interpreted();
        for input in [list, dict] {
            let columns = Columns::new(6).column("items", input);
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
                let mut encoded = String::new();
                result.write_rows(&mut encoded);
                assert_eq!(encoded.lines().count(), columns.rows);
                for (row, line) in encoded.lines().enumerate() {
                    let expected = reference.evaluate(columns.row(row)).await;
                    assert_eq!(result.errors[row].is_some(), expected.is_err(), "row {row}");
                    let Ok(expected) = expected else { continue };
                    let expected = expected.result.to_value();
                    assert_eq!(result.row(row).to_value(), expected);
                    assert_eq!(serde_json::from_str::<Value>(line).unwrap(), expected);
                    if trace && calls {
                        let Some(Traced::Columns(batch)) = &result.traces else {
                            panic!("columnar trace");
                        };
                        let level = batch.recorded(row);
                        let Fact::Items(items) = &level.records[1].fact else {
                            panic!("expected mapped child facts");
                        };
                        let source = input.variable(row).to_value();
                        assert_eq!(items.len(), source.as_array().map_or(0, Vec::len));
                        for (i, item) in items.iter().enumerate() {
                            let Fact::Sub { level, .. } = item else {
                                panic!("missing child at ordinal {i}");
                            };
                            assert_eq!(level.records[0].output.to_value(), source[i]);
                        }
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn nested_dynamic_calls_bind_slots_and_keep_dense_coordinates_implicit() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::*};
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "leaf",
        DecisionContent::Graph(chain(vec![expression("inc", "x + 1")])),
    );
    let mut target = "leaf";
    for (key, source) in [
        ("a", "map(items ?? [], {x: #.n, unused: #.cold})"),
        ("b", "items"),
        ("c", "items ?? []"),
        ("d", "map(items, {items: #.items})"),
    ] {
        loader.add(
            key,
            DecisionContent::Graph(chain(vec![map(target, source)])),
        );
        target = key;
    }
    let graph = Decision::from(chain(vec![map(target, "items")]))
        .with_loader(loader)
        .compiled_engine();
    let mut items = json!([{"n":1,"cold":0},{"n":8,"cold":9}]);
    let mut answer = json!([{"x":2},{"x":9}]);
    for _ in 0..4 {
        items = json!([{"items":items,"cold":99}]);
        answer = json!([{"out":answer}]);
    }
    let rows: [Variable; 2] = [items.into(), json!([]).into()];
    let input = Columns::new(2).column("items", Column::new(Values::Any(&rows)));
    inspect::record_columns();
    let output = graph
        .evaluate_columns(&input, EvaluationOptions::default())
        .await;
    let log = inspect::columns();
    assert!(output.errors.iter().all(Option::is_none), "{log:?}");
    assert_eq!(output.row(0).to_value(), json!({"out":answer}));
    assert_eq!(output.row(1).to_value(), json!({"out":[]}));
    for op in ["list bound slots", "call normalized view"] {
        assert_eq!(
            log.iter().filter(|e| **e == Domain(op, 1)).count(),
            5,
            "{log:?}"
        );
    }
    assert!(
        !log.iter().any(|e| matches!(
            e,
            Domain(
                "list wave positions"
                    | "list item handles"
                    | "list dense indices"
                    | "call normalize fields"
                    | "list cell output",
                _
            )
        )),
        "{log:?}"
    );
}

#[tokio::test]
async fn root_shape_does_not_copy_inherited_lists_and_later_reads_still_see_them() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    let shape = json!({"type":"expressionNode","id":"shape","name":"shape","content":{
        "expressions":[
            {"id":"a","key":"a","value":"a ?? 'na'"},
            {"id":"k","key":"k","value":"keys($root ?? {})"},
            {"id":"t","key":"t","value":"type($root)"}
        ]
    }});
    let items: [Variable; 3] = [
        json!([{"a":{"b":1}},{"a":{"b":{"c":2}}},{"a":null}]).into(),
        json!([]).into(),
        json!([{"$nodes":{"own":1},"a":{"b":3}}]).into(),
    ];
    let columns = Columns::new(3)
        .column("items", Column::new(Values::Any(&items)))
        .column("marker", Column::new(Values::I64(&[10, 20, 30])));
    let rows: Vec<Variable> = items
        .iter()
        .enumerate()
        .map(|(i, items)| json!({"items":items.to_value(),"marker":10*(i+1)}).into())
        .collect();
    for full in [false, true] {
        let mut steps = vec![shape.clone()];
        if full {
            steps.push(writer(
                "later",
                "seen",
                "$nodes.input.$nodes.input.marker",
                true,
            ));
        }
        let loader = Arc::new(MemoryLoader::default());
        loader.add("child", DecisionContent::Graph(chain(steps)));
        let graph = Decision::from(chain(vec![map("child", "items")]))
            .with_loader(loader)
            .compiled_engine();
        let reference = graph
            .interpreted()
            .evaluate_batch(&rows, Default::default())
            .await;
        for trace in [false, true] {
            inspect::record_columns();
            let output = graph
                .evaluate_columns(
                    &columns,
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            let log = inspect::columns();
            assert!(log.contains(&Domain("history key only", 4)), "{log:?}");
            for op in ["history inherited rows", "history full rows"] {
                assert_eq!(log.contains(&Domain(op, 4)), full, "{log:?}");
            }
            assert!(output.errors.iter().all(Option::is_none));
            for (i, expected) in reference.iter().enumerate() {
                let value = output.row(i).to_value();
                assert_eq!(value, expected.as_ref().unwrap().result.to_value());
                if full && i != 1 {
                    assert_eq!(value["out"][0]["seen"], 10 * (i + 1));
                }
            }
        }
    }
}

#[tokio::test]
async fn mapped_root_and_static_history_bind_only_the_parent_fields_read() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    let graph = Decision::from(chain(vec![json!({
        "type":"expressionNode","id":"op","name":"op","content":{
            "executionMode":"loop","inputField":"items","outputPath":"out","passThrough":true,
            "expressions":[
                {"id":"v","key":"v","value":"$root.v"},
                {"id":"g","key":"g","value":"$nodes.input.g"},
                {"id":"k","key":"k","value":"len(keys($root))"}
            ]
        }
    })]))
    .compiled_engine();
    let rows: [Variable; 3] = [
        json!({"items":[{"v":1},{"v":2}],"g":10}).into(),
        json!({"items":[],"g":20}).into(),
        json!({"items":[{"v":3},{"v":4}],"g":30}).into(),
    ];
    let expected = graph
        .interpreted()
        .evaluate_batch(&rows, Default::default())
        .await;
    inspect::record_columns();
    let actual = graph.evaluate_batch(&rows, Default::default()).await;
    let log = inspect::columns();
    assert!(
        log.contains(&Domain("history projected parents", 3)),
        "{log:?}"
    );
    assert!(!log
        .iter()
        .any(|e| matches!(e, Domain("history full rows", _))));
    for (a, b) in actual.into_iter().zip(expected) {
        assert_eq!(a.unwrap().result.to_value(), b.unwrap().result.to_value());
    }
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
    use crate::compiled::runtime::inspect::{self, ColumnEvent};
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
        inspect::record_columns();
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
            3,
            "{ops:?}"
        );
        // The two regular calls are followed by the exceptional parent.
        // It must retain its original scalar/array fault semantics.
        let events = inspect::columns();
        let inputs: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                ColumnEvent::CallInput { keys, rows } => Some((keys.clone(), *rows)),
                _ => None,
            })
            .collect();
        assert_eq!(
            inputs,
            [
                (vec![Arc::from("xs")], 3),
                (vec![Arc::from("x")], 3),
                (vec![Arc::from("")], 4),
            ],
            "{events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, ColumnEvent::Domain("list field issue", 3)))
                .count(),
            2
        );
        assert!(events.contains(&ColumnEvent::Domain("list receiver issue", 4)));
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
    let rows = (0..3)
        .map(|i| result.materialize_row(i))
        .collect::<Vec<_>>();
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
    assert_eq!(
        output.materialize_field(&path).materialize(0).to_value(),
        json!(7)
    );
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

fn writer(id: &str, key: &str, value: &str, patch: bool) -> Value {
    json!({"id":id, "name":id, "type":"expressionNode", "content":{
        "passThrough":patch, "expressions":[{"id":id,"key":key,"value":value}]
    }})
}

fn connected(nodes: Vec<Value>, edges: Vec<(&str, Option<&str>, &str)>) -> Arc<GraphContent> {
    let links: Vec<_> = edges.into_iter().enumerate().map(|(i, (from, arm, to))| {
        json!({"id":i.to_string(),"sourceId":from,"sourceHandle":arm,"targetId":to})
    }).collect();
    Arc::new(serde_json::from_value(json!({"nodes":nodes, "edges":links})).unwrap())
}

#[tokio::test]
async fn switches_share_the_original_field_across_repeated_joins() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::*};
    let input = Columns::new(4)
        .column("x", Column::new(Values::I64(&[-2, 4, -1, 7])))
        .column("keep", Column::new(Values::I64(&[11, 12, 13, 14])));
    let names: Vec<_> = (0..24)
        .map(|i| {
            [
                format!("s{i}"),
                format!("a{i}"),
                format!("b{i}"),
                format!("j{i}"),
            ]
        })
        .collect();
    for policy in ["first", "collect"] {
        let mut nodes = vec![json!({"type":"inputNode","id":"in","name":"in"})];
        let mut edges: Vec<(&str, Option<&str>, &str)> = Vec::new();
        let mut prev: &str = "in";
        for [s, a, b, j] in &names {
            nodes.push(json!({"type":"switchNode","id":s,"name":s,"content":{
                "hitPolicy":policy,"statements":[
                    {"id":"yes","condition":"x > 0"}, {"id":"other","condition":""}
                ]
            }}));
            nodes.push(writer(a, a, "1", true));
            nodes.push(writer(b, b, "2", true));
            nodes.push(writer(j, "count", "(count ?? 0) + 1", true));
            edges.push((prev, None, s));
            edges.push((s, Some("yes"), a));
            edges.push((a, None, j));
            edges.push((s, Some("other"), b));
            edges.push((b, None, j));
            prev = j;
        }
        nodes.push(json!({"type":"outputNode","id":"out","name":"out"}));
        edges.push((prev, None, "out"));
        let graph = Decision::from(connected(nodes, edges)).compiled_engine();
        for trace in [false, true] {
            inspect::record_columns();
            let out = graph
                .evaluate_columns(
                    &input,
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            let log = inspect::columns();
            assert!(out.errors.iter().all(Option::is_none));
            assert_eq!(
                log.iter()
                    .filter(|e| matches!(e, Bind(k, _) if k.as_ref() == "x"))
                    .count(),
                1
            );
            assert!(!log
                .iter()
                .any(|e| matches!(e, Bind(k, _) if k.as_ref() == "keep")));
            assert_eq!(
                log.iter()
                    .filter(|e| matches!(e, Join { fields: 2, rows: 4 }))
                    .count(),
                24
            );
            assert_eq!(log.iter().filter(|e| matches!(e, Publish(49))).count(), 1);
            for i in 0..4 {
                let value = out.row(i).to_value();
                assert_eq!(value["count"], 24);
                assert_eq!(value["keep"], i + 11);
                for [_, a, b, _] in &names {
                    assert_eq!(value.get(a.as_str()).is_some(), i % 2 == 1);
                    assert_eq!(
                        value.get(b.as_str()).is_some(),
                        policy == "collect" || i % 2 == 0
                    );
                }
            }
            if trace {
                let fields: usize = log
                    .iter()
                    .filter_map(|op| match op {
                        Trace("trace ranked fields", n) => Some(*n),
                        _ => None,
                    })
                    .sum();
                assert_eq!(fields, 24 * (2 + 2 + 1));
                assert!(!log
                    .iter()
                    .any(|op| matches!(op, Trace("trace materialized row", _))));
                for i in 0..2 {
                    let doc: Value = serde_json::from_str(&out.trace_json(i).unwrap()).unwrap();
                    let nodes = doc["nodes"].as_array().unwrap();
                    let expected = match (i, policy) {
                        (0, _) => json!(["other"]),
                        (_, "first") => json!(["yes"]),
                        _ => json!(["yes", "other"]),
                    };
                    let hits: Vec<_> = nodes.iter().filter_map(|n| n.get("branches")).collect();
                    assert_eq!(hits, vec![&expected; 24]);
                    let joins: Vec<_> = nodes
                        .iter()
                        .filter_map(|n| n["results"]["count"].as_u64())
                        .collect();
                    assert_eq!(joins, (1u64..=24).collect::<Vec<_>>());
                }
            } else {
                assert!(!log.iter().any(|op| matches!(op, Trace(..))));
            }
        }
    }
}

#[tokio::test]
async fn a_wide_fork_binds_one_input_and_merges_only_the_outputs() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::*};
    let input = Columns::new(2).column("v", Column::new(Values::I64(&[4, 5])));
    let keys: Vec<_> = (0..300).map(|i| format!("k{i}")).collect();
    for patch in [false, true] {
        let mut nodes = vec![json!({"type":"inputNode","id":"in","name":"in"})];
        let mut edges: Vec<(&str, Option<&str>, &str)> = Vec::new();
        for (i, key) in keys.iter().enumerate() {
            nodes.push(writer(key, key, &format!("v + {i}"), patch));
            edges.push(("in", None, key));
            edges.push((key, None, if patch { "join" } else { "out" }));
        }
        if patch {
            nodes.push(writer("join", "last", "v", true));
            edges.push(("join", None, "out"));
        }
        nodes.push(json!({"type":"outputNode","id":"out","name":"out"}));
        let graph = Decision::from(connected(nodes, edges)).compiled_engine();
        for trace in [false, true] {
            inspect::record_columns();
            let out = graph
                .evaluate_columns(
                    &input,
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            let log = inspect::columns();
            assert!(out.errors.iter().all(Option::is_none));
            assert_eq!(
                log.iter()
                    .filter(|e| matches!(e, Bind(k, _) if k.as_ref() == "v"))
                    .count(),
                1
            );
            assert_eq!(
                log.iter()
                    .filter(|e| matches!(
                        e,
                        Join {
                            fields: 300,
                            rows: 2
                        }
                    ))
                    .count(),
                1
            );
            assert_eq!(
                log.iter()
                    .filter(|e| matches!(e, Issue { rows: 2, .. }))
                    .count(),
                if patch { 301 } else { 300 }
            );
            let row = out.row(1).to_value();
            assert_eq!(row["k0"], 5);
            assert_eq!(row["k299"], 304);
            assert_eq!(row.get("v").is_some(), patch);
            assert_eq!(row.get("last").is_some(), patch);
            if trace {
                let volume = |entries: &[inspect::ColumnEvent], label: &str| {
                    entries
                        .iter()
                        .filter_map(|op| match op {
                            Trace(name, n) if *name == label => Some(*n),
                            _ => None,
                        })
                        .sum::<usize>()
                };
                assert_eq!(volume(&log, "trace base fields"), 1);
                assert_eq!(
                    volume(&log, "trace ranked fields"),
                    600 + usize::from(patch)
                );
                assert_eq!(volume(&log, "trace materialized row"), 0);
                inspect::record_columns();
                let doc: Value = serde_json::from_str(&out.trace_json(1).unwrap()).unwrap();
                let encoded = inspect::columns();
                let nodes = doc["nodes"].as_array().unwrap();
                assert_eq!(nodes.len(), 302 + usize::from(patch));
                for (i, key) in keys.iter().enumerate() {
                    let node = nodes.iter().find(|n| n["id"] == key.as_str()).unwrap();
                    assert_eq!(node["results"][key.as_str()], i + 5);
                }
                assert_eq!(
                    volume(&encoded, "trace materialized row"),
                    302 + usize::from(patch)
                );
                assert!(volume(&encoded, "trace encoded edges") <= 602);
                assert!(!encoded.iter().any(|e| matches!(e, Issue { .. })));
            } else {
                assert!(!log.iter().any(|op| matches!(op, Trace(..))));
            }
        }
    }
}

#[tokio::test]
async fn graph_call_observers_share_the_base_and_never_bind_the_cold_columns() {
    use super::columnar::Traced;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::*};
    use crate::compiled::trace::collect::Fact;
    let cold: Vec<_> = (0..256).map(|i| format!("cold{i}")).collect();
    let mut input = Columns::new(2).column("x", Column::new(Values::I64(&[4, 7])));
    for key in &cold {
        input = input.column(key, Column::new(Values::I64(&[5, 9])));
    }
    for count in [1, 3] {
        let inherited = count == 1;
        let loader = Arc::new(MemoryLoader::default());
        let mut child = vec![writer("calc", "v", "x + 2", inherited)];
        if inherited {
            child.push(writer("other", "w", "x * 3", true));
        }
        loader.add("derive", DecisionContent::Graph(chain(child)));
        let mut nodes = Vec::new();
        let mut reads = Vec::new();
        for i in 0..count {
            let key = format!("r{i}");
            nodes.push(json!({"type":"decisionNode","id":key,"name":key,"content":{
                "key":"derive","outputPath":key,"passThrough":!inherited
            }}));
            reads.push(format!("{key}.v"));
        }
        nodes.push(writer("finish", "total", &reads.join(" + "), false));
        let graph = Decision::from(chain(nodes))
            .with_loader(loader)
            .compiled_engine();
        for trace in [false, true] {
            inspect::record_columns();
            let out = graph
                .evaluate_columns(
                    &input,
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            let log = inspect::columns();
            assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
            let mut issued = Vec::new();
            let mut normalized = Vec::new();
            let mut inputs = Vec::new();
            let mut outputs = Vec::new();
            let mut base = 0usize;
            for event in &log {
                match event {
                    Issue {
                        reads,
                        writes,
                        rows,
                    } => issued.push((reads.len(), writes.len(), *rows)),
                    CallInput { keys, rows: 2 } => inputs.push(keys.clone()),
                    CallReturn { keys, rows: 2 } => outputs.push(keys.clone()),
                    Domain("call normalize fields" | "call normalized view", n) => {
                        normalized.push(*n)
                    }
                    Trace("trace base fields", n) => base += n,
                    Trace("trace materialized row", _) => panic!("eager graph rendering"),
                    _ => {}
                }
            }
            assert_eq!(inputs, vec![vec![Arc::<str>::from("x")]; count], "{log:?}");
            assert_eq!(normalized, vec![1; count], "{log:?}");
            assert_eq!(
                outputs,
                reads
                    .iter()
                    .map(|key| { vec![Arc::<str>::from(key.as_str())] })
                    .collect::<Vec<_>>(),
                "{log:?}"
            );
            let mut expected = vec![(1, if inherited { 2 } else { 1 }, 2); count];
            expected.push((count, 1, 2));
            assert_eq!(issued, expected, "{log:?}");
            assert_eq!(base, if trace { 257 } else { 0 }, "{log:?}");
            for (row, x) in [4, 7].into_iter().enumerate() {
                assert_eq!(out.row(row).to_value(), json!({"total":(x + 2) * count}));
                if !trace {
                    continue;
                }
                let Some(Traced::Columns(batch)) = &out.traces else {
                    panic!("column trace")
                };
                let level = batch.recorded(row);
                let mut prior = input.row(row).to_value();
                for i in 0..count {
                    let call = &level.records[i + 1];
                    let Fact::Sub {
                        level: sub,
                        reused: false,
                    } = &call.fact
                    else {
                        panic!("child")
                    };
                    assert_eq!(call.input.to_value(), prior);
                    assert_eq!(sub.records[0].output.to_value(), prior);
                    assert_eq!(sub.records[1].input.to_value(), prior);
                    let mut raw = if inherited { prior.clone() } else { json!({}) };
                    raw["v"] = json!(x + 2);
                    assert_eq!(sub.records[1].output.to_value(), raw);
                    if inherited {
                        assert_eq!(sub.records[2].input.to_value(), raw);
                        raw["w"] = json!(x * 3);
                        assert_eq!(sub.records[2].output.to_value(), raw);
                        prior = json!({});
                    }
                    assert_eq!(sub.records.last().unwrap().input.to_value(), raw);
                    prior[format!("r{i}")] = raw;
                    assert_eq!(call.output.to_value(), prior);
                    assert_eq!(level.records[i + 2].input.to_value(), prior);
                }
            }
        }
    }
}

#[tokio::test]
async fn linked_calls_bind_sparse_arguments_and_only_visible_returns() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::*};
    let keys: Vec<_> = (0..128).map(|i| format!("account.cold{i}")).collect();
    let x = [json!(4).into(), Variable::Null, json!(7).into()];
    let mut input = Columns::new(3).column(
        "account.x",
        Column::with_validity(Values::Any(&x), &[0b011], 0),
    );
    for key in &keys {
        input = input.column(key, Column::new(Values::I64(&[9, 8, 7])));
    }
    let loader = Arc::new(MemoryLoader::default());
    for inherited in [false, true] {
        let key = if inherited { "inherit" } else { "replace" };
        loader.add(
            key,
            DecisionContent::Graph(chain(vec![writer(
                "add",
                "score",
                "(x ?? 0) + 1",
                inherited,
            )])),
        );
        let call = json!({"type":"decisionNode","id":"call","name":"call","content":{
            "key":key,"inputField":"account","outputPath":"answer","passThrough":!inherited
        }});
        let mut nodes = vec![call];
        if inherited {
            nodes.push(writer("read", "value", "answer.score", false));
        }
        let decision = Decision::from(chain(nodes))
            .with_loader(loader.clone())
            .compiled_engine();
        for trace in [false, true] {
            inspect::record_columns();
            let out = decision
                .evaluate_columns(
                    &input,
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            let events = inspect::columns();
            assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
            for (row, score) in [5, 1, 1].into_iter().enumerate() {
                let result = out.row(row).to_value();
                if inherited {
                    assert_eq!(result, json!({"value":score}));
                } else {
                    assert_eq!(result["answer"], json!({"score":score}));
                    assert_eq!(result["account"]["cold127"], 9 - row);
                    assert_eq!(result["account"].get("x").is_some(), row != 2);
                    if row == 1 {
                        assert!(result["account"]["x"].is_null());
                    }
                }
                assert_eq!(out.trace_json(row).is_some(), trace);
            }
            assert!(
                events.contains(&CallInput {
                    keys: vec!["x".into()],
                    rows: 3
                }),
                "{events:?}"
            );
            assert!(
                events.contains(&CallReturn {
                    keys: vec!["answer.score".into()],
                    rows: 3
                }),
                "{events:?}"
            );
            if trace {
                use super::columnar::Traced;
                use crate::compiled::trace::collect::Fact;
                let Some(Traced::Columns(batch)) = &out.traces else {
                    panic!("column trace")
                };
                for (row, score) in [5, 1, 1].into_iter().enumerate() {
                    let level = batch.recorded(row);
                    let call = &level.records[1];
                    let Fact::Sub { level: child, .. } = &call.fact else {
                        panic!("child")
                    };
                    let original = input.row(row).to_value();
                    assert_eq!(call.input.to_value(), original);
                    let account = &original["account"];
                    assert_eq!(&child.records[0].output.to_value(), account);
                    assert_eq!(&child.records[1].input.to_value(), account);
                    let mut answer = if inherited {
                        account.clone()
                    } else {
                        json!({})
                    };
                    answer["score"] = json!(score);
                    assert_eq!(child.records[1].output.to_value(), answer);
                    assert_eq!(child.records[2].input.to_value(), answer);
                    // The graph ending removes top-level nulls. A null in the
                    // original account is still present in the caller.
                    if inherited && row == 1 {
                        answer.as_object_mut().unwrap().remove("x");
                    }
                    let mut published = if inherited { json!({}) } else { original };
                    published["answer"] = answer;
                    assert_eq!(call.output.to_value(), published);
                    assert_eq!(level.records[2].input.to_value(), published);
                }
            }
        }
    }
}

#[tokio::test]
async fn a_cached_argument_covers_every_consumer_but_not_another_selector() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::*};
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "derive",
        DecisionContent::Graph(chain(vec![writer("calc", "total", "x + 1", true)])),
    );
    let call = |id: &str, path: &str| {
        json!({
            "type":"decisionNode","id":id,"name":id,"content":{
                "key":"derive","inputField":path,"outputPath":id
            }
        })
    };
    let input = Columns::new(2)
        .column("a.x", Column::new(Values::I64(&[2, 5])))
        .column("a.y", Column::new(Values::I64(&[6, 8])))
        .column("a.cold", Column::new(Values::I64(&[50, 60])))
        .column("b.x", Column::new(Values::I64(&[3, 4])))
        .column("b.y", Column::new(Values::I64(&[15, 16])));
    for other in ["a", "b"] {
        let graph = connected(
            vec![
                json!({"id":"in","name":"in","type":"inputNode"}),
                call("left", "a"),
                call("right", other),
                writer("first", "l", "left.total", false),
                writer("second", "r", "right.y", false),
                json!({"id":"out","name":"out","type":"outputNode"}),
            ],
            vec![
                ("in", None, "left"),
                ("in", None, "right"),
                ("left", None, "first"),
                ("right", None, "second"),
                ("first", None, "out"),
                ("second", None, "out"),
            ],
        );
        let decision = Decision::from(graph)
            .with_loader(loader.clone())
            .compiled_engine();
        for trace in [false, true] {
            inspect::record_columns();
            let output = decision
                .evaluate_columns(
                    &input,
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            let events = inspect::columns();
            let reuse = other == "a";
            assert_eq!(events.contains(&Reuse(2)), reuse, "{events:?}");
            assert_eq!(
                events
                    .iter()
                    .filter(|e| matches!(e, CallInput { .. }))
                    .count(),
                if reuse { 1 } else { 2 }
            );
            if reuse {
                assert!(
                    events.contains(&CallInput {
                        keys: vec!["x".into(), "y".into()],
                        rows: 2
                    }),
                    "{events:?}"
                );
                for key in ["left.total", "right.y"] {
                    assert!(
                        events.contains(&CallReturn {
                            keys: vec![key.into()],
                            rows: 2
                        }),
                        "{events:?}"
                    );
                }
            }
            assert!(output.errors.iter().all(Option::is_none));
            let right = if reuse { [6, 8] } else { [15, 16] };
            for (row, left) in [3, 6].into_iter().enumerate() {
                assert_eq!(
                    output.row(row).to_value(),
                    json!({"l":left, "r":right[row]})
                );
                assert_eq!(output.trace_json(row).is_some(), trace);
                if trace {
                    use super::columnar::Traced;
                    use crate::compiled::trace::collect::Fact;
                    let Some(Traced::Columns(batch)) = &output.traces else {
                        panic!("column trace")
                    };
                    let level = batch.recorded(row);
                    let original = input.row(row).to_value();
                    let mut reused = 0;
                    let mut calls = 0;
                    for record in &level.records {
                        let Fact::Sub {
                            level: child,
                            reused: hit,
                        } = &record.fact
                        else {
                            continue;
                        };
                        calls += 1;
                        reused += usize::from(*hit);
                        let published = record.output.to_value();
                        let (key, path) = if published.get("left").is_some() {
                            ("left", "a")
                        } else {
                            ("right", other)
                        };
                        let mut expected = original[path].clone();
                        assert_eq!(child.records[1].input.to_value(), expected);
                        expected["total"] = json!(expected["x"].as_i64().unwrap() + 1);
                        assert_eq!(published[key], expected);
                        assert_eq!(child.records[1].output.to_value(), expected);
                    }
                    assert_eq!((calls, reused), (2, usize::from(reuse)));
                }
            }
        }
    }
}

#[tokio::test]
async fn map_and_nested_call_project_the_same_item_fields_before_entry() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::*};
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "leaf",
        DecisionContent::Graph(chain(vec![expression("bump", "x + 2")])),
    );
    let call = json!({"type":"decisionNode","id":"nested","name":"nested","content":{
        "key":"leaf","outputPath":"answer"
    }});
    loader.add("middle", DecisionContent::Graph(chain(vec![call])));
    let decision = Decision::from(chain(vec![map("middle", "items ?? []")]))
        .with_loader(loader)
        .compiled_engine();
    let fields = [
        ("x", Column::new(Values::I64(&[4, 8, 15]))),
        ("cold", Column::new(Values::I64(&[7, 8, 9]))),
    ];
    let item = Column::new(Values::Struct {
        fields: &fields,
        len: 3,
    });
    let input = Columns::new(3).column(
        "items",
        Column::new(Values::List {
            offsets: &[0, 2, 2, 3],
            child: Dictionary::Column(&item),
        }),
    );
    for trace in [false, true] {
        inspect::record_columns();
        let output = decision
            .evaluate_columns(
                &input,
                EvaluationOptions {
                    trace,
                    ..Default::default()
                },
            )
            .await;
        let events = inspect::columns();
        let expected = CallInput {
            keys: vec!["x".into()],
            rows: 3,
        };
        assert_eq!(
            events.iter().filter(|e| *e == &expected).count(),
            2,
            "{events:?}"
        );
        if trace {
            use super::columnar::Traced;
            use crate::compiled::trace::collect::Fact;
            let Some(Traced::Columns(batch)) = &output.traces else {
                panic!("column trace")
            };
            for row in 0..3 {
                let level = batch.recorded(row);
                let Fact::Items(items) = &level.records[1].fact else {
                    panic!("items")
                };
                let source = input.row(row).to_value();
                assert_eq!(level.records[1].input.to_value(), source);
                assert_eq!(items.len(), source["items"].as_array().unwrap().len());
                for (ordinal, sub) in items.iter().enumerate() {
                    let Fact::Sub { level: outer, .. } = sub else {
                        panic!("outer")
                    };
                    let Fact::Sub { level: leaf, .. } = &outer.records[1].fact else {
                        panic!("leaf")
                    };
                    let item = &source["items"][ordinal];
                    assert_eq!(&outer.records[0].output.to_value(), item);
                    assert_eq!(&outer.records[1].input.to_value(), item);
                    assert_eq!(&leaf.records[1].input.to_value(), item);
                }
                assert_eq!(
                    level.records[1].output.to_value(),
                    output.row(row).to_value()
                );
                assert_eq!(
                    level.records[2].input.to_value(),
                    output.row(row).to_value()
                );
            }
        }
        assert!(output.errors.iter().all(Option::is_none));
        assert_eq!(
            output.row(0).to_value(),
            json!({"out":[{"answer":{"x":6}},{"answer":{"x":10}}]})
        );
        assert_eq!(output.row(1).to_value(), json!({"out":[]}));
        assert_eq!(
            output.row(2).to_value(),
            json!({"out":[{"answer":{"x":17}}]})
        );
    }
}

#[tokio::test]
async fn unobserved_child_fields_still_fault_and_escaping_rows_stay_complete() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::*};
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "check",
        DecisionContent::Graph(chain(vec![writer("check", "unused", "10 / x > 0", true)])),
    );
    let input = Columns::new(2)
        .column("x", Column::new(Values::I64(&[0, 2])))
        .column("cold", Column::new(Values::I64(&[11, 12])));
    for escape in [false, true] {
        let mut nodes = vec![json!({
            "type":"decisionNode","id":"call","name":"call","content":{"key":"check"}
        })];
        if !escape {
            nodes.push(expression("read", "x"));
        }
        let decision = Decision::from(chain(nodes))
            .with_loader(loader.clone())
            .compiled_engine();
        inspect::record_columns();
        let result = decision.evaluate_columns(&input, Default::default()).await;
        let events = inspect::columns();
        let mut keys = vec!["x".into()];
        if escape {
            keys.push("cold".into());
        }
        assert!(events.contains(&CallInput { keys, rows: 2 }), "{events:?}");
        assert!(result.errors[0].is_some() && result.errors[1].is_none());
        let want = if escape {
            json!({"x":2,"cold":12,"unused":true})
        } else {
            json!({"x":2})
        };
        assert_eq!(result.row(1).to_value(), want);
    }
}

#[tokio::test]
async fn mapped_relays_bind_only_the_read_fields_and_preserve_each_wrapped_trace() {
    use super::columnar::Traced;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::*};

    let names: Vec<_> = (0..64).map(|i| format!("cold{i}")).collect();
    let mut fields: Vec<_> = names
        .iter()
        .map(|name| (name.as_str(), Column::new(Values::I64(&[7, 8, 9]))))
        .collect();
    fields.push(("x", Column::new(Values::I64(&[1, 2, 3]))));
    let item = Column::new(Values::Struct {
        fields: &fields,
        len: 3,
    });
    let input = Columns::new(3).column(
        "items",
        Column::new(Values::List {
            offsets: &[0, 2, 2, 3],
            child: Dictionary::Column(&item),
        }),
    );
    for depth in [1, 3] {
        for wrapped in [false, true] {
            let loader = Arc::new(MemoryLoader::default());
            loader.add(
                "leaf",
                DecisionContent::Graph(chain(vec![writer("derive", "score", "x + 1", true)])),
            );
            let mut target = "leaf";
            let mut path = String::from("score");
            for (i, key) in ["first", "second", "third"]
                .into_iter()
                .take(depth)
                .enumerate()
            {
                let mut node = json!({
                    "id":"call","name":"call","type":"decisionNode","content":{"key":target}
                });
                if wrapped {
                    node["content"]["outputPath"] = json!(format!("out{i}"));
                    path = format!("out{i}.{path}");
                }
                loader.add(key, DecisionContent::Graph(chain(vec![node])));
                target = key;
            }
            loader.add(
                "read",
                DecisionContent::Graph(chain(vec![writer(
                    "read",
                    "v",
                    &format!("{path} * 2"),
                    false,
                )])),
            );
            let mut stage = map(target, "items");
            stage["id"] = json!("stage");
            stage["name"] = json!("stage");
            stage["content"]["outputPath"] = json!("stage");
            let graph = Decision::from(chain(vec![stage, map("read", "stage")]))
                .with_loader(loader)
                .compiled_engine();
            for trace in [false, true] {
                inspect::record_columns();
                let out = graph
                    .evaluate_columns(
                        &input,
                        EvaluationOptions {
                            trace,
                            ..Default::default()
                        },
                    )
                    .await;
                let log = inspect::columns();
                assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
                let calls: Vec<_> = log
                    .iter()
                    .filter_map(|event| match event {
                        CallInput { keys, rows: 3 } => Some(keys.clone()),
                        _ => None,
                    })
                    .collect();
                let mut expected = vec![vec![Arc::<str>::from("x")]; depth + 1];
                expected.push(vec![Arc::from(path.as_str())]);
                assert_eq!(calls, expected, "{log:?}");
                assert!(!log
                    .iter()
                    .any(|e| matches!(e, Trace("trace materialized row", _))));
                assert_eq!(out.row(0).to_value(), json!({"out":[{"v":4},{"v":6}]}));
                assert_eq!(out.row(1).to_value(), json!({"out":[]}));
                assert_eq!(out.row(2).to_value(), json!({"out":[{"v":8}]}));
                if trace {
                    let Some(Traced::Columns(batch)) = &out.traces else {
                        panic!("column trace")
                    };
                    let mut value = input.row(2).to_value()["items"][0].clone();
                    value["score"] = json!(4);
                    if wrapped {
                        for i in 0..depth {
                            value = json!({(format!("out{i}")):value});
                        }
                    }
                    let level = batch.recorded(2);
                    let stage = json!({"stage":[value]});
                    assert_eq!(level.records[1].output.to_value(), stage);
                    assert_eq!(level.records[2].input.to_value(), stage);
                }
            }
        }
    }
}

#[tokio::test]
async fn grandparent_uses_the_linked_reads_of_a_pass_through_child_and_patch() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::*};
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "child",
        DecisionContent::Graph(chain(vec![writer("double", "amount", "x * 2", true)])),
    );
    let invoke = |key: &str| {
        json!({
            "type":"decisionNode","id":"call","name":"call","content":{"key":key}
        })
    };
    loader.add(
        "middle",
        DecisionContent::Graph(chain(vec![
            invoke("child"),
            writer("add", "charge", "amount + fee", true),
            writer("finish", "total", "charge + fee", false),
        ])),
    );
    let decision = Decision::from(chain(vec![invoke("middle")]))
        .with_loader(loader)
        .compiled_engine();
    let input = Columns::new(2)
        .column("x", Column::new(Values::I64(&[2, 4])))
        .column("fee", Column::new(Values::I64(&[3, 5])))
        .column("unused", Column::new(Values::I64(&[-1, -2])));
    inspect::record_columns();
    let result = decision.evaluate_columns(&input, Default::default()).await;
    let events = inspect::columns();
    let wanted = CallInput {
        keys: vec!["x".into(), "fee".into()],
        rows: 2,
    };
    assert_eq!(
        events.iter().filter(|e| *e == &wanted).count(),
        2,
        "{events:?}"
    );
    assert!(result.errors.iter().all(Option::is_none));
    assert_eq!(result.row(0).to_value(), json!({"total":10}));
    assert_eq!(result.row(1).to_value(), json!({"total":18}));
}

#[tokio::test]
async fn a_fused_prefix_survives_a_middle_fault_and_only_the_requested_row_is_rendered() {
    use super::columnar::Traced;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::*};
    let graph = Decision::from(chain(vec![
        writer("first", "a", "x + 1", true),
        writer("middle", "b", "x == 0 ? 1 + {} : a * 2", true),
        writer("last", "c", "a + b", true),
    ]))
    .compiled_engine();
    let values: Vec<i64> = (0..65).collect();
    let input = Columns::new(65).column("x", Column::new(Values::I64(&values)));
    inspect::record_columns();
    let out = graph
        .evaluate_columns(
            &input,
            EvaluationOptions {
                trace: true,
                ..Default::default()
            },
        )
        .await;
    let log = inspect::columns();
    assert_eq!(
        log.iter()
            .filter(|e| matches!(e, Issue { rows: 65, .. }))
            .count(),
        1
    );
    assert!(log.contains(&Trace("trace fused stages", 3)));
    assert!(!log
        .iter()
        .any(|e| matches!(e, Trace("trace materialized row", _))));
    assert_eq!(out.errors.iter().flatten().count(), 1);
    assert!(matches!(out.errors[0].as_deref(),
        Some(crate::EvaluationError::NodeError { node_id, .. }) if node_id.as_ref() == "middle"));
    assert_eq!(
        out.row(64).to_value(),
        json!({"x":64,"a":65,"b":130,"c":195})
    );
    let Some(Traced::Columns(batch)) = &out.traces else {
        panic!("column trace")
    };
    inspect::record_columns();
    assert!(out.trace_json(values.len()).is_none());
    assert!(inspect::columns().is_empty());
    for (row, expected) in [(0, 3), (64, 6)] {
        inspect::record_columns();
        let compact: Value = serde_json::from_str(&out.trace_json(row).unwrap()).unwrap();
        let rendered = inspect::columns();
        assert_eq!(
            rendered
                .iter()
                .filter(|e| matches!(e, Trace("trace materialized row", 1)))
                .count(),
            expected,
            "{rendered:?}"
        );
        assert!(!rendered.iter().any(|e| matches!(e, Issue { .. })));
        let nodes = compact["nodes"].as_array().unwrap();
        assert_eq!(nodes[1]["results"]["a"], row + 1);
        if row == 0 {
            assert_eq!(nodes.len(), 3);
            assert_eq!(nodes[2]["failed"], true);
        } else {
            assert_eq!(nodes[2]["results"]["b"], 130);
            assert_eq!(nodes[3]["results"]["c"], 195);
        }
        let level = batch.recorded(row);
        assert_eq!(
            level.records[1].output.to_value(),
            json!({"x":row,"a":row + 1})
        );
        assert_eq!(
            level.records[2].input.to_value(),
            level.records[1].output.to_value()
        );
    }
}

#[tokio::test]
async fn mixed_loop_classification_does_not_expand_the_other_requests() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::*};
    let graph = Decision::from(chain(vec![json!({
        "type":"expressionNode", "id":"loop", "name":"loop", "content":{
            "inputField":"items", "executionMode":"loop", "passThrough":true,
            "outputPath":"items", "expressions":[{"id":"r","key":"value","value":"1"}]
        }
    })]))
    .compiled_engine();
    let items: [Variable; 3] = [
        json!([{"n":2}]).into(),
        json!([1, 2]).into(),
        json!([]).into(),
    ];
    let input = Columns::new(3).column("items", Column::new(Values::Any(&items)));
    inspect::record_columns();
    let out = graph
        .evaluate_columns(
            &input,
            EvaluationOptions {
                trace: true,
                ..Default::default()
            },
        )
        .await;
    let log = inspect::columns();
    assert!(out.errors.iter().all(Option::is_none));
    assert!(!log
        .iter()
        .any(|e| matches!(e, Trace("trace materialized row", _))));
    inspect::record_columns();
    let doc: Value = serde_json::from_str(&out.trace_json(0).unwrap()).unwrap();
    assert_eq!(doc["nodes"][1]["id"], "loop");
    let rendered = inspect::columns();
    // Input, both sides of the loop and the output observer, once each.
    assert_eq!(
        rendered
            .iter()
            .filter(|e| matches!(e, Trace("trace materialized row", 1)))
            .count(),
        4,
        "{rendered:?}"
    );
    assert!(!rendered.iter().any(|e| matches!(e, Issue { .. })));
}

#[tokio::test]
async fn a_mapped_child_keeps_its_input_and_fused_prefix_in_the_callers_coordinates() {
    use super::columnar::Traced;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::*};
    use crate::compiled::trace::collect::Fact;
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "derive",
        DecisionContent::Graph(chain(vec![
            writer("bump", "a", "x + 1", true),
            writer("twice", "b", "x == 0 ? 1 + {} : a * 2", true),
        ])),
    );
    let decision = Decision::from(chain(vec![map("derive", "items")]))
        .with_loader(loader)
        .compiled_engine();
    let fields = [
        ("x", Column::new(Values::I64(&[3, 4, 0, 7]))),
        ("cold", Column::new(Values::I64(&[20, 30, 40, 50]))),
    ];
    let item = Column::new(Values::Struct {
        fields: &fields,
        len: 4,
    });
    let input = Columns::new(4).column(
        "items",
        Column::new(Values::List {
            offsets: &[0, 1, 1, 3, 4],
            child: Dictionary::Column(&item),
        }),
    );
    inspect::record_columns();
    let out = decision
        .evaluate_columns(
            &input,
            EvaluationOptions {
                trace: true,
                ..Default::default()
            },
        )
        .await;
    let log = inspect::columns();
    assert_eq!(
        log.iter()
            .filter(|e| matches!(e, Issue { rows: 4, .. }))
            .count(),
        1
    );
    assert!(log.contains(&Trace("trace fused stages", 2)), "{log:?}");
    assert!(log.contains(&CallInput {
        keys: vec!["x".into(), "cold".into()],
        rows: 4
    }));
    assert!(!log
        .iter()
        .any(|e| matches!(e, Trace("trace materialized row", _))));
    assert_eq!(
        out.errors.iter().map(Option::is_some).collect::<Vec<_>>(),
        [false, false, true, false]
    );
    let Some(Traced::Columns(batch)) = &out.traces else {
        panic!("column trace")
    };
    let empty = batch.recorded(1);
    assert!(matches!(&empty.records[1].fact, Fact::Items(items) if items.is_empty()));
    let failed = batch.recorded(2);
    let Fact::Sub {
        level,
        reused: false,
    } = &failed.records[1].fact
    else {
        panic!("child fault")
    };
    assert_eq!(level.records.len(), 3);
    assert_eq!(level.records[0].output.to_value(), json!({"x":0,"cold":40}));
    assert_eq!(
        level.records[2].input.to_value(),
        json!({"x":0,"cold":40,"a":1})
    );
    assert!(matches!(&level.records[2].output, Variable::Null));
    let final_row = batch.recorded(3);
    let Fact::Items(items) = &final_row.records[1].fact else {
        panic!("item trace")
    };
    let Fact::Sub { level, .. } = &items[0] else {
        panic!("child trace")
    };
    assert_eq!(level.records[1].input.to_value(), json!({"x":7,"cold":50}));
    assert_eq!(
        level.records[2].input.to_value(),
        json!({"x":7,"cold":50,"a":8})
    );
    assert_eq!(level.records[2].output.to_value()["b"], 16);
    let doc: Value = serde_json::from_str(&out.trace_json(2).unwrap()).unwrap();
    assert_eq!(doc["nodes"][1]["failed"], true);
    assert_eq!(doc["nodes"][1]["sub"]["nodes"][2]["failed"], true);
}

#[tokio::test]
async fn every_public_accessor_isolates_requests_and_keeps_aliases_inside_one_result() {
    use crate::compiled::runtime::{self, inspect, inspect::ColumnEvent::Domain};
    let graph = Decision::from(chain(vec![])).compiled_engine();
    let shared = Variable::from(json!({"n":4}));
    let row = Variable::empty_object();
    row.dot_insert("base", shared.clone());
    row.dot_insert("alias", shared.clone());
    row.dot_insert("nested", Variable::from_array(vec![shared.clone()]));
    for trace in [false, true] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        let single = graph
            .evaluate_with_opts(row.clone(), options)
            .await
            .unwrap();
        let batch = graph
            .evaluate_batch(&[row.clone(), row.clone()], options)
            .await;
        for first in [&single, batch[0].as_ref().unwrap()] {
            assert_eq!(first.trace.is_some(), trace);
            first.result.dot_insert("base.n", json!(9).into());
            assert_eq!(first.result.to_value()["alias"]["n"], 9);
            assert_eq!(first.result.to_value()["nested"][0]["n"], 9);
            assert_eq!(shared.to_value(), json!({"n":4}));
            assert_eq!(batch[1].as_ref().unwrap().result.to_value(), row.to_value());
        }

        for rows in [2, runtime::WIDTH + 1] {
            let values = vec![shared.clone(); rows];
            let codes = vec![0; rows];
            let base = Column::new(Values::Any(&values));
            let dictionary = Column::new(Values::Dict {
                keys: &codes,
                values: Dictionary::Column(&base),
            });
            let input = Columns::new(rows)
                .column("base", base)
                .column("alias", dictionary);
            inspect::record_columns();
            let out = graph.evaluate_columns(&input, options).await;
            let events = inspect::columns();
            assert!(out.errors.iter().all(Option::is_none));
            let copied: usize = events
                .iter()
                .filter_map(|e| match e {
                    Domain("output containers copied", count) => Some(*count),
                    _ => None,
                })
                .sum();
            assert_eq!(copied, rows, "{events:?}");
            let trace_before = out.trace_json(0);
            assert_eq!(trace_before.is_some(), trace);
            let find = |name: &str| {
                &out.columns
                    .iter()
                    .find(|(k, _)| k.as_ref() == name)
                    .unwrap()
                    .1
            };
            for (i, target) in [
                out.row(0).dot("base").unwrap(),
                find("alias").get(0),
                find("base").column().variable(0),
            ]
            .into_iter()
            .enumerate()
            {
                target.dot_insert("n", json!(i + 10).into());
                let expected = json!({"n":i + 10});
                assert_eq!(find("alias").column().variable(0).to_value(), expected);
                assert_eq!(out.row(0).to_value()["base"], expected);
                assert_eq!(find("base").get(0).to_value(), expected);
                assert_eq!(shared.to_value(), json!({"n":4}));
                for row in [1, rows - 1] {
                    assert_eq!(out.row(row).to_value(), input.row(row).to_value());
                }
                assert_eq!(out.trace_json(0), trace_before);
            }
        }
    }
}

#[tokio::test]
async fn rendering_and_external_mutation_cannot_change_frozen_values() {
    use super::columnar::Traced;
    let graph = Decision::from(chain(vec![
        writer("keep", "copy", "obj", true),
        writer("read", "n", "copy.n", true),
    ]))
    .compiled_engine();
    let obj = Variable::from(json!({"n":7}));
    let handles = [obj.clone(), obj.clone()];
    let input = Columns::new(2).column("obj", Column::new(Values::Any(&handles)));
    let out = graph
        .evaluate_columns(
            &input,
            EvaluationOptions {
                trace: true,
                ..Default::default()
            },
        )
        .await;
    let Some(Traced::Columns(batch)) = &out.traces else {
        panic!("column trace")
    };
    let first = batch.document(0).unwrap();
    let decoded = first.to_variable();
    decoded.dot_insert("kind", Variable::Null);
    let script = batch.recorded(0).script_trace().into_graph().unwrap();
    script["input"].output.dot_insert("obj.n", Variable::Null);
    script["keep"].output.dot_insert("copy.n", Variable::Null);
    obj.dot_insert("n", Variable::Null);
    out.row(0).dot_insert("copy.n", Variable::Null);
    assert_eq!(batch.json(0).unwrap(), first.json());
    assert_eq!(first.to_value()["kind"], "graph");
    for row in 0..2 {
        let records = batch.recorded(row).records;
        assert_eq!(records[0].output.to_value(), json!({"obj":{"n":7}}));
        assert_eq!(records[1].output.to_value()["copy"]["n"], 7);
        assert_eq!(records[2].input.to_value()["copy"]["n"], 7);
        let raw: Value = serde_json::from_str(&batch.json(row).unwrap()).unwrap();
        assert_eq!(raw["nodes"][1]["results"]["copy"]["n"], 7);
    }
}

#[tokio::test]
async fn selectors_update_hidden_row_aliases_without_copying_independent_values() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "read",
        DecisionContent::Graph(chain(vec![expression("read", "rate")])),
    );
    let call = json!({"type":"decisionNode","id":"change","name":"change","content":{
        "key":"read","inputField":"v = base; v.rate = amount; v",
        "passThrough":true,"outputPath":"after"
    }});
    let graph = Decision::from(chain(vec![call]))
        .with_loader(loader)
        .compiled_engine();
    let shared = Variable::from(json!({"rate":-1, "untouched":{"extra":9}}));
    let pool = Variable::from_array(vec![shared.clone(), shared.clone()]);
    let records: Vec<_> = [5, 8]
        .into_iter()
        .map(|amount| {
            let row = Variable::from(json!({"amount":amount, "cold":{"other":[1,2]}}));
            row.dot_insert("base", shared.clone());
            row.dot_insert("b", shared.clone());
            row.dot_insert("pool", pool.clone());
            row
        })
        .collect();
    for trace in [false, true] {
        inspect::record_columns();
        let output = graph
            .evaluate_batch(
                &records,
                EvaluationOptions {
                    trace,
                    ..Default::default()
                },
            )
            .await;
        let log = inspect::columns();
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("private receiver", 1))
                .count(),
            2,
            "{log:?}"
        );
        for (result, n) in output.into_iter().zip([5, 8]) {
            let result = result.unwrap().result.to_value();
            assert_eq!(result["base"]["rate"], n);
            assert_eq!(result["b"]["rate"], n);
            assert_eq!(result["pool"][0]["rate"], n);
            assert_eq!(result["pool"][1]["rate"], n);
            assert_eq!(result["after"]["x"], n);
        }
        assert_eq!(shared.to_value()["rate"], -1);
    }
}

#[tokio::test]
async fn local_lane_writes_and_private_receivers_can_still_tile() {
    use crate::compiled::runtime::{self, inspect, inspect::ColumnEvent::Domain};
    let rows = runtime::WIDTH + 1;
    let values: Vec<_> = (0..rows as i64).collect();
    let original = Variable::from(json!({"n":-1}));
    let shared = vec![original.clone(); rows];
    let columns = Columns::new(rows)
        .column("amount", Column::new(Values::I64(&values)))
        .column("base", Column::new(Values::Any(&shared)));
    for (source, copies) in [("v = amount; v", 0), ("v = base; v.n = amount; v.n", rows)] {
        let d = Decision::from(chain(vec![expression("value", source)])).compiled_engine();
        inspect::record_columns();
        let output = d
            .evaluate_columns(&columns, EvaluationOptions::default())
            .await;
        let log = inspect::columns();
        assert!(output.errors.iter().all(Option::is_none));
        assert_eq!(output.row(rows - 1).to_value()["x"], rows - 1);
        assert!(log.contains(&Domain("program tile", runtime::WIDTH)));
        assert!(log.contains(&Domain("program tile", 1)));
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("private receiver", 1))
                .count(),
            copies
        );
        assert_eq!(original.to_value()["n"], -1);
    }
}

#[tokio::test]
async fn a_mapped_patch_retains_the_nested_alias_of_the_list_selected_by_each_merge() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};

    let table = json!({"type":"decisionTableNode","id":"table","name":"table","content":{
        "executionMode":"loop","passThrough":true,"hitPolicy":"first",
        "inputField":"[b, fresh]","outputPath":"groups",
        "inputs":[{"id":"i","field":"tag"}],"outputs":[{"id":"o","field":"tag"}],
        "rules":[{"_id":"match","i":"","o":"tag"}]
    }});
    let mark = json!({"type":"expressionNode","id":"mark","name":"mark","content":{
        "expressions":[
            {"id":"box","key":"box","value":"groups[0].state"},
            {"id":"used","key":"box.used","value":"true"},
            {"id":"original","key":"original","value":"a.state.used"},
            {"id":"replacement","key":"replacement","value":"b.state.used"},
            {"id":"tail","key":"tail","value":"groups[1].tag"}
        ]
    }});
    let graph = Decision::from(chain(vec![
        writer("queue", "groups", "[a, old]", true),
        table,
        mark,
    ]))
    .compiled_engine();
    let inputs: Vec<Variable> = ["old", "new"]
        .into_iter()
        .map(|tail| {
            Variable::from(json!({
                "a":{"tag":"main","state":{"used":false}},
                "b":{"tag":"main","state":{"used":false}},
                "old":{"tag":"old"},"fresh":{"tag":tail}
            }))
        })
        .collect();
    let main = Column::new(Values::Strs(&["main", "main"]));
    let used = Column::new(Values::Bool {
        bits: &[0],
        offset: 0,
    });
    let columns = Columns::new(2)
        .column("a.tag", main)
        .column("a.state.used", used)
        .column("b.tag", main)
        .column("b.state.used", used)
        .column("old.tag", Column::new(Values::Strs(&["old", "old"])))
        .column("fresh.tag", Column::new(Values::Strs(&["old", "new"])));

    for trace in [false, true] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        let rows = graph.evaluate_batch(&inputs, options).await;
        inspect::record_columns();
        let output = graph.evaluate_columns(&columns, options).await;
        let log = inspect::columns();
        assert!(output.errors.iter().all(Option::is_none));
        assert!(log.contains(&Domain("list dynamic fields", 4)), "{log:?}");
        // An equal patch keeps the old list. A difference in the tail
        // replaces the entire list, including its otherwise equal head.
        for (row, result) in rows.into_iter().enumerate() {
            let expected = json!({
                "box":{"used":true}, "original":row == 0, "replacement":row == 1,
                "tail":if row == 0 { "old" } else { "new" }
            });
            assert_eq!(result.unwrap().result.to_value(), expected);
            assert_eq!(output.row(row).to_value(), expected);
            let input = inputs[row].to_value();
            assert_eq!(input["a"]["state"]["used"], false);
            assert_eq!(input["b"]["state"]["used"], false);
        }
    }
}

#[tokio::test]
async fn dotted_first_and_collect_results_feed_a_mapped_call_as_fields() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::*};
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "total",
        DecisionContent::Graph(chain(vec![expression("add", "quote.net + quote.tax")])),
    );
    let items: [Variable; 3] = [
        json!([{"v":1},{"v":2}]).into(),
        json!([]).into(),
        json!([{"v":7}]).into(),
    ];
    for first in [true, false] {
        let mut table = json!({"type":"decisionTableNode","id":"prices","name":"prices","content":{
            "hitPolicy":"collect","outputPath":"hits",
            "inputs":[{"id":"i","field":"v"}],
            "outputs":[
                {"id":"n","field":"quote.net"},
                {"id":"c","field":"details.code"},
                {"id":"t","field":"quote.tax"}
            ],
            "rules":[
                {"_id":"a","i":"> 0","n":"v","c":"'yes'","t":"v + 1"},
                {"_id":"b","i":"1","n":"v + 1","t":"v + 2"}
            ]
        }});
        let input = if first {
            table["content"]["hitPolicy"] = json!("first");
            table["content"]["executionMode"] = json!("loop");
            table["content"]["inputField"] = json!("items");
            Columns::new(3).column("items", Column::new(Values::Any(&items)))
        } else {
            Columns::new(3).column("v", Column::new(Values::I64(&[1, -1, 7])))
        };
        let graph = Decision::from(chain(vec![table, map("total", "hits")]))
            .with_loader(loader.clone())
            .compiled_engine();
        for trace in [false, true] {
            inspect::record_columns();
            let out = graph
                .evaluate_columns(
                    &input,
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            let log = inspect::columns();
            assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
            assert!(
                log.iter().any(|event| matches!(event,
                    CallInput { keys, rows: 3 }
                        if keys.iter().any(|k| k.as_ref() == "quote.net")
                            && keys.iter().any(|k| k.as_ref() == "quote.tax")
                )),
                "{log:?}"
            );
            assert!(
                !log.iter().any(|event| matches!(
                    event,
                    Domain(
                        "record aggregate"
                            | "record item objects"
                            | "list item handles"
                            | "list dense records"
                            | "list cell output",
                        _
                    )
                )),
                "{log:?}"
            );
            assert_eq!(out.row(0).to_value(), json!({"out":[{"x":3},{"x":5}]}));
            assert_eq!(out.row(1).to_value(), json!({"out":[]}));
            assert_eq!(out.row(2).to_value(), json!({"out":[{"x":15}]}));
            if trace {
                let raw = out.trace_json(0).unwrap();
                assert!(serde_json::from_str::<Value>(&raw).is_ok());
                assert!(raw.contains("prices"));
            }
        }
    }
}

#[tokio::test]
async fn reused_graph_binds_current_fields_across_single_batch_and_native_requests() {
    let graph = Decision::from(chain(vec![writer("copy", "seen", "amount ?? 41", false)]))
        .compiled_engine();
    let pad = Column::new(Values::I64(&[900, 901]));
    let tail = Columns::new(2)
        .column("a", pad)
        .column("b", pad)
        .column("c", pad)
        .column("d", pad)
        .column("e", pad)
        .column("amount", Column::new(Values::I64(&[5, 6])));
    let front = Columns::new(2)
        .column("amount", Column::new(Values::Strs(&["a", "b"])))
        .column("a", pad)
        .column("b", pad)
        .column("c", pad)
        .column("d", pad)
        .column("e", pad);
    let batch: Vec<Variable> = [
        json!({"amount":19,"a":0,"b":1,"c":2,"d":3,"e":4}),
        json!({"a":5,"b":6,"c":7,"d":8,"e":9}),
    ]
    .map(Variable::from)
    .into();
    for trace in [false, true, false] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        let native = graph.evaluate_columns(&tail, options).await;
        assert!(native.errors.iter().all(Option::is_none));
        assert_eq!(native.row(0).to_value(), json!({"seen":5}));
        let one = graph
            .evaluate_with_opts(
                json!({"b":2,"a":9,"amount":-7,"d":4,"c":3,"f":8}).into(),
                options,
            )
            .await
            .unwrap();
        assert_eq!(one.result.to_value(), json!({"seen":-7}));
        let mixed = graph.evaluate_batch(&batch, options).await;
        assert_eq!(
            mixed[0].as_ref().unwrap().result.to_value(),
            json!({"seen":19})
        );
        assert_eq!(
            mixed[1].as_ref().unwrap().result.to_value(),
            json!({"seen":41})
        );
        let current = graph.evaluate_columns(&front, options).await;
        assert!(current.errors.iter().all(Option::is_none));
        assert_eq!(current.row(1).to_value(), json!({"seen":"b"}));
        assert_eq!(native.row(1).to_value(), json!({"seen":6}));
    }
}
