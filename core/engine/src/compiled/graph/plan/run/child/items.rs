//! Bind a child once per list layout. Item indices are compact, while
//! offsets, failures and observations retain the original parent row.
use super::{InputDates, Invocation, Run, Store};
use crate::compiled::census::Census;
use crate::compiled::core::list::Spans;
use crate::compiled::exact::Attributes;
use crate::compiled::graph::call::Call;
use crate::compiled::graph::data::{Data, Layer};
use crate::compiled::graph::plan::run::{trace::Source, PlanTrace};
use crate::compiled::graph::plan::{EachChild, Layout, Plan, SegPlan};
use crate::compiled::graph::{CompiledGraph, Host, Kind};
use crate::compiled::host::{NodeError, NodeHandlerExtensions};
use crate::compiled::leaf::{Bits, Field, Items, Leaf, Mask, Nested, Records, Segments};
use crate::compiled::trace::collect::Fact;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::Values;
use zen_expression::Variable;
use zen_types::decision::DecisionNodeContent;
use zen_types::path::DotPath;
use zen_types::symbol::Symbol;

struct ItemColumns<'a> {
    spans: Spans,
    fields: Vec<Field<'a>>,
    layout: Layout,
}

impl<'a> ItemColumns<'a> {
    // A scalar, array or heterogeneous item is one whole receiver. Its
    // presence differs from validity: even a null receiver exists.
    fn whole(spans: Spans, items: Leaf<'a>) -> Self {
        let mask = Bits::ones(spans.len()).into();
        let shape = items
            .borrowed()
            .as_ref()
            .map(Plan::tag)
            .unwrap_or(crate::compiled::graph::plan::view::Shape::Dyn);
        Self {
            spans,
            fields: vec![(Symbol::from(""), items, mask)],
            layout: Layout {
                clean: false,
                columns: vec![(Arc::from(""), shape)],
                order: Vec::new(),
            },
        }
    }

    // Bind directly to both incoming and computed child buffers. A sparse
    // parent selection needs indices but never a new buffer of item values.
    fn listed(list: &Leaf<'a>, at: &[usize]) -> Option<Self> {
        let mut source = list;
        let mut masks = smallvec::SmallVec::<[&[u64]; 1]>::new();
        while let Leaf::Masked(mask) = source {
            let (inner, present) = mask.parts();
            masks.push(present);
            source = inner;
        }
        let (source, parents) = match source {
            Leaf::Picked(picked) => {
                let (source, parents) = picked.parts();
                (source, Some(parents))
            }
            _ => (source, None),
        };
        let child = match source {
            Leaf::Input(input) => {
                let items = input.column.items()?;
                // Structs have a field-addressable calling convention.
                if matches!(items.values, Values::Struct { .. }) {
                    return None;
                }
                Leaf::input(items, items.len())
            }
            Leaf::Typed(array) => {
                let crate::compiled::leaf::Store::List { child, .. } = array.store() else {
                    return None;
                };
                Leaf::Typed(child.clone())
            }
            _ => return None,
        };
        // Prefer field bindings when dynamic child values describe a
        // homogeneous record. Keep their original layout if that fails.
        if !child.scalar() && child.objects() {
            return None;
        }
        let column = source.column();
        let len = child.len();
        let invalid = std::cell::Cell::new(false);
        let (spans, picks) = Spans::select(
            at,
            len,
            |row| {
                if masks.iter().any(|mask| !Bits::get(mask, row)) {
                    return None;
                }
                let range = column.range(parents.map_or(row, |p| p[row]))?;
                if range.1 > len {
                    invalid.set(true);
                    return None;
                }
                Some(range)
            },
            |_| {},
        );
        if invalid.get() || spans.len() > i32::MAX as usize {
            return None;
        }
        Census::movement(
            "bound item buffer",
            spans.len(),
            picks.as_deref().map_or(0, std::mem::size_of_val),
        );
        let child = match picks {
            Some(picks) => child.pick(&picks),
            None => child,
        };
        Some(Self::whole(spans, child))
    }
}

