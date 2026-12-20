//! Compare the physical plans supplied to the production entry points.
//! Assert the complete linked instructions before comparing shared operands.
//! Site identities are local, but the slot, fusion and diagnostic contracts
//! are part of the physical plan and must survive the comparison.
use super::composition::chain;
use super::runtime::{
    inspect::{
        self, CellShape, FunctionShape, Input, InstructionShape, Lane, Operands, Operation,
        Physical, Select, TableShape,
    },
    lookup::Mode,
    Edge, Id, Map, Publish, Site, Slot, Write,
};
use crate::workspace::{EvaluateRequest, Workspace};
use crate::{Decision, EvaluationOptions};
use serde_json::{json, Value};
use zen_expression::lane::{LaneProgram, Op as LaneOp, Region, Wire};
use zen_expression::{
    ExpressionKind::{self, Standard, Unary},
    Variable,
};

fn expr(key: &str, value: &str) -> Value {
    json!({"type":"expression","id":key,"props":{"data":{"key":key,"value":value}}})
}
fn node(key: &str, value: &str) -> Value {
    json!({"type":"expressionNode","id":key,"name":key,"content":{"passThrough":true,
        "expressions":[{"id":key,"key":key,"value":value}]}})
}
fn model(name: &str, properties: Value) -> Value {
    json!({"id":name,"type":"dataModel","props":{"data":{"name":name,"scope":"entity","properties":properties}}})
}

fn observed() -> Physical {
    let mut plans = inspect::plans();
    assert_eq!(plans.len(), 1, "one linked invocation per entry");
    plans.pop().unwrap()
}

fn policy(docs: Vec<(&str, Value)>, input: Value, trace: bool) -> (Physical, Value) {
    let mut ws = Workspace::new().compiled_engine();
    for (name, doc) in docs {
        ws.set_policy(name, serde_json::from_value(doc).unwrap());
    }
    inspect::capture();
    let r = ws
        .evaluate(&EvaluateRequest {
            policy_path: "main".into(),
            goals: vec![],
            input: input.into(),
            trace,
        })
        .unwrap();
    (observed(), r.output.to_value())
}
async fn graph(nodes: Vec<Value>, input: Value, trace: bool) -> (Physical, Value) {
    let d = Decision::from(chain(nodes)).compiled_engine();
    inspect::capture();
    let out = d
        .evaluate_batch(
            &[Variable::from(input)],
            EvaluationOptions {
                trace,
                ..Default::default()
            },
        )
        .await;
    let result = out.into_iter().next().unwrap().unwrap().result;
    (observed(), result.to_value())
}
// Build expectations independently of both lowerers and the linker. The
// graph has two boundary nodes and one final join. Policy writes are in place.
fn operation(site: Option<Site>, src: Input, dst: Slot, operands: Operands) -> Operation {
    Operation {
        observe: None,
        site,
        src,
        dst,
        operands,
        select: None,
        map: None,
        ordered: false,
        barrier: false,
        publish: Publish::default(),
        needs: vec![],
        gate: None,
        context: None,
        remember: None,
        remember_arms: vec![],
        history: false,
        inherit: false,
        terminal: false,
        fork: false,
        selected_records: Default::default(),
        fork_records: Default::default(),
        retain: vec![],
        expose: vec![],
    }
}

fn assign(site: Site, operands: Operands, observed: &[&str]) -> Operation {
    let mut op = operation(Some(site), Input::Slot(Slot::INPUT), Slot::INPUT, operands);
    op.publish.mode = Write::Assign;
    op.observe = Some(observed.iter().copied().map(Into::into).collect());
    op
}

fn patch(src: Slot, dst: Slot, operands: Operands) -> Operation {
    let mut op = operation(
        Some(Site(src.0)),
        Input::Join(vec![Edge::from(src)]),
        dst,
        operands,
    );
    op.publish.mode = Write::Patch;
    op
}

fn instruction(step: Operation, retire: &[Slot]) -> InstructionShape {
    InstructionShape {
        step,
        stages: vec![],
        retire: retire.to_vec(),
        reuse: None,
        cache: false,
    }
}

fn single_body(
    mutable: bool,
    repeatable: bool,
    result: Slot,
    code: Vec<InstructionShape>,
) -> Physical {
    Physical {
        entry: Id::ROOT,
        mutable,
        functions: vec![FunctionShape {
            code,
            result,
            slots: result.0 + 1,
            repeatable,
            barrier: false,
            receivers: vec![],
            routed: false,
        }],
    }
}

