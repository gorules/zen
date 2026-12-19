use super::{
    Array, Bits, ColumnBuilder, Dated, Input, List, Masked, Picked, Records, Scattered, Stitched,
    Store,
};
use crate::compiled::core::list::Positions;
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
    List(Rc<List<'a>>),
    Records(Rc<Records<'a>>),
    Dated(Rc<Dated<'a>>),
}

impl<'a> Leaf<'a> {
    pub fn records(&self) -> Option<Rc<Records<'a>>> {
        if let Leaf::Dated(dated) = self {
            return dated.dense().records();
        }
        match self {
            Leaf::Records(records) => Some(records.clone()),
            Leaf::Picked(picked) => {
                if picked.dense.get().is_none() {
                    let selected = picked.source.records()?.select(&picked.positions)?;
                    let _ = picked.dense.set(Leaf::Records(Rc::new(selected)));
                }
                match picked.dense.get()? {
                    Leaf::Records(records) => Some(records.clone()),
                    _ => None,
                }
            }
            Leaf::Scattered(scattered) => {
                if scattered.dense.get().is_none() {
                    let spread = scattered
                        .inner
                        .records()?
                        .spread(&scattered.positions, scattered.rows)?;
                    let _ = scattered.dense.set(Leaf::Records(Rc::new(spread)));
                    crate::compiled::census::Census::movement("full scatter", scattered.rows, 0);
                }
                match scattered.dense.get()? {
                    Leaf::Records(records) => Some(records.clone()),
                    _ => None,
                }
            }
            Leaf::Masked(masked) => {
                let Leaf::Records(records) = &masked.inner else {
                    return None;
                };
                let valid = records
                    .valid
                    .iter()
                    .zip(masked.bits().iter())
                    .map(|(v, m)| v & m)
                    .collect();
                Some(Rc::new(records.masked(valid)))
            }
            _ => None,
        }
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
        if let Leaf::Masked(previous) = &inner {
            let mut bits = Bits::window(&previous.mask, 0, rows);
            Bits::and(&mut bits, mask);
            bits.iter_mut().skip(mask.len()).for_each(|word| *word = 0);
            if bits.as_slice() == previous.mask.as_ref() {
                return inner;
            }
            return Self::masked(previous.inner.clone(), &bits.into());
        }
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
            return dated.active().all_valid();
        }
        match self {
            Leaf::Input(input) => input.column.resolved().validity.is_none(),
            Leaf::Typed(typed) => typed.valid.is_none(),
            Leaf::Any(_) => true,
            _ => false,
        }
    }

    pub fn scattered(inner: Leaf<'a>, positions: Rc<[usize]>, rows: usize) -> Leaf<'a> {
        // A sparse descriptor supports binary search. Arbitrary and
        // repeated destinations use the existing direct row mapping.
        if inner.contains_stitch() || positions.windows(2).any(|w| w[0] >= w[1]) {
            let mut map = vec![(1, 0); rows];
            for (i, &row) in positions.iter().enumerate() {
                map[row] = (0, i);
            }
            return Self::stitched(vec![inner, Self::missing()], map.into());
        }
        Leaf::Scattered(Rc::new(Scattered {
            present: OnceCell::new(),
            inner,
            positions,
            rows,
            dense: OnceCell::new(),
        }))
    }

    // Selections over dynamic cells already have stable identity. Keep
    // sparse overlays intact when another stage exposes the same path.
    pub(crate) fn stable_cells(&self) -> bool {
        match self {
            Self::Any(_) => true,
            Self::Input(i) => matches!(i.column.resolved().values, Values::Any(_)),
            Self::Typed(a) => matches!(&a.values, Store::Any(_)),
            Self::Masked(m) => m.inner.stable_cells(),
            Self::Picked(p) => p.source.stable_cells(),
            Self::Scattered(s) => s.inner.stable_cells(),
            Self::Stitched(s) => s.sources.iter().all(Self::stable_cells),
            _ => false,
        }
    }

    // A native struct is synthesized on access. Where an alias can
    // observe identity, bind it once before sharing the selection.
    pub fn reconstructs_object(&self) -> bool {
        match self {
            Leaf::Input(i) => {
                let mut column = i.column.resolved();
                while let Values::Dict { values, .. } = column.values {
                    column = values.column().resolved();
                }
                matches!(column.values, Values::Struct { .. })
            }
            Leaf::Stitched(s) => s.sources.iter().any(Leaf::reconstructs_object),
            Leaf::Dated(d) => d.raw().reconstructs_object(),
            Leaf::Picked(p) => p.source.reconstructs_object(),
            Leaf::Masked(m) => m.inner.reconstructs_object(),
            Leaf::Scattered(s) => s.inner.reconstructs_object(),
            _ => false,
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
            (Leaf::List(a), Leaf::List(b)) => Rc::ptr_eq(a, b),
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
        let column = scattered.inner.materialize_column();
        let mut valid = vec![0u64; rows.div_ceil(64)];
        for (i, &row) in positions.iter().enumerate() {
            if column.valid(i) {
                Bits::set(&mut valid, row, true);
            }
        }
        let values = match column.values {
            Values::Scaled { mant, scale } if positions.len() <= mant.len().min(scale.len()) => {
                let (mut m, mut s) = (vec![0i64; rows], vec![0u8; rows]);
                for (i, &row) in positions.iter().enumerate() {
                    m[row] = mant[i];
                    s[row] = scale[i];
                }
                Store::Scaled { mant: m, scale: s }
            }
            Values::Dec(values) if positions.len() <= values.len() => {
                let mut out = vec![Decimal::ZERO; rows];
                for (i, &row) in positions.iter().enumerate() {
                    out[row] = values[i];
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
            descriptor: Default::default(),
            column,
            rows,
            valued: OnceCell::new(),
        }))
    }

    fn missing() -> Self {
        // A hole has no payload and must not make a scalar selection opaque.
        Self::input(
            Column::with_validity(
                Values::Bool {
                    bits: &[0],
                    offset: 0,
                },
                &[0],
                0,
            ),
            1,
        )
    }

    fn contains_stitch(&self) -> bool {
        match self {
            Leaf::Stitched(_) => true,
            Leaf::Picked(p) => p.source.contains_stitch(),
            Leaf::Masked(m) => m.inner.contains_stitch(),
            _ => false,
        }
    }

    // Uniform selections share one descriptor, including scattered parents.
    pub(crate) fn base(&self) -> Option<&Self> {
        match self {
            Self::Masked(m) => m.inner.base(),
            Self::Picked(p) => p.source.base(),
            Self::Scattered(s) => s.inner.base(),
            Self::Dated(d) => d.dense().base(),
            Self::Stitched(_) => None,
            _ => Some(self),
        }
    }

    // Resolve through masks and selections together. A missing field
    // has no origin. An explicit null still has its source position.
    pub(crate) fn origin(&self, row: usize) -> Option<(&Self, usize)> {
        match self {
            Self::Masked(m) if !Bits::get(&m.mask, row) => None,
            Self::Masked(m) => m.inner.origin(row),
            Self::Picked(p) => p.source.origin(p.positions.at(row)),
            Self::Scattered(s) => s.inner.origin(s.positions.binary_search(&row).ok()?),
            Self::Stitched(s) => {
                let (piece, at) = s.located[row];
                s.sources[piece].origin(at)
            }
            _ => Some((self, row)),
        }
    }

    pub fn stitched(sources: Vec<Leaf<'a>>, located: Rc<[(usize, usize)]>) -> Leaf<'a> {
        let (sources, located) = if sources.iter().any(Self::contains_stitch) {
            let mut ids = ahash::HashMap::default();
            let mut flat = Vec::new();
            let mut missing = None;
            let positions = located
                .iter()
                .map(|&(piece, row)| {
                    let Some((leaf, at)) = sources[piece].origin(row) else {
                        return *missing.get_or_insert_with(|| {
                            flat.push(Self::missing());
                            (flat.len() - 1, 0)
                        });
                    };
                    let index = *ids.entry(std::ptr::from_ref(leaf)).or_insert_with(|| {
                        flat.push(leaf.clone());
                        flat.len() - 1
                    });
                    (index, at)
                })
                .collect();
            (flat, positions)
        } else {
            (sources, located)
        };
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
            Leaf::Picked(picked) => {
                (row < picked.positions.len()).then(|| (&picked.source, picked.positions.at(row)))
            }
            _ => Some((self, row)),
        }
    }

    pub fn materialize(&self, row: usize) -> Variable {
        match self {
            Leaf::Masked(m) if !Bits::get(&m.mask, row) => Variable::Null,
            Leaf::Masked(m) => m.inner.materialize(row),
            Leaf::Any(values) => values.get(row).cloned().unwrap_or(Variable::Null),
            Leaf::Scattered(s) => s
                .positions
                .binary_search(&row)
                .map_or(Variable::Null, |at| s.inner.materialize(at)),
            Leaf::Picked(_) | Leaf::Stitched(_) => self
                .source(row)
                .map_or(Variable::Null, |(leaf, at)| leaf.materialize(at)),
            Leaf::Records(records) => records.materialize(row),
            Leaf::List(list) => list.materialize(row),
            Leaf::Dated(dated) => dated.materialize(row),
            _ => super::materialize_native(self.materialize_column(), row),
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
            Leaf::List(_) => false,
            Leaf::Any(values) => values.iter().any(|v| matches!(v, Variable::Object(_))),
            Leaf::Picked(picked) => picked.source.objects(),
            Leaf::Stitched(stitched) => stitched.sources.iter().any(Leaf::objects),
            Leaf::Records(records) => records.fields.iter().any(|(path, leaf, _)| {
                path.as_str()
                    .split('.')
                    .any(|key| zen_types::path::DotPath::unescape(key).starts_with('$'))
                    || leaf.objects()
            }),
            Leaf::Masked(masked) if matches!(masked.inner, Leaf::Records(_)) => {
                masked.inner.objects()
            }
            Leaf::Scattered(scattered) if matches!(scattered.inner, Leaf::Records(_)) => {
                scattered.inner.objects()
            }
            _ => match self.materialize_column().values {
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
            Leaf::Typed(_) | Leaf::Input(_) => {
                Self::keyed_values(&self.materialize_column().values, keys)
            }
            Leaf::Masked(masked) => masked.inner.holds_key(keys),
            Leaf::Scattered(scattered) => scattered.inner.holds_key(keys),
            Leaf::Picked(picked) => picked.source.holds_key(keys),
            Leaf::Stitched(stitched) => {
                stitched.sources.iter().any(|source| source.holds_key(keys))
            }
            Leaf::Records(records) => records.fields.iter().any(|(path, leaf, _)| {
                path.as_str()
                    .split('.')
                    .any(|key| keys.contains(&zen_types::path::DotPath::unescape(key).as_ref()))
                    || leaf.holds_key(keys)
            }),
            Leaf::Dated(dated) => dated.dense().holds_key(keys),
            Leaf::List(list) => list.child.holds_key(keys),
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
            Leaf::Masked(masked) => masked.inner.objectless(),
            Leaf::Scattered(scattered) => scattered.inner.objectless(),
            Leaf::Picked(picked) => picked.source.objectless(),
            Leaf::Stitched(stitched) => stitched.sources.iter().all(Leaf::objectless),
            Leaf::Records(_) => false,
            Leaf::Dated(dated) => dated.dense().objectless(),
            Leaf::List(_) => true,
        }
    }

    // Inspect the physical sources of a selection without gathering its
    // payloads or materializing record rows.
    pub(crate) fn any_storage(&self, test: fn(Column<'_>) -> bool) -> bool {
        match self {
            Leaf::Input(_) | Leaf::Any(_) | Leaf::Typed(_) => test(self.materialize_column()),
            Leaf::Masked(masked) => masked.inner.any_storage(test),
            Leaf::Scattered(scattered) => scattered.inner.any_storage(test),
            Leaf::Picked(picked) => picked.source.any_storage(test),
            Leaf::Stitched(stitched) => stitched.sources.iter().any(|s| s.any_storage(test)),
            Leaf::Records(records) => records.fields.iter().any(|(_, f, _)| f.any_storage(test)),
            Leaf::Dated(dated) => dated.active().any_storage(test),
            Leaf::List(list) => list.child.any_storage(test),
        }
    }

    pub fn scalar(&self) -> bool {
        if let Leaf::Dated(dated) = self {
            return dated.dense().scalar();
        }
        match self {
            Leaf::Typed(typed) => match &typed.values {
                Store::Scaled { .. } | Store::Dec(_) | Store::Bool(_) | Store::Text { .. } => true,
                Store::Coded { .. } => true,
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

    // Stable cells represent actual aliases. Caches of reconstructed
    // records and lists do not. Gathering a cached shell twice must create
    // two independent containers, even if its children are all primitive.
    pub(super) fn gather_source(&self) -> Option<Column<'_>> {
        if matches!(self.base(), Some(Self::Records(_) | Self::List(_))) {
            return None;
        }
        let column = self.materialize_column();
        (!matches!(column.values, Values::Any(_)) || self.stable_cells()).then_some(column)
    }

    fn dense(&self, positions: &[usize]) -> Leaf<'a> {
        match self {
            Leaf::Any(values) => Leaf::Any(positions.iter().map(|&i| values[i].clone()).collect()),
            Leaf::Typed(typed) => Leaf::typed(typed.pick(positions)),
            Leaf::Input(input) => Leaf::typed(Array::gather(&input.column.resolved(), positions)),
            Leaf::Masked(_) | Leaf::Scattered(_) => {
                if let Some(column) = self.gather_source() {
                    return Leaf::typed(Array::gather(&column, positions));
                }
                let mut array =
                    Array::from_values(positions.iter().map(|&i| self.materialize(i)).collect());
                let valid = Bits::gather(&self.validity(self.len()), positions);
                if !Bits::full(&valid, 0, positions.len()) {
                    array.valid = Some(valid);
                }
                Leaf::typed(array)
            }
            Leaf::Records(records) => match records.pick(positions) {
                Some(selected) => Leaf::Records(Rc::new(selected)),
                None => Leaf::Any(positions.iter().map(|&i| records.materialize(i)).collect()),
            },
            Leaf::Dated(dated) => dated.dense().dense(positions),
            Leaf::List(list) => Leaf::Any(positions.iter().map(|&i| list.materialize(i)).collect()),
            Leaf::Picked(picked) => {
                let composed: Vec<usize> =
                    positions.iter().map(|&i| picked.positions.at(i)).collect();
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

    pub fn scalars(&self) -> Option<(Column<'_>, bool)> {
        if let Leaf::Dated(dated) = self {
            return dated.dense().scalars();
        }
        if matches!(self, Leaf::Any(_) | Leaf::Records(_) | Leaf::List(_)) {
            return None;
        }
        let column = self.materialize_column();
        let text = matches!(
            column.values,
            Values::Utf8 { .. } | Values::Text { .. } | Values::LargeUtf8 { .. } | Values::Strs(_)
        ) || matches!(column.values, Values::Dict { values, .. } if matches!(values, Dictionary::Text { .. }));
        let number = matches!(column.values, Values::Scaled { .. } | Values::I64(_));
        (text || number).then_some((column, text))
    }

    pub fn pick(&self, positions: &Rc<[usize]>) -> Leaf<'a> {
        self.indexed(positions, None)
    }

    pub fn indexed(&self, positions: &Rc<[usize]>, codes: Option<Rc<[i32]>>) -> Leaf<'a> {
        self.select_with(Positions::Rows(positions.clone()), codes)
    }

    pub fn select(&self, positions: &Positions) -> Self {
        self.select_with(positions.clone(), None)
    }

    fn select_with(&self, positions: Positions, codes: Option<Rc<[i32]>>) -> Self {
        crate::compiled::census::Census::movement("gather view", positions.len(), 0);
        // Keep ranges intact through further projections. Point selections
        // over a range still touch only the requested items.
        let (source, positions, codes) = match self {
            Leaf::Picked(picked) => (
                picked.source.clone(),
                positions.through(&picked.positions),
                None,
            ),
            _ => (self.clone(), positions, codes),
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
    // use materialize_lane_column. Metadata probes receive read().
    pub fn materialize_column(&self) -> Column<'_> {
        match self {
            Leaf::Input(input) => input.column.resolved(),
            Leaf::Scattered(scattered) => scattered
                .dense
                .get_or_init(|| Self::spread(scattered))
                .materialize_column(),
            Leaf::Masked(masked) => Column {
                values: masked.inner.materialize_column().values,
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
                    picked.source.dense(picked.positions.dense())
                })
                .materialize_column(),
            Leaf::Stitched(stitched) => stitched
                .dense
                .get_or_init(|| self.dense(&(0..stitched.located.len()).collect::<Vec<_>>()))
                .materialize_column(),
            Leaf::Records(records) => Column::new(Values::Any(records.dense())),
            Leaf::Dated(dated) => dated.dense().materialize_column(),
            Leaf::List(list) => Column::new(Values::Any(list.dense())),
        }
    }

    pub fn null(&self, row: usize) -> bool {
        if let Leaf::Dated(dated) = self {
            return dated.raw().null(row);
        }
        match self {
            Leaf::Masked(m) => !Bits::get(&m.mask, row) || m.inner.null(row),
            Leaf::Any(values) => values.get(row).is_none_or(|v| matches!(v, Variable::Null)),
            Leaf::Scattered(s) => s
                .positions
                .binary_search(&row)
                .map_or(true, |i| s.inner.null(i)),
            Leaf::Picked(_) | Leaf::Stitched(_) => {
                self.source(row).is_none_or(|(leaf, at)| leaf.null(at))
            }
            Leaf::Records(records) => !records.valid(row),
            Leaf::List(list) => !Bits::get(&list.valid, row),
            _ => ColumnBuilder::null_at(&self.materialize_column(), row),
        }
    }

    pub fn validity(&self, rows: usize) -> Vec<u64> {
        match self {
            Leaf::Input(input) => Bits::present(input.column.resolved().validity, rows),
            Leaf::Typed(typed) => match &typed.valid {
                Some(bits) => Bits::window(bits, 0, rows),
                None => Bits::ones(rows),
            },
            Leaf::Any(_) | Leaf::Records(_) | Leaf::List(_) => Bits::ones(rows),
            Leaf::Masked(masked) => Bits::window(masked.bits(), 0, rows),
            Leaf::Scattered(_) => Bits::present(self.materialize_column().validity, rows),
            Leaf::Picked(picked) => match picked.dense.get() {
                Some(dense) => dense.validity(rows),
                None => picked.selected_validity().map_or_else(
                    || {
                        picked
                            .positions
                            .gather(&picked.source.validity(picked.source.len()))
                    },
                    |bits| bits.to_vec(),
                ),
            },
            Leaf::Stitched(_) => Bits::present(self.materialize_column().validity, rows),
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
            Leaf::Picked(picked) => match &picked.source {
                Leaf::Input(input) => input
                    .column
                    .resolved()
                    .validity
                    .and_then(|_| picked.selected_validity().map(|bits| bits.to_vec())),
                source => source
                    .presence(source.len())
                    .map(|bits| picked.positions.gather(&bits)),
            },
            Leaf::Stitched(_) => {
                let bits = Bits::of(rows, |row| self.present_at(row));
                (!Bits::full(&bits, 0, rows)).then_some(bits)
            }
            Leaf::Dated(dated) => dated.raw().presence(rows),
            Leaf::Input(input) => input
                .column
                .resolved()
                .validity
                .map(|_| Bits::present(input.column.resolved().validity, rows)),
            Leaf::Records(records) => Some(Bits::window(records.validity(), 0, rows)),
            Leaf::List(list) => Some(Bits::window(&list.valid, 0, rows)),
            Leaf::Any(_) | Leaf::Typed(_) => None,
        }
    }

    /// A literal object always contains its named fields. Projected
    /// missing values become explicit nulls, without changing source masks.
    pub fn explicit(self) -> Self {
        let n = self.len();
        let Some(present) = self.presence(n) else {
            return self;
        };
        if Bits::full(&present, 0, n) {
            return self;
        }
        if Bits::none(&present) {
            return Self::nulls(n);
        }
        let mapping = (0..n)
            .map(|row| {
                if Bits::get(&present, row) {
                    (0, row)
                } else {
                    (1, 0)
                }
            })
            .collect();
        Self::stitched(vec![self, Self::nulls(1)], mapping)
    }

    pub fn present_at(&self, row: usize) -> bool {
        match self {
            Leaf::Masked(masked) => Bits::get(&masked.mask, row) && masked.inner.present_at(row),
            Leaf::Scattered(scattered) => {
                let mask = scattered
                    .present
                    .get_or_init(|| self.presence(scattered.rows).expect("sparse column"));
                Bits::get(mask, row)
            }
            Leaf::Picked(picked) => {
                row >= picked.positions.len() || picked.source.present_at(picked.positions.at(row))
            }
            Leaf::Stitched(_) => self
                .source(row)
                .is_some_and(|(part, at)| part.present_at(at)),
            Leaf::Dated(dated) => dated.raw().present_at(row),
            Leaf::Input(input) => match input.column.resolved().validity {
                None => true,
                Some((_, usize::MAX)) => true,
                Some((bits, offset)) => Bits::get(bits, offset + row),
            },
            Leaf::Records(records) => Bits::get(records.validity(), row),
            Leaf::List(list) => Bits::get(&list.valid, row),
            Leaf::Any(_) | Leaf::Typed(_) => true,
        }
    }

    // A full validity bitmap alone is insufficient. Dynamic values, dictionary
    // codes and text offsets can still produce null even on a valid row.
    // Only return true when presence and a value are both guaranteed.
    pub(in crate::compiled) fn dense_values(&self) -> bool {
        match self {
            Leaf::Typed(a) => {
                a.valid.is_none()
                    && matches!(
                        a.values,
                        Store::Scaled { .. }
                            | Store::Dec(_)
                            | Store::Bool(_)
                            | Store::Date(_)
                            | Store::List { .. }
                    )
            }
            Leaf::Input(input) => {
                let column = input.column;
                column.validity.is_none()
                    && matches!(
                        column.values,
                        Values::I64(_)
                            | Values::Dec(_)
                            | Values::Bool { .. }
                            | Values::Strs(_)
                            | Values::Date(_)
                            | Values::Struct { .. }
                            | Values::List { .. }
                    )
                    && column.len() >= input.rows
            }
            Leaf::Records(records) => Bits::full(records.validity(), 0, records.rows),
            Leaf::List(list) => Bits::full(&list.valid, 0, self.len()),
            Leaf::Dated(dated) => dated.raw().dense_values(),
            _ => false,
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
            Leaf::Masked(masked) => {
                let mut bits = masked.inner.valued(rows);
                Bits::and(&mut bits, &masked.mask);
                bits.iter_mut()
                    .skip(masked.mask.len())
                    .for_each(|word| *word = 0);
                bits
            }
            Leaf::Scattered(scattered) => {
                let inner = scattered.inner.valued(scattered.inner.len());
                let mut bits = vec![0; rows.div_ceil(64)];
                for i in Bits::rows(&inner) {
                    Bits::on(&mut bits, scattered.positions[i]);
                }
                bits
            }
            Leaf::Picked(picked) => match picked.dense.get() {
                Some(dense) => dense.valued(rows),
                None => picked.selected_values().unwrap_or_else(|| {
                    picked
                        .positions
                        .gather(&picked.source.valued(picked.source.len()))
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
            Leaf::Records(_) | Leaf::List(_) => Bits::of(rows, |row| !self.null(row)),
            Leaf::Typed(typed) if matches!(typed.values, Store::Coded { .. }) => {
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
            _ => Self::column_valued(self.materialize_column(), rows),
        }
    }

    fn column_valued(column: Column, rows: usize) -> Vec<u64> {
        match column.values {
            // A code outside the advertised length can still address a
            // valid empty list or struct. Nested codes have further masks.
            Values::Dict {
                values: Dictionary::Column(_),
                ..
            } => Bits::of(rows, |row| !column.null(row)),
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
            Values::I64(v) if rows > v.len() => Bits::of(rows, |row| !column.null(row)),
            Values::Dec(v) if rows > v.len() => Bits::of(rows, |row| !column.null(row)),
            Values::Scaled { mant, scale } if rows > mant.len().min(scale.len()) => {
                Bits::of(rows, |row| !column.null(row))
            }
            Values::F64(_)
            | Values::Date(_)
            | Values::Any(_)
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
            return dated.active().truthy(row);
        }
        match self {
            Leaf::Any(values) => matches!(values.get(row), Some(Variable::Bool(true))),
            Leaf::Scattered(s) => s
                .positions
                .binary_search(&row)
                .is_ok_and(|i| s.inner.truthy(i)),
            Leaf::Masked(m) => Bits::get(&m.mask, row) && m.inner.truthy(row),
            Leaf::Picked(_) | Leaf::Stitched(_) => {
                self.source(row).is_some_and(|(leaf, at)| leaf.truthy(at))
            }
            Leaf::Records(_) | Leaf::List(_) => false,
            _ => {
                let column = self.materialize_column();
                column.valid(row) && column.boolean(row) == Some(true)
            }
        }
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
            Leaf::List(list) => list.offsets.len() - 1,
            Leaf::Dated(dated) => dated.raw().len(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masked_rejoins_compose_positions_without_retaining_prior_joins() {
        let input = Leaf::Any(Rc::from([
            Variable::Bool(true),
            Variable::Null,
            Variable::Bool(false),
        ]));
        let mut value = Leaf::stitched(vec![input], Rc::from([(0, 0), (0, 1), (0, 2)]));
        for _ in 0..32 {
            let reversed = value.pick(&Rc::from([2, 1, 0]));
            let right = Leaf::masked(reversed, &Rc::from([0b110]));
            let left = Leaf::masked(value, &Rc::from([0b011]));
            value = Leaf::stitched(vec![left, right], Rc::from([(1, 2), (0, 1), (1, 0)]));
            let Leaf::Stitched(join) = &value else {
                unreachable!()
            };
            assert!(!join.sources.iter().any(Leaf::contains_stitch));
            assert!(join.dense.get().is_none());
            assert_eq!(value.presence(3), Some(vec![3]));
            assert_eq!(value.valued(3), vec![1]);
            assert!(!value.reconstructs_object());
        }
        let out = Leaf::scattered(value, Rc::from([1, 65, 67]), 68);
        assert_eq!(out.presence(68), Some(vec![2, 2]));
        assert_eq!(out.valued(68), vec![2, 0]);
        assert_eq!(out.materialize(1), Variable::Bool(true));
        assert_eq!(out.materialize(65), Variable::Null);
        assert_eq!(out.materialize_column().variable(1), Variable::Bool(true));
    }

    #[test]
    fn sparse_scalar_joins_keep_scalar_metadata() {
        let values = Leaf::input(
            Column::new(Values::Bool {
                bits: &[1],
                offset: 0,
            }),
            2,
        );
        let join = Leaf::stitched(vec![values], Rc::from([(0, 1), (0, 0)]));
        let out = Leaf::scattered(join, Rc::from([1, 3]), 4);
        assert!(out.scalar());
        assert_eq!(out.presence(4), Some(vec![10]));
        assert_eq!(out.materialize_column().variable(3), Variable::Bool(true));
        assert!(out.scalar());
        let masked = Leaf::masked(out, &Rc::from([2]));
        let next = Leaf::stitched(vec![masked], Rc::from([(0, 1), (0, 3)]));
        assert!(next.scalar());
        assert_eq!(next.presence(2), Some(vec![1]));
        assert_eq!(next.materialize_column().variable(0), Variable::Bool(false));
        assert!(next.scalar());
    }

    #[test]
    fn stacked_masks_intersect_short_windows() {
        let inner = Leaf::masked(
            Leaf::Any(vec![Variable::Bool(true); 67].into()),
            &Rc::from([3, 7]),
        );
        let outer = Leaf::masked(inner, &Rc::from([2]));
        assert_eq!(outer.presence(67), Some(vec![2, 0]));
        assert_eq!(outer.materialize(65), Variable::Null);
    }

    #[test]
    fn masked_selection_keeps_scattered_objects_and_explicit_nulls() {
        let positions: Rc<[usize]> = Rc::from([2, 65]);
        let values = Leaf::Any(Rc::from([Variable::empty_object(), Variable::Null]));
        let source = Leaf::scattered(values, positions.clone(), 66);
        let masked = Leaf::masked(source, &Rc::from([4, 2]));
        let selected = masked.pick(&positions);
        assert_eq!(selected.presence(2), Some(vec![3]));
        assert_eq!(selected.valued(2), vec![1]);
        assert_eq!(selected.materialize(0), Variable::empty_object());
        assert_eq!(selected.materialize(1), Variable::Null);
    }
}
