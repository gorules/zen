//! Bind a child once per list layout. Item indices are compact, while
//! offsets, failures and observations retain the original parent row.
use super::{Invocation, Run, Store};
use crate::compiled::census::Census;
use crate::compiled::core::list::Spans;
use crate::compiled::exact::Attributes;
use crate::compiled::graph::call::Call;
use crate::compiled::graph::data::{Data, Layer};
use crate::compiled::graph::plan::run::{trace::Source, PlanTrace};
use crate::compiled::graph::plan::{EachChild, Layout, Plan, SegPlan};
use crate::compiled::graph::{CompiledGraph, Host};
use crate::compiled::host::{NodeError, NodeHandlerExtensions};
use crate::compiled::leaf::{Bits, Field, Items, Leaf, Mask, Records};
use crate::compiled::trace::collect::Fact;
use crate::model::DecisionNodeKind;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::Variable;
use zen_types::decision::DecisionNodeContent;
use zen_types::path::DotPath;
use zen_types::symbol::Symbol;

struct Batch<'a> {
    spans: Spans,
    fields: Vec<Field<'a>>,
    layout: Arc<Layout>,
    root: Arc<SegPlan>,
}

impl<'a> Run<'_, 'a> {
    pub(in crate::compiled::graph::plan::run) async fn each_child(
        &mut self,
        seg: &SegPlan,
        op: &EachChild,
        positions: Option<&Rc<[usize]>>,
    ) {
        let Some(step) = self.graph.step_at(op.node) else {
            return;
        };
        let DecisionNodeKind::DecisionNode { content } = &step.node.kind else {
            return;
        };
        let at: Rc<[usize]> = positions
            .cloned()
            .unwrap_or_else(|| (0..self.store.rows).collect());
        let list = self.store.value(seg, op.list);
        let batch = Call::compiled(&op.content).ok().and_then(|graph| {
            self.bind_items(seg, graph, content, &list, &at)
                .map(|batch| (graph, batch))
        });
        let leaf = if let Some((graph, batch)) = batch {
            Census::mark("columnar loop");
            self.execute_items(seg, op, graph, content, batch, at).await
        } else {
            // No child has executed yet. Irregular items, schema or scope
            // constraints must use exactly the existing ordered evaluator.
            Census::mark("batched loop");
            Census::movement("child loop fallback", at.len(), 0);
            let nodes = self.inputs(seg, None, &op.nodes, positions).2;
            let inputs: Vec<_> = at.iter().map(|&row| list.get(row)).collect();
            let extensions = self.host.extensions;
            let scoped = extensions.scoped(extensions.context.picked(at.clone()));
            let mut walked = self.trace.is_some().then(Vec::new);
            let results = Box::pin(CompiledGraph::nested(
                step,
                content,
                &inputs,
                &nodes,
                &scoped,
                walked.as_mut(),
                true,
            ))
            .await;
            let values = self.settle(results, &at);
            if let Some(walked) = walked {
                self.child_facts(op.node, at.clone(), walked);
            }
            self.store.place(Leaf::Any(values.into()), positions)
        };
        self.store.slots[op.out as usize] = Some(leaf);
    }

    fn bind_items(
        &mut self,
        seg: &SegPlan,
        graph: &CompiledGraph,
        content: &DecisionNodeContent,
        list: &Leaf<'a>,
        at: &[usize],
    ) -> Option<Batch<'a>> {
        #[cfg(test)]
        if crate::compiled::controls::Controls::get().row_children {
            return None;
        }
        let host = self.host.extensions;
        if host.depth.saturating_add(1) >= host.settings.max_depth {
            return None;
        }
        let input = crate::compiled::shred::Normalizer::child(list.clone());
        let source = match input.items() {
            Some(source) => source,
            None => {
                let (items, odd, reordered) = self.shredded(&input, self.store.rows)?;
                if reordered || at.iter().any(|&row| Bits::get(&odd, row)) {
                    return None;
                }
                Items::Records(items)
            }
        };
        // A null item has a different root from an empty object.
        if let Items::Input { column, .. } = &source {
            let items = column.items()?;
            if items
                .validity
                .is_some_and(|(bits, offset)| !Bits::full(bits, offset, items.len()))
            {
                return None;
            }
        }
        let mut missing = false;
        let (spans, picks) = Spans::select(
            at,
            source.count(),
            |row| source.range(row),
            |_| missing = true,
        );
        if missing || spans.len() > i32::MAX as usize {
            return None;
        }
        let mut fields = source.fields()?;
        let mut columns = Vec::with_capacity(fields.len());
        for (key, leaf, mask) in &mut fields {
            if !DotPath::plain(key.as_str()) || key.as_str().starts_with('$') {
                return None;
            }
            let shape = leaf
                .borrowed()
                .as_ref()
                .map(Plan::tag)
                .unwrap_or(crate::compiled::graph::plan::view::Shape::Dyn);
            columns.push((Arc::from(key.as_str()), shape));
            if let Some(picks) = &picks {
                *leaf = leaf.pick(picks);
                *mask = Bits::gather(mask, picks).into();
            }
            if !Bits::full(mask, 0, spans.len()) {
                *leaf = Leaf::masked(leaf.clone(), mask);
            }
        }
        let layout = Layout {
            clean: false,
            columns,
            order: Vec::new(),
        };
        let nested = &seg.nested;
        let stack = nested
            .stack
            .iter()
            .cloned()
            .chain([content.key.clone()])
            .collect();
        let (layout, bound) = graph
            .plan()
            .nested(graph, layout, nested.subgraphs.as_ref()?, stack);
        let root = bound.as_ref().as_ref().ok()?.clone();
        Census::movement(
            "child loop items",
            spans.len(),
            picks.as_deref().map_or(0, std::mem::size_of_val),
        );
        Some(Batch {
            spans,
            fields,
            layout,
            root,
        })
    }

    async fn execute_items(
        &mut self,
        seg: &SegPlan,
        op: &EachChild,
        graph: &CompiledGraph,
        content: &DecisionNodeContent,
        batch: Batch<'a>,
        at: Rc<[usize]>,
    ) -> Leaf<'a> {
        let Batch {
            spans,
            fields,
            layout,
            root,
        } = batch;
        let count = spans.len();
        if count == 0 {
            if self.trace.is_some() {
                let empty = vec![Fact::Items(Rc::from([])); at.len()];
                self.child_facts(op.node, at, empty);
            }
            let (offsets, valid) = spans.layout(&vec![false; self.store.rows]);
            return Leaf::Records(Rc::new(Records::new(
                self.store.rows,
                offsets,
                valid,
                vec![],
                None,
            )));
        }
        let step = self.graph.step_at(op.node).expect("bound decision");
        let call = Call {
            node: &step.node.id,
            key: &content.key,
            extensions: self.host.extensions,
        };
        let context = &self.host.extensions.context;
        let scoped = op.item_context.then(|| context.items(&spans.items()));
        let extensions = NodeHandlerExtensions {
            function_runtime: Default::default(),
            ..call.sub_extensions(&op.content, scoped.as_ref().unwrap_or(context))
        };
        let values: Vec<_> = fields.iter().map(|(_, leaf, _)| leaf.clone()).collect();
        let present = fields.iter().map(|(_, _, bits)| bits.clone()).collect();
        let store = Store::bound(&root, count, &values, present);
        let trace = self.trace.is_some().then(|| {
            let paths = layout
                .columns
                .iter()
                .map(|(path, _)| path.clone())
                .collect();
            let masks = fields
                .iter()
                .map(|(_, _, bits)| Mask::Bits(bits.clone()))
                .collect();
            let layer = Layer::new(paths, values, Some(masks));
            let data = Rc::new(Data::record(&(0..count).collect(), layer, None));
            Box::new(PlanTrace::new(
                graph.steps.len(),
                Source::Derived { data },
                true,
            ))
        });
        let history = op
            .nodes
            .as_ref()
            .map(|_| self.inputs(seg, None, &op.nodes, Some(&at)).2);
        let parents = |item: usize| {
            let (row, _) = spans.owner(item)?;
            history.as_ref()?.get(at.binary_search(&row).ok()?)?.clone()
        };
        let (store, facts) = self
            .invoke(Invocation {
                graph,
                layout: &layout,
                root: &root,
                store,
                host: Host {
                    content: &op.content,
                    extensions: &extensions,
                },
                parents: history
                    .as_ref()
                    .map(|_| &parents as super::super::Parents<'_>),
                trace,
                direct: false,
            })
            .await;
        let mut failed = vec![false; self.store.rows];
        let mut walked = facts.as_ref().map(|_| Vec::with_capacity(at.len()));
        let errors = store.errors.generation() != 0;
        if errors || facts.is_some() {
            for &(row, start, end) in spans.ranges() {
                let fault = if errors {
                    (start..end).find(|&item| store.errors.get(item).is_some())
                } else {
                    None
                };
                if let Some(item) = fault {
                    failed[row] = true;
                    let error = store.errors.get(item).unwrap();
                    self.store
                        .errors
                        .fault(row, NodeError::new(step.node.id.clone(), error.to_string()));
                }
                if let (Some(facts), Some(walked)) = (&facts, &mut walked) {
                    walked.push(match fault {
                        Some(item) => facts[item].clone(),
                        None => Fact::Items(Rc::from(&facts[start..end])),
                    });
                }
            }
        }
        if let Some(walked) = walked {
            self.child_facts(op.node, at, walked);
        }
        let pass = content.transform_attributes.pass_through;
        if let Some(output) = Self::item_fields(&store, &fields, pass) {
            let (offsets, valid) = spans.layout(&failed);
            return Leaf::Records(Rc::new(Records::new(
                self.store.rows,
                offsets,
                valid,
                output,
                None,
            )));
        }
        // A dynamic output or an overlapping patch can require ordered
        // object merges. Only convert the output, never replay a child.
        Census::movement("child loop result rows", count, 0);
        let output = Self::assemble(store, false, true);
        let mut arrays = vec![Variable::Null; self.store.rows];
        for &(row, start, end) in spans.ranges() {
            if failed[row] {
                continue;
            }
            let items = (start..end)
                .map(|item| {
                    let value = output.row(item);
                    if !pass {
                        return value;
                    }
                    let input = Variable::empty_object();
                    for (key, leaf, mask) in &fields {
                        if Bits::get(mask, item) {
                            input.dot_insert(key.as_str(), leaf.get(item));
                        }
                    }
                    Attributes::item(true, &input, value)
                })
                .collect::<Vec<_>>();
            arrays[row] = Variable::from_array(items);
        }
        Leaf::Any(arrays.into())
    }

    fn item_fields(store: &Store<'a>, fields: &[Field<'a>], pass: bool) -> Option<Vec<Field<'a>>> {
        let [group] = store.groups.as_slice() else {
            return None;
        };
        if group.materialized || group.positions.is_some() {
            return None;
        }
        let mut result = if pass {
            fields.to_vec()
        } else {
            Vec::with_capacity(group.leaves.len())
        };
        for (name, leaf, present) in &group.leaves {
            if !DotPath::plain(name) || name.is_empty() {
                return None;
            }
            if pass {
                if let Some((_, original, _)) =
                    fields.iter().find(|(k, _, _)| k.as_str() == name.as_ref())
                {
                    if !original.same(leaf) {
                        return None;
                    }
                    continue;
                }
            }
            let mut bits = leaf.valued(store.rows);
            if let Some(present) = present {
                Bits::and(&mut bits, present);
            }
            result.push((Symbol::from(name.as_ref()), leaf.clone(), bits.into()));
        }
        Some(result)
    }
}
