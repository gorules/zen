//! Choices and control-flow joins supply disjoint row sets. A scalar
//! result can own those sets until its first value consumer. A choice
//! fills holes with null. A sparse field keeps its presence mask outside
//! the joined values so a selected null remains a member.
use super::{Array, Bits, Dict, Leaf, Store};
use crate::compiled::census::Census;
use rust_decimal::Decimal;
use smallvec::SmallVec;
use std::cell::{OnceCell, RefCell};
use std::rc::Rc;
use zen_expression::lane::{Column, Dictionary, Scaled, Values};
use zen_expression::Variable;

pub(crate) type ArmRows = SmallVec<[usize; 2]>;
pub(crate) type Arms<'a> = SmallVec<[(Destinations, Leaf<'a>); 2]>;

type Presence = OnceCell<Option<Rc<[u64]>>>;

#[derive(Debug)]
pub(crate) enum Destinations {
    Selected(ArmRows),
    Shared(Rc<[usize]>),
}

impl From<ArmRows> for Destinations {
    fn from(at: ArmRows) -> Self {
        Self::Selected(at)
    }
}

impl std::ops::Deref for Destinations {
    type Target = [usize];

    fn deref(&self) -> &[usize] {
        match self {
            Self::Selected(at) => at,
            Self::Shared(at) => at,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Null,
    Scaled,
    Decimal,
    Boolean,
    Text,
    Date,
}

#[derive(Debug)]
struct Layout {
    kind: Kind,
    dense: bool,
    text_bytes: usize,
    entries: usize,
}

impl Layout {
    fn include(&mut self, next: Kind) -> Option<()> {
        self.kind = match (self.kind, next) {
            (Kind::Null, k) | (k, Kind::Null) => k,
            (Kind::Scaled, Kind::Decimal) | (Kind::Decimal, Kind::Scaled) => Kind::Decimal,
            (a, b) if a == b => a,
            _ => return None,
        };
        Some(())
    }

    fn text(&mut self, bytes: usize, entries: usize) -> Option<()> {
        self.text_bytes = self.text_bytes.checked_add(bytes)?;
        self.entries = self.entries.checked_add(entries)?;
        i32::try_from(self.text_bytes).ok()?;
        i32::try_from(self.entries).ok()?;
        self.include(Kind::Text)
    }

    fn strings(&mut self, offsets: &[i32], data: &str) -> Option<()> {
        // Gathered dictionaries may have offsets into an interior
        // window. Reject malformed windows before retaining the arms.
        let mut at = usize::try_from(*offsets.first()?).ok()?;
        let start = at;
        if !data.is_char_boundary(start) {
            return None;
        }
        for &next in &offsets[1..] {
            let end = usize::try_from(next).ok()?;
            if end < at || !data.is_char_boundary(end) {
                return None;
            }
            at = end;
        }
        self.text(at - start, offsets.len() - 1)
    }

    // Singleton Lane results and dynamic expressions can still supply
    // one primitive kind. Stop at the first incompatible cell, without
    // opening a container or reinterpreting a dynamic date handle.
    fn dynamic(&mut self, column: Column<'_>, values: &[Variable]) -> Option<()> {
        let mut cells = values.iter().enumerate();
        let result = cells.by_ref().try_for_each(|(i, value)| {
            if !column.valid(i) {
                return Some(());
            }
            match value {
                Variable::Null => self.dense = false,
                Variable::Bool(_) => self.include(Kind::Boolean)?,
                Variable::Number(value) if Scaled::parts(value).is_some() => {
                    self.include(Kind::Scaled)?
                }
                Variable::Number(_) => self.include(Kind::Decimal)?,
                Variable::String(value) => self.text(value.len(), 1)?,
                _ => return None,
            }
            Some(())
        });
        Census::domain(
            "choice dynamic cells inspected",
            values.len() - cells.len(),
            0,
        );
        result
    }

    fn bind(arms: &Arms<'_>, rows: usize, masked: bool) -> Option<Self> {
        let mut layout = Self {
            kind: Kind::Null,
            dense: true,
            text_bytes: 0,
            entries: 0,
        };
        let mut selected = 0;
        for (positions, result) in arms {
            // Only Lane's owned buffers qualify. A mask or a projected
            // return can own occurrences, absence or pending conversions.
            let n = positions.len();
            if result.len() != n {
                return None;
            }
            selected += n;
            let column = match result {
                Leaf::Joined(join) => {
                    let child = &join.layout;
                    layout.dense &= child.dense;
                    if child.kind == Kind::Text {
                        layout.text(child.text_bytes, child.entries)?;
                    } else {
                        layout.include(child.kind)?;
                    }
                    continue;
                }
                Leaf::Typed(array) => array.column(),
                Leaf::Any(values) => Column::new(Values::Any(values)),
                _ => return None,
            };
            if column.len() < n {
                return None;
            }
            if let Some((bits, _)) = column.validity {
                layout.dense = false;
                if masked && bits.len() < n.div_ceil(64) {
                    return None;
                }
                if !masked && Bits::none(bits) {
                    continue;
                }
            }
            match column.values {
                Values::Scaled { scale, .. } if scale.len() >= n => layout.include(Kind::Scaled)?,
                Values::Dec(_) => layout.include(Kind::Decimal)?,
                Values::Bool { .. } => layout.include(Kind::Boolean)?,
                Values::Date(_) => layout.include(Kind::Date)?,
                Values::Text { offsets, data } => layout.strings(offsets, data)?,
                Values::Dict { values, .. } => {
                    layout.dense = false;
                    if masked {
                        // The sparse route must leave malformed payloads on
                        // the original weave. Inspect only compact arm rows.
                        let len = values.len();
                        if matches!(values, Dictionary::Scaled { scale, .. } if scale.len() < len)
                            || (0..n).any(|i| {
                                column.valid(i) && column.code(i).is_none_or(|code| code >= len)
                            })
                        {
                            return None;
                        }
                    }
                    match values {
                        Dictionary::Text { offsets, data, .. } => layout.strings(offsets, data)?,
                        Dictionary::Scaled { .. } => layout.include(Kind::Scaled)?,
                        Dictionary::Bool { .. } => layout.include(Kind::Boolean)?,
                        _ => return None,
                    }
                }
                Values::Any(values) => layout.dynamic(column, &values[..n])?,
                _ => return None,
            }
        }
        // Sparse fields always have an outer mask. If all selected values
        // are valid that shared mask also serves as their Lane validity.
        layout.dense &= (masked || selected == rows) && layout.kind != Kind::Null;
        Some(layout)
    }
}

// All clones (including trace results and later selected operands) share
// the same destination. Release the compact arms and row sets on first
// use. Dropping an unread register never copies its payload.
#[derive(Debug)]
pub(crate) struct Joined<'a> {
    pub(super) rows: usize,
    layout: Layout,
    pending: RefCell<Arms<'a>>,
    ready: OnceCell<Array>,
}

impl<'a> Leaf<'a> {
    // Register merges require a complete partition. Incomplete coverage
    // can indicate a missing source or rank and must stay on the merge path.
    pub(crate) fn partition(
        rows: usize,
        groups: impl IntoIterator<Item = (Rc<[usize]>, Self)>,
    ) -> Option<Self> {
        Self::partition_fields(rows, groups, None)
    }

