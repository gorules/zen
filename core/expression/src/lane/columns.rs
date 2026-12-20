use crate::compiler::FetchFastTarget;
use crate::context::EvaluationContext;
use crate::lane::date::DynamicVariableExt;
use crate::lane::foreign::{Decimal128, Float, Float64, Temporal};
use crate::lane::mask::{LaneSet, Lanes};
use crate::lane::ops::{Ops, Subscript};
use crate::lane::program::{Binding, Kind};
use crate::lane::{Bits, LengthInput, LengthView};
use crate::variable::Variable;
use chrono::DateTime;
use chrono_tz::Tz;
use rust_decimal::Decimal;
use std::cell::OnceCell;
use std::sync::Arc;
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

// A projected read can precede a masked whole read. Keep just the
// reached paths until the receiver itself is needed. Construct it with
// those same children, without ever editing a caller-owned Any value.
#[derive(Default)]
pub(super) enum Receiver {
    #[default]
    Empty,
    Fields(ahash::HashMap<Arc<str>, Self>),
    Items(ahash::HashMap<usize, Self>),
    Whole(Variable),
}

impl Receiver {
    pub(super) fn item(
        &mut self,
        index: usize,
        fields: &[FetchFastTarget],
        column: &Column,
        at: usize,
    ) -> Variable {
        if matches!(self, Self::Empty) {
            *self = Self::Items(Default::default());
        }
        match self {
            Self::Whole(Variable::Array(values)) => {
                let value = values
                    .borrow()
                    .get(index)
                    .cloned()
                    .unwrap_or(Variable::Null);
                fields.iter().fold(value, crate::lane::ops::Ops::member)
            }
            Self::Items(items) => items.entry(index).or_default().read(fields, column, at),
            _ => Variable::Null,
        }
    }

    pub(super) fn read(
        &mut self,
        path: &[FetchFastTarget],
        column: &Column,
        at: usize,
    ) -> Variable {
        let here = match self.descend(path) {
            Ok(here) => here,
            Err(value) => return value,
        };
        let value = column.materialize(at, Some(here));
        *here = Self::Whole(value.clone());
        value
    }

    fn descend(&mut self, path: &[FetchFastTarget]) -> Result<&mut Self, Variable> {
        let mut here = self;
        for (i, step) in path.iter().enumerate() {
            if let Self::Whole(value) = here {
                return Err(path[i..].iter().fold(value.clone(), Ops::member));
            }
            here = match step {
                FetchFastTarget::String(key) => {
                    if matches!(here, Self::Empty) {
                        *here = Self::Fields(Default::default());
                    }
                    let Self::Fields(fields) = here else {
                        return Err(Variable::Null);
                    };
                    fields.entry(key.clone()).or_default()
                }
                FetchFastTarget::Number(index) => {
                    if matches!(here, Self::Empty) {
                        *here = Self::Items(Default::default());
                    }
                    let Self::Items(items) = here else {
                        return Err(Variable::Null);
                    };
                    items.entry(*index as usize).or_default()
                }
                _ => unreachable!("linked member suffix"),
            };
        }
        if let Self::Whole(value) = here {
            return Err(value.clone());
        }
        Ok(here)
    }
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

