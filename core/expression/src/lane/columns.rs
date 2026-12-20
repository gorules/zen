use crate::context::EvaluationContext;
use crate::lane::date::DynamicVariableExt;
use crate::lane::foreign::{Decimal128, Float, Float64, Temporal};
use crate::lane::mask::{LaneSet, Lanes};
use crate::lane::program::{Binding, Kind};
use crate::lane::Bits;
use crate::variable::Variable;
use chrono::DateTime;
use chrono_tz::Tz;
use rust_decimal::Decimal;
use zen_types::path::DotPath;

#[derive(Debug, Clone, Copy)]
pub enum Values<'a> {
    Dec(&'a [Decimal]),
    Scaled {
        mant: &'a [i64],
        scale: &'a [u8],
    },
    I64(&'a [i64]),
    F64(&'a [f64]),
    Bool {
        bits: &'a [u64],
        offset: usize,
    },
    Utf8 {
        offsets: &'a [i32],
        data: &'a [u8],
    },
    Text {
        offsets: &'a [i32],
        data: &'a str,
    },
    LargeUtf8 {
        offsets: &'a [i64],
        data: &'a [u8],
    },
    Strs(&'a [&'a str]),
    Dict {
        keys: &'a [i32],
        values: Dictionary<'a>,
    },
    List {
        offsets: &'a [i32],
        child: Dictionary<'a>,
    },
    Struct {
        fields: &'a [(&'a str, Column<'a>)],
        len: usize,
    },
    Any(&'a [Variable]),
    Decimal128(&'a Decimal128<'a>),
    Temporal(&'a Temporal<'a>),
    Float64(&'a Float64<'a>),
    Date(&'a [Option<DateTime<Tz>>]),
}

#[derive(Debug, Clone, Copy)]
pub enum Dictionary<'a> {
    Column(&'a Column<'a>),
    Text {
        offsets: &'a [i32],
        data: &'a str,
        valid: Option<&'a [u64]>,
    },
    Scaled {
        mant: &'a [i64],
        scale: &'a [u8],
        valid: Option<&'a [u64]>,
    },
    Dec {
        values: &'a [Decimal],
        valid: Option<&'a [u64]>,
    },
    Bool {
        bits: &'a [u64],
        valid: Option<&'a [u64]>,
    },
    Any(&'a [Variable]),
}

impl<'a> From<&'a Column<'a>> for Dictionary<'a> {
    fn from(column: &'a Column<'a>) -> Self {
        Dictionary::Column(column)
    }
}

impl<'a> Dictionary<'a> {
    pub fn column(self) -> Column<'a> {
        let (values, valid) = match self {
            Dictionary::Column(column) => return *column,
            Dictionary::Text {
                offsets,
                data,
                valid,
            } => (Values::Text { offsets, data }, valid),
            Dictionary::Scaled { mant, scale, valid } => (Values::Scaled { mant, scale }, valid),
            Dictionary::Dec { values, valid } => (Values::Dec(values), valid),
            Dictionary::Bool { bits, valid } => (Values::Bool { bits, offset: 0 }, valid),
            Dictionary::Any(values) => (Values::Any(values), None),
        };
        Column {
            values,
            validity: valid.map(|bits| (bits, 0)),
        }
    }

    pub fn len(self) -> usize {
        self.column().len()
    }

    pub fn is_empty(self) -> bool {
        self.len() == 0
    }

    pub fn kind(self) -> Kind {
        self.column().kind()
    }

    pub fn valid(self, row: usize) -> bool {
        self.column().valid(row)
    }

    pub fn number(self, row: usize) -> Option<Decimal> {
        self.column().number(row)
    }

    pub fn boolean(self, row: usize) -> Option<bool> {
        self.column().boolean(row)
    }

    pub fn text(self, row: usize) -> Option<&'a str> {
        self.column().text(row)
    }

    pub fn variable(self, row: usize) -> Variable {
        self.column().variable(row)
    }

    pub fn equals(self, row: usize, k: &Variable, context: &EvaluationContext) -> bool {
        self.column().equals(row, k, context)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Column<'a> {
    pub values: Values<'a>,
    pub validity: Option<(&'a [u64], usize)>,
}

impl<'a> Column<'a> {
    pub fn new(values: Values<'a>) -> Self {
        Self {
            values,
            validity: None,
        }
    }

    pub fn with_validity(values: Values<'a>, bits: &'a [u64], offset: usize) -> Self {
        Self {
            values,
            validity: Some((bits, offset)),
        }
    }

    pub fn resolved(&self) -> Column<'a> {
        match self.values {
            Values::Decimal128(decimals) => decimals.column(self.validity),
            Values::Temporal(temporal) => temporal.column(self.validity),
            Values::Float64(floats) => floats.column(self.validity),
            _ => *self,
        }
    }

    #[inline]
    pub fn resolved_validity(&self) -> Option<(&'a [u64], usize)> {
        match self.values {
            Values::Decimal128(_) | Values::Temporal(_) => self.resolved().validity,
            _ => self.validity,
        }
    }

    #[inline]
    fn foreign(&self) -> bool {
        matches!(
            self.values,
            Values::Decimal128(_) | Values::Temporal(_) | Values::Float64(_)
        )
    }

    // Addressing one row must not compose or compare whole bitmaps.
    // Decimal and temporal conversion failures remove a field. Float64
    // conversion failures have F64 semantics: the field contains null.
    #[inline]
    fn intrinsic_validity(&self) -> Option<(&'a [u64], usize)> {
        match self.values {
            Values::Decimal128(decimals) => decimals.column(None).validity,
            Values::Temporal(temporal) => temporal.column(None).validity,
            _ => None,
        }
    }

    #[inline]
    fn visible(&self, row: usize) -> bool {
        self.validity
            .is_none_or(|(bits, offset)| Bits::get(bits, offset + row))
    }

    fn foreign_cell(&self, row: usize) -> Option<Column<'a>> {
        if !self.visible(row) {
            return None;
        }
        let source = match self.values {
            Values::Decimal128(decimals) => decimals.column(None),
            Values::Temporal(temporal) => temporal.column(None),
            Values::Float64(floats) => floats.row(row),
            _ => return None,
        };
        source.valid(row).then_some(source)
    }

    pub fn kind(&self) -> Kind {
        match self.values {
            Values::Decimal128(_) | Values::Float64(_) => Kind::Num,
            Values::Temporal(_) => Kind::Str,
            Values::Dec(_) | Values::Scaled { .. } | Values::I64(_) | Values::F64(_) => Kind::Num,
            Values::Bool { .. } => Kind::Bool,
            Values::Utf8 { .. }
            | Values::Text { .. }
            | Values::LargeUtf8 { .. }
            | Values::Strs(_) => Kind::Str,
            Values::Dict { values, .. } => values.kind(),
            Values::List { child, .. } => match child.column().values {
                Values::Scaled { .. }
                | Values::Text { .. }
                | Values::Bool { .. }
                | Values::Utf8 { .. }
                | Values::LargeUtf8 { .. }
                | Values::Strs(_)
                | Values::I64(_)
                | Values::Dec(_)
                    if child.column().validity.is_none() =>
                {
                    Kind::List
                }
                _ => Kind::Dyn,
            },
            Values::Struct { .. } | Values::Any(_) => Kind::Dyn,
            Values::Date(_) => Kind::Date,
        }
    }

    pub(crate) fn valid_mask<M: LaneSet>(&self, start: usize, width: usize) -> M {
        let live = match self.validity {
            None => M::all(width),
            Some((bits, offset)) => Self::mask(bits, offset + start, width),
        };
        match self.intrinsic_validity() {
            Some((bits, offset)) => live & Self::mask::<M>(bits, offset + start, width),
            None => live,
        }
    }

    pub(crate) fn mask<M: LaneSet>(bits: &[u64], at: usize, width: usize) -> M {
        let mut mask = M::none(width);
        for i in 0..width.div_ceil(64) {
            let take = (width - i * 64).min(64);
            mask.set_word(i, Bits::word(bits, at + i * 64, take));
        }
        mask
    }

    #[inline]
    pub fn range(&self, row: usize) -> Option<(usize, usize)> {
        let offsets = match self.values {
            Values::List { offsets, .. } => offsets,
            Values::Dict {
                values: Dictionary::Column(list),
                ..
            } => return list.range(self.code(row).filter(|_| self.valid(row))?),
            _ => return None,
        };
        match (self.valid(row), offsets.get(row), offsets.get(row + 1)) {
            (true, Some(a), Some(b)) => {
                let a = usize::try_from(*a).unwrap_or(0);
                Some((a, usize::try_from(*b).unwrap_or(0).max(a)))
            }
            _ => None,
        }
    }

    /// Logical span of `variable(row)`, without constructing the list.
    /// Missing offsets on a valid list mean empty. Missing dictionary
    /// codes and null referenced lists have no span. Child coordinates
    /// can exceed `items().len()` and must be read using Column semantics.
    #[doc(hidden)]
    #[inline]
    pub fn list_range(&self, row: usize) -> Option<(usize, usize)> {
        match self.values {
            Values::Dict {
                values: Dictionary::Column(list),
                ..
            } if self.valid(row) => list.list_range(self.code(row)?),
            Values::List { .. } if self.valid(row) => Some(self.range(row).unwrap_or_default()),
            _ => None,
        }
    }

    pub fn items(&self) -> Option<Column<'a>> {
        match self.values {
            Values::List { child, .. } => Some(child.column()),
            Values::Dict {
                values: Dictionary::Column(list),
                ..
            } => list.items(),
            _ => None,
        }
    }

    #[inline]
    pub fn valid(&self, row: usize) -> bool {
        self.visible(row)
            && self
                .intrinsic_validity()
                .is_none_or(|(bits, offset)| Bits::get(bits, offset + row))
    }

    #[inline]
    pub fn code(&self, row: usize) -> Option<usize> {
        match self.values {
            Values::Dict { keys, .. } => keys.get(row).and_then(|k| usize::try_from(*k).ok()),
            _ => None,
        }
    }

    pub fn len(&self) -> usize {
        match self.values {
            Values::Dec(v) => v.len(),
            Values::Scaled { mant, .. } => mant.len(),
            Values::I64(v) => v.len(),
            Values::F64(v) => v.len(),
            Values::Bool { bits, offset } => (bits.len() * 64).saturating_sub(offset),
            Values::Utf8 { offsets, .. } => offsets.len().saturating_sub(1),
            Values::Text { offsets, .. } => offsets.len().saturating_sub(1),
            Values::LargeUtf8 { offsets, .. } => offsets.len().saturating_sub(1),
            Values::Strs(v) => v.len(),
            Values::Dict { keys, .. } => keys.len(),
            Values::List { offsets, .. } => offsets.len().saturating_sub(1),
            Values::Struct { len, .. } => len,
            Values::Any(v) => v.len(),
            Values::Decimal128(decimals) => decimals.len(),
            Values::Temporal(temporal) => temporal.len(),
            Values::Float64(floats) => floats.len(),
            Values::Date(dates) => dates.len(),
        }
    }

    pub fn field(&self, name: &str) -> Option<&'a Column<'a>> {
        match self.values {
            Values::Struct { fields, .. } => {
                fields.iter().find(|(n, _)| *n == name).map(|(_, c)| c)
            }
            _ => None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn number(&self, row: usize) -> Option<Decimal> {
        match self.values {
            Values::Decimal128(_) | Values::Float64(_) => self.foreign_cell(row)?.number(row),
            Values::Dec(v) => v.get(row).copied(),
            Values::Scaled { mant, scale } => {
                Some(Decimal::new(*mant.get(row)?, *scale.get(row)? as u32))
            }
            Values::I64(v) => v.get(row).map(|n| Decimal::from(*n)),
            Values::F64(v) => v.get(row).and_then(|f| Self::float(*f)),
            Values::Dict { values, .. } => {
                let code = self.code(row)?;
                values.valid(code).then(|| values.number(code)).flatten()
            }
            Values::Any(v) => match v.get(row) {
                Some(Variable::Number(n)) => Some(*n),
                _ => None,
            },
            _ => None,
        }
    }

    fn float(f: f64) -> Option<Decimal> {
        Float::decimal(f)
    }

    #[inline]
    pub fn boolean(&self, row: usize) -> Option<bool> {
        match self.values {
            Values::Bool { bits, offset } => Some(Bits::get(bits, offset + row)),
            Values::Dict { values, .. } => {
                let code = self.code(row)?;
                values.valid(code).then(|| values.boolean(code)).flatten()
            }
            Values::Any(v) => match v.get(row) {
                Some(Variable::Bool(b)) => Some(*b),
                _ => None,
            },
            _ => None,
        }
    }

    pub(crate) fn texts(&self, base: usize, n: usize) -> Option<Texts<'a>> {
        match self.values {
            Values::Temporal(temporal) => temporal.column(None).texts(base, n),
            Values::Utf8 { offsets, data } => {
                let window = offsets.get(base..=base + n)?;
                let (first, last) = (*window.first()? as usize, *window.last()? as usize);
                window.windows(2).all(|w| w[0] <= w[1]).then_some(())?;
                let block = std::str::from_utf8(data.get(first..last)?).ok()?;
                Some(Texts::Utf8(block, window, first))
            }
            Values::Text { offsets, data } => {
                let window = offsets.get(base..=base + n)?;
                let (first, last) = (*window.first()? as usize, *window.last()? as usize);
                window.windows(2).all(|w| w[0] <= w[1]).then_some(())?;
                Some(Texts::Utf8(data.get(first..last)?, window, first))
            }
            Values::LargeUtf8 { offsets, data } => {
                let window = offsets.get(base..=base + n)?;
                let (first, last) = (*window.first()? as usize, *window.last()? as usize);
                window.windows(2).all(|w| w[0] <= w[1]).then_some(())?;
                let block = std::str::from_utf8(data.get(first..last)?).ok()?;
                Some(Texts::Large(block, window, first))
            }
            Values::Strs(v) => v.get(base..base + n).map(Texts::Strs),
            _ => None,
        }
    }

    pub fn bytes(&self, row: usize) -> Option<&'a [u8]> {
        match self.values {
            Values::Utf8 { offsets, data } => {
                let (a, b) = (*offsets.get(row)? as usize, *offsets.get(row + 1)? as usize);
                data.get(a..b)
            }
            Values::LargeUtf8 { offsets, data } => {
                let (a, b) = (*offsets.get(row)? as usize, *offsets.get(row + 1)? as usize);
                data.get(a..b)
            }
            _ => self.text(row).map(str::as_bytes),
        }
    }

    #[inline]
    pub fn parts(&self, row: usize) -> Option<(i64, u8)> {
        match self.values {
            Values::Decimal128(_) | Values::Float64(_) => self.foreign_cell(row)?.parts(row),
            Values::Scaled { mant, scale } => Some((*mant.get(row)?, *scale.get(row)?)),
            Values::I64(v) => Some((*v.get(row)?, 0)),
            Values::Dec(v) => crate::lane::Scaled::parts(v.get(row)?),
            Values::Dict {
                keys,
                values:
                    Dictionary::Scaled {
                        mant,
                        scale,
                        valid: None,
                    },
            } => {
                let code = usize::try_from(*keys.get(row)?).ok()?;
                Some((*mant.get(code)?, *scale.get(code)?))
            }
            _ => None,
        }
    }

    pub fn scaled(&self, row: usize) -> Option<(i128, u32)> {
        match self.values {
            Values::Decimal128(_) | Values::Float64(_) => self.foreign_cell(row)?.scaled(row),
            Values::Scaled { mant, scale } => {
                Some((*mant.get(row)? as i128, *scale.get(row)? as u32))
            }
            Values::I64(v) => Some((*v.get(row)? as i128, 0)),
            Values::Dec(v) => v.get(row).map(|d| (d.mantissa(), d.scale())),
            _ => None,
        }
    }

    pub fn text(&self, row: usize) -> Option<&'a str> {
        match self.values {
            Values::Temporal(_) => self.foreign_cell(row)?.text(row),
            Values::Utf8 { offsets, data } => {
                let (a, b) = (*offsets.get(row)? as usize, *offsets.get(row + 1)? as usize);
                std::str::from_utf8(data.get(a..b)?).ok()
            }
            Values::Text { offsets, data } => {
                let (a, b) = (*offsets.get(row)? as usize, *offsets.get(row + 1)? as usize);
                data.get(a..b)
            }
            Values::LargeUtf8 { offsets, data } => {
                let (a, b) = (*offsets.get(row)? as usize, *offsets.get(row + 1)? as usize);
                std::str::from_utf8(data.get(a..b)?).ok()
            }
            Values::Strs(v) => v.get(row).copied(),
            Values::Dict { values, .. } => {
                let code = self.code(row)?;
                values.valid(code).then(|| values.text(code)).flatten()
            }
            Values::Any(v) => match v.get(row) {
                Some(Variable::String(s)) => Some(s.as_ref()),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn equals(&self, row: usize, k: &Variable, context: &EvaluationContext) -> bool {
        if self.foreign() {
            return self
                .foreign_cell(row)
                .map_or(matches!(k, Variable::Null), |cell| {
                    cell.equals(row, k, context)
                });
        }
        if matches!(k, Variable::Null) {
            return self.null(row);
        }
        if !self.valid(row) {
            return false;
        }
        match (self.values, k) {
            (
                Values::Dec(_) | Values::Scaled { .. } | Values::I64(_) | Values::F64(_),
                Variable::Number(n),
            ) => self
                .number(row)
                .is_some_and(|m| crate::lane::ops::Ops::same_number(&m, n)),
            (Values::Bool { .. }, Variable::Bool(b)) => self.boolean(row) == Some(*b),
            (
                Values::Utf8 { .. }
                | Values::Text { .. }
                | Values::LargeUtf8 { .. }
                | Values::Strs(_),
                Variable::String(s),
            ) => self.bytes(row) == Some(s.as_bytes()),
            (Values::Any(v), k) => v
                .get(row)
                .is_some_and(|v| crate::lane::ops::Ops::equal(v, k, context)),
            (Values::Dict { values, .. }, k) => self
                .code(row)
                .is_some_and(|code| values.equals(code, k, context)),
            (Values::List { .. }, _) => false,
            (Values::Date(dates), Variable::Dynamic(other)) => {
                other.as_date().is_some_and(|other| {
                    dates
                        .get(row)
                        .is_some_and(|date| crate::lane::date::Date(*date) == other)
                })
            }
            (Values::Date(dates), value @ Variable::String(_)) => dates
                .get(row)
                .is_some_and(|date| crate::lane::date::Date(*date).matches(value, context)),
            (Values::Date(_), _) => false,
            _ => false,
        }
    }

    pub(crate) fn date(&self, row: usize) -> Option<crate::lane::date::Date> {
        // Only native dates and dynamic cells can contain a date handle.
        if !self.visible(row) {
            return None;
        }
        let dynamic = |value: &Variable| match value {
            Variable::Dynamic(dynamic) => dynamic.as_date(),
            _ => None,
        };
        match self.values {
            Values::Date(dates) => dates.get(row).map(|date| crate::lane::date::Date(*date)),
            Values::Any(values) => values.get(row).and_then(dynamic),
            Values::Dict {
                values: Dictionary::Any(values),
                ..
            } => values.get(self.code(row)?).and_then(dynamic),
            _ => None,
        }
    }

    pub fn borrowed(&self, row: usize) -> Option<&'a Variable> {
        if !self.visible(row) {
            return None;
        }
        match self.values {
            Values::Any(values) => values.get(row),
            Values::Dict {
                values: Dictionary::Any(values),
                ..
            } => values.get(self.code(row)?),
            _ => None,
        }
    }

    pub fn null(&self, row: usize) -> bool {
        if self.foreign() {
            return self.foreign_cell(row).is_none_or(|cell| cell.null(row));
        }
        if !self.valid(row) {
            return true;
        }
        match self.values {
            Values::Dec(_) | Values::Scaled { .. } | Values::I64(_) | Values::F64(_) => {
                self.number(row).is_none()
            }
            Values::Bool { .. } => self.boolean(row).is_none(),
            Values::Any(v) => v.get(row).is_none_or(|v| matches!(v, Variable::Null)),
            Values::Date(dates) => dates.get(row).is_none(),
            Values::Dict { values, .. } => {
                self.code(row).is_none_or(|code| values.column().null(code))
            }
            Values::List { .. } | Values::Struct { .. } => false,
            _ => self.text(row).is_none(),
        }
    }

    pub fn variable(&self, row: usize) -> Variable {
        if self.foreign() {
            return self
                .foreign_cell(row)
                .map_or(Variable::Null, |cell| cell.variable(row));
        }
        if !self.valid(row) {
            return Variable::Null;
        }
        match self.values {
            Values::Dec(_) | Values::Scaled { .. } | Values::I64(_) | Values::F64(_) => {
                self.number(row).map_or(Variable::Null, Variable::Number)
            }
            Values::Bool { .. } => self.boolean(row).map_or(Variable::Null, Variable::Bool),
            Values::Any(v) => v.get(row).cloned().unwrap_or(Variable::Null),
            Values::Date(dates) => dates.get(row).map_or(Variable::Null, |date| {
                crate::lane::date::Date(*date).variable()
            }),
            Values::Dict { values, .. } => self
                .code(row)
                .map_or(Variable::Null, |code| values.variable(code)),
            Values::List { child, .. } => {
                let items = self
                    .range(row)
                    .map(|(a, b)| (a..b).map(|i| child.variable(i)).collect())
                    .unwrap_or_default();
                Variable::from_array(items)
            }
            Values::Struct { fields, .. } => {
                let mut map = zen_types::variable::VariableMap::with_capacity(fields.len());
                for (name, column) in fields {
                    if column.valid(row) {
                        map.insert(zen_types::symbol::Symbol::from(*name), column.variable(row));
                    }
                }
                Variable::from_object(map)
            }
            _ => self
                .text(row)
                .map_or(Variable::Null, |s| Variable::String(s.into())),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Columns<'a> {
    pub rows: usize,
    columns: Vec<(&'a str, Column<'a>)>,
    base: &'a [(&'a str, Column<'a>)],
}

impl<'a> std::ops::Index<usize> for Columns<'a> {
    type Output = (&'a str, Column<'a>);

    fn index(&self, index: usize) -> &Self::Output {
        match index.checked_sub(self.base.len()) {
            Some(at) => &self.columns[at],
            None => &self.base[index],
        }
    }
}

impl<'a> Columns<'a> {
    /// Borrow a range of a dense physical layout. Dictionary keys are
    /// local to the window. The dictionary and string payloads stay shared.
    /// Struct and list descriptors have their own child coordinates and
    /// stay on the segmented execution path.
    pub fn window(&self, rows: std::ops::Range<usize>) -> Option<Self> {
        if rows.start > rows.end || rows.end > self.rows {
            return None;
        }
        let mut result = Self::with_capacity(rows.len(), self.len());
        let a = rows.start;
        let b = rows.end;
        for &(name, column) in self.iter() {
            use Values::*;
            let column = column.resolved();
            if column.len() < b {
                return None;
            }
            let validity = match column.validity {
                Some((bits, offset)) => Some((bits, offset.checked_add(a)?)),
                None => None,
            };
            let values = match column.values {
                Dec(v) => Dec(&v[a..b]),
                I64(v) => I64(&v[a..b]),
                F64(v) => F64(&v[a..b]),
                Date(v) => Date(&v[a..b]),
                Scaled { mant, scale } => Scaled {
                    mant: &mant[a..b],
                    scale: scale.get(a..b)?,
                },
                Bool { bits, offset } => Bool {
                    bits: &bits[..(offset + b).div_ceil(64)],
                    offset: offset + a,
                },
                Utf8 { offsets, data } => Utf8 {
                    offsets: offsets.get(a..=b)?,
                    data,
                },
                LargeUtf8 { offsets, data } => LargeUtf8 {
                    offsets: offsets.get(a..=b)?,
                    data,
                },
                Text { offsets, data } => Text {
                    offsets: offsets.get(a..=b)?,
                    data,
                },
                Strs(v) => Strs(&v[a..b]),
                Dict { keys, values } => Dict {
                    keys: &keys[a..b],
                    values,
                },
                Any(v) => Any(&v[a..b]),
                List { .. } | Struct { .. } | Decimal128(_) | Temporal(_) | Float64(_) => {
                    return None
                }
            };
            result.columns.push((name, Column { values, validity }));
        }
        Some(result)
    }

    pub fn new(rows: usize) -> Self {
        Self::with_capacity(rows, 0)
    }

    /// Borrow resolved descriptors for this invocation only. The caller
    /// owns both the descriptor slice and the underlying payloads.
    #[doc(hidden)]
    pub fn borrowed(rows: usize, base: &'a [(&'a str, Column<'a>)]) -> Self {
        Self {
            rows,
            columns: Vec::new(),
            base,
        }
    }

    pub fn with_capacity(rows: usize, capacity: usize) -> Self {
        Self {
            rows,
            columns: Vec::with_capacity(capacity),
            base: &[],
        }
    }

    pub fn over(&'a self) -> Self {
        match self.base.is_empty() {
            true => Self::borrowed(self.rows, &self.columns),
            false => Self {
                rows: self.rows,
                columns: self.columns.clone(),
                base: self.base,
            },
        }
    }

    pub fn len(&self) -> usize {
        self.base.len() + self.columns.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, index: usize) -> Option<&(&'a str, Column<'a>)> {
        (index < self.len()).then(|| &self[index])
    }

    pub fn iter(&self) -> impl Iterator<Item = &(&'a str, Column<'a>)> {
        self.base.iter().chain(&self.columns)
    }

    pub fn column(mut self, path: &'a str, column: Column<'a>) -> Self {
        self.columns.push((path, column.resolved()));
        self
    }

    pub fn deferred(mut self, path: &'a str, column: Column<'a>) -> Self {
        self.columns.push((path, column));
        self
    }

    pub fn resolved(&self) -> Option<Columns<'a>> {
        self.iter()
            .any(|(_, column)| column.foreign())
            .then(|| Columns {
                rows: self.rows,
                columns: self
                    .iter()
                    .map(|(path, column)| (*path, column.resolved()))
                    .collect(),
                base: &[],
            })
    }

    pub fn find(&self, path: &str) -> Option<usize> {
        match self.columns.iter().rposition(|(p, _)| *p == path) {
            Some(at) => Some(self.base.len() + at),
            None => self.base.iter().rposition(|(p, _)| *p == path),
        }
    }

    pub fn bind(&self, path: &str) -> Binding {
        let covered = self.iter().any(|(p, _)| DotPath::nested(p, path));
        match (covered, self.find(path)) {
            (true, _) => Binding::Row,
            (false, Some(i)) => Binding::Column(i),
            (false, None) => Binding::Absent,
        }
    }

    pub fn row_of(&self, roots: &[std::sync::Arc<str>], row: usize) -> Variable {
        let object = Variable::empty_object();
        for (path, column) in self.iter() {
            let wanted = roots.iter().any(|root| {
                path.strip_prefix(root.as_ref())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
            });
            if !wanted {
                continue;
            }
            if !column.valid(row) {
                continue;
            }
            let nested = matches!(column.values, Values::Any(_))
                && self.iter().any(|(other, _)| DotPath::under(other, path));
            let value = match nested {
                true => column.variable(row).depth_clone(usize::MAX),
                false => column.variable(row),
            };
            object.dot_insert(path, value);
        }
        object
    }

    pub fn row(&self, row: usize) -> Variable {
        let object = Variable::empty_object();
        for (path, column) in self.iter() {
            if !column.valid(row) {
                continue;
            }
            let value = match column.values {
                Values::Any(_) => column.variable(row).depth_clone(usize::MAX),
                _ => column.variable(row),
            };
            object.dot_insert(path, value);
        }
        object
    }
}

pub(crate) enum Texts<'a> {
    Utf8(&'a str, &'a [i32], usize),
    Large(&'a str, &'a [i64], usize),
    Strs(&'a [&'a str]),
}

