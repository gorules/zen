mod fields;
mod items;
mod objects;
use super::store::{InputDates, Store};
use super::Run;
use crate::compiled::census::Census;
use crate::compiled::graph::call::Call;
use crate::compiled::graph::data::Data;
use crate::compiled::graph::plan::view::{Shape, M};
use crate::compiled::graph::plan::{ChildOp, Plan, SegPlan};
use crate::compiled::graph::{CompiledGraph, Host, Kind};
use crate::compiled::host::{NodeError, NodeHandlerExtensions};
use crate::compiled::leaf::{Bits, Leaf};
use crate::compiled::trace::{batch::Traces, collect::Fact};
use crate::EvaluationError;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::Variable;

struct ChildInputs<'a> {
    dates: InputDates,
    values: Vec<Leaf<'a>>,
    present: Vec<Rc<[u64]>>,
}

struct Invocation<'r, 'a> {
    graph: &'r CompiledGraph,
    layout: &'r super::Layout,
    root: &'r Arc<SegPlan>,
    store: Store<'a>,
    host: Host<'r>,
    parents: Option<super::Parents<'r>>,
    trace: Option<Box<super::PlanTrace<'a>>>,
    // A direct call has statically known output slots. A loop may finish
    // on several branches, in which case it consumes ordered groups.
    direct: bool,
}

struct Produced<'a> {
    record: Option<Vec<crate::compiled::leaf::Field<'a>>>,
    leaves: Vec<(Leaf<'a>, Rc<[u64]>)>,
    failed: Vec<(usize, NodeError)>,
}

impl CompiledGraph {
    pub(in crate::compiled::graph) fn input_name(&self) -> Option<Arc<str>> {
        self.input_step().map(|step| step.node.name.clone())
    }
}

