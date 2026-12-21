use super::{Array, Bits, Leaf, Store};
use rust_decimal::Decimal;
use zen_expression::lane::{Column, Dictionary, Scaled, Values};
use zen_expression::Variable;

#[derive(Default)]
pub(crate) struct ColumnBuilder {
    kind: Option<u8>,
    mant: Vec<i64>,
    scale: Vec<u8>,
    wide: Vec<(u32, Decimal)>,
    bits: Vec<u64>,
    offsets: Vec<i32>,
    data: String,
    any: Vec<Variable>,
    valid: Option<Vec<u64>>,
    rows: usize,
    capacity: usize,
}

impl ColumnBuilder {
    const NUM: u8 = 0;
    const BOOL: u8 = 1;
    const TEXT: u8 = 2;
    const ANY: u8 = 3;

    pub fn with_capacity(rows: usize) -> Self {
        Self {
            capacity: rows,
            ..Default::default()
        }
    }

    pub fn woven(
        sources: &[Leaf],
        located: impl ExactSizeIterator<Item = Option<(usize, usize)>>,
    ) -> Array {
        crate::compiled::census::Census::domain("woven cells", located.len(), 0);
        let views: Vec<_> = sources.iter().map(Leaf::gather_source).collect();
        let mut builder = Self::with_capacity(located.len());
        for at in located {
            match at {
                Some((piece, at)) => match views.get(piece) {
                    Some(Some(view)) => builder.push_cell(view, at),
                    Some(None) => builder.push_variable(sources[piece].materialize(at)),
                    None => builder.push_null(),
                },
                None => builder.push_null(),
            }
        }
        builder.finish()
    }

    pub fn null_at(column: &Column, row: usize) -> bool {
        column.null(row)
    }

    // Dense fields never allocate or maintain a validity bitmap. The first
    // missing cell supplies the all-present prefix in push_null.
    #[inline]
    fn open(&mut self) -> usize {
        let row = self.rows;
        self.rows += 1;
        if self.kind == Some(Self::BOOL) && row.is_multiple_of(64) {
            self.bits.push(0);
        }
        if let Some(valid) = &mut self.valid {
            if row.is_multiple_of(64) {
                valid.push(0);
            }
            Bits::on(valid, row);
        }
        row
    }

    fn fill(&mut self) {
        match self.kind {
            Some(Self::NUM) => {
                self.mant.push(0);
                self.scale.push(0);
            }
            Some(Self::TEXT) => self.offsets.push(self.data.len() as i32),
            Some(Self::ANY) => self.any.push(Variable::Null),
            _ => {}
        }
    }

    fn start(&mut self, kind: u8) {
        let rows = self.rows;
        let capacity = self.capacity.max(rows);
        self.kind = Some(kind);
        match kind {
            Self::NUM => {
                self.mant = Vec::with_capacity(capacity);
                self.mant.resize(rows, 0);
                self.scale = Vec::with_capacity(capacity);
                self.scale.resize(rows, 0);
            }
            Self::BOOL => self.bits = vec![0; rows.div_ceil(64)],
            Self::TEXT => self.offsets = vec![0; rows + 1],
            _ => {
                self.any = Vec::with_capacity(capacity);
                self.any.resize(rows, Variable::Null);
            }
        }
    }

    fn degrade(&mut self) {
        let typed = Array {
            values: match self.kind {
                Some(Self::NUM) => Store::numbers(
                    std::mem::take(&mut self.mant),
                    std::mem::take(&mut self.scale),
                    &self.wide,
                ),
                Some(Self::BOOL) => Store::Bool(std::mem::take(&mut self.bits)),
                Some(Self::TEXT) => Store::Text {
                    offsets: std::mem::take(&mut self.offsets),
                    data: std::mem::take(&mut self.data),
                },
                _ => Store::Any(Vec::new()),
            },
            valid: self.valid.clone(),
            rows: self.rows,
        };
        let column = typed.column();
        self.any = (0..self.rows).map(|row| column.variable(row)).collect();
        self.kind = Some(Self::ANY);
    }

