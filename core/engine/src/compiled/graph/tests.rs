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
        ("$root != null", false),
        ("(null) == (($root))", false),
        ("[$root == null, $nodes.input.o.k, $nodes != null]", false),
        ("[$root != null, $root]", true),
        ("[$root != null, $nodes.input]", true),
        ("$root == $nodes.input", true),
        ("$nodes.input.o.k", false),
        ("$nodes.input != null", false),
        ("null == $nodes.input", false),
        ("[$nodes.input.o.k, keys($root)]", false),
        ("$nodes.input", true),
        ("$nodes.missing", false),
        ("[$nodes.missing, $nodes.input.o]", false),
        ("$nodes.op", false),
        ("[$nodes.input.o.k, $nodes.input]", true),
        ("$nodes[which].o", false),
        ("$nodes[which]", true),
        ("$nodes[which] != null", false),
        ("$nodes[$nodes.input.which].o.k", false),
        ("$nodes[$nodes.input].x", true),
        ("$nodes[which].$nodes.input.x", true),
        ("[$nodes[which].o, $nodes.input]", true),
        ("[$nodes.input.o, keys($nodes)]", false),
        ("$nodes.input.o.$nodes.other", true),
        ("$nodes.input.$nodes.outer.x", true),
        ("keys($nodes)", false),
        ("type($nodes)", false),
        ("null != $nodes", false),
        (
            "[$nodes == null, keys($nodes ?? {}), $nodes[which].x]",
            false,
        ),
        ("[type($nodes), $nodes != null, $nodes]", true),
    ] {
        let child = program(source);
        let graph = Call::compiled(&child).unwrap();
        assert_eq!(super::link::needs_parent(graph), expected, "{source}");
    }
}

#[test]
fn only_value_positions_can_forward_a_hidden_root() {
    use crate::compiled::runtime::HistoryRead;

    for (source, returned) in [
        ("$root", true),
        ("enabled ? ({nested:[$root]}) : [$root]", true),
        ("[$root, $nodes]", false),
        ("[$root, $root[which]]", false),
        ("{[$root['$nodes'].input.which]:$root}", false),
        ("[$root, keys($root['$nodes'])]", false),
        ("$root['$nodes'].input.marker", false),
        ("map(items, $root)", false),
    ] {
        let input = program(source);
        let graph = Call::compiled(&input).unwrap();
        let step = &graph.body.steps[1];
        assert!(step.action.history.body.whole(), "{source}");
        assert_eq!(
            matches!(step.action.history.body, HistoryRead::ReturnedRoot),
            returned,
            "{source}"
        );
    }
    let selector = graph("decisionNode", json!({"key":"child","inputField":"$root"}));
    let table = graph(
        "decisionTableNode",
        json!({
            "hitPolicy":"first", "inputs":[{"id":"test"}],
            "outputs":[{"id":"result","field":"a"}],
            "rules":[{"_id":"only","test":"true","result":"[$root]"}]
        }),
    );
    let select = &Call::compiled(&selector).unwrap().body.steps[1].action;
    let lookup = &Call::compiled(&table).unwrap().body.steps[1].action;
    assert!(matches!(select.history.selector, HistoryRead::Whole));
    assert!(matches!(lookup.history.body, HistoryRead::Whole));
    let guarded = graph(
        "decisionNode",
        json!({"key":"child","inputField":"(null) == ($root) ? [] : items"}),
    );
    let select = &Call::compiled(&guarded).unwrap().body.steps[1].action;
    assert!(matches!(&select.history.selector, HistoryRead::Fields(v) if v.is_empty()));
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
            {"id":"t","key":"t","value":"type($root)"},
            {"id":"p","key":"p","value":"null != ($root)"}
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
            for op in ["history inherited rows", "history named version rows"] {
                assert_eq!(log.contains(&Domain(op, 4)), full, "{log:?}");
            }
            assert!(!log.contains(&Domain("history full rows", 4)), "{log:?}");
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
async fn mapped_root_returns_drop_only_history_hidden_at_publication() {
    use super::columnar::Traced;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    use crate::compiled::trace::collect::Fact;

    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "capture",
        DecisionContent::Graph(chain(vec![writer("save", "a", "[$root]", false)])),
    );
    let mut call = map("capture", "items");
    call["content"]["passThrough"] = json!(true);
    let graph = Decision::from(chain(vec![call]))
        .with_loader(loader)
        .compiled_engine();
    let items: [Variable; 2] = [
        json!([{"k":1,"$nodes":{"user":7}},{"k":2,"$nodes":{"user":8}}]).into(),
        json!([]).into(),
    ];
    let columns = Columns::new(2)
        .column("items", Column::new(Values::Any(&items)))
        .column("marker", Column::new(Values::I64(&[41, 42])));
    let rows: Vec<_> = (0..2).map(|i| columns.row(i)).collect();
    let expected = [
        json!({"marker":41,"items":[{"k":1},{"k":2}],
            "out":[{"k":1,"a":[{"k":1}]},{"k":2,"a":[{"k":2}]}]}),
        json!({"marker":42,"items":[],"out":[]}),
    ];
    for trace in [false, true, false] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        inspect::record_columns();
        let output = graph.evaluate_columns(&columns, options).await;
        let log = inspect::columns();
        assert!(output.errors.iter().all(Option::is_none), "{log:?}");
        assert_eq!(
            log.contains(&Domain("history public return", 2)),
            !trace,
            "{log:?}"
        );
        for label in ["history inherited rows", "history full rows"] {
            assert_eq!(log.contains(&Domain(label, 2)), trace, "{log:?}");
        }
        // Even the trace uses Lane's own snapshot. It must not first
        // recursively detach the parent list for every item.
        assert!(
            !log.iter()
                .any(|e| matches!(e, Domain("history copied slots", _))),
            "{log:?}"
        );
        let batch = graph.evaluate_batch(&rows, options).await;
        for (i, want) in expected.iter().enumerate() {
            let single = graph
                .evaluate_with_opts(rows[i].clone(), options)
                .await
                .unwrap();
            assert_eq!(single.result.to_value(), *want);
            assert_eq!(batch[i].as_ref().unwrap().result.to_value(), *want);
            assert_eq!(output.row(i).to_value(), *want);
        }
        if trace {
            let Some(Traced::Columns(trace)) = &output.traces else {
                panic!("column trace")
            };
            let level = trace.recorded(0);
            let Fact::Items(items) = &level.records[1].fact else {
                panic!("mapped calls")
            };
            let Fact::Sub { level: child, .. } = &items[0] else {
                panic!("child")
            };
            let saved = child.records[1].output.to_value();
            let history = &saved["a"][0]["$nodes"];
            assert_eq!(history["input"]["$nodes"]["input"]["marker"], 41);
            assert!(history.get("user").is_none());
        }
        assert_eq!(items[0].to_value()[0]["$nodes"]["user"], 7);
    }
}

#[tokio::test]
async fn root_return_key_does_not_turn_scalar_or_list_items_into_objects() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    let mut save = writer("save", "a", "[$root]", false);
    save["content"]["executionMode"] = json!("loop");
    save["content"]["inputField"] = json!("items");
    save["content"]["outputPath"] = json!("out");
    let graph = Decision::from(chain(vec![save])).compiled_engine();
    let items: [Variable; 1] = [json!([7, false, null, [1, 2], {"x":3}]).into()];
    let columns = Columns::new(1).column("items", Column::new(Values::Any(&items)));
    for trace in [false, true] {
        inspect::record_columns();
        let out = graph
            .evaluate_columns(
                &columns,
                EvaluationOptions {
                    trace,
                    ..Default::default()
                },
            )
            .await;
        let log = inspect::columns();
        assert!(out.errors[0].is_none(), "{log:?}");
        assert_eq!(
            log.contains(&Domain("history key only", 5)),
            !trace,
            "{log:?}"
        );
        assert_eq!(
            out.row(0).to_value(),
            json!({"out":[{"a":[7]},{"a":[false]},{"a":[null]},{"a":[[1,2]]},{"a":[{"x":3}]}]})
        );
    }
}

#[tokio::test]
async fn returned_roots_keep_history_for_caller_and_local_readers() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    let loader = Arc::new(MemoryLoader::default());
    let leaf = writer("save", "a", "[{row:$root}]", false);
    loader.add("leaf", DecisionContent::Graph(chain(vec![leaf.clone()])));
    loader.add(
        "middle",
        DecisionContent::Graph(chain(vec![map("leaf", "xs")])),
    );
    let items: [Variable; 1] = [json!([{"xs":[{"k":2}]}]).into()];
    let columns = Columns::new(1)
        .column("items", Column::new(Values::Any(&items)))
        .column("marker", Column::new(Values::I64(&[13])));
    for observed in [true, false] {
        let mut nodes = vec![map("middle", "items")];
        if observed {
            nodes.push(writer(
                "read",
                "v",
                "out[0].out[0].a[0].row['$nodes'].input['$nodes'].input['$nodes'].input.marker",
                false,
            ));
        }
        let graph = Decision::from(chain(nodes))
            .with_loader(loader.clone())
            .compiled_engine();
        inspect::record_columns();
        let output = graph.evaluate_columns(&columns, Default::default()).await;
        let log = inspect::columns();
        assert!(output.errors[0].is_none(), "{log:?}");
        assert_eq!(
            log.contains(&Domain("history full rows", 1)),
            observed,
            "{log:?}"
        );
        if observed {
            assert_eq!(output.row(0).to_value(), json!({"v":13}));
        } else {
            assert_eq!(
                output.row(0).to_value(),
                json!({"out":[{"out":[{"a":[{"row":{"k":2}}]}]}]})
            );
            assert!(
                !log.iter().any(|e| matches!(
                    e,
                    Domain("history inherited rows" | "history complete versions", _)
                )),
                "{log:?}"
            );
        }
    }

    let mut local = leaf;
    local["content"]["expressions"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "id":"later", "key":"v", "value":"$.a[0].row['$nodes'].input.marker"
        }));
    let graph = Decision::from(chain(vec![local])).compiled_engine();
    let output = graph.evaluate_columns(&columns, Default::default()).await;
    assert!(output.errors[0].is_none());
    assert_eq!(output.row(0).to_value()["v"], 13);
}

#[tokio::test]
async fn shadowed_root_outputs_rebind_both_patch_guards_and_keep_aliases() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "leaf",
        DecisionContent::Graph(chain(vec![writer("save", "a", "[$root]", false)])),
    );
    let mut call = map("leaf", "items");
    call["content"]["passThrough"] = json!(true);
    let graph = Decision::from(chain(vec![call]))
        .with_loader(loader)
        .compiled_engine();
    let items: [Variable; 1] = [json!([{"k":1}]).into()];
    let existing: [Variable; 1] = [json!([{"k":1,"a":[]}]).into()];
    let fresh = Columns::new(1).column("items", Column::new(Values::Any(&items)));
    let item_collision = Columns::new(1).column("items", Column::new(Values::Any(&existing)));
    // The previous output is equal to the shortened result before cleaning.
    // Only the full history makes the patch replace the alias to "old".
    let alias: [Variable; 1] = [json!([{"k":1,"$nodes":null}]).into()];
    let record = Variable::from(json!({"k":1}));
    record.dot_insert("a", alias[0].clone());
    let previous = [Variable::from_array(vec![record])];
    let collision = Columns::new(1)
        .column("items", Column::new(Values::Any(&items)))
        .column("out", Column::new(Values::Any(&previous)))
        .column("old", Column::new(Values::Any(&alias)));
    for input in [&fresh, &collision, &item_collision, &fresh] {
        inspect::record_columns();
        let output = graph.evaluate_columns(input, Default::default()).await;
        let log = inspect::columns();
        assert!(output.errors[0].is_none(), "{log:?}");
        assert_eq!(
            log.contains(&Domain("history full rows", 1)),
            !std::ptr::eq(input, &fresh),
            "{log:?}"
        );
        if std::ptr::eq(input, &collision) {
            let row = output.row(0);
            let list = row.dot("out").unwrap().as_array().unwrap();
            let a = list.borrow()[0].dot("a").unwrap().as_array().unwrap();
            let old = row.dot("old").unwrap().as_array().unwrap();
            assert!(!Rc::ptr_eq(&a, &old));
            assert_eq!(row.to_value()["out"], json!([{"k":1,"a":[{"k":1}]}]));
            assert_eq!(alias[0].to_value(), json!([{"k":1,"$nodes":null}]));
        }
    }
}

#[tokio::test]
async fn mapped_root_fields_issue_three_operands_across_wide_native_records() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    let graph = Decision::from(chain(vec![json!({
        "type":"expressionNode","id":"op","name":"op","content":{
            "executionMode":"loop","inputField":"items","outputPath":"out",
            "expressions":[
                {"id":"x","key":"x","value":"$root.f63"},
                {"id":"y","key":"y","value":"$root.f00"},
                {"id":"z","key":"z","value":"$root.f01 ?? -1"}
            ]
        }
    })]))
    .compiled_engine();
    let names: Vec<_> = (0..64).map(|i| format!("f{i:02}")).collect();
    let values: Vec<_> = (0..64i64).map(|n| [n, n + 1, n + 2]).collect();
    let mut fields: Vec<_> = names
        .iter()
        .zip(&values)
        .enumerate()
        .map(|(i, (name, nums))| {
            let column = if i == 0 {
                Column::new(Values::Strs(&["a", "b", "c"]))
            } else if i == 1 {
                Column::with_validity(Values::I64(nums), &[0b101], 0)
            } else {
                Column::new(Values::I64(nums))
            };
            (name.as_str(), column)
        })
        .collect();
    for trace in [false, true, false] {
        fields.reverse();
        let child = Column::new(Values::Struct {
            fields: &fields,
            len: 3,
        });
        let columns = Columns::new(3).column(
            "items",
            Column::new(Values::List {
                offsets: &[0, 2, 2, 3],
                child: Dictionary::Column(&child),
            }),
        );
        inspect::record_columns();
        let result = graph
            .evaluate_columns(
                &columns,
                EvaluationOptions {
                    trace,
                    ..Default::default()
                },
            )
            .await;
        let log = inspect::columns();
        assert!(
            result.errors.iter().all(Option::is_none),
            "{:?}",
            result.errors
        );
        assert!(log.contains(&Domain("root operand fields", 3)), "{log:?}");
        assert!(log.contains(&Domain("root column rows", 3)), "{log:?}");
        assert!(
            !log.iter()
                .any(|e| matches!(e, Domain("scope slots" | "history key only", _))),
            "{log:?}"
        );
        assert_eq!(
            result.row(0).to_value(),
            json!({"out":[
                {"x":63,"y":"a","z":1},{"x":64,"y":"b","z":-1}
            ]})
        );
        assert_eq!(result.row(1).to_value(), json!({"out":[]}));
        assert_eq!(
            result.row(2).to_value(),
            json!({"out":[{"x":65,"y":"c","z":3}]})
        );
    }
}

#[tokio::test]
async fn nested_root_and_prior_output_reads_keep_the_history_in_parent_coordinates() {
    use super::columnar::Traced;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    use crate::compiled::trace::collect::Fact;

    let score = json!({"type":"expressionNode","id":"score","name":"score","content":{
        "executionMode":"loop","inputField":"items","outputPath":"rows",
        "expressions":[
            {"id":"v","key":"v","value":"v"},
            {"id":"tag","key":"tag","value":"tag ?? $nodes.seed.parent"},
            {"id":"hit","key":"hit","value":"$.tag == $nodes.input.tag"},
            {"id":"raw","key":"raw","value":"$root.v"},
            {"id":"mark","key":"mark","value":"$.v == $nodes.seed.cut"}
        ]
    }});
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "child",
        DecisionContent::Graph(chain(vec![writer("seed", "parent", "tag", true), score])),
    );
    let graph = Decision::from(chain(vec![map("child", "groups")]))
        .with_loader(loader)
        .compiled_engine();
    let groups: [Variable; 3] = [
        json!([
            {"tag":"a","cut":1,"items":[{"v":1,"tag":null},{"v":2,"tag":"b"}],"cold":7},
            {"tag":"b","cut":1,"items":[],"cold":8}
        ])
        .into(),
        json!([]).into(),
        json!([{"tag":"c","cut":2,"items":[{"v":1,"tag":null},{"v":2,"tag":"c"}],"cold":9}]).into(),
    ];
    let input = Columns::new(3).column("groups", Column::new(Values::Any(&groups)));
    let rows: Vec<_> = (0..3).map(|i| input.row(i)).collect();
    let expected = graph
        .interpreted()
        .evaluate_batch(&rows, Default::default())
        .await;
    for trace in [false, true] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        inspect::record_columns();
        let result = graph.evaluate_columns(&input, options).await;
        let log = inspect::columns();
        assert!(result.errors.iter().all(Option::is_none), "{log:?}");
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("root column rows", 4))
                .count(),
            1,
            "{log:?}"
        );
        assert!(
            !log.iter().any(|e| matches!(e, Domain("scope slots", _))),
            "{log:?}"
        );
        let batch = graph.evaluate_batch(&rows, options).await;
        for (i, row) in rows.iter().enumerate() {
            let want = expected[i].as_ref().unwrap().result.to_value();
            let one = graph
                .evaluate_with_opts(row.deep_clone(), options)
                .await
                .unwrap();
            assert_eq!(one.result.to_value(), want);
            assert_eq!(batch[i].as_ref().unwrap().result.to_value(), want);
            assert_eq!(result.row(i).to_value(), want);
            assert_eq!(result.trace_json(i).is_some(), trace);
        }
        assert_eq!(
            result.row(0).to_value()["out"][0]["rows"],
            json!([
                {"v":1,"raw":1,"tag":"a","hit":true,"mark":true},
                {"v":2,"raw":2,"tag":"b","hit":false,"mark":false}
            ])
        );
        if trace {
            let Some(Traced::Columns(trace)) = &result.traces else {
                panic!("column trace")
            };
            let level = trace.recorded(2);
            let Fact::Items(items) = &level.records[1].fact else {
                panic!("items")
            };
            let Fact::Sub { level: child, .. } = &items[0] else {
                panic!("child")
            };
            assert_eq!(child.records[0].output.to_value()["cold"], 9);
            assert_eq!(child.records[1].output.to_value()["parent"], "c");
            assert_eq!(child.records[2].output.to_value()["rows"][1]["mark"], true);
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
async fn a_table_miss_keeps_the_field_after_a_nested_patch_in_results_and_traces() {
    use super::columnar::Traced;

    let table = json!({"type":"decisionTableNode","id":"table","name":"table","content":{
        "passThrough":true,"hitPolicy":"first",
        "inputs":[{"id":"i","field":"x"}],"outputs":[{"id":"r","field":"o.r"}],
        "rules":[{"_id":"positive","i":"> 0","r":"5"}]
    }});
    let graph = Decision::from(chain(vec![
        writer("start", "o.r", "{}", true),
        table,
        writer("sibling", "o.s", "1", true),
        writer("after", "n", "o.r == null", true),
    ]))
    .compiled_engine();
    let input = Columns::new(2).column("x", Column::new(Values::I64(&[1, -1])));
    let rows = [input.row(0), input.row(1)];
    for trace in [false, true] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        let batch = graph.evaluate_batch(&rows, options).await;
        let columns = graph.evaluate_columns(&input, options).await;
        for (row, expected) in [
            json!({"x":1,"o":{"r":5,"s":1},"n":false}),
            json!({"x":-1,"o":{"r":{},"s":1},"n":false}),
        ]
        .into_iter()
        .enumerate()
        {
            let single = graph
                .evaluate_with_opts(rows[row].deep_clone(), options)
                .await
                .unwrap();
            assert_eq!(single.result.to_value(), expected);
            assert_eq!(batch[row].as_ref().unwrap().result.to_value(), expected);
            assert!(columns.errors[row].is_none());
            assert_eq!(columns.row(row).to_value(), expected);
            if trace {
                let Some(Traced::Columns(log)) = &columns.traces else {
                    panic!("missing column trace")
                };
                let level = log.recorded(row);
                assert_eq!(level.records[4].output.to_value(), expected);
                assert_eq!(level.records[5].input.to_value(), expected);
            }
        }
    }
}

#[tokio::test]
async fn sparse_item_patches_stay_packed_through_scalar_reads_and_output() {
    use super::columnar::Traced;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};

    let mut patch = writer("patch", "a", "a", true);
    patch["content"]["executionMode"] = json!("loop");
    patch["content"]["inputField"] = json!("items");
    patch["content"]["outputPath"] = json!("items");
    let read = json!({"type":"expressionNode","id":"read","name":"read","content":{
        "passThrough":true,"expressions":[
            {"id":"n","key":"n","value":"len(items)"},
            {"id":"nn","key":"nn","value":"count(items, #.a == null)"},
            {"id":"s","key":"s","value":"sum(map(items, type(#.a) == 'number' ? #.a : 0))"}
        ]
    }});
    let graph = Decision::from(chain(vec![patch, read])).compiled_engine();
    // Deleting a null changes the first list. The other two keep their
    // values, including the order of keys on an untouched sparse item.
    let lists: [Variable; 3] = [
        json!([{"x":1,"a":null,"z":3},{"a":2,"x":4},{"z":5}]).into(),
        json!([]).into(),
        json!([{"z":6,"a":7,"x":8}]).into(),
    ];
    let input = Columns::new(3).column("items", Column::new(Values::Any(&lists)));
    let rows: Vec<_> = (0..3).map(|i| input.row(i)).collect();
    let expected = graph
        .interpreted()
        .evaluate_batch(&rows, Default::default())
        .await;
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
        let mut encoded = String::new();
        out.write_rows(&mut encoded);
        let log = inspect::columns();
        assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
        assert!(log.contains(&Domain("packed list return", 3)), "{log:?}");
        // All uses of #.a borrow the same direct Lane field. A path
        // projection here would charge a second binding for that field.
        let bound: Vec<_> = log
            .iter()
            .filter_map(|e| match e {
                Domain("packed Lane fields", n) => Some(*n),
                _ => None,
            })
            .collect();
        assert_eq!(bound, [1], "{log:?}");
        assert!(
            !log.iter().any(|e| matches!(
                e,
                Domain(
                    "packed projected column"
                        | "field packed comparisons"
                        | "packed list fallback"
                        | "record item objects"
                        | "list dense records",
                    _
                )
            )),
            "{log:?}"
        );
        let (_, items) = out
            .columns
            .iter()
            .find(|(key, _)| key.as_ref() == "items")
            .unwrap();
        assert_eq!(items.records().unwrap().offsets, &[0, 3, 3, 4]);
        for (row, want) in expected.iter().enumerate() {
            let want = &want.as_ref().unwrap().result;
            let json = serde_json::to_string(want).unwrap();
            assert_eq!(encoded.lines().nth(row), Some(json.as_str()));
            assert_eq!(serde_json::to_string(&out.row(row)).unwrap(), json);
            if trace {
                let Some(Traced::Columns(batch)) = &out.traces else {
                    panic!("column trace")
                };
                let level = batch.recorded(row);
                let stage = json!({"items":want.dot("items").unwrap()});
                assert_eq!(level.records[1].input.to_value(), rows[row].to_value());
                assert_eq!(level.records[1].output.to_value(), stage);
                assert_eq!(level.records[2].input.to_value(), stage);
                assert_eq!(level.records[2].output.to_value(), want.to_value());
            }
        }
    }
}

#[tokio::test]
async fn collect_tables_reuse_singleton_and_wide_lane_bindings_in_rule_order() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};

    let table = |name: &str| {
        json!({"type":"decisionTableNode","id":name,"name":name,"content":{
            "passThrough":true,"hitPolicy":"collect","outputPath":name,
            "inputs":[{"id":"test","field":"n"}],"outputs":[{"id":"value","field":"v"}],
            "rules":[
                {"_id":"positive","test":"> 0","value":"n + 1"},
                {"_id":"all","test":"","value":"s"}
            ]
        }})
    };
    let graph = Decision::from(chain(vec![table("a"), table("b")])).compiled_engine();
    let reference = graph.interpreted();
    for trace in [true, false] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        for (count, last) in [(1, 2), (65, 9), (1, -1)] {
            // The only positive row of the wide tile has a nonzero
            // coordinate. Its first output must precede the dense output.
            let mut numbers = vec![-1; count];
            numbers[count - 1] = last;
            let labels = vec!["other"; count];
            let columns = Columns::new(count)
                .column("n", Column::new(Values::I64(&numbers)))
                .column("s", Column::new(Values::Strs(&labels)));
            let rows: Vec<_> = (0..count).map(|row| columns.row(row)).collect();
            let batch = graph.evaluate_batch(&rows, options).await;
            inspect::record_columns();
            let out = graph.evaluate_columns(&columns, options).await;
            let log = inspect::columns();
            assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
            let cells = log
                .iter()
                .filter(|e| **e == Domain("Lane predicate cell", 1))
                .count();
            assert_eq!(cells, if count == 1 { 2 } else { 0 }, "{log:?}");
            assert!(
                log.contains(&Domain("Lane inline descriptors", 1)),
                "{log:?}"
            );
            for row in (0..count).filter(|&row| row == 0 || row == count - 1) {
                let expected = reference.evaluate(rows[row].deep_clone()).await.unwrap();
                let single = graph
                    .evaluate_with_opts(rows[row].deep_clone(), options)
                    .await
                    .unwrap();
                assert_eq!(out.row(row).to_value(), expected.result.to_value());
                assert_eq!(single.result.to_value(), expected.result.to_value());
                assert_eq!(
                    batch[row].as_ref().unwrap().result.to_value(),
                    expected.result.to_value()
                );
                assert_eq!(out.trace_json(row).is_some(), trace);
            }
        }
    }
}

