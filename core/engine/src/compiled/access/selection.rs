use std::ops::Range;
use zen_expression::context::EvaluationContext;

/// Row numbers are local to a view. Order and repetitions are significant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selection<'a> {
    All(usize),
    One(usize),
    Range { start: usize, len: usize },
    Indices(&'a [usize]),
}

impl<'a> From<&'a [usize]> for Selection<'a> {
    fn from(rows: &'a [usize]) -> Self {
        match rows {
            [i] => Self::One(*i),
            _ => Self::Indices(rows),
        }
    }
}
impl From<Range<usize>> for Selection<'_> {
    fn from(r: Range<usize>) -> Self {
        if r.start == 0 {
            Self::All(r.len())
        } else {
            Self::Range {
                start: r.start,
                len: r.len(),
            }
        }
    }
}
impl Selection<'_> {
    pub fn len(self) -> usize {
        match self {
            Self::All(n) | Self::Range { len: n, .. } => n,
            Self::One(_) => 1,
            Self::Indices(s) => s.len(),
        }
    }
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }
    pub(crate) fn at(self, i: usize) -> usize {
        match self {
            Self::All(_) => i,
            Self::One(j) => j,
            Self::Range { start, .. } => start + i,
            Self::Indices(a) => a[i],
        }
    }
    pub(crate) fn context(self, cx: &EvaluationContext) -> EvaluationContext {
        match self {
            Self::All(_) | Self::Range { start: 0, .. } => cx.clone(),
            Self::One(i) => cx.at(i),
            Self::Indices(idx) => cx.rows(idx),
            Self::Range { .. } => cx.rows(&self.into_iter().collect::<Vec<_>>()),
        }
    }
}
pub struct Rows<'a> {
    rows: Selection<'a>,
    range: Range<usize>,
}
impl Iterator for Rows<'_> {
    type Item = usize;
    fn next(&mut self) -> Option<Self::Item> {
        self.range.next().map(|i| self.rows.at(i))
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.range.size_hint()
    }
}
impl ExactSizeIterator for Rows<'_> {}
impl DoubleEndedIterator for Rows<'_> {
    fn next_back(&mut self) -> Option<usize> {
        self.range.next_back().map(|i| self.rows.at(i))
    }
}
impl<'a> IntoIterator for Selection<'a> {
    type Item = usize;
    type IntoIter = Rows<'a>;
    fn into_iter(self) -> Self::IntoIter {
        Rows {
            rows: self,
            range: 0..self.len(),
        }
    }
}

/// Stay dense until a predicate excludes the first row.
#[derive(Clone)]
pub(crate) enum Active {
    All(usize),
    Sparse(Vec<usize>),
}
impl Active {
    pub fn new(n: usize) -> Self {
        Self::All(n)
    }
    pub fn selection(&self) -> Selection<'_> {
        match self {
            Self::All(n) => Selection::All(*n),
            Self::Sparse(s) => s.as_slice().into(),
        }
    }
    pub fn retain(&mut self, mut keep: impl FnMut(usize) -> bool) {
        match self {
            Self::All(n) => {
                let n = *n;
                if let Some(i) = (0..n).find(|&i| !keep(i)) {
                    let mut v = Vec::with_capacity(n - 1);
                    v.extend(0..i);
                    v.extend((i + 1..n).filter(|&j| keep(j)));
                    *self = Self::Sparse(v);
                }
            }
            Self::Sparse(v) => v.retain(|&i| keep(i)),
        }
    }
}
impl From<Selection<'_>> for Active {
    fn from(s: Selection) -> Self {
        match s {
            Selection::All(n) => Self::All(n),
            _ => Self::Sparse(s.into_iter().collect()),
        }
    }
}
