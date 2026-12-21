use super::{Bits, Dict};
use rust_decimal::Decimal;
use std::rc::Rc;
use zen_expression::lane::{Column, Dictionary, Kind, Output, Scaled, Shape, Values};
use zen_expression::Variable;

#[derive(Debug)]
pub(crate) enum Store {
    Scaled { mant: Vec<i64>, scale: Vec<u8> },
    Dec(Vec<Decimal>),
    Bool(Vec<u64>),
    Text { offsets: Vec<i32>, data: String },
    Coded { codes: Rc<[i32]>, dict: Rc<Dict> },
    Any(Vec<Variable>),
    Date(Vec<Option<chrono::DateTime<chrono_tz::Tz>>>),
    List { offsets: Vec<i32>, child: Rc<Array> },
}

impl Store {
    pub fn unpacked(values: &[Decimal]) -> Option<Store> {
        let mut mant = vec![0i64; values.len()];
        let mut scale = vec![0u8; values.len()];
        let mut bad = false;
        for ((value, m), s) in values.iter().zip(&mut mant).zip(&mut scale) {
            let parts = value.unpack();
            let wide = u64::from(parts.mid) << 32 | u64::from(parts.lo);
            let fits = match parts.negative {
                true => wide != 0 && wide <= 1u64 << 63,
                false => wide <= i64::MAX as u64,
            };
            bad |= parts.hi != 0 || !fits || parts.scale > u32::from(u8::MAX);
            *m = match parts.negative {
                true => (wide as i64).wrapping_neg(),
                false => wide as i64,
            };
            *s = parts.scale as u8;
        }
        (!bad).then_some(Store::Scaled { mant, scale })
    }

    pub fn numbers(mant: Vec<i64>, scale: Vec<u8>, wide: &[(u32, Decimal)]) -> Store {
        if wide.is_empty() {
            return Store::Scaled { mant, scale };
        }
        let mut values: Vec<Decimal> = mant
            .iter()
            .zip(&scale)
            .map(|(m, s)| Scaled::decimal(*m, *s))
            .collect();
        for (row, value) in wide {
            values[*row as usize] = *value;
        }
        Store::Dec(values)
    }
}

#[derive(Debug)]
pub(crate) struct Array {
    pub(super) values: Store,
    pub(super) valid: Option<Vec<u64>>,
    pub(super) rows: usize,
}

impl Array {
    fn any(out: &Output) -> Array {
        Array::from_values(
            (0..out.len())
                .map(|row| {
                    out.variable(row)
                        .and_then(Result::ok)
                        .unwrap_or(Variable::Null)
                })
                .collect(),
        )
    }

    fn extras(out: &Output) -> Option<(Option<Vec<u64>>, Vec<(u32, Decimal)>)> {
        let mut valid: Option<Vec<u64>> = None;
        let mut wide = Vec::new();
        for (row, value) in out.boxed_values() {
            match value {
                Variable::Null => Bits::set(
                    valid.get_or_insert_with(|| Bits::ones(out.len())),
                    *row as usize,
                    false,
                ),
                Variable::Number(n) if out.kind() == Kind::Num => wide.push((*row, *n)),
                _ => return None,
            }
        }
        Some((valid, wide))
    }

    fn list(out: &Output) -> Option<Store> {
        let Shape::List(child) = out.shape() else {
            return None;
        };
        let plain = matches!(child.shape(), Shape::Scalar)
            && child.failed().iter().all(|w| *w == 0)
            && child.codes().is_none()
            && out.offsets().len() == out.len() + 1;
        if !plain {
            return None;
        }
        let ends = |offsets: &[u32]| -> Option<Vec<i32>> {
            offsets.iter().map(|o| i32::try_from(*o).ok()).collect()
        };
        let items = child.len();
        let extras = Self::extras(child);
        let child = match (child.kind(), extras) {
            _ if child.is_empty() => {
                Array::parts(Store::numbers(Vec::new(), Vec::new(), &[]), None, 0)
            }
            (kind @ (Kind::Num | Kind::Bool | Kind::Str), Some((valid, wide))) => Array {
                values: match kind {
                    Kind::Num => {
                        Store::numbers(child.mantissas().to_vec(), child.scales().to_vec(), &wide)
                    }
                    Kind::Bool => Store::Bool(child.bools().to_vec()),
                    _ => Store::Text {
                        offsets: ends(child.offsets())?,
                        data: String::from_utf8(child.data().to_vec()).ok()?,
                    },
                },
                valid,
                rows: items,
            },
            _ => Self::any(child),
        };
        Some(Store::List {
            offsets: ends(out.offsets())?,
            child: Rc::new(child),
        })
    }

