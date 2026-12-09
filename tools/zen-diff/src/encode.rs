use crate::matrix::{Encoding, Layout};
use crate::support::columns::Built;
use bumpalo::Bump;
use chrono::{DateTime, NaiveDate};
use rust_decimal::Decimal;
use serde_json::Value;
use std::collections::HashMap;
use zen_engine::columns::{Column, Columns, Decimal128, Dictionary, Temporal, TimeUnit, Values};

pub struct Shaped {
    built: Built,
    structs: bool,
}

impl Shaped {
    pub fn new(rows: &[Value], layout: Layout) -> Option<Shaped> {
        let built = match layout {
            Layout::Flat => Built::new(rows),
            Layout::Lists => Built::lists(rows),
            Layout::Nested => Built::nested(rows),
            Layout::Structs => Built::nested(rows)
                .or_else(|| Built::lists(rows))
                .or_else(|| Built::new(rows))
                .filter(|built| built.paths.iter().any(|path| path.contains('.'))),
        }?;
        Some(Shaped {
            built,
            structs: layout == Layout::Structs,
        })
    }

    pub fn rows(&self) -> usize {
        self.built.rows
    }

    pub fn with<R>(&self, encoding: Encoding, work: impl FnOnce(&Columns) -> R) -> R {
        let fields = self.built.fields();
        let structs = self.built.structs(&fields);
        let columns = self.built.columns_with(&structs);
        if encoding == Encoding::Plain {
            return self.finish(&columns, work);
        }
        let stores: Vec<Recoded> = columns
            .columns
            .iter()
            .map(|(_, column)| Recoded::of(column, columns.rows, encoding))
            .collect();
        let foreign: Vec<Foreign> = stores.iter().map(Recoded::foreign).collect();
        let mut recoded = Columns::new(columns.rows);
        for (((path, column), store), wrapper) in columns.columns.iter().zip(&stores).zip(&foreign)
        {
            recoded = recoded.column(path, store.column(column, wrapper));
        }
        self.finish(&recoded, work)
    }

    fn finish<R>(&self, columns: &Columns, work: impl FnOnce(&Columns) -> R) -> R {
        if !self.structs {
            return work(columns);
        }
        let bump = Bump::new();
        let entries: Vec<(&str, Column)> = columns.columns.clone();
        let mut out = Columns::new(columns.rows);
        for (name, column) in Tree::group(&bump, columns.rows, entries) {
            out = out.column(name, column);
        }
        work(&out)
    }
}

struct Tree;

struct Head<'b> {
    name: &'b str,
    children: Vec<(&'b str, Column<'b>)>,
    leaf: Option<Column<'b>>,
}

impl Tree {
    fn group<'b>(
        bump: &'b Bump,
        rows: usize,
        entries: Vec<(&'b str, Column<'b>)>,
    ) -> Vec<(&'b str, Column<'b>)> {
        let mut heads: Vec<Head<'b>> = Vec::new();
        for (path, column) in entries {
            let (head, rest) = match path.split_once('.') {
                Some((head, rest)) => (head, Some(rest)),
                None => (path, None),
            };
            let at = match heads.iter().position(|entry| entry.name == head) {
                Some(at) => at,
                None => {
                    heads.push(Head {
                        name: head,
                        children: Vec::new(),
                        leaf: None,
                    });
                    heads.len() - 1
                }
            };
            match rest {
                Some(rest) => heads[at].children.push((rest, column)),
                None => heads[at].leaf = Some(column),
            }
        }
        heads
            .into_iter()
            .filter_map(|head| match (head.leaf, head.children.is_empty()) {
                (Some(leaf), true) => Some((head.name, leaf)),
                (_, false) => {
                    let fields = Self::group(bump, rows, head.children);
                    let fields: &'b [(&'b str, Column<'b>)] = bump.alloc_slice_fill_iter(fields);
                    Some((head.name, Column::new(Values::Struct { fields, len: rows })))
                }
                (None, true) => None,
            })
            .collect()
    }
}

