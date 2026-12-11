use super::{Column, Evaluated, Table};
use crate::compiled::bound::Bound;
use crate::compiled::leaf::Bits;
use crate::compiled::trace::record::FieldColumn;
use zen_expression::lane::Pieces;

pub(crate) struct Dispatch {
    pieces: Vec<Pieces>,
    strides: Vec<usize>,
    lut: Option<Vec<u32>>,
    candidates: Vec<Vec<u64>>,
    pub(super) chosen: Option<Vec<i32>>,
}

impl Dispatch {
    const LUT: usize = 1 << 16;

    pub(super) fn build(columns: &[Column], rules: usize, words: usize) -> Option<Dispatch> {
        let pieces = columns
            .iter()
            .map(|column| match column {
                Column::Field { cells, empty, .. } => cells.pieces(empty),
                Column::Plain { .. } => None,
            })
            .collect::<Option<Vec<Pieces>>>()?;
        let mut strides = Vec::with_capacity(pieces.len());
        let mut size = 1usize;
        for p in &pieces {
            strides.push(size);
            size = size.saturating_mul(p.len().max(1));
        }
        let mut candidates: Vec<Vec<u64>> = Vec::new();
        let lut = (size <= Self::LUT).then(|| {
            Self::table(
                &pieces,
                &strides,
                size,
                Table::opened(rules, words, 1),
                &mut candidates,
            )
        });
        let firsts: Vec<i32> = candidates
            .iter()
            .map(|bits| {
                bits.iter()
                    .enumerate()
                    .find(|(_, w)| **w != 0)
                    .map_or(-1, |(i, w)| (i * 64 + w.trailing_zeros() as usize) as i32)
            })
            .collect();
        let chosen = lut.as_ref().map(|lut: &Vec<u32>| {
            lut.iter()
                .map(|&at| firsts.get(at as usize).copied().unwrap_or(-1))
                .collect()
        });
        Some(Dispatch {
            pieces,
            strides,
            lut,
            candidates,
            chosen,
        })
    }

    fn table(
        pieces: &[Pieces],
        strides: &[usize],
        size: usize,
        open: Vec<u64>,
        candidates: &mut Vec<Vec<u64>>,
    ) -> Vec<u32> {
        let mut builder = Builder {
            pieces,
            strides,
            memo: vec![ahash::HashMap::default(); pieces.len() + 1],
            candidates,
            lut: Vec::with_capacity(size),
        };
        builder.fill(pieces.len(), open);
        builder.lut
    }
}

struct Builder<'a> {
    pieces: &'a [Pieces],
    strides: &'a [usize],
    memo: Vec<ahash::HashMap<Vec<u64>, usize>>,
    candidates: &'a mut Vec<Vec<u64>>,
    lut: Vec<u32>,
}

impl Builder<'_> {
    fn fill(&mut self, free: usize, bits: Vec<u64>) {
        if free == 0 {
            let at = match self.memo[0].get(&bits) {
                Some(&at) => at,
                None => {
                    let at = self.candidates.len();
                    self.memo[0].insert(bits.clone(), at);
                    self.candidates.push(bits);
                    at
                }
            };
            self.lut.push(at as u32);
            return;
        }
        if let Some(&start) = self.memo[free].get(&bits) {
            self.lut
                .extend_from_within(start..start + self.strides[free]);
            return;
        }
        let start = self.lut.len();
        let piece = &self.pieces[free - 1];
        if piece.bits.is_empty() {
            self.fill(free - 1, bits.clone());
        }
        for b in &piece.bits {
            let mut child = bits.clone();
            Bits::and(&mut child, b);
            self.fill(free - 1, child);
        }
        self.memo[free].insert(bits, start);
    }
}

