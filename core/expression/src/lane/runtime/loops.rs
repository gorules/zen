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

    /// Borrow contiguous lists directly. For record batches gather only the
    /// item handles, in logical order, into reusable scratch.
    pub(super) fn reduce(&mut self, b: &Bound<'_, 'a>, it: &Iteration, dst: usize, domain: Domain) {
        let source = &self.vectors[it.input.index()];
        if let columns::Location::Input(s) = source.location {
            if let Some((offsets, child, item, map, selection)) = b.stored_list(s) {
                if let Some(mapping) =
                    map.project_scope(b.program.slots(), child.layout(), it.scope, item)
                {
                    let mut items = b.program.link(&mapping, child);
                    items.root = it.scope;
                    if let Some(stats) = &mut self.stats {
                        stats.linked_reductions += 1
                    }
                    if domain.mask.is_none()
                        && self.faults.is_empty()
                        && matches!(selection, Selection::All)
                    {
                        self.reduce_children(&items, it, offsets, dst);
                    } else {
                        let mut rows = Vec::new();
                        let mut selected = vec![0];
                        for i in 0..b.len() {
                            if domain.active(i) && !self.faults.failed(i) {
                                let r = selection.index(i).expect("logical parent");
                                rows.extend(offsets[r]..offsets[r + 1]);
                            }
                            selected.push(rows.len());
                        }
                        self.reduce_children(&items.select(&rows), it, &selected, dst)
                    }
                    return;
                }
            }
            if let Some((offsets, child)) = b
                .list(s)
                .filter(|_| domain.mask.is_none() && self.faults.is_empty())
            {
                let items = Bound::new(b.program, (*child).into(), it.scope);
                self.reduce_children(&items, it, offsets, dst);
                return;
            }
        }
        self.items.clear();
        self.offsets.clear();
        self.offsets.push(0);
        for i in 0..b.len() {
            if domain.active(i) && !self.faults.failed(i) {
                match Self::begin(source.at(b, i)) {
                    Ok(Cell::Owned(Variable::Array(a))) => self
                        .items
                        .extend(a.borrow().iter().cloned().map(Cell::from)),
                    Ok(list) => {
                        if let Some(n) = list.list_len() {
                            self.items.extend((0..n).map(|j| list.element(j)))
                        } else {
                            self.faults.set(i, Kernel::unsupported("Begin"))
                        }
                    }
                    Err(e) => self.faults.set(i, e),
                }
            }
            self.offsets.push(self.items.len());
        }
        let rows = std::mem::take(&mut self.items);
        let offsets = std::mem::take(&mut self.offsets);
        let items = Bound::items(b.program, &rows, it.scope);
        self.reduce_children(&items, it, &offsets, dst);
        self.items = rows;
        self.offsets = offsets;
    }

    fn reduce_children(
        &mut self,
        items: &Bound<'_, 'a>,
        it: &Iteration,
        offsets: &[usize],
        dst: usize,
    ) {
        let mut faults = std::mem::take(&mut self.children);
        faults.clear();
        std::mem::swap(&mut faults, &mut self.faults);
        self.columns(items, &it.body);
        std::mem::swap(&mut faults, &mut self.faults);
        let (out, input) = self.vectors.split_at_mut(dst + 1);
        let results = &input[it.body.result.index() - dst - 1];
        let totals = &mut out[dst].output;
        let n = offsets.len() - 1;
        let base = self.faults.errors.len();
        self.faults.errors.append(&mut faults.errors);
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
