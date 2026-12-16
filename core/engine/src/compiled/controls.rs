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
            expr("total", "sum(map(picked, #.cost ?? 0))")
        ]
    })).unwrap());
    let goals = [Arc::from("total")];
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
                    assert_eq!(out.row(i).to_value()["total"], json!(i * 3));
                    assert_eq!(columns.row(i).to_value(), *before);
                }
                if trace {
                    assert!(out.trace_json(64).is_some());
                }
            }
        });
    }
}