    // The caller lends one cell per weave, only to fields contributing
    // every group in that weave. The mask retains no arms or inverse map.
    pub(crate) fn partition_fields(
        rows: usize,
        groups: impl IntoIterator<Item = (Rc<[usize]>, Self)>,
        presence: Option<&Presence>,
    ) -> Option<Self> {
        let arms: Arms<'a> = groups
            .into_iter()
            .map(|(at, value)| (Destinations::Shared(at), value))
            .collect();
        let selected = arms.iter().map(|(at, _)| at.len()).sum::<usize>();
        if arms.len() < 2 || selected > rows || (selected != rows && presence.is_none()) {
            return None;
        }
        let layout = Layout::bind(&arms, rows, selected < rows)?;
        if selected == rows {
            Census::domain("partition typed rows", rows, 0);
            return Some(Self::joined(rows, arms, layout));
        }
        if layout.kind == Kind::Date {
            return None;
        }
        let presence = presence?;
        let reused = presence.get().is_some();
        let mask = presence
            .get_or_init(|| {
                let mut mask: Rc<[u64]> = std::iter::repeat_n(0, rows.div_ceil(64)).collect();
                let bits = Rc::get_mut(&mut mask).expect("fresh partition mask");
                for (positions, _) in &arms {
                    for &row in positions.iter() {
                        if row >= rows || Bits::get(bits, row) {
                            return None;
                        }
                        Bits::on(bits, row);
                    }
                }
                Census::domain("partition presence words", bits.len(), size_of::<u64>());
                Some(mask)
            })
            .as_ref()?;
        if reused {
            Census::domain("partition presence reused", 1, 0);
        }
        Census::domain("sparse partition rows", selected, 0);
        Some(Self::masked(Self::joined(rows, arms, layout), mask))
    }