    pub fn push_cell(&mut self, column: &Column, row: usize) {
        if !column.valid(row) {
            return self.push_null();
        }
        match column.values {
            Values::Scaled { mant, scale } => match (mant.get(row), scale.get(row)) {
                (Some(m), Some(s)) => self.push_scaled(*m, *s),
                _ => self.push_null(),
            },
            Values::I64(values) => match values.get(row) {
                Some(v) => self.push_scaled(*v, 0),
                None => self.push_null(),
            },
            Values::Dec(values) => match values.get(row) {
                Some(d) => self.push_number(*d),
                None => self.push_null(),
            },
            Values::Bool { .. } => match column.boolean(row) {
                Some(b) => self.push_bool(b),
                None => self.push_null(),
            },
            Values::Text { .. } | Values::Utf8 { .. } => match column.text(row) {
                Some(text) => self.push_text(text),
                None => self.push_null(),
            },
            Values::Dict { keys, values } => {
                match keys.get(row).and_then(|k| usize::try_from(*k).ok()) {
                    None => self.push_null(),
                    Some(code) if !values.valid(code) => self.push_null(),
                    Some(code) => match values {
                        Dictionary::Scaled { mant, scale, .. } => {
                            match (mant.get(code), scale.get(code)) {
                                (Some(m), Some(s)) => self.push_scaled(*m, *s),
                                _ => self.push_null(),
                            }
                        }
                        Dictionary::Dec { values, .. } => match values.get(code) {
                            Some(value) => self.push_number(*value),
                            None => self.push_null(),
                        },
                        Dictionary::Text { offsets, data, .. } => {
                            let text = offsets
                                .get(code)
                                .zip(offsets.get(code + 1))
                                .and_then(|(a, b)| data.get(*a as usize..*b as usize));
                            match text {
                                Some(text) => self.push_text(text),
                                None => self.push_null(),
                            }
                        }
                        Dictionary::Bool { bits, .. } => self.push_bool(Bits::get(bits, code)),
                        Dictionary::Any(values) => {
                            self.push_variable(values.get(code).cloned().unwrap_or(Variable::Null))
                        }
                        Dictionary::Column(inner) => self.push_cell(inner, code),
                    },
                }
            }
            Values::Any(values) => {
                self.push_variable(values.get(row).cloned().unwrap_or(Variable::Null))
            }
            _ => self.push_variable(super::materialize_native(*column, row)),
        }
    }

    #[inline]
    pub fn push_scaled(&mut self, mant: i64, scale: u8) {
        if self.kind.is_none() {
            self.start(Self::NUM);
        }
        if self.kind != Some(Self::NUM) {
            return self.push_any(Variable::Number(Scaled::decimal(mant, scale)));
        }
        self.open();
        self.mant.push(mant);
        self.scale.push(scale);
    }

    #[inline]
    fn push_number(&mut self, value: Decimal) {
        let parts = Scaled::parts(&value);
        let (mant, scale) = parts.unwrap_or_default();
        if parts.is_none() {
            if !matches!(self.kind, None | Some(Self::NUM)) {
                return self.push_any(Variable::Number(value));
            }
            self.wide.push((self.rows as u32, value));
        }
        self.push_scaled(mant, scale)
    }

    pub fn push_text(&mut self, text: &str) {
        if self.kind.is_none() {
            self.start(Self::TEXT);
        }
        if self.kind != Some(Self::TEXT)
            || i32::try_from(self.data.len().saturating_add(text.len())).is_err()
        {
            return self.push_any(Variable::String(text.into()));
        }
        self.open();
        self.data.push_str(text);
        self.offsets.push(self.data.len() as i32);
    }

    pub fn push_null(&mut self) {
        let row = self.open();
        let valid = self.valid.get_or_insert_with(|| Bits::ones(row + 1));
        Bits::set(valid, row, false);
        self.fill();
    }

    pub fn push_any(&mut self, value: Variable) {
        match self.kind {
            None => self.start(Self::ANY),
            Some(Self::ANY) => {}
            Some(_) => self.degrade(),
        }
        self.open();
        self.any.push(value);
    }

