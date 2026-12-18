use super::{
    Body, Builder, CompiledGraph, Condition, DecisionNodeKind, End, Kind, LaneProgram, Layout,
    Node, NodeIndex, Refusal, SegEnd, SegPlan, M,
};
use petgraph::visit::EdgeRef;
use petgraph::Incoming;
use std::sync::Arc;

pub(super) struct Diamonds {
    arms: ahash::HashMap<NodeIndex, [NodeIndex; 2]>,
    published: bool,
}

#[derive(Clone, Copy)]
pub(super) struct Diamond {
    pub(super) arms: [NodeIndex; 2],
    pub(super) active: [M; 2],
    pub(super) published: bool,
}

impl Diamond {
    pub(super) fn arm(self, node: NodeIndex) -> Option<M> {
        self.arms
            .iter()
            .position(|&n| n == node)
            .map(|i| self.active[i])
    }

    fn pure(program: &LaneProgram) -> bool {
        let p = program.program();
        p.timeless()
            && !p.writes_env
            && !p.shared_writes
            && !p.has_dynamic_scope()
            && p.reads()
                .all(|path| !path.starts_with('$') && !path.contains('.'))
    }

    fn expression(graph: &CompiledGraph, node: NodeIndex) -> Option<bool> {
        let step = graph.step_at(node)?;
        let Kind::Node {
            body:
                Body::Expression {
                    program,
                    keys,
                    empty,
                    opaque: false,
                    overlapping: false,
                    ..
                },
            transform,
        } = &step.kind
        else {
            return None;
        };
        (!step.nodes
            && !step.root
            && !transform.looped
            && transform.input_field.is_none()
            && transform.output_path.is_none()
            && keys.iter().all(|k| !k.contains('.') && !k.starts_with('$'))
            && !empty.contains(&true)
            && Self::pure(program))
        .then_some(transform.pass_through)
    }

    fn arms(
        graph: &CompiledGraph,
        node: NodeIndex,
        ids: [&Arc<str>; 2],
    ) -> Option<([NodeIndex; 2], NodeIndex)> {
        let g = &graph.graph;
        let mut targets = [None; 2];
        for edge in g.edges(node) {
            let handle = edge.weight().source_handle.as_ref()?;
            let at = ids.iter().position(|&id| id == handle)?;
            if targets[at].replace(edge.target()).is_some() {
                return None;
            }
        }
        let [Some(a), Some(b)] = targets else {
            return None;
        };
        let join = g.neighbors(a).next()?;
        for arm in [a, b] {
            if g.neighbors_directed(arm, Incoming).count() != 1 || !g.neighbors(arm).eq([join]) {
                return None;
            }
        }
        (g.neighbors_directed(join, Incoming).count() == 2).then_some(([a, b], join))
    }

    // Prove the whole continuation, since a later observer could distinguish
    // the two histories even after an otherwise ordinary expression join.
    fn analyze(graph: &CompiledGraph) -> Option<Diamonds> {
        let g = &graph.graph;
        let mut arms = ahash::HashMap::default();
        let mut published = false;
        let mut append_only = true;
        let mut seen = 0;
        let mut node = g
            .node_indices()
            .find(|&n| matches!(g[n].kind, DecisionNodeKind::InputNode { .. }))?;
        loop {
            seen += 1;
            let step = graph.step_at(node)?;
            match &step.kind {
                Kind::Input => {}
                Kind::Output if !step.schema => break,
                Kind::Node { .. } => published &= Self::expression(graph, node)?,
                Kind::Switch {
                    first: true,
                    conditions,
                } if !step.nodes && !step.root => {
                    let [(id, Condition::Program(test)), (other, fallback)] = conditions.as_ref()
                    else {
                        return None;
                    };
                    if !Self::pure(test) {
                        return None;
                    }
                    match fallback {
                        Condition::Always => {}
                        Condition::Program(p) if Self::pure(p) => {
                            // A miss can prune the entire preceding path.
                            append_only &=
                                matches!(p.literal(), Some(zen_expression::Variable::Bool(true)));
                        }
                        _ => return None,
                    }
                    let (pair, join) = Self::arms(graph, node, [id, other])?;
                    for arm in pair {
                        append_only &= Self::expression(graph, arm)?;
                    }
                    Self::expression(graph, join)?;
                    arms.insert(node, pair);
                    seen += 2;
                    published = true;
                    node = join;
                    continue;
                }
                _ => return None,
            }
            let mut next = g.neighbors(node);
            let Some(child) = next.next() else {
                break;
            };
            if next.next().is_some() || g.neighbors_directed(child, Incoming).count() != 1 {
                return None;
            }
            node = child;
        }
        // One bit per split suffices to recover first-seen column order.
        // A final common projection discards all branch-specific fields.
        if seen != g.node_count() || arms.len() > u64::BITS as usize {
            return None;
        }
        if published {
            let deletes = graph.compiled_steps().any(|step| match &step.kind {
                Kind::Node {
                    body: Body::Expression { entries, .. },
                    ..
                } => entries.iter().any(|(_, source)| source.trim() == "null"),
                _ => false,
            });
            if !append_only || deletes {
                return None;
            }
        }
        Some(Diamonds { arms, published })
    }
}

impl SegPlan {
    pub(super) fn joined(
        &self,
        graph: &CompiledGraph,
        layout: &Layout,
    ) -> Option<(Arc<SegPlan>, M)> {
        let End::Switch { node, .. } = &self.segment.end else {
            return None;
        };
        let SegEnd::Switch {
            split,
            ids,
            children,
            ..
        } = &self.end
        else {
            return None;
        };
        if self.nested.shared_writes
            || !layout.clean
            || layout
                .columns
                .iter()
                .any(|(k, _)| k.is_empty() || k.contains('.'))
        {
            return None;
        }
        let diamonds = graph
            .plan()
            .diamonds
            .get_or_init(|| Diamond::analyze(graph));
        let diamonds = diamonds.as_ref()?;
        let arms = *diamonds.arms.get(node)?;
        // Both bits together are unreachable as a real first-hit outcome.
        // Replay with both edges retained, sharing the usual branch budget.
        let plan = children.get(&[3][..], |budget| {
            let diamond = Diamond {
                arms,
                active: *split,
                published: diamonds.published,
            };
            self.branch(graph, layout, ids.clone().into(), budget, Some(diamond))
        });
        let plan = plan.as_ref().as_ref().ok()?;
        if !plan.hosted.is_empty() || plan.pool.opaque() {
            return None;
        }
        Some((plan.clone(), split[0]))
    }
}

impl Builder<'_> {
    pub(super) fn exclusive(&mut self, diamond: Diamond) -> Result<Node, Refusal> {
        let [left, right] = diamond.arms.map(|id| self.view(id));
        let (Some(left), Some(right)) = (left, right) else {
            return Err(Refusal::MissingStep);
        };
        Ok(Node::exclusive(
            &left,
            &right,
            diamond.active,
            &mut self.masks,
            &mut self.catalog,
        ))
    }
}