fn graph_plan(last: Slot, repeatable: bool, mut code: Vec<InstructionShape>) -> Physical {
    let mut input = operation(
        Some(Site(0)),
        Input::Slot(Slot::INPUT),
        Slot(1),
        Operands::Copy,
    );
    input.inherit = true;
    code.insert(0, instruction(input, &[Slot::INPUT]));
    let terminal = Slot(last.0 + 1);
    let result = Slot(last.0 + 2);
    let mut output = operation(
        Some(Site(last.0)),
        Input::Join(vec![Edge::from(last)]),
        terminal,
        Operands::Copy,
    );
    output.terminal = true;
    code.push(instruction(output, &[last]));
    let ending = operation(
        None,
        Input::Ending(vec![Edge::from(terminal)]),
        result,
        Operands::Copy,
    );
    code.push(instruction(ending, &[terminal]));
    single_body(false, repeatable, result, code)
}

fn compute(output: &str, source: &str) -> Operands {
    let p = LaneProgram::located(source, Standard, 1).unwrap();
    Operands::Compute(inspect::lane(&p, &[output.into()]))
}

// Specify the input wire and the forwarded result explicitly. Retaining the
// two source stages alone cannot show that the fused code has this dependency.
fn account_kernel(first: &str, second: &str) -> Operands {
    let first = LaneProgram::located(first, Standard, 1).unwrap();
    let second = LaneProgram::located(second, Standard, 2).unwrap();
    let mut region = Region::default();
    region.embed(
        "",
        &first,
        0,
        vec![("account.x".into(), Wire::Column("account.x".into()))],
    );
    region.embed(
        "",
        &second,
        0,
        vec![("account.first".into(), Wire::Stage(0))],
    );
    let fused = region.observed().unwrap();
    assert_eq!(fused.program().output_count(), 2);
    let kernel = inspect::lane(&fused, &["account.first".into(), "account.final".into()]);
    assert_eq!(kernel.effects.len(), 2);
    Operands::Compute(kernel)
}

#[tokio::test]
async fn account_and_two_imports_share_a_region_with_the_graph() {
    // Dynamic addition can only succeed with a scalar result.
    assert_account_region("account.x * 2", "account.first + 3", json!(11), None).await;
    // The null test borrows x. Forwarding the resulting list shares first.
    assert_account_region(
        "[account.x != null]",
        "account.first",
        json!([true]),
        Some("account.first"),
    )
    .await;
}

async fn assert_account_region(
    first_source: &str,
    second_source: &str,
    expected_final: Value,
    retained: Option<&str>,
) {
    for trace in [false, true] {
        let input = json!({"account":{"x":4}});
        let schema = model("account", json!([{"id":"x","name":"x","type":"number"}]));
        let a = ("account.first", first_source);
        let b = ("account.final", second_source);
        let (direct, expected) = policy(
            vec![(
                "main",
                json!({"blocks":[schema,expr(a.0,a.1),expr(b.0,b.1)]}),
            )],
            input.clone(),
            trace,
        );
        let (imports, actual) = policy(
            vec![
                ("lib", json!({"blocks":[schema,expr(a.0,a.1)]})),
                ("middle", json!({"imports":["lib"],"blocks":[]})),
                (
                    "main",
                    json!({"imports":["middle"],"blocks":[expr(b.0,b.1)]}),
                ),
            ],
            input.clone(),
            trace,
        );
        let (graph, result) = graph(vec![node(a.0, a.1), node(b.0, b.1)], input, trace).await;
        assert_eq!(expected["account"]["final"], expected_final);
        assert_eq!(actual, expected);
        assert_eq!(result, expected);
        assert_eq!(
            direct, imports,
            "source location cannot change the linked plan"
        );
        let kernel = account_kernel(a.1, b.1);
        let first = compute(a.0, a.1);
        let second = compute(b.0, b.1);
        let mut policy_op = instruction(assign(Site(0), kernel.clone(), &["account.x"]), &[]);
        policy_op.stages = vec![
            assign(Site(0), first.clone(), &["account.x"]),
            assign(Site(1), second.clone(), &["account.first"]),
        ];
        if let Some(field) = retained {
            policy_op.stages[1].retain_shared(field);
            policy_op.step.retain_shared(field);
        }
        assert_eq!(
            direct,
            single_body(true, true, Slot::INPUT, vec![policy_op])
        );

        let mut graph_op = instruction(patch(Slot(1), Slot(3), kernel), &[Slot(1), Slot(2)]);
        graph_op.stages = vec![
            patch(Slot(1), Slot(2), first),
            patch(Slot(2), Slot(3), second),
        ];
        if let Some(field) = retained {
            graph_op.stages[1].retain_shared(field);
            graph_op.step.retain_shared(field);
        }
        assert_eq!(graph, graph_plan(Slot(3), true, vec![graph_op]));
        assert_eq!(
            direct.functions[0].code[0].step.operands,
            graph.functions[0].code[1].step.operands
        );
    }
}

