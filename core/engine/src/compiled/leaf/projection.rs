//! Adapters own the source. A selection kernel gets a one-pass view
//! without row construction, a raw column accessor or a dense conversion.
use super::{Bits, Leaf, Picked};
use crate::compiled::census::Census;
use std::rc::Rc;
use zen_expression::lane::{Column, Dictionary, Values};

mod selection;
use selection::Selection;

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
    pub(super) fn selected_validity(&self) -> Option<&Rc<[u64]>> {
        let source = self.source.borrowed()?;
        Some(
            self.validity
                .get_or_init(|| project(Selection::new(source, &self.positions).valid()).into()),
        )
    }

    pub(super) fn selected_values(&self) -> Option<Vec<u64>> {
        let source = self.source.borrowed()?;
        let selection = Selection::new(source, &self.positions);
        if let Values::Any(_) = source.values {
            return Some(project(selection.valued()));
        }
        None
    }

    // Keys and validity describe the compact batch. The payload stays in
    // its original allocation. Unsupported encodings use the dense adapter.
    fn projected(&self) -> Option<Column<'_>> {
        let source = self.source.borrowed()?;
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
            Values::I64(_)
            | Values::F64(_)
            | Values::Strs(_)
            | Values::Utf8 { .. }
            | Values::LargeUtf8 { .. } => {
                let Leaf::Input(input) = &self.source else {
                    return None;
                };
                Dictionary::Column(&input.column)
            }
            _ => return None,
        };
        let keys = self
            .codes
            .get_or_init(|| {
                self.positions
                    .iter()
                    .map(|&row| i32::try_from(row).ok())
                    .collect()
            })
            .as_deref()?;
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
    // Active rows are sorted in the parent coordinate system. Keep a
    // preceding branch's payload compact and translate only the selection.
    pub(crate) fn branch(&self, active: &Rc<[usize]>) -> Option<(&Leaf<'a>, Option<Vec<usize>>)> {
        let mut source = self;
        while let Leaf::Masked(mask) = source {
            if !active.iter().all(|&row| Bits::get(&mask.mask, row)) {
                return None;
            }
            source = &mask.inner;
        }
        let (inner, rows) = source.scatter_parts()?;
        if Rc::ptr_eq(active, rows) || active == rows {
            return Some((inner, None));
        }
        let mut from = 0;
        let mut selected = Vec::with_capacity(active.len());
        for row in active.iter() {
            let offset = rows[from..].binary_search(row).ok()?;
            selected.push(from + offset);
            from += offset + 1;
        }
        Some((inner, Some(selected)))
    }

    /// Inspect a native buffer without gathering or resolving foreign data.
    pub(crate) fn borrowed(&self) -> Option<Column<'_>> {
        match self {
            Self::Input(input) => match input.column.values {
                Values::Decimal128(_) | Values::Temporal(_) | Values::Float64(_) => None,
                _ => Some(input.column),
            },
            Self::Any(values) => Some(Column::new(Values::Any(values))),
            Self::Typed(array) => Some(array.column()),
            Self::Masked(mask) => {
                let source = mask.inner.borrowed()?;
                Some(Column::with_validity(source.values, mask.bits(), 0))
            }
            Self::Picked(picked) => picked.dense.get()?.borrowed(),
            Self::Scattered(part) => part.dense.get()?.borrowed(),
            Self::Stitched(parts) => parts.dense.get()?.borrowed(),
            _ => None,
        }
    }

    pub(crate) fn lane_column(&self) -> Column<'_> {
        match self {
            Self::Picked(picked) if picked.dense.get().is_none() => {
                if let Some(column) = picked.projected() {
                    Census::movement("indexed input", picked.positions.len(), 0);
                    return column;
                }
            }
            Self::Masked(mask) if matches!(mask.inner, Leaf::Picked(_)) => {
                return Column::with_validity(mask.inner.lane_column().values, mask.bits(), 0);
            }
            _ => {}
        }
        self.column()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zen_expression::Variable;

    #[test]
    fn branch_reads_remap_subsets_without_expanding_or_ignoring_masks() {
        let leaf = Leaf::Any(vec![Variable::Null; 4].into());
        let rows: Rc<[usize]> = Rc::from([1, 3, 5, 70]);
        let scatter = Leaf::scattered(leaf.clone(), rows.clone(), 80);
        let (source, all) = scatter.branch(&rows).unwrap();
        assert!(source.same(&leaf) && all.is_none());
        let mask: Rc<[u64]> = Rc::from([0b10_0010, 1 << 6]);
        let masked = Leaf::masked(scatter.clone(), &mask);
        assert_eq!(
            masked.branch(&Rc::from([5, 70])).unwrap().1,
            Some(vec![2, 3])
        );
        assert!(masked.branch(&rows).is_none());
        assert!(scatter.branch(&Rc::from([1, 4])).is_none());
        assert!(scatter.scatter_parts().is_some());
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
        let column = second.lane_column();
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