    pub(super) fn item_descriptor(&self) -> Option<&'a Column<'a>> {
        match self.values {
            Values::List {
                child: Dictionary::Column(child),
                ..
            } => Some(child),
            Values::Dict {
                values: Dictionary::Column(list),
                ..
            } => list.item_descriptor(),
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

    // Lists and dictionary indirections can be nested in either order.
    // The underlying descriptor is independent of offsets, keys and masks.
    pub(super) fn record_fields(&self) -> Option<&'a [(&'a str, Column<'a>)]> {
        let mut values = self.values;
        loop {
            match values {
                Values::List {
                    child: Dictionary::Column(child),
                    ..
                }
                | Values::Dict {
                    values: Dictionary::Column(child),
                    ..
                } => values = child.values,
                Values::Struct { fields, .. } => return Some(fields),
                _ => return None,
            }
        }
    }

    // A struct row inserts only live fields, in declaration order.
    // A fixed ordinal cannot represent two independently masked writers.
    fn layered(fields: &'a [(&'a str, Column<'a>)]) -> bool {
        let mut pending = smallvec::SmallVec::<[_; 8]>::new();
        let mut visited = ahash::HashSet::default();
        pending.push(fields);
        while let Some(fields) = pending.pop() {
            let repeated = if fields.len() <= 8 {
                fields
                    .iter()
                    .enumerate()
                    .any(|(i, (name, _))| fields[..i].iter().any(|(earlier, _)| earlier == name))
            } else {
                let mut names = ahash::HashSet::default();
                fields.iter().any(|(name, _)| !names.insert(*name))
            };
            if repeated {
                return true;
            }
            for (_, field) in fields {
                if let Some(child) = field.record_fields() {
                    if visited.insert((child.as_ptr(), child.len())) {
                        pending.push(child);
                    }
                }
            }
        }
        false
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn number(&self, row: usize) -> Option<Decimal> {
        match self.values {
            Values::Decimal128(_) | Values::Float64(_) => self.foreign_cell(row)?.number(row),
            Values::Dec(v) => v.get(row).copied(),
            Values::Scaled { mant, scale } => Some(crate::lane::Scaled::decimal(
                *mant.get(row)?,
                *scale.get(row)?,
            )),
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
            Values::Scaled { mant, scale } => crate::lane::Scaled::at(mant, scale, row),
            Values::I64(v) => Some((*v.get(row)?, 0)),
            Values::Dec(v) => crate::lane::Scaled::parts(v.get(row)?),
            Values::Dict {
                keys,
                values: Dictionary::Scaled { mant, scale, valid },
            } => {
                let code = usize::try_from(*keys.get(row)?).ok()?;
                if valid.is_some_and(|bits| !Bits::get(bits, code)) {
                    return None;
                }
                crate::lane::Scaled::at(mant, scale, code)
            }
            _ => None,
        }
    }

    pub fn scaled(&self, row: usize) -> Option<(i128, u32)> {
        match self.values {
            Values::Decimal128(_) | Values::Float64(_) => self.foreign_cell(row)?.scaled(row),
            Values::Scaled { mant, scale } => {
                let (m, s) = crate::lane::Scaled::at(mant, scale, row)?;
                Some((i128::from(m), u32::from(s)))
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

    pub(super) fn native_receiver(&self) -> bool {
        match self.values {
            Values::List { .. } | Values::Struct { .. } => true,
            Values::Dict {
                values: Dictionary::Column(child),
                ..
            } => child.native_receiver(),
            _ => false,
        }
    }

    pub fn variable(&self, row: usize) -> Variable {
        self.materialize(row, None)
    }

    pub(super) fn materialize(&self, row: usize, prior: Option<&Receiver>) -> Variable {
        if let Some(Receiver::Whole(value)) = prior {
            return value.clone();
        }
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
            Values::Dict { values, .. } => self.code(row).map_or(Variable::Null, |code| {
                values.column().materialize(code, prior)
            }),
            Values::List { child, .. } => {
                let (a, b) = self.range(row).unwrap_or_default();
                let items = match prior {
                    Some(Receiver::Items(items)) => (a..b)
                        .map(|i| child.column().materialize(i, items.get(&(i - a))))
                        .collect(),
                    _ => (a..b).map(|i| child.variable(i)).collect(),
                };
                Variable::from_array(items)
            }
            Values::Struct { fields, .. } => {
                let mut map = zen_types::variable::VariableMap::with_capacity(fields.len());
                for (name, column) in fields {
                    if column.valid(row) {
                        let prior = match prior {
                            Some(Receiver::Fields(fields)) => fields.get(*name),
                            _ => None,
                        };
                        map.insert(
                            zen_types::symbol::Symbol::from(*name),
                            column.materialize(row, prior),
                        );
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

// A requested leaf needs its whole value. On the way to that leaf only
// selected struct members can contribute. Resolve the writers once in
// descriptor order; their masks and dictionary codes remain row-local.
#[derive(Clone)]
pub(super) struct RowValue<'a> {
    column: &'a Column<'a>,
    read: MemberRead<'a>,
}

#[derive(Clone)]
enum MemberRead<'a> {
    // A subscript may have its own prebound path inside the list child.
    Whole(Option<Box<RowValue<'a>>>),
    Opaque,
    Dictionary(Box<RowValue<'a>>),
    Members(Box<[(&'a str, RowValue<'a>)]>),
}

#[derive(Clone, Copy)]
enum MemberPath<'a> {
    Dotted(&'a str),
    Literal(&'a [FetchFastTarget]),
}

impl<'a> MemberPath<'a> {
    fn split(self) -> (&'a str, Option<Self>) {
        match self {
            Self::Dotted(path) => match path.split_once('.') {
                Some((head, tail)) => (head, Some(Self::Dotted(tail))),
                None => (path, None),
            },
            Self::Literal([FetchFastTarget::String(head), tail @ ..]) => {
                (head, (!tail.is_empty()).then_some(Self::Literal(tail)))
            }
            Self::Literal(_) => unreachable!("linked member suffix"),
        }
    }
}

impl<'a> RowValue<'a> {
    fn whole(column: &'a Column<'a>) -> Self {
        Self {
            column,
            read: MemberRead::Whole(None),
        }
    }

    // Sampling may traverse a record, but must not decode an entire
    // structural value just to infer a scalar kind. Array hints use
    // their child descriptors in column_hint.
    pub(super) fn sample(
        column: &'a Column<'a>,
        tail: Option<&str>,
    ) -> Option<(Self, &'a Column<'a>, usize)> {
        let read = match tail {
            None => Self::whole(column),
            Some(path) => Self::project(column, &[MemberPath::Dotted(path)]),
        };
        let mut target = &read;
        let mut depth = 0;
        loop {
            target = match &target.read {
                MemberRead::Dictionary(child) => child,
                MemberRead::Members(fields) => {
                    let [(_, child)] = fields.as_ref() else {
                        return None;
                    };
                    depth += 1;
                    child
                }
                MemberRead::Whole(_) | MemberRead::Opaque => {
                    let source = target.column;
                    return Some((read, source, depth));
                }
            };
        }
    }

    pub(super) fn sample_value(&self, row: usize) -> Variable {
        self.target(row)
            .map_or(Variable::Null, |(read, at, _)| read.column.variable(at))
    }

    fn writer(name: &str, column: &'a Column<'a>, paths: &[&str]) -> Option<Self> {
        let mut tails = smallvec::SmallVec::<[MemberPath<'_>; 4]>::new();
        for path in paths {
            if DotPath::within(name, path) {
                return Some(Self::whole(column));
            }
            if let Some(tail) = DotPath::tail(path, name) {
                tails.push(MemberPath::Dotted(tail));
            }
        }
        (!tails.is_empty()).then(|| Self::project(column, &tails))
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn project(column: &'a Column<'a>, paths: &[MemberPath<'_>]) -> Self {
        // A numeric suffix addresses one element of this value. Bind its
        // child just as for the first subscript, keeping offsets row-local.
        if let [MemberPath::Literal([FetchFastTarget::Number(_), tail @ ..])] = paths {
            let mut input = Self::whole(column);
            input.bind_item(tail, false);
            return input;
        }
        let read = match column.values {
            Values::Dict {
                values: Dictionary::Column(child),
                ..
            } => MemberRead::Dictionary(Box::new(Self::project(child, paths))),
            Values::Struct { fields, .. } => {
                let members = fields
                    .iter()
                    .filter_map(|(name, field)| {
                        let mut tails = smallvec::SmallVec::<[MemberPath<'_>; 4]>::new();
                        for &path in paths {
                            let (head, tail) = path.split();
                            if head != *name
                                || matches!(path, MemberPath::Dotted(_)) && !DotPath::plain(name)
                            {
                                continue;
                            }
                            let Some(tail) = tail else {
                                return Some((*name, Self::whole(field)));
                            };
                            tails.push(tail);
                        }
                        (!tails.is_empty()).then(|| (*name, Self::project(field, &tails)))
                    })
                    .collect();
                MemberRead::Members(members)
            }
            _ => MemberRead::Opaque,
        };
        Self { column, read }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn variable(&self, row: usize) -> Variable {
        match &self.read {
            MemberRead::Whole(_) | MemberRead::Opaque => self.column.variable(row),
            MemberRead::Dictionary(child) => self
                .column
                .code(row)
                .filter(|&code| child.column.valid(code))
                .map_or(Variable::Null, |code| child.variable(code)),
            MemberRead::Members(members) => {
                let mut map = zen_types::variable::VariableMap::with_capacity(members.len());
                for (name, member) in members.iter() {
                    if member.column.valid(row) {
                        map.insert(zen_types::symbol::Symbol::from(*name), member.variable(row));
                    }
                }
                Variable::from_object(map)
            }
        }
    }

    // Only for a single requested path. At each level prefer the last
    // live writer. A null dictionary target still replaces earlier values.
    fn target(&self, mut row: usize) -> Option<(&Self, usize, usize)> {
        let mut current = self;
        let mut depth = 0;
        loop {
            if !current.column.valid(row) {
                return None;
            }
            current = match &current.read {
                MemberRead::Whole(_) | MemberRead::Opaque => return Some((current, row, depth)),
                MemberRead::Dictionary(child) => {
                    row = current.column.code(row)?;
                    child
                }
                MemberRead::Members(fields) => {
                    let (_, child) = fields.iter().rev().find(|(_, c)| c.column.valid(row))?;
                    depth += 1;
                    child
                }
            };
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn lists(&self) -> bool {
        match &self.read {
            MemberRead::Whole(_) => self.column.items().is_some(),
            MemberRead::Opaque => false,
            MemberRead::Dictionary(child) => child.lists(),
            MemberRead::Members(fields) => fields.iter().all(|(_, c)| c.lists()),
        }
    }

    fn native_receiver(&self) -> bool {
        match &self.read {
            MemberRead::Whole(_) => self.column.native_receiver(),
            MemberRead::Opaque => false,
            MemberRead::Dictionary(child) => child.native_receiver(),
            MemberRead::Members(fields) => fields.iter().any(|(_, field)| field.native_receiver()),
        }
    }

    fn bind_item(&mut self, fields: &[FetchFastTarget], unique: bool) {
        match &mut self.read {
            MemberRead::Whole(item) => {
                if let Some(child) = self.column.item_descriptor() {
                    let path = match (unique, child.values, fields) {
                        (_, _, []) => Self::whole(child),
                        (true, Values::Struct { fields, .. }, [FetchFastTarget::String(key)]) => {
                            let member = fields
                                .iter()
                                .find(|(name, _)| *name == key.as_ref())
                                .map(|(name, field)| (*name, Self::whole(field)));
                            Self {
                                column: child,
                                read: MemberRead::Members(member.into_iter().collect()),
                            }
                        }
                        _ => Self::project(child, &[MemberPath::Literal(fields)]),
                    };
                    *item = Some(Box::new(path));
                }
            }
            MemberRead::Opaque => {}
            MemberRead::Dictionary(child) => child.bind_item(fields, unique),
            MemberRead::Members(members) => {
                for (_, child) in members {
                    child.bind_item(fields, unique);
                }
            }
        }
    }

    fn resolve(&self, row: usize, path: &[FetchFastTarget]) -> Result<(&Self, usize), Variable> {
        let mut next = self;
        let mut row = row;
        let mut path = path;
        loop {
            let (target, at, depth) = next.target(row).ok_or(Variable::Null)?;
            // A dotted length projection carries no literal suffix.
            if depth >= path.len() {
                return Ok((target, at));
            }
            path = &path[depth..];
            let step = &path[0];
            if let FetchFastTarget::Number(index) = step {
                if let Some((start, end)) = target.column.list_range(at) {
                    row = start
                        .checked_add(*index as usize)
                        .filter(|&i| i < end)
                        .ok_or(Variable::Null)?;
                    path = &path[1..];
                    if let MemberRead::Whole(Some(item)) = &target.read {
                        next = item;
                        continue;
                    }
                    // Inline dictionaries have no further native descriptors.
                    let child = target.column.items().expect("list range");
                    return Err(path.iter().fold(child.variable(row), Ops::member));
                }
                if target.column.native_receiver() {
                    return Err(Variable::Null);
                }
            } else if !matches!(
                target.column.values,
                Values::Any(_)
                    | Values::Dict {
                        values: Dictionary::Any(_),
                        ..
                    }
            ) {
                return Err(Variable::Null);
            }
            // Keep textual, date and dynamic receiver semantics in Lane.
            return Err(path.iter().fold(target.column.variable(at), Ops::member));
        }
    }
}

#[derive(Default)]
pub(super) struct RowPaths<'a> {
    pub fields: smallvec::SmallVec<[&'a str; 4]>,
    pub literals: smallvec::SmallVec<[&'a str; 4]>,
}

impl RowPaths<'_> {
    pub(super) fn is_empty(&self) -> bool {
        self.fields.is_empty() && self.literals.is_empty()
    }
}

// An absent writer leaves its predecessor visible. A present null,
// including a null dictionary target, wins without reading a predecessor.
#[derive(Clone, Default)]
pub(super) struct LiteralWriters<'a> {
    // Keep the common single writer inline. These fields are covariant
    // so a binding can be lent to a shorter-lived execution block.
    first: Option<RowValue<'a>>,
    rest: Vec<RowValue<'a>>,
    item: Option<Arc<[FetchFastTarget]>>,
    targets: Arc<[crate::lane::Reg]>,
}

impl<'a> LiteralWriters<'a> {
    fn push(&mut self, read: RowValue<'a>) {
        if self.first.is_none() {
            self.first = Some(read);
        } else {
            self.rest.push(read);
        }
    }

    fn iter(&self) -> impl DoubleEndedIterator<Item = &RowValue<'a>> {
        self.first.iter().chain(&self.rest)
    }

    fn winner(&self, row: usize) -> Option<&RowValue<'a>> {
        self.iter().rev().find(|read| read.column.valid(row))
    }
}

// A literal receiver has only exact writers. Choose the receiver
// before following its members, including through dictionary codes.
#[derive(Clone)]
pub(super) enum MemberInput<'a> {
    // A unique struct member keeps the direct vector kernels. Absence
    // is a resolved binding too.
    Field(Option<&'a Column<'a>>),
    Member(RowValue<'a>),
    Literal(LiteralWriters<'a>, Option<Arc<[FetchFastTarget]>>),
}

impl<'a> MemberInput<'a> {
    pub(super) fn projected(
        columns: impl Iterator<Item = &'a Column<'a>>,
        suffix: &Arc<[FetchFastTarget]>,
    ) -> Self {
        let mut writers = LiteralWriters::default();
        for column in columns {
            writers.push(RowValue::project(column, &[MemberPath::Literal(suffix)]));
        }
        Self::Literal(writers, Some(suffix.clone()))
    }

    pub(super) fn whole(column: &'a Column<'a>) -> Self {
        let mut input = LiteralWriters::default();
        input.push(RowValue::whole(column));
        Self::Literal(input, None)
    }

    fn resolve(&self, row: usize) -> Result<(&RowValue<'a>, usize), Variable> {
        let input = match self {
            Self::Field(_) => unreachable!("direct item field"),
            Self::Member(read) => read,
            Self::Literal(writers, _) => writers.winner(row).ok_or(Variable::Null)?,
        };
        input.resolve(row, self.suffix())
    }

    pub(super) fn read<T>(
        &self,
        row: usize,
        direct: impl FnOnce(&Column, usize) -> T,
        dynamic: impl FnOnce(Variable) -> T,
    ) -> T {
        match self.resolve(row) {
            Ok((target, at)) => direct(target.column, at),
            Err(value) => dynamic(value),
        }
    }

    pub(super) fn bind_item(&mut self, fields: &Arc<[FetchFastTarget]>, unique: bool) {
        let Self::Literal(writers, _) = self else {
            unreachable!("value input")
        };
        if !fields.is_empty() {
            for read in writers.first.iter_mut().chain(&mut writers.rest) {
                read.bind_item(fields, unique);
            }
        }
        writers.item = Some(fields.clone());
    }

    pub(super) fn item_fields(&self) -> Option<&[FetchFastTarget]> {
        let Self::Literal(writers, _) = self else {
            return None;
        };
        writers.item.as_deref()
    }

    pub(super) fn bind_targets(&mut self, targets: &Arc<[crate::lane::Reg]>) {
        let Self::Literal(writers, _) = self else {
            unreachable!("value input")
        };
        writers.targets = targets.clone();
    }

    pub(super) fn targets(&self) -> &[crate::lane::Reg] {
        let Self::Literal(writers, _) = self else {
            return &[];
        };
        &writers.targets
    }

    pub(super) fn indexed(
        &self,
        row: usize,
        subscript: Subscript,
        fields: &[FetchFastTarget],
        receiver: Option<&mut Receiver>,
    ) -> Result<Variable, crate::vm::VMError> {
        let project = |value| fields.iter().fold(value, Ops::member);
        let (source, at) = match self.resolve(row) {
            Ok(target) => target,
            Err(value) => return subscript.fetch(value).map(project),
        };
        let Some(child) = source.column.items() else {
            let value = match receiver {
                Some(root) if source.column.native_receiver() => {
                    root.read(self.suffix(), source.column, at)
                }
                _ => source.column.variable(at),
            };
            return subscript.fetch(value).map(project);
        };
        subscript.item(source.column.list_range(at), |start, item| {
            let (field, row) = match &source.read {
                MemberRead::Whole(Some(path)) => match path.resolve(item, fields) {
                    Ok((target, row)) => (target.column, row),
                    Err(value) => return value,
                },
                _ if !fields.is_empty() => return project(child.variable(item)),
                _ => (&child, item),
            };
            if let Some(root) = receiver.filter(|_| field.native_receiver()) {
                let index = item - start;
                return match root.descend(self.suffix()) {
                    Ok(list) => list.item(index, fields, field, row),
                    Err(Variable::Array(list)) => {
                        project(list.borrow().get(index).cloned().unwrap_or(Variable::Null))
                    }
                    Err(_) => Variable::Null,
                };
            }
            field.variable(row)
        })
    }

    pub(super) fn variable(&self, row: usize) -> Variable {
        self.read(
            row,
            |column, at| column.variable(at),
            std::convert::identity,
        )
    }

    pub(super) fn native_receiver(&self) -> bool {
        match self {
            Self::Field(field) => field.is_some_and(Column::native_receiver),
            Self::Member(read) => read.native_receiver(),
            Self::Literal(writers, _) => writers.iter().any(RowValue::native_receiver),
        }
    }

    pub(super) fn suffix(&self) -> &[FetchFastTarget] {
        match self {
            Self::Literal(_, Some(path)) => path.as_ref(),
            _ => &[],
        }
    }

    pub(super) fn shared(&self, row: usize, receiver: &mut Receiver) -> Variable {
        self.read(
            row,
            |column, at| {
                if column.native_receiver() {
                    receiver.read(self.suffix(), column, at)
                } else {
                    column.variable(at)
                }
            },
            std::convert::identity,
        )
    }
}

impl LengthView for MemberInput<'_> {
    fn length_input(&self, row: usize) -> LengthInput {
        self.read(
            row,
            |column, at| {
                if let Some((a, b)) = column.list_range(at) {
                    return LengthInput::Items(b - a);
                }
                if matches!(column.values, Values::Struct { .. }) {
                    return LengthInput::Object;
                }
                LengthInput::Scalar(column.variable(at))
            },
            LengthInput::Scalar,
        )
    }
}

#[derive(Debug, Clone, Default)]
pub struct Columns<'a> {
    pub rows: usize,
    columns: Vec<(&'a str, Column<'a>)>,
    base: &'a [(&'a str, Column<'a>)],
    // The public binder checks only requested roots. Linked sites with
    // their own layout proof never populate this cache.
    layered: OnceCell<Box<[OnceCell<bool>]>>,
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
            layered: OnceCell::new(),
        }
    }

    pub fn with_capacity(rows: usize, capacity: usize) -> Self {
        Self {
            rows,
            columns: Vec::with_capacity(capacity),
            base: &[],
            layered: OnceCell::new(),
        }
    }

    pub fn over(&'a self) -> Self {
        match self.base.is_empty() {
            true => Self::borrowed(self.rows, &self.columns),
            false => Self {
                rows: self.rows,
                columns: self.columns.clone(),
                base: self.base,
                layered: OnceCell::new(),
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

    pub fn column(self, path: &'a str, column: Column<'a>) -> Self {
        self.deferred(path, column.resolved())
    }

    pub fn deferred(mut self, path: &'a str, column: Column<'a>) -> Self {
        self.layered.take();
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
                layered: OnceCell::new(),
            })
    }

    pub fn find(&self, path: &str) -> Option<usize> {
        match self.columns.iter().rposition(|(p, _)| *p == path) {
            Some(at) => Some(self.base.len() + at),
            None => self.base.iter().rposition(|(p, _)| *p == path),
        }
    }

    pub fn bind(&self, path: &str) -> Binding {
        self.bind_input(path, false)
    }

    pub(super) fn layered_at(&self, index: usize) -> bool {
        let Some(fields) = self[index].1.record_fields() else {
            return false;
        };
        let slots = self
            .layered
            .get_or_init(|| (0..self.len()).map(|_| OnceCell::new()).collect());
        *slots[index].get_or_init(|| Column::layered(fields))
    }

    pub(super) fn bind_input(&self, path: &str, length: bool) -> Binding {
        // A standalone binder has no linked item projections. Keep its
        // conservative answer, including for specialization hints.
        match self.bind_site(path, length, false, false, |_, _| Binding::Row) {
            Binding::Column(i) if !length && self.layered_at(i) => Binding::Row,
            binding => binding,
        }
    }

    pub(super) fn bind_member<'b>(
        &'b self,
        path: &str,
        suffix: &Arc<[FetchFastTarget]>,
    ) -> Option<(usize, MemberInput<'b>)> {
        let mut slot = None;
        let writers = self
            .iter()
            .enumerate()
            .filter_map(|(index, (name, column))| {
                if *name != path {
                    return None;
                }
                slot = Some(index);
                Some(column)
            });
        let input = MemberInput::projected(writers, suffix);
        Some((slot?, input))
    }

    pub(super) fn bind_site<'b>(
        &'b self,
        path: &str,
        length: bool,
        literal: bool,
        direct: bool,
        member: impl FnOnce(usize, MemberInput<'b>) -> Binding,
    ) -> Binding {
        let mut found = None;
        let mut lists = LiteralWriters::default();
        for (i, (name, _)) in self.iter().enumerate() {
            if *name == path || !literal && (length || direct) && DotPath::under(path, name) {
                if let Some(previous) = found.replace(i) {
                    if !(literal && (length || direct)
                        || direct && *name == path && self[previous].0 == path)
                    {
                        return Binding::Row;
                    }
                    lists.push(RowValue::whole(&self[previous].1));
                }
            } else if !literal && DotPath::nested(name, path) {
                return Binding::Row;
            }
        }
        let Some(index) = found else {
            return Binding::Absent;
        };
        let (name, column) = &self[index];
        if lists.first.is_some() {
            lists.push(RowValue::whole(column));
            return if direct || lists.iter().all(RowValue::lists) {
                member(index, MemberInput::Literal(lists, None))
            } else {
                Binding::Row
            };
        }
        if *name != path {
            let Some(tail) = DotPath::tail(path, name) else {
                return Binding::Row;
            };
            if direct {
                if !column.native_receiver() || !tail.split('.').all(DotPath::plain) {
                    return Binding::Row;
                }
                let suffix: Arc<[_]> = tail
                    .split('.')
                    .map(|s| FetchFastTarget::String(Arc::from(s)))
                    .collect();
                let projected = MemberInput::projected(std::iter::once(column), &suffix);
                return member(index, projected);
            }
            let projected = RowValue::project(column, &[MemberPath::Dotted(tail)]);
            return if projected.lists() {
                member(index, MemberInput::Member(projected))
            } else {
                Binding::Row
            };
        }
        // For one exact list the linked reader binds the item writers
        // after scope widening. Competing parent paths still require Row.
        if direct || column.items().is_some() {
            return Binding::Column(index);
        }
        if self.layered_at(index) {
            return Binding::Row;
        }
        Binding::Column(index)
    }

    // Retain every writer that can replace the requested value, set one
    // of its members, or overwrite one of its ancestors. Descriptor order
    // and row validity determine which writers actually contribute.
    pub(super) fn row_reader(
        &self,
        paths: &RowPaths<'_>,
    ) -> impl Fn(usize) -> Variable + use<'_, 'a> {
        let mut fields = smallvec::SmallVec::<[(&str, RowValue<'_>, bool); 4]>::new();
        let mut literals = smallvec::SmallVec::<[(&str, LiteralWriters<'_>); 2]>::new();
        literals.resize_with(paths.literals.len(), || ("", LiteralWriters::default()));
        for (path, column) in self.iter() {
            if let Some(i) = paths.literals.iter().position(|name| name == path) {
                literals[i].0 = path;
                literals[i].1.push(RowValue::whole(column));
            }
            if let Some(read) = RowValue::writer(path, column, &paths.fields) {
                fields.push((*path, read, self.isolate(path, column)));
            }
        }
        move |row| {
            let object = Variable::empty_object();
            for (name, read, isolate) in &fields {
                if read.column.valid(row) {
                    Self::insert(&object, name, read.variable(row), *isolate);
                }
            }
            if !literals.is_empty() {
                let Variable::Object(values) = &object else {
                    unreachable!()
                };
                let mut values = values.borrow_mut();
                for (name, writers) in &literals {
                    if let Some(read) = writers.winner(row) {
                        values.insert_str(name, read.variable(row));
                    }
                }
            }
            object
        }
    }

    fn isolate(&self, path: &str, column: &Column) -> bool {
        matches!(column.values, Values::Any(_))
            && self.iter().any(|(other, _)| DotPath::under(other, path))
    }

    fn insert(object: &Variable, path: &str, value: Variable, isolate: bool) {
        let value = if isolate {
            value.depth_clone(usize::MAX)
        } else {
            value
        };
        // A decoded struct or dictionary may itself contain borrowed
        // Any objects. Detach shared ancestors before a dotted write.
        object.dot_insert_owned(path, value);
    }

    pub fn row_of(&self, roots: &[std::sync::Arc<str>], row: usize) -> Variable {
        let object = Variable::empty_object();
        for (path, column) in self.iter() {
            if roots.iter().any(|root| DotPath::within(path, root)) && column.valid(row) {
                Self::insert(
                    &object,
                    path,
                    column.variable(row),
                    self.isolate(path, column),
                );
            }
        }
        object
    }

    pub fn row(&self, row: usize) -> Variable {
        self.scope_row(row, true)
    }

    // Public row conversion isolates Any. The executor borrows read-only
    // inputs or detaches a writable scope together, preserving aliases.
    pub(super) fn scope_row(&self, row: usize, isolate_any: bool) -> Variable {
        let object = Variable::empty_object();
        for (path, column) in self.iter() {
            if column.valid(row) {
                Self::insert(
                    &object,
                    path,
                    column.variable(row),
                    isolate_any && matches!(column.values, Values::Any(_)),
                );
            }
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
mod layered_labels {
    use super::*;
    use crate::lane::{LaneProgram, LaneRunner, Op, Output};
    use crate::scope::Scope;
    use serde_json::json;

    #[test]
    fn selective_rows_keep_live_ancestors_descendants_and_dynamic_receivers_in_order() {
        let parents: [Variable; 3] = [
            json!({"box":{"n":10}}).into(),
            json!({"box":{"n":20}}).into(),
            json!(false).into(),
        ];
        let boxes: [Variable; 3] = [
            json!({"k":12}).into(),
            json!({"k":22}).into(),
            json!({"k":32}).into(),
        ];
        let columns = Columns::new(3)
            .column("cart.box.n", Column::new(Values::I64(&[1, 2, 3])))
            .column("cart", Column::new(Values::Any(&parents)))
            .column(
                "cart.box",
                Column::with_validity(Values::Any(&boxes), &[2], 0),
            )
            .column(
                "cart.box.n",
                Column::with_validity(Values::I64(&[11, 21, 31]), &[6], 0),
            )
            .column("cart.box.after", Column::new(Values::I64(&[4, 5, 6])))
            .column("cart.boxed", Column::new(Values::I64(&[7, 8, 9])))
            .column("which", Column::new(Values::Strs(&["after", "k", "n"])));
        let reader = columns.row_reader(&RowPaths {
            fields: smallvec::smallvec!["cart.box.n"],
            ..Default::default()
        });
        assert_eq!(reader(0).to_value()["cart"]["box"]["n"], 10);
        assert_eq!(reader(1).to_value()["cart"]["box"]["n"], 21);
        assert_eq!(reader(2).to_value()["cart"], false);
        for i in 0..3 {
            assert!(reader(i).dot("cart.box.after").is_none());
            assert!(reader(i).dot("cart.boxed").is_none());
        }
        // Public row_of remains a downward projection of caller roots.
        assert_eq!(
            columns.row_of(&["cart.box.n".into()], 0).to_value(),
            json!({"cart":{"box":{"n":1}}})
        );
        let context = EvaluationContext::default();
        let mut vector = LaneRunner::new();
        let mut scalar = LaneRunner::new();
        for source in [
            "cart.box.n",
            "cart.box[which]",
            "keys(cart.box ?? {})",
            "cart.box",
            "keys(cart)",
            "$root",
        ] {
            let plain = LaneProgram::standard(source).unwrap();
            for program in [&plain, &plain.specialize_columns(&columns).unwrap()] {
                vector.evaluate_columns(program, &context, &columns, |row, result| {
                    let scope = Scope::new(columns.row(row));
                    let expected = scalar.evaluate_one(&plain, &context, &scope);
                    assert_eq!(result.ok(), expected.ok(), "{source} at {row}");
                });
            }
        }
        assert_eq!(parents[0].to_value(), json!({"box":{"n":10}}));
        assert_eq!(boxes[1].to_value(), json!({"k":22}));
    }

    #[test]
    fn list_length_keeps_competing_paths_and_explicit_selected_scopes() {
        let fields = [
            ("v", Column::new(Values::I64(&[1, 2, 3]))),
            ("v", Column::new(Values::I64(&[7, 8, 9]))),
        ];
        let items = Column::new(Values::Struct {
            fields: &fields,
            len: 3,
        });
        let lists = Column::new(Values::List {
            offsets: &[0, 1, 3],
            child: (&items).into(),
        });
        let program = LaneProgram::standard("len(xs)").unwrap();
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let columns = Columns::new(2).column("xs", lists);
        let over = columns.over().column(
            "xs",
            Column::with_validity(
                Values::List {
                    offsets: &[0, 3, 3],
                    child: (&items).into(),
                },
                &[1],
                0,
            ),
        );
        assert_eq!(over.bind_input("xs", true), Binding::Row);
        runner.evaluate_columns(&program, &context, &over, |i, result| {
            assert_eq!(result.unwrap().to_value(), [3, 2][i]);
        });
        let nested = columns
            .over()
            .column("xs.v", Column::new(Values::I64(&[1, 2])));
        assert_eq!(nested.bind_input("xs", true), Binding::Row);
        let parent = columns.over().column("xs.v.w", lists);
        assert_eq!(parent.bind_input("xs.v.w", true), Binding::Row);

        // A callback that chooses Row lends its own scopes. It may
        // deliberately bind values different from the raw list offsets.
        assert_eq!(columns.bind("xs"), Binding::Row);
        let scopes = [
            Scope::new(json!({"xs":[]}).into()),
            Scope::new(json!({"xs":[1,2,3]}).into()),
        ];
        let pick = [1, 0, 1];
        let mut selected = Vec::new();
        runner.evaluate_bound(
            &program,
            &context,
            &scopes,
            &columns,
            &|key| columns.bind(key),
            Some(&pick),
            |_, value| selected.push(value.unwrap()[0].to_value()),
        );
        assert_eq!(selected, [json!(3), json!(0), json!(3)]);
        let mut outs = Vec::new();
        runner.evaluate_bound_into(
            &program,
            &context,
            &scopes,
            &columns,
            &|key| columns.bind(key),
            Some(&pick),
            &mut outs,
            |_, _, _| panic!(),
        );
        for (i, value) in selected.iter().enumerate() {
            assert_eq!(&outs[0].variable(i).unwrap().unwrap().to_value(), value);
        }
    }

    #[test]
    fn folds_bind_only_unambiguous_roots_across_layout_changes() {
        let fields = [
            (
                "v",
                Column::new(Values::Scaled {
                    mant: &[9, 9],
                    scale: &[29, 29],
                }),
            ),
            ("v", Column::new(Values::I64(&[1, 2]))),
        ];
        let first = Column::new(Values::Struct {
            fields: &fields[..1],
            len: 2,
        });
        let both = Column::new(Values::Struct {
            fields: &fields,
            len: 2,
        });
        let regular = Columns::new(1).column(
            "xs",
            Column::new(Values::List {
                offsets: &[0, 2],
                child: (&first).into(),
            }),
        );
        let layered = Columns::new(1)
            .column(
                "xs",
                Column::new(Values::List {
                    offsets: &[0, 2],
                    child: (&both).into(),
                }),
            )
            .column("cold", Column::new(Values::I64(&[42])));
        assert_eq!(layered.bind("cold"), Binding::Column(1));
        assert!(layered.layered.get().is_none());
        assert_eq!(regular.bind("xs"), Binding::Column(0));
        assert_eq!(layered.bind("xs"), Binding::Row);
        assert_eq!(
            regular.clone().deferred("extra", both).bind("extra"),
            Binding::Row
        );
        let plain = LaneProgram::standard("sum(map(xs, #.v))").unwrap();
        let p = plain.program();
        assert!(p.steps.iter().any(|s| matches!(&s.op, Op::Fold(_))));
        let bound = LaneRunner::bindings(p, &|k| layered.bind(k));
        assert!(p.needs_rows(&bound));
        assert_eq!(
            p.row_roots(&bound).unwrap(),
            vec![std::sync::Arc::<str>::from("xs")]
        );

        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let mut out = Output::default();
        for program in [
            &plain,
            &plain.specialize_columns(&regular).unwrap(),
            &plain.specialize_columns(&layered).unwrap(),
        ] {
            for (columns, want) in [(&regular, 0), (&layered, 3), (&regular, 0), (&layered, 3)] {
                runner.evaluate_columns_into(program, &context, columns, &mut out);
                assert_eq!(
                    out.variable(0).unwrap().unwrap(),
                    Variable::Number(want.into())
                );
            }
        }
    }

    #[test]
    fn last_live_labels_follow_nested_dictionary_items_and_selected_rows() {
        let later = [1, 0, 0, 0, 5, 0, 7, 0].map(|n| {
            if n == 0 {
                Variable::Null
            } else {
                Variable::Number(n.into())
            }
        });
        let fields = [
            (
                "v",
                Column::with_validity(
                    Values::I64(&[10, 20, 30, 40, 50, 60, 70, 80]),
                    &[0b0010_1111],
                    0,
                ),
            ),
            ("k", Column::new(Values::I64(&[0; 8]))),
            (
                "v",
                Column::with_validity(Values::Any(&later), &[0b1010_1010], 1),
            ),
        ];
        let items = Column::new(Values::Struct {
            fields: &fields,
            len: 8,
        });
        let list = Column::new(Values::List {
            offsets: &[0, 2, 4, 6, 8],
            child: (&items).into(),
        });
        let coded = Column::new(Values::Dict {
            keys: &[2, 0, 3, 1, 0],
            values: (&list).into(),
        });
        let nested = [("parts", coded)];
        let parent = Column::new(Values::Struct {
            fields: &nested,
            len: 5,
        });
        let groups = Column::new(Values::List {
            offsets: &[0, 2, 2, 3, 4, 5],
            child: (&parent).into(),
        });
        let base = [
            ("xs", coded),
            ("record", parent),
            ("groups", groups),
            ("bonus", Column::new(Values::I64(&[10; 5]))),
        ];
        let columns = Columns::borrowed(5, &base).column(
            "bonus",
            Column::with_validity(Values::I64(&[11; 5]), &[0b10101], 0),
        );
        assert_eq!(columns.bind("xs"), Binding::Row);
        assert_eq!(columns.bind("record"), Binding::Row);
        assert_eq!(columns.bind("groups"), Binding::Row);
        assert_eq!(columns.bind("bonus"), Binding::Row);
        assert_eq!(
            columns.row(1).to_value()["xs"],
            json!([{"v":1,"k":0},{"v":20,"k":0}])
        );
        assert_eq!(
            columns.row(2).to_value()["xs"],
            json!([{"k":0,"v":7},{"k":0}])
        );
        assert_eq!(
            columns.row(3).to_value()["xs"],
            json!([{"v":null,"k":0},{"v":40,"k":0}])
        );

        let entries = [
            ("total", "sum(map(xs, #.v ?? 0))"),
            ("kept", "map(filter(xs, (#.v ?? 0) > 10), #.v)"),
            ("count", "len(filter(xs, (#.v ?? 0) > 10))"),
            ("width", "len(xs)"),
            ("first", "xs[0].v"),
            ("names", "map(xs, keys(#))"),
            ("nested", "map(record.parts, #.v)"),
            ("totals", "map(groups, sum(map(#.parts, #.v ?? 0)))"),
            ("extra", "bonus"),
        ];
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let plain = LaneProgram::compile_many(&entries, false).unwrap();
        let singles = entries.map(|(_, source)| LaneProgram::standard(source).unwrap());
        let scopes: Vec<_> = (0..5).map(|i| Scope::new(columns.row(i))).collect();
        let expected: Vec<Vec<_>> = scopes
            .iter()
            .map(|scope| {
                singles
                    .iter()
                    .map(|p| runner.evaluate_one(p, &context, scope).unwrap())
                    .collect()
            })
            .collect();
        let bind = |path: &str| columns.bind(path);
        let mut outs = Vec::new();
        for program in [&plain, &plain.specialize_bound(&columns, &bind).unwrap()] {
            runner.evaluate_columns_many(
                program,
                &context,
                &columns,
                &mut outs,
                |_, _, _| panic!(),
            );
            assert_eq!(outs.len(), entries.len());
            for (row, values) in expected.iter().enumerate() {
                for (out, value) in outs.iter().zip(values) {
                    assert_eq!(&out.variable(row).unwrap().unwrap(), value);
                }
            }
            for selection in [&[3, 0, 2, 1, 0][..], &[4, 1, 3][..]] {
                let mut seen = Vec::new();
                runner.evaluate_bound(
                    program,
                    &context,
                    &scopes,
                    &columns,
                    &bind,
                    Some(selection),
                    |row, actual| {
                        assert_eq!(actual.unwrap(), expected[row]);
                        seen.push(row);
                    },
                );
                assert_eq!(seen, selection);
                runner.evaluate_bound_into(
                    program,
                    &context,
                    &scopes,
                    &columns,
                    &bind,
                    Some(selection),
                    &mut outs,
                    |_, _, _| panic!(),
                );
                for (i, &row) in selection.iter().enumerate() {
                    for (out, value) in outs.iter().zip(&expected[row]) {
                        assert_eq!(&out.variable(i).unwrap().unwrap(), value);
                    }
                }
            }
        }
        let mut scopes = scopes;
        scopes[0].set_local("xs".into(), json!([{"v":77}]).into());
        let fold = LaneProgram::standard("sum(map(xs, #.v))").unwrap();
        runner.evaluate_bound(
            &fold,
            &context,
            &scopes,
            &columns,
            &bind,
            Some(&[0]),
            |_, actual| assert_eq!(actual.unwrap()[0].to_value(), json!(77)),
        );
    }

    #[test]
    fn dotted_overlays_detach_borrowed_objects_inside_dictionary_structs() {
        let shared: Variable = json!({"value":1}).into();
        let values = [shared.clone()];
        let fields = [(
            "box",
            Column::new(Values::Dict {
                keys: &[0],
                values: Dictionary::Any(&values),
            }),
        )];
        let record = Column::new(Values::Struct {
            fields: &fields,
            len: 1,
        });
        let columns = Columns::new(2)
            .column(
                "root",
                Column::new(Values::Dict {
                    keys: &[0, 0],
                    values: (&record).into(),
                }),
            )
            .column("root.box.value", Column::new(Values::I64(&[7, 8])));
        let reader = columns.row_reader(&RowPaths {
            fields: smallvec::smallvec!["root"],
            ..Default::default()
        });
        let rows = [reader(0), reader(1)];
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row.to_value()["root"]["box"]["value"], json!(7 + i));
            assert_eq!(row, &columns.row(i));
        }
        let program = LaneProgram::standard("root.box.value").unwrap();
        LaneRunner::new().evaluate_columns(
            &program,
            &EvaluationContext::default(),
            &columns,
            |i, actual| assert_eq!(actual.unwrap().to_value(), json!(7 + i)),
        );
        let direct = Columns::new(1).column("direct", Column::new(Values::Any(&values)));
        direct.row(0).dot_insert("direct.value", json!(99).into());
        assert_eq!(shared.to_value(), json!({"value":1}));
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
