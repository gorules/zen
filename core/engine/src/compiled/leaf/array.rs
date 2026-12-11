use super::{Bits, Dict};
use rust_decimal::Decimal;
use std::rc::Rc;
use zen_expression::lane::{Column, Dictionary, Kind, Output, Shape, Values};
use zen_expression::Variable;

#[derive(Debug)]
pub(crate) enum Store {
    Scaled {
        mant: Vec<i64>,
        scale: Vec<u8>,
    },
    Dec(Vec<Decimal>),
    Bool(Vec<u64>),
    Text {
        offsets: Vec<i32>,
        data: String,
    },
    Coded {
        codes: Rc<[i32]>,
        dict: Rc<Dict>,
    },
    Any(Vec<Variable>),
    Date(Vec<Option<chrono::DateTime<chrono_tz::Tz>>>),
    List {
        offsets: Vec<i32>,
        child: Box<Array>,
    },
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
            .map(|(m, s)| Decimal::new(*m, u32::from(*s)))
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
                    Kind::Num => Store::numbers(
                        child.mantissas().to_vec(),
                        child.scales().to_vec(),
                        &wide,
                    ),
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
            child: Box::new(child),
        })
    }

    pub fn single(out: &Output) -> Option<Variable> {
        if out.len() != 1 {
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
                child: Box::new(child),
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

    pub fn validity_bits(&self) -> Option<&[u64]> {
        self.valid.as_deref()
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

    fn listed(
        offsets: &[i32],
        child: Dictionary,
        valid: Option<(&[u64], usize)>,
        positions: &[usize],
    ) -> Option<Store> {
        if let Dictionary::Column(_) = child {
            return None;
        }
        let mut ends = Vec::with_capacity(positions.len() + 1);
        ends.push(0i32);
        let mut items = Vec::new();
        for &p in positions {
            let live = valid.is_none_or(|(bits, at)| Bits::get(bits, at + p));
            if let (true, Some(a), Some(b)) = (live, offsets.get(p), offsets.get(p + 1)) {
                let a = usize::try_from(*a).ok()?;
                items.extend(a..usize::try_from(*b).ok()?.max(a));
            }
            ends.push(i32::try_from(items.len()).ok()?);
        }
        Some(Store::List {
            offsets: ends,
            child: Box::new(Self::gather(&child.column(), &items)),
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
        if let Values::List { offsets, child } = column.values {
            if let Some(values) = Self::listed(offsets, child, column.validity, positions) {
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
        let valid = column
            .validity
            .filter(|(bits, offset)| {
                !Bits::full(bits, *offset, positions.iter().max().map_or(0, |m| m + 1))
            })
            .map(|(bits, offset)| Bits::of(rows, |i| Bits::get(bits, offset + positions[i])));
        let values = match column.values {
            Values::Scaled { mant, scale } => Store::Scaled {
                mant: positions
                    .iter()
                    .map(|&p| mant.get(p).copied().unwrap_or(0))
                    .collect(),
                scale: positions
                    .iter()
                    .map(|&p| scale.get(p).copied().unwrap_or(0))
                    .collect(),
            },
            Values::I64(values) => Store::Scaled {
                mant: positions
                    .iter()
                    .map(|&p| values.get(p).copied().unwrap_or(0))
                    .collect(),
                scale: vec![0; rows],
            },
            Values::Dec(values) => {
                let values: Vec<Decimal> = positions
                    .iter()
                    .map(|&p| values.get(p).copied().unwrap_or_default())
                    .collect();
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
                        None => {
                            return Array {
                                values: Store::Any(
                                    positions.iter().map(|&p| column.variable(p)).collect(),
                                ),
                                valid: None,
                                rows,
                            }
                        }
                    }
                    offsets.push(data.len() as i32);
                }
                Store::Text { offsets, data }
            }
            _ => {
                return Array {
                    values: Store::Any(positions.iter().map(|&p| column.variable(p)).collect()),
                    valid: None,
                    rows,
                }
            }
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

    pub fn broadcast(&self, rows: usize) -> Option<Array> {
        let valid = self.valid.as_deref().is_none_or(|bits| Bits::get(bits, 0));
        let (dict, code) = match &self.values {
            Store::Dec(_) | Store::List { .. } | Store::Date(_) => {
                return Some(Self::gather(&self.column(), &vec![0; rows]))
            }
            Store::Scaled { mant, scale } => (
                Rc::new(Dict::Scaled {
                    mant: vec![*mant.first()?],
                    scale: vec![*scale.first()?],
                }),
                0,
            ),
            Store::Bool(bits) => (Rc::new(Dict::Bool(vec![bits.first()? & 1])), 0),
            Store::Text { offsets, data } => {
                let text = data.get(*offsets.first()? as usize..*offsets.get(1)? as usize)?;
                (
                    Rc::new(Dict::Text {
                        offsets: vec![0, i32::try_from(text.len()).ok()?],
                        data: text.to_string(),
                    }),
                    0,
                )
            }
            Store::Coded { codes, dict } => (dict.clone(), *codes.first()?),
            Store::Any(values) => match values.first()? {
                Variable::Array(items)
                    if items.borrow().iter().all(|item| {
                        matches!(
                            item,
                            Variable::Null
                                | Variable::Bool(_)
                                | Variable::Number(_)
                                | Variable::String(_)
                        )
                    }) =>
                {
                    (Rc::new(Dict::Any(vec![values.first()?.clone()])), 0)
                }
                value @ (Variable::Array(_) | Variable::Object(_) | Variable::Dynamic(_)) => {
                    return Some(Array {
                        rows,
                        values: Store::Any(
                            (0..rows)
                                .map(|_| {
                                    if valid {
                                        value.deep_clone()
                                    } else {
                                        Variable::Null
                                    }
                                })
                                .collect(),
                        ),
                        valid: None,
                    })
                }
                value => (Rc::new(Dict::Any(vec![value.clone()])), 0),
            },
        };
        let code = if valid { code } else { -1 };
        Some(Array {
            rows,
            values: Store::Coded {
                codes: vec![code; rows].into(),
                dict,
            },
            valid: None,
        })
    }

    pub fn coded_with(codes: Rc<[i32]>, dict: Rc<Dict>, valid: Vec<u64>) -> Array {
        Array {
            rows: codes.len(),
            values: Store::Coded { codes, dict },
            valid: Some(valid),
        }
    }

    pub fn expand(&self, ids: &[u32]) -> Array {
        let code = |id: u32| match self.valid(id as usize) {
            true => id as i32,
            false => -1,
        };
        let shared = |value: &Variable| match value {
            Variable::Array(items) => items.borrow().iter().all(|item| {
                matches!(
                    item,
                    Variable::Null | Variable::Bool(_) | Variable::Number(_) | Variable::String(_)
                )
            }),
            Variable::Object(_) | Variable::Dynamic(_) => false,
            _ => true,
        };
        let dict = match &self.values {
            Store::Scaled { mant, scale } => Dict::Scaled {
                mant: mant.clone(),
                scale: scale.clone(),
            },
            Store::Text { offsets, data } => Dict::Text {
                offsets: offsets.clone(),
                data: data.clone(),
            },
            Store::Coded { codes, dict } => {
                let table: Vec<i32> = (0..self.rows)
                    .map(|id| match self.valid(id) {
                        true => codes.get(id).copied().unwrap_or(-1),
                        false => -1,
                    })
                    .collect();
                let codes: Rc<[i32]> = match table.as_slice() {
                    [only] => vec![*only; ids.len()].into(),
                    _ => ids
                        .iter()
                        .map(|&id| table.get(id as usize).copied().unwrap_or(-1))
                        .collect(),
                };
                return Array::coded(codes, dict.clone());
            }
            Store::Any(values) if values.iter().all(shared) => Dict::Any(values.clone()),
            Store::Any(values) => {
                let values = ids
                    .iter()
                    .map(
                        |&id| match (self.valid(id as usize), values.get(id as usize)) {
                            (true, Some(value)) => value.deep_clone(),
                            _ => Variable::Null,
                        },
                    )
                    .collect();
                return Array::from_values(values);
            }
            Store::List { .. } if ids.len() > self.rows => {
                let column = self.column();
                let values: Vec<Variable> = (0..self.rows)
                    .map(|row| match self.valid(row) {
                        true => column.variable(row),
                        false => Variable::Null,
                    })
                    .collect();
                match values.iter().all(shared) {
                    true => Dict::Any(values),
                    false => {
                        let positions: Vec<usize> = ids.iter().map(|&id| id as usize).collect();
                        return self.pick(&positions);
                    }
                }
            }
            Store::Dec(_) | Store::Bool(_) | Store::List { .. } | Store::Date(_) => {
                let positions: Vec<usize> = ids.iter().map(|&id| id as usize).collect();
                return self.pick(&positions);
            }
        };
        let table: Vec<i32> = (0..self.rows as u32).map(code).collect();
        let codes: Rc<[i32]> = match table.as_slice() {
            [only] => vec![*only; ids.len()].into(),
            _ => ids
                .iter()
                .map(|&id| table.get(id as usize).copied().unwrap_or(-1))
                .collect(),
        };
        Array::coded(codes, Rc::new(dict))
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