    pub fn single(out: &Output) -> Option<Variable> {
        // A native date cell would become a dynamic handle. Keep the
        // typed buffer even for a single winner of a larger choice.
        if out.len() != 1 || out.kind() == Kind::Date {
            return None;
        }
        let typed = matches!(out.kind(), Kind::Num | Kind::Bool | Kind::Str)
            && matches!(out.shape(), Shape::Scalar);
        let dropped = match out.boxed_values().first() {
            Some((_, Variable::Null)) => true,
            Some(_) => false,
            None => {
                Bits::get(out.failed(), 0)
                    || out
                        .codes()
                        .is_some_and(|(keys, _, _)| keys.first().is_some_and(|code| *code < 0))
            }
        };
        match typed && dropped {
            true => None,
            false => Some(
                out.variable(0)
                    .and_then(Result::ok)
                    .unwrap_or(Variable::Null),
            ),
        }
    }

    pub fn from_output(out: &mut Output) -> Array {
        let rows = out.len();
        let extras = match out.kind() {
            Kind::Dyn => Some((None, Vec::new())),
            _ => Self::extras(out),
        };
        let Some((mut valid, wide)) = extras else {
            return Self::any(out);
        };
        if out.failed().iter().any(|w| *w != 0) {
            let bits = valid.get_or_insert_with(|| Bits::ones(rows));
            bits.iter_mut()
                .zip(out.failed())
                .for_each(|(v, failed)| *v &= !failed);
        }
        let scalar = matches!(out.shape(), Shape::Scalar);
        if let (true, Some((keys, offsets, data))) = (scalar, out.codes()) {
            let mut valid = valid.unwrap_or_else(|| Bits::ones(rows));
            keys.iter()
                .enumerate()
                .filter(|(_, code)| **code < 0)
                .for_each(|(row, _)| Bits::set(&mut valid, row, false));
            let dict = Dict::Text {
                offsets: offsets.to_vec(),
                data: data.to_string(),
            };
            return Array::coded_with(keys.into(), Rc::new(dict), valid);
        }
        let values = match out.kind() {
            Kind::Num if scalar => {
                let (mant, scale) = out.take_numbers();
                Store::numbers(mant, scale, &wide)
            }
            Kind::Bool if scalar => Store::Bool(out.take_bits()),
            Kind::Date if scalar => Store::Date(out.take_dates()),
            Kind::Str
                if i32::try_from(out.data().len()).is_ok()
                    && std::str::from_utf8(out.data()).is_ok() =>
            {
                let (offsets, data) = out.take_text();
                Store::Text {
                    offsets: offsets.into_iter().map(|o| o as i32).collect(),
                    data: String::from_utf8(data).unwrap_or_default(),
                }
            }
            Kind::List => match Self::list(out) {
                Some(store) => store,
                None => return Self::any(out),
            },
            Kind::Dyn if scalar && out.boxed_values().is_empty() => {
                let failed = out.failed().to_vec();
                let mut values = out.take_values();
                values.resize(rows, Variable::Null);
                for (row, value) in values.iter_mut().enumerate() {
                    if Bits::get(&failed, row) {
                        *value = Variable::Null;
                    }
                }
                return Array::from_values(values);
            }
            _ => return Self::any(out),
        };
        Array {
            values,
            valid,
            rows,
        }
    }

    pub fn parts(values: Store, valid: Option<Vec<u64>>, rows: usize) -> Array {
        Array {
            values,
            valid,
            rows,
        }
    }

    pub fn lists(offsets: Vec<i32>, child: Array) -> Array {
        Array {
            rows: offsets.len() - 1,
            values: Store::List {
                offsets,
                child: Rc::new(child),
            },
            valid: None,
        }
    }

    pub fn from_values(values: Vec<Variable>) -> Array {
        Array {
            rows: values.len(),
            values: Store::Any(values),
            valid: None,
        }
    }

    pub fn len(&self) -> usize {
        self.rows
    }

    pub fn store(&self) -> &Store {
        &self.values
    }

    pub fn valid(&self, row: usize) -> bool {
        self.valid
            .as_deref()
            .is_none_or(|bits| Bits::get(bits, row))
    }

    // A computed field is already in its final physical store. Reading
    // a row need not rebuild a Lane column for every scalar in the item.
    pub(super) fn materialize(&self, row: usize) -> Variable {
        match &self.values {
            Store::Scaled { .. } | Store::Dec(_) | Store::Any(_) if !self.valid(row) => {
                Variable::Null
            }
            Store::Scaled { mant, scale } => mant
                .get(row)
                .zip(scale.get(row))
                .map_or(Variable::Null, |(&m, &s)| {
                    Variable::Number(Scaled::decimal(m, s))
                }),
            Store::Dec(values) => values
                .get(row)
                .copied()
                .map_or(Variable::Null, Variable::Number),
            Store::Any(values) => values.get(row).cloned().unwrap_or(Variable::Null),
            _ => super::materialize_native(self.column(), row),
        }
    }