#[tokio::test]
async fn chained_sparse_table_patches_stay_in_columns_and_keep_key_order() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};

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
                .filter(|e| matches!(e, Domain("packed list return", 4)))
                .count(),
            2,
            "{log:?}"
        );
        assert!(
            !log.iter()
                .any(|e| matches!(e, Domain("list parent partition", _))),
            "{log:?}"
        );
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
async fn caller_write_updates_a_returned_alias_but_not_child_history_or_either_trace() {
    use super::columnar::Traced;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    use crate::compiled::trace::collect::Fact;

    let loader = Arc::new(MemoryLoader::default());
    let capture = json!({"type":"expressionNode","id":"capture","name":"capture","content":{
        "expressions":[
            {"id":"s","key":"snap","value":"$nodes.input"},
            {"id":"a","key":"alias","value":"base"}
        ]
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
    let compiled = Decision::from(chain(vec![forward, write]))
        .with_loader(loader)
        .compiled_engine();
    let shared: Variable = json!({"rate":-1}).into();
    let handles = [shared.clone(), shared.clone()];
    let columns = Columns::new(2)
        .column("base", Column::new(Values::Any(&handles)))
        .column("amount", Column::new(Values::I64(&[9, 4])));
    let rows: Vec<_> = (0..2).map(|i| columns.row(i).deep_clone()).collect();
    let expected = compiled
        .interpreted()
        .evaluate_batch(&rows, Default::default())
        .await;
    for trace in [false, true] {
        let opts = EvaluationOptions {
            trace,
            ..Default::default()
        };
        inspect::record_columns();
        let result = compiled.evaluate_columns(&columns, opts).await;
        let log = inspect::columns();
        assert!(result.errors.iter().all(Option::is_none), "{log:?}");
        assert!(
            log.iter()
                .any(|e| matches!(e, Domain("history complete versions", _))),
            "{log:?}"
        );
        let batch = compiled.evaluate_batch(&rows, opts).await;
        for (i, amount) in [9, 4].into_iter().enumerate() {
            let want = expected[i].as_ref().unwrap().result.to_value();
            assert_eq!(want["snap"]["base"]["rate"], -1);
            assert_eq!(want["base"]["rate"], amount);
            assert_eq!(want["alias"]["rate"], amount);
            assert_eq!(want["after"]["x"], amount);
            assert_eq!(result.row(i).to_value(), want);
            assert_eq!(batch[i].as_ref().unwrap().result.to_value(), want);
            let one = compiled
                .evaluate_with_opts(rows[i].deep_clone(), opts)
                .await
                .unwrap();
            assert_eq!(one.result.to_value(), want);
            if trace {
                let Some(Traced::Columns(traces)) = &result.traces else {
                    panic!("column trace")
                };
                let caller = traces.recorded(i);
                let call = &caller.records[1];
                let Fact::Sub { level: child, .. } = &call.fact else {
                    panic!("child trace")
                };
                assert_eq!(caller.records[0].output.to_value()["base"]["rate"], -1);
                assert_eq!(child.records[0].output.to_value()["base"]["rate"], -1);
                for event in [call, &child.records[1]] {
                    let recorded = event.output.to_value();
                    assert_eq!(recorded["snap"]["base"]["rate"], -1);
                    assert_eq!(recorded["alias"]["rate"], -1);
                }
            }
        }
        assert_eq!(shared.to_value(), json!({"rate":-1}));
    }
}

#[tokio::test]
async fn record_identity_survives_rebinding_child_return_and_public_isolation() {
    use super::columnar::Traced;
    use crate::compiled::trace::collect::Fact;

    // Identical buffers in distinct logical fields must NOT create an alias.
    let v = Column::new(Values::I64(&[2, 5, 3]));
    let fields = [("v", v)];
    let record = Column::new(Values::Struct {
        fields: &fields,
        len: 3,
    });
    let nested = [("record", record)];
    let wrapper = Column::new(Values::Struct {
        fields: &nested,
        len: 3,
    });
    let native = Columns::new(3)
        .column("record", record)
        .column("wrapper", wrapper);
    let flat = Columns::new(3)
        .column("wrapper.record.v", v)
        .column("record.v", v);
    let rows: Vec<_> = (0..3).map(|i| native.row(i)).collect();
    for (source, first, b, keep, shared) in [
        (None, None, "record", "record", true),
        (None, Some("record"), "record", "a", true),
        (
            None,
            Some("record.v == 5 ? wrapper.record : record"),
            "record",
            "a",
            true,
        ),
        (Some("record.v"), Some("record"), "record", "a", true),
        (Some("copy"), Some("copy"), "copy", "a", true),
        (None, None, "wrapper", "wrapper.record", true),
        (None, Some("wrapper.record"), "wrapper", "a", true),
        (None, None, "record", "wrapper.record", false),
        (None, Some("child"), "record", "forward.a", true),
        (None, Some("table"), "record", "a", false),
    ] {
        let loader = Arc::new(MemoryLoader::default());
        let mut nodes = Vec::new();
        if let Some(key) = source {
            let value = if key == "copy" {
                "record"
            } else {
                "record.v + 1"
            };
            nodes.push(writer("make", key, value, false));
        }
        match first {
            Some("child") => {
                loader.add(
                    "put",
                    DecisionContent::Graph(chain(vec![writer("put", "a", "record", false)])),
                );
                nodes.push(
                    json!({"id":"first","name":"first","type":"decisionNode","content":{
                        "key":"put","passThrough":true,"outputPath":"forward"
                    }}),
                );
            }
            Some("table") => nodes.push(json!({
                "id":"first","name":"first","type":"decisionTableNode","content":{
                    "hitPolicy":"first","passThrough":true,
                    "inputs":[{"id":"v","field":"record.v"}],
                    "outputs":[{"id":"a","field":"a"}],
                    "rules":[{"_id":"r","v":"> 0","a":"record"}]
                }
            })),
            Some(path) => nodes.push(writer("first", "a", path, true)),
            None => {}
        }
        nodes.push(
            json!({"id":"last","name":"last","type":"expressionNode","content":{
                "expressions":[{"id":"b","key":"b","value":b},{"id":"k","key":"keep","value":keep}]
            }}),
        );
        loader.add("capture", DecisionContent::Graph(chain(nodes)));
        loader.add(
            "read",
            DecisionContent::Graph(chain(vec![expression("read", "v")])),
        );
        let capture = json!({"id":"capture","name":"capture","type":"decisionNode",
            "content":{"key":"capture"}});
        let path = if b == "wrapper" { "b.record" } else { "b" };
        let aliases =
            |original| shared && !(first.is_some_and(|s| s.contains('?')) && original == 5);
        let check = |result: &Variable, original: i64| {
            let left = result.dot(path).unwrap();
            let right = result.dot("keep").unwrap();
            let shared = aliases(original);
            assert_eq!(left.to_value()["v"], original);
            assert_eq!(right.to_value()["v"], original);
            assert_eq!(
                Rc::ptr_eq(&left.as_object().unwrap(), &right.as_object().unwrap()),
                shared,
                "{source:?} {first:?} {b} {keep}"
            );
            right.dot_insert("v", json!(77).into());
            assert_eq!(left.to_value()["v"], if shared { 77 } else { original });
        };
        for write in [false, true] {
            let mut steps = vec![capture.clone()];
            if write {
                steps.push(
                    json!({"id":"update","name":"update","type":"decisionNode","content":{
                        "key":"read","inputField":format!("t = keep; t.v = 9; {path}")
                    }}),
                );
            }
            let graph = Decision::from(chain(steps))
                .with_loader(loader.clone())
                .compiled_engine();
            for trace in [false, true] {
                let options = EvaluationOptions {
                    trace,
                    ..Default::default()
                };
                let batch = graph.evaluate_batch(&rows, options).await;
                for (i, row) in rows.iter().enumerate() {
                    let original = [2, 5, 3][i] + i64::from(source == Some("record.v"));
                    let one = graph
                        .evaluate_with_opts(row.deep_clone(), options)
                        .await
                        .unwrap();
                    let verify = |value: &Variable| {
                        if write {
                            let x = if aliases(original) { 9 } else { original };
                            assert_eq!(value.to_value(), json!({"x":x}));
                        } else {
                            check(value, original);
                        }
                    };
                    verify(&one.result);
                    verify(&batch[i].as_ref().unwrap().result);
                }
                for columns in [&native, &flat, &native] {
                    let out = graph.evaluate_columns(columns, options).await;
                    assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
                    for (i, row) in rows.iter().enumerate() {
                        let original = [2, 5, 3][i] + i64::from(source == Some("record.v"));
                        let before = out.trace_json(i);
                        if write {
                            let x = if aliases(original) { 9 } else { original };
                            assert_eq!(out.row(i).to_value(), json!({"x":x}));
                        } else {
                            check(&out.row(i), original);
                        }
                        assert_eq!(out.trace_json(i), before);
                        assert_eq!(before.is_some(), trace);
                        if trace {
                            let Some(Traced::Columns(traces)) = &out.traces else {
                                panic!("trace")
                            };
                            let level = traces.recorded(i);
                            let call = &level.records[1];
                            let Fact::Sub { level: child, .. } = &call.fact else {
                                panic!("child")
                            };
                            assert_eq!(call.output.to_value()["keep"]["v"], original);
                            let index =
                                1 + usize::from(source.is_some()) + usize::from(first.is_some());
                            assert_eq!(
                                child.records[index].output.to_value()["keep"]["v"],
                                original
                            );
                        }
                        assert_eq!(row.to_value(), native.row(i).to_value());
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn masked_native_parent_and_projected_list_share_live_members() {
    let fields = [("v", Column::new(Values::I64(&[2, 5, 12, 3])))];
    let boxed = [(
        "box",
        Column::new(Values::Struct {
            fields: &fields,
            len: 4,
        }),
    )];
    let items = Column::new(Values::Struct {
        fields: &boxed,
        len: 4,
    });
    let envelope = [(
        "items",
        Column::new(Values::List {
            offsets: &[0, 1, 3, 4],
            child: Dictionary::Column(&items),
        }),
    )];
    let columns = Columns::new(3).column(
        "envelope",
        Column::with_validity(
            Values::Struct {
                fields: &envelope,
                len: 3,
            },
            &[7],
            0,
        ),
    );
    for first in ["envelope.items[0].box", "map(envelope.items, #.box)[0]"] {
        for (other, receiver) in [
            ("envelope", "b.items[0].box"),
            ("envelope.items[0].box", "b"),
        ] {
            for split in [false, true] {
                let mut child = Vec::new();
                if split {
                    child.push(writer("first", "a", first, true));
                }
                let keep = if split { "a" } else { first };
                child.push(
                    json!({"id":"last","name":"last","type":"expressionNode","content":{
                        "expressions":[
                            {"id":"b","key":"b","value":other},
                            {"id":"keep","key":"keep","value":keep}
                        ]
                    }}),
                );
                let loader = Arc::new(MemoryLoader::default());
                loader.add("capture", DecisionContent::Graph(chain(child)));
                loader.add(
                    "read",
                    DecisionContent::Graph(chain(vec![expression("read", "v")])),
                );
                let capture = json!({"id":"capture","name":"capture","type":"decisionNode",
                    "content":{"key":"capture"}});
                let write = json!({"id":"write","name":"write","type":"decisionNode",
                    "content":{"key":"read","inputField":format!("t = keep; t.v = 9; {receiver}")}});
                let graph = Decision::from(chain(vec![capture.clone()]))
                    .with_loader(loader.clone())
                    .compiled_engine();
                let caller = Decision::from(chain(vec![capture, write]))
                    .with_loader(loader)
                    .compiled_engine();
                for trace in [false, true, false] {
                    let options = EvaluationOptions {
                        trace,
                        ..Default::default()
                    };
                    let out = graph.evaluate_columns(&columns, options).await;
                    let changed = caller.evaluate_columns(&columns, options).await;
                    assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
                    assert!(
                        changed.errors.iter().all(Option::is_none),
                        "{:?}",
                        changed.errors
                    );
                    for (i, original) in [2, 5, 3].into_iter().enumerate() {
                        let before = out.trace_json(i);
                        let value = out.row(i);
                        let keep = value.dot("keep").unwrap();
                        let mut b = value.dot("b").unwrap();
                        if other == "envelope" {
                            let list = b.dot("items").unwrap().as_array().unwrap();
                            b = list.borrow()[0].dot("box").unwrap();
                        }
                        assert_eq!(b.to_value()["v"], original);
                        assert!(Rc::ptr_eq(
                            &keep.as_object().unwrap(),
                            &b.as_object().unwrap()
                        ));
                        keep.dot_insert("v", json!(91).into());
                        assert_eq!(b.to_value()["v"], 91);
                        assert_eq!(out.trace_json(i), before);
                        assert_eq!(changed.row(i).to_value(), json!({"x":9}));
                        assert_eq!(
                            columns.row(i).to_value()["envelope"]["items"][0]["box"]["v"],
                            original
                        );
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn layered_dictionary_parents_preserve_item_aliases_per_logical_row() {
    let n = Column::new(Values::I64(&[2, 5, 9]));
    let fields = [("n", n)];
    let child = Column::new(Values::Struct {
        fields: &fields,
        len: 3,
    });
    let items = Column::new(Values::List {
        offsets: &[0, 1, 2],
        child: (&child).into(),
    });
    let later = Column::with_validity(
        Values::List {
            offsets: &[2, 2, 3],
            child: (&child).into(),
        },
        &[2],
        0,
    );
    for (key, replacement, expected) in [
        ("tag", Column::with_validity(n.values, &[2], 0), 5),
        ("items", later, 9),
    ] {
        let members = [("tag", n), ("items", items), (key, replacement)];
        let parent = Column::with_validity(
            Values::Struct {
                fields: &members,
                len: 2,
            },
            &[3],
            0,
        );
        let source = Column::new(Values::Dict {
            keys: &[0, 1, 0],
            values: (&parent).into(),
        });
        let input = Columns::new(3).column("parent", source);
        let original = Column::new(Values::Dict {
            keys: &[0, 1, 0],
            values: (&items).into(),
        });
        let latest = Column::with_validity(
            Values::Dict {
                keys: &[0, 1, 0],
                values: (&replacement).into(),
            },
            &[2],
            0,
        );
        let path = if key == "tag" {
            "parent.tag"
        } else {
            "parent.items"
        };
        let paths = Columns::new(3)
            .column("parent.tag", n)
            .column("parent.items", original)
            .column(path, latest);
        let capture = writer("capture", "keep", "parent.items[0]", true);
        let export = json!({"id":"export","name":"export","type":"expressionNode","content":{
            "expressions":[
                {"id":"root","key":"root","value":"parent"},
                {"id":"saved","key":"saved","value":"keep"}
            ]
        }});
        let graph = Decision::from(chain(vec![capture, export])).compiled_engine();
        for (input, trace) in [
            (&input, false),
            (&paths, false),
            (&input, true),
            (&paths, true),
        ] {
            let out = graph
                .evaluate_columns(
                    input,
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
            for (row, original) in [2, expected, 2].into_iter().enumerate() {
                let before = out.trace_json(row);
                let result = out.row(row);
                let saved = result.dot("saved").unwrap();
                let list = result.dot("root.items").unwrap().as_array().unwrap();
                let item = list.borrow()[0].clone();
                assert_eq!(item.to_value()["n"], original);
                assert!(Rc::ptr_eq(
                    &saved.as_object().unwrap(),
                    &item.as_object().unwrap()
                ));
                saved.dot_insert("n", json!(91).into());
                assert_eq!(item.to_value()["n"], 91);
                assert_eq!(out.trace_json(row), before);
                assert_eq!(
                    input.row(row).to_value()["parent"]["items"][0]["n"],
                    original
                );
            }
        }
    }
}

#[tokio::test]
async fn native_item_receivers_survive_nested_member_and_closure_reads() {
    let inner = [("v", Column::new(Values::I64(&[2, 5, 12, 3])))];
    let fields = [
        ("v", Column::new(Values::I64(&[1, 1, 1, 1]))),
        (
            "box",
            Column::new(Values::Struct {
                fields: &inner,
                len: 4,
            }),
        ),
    ];
    let items = Column::new(Values::Struct {
        fields: &fields,
        len: 4,
    });
    let last = [("v", Column::new(Values::I64(&[12, 15, 22, 13])))];
    let repeated = [
        fields[1],
        (
            "box",
            Column::with_validity(
                Values::Struct {
                    fields: &last,
                    len: 4,
                },
                &[0b1010],
                0,
            ),
        ),
    ];
    let empty_name = [("", fields[0].1), fields[1]];
    let dictionary = Column::new(Values::Dict {
        keys: &[0, 1, 1, 3],
        values: Dictionary::Column(&items),
    });
    for first in ["items[0].box", "map(items, #.box)[0]"] {
        for split in [false, true] {
            let loader = Arc::new(MemoryLoader::default());
            let mut child = Vec::new();
            if split {
                child.push(writer("first", "a", first, true));
            }
            let keep = if split { "a" } else { first };
            child.push(
                json!({"id":"last","name":"last","type":"expressionNode","content":{
                    "expressions":[
                        {"id":"b","key":"b","value":"items[0].box"},
                        {"id":"keep","key":"keep","value":keep},
                        {"id":"next","key":"next","value":"items[1].box"}
                    ]
                }}),
            );
            loader.add("capture", DecisionContent::Graph(chain(child)));
            loader.add(
                "read",
                DecisionContent::Graph(chain(vec![expression("read", "v")])),
            );
            let capture = json!({"id":"capture","name":"capture","type":"decisionNode",
                "content":{"key":"capture"}});
            let write = json!({"id":"write","name":"write","type":"decisionNode",
                "content":{"key":"read","inputField":"t = keep; t.v = 9; b"}});
            let graph = Decision::from(chain(vec![capture.clone()]))
                .with_loader(loader.clone())
                .compiled_engine();
            let caller = Decision::from(chain(vec![capture, write]))
                .with_loader(loader)
                .compiled_engine();
            for (child, want, second) in [
                (items, [2, 5, 3], 12),
                (
                    Column::new(Values::Struct {
                        fields: &repeated,
                        len: 4,
                    }),
                    [2, 15, 13],
                    12,
                ),
                (
                    Column::new(Values::Struct {
                        fields: &empty_name,
                        len: 4,
                    }),
                    [2, 5, 3],
                    12,
                ),
                (dictionary, [2, 5, 3], 5),
            ] {
                let input = Columns::new(3).column(
                    "items",
                    Column::new(Values::List {
                        offsets: &[0, 1, 3, 4],
                        child: Dictionary::Column(&child),
                    }),
                );
                let rows: Vec<_> = (0..3).map(|row| input.row(row)).collect();
                for trace in [false, true] {
                    let options = EvaluationOptions {
                        trace,
                        ..Default::default()
                    };
                    let batch = graph.evaluate_batch(&rows, options).await;
                    let out = graph.evaluate_columns(&input, options).await;
                    let changed = caller.evaluate_columns(&input, options).await;
                    assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
                    assert!(
                        changed.errors.iter().all(Option::is_none),
                        "{:?}",
                        changed.errors
                    );
                    for (i, expected) in want.into_iter().enumerate() {
                        let one = graph
                            .evaluate_with_opts(rows[i].deep_clone(), options)
                            .await
                            .unwrap();
                        let before = out.trace_json(i);
                        for value in [&one.result, &batch[i].as_ref().unwrap().result, &out.row(i)]
                        {
                            let b = value.dot("b").unwrap();
                            let keep = value.dot("keep").unwrap();
                            assert_eq!(b.to_value()["v"], expected);
                            assert!(Rc::ptr_eq(
                                &b.as_object().unwrap(),
                                &keep.as_object().unwrap()
                            ));
                            keep.dot_insert("v", json!(91).into());
                            assert_eq!(b.to_value()["v"], 91);
                            if i == 1 {
                                // Equal dictionary codes denote distinct items.
                                assert_eq!(value.to_value()["next"]["v"], second);
                            }
                        }
                        assert_eq!(out.trace_json(i), before);
                        assert_eq!(changed.row(i).to_value(), json!({"x":9}));
                        assert_eq!(rows[i].to_value(), input.row(i).to_value());
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn native_lists_stay_shared_across_whole_and_item_returns() {
    let fields = [("v", Column::new(Values::I64(&[2, 4, 6])))];
    let values = Column::new(Values::Struct {
        fields: &fields,
        len: 3,
    });
    let input = Columns::new(3).column(
        "items",
        Column::new(Values::List {
            offsets: &[0, 2, 2, 3],
            child: Dictionary::Column(&values),
        }),
    );
    let rows: Vec<_> = (0..3).map(|i| input.row(i)).collect();
    for (first, b) in [
        ("items", "items"),
        ("items", "items[0]"),
        ("items[0]", "items"),
    ] {
        let loader = Arc::new(MemoryLoader::default());
        let returns = json!({"id":"return","name":"return","type":"expressionNode","content":{
            "expressions":[{"id":"b","key":"b","value":b},{"id":"k","key":"keep","value":"a"}]
        }});
        loader.add(
            "capture",
            DecisionContent::Graph(chain(vec![writer("first", "a", first, true), returns])),
        );
        let capture = json!({"id":"capture","name":"capture","type":"decisionNode",
            "content":{"key":"capture"}});
        let graph = Decision::from(chain(vec![capture]))
            .with_loader(loader)
            .compiled_engine();
        let check = |value: &Variable, row: usize| {
            let (list, alias) = if first == "items" {
                ("keep", "b")
            } else {
                ("b", "keep")
            };
            let kept = value.dot(list).unwrap().as_array().unwrap();
            let other = value.dot(alias).unwrap_or(Variable::Null);
            let head = if first == b {
                let list = other.as_array().unwrap();
                assert!(Rc::ptr_eq(&list, &kept));
                let head = list.borrow().first().cloned().unwrap_or(Variable::Null);
                head
            } else {
                other
            };
            if row == 1 {
                assert!(kept.borrow().is_empty());
                assert_eq!(head.to_value(), Value::Null);
                return;
            }
            assert_eq!(head.to_value()["v"], if row == 0 { 2 } else { 6 });
            kept.borrow()[0].dot_insert("v", json!(77).into());
            assert_eq!(head.to_value()["v"], 77);
        };
        for trace in [false, true, false] {
            let options = EvaluationOptions {
                trace,
                ..Default::default()
            };
            let batch = graph.evaluate_batch(&rows, options).await;
            let out = graph.evaluate_columns(&input, options).await;
            assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
            for (i, row) in rows.iter().enumerate() {
                let one = graph
                    .evaluate_with_opts(row.deep_clone(), options)
                    .await
                    .unwrap();
                check(&one.result, i);
                check(&batch[i].as_ref().unwrap().result, i);
                let before = out.trace_json(i);
                check(&out.row(i), i);
                assert_eq!(out.trace_json(i), before);
                assert_eq!(row.to_value(), input.row(i).to_value());
            }
        }
    }
}

#[tokio::test]
async fn selected_and_looped_expressions_share_only_the_escaping_member() {
    let fields = [("v", Column::new(Values::I64(&[1, 2, 3])))];
    let member = Column::new(Values::Struct {
        fields: &fields,
        len: 3,
    });
    let contents = [("member", member)];
    let record = Column::new(Values::Struct {
        fields: &contents,
        len: 3,
    });
    let payload = [("record", record)];
    let wrapper = Column::new(Values::Struct {
        fields: &payload,
        len: 3,
    });
    let selected = Columns::new(3).column("wrapper", wrapper);
    let mapped = Columns::new(3).column(
        "items",
        Column::new(Values::List {
            offsets: &[0, 2, 2, 3],
            child: Dictionary::Column(&wrapper),
        }),
    );
    for (looped, input) in [(true, &mapped), (false, &selected)] {
        let mut step = json!({"id":"share","name":"share","type":"expressionNode","content":{
            "inputField":"wrapper","expressions":[
                {"id":"b","key":"b","value":"record"},
                {"id":"k","key":"keep","value":"record.member"}
            ]
        }});
        if looped {
            step["content"]["executionMode"] = json!("loop");
            step["content"]["inputField"] = json!("items");
            step["content"]["outputPath"] = json!("out");
        }
        let graph = Decision::from(chain(vec![step])).compiled_engine();
        for trace in [false, true] {
            let out = graph
                .evaluate_columns(
                    input,
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            assert!(out.errors.iter().all(Option::is_none));
            let mut seen = 0;
            for row in 0..3 {
                let before = out.trace_json(row);
                let result = out.row(row);
                let items = if looped {
                    result
                        .dot("out")
                        .unwrap()
                        .as_array()
                        .unwrap()
                        .borrow()
                        .to_vec()
                } else {
                    vec![result]
                };
                for item in items {
                    seen += 1;
                    assert_eq!(item.to_value()["b"]["member"]["v"], seen);
                    item.dot("keep").unwrap().dot_insert("v", json!(91).into());
                    assert_eq!(item.to_value()["b"]["member"]["v"], 91);
                }
                assert_eq!(out.trace_json(row), before);
            }
            assert_eq!(seen, 3);
        }
    }
}

#[tokio::test]
async fn mapped_captures_keep_identity_across_registers_calls_and_publication() {
    use super::columnar::Traced;
    use crate::compiled::trace::collect::Fact;

    let fields = [("v", Column::new(Values::I64(&[1, 4, 8])))];
    let items = Column::new(Values::Struct {
        fields: &fields,
        len: 3,
    });
    let input = Columns::new(2).column(
        "items",
        Column::new(Values::List {
            offsets: &[0, 2, 3],
            child: Dictionary::Column(&items),
        }),
    );
    let rows: Vec<_> = (0..2).map(|row| input.row(row)).collect();
    for (field, selected, other) in [
        ("v", "out[0]", "out[0]"),
        ("box.v", "out[0].box", "out[0].box"),
        ("v", "out[0]", "out"),
        ("box.v", "out[0].box", "out"),
    ] {
        let list = other == "out";
        let head = |value: &Variable| {
            let value = value.dot("b").unwrap();
            if !list {
                return value;
            }
            let item = value.as_array().unwrap().borrow()[0].clone();
            if field == "box.v" {
                item.dot("box").unwrap()
            } else {
                item
            }
        };
        let check = |value: &Variable, expected: i64| {
            let keep = value.dot("keep").unwrap();
            let b = head(value);
            assert_eq!(b.to_value()["v"], expected);
            assert!(Rc::ptr_eq(
                &keep.as_object().unwrap(),
                &b.as_object().unwrap()
            ));
            keep.dot_insert("v", json!(77).into());
            assert_eq!(head(value).to_value()["v"], 77);
        };
        for (split, relay) in [(false, false), (true, false), (true, true)] {
            if relay && !list {
                continue;
            }
            let mut child = vec![
                json!({"id":"make","name":"make","type":"expressionNode","content":{
                    "executionMode":"loop","inputField":"items","outputPath":"out",
                    "expressions":[{"id":"inc","key":field,"value":"v + 1"}]
                }}),
            ];
            if split {
                child.push(writer("early", "a", selected, true));
            }
            // A pure pass-through call can promote a previously read
            // list even though no step in this child writes a receiver.
            if relay {
                child.push(json!({"id":"relay","name":"relay","type":"decisionNode",
                    "content":{"key":"relay","passThrough":true}}));
            }
            let keep = if split { "a" } else { selected };
            let other = if relay { "b" } else { other };
            child.push(
                json!({"id":"late","name":"late","type":"expressionNode","content":{
                    "expressions":[
                        {"id":"other","key":"b","value":other},
                        {"id":"keep","key":"keep","value":keep}
                    ]
                }}),
            );
            let loader = Arc::new(MemoryLoader::default());
            loader.add("capture", DecisionContent::Graph(chain(child)));
            loader.add(
                "relay",
                DecisionContent::Graph(chain(vec![writer("return", "b", "out", false)])),
            );
            loader.add(
                "read",
                DecisionContent::Graph(chain(vec![expression("read", "v")])),
            );
            let capture = json!({"id":"capture","name":"capture","type":"decisionNode",
                "content":{"key":"capture"}});
            let exported = Decision::from(chain(vec![capture.clone()]))
                .with_loader(loader.clone())
                .compiled_engine();
            let mapped = Decision::from(chain(vec![map("capture", "groups")]))
                .with_loader(loader.clone())
                .compiled_engine();
            let receiver = match (list, field) {
                (false, _) => "b",
                (true, "box.v") => "b[0].box",
                _ => "b[0]",
            };
            let write = json!({"id":"write","name":"write","type":"decisionNode",
                "content":{"key":"read","inputField":format!("t = keep; t.v = 9; {receiver}")}});
            let caller = Decision::from(chain(vec![capture, write]))
                .with_loader(loader)
                .compiled_engine();
            for trace in [false, true] {
                let options = EvaluationOptions {
                    trace,
                    ..Default::default()
                };
                if list && split {
                    let groups = [Variable::from_array(rows.clone())];
                    let nested =
                        Columns::new(1).column("groups", Column::new(Values::Any(&groups)));
                    let response = mapped.evaluate_columns(&nested, options).await;
                    assert!(response.errors[0].is_none(), "{:?}", response.errors);
                    let before = response.trace_json(0);
                    let group = response.row(0).dot("out").unwrap().as_array().unwrap();
                    check(&group.borrow()[0], 2);
                    check(&group.borrow()[1], 9);
                    assert_eq!(response.trace_json(0), before);
                }
                let out = exported.evaluate_columns(&input, options).await;
                let batch = exported.evaluate_batch(&rows, options).await;
                let after = caller.evaluate_columns(&input, options).await;
                let changed = caller.evaluate_batch(&rows, options).await;
                assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
                assert!(
                    after.errors.iter().all(Option::is_none),
                    "{:?}",
                    after.errors
                );
                for (row, original) in [2i64, 9].into_iter().enumerate() {
                    let single = exported
                        .evaluate_with_opts(rows[row].deep_clone(), options)
                        .await
                        .unwrap();
                    let updated = caller
                        .evaluate_with_opts(rows[row].deep_clone(), options)
                        .await
                        .unwrap();
                    let before = out.trace_json(row);
                    check(&single.result, original);
                    check(&batch[row].as_ref().unwrap().result, original);
                    check(&out.row(row), original);
                    assert_eq!(out.trace_json(row), before);
                    for result in [
                        &updated.result,
                        &changed[row].as_ref().unwrap().result,
                        &after.row(row),
                    ] {
                        assert_eq!(result.to_value(), json!({"x":9}));
                    }
                    if trace {
                        for result in [&out, &after] {
                            let Some(Traced::Columns(traces)) = &result.traces else {
                                panic!("trace")
                            };
                            let parent = traces.recorded(row);
                            let call = &parent.records[1];
                            let Fact::Sub { level, .. } = &call.fact else {
                                panic!("child")
                            };
                            assert_eq!(call.output.to_value()["keep"]["v"], original);
                            let index = 2 + usize::from(split) + usize::from(relay);
                            assert_eq!(
                                level.records[index].output.to_value()["keep"]["v"],
                                original
                            );
                        }
                    }
                }
                assert_eq!(rows[0].to_value()["items"][0]["v"], 1);
            }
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
async fn graph_snapshots_belong_to_each_write_and_never_to_the_input_selector() {
    let fields = [("v", Column::new(Values::I64(&[2, 5])))];
    let columns = Columns::new(2)
        .column(
            "record",
            Column::new(Values::Struct {
                fields: &fields,
                len: 2,
            }),
        )
        .column("which", Column::new(Values::Strs(&["record", "record"])));
    let rows = [columns.row(0), columns.row(1)];
    for (source, detached) in [
        ("record", false),
        ("$root.record", true),
        ("$root[which]", true),
        ("$nodes.input.record", true),
        ("record ?? '$'", true),
    ] {
        for mutate in [false, true] {
            let mut nodes = vec![writer("copy", "alias", source, true)];
            if mutate {
                nodes.push(writer(
                    "edit",
                    "read",
                    "tmp = alias; tmp.v = 9; record.v",
                    true,
                ));
            }
            let graph = Decision::from(chain(nodes)).compiled_engine();
            for trace in [false, true] {
                let opts = EvaluationOptions {
                    trace,
                    ..Default::default()
                };
                let out = graph.evaluate_columns(&columns, opts).await;
                let batch = graph.evaluate_batch(&rows, opts).await;
                for (i, row) in rows.iter().enumerate() {
                    let check = |value: Variable| {
                        let original = [2, 5][i];
                        let expected = if detached { original } else { 9 };
                        if mutate {
                            assert_eq!(value.to_value()["read"], expected, "{source}");
                            assert_eq!(value.to_value()["alias"]["v"], 9);
                        } else {
                            value.dot("alias").unwrap().dot_insert("v", json!(9).into());
                        }
                        assert_eq!(value.to_value()["record"]["v"], expected, "{source}");
                    };
                    let before = out.trace_json(i);
                    check(
                        graph
                            .interpreted()
                            .evaluate_with_opts(row.deep_clone(), opts)
                            .await
                            .unwrap()
                            .result,
                    );
                    check(
                        graph
                            .evaluate_with_opts(row.deep_clone(), opts)
                            .await
                            .unwrap()
                            .result,
                    );
                    check(batch[i].as_ref().unwrap().result.clone());
                    check(out.row(i));
                    assert_eq!(out.trace_json(i), before);
                    assert_eq!(row.to_value(), columns.row(i).to_value());
                }
            }
        }
    }

    // The same source used as a selector is a read, not a graph write.
    let mut select = writer("select", "alias", "record", true);
    select["content"]["inputField"] = json!("$root");
    let graph = Decision::from(chain(vec![select])).compiled_engine();
    let out = graph.evaluate_columns(&columns, Default::default()).await;
    let value = out.row(0);
    value.dot("alias").unwrap().dot_insert("v", json!(9).into());
    assert_eq!(value.to_value()["record"]["v"], 9);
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
async fn replacing_forks_bind_only_the_used_fields_across_layouts() {
    use super::columnar::Traced;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    let loader = Arc::new(MemoryLoader::default());
    fn score(id: &str) -> Value {
        writer(id, "answer", "x * 2 + y", false)
    }
    let pads: Vec<_> = (0..16).map(|i| format!("pad{i}")).collect();
    loader.add("score", DecisionContent::Graph(chain(vec![score("calc")])));
    let extras = [Variable::Null, Variable::from(json!(5))];
    for calls in [0, 1, 2] {
        for selector in [false, true] {
            let arm = |id: &str, child: bool| {
                let mut node = if child {
                    json!({"type":"decisionNode","id":id,"name":id,"content":{"key":"score"}})
                } else {
                    score(id)
                };
                node["content"]["outputPath"] = json!(id);
                if selector {
                    node["content"]["inputField"] = json!("source");
                }
                node
            };
            let graph = Decision::from(connected(
                vec![
                    json!({"type":"inputNode","id":"in","name":"in"}),
                    arm("a", calls > 0),
                    arm("b", calls > 1),
                    writer("sum", "total", "a.answer + b.answer", false),
                    json!({"type":"outputNode","id":"out","name":"out"}),
                ],
                vec![
                    ("in", None, "a"),
                    ("in", None, "b"),
                    ("a", None, "sum"),
                    ("b", None, "sum"),
                    ("sum", None, "out"),
                ],
            ))
            .with_loader(loader.clone())
            .compiled_engine();
            for trace in [false, true] {
                for reverse in [false, true, false] {
                    let x = Column::new(Values::I64(&[1, 3]));
                    let y = Column::new(Values::I64(&[2, 5]));
                    let mut input =
                        Columns::new(2).column("extra", Column::new(Values::Any(&extras)));
                    let (a, b) = if selector {
                        ("source.x", "source.y")
                    } else {
                        ("x", "y")
                    };
                    input = if reverse {
                        input.column(b, y)
                    } else {
                        input.column(a, x)
                    };
                    for pad in &pads {
                        input = input.column(pad, x);
                    }
                    input = if reverse {
                        input.column(a, x)
                    } else {
                        input.column(b, y)
                    };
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
                    assert!(out.errors.iter().all(Option::is_none), "{log:?}");
                    assert!(
                        log.iter()
                            .any(|e| matches!(e, Domain("fork field candidates", 1 | 2))),
                        "{calls} {selector} {log:?}"
                    );
                    assert!(
                        !log.iter().any(|e| matches!(
                            e,
                            Domain("nullable fork root" | "record row materialized", _)
                        )),
                        "{log:?}"
                    );
                    for (i, total) in [8, 22].into_iter().enumerate() {
                        assert_eq!(out.row(i).to_value(), json!({"total":total}));
                        if trace {
                            let Some(Traced::Columns(batch)) = &out.traces else {
                                panic!("column trace")
                            };
                            let records = batch.recorded(i);
                            let original = input.row(i).to_value();
                            assert_eq!(records.records[0].output.to_value(), original);
                            for branch in &records.records[1..=2] {
                                assert_eq!(branch.input.to_value(), original);
                            }
                        }
                    }
                }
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
                    FieldIssue {
                        reads,
                        writes,
                        rows,
                    } => issued.push((*reads, *writes, *rows)),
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
async fn sibling_calls_share_only_forwarded_handles_after_publication() {
    use super::columnar::Traced;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::*};
    use crate::compiled::trace::collect::Fact;

    let shared = Variable::from(json!({"v":2}));
    let cells = [shared.clone(), shared.clone(), shared.clone()];
    let fields = [("v", Column::new(Values::I64(&[2, 2, 2])))];
    let native = Column::new(Values::Struct {
        fields: &fields,
        len: 3,
    });
    let opaque = Column::new(Values::Any(&cells));
    let call = |id: &str| {
        json!({"id":id,"name":id,"type":"decisionNode",
        "content":{"key":"leaf","outputPath":id}})
    };
    let forks = connected(
        vec![
            json!({"id":"in","name":"in","type":"inputNode"}),
            call("left"),
            call("right"),
            json!({"id":"join","name":"join","type":"expressionNode","content":{
                "expressions":[
                    {"id":"b","key":"b","value":"left.value"},
                    {"id":"keep","key":"keep","value":"right.value"}
                ]
            }}),
            json!({"id":"out","name":"out","type":"outputNode"}),
        ],
        vec![
            ("in", None, "left"),
            ("in", None, "right"),
            ("left", None, "join"),
            ("right", None, "join"),
            ("join", None, "out"),
        ],
    );
    for source in [
        "record.v + 1",
        "record",
        "{v: record.v}",
        "flag > 0 ? record : {v: record.v}",
        "[{v: record.v, link: record}]",
    ] {
        let loader = Arc::new(MemoryLoader::default());
        loader.add(
            "leaf",
            DecisionContent::Graph(chain(vec![writer("make", "value", source, false)])),
        );
        let graph = Decision::from(forks.clone())
            .with_loader(loader)
            .compiled_engine();
        let scalar = source == "record.v + 1";
        let nested = source.starts_with('[');
        let conditional = source.contains('?');
        let expected = if scalar {
            json!(3)
        } else if nested {
            json!([{"v":2,"link":{"v":2}}])
        } else {
            json!({"v":2})
        };
        for trace in [false, true] {
            let options = EvaluationOptions {
                trace,
                ..Default::default()
            };
            // Reuse the prepared program across a type change and across
            // identical layouts where just one row allocates a fresh value.
            for (record, flags) in [
                (opaque, [1, 1, 1]),
                (opaque, [1, 0, 1]),
                (native, [1, 0, 1]),
                (opaque, [0, 1, 0]),
                (native, [0, 0, 0]),
                (opaque, [1, 1, 1]),
            ] {
                let input = Columns::new(3)
                    .column("record", record)
                    .column("flag", Column::new(Values::I64(&flags)));
                let rows: Vec<_> = (0..3).map(|i| input.row(i)).collect();
                let forwarded = |row: usize| source == "record" || conditional && flags[row] > 0;
                let reused = (0..3).filter(|&row| scalar || forwarded(row)).count();
                inspect::record_columns();
                let out = graph.evaluate_columns(&input, options).await;
                let log = inspect::columns();
                assert!(
                    out.errors.iter().all(Option::is_none),
                    "{source} {:?}",
                    out.errors
                );
                let calls: Vec<_> = log
                    .iter()
                    .filter_map(|event| match event {
                        CallInput { rows, .. } => Some(*rows),
                        _ => None,
                    })
                    .collect();
                let work = if reused == 3 {
                    vec![3]
                } else {
                    vec![3, 3 - reused]
                };
                assert_eq!(calls, work, "{source} {log:?}");
                assert_eq!(log.contains(&Reuse(reused)), reused > 0, "{source} {log:?}");
                assert_eq!(
                    log.contains(&Domain("fresh child result", 3 - reused)),
                    reused != 3,
                    "{source} {log:?}"
                );
                let batch = graph.evaluate_batch(&rows, options).await;
                for row in 0..3 {
                    let single = graph
                        .evaluate_with_opts(rows[row].deep_clone(), options)
                        .await
                        .unwrap();
                    for result in [
                        &single.result,
                        &batch[row].as_ref().unwrap().result,
                        &out.row(row),
                    ] {
                        let mut left = result.dot("b").unwrap();
                        let mut right = result.dot("keep").unwrap();
                        assert_eq!(left.to_value(), expected, "{source}");
                        assert_eq!(right.to_value(), expected, "{source}");
                        if scalar {
                            continue;
                        }
                        if nested {
                            let a = left.as_array().unwrap();
                            let b = right.as_array().unwrap();
                            assert!(!Rc::ptr_eq(&a, &b));
                            left = a.borrow()[0].clone();
                            right = b.borrow()[0].clone();
                            right.dot("link").unwrap().dot_insert("v", json!(88).into());
                            assert_eq!(left.to_value()["link"]["v"], 88);
                        }
                        right.dot_insert("v", json!(99).into());
                        assert_eq!(
                            left.to_value()["v"],
                            if forwarded(row) { 99 } else { 2 },
                            "{source}"
                        );
                    }
                    // Read the trace for the first time after the mutation.
                    if trace {
                        let Some(Traced::Columns(batch)) = &out.traces else {
                            panic!("column trace")
                        };
                        let level = batch.recorded(row);
                        let calls: Vec<_> = level
                            .records
                            .iter()
                            .filter_map(|r| match &r.fact {
                                Fact::Sub { level, reused } => {
                                    assert_eq!(
                                        level.records[1].output.to_value()["value"],
                                        expected
                                    );
                                    Some(*reused)
                                }
                                _ => None,
                            })
                            .collect();
                        assert_eq!(calls, [false, scalar || forwarded(row)]);
                    }
                    assert_eq!(rows[row].to_value()["record"]["v"], 2);
                    assert_eq!(shared.to_value()["v"], 2);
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
async fn packed_branch_consumers_keep_only_the_items_returned_by_index() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};

    let loader = Arc::new(MemoryLoader::default());
    let mut yes = writer("yes", "v", "n + 1", false);
    yes["content"]["expressions"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"tag","key":"kind","value":"'even'"}));
    let mut no = writer("no", "kind", "'odd'", false);
    no["content"]["expressions"]
        .as_array_mut()
        .unwrap()
        .extend([
            json!({"id":"value","key":"v","value":"n - 1"}),
            json!({"id":"extra","key":"odd","value":"true"}),
        ]);
    loader.add(
        "choose",
        DecisionContent::Graph(connected(
            vec![
                json!({"type":"inputNode","id":"in","name":"in"}),
                json!({"type":"switchNode","id":"s","name":"s","content":{"hitPolicy":"first",
            "statements":[{"id":"a","condition":"n % 2 == 0"},{"id":"b","condition":""}]}}),
                yes,
                no,
                json!({"type":"outputNode","id":"o","name":"o"}),
            ],
            vec![
                ("in", None, "s"),
                ("s", Some("a"), "yes"),
                ("s", Some("b"), "no"),
                ("yes", None, "o"),
                ("no", None, "o"),
            ],
        )),
    );
    let fields = [("n", Column::new(Values::I64(&[3, 6, 4, 5, 2])))];
    let item = Column::new(Values::Struct {
        fields: &fields,
        len: 5,
    });
    let native = Columns::new(3).column(
        "items",
        Column::new(Values::List {
            offsets: &[0, 3, 3, 5],
            child: Dictionary::Column(&item),
        }),
    );
    let rows: Vec<_> = (0..3).map(|row| native.row(row)).collect();
    let lists: Vec<_> = rows.iter().map(|r| r.dot("items").unwrap()).collect();
    let flat = Columns::new(3).column("items", Column::new(Values::Any(&lists)));

    for reverse in [false, true] {
        for point in [false, true] {
            let mut ops = vec![
                json!({"id":"count","key":"count","value":"len(filter(out, #.kind == 'even'))"}),
                json!({"id":"total","key":"total","value":"sum(map(out, #.v))"}),
            ];
            if reverse {
                ops.reverse();
            }
            if point {
                ops.push(json!({"id":"head","key":"head","value":"out[0]"}));
            }
            let mut read = writer("read", "count", "0", false);
            read["content"]["expressions"] = Value::Array(ops);
            let graph = Decision::from(chain(vec![map("choose", "items"), read]))
                .with_loader(loader.clone())
                .compiled_engine();
            let reference = graph
                .interpreted()
                .evaluate_batch(&rows, Default::default())
                .await;
            for trace in [false, true] {
                for input in [&native, &flat] {
                    inspect::record_columns();
                    let output = graph
                        .evaluate_columns(
                            input,
                            EvaluationOptions {
                                trace,
                                ..Default::default()
                            },
                        )
                        .await;
                    let log = inspect::columns();
                    let work = |name: &str| {
                        log.iter()
                            .map(|event| match event {
                                Domain(key, n) if *key == name => *n,
                                _ => 0,
                            })
                            .sum::<usize>()
                    };
                    assert!(output.errors.iter().all(Option::is_none), "{log:?}");
                    assert_eq!(work("packed list fallback"), 0, "{log:?}");
                    assert_eq!(work("list dense records"), 0, "{log:?}");
                    assert_eq!(work("packed list rows"), 0, "{log:?}");
                    let returned = if point { 2 } else { 0 };
                    assert_eq!(work("packed indexed item"), returned, "{log:?}");
                    assert_eq!(work("record item objects"), returned, "{log:?}");
                    for (row, want) in reference.iter().enumerate() {
                        assert_eq!(
                            output.row(row).to_value(),
                            want.as_ref().unwrap().result.to_value()
                        );
                    }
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
    // The failed row renders the base and its one committed patch. The
    // survivor inherits the last register version and reuses its scalar request.
    for (row, expected) in [(0, 2), (64, 0)] {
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
        assert_eq!(
            rendered.contains(&Domain("trace scalar request rows reused", 1)),
            row == 64,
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
async fn mixed_nested_collect_weaves_the_replaced_and_appended_destination_ranks() {
    mixed_nested_collect(false).await;
}

#[tokio::test]
async fn mixed_nested_collect_projects_only_the_indexed_inner_lists() {
    mixed_nested_collect(true).await;
}

async fn mixed_nested_collect(indexed: bool) {
    use super::columnar::Traced;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};

    // One irregular list splits the inner map. In the ordinary partition
    // dst either keeps its slot before tail or is first written after it.
    let items: [Variable; 5] = [
        json!([{"v":1},{"v":2}]).into(),
        json!([null, 1, {"v":3}]).into(),
        json!([]).into(),
        json!([{"v":4}]).into(),
        Variable::Null,
    ];
    let dst: Vec<_> = (0..items.len())
        .map(|_| Variable::from(json!({"old":true})))
        .collect();
    let fields = [
        ("items", Column::new(Values::Any(&items))),
        (
            "dst",
            Column::with_validity(Values::Any(&dst), &[0b01111], 0),
        ),
        ("tail", Column::new(Values::I64(&[1, 2, 3, 4, 5]))),
    ];
    let parents = Column::new(Values::Struct {
        fields: &fields,
        len: items.len(),
    });
    let input = Columns::new(3).column(
        "group",
        Column::new(Values::List {
            offsets: &[0, 2, 5, 5],
            child: Dictionary::Column(&parents),
        }),
    );
    let ordinary = input.row(1).to_value();
    assert_eq!(ordinary["group"][0]["dst"], json!({"old":true}));
    assert!(ordinary["group"][2].get("dst").is_none());
    for path in ["dst", "dst.hits"] {
        let table = json!({"type":"decisionTableNode","id":"score","name":"score","content":{
            "inputField":"items ?? []","executionMode":"loop","outputPath":path,
            "passThrough":true,"hitPolicy":"collect",
            "inputs":[{"id":"i","field":"v"}],
            "outputs":[{"id":"o","field":"score"}],
            "rules":[{"_id":"match","i":"","o":"1"}]
        }});
        let after = if indexed {
            json!({"type":"expressionNode","id":"after","name":"after","content":{
                "expressions":[
                    {"id":"all","key":"all","value":path},
                    {"id":"first","key":"first","value":format!("{path}[0]")},
                    {"id":"count","key":"count","value":format!("len({path})")}
                ]
            }})
        } else {
            writer("count", "n", &format!("len({path}) + tail"), false)
        };
        let loader = Arc::new(MemoryLoader::default());
        loader.add("body", DecisionContent::Graph(chain(vec![table, after])));
        let mut call = map("body", "group");
        call["content"]["passThrough"] = json!(true);
        let graph = Decision::from(chain(vec![call, writer("read", "all", "out", false)]))
            .with_loader(loader)
            .compiled_engine();
        let rows: Vec<_> = (0..input.rows).map(|row| input.row(row)).collect();
        let reference = graph
            .interpreted()
            .evaluate_batch(&rows, Default::default())
            .await;
        for trace in [false, true] {
            let options = EvaluationOptions {
                trace,
                ..Default::default()
            };
            inspect::record_columns();
            let output = graph.evaluate_columns(&input, options).await;
            let work = inspect::columns();
            let units = |op: &str| {
                work.iter()
                    .map(|event| match event {
                        Domain(name, n) if *name == op => *n,
                        _ => 0,
                    })
                    .sum::<usize>()
            };
            assert!(
                output.errors.iter().all(Option::is_none),
                "{:?}",
                output.errors
            );
            // Only the count expression reads tail. In the indexed case
            // projection can align both pieces on the sole destination.
            if indexed {
                assert_eq!(units("join output mapping"), items.len(), "{path} {work:?}");
            } else {
                assert_eq!(units("wave rows ranked"), items.len(), "{path} {work:?}");
            }
            // There are six inner arrays, but only three parents have
            // a first array. Each reached array contains one rule hit.
            let reached = if indexed { 3 } else { 0 };
            let parents = if indexed { items.len() } else { 0 };
            assert_eq!(units("indexed joined parents"), parents, "{path} {work:?}");
            assert_eq!(units("indexed list receivers"), reached, "{path} {work:?}");
            assert_eq!(units("record item objects"), reached, "{path} {work:?}");
            for op in [
                "wave rows materialized",
                "list items materialized",
                "receiver cells owned",
            ] {
                assert_eq!(units(op), 0, "{path} {op} {work:?}");
            }
            let many = graph.evaluate_batch(&rows, options).await;
            for (row, expected) in reference.iter().enumerate() {
                let want = expected.as_ref().unwrap().result.to_value();
                assert_eq!(output.row(row).to_value(), want);
                assert_eq!(many[row].as_ref().unwrap().result.to_value(), want);
                let single = graph
                    .evaluate_with_opts(rows[row].deep_clone(), options)
                    .await
                    .unwrap();
                assert_eq!(single.result.to_value(), want);
                if trace {
                    let Some(Traced::Columns(batch)) = &output.traces else {
                        panic!("column trace")
                    };
                    let level = batch.recorded(row);
                    assert_eq!(level.records[1].output.to_value()["out"], want["all"]);
                    assert_eq!(level.records[2].input.to_value()["out"], want["all"]);
                }
            }
            if indexed {
                let before = output.trace_json(0);
                let groups = output.row(0).dot("all").unwrap().as_array().unwrap();
                // Row zero includes one parent from each physical piece.
                for group in groups.borrow().iter() {
                    let all = group.dot("all").unwrap().as_array().unwrap();
                    let head = group.dot("first").unwrap().as_array().unwrap();
                    assert!(Rc::ptr_eq(&head, &all.borrow()[0].as_array().unwrap()));
                    head.borrow_mut().clear();
                    assert_eq!(all.borrow()[0].to_value(), json!([]));
                }
                assert_eq!(output.trace_json(0), before);
            }
        }
    }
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
async fn fresh_wide_loop_results_escape_without_copying_containers() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    let mapper = json!({"id":"mapper","name":"mapper","type":"expressionNode","content":{
        "inputField":"items","outputPath":"dst","executionMode":"loop",
        "expressions":[
            {"id":"n","key":"n","value":"x + 1"},
            {"id":"v","key":"v","value":"[x, x + 1]"}
        ]
    }});
    let read = json!({"id":"read","name":"read","type":"expressionNode","content":{
        "expressions":[{"id":"all","key":"all","value":"dst"}]
    }});
    let graph = Decision::from(chain(vec![mapper, read])).compiled_engine();
    let x: Vec<i64> = (1..=128).collect();
    let cold: Vec<_> = (0..64).map(|k| format!("cold{k}")).collect();
    let columns: Vec<Vec<i64>> = (0..64).map(|k| (k..k + 128).collect()).collect();
    let mut fields = vec![("x", Column::new(Values::I64(&x)))];
    fields.extend(
        cold.iter()
            .zip(&columns)
            .map(|(key, values)| (key.as_str(), Column::new(Values::I64(values)))),
    );
    let items = Column::new(Values::Struct {
        fields: &fields,
        len: 128,
    });
    let offsets: Vec<i32> = (0..=32).map(|row| row * 4).collect();
    let lists = Column::new(Values::List {
        offsets: &offsets,
        child: (&items).into(),
    });
    let flat: Vec<_> = (0..32).map(|row| lists.variable(row)).collect();
    let rows: Vec<_> = flat
        .iter()
        .map(|items| {
            let input = Variable::empty_object();
            input.dot_insert("items", items.clone());
            input
        })
        .collect();
    let expected = |row: usize| {
        let all: Vec<_> = (row * 4 + 1..=row * 4 + 4)
            .map(|v| json!({"n":v + 1, "v":[v, v + 1]}))
            .collect();
        json!({"all":all})
    };
    let check = || {
        let log = inspect::columns();
        assert!(
            !log.iter().any(|e| matches!(
                e,
                Domain(
                    "output containers copied" | "output container slots copied",
                    _
                )
            )),
            "{log:?}"
        );
        log
    };
    for trace in [false, true] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        inspect::record_columns();
        let single = graph
            .evaluate_with_opts(rows[0].clone(), options)
            .await
            .unwrap();
        check();
        assert_eq!(single.result.to_value(), expected(0));
        inspect::record_columns();
        let batch = graph.evaluate_batch(&rows, options).await;
        check();
        for (row, value) in batch.into_iter().enumerate() {
            assert_eq!(value.unwrap().result.to_value(), expected(row));
        }
        for input in [Column::new(Values::Any(&flat)), lists] {
            let columns = Columns::new(32).column("items", input);
            inspect::record_columns();
            let out = graph.evaluate_columns(&columns, options).await;
            let log = check();
            assert!(out.errors.iter().all(Option::is_none));
            // A packed result can retain its descriptor all the way to
            // output. Otherwise each row has one list, four items and
            // four nested arrays that must all transfer without a copy.
            if out.columns[0].1.records().is_none() {
                assert!(
                    log.contains(&Domain("output containers transferred", 288)),
                    "{log:?}"
                );
            }
            for row in 0..32 {
                assert_eq!(out.row(row).to_value(), expected(row));
            }
            let before = out.trace_json(0);
            assert_eq!(before.is_some(), trace);
            let list = out.row(0).dot("all").unwrap().as_array().unwrap();
            list.borrow()[0].dot_insert("n", json!(99).into());
            assert_eq!(out.trace_json(0), before);
            assert_eq!(out.row(1).to_value(), expected(1));
            assert_eq!(flat[0].to_value()[0]["x"], 1);
        }
    }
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
async fn repeated_literal_item_sources_share_one_receiver_before_selection() {
    let selector = "map(items ?? [], {a: #.box, b: #.box})";
    let inner = [("v", Column::new(Values::I64(&[7, 8])))];
    let native = Column::new(Values::Struct {
        fields: &inner,
        len: 2,
    });
    let other = Column::new(Values::I64(&[4, 5]));
    let objects = [json!({"v":7}).into(), json!({"v":8}).into()];
    let dynamic = Column::new(Values::Any(&objects));
    for patch in [true, false] {
        let body = if patch {
            writer("one", "q", "1", false)
        } else {
            json!({"id":"both","name":"both","type":"expressionNode","content":{
                "expressions":[{"id":"a","key":"a","value":"a"},{"id":"b","key":"b","value":"b"}]
            }})
        };
        let loader = Arc::new(MemoryLoader::default());
        loader.add("leaf", DecisionContent::Graph(chain(vec![body.clone()])));
        for mut node in [body, map("leaf", selector)] {
            node["content"]["inputField"] = json!(selector);
            node["content"]["executionMode"] = json!("loop");
            node["content"]["outputPath"] = json!("items");
            node["content"]["passThrough"] = json!(patch);
            let graph = Decision::from(chain(vec![node]))
                .with_loader(loader.clone())
                .compiled_engine();
            for fields in [
                [("box", native), ("unused", other)],
                [("unused", other), ("box", dynamic)],
                [("unused", other), ("box", native)],
                [("box", native), ("unused", other)],
            ] {
                let child = Column::new(Values::Struct {
                    fields: &fields,
                    len: 2,
                });
                let input = Columns::new(2).column(
                    "items",
                    Column::new(Values::List {
                        offsets: &[0, 1, 2],
                        child: Dictionary::Column(&child),
                    }),
                );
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
                    let before = out.trace_json(0);
                    let result = out.row(0);
                    let item = result.dot("items").unwrap().as_array().unwrap().borrow()[0].clone();
                    assert_eq!(item.to_value()["b"]["v"], 7);
                    item.dot("a").unwrap().dot_insert("v", json!(9).into());
                    assert_eq!(item.to_value()["b"]["v"], 9);
                    assert_eq!(input.row(0).to_value()["items"][0]["box"]["v"], 7);
                    assert_eq!(out.row(1).to_value()["items"][0]["b"]["v"], 8);
                    assert_eq!(out.trace_json(0), before);
                }
            }
        }
    }
}

#[tokio::test]
async fn mapped_patches_bind_only_the_item_fields_used_by_the_body() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    let child = writer("score", "v", "v + 1", false);
    let loader = Arc::new(MemoryLoader::default());
    loader.add("score", DecisionContent::Graph(chain(vec![child.clone()])));
    let cells = (2..34).collect::<Vec<i64>>();
    let offsets = (0..=32).collect::<Vec<i32>>();
    let values = Column::new(Values::I64(&cells));
    let inner = [("v", values)];
    let object = Column::new(Values::Struct {
        fields: &inner,
        len: cells.len(),
    });
    let names: Vec<_> = (0..32).map(|i| format!("cold{i}")).collect();
    for (mut node, selector) in [
        (child.clone(), "items"),
        (child, "items ?? []"),
        (map("score", "items ?? []"), "items ?? []"),
    ] {
        node["content"]["executionMode"] = json!("loop");
        node["content"]["inputField"] = json!(selector);
        node["content"]["outputPath"] = json!("items");
        node["content"]["passThrough"] = json!(true);
        let graph = Decision::from(chain(vec![node]))
            .with_loader(loader.clone())
            .compiled_engine();
        for width in [0, 1, 32, 0] {
            let mut fields: Vec<_> = names
                .iter()
                .take(width)
                .map(|s| (s.as_str(), object))
                .collect();
            fields.push(("v", values));
            let child = Column::new(Values::Struct {
                fields: &fields,
                len: cells.len(),
            });
            let input = Columns::new(cells.len()).column(
                "items",
                Column::new(Values::List {
                    offsets: &offsets,
                    child: Dictionary::Column(&child),
                }),
            );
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
                let events = inspect::columns();
                assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
                assert!(
                    events.contains(&Domain("fork field candidates", 1)),
                    "{events:?}"
                );
                assert!(
                    events.contains(&Domain("packed list return", 32)),
                    "{selector} width={width} trace={trace} {events:?}"
                );
                assert!(
                    !events.iter().any(|e| matches!(
                        e,
                        Domain(
                            "receiver cells owned"
                                | "native list materialized"
                                | "native object materialized",
                            _
                        )
                    )),
                    "{selector} width={width} trace={trace} {events:?}"
                );
                for i in 0..cells.len() {
                    let mut expected = input.row(i).to_value();
                    expected["items"][0]["v"] = json!(i + 3);
                    assert_eq!(out.row(i).to_value(), expected);
                    assert_eq!(out.trace_json(i).is_some(), trace);
                }
            }
        }
    }
}

#[tokio::test]
async fn mapped_patches_keep_equal_item_receivers_and_unchanged_descendants() {
    let boxes = [("v", Column::new(Values::I64(&[7, 8, 8])))];
    let fields = [
        ("v", Column::new(Values::I64(&[2, 5, 5]))),
        (
            "box",
            Column::new(Values::Struct {
                fields: &boxes,
                len: 3,
            }),
        ),
    ];
    let child = Column::new(Values::Struct {
        fields: &fields,
        len: 3,
    });
    let native = Column::new(Values::List {
        offsets: &[0, 2, 3],
        child: Dictionary::Column(&child),
    });
    let dynamic: [Variable; 2] = [
        json!([{"v":2,"box":{"v":7}},{"v":5,"box":{"v":8}}]).into(),
        json!([{"v":5,"box":{"v":8}}]).into(),
    ];
    for packed in [false, true] {
        for (dest, alias) in [
            ("items", Some("items[0]")),
            ("items", Some("items[0].box")),
            ("copy", Some("items[0]")),
            ("copy", None),
        ] {
            let mut nodes = Vec::new();
            if packed {
                nodes.push(json!({"type":"expressionNode","id":"first","name":"first","content":{
                    "executionMode":"loop","inputField":"seed","outputPath":"items",
                    "expressions":[{"id":"v","key":"v","value":"v"},{"id":"box","key":"box","value":"box"}]
                }}));
            }
            if let Some(expr) = alias {
                nodes.push(writer("take", "old", expr, true));
            }
            // The first item is unchanged even though its neighbor causes
            // the entire array to be replaced. The second row changes both
            // the array and the first item, retaining only the nested box.
            let mut patch = writer("patch", "v", "v == 2 ? v : v + 1", true);
            patch["content"]["executionMode"] = json!("loop");
            patch["content"]["inputField"] = json!("items");
            patch["content"]["outputPath"] = json!(dest);
            nodes.push(patch);
            let graph = Decision::from(chain(nodes)).compiled_engine();
            let key = if packed { "seed" } else { "items" };
            for list in [native, Column::new(Values::Any(&dynamic))] {
                let input = Columns::new(2).column(key, list);
                let rows = [input.row(0), input.row(1)];
                for trace in [false, true] {
                    let options = EvaluationOptions {
                        trace,
                        ..Default::default()
                    };
                    let batch = graph.evaluate_batch(&rows, options).await;
                    let out = graph.evaluate_columns(&input, options).await;
                    assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
                    for row in 0..2 {
                        let single = graph
                            .evaluate_with_opts(rows[row].deep_clone(), options)
                            .await
                            .unwrap();
                        let before = out.trace_json(row);
                        for result in [
                            &single.result,
                            &batch[row].as_ref().unwrap().result,
                            &out.row(row),
                        ] {
                            let old = result.dot("old").unwrap_or_else(|| {
                                result.dot("items").unwrap().as_array().unwrap().borrow()[0].clone()
                            });
                            let first =
                                result.dot(dest).unwrap().as_array().unwrap().borrow()[0].clone();
                            let nested = if alias == Some("items[0].box") {
                                old
                            } else {
                                old.dot_insert("v", json!(90).into());
                                assert_eq!(first.to_value()["v"], if row == 0 { 90 } else { 6 });
                                old.dot("box").unwrap()
                            };
                            nested.dot_insert("v", json!(91).into());
                            assert_eq!(first.to_value()["box"]["v"], 91);
                            if row == 0 {
                                assert_eq!(
                                    result.to_value()[dest][1],
                                    json!({"v":6,"box":{"v":8}})
                                );
                            }
                        }
                        assert_eq!(out.trace_json(row), before);
                        assert_eq!(rows[row].to_value()[key], dynamic[row].to_value());
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn replacing_maps_share_escaped_members_with_a_sibling_point_read() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};

    let boxes = [("v", Column::new(Values::I64(&[7, 8])))];
    let fields = [(
        "box",
        Column::new(Values::Struct {
            fields: &boxes,
            len: 2,
        }),
    )];
    let child = Column::new(Values::Struct {
        fields: &fields,
        len: 2,
    });
    let list = Column::new(Values::List {
        offsets: &[0, 2],
        child: Dictionary::Column(&child),
    });
    let input = Columns::new(1).column("items", list).column("cold", list);
    let original = input.row(0).to_value();
    for (selector, left, right, sibling) in [
        ("items", "box", "box", "items[0]"),
        ("items", "box", "box", "items[0].box"),
        (
            "map(items ?? [], {a: #.box, b: #.box})",
            "a",
            "b",
            "items[0]",
        ),
        ("items", "box", "box", "cold[0].box"),
    ] {
        for wrapped in 0..4 {
            let loader = Arc::new(MemoryLoader::default());
            let arm = |name: &str, node: Value, call: bool| {
                if !call {
                    return node;
                }
                loader.add(name.to_owned(), DecisionContent::Graph(chain(vec![node])));
                json!({"type":"decisionNode","id":name,"name":name,"content":{"key":name}})
            };
            let project = arm(
                "project",
                json!({"id":"project","name":"project","type":"expressionNode","content":{
                    "executionMode":"loop","inputField":selector,"outputPath":"items",
                    "expressions":[{"id":"l","key":"left","value":left},
                                   {"id":"r","key":"right","value":right}]
                }}),
                wrapped & 1 != 0,
            );
            let read = arm(
                "read",
                writer("read", "alias", sibling, false),
                wrapped & 2 != 0,
            );
            for (a, b) in [("project", "read"), ("read", "project")] {
                let nodes = vec![
                    json!({"type":"inputNode","id":"in","name":"in"}),
                    project.clone(),
                    read.clone(),
                    json!({"type":"outputNode","id":"out","name":"out"}),
                ];
                let edges = vec![
                    ("in", None, a),
                    ("in", None, b),
                    (a, None, "out"),
                    (b, None, "out"),
                ];
                let graph = Decision::from(connected(nodes, edges))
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
                    assert!(out.errors[0].is_none(), "{:?}", out.errors);
                    let private = sibling.starts_with("cold");
                    // Only a shared source needs parent-row handles. Item
                    // projections below that boundary have two rows.
                    assert_eq!(
                        log.iter()
                            .filter(|e| **e == Domain("receiver cells owned", 1))
                            .count(),
                        usize::from(!private),
                        "{selector} {sibling} {wrapped} {a} {trace}: {log:?}"
                    );
                    let before = out.trace_json(0);
                    let value = out.row(0);
                    let alias = value.dot("alias").unwrap();
                    let target = if sibling.ends_with(".box") {
                        alias
                    } else {
                        alias.dot("box").unwrap()
                    };
                    target.dot_insert("v", json!(9).into());
                    let result = value.to_value();
                    for key in ["left", "right"] {
                        assert_eq!(result["items"][0][key]["v"], if private { 7 } else { 9 });
                        assert_eq!(result["items"][1][key]["v"], 8);
                    }
                    assert_eq!(out.trace_json(0), before);
                    assert_eq!(input.row(0).to_value(), original);
                }
            }
        }
    }
}

#[tokio::test]
async fn mapped_patches_keep_receivers_visible_only_through_a_sibling_edge() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};

    let boxes = [("v", Column::new(Values::I64(&[7, 8])))];
    let fields = [
        ("v", Column::new(Values::I64(&[2, 5]))),
        (
            "box",
            Column::new(Values::Struct {
                fields: &boxes,
                len: 2,
            }),
        ),
    ];
    let child = Column::new(Values::Struct {
        fields: &fields,
        len: 2,
    });
    let native = Column::new(Values::List {
        offsets: &[0, 2],
        child: Dictionary::Column(&child),
    });
    let original = json!([{"v":2,"box":{"v":7}},{"v":5,"box":{"v":8}}]);
    let dynamic = [Variable::from(original.clone())];

    for (source, read, wrapped) in [
        ("items", "items[0]", 0),
        ("items ?? []", "items[0].box", 0),
        ("items", "items[0]", 1),
        ("items ?? []", "items[0].box", 2),
        ("items ?? []", "items[0]", 3),
        ("items", "items[0].box", 3),
        ("items", "other[0]", 0),
    ] {
        for reverse in [false, true] {
            let loader = Arc::new(MemoryLoader::default());
            let arm = |name: &str, node: Value, call: bool| {
                if !call {
                    return node;
                }
                loader.add(name.to_owned(), DecisionContent::Graph(chain(vec![node])));
                json!({"type":"decisionNode","id":name,"name":name,"content":{"key":name}})
            };
            let mut patch = writer("patch", "v", "v == 2 ? v : v + 1", true);
            patch["content"]["executionMode"] = json!("loop");
            patch["content"]["inputField"] = json!(source);
            patch["content"]["outputPath"] = json!("items");
            let patch = arm("patch", patch, wrapped & 1 != 0);
            let read_node = arm(
                "read",
                writer("read", "alias", read, false),
                wrapped & 2 != 0,
            );
            let (a, b) = if reverse {
                ("read", "patch")
            } else {
                ("patch", "read")
            };
            let private = read == "other[0]";
            for packed in [false, true] {
                let mut nodes = vec![json!({"type":"inputNode","id":"in","name":"in"})];
                let mut edges = Vec::new();
                let fork = if packed {
                    nodes.push(json!({"type":"expressionNode","id":"pack","name":"pack","content":{
                        "executionMode":"loop","inputField":"seed","outputPath":"items",
                        "passThrough":private,
                        "expressions":[{"id":"v","key":"v","value":"v"},{"id":"box","key":"box","value":"box"}]
                    }}));
                    edges.push(("in", None, "pack"));
                    "pack"
                } else {
                    "in"
                };
                nodes.extend([
                    patch.clone(),
                    read_node.clone(),
                    json!({"type":"outputNode","id":"out","name":"out"}),
                ]);
                edges.extend([
                    (fork, None, a),
                    (fork, None, b),
                    (a, None, "out"),
                    (b, None, "out"),
                ]);
                let graph = Decision::from(connected(nodes, edges))
                    .with_loader(loader.clone())
                    .compiled_engine();
                for list in [native, Column::new(Values::Any(&dynamic))] {
                    let mut input =
                        Columns::new(1).column(if packed { "seed" } else { "items" }, list);
                    if private {
                        input = input.column("other", native);
                    }
                    for trace in [false, true] {
                        let options = EvaluationOptions {
                            trace,
                            ..Default::default()
                        };
                        inspect::record_columns();
                        let out = graph.evaluate_columns(&input, options).await;
                        let log = inspect::columns();
                        assert!(out.errors[0].is_none(), "{:?}", out.errors);
                        // A pass-through producer also publishes the equal seed items.
                        if private && !packed {
                            assert!(
                                !log.contains(&Domain("mapped item receivers", 1)),
                                "{log:?}"
                            );
                        }
                        let before = out.trace_json(0);
                        let value = out.row(0);
                        value.dot("alias").unwrap().dot_insert("v", json!(9).into());
                        let result = value.to_value();
                        let first = &result["items"][0];
                        let nested = read.ends_with(".box");
                        assert_eq!(first["v"], if private || nested { 2 } else { 9 });
                        assert_eq!(first["box"]["v"], if nested { 9 } else { 7 });
                        assert_eq!(result["items"][1]["v"], 6);
                        if private && packed {
                            let seed = value.dot("seed").unwrap();
                            seed.as_array().unwrap().borrow()[0].dot_insert("v", json!(11).into());
                            assert_eq!(value.to_value()["items"][0]["v"], 11);
                        }
                        assert_eq!(out.trace_json(0), before);
                        assert_eq!(dynamic[0].to_value(), original);
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn mapped_dotted_publication_keeps_the_receiver_in_columns_and_history_in_order() {
    use super::columnar::Traced;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    use crate::compiled::trace::collect::Fact;

    let items: [Variable; 3] = [
        json!([{"o":{"k":2,"l":[3]},"s":"a"},{"o":{"k":7,"l":[]},"s":"b"}]).into(),
        json!([]).into(),
        json!([{"o":{"k":8,"l":[4,5]},"s":"c"}]).into(),
    ];
    let flat = Columns::new(3).column("v", Column::new(Values::Any(&items)));
    let rows: Vec<_> = (0..3).map(|i| flat.row(i)).collect();
    let numbers = Column::new(Values::I64(&[3, 4, 5]));
    let object = [
        ("k", Column::new(Values::I64(&[2, 7, 8]))),
        (
            "l",
            Column::new(Values::List {
                offsets: &[0, 1, 1, 3],
                child: (&numbers).into(),
            }),
        ),
    ];
    let fields = [
        ("s", Column::new(Values::Strs(&["a", "b", "c"]))),
        (
            "o",
            Column::new(Values::Struct {
                fields: &object,
                len: 3,
            }),
        ),
    ];
    let child = Column::new(Values::Struct {
        fields: &fields,
        len: 3,
    });
    let native = Columns::new(3).column(
        "v",
        Column::new(Values::List {
            offsets: &[0, 2, 2, 3],
            child: (&child).into(),
        }),
    );
    for history in [false, true] {
        let steps = if history {
            vec![
                writer("modify", "o.k", "o.k + 1", true),
                writer("after", "seen", "[$nodes.input.o.k, o.k]", false),
            ]
        } else {
            vec![
                json!({"type":"expressionNode","id":"modify","name":"modify","content":{
                    "passThrough":true, "expressions":[
                        {"id":"prior","key":"n","value":"o.k"},
                        {"id":"inc","key":"o.k","value":"o.k + 1"},
                        {"id":"count","key":"o.l","value":"len(o.l)"}
                    ]
                }}),
            ]
        };
        let loader = Arc::new(MemoryLoader::default());
        loader.add("child", DecisionContent::Graph(chain(steps)));
        let graph = Decision::from(chain(vec![map("child", "v")]))
            .with_loader(loader)
            .compiled_engine();
        let reference = graph
            .interpreted()
            .evaluate_batch(&rows, Default::default())
            .await;
        for trace in [false, true] {
            let options = EvaluationOptions {
                trace,
                ..Default::default()
            };
            let batch = graph.evaluate_batch(&rows, options).await;
            for (row, expected) in reference.iter().enumerate() {
                let expected = expected.as_ref().unwrap().result.to_value();
                let single = graph
                    .evaluate_with_opts(rows[row].clone(), options)
                    .await
                    .unwrap();
                assert_eq!(single.result.to_value(), expected);
                assert_eq!(batch[row].as_ref().unwrap().result.to_value(), expected);
            }
            for input in [&flat, &native, &flat] {
                inspect::record_columns();
                let output = graph.evaluate_columns(input, options).await;
                let mut encoded = String::new();
                output.write_rows(&mut encoded);
                if !history {
                    let view = output.columns[0].1.records().expect("mapped records");
                    let (_, object, _) = view.fields.iter().find(|(key, ..)| *key == "o").unwrap();
                    assert_eq!(object.field("k").unwrap().variable(1).to_value(), 8);
                    assert_eq!(object.field("l").unwrap().variable(2).to_value(), 2);
                }
                let log = inspect::columns();
                assert!(output.errors.iter().all(Option::is_none), "{log:?}");
                assert!(
                    log.contains(&Domain("structural object merges", 3)),
                    "{log:?}"
                );
                // The raw list contains three distinct shaped receivers.
                // Native struct fields are already columns. Neither input
                // should have to open the receiver again for the patch.
                let dynamic = std::ptr::eq(input, &flat);
                for event in [
                    Domain("member receivers bound", 3),
                    Domain("member columns bound", 2),
                    Domain("member receiver merges reused", 3),
                ] {
                    assert_eq!(
                        log.iter().filter(|e| **e == event).count(),
                        usize::from(dynamic),
                        "{history} {trace} {log:?}"
                    );
                }
                if dynamic && !history {
                    for (event, calls) in [
                        (Domain("field dense numeric comparisons", 3), 1),
                        (Domain("field dense dynamic comparisons", 3), 1),
                        (Domain("field dense change words", 1), 2),
                    ] {
                        assert_eq!(
                            log.iter().filter(|e| **e == event).count(),
                            calls,
                            "{trace} {log:?}"
                        );
                    }
                    assert!(
                        !log.iter().any(|event| matches!(
                            event,
                            Domain("field scalar comparisons" | "field packed comparisons", 3)
                        )),
                        "{trace} {log:?}"
                    );
                }
                assert!(
                    !log.iter()
                        .any(|e| matches!(e, Domain("object receivers opened", _))),
                    "{log:?}"
                );
                if !history {
                    assert!(
                        !log.iter()
                            .any(|e| matches!(e, Domain("decoded member rows", _))),
                        "{log:?}"
                    );
                }
                assert!(
                    !log.iter()
                        .any(|e| matches!(e, Domain("field object merges", _))),
                    "{log:?}"
                );
                if !trace {
                    assert!(
                        !log.iter().any(|e| matches!(
                            e,
                            Domain(
                                "structural receiver materialized" | "record item objects",
                                _
                            )
                        )),
                        "{log:?}"
                    );
                }
                assert_eq!(encoded.lines().count(), rows.len());
                for (row, line) in encoded.lines().enumerate() {
                    let expected = reference[row].as_ref().unwrap().result.to_value();
                    assert_eq!(output.row(row).to_value(), expected);
                    assert_eq!(serde_json::from_str::<Value>(line).unwrap(), expected);
                    assert_eq!(output.trace_json(row).is_some(), trace);
                }
                if trace {
                    let Some(Traced::Columns(batch)) = &output.traces else {
                        panic!("trace")
                    };
                    let level = batch.recorded(0);
                    let Fact::Items(facts) = &level.records[1].fact else {
                        panic!("map")
                    };
                    assert_eq!(facts.len(), 2);
                    for (fact, k) in facts.iter().zip([2, 7]) {
                        let Fact::Sub { level, .. } = fact else {
                            panic!("child")
                        };
                        assert_eq!(level.records[0].output.to_value()["o"]["k"], k);
                        assert_eq!(level.records[1].output.to_value()["o"]["k"], k + 1);
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn a_later_write_observes_the_actual_winner_of_a_dotted_patch() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};

    let graph = Decision::from(chain(vec![
        writer("remember", "prior", "o", true),
        writer("patch", "o.k", "o.k + delta", true),
        writer("copy", "alias", "o", true),
        writer(
            "edit",
            "seen",
            "tmp = alias; tmp.k = 9; [o.k, prior.k]",
            true,
        ),
    ]))
    .compiled_engine();
    let original = Variable::from(json!({"k":1}));
    let cells = [original.clone(), original.clone()];
    let columns = Columns::new(2)
        .column("o", Column::new(Values::Any(&cells)))
        .column("delta", Column::new(Values::I64(&[0, 1])));
    for trace in [false, true] {
        let opts = EvaluationOptions {
            trace,
            ..Default::default()
        };
        inspect::record_columns();
        let output = graph.evaluate_columns(&columns, opts).await;
        let log = inspect::columns();
        assert!(output.errors.iter().all(Option::is_none), "{log:?}");
        let merged: usize = log
            .iter()
            .filter_map(|e| match e {
                Domain("structural object merges", count) => Some(*count),
                _ => None,
            })
            .sum();
        assert_eq!(merged, 2, "{log:?}");
        for (row, prior) in [9, 1].into_iter().enumerate() {
            let before = output.trace_json(row);
            assert_eq!(before.is_some(), trace);
            let value = output.row(row);
            assert_eq!(value.to_value()["seen"], json!([9, prior]));
            value.dot_insert("o.k", json!(10).into());
            assert_eq!(value.to_value()["alias"]["k"], 10);
            assert_eq!(
                value.to_value()["prior"]["k"],
                if row == 0 { 10 } else { 1 }
            );
            assert_eq!(output.trace_json(row), before);
        }
        assert_eq!(original.to_value(), json!({"k":1}));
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
async fn collected_table_replaces_mapped_items_and_shares_indexed_receivers_at_both_depths() {
    use super::columnar::Traced;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    use crate::compiled::trace::collect::Fact;

    let values = [("v", Column::new(Values::I64(&[2, -1, 7, 0, 2])))];
    let value = Column::new(Values::Struct {
        fields: &values,
        len: 5,
    });
    let items = Column::new(Values::List {
        offsets: &[0, 3, 3, 5],
        child: (&value).into(),
    });
    let fields = [("items", items)];
    let group = Column::new(Values::Struct {
        fields: &fields,
        len: 3,
    });
    let input = Columns::new(3).column(
        "group",
        Column::new(Values::List {
            offsets: &[0, 2, 2, 3],
            child: (&group).into(),
        }),
    );
    let rows: Vec<_> = (0..3).map(|row| input.row(row)).collect();
    let lists: Vec<_> = rows.iter().map(|row| row.dot("group").unwrap()).collect();
    let flat = Columns::new(3).column("group", Column::new(Values::Any(&lists)));

    for (target, dest) in [("dst.hits", "dst.result"), ("dst", "dst")] {
        let table = json!({"id":"score","name":"score","type":"decisionTableNode","content":{
            "executionMode":"loop","inputField":"items ?? []","passThrough":true,
            "outputPath":target,"hitPolicy":"collect","inputs":[{"id":"i","field":"v"}],
            "outputs":[{"id":"m","field":"mark"},{"id":"n","field":"info.value"}],
            "rules":[
                {"_id":"positive","i":"> 0","m":"'positive'","n":"v"},
                {"_id":"two","i":"2","m":"'two'","n":"null"}
            ]
        }});
        let read = |path: &str, inner: bool| {
            let mut entries = vec![
                json!({"id":"all","key":"all","value":path}),
                json!({"id":"first","key":"first","value":format!("{path}[0]")}),
            ];
            if inner {
                entries.reverse();
                entries.push(json!({"id":"count","key":"count","value":format!("len({path})")}));
            }
            json!({"type":"expressionNode","id":"read","name":"read","content":{"expressions":entries}})
        };
        let loader = Arc::new(MemoryLoader::default());
        loader.add(
            "body",
            DecisionContent::Graph(chain(vec![table, read(target, true)])),
        );
        let mut call = map("body", "group");
        call["content"]["passThrough"] = json!(true);
        call["content"]["outputPath"] = json!(dest);
        let graph = Decision::from(chain(vec![call, read(dest, false)]))
            .with_loader(loader)
            .compiled_engine();
        let reference = graph
            .interpreted()
            .evaluate_batch(&rows, Default::default())
            .await;
        let hits = json!([
            [{"mark":"positive","info":{"value":2}},{"mark":"two","info":{"value":null}}],
            [],
            [{"mark":"positive","info":{"value":7}}]
        ]);
        let check = |result: &Variable| {
            let group = result.dot("all").unwrap().as_array().unwrap();
            let first = result.dot("first").unwrap();
            assert!(Rc::ptr_eq(
                &group.borrow()[0].as_object().unwrap(),
                &first.as_object().unwrap()
            ));
            let all = first.dot("all").unwrap().as_array().unwrap();
            let hit = first.dot("first").unwrap().as_array().unwrap();
            assert!(Rc::ptr_eq(&all.borrow()[0].as_array().unwrap(), &hit));
            assert_eq!(first.to_value()["all"], hits);
            hit.borrow_mut().clear();
            assert_eq!(group.borrow()[0].to_value()["all"][0], json!([]));
        };
        for trace in [false, true] {
            let options = EvaluationOptions {
                trace,
                ..Default::default()
            };
            let single = graph
                .evaluate_with_opts(rows[0].clone(), options)
                .await
                .unwrap();
            let batch = graph.evaluate_batch(&rows, options).await;
            check(&single.result);
            check(&batch[0].as_ref().unwrap().result);
            for columns in [&input, &flat, &input] {
                inspect::record_columns();
                record();
                let output = graph.evaluate_columns(columns, options).await;
                let issued = instructions();
                let log = inspect::columns();
                assert!(issued.contains(&Issued::Lookup) && issued.contains(&Issued::MapCall));
                assert!(output.errors.iter().all(Option::is_none), "{log:?}");
                let work = |key: &str| {
                    log.iter()
                        .map(|event| match event {
                            Domain(name, n) if *name == key => *n,
                            _ => 0,
                        })
                        .sum::<usize>()
                };
                assert_eq!(work("inline transferred items"), 5, "{log:?}");
                assert_eq!(work("list value output"), 5, "{log:?}");
                assert_eq!(work("whole value merge"), 0, "{log:?}");
                assert_eq!(work("indexed list forwarded"), 6, "{log:?}");
                assert_eq!(work("indexed list receivers"), 4, "{log:?}");
                assert_eq!(work("list dense cells"), 0, "{log:?}");
                let mut encoded = String::new();
                output.write_rows(&mut encoded);
                for (row, line) in encoded.lines().enumerate() {
                    let want = reference[row].as_ref().unwrap().result.to_value();
                    assert_eq!(serde_json::from_str::<Value>(line).unwrap(), want);
                    assert_eq!(output.row(row).to_value(), want);
                }
                let before = output.trace_json(0);
                assert_eq!(before.is_some(), trace);
                if trace {
                    let Some(Traced::Columns(batch)) = &output.traces else {
                        panic!("trace")
                    };
                    let root = batch.recorded(0);
                    let Fact::Items(calls) = &root.records[1].fact else {
                        panic!("calls")
                    };
                    let Fact::Sub { level, .. } = &calls[0] else {
                        panic!("child")
                    };
                    let score = &level.records[1];
                    assert_eq!(score.output.dot(target).unwrap().to_value(), hits);
                    let Fact::Items(facts) = &score.fact else {
                        panic!("table")
                    };
                    assert_eq!(facts.len(), 3);
                    for (fact, expected) in facts.iter().zip([&[0u32, 1][..], &[], &[0]]) {
                        let Fact::Hits(actual) = fact else {
                            panic!("rule order")
                        };
                        assert_eq!(actual.as_slice(), expected);
                    }
                }
                check(&output.row(0));
                assert_eq!(output.trace_json(0), before);
                assert_eq!(
                    output.row(2).to_value(),
                    reference[2].as_ref().unwrap().result.to_value()
                );
                assert_eq!(columns.row(0), rows[0]);
            }
        }
    }
}

#[tokio::test]
async fn collected_literal_items_keep_their_outer_patch_and_discard_failed_candidates() {
    use super::columnar::Traced;
    use crate::compiled::trace::collect::Fact;

    let table = json!({"id":"score","name":"score","type":"decisionTableNode","content":{
        "executionMode":"loop","passThrough":true,"outputPath":"dst.hits","hitPolicy":"collect",
        "inputField":"map(items ?? [], {v: #.source, again: #.source, unused: #.cold})",
        "inputs":[{"id":"i","field":"v"}],
        "outputs":[{"id":"a","field":"box"},{"id":"b","field":"box.n"}],
        "rules":[
            {"_id":"fault","i":"2","a":"{prior: 1}","b":"1 + {}"},
            {"_id":"valid","i":"2","a":"{prior: 2}","b":"again"},
            {"_id":"other","i":"'two'","b":"again"}
        ]
    }});
    let graph = Decision::from(chain(vec![table])).compiled_engine();
    let lists: [Variable; 5] = [
        json!([{"source":2,"cold":1}, {"source":"two"}, {"source":null}, {}, null]).into(),
        json!([]).into(),
        Variable::Null,
        json!(7).into(),
        json!([{"source":2}]).into(),
    ];
    let prior: [Variable; 5] = [
        json!({"tag":1,"hits":{"obsolete":true}}).into(),
        json!({"tag":2,"hits":[]}).into(),
        json!(false).into(),
        Variable::Null,
        json!({"tag":5}).into(),
    ];
    let columns = Columns::new(5)
        .column("items", Column::new(Values::Any(&lists)))
        .column("dst", Column::new(Values::Any(&prior)));
    let rows: Vec<_> = (0..5).map(|row| columns.row(row)).collect();
    for trace in [true, false] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        let out = graph.evaluate_columns(&columns, options).await;
        let batch = graph.evaluate_batch(&rows, options).await;
        for (row, input) in rows.iter().enumerate() {
            let single = graph.evaluate_with_opts(input.clone(), options).await;
            assert_eq!(out.errors[row].is_some(), row == 3);
            assert_eq!(single.is_err(), row == 3);
            assert_eq!(batch[row].is_err(), row == 3);
            if row != 3 {
                assert_eq!(out.row(row), single.unwrap().result);
                assert_eq!(out.row(row), batch[row].as_ref().unwrap().result);
            }
        }
        let hit = json!({"box":{"prior":2,"n":2}});
        assert_eq!(
            out.row(0).to_value()["dst"],
            json!({
                "tag":1,"hits":[[hit],[{"box":{"n":"two"}}],[],[],[]]
            })
        );
        assert_eq!(out.row(1).to_value()["dst"], json!({"tag":2,"hits":[]}));
        assert_eq!(out.row(2).to_value()["dst"], json!({"hits":[]}));
        assert_eq!(
            out.row(4).to_value()["dst"],
            json!({"tag":5,"hits":[[hit]]})
        );
        if trace {
            let Some(Traced::Columns(batch)) = &out.traces else {
                panic!("trace")
            };
            let level = batch.recorded(0);
            let Fact::Items(items) = &level.records[1].fact else {
                panic!("items")
            };
            let Fact::Hits(hits) = &items[0] else {
                panic!("hits")
            };
            assert_eq!(hits.as_slice(), &[1u32]);
            assert_eq!(level.records[1].input.to_value()["items"][0]["cold"], 1);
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
async fn masked_peer_closures_keep_the_graph_parent_domain_and_fault_mask() {
    let source = "usePeers ? count(items as p, 10 / p.n > limit) : len(items)";
    let graph =
        Decision::from(chain(vec![writer("counted", "result", source, false)])).compiled_engine();
    let fields = [("n", Column::new(Values::I64(&[0, 2, 5, 0])))];
    let child = Column::new(Values::Struct {
        fields: &fields,
        len: 4,
    });
    let columns = Columns::new(4)
        .column(
            "items",
            Column::new(Values::List {
                offsets: &[0, 1, 3, 4, 4],
                child: Dictionary::Column(&child),
            }),
        )
        .column(
            "usePeers",
            Column::new(Values::Bool {
                bits: &[0b1110],
                offset: 0,
            }),
        )
        .column("limit", Column::new(Values::I64(&[0, 2, 2, 0])));
    let inputs: Vec<_> = (0..4).map(|row| columns.row(row)).collect();
    let reference = graph
        .interpreted()
        .evaluate_batch(&inputs, Default::default())
        .await;
    assert!(reference[2].is_err());
    for trace in [false, true] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        let native = graph.evaluate_columns(&columns, options).await;
        let batch = graph.evaluate_batch(&inputs, options).await;
        for (row, input) in inputs.iter().enumerate() {
            let single = graph.evaluate_with_opts(input.clone(), options).await;
            let failed = row == 2;
            assert_eq!(single.is_err(), failed);
            assert_eq!(batch[row].is_err(), failed);
            assert_eq!(native.errors[row].is_some(), failed);
            if !failed {
                let want = reference[row].as_ref().unwrap().result.to_value();
                assert_eq!(single.unwrap().result.to_value(), want);
                assert_eq!(batch[row].as_ref().unwrap().result.to_value(), want);
                assert_eq!(native.row(row).to_value(), want);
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

#[tokio::test]
async fn history_enumeration_retains_only_live_names_until_a_value_is_required() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    let items: Vec<Variable> = (0..3).map(|i| json!({"n":i}).into()).collect();
    let columns = Columns::new(3)
        .column("opaque", Column::new(Values::Any(&items)))
        .column(
            "which",
            Column::new(Values::Strs(&["a.b", "input", "missing"])),
        );
    let rows: Vec<_> = (0..3).map(|i| columns.row(i)).collect();
    for (source, names) in [
        ("keys($nodes)", true),
        ("[keys($nodes), $nodes[which].v]", false),
    ] {
        let mut seed = writer("seed", "v", "opaque.n + 1", true);
        seed["name"] = json!("a.b");
        let graph = Decision::from(chain(vec![seed, writer("read", "seen", source, false)]))
            .compiled_engine();
        let expected = graph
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
            assert!(output.errors.iter().all(Option::is_none), "{log:?}");
            assert!(log.contains(&Domain("Lane record view", 3)), "{log:?}");
            assert_eq!(
                log.contains(&Domain("history name rows", 3)),
                names,
                "{log:?}"
            );
            assert!(
                !log.iter().any(|e| matches!(
                    e,
                    Domain(
                        "history copied slots"
                            | "history complete versions"
                            | "history receiver captures"
                            | "structural receiver materialized",
                        _
                    )
                )),
                "{log:?}"
            );
            for (i, reference) in expected.iter().enumerate() {
                // GraphWalker enumerates a randomly seeded map. Check V1
                // membership and the selected value, and require V2 to
                // preserve the exact execution order on every row.
                let seen = |keys: [&str; 2]| {
                    if names {
                        json!({"seen":keys})
                    } else {
                        json!({"seen":[keys,(i == 0).then_some(1)]})
                    }
                };
                let ordered = seen(["input", "a.b"]);
                let v1 = reference.as_ref().unwrap().result.to_value();
                assert!(v1 == ordered || v1 == seen(["a.b", "input"]), "{v1:?}");
                assert_eq!(output.row(i).to_value(), ordered);
            }
        }
    }
}

#[tokio::test]
async fn dynamic_history_projects_local_versions_and_keeps_explicit_ancestors() {
    use super::columnar::Traced;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::*};
    use crate::compiled::trace::collect::Fact;

    let cold: Vec<_> = (0..64).map(|i| format!("pad{i}")).collect();
    let mut fields = vec![
        ("x", Column::new(Values::I64(&[4, 8, 15]))),
        (
            "which",
            Column::new(Values::Strs(&["input", "seed", "missing"])),
        ),
    ];
    fields.extend(
        cold.iter()
            .map(|k| (k.as_str(), Column::new(Values::I64(&[9, 7, 5])))),
    );
    let item = Column::new(Values::Struct {
        fields: &fields,
        len: 3,
    });
    let marker = Column::new(Values::I64(&[17, 29, 41]));
    let native = Columns::new(3).column("marker", marker).column(
        "items",
        Column::new(Values::List {
            offsets: &[0, 2, 2, 3],
            child: Dictionary::Column(&item),
        }),
    );
    let rows: Vec<_> = (0..3).map(|i| native.row(i)).collect();
    let lists: Vec<_> = rows.iter().map(|r| r.dot("items").unwrap()).collect();
    let flat = Columns::new(3)
        .column("marker", marker)
        .column("items", Column::new(Values::Any(&lists)));
    let mut selector = writer("read", "v", "n", false);
    let mut selected = selector.clone();
    selector["content"]["inputField"] = json!("{n:len(keys($nodes))}");
    selected["content"]["inputField"] = json!("{n:$nodes[$nodes.input.which].x}");
    let observed = |probe: &str| {
        let value = format!("[{probe}, $nodes[which].x, $nodes[which] != null]");
        (writer("read", "v", &value, false), false, false)
    };
    let mut guarded = selected.clone();
    guarded["content"]["inputField"] =
        json!("{n:[type($nodes), keys($nodes ?? {}), null != ($nodes), $nodes[which].x]}");
    for (read, names, inherited) in [
        (
            writer("read", "v", "$nodes[$nodes.input.which].x", false),
            false,
            false,
        ),
        (
            writer(
                "read",
                "v",
                "[len(keys($nodes)), $nodes[which].x, $nodes.input.x, $nodes[which] != null]",
                false,
            ),
            false,
            false,
        ),
        (writer("read", "v", "len(keys($nodes))", false), true, false),
        (selector, true, false),
        (selected, false, false),
        (guarded.clone(), false, false),
        observed("type($nodes)"),
        observed("type($nodes), len(keys($nodes))"),
        observed("len(keys($nodes ?? {}))"),
        observed("$nodes != null"),
        (writer("read", "v", "type($nodes)", false), false, false),
        (
            writer(
                "read",
                "v",
                "$nodes[$nodes.input.which].$nodes.input.marker",
                false,
            ),
            false,
            true,
        ),
    ] {
        let reads_keys = read == guarded;
        let loader = Arc::new(MemoryLoader::default());
        loader.add(
            "child",
            DecisionContent::Graph(chain(vec![writer("seed", "x", "x + 1", true), read])),
        );
        let graph = Decision::from(chain(vec![map("child", "items")]))
            .with_loader(loader)
            .compiled_engine();
        let reference = graph
            .interpreted()
            .evaluate_batch(&rows, Default::default())
            .await;
        for trace in [false, true] {
            let options = EvaluationOptions {
                trace,
                ..Default::default()
            };
            let batch = graph.evaluate_batch(&rows, options).await;
            for input in [&flat, &native, &flat] {
                inspect::record_columns();
                let result = graph.evaluate_columns(input, options).await;
                let log = inspect::columns();
                assert!(result.errors.iter().all(Option::is_none), "{log:?}");
                assert_eq!(
                    log.contains(&Domain("history inherited rows", 3)),
                    inherited,
                    "{log:?}"
                );
                assert_eq!(
                    log.contains(&Domain("history names selected", 3)),
                    names,
                    "{log:?}"
                );
                if !inherited {
                    assert!(
                        !log.iter().any(|e| matches!(
                            e,
                            Domain(
                                "history full rows"
                                    | "history complete versions"
                                    | "history receiver captures"
                                    | "history copied slots"
                                    | "structural receiver materialized",
                                _
                            )
                        )),
                        "{log:?}"
                    );
                    assert!(
                        !log.iter().any(|e| matches!(e,CallInput{keys,..}
                        if keys.iter().any(|k| k.starts_with("pad")))),
                        "{log:?}"
                    );
                    if trace {
                        let Some(Traced::Columns(trace)) = &result.traces else {
                            panic!("column trace")
                        };
                        let level = trace.recorded(0);
                        let Fact::Items(items) = &level.records[1].fact else {
                            panic!("items")
                        };
                        let Fact::Sub { level: child, .. } = &items[0] else {
                            panic!("child")
                        };
                        assert_eq!(
                            child.records[0].output.to_value(),
                            rows[0].to_value()["items"][0]
                        );
                        assert_eq!(child.records[1].output.to_value()["pad63"], 9);
                    }
                }
                for (i, expected) in reference.iter().enumerate() {
                    let expected = expected.as_ref().unwrap().result.to_value();
                    let expected = if reads_keys {
                        // GraphWalker stores history in a randomly seeded map.
                        // Require both names from V1 and exact insertion order
                        // for single, batch and both column layouts in V2.
                        let wanted = [vec![Some(4), Some(9)], vec![], vec![None]];
                        let items = expected["out"].as_array().unwrap();
                        assert_eq!(items.len(), wanted[i].len());
                        let mut ordered = Vec::new();
                        for (item, x) in items.iter().zip(&wanted[i]) {
                            let v = |keys: [&str; 2]| json!({"v":["object",keys,true,x]});
                            let row = v(["input", "seed"]);
                            assert!(*item == row || *item == v(["seed", "input"]), "{item:?}");
                            ordered.push(row);
                        }
                        assert_eq!(expected, json!({"out": items}));
                        let exact = json!({"out":ordered});
                        let single = graph
                            .evaluate_with_opts(rows[i].clone(), options)
                            .await
                            .unwrap();
                        assert_eq!(single.result.to_value(), exact);
                        exact
                    } else {
                        expected
                    };
                    assert_eq!(batch[i].as_ref().unwrap().result.to_value(), expected);
                    assert_eq!(result.row(i).to_value(), expected);
                    assert_eq!(result.trace_json(i).is_some(), trace);
                }
            }
        }
    }
}

#[tokio::test]
async fn a_mapped_snapshot_selector_preserves_ordered_dollar_insertion_without_row_scopes() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    let fields = [
        ("n", Column::new(Values::I64(&[1, 5, 9]))),
        ("cold", Column::new(Values::I64(&[3, 4, 6]))),
    ];
    let item = Column::new(Values::Struct {
        fields: &fields,
        len: 3,
    });
    let columns = Columns::new(3).column(
        "items",
        Column::new(Values::List {
            offsets: &[0, 2, 2, 3],
            child: Dictionary::Column(&item),
        }),
    );
    let rows: Vec<_> = (0..3).map(|i| columns.row(i)).collect();
    let child = json!({"type":"expressionNode","id":"read","name":"read","content":{
        "inputField":"$nodes.input", "expressions":[
            {"id":"y","key":"y","value":"n"},
            {"id":"r","key":"r","value":"$"}
        ]
    }});
    let loader = Arc::new(MemoryLoader::default());
    loader.add("child", DecisionContent::Graph(chain(vec![child])));
    let graph = Decision::from(chain(vec![map("child", "items")]))
        .with_loader(loader)
        .compiled_engine();
    let expected = graph
        .interpreted()
        .evaluate_batch(&rows, Default::default())
        .await;
    for trace in [false, true] {
        let opts = EvaluationOptions {
            trace,
            ..Default::default()
        };
        inspect::record_columns();
        let output = graph.evaluate_columns(&columns, opts).await;
        let log = inspect::columns();
        assert!(output.errors.iter().all(Option::is_none), "{log:?}");
        assert!(log.contains(&Domain("ordered record rows", 3)), "{log:?}");
        let batch = graph.evaluate_batch(&rows, opts).await;
        for (i, reference) in expected.iter().enumerate() {
            let want = reference.as_ref().unwrap().result.to_value();
            let one = graph
                .evaluate_with_opts(rows[i].deep_clone(), opts)
                .await
                .unwrap();
            assert_eq!(one.result.to_value(), want);
            assert_eq!(batch[i].as_ref().unwrap().result.to_value(), want);
            assert_eq!(output.row(i).to_value(), want);
            assert_eq!(output.trace_json(i).is_some(), trace);
        }
    }
}

#[tokio::test]
async fn repeated_nested_calls_lend_the_named_version_and_keep_the_visible_ancestors() {
    use super::columnar::Traced;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    use crate::compiled::trace::collect::Fact;

    let call = |name: &str, key: &str, path: &str| {
        json!({"id":name,"name":name,"type":"decisionNode","content":{
            "key":key,"passThrough":true,"outputPath":path
        }})
    };
    let loader = Arc::new(MemoryLoader::default());
    let read = json!({"id":"read","name":"read","type":"expressionNode","content":{
        "passThrough":true,"expressions":[
            {"id":"it","key":"it","value":"$nodes.input"},
            {"id":"lv","key":"lv","value":"(v ?? x ?? 0) + 1"}
        ]
    }});
    loader.add("leaf", DecisionContent::Graph(chain(vec![read])));
    loader.add(
        "middle",
        DecisionContent::Graph(chain(vec![
            call("dl", "leaf", "deep"),
            writer("e", "lv2", "deep.lv * 2", true),
        ])),
    );
    let graph = Decision::from(chain(vec![
        call("d1", "middle", "a"),
        call("d2", "middle", "b"),
        call("d3", "leaf", "c"),
    ]))
    .with_loader(loader)
    .compiled_engine();
    let items: [Variable; 2] = [json!([{"v":1},{"v":2}]).into(), json!([]).into()];
    let input = Columns::new(2)
        .column("items", Column::new(Values::Any(&items)))
        .column("x", Column::new(Values::I64(&[1, 9])));
    let rows = [input.row(0), input.row(1)];
    let expected = graph
        .interpreted()
        .evaluate_batch(&rows, Default::default())
        .await;
    for trace in [false, true] {
        let opts = EvaluationOptions {
            trace,
            ..Default::default()
        };
        inspect::record_columns();
        let output = graph.evaluate_columns(&input, opts).await;
        let log = inspect::columns();
        assert!(output.errors.iter().all(Option::is_none), "{log:?}");
        let units = |label: &str| {
            log.iter()
                .map(|e| match e {
                    Domain(name, n) if *name == label => *n,
                    _ => 0,
                })
                .sum::<usize>()
        };
        // The last child sees input, d1 and d2. Each middle and leaf
        // sees one local input. The remaining fourteen sites need no save.
        assert_eq!(units("history complete versions"), 8 * 2, "{log:?}");
        assert_eq!(units("history inherited rows"), 5 * 2, "{log:?}");
        assert_eq!(units("history named version rows"), 3 * 2, "{log:?}");
        assert_eq!(units("history projected loans"), 3 * 2, "{log:?}");
        for name in [
            "history full rows",
            "history copied slots",
            "history detached cells",
        ] {
            assert_eq!(units(name), 0, "{log:?}");
        }
        let batch = graph.evaluate_batch(&rows, opts).await;
        for (i, row) in rows.iter().enumerate() {
            let want = expected[i].as_ref().unwrap().result.to_value();
            let one = graph
                .evaluate_with_opts(row.deep_clone(), opts)
                .await
                .unwrap();
            assert_eq!(one.result.to_value(), want);
            assert_eq!(batch[i].as_ref().unwrap().result.to_value(), want);
            assert_eq!(output.row(i).to_value(), want);
            if trace {
                let Some(Traced::Columns(traces)) = &output.traces else {
                    panic!("trace")
                };
                let caller = traces.recorded(i);
                let Fact::Sub { level: leaf, .. } = &caller.records[3].fact else {
                    panic!("leaf")
                };
                let received = leaf.records[1].output.to_value();
                assert_eq!(received["it"]["$nodes"]["input"]["x"], row.to_value()["x"]);
                assert_eq!(received["it"]["$nodes"]["d1"]["a"]["lv2"], want["a"]["lv2"]);
                assert_eq!(received["it"]["$nodes"]["d2"]["b"]["lv2"], want["b"]["lv2"]);
            }
        }
    }
}

#[tokio::test]
async fn mapped_named_versions_keep_table_outputs_distinct_from_the_inherited_entry() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    let table = json!({"id":"seed","name":"seed","type":"decisionTableNode","content":{
        "hitPolicy":"first","passThrough":true,
        "inputs":[{"id":"n","field":"x"}],
        "outputs":[{"id":"o","field":"y"}],
        "rules":[{"_id":"one","n":"","o":"x + 1"}]
    }});
    let lists: [Variable; 3] = [
        json!([{"x":1,"box":{"n":2}},{"x":4}]).into(),
        json!([]).into(),
        json!([{"x":8}]).into(),
    ];
    let input = Columns::new(3)
        .column("items", Column::new(Values::Any(&lists)))
        .column("marker", Column::new(Values::I64(&[41, 42, 43])));
    let rows: Vec<_> = (0..3).map(|i| input.row(i)).collect();
    for ancestor in [false, true] {
        let mut entries = vec![
            json!({"id":"prior","key":"prior","value":"$nodes.seed"}),
            json!({"id":"again","key":"again","value":"$nodes.seed.y"}),
            json!({"id":"missing","key":"missing","value":"$nodes.absent"}),
        ];
        if ancestor {
            entries.push(json!({"id":"origin","key":"origin","value":"$nodes.request"}));
            entries.push(
                json!({"id":"parent","key":"parent","value":"$nodes.request.$nodes.input.marker"}),
            );
        }
        let mut child = chain(vec![
            table.clone(),
            writer("change", "y", "100", true),
            json!({"id":"read","name":"read","type":"expressionNode","content":{"expressions":entries}}),
        ]);
        Arc::make_mut(&mut child).nodes[0] = Arc::new(
            serde_json::from_value(json!({"type":"inputNode","id":"input","name":"request"}))
                .unwrap(),
        );
        let loader = Arc::new(MemoryLoader::default());
        loader.add("child", DecisionContent::Graph(child));
        let graph = Decision::from(chain(vec![map("child", "items")]))
            .with_loader(loader)
            .compiled_engine();
        let expected = graph
            .interpreted()
            .evaluate_batch(&rows, Default::default())
            .await;
        for trace in [false, true] {
            let opts = EvaluationOptions {
                trace,
                ..Default::default()
            };
            inspect::record_columns();
            let output = graph.evaluate_columns(&input, opts).await;
            let log = inspect::columns();
            assert!(output.errors.iter().all(Option::is_none), "{log:?}");
            assert_eq!(
                log.contains(&Domain("history inherited rows", 3)),
                ancestor,
                "{log:?}"
            );
            assert_eq!(
                log.iter()
                    .filter(|e| **e == Domain("history named version rows", 3))
                    .count(),
                if ancestor { 2 } else { 1 },
                "{log:?}"
            );
            assert!(
                log.contains(&Domain("history projected loans", 3)),
                "{log:?}"
            );
            assert!(!log
                .iter()
                .any(|e| matches!(e, Domain("history copied slots", _))));
            for (i, value) in expected.iter().enumerate() {
                assert_eq!(
                    output.row(i).to_value(),
                    value.as_ref().unwrap().result.to_value()
                );
                assert_eq!(output.trace_json(i).is_some(), trace);
            }
            let first = output.row(0).to_value();
            assert_eq!(first["out"][0]["prior"]["y"], 2);
            assert_eq!(first["out"][1]["again"], 5);
            if ancestor {
                assert_eq!(output.row(2).to_value()["out"][0]["parent"], 43);
            }
        }
    }
}

#[tokio::test]
async fn mapped_writes_to_an_ancestor_see_the_previous_item_in_the_same_request() {
    let loader = Arc::new(MemoryLoader::default());
    let before = writer(
        "before",
        "previous",
        "$nodes.input.$nodes.input.box.amount",
        true,
    );
    let edit = json!({"id":"edit","name":"edit","type":"expressionNode","content":{
        "expressions":[
            {"id":"n","key":"n","value":"b = $nodes.input.$nodes.input.box; b.amount = b.amount + 1; b.amount"},
            {"id":"p","key":"prev","value":"previous"}
        ]
    }});
    loader.add("edit", DecisionContent::Graph(chain(vec![before, edit])));
    let call = json!({"id":"call","name":"call","type":"decisionNode","content":{
        "key":"edit","inputField":"items","outputPath":"answer","executionMode":"loop","passThrough":true
    }});
    let graph = Decision::from(chain(vec![call]))
        .with_loader(loader)
        .compiled_engine();
    let shared: Variable = json!({"amount":0}).into();
    let boxes = [shared.clone(), shared.clone(), shared.clone()];
    let lists: [Variable; 3] = [
        json!([{"x":1},{"x":2},{"x":3}]).into(),
        json!([]).into(),
        json!([{"x":4},{"x":5}]).into(),
    ];
    let columns = Columns::new(3)
        .column("box", Column::new(Values::Any(&boxes)))
        .column("items", Column::new(Values::Any(&lists)));
    let rows: Vec<_> = (0..3).map(|i| columns.row(i).deep_clone()).collect();
    let reference: Vec<_> = rows.iter().map(Variable::deep_clone).collect();
    let expected = graph
        .interpreted()
        .evaluate_batch(&reference, Default::default())
        .await;
    for trace in [false, true] {
        let opts = EvaluationOptions {
            trace,
            ..Default::default()
        };
        let result = graph.evaluate_columns(&columns, opts).await;
        let batch = graph.evaluate_batch(&rows, opts).await;
        for (row, count) in [3, 0, 2].into_iter().enumerate() {
            let want = expected[row].as_ref().unwrap().result.to_value();
            assert_eq!(want["box"]["amount"], count);
            for i in 0..count {
                assert_eq!(want["answer"][i]["prev"], i);
                assert_eq!(want["answer"][i]["n"], i + 1);
            }
            assert_eq!(result.row(row).to_value(), want);
            assert_eq!(batch[row].as_ref().unwrap().result.to_value(), want);
            let single = graph
                .evaluate_with_opts(rows[row].deep_clone(), opts)
                .await
                .unwrap();
            assert_eq!(single.result.to_value(), want);
        }
        assert_eq!(shared.to_value(), json!({"amount":0}));
    }
}

#[tokio::test]
async fn writing_through_history_updates_the_row_but_not_an_earlier_result_or_another_row() {
    for layout in ["root", "projected", "mapped"] {
        let body = chain(vec![
            writer("seed", "x", "x + 1", true),
            json!({"id":"edit","name":"edit","type":"expressionNode","content":{
                "passThrough":true,"expressions":[
                    {"id":"old","key":"old","value":"$nodes.input.box"},
                    {"id":"edit","key":"changed","value":"b = $nodes.input.box; b.amount = x; b.amount"},
                    {"id":"seen","key":"seen","value":"$nodes.seed.box.amount"}
                ]
            }}),
        ]);
        let mapped = layout == "mapped";
        let compiled = if layout == "root" {
            Decision::from(body)
        } else {
            let loader = Arc::new(MemoryLoader::default());
            loader.add("edit", DecisionContent::Graph(body));
            let mut call = json!({"id":"call","name":"call","type":"decisionNode","content":{
                "key":"edit","passThrough":true,"inputField":"p","outputPath":"answer"
            }});
            if mapped {
                call["content"]["executionMode"] = json!("loop");
            }
            Decision::from(chain(vec![call])).with_loader(loader)
        }
        .compiled_engine();
        let shared: Variable = json!({"amount":-1}).into();
        let boxes = [shared.clone(), shared.clone()];
        let items: Vec<_> = [2, 5]
            .into_iter()
            .map(|x| {
                let item: Variable = json!({"x":x}).into();
                item.dot_insert("box", shared.clone());
                if mapped {
                    Variable::from_array(vec![item])
                } else {
                    item
                }
            })
            .collect();
        let columns = if layout == "root" {
            Columns::new(2)
                .column("box", Column::new(Values::Any(&boxes)))
                .column("x", Column::new(Values::I64(&[2, 5])))
        } else {
            Columns::new(2).column("p", Column::new(Values::Any(&items)))
        };
        let rows: Vec<_> = (0..2).map(|i| columns.row(i).deep_clone()).collect();
        let reference: Vec<_> = rows.iter().map(Variable::deep_clone).collect();
        let expected = compiled
            .interpreted()
            .evaluate_batch(&reference, Default::default())
            .await;
        for trace in [false, true] {
            let opts = EvaluationOptions {
                trace,
                ..Default::default()
            };
            let out = compiled.evaluate_columns(&columns, opts).await;
            let batch = compiled.evaluate_batch(&rows, opts).await;
            for (i, amount) in [3, 6].into_iter().enumerate() {
                let want = expected[i].as_ref().unwrap().result.to_value();
                let (original, answer) = match layout {
                    "root" => (&want, &want),
                    "projected" => (&want["p"], &want["answer"]),
                    _ => (&want["p"][0], &want["answer"][0]),
                };
                assert_eq!(original["box"]["amount"], amount, "{layout} {want}");
                assert_eq!(answer["old"]["amount"], -1, "{layout} {want}");
                assert_eq!(answer["seen"], amount, "{layout} {want}");
                assert_eq!(out.row(i).to_value(), want, "{layout} columns {trace}");
                assert_eq!(
                    batch[i].as_ref().unwrap().result.to_value(),
                    want,
                    "{layout}"
                );
                let one = compiled
                    .evaluate_with_opts(rows[i].deep_clone(), opts)
                    .await
                    .unwrap();
                assert_eq!(one.result.to_value(), want, "{layout}");
            }
            assert_eq!(shared.to_value(), json!({"amount":-1}), "{layout}");
        }
    }
}

#[tokio::test]
async fn a_dynamic_site_or_receiver_write_keeps_the_protected_history_operand() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};

    let base: [Variable; 2] = [json!({"v":3}).into(), json!({"v":7}).into()];
    let input = Columns::new(2)
        .column("base", Column::new(Values::Any(&base)))
        .column("which", Column::new(Values::Strs(&["input", "seed"])));
    for (source, mutable) in [
        ("$nodes[which]", false),
        ("b = $nodes.seed.base; b.v = 8; [$nodes.seed, b.v]", true),
    ] {
        let graph = Decision::from(chain(vec![
            writer("seed", "n", "base.v + 1", true),
            writer("read", "old", source, false),
        ]))
        .compiled_engine();
        let rows: Vec<_> = (0..2).map(|i| input.row(i).deep_clone()).collect();
        let expected = graph
            .interpreted()
            .evaluate_batch(&rows, Default::default())
            .await;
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
            assert!(out.errors.iter().all(Option::is_none), "{log:?}");
            assert!(
                log.iter()
                    .any(|e| matches!(e, Domain("history full rows", _))),
                "{log:?}"
            );
            assert!(
                !log.iter()
                    .any(|e| matches!(e, Domain("history projected loans", _))),
                "{log:?}"
            );
            if mutable {
                assert!(
                    log.iter()
                        .any(|e| matches!(e, Domain("history receiver captures", _))),
                    "{log:?}"
                );
            }
            for (i, value) in expected.iter().enumerate() {
                assert_eq!(
                    out.row(i).to_value(),
                    value.as_ref().unwrap().result.to_value()
                );
            }
            assert_eq!(base[0].to_value()["v"], 3);
            assert_eq!(base[1].to_value()["v"], 7);
        }
    }
}

#[tokio::test]
async fn mapped_history_keeps_versions_as_columns_through_expression_and_table_reads() {
    use super::columnar::Traced;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::*};
    use crate::compiled::trace::collect::Fact;

    let cold = (0..64).map(|i| format!("cold{i}")).collect::<Vec<_>>();
    let mut fields = vec![("x", Column::new(Values::I64(&[4, 8, 15])))];
    for name in &cold {
        fields.push((name.as_str(), Column::new(Values::I64(&[10, 20, 30]))));
    }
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
    let rows: Vec<_> = (0..3).map(|row| input.row(row)).collect();
    let sum = "$nodes.input.x + $nodes.seed.next";
    for last in [
        writer("read", "seen", sum, false),
        json!({"id":"read","name":"read","type":"decisionTableNode","content":{
            "hitPolicy":"first",
            "inputs":[{"id":"x","field":"$nodes.input.x"}],
            "outputs":[{"id":"v","field":"seen"}],
            "rules":[{"_id":"r","x":"< $nodes.seed.next","v":sum}]
        }}),
    ] {
        let loader = Arc::new(MemoryLoader::default());
        loader.add(
            "leaf",
            DecisionContent::Graph(chain(vec![
                writer("seed", "next", "x + 1", true),
                writer("replace", "x", "100", true),
                last,
            ])),
        );
        let graph = Decision::from(chain(vec![map("leaf", "items")]))
            .with_loader(loader)
            .compiled_engine();
        let reference = graph
            .interpreted()
            .evaluate_batch(&rows, Default::default())
            .await;
        for trace in [false, true] {
            let options = EvaluationOptions {
                trace,
                ..Default::default()
            };
            inspect::record_columns();
            let result = graph.evaluate_columns(&input, options).await;
            let log = inspect::columns();
            assert!(result.errors.iter().all(Option::is_none), "{log:?}");
            assert!(
                log.contains(&CallInput {
                    keys: vec!["x".into()],
                    rows: 3
                }),
                "{log:?}"
            );
            assert_eq!(
                log.iter()
                    .filter(|e| **e == Domain("history version fields", 1))
                    .count(),
                2,
                "{log:?}"
            );
            assert!(
                log.contains(&Domain("history projected parents", 3)),
                "{log:?}"
            );
            assert!(
                !log.iter().any(|e| matches!(
                    e,
                    Domain(
                        "history inherited rows"
                            | "history full rows"
                            | "structural receiver materialized",
                        _
                    )
                )),
                "{log:?}"
            );
            if !trace {
                assert!(
                    !log.iter()
                        .any(|e| matches!(e, Domain("record row materialized", _))),
                    "{log:?}"
                );
            }
            let batch = graph.evaluate_batch(&rows, options).await;
            for (i, expected) in reference.iter().enumerate() {
                let expected = expected.as_ref().unwrap().result.to_value();
                let one = graph
                    .evaluate_with_opts(rows[i].deep_clone(), options)
                    .await
                    .unwrap();
                assert_eq!(one.result.to_value(), expected);
                assert_eq!(batch[i].as_ref().unwrap().result.to_value(), expected);
                assert_eq!(result.row(i).to_value(), expected);
            }
            assert_eq!(
                result.row(0).to_value(),
                json!({"out":[{"seen":9},{"seen":17}]})
            );
            if trace {
                let Some(Traced::Columns(trace)) = &result.traces else {
                    panic!("column trace")
                };
                let level = trace.recorded(0);
                let Fact::Items(items) = &level.records[1].fact else {
                    panic!("items")
                };
                let Fact::Sub { level: child, .. } = &items[0] else {
                    panic!("child")
                };
                assert_eq!(
                    child.records[0].output.to_value(),
                    rows[0].to_value()["items"][0]
                );
                assert_eq!(child.records[1].output.to_value()["cold63"], 10);
                assert_eq!(child.records[2].output.to_value()["x"], 100);
                assert_eq!(child.records[3].output.to_value(), json!({"seen":9}));
            }
        }
    }
}

#[tokio::test]
async fn historical_only_demand_reaches_an_inherited_call_and_a_later_patch() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::*};

    let invoke = |key: &str| {
        json!({
            "type":"decisionNode","id":"sub","name":"sub","content":{"key":key}
        })
    };
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "leaf",
        DecisionContent::Graph(chain(vec![writer("calc", "twice", "x * 2", true)])),
    );
    loader.add(
        "middle",
        DecisionContent::Graph(chain(vec![
            invoke("leaf"),
            writer("patched", "x", "0", true),
            writer("erase", "other", "1", false),
            writer(
                "read",
                "seen",
                "$nodes.sub.fee + $nodes.patched.twice",
                false,
            ),
        ])),
    );
    let graph = Decision::from(chain(vec![invoke("middle")]))
        .with_loader(loader)
        .compiled_engine();
    let cols = Columns::new(2)
        .column("x", Column::new(Values::I64(&[3, 9])))
        .column("fee", Column::new(Values::I64(&[5, 7])))
        .column("unused", Column::new(Values::I64(&[99, 100])));
    for trace in [false, true] {
        inspect::record_columns();
        let result = graph
            .evaluate_columns(
                &cols,
                EvaluationOptions {
                    trace,
                    ..Default::default()
                },
            )
            .await;
        let log = inspect::columns();
        assert!(result.errors.iter().all(Option::is_none), "{log:?}");
        let input = CallInput {
            keys: vec!["x".into(), "fee".into()],
            rows: 2,
        };
        assert_eq!(log.iter().filter(|e| **e == input).count(), 2, "{log:?}");
        assert_eq!(result.row(0).to_value(), json!({"seen":11}));
        assert_eq!(result.row(1).to_value(), json!({"seen":25}));
    }
}

#[tokio::test]
async fn static_switch_history_retains_branch_fields_and_presence_per_row() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    let input = Columns::new(4).column("x", Column::new(Values::I64(&[-1, 4, 0, 1])));
    let rows: Vec<_> = (0..4).map(|i| input.row(i)).collect();
    for policy in ["first", "collect"] {
        let graph = Decision::from(connected(
            vec![
                json!({"type":"inputNode","id":"in","name":"input"}),
                json!({"type":"switchNode","id":"sw","name":"sw","content":{
                    "hitPolicy":policy,"statements":[
                        {"id":"a","condition":"$root != null and $nodes.input.x > 0"},
                        {"id":"b","condition":"$nodes.input.x < 2"},
                        {"id":"c","condition":"$nodes.input.x == 4"}
                    ]
                }}),
                writer("A", "a", "x + 1", false),
                writer("B", "b", "x + 2", false),
                writer("C", "c", "x + 3", false),
                writer(
                    "read",
                    "seen",
                    "[$nodes.A.a, $nodes.B.b, $nodes.B != null, $nodes.C != null, $nodes.absent.x, $nodes.B]",
                    false,
                ),
                json!({"type":"outputNode","id":"out","name":"out"}),
            ],
            vec![
                ("in", None, "sw"),
                ("sw", Some("a"), "A"),
                ("sw", Some("b"), "B"),
                ("sw", Some("c"), "C"),
                ("A", None, "read"),
                ("B", None, "read"),
                ("C", None, "read"),
                ("read", None, "out"),
            ],
        ))
        .compiled_engine();
        let reference = graph
            .interpreted()
            .evaluate_batch(&rows, Default::default())
            .await;
        for trace in [true, false] {
            inspect::record_columns();
            let result = graph
                .evaluate_columns(
                    &input,
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            let log = inspect::columns();
            assert!(result.errors.iter().all(Option::is_none), "{log:?}");
            for (i, answer) in reference.iter().enumerate() {
                assert_eq!(
                    result.row(i).to_value(),
                    answer.as_ref().unwrap().result.to_value()
                );
            }
            assert!(
                log.iter()
                    .any(|e| matches!(e, Domain("history version fields", _))),
                "{log:?}"
            );
            assert!(
                log.iter()
                    .any(|e| matches!(e, Domain("history named version rows", _))),
                "{log:?}"
            );
            assert!(
                !log.iter()
                    .any(|e| matches!(e, Domain("history full rows", _))),
                "{log:?}"
            );
        }
    }
}

#[tokio::test]
async fn mapped_collect_root_null_checks_keep_the_binding_without_copying_parent_lists() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};

    let fields = [
        ("t", Column::new(Values::Strs(&["a", "b", "a"]))),
        ("v", Column::new(Values::I64(&[0, 2, 3]))),
    ];
    let item = Column::new(Values::Struct {
        fields: &fields,
        len: 3,
    });
    let native = Columns::new(3).column(
        "items",
        Column::new(Values::List {
            offsets: &[0, 2, 2, 3],
            child: Dictionary::Column(&item),
        }),
    );
    let rows: Vec<_> = (0..3).map(|i| native.row(i)).collect();
    let lists: Vec<_> = rows.iter().map(|row| row.dot("items").unwrap()).collect();
    let flat = Columns::new(3).column("items", Column::new(Values::Any(&lists)));
    for (guard, value, full) in [
        ("$root != null", "'A'", false),
        (
            "(null) != (($root))",
            "$root == null ? 'missing' : 'A'",
            false,
        ),
        (
            "$root != null",
            "len(keys($nodes.input)) > 0 ? 'A' : 'missing'",
            true,
        ),
    ] {
        let table = json!({"type":"decisionTableNode","id":"t","name":"t","content":{
            "hitPolicy":"collect","executionMode":"loop","inputField":"items","outputPath":"out",
            "inputs":[{"id":"key","field":"t"},{"id":"guard"}],
            "outputs":[{"id":"result","field":"r"}],
            "rules":[
                {"_id":"a","key":"'a'","guard":guard,"result":value},
                {"_id":"big","key":"","guard":"v > 1","result":"'big'"},
                {"_id":"all","key":"","guard":"","result":"t + string(v)"}
            ]
        }});
        let graph = Decision::from(chain(vec![table])).compiled_engine();
        let expected = graph
            .interpreted()
            .evaluate_batch(&rows, Default::default())
            .await;
        for trace in [false, true] {
            let options = EvaluationOptions {
                trace,
                ..Default::default()
            };
            let batch = graph.evaluate_batch(&rows, options).await;
            let single = graph
                .evaluate_with_opts(rows[2].clone(), options)
                .await
                .unwrap();
            assert_eq!(
                single.result.to_value(),
                json!({
                    "out":[[{"r":"A"},{"r":"big"},{"r":"a3"}]]
                })
            );
            for input in [&flat, &native] {
                inspect::record_columns();
                let result = graph.evaluate_columns(input, options).await;
                let log = inspect::columns();
                let units = |operation: &str| {
                    log.iter()
                        .filter_map(|event| match event {
                            Domain(name, rows) if *name == operation => Some(*rows),
                            _ => None,
                        })
                        .sum::<usize>()
                };
                assert!(result.errors.iter().all(Option::is_none), "{log:?}");
                assert_eq!(
                    units("history key only"),
                    if full { 0 } else { 3 },
                    "{log:?}"
                );
                assert_eq!(
                    units("history named version rows"),
                    if full { 3 } else { 0 },
                    "{log:?}"
                );
                assert_eq!(units("history full rows"), 0, "{log:?}");
                if !full {
                    assert_eq!(units("history copied slots"), 0, "{log:?}");
                    assert_eq!(units("history complete versions"), 0, "{log:?}");
                } else if std::ptr::eq(input, &flat) {
                    assert!(units("history copied slots") > 0, "{log:?}");
                }
                for (i, row) in expected.iter().enumerate() {
                    let want = row.as_ref().unwrap().result.to_value();
                    assert_eq!(result.row(i).to_value(), want);
                    assert_eq!(batch[i].as_ref().unwrap().result.to_value(), want);
                    assert_eq!(result.trace_json(i).is_some(), trace);
                }
                assert_eq!(result.row(2).to_value(), single.result.to_value());
            }
        }
    }
}

#[tokio::test]
async fn mapped_history_checks_presence_without_copying_unobserved_members() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};

    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "leaf",
        DecisionContent::Graph(chain(vec![
            writer("seed", "o.k", "o.k + 1", true),
            json!({"id":"read","name":"read","type":"expressionNode","content":{
                "expressions":[
                    {"id":"current","key":"current","value":"o.k"},
                    {"id":"prior","key":"prior","value":"$nodes.input.o.k"},
                    {"id":"present","key":"present","value":"$nodes.input != null"}
                ]
            }}),
        ])),
    );
    let graph = Decision::from(chain(vec![map("leaf", "items")]))
        .with_loader(loader)
        .compiled_engine();
    let cold = (0..64).map(|i| format!("unused{i}")).collect::<Vec<_>>();
    let mut fields = vec![("k", Column::new(Values::I64(&[4, 8, 15])))];
    for name in &cold {
        fields.push((name.as_str(), Column::new(Values::I64(&[10, 20, 30]))));
    }
    let item_fields = [(
        "o",
        Column::new(Values::Struct {
            fields: &fields,
            len: 3,
        }),
    )];
    let item = Column::new(Values::Struct {
        fields: &item_fields,
        len: 3,
    });
    let native = Columns::new(3).column(
        "items",
        Column::new(Values::List {
            offsets: &[0, 2, 2, 3],
            child: Dictionary::Column(&item),
        }),
    );
    let lists: Vec<_> = (0..3)
        .map(|row| native.row(row).dot("items").unwrap())
        .collect();
    let flat = Columns::new(3).column("items", Column::new(Values::Any(&lists)));
    let rows: Vec<_> = (0..3).map(|row| native.row(row)).collect();
    let reference = graph
        .interpreted()
        .evaluate_batch(&rows, Default::default())
        .await;
    for input in [&flat, &native, &flat] {
        for trace in [false, true] {
            let options = EvaluationOptions {
                trace,
                ..Default::default()
            };
            inspect::record_columns();
            let result = graph.evaluate_columns(input, options).await;
            let log = inspect::columns();
            assert!(result.errors.iter().all(Option::is_none), "{log:?}");
            assert!(
                log.contains(&Domain("history projected parents", 3)),
                "{log:?}"
            );
            assert!(
                !log.iter().any(|e| matches!(
                    e,
                    Domain(
                        "history copied slots"
                            | "history full rows"
                            | "history inherited rows"
                            | "history detached cells",
                        _
                    )
                )),
                "{log:?}"
            );
            for (row, expected) in reference.iter().enumerate() {
                assert_eq!(
                    result.row(row).to_value(),
                    expected.as_ref().unwrap().result.to_value()
                );
                assert_eq!(result.trace_json(row).is_some(), trace);
            }
        }
    }
}

#[tokio::test]
async fn projected_history_lends_the_original_list_alongside_live_mapped_outputs() {
    use super::columnar::Traced;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};

    let fields = [("v", Column::new(Values::I64(&[3, 5, 7])))];
    let item = Column::new(Values::Struct {
        fields: &fields,
        len: 3,
    });
    let native = Columns::new(2).column(
        "items",
        Column::new(Values::List {
            offsets: &[0, 2, 3],
            child: Dictionary::Column(&item),
        }),
    );
    let rows = [native.row(0), native.row(1)];
    let lists = rows.each_ref().map(|row| row.dot("items").unwrap());
    let flat = Columns::new(2).column("items", Column::new(Values::Any(&lists)));
    for destination in ["items", "result"] {
        let mut each = writer("each", "v", "v + 1", false);
        each["content"]["inputField"] = json!("items");
        each["content"]["executionMode"] = json!("loop");
        each["content"]["outputPath"] = json!(destination);
        let read = json!({"id":"read","name":"read","type":"expressionNode","content":{
            "expressions":[
                {"id":"values","key":"values","value":format!("map({destination}, #.v)")},
                {"id":"rows","key":"rows","value":destination},
                {"id":"original","key":"original","value":"$nodes.input.items[0].v"}
            ]
        }});
        let graph = Decision::from(chain(vec![writer("seed", "seed", "1", true), each, read]))
            .compiled_engine();
        let reference = graph
            .interpreted()
            .evaluate_batch(&rows, Default::default())
            .await;
        for trace in [false, true] {
            let opts = EvaluationOptions {
                trace,
                ..Default::default()
            };
            let batch = graph.evaluate_batch(&rows, opts).await;
            for input in [&flat, &native, &flat] {
                inspect::record_columns();
                let out = graph.evaluate_columns(input, opts).await;
                let log = inspect::columns();
                assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
                assert!(
                    log.contains(&Domain("history projected loans", 2)),
                    "{log:?}"
                );
                assert!(
                    !log.iter().any(|e| matches!(
                        e,
                        Domain("history copied slots" | "history detached cells", _)
                    )),
                    "{log:?}"
                );
                for (i, row) in rows.iter().enumerate() {
                    let expected = reference[i].as_ref().unwrap().result.to_value();
                    let single = graph
                        .evaluate_with_opts(row.deep_clone(), opts)
                        .await
                        .unwrap();
                    assert_eq!(single.result.to_value(), expected);
                    assert_eq!(batch[i].as_ref().unwrap().result.to_value(), expected);
                    assert_eq!(out.row(i).to_value(), expected);
                    assert_eq!(expected["original"], [3, 7][i]);
                }
                let before = out.trace_json(0);
                if trace {
                    let Some(Traced::Columns(trace)) = &out.traces else {
                        panic!("column trace")
                    };
                    let level = trace.recorded(0);
                    assert_eq!(level.records.len(), 5);
                    assert_eq!(level.records[0].output.to_value()["items"][0]["v"], 3);
                    assert_eq!(level.records[2].output.to_value()[destination][0]["v"], 4);
                    assert_eq!(level.records[3].output.to_value(), out.row(0).to_value());
                }
                let values = out.row(0).dot("rows").unwrap().as_array().unwrap();
                values.borrow()[0].dot_insert("v", json!(99).into());
                assert_eq!(out.trace_json(0), before);
                assert_eq!(lists[0].to_value()[0]["v"], 3);
            }
        }
    }
}

#[tokio::test]
async fn sibling_history_snapshots_are_independent_of_each_other_and_live_aliases() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    let read = json!({"id":"read","name":"read","type":"expressionNode","content":{
        "expressions":[
            {"id":"live","key":"live","value":"record"},
            {"id":"mirror","key":"mirror","value":"record"},
            {"id":"prior","key":"prior","value":"$nodes.input.record"},
            {"id":"guard","key":"guard","value":"active ? $nodes.input.record : null"}
        ]
    }});
    let graph = Decision::from(chain(vec![read])).compiled_engine();
    let shared = Variable::from(json!({"v":3}));
    let cells = [shared.clone(), shared.clone()];
    let input = Columns::new(2)
        .column("record", Column::new(Values::Any(&cells)))
        .column(
            "active",
            Column::new(Values::Bool {
                bits: &[1],
                offset: 0,
            }),
        );
    for trace in [false, true] {
        let opts = EvaluationOptions {
            trace,
            ..Default::default()
        };
        inspect::record_columns();
        let out = graph.evaluate_columns(&input, opts).await;
        let log = inspect::columns();
        assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
        assert!(
            log.contains(&Domain("history projected loans", 2)),
            "{log:?}"
        );
        let before = out.trace_json(0);
        let value = out.row(0);
        value.dot("prior").unwrap().dot_insert("v", json!(6).into());
        assert_eq!(value.to_value()["guard"]["v"], 3);
        assert_eq!(value.to_value()["live"]["v"], 3);
        value.dot("live").unwrap().dot_insert("v", json!(9).into());
        assert_eq!(value.to_value()["prior"]["v"], 6);
        assert_eq!(value.to_value()["guard"]["v"], 3);
        assert_eq!(value.to_value()["mirror"]["v"], 9);
        assert_eq!(out.row(1).to_value()["prior"]["v"], 3);
        assert_eq!(shared.to_value()["v"], 3);
        assert_eq!(before, out.trace_json(0));
    }
}

#[tokio::test]
async fn nested_history_does_not_copy_siblings_and_overlapping_reads_keep_the_parent() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::*};

    let large: Vec<_> = (0..256).map(|n| json!({"v":n})).collect();
    let objects: [Variable; 2] = [
        json!({"k":11,"l":large}).into(),
        json!({"k":12,"l":large}).into(),
    ];
    let opaque = Columns::new(2).column("o", Column::new(Values::Any(&objects)));
    let names: Vec<_> = (0..64).map(|n| format!("o.cold{n}")).collect();
    let mut dotted = Columns::new(2);
    for name in &names {
        dotted = dotted.column(name, Column::new(Values::I64(&[800, 900])));
    }
    dotted = dotted.column("o.k", Column::new(Values::I64(&[21, 22])));
    for (source, narrow) in [
        ("$nodes.input.o.k", true),
        ("prior = $nodes.input.o; [prior.k, prior]", false),
        ("[$nodes.input.o.k, $nodes.input.o]", false),
        ("[$nodes.input.o, $nodes.input.o.k]", false),
        (
            "[$nodes.input.o.k, $nodes.input.o, $nodes.input != null]",
            false,
        ),
        (
            "[$nodes.input.o, $nodes.input.o.k, $nodes.input != null]",
            false,
        ),
    ] {
        let graph = Decision::from(chain(vec![
            writer("replace", "v", "1", false),
            writer("read", "seen", source, false),
        ]))
        .compiled_engine();
        for trace in [false, true] {
            for input in [&opaque, &dotted, &opaque] {
                inspect::record_columns();
                let result = graph
                    .evaluate_columns(
                        input,
                        EvaluationOptions {
                            trace,
                            ..Default::default()
                        },
                    )
                    .await;
                let log = inspect::columns();
                assert!(result.errors.iter().all(Option::is_none), "{log:?}");
                if narrow {
                    assert!(
                        log.contains(&Domain("history version fields", 1)),
                        "{log:?}"
                    );
                    assert!(
                        !log.iter().any(|e| matches!(
                            e,
                            Domain(
                                "history copied slots"
                                    | "history full rows"
                                    | "structural receiver materialized",
                                _
                            )
                        )),
                        "{log:?}"
                    );
                } else if std::ptr::eq(input, &opaque) {
                    if source.starts_with("prior =") {
                        // Local writes still require the protected operand.
                        assert!(
                            log.iter().any(|e| matches!(e,
                                Domain("history copied slots", n) if *n >= 512
                            )),
                            "{log:?}"
                        );
                    } else {
                        // The observing array is already a Lane snapshot.
                        assert!(
                            log.contains(&Domain("history projected loans", 2)),
                            "{log:?}"
                        );
                        assert!(
                            !log.iter().any(|e| matches!(
                                e,
                                Domain("history copied slots" | "history detached cells", _)
                            )),
                            "{log:?}"
                        );
                    }
                }
                for row in 0..2 {
                    let original = input.row(row).to_value();
                    let expected = if narrow {
                        original["o"]["k"].clone()
                    } else {
                        let mut seen = vec![original["o"]["k"].clone(), original["o"].clone()];
                        if source.starts_with("[$nodes.input.o,") {
                            seen.reverse();
                        }
                        if source.contains("!= null") {
                            seen.push(json!(true));
                        }
                        Value::Array(seen)
                    };
                    assert_eq!(result.row(row).to_value(), json!({"seen":expected}));
                }
            }
        }
    }
}

#[tokio::test]
async fn nested_mapped_selectors_bind_prior_lists_without_inheriting_history() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};

    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "middle",
        DecisionContent::Graph(chain(vec![
            writer("discard", "v", "1", false),
            map("leaf", "$nodes.input.xs"),
        ])),
    );
    loader.add(
        "leaf",
        DecisionContent::Graph(chain(vec![
            writer("overwrite", "o", "0", false),
            writer("read", "seen", "$nodes.input.o.k", false),
        ])),
    );
    let graph = Decision::from(chain(vec![
        writer("discard", "v", "1", false),
        map("middle", "$nodes.input.items ?? []"),
    ]))
    .with_loader(loader)
    .compiled_engine();
    let items: [Variable; 3] = [
        json!([{"xs":[{"o":{"k":1}},{"o":{"k":2}}]},{"xs":[]}]).into(),
        json!([]).into(),
        json!([{"xs":[{"o":{"k":3}}]}]).into(),
    ];
    let input = Columns::new(3).column("items", Column::new(Values::Any(&items)));
    let rows: Vec<_> = (0..3).map(|i| input.row(i)).collect();
    let reference = graph
        .interpreted()
        .evaluate_batch(&rows, Default::default())
        .await;
    for trace in [false, true] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        inspect::record_columns();
        let result = graph.evaluate_columns(&input, options).await;
        let log = inspect::columns();
        assert!(result.errors.iter().all(Option::is_none), "{log:?}");
        assert!(
            !log.iter()
                .any(|e| matches!(e, Domain("history inherited rows" | "history full rows", _))),
            "{log:?}"
        );
        for (i, expected) in reference.iter().enumerate() {
            assert_eq!(
                result.row(i).to_value(),
                expected.as_ref().unwrap().result.to_value()
            );
        }
        assert_eq!(
            result.row(0).to_value(),
            json!({"out":[{"out":[{"seen":1},{"seen":2}]},{"out":[]}]})
        );
    }
}

#[tokio::test]
async fn indexed_guard_misses_preserve_the_interpreted_reference_across_layouts() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    for hit in ["first", "collect"] {
        let mut rules: Vec<_> = (0..70).map(|i| json!({
            "_id":format!("r{i}"), "guard":"x > 0", "key":format!("'v{i}'"), "out":format!("'r{i}'")
        })).collect();
        rules.push(json!({"_id":"default","guard":"","key":"","out":"$ ?? 'unset'"}));
        let table = json!({"type":"decisionTableNode","id":"rates","name":"rates","content":{
            "hitPolicy":hit,
            "inputs":[{"id":"guard"},{"id":"key","field":"a"}],
            "outputs":[{"id":"out","field":"k"}],
            "rules":rules
        }});
        let graph = Decision::from(chain(vec![table])).compiled_engine();
        let x = Column::new(Values::I64(&[1, 0, 1, 1]));
        let a = Column::new(Values::Strs(&["zz", "q", "v5", "v69"]));
        let inputs = [
            Columns::new(4).column("x", x).column("a", a),
            Columns::new(4)
                .column("a", a)
                .column("other", x)
                .column("x", x),
            Columns::new(4).column("x", x).column("a", x),
            Columns::new(4).column("x", x),
        ];
        for trace in [false, true] {
            for input in inputs.iter().chain(inputs.first()) {
                let rows: Vec<_> = (0..4).map(|row| input.row(row)).collect();
                let options = EvaluationOptions {
                    trace,
                    ..Default::default()
                };
                let expected = graph.interpreted().evaluate_batch(&rows, options).await;
                let batch = graph.evaluate_batch(&rows, options).await;
                inspect::record_columns();
                let out = graph.evaluate_columns(input, options).await;
                let log = inspect::columns();
                assert!(
                    log.contains(&Domain("table prefix selection", 4)),
                    "{log:?}"
                );
                for row in 0..4 {
                    let value = expected[row].as_ref().unwrap().result.to_value();
                    let one = graph
                        .evaluate_with_opts(rows[row].deep_clone(), options)
                        .await
                        .unwrap();
                    assert_eq!(one.result.to_value(), value);
                    assert_eq!(batch[row].as_ref().unwrap().result.to_value(), value);
                    assert!(out.errors[row].is_none());
                    assert_eq!(out.row(row).to_value(), value);
                    assert_eq!(out.trace_json(row).is_some(), trace);
                }
                if hit == "first" {
                    assert_eq!(out.row(1).to_value(), json!({"k":"unset"}));
                }
            }
        }
    }
}

#[tokio::test]
async fn prepared_foreign_fields_follow_the_current_masks_in_output_and_trace() {
    use super::columnar::Traced;
    use zen_expression::lane::{Bits, Decimal128, Float64, Temporal};

    const N: usize = 67;
    const LARGE: u64 = (1u64 << 63) + 9;
    let days: Vec<_> = (0..N).map(|i| [0, 1, i32::MAX, -1][i % 4]).collect();
    let prices: Vec<_> = (0..N)
        .map(|i| [2, i128::from(LARGE), i128::MAX, 7][i % 4])
        .collect();
    let ratios: Vec<_> = (0..N).map(|i| [1.5, 1e16, f64::NAN, 2.25][i % 4]).collect();
    let names = ["daya", "dayb", "amta", "amtb", "flta", "fltb"];
    let read = "[daya ?? '-', dayb ?? '-', amta ?? '-', amtb ?? '-', flta ?? '-', fltb ?? '-']";
    let reference = Decision::from(chain(vec![writer("read", "seen", read, true)])).interpreted();
    let mut graph = reference.compiled_engine();
    graph.compile();
    let shown = |mask: usize, i: usize| match mask {
        0 => i % 4 == 0,
        1 => i % 3 != 0,
        2 => i % 4 != 1,
        _ => true,
    };
    for reverse in [false, true] {
        let d = Temporal::date32(&days);
        let a = Decimal128::new(&prices, 0);
        let f = Float64::new(&ratios);
        let sources = [
            Values::Temporal(&d),
            Values::Decimal128(&a),
            Values::Float64(&f),
        ];
        for (turn, mut masks) in [[0, 3], [1, 2], [3, 0], [2, 1], [0, 3]]
            .into_iter()
            .enumerate()
        {
            if reverse {
                masks.reverse();
            }
            let offsets = [2 + turn, 60 - turn];
            let bits = [0, 1].map(|j| {
                Bits::of(N + offsets[j], |i| {
                    i >= offsets[j] && shown(masks[j], i - offsets[j])
                })
            });
            // Build the oracle from known inputs, independently of Column.
            let rows: Vec<Variable> = (0..N)
                .map(|i| {
                    let values = match i % 4 {
                        0 => [json!("1970-01-01"), json!(2), json!(1.5)],
                        1 => [
                            json!("1970-01-02"),
                            json!(LARGE),
                            json!(10000000000000000i64),
                        ],
                        2 => [Value::Null, Value::Null, Value::Null],
                        _ => [json!("1969-12-31"), json!(7), json!(2.25)],
                    };
                    let mut row = json!({});
                    for (j, name) in names.iter().enumerate() {
                        if shown(masks[j % 2], i) && (i % 4 != 2 || j >= 4) {
                            row[*name] = values[j / 2].clone();
                        }
                    }
                    row.into()
                })
                .collect();
            let expected = reference
                .evaluate_batch(
                    &rows,
                    EvaluationOptions {
                        trace: true,
                        ..Default::default()
                    },
                )
                .await;
            for deferred in [true, false] {
                let mut input = Columns::new(N);
                for k in 0..names.len() {
                    let j = if turn % 2 == 0 {
                        k
                    } else {
                        names.len() - k - 1
                    };
                    let side = j % 2;
                    let source = sources[j / 2];
                    let field = if masks[side] == 3 {
                        Column::new(source)
                    } else {
                        Column::with_validity(source, &bits[side], offsets[side])
                    };
                    input = if deferred {
                        input.deferred(names[j], field)
                    } else {
                        input.column(names[j], field)
                    };
                }
                for trace in [false, true] {
                    let opts = EvaluationOptions {
                        trace,
                        ..Default::default()
                    };
                    let out = graph.evaluate_columns(&input, opts).await;
                    assert!(out.errors.iter().all(Option::is_none), "{:?}", out.errors);
                    let mut text = String::new();
                    out.write_rows(&mut text);
                    assert_eq!(text.lines().count(), N);
                    for (i, line) in text.lines().enumerate() {
                        let want = expected[i].as_ref().unwrap().result.to_value();
                        assert_eq!(out.row(i).to_value(), want, "turn {turn} row {i}");
                        assert_eq!(serde_json::from_str::<Value>(line).unwrap(), want);
                        if trace {
                            let Some(Traced::Columns(batch)) = &out.traces else {
                                panic!("column trace")
                            };
                            let level = batch.recorded(i);
                            assert_eq!(level.records[0].output.to_value(), rows[i].to_value());
                            // A pass-through node can still contain an explicit null
                            // that the final merge into an empty object deletes.
                            let nodes = expected[i]
                                .as_ref()
                                .unwrap()
                                .trace
                                .as_ref()
                                .unwrap()
                                .as_graph()
                                .unwrap();
                            assert_eq!(
                                level.records[1].input.to_value(),
                                nodes["read"].input.to_value()
                            );
                            assert_eq!(
                                level.records[1].output.to_value(),
                                nodes["read"].output.to_value()
                            );
                        } else {
                            assert!(out.trace_json(i).is_none());
                        }
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn native_layered_items_agree_across_graph_date_validation_and_tracing() {
    let details = [
        ("v", Column::new(Values::I64(&[1, 2]))),
        ("v", Column::with_validity(Values::I64(&[9, 8]), &[1], 0)),
    ];
    let fields = [
        (
            "details",
            Column::new(Values::Struct {
                fields: &details,
                len: 2,
            }),
        ),
        (
            "when",
            Column::new(Values::Strs(&["2024-01-01", "2024-02-02"])),
        ),
        (
            "when",
            Column::with_validity(Values::Strs(&["2025-03-03", "unused"]), &[1], 0),
        ),
    ];
    let child = Column::new(Values::Struct {
        fields: &fields,
        len: 2,
    });
    let list = Column::new(Values::List {
        offsets: &[0, 2, 2],
        child: (&child).into(),
    });
    let input = Columns::new(2).column("items", list);
    for declared in [false, true] {
        let mut content = chain(vec![json!({
            "type":"expressionNode","id":"read","name":"read","content":{"expressions":[
                {"id":"s","key":"s","value":"sum(map(items, #.details.v ?? 0))"},
                {"id":"kind","key":"kind","value":"map(items, type(#.when))"},
                {"id":"date","key":"days","value":"map(items, #.when)"}
            ]}
        })]);
        if declared {
            let schema = json!({"type":"object","properties":{"items":{"type":"array","items":{
                "type":"object","properties":{"when":{"type":"string","format":"date"}}
            }}}});
            Arc::make_mut(&mut content).nodes[0] = Arc::new(
                serde_json::from_value(json!({
                    "type":"inputNode","id":"input","name":"input",
                    "content":{"schema":schema.to_string()}
                }))
                .unwrap(),
            );
        }
        let graph = Decision::from(content).compiled_engine();
        let kind = if declared { "date" } else { "string" };
        for trace in [false, true] {
            let opts = EvaluationOptions {
                trace,
                ..Default::default()
            };
            let output = graph.evaluate_columns(&input, opts).await;
            assert!(
                output.errors.iter().all(Option::is_none),
                "{:?}",
                output.errors
            );
            for row in 0..2 {
                let expected = graph
                    .interpreted()
                    .evaluate_with_opts(input.row(row), opts)
                    .await
                    .unwrap()
                    .result
                    .to_value();
                assert_eq!(output.row(row).to_value(), expected);
                if row == 0 {
                    assert_eq!(expected["s"], 11);
                    assert_eq!(expected["kind"], json!([kind, kind]));
                }
                if trace {
                    let doc: Value =
                        serde_json::from_str(&output.trace_json(row).unwrap()).unwrap();
                    assert_eq!(doc["nodes"][1]["results"]["s"], expected["s"]);
                } else {
                    assert!(output.trace_json(row).is_none());
                }
            }
        }
    }
}

async fn singleton_with_date_counts(
    graph: &Decision,
    row: &Variable,
    trace: bool,
    batch: bool,
    inspected: usize,
    converted: usize,
) -> crate::DecisionGraphResponse {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};

    let options = EvaluationOptions {
        trace,
        ..Default::default()
    };
    inspect::record_columns();
    let reply = if batch {
        graph
            .evaluate_batch(std::slice::from_ref(row), options)
            .await
            .remove(0)
    } else {
        graph.evaluate_with_opts(row.clone(), options).await
    };
    let log = inspect::columns();
    let reply = reply.unwrap();
    assert_eq!(reply.trace.is_some(), trace);
    for (name, expected) in [
        ("date source cells inspected", inspected),
        ("source date conversion", converted),
        ("child date conversion", 0),
    ] {
        let count: usize = log
            .iter()
            .filter_map(|event| match event {
                Domain(key, n) if *key == name => Some(*n),
                _ => None,
            })
            .sum();
        assert_eq!(
            count, expected,
            "{name}, batch={batch}, trace={trace}: {log:?}"
        );
    }
    reply
}

#[tokio::test]
async fn singleton_repeated_calls_do_not_probe_scalar_arguments_for_dates() {
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "step",
        DecisionContent::Graph(chain(vec![json!({
            "id":"step","name":"step","type":"expressionNode","content":{"expressions":[
                {"id":"x","key":"x","value":"x * 2 + y"},
                {"id":"y","key":"y","value":"y"}
            ]}
        })])),
    );
    let calls = ["one", "two", "three", "four"]
        .map(|id| json!({"id":id,"name":id,"type":"decisionNode","content":{"key":"step"}}));
    let graph = Decision::from(chain(calls.into()))
        .with_loader(loader)
        .compiled_engine();
    let row = Variable::from(json!({"x":1,"y":2}));
    for trace in [false, true] {
        for batch in [true, false] {
            let reply = singleton_with_date_counts(&graph, &row, trace, batch, 0, 0).await;
            assert_eq!(reply.result.to_value(), json!({"x":46,"y":2}));
        }
    }
}

#[tokio::test]
async fn singleton_date_preparation_depends_on_current_values_before_schema_and_trace() {
    use crate::decision_graph::graph::EvaluationTrace;
    use zen_expression::DateValue;

    for declared in [false, true] {
        let mut content = chain(vec![writer("read", "kind", "type(on)", false)]);
        if declared {
            let schema = json!({"type":"object","properties":{
                "on":{"type":"string","format":"date"}
            }});
            Arc::make_mut(&mut content).nodes[0] = Arc::new(
                serde_json::from_value(json!({
                    "type":"inputNode","id":"input","name":"input",
                    "content":{"schema":schema.to_string()}
                }))
                .unwrap(),
            );
        }
        let graph = Decision::from(content).compiled_engine();
        let kind = if declared { "date" } else { "string" };
        for trace in [false, true] {
            for dynamic in [false, true, false] {
                let row = Variable::from(json!({"on":"2025-03-22","x":1,"active":true}));
                if dynamic {
                    row.dot_insert("on", DateValue::from_text("2025-03-23").unwrap());
                }
                let probes = usize::from(dynamic);
                for batch in [false, true] {
                    let reply =
                        singleton_with_date_counts(&graph, &row, trace, batch, probes, probes)
                            .await;
                    assert_eq!(reply.result.to_value(), json!({"kind":kind}));
                    if trace {
                        let Some(EvaluationTrace::V1(document)) = reply.trace else {
                            panic!("graph trace")
                        };
                        assert_eq!(document.to_value()["nodes"][1]["results"]["kind"], kind);
                    }
                    assert_eq!(DateValue::is(&row.dot("on").unwrap()), dynamic);
                }
            }
        }
    }
}

#[tokio::test]
async fn singleton_date_conversion_keeps_aliases_in_either_field_order() {
    use zen_expression::DateValue;

    let graph = Decision::from(chain(vec![])).compiled_engine();
    let text = "2025-03-22T13:15:00+02:00";
    for first in [false, true] {
        let row = Variable::from(json!({"n":1,"empty":{},"nullable":null}));
        let shared = Variable::from(json!({"v":4}));
        let items = Variable::from_array(vec![shared.clone(), DateValue::from_text(text).unwrap()]);
        if first {
            row.dot_insert("items", items);
            row.dot_insert("alias", shared);
        } else {
            row.dot_insert("alias", shared);
            row.dot_insert("items", items);
        }
        for trace in [false, true] {
            for batch in [false, true] {
                let reply = singleton_with_date_counts(&graph, &row, trace, batch, 2, 1).await;
                let items = reply.result.dot("items").unwrap().as_array().unwrap();
                assert!(matches!(items.borrow()[1], Variable::String(_)));
                assert_eq!(items.borrow()[1].to_value(), text);
                reply.result.dot_insert("alias.v", json!(9).into());
                assert_eq!(items.borrow()[0].to_value(), json!({"v":9}));
                assert_eq!(row.dot("alias.v").unwrap().to_value(), 4);
                let original = row.dot("items").unwrap().as_array().unwrap();
                assert!(DateValue::is(&original.borrow()[1]));
            }
        }
    }
}

#[tokio::test]
async fn graph_entry_and_forwarded_calls_ignore_unreachable_native_dates() {
    use super::columnar::Traced;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    use crate::compiled::trace::collect::Fact;

    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "add",
        DecisionContent::Graph(chain(vec![expression("add", "x + 1")])),
    );
    let call = json!({"id":"call","name":"call","type":"decisionNode","content":{"key":"add"}});
    let graph = Decision::from(chain(vec![call]))
        .with_loader(loader)
        .compiled_engine();
    let cells = [
        json!(1).into(),
        json!(2).into(),
        zen_expression::DateValue::from_text("2025-03-22").unwrap(),
    ];
    let members = [("on", Column::new(Values::Any(&cells)))];
    let records = Column::new(Values::Struct {
        fields: &members,
        len: 3,
    });
    let input = Columns::new(2)
        .column("x", Column::new(Values::I64(&[5, 8])))
        .column(
            "items",
            Column::new(Values::List {
                offsets: &[0, 1, 2],
                child: Dictionary::Any(&cells),
            }),
        )
        .column(
            "coded",
            Column::new(Values::Dict {
                keys: &[0, 0],
                values: Dictionary::Any(&cells),
            }),
        )
        .column(
            "records",
            Column::new(Values::List {
                offsets: &[0, 2, 2],
                child: Dictionary::Column(&records),
            }),
        );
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
        assert!(out.errors.iter().all(Option::is_none), "{log:?}");
        let units = |name: &str| -> usize {
            log.iter()
                .filter_map(|event| match event {
                    Domain(op, n) if *op == name => Some(*n),
                    _ => None,
                })
                .sum()
        };
        assert_eq!(units("external descriptor reused"), 4, "{log:?}");
        assert_eq!(units("date source cells inspected"), 5, "{log:?}");
        assert_eq!(units("date dictionary hits"), 1);
        for operation in [
            "source date conversion",
            "child date conversion",
            "native list materialized",
            "native object materialized",
        ] {
            assert_eq!(units(operation), 0, "{operation}: {log:?}");
        }
        for (row, x) in [6, 9].into_iter().enumerate() {
            assert_eq!(out.row(row).to_value(), json!({"x":x}));
            if trace {
                let Some(Traced::Columns(batch)) = &out.traces else {
                    panic!("column trace")
                };
                let entry = input.row(row).to_value();
                let caller = batch.recorded(row);
                assert_eq!(caller.records[0].output.to_value(), entry);
                let Fact::Sub { level: child, .. } = &caller.records[1].fact else {
                    panic!("child trace")
                };
                assert_eq!(child.records[0].output.to_value(), entry);
            }
        }
    }
}

#[tokio::test]
async fn graph_lengths_keep_clean_list_spans_across_date_replacements() {
    use super::columnar::Traced;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};

    let graph =
        Decision::from(chain(vec![writer("count", "n", "len(items)", false)])).compiled_engine();
    let text = "2025-03-22T13:15:00+02:00";
    for width in [1, 65, 4096] {
        for trace in [false, true] {
            for (coded, dated, visible) in [
                (false, false, true),
                (true, true, true),
                (false, true, false),
                (false, true, true),
                (true, true, false),
                (true, false, true),
            ] {
                let mut cells = vec![Variable::from(json!(7)); width + 1];
                if dated {
                    cells[width] = zen_expression::DateValue::from_text(text).unwrap();
                }
                let small = usize::from(visible);
                let offsets = [0, width as i32, (width + small) as i32];
                let native = Column::new(Values::List {
                    offsets: &offsets,
                    child: Dictionary::Any(&cells),
                });
                let column = if coded {
                    Column::new(Values::Dict {
                        keys: &[1, 0],
                        values: Dictionary::Column(&native),
                    })
                } else {
                    native
                };
                let input = Columns::new(2).column("items", column);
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
                let work = |key: &str| {
                    log.iter()
                        .map(|event| match event {
                            Domain(name, n) if *name == key => *n,
                            _ => 0,
                        })
                        .sum::<usize>()
                };
                let changed = usize::from(dated && visible);
                assert!(out.errors.iter().all(Option::is_none), "{log:?}");
                assert_eq!(work("source date conversion"), changed, "{log:?}");
                assert_eq!(work("date list items converted"), changed, "{log:?}");
                assert_eq!(work("native list materialized"), 0, "{log:?}");
                assert_eq!(work("list items materialized"), 0, "{log:?}");
                assert_eq!(work("woven cells"), 0, "{log:?}");
                assert_eq!(work("Lane length rows"), 2 * changed, "{log:?}");
                let tiny = usize::from(!coded);
                assert_eq!(out.row(tiny).to_value(), json!({"n":small}));
                assert_eq!(out.row(1 - tiny).to_value(), json!({"n":width}));
                if trace && changed != 0 {
                    let Some(Traced::Columns(batch)) = &out.traces else {
                        panic!("column trace")
                    };
                    let level = batch.recorded(tiny);
                    assert_eq!(level.records[0].output.to_value()["items"], json!([text]));
                }
                assert_eq!(zen_expression::DateValue::is(&cells[width]), dated);
            }
        }
    }
}

#[tokio::test]
async fn dated_list_members_use_offsets_for_lengths_and_source_text_for_whole_reads() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};

    let length = Decision::from(chain(vec![writer("size", "n", "len(parent.items)", false)]))
        .compiled_engine();
    let payload = Decision::from(chain(vec![writer("read", "seen", "parent.items", false)]))
        .compiled_engine();
    let text = "2025-03-22T13:15:00+02:00";
    for width in [1usize, 65, 4096] {
        for visible in [false, true] {
            let mut cells = vec![Variable::Bool(true); width + 2];
            let date = zen_expression::DateValue::from_text(text).unwrap();
            cells[width + 1] = date.clone();
            if visible {
                cells[0] = date.clone();
                cells[width - 1] = date;
            }
            let offsets = [0, width as i32, width as i32 + 1];
            let fields = [(
                "items",
                Column::new(Values::List {
                    offsets: &offsets,
                    child: Dictionary::Any(&cells),
                }),
            )];
            let parent = Column::with_validity(
                Values::Struct {
                    fields: &fields,
                    len: 2,
                },
                &[3],
                0,
            );
            let input = Columns::new(3).column(
                "parent",
                Column::new(Values::Dict {
                    keys: &[0, 1, 0],
                    values: (&parent).into(),
                }),
            );
            for trace in [false, true] {
                let opts = EvaluationOptions {
                    trace,
                    ..Default::default()
                };
                inspect::record_columns();
                let sizes = length.evaluate_columns(&input, opts).await;
                let log = inspect::columns();
                assert!(sizes.errors.iter().all(Option::is_none), "{log:?}");
                let units = |name: &str| {
                    log.iter()
                        .map(|event| match event {
                            Domain(op, n) if *op == name => *n,
                            _ => 0,
                        })
                        .sum::<usize>()
                };
                let changed = if visible { 2 } else { 0 };
                assert_eq!(units("source date conversion"), changed, "{log:?}");
                assert_eq!(
                    units("date list items converted"),
                    changed * width.min(2),
                    "{log:?}"
                );
                if !trace {
                    for op in [
                        "native object materialized",
                        "native list materialized",
                        "structural receiver materialized",
                        "list items materialized",
                        "woven cells",
                    ] {
                        assert_eq!(units(op), 0, "{op} {log:?}");
                    }
                }
                let values = payload.evaluate_columns(&input, opts).await;
                assert!(values.errors.iter().all(Option::is_none));
                for row in 0..3 {
                    let n = if row == 1 { 1 } else { width };
                    assert_eq!(sizes.row(row).to_value(), json!({"n":n}));
                    let items = values.row(row).dot("seen").unwrap().as_array().unwrap();
                    let items = items.borrow();
                    assert_eq!(items.len(), n);
                    for (i, item) in items.iter().enumerate() {
                        if visible && row != 1 && (i == 0 || i + 1 == width) {
                            assert!(matches!(item, Variable::String(_)));
                            assert_eq!(item.to_value(), text);
                        } else {
                            assert_eq!(item, &Variable::Bool(true));
                        }
                    }
                }
                assert_eq!(zen_expression::DateValue::is(&cells[0]), visible);
                assert!(zen_expression::DateValue::is(&cells[width + 1]));
            }
        }
    }
}

#[tokio::test]
async fn member_lengths_keep_clean_native_lists_behind_dates_and_parent_codes() {
    use super::columnar::Traced;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    use crate::compiled::trace::collect::Fact;

    let graph = Decision::from(chain(vec![writer("size", "n", "len(parent.items)", false)]))
        .compiled_engine();
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "measure",
        DecisionContent::Graph(chain(vec![writer("size", "n", "len(items)", false)])),
    );
    let call = json!({"id":"call","name":"call","type":"decisionNode","content":{
        "key":"measure","inputField":"parent"
    }});
    let child = Decision::from(chain(vec![call]))
        .with_loader(loader)
        .compiled_engine();
    let text = "2025-03-22T13:15:00+02:00";
    let values = vec![7; 4097];
    let numbers = Column::new(Values::I64(&values));
    let items = Column::new(Values::List {
        offsets: &[0, 4096, 4097],
        child: Dictionary::Column(&numbers),
    });
    let dates = [
        Variable::Null,
        zen_expression::DateValue::from_text(text).unwrap(),
    ];
    for trace in [false, true] {
        for (coded, visible) in [(true, false), (false, true), (true, true), (false, false)] {
            let mask = [if visible { 3 } else { 1 }];
            let when = Column::with_validity(Values::Any(&dates), &mask, 0);
            let mut fields = [("items", items), ("when", when)];
            if visible {
                fields.reverse();
            }
            let parent = Column::with_validity(
                Values::Struct {
                    fields: &fields,
                    len: 2,
                },
                &[3],
                0,
            );
            let column = if coded {
                Column::new(Values::Dict {
                    keys: &[0, 1, 0],
                    values: (&parent).into(),
                })
            } else {
                parent
            };
            let input = Columns::new(column.len()).column("parent", column);
            for (program, nested) in [(&graph, false), (&child, true)] {
                inspect::record_columns();
                let result = program
                    .evaluate_columns(
                        &input,
                        EvaluationOptions {
                            trace,
                            ..Default::default()
                        },
                    )
                    .await;
                let log = inspect::columns();
                assert!(result.errors.iter().all(Option::is_none), "{log:?}");
                let work = |key: &str| {
                    log.iter()
                        .map(|e| match e {
                            Domain(op, n) if *op == key => *n,
                            _ => 0,
                        })
                        .sum::<usize>()
                };
                assert_eq!(
                    work("source date conversion"),
                    usize::from(visible),
                    "{log:?}"
                );
                if !trace {
                    assert_eq!(work("native list materialized"), 0, "{log:?}");
                    assert_eq!(work("native object materialized"), 0, "{log:?}");
                    assert_eq!(work("woven cells"), 0, "{log:?}");
                }
                for row in 0..input.rows {
                    let n = if row == 1 { 1 } else { 4096 };
                    assert_eq!(result.row(row).to_value(), json!({"n":n}));
                    if trace {
                        let Some(Traced::Columns(batch)) = &result.traces else {
                            panic!("column trace")
                        };
                        let record = batch.recorded(row);
                        let entry = record.records[0].output.to_value();
                        assert_eq!(entry["parent"]["items"].as_array().unwrap().len(), n);
                        if row == 1 {
                            assert_eq!(entry["parent"].get("when").is_some(), visible);
                            if visible {
                                assert_eq!(entry["parent"]["when"], text);
                            }
                        }
                        if nested {
                            let Fact::Sub { level, .. } = &record.records[1].fact else {
                                panic!("child trace")
                            };
                            assert_eq!(level.records[0].output.to_value(), entry["parent"]);
                        }
                    }
                }
                assert!(zen_expression::DateValue::is(&dates[1]));
            }
        }
    }
}

#[tokio::test]
async fn changed_parent_dates_keep_same_row_list_payloads_in_direct_and_projected_calls() {
    use super::columnar::Traced;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    use crate::compiled::trace::collect::Fact;

    let direct = Decision::from(chain(vec![writer("size", "n", "len(parent.items)", false)]))
        .compiled_engine();
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "size",
        DecisionContent::Graph(chain(vec![writer("size", "n", "len(items)", false)])),
    );
    let call = json!({"id":"call","name":"call","type":"decisionNode","content":{
        "key":"size","inputField":"parent"
    }});
    let child = Decision::from(chain(vec![call]))
        .with_loader(loader)
        .compiled_engine();
    let inspect_fields = Decision::from(chain(vec![writer(
        "read",
        "seen",
        "[keys(parent), type(parent.when), parent.when]",
        false,
    )]))
    .compiled_engine();
    let text = "2025-03-22T13:15:00+02:00";
    let dates = vec![zen_expression::DateValue::from_text(text).unwrap(); 2];
    let values = vec![7; 4097];
    let numbers = Column::new(Values::I64(&values));
    let items = Column::new(Values::List {
        offsets: &[0, 1, 4097],
        child: (&numbers).into(),
    });
    let tiny = Column::new(Values::List {
        offsets: &[0, 2, 5],
        child: (&numbers).into(),
    });
    let absent = Column::with_validity(numbers.values, &[0], 0);
    let first = Column::new(Values::Any(&dates));
    let nulls = [Variable::Null, Variable::Null];
    let null = Column::with_validity(Values::Any(&nulls), &[2], 0);
    let second_fields = [
        ("items", tiny),
        ("when", Column::with_validity(first.values, &[2], 0)),
        ("when", absent),
    ];
    let second = Column::with_validity(
        Values::Struct {
            fields: &second_fields,
            len: 2,
        },
        &[1],
        0,
    );
    for trace in [false, true] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        for (coded, repeated, late, visible) in [
            (false, false, false, true),
            (false, true, false, true),
            (true, true, true, true),
            (true, true, false, false),
            (false, true, false, false),
            (false, false, true, false),
            (true, false, false, true),
            (false, true, false, true),
        ] {
            let day = if repeated {
                first
            } else {
                Column::with_validity(first.values, &[2], 0)
            };
            let winner = if visible { day } else { null };
            let mut fields = [
                ("when", if late { absent } else { day }),
                ("items", items),
                ("when", if late || !visible { winner } else { absent }),
            ];
            if !repeated {
                fields[0].1 = winner;
                if late {
                    fields.swap(0, 1);
                }
            }
            let fields = &fields[..if repeated { 3 } else { 2 }];
            let parent = Column::with_validity(Values::Struct { fields, len: 2 }, &[3], 0);
            let source = if coded {
                Column::new(Values::Dict {
                    keys: &[0, 1, 1],
                    values: (&parent).into(),
                })
            } else {
                parent
            };
            let mut input = Columns::new(source.len()).column("parent", source);
            if repeated {
                input = input.column("parent", second);
            }
            let changed = if visible { input.rows - 1 } else { 0 };
            for (program, nested) in [(&direct, false), (&child, true)] {
                inspect::record_columns();
                let result = program.evaluate_columns(&input, options).await;
                let log = inspect::columns();
                let work = |key: &str| {
                    log.iter()
                        .map(|event| match event {
                            Domain(op, n) if *op == key => *n,
                            _ => 0,
                        })
                        .sum::<usize>()
                };
                assert!(result.errors.iter().all(Option::is_none), "{log:?}");
                assert_eq!(work("source date conversion"), changed, "{log:?}");
                assert_eq!(work("date receiver rows projected"), changed, "{log:?}");
                assert_eq!(work("child date conversion"), 0, "{log:?}");
                if !trace {
                    for op in [
                        "native object materialized",
                        "native list materialized",
                        "structural receiver materialized",
                        "woven cells",
                        "record aggregate",
                        "list items materialized",
                        "record item objects",
                    ] {
                        assert_eq!(work(op), 0, "{op} {log:?}");
                    }
                }
                for row in 0..input.rows {
                    let n = if row != 0 {
                        4096
                    } else if repeated {
                        2
                    } else {
                        1
                    };
                    assert_eq!(result.row(row).to_value(), json!({"n":n}));
                    if trace {
                        let Some(Traced::Columns(batch)) = &result.traces else {
                            panic!("column trace")
                        };
                        let record = batch.recorded(row);
                        let entry = record.records[0].output.dot("parent").unwrap();
                        assert_eq!(
                            entry
                                .dot("items")
                                .unwrap()
                                .as_array()
                                .unwrap()
                                .borrow()
                                .len(),
                            n
                        );
                        if row == 0 {
                            assert!(entry.dot("when").is_none());
                        } else if visible {
                            assert!(matches!(entry.dot("when"), Some(Variable::String(_))));
                            assert_eq!(entry.dot("when").unwrap().to_value(), text);
                        } else {
                            assert!(matches!(entry.dot("when"), Some(Variable::Null)));
                        }
                        if nested {
                            let Fact::Sub { level, .. } = &record.records[1].fact else {
                                panic!("child trace")
                            };
                            assert_eq!(level.records[0].output.to_string(), entry.to_string());
                        }
                    }
                }
            }
            let seen = inspect_fields.evaluate_columns(&input, options).await;
            assert!(seen.errors.iter().all(Option::is_none), "{:?}", seen.errors);
            let keys = if late {
                json!(["items", "when"])
            } else {
                json!(["when", "items"])
            };
            let expected = if visible {
                json!([keys, "string", text])
            } else {
                json!([keys, "null", null])
            };
            assert_eq!(seen.row(1).to_value()["seen"], expected);
            assert!(zen_expression::DateValue::is(&dates[1]));
        }
    }
}

#[tokio::test]
async fn repeated_public_paths_lend_list_lengths_and_preserve_observed_key_order() {
    use super::columnar::Traced;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    use crate::compiled::trace::collect::Fact;

    let size = Decision::from(chain(vec![writer("size", "n", "len(parent.items)", false)]))
        .compiled_engine();
    let order = Decision::from(chain(vec![writer(
        "keys",
        "seen",
        "[keys($root), keys(parent), parent.tag]",
        false,
    )]))
    .compiled_engine();
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "measure",
        DecisionContent::Graph(chain(vec![writer("size", "n", "len(items)", false)])),
    );
    loader.add(
        "names",
        DecisionContent::Graph(chain(vec![writer("keys", "seen", "keys($root)", false)])),
    );
    let child = |key: &str| {
        let call = json!({"id":"call","name":"call","type":"decisionNode","content":{
            "key":key,"inputField":"parent"
        }});
        Decision::from(chain(vec![call]))
            .with_loader(loader.clone())
            .compiled_engine()
    };
    let measure = child("measure");
    let names = child("names");
    let publish = Decision::from(chain(vec![writer("size", "n", "len(parent.items)", true)]))
        .compiled_engine();
    let values = vec![7; 4097];
    let numbers = Column::new(Values::I64(&values));
    let items = Column::new(Values::List {
        offsets: &[0, 4096, 4097],
        child: (&numbers).into(),
    });
    let replacement = Column::with_validity(
        Values::List {
            offsets: &[0, 0, 2],
            child: (&numbers).into(),
        },
        &[2],
        0,
    );
    let early = Column::with_validity(Values::I64(&[1, 2]), &[2], 0);
    let latest = Column::new(Values::I64(&[9, 8]));
    let marker = Column::new(Values::I64(&[5, 6]));
    let nulls = [Variable::Null, Variable::Null];
    for trace in [false, true] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        for (last, lists) in [
            (latest, false),
            (Column::with_validity(Values::Any(&nulls), &[2], 0), true),
            (Column::with_validity(latest.values, &[1], 0), false),
            (latest, true),
        ] {
            let mut input = Columns::new(2)
                .column("parent.tag", early)
                .column("marker", marker)
                .column("parent.items", items)
                .column("parent.tag", last);
            if lists {
                input = input.column("parent.items", replacement);
            }
            for (program, nested) in [(&size, false), (&measure, true)] {
                inspect::record_columns();
                let result = program.evaluate_columns(&input, options).await;
                let log = inspect::columns();
                assert!(result.errors.iter().all(Option::is_none), "{log:?}");
                assert!(log.contains(&Domain("layered path rows", 2)), "{log:?}");
                if !trace {
                    assert!(
                        !log.iter().any(|e| matches!(
                            e,
                            Domain(
                                "native list materialized"
                                    | "native object materialized"
                                    | "record aggregate"
                                    | "structural receiver materialized"
                                    | "woven cells",
                                _
                            )
                        )),
                        "{log:?}"
                    );
                }
                for (row, n) in [4096, if lists { 2 } else { 1 }].into_iter().enumerate() {
                    assert_eq!(result.row(row).to_value(), json!({"n":n}));
                    if trace {
                        let Some(Traced::Columns(batch)) = &result.traces else {
                            panic!("column trace")
                        };
                        let record = batch.recorded(row);
                        let expected = input.row(row);
                        assert_eq!(record.records[0].output.to_string(), expected.to_string());
                        if nested {
                            let Fact::Sub { level, .. } = &record.records[1].fact else {
                                panic!("child trace")
                            };
                            assert_eq!(
                                level.records[0].output.to_string(),
                                expected.dot("parent").unwrap().to_string()
                            );
                        }
                    }
                }
            }
            let observed = order.evaluate_columns(&input, options).await;
            let called = names.evaluate_columns(&input, options).await;
            let out = publish.evaluate_columns(&input, options).await;
            let mut lines = String::new();
            out.write_rows(&mut lines);
            for (row, line) in lines.lines().enumerate() {
                let expected = input.row(row).to_value();
                let root = if row == 0 {
                    json!(["marker", "parent", "$nodes"])
                } else {
                    json!(["parent", "marker", "$nodes"])
                };
                let members = if row == 1 {
                    json!(["tag", "items"])
                } else if last.valid(0) {
                    json!(["items", "tag"])
                } else {
                    json!(["items"])
                };
                let tag = &expected["parent"]["tag"];
                assert_eq!(
                    observed.row(row).to_value()["seen"],
                    json!([root, members, tag])
                );
                let mut child_keys = members;
                child_keys.as_array_mut().unwrap().push(json!("$nodes"));
                assert_eq!(called.row(row).to_value()["seen"], child_keys);
                let actual = out.row(row).to_value();
                assert_eq!(actual["parent"], expected["parent"]);
                assert_eq!(serde_json::from_str::<Value>(line).unwrap(), actual);
            }
            assert_eq!(lines.lines().count(), 2);
        }
    }
}

#[tokio::test]
async fn layered_member_lengths_borrow_only_winning_lists_across_calls() {
    use super::columnar::Traced;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    use crate::compiled::trace::collect::Fact;

    let graph = Decision::from(chain(vec![writer("size", "n", "len(parent.items)", false)]))
        .compiled_engine();
    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "measure",
        DecisionContent::Graph(chain(vec![writer("size", "n", "len(items)", false)])),
    );
    let call = json!({"id":"call","name":"call","type":"decisionNode","content":{
        "key":"measure","inputField":"parent"
    }});
    let child = Decision::from(chain(vec![call]))
        .with_loader(loader)
        .compiled_engine();
    let text = "2025-03-22T13:15:00+02:00";
    let dates = [
        Variable::Null,
        zen_expression::DateValue::from_text(text).unwrap(),
    ];
    let values = vec![7; 4097];
    let mut cells = vec![Variable::Null; 4097];
    cells[4096] = dates[1].clone();
    let numbers = Column::new(Values::I64(&values));
    let scalar = Column::new(Values::I64(&[1, 2]));
    let list = |child| Values::List {
        offsets: &[0, 4096, 4097],
        child,
    };
    let items = Column::new(list(Dictionary::Column(&numbers)));
    let dated = Column::new(list(Dictionary::Any(&cells)));
    let replacements = Column::with_validity(
        Values::List {
            offsets: &[0, 0, 2],
            child: Dictionary::Column(&numbers),
        },
        &[2],
        0,
    );
    let nulls = [Variable::Null, Variable::Null];
    let null = Column::with_validity(Values::Any(&nulls), &[2], 0);
    for trace in [false, true] {
        for coded in [true, false] {
            for opaque in [true, false] {
                let date = Column::new(Values::Any(&dates));
                let absent = Column::with_validity(scalar.values, &[0], 0);
                let later = Column::with_validity(scalar.values, &[2], 0);
                for (first, base, last, size, when) in [
                    (date, items, ("when", later), 1, json!(2)),
                    (date, items, ("when", absent), 1, json!(text)),
                    (date, items, ("when", null), 1, json!(null)),
                    (scalar, dated, ("items", replacements), 2, json!(2)),
                ] {
                    let fields = [("when", first), ("items", base), last];
                    let values = Values::Struct {
                        fields: &fields,
                        len: 2,
                    };
                    let parent = if opaque {
                        Column::with_validity(values, &[3], 0)
                    } else {
                        Column::new(values)
                    };
                    let column = if coded {
                        Column::new(Values::Dict {
                            keys: &[0, 1, 0],
                            values: (&parent).into(),
                        })
                    } else {
                        parent
                    };
                    let input = Columns::new(column.len()).column("parent", column);
                    for (program, nested) in [(&graph, false), (&child, true)] {
                        inspect::record_columns();
                        let result = program
                            .evaluate_columns(
                                &input,
                                EvaluationOptions {
                                    trace,
                                    ..Default::default()
                                },
                            )
                            .await;
                        let log = inspect::columns();
                        assert!(result.errors.iter().all(Option::is_none), "{log:?}");
                        let work = |key: &str| {
                            log.iter()
                                .map(|e| match e {
                                    Domain(op, n) if *op == key => *n,
                                    _ => 0,
                                })
                                .sum::<usize>()
                        };
                        assert_eq!(work("duplicate member source rows"), 0, "{log:?}");
                        assert_eq!(work("layered parent rows"), input.rows, "{log:?}");
                        assert_eq!(
                            work("source date conversion"),
                            usize::from(when.is_string()),
                            "{log:?}"
                        );
                        if !trace {
                            for op in [
                                "native list materialized",
                                "native object materialized",
                                "structural receiver materialized",
                                "woven cells",
                            ] {
                                assert_eq!(work(op), 0, "{op} {log:?}");
                            }
                        }
                        for row in 0..input.rows {
                            let n = if row == 1 { size } else { 4096 };
                            assert_eq!(result.row(row).to_value(), json!({"n":n}));
                            if trace {
                                let Some(Traced::Columns(batch)) = &result.traces else {
                                    panic!("column trace")
                                };
                                let record = batch.recorded(row);
                                let entry = record.records[0].output.to_value();
                                assert_eq!(entry["parent"]["items"].as_array().unwrap().len(), n);
                                if row == 1 {
                                    assert_eq!(entry["parent"].get("when"), Some(&when));
                                }
                                if nested {
                                    let Fact::Sub { level, .. } = &record.records[1].fact else {
                                        panic!("child trace")
                                    };
                                    assert_eq!(level.records[0].output.to_value(), entry["parent"]);
                                }
                            }
                        }
                        assert!(zen_expression::DateValue::is(&dates[1]));
                        assert!(zen_expression::DateValue::is(&cells[4096]));
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn graph_history_and_child_traces_restore_only_visible_date_spelling() {
    use super::columnar::Traced;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    use crate::compiled::trace::collect::Fact;

    let loader = Arc::new(MemoryLoader::default());
    loader.add(
        "history",
        DecisionContent::Graph(chain(vec![writer("copy", "seen", "$nodes.input", false)])),
    );
    let call = json!({"id":"call","name":"call","type":"decisionNode","content":{"key":"history"}});
    let graph = Decision::from(chain(vec![call]))
        .with_loader(loader)
        .compiled_engine();
    let text = "2025-03-22T13:15:00+02:00";
    let cells = [
        zen_expression::DateValue::from_text(text).unwrap(),
        Variable::Null,
        zen_expression::DateValue::from_text("2025-03-23").unwrap(),
    ];
    let input = Columns::new(3)
        .column(
            "items",
            Column::with_validity(
                Values::List {
                    offsets: &[0, 1, 2, 3],
                    child: Dictionary::Any(&cells),
                },
                &[0b0110],
                1,
            ),
        )
        .column(
            "day",
            Column::with_validity(
                Values::Dict {
                    keys: &[0, -1, 2],
                    values: Dictionary::Any(&cells),
                },
                &[0b011],
                0,
            ),
        )
        .column("x", Column::new(Values::I64(&[1, 2, 3])));
    let expected = [
        json!({"x":1,"items":[text],"day":text}),
        json!({"x":2,"items":[null],"day":null}),
        json!({"x":3}),
    ];
    let rows: Vec<_> = (0..input.rows).map(|row| input.row(row)).collect();
    for trace in [false, true] {
        let options = EvaluationOptions {
            trace,
            ..Default::default()
        };
        inspect::record_columns();
        let out = graph.evaluate_columns(&input, options).await;
        let log = inspect::columns();
        assert!(out.errors.iter().all(Option::is_none), "{log:?}");
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("source date conversion", 1))
                .count(),
            2,
            "{log:?}"
        );
        assert!(!log
            .iter()
            .any(|e| matches!(e, Domain("child date conversion", _))));
        let batch = graph.evaluate_batch(&rows, options).await;
        for (row, value) in expected.iter().enumerate() {
            let actual = out.row(row);
            let single = graph
                .evaluate_with_opts(rows[row].clone(), options)
                .await
                .unwrap();
            assert_eq!(&actual.to_value()["seen"], value);
            assert_eq!(single.result.to_value(), actual.to_value());
            assert_eq!(
                batch[row].as_ref().unwrap().result.to_value(),
                actual.to_value()
            );
            if row == 0 {
                assert!(matches!(actual.dot("seen.day"), Some(Variable::String(_))));
            }
            if trace {
                let Some(Traced::Columns(batch)) = &out.traces else {
                    panic!("column trace")
                };
                let caller = batch.recorded(row);
                let call = &caller.records[1];
                let Fact::Sub { level: child, .. } = &call.fact else {
                    panic!("child trace")
                };
                assert_eq!(&caller.records[0].output.to_value(), value);
                assert_eq!(&child.records[0].output.to_value(), value);
                // An escaping snapshot may carry private parent history
                // until publication. Check each visible key, including null.
                for event in [&child.records[1], call] {
                    let saved = event.output.to_value();
                    for key in ["x", "items", "day"] {
                        assert_eq!(saved["seen"].get(key), value.get(key));
                    }
                }
            }
        }
        assert!(zen_expression::DateValue::is(&cells[0]));
        assert!(zen_expression::DateValue::is(&cells[2]));
    }
}
