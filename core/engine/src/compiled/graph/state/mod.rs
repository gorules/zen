mod exec;
mod host;
mod loops;
mod trace;

use crate::compiled::bound::{Bound, Scopes};
use crate::compiled::content::Content;
use crate::compiled::graph::data::{Col, Data};
use crate::compiled::graph::schedule::{End, Outcome, Replay, Segment};
use crate::compiled::graph::step::Slot;
use crate::compiled::graph::{data, CompiledGraph, Step};
use crate::compiled::host::NodeHandlerExtensions;
use crate::compiled::leaf::Leaf;
use crate::compiled::trace::record::Probe;
use crate::model::DecisionNodeKind;
use petgraph::prelude::NodeIndex;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::context::EvaluationContext;
use zen_expression::lane::{Binding, Columns};
use zen_expression::{Scope, Variable};

pub(super) type NodeColumn<'a> = (Arc<str>, Leaf<'a>);

pub(in crate::compiled::graph) struct Host<'r> {
    pub(in crate::compiled::graph) content: &'r Arc<Content>,
    pub(in crate::compiled::graph) extensions: &'r NodeHandlerExtensions,
}

#[derive(Clone, Copy)]
pub(in crate::compiled::graph) struct Lane<'r> {
    pub(in crate::compiled::graph) context: &'r EvaluationContext,
    pub(in crate::compiled::graph) probe: Option<&'r Rc<Probe>>,
}

impl<'r> Lane<'r> {
    pub(in crate::compiled::graph) fn new(
        context: &'r EvaluationContext,
        probe: Option<&'r Rc<Probe>>,
    ) -> Self {
        Self { context, probe }
    }

    pub(in crate::compiled::graph) fn with(self, context: &'r EvaluationContext) -> Self {
        Self { context, ..self }
    }
}

impl CompiledGraph {
    pub(in crate::compiled::graph) fn child(
        &self,
        segment: &Segment,
        outcome: Outcome,
    ) -> Arc<Segment> {
        let End::Switch { children, .. } = &segment.end else {
            return self.root.clone();
        };
        children.get(&outcome, || {
            let mut path = segment.path.to_vec();
            path.push(outcome.clone());
            Arc::new(Replay::new(&self.graph).segment(&path))
        })
    }

    pub(in crate::compiled::graph) fn step_at(&self, nid: NodeIndex) -> Option<&Step> {
        self.steps.get(nid.index())?.as_ref().map(Slot::step)
    }

    pub(in crate::compiled::graph) fn compiled_steps(&self) -> impl Iterator<Item = &Step> {
        self.steps.iter().flatten().map(Slot::step)
    }

    pub(in crate::compiled::graph) fn input_step(&self) -> Option<&Step> {
        self.steps
            .iter()
            .flatten()
            .find(|slot| matches!(slot.node.kind, DecisionNodeKind::InputNode { .. }))
            .map(Slot::step)
    }

    pub(in crate::compiled::graph) fn scope(input: &Variable, nodes: Option<&Variable>) -> Scope {
        let mut scope = Scope::new(input.clone());
        if let Some(nodes) = nodes {
            scope.set_local(Variable::nodes_key(), nodes.clone());
        }
        scope
    }

    fn whole(step: &Step, data: &Data, rebase: Option<&str>) -> bool {
        let leaves = data.leaves();
        if leaves.is_empty() {
            return false;
        }
        let rebuilt = |key: &str| {
            rebase.is_some_and(|base| {
                key == base
                    || zen_types::path::DotPath::under(key, base)
                    || zen_types::path::DotPath::under(base, key)
            })
        };
        (step.root && rebase.is_none())
            || step.dynamic
            || leaves.iter().any(|(k, _)| {
                k.as_ref() == "$"
                    || k.as_ref() == "$nodes"
                    || k.starts_with("$nodes.")
                    || rebuilt(k)
            })
    }

