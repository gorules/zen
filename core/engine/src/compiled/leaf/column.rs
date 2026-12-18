use super::{
    Array, Bits, ColumnBuilder, Dated, Dict, Input, Items, Literal, Masked, Picked, Records,
    Scattered, Stitched, Store, Templated,
};
use rust_decimal::Decimal;
use std::cell::OnceCell;
use std::rc::Rc;
use zen_expression::lane::{Column, Dictionary, Values};
use zen_expression::Variable;

#[derive(Clone, Debug)]
pub(crate) enum Leaf<'a> {
    Scattered(Rc<Scattered<'a>>),
    Masked(Rc<Masked<'a>>),
    Input(Rc<Input<'a>>),
    Any(Rc<[Variable]>),
    Typed(Rc<Array>),
    Picked(Rc<Picked<'a>>),
    Stitched(Rc<Stitched<'a>>),
    Records(Rc<Records<'a>>),
    Templated(Rc<Templated>),
    Dated(Rc<Dated<'a>>),
}

impl<'a> Leaf<'a> {
    pub fn items(&self) -> Option<Items<'a>> {
        if let Leaf::Dated(dated) = self {
            return dated.dense().items();
        }
        match self {
            Leaf::Records(records) if records.layout.is_none() => {
                Some(Items::Records(records.clone()))
            }
            Leaf::Input(input) => {
                Self::struct_list(input.column.resolved()).then(|| Items::Input {
                    column: input.column.resolved(),
                    mask: None,
                })
            }
            Leaf::Masked(masked) => match &masked.inner {
                Leaf::Input(input) if Self::struct_list(input.column.resolved()) => {
                    Some(Items::Input {
                        column: input.column.resolved(),
                        mask: Some(masked.bits().clone()),
                    })
                }
                Leaf::Records(records) if records.layout.is_none() => {
                    let valid: Vec<u64> = records
                        .valid
                        .iter()
                        .zip(masked.bits().iter())
                        .map(|(v, m)| v & m)
                        .collect();
                    Some(Items::Records(Rc::new(records.masked(valid))))
                }
                _ => None,
            },
            _ => None,
        }
    }

    pub fn records(&self) -> Option<Rc<Records<'a>>> {
        if let Leaf::Dated(dated) = self {
            return dated.dense().records();
        }
        match self {
            Leaf::Records(records) if records.layout.is_none() => Some(records.clone()),
            Leaf::Picked(picked) => {
                let records = picked.source.records()?;
                match picked
                    .dense
                    .get_or_init(|| Leaf::Records(Rc::new(records.pick(&picked.positions))))
                {
                    Leaf::Records(records) => Some(records.clone()),
                    _ => None,
                }
            }
            Leaf::Scattered(scattered) if scattered.inner.records().is_some() => {
                match scattered.dense.get_or_init(|| Self::spread(scattered)) {
                    Leaf::Records(records) => Some(records.clone()),
                    _ => None,
                }
            }
            Leaf::Masked(masked) if matches!(masked.inner, Leaf::Records(_)) => {
                match self.items() {
                    Some(Items::Records(records)) => Some(records),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn struct_list(column: Column) -> bool {
        matches!(column.values, Values::List { child: Dictionary::Column(child), .. } if matches!(child.values, Values::Struct { .. }))
    }

    pub fn typed(array: Array) -> Leaf<'a> {
        Leaf::Typed(Rc::new(array))
    }

    pub fn output(out: &mut zen_expression::lane::Output) -> Leaf<'a> {
        match Array::single(out) {
            Some(value) => Leaf::Any(Rc::from([value])),
            None => Leaf::typed(Array::from_output(out)),
        }
    }

    pub fn masked(inner: Leaf<'a>, mask: &Rc<[u64]>) -> Leaf<'a> {
        let rows = inner.len();
        // A full mask hides the record layout from list consumers and the
        // JSON writer even though the record validity is already exact.
        if matches!(&inner, Leaf::Records(_)) && Bits::full(mask, 0, rows) {
            return inner;
        }
        let trimmed = mask
            .last()
            .is_none_or(|w| rows.is_multiple_of(64) || w >> (rows % 64) == 0);
        let bits = OnceCell::new();
        if inner.all_valid() && trimmed && mask.len() == rows.div_ceil(64) {
            let _ = bits.set(mask.clone());
        }
        Leaf::Masked(Rc::new(Masked {
            inner,
            mask: mask.clone(),
            bits,
        }))
    }

    fn all_valid(&self) -> bool {
        if let Leaf::Dated(dated) = self {
            return dated.dense().all_valid();
        }
        match self {
            Leaf::Input(input) => input.column.resolved().validity.is_none(),
            Leaf::Typed(typed) => typed.valid.is_none(),
            Leaf::Any(_) => true,
            _ => false,
        }
    }

    pub fn scattered(inner: Leaf<'a>, positions: Rc<[usize]>, rows: usize) -> Leaf<'a> {
        Leaf::Scattered(Rc::new(Scattered {
            inner,
            positions,
            rows,
            dense: OnceCell::new(),
        }))
    }

    pub fn coded_dict(&self) -> Option<&Rc<Dict>> {
        if let Leaf::Dated(dated) = self {
            return dated.dense().coded_dict();
        }
        match self {
            Leaf::Typed(typed) => match &typed.values {
                Store::Coded { dict, .. } => Some(dict),
                _ => None,
            },
            _ => None,
        }
    }

    // A caller checking the original presence mask can read a compact
    // object buffer in place when it has the same row selection.
    pub fn selected_values(&self, positions: &[usize], present: &Rc<[u64]>) -> Option<&[Variable]> {
        let leaf = match self {
            Leaf::Masked(masked) if Rc::ptr_eq(&masked.mask, present) => &masked.inner,
            other => other,
        };
        let Leaf::Scattered(scattered) = leaf else {
            return None;
        };
        let Leaf::Any(values) = &scattered.inner else {
            return None;
        };
        std::ptr::eq(positions, scattered.positions.as_ref()).then_some(values)
    }

    pub fn scatter_parts(&self) -> Option<(&Leaf<'a>, &Rc<[usize]>)> {
        if let Leaf::Dated(dated) = self {
            return dated.dense().scatter_parts();
        }
        match self {
            Leaf::Scattered(scattered) if scattered.dense.get().is_none() => {
                Some((&scattered.inner, &scattered.positions))
            }
            _ => None,
        }
    }

    pub fn aliases(&self, other: &Leaf<'a>) -> bool {
        self.unmasked().same(other.unmasked())
    }

    fn unmasked(&self) -> &Leaf<'a> {
        match self {
            Leaf::Masked(masked) => masked.inner.unmasked(),
            _ => self,
        }
    }

    pub fn same(&self, other: &Leaf<'a>) -> bool {
        match (self, other) {
            (Leaf::Scattered(a), Leaf::Scattered(b)) => Rc::ptr_eq(a, b),
            (Leaf::Masked(a), Leaf::Masked(b)) => Rc::ptr_eq(a, b),
            (Leaf::Input(a), Leaf::Input(b)) => Rc::ptr_eq(a, b),
            (Leaf::Any(a), Leaf::Any(b)) => Rc::ptr_eq(a, b),
            (Leaf::Typed(a), Leaf::Typed(b)) => Rc::ptr_eq(a, b),
            (Leaf::Picked(a), Leaf::Picked(b)) => Rc::ptr_eq(a, b),
            (Leaf::Stitched(a), Leaf::Stitched(b)) => Rc::ptr_eq(a, b),
            (Leaf::Records(a), Leaf::Records(b)) => Rc::ptr_eq(a, b),
            (Leaf::Templated(a), Leaf::Templated(b)) => Rc::ptr_eq(a, b),
            (Leaf::Dated(a), Leaf::Dated(b)) => Rc::ptr_eq(a, b),
            _ => false,
        }
    }

    fn spread(scattered: &Scattered<'a>) -> Leaf<'a> {
        let (rows, positions) = (scattered.rows, &scattered.positions);
        crate::compiled::census::Census::movement("full scatter", rows, 0);
        if let Some(spread) = scattered
            .inner
            .records()
            .and_then(|records| records.spread(positions, rows))
        {
            return Leaf::Records(Rc::new(spread));
        }
        if let Leaf::Templated(templated) = &scattered.inner {
            let mut codes = vec![-1i32; rows];
            for (at, &row) in positions.iter().enumerate() {
                if let (Some(slot), Some(code)) = (codes.get_mut(row), templated.codes.get(at)) {
                    *slot = *code;
                }
            }
            return Templated::leaf(codes.into(), templated.templates.clone());
        }
        if let Leaf::Typed(typed) = &scattered.inner {
            if let Store::Coded { codes, dict } = &typed.values {
                let mut full = vec![-1i32; rows];
                for (i, &row) in positions.iter().enumerate() {
                    if let (Some(slot), Some(code)) = (full.get_mut(row), codes.get(i)) {
                        *slot = match typed.valid(i) {
                            true => *code,
                            false => -1,
                        };
                    }
                }
                return Leaf::typed(Array::coded(full.into(), dict.clone()));
            }
        }
        let column = scattered.inner.column();
        let mut valid = vec![0u64; rows.div_ceil(64)];
        for (i, &row) in positions.iter().enumerate() {
            if column.valid(i) {
                Bits::set(&mut valid, row, true);
            }
        }
        let values = match column.values {
            Values::Scaled { mant, scale } => {
                let (mut m, mut s) = (vec![0i64; rows], vec![0u8; rows]);
                for (i, &row) in positions.iter().enumerate() {
                    m[row] = mant.get(i).copied().unwrap_or(0);
                    s[row] = scale.get(i).copied().unwrap_or(0);
                }
                Store::Scaled { mant: m, scale: s }
            }
            Values::Dec(values) => {
                let mut out = vec![Decimal::ZERO; rows];
                for (i, &row) in positions.iter().enumerate() {
                    out[row] = values.get(i).copied().unwrap_or_default();
                }
                Store::Dec(out)
            }
            Values::Bool { bits, offset } => {
                let mut out = vec![0u64; rows.div_ceil(64)];
                for (i, &row) in positions.iter().enumerate() {
                    Bits::set(&mut out, row, Bits::get(bits, offset + i));
                }
                Store::Bool(out)
            }
            Values::Any(values) => {
                let mut out = vec![Variable::Null; rows];
                for (i, &row) in positions.iter().enumerate() {
                    out[row] = values.get(i).cloned().unwrap_or(Variable::Null);
                }
                Store::Any(out)
            }
            Values::Text { .. } | Values::Utf8 { .. } => {
                return Self::spread_text(&column, positions, rows)
                    .map_or_else(|| Self::spread_cells(&column, positions, rows), Leaf::typed)
            }
            _ => return Self::spread_cells(&column, positions, rows),
        };
        Leaf::typed(Array {
            values,
            valid: Some(valid),
            rows,
        })
    }

    fn spread_text(column: &Column, positions: &[usize], rows: usize) -> Option<Array> {
        let mut offsets = Vec::with_capacity(rows + 1);
        let mut data = String::new();
        let mut valid = vec![0u64; rows.div_ceil(64)];
        let (mut nulls, mut filled) = (false, false);
        let mut next = positions.iter().enumerate().peekable();
        offsets.push(0i32);
        for row in 0..rows {
            let text = match next.peek() {
                Some(&(i, &at)) if at == row => {
                    next.next();
                    match column.valid(i) {
                        true => column.text(i),
                        false => None,
                    }
                }
                _ => None,
            };
            match text {
                Some(text) => {
                    data.push_str(text);
                    Bits::on(&mut valid, row);
                    filled = true;
                }
                None => nulls = true,
            }
            offsets.push(data.len() as i32);
        }
        filled.then_some(Array {
            values: Store::Text { offsets, data },
            valid: nulls.then_some(valid),
            rows,
        })
    }

    fn spread_cells(column: &Column, positions: &[usize], rows: usize) -> Leaf<'a> {
        let mut builder = ColumnBuilder::with_capacity(rows);
        let mut next = positions.iter().enumerate().peekable();
        for row in 0..rows {
            match next.peek() {
                Some(&(i, &at)) if at == row => {
                    builder.push_cell(column, i);
                    next.next();
                }
                _ => builder.push_null(),
            }
        }
        Leaf::typed(builder.finish())
    }

    pub fn nulls(rows: usize) -> Leaf<'a> {
        Leaf::Any((0..rows).map(|_| Variable::Null).collect())
    }

    pub fn input(column: Column<'a>, rows: usize) -> Leaf<'a> {
        Leaf::Input(Rc::new(Input {
            column,
            rows,
            valued: OnceCell::new(),
        }))
    }

    pub fn stitched(sources: Vec<Leaf<'a>>, located: Rc<[(usize, usize)]>) -> Leaf<'a> {
        Leaf::Stitched(Rc::new(Stitched {
            sources,
            located,
            dense: OnceCell::new(),
        }))
    }

    fn source(&self, row: usize) -> Option<(&Leaf<'a>, usize)> {
        match self {
            Leaf::Stitched(stitched) => {
                let &(piece, at) = stitched.located.get(row)?;
                Some((stitched.sources.get(piece)?, at))
            }
            Leaf::Picked(picked) => Some((&picked.source, *picked.positions.get(row)?)),
            _ => Some((self, row)),
        }
    }

    pub fn get(&self, row: usize) -> Variable {
        match self {
            Leaf::Any(values) => values.get(row).cloned().unwrap_or(Variable::Null),
            Leaf::Picked(_) | Leaf::Stitched(_) => self
                .source(row)
                .map_or(Variable::Null, |(leaf, at)| leaf.get(at)),
            Leaf::Records(records) => records.get(row),
            Leaf::Templated(templated) => templated.get(row),
            Leaf::Dated(dated) => dated.get(row),
            _ => self.column().variable(row),
        }
    }

    pub fn objects(&self) -> bool {
        if let Leaf::Dated(dated) = self {
            return dated.dense().objects();
        }
        if let Leaf::Masked(_) | Leaf::Scattered(_) = self {
            if let Some(found) = self.plain_objects() {
                return found;
            }
        }
        match self {
            Leaf::Any(values) => values.iter().any(|v| matches!(v, Variable::Object(_))),
            Leaf::Picked(picked) => picked.source.objects(),
            Leaf::Stitched(stitched) => stitched.sources.iter().any(Leaf::objects),
            Leaf::Records(records) => records
                .fields
                .iter()
                .any(|(key, leaf, _)| key.as_str().starts_with('$') || leaf.objects()),
            Leaf::Templated(templated) => templated
                .templates
                .iter()
                .any(|literal| matches!(literal, Literal::Object(_))),
            Leaf::Masked(masked) if matches!(masked.inner, Leaf::Records(_)) => {
                masked.inner.objects()
            }
            Leaf::Scattered(scattered) if matches!(scattered.inner, Leaf::Records(_)) => {
                scattered.inner.objects()
            }
            _ => match self.column().values {
                Values::Any(values) => values.iter().any(|v| matches!(v, Variable::Object(_))),
                Values::Dict {
                    values: Dictionary::Any(values),
                    ..
                } => values.iter().any(|v| matches!(v, Variable::Object(_))),
                _ => false,
            },
        }
    }

    pub fn holds_key(&self, keys: &[&str]) -> bool {
        match self {
            Leaf::Any(values) => values.iter().any(|value| Self::keyed(value, keys)),
            Leaf::Typed(_) | Leaf::Input(_) => Self::keyed_values(&self.column().values, keys),
            Leaf::Masked(masked) => masked.inner.holds_key(keys),
            Leaf::Scattered(scattered) => scattered.inner.holds_key(keys),
            Leaf::Picked(picked) => picked.source.holds_key(keys),
            Leaf::Stitched(stitched) => {
                stitched.sources.iter().any(|source| source.holds_key(keys))
            }
            Leaf::Records(records) => records
                .fields
                .iter()
                .any(|(key, leaf, _)| keys.contains(&key.as_str()) || leaf.holds_key(keys)),
            Leaf::Dated(dated) => dated.dense().holds_key(keys),
            Leaf::Templated(templated) => templated
                .templates
                .iter()
                .any(|literal| Self::literal_keyed(literal, keys)),
        }
    }

    fn literal_keyed(literal: &Literal, keys: &[&str]) -> bool {
        match literal {
            Literal::Object(fields) => fields.iter().any(|(key, child)| {
                keys.contains(&key.as_ref()) || Self::literal_keyed(child, keys)
            }),
            Literal::Array(items) => items.iter().any(|item| Self::literal_keyed(item, keys)),
            _ => false,
        }
    }

    fn keyed(value: &Variable, keys: &[&str]) -> bool {
        crate::compiled::exact::any_nested(value, |v| match v {
            Variable::Object(map) => {
                let map = map.borrow();
                keys.iter().any(|key| map.contains_key_str(key))
            }
            _ => false,
        })
    }

    fn keyed_values(values: &Values, keys: &[&str]) -> bool {
        match values {
            Values::Any(values)
            | Values::Dict {
                values: Dictionary::Any(values),
                ..
            }
            | Values::List {
                child: Dictionary::Any(values),
                ..
            } => values.iter().any(|value| Self::keyed(value, keys)),
            Values::Dict {
                values: Dictionary::Column(column),
                ..
            }
            | Values::List {
                child: Dictionary::Column(column),
                ..
            } => Self::keyed_values(&column.values, keys),
            Values::Struct { fields, .. } => fields.iter().any(|(name, column)| {
                keys.contains(name) || Self::keyed_values(&column.values, keys)
            }),
            _ => false,
        }
    }

    fn plain_objects(&self) -> Option<bool> {
        if let Leaf::Dated(dated) = self {
            return dated.dense().plain_objects();
        }
        match self {
            _ if self.objectless() => Some(false),
            Leaf::Typed(_) | Leaf::Input(_) | Leaf::Any(_) => Some(self.objects()),
            Leaf::Masked(masked) => masked.inner.plain_objects(),
            _ => None,
        }
    }

    fn objectless(&self) -> bool {
        let plain = |values: &[Variable]| !values.iter().any(|v| matches!(v, Variable::Object(_)));
        match self {
            _ if self.scalar() => true,
            Leaf::Any(values) => plain(values),
            Leaf::Typed(typed) => match &typed.values {
                Store::Any(values) => plain(values),
                Store::Coded { dict, .. } => matches!(&**dict, Dict::Any(values) if plain(values)),
                _ => false,
            },
            Leaf::Input(input) => match input.column.resolved().values {
                Values::Any(values)
                | Values::Dict {
                    values: Dictionary::Any(values),
                    ..
                } => plain(values),
                _ => false,
            },
            Leaf::Templated(templated) => !templated
                .templates
                .iter()
                .any(|literal| matches!(literal, Literal::Object(_))),
            Leaf::Masked(masked) => masked.inner.objectless(),
            Leaf::Scattered(scattered) => scattered.inner.objectless(),
            Leaf::Picked(picked) => picked.source.objectless(),
            Leaf::Stitched(stitched) => stitched.sources.iter().all(Leaf::objectless),
            Leaf::Records(_) => false,
            Leaf::Dated(dated) => dated.dense().objectless(),
        }
    }

    pub fn scalar(&self) -> bool {
        if let Leaf::Dated(dated) = self {
            return dated.dense().scalar();
        }
        match self {
            Leaf::Typed(typed) => match &typed.values {
                Store::Scaled { .. } | Store::Dec(_) | Store::Bool(_) | Store::Text { .. } => true,
                Store::Coded { dict, .. } => !matches!(**dict, Dict::Any(_)),
                Store::Any(_) | Store::List { .. } | Store::Date(_) => false,
            },
            Leaf::Masked(masked) => masked.inner.scalar(),
            Leaf::Scattered(scattered) => scattered.inner.scalar(),
            Leaf::Picked(picked) => picked.source.scalar(),
            Leaf::Stitched(stitched) => stitched.sources.iter().all(Leaf::scalar),
            Leaf::Input(input) => match input.column.resolved().values {
                Values::Dict { values, .. } => {
                    !matches!(values, Dictionary::Any(_) | Dictionary::Column(_))
                }
                Values::List { .. } | Values::Struct { .. } | Values::Any(_) | Values::Date(_) => {
                    false
                }
                _ => true,
            },
            _ => false,
        }
    }

    fn dense(&self, positions: &[usize]) -> Leaf<'a> {
        match self {
            Leaf::Any(values) => Leaf::Any(positions.iter().map(|&i| values[i].clone()).collect()),
            Leaf::Typed(typed) => Leaf::typed(typed.pick(positions)),
            Leaf::Input(input) => Leaf::typed(Array::gather(&input.column.resolved(), positions)),
            Leaf::Masked(_) | Leaf::Scattered(_) => {
                Leaf::typed(Array::gather(&self.column(), positions))
            }
            Leaf::Records(records) => Leaf::Records(Rc::new(records.pick(positions))),
            Leaf::Templated(templated) => templated.mapped(positions.iter().copied()),
            Leaf::Dated(dated) => dated.dense().dense(positions),
            Leaf::Picked(picked) => {
                let composed: Vec<usize> = positions.iter().map(|&i| picked.positions[i]).collect();
                picked.source.dense(&composed)
            }
            Leaf::Stitched(stitched) => {
                let located = positions
                    .iter()
                    .map(|&row| stitched.located.get(row).copied());
                Leaf::typed(ColumnBuilder::woven(&stitched.sources, located))
            }
        }
    }

    pub fn expand(&self, ids: &[u32]) -> Leaf<'a> {
        if let Leaf::Dated(dated) = self {
            return dated.dense().expand(ids);
        }
        match self {
            Leaf::Typed(typed) => Leaf::typed(typed.expand(ids)),
            Leaf::Any(values) => Leaf::typed(Array::from_values(values.to_vec()).expand(ids)),
            Leaf::Templated(templated) => templated.mapped(ids.iter().map(|&id| id as usize)),
            Leaf::Records(records) => {
                let positions: Rc<[usize]> = ids.iter().map(|&id| id as usize).collect();
                Leaf::Records(Rc::new(records.pick(&positions)))
            }
            other => {
                let column = other.column();
                Leaf::typed(
                    Array::from_values((0..other.len()).map(|row| column.variable(row)).collect())
                        .expand(ids),
                )
            }
        }
    }

    pub fn regroup(&self, positions: &Rc<[usize]>) -> Leaf<'a> {
        match self.records() {
            Some(records) => Leaf::Records(Rc::new(records.pick(positions))),
            None => self.pick(positions),
        }
    }

    pub fn shared(&self, row: usize) -> Variable {
        match self {
            Leaf::Records(records) => records.dense().get(row).cloned().unwrap_or(Variable::Null),
            Leaf::Templated(templated) => templated
                .dense()
                .get(row)
                .cloned()
                .unwrap_or(Variable::Null),
            Leaf::Picked(_) | Leaf::Stitched(_) => self
                .source(row)
                .map_or(Variable::Null, |(leaf, at)| leaf.shared(at)),
            _ => self.get(row),
        }
    }

    pub fn listed(&self, row: usize) -> Option<(&Records<'a>, usize)> {
        if let Leaf::Dated(dated) = self {
            return dated.dense().listed(row);
        }
        match self {
            Leaf::Records(records) => Some((records, row)),
            Leaf::Picked(_) | Leaf::Stitched(_) => {
                let (leaf, at) = self.source(row)?;
                leaf.listed(at)
            }
            _ => None,
        }
    }

    pub fn plain(&self) -> Option<(Column<'_>, u8)> {
        if let Leaf::Dated(dated) = self {
            return dated.dense().plain();
        }
        if matches!(self, Leaf::Any(_) | Leaf::Records(_) | Leaf::Templated(_)) {
            return None;
        }
        let column = self.column();
        let kind = match column.values {
            Values::Utf8 { .. }
            | Values::Text { .. }
            | Values::LargeUtf8 { .. }
            | Values::Strs(_) => 0,
            Values::Dict { values, .. } => match values {
                Dictionary::Text { .. } => 0,
                Dictionary::Scaled { .. } => 1,
                Dictionary::Bool { .. } => 2,
                _ => return None,
            },
            Values::Scaled { .. } | Values::I64(_) | Values::Dec(_) => 1,
            Values::Bool { .. } => 2,
            _ => return None,
        };
        Some((column, kind))
    }

    pub fn scalars(&self) -> Option<(Column<'_>, bool)> {
        if let Leaf::Dated(dated) = self {
            return dated.dense().scalars();
        }
        if matches!(self, Leaf::Any(_) | Leaf::Records(_) | Leaf::Templated(_)) {
            return None;
        }
        let column = self.column();
        let text = matches!(
            column.values,
            Values::Utf8 { .. } | Values::Text { .. } | Values::LargeUtf8 { .. } | Values::Strs(_)
        ) || matches!(column.values, Values::Dict { values, .. } if matches!(values, Dictionary::Text { .. }));
        let number = matches!(column.values, Values::Scaled { .. } | Values::I64(_));
        (text || number).then_some((column, text))
    }

    pub fn codes(&self, rows: usize) -> (Vec<u32>, u32) {
        if let Leaf::Dated(dated) = self {
            return dated.dense().codes(rows);
        }
        type Fast<K> =
            std::collections::HashMap<K, u32, std::hash::BuildHasherDefault<ahash::AHasher>>;
        fn intern<K: std::hash::Hash + Eq>(map: &mut Fast<K>, next: &mut u32, key: K) -> u32 {
            *map.entry(key).or_insert_with(|| {
                *next += 1;
                *next - 1
            })
        }
        let mut next = 0u32;
        let mut fixed = [u32::MAX; 3];
        let mut slot = |at: usize, next: &mut u32| {
            if fixed[at] == u32::MAX {
                fixed[at] = *next;
                *next += 1;
            }
            fixed[at]
        };
        let typed = !matches!(self, Leaf::Any(_) | Leaf::Records(_) | Leaf::Templated(_));
        let column = typed.then(|| self.column());
        let null = |column: &Column, row: usize| ColumnBuilder::null_at(column, row);
        let codes: Vec<u32> = match column.map(|column| (column, column.values)) {
            Some((column, Values::Dict { values, .. }))
                if !matches!(values, Dictionary::Any(_)) =>
            {
                let mut table: Vec<u32> = Vec::new();
                let mut entries: Vec<u8> = Vec::new();
                (0..rows)
                    .map(|row| {
                        let code = column.valid(row).then(|| column.code(row)).flatten();
                        let Some(code) = code.filter(|&code| {
                            if code >= entries.len() {
                                entries.resize(code + 1, 0);
                            }
                            if entries[code] == 0 {
                                entries[code] = 1 + u8::from(values.valid(code));
                            }
                            entries[code] == 2
                        }) else {
                            return slot(0, &mut next);
                        };
                        let code = code + 1;
                        if code >= table.len() {
                            table.resize(code + 1, u32::MAX);
                        }
                        if table[code] == u32::MAX {
                            table[code] = next;
                            next += 1;
                        }
                        table[code]
                    })
                    .collect()
            }
            Some((column, Values::Scaled { mant, scale })) => {
                let mut numbers: Fast<(i64, u8)> =
                    Fast::with_capacity_and_hasher(rows, Default::default());
                (0..rows)
                    .map(|row| match !column.valid(row) {
                        true => slot(0, &mut next),
                        false => intern(&mut numbers, &mut next, (mant[row], scale[row])),
                    })
                    .collect()
            }
            Some((column, Values::I64(values))) => {
                let mut numbers: Fast<i64> =
                    Fast::with_capacity_and_hasher(rows, Default::default());
                (0..rows)
                    .map(|row| match !column.valid(row) {
                        true => slot(0, &mut next),
                        false => intern(&mut numbers, &mut next, values[row]),
                    })
                    .collect()
            }
            Some((column, Values::F64(values))) => {
                let mut numbers: Fast<u64> =
                    Fast::with_capacity_and_hasher(rows, Default::default());
                (0..rows)
                    .map(|row| match null(&column, row) {
                        true => slot(0, &mut next),
                        false => intern(&mut numbers, &mut next, values[row].to_bits()),
                    })
                    .collect()
            }
            Some((column, Values::Bool { .. })) => (0..rows)
                .map(
                    |row| match column.valid(row).then(|| column.boolean(row)).flatten() {
                        None => slot(0, &mut next),
                        Some(flag) => slot(1 + usize::from(flag), &mut next),
                    },
                )
                .collect(),
            Some((
                column,
                Values::Utf8 { .. }
                | Values::Text { .. }
                | Values::LargeUtf8 { .. }
                | Values::Strs(_),
            )) => {
                let mut texts: Fast<&str> =
                    Fast::with_capacity_and_hasher(rows, Default::default());
                (0..rows)
                    .map(|row| match (column.valid(row), column.text(row)) {
                        (false, _) => slot(0, &mut next),
                        (true, Some(text)) => intern(&mut texts, &mut next, text),
                        (true, None) => {
                            next += 1;
                            next - 1
                        }
                    })
                    .collect()
            }
            _ => {
                let mut numbers: Fast<(i128, u32)> = Default::default();
                let mut texts: Fast<zen_types::symbol::Symbol> = Default::default();
                let mut literals: Fast<(u64, u64)> = Default::default();
                let mut containers = u32::MAX;
                let mut dynamics = u32::MAX;
                (0..rows)
                    .map(|row| {
                        if let Some((id, code, _)) = self.literal(row) {
                            return intern(&mut literals, &mut next, (id, code));
                        }
                        let value = match self.listed(row) {
                            Some((records, at)) => match records.range(at) {
                                Some(_) => Variable::empty_array(),
                                None => Variable::Null,
                            },
                            None => self.get(row),
                        };
                        let once = |cell: &mut u32, next: &mut u32| {
                            if *cell == u32::MAX {
                                *cell = *next;
                                *next += 1;
                            }
                            *cell
                        };
                        match value {
                            Variable::Null => slot(0, &mut next),
                            Variable::Bool(flag) => slot(1 + usize::from(flag), &mut next),
                            Variable::Array(_) | Variable::Object(_) => {
                                once(&mut containers, &mut next)
                            }
                            Variable::Dynamic(_) => once(&mut dynamics, &mut next),
                            Variable::Number(d) => {
                                intern(&mut numbers, &mut next, (d.mantissa(), d.scale()))
                            }
                            Variable::String(text) => intern(&mut texts, &mut next, text),
                        }
                    })
                    .collect()
            }
        };
        (codes, next.max(1))
    }

    pub fn literal(&self, row: usize) -> Option<(u64, u64, bool)> {
        match self {
            Leaf::Templated(templated) => {
                let code = u64::try_from(*templated.codes.get(row)?).ok()?;
                let literal = templated.template(row)?;
                let id = Rc::as_ptr(&templated.templates) as *const Literal as usize as u64;
                let container = matches!(literal, Literal::Array(_) | Literal::Object(_));
                Some((id, code, container))
            }
            Leaf::Picked(_) | Leaf::Stitched(_) => {
                let (leaf, at) = self.source(row)?;
                leaf.literal(at)
            }
            Leaf::Masked(masked) => match Bits::get(masked.bits(), row) {
                true => masked.inner.literal(row),
                false => None,
            },
            Leaf::Typed(typed) => match &typed.values {
                super::array::Store::Coded { codes, dict } if typed.valid(row) => {
                    let code = u64::try_from(*codes.get(row)?).ok()?;
                    let container = match &**dict {
                        Dict::Any(values) => matches!(
                            values.get(code as usize)?,
                            Variable::Array(_) | Variable::Object(_)
                        ),
                        _ => false,
                    };
                    Some((Rc::as_ptr(dict) as usize as u64, code, container))
                }
                _ => None,
            },
            _ => None,
        }
    }

    pub fn words(&self, row: usize, key: &mut Vec<u64>) -> bool {
        if let Leaf::Dated(dated) = self {
            return dated.dense().words(row, key);
        }
        if let Some((id, code, _)) = self.literal(row) {
            key.extend_from_slice(&[5, id, code]);
            return true;
        }
        if matches!(self, Leaf::Any(_) | Leaf::Records(_)) {
            return false;
        }
        let column = self.column();
        if ColumnBuilder::null_at(&column, row) {
            return false;
        }
        match column.values {
            Values::Dict { values, .. } if !matches!(values, Dictionary::Any(_)) => {
                match column.code(row) {
                    Some(code) => {
                        key.extend_from_slice(&[1, code as u64]);
                        true
                    }
                    None => false,
                }
            }
            Values::Scaled { mant, scale } => match (mant.get(row), scale.get(row)) {
                (Some(&mant), Some(&scale)) => {
                    key.extend_from_slice(&[2, mant as u64, u64::from(scale)]);
                    true
                }
                _ => false,
            },
            Values::I64(values) => match values.get(row) {
                Some(&value) => {
                    key.extend_from_slice(&[3, value as u64]);
                    true
                }
                None => false,
            },
            _ => false,
        }
    }

    pub fn pick(&self, positions: &Rc<[usize]>) -> Leaf<'a> {
        self.indexed(positions, None)
    }

    pub fn indexed(&self, positions: &Rc<[usize]>, codes: Option<Rc<[i32]>>) -> Leaf<'a> {
        crate::compiled::census::Census::movement("gather view", positions.len(), 0);
        let (source, positions, codes) = match self {
            Leaf::Picked(picked) => (
                picked.source.clone(),
                positions.iter().map(|&i| picked.positions[i]).collect(),
                None,
            ),
            other => (other.clone(), positions.clone(), codes),
        };
        Leaf::Picked(Rc::new(Picked {
            source,
            positions,
            codes: codes
                .map(|keys| OnceCell::from(Some(keys)))
                .unwrap_or_default(),
            validity: OnceCell::new(),
            dense: OnceCell::new(),
        }))
    }

    // Dense consumers explicitly opt into a gather. Lane kernels should
    // use lane_column, and metadata probes should use borrowed instead.
    pub fn column(&self) -> Column<'_> {
        match self {
            Leaf::Input(input) => input.column.resolved(),
            Leaf::Scattered(scattered) => scattered
                .dense
                .get_or_init(|| Self::spread(scattered))
                .column(),
            Leaf::Masked(masked) => Column {
                values: masked.inner.column().values,
                validity: Some((masked.bits(), 0)),
            },
            Leaf::Any(values) => Column::new(Values::Any(values)),
            Leaf::Typed(typed) => typed.column(),
            Leaf::Picked(picked) => picked
                .dense
                .get_or_init(|| {
                    crate::compiled::census::Census::movement(
                        "dense gather",
                        picked.positions.len(),
                        0,
                    );
                    picked.source.dense(&picked.positions)
                })
                .column(),
            Leaf::Stitched(stitched) => stitched
                .dense
                .get_or_init(|| self.dense(&(0..stitched.located.len()).collect::<Vec<_>>()))
                .column(),
            Leaf::Records(records) => Column::new(Values::Any(records.dense())),
            Leaf::Templated(templated) => {
                Column::with_validity(Values::Any(templated.dense()), &templated.valid, 0)
            }
            Leaf::Dated(dated) => dated.dense().column(),
        }
    }

    pub fn instants(&self, rows: Option<&[usize]>, dated: impl FnOnce() -> bool) -> Leaf<'a> {
        match self {
            Leaf::Dated(leaf) if dated() => leaf.instants(rows).unwrap_or(self).clone(),
            leaf => leaf.clone(),
        }
    }

    pub fn null(&self, row: usize) -> bool {
        if let Leaf::Dated(dated) = self {
            return dated.raw().null(row);
        }
        match self {
            Leaf::Any(values) => values.get(row).is_none_or(|v| matches!(v, Variable::Null)),
            Leaf::Picked(_) | Leaf::Stitched(_) => {
                self.source(row).is_none_or(|(leaf, at)| leaf.null(at))
            }
            Leaf::Records(records) => !records.valid(row),
            Leaf::Templated(templated) => templated.template(row).is_none(),
            _ => ColumnBuilder::null_at(&self.column(), row),
        }
    }

    pub fn keep_nulls(&self, rows: &mut [u64]) {
        if let Some((source, positions)) = self.scatter_parts() {
            let column = source.direct();
            for (at, &row) in positions.iter().enumerate() {
                if Bits::get(rows, row) && !source.null_in(column.as_ref(), at) {
                    Bits::set(rows, row, false);
                }
            }
            return;
        }
        let column = self.direct();
        for at in 0..rows.len() {
            let mut word = rows[at];
            while word != 0 {
                let bit = word.trailing_zeros() as usize;
                word &= word - 1;
                if !self.null_in(column.as_ref(), at * 64 + bit) {
                    rows[at] &= !(1u64 << bit);
                }
            }
        }
    }

    fn direct(&self) -> Option<Column<'_>> {
        match self {
            Leaf::Input(_) | Leaf::Typed(_) | Leaf::Masked(_) | Leaf::Scattered(_) => {
                Some(self.column())
            }
            _ => None,
        }
    }

    fn null_in(&self, column: Option<&Column>, row: usize) -> bool {
        match column {
            Some(column) => ColumnBuilder::null_at(column, row),
            None => self.null(row),
        }
    }

    pub fn kept(&self, row: usize, value: &Variable) -> Option<Variable> {
        match self {
            Leaf::Any(values) => {
                let held = values.get(row)?;
                (!Self::shares(held, value) && held == value).then(|| held.clone())
            }
            Leaf::Picked(_) | Leaf::Stitched(_) => {
                let (leaf, at) = self.source(row)?;
                leaf.kept(at, value)
            }
            Leaf::Templated(templated) => templated.equals(row, value).then(|| templated.get(row)),
            Leaf::Records(_) | Leaf::Dated(_) => {
                let held = self.get(row);
                (held == *value).then_some(held)
            }
            _ => Self::holds(&self.column(), row, value).then(|| self.get(row)),
        }
    }

    fn shares(a: &Variable, b: &Variable) -> bool {
        match (a, b) {
            (Variable::Array(x), Variable::Array(y)) => Rc::ptr_eq(x, y),
            (Variable::Object(x), Variable::Object(y)) => Rc::ptr_eq(x, y),
            _ => false,
        }
    }

    fn holds(column: &Column, row: usize, value: &Variable) -> bool {
        let column = column.resolved();
        if !column.valid(row) {
            return matches!(value, Variable::Null);
        }
        match (column.values, value) {
            (Values::Any(values), _) => values
                .get(row)
                .map_or(matches!(value, Variable::Null), |held| held == value),
            (Values::List { child, .. }, Variable::Array(items)) => {
                let items = items.borrow();
                let child = child.column();
                column.range(row).is_some_and(|(start, end)| {
                    end - start == items.len()
                        && (start..end)
                            .zip(items.iter())
                            .all(|(at, item)| Self::holds(&child, at, item))
                })
            }
            (Values::List { .. }, _) => false,
            (Values::Struct { .. }, Variable::Object(_)) => column.variable(row) == *value,
            (Values::Struct { .. }, _) => false,
            (_, Variable::Number(number)) => column.number(row) == Some(*number),
            _ => column.variable(row) == *value,
        }
    }

    pub fn valid_at(&self, row: usize) -> bool {
        match self {
            Leaf::Input(input) => input.column.resolved().valid(row),
            Leaf::Masked(masked) => Bits::get(masked.bits(), row),
            Leaf::Scattered(_) => self.column().valid(row),
            Leaf::Typed(typed) => typed.valid(row),
            Leaf::Any(_) | Leaf::Records(_) => true,
            Leaf::Templated(templated) => templated.template(row).is_some(),
            Leaf::Picked(_) => self.source(row).is_some_and(|(leaf, at)| leaf.valid_at(at)),
            Leaf::Stitched(_) => self.column().valid(row),
            Leaf::Dated(dated) => dated.raw().valid_at(row),
        }
    }

    pub fn validity(&self, rows: usize) -> Vec<u64> {
        match self {
            Leaf::Input(input) => Bits::present(input.column.resolved().validity, rows),
            Leaf::Typed(typed) => match &typed.valid {
                Some(bits) => Bits::window(bits, 0, rows),
                None => Bits::ones(rows),
            },
            Leaf::Any(_) | Leaf::Records(_) => Bits::ones(rows),
            Leaf::Templated(templated) => Bits::window(&templated.valid, 0, rows),
            Leaf::Masked(masked) => Bits::window(masked.bits(), 0, rows),
            Leaf::Scattered(_) => Bits::present(self.column().validity, rows),
            Leaf::Picked(picked) => match picked.dense.get() {
                Some(dense) => dense.validity(rows),
                None => picked.selected_validity().map_or_else(
                    || {
                        Bits::gather(
                            &picked.source.validity(picked.source.len()),
                            &picked.positions,
                        )
                    },
                    |bits| bits.to_vec(),
                ),
            },
            Leaf::Stitched(_) => Bits::present(self.column().validity, rows),
            Leaf::Dated(dated) => dated.raw().validity(rows),
        }
    }

    pub fn presence(&self, rows: usize) -> Option<Vec<u64>> {
        match self {
            Leaf::Masked(masked) => {
                let mut bits = Bits::window(&masked.mask, 0, rows);
                if let Some(inner) = masked.inner.presence(rows) {
                    Bits::and(&mut bits, &inner);
                }
                Some(bits)
            }
            Leaf::Scattered(scattered) => {
                let inner = scattered.inner.presence(scattered.inner.len());
                let mut bits = vec![0u64; rows.div_ceil(64)];
                for (at, &row) in scattered.positions.iter().enumerate() {
                    if row < rows && inner.as_ref().is_none_or(|inner| Bits::get(inner, at)) {
                        Bits::set(&mut bits, row, true);
                    }
                }
                Some(bits)
            }
            Leaf::Picked(picked) => picked
                .source
                .presence(picked.source.len())
                .map(|bits| Bits::gather(&bits, &picked.positions)),
            Leaf::Stitched(stitched) => {
                let parts: Vec<Option<Vec<u64>>> = stitched
                    .sources
                    .iter()
                    .map(|source| source.presence(source.len()))
                    .collect();
                parts.iter().any(Option::is_some).then(|| {
                    Bits::of(rows, |row| {
                        stitched.located.get(row).is_some_and(|&(piece, at)| {
                            parts
                                .get(piece)
                                .is_some_and(|part| part.as_ref().is_none_or(|b| Bits::get(b, at)))
                        })
                    })
                })
            }
            Leaf::Dated(dated) => dated.raw().presence(rows),
            Leaf::Input(input) => input
                .column
                .resolved()
                .validity
                .map(|_| Bits::present(input.column.resolved().validity, rows)),
            Leaf::Records(records) => Some(Bits::window(records.validity(), 0, rows)),
            Leaf::Any(_) | Leaf::Typed(_) | Leaf::Templated(_) => None,
        }
    }

    pub fn present_at(&self, row: usize) -> bool {
        match self {
            Leaf::Masked(masked) => Bits::get(&masked.mask, row) && masked.inner.present_at(row),
            Leaf::Scattered(scattered) => scattered
                .positions
                .iter()
                .enumerate()
                .any(|(at, &target)| target == row && scattered.inner.present_at(at)),
            Leaf::Picked(picked) => picked
                .positions
                .get(row)
                .is_none_or(|&at| picked.source.present_at(at)),
            Leaf::Stitched(_) => self
                .presence(self.len())
                .is_none_or(|bits| Bits::get(&bits, row)),
            Leaf::Dated(dated) => dated.raw().present_at(row),
            Leaf::Input(input) => match input.column.resolved().validity {
                None => true,
                Some((_, usize::MAX)) => true,
                Some((bits, offset)) => Bits::get(bits, offset + row),
            },
            Leaf::Records(records) => Bits::get(records.validity(), row),
            Leaf::Any(_) | Leaf::Typed(_) | Leaf::Templated(_) => true,
        }
    }

    pub fn valued(&self, rows: usize) -> Vec<u64> {
        if let Leaf::Dated(dated) = self {
            return dated.raw().valued(rows);
        }
        match self {
            Leaf::Input(input) if input.rows == rows => input
                .valued
                .get_or_init(|| Self::column_valued(input.column.resolved(), rows))
                .clone(),
            Leaf::Any(values) => Bits::of(rows, |row| {
                values
                    .get(row)
                    .is_some_and(|v| !matches!(v, Variable::Null))
            }),
            Leaf::Picked(picked) => match picked.dense.get() {
                Some(dense) => dense.valued(rows),
                None => picked.selected_values().unwrap_or_else(|| {
                    Bits::gather(
                        &picked.source.valued(picked.source.len()),
                        &picked.positions,
                    )
                }),
            },
            Leaf::Stitched(stitched) => {
                let parts: Vec<Vec<u64>> = stitched
                    .sources
                    .iter()
                    .map(|leaf| leaf.valued(leaf.len()))
                    .collect();
                Bits::of(rows, |row| {
                    stitched.located.get(row).is_some_and(|&(piece, at)| {
                        parts.get(piece).is_some_and(|bits| Bits::get(bits, at))
                    })
                })
            }
            Leaf::Records(_) | Leaf::Templated(_) => Bits::of(rows, |row| !self.null(row)),
            Leaf::Typed(typed) if matches!(typed.values, Store::Coded { ref dict, .. } if !matches!(**dict, Dict::Any(_))) =>
            {
                let Store::Coded { codes, .. } = &typed.values else {
                    return Bits::of(rows, |row| !self.null(row));
                };
                let mut bits: Vec<u64> = codes
                    .get(..rows)
                    .unwrap_or(codes)
                    .chunks(64)
                    .map(|chunk| {
                        chunk
                            .iter()
                            .enumerate()
                            .fold(0u64, |word, (at, c)| word | (u64::from(*c >= 0) << at))
                    })
                    .collect();
                bits.resize(rows.div_ceil(64), 0);
                if let Some(valid) = &typed.valid {
                    bits.iter_mut().zip(valid).for_each(|(b, v)| *b &= v);
                }
                bits
            }
            _ => Self::column_valued(self.column(), rows),
        }
    }

    fn column_valued(column: Column, rows: usize) -> Vec<u64> {
        match column.values {
            Values::Dict { keys, values } => {
                let size = values.column().len();
                if size > rows {
                    return Bits::of(rows, |row| !ColumnBuilder::null_at(&column, row));
                }
                let present: Vec<bool> = (0..size)
                    .map(|code| {
                        values.valid(code)
                            && !matches!(values, Dictionary::Any(v) if v.get(code).is_none_or(|v| matches!(v, Variable::Null)))
                    })
                    .collect();
                let mut bits = Bits::of(rows, |row| {
                    keys.get(row)
                        .and_then(|k| usize::try_from(*k).ok())
                        .and_then(|code| present.get(code))
                        .is_some_and(|p| *p)
                });
                if let Some((valid, offset)) = column.validity {
                    bits.iter_mut()
                        .zip(Bits::window(valid, offset, rows))
                        .for_each(|(b, v)| *b &= v);
                }
                bits
            }
            Values::Text { offsets, data } => {
                let bytes = data.as_bytes();
                let boundary = |o: &i32| {
                    usize::try_from(*o).is_ok_and(|o| {
                        o == bytes.len() || bytes.get(o).is_some_and(|b| (*b as i8) >= -0x40)
                    })
                };
                let formed = offsets.get(..=rows).is_some_and(|window| {
                    window.windows(2).all(|w| w[0] <= w[1]) && window.iter().all(boundary)
                });
                if formed {
                    return match column.validity {
                        None => Bits::ones(rows),
                        Some((bits, offset)) => Bits::window(bits, offset, rows),
                    };
                }
                let mut bits = Bits::of(rows, |row| {
                    offsets
                        .get(row)
                        .zip(offsets.get(row + 1))
                        .is_some_and(|(a, b)| data.get(*a as usize..*b as usize).is_some())
                });
                if let Some((valid, offset)) = column.validity {
                    bits.iter_mut()
                        .zip(Bits::window(valid, offset, rows))
                        .for_each(|(b, v)| *b &= v);
                }
                bits
            }
            Values::Any(_)
            | Values::List { .. }
            | Values::Strs(_)
            | Values::Utf8 { .. }
            | Values::LargeUtf8 { .. } => {
                Bits::of(rows, |row| !ColumnBuilder::null_at(&column, row))
            }
            _ => match column.validity {
                None => Bits::ones(rows),
                Some((bits, offset)) => Bits::window(bits, offset, rows),
            },
        }
    }

    pub fn truthy(&self, row: usize) -> bool {
        if let Leaf::Dated(dated) = self {
            return dated.dense().truthy(row);
        }
        match self {
            Leaf::Any(values) => matches!(values.get(row), Some(Variable::Bool(true))),
            Leaf::Picked(_) | Leaf::Stitched(_) => {
                self.source(row).is_some_and(|(leaf, at)| leaf.truthy(at))
            }
            Leaf::Records(_) => false,
            Leaf::Templated(templated) => {
                matches!(templated.template(row), Some(Literal::Bool(true)))
            }
            _ => {
                let column = self.column();
                column.valid(row) && column.boolean(row) == Some(true)
            }
        }
    }

    pub fn truths(&self, rows: usize) -> Vec<u64> {
        if let Leaf::Dated(dated) = self {
            return dated.dense().truths(rows);
        }
        if let Leaf::Scattered(scattered) = self {
            if scattered.dense.get().is_none() {
                let inner = scattered.inner.truths(scattered.positions.len());
                let mut truths = vec![0u64; rows.div_ceil(64)];
                scattered
                    .positions
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| Bits::get(&inner, *i))
                    .for_each(|(_, &row)| Bits::set(&mut truths, row, true));
                return truths;
            }
        }
        if let Leaf::Typed(_) | Leaf::Input(..) | Leaf::Masked(_) | Leaf::Scattered(_) = self {
            let column = self.column();
            if let Values::Bool { bits, offset } = column.values {
                let mut truths = Bits::window(bits, offset, rows);
                if let Some((valid, at)) = column.validity {
                    truths
                        .iter_mut()
                        .zip(Bits::window(valid, at, rows))
                        .for_each(|(t, v)| *t &= v);
                }
                return truths;
            }
        }
        Bits::of(rows, |row| self.truthy(row))
    }

    pub fn len(&self) -> usize {
        match self {
            Leaf::Input(input) => input.rows,
            Leaf::Masked(masked) => masked.inner.len(),
            Leaf::Scattered(scattered) => scattered.rows,
            Leaf::Any(values) => values.len(),
            Leaf::Typed(typed) => typed.len(),
            Leaf::Picked(picked) => picked.positions.len(),
            Leaf::Stitched(stitched) => stitched.located.len(),
            Leaf::Records(records) => records.rows,
            Leaf::Templated(templated) => templated.codes.len(),
            Leaf::Dated(dated) => dated.raw().len(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_branch_borrows_object_values_without_spreading() {
        let positions: Rc<[usize]> = Rc::from([2, 65]);
        let present: Rc<[u64]> = Rc::from([4, 2]);
        let values: Rc<[Variable]> = Rc::from([Variable::empty_object(), Variable::Null]);
        let source = Leaf::scattered(Leaf::Any(values.clone()), positions.clone(), 66);
        let masked = Leaf::masked(source.clone(), &present);
        let selected = masked.selected_values(&positions, &present).unwrap();
        assert!(std::ptr::eq(selected, values.as_ref()));
        assert!(masked.selected_values(&[0, 65], &present).is_none());
        assert!(masked
            .selected_values(&positions, &Rc::from([4, 0]))
            .is_none());
        assert!(source.scatter_parts().is_some());
    }
}
