use super::{projection, CompiledGraph, Content, Invalid, Target};
use crate::compiled::host::graph::graph::{DecisionGraph, StableDiDecisionGraph as Graph};
use crate::compiled::pinning::Located;
use crate::compiled::runtime::lookup::{Cell, Lookup, Mode, Rule};
use crate::compiled::runtime::{
    Body, Choice, Compute, Data, Edge, Key, Map, Observation, Op, Publish, Selector, Site, Slot,
    Source, Step, Test, Write,
};
use crate::compiled::switches::SWITCHES;
use petgraph::prelude::NodeIndex;
use petgraph::visit::EdgeRef;
use petgraph::{Incoming, Outgoing};
use std::sync::Arc;
use zen_expression::lane::{LaneProgram, SourceInfo};
use zen_expression::{ExpressionKind, IsolateError};
use zen_types::decision::{
    DecisionNode, DecisionNodeKind as Kind, DecisionTableContent, DecisionTableHitPolicy,
    ExpressionNodeContent, SwitchStatementHitPolicy, TransformAttributes, TransformExecutionMode,
};
use zen_types::path::DotPath;

impl CompiledGraph {
    pub(super) fn compile(content: &Content) -> Result<Self, Invalid> {
        SWITCHES.compiled();
        let graph = DecisionGraph::build_graph(content).map_err(Invalid::Build)?;
        DecisionGraph::validate_graph(&graph).map_err(Invalid::Validation)?;
        let nodes = graph.node_weights().cloned().collect::<Vec<_>>();
        let parents = graph
            .node_indices()
            .map(|id| edges(&graph, id))
            .collect::<Vec<_>>();
        let mut degraded = Vec::new();
        let mut targets = Vec::new();
        let mut dictionaries = false;
        let mut body = Body {
            steps: Vec::new(),
            result: Slot(nodes.len() + 1),
        };
        let input = nodes
            .iter()
            .position(|n| matches!(n.kind, Kind::InputNode { .. }))
            .expect("validated entry");
        for site in crate::compiled::runtime::sequence(&parents, Site(input)) {
            let node = &nodes[site.0];
            let mut step = Step::new(Slot::INPUT, Slot(site.0 + 1), Op::Copy);
            step.observation = Observation::Transition(site);
            step.action.inherit = matches!(node.kind, Kind::InputNode { .. });
            step.action.terminal = matches!(node.kind, Kind::OutputNode { .. });
            if !step.action.inherit {
                step.action.src = Source::Join(parents[site.0].clone());
            }
            if schema(node).is_some() {
                dictionaries |= content.dictionary(&node.id);
                step.action.op = Op::Validate(site);
            } else if let Err(error) = lower(&mut step, node, &mut targets, &mut degraded) {
                let message: Key = error.to_string().into();
                degraded.push((node.id.clone(), message.clone()));
                // A decision call only compiles the input selector here.
                // V1 reports its syntax errors as expression failures.
                step.action.op = Op::Fail(if matches!(node.kind, Kind::DecisionNode { .. }) {
                    crate::compiled::exact::Failure::input(error).into()
                } else {
                    message
                });
            }
            body.steps.push(step);
        }
        // Endings merge in document order, independently of execution order.
        let ends = graph
            .node_indices()
            .filter(|&id| graph.neighbors_directed(id, Outgoing).next().is_none())
            .filter(|id| {
                body.steps
                    .iter()
                    .any(|step| step.observation.site() == Some(Site(id.index())))
            })
            .map(|id| Edge::from(Slot(id.index() + 1)))
            .collect();
        let mut finish = Step::new(Slot::INPUT, body.result, Op::Copy);
        finish.action.src = Source::Ending(ends);
        body.steps.push(finish);
        Ok(Self {
            nodes,
            body,
            parents: parents.into(),
            targets,
            degraded,
            dictionaries,
            template: Default::default(),
            layouts: Default::default(),
            cache: Default::default(),
        })
    }
}

fn schema(node: &DecisionNode) -> Option<&serde_json::Value> {
    match &node.kind {
        Kind::InputNode { content } => content.schema.as_deref(),
        Kind::OutputNode { content } => content.schema.as_deref(),
        _ => None,
    }
}