    fn partials<'a>(step: &Step, data: &Data<'a>) -> Vec<NodeColumn<'a>> {
        let mut out: Vec<NodeColumn> = Vec::new();
        for path in step.sites.iter().flatten() {
            if data.binding(path).1 && !out.iter().any(|(p, _)| p == path) {
                out.push((path.clone(), data.partial(path)));
            }
        }
        out
    }

    fn bound<'a, R>(
        lane: Lane<'_>,
        step: &Step,
        data: &Data<'a>,
        nodes: &[Option<Variable>],
        extra: &[NodeColumn<'a>],
        rebase: Option<&str>,
        f: impl FnOnce(&Bound) -> R,
    ) -> R {
        let Lane { context, probe } = lane;
        let context = context.picked(data.rows.clone());
        let with_nodes = |scope: Scope, row: usize| match nodes.get(row).cloned().flatten() {
            None => scope,
            Some(n) => {
                let mut scope = scope;
                scope.set_local(Variable::nodes_key(), n.clone());
                scope
            }
        };
        let root = |values: Col| -> Col {
            match rebase {
                None => values,
                Some(base) => values
                    .iter()
                    .map(|v| Data::lookup(v, base).unwrap_or(Variable::Null))
                    .collect(),
            }
        };
        if Self::whole(step, data, rebase) {
            crate::compiled::census::Census::mark("whole");
            let whole = match rebase {
                None => data.materialized(),
                Some(base) => data.subtree(base),
            };
            let scopes = whole
                .iter()
                .enumerate()
                .map(|(row, v)| with_nodes(Scope::new(v.clone()), row))
                .collect();
            let mut bound = Bound::plain(scopes, context).probed(probe);
            if !extra.is_empty() {
                for (path, leaf) in extra {
                    bound.columns = bound.columns.column(path.as_ref(), leaf.column());
                }
                let names: Vec<Arc<str>> = extra.iter().map(|(p, _)| p.clone()).collect();
                bound.bind =
                    Box::new(
                        move |key: &str| match names.iter().position(|p| p.as_ref() == key) {
                            Some(at) => Binding::Column(at),
                            None => Binding::Row,
                        },
                    );
            }
            return f(&bound);
        }
        let blank = nodes.iter().all(Option::is_none)
            && matches!(&data.shape, data::Shape::Patched { base: None, .. });
        let scopes = match blank {
            true => Bound::blank(data.len()),
            false => Scopes::Owned(
                root(data.base())
                    .iter()
                    .enumerate()
                    .map(|(row, v)| with_nodes(Scope::new(v.clone()), row))
                    .collect(),
            ),
        };
        let leaves = data.leaves();
        let mut slots: Vec<Option<usize>> = vec![None; leaves.len()];
        let mut columns = Columns::new(data.len());
        for path in step.sites.iter().flatten() {
            if let Binding::Column(index) = data.binding(path).0 {
                if let (Some(slot @ None), Some((leaf, column))) =
                    (slots.get_mut(index), leaves.get(index))
                {
                    *slot = Some(columns.columns.len());
                    columns = columns.column(leaf.as_ref(), column.column());
                }
            }
        }
        let partials = Self::partials(step, data);
        let offset = columns.columns.len();
        for (path, leaf) in extra.iter().chain(partials.iter()) {
            columns = columns.column(path.as_ref(), leaf.column());
        }
        let names: Vec<Arc<str>> = extra
            .iter()
            .chain(partials.iter())
            .map(|(p, _)| p.clone())
            .collect();
        let bound = Bound {
            context,
            scopes,
            columns,
            probe: probe.cloned(),
            bind: Box::new(move |key: &str| {
                let rebased = rebase.and_then(|base| Self::rebased(base, key));
                let path = rebased.as_deref().unwrap_or(key);
                if let Some(at) = names.iter().position(|p| p.as_ref() == path) {
                    return Binding::Column(offset + at);
                }
                match data.binding(path).0 {
                    Binding::Column(index) => match slots.get(index).copied().flatten() {
                        Some(slot) => Binding::Column(slot),
                        None => Binding::Row,
                    },
                    other => other,
                }
            }),
        };
        f(&bound)
    }
}