enum Store<'b> {
    Keep,
    Decimals(Vec<i128>, i8),
    Dict(Vec<i32>, Vec<i32>, String),
    Days(Vec<i32>),
    Millis(Vec<i64>),
    Bits(Vec<u64>, usize),
    Integers(Vec<i64>),
    Scaled(Vec<i64>, Vec<u8>),
    Strs(Vec<&'b str>),
}

enum Foreign<'s> {
    None,
    Decimals(Decimal128<'s>),
    Temporal(Temporal<'s>),
}

struct Recoded<'b> {
    store: Store<'b>,
    validity: Option<(Vec<u64>, usize)>,
}

impl<'b> Recoded<'b> {
    const BOOL_SHIFT: usize = 3;
    const VALID_SHIFT: usize = 5;

    fn of(column: &Column<'b>, rows: usize, encoding: Encoding) -> Recoded<'b> {
        let store = match (encoding, column.values) {
            (Encoding::Arrow, Values::Dec(values)) => Self::decimals(values),
            (Encoding::Arrow, Values::Utf8 { offsets, data }) => {
                Self::texts(column, rows, offsets, data)
            }
            (Encoding::Arrow, Values::Bool { bits, offset: 0 }) => Store::Bits(
                Self::shifted(bits, rows, Self::BOOL_SHIFT),
                Self::BOOL_SHIFT,
            ),
            (Encoding::Native, Values::Dec(values)) => Self::native(values),
            (Encoding::Native, Values::Utf8 { offsets, data }) => Self::strs(offsets, data, rows),
            _ => Store::Keep,
        };
        let validity = match (encoding, column.validity, &store) {
            (Encoding::Arrow, Some((bits, 0)), store) if !matches!(store, Store::Keep) => Some((
                Self::shifted(bits, rows, Self::VALID_SHIFT),
                Self::VALID_SHIFT,
            )),
            _ => None,
        };
        Recoded { store, validity }
    }

    fn shifted(bits: &[u64], rows: usize, by: usize) -> Vec<u64> {
        let mut out = vec![0u64; (rows + by).div_ceil(64).max(1)];
        for row in 0..rows {
            if bits
                .get(row / 64)
                .is_some_and(|word| word >> (row % 64) & 1 == 1)
            {
                let at = row + by;
                out[at / 64] |= 1 << (at % 64);
            }
        }
        out
    }

    fn decimals(values: &[Decimal]) -> Store<'b> {
        let Some(scale) = values.iter().map(Decimal::scale).max() else {
            return Store::Keep;
        };
        let scaled: Option<Vec<i128>> = values
            .iter()
            .map(|value| {
                10i128
                    .checked_pow(scale - value.scale())
                    .and_then(|factor| value.mantissa().checked_mul(factor))
            })
            .collect();
        match (scaled, i8::try_from(scale)) {
            (Some(scaled), Ok(scale)) => Store::Decimals(scaled, scale),
            _ => Store::Keep,
        }
    }

