use super::store::Store;
use super::Run;
use crate::compiled::census::Census;
use crate::compiled::exact::Attributes;
use crate::compiled::graph::call::Call;
use crate::compiled::graph::data::Data;
use crate::compiled::graph::plan::view::{Shape, M};
use crate::compiled::graph::plan::{ChildOp, Plan, SegPlan};
use crate::compiled::graph::{CompiledGraph, External, Host, Kind};
use crate::compiled::host::{NodeError, NodeHandlerExtensions};
use crate::compiled::leaf::{Array, Bits, Leaf};
use crate::model::DecisionNodeKind;
use crate::EvaluationError;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::Columns;
use zen_expression::Variable;
use zen_types::symbol::Symbol;
use zen_types::variable::VariableMap;

struct ChildInputs<'a> {
    values: Vec<Leaf<'a>>,
    present: Vec<Rc<[u64]>>,
}

struct Produced<'a> {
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
        let DecisionNodeKind::DecisionNode { content } = &step.node.kind else {
            return;
        };
        let count = positions.map_or(self.store.rows, |at| at.len());
        let indices = || positions.cloned().unwrap_or_else(|| (0..count).collect());
        let produced = match self.host.extensions.depth.saturating_add(1)
            >= self.host.extensions.settings.max_depth
        {
            true => Produced {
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
            false if self.trace.is_some() => {
                self.traced_child(seg, op, positions, &indices()).await
            }
            false => match self.columns(seg, op, positions) {
                Some(leaves) => {
                    Census::mark("columnar");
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
        let mut values = Vec::with_capacity(op.columns.len());
        let mut present = Vec::with_capacity(op.columns.len());
        for ((_, shape), column) in op.layout.columns.iter().zip(&op.columns) {
            let mut leaf = self.store.leaf(column.slot);
            let mut bits = self.store.mask(seg, column.present);
            if let Some(at) = positions {
                leaf = leaf.pick(at);
                bits = Bits::of(count, |i| Bits::get(&bits, at[i])).into();
            }
            if !Bits::full(&bits, 0, count) {
                leaf = Leaf::masked(leaf, &bits);
            }
            if matches!(shape, Shape::Num | Shape::Bool | Shape::Text)
                && Plan::tag(&leaf.column()) != *shape
            {
                return None;
            }
            values.push(leaf);
            present.push(bits);
        }
        Some(ChildInputs { values, present })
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
                leaves: Vec::new(),
                failed: Vec::new(),
            };
        };
        let columns = op.layout.columns.iter().zip(&inputs.values).fold(
            Columns::with_capacity(count, inputs.values.len()),
            |columns, ((path, _), leaf)| columns.deferred(path, leaf.column()),
        );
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
        let named: Vec<(&Arc<str>, Symbol, Leaf<'a>)> = op
            .nodes
            .iter()
            .flatten()
            .map(|(name, r)| (name, Symbol::from(name.as_ref()), self.store.leaf(r.slot)))
            .collect();
        let outer = self.parents;
        let entry = outer.and_then(|_| self.graph.input_name());
        let parents = |row: usize| -> Option<Variable> {
            op.nodes.as_ref()?;
            let source = positions.map_or(row, |at| at[row]);
            let mut map = VariableMap::with_capacity(named.len());
            for (original, name, leaf) in &named {
                let value = leaf.get(source);
                let value = match (&entry, outer) {
                    (Some(entry), Some(outer)) if *original == entry => match outer(source) {
                        Some(parent) => {
                            let view = value.depth_clone(1);
                            view.dot_insert(Variable::nodes_key().as_ref(), parent);
                            view
                        }
                        None => value,
                    },
                    _ => value,
                };
                map.insert(name.clone(), value);
            }
            Some(Variable::from_object(map))
        };
        let mut store = Store::new(&op.root, &columns, Vec::new(), &inputs.present);
        for (&parent, &child) in op.order.iter().zip(&op.root.masks.input_order) {
            let bits = self.store.mask(seg, parent);
            let bits = match positions {
                None => bits,
                Some(at) => Bits::of(count, |i| Bits::get(&bits, at[i])).into(),
            };
            store.produce(child, bits);
        }
        let mut run = Run {
            graph,
            layout: &op.layout,
            runner: std::mem::take(&mut self.runner),
            host: Host {
                content: &op.content,
                extensions: &extensions,
            },
            store,
            failures: Vec::new(),
            shreds: Vec::new(),
            parents: Some(&parents),
            trace: None,
            whole: false,
            nested: true,
        };
        Box::pin(run.walk(op.root.clone())).await;
        let Run {
            runner, mut store, ..
        } = run;
        self.runner = runner;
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
            let leaf = store.leaf(key.child.slot);
            let bits = store.mask(&op.root, key.child.present);
            produced.push((Self::detach(&leaf, count), bits));
        }
        Produced {
            leaves: produced,
            failed,
        }
    }

    fn detach<'x>(leaf: &Leaf<'_>, rows: usize) -> Leaf<'x> {
        match leaf {
            Leaf::Typed(array) => Leaf::Typed(array.clone()),
            Leaf::Any(values) => Leaf::Any(values.clone()),
            Leaf::Templated(templated) => Leaf::Templated(templated.clone()),
            other => {
                let positions: Vec<usize> = (0..rows).collect();
                Leaf::typed(Array::gather(&other.column(), &positions))
            }
        }
    }

    async fn fallback(
        &mut self,
        seg: &SegPlan,
        op: &ChildOp,
        content: &zen_types::decision::DecisionNodeContent,
        positions: Option<&Rc<[usize]>>,
        at: &Rc<[usize]>,
    ) -> Produced<'a> {
        let (_, inputs, nodes) = self.inputs(seg, Some(&op.view), &op.nodes, positions);
        let step = self.graph.step_at(op.node);
        let Some(step) = step else {
            return Produced {
                leaves: Vec::new(),
                failed: Vec::new(),
            };
        };
        let scoped = self
            .host
            .extensions
            .scoped(self.host.extensions.context.picked(at.clone()));
        let results = Box::pin(CompiledGraph::nested_results(
            step,
            content,
            &op.content,
            &inputs,
            &nodes,
            &scoped,
        ))
        .await;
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
            leaves: Self::child_keys(op, &values),
            failed,
        }
    }

    async fn traced_child(
        &mut self,
        seg: &SegPlan,
        op: &ChildOp,
        positions: Option<&Rc<[usize]>>,
        at: &Rc<[usize]>,
    ) -> Produced<'a> {
        let (_, inputs, nodes) = self.inputs(seg, Some(&op.view), &op.nodes, positions);
        let Some(step) = self.graph.step_at(op.node) else {
            return Produced {
                leaves: Vec::new(),
                failed: Vec::new(),
            };
        };
        let Kind::Host(external @ External::Decision(content)) = &step.kind else {
            return Produced {
                leaves: Vec::new(),
                failed: Vec::new(),
            };
        };
        let attributes = &content.transform_attributes;
        let sources = match attributes.pass_through {
            true => self.inputs(seg, Some(&op.input), &None, positions).1,
            false => Vec::new(),
        };
        let scoped = self
            .host
            .extensions
            .scoped(self.host.extensions.context.picked(at.clone()));
        let (results, walked) = Box::pin(CompiledGraph::hosted_traced(
            step, external, &inputs, &nodes, &scoped, false,
        ))
        .await;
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
        let finished = values
            .iter()
            .enumerate()
            .map(|(i, value)| match value {
                None => Variable::Null,
                Some(value) => Attributes::finish(
                    attributes.output_path.as_deref(),
                    attributes.pass_through,
                    sources.get(i).unwrap_or(&Variable::Null),
                    value.clone(),
                ),
            })
            .collect();
        let output = Data::plain((0..values.len()).collect(), finished);
        self.hosted_rows(op.node, at, &output, walked);
        Produced {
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