impl<'a> Run<'_, 'a> {
    pub(super) async fn child(
        &mut self,
        seg: &SegPlan,
        op: &ChildOp,
        positions: Option<&Rc<[usize]>>,
    ) {
        let graph = self.graph;
        let Some(step) = graph.step_at(op.node) else {
            return;
        };
        let Kind::Decision(content) = &step.kind else {
            return;
        };
        let count = positions.map_or(self.store.rows, |at| at.len());
        // The compiler has proved identical bindings and a deterministic,
        // read-only child. Reuse is local to this activation, including its
        // selection and observation. Keep each call site's own output patch.
        if let Some(index) = op.previous {
            let previous = &seg.pool.call[index];
            if self.store.errors.generation() == 0
                && self.reuse_observation(seg, previous.node, op.node, positions)
            {
                for (from, to) in previous.keys.iter().zip(&op.keys) {
                    let bits = self.store.mask(seg, from.present);
                    self.store.slots[to.out as usize] = Some(self.store.leaf(from.out));
                    self.store.produce(to.present, bits);
                }
                Census::movement("reused child", count, 0);
                return;
            }
        }
        let indices = || positions.cloned().unwrap_or_else(|| (0..count).collect());
        let produced = match self.host.extensions.depth.saturating_add(1)
            >= self.host.extensions.settings.max_depth
        {
            true => Produced {
                record: None,
                leaves: Vec::new(),
                failed: (0..count)
                    .map(|i| {
                        (
                            i,
                            NodeError::new(
                                step.node.id.clone(),
                                EvaluationError::DepthLimitExceeded.to_string(),
                            ),
                        )
                    })
                    .collect(),
            },
            false => match self.columns(seg, op, positions) {
                Some(leaves) => {
                    Census::mark("columnar");
                    Census::movement("bound child", count, 0);
                    if content.transform_attributes.input_field.is_some() {
                        Census::movement("projected argument", count, 0);
                    }
                    self.nested(seg, op, &step.node.id, content, positions, leaves)
                        .await
                }
                None => {
                    Census::mark("batched");
                    Census::movement("child fallback", count, 0);
                    self.fallback(seg, op, content, positions, &indices()).await
                }
            },
        };
        if let Some(fields) = produced.record {
            let key = &op.keys[0];
            self.store.record(key.out, fields);
            self.store.produce(key.present, self.store.ones.clone());
            return;
        }
        let mut failures = Vec::with_capacity(produced.failed.len());
        for (i, error) in produced.failed {
            failures.push(i);
            self.store
                .errors
                .fault(positions.map_or(i, |at| at[i]), error);
        }
        let mut leaves = produced.leaves.into_iter();
        for key in &op.keys {
            let (leaf, mut bits) = leaves
                .next()
                .unwrap_or_else(|| (Leaf::nulls(count), Rc::from(vec![0u64; count.div_ceil(64)])));
            if !key.empty && !key.path.is_empty() && !key.path.contains('.') {
                let valued = leaf.valued(count);
                Rc::make_mut(&mut bits)
                    .iter_mut()
                    .zip(&valued)
                    .for_each(|(b, v)| *b &= v);
            }
            if !failures.is_empty() {
                let mask = Rc::make_mut(&mut bits);
                for &i in &failures {
                    Bits::set(mask, i, false);
                }
            }
            let spread = self.store.spread(&bits, positions);
            self.store.slots[key.out as usize] = Some(self.store.place(leaf, positions));
            self.store.produce(key.present, spread);
        }
    }

    fn columns(
        &mut self,
        seg: &SegPlan,
        op: &ChildOp,
        positions: Option<&Rc<[usize]>>,
    ) -> Option<ChildInputs<'a>> {
        #[cfg(test)]
        if crate::compiled::controls::Controls::get().row_children {
            return None;
        }
        let count = positions.map_or(self.store.rows, |at| at.len());
        let root = self.store.mask(seg, op.view.obj.unwrap_or(M::None));
        if !Bits::full(&root, 0, self.store.rows)
            && positions.is_none_or(|at| at.iter().any(|&row| !Bits::get(&root, row)))
        {
            return None;
        }
        // The planner already bound these slots in child layout order.
        let mut dates = InputDates::Normalized;
        let mut values = Vec::with_capacity(op.columns.len());
        let mut present = Vec::with_capacity(op.columns.len());
        for ((_, shape), column) in op.layout.columns.iter().zip(&op.columns) {
            let (mut leaf, checked) = self
                .store
                .child_argument(self.store.leaf(column.slot), op.inherited);
            if checked == InputDates::Unchecked {
                dates = InputDates::Unchecked;
            }
            // Check the physical type before narrowing the row set. Asking
            // a picked leaf for a dense column here would gather unused fields.
            if matches!(shape, Shape::Num | Shape::Bool | Shape::Text)
                && Plan::tag(&leaf.borrowed().unwrap_or_else(|| leaf.lane_column())) != *shape
            {
                return None;
            }
            let mut bits = self.store.mask(seg, column.present);
            if let Some(at) = positions {
                leaf = leaf.pick(at);
                bits = Bits::of(count, |i| Bits::get(&bits, at[i])).into();
            }
            if !Bits::full(&bits, 0, count) {
                leaf = Leaf::masked(leaf, &bits);
            }
            values.push(leaf);
            present.push(bits);
        }
        Some(ChildInputs {
            values,
            present,
            dates,
        })
    }

    async fn nested(
        &mut self,
        seg: &SegPlan,
        op: &ChildOp,
        id: &Arc<str>,
        content: &zen_types::decision::DecisionNodeContent,
        positions: Option<&Rc<[usize]>>,
        inputs: ChildInputs<'a>,
    ) -> Produced<'a> {
        let count = positions.map_or(self.store.rows, |at| at.len());
        let Ok(graph) = Call::compiled(&op.content) else {
            return Produced {
                record: None,
                leaves: Vec::new(),
                failed: Vec::new(),
            };
        };
        let call = Call {
            node: id,
            key: &content.key,
            extensions: self.host.extensions,
        };
        let context = &self.host.extensions.context;
        let picked = positions.map(|at| context.picked(at.clone()));
        let extensions = NodeHandlerExtensions {
            function_runtime: Default::default(),
            ..call.sub_extensions(&op.content, picked.as_ref().unwrap_or(context))
        };
        let history = self.history(&op.nodes);
        let parents = |row: usize| Some(history.as_ref()?.row(positions.map_or(row, |at| at[row])));
        let mut store = Store::bound(
            &op.root,
            count,
            &inputs.values,
            inputs.present,
            inputs.dates,
        );
        for (&parent, &child) in op.order.iter().zip(&op.root.masks.input_order) {
            let bits = self.store.mask(seg, parent);
            let bits = match positions {
                None => bits,
                Some(at) => Bits::of(count, |i| Bits::get(&bits, at[i])).into(),
            };
            store.produce(child, bits);
        }
        let trace = self.trace.is_some().then(|| {
            // The parent consumes every nested trace immediately. Build the
            // selected inputs once, in child order, without a second gather.
            let shape = self.store.shape(seg, &op.view);
            let requests = Store::objects(&shape, count, positions.map(|p| &**p));
            let source = super::trace::Source::Rows {
                requests: requests.into(),
                shared: true,
            };
            Box::new(super::PlanTrace::new(graph.steps.len(), source, false))
        });
        let (mut store, walked) = self
            .run_child(Invocation {
                graph,
                layout: &op.layout,
                root: &op.root,
                store,
                host: Host {
                    content: &op.content,
                    extensions: &extensions,
                },
                parents: op.nodes.as_ref().map(|_| &parents as super::Parents<'_>),
                trace,
                direct: matches!(&op.root.end, super::SegEnd::Finish(_)),
            })
            .await;
        if let Some(walked) = walked {
            let rows = positions.cloned().unwrap_or_else(|| (0..count).collect());
            self.child_facts(op.node, rows, walked);
        }
        let failed = if store.errors.generation() == 0 {
            Vec::new()
        } else {
            (0..count)
                .filter_map(|row| {
                    let error = store.errors.get(row)?;
                    Some((row, NodeError::new(id.clone(), error.to_string())))
                })
                .collect()
        };
        let mut produced = Vec::with_capacity(op.keys.len());
        for key in &op.keys {
            if let Some(child) = key.child {
                let leaf = store.leaf(child.slot);
                let bits = store.mask(&op.root, child.present);
                produced.push((leaf, bits));
            } else {
                if positions.is_none() {
                    if let Some(fields) = store.branch_fields() {
                        Census::movement("branch projection", count, 0);
                        return Produced {
                            record: Some(fields),
                            leaves: Vec::new(),
                            failed,
                        };
                    }
                }
                // A dynamic ending is one whole output. Preserve the
                // insertion order of each branch for keys() and values().
                let present = store.ones.clone();
                let output = Self::assemble(store, false, true);
                let values = (0..count).map(|row| output.row(row)).collect();
                Census::movement("child result rows", count, 0);
                produced.push((Leaf::Any(values), present));
                break;
            }
        }
        Produced {
            record: None,
            leaves: produced,
            failed,
        }
    }

    async fn run_child(&mut self, frame: Invocation<'_, 'a>) -> (Store<'a>, Option<Vec<Fact>>) {
        let Invocation {
            graph,
            layout,
            root,
            store,
            host,
            parents,
            trace,
            direct,
        } = frame;
        let mut run = Run {
            graph,
            layout,
            runner: std::mem::take(&mut self.runner),
            read_only: self.read_only,
            share_snapshots: false,
            host,
            store,
            failures: Vec::new(),
            shreds: Vec::new(),
            parents,
            trace,
            whole: !direct,
            nested: direct,
        };
        Box::pin(run.execute(root.clone())).await;
        self.runner = run.runner;
        let walked = run.trace.and_then(|trace| {
            if let Some(reason) = trace.refused {
                self.refuse(reason);
                return None;
            }
            let count = run.store.rows;
            let mut traces = Traces::new(graph.template().clone(), graph.steps.len(), count);
            traces.events = trace.events;
            let walked = traces.levels().map(Fact::sub).collect();
            Some(walked)
        });
        (run.store, walked)
    }

    async fn fallback(
        &mut self,
        seg: &SegPlan,
        op: &ChildOp,
        content: &zen_types::decision::DecisionNodeContent,
        positions: Option<&Rc<[usize]>>,
        at: &Rc<[usize]>,
    ) -> Produced<'a> {
        let source = op.caller.as_deref().unwrap_or(&op.view);
        let (_, inputs, nodes) = self.inputs(seg, Some(source), &op.nodes, positions);
        let step = self.graph.step_at(op.node);
        let Some(step) = step else {
            return Produced {
                record: None,
                leaves: Vec::new(),
                failed: Vec::new(),
            };
        };
        let scoped = self
            .host
            .extensions
            .scoped(self.host.extensions.context.picked(at.clone()));
        let mut walked = self.trace.is_some().then(Vec::new);
        let results = if op.caller.is_some() {
            Box::pin(CompiledGraph::nested(
                step,
                content,
                &inputs,
                &nodes,
                &scoped,
                walked.as_mut(),
                crate::compiled::graph::batched::CallBoundary::SelectArgument,
                Ok(&op.content),
                seg.nested.subgraphs.as_ref(),
            ))
            .await
        } else {
            Box::pin(CompiledGraph::nested_results(
                step,
                content,
                &op.content,
                seg.nested.subgraphs.as_ref(),
                &inputs,
                &nodes,
                &scoped,
                walked.as_mut(),
            ))
            .await
        };
        if let Some(walked) = walked {
            self.child_facts(op.node, at.clone(), walked);
        }
        let mut failed = Vec::new();
        let values: Vec<Option<Variable>> = results
            .into_iter()
            .enumerate()
            .map(|(i, result)| match result {
                Ok(value) => Some(value),
                Err(error) => {
                    failed.push((i, error));
                    None
                }
            })
            .collect();
        Produced {
            record: None,
            leaves: Self::child_keys(op, &values),
            failed,
        }
    }

    fn child_keys(op: &ChildOp, values: &[Option<Variable>]) -> Vec<(Leaf<'a>, Rc<[u64]>)> {
        let count = values.len();
        op.keys
            .iter()
            .map(|key| {
                let mut bits = vec![0u64; count.div_ceil(64)];
                let column: Vec<Variable> = values
                    .iter()
                    .enumerate()
                    .map(|(i, value)| {
                        let found = value.as_ref().and_then(|value| match key.path.is_empty() {
                            true => Some(value.clone()),
                            false => Data::lookup(value, &key.path),
                        });
                        match found {
                            Some(found) => {
                                Bits::set(&mut bits, i, true);
                                found
                            }
                            None => Variable::Null,
                        }
                    })
                    .collect();
                (Leaf::Any(column.into()), Rc::<[u64]>::from(bits))
            })
            .collect()
    }

    pub(super) fn measured(&self, positions: Option<&Rc<[usize]>>) {
        let rows = positions.map_or(self.store.rows, |p| p.len());
        Census::record(
            format!("decision | child | {}", Census::path()),
            rows,
            Census::elapsed(),
        );
    }
}
