//! Adapters own the source. A selection kernel gets a one-pass view
//! without row construction, a raw column accessor or a dense conversion.
use super::{Bits, Leaf, ListParents, Picked};
use crate::compiled::census::Census;
use std::rc::Rc;
use zen_expression::lane::{Column, Dictionary, LengthView, Values};

mod selection;
use selection::Selection;

pub(crate) enum LengthBinding<'s> {
    Column,
    Offsets(ListParents<'s>),
    Rows(&'s dyn LengthView),
}

fn project(bits: impl ExactSizeIterator<Item = bool>) -> Vec<u64> {
    let mut out = vec![0; bits.len().div_ceil(64)];
    for (at, set) in bits.enumerate() {
        if set {
            Bits::set(&mut out, at, true);
        }
    }
    out
}

impl Picked<'_> {
    fn selected_source(&self) -> Option<Column<'_>> {
        match &self.source {
            Leaf::Input(input) => Some(input.column),
            _ => self.source.native_storage(),
        }
    }

    pub(super) fn selected_validity(&self) -> Option<&Rc<[u64]>> {
        let source = self.selected_source()?;
        Some(
            self.validity
                .get_or_init(|| project(Selection::new(source, &self.positions).valid()).into()),
        )
    }

    pub(super) fn selected_values(&self) -> Option<Vec<u64>> {
        let source = self.selected_source()?;
        let selection = Selection::new(source, &self.positions);
        if let Values::Any(_) = source.values {
            return Some(project(selection.valued()));
        }
        if self.source.len() > self.positions.len() {
            return Some(project(self.positions.iter().map(|at| !source.null(at))));
        }
        None
    }

    // Keys and validity describe the compact batch. The payload stays in
    // its original allocation. Unsupported encodings use the dense adapter.
    fn projected(&self) -> Option<Column<'_>> {
        let source = match &self.source {
            Leaf::Joined(join) => join.array().column(),
            Leaf::Masked(mask) if matches!(&mask.inner, Leaf::Joined(_)) => {
                self.source.materialize_column()
            }
            _ => self.source.native_storage()?,
        };
        // List loads (including length-only reads) follow dictionary
        // indirection in Lane. A sparse selection only needs compact keys.
        if let Leaf::Input(input) = &self.source {
            if source.items().is_some() {
                let keys = self.positions.keys(&self.codes)?;
                let validity = match source.validity {
                    Some(_) => Some((self.selected_validity()?.as_ref(), 0)),
                    None => None,
                };
                return Some(Column {
                    values: Values::Dict {
                        keys,
                        values: Dictionary::Column(&input.column),
                    },
                    validity,
                });
            }
        }
        let valid = match source.validity {
            Some((bits, 0)) => Some(bits),
            Some(_) => return None,
            None => None,
        };
        let values = match source.values {
            Values::Scaled { mant, scale } => Dictionary::Scaled { mant, scale, valid },
            Values::Dec(values) => Dictionary::Dec { values, valid },
            Values::Bool { bits, offset: 0 } => Dictionary::Bool { bits, valid },
            Values::Text { offsets, data } => Dictionary::Text {
                offsets,
                data,
                valid,
            },
            Values::Any(values) if self.source.stable_cells() => Dictionary::Any(values),
            Values::I64(_)
            | Values::F64(_)
            | Values::Strs(_)
            | Values::Utf8 { .. }
            | Values::LargeUtf8 { .. } => {
                let source = match &self.source {
                    Leaf::Masked(mask) => mask.parts().0,
                    source => source,
                };
                let Leaf::Input(input) = source else {
                    return None;
                };
                Dictionary::Column(&input.column)
            }
            _ => return None,
        };
        let keys = self.positions.keys(&self.codes)?;
        let validity = match valid {
            Some(_) => Some((self.selected_validity()?.as_ref(), 0)),
            None => None,
        };
        Some(Column {
            values: Values::Dict { keys, values },
            validity,
        })
    }
}