// Both original kernels have already been checked, including the exact
// path of each load. Rebase only the named member's loads and destination.
fn relative_member(op: &Operands) -> Operands {
    let Operands::Compute(mut lane) = op.clone() else {
        panic!("missing item kernel")
    };
    let code = &mut lane.code.0;
    for key in code
        .keys
        .iter_mut()
        .chain(code.site_keys.iter_mut().flatten())
    {
        *key = key.strip_prefix("line.").unwrap().to_owned();
    }
    for key in &mut lane.outputs {
        *key = key.strip_prefix("line.").unwrap().into();
    }
    for step in &mut code.steps {
        if let LaneOp::Path { dst, site, .. } = &step.op {
            let key = code.site_keys[*site as usize].as_deref().unwrap().into();
            step.op = LaneOp::Env {
                dst: *dst,
                site: *site,
                key,
            };
        }
    }
    Operands::Compute(lane)
}

#[tokio::test]
async fn equivalent_order_members_bind_the_same_item_operands() {
    let input = json!({"order":{"lines":[{"qty":2,"price":7},{"qty":1,"price":4}]}});
    let order = model(
        "order",
        json!([{"id":"lines","name":"lines","type":"relationship","target":"line","array":true}]),
    );
    let line = model(
        "line",
        json!([{"id":"qty","name":"qty","type":"number"},{"id":"price","name":"price","type":"number"}]),
    );
    let sum = "sum(map(order.lines, #.amount))";
    let doc = json!({"blocks":[order, line,
        expr("line.amount", "line.qty * line.price"), expr("order.sum", sum)]});
    let mut mul = node("amount", "qty * price");
    mul["content"]["executionMode"] = json!("loop");
    mul["content"]["inputField"] = json!("order.lines");
    mul["content"]["outputPath"] = json!("order.lines");

    let mut named = assign(
        Site(0),
        compute("line.amount", "line.qty * line.price"),
        &["line.price", "line.qty"],
    );
    named.map = Some(Map {
        name: Some("line".into()),
        path: "order.lines".into(),
        // Neither the item calculation nor its trace reads line.order.
        owner: None,
        singleton: true,
    });
    let mut projected = patch(Slot(1), Slot(2), compute("amount", "qty * price"));
    let path = LaneProgram::located("order.lines", Standard, 1).unwrap();
    projected.select = Some(Select::Path(inspect::lane(&path, &[])));
    projected.map = Some(Map::default());
    projected.publish.path = Some("order.lines".into());
    let aggregate = compute("order.sum", sum);
    let policy_plan = single_body(
        true,
        false,
        Slot::INPUT,
        vec![
            instruction(named, &[]),
            instruction(assign(Site(1), aggregate.clone(), &["order.lines"]), &[]),
        ],
    );
    let graph_expected = graph_plan(
        Slot(3),
        false,
        vec![
            instruction(projected, &[Slot(1)]),
            instruction(patch(Slot(2), Slot(3), aggregate), &[Slot(2)]),
        ],
    );
    for trace in [false, true] {
        let (p, policy_out) = policy(vec![("main", doc.clone())], input.clone(), trace);
        let (g, graph_out) = graph(
            vec![mul.clone(), node("order.sum", sum)],
            input.clone(),
            trace,
        )
        .await;
        assert_eq!(policy_out["order"]["sum"], 18);
        assert_eq!(graph_out, policy_out);
        assert_eq!(p, policy_plan);
        assert_eq!(g, graph_expected);
        let (member, looped) = (&p.functions[0].code, &g.functions[0].code);
        assert_eq!(
            relative_member(&member[0].step.operands),
            looped[1].step.operands
        );
        assert_eq!(member[1].step.operands, looped[2].step.operands);
    }
}

