//! An issue may reuse a result only when every external operand has an
//! exact, cheaply comparable representation. Keys never cross executions.
use super::{lookup::CollectCodes, Census};
use smallvec::SmallVec;
use std::rc::Rc;
use zen_expression::lane::{Column, Values};

pub(super) struct Distinct {
    // Physical input positions, in order of first occurrence.
    pub first: Rc<[usize]>,
    // One result index for every logical position, including repeated picks.
    pub groups: Rc<[usize]>,
}

enum Part<'a> {
    Scalar(Column<'a>),
    Records(&'a [u16]),
}

impl Distinct {
    pub const MIN_ROWS: usize = 64;

    pub fn bind<'a>(
        columns: impl Iterator<Item = Column<'a>>,
        rows: usize,
        selected: Option<&[usize]>,
    ) -> Option<Self> {
        Self::with_records(columns, rows, selected, &[])
    }

    pub fn with_records<'a>(
        columns: impl Iterator<Item = Column<'a>>,
        rows: usize,
        selected: Option<&[usize]>,
        records: &[(usize, &'a CollectCodes)],
    ) -> Option<Self> {
        if rows < Self::MIN_ROWS {
            return None;
        }
        // The largest possible product bounds the scratch table and the
        // work saved. Missing scalar values own a separate code.
        let limit = (rows / 4).min(4096);
        let mut space = 1usize;
        let mut parts = SmallVec::<[(Part<'a>, usize); 3]>::new();
        let mut packed = records.iter().peekable();
        for (slot, column) in columns.enumerate() {
            let (part, radix) =
                if let Some((_, proof)) = packed.next_if(|(index, _)| *index == slot) {
                    let (bits, radix) = proof.view();
                    (Part::Records(bits), radix)
                } else {
                    let radix = match column.values {
                        Values::Bool { .. } => 3,
                        Values::Dict { values, .. } => {
                            match values.column().values {
                                Values::Bool { .. }
                                | Values::Text { .. }
                                | Values::Strs(_)
                                | Values::Scaled { .. }
                                | Values::I64(_)
                                | Values::Dec(_) => {}
                                _ => return None,
                            }
                            values.len().checked_add(1)?
                        }
                        // A repeated parent label need not be dictionary encoded.
                        // Inspect only the selected strings when a literal record
                        // key already justifies grouping. Stop at the first change.
                        Values::Text { .. }
                        | Values::Strs(_)
                        | Values::Utf8 { .. }
                        | Values::LargeUtf8 { .. }
                        | Values::Any(_)
                            if !records.is_empty() =>
                        {
                            let first = column.text(selected.map_or(0, |at| at[0]))?;
                            for i in 0..rows {
                                let row = selected.map_or(i, |at| at[i]);
                                if !column.valid(row) || column.text(row)? != first {
                                    Census::domain("distinct varying label", i + 1, 0);
                                    return None;
                                }
                            }
                            continue;
                        }
                        _ => return None,
                    };
                    (Part::Scalar(column), radix)
                };
            space = space.checked_mul(radix)?;
            if space > limit || radix < 2 {
                return None;
            }
            parts.push((part, radix));
        }
        if parts.is_empty() || packed.next().is_some() {
            return None;
        }

        let mut slots = vec![usize::MAX; space];
        let mut first = Vec::with_capacity(space);
        let mut groups = Vec::with_capacity(rows);
        for position in 0..rows {
            let row = selected.map_or(position, |at| at[position]);
            let mut key = 0;
            for (part, radix) in &parts {
                let code = match part {
                    Part::Records(bits) => usize::from(*bits.get(row)?),
                    Part::Scalar(column) if !column.valid(row) => 0,
                    Part::Scalar(column) if matches!(column.values, Values::Bool { .. }) => {
                        1 + usize::from(column.boolean(row)?)
                    }
                    Part::Scalar(column) => {
                        // Invalid codes must reach the ordinary Lane guards.
                        let index = column.code(row)?;
                        if index >= radix - 1 {
                            return None;
                        }
                        index + 1
                    }
                };
                key = key * radix + code;
            }
            if slots[key] == usize::MAX {
                slots[key] = first.len();
                first.push(row);
            }
            groups.push(slots[key]);
        }
        Census::domain("distinct input groups", first.len(), 0);
        Census::domain(
            "distinct result positions",
            groups.len(),
            size_of::<usize>(),
        );
        Some(Self {
            first: first.into(),
            groups: groups.into(),
        })
    }

    pub fn expand<T: Clone>(&self, values: Vec<T>) -> Vec<T> {
        if values.is_empty() {
            return values;
        }
        self.groups.iter().map(|&i| values[i].clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zen_expression::lane::Dictionary;

    #[test]
    fn groups_follow_the_selection_masks_and_dictionary_codes() {
        let codes: Vec<_> = (0..128).map(|i| (i / 2) % 2).collect();
        let valid = [u64::MAX & !(1 << 3), u64::MAX];
        let coded = Column::with_validity(
            Values::Dict {
                keys: &codes,
                values: Dictionary::Text {
                    offsets: &[0, 1, 2],
                    data: "ab",
                    valid: None,
                },
            },
            &valid,
            0,
        );
        let flags = Column::new(Values::Bool {
            bits: &[0x5555555555555555; 3],
            offset: 1,
        });
        let rows: Vec<_> = (0..128).rev().chain([3, 0, 3]).collect();
        let distinct = Distinct::bind([coded, flags].into_iter(), rows.len(), Some(&rows)).unwrap();
        assert_eq!(&*distinct.first, &[127, 126, 125, 124, 3]);
        let expanded = distinct.expand(distinct.first.to_vec());
        for (original, picked) in rows.iter().copied().zip(expanded) {
            assert_eq!(coded.valid(original), coded.valid(picked));
            assert_eq!(coded.code(original), coded.code(picked));
            assert_eq!(flags.boolean(original), flags.boolean(picked));
        }
    }

    #[test]
    fn wide_and_invalid_dictionaries_stay_on_the_original_path() {
        let keys = [1; 128];
        let mant = [1; 128];
        let scale = [0; 128];
        let dictionary = |len| {
            Column::new(Values::Dict {
                keys: &keys,
                values: Dictionary::Scaled {
                    mant: &mant[..len],
                    scale: &scale[..len],
                    valid: None,
                },
            })
        };
        assert!(Distinct::bind([dictionary(128)].into_iter(), 128, None).is_none());
        assert!(Distinct::bind([dictionary(1)].into_iter(), 128, None).is_none());
        assert!(Distinct::bind([dictionary(2)].into_iter(), 128, None).is_some());
    }
}