    fn joined(rows: usize, arms: Arms<'a>, layout: Layout) -> Self {
        Self::Joined(Rc::new(Joined {
            rows,
            layout,
            pending: RefCell::new(arms),
            ready: OnceCell::new(),
        }))
    }

    pub(crate) fn outcomes(rows: usize, arms: Arms<'a>) -> Self {
        if arms.is_empty() {
            return Self::nulls(rows);
        }
        if let Some(layout) = Layout::bind(&arms, rows, false) {
            let strategy = match layout.kind {
                Kind::Null => "choice null rows",
                _ => "choice typed rows",
            };
            Census::domain(strategy, rows, 0);
            return Self::joined(rows, arms, layout);
        }
        // Retain the original sources, ownership and occurrence paths
        // for containers, projected returns and heterogeneous results.
        let mut parts = Vec::with_capacity(arms.len() + 1);
        parts.push(Self::nulls(1));
        let mut locations = vec![(0, 0); rows];
        for (positions, result) in arms {
            for (at, &row) in positions.iter().enumerate() {
                locations[row] = (parts.len(), at);
            }
            parts.push(result);
        }
        Census::domain("choice output mapping", rows, size_of::<(usize, usize)>());
        Self::stitched(parts, locations.into())
    }
}

impl Joined<'_> {
    pub(super) fn scalar(&self) -> bool {
        self.layout.kind != Kind::Date
    }

    pub(super) fn dense(&self) -> bool {
        self.layout.dense
    }

    pub(super) fn ready(&self) -> Option<&Array> {
        self.ready.get()
    }

