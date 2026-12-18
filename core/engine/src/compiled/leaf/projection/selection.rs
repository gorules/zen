//! Only the adapter can see source coordinates or reconstruct a value.
//! A consumer takes one pass over compact flags in logical row order.
use crate::compiled::core::list::Positions;
use zen_expression::lane::{Column, Values};
use zen_expression::Variable;

pub(super) struct Selection<'s> {
    source: Column<'s>,
    positions: &'s Positions,
}

impl<'s> Selection<'s> {
    pub(super) fn new(source: Column<'s>, positions: &'s Positions) -> Self {
        Self { source, positions }
    }

    pub(super) fn valid(self) -> impl ExactSizeIterator<Item = bool> + 's {
        self.positions.iter().map(move |row| self.source.valid(row))
    }

    pub(super) fn valued(self) -> impl ExactSizeIterator<Item = bool> + 's {
        self.positions.iter().map(move |row| {
            self.source.valid(row)
                && match self.source.values {
                    Values::Any(values) => values
                        .get(row)
                        .is_some_and(|v| !matches!(v, Variable::Null)),
                    _ => true,
                }
        })
    }
}
