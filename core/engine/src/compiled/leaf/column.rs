use super::records::packed::{DecodedLists, NativeReceivers, Origin};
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

impl<'a> Input<'a> {
    pub(crate) fn origin(&self) -> Option<Origin<'_, 'a>> {
        Some(match self.receivers.get()? {
            NativeReceivers::Packed(list) => Origin::Packed(list),
            NativeReceivers::Decoded(list) => Origin::Decoded(list),
            NativeReceivers::Members(_) => return None,
        })
    }

    pub(crate) fn structural_member(&self, slot: usize, column: Column<'a>) -> Leaf<'a> {
        let members = self
            .receivers
            .get_or_init(|| NativeReceivers::Members(Default::default()));
        let NativeReceivers::Members(members) = members else {
            unreachable!("native parent")
        };
        members
            .borrow_mut()
            .entry(slot)
            .or_insert_with(|| Leaf::input(column, self.rows))
            .clone()
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Leaf<'a> {
    Scattered(Rc<Scattered<'a>>),
    Masked(Rc<Masked<'a>>),
    Input(Rc<Input<'a>>),
    Any(Rc<[Variable]>),
    Typed(Rc<Array>),
    Picked(Rc<Picked<'a>>),
    Stitched(Rc<Stitched<'a>>),
    Object(Rc<crate::compiled::runtime::Object<'a>>),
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

    // Only a complete, unmasked dynamic buffer can become a public column
    // in place. A selected view must seal its logical positions first, even
    // if it happens to own the last reference to the source.
    pub(crate) fn unique_cells(&mut self) -> Option<&mut [Variable]> {
        match self {
            Self::Any(values) => Rc::get_mut(values),
            Self::Typed(array) => {
                let array = Rc::get_mut(array)?;
                match &mut array.values {
                    Store::Any(values) if array.valid.is_none() && array.rows == values.len() => {
                        Some(values.as_mut_slice())
                    }
                    _ => None,
                }
            }
            _ => None,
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

    // Metadata-only guarantee. Deferred decimals and dates can lose
    // presence on conversion. A float that cannot convert is present null.
    pub(crate) fn unmasked(column: Column<'_>) -> bool {
        column.validity.is_none()
            && !matches!(column.values, Values::Decimal128(_) | Values::Temporal(_))
    }

    fn all_valid(&self) -> bool {
        if let Leaf::Dated(dated) = self {
            return dated.active().all_valid();
        }
        match self {
            Leaf::Input(input) => Self::unmasked(input.column),
            Leaf::Typed(typed) => typed.valid.is_none(),
            Leaf::Any(_) | Leaf::Object(_) => true,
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

    // A direct path output can retain an unmaterialized record and its
    // selection. Dynamic values and normalized dates keep Lane's export
    // convention. Never force a lazy date conversion to test this.
    pub(crate) fn structural(&self) -> bool {
        match self {
            Self::Object(_) => true,
            Self::Picked(p) => p.source.structural(),
            Self::Masked(m) => m.inner.structural(),
            Self::Scattered(s) => s.inner.structural(),
            _ => false,
        }
    }

    // Selections over dynamic cells already have stable identity. Keep
    // sparse overlays intact when another stage exposes the same path.
    pub(crate) fn stable_cells(&self) -> bool {
        match self {
            Self::Any(_) => true,
            Self::Input(i) => matches!(i.column.values, Values::Any(_)),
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
        self.reconstructs(false)
    }

    // Only a whole-container escape needs this guard. Resolving a scalar
    // member of a native parent must not force its siblings into cells.
    pub(crate) fn reconstructs_at(&self, path: &str) -> bool {
        if path.is_empty() {
            return self.reconstructs(true);
        }
        match self {
            Self::Input(input) => {
                let mut column = input.column;
                for (depth, name) in path.split('.').enumerate() {
                    while let Values::Dict { values, .. } = column.values {
                        column = values.column();
                    }
                    let Values::Struct { fields, .. } = column.values else {
                        return false;
                    };
                    let name = zen_types::path::DotPath::unescape(name);
                    // A descriptor is local to one level of a struct.
                    let field = if depth == 0 {
                        input.descriptor.member(fields, &name)
                    } else {
                        crate::compiled::runtime::Descriptor::default().member(fields, &name)
                    };
                    column = match field {
                        Ok(Some(field)) => field,
                        Ok(None) => return false,
                        Err(()) => return true,
                    };
                }
                while let Values::Dict { values, .. } = column.values {
                    column = values.column();
                }
                matches!(column.values, Values::Struct { .. } | Values::List { .. })
            }
            Self::Object(object) => object
                .stored_member(path)
                .is_none_or(|field| field.reconstructs(true)),
            Self::Stitched(s) => s.sources.iter().any(|part| part.reconstructs_at(path)),
            Self::Dated(d) => d.raw().reconstructs_at(path),
            Self::Picked(p) => p.source.reconstructs_at(path),
            Self::Masked(m) => m.inner.reconstructs_at(path),
            Self::Scattered(s) => s.inner.reconstructs_at(path),
            _ => false,
        }
    }

    pub(super) fn reconstructs(&self, lists: bool) -> bool {
        match self {
            Leaf::Input(i) => {
                let mut column = i.column;
                while let Values::Dict { values, .. } = column.values {
                    column = values.column();
                }
                matches!(column.values, Values::Struct { .. })
                    || lists && matches!(column.values, Values::List { .. })
            }
            Leaf::Stitched(s) => s.sources.iter().any(|part| part.reconstructs(lists)),
            Leaf::Object(_) => true,
            Leaf::Dated(d) => d.raw().reconstructs(lists),
            Leaf::Picked(p) => p.source.reconstructs(lists),
            Leaf::Masked(m) => m.inner.reconstructs(lists),
            Leaf::Scattered(s) => s.inner.reconstructs(lists),
            Leaf::Records(_) | Leaf::List(_) => lists,
            Leaf::Typed(a) => lists && matches!(a.store(), Store::List { .. }),
            Leaf::Any(_) => false,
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
            (Leaf::Object(a), Leaf::Object(b)) => Rc::ptr_eq(a, b),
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
            receivers: OnceCell::new(),
            column,
            rows,
            valued: OnceCell::new(),
            bound: OnceCell::new(),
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

    pub(crate) fn any_records(&self, test: impl Fn(Origin<'_, 'a>) -> bool + Copy) -> bool {
        match self {
            Self::Records(r) => test(Origin::Packed(r)),
            Self::Input(i) => match i.receivers.get() {
                Some(NativeReceivers::Members(members)) => {
                    members.borrow().values().any(|leaf| leaf.any_records(test))
                }
                _ => i.origin().is_some_and(test),
            },
            Self::Masked(m) => m.inner.any_records(test),
            Self::Picked(p) => p.source.any_records(test),
            Self::Scattered(s) => s.inner.any_records(test),
            Self::Stitched(s) => s.sources.iter().any(|leaf| leaf.any_records(test)),
            Self::Dated(d) => !std::ptr::eq(d.active(), d.raw()) && d.active().any_records(test),
            _ => false,
        }
    }

    pub(crate) fn native_receivers(&self) -> Option<&NativeReceivers<'a>> {
        let base = self.base()?;
        let Self::Input(input) = base else {
            return None;
        };
        input.column.items()?;
        Some(input.receivers.get_or_init(|| {
            let Some(Self::Records(list)) = base.listed(None) else {
                return NativeReceivers::Decoded(Box::new(DecodedLists::new(input.column)));
            };
            crate::compiled::census::Census::domain("native item receivers", base.len(), 0);
            NativeReceivers::Packed(list)
        }))
    }

    pub(crate) fn bound_receivers(&self) -> Option<&Rc<Records<'a>>> {
        match self {
            Self::Input(i) => i.receivers.get()?.packed(),
            Self::Records(r) => Some(r),
            _ => None,
        }
    }

    // Unlike an ordinary column gather, a list binding can use one
    // offset dictionary for every piece of a non-identity rejoin.
    pub(crate) fn list_base(&self) -> Option<&Self> {
        self.base().or_else(|| self.stitched_list())
    }

    fn stitched_list(&self) -> Option<&Self> {
        match self {
            Self::Masked(m) => m.inner.stitched_list(),
            Self::Picked(p) => p.source.stitched_list(),
            Self::Scattered(s) => s.inner.stitched_list(),
            Self::Stitched(s) => {
                let (first, others) = s.sources.split_first()?;
                let base = first.stitched_list()?;
                others
                    .iter()
                    .all(|leaf| leaf.stitched_list().is_some_and(|b| b.same(base)))
                    .then_some(base)
            }
            Self::Records(_) | Self::List(_) => Some(self),
            _ => None,
        }
    }

    pub(crate) fn escaped_origin(&self, row: usize) -> Option<(Origin<'_, 'a>, usize)> {
        match self.origin(row)? {
            (Self::Records(records), at) => Some((Origin::Packed(records), at)),
            (Self::Input(input), at) => Some((input.origin()?, at)),
            (Self::Dated(d), at) if !std::ptr::eq(d.active(), d.raw()) => {
                d.active().escaped_origin(at)
            }
            _ => None,
        }
    }

    // A historical field under a branch shares the same routing as its
    // containing record. No row shells, presence probes or typed gathers
    // are needed when every source exposes the exact stored field.
    pub(crate) fn stored_member(&self, path: &str) -> Option<Self> {
        Some(match self {
            Self::Object(object) => object.stored_member(path)?,
            Self::Masked(mask) => Self::masked(mask.inner.stored_member(path)?, &mask.mask),
            Self::Picked(pick) => pick.source.stored_member(path)?.select(&pick.positions),
            Self::Scattered(scattered) => Self::scattered(
                scattered.inner.stored_member(path)?,
                scattered.positions.clone(),
                scattered.rows,
            ),
            Self::Stitched(stitched) => {
                let sources = stitched
                    .sources
                    .iter()
                    .map(|source| source.stored_member(path))
                    .collect::<Option<Vec<_>>>()?;
                Self::stitched(sources, stitched.located.clone())
            }
            _ => return None,
        })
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
        // A fork can rejoin projections of the same packed list, including
        // nested picks. Recover its descriptor only after checking *every*
        // effective location. Neither a repeated nor a missing position can
        // stand in for the corresponding parent row.
        if let Some(&(source, row)) = located.first() {
            if let Some((base @ (Self::List(_) | Self::Records(_)), 0)) =
                sources[source].origin(row)
            {
                if base.len() == located.len()
                    && located.iter().enumerate().all(|(expected, &(piece, row))| {
                        sources[piece]
                            .origin(row)
                            .is_some_and(|(leaf, at)| at == expected && base.same(leaf))
                    })
                {
                    crate::compiled::census::Census::domain("packed list rejoin", base.len(), 0);
                    return base.clone();
                }
            }
        }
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
            Leaf::Object(object) => object.materialize(row),
            Leaf::List(list) => list.materialize(row),
            Leaf::Dated(dated) => dated.materialize(row),
            Leaf::Input(input) => super::materialize_native(input.column, row),
            Leaf::Typed(array) => super::materialize_native(array.column(), row),
        }
    }

    pub fn objects(&self) -> bool {
        match self {
            Leaf::List(_) => false,
            Leaf::Object(_) => true,
            Leaf::Any(values) => values.iter().any(|v| matches!(v, Variable::Object(_))),
            Leaf::Picked(picked) => picked.source.objects(),
            Leaf::Stitched(stitched) => stitched.sources.iter().any(Leaf::objects),
            Leaf::Records(records) => records.fields.iter().any(|(path, leaf, _)| {
                path.as_str()
                    .split('.')
                    .any(|key| zen_types::path::DotPath::unescape(key).starts_with('$'))
                    || leaf.objects()
            }),
            Leaf::Masked(masked) => masked.inner.objects(),
            Leaf::Scattered(scattered) => scattered.inner.objects(),
            Leaf::Input(input) => Self::objects_in(input.column.values),
            Leaf::Typed(array) => Self::objects_in(array.column().values),
            Leaf::Dated(dated) => dated.dense().objects(),
        }
    }

    fn objects_in(values: Values<'_>) -> bool {
        match values {
            Values::Any(values)
            | Values::Dict {
                values: Dictionary::Any(values),
                ..
            } => values.iter().any(|v| matches!(v, Variable::Object(_))),
            _ => false,
        }
    }

    pub fn holds_key(&self, keys: &[&str]) -> bool {
        match self {
            Leaf::Any(values) => values.iter().any(|value| Self::keyed(value, keys)),
            Leaf::Input(input) => Self::keyed_values(&input.column.values, keys),
            Leaf::Typed(array) => Self::keyed_values(&array.column().values, keys),
            Leaf::Masked(masked) => masked.inner.holds_key(keys),
            Leaf::Scattered(scattered) => scattered.inner.holds_key(keys),
            Leaf::Picked(picked) => picked.source.holds_key(keys),
            Leaf::Stitched(stitched) => {
                stitched.sources.iter().any(|source| source.holds_key(keys))
            }
            Leaf::Object(object) => object.fields().any(|(path, leaf)| {
                path.split('.')
                    .any(|k| keys.contains(&zen_types::path::DotPath::unescape(k).as_ref()))
                    || leaf.holds_key(keys)
            }),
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

    // A lazy declaration can produce a source-text date even when the
    // physical column contains only strings. Do not call base(), scalar()
    // or records() to discover this: each could open the entire source.
    pub(crate) fn has_dating(&self) -> bool {
        match self {
            Self::Dated(_) => true,
            Self::Picked(p) => p.source.has_dating(),
            Self::Scattered(s) => s.inner.has_dating(),
            Self::Masked(m) => m.inner.has_dating(),
            Self::Stitched(s) => s.sources.iter().any(Self::has_dating),
            Self::Records(r) => r.fields.iter().any(|(_, f, _)| f.has_dating()),
            Self::List(l) => l.child.has_dating(),
            Self::Object(o) => o.fields().any(|(_, f)| f.has_dating()),
            Self::Input(_) | Self::Typed(_) | Self::Any(_) => false,
        }
    }

    // Inspect the physical sources of a selection without gathering its
    // payloads or materializing record rows.
    pub(crate) fn any_storage(&self, test: fn(Column<'_>) -> bool) -> bool {
        match self {
            // A descriptor check must not resolve foreign scalar buffers
            // when a single row is probing a shared argument.
            Leaf::Input(input) => test(input.column),
            Leaf::Any(_) | Leaf::Typed(_) => test(self.materialize_column()),
            Leaf::Masked(masked) => masked.inner.any_storage(test),
            Leaf::Scattered(scattered) => scattered.inner.any_storage(test),
            Leaf::Picked(picked) => picked.source.any_storage(test),
            Leaf::Stitched(stitched) => stitched.sources.iter().any(|s| s.any_storage(test)),
            Leaf::Records(records) => records.fields.iter().any(|(_, f, _)| f.any_storage(test)),
            Leaf::Object(object) => object.fields().any(|(_, f)| f.any_storage(test)),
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
            Leaf::Input(input) => match input.column.values {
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
        if matches!(
            self.base(),
            Some(Self::Records(_) | Self::List(_) | Self::Object(_))
        ) {
            return None;
        }
        let column = self.materialize_column();
        (!matches!(column.values, Values::Any(_)) || self.stable_cells()).then_some(column)
    }

    fn dense(&self, positions: &[usize]) -> Leaf<'a> {
        match self {
            Leaf::Any(values) => Leaf::Any(positions.iter().map(|&i| values[i].clone()).collect()),
            Leaf::Typed(typed) => Leaf::typed(typed.pick(positions)),
            Leaf::Input(input) => Leaf::typed(Array::gather(&input.resolved(), positions)),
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
            Leaf::Object(object) => {
                Leaf::Any(positions.iter().map(|&i| object.materialize(i)).collect())
            }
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
        if matches!(self, Leaf::Any(_) | Leaf::Records(_) | Leaf::List(_))
            || self.reconstructs_object()
        {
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
            Leaf::Input(input) => input.resolved(),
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
            Leaf::Object(object) => Column::new(Values::Any(object.dense())),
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
            Leaf::Object(_) => false,
            Leaf::List(list) => !Bits::get(&list.valid, row),
            Leaf::Input(input) => input.column.null(row),
            _ => ColumnBuilder::null_at(&self.materialize_column(), row),
        }
    }

    // Only a linked comparison with null may substitute this operand.
    // The validity of an Any column alone cannot distinguish a stored
    // Variable::Null from an object or a scalar.
    pub(crate) fn null_test_operand(&self) -> Self {
        let rows = self.len();
        let valid = match self {
            Leaf::Object(_) => None,
            _ => Some(Bits::of(rows, |row| !self.null(row))),
        };
        Self::typed(Array {
            values: Store::Bool(Bits::ones(rows)),
            valid,
            rows,
        })
    }

    pub fn validity(&self, rows: usize) -> Vec<u64> {
        match self {
            Leaf::Input(input) => Bits::present(input.validity(), rows),
            Leaf::Typed(typed) => match &typed.valid {
                Some(bits) => Bits::window(bits, 0, rows),
                None => Bits::ones(rows),
            },
            Leaf::Any(_) | Leaf::Records(_) | Leaf::List(_) | Leaf::Object(_) => Bits::ones(rows),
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
                    .validity
                    .or_else(|| input.column.resolved_validity())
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
                .validity()
                .map(|(bits, offset)| Bits::window(bits, offset, rows)),
            Leaf::Records(records) => Some(Bits::window(records.validity(), 0, rows)),
            Leaf::List(list) => Some(Bits::window(&list.valid, 0, rows)),
            Leaf::Any(_) | Leaf::Typed(_) | Leaf::Object(_) => None,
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
            Leaf::Input(input) => match input.column.validity {
                Some((_, usize::MAX)) => true,
                _ => input.column.valid(row),
            },
            Leaf::Records(records) => Bits::get(records.validity(), row),
            Leaf::List(list) => Bits::get(&list.valid, row),
            Leaf::Any(_) | Leaf::Typed(_) | Leaf::Object(_) => true,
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

    // The incoming column can take over an occupied field without checking
    // any equal payloads if equal values also have equal representations.
    // Compare actual scale buffers, never just numeric column kinds.
    pub(crate) fn replaces_dense(&self, previous: &Self) -> bool {
        let Self::Typed(next) = self else {
            return false;
        };
        if next.valid.is_some() || !previous.dense_values() {
            return false;
        }
        let Some(column) = previous.native_storage() else {
            return false;
        };
        match (&next.values, column.values) {
            (Store::Bool(_), Values::Bool { .. }) => true,
            (Store::Scaled { scale, .. }, Values::Scaled { scale: old, .. }) => {
                scale.as_slice() == old
            }
            (Store::Scaled { scale, .. }, Values::I64(_)) => scale.iter().all(|s| *s == 0),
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
                .get_or_init(|| Self::column_valued(input.resolved(), rows))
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
            Leaf::Object(_) => Bits::ones(rows),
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
            Leaf::Records(_) | Leaf::List(_) | Leaf::Object(_) => false,
            Leaf::Input(input) => {
                input.column.boolean(row) == Some(true) && input.column.valid(row)
            }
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
            Leaf::Object(object) => object.rows(),
            Leaf::List(list) => list.offsets.len() - 1,
            Leaf::Dated(dated) => dated.raw().len(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreign_metadata_and_selected_cells_do_not_bind_full_masks() {
        use zen_expression::lane::{Decimal128, Float64, Temporal};

        let days = Temporal::date32(&[0, i32::MAX, 1]);
        let amounts = Decimal128::new(&[2, i128::MAX, 7], 0);
        let ratios = Float64::new(&[1.5, f64::NAN, 1e16]);
        for values in [
            Values::Temporal(&days),
            Values::Decimal128(&amounts),
            Values::Float64(&ratios),
        ] {
            let leaf = Leaf::input(Column::with_validity(values, &[12], 1), 3);
            let Leaf::Input(input) = &leaf else {
                unreachable!()
            };
            assert!(leaf.scalar());
            assert!(!leaf.stable_cells());
            assert!(!leaf.objects());
            assert!(!leaf.reconstructs(true));
            assert!(!leaf.holds_key(&["hidden"]));
            assert!(input.bound.get().is_none());
            let picked = leaf.pick(&Rc::from([2, 0, 2, 1]));
            let present = if matches!(values, Values::Float64(_)) {
                13
            } else {
                5
            };
            assert_eq!(picked.presence(4), Some(vec![present]));
            assert_eq!(picked.validity(4), vec![present]);
            assert!(picked.null(3));
            assert_eq!(picked.materialize(0), leaf.materialize(2));
            assert!(input.bound.get().is_none());
            let full = leaf.materialize_column();
            assert!(input.bound.get().is_some());
            for i in 0..3 {
                assert_eq!(full.valid(i), leaf.present_at(i));
                assert_eq!(full.variable(i), leaf.materialize(i));
            }
        }
    }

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