    pub fn column(&self) -> Column<'_> {
        let values = match &self.values {
            Store::Scaled { mant, scale } => Values::Scaled { mant, scale },
            Store::Dec(values) => Values::Dec(values),
            Store::Bool(bits) => Values::Bool { bits, offset: 0 },
            Store::Text { offsets, data } => Values::Text { offsets, data },
            Store::Coded { codes, dict } => Values::Dict {
                keys: codes,
                values: dict.dictionary(),
            },
            Store::Any(values) => Values::Any(values),
            Store::Date(values) => Values::Date(values),
            Store::List { offsets, child } => Values::List {
                offsets,
                child: child.dictionary(),
            },
        };
        match &self.valid {
            Some(bits) => Column::with_validity(values, bits, 0),
            None => Column::new(values),
        }
    }

    fn dictionary(&self) -> Dictionary<'_> {
        let valid = self.valid.as_deref();
        match &self.values {
            Store::Text { offsets, data } => Dictionary::Text {
                offsets,
                data,
                valid,
            },
            Store::Scaled { mant, scale } => Dictionary::Scaled { mant, scale, valid },
            Store::Dec(values) => Dictionary::Dec { values, valid },
            Store::Bool(bits) => Dictionary::Bool { bits, valid },
            Store::Any(values) => Dictionary::Any(values),
            Store::Coded { .. } | Store::Date(_) | Store::List { .. } => Dictionary::Any(&[]),
        }
    }

    fn listed(column: &Column, child: Dictionary, positions: &[usize]) -> Option<Store> {
        if let Dictionary::Column(_) = child {
            return None;
        }
        let mut ends = Vec::with_capacity(positions.len() + 1);
        ends.push(0i32);
        let mut items = Vec::new();
        for &p in positions {
            if let Some((a, b)) = column.list_range(p) {
                i32::try_from(items.len().checked_add(b - a)?).ok()?;
                items.extend(a..b);
            }
            ends.push(i32::try_from(items.len()).ok()?);
        }
        Some(Store::List {
            offsets: ends,
            child: Rc::new(Self::gather(&child.column(), &items)),
        })
    }

    fn coded_gather(
        keys: &[i32],
        values: Dictionary,
        valid: Option<(&[u64], usize)>,
        positions: &[usize],
    ) -> Option<Array> {
        let size = values.column().len();
        if size > positions.len().max(64) {
            return None;
        }
        if values.column().validity.is_some() {
            return None;
        }
        let dict = match values {
            Dictionary::Text { offsets, data, .. } => Dict::Text {
                offsets: offsets.get(..=size)?.to_vec(),
                data: data.to_string(),
            },
            Dictionary::Scaled { mant, scale, .. } => Dict::Scaled {
                mant: mant.get(..size)?.to_vec(),
                scale: scale.get(..size)?.to_vec(),
            },
            Dictionary::Bool { bits, .. } => Dict::Bool(bits.to_vec()),
            _ => return None,
        };
        let codes: Rc<[i32]> = positions
            .iter()
            .map(
                |&p| match valid.is_none_or(|(bits, at)| Bits::get(bits, at + p)) {
                    true => keys.get(p).copied().unwrap_or(-1),
                    false => -1,
                },
            )
            .collect();
        Some(Array::coded(codes, Rc::new(dict)))
    }

    pub fn gather(column: &Column, positions: &[usize]) -> Array {
        let rows = positions.len();
        if let Values::Dict { keys, values } = column.values {
            if let Some(array) = Self::coded_gather(keys, values, column.validity, positions) {
                return array;
            }
        }
        if let Values::List { child, .. } = column.values {
            if let Some(values) = Self::listed(column, child, positions) {
                let valid = column.validity.map(|(bits, offset)| {
                    Bits::of(rows, |i| Bits::get(bits, offset + positions[i]))
                });
                return Array {
                    values,
                    valid,
                    rows,
                };
            }
        }
        let valid = column.validity.and_then(|(bits, offset)| {
            let selected = Bits::of(rows, |i| Bits::get(bits, offset + positions[i]));
            (!Bits::full(&selected, 0, rows)).then_some(selected)
        });
        // A present cell outside a numeric buffer is explicit null.
        // Substituting zero here would make it visible through a later
        // record projection which supplies its own presence mask.
        let cells = || Array {
            values: Store::Any(
                positions
                    .iter()
                    .map(|&p| super::materialize_native(*column, p))
                    .collect(),
            ),
            valid: valid.clone(),
            rows,
        };
        let values = match column.values {
            Values::Scaled { mant, scale } => {
                let Some(mant) = gather_values(mant, positions) else {
                    return cells();
                };
                let Some(scale) = gather_values(scale, positions) else {
                    return cells();
                };
                Store::Scaled { mant, scale }
            }
            Values::I64(values) => {
                let Some(mant) = gather_values(values, positions) else {
                    return cells();
                };
                Store::Scaled {
                    mant,
                    scale: vec![0; rows],
                }
            }
            Values::Dec(values) => {
                let Some(values) = gather_values(values, positions) else {
                    return cells();
                };
                Store::unpacked(&values).unwrap_or(Store::Dec(values))
            }
            Values::Bool { bits, offset } => {
                Store::Bool(Bits::of(rows, |i| Bits::get(bits, offset + positions[i])))
            }
            Values::Date(dates) => Store::Date(
                positions
                    .iter()
                    .map(|&p| dates.get(p).copied().flatten())
                    .collect(),
            ),
            Values::Text { .. } | Values::Utf8 { .. } => {
                let mut offsets = Vec::with_capacity(rows + 1);
                let mut data = String::new();
                offsets.push(0);
                for &p in positions {
                    match column.text(p) {
                        Some(text) => data.push_str(text),
                        None if !column.valid(p) => {}
                        None => return cells(),
                    }
                    offsets.push(data.len() as i32);
                }
                Store::Text { offsets, data }
            }
            _ => return cells(),
        };
        Array {
            values,
            valid,
            rows,
        }
    }

    pub fn coded(codes: Rc<[i32]>, dict: Rc<Dict>) -> Array {
        Array {
            rows: codes.len(),
            values: Store::Coded { codes, dict },
            valid: None,
        }
    }

    pub fn coded_with(codes: Rc<[i32]>, dict: Rc<Dict>, valid: Vec<u64>) -> Array {
        Array {
            rows: codes.len(),
            values: Store::Coded { codes, dict },
            valid: Some(valid),
        }
    }

    pub fn pick(&self, positions: &[usize]) -> Array {
        match &self.values {
            Store::Coded { codes, dict } => Array {
                values: Store::Coded {
                    codes: positions.iter().map(|&p| codes[p]).collect(),
                    dict: dict.clone(),
                },
                valid: self
                    .valid
                    .as_deref()
                    .map(|bits| Bits::gather(bits, positions)),
                rows: positions.len(),
            },
            Store::Any(values) => Array {
                values: Store::Any(positions.iter().map(|&p| values[p].clone()).collect()),
                valid: self
                    .valid
                    .as_deref()
                    .map(|bits| Bits::gather(bits, positions)),
                rows: positions.len(),
            },
            _ => Self::gather(&self.column(), positions),
        }
    }
}

