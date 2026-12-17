use crate::compiled::leaf::Bits;
use std::cell::OnceCell;
use std::rc::Rc;

pub(crate) type Family = (Rc<[usize]>, Rc<[usize]>);

#[derive(Clone)]
pub(crate) struct Frame {
    pub offsets: Rc<[i32]>,
    pub validity: Option<Rc<[u64]>>,
    pub children: usize,
}

pub(crate) struct Kin {
    pub at: usize,
    pub kids: Rc<[usize]>,
    pub parents: Rc<[usize]>,
    pub identity: bool,
    codes: OnceCell<Option<Rc<[i32]>>>,
}

impl Frame {
    pub fn range(&self, row: usize) -> Option<(usize, usize)> {
        if self
            .validity
            .as_ref()
            .is_some_and(|bits| !Bits::get(bits, row))
        {
            return None;
        }
        let a = usize::try_from(*self.offsets.get(row)?).unwrap_or(0);
        let b = usize::try_from(*self.offsets.get(row + 1)?)
            .unwrap_or(0)
            .max(a);
        Some((a.min(self.children), b.min(self.children)))
    }

    /// Resolve a child offset without assuming that every row owns an item.
    pub fn owner(&self, child: usize) -> Option<(usize, usize)> {
        if child >= self.children {
            return None;
        }
        let row = self
            .offsets
            .partition_point(|&o| o as usize <= child)
            .checked_sub(1)?;
        let (a, b) = self.range(row)?;
        (a..b).contains(&child).then(|| (row, child - a))
    }

    pub fn identity(&self, kids: &[usize]) -> bool {
        kids.len() == self.children && kids.iter().enumerate().all(|(i, &k)| i == k)
    }
}

impl Kin {
    pub fn new(at: usize, kids: Rc<[usize]>, parents: Rc<[usize]>, identity: bool) -> Self {
        Self {
            at,
            kids,
            parents,
            identity,
            codes: OnceCell::new(),
        }
    }

    pub fn spans(frame: &Frame, rows: usize) -> Option<Family> {
        if frame.validity.is_some() {
            return None;
        }
        let offsets = frame.offsets.get(..=rows)?;
        let ordered = offsets.first() == Some(&0)
            && offsets.last().and_then(|&end| usize::try_from(end).ok()) == Some(frame.children)
            && offsets.windows(2).all(|pair| pair[0] <= pair[1]);
        if !ordered {
            return None;
        }
        let mut parents = Vec::with_capacity(frame.children);
        for (row, pair) in offsets.windows(2).enumerate() {
            parents.extend(std::iter::repeat_n(row, (pair[1] - pair[0]) as usize));
        }
        Some(((0..frame.children).collect(), parents.into()))
    }

    pub fn gather(
        positions: &[usize],
        capacity: usize,
        range: impl Fn(usize) -> Option<(usize, usize)>,
        mut visit: impl FnMut(usize, Option<(usize, usize)>),
    ) -> (Vec<usize>, Vec<usize>) {
        let mut kids = Vec::with_capacity(capacity);
        let mut parents = Vec::with_capacity(capacity);
        for &row in positions {
            match range(row) {
                Some((a, b)) => {
                    let start = kids.len();
                    kids.extend(a..b);
                    parents.extend(std::iter::repeat_n(row, b.saturating_sub(a)));
                    visit(row, Some((start, kids.len())));
                }
                None => visit(row, None),
            }
        }
        (kids, parents)
    }

    pub fn codes(&self) -> Option<Rc<[i32]>> {
        self.codes
            .get_or_init(|| {
                self.parents
                    .iter()
                    .map(|&row| i32::try_from(row).ok())
                    .collect()
            })
            .clone()
    }
}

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
                        zen_expression::lane::Bits::set(&mut valid, row, true);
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
    use super::{Frame, Kin, Spans};
    use std::rc::Rc;

    fn frame(offsets: &[i32], validity: Option<&[u64]>, children: usize) -> Frame {
        Frame {
            offsets: offsets.into(),
            validity: validity.map(Rc::from),
            children,
        }
    }

    #[test]
    fn invalid_rows_have_no_range_and_empty_lists_do() {
        let lists = frame(&[0, 2, 2, 5], Some(&[0b101]), 5);
        assert_eq!(lists.range(0), Some((0, 2)));
        assert_eq!(lists.range(1), None);
        assert_eq!(lists.range(2), Some((2, 5)));
        assert_eq!(lists.range(3), None);
        assert_eq!(lists.owner(2), Some((2, 0)));
        assert_eq!(lists.owner(4), Some((2, 2)));
        assert_eq!(lists.owner(5), None);
        let empty = frame(&[0, 3, 3], None, 3);
        assert_eq!(empty.range(1), Some((3, 3)));
    }

    #[test]
    fn ranges_clamp_to_children() {
        let lists = frame(&[0, 4, 2, 9], None, 6);
        assert_eq!(lists.range(1), Some((4, 4)));
        assert_eq!(lists.range(2), Some((2, 6)));
    }

    #[test]
    fn kin_spans_and_gather_agree() {
        let lists = frame(&[0, 2, 2, 5], None, 5);
        let (kids, parents) = Kin::spans(&lists, 3).unwrap_or_else(|| (Rc::from([]), Rc::from([])));
        let mut seen = Vec::new();
        let (gathered, owners) = Kin::gather(
            &[0, 1, 2],
            5,
            |row| lists.range(row),
            |row, span| seen.push((row, span)),
        );
        assert_eq!(&*kids, gathered.as_slice());
        assert_eq!(&*parents, owners.as_slice());
        assert_eq!(
            seen,
            vec![(0, Some((0, 2))), (1, Some((2, 2))), (2, Some((2, 5)))]
        );
        assert!(lists.identity(&gathered));
        assert!(Kin::spans(&frame(&[0, 2, 5], Some(&[0b11]), 5), 2).is_none());
    }

    #[test]
    fn kin_codes_are_parent_rows() {
        let kin = Kin::new(0, Rc::from([0, 1, 2]), Rc::from([0, 0, 1]), true);
        assert_eq!(kin.codes().as_deref(), Some(&[0, 0, 1][..]));
    }

    #[test]
    fn selected_spans_preserve_owners_and_local_indices() {
        let f = frame(&[0, 2, 2, 5, 6], Some(&[0b0111]), 6);
        let mut missing = Vec::new();
        let (s, picks) = Spans::select(&[2, 3, 1, 0, 2], 6, |r| f.range(r), |r| missing.push(r));
        assert_eq!(missing, [3]);
        assert_eq!(s.ranges(), &[(2, 0, 3), (1, 3, 3), (0, 3, 5), (2, 5, 8)]);
        assert_eq!(picks.as_deref(), Some(&[2, 3, 4, 0, 1, 2, 3, 4][..]));
        for (i, owner) in s.items().into_iter().enumerate() {
            assert_eq!(s.owner(i), Some(owner));
        }
        assert_eq!(s.owner(8), None);
        let (_, dense) = Spans::select(&[0, 1, 2], 5, |r| f.range(r), |_| unreachable!());
        assert!(dense.is_none());
    }
}