struct Batch<'a> {
    dates: InputDates,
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
        let Kind::Decision(content) = &step.kind else {
            return;
        };
        let at: Rc<[usize]> = positions
            .cloned()
            .unwrap_or_else(|| (0..self.store.rows).collect());
        let list = self.store.value(seg, op.list);
        let batch = Call::compiled(&op.content).ok().and_then(|graph| {
            self.bind_items(seg, graph, op, &list, &at)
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
            let inputs: Vec<_> = at
                .iter()
                .map(|&row| match list.get(row) {
                    Variable::Null if op.empty_default => Variable::empty_array(),
                    value => value,
                })
                .collect();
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
                crate::compiled::graph::batched::CallBoundary::SelectedItems,
                Ok(&op.content),
                seg.nested.subgraphs.as_ref(),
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
        op: &EachChild,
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
        let (input, dates) = self.store.child_argument(list.clone(), op.inherited);
        let ItemColumns {
            spans,
            fields,
            layout,
        } = ItemColumns::listed(&input, at)
            .or_else(|| self.item_columns(&input, at, &op.objects))
            .or_else(|| Self::whole_items(&input, at))?;
        // Missing nullish inputs are valid empty segments. Keep irregular
        // non-array selectors missing so only those rows fail. The item
        // payload and child indices are unchanged.
        let spans = if op.empty_default && spans.ranges().len() != at.len() {
            let mut ranges = spans.ranges().iter().peekable();
            let mut filled = Spans::new(at.len());
            for &row in at {
                if let Some(&(_, _, end)) = ranges.next_if(|span| span.0 == row) {
                    filled.finish_row(row, end);
                } else if matches!(input.get(row), Variable::Null) {
                    filled.finish_row(row, filled.len());
                }
            }
            filled
        } else {
            spans
        };
        let (layout, root) = match op.body.get().filter(|(shape, _)| shape.as_ref() == &layout) {
            Some(bound) => bound.clone(),
            None => {
                let (layout, body) = graph.plan().nested(
                    graph,
                    layout,
                    seg.nested.subgraphs.as_ref()?,
                    op.stack.clone(),
                );
                let root = body.as_ref().as_ref().ok()?.clone();
                let _ = op.body.set((layout.clone(), root.clone()));
                (layout, root)
            }
        };
        if op.empty_default {
            Census::movement("bound list", at.len(), 0);
        }
        Census::movement("linked map call", spans.len(), 0);
        Some(Batch {
            dates,
            spans,
            fields,
            layout,
            root,
        })
    }

    fn item_columns(
        &mut self,
        input: &Leaf<'a>,
        at: &[usize],
        objects: &[Arc<str>],
    ) -> Option<ItemColumns<'a>> {
        let (source, parents) = match input {
            Leaf::Picked(picked) => {
                let (source, parents) = picked.parts();
                (source.items(), Some(parents))
            }
            _ => (input.items(), None),
        };
        let (source, parents) = match source {
            Some(source) => (source, parents),
            None => {
                let (items, odd, reordered) = self.shredded(input, self.store.rows)?;
                if reordered || at.iter().any(|&row| Bits::get(&odd, row)) {
                    return None;
                }
                (Items::Records(items), None)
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
        let (spans, picks) = Spans::select(
            at,
            source.count(),
            |row| source.range(parents.map_or(row, |p| p[row])),
            |_| {},
        );
        if spans.len() > i32::MAX as usize {
            return None;
        }
        let mut fields = source.fields()?;
        if fields
            .iter()
            .any(|(key, _, _)| !DotPath::plain(key.as_str()) || key.as_str().starts_with('$'))
        {
            return None;
        }
        if !objects.is_empty() && picks.is_none() {
            super::objects::bind(&mut fields, objects, spans.len());
        }
        let mut columns = Vec::with_capacity(fields.len());
        for (key, leaf, mask) in &mut fields {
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
            let Some(array) = value.as_array() else {
                continue;
            };
            let items = array.borrow();
            if items.len() > i32::MAX as usize - values.len() {
                return None;
            }
            values.extend(items.iter().cloned());
            spans.finish_row(row, values.len());
        }
        Census::movement(
            "whole child items",
            values.len(),
            std::mem::size_of_val(values.as_slice()),
        );
        Some(ItemColumns::whole(spans, Leaf::Any(values.into())))
    }

    // A missing range means a rejected selector. A zero-length range
    // means the selector produced an empty list. Restore facts to parent
    // coordinates, keeping these two cases distinct even on failed rows.
    fn mapped_facts(&mut self, op: &EachChild, at: Rc<[usize]>, spans: &Spans, facts: Vec<Fact>) {
        let facts = if at.len() == spans.ranges().len() {
            facts
        } else {
            let mut values = spans.ranges().iter().zip(facts).peekable();
            at.iter()
                .map(|row| {
                    values
                        .next_if(|(span, _)| span.0 == *row)
                        .map_or(Fact::None, |(_, fact)| fact)
                })
                .collect()
        };
        self.child_facts(op.node, at, facts);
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
            dates,
            spans,
            fields,
            layout,
            root,
        } = batch;
        let count = spans.len();
        let step = self.graph.step_at(op.node).expect("bound decision");
        if at.len() != spans.ranges().len() {
            // Validate once after binding succeeds. An invalid selector
            // cannot force its siblings through the row adapter or cause
            // a child to run twice.
            let mut valid = spans.ranges().iter().peekable();
            for &row in at.iter() {
                if valid.next_if(|span| span.0 == row).is_none() {
                    self.store
                        .errors
                        .fail(row, &step.node, Rc::from("Expected an array"));
                }
            }
        }
        if count == 0 {
            if self.trace.is_some() {
                let empty = vec![Fact::Items(Rc::from([])); spans.ranges().len()];
                self.mapped_facts(op, at, &spans, empty);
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
        let store = Store::bound(&root, count, &values, present, dates);
        let whole = match fields.as_slice() {
            [(name, items, _)] if name.is_empty() => Some(items),
            _ => None,
        };
        let trace = self.trace.is_some().then(|| {
            if let Some(items) = whole {
                return Box::new(PlanTrace::new(
                    graph.steps.len(),
                    Source::Rows {
                        requests: match items {
                            Leaf::Any(values) => values.clone(),
                            _ => (0..count).map(|at| items.get(at)).collect(),
                        },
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
            .run_child(Invocation {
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
            self.mapped_facts(op, at, &spans, walked);
        }
        let pass = content.transform_attributes.pass_through;
        let projected = match (pass, whole) {
            // Patching an object onto a scalar replaces the scalar. Keep
            // object results as columns when all items have that property.
            // An unknown or object base still needs ordered patch semantics.
            (true, Some(items))
                if items.scalar() || matches!(items, Leaf::Any(_) if !items.objects()) =>
            {
                Self::item_fields(&store, &fields, false)
            }
            (true, Some(_)) => None,
            _ => Self::item_fields(&store, &fields, pass),
        };
        if let Some((output, layout, order)) = projected {
            let (offsets, valid) = spans.layout(&failed);
            let mut records =
                Records::new(self.store.rows, offsets, valid, output, None).with_order(order);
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
                        return Attributes::item(true, &items.get(item), value);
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
    ) -> Option<(Vec<Field<'a>>, Option<Rc<Nested>>, Option<Vec<Field<'a>>>)> {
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
            return Some((output, layout, None));
        }
        let mut result = fields.to_vec();
        let mut order = None;
        for (key, leaf, bits) in output {
            let Some(index) = result.iter().position(|(name, _, _)| *name == key) else {
                let added = (key, leaf, bits);
                Records::update_order(&mut order, &result, result.len(), &added);
                result.push(added);
                continue;
            };
            let (_, original, present) = &result[index];
            let chosen = if original.same(&leaf) {
                original.clone()
            } else {
                if !original.scalar() || !leaf.scalar() {
                    return None;
                }
                // A patch of an equal number preserves the existing scale.
                let take = Self::settled(original, &leaf, bits.clone(), present);
                Self::chosen(original, &leaf, &take, store.rows)
            };
            let mut combined = bits;
            if !Rc::ptr_eq(&combined, present) {
                for (extra, old) in Rc::make_mut(&mut combined).iter_mut().zip(present.iter()) {
                    *extra |= old;
                }
            }
            let updated = (key, chosen, combined);
            Records::update_order(&mut order, &result, index, &updated);
            result[index] = updated;
        }
        Some((result, None, order))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiled::leaf::{Array, Store as Buffer};
    use crate::compiled::vm::{
        tests::{chain, expression, instructions, record},
        Inst,
    };
    use crate::{loader::MemoryLoader, model::DecisionContent, Decision, EvaluationOptions};
    use serde_json::{json, Value};
    use zen_expression::lane::{Column, Dictionary};

    #[test]
    fn nested_maps_share_nullable_values_and_select_without_gathering() {
        let numbers = [7i64, 9, 11];
        let cells = Column::with_validity(Values::I64(&numbers), &[0b101], 0);
        let inner = Column::new(Values::List {
            offsets: &[0, 2, 2, 3],
            child: Dictionary::Column(&cells),
        });
        let outer = Column::new(Values::List {
            offsets: &[0, 2, 3],
            child: Dictionary::Column(&inner),
        });
        let first = ItemColumns::listed(&Leaf::input(outer, 2), &[0, 1]).unwrap();
        let list = &first.fields[0].1;
        let next = ItemColumns::listed(list, &[0, 1, 2]).unwrap();
        assert_eq!(next.spans.ranges(), &[(0, 0, 2), (1, 2, 2), (2, 2, 3)]);
        let (_, field, present) = &next.fields[0];
        let Values::I64(borrowed) = field.column().values else {
            panic!("a dense nested list lost its numeric storage");
        };
        assert!(std::ptr::eq(borrowed, numbers.as_slice()));
        assert!(Bits::get(present, 1));
        assert!(matches!(field.get(1), Variable::Null));
        let selected = ItemColumns::listed(list, &[1, 2]).unwrap();
        assert_eq!(selected.spans.ranges(), &[(1, 0, 0), (2, 0, 1)]);
        assert!(matches!(&selected.fields[0].1, Leaf::Picked(_)));
        assert_eq!(selected.fields[0].1.get(0).to_value(), json!(11));

        let first = ItemColumns::listed(&Leaf::input(outer, 2), &[1]).unwrap();
        let second = ItemColumns::listed(&first.fields[0].1, &[0]).unwrap();
        assert_eq!(second.spans.ranges(), &[(0, 0, 1)]);
        assert!(matches!(&second.fields[0].1, Leaf::Picked(_)));
        assert_eq!(second.fields[0].1.get(0).to_value(), json!(11));
    }

    #[test]
    fn a_computed_list_lends_its_child_buffer_to_the_next_map() {
        let cells = Array::from_values(vec![json!(7).into(), Variable::Null, json!(11).into()]);
        let list = Leaf::typed(Array::lists(vec![0, 1, 3], cells));
        let Leaf::Typed(parent) = &list else {
            unreachable!()
        };
        let Buffer::List { child, .. } = parent.store() else {
            unreachable!()
        };
        let binding = ItemColumns::listed(&list, &[0, 1]).unwrap();
        let Leaf::Typed(bound) = &binding.fields[0].1 else {
            panic!("the computed child buffer was converted to rows");
        };
        assert!(Rc::ptr_eq(child, bound));
    }

    fn map(key: &str, path: &str) -> Value {
        json!({"type":"decisionNode","id":"map","name":"map","content":{
            "key":key,"inputField":path,"executionMode":"loop","outputPath":"out"
        }})
    }

    #[tokio::test]
    async fn nullable_typed_maps_keep_the_original_item_ranges() {
        let loader = Arc::new(MemoryLoader::default());
        loader.add(
            "sub",
            DecisionContent::Graph(chain(vec![map("leaf", "xs ?? []")])),
        );
        loader.add(
            "leaf",
            DecisionContent::Graph(chain(vec![expression("inc", "x + 1")])),
        );
        let graph = Decision::from(chain(vec![map("sub", "items ?? []")]))
            .with_loader(loader)
            .compiled_engine();
        let cells = [("x", Column::new(Values::I64(&[4, 99, 2])))];
        let inner = Column::new(Values::Struct {
            fields: &cells,
            len: 3,
        });
        let lists = [(
            "xs",
            Column::with_validity(
                Values::List {
                    offsets: &[0, 1, 2, 3],
                    child: Dictionary::Column(&inner),
                },
                &[0b101],
                0,
            ),
        )];
        let outer = Column::new(Values::Struct {
            fields: &lists,
            len: 3,
        });
        let input = zen_expression::lane::Columns::new(3).column(
            "items",
            Column::with_validity(
                Values::List {
                    offsets: &[0, 2, 2, 3],
                    child: Dictionary::Column(&outer),
                },
                &[0b101],
                0,
            ),
        );
        for trace in [true, false] {
            record();
            let result = graph
                .evaluate_columns(
                    &input,
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            let ops = instructions();
            assert_eq!(
                ops.iter()
                    .filter(|op| matches!(op, Inst::MapCall(_)))
                    .count(),
                2,
                "{ops:?}"
            );
            assert_eq!(
                ops.iter()
                    .filter(|op| matches!(op, Inst::Compute(_)))
                    .count(),
                1,
                "{ops:?}"
            );
            assert!(result.errors.iter().all(Option::is_none));
            assert_eq!(
                result.row(0).to_value(),
                json!({"out":[{"out":[{"x":5}]},{"out":[]}]})
            );
            assert_eq!(result.row(1).to_value(), json!({"out":[]}));
            assert_eq!(result.row(2).to_value(), json!({"out":[{"out":[{"x":3}]}]}));
        }
    }

    #[tokio::test]
    async fn nested_patches_preserve_the_local_input_snapshot() {
        let loader = Arc::new(MemoryLoader::default());
        let update = json!({"type":"expressionNode","id":"patch","name":"patch","content":{
            "passThrough":true, "expressions":[{"id":"set","key":"base.n","value":"base.n + 1"}]
        }});
        let read = json!({"type":"expressionNode","id":"read","name":"read","content":{
            "expressions":[{"id":"before","key":"before","value":"$nodes.input.base.n"},
                           {"id":"after","key":"after","value":"base.n"}]
        }});
        loader.add("leaf", DecisionContent::Graph(chain(vec![update, read])));
        let graph = Decision::from(chain(vec![map("leaf", "items")]))
            .with_loader(loader)
            .compiled_engine();
        let rows: Vec<Variable> = (0..5)
            .map(|i| {
                json!({"items":[
                    {"base":{"n":i,"other":[1]}},{"base":{"n":7,"other":[]}}
                ]})
                .into()
            })
            .collect();
        let reference = graph
            .interpreted()
            .evaluate_batch(&rows, Default::default())
            .await;
        for trace in [false, true] {
            record();
            let result = graph
                .evaluate_batch(
                    &rows,
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            let ops = instructions();
            assert!(
                !ops.iter()
                    .any(|op| matches!(op, Inst::Extract(_) | Inst::Merge(_) | Inst::Pack(_))),
                "{ops:?}"
            );
            for (row, expected) in result.iter().zip(&reference) {
                assert_eq!(
                    row.as_ref().unwrap().result.to_value(),
                    expected.as_ref().unwrap().result.to_value()
                );
            }
        }
    }

    #[tokio::test]
    async fn invalid_selectors_preserve_neighboring_nested_maps() {
        let loader = Arc::new(MemoryLoader::default());
        loader.add(
            "leaf",
            DecisionContent::Graph(chain(vec![expression("inc", "(x ?? 0) + 1")])),
        );
        loader.add(
            "sub",
            DecisionContent::Graph(chain(vec![map("leaf", "xs ?? []")])),
        );
        let graph = Decision::from(chain(vec![map("sub", "items ?? []")]))
            .with_loader(loader)
            .compiled_engine();
        let input = [
            json!({"items":[{"xs":[{"x":2}]}]}).into(),
            json!({"items":"invalid"}).into(),
            json!({"items":[null, 1, {}, {"xs":[]}]}).into(),
            json!({"items":[{"xs":4}]}).into(),
            json!({"items":[]}).into(),
            json!({"items":[{"xs":[{"x":0},{"x":-1}]}]}).into(),
        ];
        let baseline = graph
            .interpreted()
            .evaluate_batch(&input, Default::default())
            .await;
        assert!(baseline[0].is_ok() && baseline[1].is_err() && baseline[5].is_ok());
        for trace in [false, true] {
            record();
            let actual = graph
                .evaluate_batch(
                    &input,
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            let ops = instructions();
            assert_eq!(
                ops.iter()
                    .filter(|op| matches!(op, Inst::MapCall(_)))
                    .count(),
                2,
                "{ops:?}"
            );
            assert!(
                !ops.iter()
                    .any(|op| matches!(op, Inst::Host(_) | Inst::Invoke(_))),
                "{ops:?}"
            );
            for (at, (row, expected)) in actual.iter().zip(&baseline).enumerate() {
                assert_eq!(row.is_ok(), expected.is_ok(), "row {at}");
                if let (Ok(row), Ok(expected)) = (row, expected) {
                    assert_eq!(
                        row.result.to_value(),
                        expected.result.to_value(),
                        "row {at}"
                    );
                    assert_eq!(row.trace.is_some(), trace);
                }
            }
        }
    }

    #[tokio::test]
    async fn a_repeated_object_keeps_write_order_across_invocations() {
        let loader = Arc::new(MemoryLoader::default());
        let patch = json!({"type":"expressionNode","id":"patch","name":"patch","content":{
            "expressions":[
                {"id":"read","key":"before","value":"base.rate ?? -1"},
                {"id":"write","key":"after","value":"v = base; v.rate = step; v.rate"}
            ]
        }});
        loader.add("patch", DecisionContent::Graph(chain(vec![patch])));
        let graph = Decision::from(chain(vec![map(
            "patch",
            "[{base:a,step:1},{base:b,step:2},{base:a,step:3}]",
        )]))
        .with_loader(loader)
        .compiled_engine();
        let input = vec![Variable::from(json!({"a":{}, "b":{}})); 3];
        for trace in [false, true] {
            record();
            let batch = graph
                .evaluate_batch(
                    &input,
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            let ops = instructions();
            assert!(
                ops.iter().any(|op| matches!(op, Inst::Invoke(_))),
                "{ops:?}"
            );
            assert!(!ops.iter().any(|op| matches!(op, Inst::Host(_))), "{ops:?}");
            for row in batch {
                assert_eq!(
                    row.unwrap().result.to_value(),
                    json!({"out":[
                        {"before":-1,"after":1},
                        {"before":-1,"after":2},
                        {"before":1,"after":3}
                    ]})
                );
            }
            assert_eq!(input[0].to_value(), json!({"a":{}, "b":{}}));
        }
    }
}