    pub(crate) fn array(&self) -> &Array {
        self.ready.get_or_init(|| {
            let arms = self.pending.take();
            let rows = self.rows;
            let mut valid = (!self.layout.dense).then(|| vec![0; rows.div_ceil(64)]);
            let values = match self.layout.kind {
                Kind::Scaled => {
                    let (mut mant, mut scale) = (vec![0; rows], vec![0; rows]);
                    for (positions, arm) in &arms {
                        let source = arm.materialize_column();
                        if let (Values::Scaled { mant: m, scale: s }, None) =
                            (source.values, &valid)
                        {
                            for (i, &row) in positions.iter().enumerate() {
                                (mant[row], scale[row]) = Scaled::normalize(m[i], s[i]);
                            }
                            continue;
                        }
                        for (i, &row) in positions.iter().enumerate() {
                            if !source.valid(i) {
                                continue;
                            }
                            let parts = match source.values {
                                Values::Any(_) => source.number(i).as_ref().and_then(Scaled::parts),
                                _ => source.parts(i),
                            };
                            if let Some((m, s)) = parts {
                                mant[row] = m;
                                scale[row] = s;
                                if let Some(mask) = &mut valid {
                                    Bits::on(mask, row);
                                }
                            }
                        }
                    }
                    Census::domain("choice scaled destination", rows, size_of::<i64>() + 1);
                    Store::Scaled { mant, scale }
                }
                Kind::Decimal => {
                    let mut numbers = vec![Decimal::ZERO; rows];
                    scatter(&arms, &mut valid, |source, i, row| {
                        numbers[row] = source.number(i)?;
                        Some(())
                    });
                    Census::domain("choice decimal destination", rows, size_of::<Decimal>());
                    Store::Dec(numbers)
                }
                Kind::Boolean => {
                    let mut bits = vec![0; rows.div_ceil(64)];
                    scatter(&arms, &mut valid, |source, i, row| {
                        Bits::set(&mut bits, row, source.boolean(i)?);
                        Some(())
                    });
                    Census::domain("choice boolean words", bits.len(), size_of::<u64>());
                    Store::Bool(bits)
                }
                Kind::Date => {
                    let mut dates = vec![None; rows];
                    scatter(&arms, &mut valid, |source, i, row| {
                        let Values::Date(values) = source.values else {
                            return None;
                        };
                        // None is an invalid date, distinct from a null
                        // cell whose validity bit is clear.
                        dates[row] = values[i];
                        Some(())
                    });
                    Census::domain(
                        "choice date destination",
                        rows,
                        size_of::<Option<chrono::DateTime<chrono_tz::Tz>>>(),
                    );
                    Store::Date(dates)
                }
                Kind::Text => self.text(&arms, &mut valid),
                Kind::Null => {
                    Census::domain("choice null destination", rows, size_of::<Variable>());
                    Store::Any(vec![Variable::Null; rows])
                }
            };
            if let Some(mask) = &valid {
                Census::domain("choice validity words", mask.len(), size_of::<u64>());
            }
            Array::parts(
                values,
                valid.filter(|mask| !Bits::full(mask, 0, rows)),
                rows,
            )
        })
    }

    // String bytes stay in arm order. Scatter only keys. Each arm has
    // its own code space, so append each dictionary once and rebase its
    // keys. No repeated expansion of a frequently selected string.
    fn text(&self, arms: &Arms<'_>, valid: &mut Option<Vec<u64>>) -> Store {
        let mut offsets = Vec::with_capacity(self.layout.entries + 1);
        let mut data = String::with_capacity(self.layout.text_bytes);
        let mut codes: Rc<[i32]> = std::iter::repeat_n(-1, self.rows).collect();
        let keys = Rc::get_mut(&mut codes).expect("fresh keys");
        offsets.push(0);
        for (positions, arm) in arms {
            let source = arm.materialize_column();
            if source.validity.is_some_and(|(mask, _)| Bits::none(mask)) {
                continue;
            }
            let base = offsets.len() - 1;
            if let Values::Dict { values, .. } = source.values {
                let Dictionary::Text {
                    offsets: ends,
                    data: text,
                    ..
                } = values
                else {
                    unreachable!("bound text dictionary")
                };
                let start = data.len() as i32;
                let first = ends[0];
                let last = ends[ends.len() - 1];
                data.push_str(&text[first as usize..last as usize]);
                offsets.extend(ends[1..].iter().map(|end| start + (*end - first)));
            }
            for (i, &row) in positions.iter().enumerate() {
                if !source.valid(i) {
                    continue;
                }
                let Some(text) = source.text(i) else { continue };
                let code = if let Some(key) = source.code(i) {
                    base + key
                } else {
                    let code = offsets.len() - 1;
                    data.push_str(text);
                    offsets.push(data.len() as i32);
                    code
                };
                keys[row] = code as i32;
                if let Some(mask) = valid.as_mut() {
                    Bits::on(mask, row);
                }
            }
        }
        Census::domain("choice text keys", self.rows, size_of::<i32>());
        Census::domain("choice text offsets", offsets.len(), size_of::<i32>());
        Census::domain("choice text bytes", data.len(), 1);
        Store::Coded {
            codes,
            dict: Rc::new(Dict::Text { offsets, data }),
        }
    }
}

