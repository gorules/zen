//! A compact list has one coordinate system. Ordinals, ancestry and sparse
//! source rows are views of the same boundaries. A sequential consumer
//! crosses a boundary once, even for repeated or out-of-order input rows.
use crate::compiled::census::Census;
use crate::compiled::leaf::Bits;
use std::cell::{Cell, OnceCell};
use std::ops::Range;
use std::rc::Rc;

#[derive(Debug)]
pub(crate) struct Offsets {
    pub ends: Rc<[i32]>,
    cursor: Cell<usize>,
}

impl Offsets {
    pub fn new(ends: Rc<[i32]>) -> Self {
        Self {
            ends,
            cursor: Cell::new(0),
        }
    }

    pub fn rows(&self) -> usize {
        self.ends.len() - 1
    }

    pub fn len(&self) -> usize {
        self.ends[self.rows()] as usize
    }

    pub fn range(&self, parent: usize) -> Range<usize> {
        self.ends[parent] as usize..self.ends[parent + 1] as usize
    }

    pub fn owner(&self, item: usize) -> usize {
        debug_assert!(item < self.len());
        let mut row = self.cursor.get();
        let i = item as i32;
        if self.ends[row] <= i && i < self.ends[row + 1] {
            return row;
        }
        if i >= self.ends[row + 1] && i < self.ends[row + 2] {
            row += 1;
        } else if i == self.ends[row + 1] {
            while self.ends[row + 1] <= i {
                row += 1;
            }
        } else {
            row = self.ends.partition_point(|&end| end <= i) - 1;
        }
        self.cursor.set(row);
        row
    }

    pub fn pairs(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        (0..self.rows()).flat_map(|row| (0..self.range(row).len()).map(move |i| (row, i)))
    }
}

// A child selection has a source start for each parent. A broadcast
// instead repeats the parent row itself. Both are shared by all fields.
#[derive(Debug)]
pub(crate) struct Ranges {
    offsets: Rc<Offsets>,
    starts: Option<Rc<[usize]>>,
    parent: Option<Positions>,
    keys: OnceCell<Option<Rc<[i32]>>>,
    dense: OnceCell<Rc<[usize]>>,
}

#[derive(Clone, Debug)]
pub(crate) enum Positions {
    Rows(Rc<[usize]>),
    Ranges(Rc<Ranges>),
}

impl Positions {
    pub fn ranges(offsets: Rc<Offsets>, starts: Option<Vec<usize>>) -> Self {
        Self::Ranges(Rc::new(Ranges {
            offsets,
            starts: starts.map(Rc::from),
            parent: None,
            keys: OnceCell::new(),
            dense: OnceCell::new(),
        }))
    }

    pub fn through(&self, parent: &Self) -> Self {
        match self {
            Self::Rows(rows) => Self::Rows(rows.iter().map(|&i| parent.at(i)).collect()),
            Self::Ranges(r) => Self::Ranges(Rc::new(Ranges {
                offsets: r.offsets.clone(),
                starts: r.starts.clone(),
                parent: Some(match &r.parent {
                    Some(outer) => outer.through(parent),
                    None => parent.clone(),
                }),
                keys: OnceCell::new(),
                dense: OnceCell::new(),
            })),
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Self::Rows(rows) => rows.len(),
            Self::Ranges(r) => r.offsets.len(),
        }
    }

    pub fn at(&self, i: usize) -> usize {
        match self {
            Self::Rows(rows) => rows[i],
            Self::Ranges(r) => {
                let row = r.offsets.owner(i);
                let at = match &r.starts {
                    None => row,
                    Some(starts) => starts[row] + (i - r.offsets.ends[row] as usize),
                };
                r.parent.as_ref().map_or(at, |parent| parent.at(at))
            }
        }
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = usize> + '_ {
        (0..self.len()).map(|i| self.at(i))
    }

    pub fn gather(&self, bits: &[u64]) -> Vec<u64> {
        match self {
            Self::Rows(rows) => Bits::gather(bits, rows),
            Self::Ranges(_) => Bits::of(self.len(), |i| Bits::get(bits, self.at(i))),
        }
    }

    pub fn matches(&self, at: &Rc<[usize]>) -> bool {
        matches!(self, Self::Rows(p) if Rc::ptr_eq(p, at) || p == at)
    }

    pub fn dense(&self) -> &Rc<[usize]> {
        match self {
            Self::Rows(rows) => rows,
            Self::Ranges(r) => r.dense.get_or_init(|| {
                Census::domain("list dense indices", self.len(), size_of::<usize>());
                self.iter().collect()
            }),
        }
    }

