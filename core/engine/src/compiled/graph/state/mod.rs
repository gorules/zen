mod exec;
mod host;
mod loops;
mod trace;

use crate::compiled::bound::{Bound, Scopes};
use crate::compiled::content::Content;
use crate::compiled::graph::data::Data;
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

    fn whole(step: &Step, data: &Data) -> bool {
        let leaves = data.leaves();
        if leaves.is_empty() {
            return false;
        }
        step.root
            || step.dynamic
            || leaves.iter().any(|(k, _)| {
                k.as_ref() == "$" || k.as_ref() == "$nodes" || k.starts_with("$nodes.")
            })
    }

    fn partials<'a>(step: &Step, data: &Data<'a>) -> Vec<(Arc<str>, Leaf<'a>)> {
        let mut out: Vec<(Arc<str>, Leaf<'a>)> = Vec::new();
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
        f: impl FnOnce(&Bound) -> R,
    ) -> R {
        let Lane { context, probe } = lane;
        let context = context.picked(data.rows.clone());
        if Self::whole(step, data) {
            crate::compiled::census::Census::mark("whole");
            let scopes = data
                .materialized()
                .iter()
                .map(|v| Scope::new(v.clone()))
                .collect();
            let bound = Bound::plain(scopes, context).probed(probe);
            return f(&bound);
        }
        let scopes = match &data.shape {
            data::Shape::Patched { base: None, .. } => Bound::blank(data.len()),
            _ => Scopes::Owned(data.base().iter().map(|v| Scope::new(v.clone())).collect()),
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
        for (path, leaf) in partials.iter() {
            columns = columns.column(path.as_ref(), leaf.column());
        }
        let names: Vec<Arc<str>> = partials.iter().map(|(p, _)| p.clone()).collect();
        let bound = Bound {
            context,
            scopes,
            columns,
            probe: probe.cloned(),
            bind: Box::new(move |key: &str| {
                if let Some(at) = names.iter().position(|p| p.as_ref() == key) {
                    return Binding::Column(offset + at);
                }
                match data.binding(key).0 {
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
