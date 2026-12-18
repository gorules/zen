use super::store::{Flat, Layered, Store};
use super::Run;
use crate::compiled::census::Census;
use crate::compiled::graph::data::{Data, Layer};
use crate::compiled::graph::plan::view::{Node, Ref, M};
use crate::compiled::graph::plan::{Invoke, RowsOp, SegPlan};
use crate::compiled::graph::{CompiledGraph, External, Kind};
use crate::compiled::host::NodeError;
use crate::compiled::leaf::Mask;
use crate::compiled::leaf::{Bits, Leaf};
use crate::compiled::shred::Shredder;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::Variable;
use zen_types::symbol::Symbol;
use zen_types::variable::VariableMap;

// A custom host can echo its injected history. A later join or pass-through
// may return that same object again. Track identity for the duration of the
// trace without holding the history alive or hiding user-created values.
type Context = std::cell::RefCell<VariableMap>;

#[derive(Default)]
pub(super) struct TraceHistory {
    hidden: ahash::HashMap<*const Context, std::rc::Weak<Context>>,
}

impl TraceHistory {
    fn custom(&mut self, value: &Variable, nodes: Option<&Variable>) -> Variable {
        if let (Variable::Object(output), Some(Variable::Object(context))) = (value, nodes) {
            if matches!(output.borrow().get_str("$nodes"), Some(Variable::Object(history)) if Rc::ptr_eq(history, context))
            {
                // The weak handle prevents reuse of this address until the trace ends.
                self.hidden
                    .insert(Rc::as_ptr(context), Rc::downgrade(context));
            }
        }
        self.visible(value).unwrap_or_else(|| value.clone())
    }

    fn visible(&self, value: &Variable) -> Option<Variable> {
        let Variable::Object(output) = value else {
            return None;
        };
        let output = output.borrow();
        let Variable::Object(context) = output.get_str("$nodes")? else {
            return None;
        };
        if !self.hidden.contains_key(&Rc::as_ptr(context)) {
            return None;
        }
        let mut visible = output.clone();
        visible.remove_str("$nodes");
        Some(Variable::from_object(visible))
    }

    pub(super) fn project(&self, values: &mut Rc<[Variable]>) {
        if self.hidden.is_empty() {
            return;
        }
        for index in 0..values.len() {
            if let Some(visible) = self.visible(&values[index]) {
                Rc::make_mut(values)[index] = visible;
            }
        }
    }
}

// The outer frame is needed only for dynamic history reads. Direct Lane
// bindings already point into the local view, including $nodes.input.x.
pub(super) struct History<'r, 'a> {
    fields: Vec<(Symbol, Leaf<'a>, bool)>,
    outer: Option<super::Parents<'r>>,
}

impl History<'_, '_> {
    pub(super) fn row(&self, row: usize) -> Variable {
        let mut map = VariableMap::with_capacity(self.fields.len());
        for (name, leaf, entry) in &self.fields {
            let mut value = leaf.get(row);
            if *entry {
                if let Some(parent) = self.outer.and_then(|outer| outer(row)) {
                    value = value.depth_clone(1);
                    value.dot_insert(Variable::nodes_key().as_ref(), parent);
                }
            }
            map.insert(name.clone(), value);
        }
        Variable::from_object(map)
    }
}

impl<'r, 'a> Run<'r, 'a> {
    pub(super) fn history(&self, nodes: &Option<Vec<(Arc<str>, Ref)>>) -> Option<History<'r, 'a>> {
        let nodes = nodes.as_ref()?;
        let entry = self.parents.and_then(|_| self.graph.input_name());
        let fields = nodes
            .iter()
            .map(|(name, r)| {
                (
                    Symbol::from(name.as_ref()),
                    self.store.leaf(r.slot),
                    entry.as_ref() == Some(name),
                )
            })
            .collect();
        Some(History {
            fields,
            outer: self.parents,
        })
    }

