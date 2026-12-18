//! Decode physical observations using graph source metadata. Child events
//! remain shared across callers and need no execution to render a trace.
use super::collect::{Fact, Level, NodeT, Record, Slot};
use super::native::Kind;
use crate::compiled::graph::link::Bundle;
use crate::compiled::runtime::{Event, Facts};
use crate::compiled::CompiledGraph;
use std::rc::Rc;
use zen_expression::Variable;
use zen_types::decision::{DecisionNodeKind, DecisionTableHitPolicy, TransformExecutionMode};

pub(in crate::compiled) fn recorded(
    bundle: &Bundle<'_>,
    root: &CompiledGraph,
    events: &[Event],
    failed_host: Option<&Variable>,
) -> Level {
    let mut level = Level::with_capacity(root.template().clone(), events.len());
    let mut previous: Vec<Option<&Event>> = vec![None; root.parents.len()];
    let mut children = ahash::HashMap::default();
    for event in events {
        let (_, index) = bundle.coordinate(event.site);
        let slot = index as Slot;
        let template = root.template().node(slot).expect("recorded graph site");
        let (kind, attrs) = Kind::of(&template.node);
        let parents = root.parents[index]
            .iter()
            .filter_map(|edge| {
                let parent = edge.slot - 1;
                let source = previous[parent]?;
                if let Some(arm) = edge.arm {
                    if !source.facts.first()?.hits.contains(&arm) {
                        return None;
                    }
                }
                Some(parent as Slot)
            })
            .collect();
        let looped =
            attrs.is_some_and(|a| matches!(a.execution_mode, TransformExecutionMode::Loop));
        let mut observe = |f: &Facts| {
            let Some(first) = f.children.first() else {
                return fact(template, f);
            };
            let level = children.entry(f.children.as_ptr()).or_insert_with(|| {
                let (child, _) = bundle.coordinate(first.site);
                Rc::new(recorded(bundle, child, &f.children, failed_host))
            });
            Fact::Sub {
                level: level.clone(),
                reused: f.reused,
            }
        };
        let fact = if event.failed {
            match kind {
                Kind::Function | Kind::Custom => {
                    failed_host.cloned().map(Fact::Data).unwrap_or_default()
                }
                Kind::Decision => event
                    .facts
                    .iter()
                    .find(|f| f.children.last().is_some_and(|e| e.failed))
                    .map(observe)
                    .unwrap_or_default(),
                _ => Fact::None,
            }
        } else if looped {
            Fact::Items(event.facts.iter().map(observe).collect())
        } else {
            event.facts.first().map(&mut observe).unwrap_or_default()
        };
        level.push(Record {
            slot,
            parents,
            fact,
            ns: event.ns,
            input: if kind == Kind::Input {
                Variable::Null
            } else {
                event.input.clone()
            },
            output: if kind == Kind::Output || event.failed {
                Variable::Null
            } else {
                event.output.clone()
            },
        });
        previous[index] = Some(event);
    }
    level
}

// V1 uses the general row encoding when a batch mixes lists of records
// with scalar items. In particular, a null field may be a short deletion
// from input + items + results. Classify the frozen inputs only once.
pub(super) fn mixed_loops(traces: &[Level]) -> Vec<bool> {
    if traces.len() <= 1 {
        return Vec::new();
    }
    let template = &traces[0].template;
    let paths: Vec<_> = template
        .nodes
        .iter()
        .map(|entry| {
            let node = entry.as_ref()?;
            let (Kind::Expression, Some(attrs)) = Kind::of(&node.node) else {
                return None;
            };
            if attrs.pass_through && matches!(attrs.execution_mode, TransformExecutionMode::Loop) {
                node.items_at.as_deref()
            } else {
                None
            }
        })
        .collect();
    if paths.iter().all(Option::is_none) {
        return Vec::new();
    }
    let mut shapes = vec![0u8; paths.len()];
    for record in traces.iter().flat_map(|level| &level.records) {
        let slot = record.slot as usize;
        let Some(path) = paths[slot] else { continue };
        if shapes[slot] == 3 {
            continue;
        }
        if let Some(Variable::Array(list)) = super::native::dotted_get(Some(&record.input), path) {
            let list = list.borrow();
            if !list.is_empty() {
                shapes[slot] |= if list.iter().all(Variable::is_object) {
                    1
                } else {
                    2
                };
            }
        }
    }
    shapes.into_iter().map(|shape| shape == 3).collect()
}

fn fact(node: &NodeT, facts: &Facts) -> Fact {
    let hits = || facts.hits.iter().map(|&index| index as u32).collect();
    match &node.node.kind {
        DecisionNodeKind::SwitchNode { .. } => Fact::Branches(hits()),
        DecisionNodeKind::ExpressionNode { .. } => Fact::Results(
            node.exprs
                .iter()
                .map(|(_, key)| key.clone())
                .zip(facts.values.iter().cloned())
                .collect(),
        ),
        DecisionNodeKind::DecisionTableNode { content } => {
            if matches!(content.hit_policy, DecisionTableHitPolicy::Collect)
                || content.outputs.iter().any(|o| o.write_path().1)
            {
                Fact::Hits(hits())
            } else {
                facts
                    .hits
                    .first()
                    .map(|&rule| Fact::Hit(rule as u32))
                    .unwrap_or_default()
            }
        }
        _ => facts
            .host
            .as_ref()
            .filter(|v| !matches!(v, Variable::Null))
            .cloned()
            .map(Fact::Data)
            .unwrap_or_default(),
    }
}

#[test]
fn observation_is_lazy() {
    use crate::compiled::runtime::{Body, Data, Op, Options, Program, Step};

    let mut step = Step::new(0, 1, Op::Copy);
    step.site = Some(0);
    let program = Program::link(vec![Body {
        steps: vec![step],
        result: 1,
    }]);
    let run = |trace| {
        program.run_sync(
            0,
            Data::empty(1),
            &Default::default(),
            Options {
                trace,
                ..Default::default()
            },
        )
    };
    assert!(run(false).events.is_empty());
    let observed = run(true);
    assert_eq!(observed.events[0].len(), 1);
    assert_eq!(observed.events[0][0].site, 0);
}