#[test]
fn nested_closure_comparison_ignores_ids_and_checks_body_instructions() {
    fn nested(source: &str, label: u64) -> Lane {
        let p = LaneProgram::located(source, Standard, label).unwrap();
        let lane = inspect::lane(&p, &[]);
        assert!(lane
            .code
            .0
            .steps
            .iter()
            .any(|s| matches!(&s.op, LaneOp::Closure(c)
            if c.body.steps.iter().any(|inner| matches!(&inner.op, LaneOp::Closure(_))))));
        lane
    }
    let add = nested("map(groups, map(#.items, #.x + 1))", 1);
    assert_eq!(add, nested("map(groups, map(#.items, #.x + 1))", 2));
    let subtract = nested("map(groups, map(#.items, #.x - 1))", 1);
    assert_eq!(add.effects, subtract.effects);
    assert_ne!(add.code, subtract.code);
}

fn cell(stage: usize, source: &str, kind: ExpressionKind) -> Option<CellShape> {
    let p = LaneProgram::located(source, kind, 1).unwrap();
    Some(CellShape {
        stage,
        program: Some(inspect::lane(&p, &[])),
    })
}

fn rates(mode: Mode, fallback_stage: usize) -> Operands {
    Operands::Lookup(TableShape {
        reassign: Vec::new(),
        independent: mode == Mode::First,
        first: if mode == Mode::Ordered {
            vec![0]
        } else {
            Vec::new()
        },
        mode,
        inputs: vec![cell(0, "order.total", Standard)],
        outputs: vec![("order.rate".into(), false)],
        rules: vec![
            (
                vec![cell(1, ">= 10", Unary)],
                vec![cell(2, "order.total / 60", Standard)],
            ),
            (vec![None], vec![cell(fallback_stage, "0", Standard)]),
        ],
        repeated: false,
        cache_slots: vec![0],
        indexes: vec![],
    })
}

#[tokio::test]
async fn linked_tables_differ_only_in_their_order_and_fault_contract() {
    let lookup = json!({"hitPolicy":"first","inputs":[{"id":"i","field":"order.total","name":""}],
        "outputs":[{"id":"o","field":"order.rate","name":""}],
        "rules":[{"_id":"a","i":">= 10","o":"order.total / 60"},{"_id":"b","i":"","o":"0"}]});
    let schema = model(
        "order",
        json!([{"id":"total","name":"total","type":"number"}]),
    );
    let doc =
        json!({"blocks":[schema, {"type":"decisionTable","id":"rates","props":{"data":lookup}}]});
    let mut content = lookup;
    content["passThrough"] = json!(true);
    let table = json!({"id":"rates","name":"rates","type":"decisionTableNode","content":content});
    // Policy numbers present cells. Graph reserves the empty test's stage too.
    let policy_plan = single_body(
        true,
        false,
        Slot::INPUT,
        vec![instruction(
            assign(Site(0), rates(Mode::Ordered, 3), &["order.total"]),
            &[],
        )],
    );
    let graph_expected = graph_plan(
        Slot(2),
        false,
        vec![instruction(
            patch(Slot(1), Slot(2), rates(Mode::First, 4)),
            &[Slot(1)],
        )],
    );
    for trace in [false, true] {
        for (total, rate) in [(15, 0.25), (6, 0.0)] {
            let input = json!({"order":{"total":total}});
            let (p, p_out) = policy(vec![("main", doc.clone())], input.clone(), trace);
            let (g, g_out) = graph(vec![table.clone()], input, trace).await;
            assert_eq!(p_out["order"]["rate"].as_f64(), Some(rate));
            assert_eq!(p_out, g_out);
            assert_eq!(p, policy_plan);
            assert_eq!(g, graph_expected);
        }
    }
}

#[test]
fn lookup_operands_distinguish_programs_without_a_single_source_term() {
    use super::runtime::lookup::{Cell, Lookup, Rule};
    use zen_expression::lane::Term;

    let describe = |source: &str| {
        let p = LaneProgram::compile_cells(vec![Term::text(source)].into(), &[1]).unwrap();
        assert!(p.single_term().is_none());
        Lookup::new(
            Mode::First,
            vec![],
            vec![("rate".into(), false)],
            vec![Rule {
                tests: vec![],
                values: vec![Some(Cell::new(p, 0))],
            }],
        )
        .shape()
    };
    assert_ne!(describe("total + 2"), describe("total - 2"));
}