impl<'a> Leaf<'a> {
    // Prefer a direct Lane column or an existing packed directory.
    // Never build a source-sized key vector for a sparse issue, force
    // deferred date conversion, or gather a whole column on a miss.
    pub(crate) fn lengths(&self, sparse: bool) -> LengthBinding<'_> {
        if sparse
            && !matches!(
                self,
                Self::Input(_)
                    | Self::Typed(_)
                    | Self::Joined(_)
                    | Self::Any(_)
                    | Self::List(_)
                    | Self::Records(_)
            )
        {
            return LengthBinding::Rows(self);
        }
        let inner = match self {
            Self::Masked(m) => &m.inner,
            _ => self,
        };
        match inner {
            Self::Any(_) | Self::Typed(_) | Self::Joined(_) => return LengthBinding::Column,
            Self::Input(input) => {
                let mut column = input.column;
                while let Values::Dict { values, .. } = column.values {
                    column = values.column();
                }
                return match column.values {
                    Values::Struct { .. } => LengthBinding::Rows(self),
                    _ => LengthBinding::Column,
                };
            }
            Self::Picked(p)
                if matches!(
                    &p.source,
                    Self::Input(_) | Self::Typed(_) | Self::Joined(_) | Self::Any(_)
                ) && (p.dense.get().is_some() || p.projected().is_some()) =>
            {
                // The selected native descriptor reuses these keys and
                // validity. An unrepresentable key needs the row view.
                return LengthBinding::Column;
            }
            _ => {}
        }
        if !matches!(self.physical_base(), Some(Self::Dated(_))) {
            if let Some(parents) = ListParents::bind(self) {
                return LengthBinding::Offsets(parents);
            }
        }
        LengthBinding::Rows(self)
    }

    /// Inspect a native buffer without gathering or resolving foreign data.
    pub(crate) fn native_storage(&self) -> Option<Column<'_>> {
        match self {
            Self::Input(input) => match input.column.values {
                Values::Decimal128(_) | Values::Temporal(_) | Values::Float64(_) => None,
                _ => Some(input.column),
            },
            Self::Any(values) => Some(Column::new(Values::Any(values))),
            Self::Typed(array) => Some(array.column()),
            Self::Joined(join) => Some(join.ready()?.column()),
            Self::Masked(mask) => {
                let source = mask.inner.native_storage()?;
                Some(Column::with_validity(source.values, mask.bits(), 0))
            }
            Self::Picked(picked) => picked.dense.get()?.native_storage(),
            Self::Scattered(part) => part.dense.get()?.native_storage(),
            Self::Stitched(parts) => parts.dense.get()?.native_storage(),
            _ => None,
        }
    }

    pub(crate) fn materialize_lane_column(&self) -> Column<'_> {
        match self {
            Self::Picked(picked) if picked.dense.get().is_none() => {
                if let Some(column) = picked.projected() {
                    Census::movement("indexed input", picked.positions.len(), 0);
                    return column;
                }
            }
            Self::Masked(mask) if matches!(mask.inner, Leaf::Picked(_)) => {
                return Column::with_validity(
                    mask.inner.materialize_lane_column().values,
                    mask.bits(),
                    0,
                );
            }
            _ => {}
        }
        // Masking or spreading a direct array borrows the same dense
        // cells. Gather and weave paths lend through their own directories.
        let mut source = self;
        loop {
            match source {
                Self::Masked(mask) => source = &mask.inner,
                Self::Scattered(view) => source = &view.inner,
                Self::Dated(date) => source = date.dense(),
                Self::List(list) => {
                    list.lend_dense();
                    break;
                }
                _ => break,
            }
        }
        self.materialize_column()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zen_expression::Variable;

    #[test]
    fn selection_respects_masks_across_scattered_words() {
        let leaf = Leaf::Any(vec![Variable::Bool(true); 4].into());
        let rows: Rc<[usize]> = Rc::from([1, 3, 5, 70]);
        let scatter = Leaf::scattered(leaf, rows.clone(), 80);
        let mask: Rc<[u64]> = Rc::from([0b10_0010, 1 << 6]);
        let masked = Leaf::masked(scatter.clone(), &mask);
        assert_eq!(masked.pick(&rows).presence(4), Some(vec![0b1101]));
        assert_eq!(masked.pick(&Rc::from([5, 70])).presence(2), Some(vec![3]));
        assert_eq!(scatter.pick(&Rc::from([1, 4])).presence(2), Some(vec![1]));
        assert!(scatter.native_storage().is_none());
    }

    #[test]
    fn selected_inputs_share_buffers_and_keep_repeated_indices() {
        let mant = [55i64, 17, 0, 48];
        let scale = [0u8; 4];
        let source = Leaf::input(
            Column::with_validity(
                Values::Scaled {
                    mant: &mant,
                    scale: &scale,
                },
                &[0b1011],
                0,
            ),
            4,
        );
        let first = source.pick(&Rc::from([3, 2, 0]));
        let second = first.pick(&Rc::from([1, 0, 0, 2]));
        let column = second.materialize_lane_column();
        let Values::Dict {
            keys,
            values: Dictionary::Scaled { mant: shared, .. },
        } = column.values
        else {
            panic!("expected borrowed numeric storage")
        };
        assert!(std::ptr::eq(shared, mant.as_slice()));
        assert_eq!(keys, &[2, 3, 3, 0]);
        assert!(!column.valid(0));
        assert_eq!(second.valued(4), vec![0b1110]);
        assert_eq!(column.variable(1), Variable::from(serde_json::json!(48)));
        let Leaf::Picked(picked) = &second else {
            unreachable!()
        };
        assert!(picked.dense.get().is_none());
    }

    #[test]
    fn selected_dynamic_cells_keep_present_null_separate_from_value() {
        let cells = [
            Variable::Null,
            Variable::from(serde_json::json!(4)),
            Variable::from(serde_json::json!(8)),
        ];
        let source = Leaf::input(Column::with_validity(Values::Any(&cells), &[0b0110], 1), 3);
        let selected = source.pick(&Rc::from([2, 0, 1, 1]));
        assert_eq!(selected.validity(4), vec![0b1110]);
        assert_eq!(selected.valued(4), vec![0b1100]);
        assert_eq!(source.pick(&Rc::from([])).valued(0), Vec::<u64>::new());
    }
}
