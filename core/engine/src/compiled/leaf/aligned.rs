//! Same-row writes over packed lists. Both kinds of directory key a
//! receiver by source and parent ordinal. A weave only owns a shell if
//! the same key occurs at two different logical positions. Here every
//! reached (source, i) is reached at i, including through earlier aligned
//! writes. No first or subsequent loan can make this weave an owner.
//!
//! This proof stops at the parent. Keep the original directory, child
//! selections and any live handles. In particular, neither an arbitrary
//! borrowed overlay nor a pick with no loans yet is an aligned operand.
use super::views::Locations;
use super::{Bits, Leaf, Occurrences, Stitched};
use crate::compiled::census::Census;
use std::rc::Rc;

#[derive(Clone, Debug)]
pub(crate) struct Aligned(Rc<[usize]>);

impl Aligned {
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn piece(&self, row: usize) -> usize {
        self.0[row]
    }
}

impl Stitched<'_> {
    pub(crate) fn aligned_lists(&self) -> bool {
        matches!(self.located, Locations::Aligned(_))
    }
}

impl<'a> Leaf<'a> {
    fn aligned_operand(&self) -> bool {
        match self {
            Self::List(_) | Self::Records(_) => true,
            Self::Masked(mask) => mask.inner.aligned_operand(),
            Self::Stitched(route) => route.aligned_lists(),
            _ => false,
        }
    }

    // Field publication already knows the ordinal mapping. Bind only
    // the winning pieces, without first constructing a general weave.
    pub(crate) fn merge_lists(&self, patch: &Self, take: &[u64]) -> Option<Self> {
        if !self.aligned_operand() || !patch.aligned_operand() {
            return None;
        }
        let rows = self.len();
        debug_assert_eq!(patch.len(), rows);
        Census::domain("field routed rows", rows, size_of::<usize>());
        Some(Self::aligned(rows, |row| {
            Some(if Bits::get(take, row) { patch } else { self })
        }))
    }

    // General joins have to prove alignment before discarding a weave.
    // Never infer ownership from a permutation's final physical keys.
    pub(super) fn stitched_lists(sources: &[Self], at: &[(usize, usize)]) -> Option<Self> {
        let rows = at.len();
        if rows == 0
            || !sources
                .iter()
                .all(|s| s.aligned_operand() && s.len() == rows)
            || !at.iter().enumerate().all(|(i, &(_, row))| i == row)
        {
            return None;
        }
        Some(Self::aligned(rows, |row| Some(&sources[at[row].0])))
    }

    // A deletion can remove the last use of a piece without inserting
    // another one. Never seal or inspect that piece on a later capture.
    pub(super) fn restrict_lists(&self, mask: &[u64]) -> Self {
        Self::aligned(self.len(), |row| Bits::get(mask, row).then_some(self))
    }

    fn aligned<'s>(rows: usize, choose: impl Fn(usize) -> Option<&'s Self>) -> Self
    where
        'a: 's,
    {
        let mut sources = Vec::new();
        let mut ids = ahash::HashMap::default();
        let mut missing = None;
        let pieces = (0..rows)
            .map(|row| {
                let selected = choose(row)
                    .and_then(|leaf| leaf.origin(row))
                    .filter(|(leaf, at)| leaf.present_at(*at));
                let Some((source, at)) = selected else {
                    return *missing.get_or_insert_with(|| {
                        // Even a dense read of the underlying values must
                        // see a hole here, never an unselected receiver.
                        sources.push(Self::masked(Self::missing(rows), &Rc::from([])));
                        sources.len() - 1
                    });
                };
                debug_assert_eq!(at, row);
                let key = match source {
                    Self::List(list) => Rc::as_ptr(list).cast::<()>(),
                    Self::Records(records) => Rc::as_ptr(records).cast::<()>(),
                    _ => unreachable!("aligned packed list"),
                };
                *ids.entry(key).or_insert_with(|| {
                    sources.push(source.clone());
                    sources.len() - 1
                })
            })
            .collect();
        Census::domain("aligned list sources", ids.len(), size_of::<Self>());
        if sources.len() == 1 {
            return sources.pop().unwrap();
        }
        Self::routed(
            sources,
            Locations::Aligned(Aligned(pieces)),
            Occurrences::Borrowed,
        )
    }
}