impl Table {
    pub(super) fn keyed(
        &self,
        dispatch: &Dispatch,
        bound: &Bound,
        evaluated: &[Option<Evaluated>],
        tapped: &mut Option<Vec<FieldColumn>>,
    ) -> Option<Vec<u32>> {
        dispatch.lut.as_ref()?;
        let rows = bound.rows();
        let mut keys = vec![0u32; rows];
        let mut pieces = vec![0u32; rows];
        for (index, ((column, p), stride)) in self
            .columns
            .iter()
            .zip(&dispatch.pieces)
            .zip(&dispatch.strides)
            .enumerate()
        {
            let (Column::Field { cells, .. }, Some(value)) = (column, &evaluated[index]) else {
                continue;
            };
            let (view, failed) = (value.column(), &value.failed);
            self.tap(tapped, index, view, failed);
            match view {
                Some(view) => cells.classify(p, &view, rows, &mut pieces, &bound.context),
                None => pieces.iter_mut().for_each(|x| *x = p.failed),
            }
            let stride = *stride as u32;
            match failed.iter().any(|f| *f) {
                false => keys
                    .iter_mut()
                    .zip(&pieces)
                    .for_each(|(key, piece)| *key += *piece as u32 * stride),
                true => {
                    for ((key, piece), failed) in keys.iter_mut().zip(&pieces).zip(failed) {
                        *key += match failed {
                            true => p.failed as u32,
                            false => *piece as u32,
                        } * stride;
                    }
                }
            }
        }
        Some(keys)
    }

    pub(super) fn dispatched(
        &self,
        dispatch: &Dispatch,
        bound: &Bound,
        evaluated: &[Option<Evaluated>],
    ) -> Vec<u64> {
        let mut tapped = Self::tapping(bound);
        if let (Some(lut), 1) = (&dispatch.lut, self.words) {
            let keys = self
                .keyed(dispatch, bound, evaluated, &mut tapped)
                .unwrap_or_default();
            Self::tapped(bound, tapped);
            return keys
                .iter()
                .map(|key| {
                    lut.get(*key as usize)
                        .and_then(|i| dispatch.candidates.get(*i as usize))
                        .and_then(|bits| bits.first().copied())
                        .unwrap_or(0)
                })
                .collect();
        }
        let (rows, words) = (bound.rows(), self.words);
        let mut keys = vec![0u32; rows];
        let mut pieces = vec![0u32; rows];
        let tail = Self::tail(self.rules);
        let mut all: Vec<u64> = match dispatch.lut {
            Some(_) => Vec::new(),
            None => self.open(rows),
        };
        for (index, ((column, p), stride)) in self
            .columns
            .iter()
            .zip(&dispatch.pieces)
            .zip(&dispatch.strides)
            .enumerate()
        {
            let (Column::Field { cells, .. }, Some(value)) = (column, &evaluated[index]) else {
                continue;
            };
            let (view, failed) = (value.column(), &value.failed);
            self.tap(&mut tapped, index, view, failed);
            match view {
                Some(view) => cells.classify(p, &view, rows, &mut pieces, &bound.context),
                None => pieces.iter_mut().for_each(|x| *x = p.failed),
            }
            for (piece, failed) in pieces.iter_mut().zip(failed) {
                if *failed {
                    *piece = p.failed;
                }
            }
            match dispatch.lut {
                Some(_) => keys
                    .iter_mut()
                    .zip(&pieces)
                    .for_each(|(k, piece)| *k += *piece as u32 * *stride as u32),
                None => {
                    for (row, piece) in pieces.iter().enumerate() {
                        if let Some(bits) = p.bits.get(*piece as usize) {
                            Bits::and(&mut all[row * words..(row + 1) * words], bits);
                        }
                    }
                }
            }
        }
        if let Some(lut) = &dispatch.lut {
            all = Vec::with_capacity(rows * words);
            for key in &keys {
                let index = lut.get(*key as usize).copied().unwrap_or(0) as usize;
                match dispatch.candidates.get(index) {
                    Some(bits) => all.extend(bits.iter().enumerate().map(|(w, b)| {
                        if w + 1 == words {
                            b & tail
                        } else {
                            *b
                        }
                    })),
                    None => all.extend(std::iter::repeat_n(0, words)),
                }
            }
        }
        Self::tapped(bound, tapped);
        all
    }
}