    pub fn keys<'s>(&'s self, direct: &'s OnceCell<Option<Rc<[i32]>>>) -> Option<&'s [i32]> {
        let keys = match self {
            Self::Rows(_) => direct,
            Self::Ranges(r) => &r.keys,
        };
        keys.get_or_init(|| {
            if matches!(self, Self::Ranges(_)) {
                Census::domain("list lane keys", self.len(), size_of::<i32>());
            }
            self.iter().map(|row| i32::try_from(row).ok()).collect()
        })
        .as_deref()
    }
}

// Append offsets in the selected order. Gaps, reversals and duplicate
// parents require source starts, but never an index for every item.
pub(crate) struct Layout {
    ends: Vec<i32>,
    starts: Option<Vec<usize>>,
    valid: Vec<u64>,
}

impl Layout {
    pub fn new(rows: usize) -> Self {
        let mut ends = Vec::with_capacity(rows + 1);
        ends.push(0);
        Self {
            ends,
            starts: None,
            valid: vec![0; rows.div_ceil(64)],
        }
    }

    // Public list offsets are signed 32-bit values. A repeated dictionary
    // entry can exceed the compact address space even with valid source
    // offsets. Leave a hole for that parent and keep later offsets sound.
    pub fn push(&mut self, range: Option<(usize, usize)>) -> bool {
        let row = self.ends.len() - 1;
        let n = self.ends[row] as usize;
        let mut ok = true;
        let span = range.and_then(|(start, end)| {
            let next = end
                .checked_sub(start)
                .and_then(|len| n.checked_add(len))
                .and_then(|end| i32::try_from(end).ok());
            ok = next.is_some();
            next.map(|next| (start, next))
        });
        if span.is_some() {
            Bits::on(&mut self.valid, row);
        }
        let (start, end) = span.unwrap_or((n, self.ends[row]));
        if start != n && end != self.ends[row] && self.starts.is_none() {
            self.starts = Some(self.ends[..row].iter().map(|&i| i as usize).collect());
        }
        if let Some(starts) = &mut self.starts {
            starts.push(start);
        }
        self.ends.push(end);
        ok
    }

    pub fn valid(&self, row: usize) -> bool {
        Bits::get(&self.valid, row)
    }

    pub fn len(&self) -> usize {
        *self.ends.last().unwrap() as usize
    }

    pub fn finish(self, source_len: usize) -> (Rc<Offsets>, Vec<u64>, Option<Positions>) {
        let offsets = Rc::new(Offsets::new(self.ends.into()));
        let pick = (self.starts.is_some() || source_len != offsets.len()).then(|| {
            let starts = self.starts.unwrap_or_else(|| {
                offsets.ends[..offsets.rows()]
                    .iter()
                    .map(|&i| i as usize)
                    .collect()
            });
            Census::domain("list source starts", starts.len(), size_of::<usize>());
            Positions::ranges(offsets.clone(), Some(starts))
        });
        Census::domain("list offsets", offsets.rows() + 1, size_of::<i32>());
        (offsets, self.valid, pick)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_offsets_never_wrap_into_another_parent() {
        let max = i32::MAX as usize;
        let mut layout = Layout::new(3);
        assert!(layout.push(Some((0, max - 1))));
        assert!(!layout.push(Some((2, 4))));
        assert!(layout.push(Some((0, 1))));
        let (offsets, valid, pick) = layout.finish(max);
        assert_eq!(valid, [0b101]);
        assert_eq!(offsets.range(1), max - 1..max - 1);
        assert_eq!(pick.unwrap().at(max - 1), 0);
    }

    #[test]
    fn ranges_compose_gaps_repeats_and_empty_parents() {
        let mut layout = Layout::new(5);
        for range in [Some((2, 5)), None, Some((2, 2)), Some((0, 2)), Some((2, 5))] {
            layout.push(range);
        }
        let (offsets, valid, pick) = layout.finish(6);
        let pick = pick.unwrap();
        assert_eq!(valid, [0b11101]);
        assert_eq!(pick.iter().collect::<Vec<_>>(), [2, 3, 4, 0, 1, 2, 3, 4]);
        for (i, (row, ordinal)) in offsets.pairs().enumerate() {
            assert_eq!(offsets.owner(i), row);
            assert_eq!(offsets.range(row).start + ordinal, i);
        }
        assert_eq!(offsets.owner(0), 0);
        assert_eq!(offsets.owner(5), 4);
        assert_eq!(offsets.owner(4), 3);
    }
}
