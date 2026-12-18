//! Compile the graph into basic blocks up to its next unresolved switch.
//! Continuations share the immutable graph. A branch binds a bitmap of
//! reachable edges, so a cache miss never clones the graph or evaluates
//! previous switch outcomes again.
use super::{CompiledGraph, StableDiDecisionGraph as Graph};
use crate::compiled::core::segments::{BranchBudget, Children};
use crate::model::DecisionNodeKind;
use fixedbitset::FixedBitSet;
use petgraph::prelude::{EdgeIndex, NodeIndex};
use petgraph::visit::EdgeRef;
use petgraph::{Direction, Incoming, Outgoing};
use std::sync::Arc;

pub(crate) type Outcome = Arc<[Arc<str>]>;

pub(crate) struct Execute {
    pub node: NodeIndex,
    pub parents: Box<[NodeIndex]>,
}

pub(crate) enum End {
    Finish(Box<[NodeIndex]>),
    Switch {
        node: NodeIndex,
        parents: Box<[NodeIndex]>,
        resume: Box<Cursor>,
        children: Children<Outcome, Arc<Segment>>,
    },
}

pub(crate) struct Segment {
    pub events: Box<[Execute]>,
    pub end: End,
}

// Graph construction gives every node and edge a dense, stable index.
// Emitted instructions and traversal order differ when a switch discards
// a predecessor. Its effect is retained but it need no longer be an output.
#[derive(Clone)]
pub(crate) struct Cursor {
    input: NodeIndex,
    emitted: FixedBitSet,
    ordered: FixedBitSet,
    resolved: FixedBitSet,
    removed: FixedBitSet,
    edges: FixedBitSet,
    pending: Vec<NodeIndex>,
    splits: usize,
}

impl Segment {
    pub(super) fn entry(graph: &Graph) -> Self {
        let input = graph
            .node_indices()
            .find(|&node| matches!(graph[node].kind, DecisionNodeKind::InputNode { .. }))
            .expect("validated graph has exactly one input");
        let nodes = graph.node_count();
        Cursor {
            input,
            emitted: FixedBitSet::with_capacity(nodes),
            ordered: FixedBitSet::with_capacity(nodes),
            resolved: FixedBitSet::with_capacity(nodes),
            removed: FixedBitSet::with_capacity(nodes),
            edges: FixedBitSet::with_capacity(graph.edge_count()),
            pending: vec![input],
            splits: 0,
        }
        .compile(graph, BranchBudget::default(), Vec::new())
    }
}

impl CompiledGraph {
    pub(super) fn child(&self, segment: &Segment, outcome: Outcome) -> Arc<Segment> {
        let End::Switch {
            node,
            resume,
            children,
            ..
        } = &segment.end
        else {
            unreachable!("only a branch has successors")
        };
        children.get(&outcome, |budget| {
            let mut cursor = Cursor::clone(resume);
            let mut events = Vec::new();
            cursor.choose(&self.graph, *node, &outcome, &mut events);
            Arc::new(cursor.compile(&self.graph, budget, events))
        })
    }
}

impl Cursor {
    fn adjacent<'g>(
        edges: &'g FixedBitSet,
        graph: &'g Graph,
        id: NodeIndex,
        direction: Direction,
    ) -> impl Iterator<Item = NodeIndex> + 'g {
        graph
            .edges_directed(id, direction)
            .filter(|edge| !edges.contains(edge.id().index()))
            .map(move |edge| {
                if direction == Incoming {
                    edge.source()
                } else {
                    edge.target()
                }
            })
    }

    fn choose(
        &mut self,
        graph: &Graph,
        id: NodeIndex,
        outcome: &Outcome,
        events: &mut Vec<Execute>,
    ) {
        self.resolved.insert(id.index());
        let mut cut: Vec<EdgeIndex> = graph
            .edges(id)
            .filter(|e| !self.edges.contains(e.id().index()))
            .filter(|e| {
                e.weight()
                    .source_handle
                    .as_ref()
                    .is_none_or(|key| !outcome.contains(key))
            })
            .map(|e| e.id())
            .collect();
        if cut.is_empty() {
            self.emit(graph, id, events);
            return;
        }
        // Removing the last incoming edge prunes a downstream arm. Removing
        // the last outgoing edge can also invalidate an upstream ending.
        while let Some(edge) = cut.pop() {
            if self.edges.put(edge.index()) {
                continue;
            }
            let (source, target) = graph
                .edge_endpoints(edge)
                .expect("cursor indexes the immutable source graph");
            for (node, dir) in [(target, Incoming), (source, Outgoing)] {
                if self.removed.contains(node.index())
                    || Self::adjacent(&self.edges, graph, node, dir)
                        .next()
                        .is_some()
                {
                    continue;
                }
                self.removed.insert(node.index());
                cut.extend(
                    graph
                        .edges_directed(node, dir.opposite())
                        .filter(|e| !self.edges.contains(e.id().index()))
                        .map(|e| e.id()),
                );
            }
        }
        // In a linear prefix no other path can change its scheduling order.
        if self.pending.is_empty() && !self.removed.contains(id.index()) && self.splits + 1 < 1_000
        {
            self.emit(graph, id, events);
        } else {
            self.pending.clear();
            self.ordered.clear();
            if !self.removed.contains(self.input.index()) {
                self.pending.push(self.input);
            }
        }
        self.splits += 1;
    }

    fn emit(&mut self, graph: &Graph, node: NodeIndex, events: &mut Vec<Execute>) {
        self.pending
            .extend(Self::adjacent(&self.edges, graph, node, Outgoing));
        if !self.emitted.put(node.index()) {
            events.push(Execute {
                node,
                parents: Self::adjacent(&self.edges, graph, node, Incoming).collect(),
            });
        }
    }

    fn compile(mut self, graph: &Graph, budget: BranchBudget, mut events: Vec<Execute>) -> Segment {
        while let Some(node) = self.pending.pop() {
            if self.ordered.contains(node.index()) {
                continue;
            }
            let waiting = || {
                Self::adjacent(&self.edges, graph, node, Incoming)
                    .filter(|p| !self.ordered.contains(p.index()))
            };
            if waiting().next().is_some() {
                self.pending.push(node);
                self.pending.extend(waiting());
                continue;
            }
            self.ordered.insert(node.index());
            if matches!(graph[node].kind, DecisionNodeKind::SwitchNode { .. })
                && !self.resolved.contains(node.index())
            {
                return Segment {
                    events: events.into(),
                    end: End::Switch {
                        node,
                        parents: Self::adjacent(&self.edges, graph, node, Incoming).collect(),
                        resume: Box::new(self),
                        children: Children::new(budget),
                    },
                };
            }
            let output = !self.emitted.contains(node.index())
                && matches!(graph[node].kind, DecisionNodeKind::OutputNode { .. });
            self.emit(graph, node, &mut events);
            // Preserve the engine's traversal limit on graph-changing splits.
            if output || self.splits >= 1_000 {
                break;
            }
        }
        let ends = graph
            .node_indices()
            .filter(|&id| {
                !self.removed.contains(id.index())
                    && self.ordered.contains(id.index())
                    && self.emitted.contains(id.index())
                    && Self::adjacent(&self.edges, graph, id, Outgoing)
                        .next()
                        .is_none()
            })
            .collect();
        Segment {
            events: events.into(),
            end: End::Finish(ends),
        }
    }
}
