//! Test-only choices of physical execution. Never a public engine mode.
//! Keep tests on a single thread while polling the evaluation future.
use std::cell::Cell;

#[derive(Clone, Copy, Default)]
pub(super) struct Controls {
    pub separate_blocks: bool,
    pub adjacent_only: bool,
    pub row_loops: bool,
    pub row_children: bool,
    pub batch_layout: bool,
    pub dense_writes: bool,
}

thread_local! {
    static CURRENT: Cell<Controls> = const { Cell::new(Controls {
        separate_blocks: false, adjacent_only: false, row_loops: false,
        row_children: false, batch_layout: false, dense_writes: false,
    }) };
}

impl Controls {
    pub fn get() -> Self {
        CURRENT.get()
    }

    pub fn run<T>(self, run: impl FnOnce() -> T) -> T {
        struct Restore(Controls);
        impl Drop for Restore {
            fn drop(&mut self) {
                CURRENT.set(self.0);
            }
        }
        let _restore = Restore(CURRENT.replace(self));
        run()
    }
}

#[test]
fn derived_members_observe_the_same_commit_in_every_schedule() {
    use crate::compiled::shred::Shredder;
    use crate::policy::PolicyWorkspace;
    use crate::{EngineVersion, EvaluationOptions};
    use serde_json::json;
    use std::sync::Arc;
    use zen_expression::Variable;

    let expr = |key: &str, value: &str| {
        json!({
            "id": key, "type": "expression", "props": {"data":{"key":key,"value":value}}
        })
    };
    let mut workspace = PolicyWorkspace::new().with_version(EngineVersion::V2);
    let path: Arc<str> = Arc::from("basket");
    workspace.set_policy("basket", serde_json::from_value(json!({
        "imports": [], "blocks": [
            {"id":"model","type":"dataModel","props":{"data":{"name":"item","scope":"entity","properties":[
                {"id":"price","name":"price","type":"number"},
                {"id":"active","name":"active","type":"boolean"}
            ]}}},
            {"id":"global","type":"dataModel","props":{"data":{"name":"data","scope":"global","properties":[
                {"id":"items","name":"items","type":"relationship","target":"item","array":true}
            ]}}},
            expr("picked", "filter(items, #.active)"),
            expr("item.cost", "item.price * 3"),
            expr("total", "sum(map(picked, #.cost ?? 0))"),
            expr("first", "picked[0].cost ?? 0")
        ]
    })).unwrap());
    let goals = [Arc::from("total"), Arc::from("first")];
    let inputs: Vec<_> = (0..65)
        .map(|i| {
            Variable::from(json!({"items":[
                {"price":11,"active":false,"cost":101},
                {"price":i,"active":true,"cost":100}
            ]}))
        })
        .collect();
    let built = Shredder::rows(&inputs);
    let columns = built.columns();
    let original: Vec<_> = (0..columns.rows)
        .map(|i| columns.row(i).to_value())
        .collect();
    for settings in [
        Controls {
            separate_blocks: true,
            ..Default::default()
        },
        Controls {
            adjacent_only: true,
            ..Default::default()
        },
        Controls::default(),
    ] {
        settings.run(|| {
            for trace in [false, true] {
                let options = EvaluationOptions {
                    trace,
                    ..Default::default()
                };
                let out = workspace
                    .evaluate_columns_pinned(&path, &goals, &columns, &options)
                    .unwrap();
                for (i, before) in original.iter().enumerate() {
                    assert!(out.errors.get(i).and_then(Option::as_ref).is_none());
                    let result = out.row(i).to_value();
                    assert_eq!(result["total"], json!(i * 3));
                    assert_eq!(result["first"], json!(i * 3));
                    assert_eq!(columns.row(i).to_value(), *before);
                }
                if trace {
                    assert!(out.trace_json(64).is_some());
                }
            }
        });
    }
}

#[test]
fn nested_graphs_keep_their_rows_across_physical_paths() {
    use crate::loader::MemoryLoader;
    use crate::model::{DecisionContent, GraphContent};
    use crate::{Decision, EngineVersion, EvaluationOptions, Variable};
    use serde_json::{json, Value};
    use std::sync::Arc;

    let graph = |node: Value| -> GraphContent {
        serde_json::from_value(json!({
            "nodes":[{"id":"in","name":"in","type":"inputNode"},node,{"id":"out","name":"out","type":"outputNode"}],
            "edges":[
                {"id":"left","type":"edge","sourceId":"in","targetId":"op"},
                {"id":"right","type":"edge","sourceId":"op","targetId":"out"}
            ]
        })).unwrap()
    };
    let child = graph(
        json!({"id":"op","name":"op","type":"expressionNode","content":{
            "executionMode":"loop","inputField":"items","outputPath":"mapped",
            "expressions":[{"id":"cost","key":"total","value":"qty * 3"}]
        }}),
    );
    let loader = MemoryLoader::default();
    loader.add("lines", DecisionContent::Graph(Arc::new(child)));
    let parent =
        graph(json!({"id":"op","name":"op","type":"decisionNode","content":{"key":"lines"}}));
    let decision = Decision::from(Arc::new(parent))
        .with_loader(Arc::new(loader))
        .with_version(EngineVersion::V2);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for size in [1, 63, 64, 65] {
        let mut input = Vec::new();
        let mut expected = Vec::new();
        for row in 0..size {
            let items = if row % 4 == 2 {
                vec![]
            } else {
                vec![row, 0, row]
            };
            let raw: Vec<_> = items.iter().map(|qty| json!({"qty":qty})).collect();
            let mapped: Vec<_> = items.iter().map(|qty| json!({"total":qty*3})).collect();
            input.push(Variable::from(json!({"items":raw})));
            expected.push(json!({"mapped":mapped}));
        }
        for settings in [
            Controls::default(),
            Controls {
                row_loops: true,
                ..Default::default()
            },
            Controls {
                row_children: true,
                batch_layout: true,
                ..Default::default()
            },
        ] {
            settings.run(|| {
                for trace in [false, true] {
                    let options = EvaluationOptions {
                        trace,
                        ..Default::default()
                    };
                    let results = runtime.block_on(decision.evaluate_batch(&input, options));
                    assert_eq!(results.len(), size);
                    for (row, response) in results.into_iter().enumerate() {
                        let response = response.unwrap();
                        assert_eq!(response.result.to_value(), expected[row], "row {row}");
                        assert_eq!(response.trace.is_some(), trace);
                    }
                }
            });
        }
    }
}