fn gather_values<T: Copy>(values: &[T], positions: &[usize]) -> Option<Vec<T>> {
    positions.iter().map(|&p| values.get(p).copied()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_store_reads_match_lane_for_masks_scales_and_short_buffers() {
        for store in [
            Store::Scaled {
                mant: vec![120, 42, -123],
                scale: vec![2, 1, 31],
            },
            Store::Dec(vec![Decimal::new(120, 2), Decimal::ONE]),
            Store::Any(vec![Variable::Bool(true), Variable::Bool(false)]),
        ] {
            let array = Array::parts(store, Some(vec![0b1101]), 4);
            for row in 0..5 {
                let expected = array.column().variable(row);
                let actual = array.materialize(row);
                assert_eq!(actual, expected);
                if let (Variable::Number(a), Variable::Number(b)) = (actual, expected) {
                    assert_eq!(a.scale(), b.scale());
                }
            }
        }
    }

    #[test]
    fn gathering_malformed_inline_lists_keeps_missing_numbers_null() {
        let decimals = [Decimal::ONE, Decimal::ZERO];
        for child in [
            Dictionary::Scaled {
                mant: &[1, 0],
                scale: &[0, 0],
                valid: None,
            },
            Dictionary::Dec {
                values: &decimals,
                valid: None,
            },
        ] {
            let column = Column::new(Values::List {
                offsets: &[0, 1, 4, 2, -1, 1],
                child,
            });
            let positions = [2, 0, 1, 5, 1, 3, 4];
            let array = Array::gather(&column, &positions);
            assert!(matches!(array.store(), Store::List { .. }));
            for (i, row) in positions.into_iter().enumerate() {
                assert_eq!(array.column().variable(i), column.variable(row));
            }
        }
    }
}
