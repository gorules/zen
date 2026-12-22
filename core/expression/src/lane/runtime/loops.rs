use super::*;
use crate::functions::ClosureFunction as Loop;
use crate::lane::{builtins::Sum, compiler::Iteration};
use crate::vm::interval::VmInterval;

impl<'a> Runner<'a> {
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub(super) fn iterate(
        &mut self,
        b: &Bound<'_, 'a>,
        it: &Iteration,
        source: Cell<'a>,
    ) -> Result<Cell<'a>> {
        let source = Self::begin(source)?;
        let n = source
            .list_len()
            .ok_or_else(|| Kernel::unsupported("Begin"))?;
        let mut count = 0usize;
        let mut values = Vec::new();
        let mut sum = Sum::default();
        for index in 0..n {
            let item = source.element(index);
            let keep = (it.kind == Loop::Filter).then(|| item.clone());
            self.row.push_item(it.scope, item);
            let result = self.block(b, &it.body);
            self.row.pop_item();
            let v = result?;
            match it.kind {
                Loop::Map if it.sum => {
                    sum.add(&v);
                    if it.map_step != 0 && !self.steps.is_empty() {
                        values.push(v.materialize())
                    }
                }
                Loop::Map => values.push(v.materialize()),
                Loop::FlatMap => {
                    if let Some(n) = v.list_len() {
                        values.extend((0..n).map(|i| v.element(i).materialize()))
                    } else {
                        values.push(v.materialize())
                    }
                }
                Loop::Some => {
                    if Kernel::boolean(&v, "JumpIfTrue")? {
                        return Ok(Cell::Bool(true));
                    }
                }
                Loop::All => {
                    if !Kernel::boolean(&v, "JumpIfFalse")? {
                        return Ok(Cell::Bool(false));
                    }
                }
                Loop::None => {
                    if Kernel::boolean(&v, "Not")? {
                        return Ok(Cell::Bool(false));
                    }
                }
                Loop::One | Loop::Filter | Loop::Count => {
                    if Kernel::boolean(&v, "JumpIfFalse")? {
                        count += 1usize;
                        if it.kind == Loop::Filter {
                            values.push(keep.unwrap().materialize())
                        }
                    }
                }
            }
        }
        Ok(match it.kind {
            Loop::Map if it.sum => {
                if it.map_step != 0 && !self.steps.is_empty() {
                    self.observe(b, it.map_step, Variable::from_array(values))
                }
                sum.finish()?
            }
            Loop::Map | Loop::FlatMap | Loop::Filter => Variable::from_array(values).into(),
            Loop::All | Loop::None => Cell::Bool(true),
            Loop::Some => Cell::Bool(false),
            Loop::One => Cell::Bool(count == 1),
            Loop::Count => Cell::Number(count.into()),
        })
    }

    fn begin(value: Cell<'a>) -> Result<Cell<'a>> {
        if let Cell::Owned(v) = &value {
            if let Some(interval) = v.dynamic::<VmInterval>() {
                return Ok(Variable::from_array(
                    interval
                        .to_array()
                        .ok_or_else(|| Kernel::unsupported("Begin"))?,
                )
                .into());
            }
        }
        Ok(value)
    }

    /// Rebase the closure on the child slots. Filtering changes only the
    /// selection, so a subsequent map, sum or length sees the same buffers.
    pub(super) fn linked_items(
        &mut self,
        b: &Bound<'_, 'a>,
        it: &Iteration,
        dst: usize,
        domain: Domain,
    ) -> bool {
        use columns::Location;
        let input = it.input.index();
        let (Location::Input(s) | Location::Filtered(s)) = self.vectors[input].location else {
            return false;
        };
        let Some((offsets, child, item, map, selection, exceptions)) = b.stored_rows(s) else {
            return false;
        };
        // Independent bodies can only read this lexical scope. Its target
        // is determined by the two layouts and the item address.
        let mapping = match self.projected.take() {
            Some((scope, prior, mapping))
                if scope == it.scope
                    && prior == item
                    && mapping.connects(b.program.slots(), child.layout()) =>
            {
                mapping
            }
            _ => match map.project_scope(b.program.slots(), child.layout(), it.scope, item) {
                Some(m) => m,
                None => return false,
            },
        };
        let mut items = b.program.link(&mapping, child);
        items.root = it.scope;
        items.evaluation = b.evaluation;
        if let Some(stats) = &mut self.stats {
            stats.linked_iterations += 1;
            if it.sum {
                stats.linked_reductions += 1
            }
        }
        if domain.mask.is_none()
            && self.faults.is_empty()
            && matches!(selection, Selection::All)
            && matches!(self.vectors[input].location, Location::Input(_))
        {
            self.reduce_children(&items, it, offsets, dst, Some((s, Selection::All)));
        } else {
            let source = &self.vectors[input];
            if matches!(source.location, Location::Filtered(_))
                && domain.mask.is_none()
                && self.faults.is_empty()
            {
                let picked = self.vectors[input].selection.take().unwrap();
                self.reduce_children(
                    &items.select(&picked.rows),
                    it,
                    &picked.offsets,
                    dst,
                    Some((s, Selection::Indices(&picked.rows))),
                );
                self.vectors[input].selection = Some(picked);
                self.projected = Some((it.scope, item, mapping));
                return true;
            }
            let mut rows = std::mem::take(&mut self.positions);
            let mut selected = std::mem::take(&mut self.offsets);
            rows.clear();
            selected.clear();
            selected.push(0);
            for i in 0..b.len() {
                if domain.active(i) && !self.faults.failed(i) {
                    if let Location::Filtered(_) = source.location {
                        let picked = source.selection.as_ref().unwrap();
                        rows.extend_from_slice(
                            &picked.rows[picked.offsets[i]..picked.offsets[i + 1]],
                        )
                    } else {
                        let r = selection.index(i).expect("logical parent");
                        rows.extend(offsets[r]..offsets[r + 1])
                    }
                }
                selected.push(rows.len())
            }
            self.reduce_children(
                &items.select(&rows),
                it,
                &selected,
                dst,
                Some((s, Selection::Indices(&rows))),
            );
            self.positions = rows;
            self.offsets = selected;
        }
        self.projected = Some((it.scope, item, mapping));
        // Sparse parents contribute no item positions. Only those parents
        // need the ordinary cell semantics (including Begin on null).
        if !exceptions.is_empty() && matches!(self.vectors[input].location, Location::Input(_)) {
            for row in 0..b.len() {
                if !domain.active(row) || self.faults.failed(row) {
                    continue;
                }
                let r = selection.index(row).unwrap();
                let Ok(k) = exceptions.binary_search_by_key(&r, |v| v.0) else {
                    continue;
                };
                self.row.reset(b, row);
                if let Some(stats) = &mut self.stats {
                    stats.scalar_cells += 1
                }
                match self.iterate(b, it, exceptions[k].1.clone()) {
                    Ok(v) => {
                        if let Location::Filtered(_) = self.vectors[dst].location {
                            let mut out = std::mem::take(&mut self.vectors[dst].output);
                            self.vectors[dst]
                                .selection
                                .as_ref()
                                .unwrap()
                                .export(b, s, &mut out);
                            self.vectors[dst].location = Location::Buffer;
                            self.vectors[dst].output = out;
                        }
                        self.vectors[dst].output.replace(row, v);
                    }
                    Err(e) => self.faults.set(row, e),
                }
            }
        }
        true
    }

    /// Borrow contiguous lists directly. For record batches gather only the
    /// item handles, in logical order, into reusable scratch.
    pub(super) fn reduce(&mut self, b: &Bound<'_, 'a>, it: &Iteration, dst: usize, domain: Domain) {
        let index = it.input.index();
        let source = &self.vectors[index];
        if domain.mask.is_none() && self.faults.is_empty() {
            if let columns::Location::Input(s) = source.location {
                if let Some((offsets, child)) = b.list(s) {
                    let items = Bound::new(b.program, (*child).into(), it.scope, b.evaluation);
                    if let Some(stats) = &mut self.stats {
                        stats.projected_items += items.len()
                    }
                    self.reduce_children(&items, it, offsets, dst, None);
                    return;
                }
                if let Some((offsets, child)) = b.grouped(s) {
                    let items = b.items(child, it.scope);
                    if let Some(stats) = &mut self.stats {
                        stats.projected_items += items.len()
                    }
                    self.reduce_children(&items, it, offsets, dst, None);
                    return;
                }
            }
            if matches!(source.location, columns::Location::Buffer)
                && source.output.grouped().is_some()
            {
                let held = std::mem::take(&mut self.vectors[index].output);
                let (offsets, child) = held.grouped().unwrap();
                let items = b.items(child, it.scope);
                if let Some(stats) = &mut self.stats {
                    stats.projected_items += items.len()
                }
                self.reduce_children(&items, it, offsets, dst, None);
                self.vectors[index].output = held;
                return;
            }
        }
        let values = self.items.values();
        self.offsets.clear();
        self.offsets.push(0);
        for i in 0..b.len() {
            if domain.active(i) && !self.faults.failed(i) {
                match Self::begin(source.at(b, i)) {
                    Ok(Cell::Owned(Variable::Array(a))) => {
                        values.extend(a.borrow().iter().cloned().map(Cell::from))
                    }
                    Ok(list) => {
                        if let Some(n) = list.list_len() {
                            values.extend((0..n).map(|j| list.element(j)))
                        } else {
                            self.faults.set(i, Kernel::unsupported("Begin"))
                        }
                    }
                    Err(e) => self.faults.set(i, e),
                }
            }
            self.offsets.push(values.len());
        }
        if let Some(stats) = &mut self.stats {
            stats.gathered_items += values.len()
        }
        let rows = std::mem::take(&mut self.items);
        let offsets = std::mem::take(&mut self.offsets);
        let items = b.items(&rows, it.scope);
        self.reduce_children(&items, it, &offsets, dst, None);
        self.items = rows;
        self.offsets = offsets;
    }

    fn reduce_children(
        &mut self,
        items: &Bound<'_, 'a>,
        it: &Iteration,
        offsets: &[usize],
        dst: usize,
        source: Option<(Slot, Selection<'_>)>,
    ) {
        let mut faults = std::mem::take(&mut self.children);
        faults.clear();
        std::mem::swap(&mut faults, &mut self.faults);
        self.columns(items, &it.body);
        std::mem::swap(&mut faults, &mut self.faults);
        let base = self.faults.errors.len();
        self.faults.errors.append(&mut faults.errors);
        if it.kind == Loop::Map && !it.sum {
            let mut output = std::mem::take(&mut self.vectors[dst].output);
            let child = output.lists(offsets);
            self.export(items, it.body.result, child);
            child.resolve_missing();
            if !faults.is_empty() {
                for (row, range) in offsets.windows(2).enumerate() {
                    if let Some(i) = (range[0]..range[1]).find(|&i| faults.failed(i)) {
                        self.faults.record(row, base + faults.rows[i]);
                    }
                }
            }
            self.vectors[dst].output = output;
            self.children = faults;
            if let Some(stats) = &mut self.stats {
                stats.list_outputs += 1
            }
            return;
        }
        let (out, input) = self.vectors.split_at_mut(dst + 1);
        let results = &input[it.body.result.index() - dst - 1];
        let target = &mut out[dst];
        let totals = &mut target.output;
        let n = offsets.len() - 1;
        if !it.sum {
            let filter = it.kind == Loop::Filter;
            let selection = target.selection.get_or_insert_with(Default::default);
            selection.cached.take();
            selection.rows.clear();
            selection.offsets.clear();
            selection.offsets.push(0);
            let indices = source.map_or(Selection::All, |(_, idx)| idx);
            let mut counts = (!filter).then(|| totals.integers());
            for row in 0..n {
                let mut count = 0i64;
                for i in offsets[row]..offsets[row + 1] {
                    if faults.failed(i) {
                        self.faults.record(row, base + faults.rows[i]);
                        break;
                    }
                    match Kernel::boolean(&results.at(items, i), "JumpIfFalse") {
                        Ok(true) => {
                            count += 1;
                            if filter {
                                selection.rows.push(indices.index(i).unwrap())
                            }
                        }
                        Ok(false) => {}
                        Err(e) => {
                            self.faults.set(row, e);
                            break;
                        }
                    }
                }
                if let Some(values) = &mut counts {
                    values.push(count)
                } else {
                    selection.offsets.push(selection.rows.len())
                }
            }
            if filter {
                if let Some((s, _)) = source {
                    target.location = columns::Location::Filtered(s)
                } else {
                    totals
                        .lists(&selection.offsets)
                        .collect_typed(selection.rows.len(), |i| {
                            items
                                .direct(it.scope, selection.rows[i])
                                .unwrap_or_default()
                        });
                    if let Some(stats) = &mut self.stats {
                        stats.list_outputs += 1
                    }
                }
            }
            self.children = faults;
            return;
        }
        let mut sum = |row: usize| {
            let mut sum = Sum::default();
            for i in offsets[row]..offsets[row + 1] {
                if faults.failed(i) {
                    self.faults.record(row, base + faults.rows[i]);
                    return Cell::Missing;
                }
                sum.add(&results.at(items, i));
            }
            sum.finish().unwrap_or_else(|err| {
                self.faults.set(row, err);
                Cell::Missing
            })
        };
        match results.numbers(items) {
            Some(crate::lane::kernels::Numbers::Integers(values)) if faults.is_empty() => {
                totals.collect_integers(n, |row| {
                    values[offsets[row]..offsets[row + 1]]
                        .iter()
                        .copied()
                        .try_fold(0i64, i64::checked_add)
                        .ok_or_else(|| sum(row))
                });
            }
            _ => totals.collect_numeric(n, &mut sum),
        }
        self.children = faults;
    }
}