#[test]
fn both_frontends_end_at_the_physical_runtime() {
    use std::{fs, path::Path};
    fn visit(root: &Path, forbidden: &[&str]) {
        for entry in fs::read_dir(root).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit(&path, forbidden);
                continue;
            }
            if path.extension().and_then(|v| v.to_str()) != Some("rs")
                || path.file_name().unwrap() == "tests.rs"
            {
                continue;
            }
            let source = fs::read_to_string(&path).unwrap();
            for needle in forbidden {
                assert!(
                    !source.contains(needle),
                    "{} imports or runs {needle}",
                    path.display()
                );
            }
        }
    }
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/compiled");
    let forbidden = [
        "LaneRunner",
        "::vm::Machine",
        "::vm::execute",
        "Isolate::",
        "rule.execute(",
        ".evaluate_sites(",
        ".evaluate_sites_scoped(",
        "::table::Table",
        "::graph::plan::",
    ];
    visit(&base.join("graph"), &forbidden);
    visit(&base.join("policy"), &forbidden);
    visit(
        &base.join("runtime"),
        &[
            "::graph::",
            "::policy::",
            "::decision::",
            "GraphContent",
            "PolicyContent",
            "::vm::Machine",
        ],
    );
    for path in [
        "vm.rs",
        "graph/plan/mod.rs",
        "graph/state/mod.rs",
        "policy/columnar/records.rs",
        "policy/columnar/bytecode.rs",
        "policy/schedule.rs",
        "table/mod.rs",
    ] {
        assert!(
            !base.join(path).exists(),
            "retired executor {path} returned"
        );
    }
}

// Inspect the actual public invocations. Reading a member of a just-created
// object prevents Lane stage forwarding, so both consumers need a projected
// register. A single external import supplies both instructions.
#[tokio::test]
async fn graph_and_policy_issue_the_same_bound_projection() {
    use inspect::ColumnEvent::*;
    use zen_expression::lane::{Column, Columns, Values};
    let a = ("account.discount", "{rate: account.x * 2}");
    let b = ("account.final", "account.discount.rate + account.x");
    let cols = Columns::new(2).column("account.x", Column::new(Values::I64(&[4, 7])));
    let mut ws = Workspace::new().compiled_engine();
    let schema = model("account", json!([{"id":"x","name":"x","type":"number"}]));
    ws.set_policy(
        "main",
        serde_json::from_value(json!({
            "blocks":[schema, expr(a.0,a.1), expr(b.0,b.1)]
        }))
        .unwrap(),
    );
    inspect::record_columns();
    let output = ws
        .evaluate_columns(&"main".into(), &[b.0.into()], &cols)
        .unwrap();
    let policy_events = inspect::columns();
    assert_eq!(output.row(1).to_value()["account"]["final"], 21);

    let graph = Decision::from(chain(vec![node(a.0, a.1), node(b.0, b.1)])).compiled_engine();
    inspect::record_columns();
    let output = graph.evaluate_columns(&cols, Default::default()).await;
    let graph_events = inspect::columns();
    assert_eq!(output.row(1).to_value()["account"]["final"], 21);
    for events in [graph_events, policy_events] {
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Bind(k, _) if k.as_ref() == "account.x"))
                .count(),
            1
        );
        let issues: Vec<_> = events
            .iter()
            .filter_map(|op| match op {
                Issue { reads, rows: 2, .. } => Some(reads),
                _ => None,
            })
            .collect();
        assert_eq!(issues.len(), 2, "{events:?}");
        let input = issues[0][0];
        assert!(issues[1].contains(&input));
        // Follow the version the first instruction actually produced. The
        // second consumes its projected field alongside the original input.
        let mut issued = events
            .iter()
            .enumerate()
            .filter_map(|(at, event)| match event {
                Issue { writes, .. } => Some((at, writes[0])),
                _ => None,
            });
        let (first, object) = issued.next().unwrap();
        let (second, result) = issued.next().unwrap();
        let projection = events[first + 1..second]
            .iter()
            .find_map(|event| match event {
                Project { source, path, dst } if *source == object && path.as_ref() == "rate" => {
                    Some(*dst)
                }
                _ => None,
            })
            .expect("second issue must project the first definition");
        assert!(issues[1].contains(&projection));
        for reg in [input, projection] {
            let deaths: Vec<_> = events
                .iter()
                .enumerate()
                .filter_map(|(at, event)| matches!(event, Retire(id) if *id == reg).then_some(at))
                .collect();
            assert!(matches!(&deaths[..], [at] if *at > second), "{events:?}");
        }
        assert!(!events
            .iter()
            .any(|event| matches!(event, Retire(id) if *id == object || *id == result)));
        assert_eq!(events.iter().filter(|e| matches!(e, Publish(_))).count(), 1);
        // The public adapter may report output movement after publication.
        let publish = events.iter().position(|e| matches!(e, Publish(2))).unwrap();
        assert!(
            publish > second
                && events[publish + 1..]
                    .iter()
                    .all(|e| matches!(e, Domain(..))),
            "{events:?}"
        );
    }
}
