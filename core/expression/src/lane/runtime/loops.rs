use super::*;
use crate::functions::ClosureFunction as Loop;
use crate::lane::{builtins::Sum, compiler::Iteration};
use crate::vm::interval::VmInterval;

impl<'a> Runner<'a> {
    pub(super) fn iterate(
        &mut self,
        b: &Bound<'_, 'a>,
        it: &Iteration,
        mut source: Cell<'a>,
    ) -> Result<Cell<'a>> {
        if let Cell::Owned(v) = &source {
            if let Some(interval) = v.dynamic::<VmInterval>() {
                source = Variable::from_array(
                    interval
                        .to_array()
                        .ok_or_else(|| Kernel::unsupported("Begin"))?,
                )
                .into();
            }
        }
        let n = source
            .list_len()
            .ok_or_else(|| Kernel::unsupported("Begin"))?;
        let mut count = 0usize;
        let mut values = Vec::new();
        let mut sum = Sum::default();
        for index in 0..n {
            let item = source.element(index);
            self.row.push_item(it.scope, item.clone());
            let result = self.block(b, &it.body);
            self.row.pop_item();
            let v = result?;
            match it.kind {
                Loop::Map if it.sum => sum.add(&v),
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
                            values.push(item.materialize())
                        }
                    }
                }
            }
        }
        Ok(match it.kind {
            Loop::Map if it.sum => sum.finish()?,
            Loop::Map | Loop::FlatMap | Loop::Filter => Variable::from_array(values).into(),
            Loop::All | Loop::None => Cell::Bool(true),
            Loop::Some => Cell::Bool(false),
            Loop::One => Cell::Bool(count == 1),
            Loop::Count => Cell::Number(count.into()),
        })
    }

    /// A complete, ordered child domain can execute the same block once over
    /// child columns. Segments restore the first item error for each parent.
    pub(super) fn reduce_children(
        &mut self,
        b: &Bound<'_, 'a>,
        it: &Iteration,
        offsets: &[usize],
        child: Column<'a>,
        dst: usize,
    ) -> bool {
        let items = Bound::new(b.program, child.into(), it.scope);
        let mut faults = std::mem::take(&mut self.children);
        faults.clear();
        faults.resize_with(items.len(), || None);
        std::mem::swap(&mut faults, &mut self.faults);
        self.columns(&items, &it.body);
        std::mem::swap(&mut faults, &mut self.faults);
        let (out, input) = self.vectors.split_at_mut(dst + 1);
        let results = &input[it.body.result.index() - dst - 1];
        if let Some(crate::lane::kernels::Numbers::Integers(values)) = results.numbers(&items) {
            let totals = out[dst].output.integers();
            totals.reserve(b.len());
            for pair in offsets.windows(2) {
                let Some(total) = values[pair[0]..pair[1]]
                    .iter()
                    .copied()
                    .try_fold(0i64, i64::checked_add)
                else {
                    break;
                };
                totals.push(total);
            }
            if totals.len() == b.len() {
                self.children = faults;
                return false;
            }
        }
        let totals = out[dst].output.decimals();
        let mut failed = false;
        for (row, pair) in offsets.windows(2).enumerate() {
            let mut sum = Sum::default();
            for (i, fault) in faults.iter_mut().enumerate().take(pair[1]).skip(pair[0]) {
                if fault.is_some() {
                    self.faults[row] = fault.take();
                    break;
                }
                sum.add(&results.at(&items, i));
            }
            let mut total = rust_decimal::Decimal::ZERO;
            if self.faults[row].is_none() {
                match sum.finish() {
                    Ok(Cell::Number(n)) => total = n,
                    Err(err) => self.faults[row] = Some(Box::new(err.into())),
                    _ => unreachable!(),
                }
            }
            failed |= self.faults[row].is_some();
            totals.push(total);
        }
        if failed {
            let buffer = &mut out[dst].output;
            buffer.mask(|i| self.faults[i].is_none());
        }
        self.children = faults;
        failed
    }
}
