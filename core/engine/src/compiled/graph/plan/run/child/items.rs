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
use crate::compiled::leaf::{Bits, Field, Items, Leaf, Mask, Nested, Records, Segments};
use crate::compiled::trace::collect::Fact;
use crate::model::DecisionNodeKind;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::Variable;
use zen_types::decision::DecisionNodeContent;
use zen_types::path::DotPath;
use zen_types::symbol::Symbol;

struct ItemColumns<'a> {
    spans: Spans,
    fields: Vec<Field<'a>>,
    layout: Layout,
}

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
            self.execute_items(op, graph, content, batch, at).await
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
        // A parent schema does not follow the list into the child.
        // Normalize before choosing between fields and whole items.
        let input = crate::compiled::shred::Normalizer::child(list.clone());
        let ItemColumns {
            spans,
            fields,
            layout,
        } = self
            .item_columns(&input, at)
            .or_else(|| Self::whole_items(&input, at))?;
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
        Some(Batch {
            spans,
            fields,
            layout,
            root,
        })
    }

    fn item_columns(&mut self, input: &Leaf<'a>, at: &[usize]) -> Option<ItemColumns<'a>> {
        let source = match input.items() {
            Some(source) => source,
            None => {
                let (items, odd, reordered) = self.shredded(input, self.store.rows)?;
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
        Census::movement(
            "child loop items",
            spans.len(),
            picks.as_deref().map_or(0, std::mem::size_of_val),
        );
        Some(ItemColumns {
            spans,
            fields,
            layout: Layout {
                clean: false,
                columns,
                order: Vec::new(),
            },
        })
    }

    // A heterogeneous list still has one well-defined column: the item
    // itself. Bind the same empty path used by Shelved::whole. In particular
    // a null item is present, and is distinct from an empty record.
    fn whole_items(list: &Leaf<'a>, at: &[usize]) -> Option<ItemColumns<'a>> {
        let mut spans = Spans::new(at.len());
        let mut values = Vec::new();
        for &row in at {
            let value = list.get(row);
            let array = value.as_array()?;
            let items = array.borrow();
            if items.len() > i32::MAX as usize - values.len() {
                return None;
            }
            values.extend(items.iter().cloned());
            spans.finish_row(row, values.len());
        }
        let mask = Bits::ones(values.len()).into();
        Census::movement(
            "whole child items",
            values.len(),
            std::mem::size_of_val(values.as_slice()),
        );
        Some(ItemColumns {
            spans,
            fields: vec![(Symbol::from(""), Leaf::Any(values.into()), mask)],
            layout: Layout {
                clean: false,
                columns: vec![(
                    Arc::from(""),
                    crate::compiled::graph::plan::view::Shape::Dyn,
                )],
                order: Vec::new(),
            },
        })
    }

    async fn execute_items(
        &mut self,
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
        let whole = match fields.as_slice() {
            [(name, Leaf::Any(items), _)] if name.is_empty() => Some(items),
            _ => None,
        };
        let trace = self.trace.is_some().then(|| {
            if let Some(items) = whole {
                return Box::new(PlanTrace::new(
                    graph.steps.len(),
                    Source::Rows {
                        requests: items.clone(),
                        shared: true,
                    },
                    true,
                ));
            }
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
        // Siblings see the same parent snapshot. A child using only
        // column reads never constructs it or allocates the cache.
        let history = self.history(&op.nodes);
        let parent_rows = self.store.rows;
        let cache = std::cell::OnceCell::new();
        let parents = |item: usize| {
            let history = history.as_ref()?;
            let (row, _) = spans.owner(item)?;
            let snapshots =
                cache.get_or_init(|| vec![std::cell::OnceCell::<Variable>::new(); parent_rows]);
            Some(snapshots[row].get_or_init(|| history.row(row)).clone())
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
        let mut facts = facts.map(Vec::into_iter);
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
                if let (Some(facts), Some(walked)) = (&mut facts, &mut walked) {
                    let mut items = facts.take(end - start);
                    walked.push(match fault {
                        Some(item) => {
                            let failure = items.nth(item - start).expect("trace for failed item");
                            items.for_each(drop);
                            failure
                        }
                        None => Fact::Items(items.collect()),
                    });
                }
            }
        }
        if let Some(walked) = walked {
            self.child_facts(op.node, at, walked);
        }
        let pass = content.transform_attributes.pass_through;
        let projected = match (pass, whole) {
            (true, Some(_)) => None,
            _ => Self::item_fields(&store, &fields, pass),
        };
        if let Some((output, layout)) = projected {
            let (offsets, valid) = spans.layout(&failed);
            let mut records = Records::new(self.store.rows, offsets, valid, output, None);
            records.layout = layout;
            return Leaf::Records(Rc::new(records));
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
                    if let Some(items) = whole {
                        return Attributes::item(true, &items[item], value);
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

    fn item_fields(
        store: &Store<'a>,
        fields: &[Field<'a>],
        pass: bool,
    ) -> Option<(Vec<Field<'a>>, Option<Rc<Nested>>)> {
        let mut output = Vec::new();
        let mut layout = None;
        if store.groups.len() == 1 && store.groups[0].positions.is_none() {
            let group = &store.groups[0];
            if group.materialized {
                return None;
            }
            output.reserve(group.leaves.len());
            let nested = group.leaves.iter().any(|(path, _, _)| path.contains('.'));
            if nested {
                if pass {
                    return None;
                }
                let segments: Vec<Segments> = group
                    .leaves
                    .iter()
                    .map(|(name, _, _)| name.split('.').map(Symbol::from).collect())
                    .collect();
                let indices: Vec<_> = (0..segments.len()).collect();
                layout = Some(Rc::new(Nested::of(&segments, &indices, 0)?));
            }
            for (name, leaf, present) in &group.leaves {
                if !name.split('.').all(DotPath::plain) {
                    return None;
                }
                // Nested nulls are explicit values. A plain field whose
                // value is null is omitted when the child finishes.
                let bits = if name.contains('.') {
                    present.clone().unwrap_or_else(|| store.ones.clone())
                } else {
                    let mut bits = leaf.valued(store.rows);
                    if let Some(present) = present {
                        Bits::and(&mut bits, present);
                    }
                    bits.into()
                };
                output.push((Symbol::from(name.as_ref()), leaf.clone(), bits));
            }
        } else {
            output = store.branch_fields()?;
            Census::movement("branch projection", store.rows, 0);
        }
        if !pass {
            return Some((output, layout));
        }
        let mut result = fields.to_vec();
        for (key, leaf, bits) in output {
            let Some((_, original, present)) = result.iter_mut().find(|(name, _, _)| *name == key)
            else {
                result.push((key, leaf, bits));
                continue;
            };
            if original.same(&leaf) {
                continue;
            }
            if !original.scalar() || !leaf.scalar() {
                return None;
            }
            // A patch of an equal number preserves the existing scale.
            let take = Self::settled(original, &leaf, bits.clone(), present);
            *original = Self::chosen(original, &leaf, &take, store.rows);
            for (old, extra) in Rc::make_mut(present).iter_mut().zip(bits.iter()) {
                *old |= extra;
            }
        }
        Some((result, None))
    }
}