fn edges(graph: &Graph, id: NodeIndex) -> Vec<Edge> {
    graph
        .edges_directed(id, Incoming)
        .map(|edge| {
            let source = edge.source();
            let arm = match &graph[source].kind {
                Kind::SwitchNode { content } => {
                    let handle = edge.weight().source_handle.as_ref();
                    Some(
                        content
                            .statements
                            .iter()
                            .position(|s| Some(&s.id) == handle)
                            .unwrap_or(usize::MAX),
                    )
                }
                _ => None,
            };
            Edge {
                slot: Slot(source.index() + 1),
                arm,
                rank: edge.id().index(),
            }
        })
        .collect()
}

fn history(source: &str, unary: bool) -> bool {
    let reads = SourceInfo::reads(source, unary);
    reads.nodes || reads.root
}

fn lower(
    step: &mut Step<Target>,
    node: &DecisionNode,
    targets: &mut Vec<Key>,
    degraded: &mut Vec<(Key, Key)>,
) -> Result<(), IsolateError> {
    let id = node.id.as_ref();
    step.action.op = match &node.kind {
        Kind::InputNode { .. } | Kind::OutputNode { .. } => Op::Copy,
        Kind::FunctionNode { .. } | Kind::CustomNode { .. } => {
            // JavaScript receives serialized values. A custom handler gets
            // the live nested handles and may also return one of them.
            step.by_value = matches!(node.kind, Kind::FunctionNode { .. });
            step.action.history = true;
            Op::Host(step.observation.site().expect("node coordinate"))
        }
        Kind::ExpressionNode { content } => {
            transform(step, id, &content.transform_attributes)?;
            expression(step, id, content)?
        }
        Kind::DecisionTableNode { content } => {
            transform(step, id, &content.transform_attributes)?;
            table(step, id, content)
        }
        Kind::DecisionNode { content } => {
            transform(step, id, &content.transform_attributes)?;
            step.action.context = Some(Located::decision(id, &content.key));
            targets.push(content.key.clone());
            Op::Call(Target(targets.len() - 1))
        }
        Kind::SwitchNode { content } => {
            let tests = content
                .statements
                .iter()
                .map(|s| {
                    if s.condition.is_empty() {
                        return Test::Always;
                    }
                    step.action.history |= history(&s.condition, false);
                    match LaneProgram::located(
                        &s.condition,
                        ExpressionKind::Standard,
                        Located::statement(id, &s.id),
                    ) {
                        Ok(p) => Test::Expr(p.into()),
                        Err(error) => {
                            let message: Key = error.to_string().into();
                            degraded.push((node.id.clone(), message.clone()));
                            Test::Invalid(message)
                        }
                    }
                })
                .collect();
            Op::Choose(Choice {
                tests,
                first: matches!(content.hit_policy, SwitchStatementHitPolicy::First),
                suppress: true,
                values: vec![],
                invalid_values: vec![],
                output: None,
            })
        }
    };
    Ok(())
}

fn transform(
    step: &mut Step<Target>,
    id: &str,
    attrs: &TransformAttributes,
) -> Result<(), IsolateError> {
    let looped = matches!(attrs.execution_mode, TransformExecutionMode::Loop);
    if let Some(field) = &attrs.input_field {
        step.action.history = history(field, false);
        let program = LaneProgram::located(field, ExpressionKind::Standard, Located::input(id))?;
        step.action.select = Some(if program.path().is_some() {
            Selector::Path(program.into())
        } else if let Some(list) = looped
            .then(|| projection::list(field, program.clone()))
            .flatten()
        {
            list
        } else {
            Selector::Expr(program.into())
        });
    }
    step.action.map = looped.then(Map::default);
    step.action.publish = Publish {
        mode: if attrs.pass_through {
            Write::Patch
        } else {
            Write::Replace
        },
        path: attrs.output_path.as_deref().map(Data::field_path),
    };
    Ok(())
}