    fn native(values: &[Decimal]) -> Store<'b> {
        let integers: Option<Vec<i64>> = values
            .iter()
            .map(|value| match value.normalize() {
                normal if normal.scale() == 0 => i64::try_from(normal.mantissa()).ok(),
                _ => None,
            })
            .collect();
        if let Some(integers) = integers {
            return Store::Integers(integers);
        }
        let parts: Option<Vec<(i64, u8)>> = values
            .iter()
            .map(|value| {
                Some((
                    i64::try_from(value.mantissa()).ok()?,
                    u8::try_from(value.scale()).ok()?,
                ))
            })
            .collect();
        match parts {
            Some(parts) => Store::Scaled(
                parts.iter().map(|p| p.0).collect(),
                parts.iter().map(|p| p.1).collect(),
            ),
            None => Store::Keep,
        }
    }

    fn cell<'d>(offsets: &[i32], data: &'d [u8], row: usize) -> &'d str {
        let start = offsets.get(row).copied().unwrap_or_default() as usize;
        let end = offsets.get(row + 1).copied().unwrap_or_default() as usize;
        data.get(start..end)
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .unwrap_or_default()
    }

    fn strs(offsets: &[i32], data: &'b [u8], rows: usize) -> Store<'b> {
        Store::Strs(
            (0..rows)
                .map(|row| Self::cell(offsets, data, row))
                .collect(),
        )
    }

    fn texts(column: &Column, rows: usize, offsets: &[i32], data: &[u8]) -> Store<'b> {
        let cells: Vec<Option<&str>> = (0..rows)
            .map(|row| column.valid(row).then(|| Self::cell(offsets, data, row)))
            .collect();
        let present: Vec<&str> = cells.iter().flatten().copied().collect();
        if present.is_empty() {
            return Store::Keep;
        }
        let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap_or_default();
        let days: Option<Vec<i32>> = cells
            .iter()
            .map(|cell| match cell {
                None => Some(0),
                Some(text) => NaiveDate::parse_from_str(text, "%Y-%m-%d")
                    .ok()
                    .and_then(|date| i32::try_from((date - epoch).num_days()).ok()),
            })
            .collect();
        if let Some(days) = days {
            return Store::Days(days);
        }
        let millis: Option<Vec<i64>> = cells
            .iter()
            .map(|cell| match cell {
                None => Some(0),
                Some(text) if text.contains('T') => DateTime::parse_from_rfc3339(text)
                    .ok()
                    .map(|stamp| stamp.timestamp_millis()),
                Some(_) => None,
            })
            .collect();
        if let Some(millis) = millis {
            return Store::Millis(millis);
        }
        let mut index: HashMap<&str, i32> = HashMap::new();
        let mut dict_offsets = vec![0i32];
        let mut dict_data = String::new();
        let keys = cells
            .iter()
            .map(|cell| {
                let text = cell.unwrap_or_default();
                *index.entry(text).or_insert_with(|| {
                    dict_data.push_str(text);
                    dict_offsets.push(i32::try_from(dict_data.len()).unwrap_or(i32::MAX));
                    i32::try_from(dict_offsets.len() - 2).unwrap_or(i32::MAX)
                })
            })
            .collect();
        Store::Dict(keys, dict_offsets, dict_data)
    }

    fn foreign(&self) -> Foreign<'_> {
        match &self.store {
            Store::Decimals(values, scale) => Foreign::Decimals(Decimal128::new(values, *scale)),
            Store::Days(days) => Foreign::Temporal(Temporal::date32(days)),
            Store::Millis(millis) => {
                Temporal::timestamp(millis, TimeUnit::Millisecond, Some("UTC"))
                    .map_or(Foreign::None, Foreign::Temporal)
            }
            _ => Foreign::None,
        }
    }

    fn column<'s>(&'s self, original: &Column<'s>, foreign: &'s Foreign<'s>) -> Column<'s> {
        let values = match (&self.store, foreign) {
            (_, Foreign::Decimals(decimals)) => Values::Decimal128(decimals),
            (_, Foreign::Temporal(temporal)) => Values::Temporal(temporal),
            (Store::Dict(keys, offsets, data), _) => Values::Dict {
                keys,
                values: Dictionary::Text {
                    offsets,
                    data,
                    valid: None,
                },
            },
            (Store::Bits(bits, offset), _) => Values::Bool {
                bits,
                offset: *offset,
            },
            (Store::Integers(values), _) => Values::I64(values),
            (Store::Scaled(mant, scale), _) => Values::Scaled { mant, scale },
            (Store::Strs(values), _) => Values::Strs(values),
            _ => original.values,
        };
        let validity = match &self.validity {
            Some((bits, offset)) => Some((bits.as_slice(), *offset)),
            None => original.validity,
        };
        Column { values, validity }
    }
}