    #[inline]
    fn scalar(&mut self, value: &Variable) -> bool {
        match value {
            Variable::Number(n) if self.kind.is_none_or(|k| k == Self::NUM) => self.push_number(*n),
            Variable::Bool(b) if self.kind.is_none_or(|k| k == Self::BOOL) => self.push_bool(*b),
            Variable::String(s) if self.kind.is_none_or(|k| k == Self::TEXT) => self.push_text(s),
            _ => return false,
        }
        true
    }

    // A bound object slot is present even if its value is explicitly null.
    // Only the general representation needs an owned Variable handle.
    #[inline]
    pub fn push_present(&mut self, value: &Variable) {
        if !self.scalar(value) {
            self.push_any(value.clone());
        }
    }

    // Only for bound object fields built with push_present and push_null.
    // Explicit nulls are stored values. The bitmap describes missing slots,
    // so move it to field presence instead of maintaining a second mask.
    pub fn finish_field<'a>(mut self) -> Leaf<'a> {
        let present = self.valid.take();
        let field = Leaf::typed(self.finish());
        match present {
            Some(mask) => Leaf::masked(field, &mask.into()),
            None => field,
        }
    }

    pub fn push_variable(&mut self, value: Variable) {
        if matches!(value, Variable::Null) {
            self.push_null();
        } else if !self.scalar(&value) {
            self.push_any(value);
        }
    }

    pub fn push_bool(&mut self, b: bool) {
        if self.kind.is_none() {
            self.start(Self::BOOL);
        }
        if self.kind != Some(Self::BOOL) {
            return self.push_any(Variable::Bool(b));
        }
        let row = self.open();
        if b {
            if let Some(word) = self.bits.get_mut(row / 64) {
                *word |= 1 << (row % 64);
            }
        }
    }

    pub fn finish(self) -> Array {
        let values = match self.kind {
            Some(Self::NUM) => Store::numbers(self.mant, self.scale, &self.wide),
            Some(Self::BOOL) => Store::Bool(self.bits),
            Some(Self::TEXT) => Store::Text {
                offsets: self.offsets,
                data: self.data,
            },
            Some(_) => Store::Any(self.any),
            None => Store::Any(vec![Variable::Null; self.rows]),
        };
        Array {
            values,
            valid: self.valid,
            rows: self.rows,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dense_slots_allocate_validity_only_for_missing_values() {
        for first in [0, 1, 63, 64, 65, 127, 128] {
            let mut builder = ColumnBuilder::with_capacity(132);
            for row in 0..132 {
                if row <= first {
                    assert!(builder.valid.is_none());
                }
                if row == first || row == 130 {
                    builder.push_null();
                } else if row == 129 {
                    builder.push_present(&Variable::Null);
                } else {
                    builder.push_present(&Variable::Bool(row % 2 == 0));
                }
            }
            let result = builder.finish();
            for row in 0..132 {
                assert_eq!(result.valid(row), row != first && row != 130);
                let expected = if row == first || row == 129 || row == 130 {
                    Variable::Null
                } else {
                    Variable::Bool(row % 2 == 0)
                };
                assert_eq!(result.column().variable(row), expected);
            }
        }
    }

    #[test]
    fn numeric_slots_preserve_scale_and_values_when_the_column_becomes_mixed() {
        let mut builder = ColumnBuilder::with_capacity(4);
        let values = [
            Variable::Number(Decimal::new(100, 2)),
            Variable::Number(Decimal::MAX),
            Variable::Null,
            Variable::Bool(false),
        ];
        for value in &values {
            builder.push_present(value);
        }
        let array = builder.finish();
        assert!(array.valid.is_none());
        for (row, value) in values.iter().enumerate() {
            assert_eq!(&array.column().variable(row), value);
        }
        let Variable::Number(first) = array.column().variable(0) else {
            panic!("expected decimal")
        };
        assert_eq!(first.scale(), 2);
    }
}