fn expression(
    step: &mut Step<Target>,
    id: &str,
    content: &ExpressionNodeContent,
) -> Result<Op<Target>, IsolateError> {
    let entries: Vec<(&str, &str)> = content
        .expressions
        .iter()
        .filter(|e| !e.key.is_empty() && !e.value.is_empty())
        .map(|e| (e.key.as_ref(), e.value.as_ref()))
        .collect();
    let selector_history = step.action.history;
    step.action.history |= entries.iter().any(|(_, source)| history(source, false));
    let labels: Vec<_> = entries
        .iter()
        .map(|(key, _)| Located::expression(id, key))
        .collect();
    // A write below an earlier output must update the very same receiver.
    // The ordered Lane program also retains each entry for observation.
    let overlap = entries.iter().enumerate().any(|(at, (key, _))| {
        !key.split('.').all(DotPath::plain)
            || entries[at + 1..]
                .iter()
                .any(|(other, _)| DotPath::overlaps(key, other))
    });
    let (program, outputs) = if entries.is_empty() {
        (LaneProgram::standard("{}")?, Vec::new())
    } else if entries.len() == 1 && !overlap {
        let (key, source) = entries[0];
        (
            LaneProgram::located(source, ExpressionKind::Standard, labels[0])?,
            vec![Key::from(key)],
        )
    } else if overlap {
        (LaneProgram::compile_object(&entries, &labels)?, Vec::new())
    } else {
        (
            LaneProgram::compile_many_located(&entries, true, &labels)?,
            entries.iter().map(|(key, _)| Key::from(*key)).collect(),
        )
    };
    let program = crate::compiled::runtime::Expression::from(program);
    if step.action.history && !selector_history && !outputs.is_empty() && !program.shared() {
        step.action.history_fields = projection::history(&entries);
    }
    Ok(Op::Compute(Compute { program, outputs }))
}

fn cell(step: &mut Step<Target>, source: &str, unary: bool, label: u64, stage: usize) -> Cell {
    step.action.history |= history(source, unary);
    let kind = if unary {
        ExpressionKind::Unary
    } else {
        ExpressionKind::Standard
    };
    match LaneProgram::located(source, kind, label) {
        Ok(p) => Cell::new(p, stage),
        Err(_) => Cell::invalid(stage),
    }
}

fn table(step: &mut Step<Target>, id: &str, content: &DecisionTableContent) -> Op<Target> {
    let mode = match content.hit_policy {
        DecisionTableHitPolicy::Collect => Mode::Collect,
        _ => Mode::First,
    };
    let inputs = content
        .inputs
        .iter()
        .enumerate()
        .map(|(i, input)| {
            let field = input.field.as_deref()?;
            let owner = content.inputs[..i]
                .iter()
                .find(|other| other.field == input.field)
                .unwrap_or(input);
            Some(cell(step, field, false, Located::field(id, &owner.id), i))
        })
        .collect();
    let outputs = content
        .outputs
        .iter()
        .map(|output| {
            let (path, collect) = output.write_path();
            (Data::field_path(path), collect)
        })
        .collect();
    let width = content.inputs.len() + content.outputs.len();
    let rules = content
        .rules
        .iter()
        .enumerate()
        .map(|(row, rule)| {
            let key = rule
                .get("_id")
                .cloned()
                .unwrap_or_else(|| Key::from(row.to_string()));
            let base = content.inputs.len() + row * width;
            let mut bind = |name: &Key, unary, col: usize| {
                let text = rule.get(name)?.trim();
                if text.is_empty() {
                    return None;
                }
                Some(cell(
                    step,
                    text,
                    unary,
                    Located::cell(id, &key, name),
                    base + col,
                ))
            };
            let tests = content
                .inputs
                .iter()
                .enumerate()
                .map(|(i, input)| bind(&input.id, input.field.is_some(), i))
                .collect();
            let values = content
                .outputs
                .iter()
                .enumerate()
                .map(|(i, output)| bind(&output.id, false, content.inputs.len() + i))
                .collect();
            Rule { tests, values }
        })
        .collect();
    Op::Lookup(Arc::new(Lookup::new(mode, inputs, outputs, rules)))
}