fn scatter(
    arms: &Arms<'_>,
    valid: &mut Option<Vec<u64>>,
    mut write: impl FnMut(Column<'_>, usize, usize) -> Option<()>,
) {
    for (positions, arm) in arms {
        let source = arm.materialize_column();
        for (i, &row) in positions.iter().enumerate() {
            if source.valid(i) && write(source, i, row).is_some() {
                if let Some(mask) = valid.as_mut() {
                    Bits::on(mask, row);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    use serde_json::json;

    fn join(rows: usize, arms: Vec<(&[usize], Leaf<'static>)>) -> Leaf<'static> {
        Leaf::outcomes(
            rows,
            arms.into_iter()
                .map(|(at, source)| (ArmRows::from_slice(at).into(), source))
                .collect(),
        )
    }

    fn scaled(mant: Vec<i64>, scale: Vec<u8>, valid: Option<Vec<u64>>) -> Leaf<'static> {
        let n = mant.len();
        Leaf::typed(Array::parts(Store::Scaled { mant, scale }, valid, n))
    }

    #[test]
    fn selected_and_full_readers_share_one_destination_without_inverse_locations() {
        let even: Vec<usize> = (0..131).step_by(2).collect();
        let odd: Vec<usize> = (1..131).step_by(2).collect();
        let make = || {
            join(
                131,
                vec![
                    (&even, scaled(vec![125; 66], vec![2; 66], Some(vec![1, 2]))),
                    (&odd, scaled(vec![1250; 65], vec![3; 65], None)),
                ],
            )
        };
        inspect::record_columns();
        let unused = make();
        assert!(unused.presence(131).is_none());
        assert!(unused.native_storage().is_none());
        assert!(unused.scalar() && !unused.dynamic_storage() && !unused.can_lend());
        drop(unused);
        assert_eq!(inspect::columns(), [Domain("choice typed rows", 131)]);

        inspect::record_columns();
        let leaf = make();
        let at: Rc<[usize]> = Rc::from([130, 129, 128, 0, 1, 130]);
        let pick = leaf.pick(&at);
        let selected = pick.materialize_lane_column();
        let full = leaf.materialize_lane_column();
        let Values::Scaled { mant, scale } = full.values else {
            panic!()
        };
        let Values::Dict {
            values: Dictionary::Scaled {
                mant: m, scale: s, ..
            },
            ..
        } = selected.values
        else {
            panic!()
        };
        assert!(std::ptr::eq(mant, m) && std::ptr::eq(scale, s));
        for (i, &row) in at.iter().enumerate() {
            assert_eq!(selected.variable(i), full.variable(row));
            assert!(leaf.present_at(row));
            assert_eq!(full.null(row), row == 128);
            if !full.null(row) {
                assert_eq!(full.number(row).unwrap().scale(), 2 + (row % 2) as u32);
            }
        }
        let log = inspect::columns();
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("choice scaled destination", 131))
                .count(),
            1
        );
        assert!(
            !log.iter().any(|e| matches!(
                e,
                Domain("choice output mapping" | "woven cells" | "full scatter", _)
            )),
            "{log:?}"
        );
    }

    #[test]
    fn sparse_partitions_require_disjoint_positions_and_complete_scalar_payloads() {
        let arms = |row, value| -> Vec<(Rc<[usize]>, Leaf<'static>)> {
            vec![
                (Rc::from([1]), scaled(vec![4], vec![0], None)),
                (Rc::from([row]), value),
            ]
        };
        let scalar = || scaled(vec![8], vec![0], None);
        // Register merges must continue to reject incomplete coverage.
        assert!(Leaf::partition(4, arms(3, scalar())).is_none());
        for row in [1, 4] {
            let mask = OnceCell::new();
            assert!(Leaf::partition_fields(4, arms(row, scalar()), Some(&mask)).is_none());
            assert!(matches!(mask.get(), Some(None)));
        }
        let mask = OnceCell::new();
        for rejected in [
            scaled(vec![8], vec![], None),
            Leaf::typed(Array::parts(
                Store::Coded {
                    codes: Rc::from([1]),
                    dict: Rc::new(Dict::Scaled {
                        mant: vec![2],
                        scale: vec![0],
                    }),
                },
                None,
                1,
            )),
            Leaf::masked(scalar(), &Rc::from([0])),
            Leaf::Any(Rc::from([Variable::Bool(true)])),
            Leaf::Any(Rc::from([Variable::from(json!([1]))])),
        ] {
            assert!(Leaf::partition_fields(4, arms(3, rejected), Some(&mask)).is_none());
        }
        assert!(mask.get().is_none());
    }

    #[test]
    fn gaps_null_cells_and_inactive_short_buffers_are_all_present_nulls() {
        let leaf = join(
            7,
            vec![
                (&[0, 4], scaled(vec![3, 5], vec![0, 0], Some(vec![1]))),
                (&[1, 2], scaled(vec![9, 11], vec![], Some(vec![0]))),
                (&[6], Leaf::nulls(1)),
            ],
        );
        let column = leaf.materialize_lane_column();
        assert!(matches!(column.values, Values::Scaled { .. }));
        assert!(leaf.presence(7).is_none());
        assert_eq!(leaf.validity(7), [1]);
        for row in 0..7 {
            assert!(leaf.present_at(row));
            assert_eq!(column.null(row), row != 0);
        }
        let masked = Leaf::masked(leaf, &Rc::from([0b101]));
        assert!(!masked.present_at(1));
        assert!(masked.present_at(2) && masked.null(2));
        let nulls = join(4, vec![(&[1, 3], Leaf::nulls(2))]);
        assert!(nulls.presence(4).is_none());
        assert_eq!(nulls.validity(4), [0]);
    }

    #[test]
    fn scaled_singletons_and_wide_decimals_retain_their_exact_forms() {
        let narrow = Decimal::new(12300, 4);
        let wide = Decimal::try_from_i128_with_scale(i128::from(i64::MAX) + 1, 5).unwrap();
        let leaf = join(
            4,
            vec![
                (&[1, 2], scaled(vec![123, 1230], vec![2, 3], None)),
                (&[0], Leaf::Any(Rc::from([Variable::Number(narrow)]))),
                (
                    &[3],
                    Leaf::typed(Array::parts(Store::Dec(vec![wide]), None, 1)),
                ),
            ],
        );
        let column = leaf.materialize_lane_column();
        let Values::Dec(values) = column.values else {
            panic!()
        };
        for (i, expected) in [narrow, Decimal::new(123, 2), Decimal::new(1230, 3), wide]
            .into_iter()
            .enumerate()
        {
            assert_eq!(values[i].serialize(), expected.serialize());
        }
        assert!(column.validity.is_none());
    }

    #[test]
    fn reading_a_wide_winner_handles_excess_scales_in_other_arms() {
        let wide = Decimal::try_from_i128_with_scale(i128::from(i64::MAX) + 1, 5).unwrap();
        let mant = vec![10, 1, -19, i64::MAX];
        let scale = vec![29, 0, 29, 255];
        let direct = scaled(mant.clone(), scale.clone(), None);
        let coded = Leaf::typed(Array::coded(
            Rc::from([0, 1, 2, 3, -1]),
            Rc::new(Dict::Scaled { mant, scale }),
        ));
        for arm in [direct, coded] {
            // The direct arm leaves a gap. The dictionary supplies a
            // null key. The wide row forces the decimal destination first.
            let at: Vec<_> = (1..=arm.len()).collect();
            let leaf = join(
                6,
                vec![
                    (
                        &[0],
                        Leaf::typed(Array::parts(Store::Dec(vec![wide]), None, 1)),
                    ),
                    (&at, arm.clone()),
                ],
            );
            assert_eq!(leaf.materialize(0), Variable::Number(wide));
            let column = leaf.materialize_lane_column();
            assert!(matches!(column.values, Values::Dec(_)));
            let expected = [
                wide,
                Decimal::new(1, 28),
                Decimal::ONE,
                Decimal::new(-1, 28),
                Decimal::new(0, 28),
            ];
            for (i, value) in expected.into_iter().enumerate() {
                assert_eq!(column.number(i).unwrap().serialize(), value.serialize());
            }
            assert!(leaf.present_at(5) && column.null(5));

            // The dense numeric join and its dictionary counterpart
            // should expose the same pairs to subsequent Lane operations.
            let leaf = join(
                arm.len() + 1,
                vec![(&[0], scaled(vec![42], vec![1], None)), (&at, arm)],
            );
            let column = leaf.materialize_lane_column();
            let Values::Scaled { mant, scale } = column.values else {
                panic!()
            };
            assert_eq!(&mant[..5], &[42, 1, 1, -1, 0]);
            assert_eq!(&scale[..5], &[1, 28, 0, 28, 28]);
            if column.len() > 5 {
                assert!(column.null(5));
            }
        }
    }

    #[test]
    fn typed_dates_distinguish_invalid_dates_from_absent_payloads() {
        use chrono::TimeZone;
        let date = chrono_tz::UTC
            .with_ymd_and_hms(2024, 2, 29, 12, 34, 0)
            .unwrap();
        let dates = |valid| {
            Leaf::typed(Array::parts(
                Store::Date(vec![Some(date), None]),
                Some(vec![valid]),
                2,
            ))
        };
        let leaf = join(5, vec![(&[0, 3], dates(3)), (&[1, 2], dates(1))]);
        let column = leaf.materialize_lane_column();
        let Values::Date(values) = column.values else {
            panic!()
        };
        assert_eq!(values, &[Some(date), Some(date), None, None, None]);
        assert_eq!(leaf.validity(5), [0b01011]);
        assert!(column.null(2) && !column.null(3) && column.null(4));
        assert!(matches!(column.variable(3), Variable::Dynamic(_)));
    }

    #[test]
    fn dictionary_windows_rebase_keys_without_expanding_repeated_text() {
        let coded = |data: &str, ends: Vec<i32>, keys: &[i32], valid| {
            Leaf::typed(Array::coded_with(
                Rc::from(keys),
                Rc::new(Dict::Text {
                    offsets: ends,
                    data: data.into(),
                }),
                vec![valid],
            ))
        };
        let leaf = join(
            9,
            vec![
                (
                    &[1, 2, 4, 7],
                    coded("xéup!", vec![1, 3, 5], &[1, 0, 1, 0], 15),
                ),
                (
                    &[0, 3, 5, 6],
                    coded("fooab", vec![1, 3, 4], &[1, 0, -1, 0], 7),
                ),
                (&[8], Leaf::Any(Rc::from([json!("😀").into()]))),
            ],
        );
        let column = leaf.materialize_lane_column();
        let Values::Dict {
            values: Dictionary::Text { data, .. },
            ..
        } = column.values
        else {
            panic!()
        };
        assert_eq!(data, "éupooa😀");
        for (i, expected) in ["a", "up", "é", "oo", "up", "", "", "é", "😀"]
            .into_iter()
            .enumerate()
        {
            assert_eq!(column.null(i), matches!(i, 5 | 6));
            if !column.null(i) {
                assert_eq!(column.text(i), Some(expected));
            }
        }
        let malformed = join(
            2,
            vec![
                (&[1], coded("é", vec![1, 2], &[0], 1)),
                (&[0], Leaf::Any(Rc::from([json!("ok").into()]))),
            ],
        );
        assert!(matches!(&malformed, Leaf::Stitched(_)));
        assert!(malformed.materialize_lane_column().null(1));
    }

    #[test]
    fn repeated_parent_text_keys_create_independent_split_receivers() {
        use zen_expression::context::EvaluationContext;
        use zen_expression::lane::{Columns, LaneProgram, LaneRunner, Output};

        let parent = join(
            2,
            vec![
                (&[0], Leaf::Any(Rc::from([json!("a,b").into()]))),
                (&[1], Leaf::Any(Rc::from([json!("c,d").into()]))),
            ],
        );
        let selected = parent.pick(&Rc::from([0, 0, 1, 1]));
        let column = selected.materialize_lane_column();
        let Values::Dict { keys, values } = column.values else {
            panic!()
        };
        assert_eq!(keys, &[0, 0, 1, 1]);
        assert_eq!(values.len(), 2);
        let columns = Columns::new(4).column("s", column);
        let program = LaneProgram::standard("split(s, ',')")
            .unwrap()
            .specialize_columns(&columns)
            .unwrap();
        let mut output = Output::default();
        LaneRunner::new().evaluate_columns_into(
            &program,
            &EvaluationContext::default(),
            &columns,
            &mut output,
        );
        let result = Leaf::output(&mut output);
        let arrays: Vec<_> = (0..4)
            .map(|i| result.materialize(i).as_array().unwrap())
            .collect();
        assert!(!Rc::ptr_eq(&arrays[0], &arrays[1]));
        assert!(!Rc::ptr_eq(&arrays[2], &arrays[3]));
        arrays[0].borrow_mut().reverse();
        arrays[2].borrow_mut().clear();
        assert_eq!(result.materialize(0).to_value(), json!(["b", "a"]));
        assert_eq!(result.materialize(1).to_value(), json!(["a", "b"]));
        assert_eq!(result.materialize(2).to_value(), json!([]));
        assert_eq!(result.materialize(3).to_value(), json!(["c", "d"]));
    }

    #[test]
    fn boolean_and_numeric_codes_keep_validity_and_per_arm_dictionaries() {
        let coded = |codes: &[i32], dict| Leaf::typed(Array::coded(codes.into(), Rc::new(dict)));
        let leaf = join(
            5,
            vec![
                (&[0, 2], coded(&[1, 0], Dict::Bool(vec![2]))),
                (&[1, 3, 4], coded(&[1, 0, -1], Dict::Bool(vec![1]))),
            ],
        );
        let column = leaf.materialize_lane_column();
        assert!(matches!(column.values, Values::Bool { .. }));
        assert_eq!(column.variable(0), Variable::Bool(true));
        assert_eq!(column.variable(1), Variable::Bool(false));
        assert_eq!(column.variable(2), Variable::Bool(false));
        assert_eq!(column.variable(3), Variable::Bool(true));
        assert!(column.null(4));
        let leaf = join(
            3,
            vec![
                (
                    &[0, 2],
                    coded(
                        &[0, 1],
                        Dict::Scaled {
                            mant: vec![10],
                            scale: vec![1],
                        },
                    ),
                ),
                (&[1], scaled(vec![100], vec![2], None)),
            ],
        );
        let column = leaf.materialize_lane_column();
        assert_eq!(column.parts(0), Some((10, 1)));
        assert_eq!(column.parts(1), Some((100, 2)));
        assert!(column.null(2));
    }

    #[test]
    fn incompatible_scalars_and_live_receivers_keep_their_original_routes() {
        let object = Variable::from(json!({"v": 1}));
        let list = Variable::from_array(vec![object.clone()]);
        let leaf = join(
            4,
            vec![
                (&[0, 3], Leaf::Any(Rc::from([object.clone(), list.clone()]))),
                (&[1], scaled(vec![5], vec![0], None)),
            ],
        );
        assert!(matches!(&leaf, Leaf::Stitched(_)));
        assert!(Rc::ptr_eq(
            &leaf.materialize(0).as_object().unwrap(),
            &object.as_object().unwrap()
        ));
        assert!(Rc::ptr_eq(
            &leaf.materialize(3).as_array().unwrap(),
            &list.as_array().unwrap()
        ));
        assert!(leaf.null(2) && leaf.present_at(2));
        let mixed = join(
            2,
            vec![
                (&[0], scaled(vec![5], vec![0], None)),
                (&[1], Leaf::Any(Rc::from([Variable::Bool(false)]))),
            ],
        );
        assert!(matches!(&mixed, Leaf::Stitched(_)));
        assert_eq!(
            mixed.materialize_lane_column().variable(1),
            Variable::Bool(false)
        );
    }
}