impl<'a> Texts<'a> {
    #[inline]
    pub(crate) fn each_bytes<M: LaneSet>(&self, lanes: M, mut f: impl FnMut(usize, &'a [u8])) {
        match self {
            Texts::Utf8(block, offsets, first) => {
                let block = block.as_bytes();
                for lane in Lanes::of(lanes) {
                    let range = offsets
                        .get(lane)
                        .zip(offsets.get(lane + 1))
                        .and_then(|(a, b)| {
                            (*a as usize)
                                .checked_sub(*first)
                                .zip((*b as usize).checked_sub(*first))
                        });
                    if let Some(x) = range.and_then(|(a, b)| block.get(a..b)) {
                        f(lane, x);
                    }
                }
            }
            Texts::Large(block, offsets, first) => {
                let block = block.as_bytes();
                for lane in Lanes::of(lanes) {
                    let range = offsets
                        .get(lane)
                        .zip(offsets.get(lane + 1))
                        .and_then(|(a, b)| {
                            (*a as usize)
                                .checked_sub(*first)
                                .zip((*b as usize).checked_sub(*first))
                        });
                    if let Some(x) = range.and_then(|(a, b)| block.get(a..b)) {
                        f(lane, x);
                    }
                }
            }
            Texts::Strs(v) => {
                for lane in Lanes::of(lanes) {
                    if let Some(x) = v.get(lane) {
                        f(lane, x.as_bytes());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod float_tests {
    use super::Column;
    use rust_decimal::prelude::FromPrimitive;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    #[test]
    fn stack_formatting_matches_heap_formatting() {
        let mut state = 0xBB67AE8584CAA73Bu64;
        for i in 0..300_000u64 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let f = match i % 4 {
                0 => f64::from_bits(state),
                1 => (state % 10_000_000) as f64 / 100.0,
                2 => (state as i64 as f64) * 1e-30,
                _ => f64::from_bits(state % 0x0010_0000_0000_0000),
            };
            let expected = f
                .is_finite()
                .then(|| {
                    Decimal::from_str(&format!("{f}"))
                        .ok()
                        .or_else(|| Decimal::from_f64(f))
                })
                .flatten();
            let got = Column::float(f);
            assert_eq!(
                got.map(|d| d.serialize()),
                expected.map(|d| d.serialize()),
                "{f:e}"
            );
        }
    }
}
