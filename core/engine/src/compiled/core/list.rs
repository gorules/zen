use crate::compiled::leaf::Bits;
use std::rc::Rc;

/// Ordered, half-open ranges in the compact child batch. The row number is
/// always in the original parent batch, even after a switch or a failed row.
/// An empty range denotes a valid empty list. An absent range was not run.
pub(crate) struct Spans {
    ranges: Vec<(usize, usize, usize)>,
}

impl Spans {
    pub fn new(rows: usize) -> Self {
        Self {
            ranges: Vec::with_capacity(rows),
        }
    }

    pub fn len(&self) -> usize {
        self.ranges.last().map_or(0, |span| span.2)
    }

    pub fn finish_row(&mut self, row: usize, end: usize) {
        let start = self.len();
        debug_assert!(start <= end);
        self.ranges.push((row, start, end));
    }

    pub fn ranges(&self) -> &[(usize, usize, usize)] {
        &self.ranges
    }

    #[cfg(test)]
    pub fn owner(&self, item: usize) -> Option<(usize, usize)> {
        let at = self.ranges.partition_point(|span| span.2 <= item);
        let &(row, start, _) = self.ranges.get(at)?;
        Some((row, item - start))
    }

    /// A later item that refers to the same object must observe earlier
    /// writes. Keep disjoint items in a single batch, including across rows.
    pub fn batches(
        &self,
        items: &[zen_expression::Variable],
        writes: bool,
    ) -> impl Iterator<Item = std::ops::Range<usize>> {
        let splits = if writes {
            self.conflicts(items)
        } else {
            Vec::new()
        };
        let mut start = 0;
        splits
            .into_iter()
            .chain(std::iter::once(items.len()))
            .map(move |end| std::mem::replace(&mut start, end)..end)
    }

    fn conflicts(&self, items: &[zen_expression::Variable]) -> Vec<usize> {
        use zen_expression::Variable;
        let mut splits = Vec::new();
        let mut start = 0;
        let mut seen = ahash::HashMap::default();
        let mut pending = Vec::new();
        for &(_, first, end) in self.ranges() {
            if end - first < 2 {
                continue;
            }
            seen.clear();
            for at in first..end {
                pending.push(items[at].clone());
                while let Some(value) = pending.pop() {
                    let id = match &value {
                        Variable::Object(o) => Rc::as_ptr(o).cast::<()>(),
                        Variable::Array(a) => Rc::as_ptr(a).cast::<()>(),
                        _ => continue,
                    };
                    if let Some(prev) = seen.insert(id, at) {
                        if prev == at {
                            continue;
                        }
                        if prev >= start {
                            splits.push(at);
                            start = at;
                        }
                    }
                    let container =
                        |v: &&Variable| matches!(v, Variable::Object(_) | Variable::Array(_));
                    match value {
                        Variable::Object(o) => {
                            pending.extend(o.borrow().values().filter(container).cloned())
                        }
                        Variable::Array(a) => {
                            pending.extend(a.borrow().iter().filter(container).cloned())
                        }
                        _ => unreachable!(),
                    }
                }
            }
        }
        splits
    }

    /// Rebuild only parent metadata. Failed parents still own their
    /// ranges so every following offset addresses the original item.
    pub fn layout(&self, failed: &[bool]) -> (Vec<i32>, Vec<u64>) {
        let rows = failed.len();
        let mut offsets = Vec::with_capacity(rows + 1);
        let mut valid = vec![0u64; rows.div_ceil(64)];
        let mut next = self.ranges().iter().peekable();
        let mut total = 0i32;
        offsets.push(0);
        for (row, &fault) in failed.iter().enumerate() {
            if let Some(&&(span_row, start, end)) = next.peek() {
                if span_row == row {
                    total += (end - start) as i32;
                    if !fault {
                        Bits::set(&mut valid, row, true);
                    }
                    next.next();
                }
            }
            offsets.push(total);
        }
        (offsets, valid)
    }

    pub fn items(&self) -> Vec<(usize, usize)> {
        let mut items = Vec::with_capacity(self.len());
        for &(row, start, end) in &self.ranges {
            items.extend((0..end - start).map(|i| (row, i)));
        }
        items
    }

    /// Delay allocating source indices until encountering a gap. Dense
    /// inputs only need ranges, even with thousands of items per row.
    pub fn select(
        rows: &[usize],
        children: usize,
        range: impl Fn(usize) -> Option<(usize, usize)>,
        mut missing: impl FnMut(usize),
    ) -> (Self, Option<Rc<[usize]>>) {
        let mut spans = Self::new(rows.len());
        let mut picks: Option<Vec<usize>> = None;
        for &row in rows {
            let Some((start, end)) = range(row) else {
                missing(row);
                continue;
            };
            let n = spans.len();
            if start != n && picks.is_none() {
                picks = Some((0..n).collect());
            }
            if let Some(picks) = &mut picks {
                picks.extend(start..end);
            }
            spans.finish_row(row, n + end - start);
        }
        let selected = spans.len();
        if selected != children && picks.is_none() {
            picks = Some((0..selected).collect());
        }
        (spans, picks.map(Into::into))
    }
}

#[cfg(test)]
mod tests {
    use super::Spans;

    #[test]
    fn selected_spans_preserve_owners_and_local_indices() {
        let ranges = [Some((0, 2)), Some((2, 2)), Some((2, 5)), None];
        let mut missing = Vec::new();
        let (s, picks) = Spans::select(&[2, 3, 1, 0, 2], 6, |r| ranges[r], |r| missing.push(r));
        assert_eq!(missing, [3]);
        assert_eq!(s.ranges(), &[(2, 0, 3), (1, 3, 3), (0, 3, 5), (2, 5, 8)]);
        assert_eq!(picks.as_deref(), Some(&[2, 3, 4, 0, 1, 2, 3, 4][..]));
        for (i, owner) in s.items().into_iter().enumerate() {
            assert_eq!(s.owner(i), Some(owner));
        }
        assert_eq!(s.owner(8), None);
        let (_, dense) = Spans::select(&[0, 1, 2], 5, |r| ranges[r], |_| unreachable!());
        assert!(dense.is_none());
    }
}