    pub(super) fn flattened(&mut self, r: Ref, positions: Option<&Rc<[usize]>>) -> Vec<Flat<'a>> {
        let leaf = self.store.leaf(r.slot);
        let rows = self.store.rows;
        let leaf = match self.host.extensions.depth {
            0 => CompiledGraph::cleaned(&leaf),
            _ => leaf,
        };
        let mut shredder = Shredder::new(rows);
        let at: Box<dyn Iterator<Item = usize>> = match positions {
            Some(positions) => Box::new(positions.iter().copied()),
            None => Box::new(0..rows),
        };
        for row in at {
            if !self.store.errors.ok(row) {
                continue;
            }
            shredder.kept(&leaf.get(row), 0, row);
        }
        shredder.exact_leaves()
    }

    pub(super) fn rooted(&mut self, r: Ref, positions: Option<&Rc<[usize]>>) -> Vec<Flat<'a>> {
        let leaf = self.store.leaf(r.slot);
        let rows = self.store.rows;
        let mut values = vec![Variable::Null; rows];
        let at: Box<dyn Iterator<Item = usize>> = match positions {
            Some(positions) => Box::new(positions.iter().copied()),
            None => Box::new(0..rows),
        };
        for row in at {
            if !self.store.errors.ok(row) {
                continue;
            }
            // The cleaner must not change the trace. A child hands its
            // parent a fresh root with the row's nested aliases intact.
            let value = leaf.get(row);
            let value = if self.host.extensions.depth == 0 {
                crate::compiled::graph::snapshot::snapshot(&value)
            } else {
                value.depth_clone(1)
            };
            // Ending reduction has already applied null deletions. An object
            // replacing an array is a value, not an additional merge patch.
            values[row] = value;
        }
        vec![(Arc::from(""), Leaf::Any(values.into()), None)]
    }

    pub(super) fn materialize(&mut self, seg: &SegPlan, view: &Node) -> Leaf<'a> {
        if let Some(leaf) = view
            .leaf
            .filter(|leaf| leaf.present == M::All && view.fields.is_empty())
        {
            return self.store.leaf(leaf.slot);
        }
        let shape = self.store.shape(seg, view);
        Leaf::Any(Store::objects(&shape, self.store.rows, None).into())
    }

    pub(super) fn layer(
        &mut self,
        seg: &SegPlan,
        node: &Node,
        prefix: Option<&str>,
        out: &mut Vec<Layered<'a>>,
    ) -> Option<Vec<u64>> {
        if node.order.is_some() {
            return None;
        }
        match (node.leaf, node.fields.is_empty()) {
            (Some(_), false) => None,
            (Some(r), true) => {
                let bits = self.store.mask(seg, r.present);
                out.push((
                    Arc::from(prefix.unwrap_or_default()),
                    self.store.leaf(r.slot),
                    bits.clone(),
                ));
                Some(bits.to_vec())
            }
            (None, empty) => {
                let mut any = vec![0u64; self.store.words];
                for (key, child) in &node.fields {
                    let path = match prefix {
                        None => key.to_string(),
                        Some(prefix) => format!("{prefix}.{key}"),
                    };
                    let bits = self.layer(seg, child, Some(&path), out)?;
                    any.iter_mut().zip(&bits).for_each(|(a, b)| *a |= b);
                }
                let obj = self.store.mask(seg, node.obj.unwrap_or(M::None));
                let agrees = match (empty, prefix.is_none()) {
                    (_, true) => obj
                        .iter()
                        .zip(self.store.ones.iter())
                        .all(|(o, one)| o == one),
                    (true, false) => Bits::none(&obj),
                    (false, false) => obj.as_ref() == any.as_slice(),
                };
                agrees.then_some(any)
            }
        }
    }

    pub(super) fn columnar(
        &mut self,
        seg: &SegPlan,
        view: &Node,
        positions: Option<&Rc<[usize]>>,
    ) -> Option<Data<'a>> {
        let mut leaves = Vec::new();
        self.layer(seg, view, None, &mut leaves)?;
        if leaves.iter().any(|(path, _, _)| path.is_empty()) {
            return None;
        }
        let rows = positions.map_or(self.store.rows, |p| p.len());
        let mut paths = Vec::with_capacity(leaves.len());
        let mut columns = Vec::with_capacity(leaves.len());
        let mut present = Vec::with_capacity(leaves.len());
        for (path, leaf, bits) in leaves {
            paths.push(path);
            let mask = Mask::Bits(bits);
            match positions {
                Some(positions) => {
                    columns.push(leaf.pick(positions));
                    present.push(mask.pick(positions));
                }
                None => {
                    columns.push(leaf);
                    present.push(mask);
                }
            }
        }
        let local: Rc<[usize]> = (0..rows).collect();
        Some(Data::record(
            &local,
            Layer::new(paths.into(), columns, Some(present)),
            None,
        ))
    }

    pub(super) fn settle(
        &mut self,
        results: Vec<Result<Variable, NodeError>>,
        at: &[usize],
    ) -> Vec<Variable> {
        results
            .into_iter()
            .zip(at)
            .map(|(result, &row)| match result {
                Ok(value) => value,
                Err(error) => {
                    self.store.errors.fault(row, error);
                    Variable::Null
                }
            })
            .collect()
    }

    pub(super) fn inputs(
        &mut self,
        seg: &SegPlan,
        input: Option<&Node>,
        nodes: &Option<Vec<(Arc<str>, Ref)>>,
        positions: Option<&Rc<[usize]>>,
    ) -> (Vec<usize>, Vec<Variable>, Vec<Option<Variable>>) {
        let at: Vec<usize> = match positions {
            Some(positions) => positions.to_vec(),
            None => (0..self.store.rows).collect(),
        };
        let inputs = match input {
            Some(view) => {
                let leaf = self.materialize(seg, view);
                at.iter().map(|&row| leaf.get(row)).collect()
            }
            None => Vec::new(),
        };
        let objects = match self.history(nodes) {
            Some(history) => at.iter().map(|&row| Some(history.row(row))).collect(),
            None => Vec::new(),
        };
        (at, inputs, objects)
    }

    // Row-owned aliases, schema validation and dynamic selectors require
    // whole receivers. Bind them once, then call the linked graph program.
    pub(super) async fn receiver(
        &mut self,
        seg: &SegPlan,
        call: &Invoke,
        positions: Option<&Rc<[usize]>>,
    ) {
        let op = &call.receiver;
        let step = self.graph.step_at(op.node).expect("bound decision");
        let (at, inputs, nodes) = self.inputs(seg, Some(&op.view), &op.nodes, positions);
        let extensions = self.host.extensions;
        let scoped = extensions.scoped(extensions.context.rows(&at));
        let mut walked = self.trace.is_some().then(|| Vec::with_capacity(at.len()));
        let results = CompiledGraph::nested(
            step,
            &call.target,
            &inputs,
            &nodes,
            &scoped,
            walked.as_mut(),
            crate::compiled::graph::batched::CallBoundary::Node,
            call.callee.as_ref(),
            seg.nested.subgraphs.as_ref(),
        )
        .await;
        let values: Rc<[Variable]> = self.settle(results, &at).into();
        if let Some(walked) = walked {
            let output = Data::plain((0..values.len()).collect(), values.clone());
            self.hosted_rows(op.node, &at, &output, walked);
        }
        self.store.slots[op.out as usize] = Some(self.store.place(Leaf::Any(values), positions));
    }

    pub(super) async fn rows(
        &mut self,
        seg: &SegPlan,
        op: &RowsOp,
        positions: Option<&Rc<[usize]>>,
    ) {
        let graph = self.graph;
        let Some(step) = graph.step_at(op.node) else {
            return;
        };
        let data = match step.kind {
            Kind::Output => self.columnar(seg, &op.view, positions),
            _ => None,
        };
        if let (Kind::Output, Some(data)) = (&step.kind, &data) {
            let nodes = self.inputs(seg, None, &op.nodes, positions).2;
            Census::mark("validate");
            let failures = graph
                .validate_input(step, data, &nodes, self.host.content, self.host.extensions)
                .await;
            for (i, message) in failures {
                let row = positions.map_or(i, |p| p[i]);
                self.store.errors.fail(row, &step.node, Rc::from(message));
            }
            return;
        }
        let (at, inputs, nodes) = self.inputs(
            seg,
            data.is_none().then_some(&op.view),
            &op.nodes,
            positions,
        );
        let values: Vec<Variable> = match &step.kind {
            Kind::Host(external) => {
                Census::mark("hosted");
                let scoped = self
                    .host
                    .extensions
                    .scoped(self.host.extensions.context.rows(&at));
                let mut walked = self
                    .trace
                    .is_some()
                    .then(|| Vec::with_capacity(inputs.len()));
                let results = Box::pin(CompiledGraph::hosted(
                    step,
                    external,
                    &inputs,
                    &nodes,
                    &scoped,
                    walked.as_mut(),
                ))
                .await;
                let values = self.settle(results, &at);
                if let (Some(walked), Some(trace)) = (walked, self.trace.as_mut()) {
                    let recorded = match external {
                        External::Custom(_) => values
                            .iter()
                            .enumerate()
                            .map(|(i, v)| {
                                trace
                                    .history
                                    .custom(v, nodes.get(i).and_then(Option::as_ref))
                            })
                            .collect(),
                        _ => values.clone().into(),
                    };
                    let output = Data::plain((0..values.len()).collect(), recorded);
                    self.hosted_rows(op.node, &at, &output, walked);
                }
                values
            }
            _ => {
                Census::mark("bounded");
                let (values, failures) = graph
                    .bounded(
                        step,
                        &inputs,
                        &nodes,
                        self.host.content,
                        self.host.extensions,
                    )
                    .await;
                for (i, message) in failures {
                    self.store.errors.fail(at[i], &step.node, Rc::from(message));
                }
                values
            }
        };
        self.emitted(op, values, positions);
    }

    fn emitted(&mut self, op: &RowsOp, values: Vec<Variable>, positions: Option<&Rc<[usize]>>) {
        let leaf = self.store.place(Leaf::Any(values.into()), positions);
        self.store.slots[op.out as usize] = Some(leaf);
    }

    pub(super) fn counted(&self, op: &RowsOp, positions: Option<&Rc<[usize]>>) {
        let kind = self.graph.step_at(op.node).map_or("?", |step| step.label());
        let rows = positions.map_or(self.store.rows, |p| p.len());
        Census::record(
            format!("{kind} | {} | {}", op.refusal, Census::path()),
            rows,
            Census::elapsed(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_trace_omits_only_the_injected_history() {
        let history = Variable::empty_object();
        let output = Variable::empty_object();
        output.dot_insert("$nodes", history.clone());
        output.dot_insert("data", Variable::Bool(true));

        let mut projection = TraceHistory::default();
        let trace = projection.custom(&output, Some(&history));
        assert!(trace.dot("$nodes").is_none());
        assert_eq!(trace.dot("data"), Some(Variable::Bool(true)));
        assert!(output.dot("$nodes").is_some());

        // Equal contents alone do not identify a reference to the context.
        let independent = Variable::empty_object();
        let distinct = Variable::empty_object();
        distinct.dot_insert("$nodes", independent);
        let mut rows: Rc<[Variable]> = Rc::from([output.clone(), distinct]);
        projection.project(&mut rows);
        assert!(rows[0].dot("$nodes").is_none());
        assert!(rows[1].dot("$nodes").is_some());
        assert!(output.dot("$nodes").is_some());
    }
}
