use super::store::Shredded;
use super::Run;
use crate::compiled::bound::Bound;
use crate::compiled::core::list::Spans;
use crate::compiled::graph::data::Shape as DataShape;
use crate::compiled::graph::data::{Data, Layer};
use crate::compiled::graph::plan::view::{Ref, SlotId};
use crate::compiled::graph::plan::SegPlan;
use crate::compiled::graph::{Body, CompiledGraph, Kind};
use crate::compiled::leaf::Mask;
use crate::compiled::leaf::{Bits, Field, Items, Leaf, Records};
use crate::compiled::merge::Merge;
use crate::compiled::shred::Shred;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::Values;
use zen_expression::Variable;
use zen_types::path::DotPath;
use zen_types::symbol::Symbol;

struct PassThrough<'b, 'a> {
    fields: &'b [Field<'a>],
    order: Option<Vec<Field<'a>>>,
    original: Option<&'b Leaf<'a>>,
}

impl<'a> Run<'_, 'a> {
    // Return None before making any writes when the input requires the
    // ordinary Lane evaluator (for example an irregular map receiver).
    pub(super) fn project_list(
        &mut self,
        seg: &SegPlan,
        plan: &super::super::lists::Projection,
    ) -> Option<Leaf<'a>> {
        let leaf = self.store.value(seg, plan.input);
        let rows = self.store.rows;
        let projecting = !plan.fields.is_empty();
        if !projecting && Bits::full(&leaf.valued(rows), 0, rows) {
            return Some(leaf);
        }
        let source = match leaf.items() {
            Some(items) => items,
            None if projecting => {
                let (items, odd, _) = self.shredded(&leaf, rows)?;
                if odd.iter().any(|&word| word != 0) {
                    return None;
                }
                Items::Records(items)
            }
            // Nulls in a dynamic column can be replaced without flattening
            // or rebuilding any of its existing arrays.
            None => {
                return Some(Leaf::Any(
                    (0..rows)
                        .map(|row| match leaf.get(row) {
                            Variable::Null => Variable::empty_array(),
                            other => other,
                        })
                        .collect(),
                ))
            }
        };
        if let Items::Input { column, .. } = &source {
            let items = column.items()?;
            if items
                .validity
                .is_some_and(|(bits, offset)| !Bits::full(bits, offset, items.len()))
            {
                return None;
            }
        }
        let count = source.count();
        let mut offsets = Vec::with_capacity(rows + 1);
        offsets.push(0);
        let mut end = 0;
        for row in 0..rows {
            match source.range(row) {
                Some((start, next)) if start == end => end = next,
                None if plan.empty && matches!(leaf.get(row), Variable::Null) => (),
                _ => return None,
            }
            offsets.push(i32::try_from(end).ok()?);
        }
        if end != count {
            return None;
        }
        let fields = source.columns()?;
        let order = match &source {
            Items::Records(records) if !projecting => records.selected_order(&fields, None),
            _ => None,
        };
        let output = if projecting {
            let mut projected = Vec::with_capacity(plan.fields.len());
            for (alias, key) in &plan.fields {
                let (_, values, present) = fields.iter().find(|(name, _, _)| name == key)?;
                if !values.scalar() || !Bits::full(present, 0, count) {
                    return None;
                }
                projected.push((alias.clone(), values.clone(), present.clone()));
            }
            projected
        } else {
            fields
        };
        let records = Records::new(rows, offsets, Bits::ones(rows), output, None);
        Some(Leaf::Records(Rc::new(records.with_order(order))))
    }

    pub(super) fn looped(
        &mut self,
        seg: &SegPlan,
        node: petgraph::prelude::NodeIndex,
        list: Ref,
        out: SlotId,
        nodes: &Option<Vec<(Arc<str>, Ref)>>,
        positions: Option<&Rc<[usize]>>,
    ) {
        let graph = self.graph;
        let Some((step, Kind::Node { body, transform })) =
            graph.step_at(node).map(|step| (step, &step.kind))
        else {
            return;
        };
        let leaf = self.store.value(seg, list);
        let rows = self.store.rows;
        let mut at: Vec<usize> = match positions {
            Some(positions) => positions.to_vec(),
            None => (0..rows).collect(),
        };
        let mut native: Option<(Leaf<'a>, Vec<usize>)> = None;
        let mut head = None;
        let draws = CompiledGraph::draws(body);
        let row_items = step.shared_writes || (seg.nested.shared_writes && transform.pass_through);
        #[cfg(test)]
        let row_items = row_items || crate::compiled::controls::Controls::get().row_loops;
        let project = !row_items && CompiledGraph::item_keys(step, body).is_some();
        match leaf.items().filter(|_| project) {
            Some(items) => {
                if self.native_loop(step, body, transform.pass_through, &items, None, out, &at) {
                    return;
                }
            }
            None if !project => {}
            None => {
                if let Some((records, odd, reordered)) = self.shredded(&leaf, rows) {
                    let (rest, lifted): (Vec<usize>, Vec<usize>) =
                        at.iter().partition(|&&row| Bits::get(&odd, row));
                    // Preserve draw order if an irregular list would split
                    // this invocation into two different evaluation orders.
                    if (!draws || rest.is_empty())
                        && self.native_loop(
                            step,
                            body,
                            transform.pass_through,
                            &Items::Records(records),
                            reordered.then_some(&leaf),
                            out,
                            &lifted,
                        )
                    {
                        if rest.is_empty() {
                            return;
                        }
                        if let Some(leaf) = self.store.slots[out as usize].take() {
                            native = Some((leaf, lifted));
                            at = rest;
                            head = self.probe().map(|probe| probe.finish());
                        }
                    }
                }
            }
        }
        let objects: Vec<Option<Variable>> = match nodes {
            None => Vec::new(),
            Some(_) => {
                let rows: Rc<[usize]> = at.as_slice().into();
                self.inputs(seg, None, nodes, Some(&rows)).2
            }
        };
        let mut items: Vec<Variable> = Vec::new();
        let mut scoped: Vec<Option<Variable>> = Vec::new();
        let mut spans = Spans::new(at.len());
        for (i, &row) in at.iter().enumerate() {
            match leaf.get(row).as_array() {
                Some(array) => {
                    items.extend(array.borrow().iter().cloned());
                    if let Some(object) = objects.get(i) {
                        scoped.resize(items.len(), object.clone());
                    }
                    spans.finish_row(row, items.len());
                }
                None => self
                    .store
                    .errors
                    .fail(row, &step.node, Rc::from("Expected an array")),
            }
        }
        // Scoped item reads need row inputs, not row outputs. Keep the
        // original snapshot path for a whole root carrying parent history.
        if !row_items
            && !draws
            && !transform.pass_through
            && native.is_none()
            && !items.is_empty()
            && matches!(body, Body::Expression { overlapping: false, keys, entries, .. }
                if !keys.is_empty() && keys.iter().all(|key| DotPath::plain(key) && !key.starts_with('$'))
                    && (scoped.is_empty() || !entries.iter().any(|(_, source)| source.trim() == "$root")))
        {
            let rows = (0..items.len()).collect();
            let scopes = items
                .iter()
                .enumerate()
                .map(|(i, item)| CompiledGraph::scope(item, scoped.get(i).and_then(Option::as_ref)))
                .collect();
            let bound = Bound::plain(scopes, self.host.extensions.context.clone())
                .probed(self.probe().as_ref());
            let result = CompiledGraph::layered(&mut self.runner, body, rows, &bound);
            self.store_items(step, spans, out, result, None);
            return;
        }
        let context = match draws {
            true => self.host.extensions.context.items(&spans.items()),
            false => self.host.extensions.context.clone(),
        };
        let probe = self.probe();
        crate::compiled::census::Census::movement(
            "loop object slots",
            items.len(),
            std::mem::size_of_val(items.as_slice()),
        );
        let produced = CompiledGraph::items(
            &mut self.runner,
            crate::compiled::graph::state::Lane::new(&context, probe.as_ref()),
            step,
            body,
            &items,
            &scoped,
            &spans,
            self.read_only,
        );
        if let Some(probe) = &probe {
            probe.record_spans(spans.ranges());
            if let Some(head) = head {
                probe.restore(head.joined(probe.finish()));
            }
        }
        let mut values = vec![Variable::Null; rows];
        for &(row, start, end) in spans.ranges() {
            let mut collected = Vec::with_capacity(end - start);
            let mut failure = None;
            for (item, output) in items[start..end].iter().zip(&produced[start..end]) {
                match output {
                    Ok(out) => collected.push(crate::compiled::exact::Attributes::item(
                        transform.pass_through,
                        item,
                        out.clone(),
                    )),
                    Err(e) => {
                        failure = Some(e.clone());
                        break;
                    }
                }
            }
            match failure {
                Some(e) => self.store.errors.fail(row, &step.node, Rc::from(e)),
                None => values[row] = Variable::from_array(collected),
            }
        }
        if let Some((leaf, lifted)) = native {
            lifted
                .into_iter()
                .for_each(|row| values[row] = leaf.get(row));
        }
        self.store.slots[out as usize] = Some(Leaf::Any(values.into()));
    }

    pub(super) fn shredded(&mut self, leaf: &Leaf<'a>, rows: usize) -> Shredded<'a> {
        if let Some((_, cached)) = self.shreds.iter().find(|(seen, _)| seen.same(leaf)) {
            return cached.clone();
        }
        let shredded = Self::shred(leaf, rows);
        self.shreds.push((leaf.clone(), shredded.clone()));
        shredded
    }

    fn shred(leaf: &Leaf<'a>, rows: usize) -> Shredded<'a> {
        let column = leaf.column();
        let shred = Shred::of(&column, rows)?;
        let mut odd = vec![0u64; rows.div_ceil(64)];
        shred
            .hosted
            .iter()
            .filter(|&&row| leaf.get(row).as_array().is_some())
            .for_each(|&row| Bits::set(&mut odd, row, true));
        let valid = match shred.frame.validity {
            Some(bits) => bits.to_vec(),
            None => Bits::ones(rows),
        };
        let count = shred.frame.children;
        let fields = shred
            .fields
            .into_iter()
            .map(|(name, array)| {
                let present: Rc<[u64]> = match array.validity_bits() {
                    Some(bits) => Bits::window(bits, 0, count).into(),
                    None => Bits::ones(count).into(),
                };
                (Symbol::from(name.as_ref()), Leaf::typed(array), present)
            })
            .collect();
        Some((
            Rc::new(Records::new(
                rows,
                shred.frame.offsets.to_vec(),
                valid,
                fields,
                None,
            )),
            odd.into(),
            shred.reordered,
        ))
    }

    fn native_loop(
        &mut self,
        step: &crate::compiled::graph::Step,
        body: &Body,
        pass_through: bool,
        source: &Items<'a>,
        original: Option<&Leaf<'a>>,
        out: SlotId,
        at: &[usize],
    ) -> bool {
        let Some(keys) = CompiledGraph::item_keys(step, body) else {
            return false;
        };
        let Some(fields) = source.columns() else {
            return false;
        };
        let flat = fields.iter().all(|(name, leaf, _)| {
            !name.is_empty()
                && !name.contains('.')
                && (!keys.iter().any(|k| DotPath::under(k, name)) || Self::scalar(leaf))
        });
        if !flat {
            return false;
        }
        let mut missing = Vec::new();
        let (spans, picks) = Spans::select(
            at,
            source.count(),
            |row| source.range(row),
            |row| missing.push(row),
        );
        let count = spans.len();
        crate::compiled::census::Census::movement(
            "loop selection",
            count,
            picks.as_deref().map_or(0, std::mem::size_of_val),
        );
        let local = |leaf: &Leaf<'a>, present: &Rc<[u64]>| -> (Leaf<'a>, Rc<[u64]>) {
            match &picks {
                None => (leaf.clone(), present.clone()),
                Some(picks) => (leaf.pick(picks), Bits::gather(present, picks).into()),
            }
        };
        // An independent loop needs only what the body reads. Narrow
        // pass-through fields once, since the output consumes them too.
        let fields = if pass_through {
            fields
                .into_iter()
                .map(|(name, leaf, present)| {
                    let (leaf, present) = local(&leaf, &present);
                    (name, leaf, present)
                })
                .collect()
        } else {
            fields
        };
        let mut leaves = Vec::with_capacity(keys.len());
        let mut present = Vec::with_capacity(keys.len());
        for key in keys.iter() {
            match fields
                .iter()
                .find(|(name, _, _)| name.as_str() == key.as_ref())
            {
                Some((_, leaf, bits)) => {
                    let (leaf, bits) = if pass_through {
                        (leaf.clone(), bits.clone())
                    } else {
                        local(leaf, bits)
                    };
                    leaves.push(leaf);
                    present.push(Mask::Bits(bits));
                }
                None => {
                    leaves.push(Leaf::nulls(count));
                    present.push(Mask::Bits(vec![0u64; count.div_ceil(64)].into()));
                }
            }
        }
        let items: Rc<[usize]> = (0..count).collect();
        let data = Data::record(&items, Layer::new(keys, leaves, Some(present)), None);
        for row in missing {
            self.store
                .errors
                .fail(row, &step.node, Rc::from("Expected an array"));
        }
        let probe = self.probe();
        let context = &self.host.extensions.context;
        let streams = CompiledGraph::draws(body).then(|| context.items(&spans.items()));
        let result = CompiledGraph::item_run(
            &mut self.runner,
            crate::compiled::graph::state::Lane::new(
                streams.as_ref().unwrap_or(context),
                probe.as_ref(),
            ),
            step,
            body,
            &data,
        );
        let pass = pass_through.then(|| PassThrough {
            fields: &fields,
            order: match source {
                Items::Input { .. } => None,
                Items::Records(records) => records.selected_order(&fields, picks.as_deref()),
            },
            original,
        });
        self.store_items(step, spans, out, result, pass);
        true
    }

    fn scalar(leaf: &Leaf) -> bool {
        !matches!(
            leaf.column().values,
            Values::Any(_) | Values::List { .. } | Values::Struct { .. }
        )
    }

    fn store_items(
        &mut self,
        step: &crate::compiled::graph::Step,
        spans: Spans,
        out: SlotId,
        (output, mut failures): (Data<'a>, Vec<(usize, String)>),
        pass: Option<PassThrough<'_, 'a>>,
    ) {
        let rows = self.store.rows;
        let count = spans.len();
        let pass_through = pass.is_some();
        let mut order = None;
        let probe = self.probe();
        if let Some(probe) = &probe {
            probe.record_spans(spans.ranges());
        }
        let paths = output.leaves();
        let layout = (!pass_through).then(|| output.nested_layout()).flatten();
        let shaped = layout.is_some()
            || matches!(output.shape, DataShape::Patched { base: None, .. })
                && paths
                    .iter()
                    .all(|(path, _)| !path.is_empty() && !path.contains('.'));
        let nulled: Option<Rc<[u64]>> = match (&output.shape, pass_through) {
            (
                DataShape::Patched {
                    nulls: Some(nulls), ..
                },
                false,
            ) => Some(nulls.clone()),
            _ => None,
        };
        let mut failed = vec![false; rows];
        failures.sort_by_key(|(item, _)| *item);
        for (item, message) in failures {
            let Some((row, _)) = spans.owner(item) else {
                continue;
            };
            if !failed[row] {
                failed[row] = true;
                self.store.errors.fail(row, &step.node, Rc::from(message));
            }
        }
        let merged: Option<Vec<Field<'a>>> = match (shaped, &pass) {
            (false, _) => None,
            // A validated layout already indexes the leaves. Resolve each
            // column by position and share the dense mask across fields.
            (true, None) if layout.is_some() => {
                let mut all: Option<Rc<[u64]>> = None;
                Some(
                    paths
                        .iter()
                        .enumerate()
                        .map(|(index, (path, leaf))| {
                            let present = output
                                .presence_bits(index)
                                .map(Rc::<[u64]>::from)
                                .unwrap_or_else(|| {
                                    all.get_or_insert_with(|| Rc::from(Bits::ones(count)))
                                        .clone()
                                });
                            (Symbol::from(path.as_ref()), leaf.clone(), present)
                        })
                        .collect(),
                )
            }
            (true, None) => Some(
                paths
                    .iter()
                    .map(|(path, _)| {
                        let (leaf, bits) = output.present(path);
                        (Symbol::from(path.as_ref()), leaf, bits.into())
                    })
                    .collect(),
            ),
            (true, Some(base)) if base.original.is_some() => None,
            (true, Some(base)) => {
                order = base.order.clone();
                Self::passed(base.fields, &output, paths, count, &mut order)
            }
        };
        let (offsets, valid) = spans.layout(&failed);
        let leaf = match merged {
            Some(fields) => {
                let mut records =
                    Records::new(rows, offsets, valid, fields, nulled).with_order(order);
                records.layout = layout;
                Leaf::Records(Rc::new(records))
            }
            None => {
                let values = output.materialized();
                let mut arrays = vec![Variable::Null; rows];
                for &(row, start, end) in spans.ranges() {
                    if failed[row] {
                        continue;
                    }
                    // Keep evaluating all items in lanes. Only reconstruction
                    // needs the original order when list field orders conflict.
                    let input = pass
                        .as_ref()
                        .and_then(|p| p.original)
                        .map(|leaf| leaf.get(row));
                    let items = input.as_ref().and_then(Variable::as_array);
                    let collected: Vec<Variable> = (start..end)
                        .map(|item| {
                            let value = values.get(item).cloned().unwrap_or(Variable::Null);
                            match &pass {
                                Some(base) => items
                                    .as_ref()
                                    .and_then(|items| items.borrow().get(item - start).cloned())
                                    .unwrap_or_else(|| {
                                        let fields = base.order.as_deref().unwrap_or(base.fields);
                                        Records::object(fields, item)
                                    })
                                    .patch_value(&value),
                                None => value,
                            }
                        })
                        .collect();
                    arrays[row] = Variable::from_array(collected);
                }
                Leaf::Any(arrays.into())
            }
        };
        self.store.slots[out as usize] = Some(leaf);
    }

    fn passed(
        fields: &[Field<'a>],
        output: &Data<'a>,
        paths: &[(Arc<str>, Leaf<'a>)],
        count: usize,
        order: &mut Option<Vec<Field<'a>>>,
    ) -> Option<Vec<Field<'a>>> {
        let mut merged: Vec<Field<'a>> = fields.to_vec();
        for (path, _) in paths {
            let (leaf, bits) = output.present(path);
            let mut valued = leaf.valued(count);
            Bits::and(&mut valued, &bits);
            match merged
                .iter()
                .position(|(name, _, _)| name.as_str() == path.as_ref())
            {
                None => {
                    let field = (Symbol::from(path.as_ref()), leaf, valued.into());
                    Records::update_order(order, &merged, merged.len(), &field);
                    merged.push(field);
                }
                Some(at) => {
                    let (name, item, present) = merged[at].clone();
                    if !Self::scalar(&item)
                        && !matches!(item.column().values, Values::Any(values)
                            if values.iter().all(|v| !matches!(v, Variable::Object(_) | Variable::Array(_))))
                    {
                        return None;
                    }
                    // A missing patch leaves the previous value alone. A
                    // present null deletes it. Preserve the scale of equal
                    // numbers before borrowing an entire replacement column.
                    for ((kept, old), patch) in valued.iter_mut().zip(present.iter()).zip(&bits) {
                        *kept |= old & !patch;
                    }
                    let take = Self::settled(&item, &leaf, bits.into(), &present);
                    let values = if Bits::full(&take, 0, count) {
                        leaf
                    } else if Bits::none(&take) {
                        item
                    } else {
                        Self::chosen(&item, &leaf, &take, count)
                    };
                    let field = (name, values, valued.into());
                    Records::update_order(order, &merged, at, &field);
                    merged[at] = field;
                }
            }
        }
        Some(merged)
    }
}

#[cfg(test)]
mod tests {
    use super::{Data, Field, Layer, Leaf, Mask, Records, Run};
    use crate::compiled::vm::tests::chain;
    use crate::{Decision, EvaluationOptions};
    use serde_json::json;
    use std::rc::Rc;
    use std::sync::Arc;
    use zen_expression::lane::{Column, Columns, Values};
    use zen_expression::Variable;

    #[test]
    fn patch_removes_explicit_null_and_retains_missing_cells() {
        let field = |key: &str, value: Variable, mask: u64| -> Field<'static> {
            (
                key.into(),
                Leaf::Any(vec![value; 3].into()),
                Rc::from([mask]),
            )
        };
        let fields = vec![
            field("x", json!(1).into(), 0b011),
            field("y", Variable::Null, 0b111),
        ];
        let replacements = Leaf::Any(vec![Variable::Null, json!(7).into(), json!(8).into()].into());
        let patch = Layer::new(
            Arc::from([Arc::from("x")]),
            vec![replacements],
            Some(vec![Mask::Bits(Rc::from([0b101]))]),
        );
        let output = Data::record(&Rc::from([0, 1, 2]), patch, None);
        let mut order = None;
        let updated = Run::passed(&fields, &output, output.leaves(), 3, &mut order).unwrap();
        let records = Records::new(1, vec![0, 3], vec![1], updated, None).with_order(order);
        assert_eq!(
            serde_json::to_string(&records.get(0)).unwrap(),
            r#"[{"y":null},{"x":1,"y":null},{"y":null,"x":8}]"#
        );
    }

    #[tokio::test]
    async fn chained_sparse_table_patches_stay_in_columns_and_keep_key_order() {
        let table = |name: &str, target: &str, value: &str| {
            json!({"type":"decisionTableNode", "id":name, "name":name, "content":{
                "executionMode":"loop", "passThrough":true, "hitPolicy":"first",
                "inputField":"items", "outputPath":"items",
                "inputs":[{"id":"i","field":"v"}], "outputs":[{"id":"o","field":target}],
                "rules":[{"_id":"r1","i":"> 1","o":value},{"_id":"r2","i":"","o":"'d'"}]
            }})
        };
        let graph = Decision::from(chain(vec![
            table("set", "v", "v * 10"),
            table("copy", "v2", "v"),
        ]))
        .compiled_engine();
        let items: Vec<Variable> = vec![
            json!([{"v":1,"w":{"x":1}},{"v":2}]).into(),
            json!([{"v":3,"w":{}}]).into(),
            json!([]).into(),
            json!([{"w":{"x":null}}]).into(),
        ];
        let input = Columns::new(items.len()).column("items", Column::new(Values::Any(&items)));
        let mut expected = Vec::new();
        for list in &items {
            let result = graph
                .interpreted()
                .evaluate(json!({"items":list}).into())
                .await
                .unwrap();
            expected.push(serde_json::to_string(&result.result).unwrap());
        }
        for trace in [false, true] {
            let out = graph
                .evaluate_columns(
                    &input,
                    EvaluationOptions {
                        trace,
                        ..Default::default()
                    },
                )
                .await;
            assert!(out.errors.iter().all(Option::is_none));
            let (_, list) = out
                .columns
                .iter()
                .find(|(key, _)| key.as_ref() == "items")
                .unwrap();
            let records = list
                .records()
                .expect("a sparse insertion must keep the list columnar");
            assert_eq!(records.offsets, &[0, 2, 3, 3, 4]);
            assert_eq!(records.fields.len(), 3);
            let mut rows = String::new();
            out.write_rows(&mut rows);
            for (row, want) in expected.iter().enumerate() {
                assert_eq!(serde_json::to_string(&out.row(row)).unwrap(), *want);
                assert_eq!(rows.lines().nth(row), Some(want.as_str()));
                assert_eq!(out.trace_json(row).is_some(), trace);
            }
        }
    }
}
