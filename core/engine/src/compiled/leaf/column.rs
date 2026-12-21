use super::occurrence::Path as OccurrencePath;
use super::records::packed::{DecodedLists, NativeMembers, NativeReceivers, Origin};
use super::views::Locations;
use super::{
    Array, Bits, ColumnBuilder, Dated, Input, List, Masked, NativeRows, Occurrences, Picked,
    Records, Scattered, Stitched, Store,
};
use crate::compiled::core::list::Positions;
use crate::compiled::runtime::{MemberUse, ObjectSlot};
use rust_decimal::Decimal;
use std::cell::OnceCell;
use std::rc::Rc;
use zen_expression::lane::{Column, Dictionary, Values};
use zen_expression::Variable;

// The same selected domain can publish several columns and feed several
// instructions. Prove the scatter order once, retaining the caller extent
// with the actual ordinals. Repeated destinations use Leaf::scattered.
#[derive(Clone)]
pub(crate) struct OrderedRows {
    at: Rc<[usize]>,
    rows: usize,
}

// Several fields returned by the same writer can share both the outer
// ordinals and the inner routing table. Only the indices are combined.
pub(crate) struct ScatterUnion {
    prior: Rc<[usize]>,
    positions: Rc<[usize]>,
    locations: Rc<[(usize, usize)]>,
}

impl OrderedRows {
    pub(crate) fn checked(at: Rc<[usize]>, rows: usize) -> Option<Self> {
        (at.last().is_none_or(|&i| i < rows) && at.is_sorted_by(|a, b| a < b))
            .then_some(Self { at, rows })
    }

    pub(crate) fn selected(bits: &[u64], rows: usize, live: impl Fn(usize) -> bool) -> Self {
        // Bits::rows enumerates each set bit once, least significant first.
        let at = Bits::rows(bits)
            .take_while(|&i| i < rows)
            .filter(|&i| live(i))
            .collect();
        Self { at, rows }
    }

    pub(crate) fn indices(&self) -> &Rc<[usize]> {
        &self.at
    }

    // A fresh sparse field has no receiver directory or earlier route
    // to merge. Keep those on the caller's shared inverse mapping.
    pub(crate) fn accepts_field(&self, field: &Leaf<'_>) -> bool {
        self.at.len() == field.len() && !field.routed_fields() && !field.can_lend()
    }

    fn union(&self, prior: &Rc<[usize]>) -> Option<ScatterUnion> {
        let len = prior.len().checked_add(self.at.len())?;
        // Each compact entry retains its outer ordinal plus the pair
        // used by the dense map. Only pay for it when the map shrinks.
        if len.saturating_mul(3) >= self.rows.saturating_mul(2)
            || prior.last().is_some_and(|&row| row >= self.rows)
            || prior.first() == self.at.first()
        {
            return None;
        }
        let mut positions = Vec::with_capacity(len);
        let mut locations = Vec::with_capacity(len);
        let (mut a, mut b) = (0, 0);
        while a + b < len {
            match (prior.get(a), self.at.get(b)) {
                (Some(x), Some(y)) if x == y => return None,
                (Some(&x), y) if y.is_none_or(|&y| x < y) => {
                    positions.push(x);
                    locations.push((0, a));
                    a += 1;
                }
                _ => {
                    positions.push(self.at[b]);
                    locations.push((1, b));
                    b += 1;
                }
            }
        }
        crate::compiled::census::Census::domain(
            "scatter union rows",
            len,
            size_of::<(usize, usize, usize)>(),
        );
        Some(ScatterUnion {
            prior: prior.clone(),
            positions: positions.into(),
            locations: locations.into(),
        })
    }

    pub(crate) fn extend_field<'a>(
        &self,
        old: &Scattered<'a>,
        next: &Leaf<'a>,
        shared: &OnceCell<Option<ScatterUnion>>,
    ) -> Option<Leaf<'a>> {
        // Only combine two direct returns. A third must not walk the
        // accumulated sources and rebuild their map for every field.
        if old.rows != self.rows
            || old.inner.len() != old.positions.len()
            || old.inner.routed_fields()
            || !self.accepts_field(next)
            || !old.inner.known_scalar()
            || !next.known_scalar()
        {
            return None;
        }
        let map = shared.get_or_init(|| self.union(&old.positions)).as_ref()?;
        if !Rc::ptr_eq(&map.prior, &old.positions) {
            return None;
        }
        // Both sides are scalar and each local position occurs once. A
        // compact stitch can stay inside the scatter without changing
        // occurrence ownership or routing through unselected rows.
        let inner = Leaf::stitched(vec![old.inner.clone(), next.clone()], map.locations.clone());
        crate::compiled::census::Census::domain("scatter union field rows", map.positions.len(), 0);
        Some(Leaf::ordered_scatter(
            inner,
            map.positions.clone(),
            self.rows,
        ))
    }

    pub(crate) fn scatter<'a>(&self, inner: Leaf<'a>) -> Leaf<'a> {
        debug_assert_eq!(self.at.len(), inner.len());
        if self.at.len() == self.rows {
            inner
        } else if inner.contains_stitch() {
            Leaf::scattered(inner, self.at.clone(), self.rows)
        } else {
            Leaf::ordered_scatter(inner, self.at.clone(), self.rows)
        }
    }
}

impl<'a> Scattered<'a> {
    pub(crate) fn positions(&self) -> &[usize] {
        &self.positions
    }

    // The fresh member merge only deletes nulls. Publish the result at
    // the same ordinals, with independent caches for the narrower view.
    pub(crate) fn with_field(&self, field: Leaf<'a>) -> Leaf<'a> {
        debug_assert_eq!(field.len(), self.positions.len());
        Leaf::ordered_scatter(field, self.positions.clone(), self.rows)
    }
}

impl<'a> Input<'a> {
    pub(crate) fn origin(&self) -> Option<Origin<'_, 'a>> {
        Some(match self.receivers.get()? {
            NativeReceivers::Packed(list) => Origin::Packed(list),
            NativeReceivers::Decoded(list) => Origin::Decoded(list),
            NativeReceivers::Members(_) => return None,
        })
    }

    pub(super) fn members(&self) -> &NativeMembers<'a> {
        let members = self
            .receivers
            .get_or_init(|| NativeReceivers::Members(Default::default()));
        let NativeReceivers::Members(members) = members else {
            unreachable!("native parent")
        };
        members
    }

    pub(crate) fn structural_member(
        &self,
        slot: usize,
        column: Column<'a>,
        extent: usize,
    ) -> Leaf<'a> {
        let mut members = self.members().slots.borrow_mut();
        let child = members
            .entry(slot)
            .or_insert_with(|| Leaf::input(column, extent));
        if let Leaf::Input(input) = child {
            self.share_dates(slot, input);
        }
        child.clone()
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Leaf<'a> {
    Scattered(Rc<Scattered<'a>>),
    Masked(Rc<Masked<'a>>),
    Input(Rc<Input<'a>>),
    Any(Rc<[Variable]>),
    Typed(Rc<Array>),
    Joined(Rc<super::choices::Joined<'a>>),
    Picked(Rc<Picked<'a>>),
    Stitched(Rc<Stitched<'a>>),
    Object(Rc<crate::compiled::runtime::Object<'a>>),
    List(Rc<List<'a>>),
    Records(Rc<Records<'a>>),
    Dated(Rc<Dated<'a>>),
}

// Only typed, immutable child buffers can be retained by a trace without
// freezing any handles. Store the exact span, including a present [].
#[derive(Clone, Debug)]
pub(crate) struct ScalarSpan {
    items: Rc<Array>,
    range: std::ops::Range<usize>,
}

impl ScalarSpan {
    pub(crate) fn iter(&self) -> impl ExactSizeIterator<Item = Variable> + '_ {
        let column = self.items.column();
        self.range.clone().map(move |item| column.variable(item))
    }
}

impl<'a> Picked<'a> {
    // A compact writer can visit a very small part of a rejoin. Resolve
    // masks and source ordinals together, never the enclosing bitmaps.
    fn field_bits(
        &self,
        operation: &'static str,
        probe: impl Fn(&Leaf<'a>, usize) -> bool,
    ) -> Vec<u64> {
        let rows = self.positions.len();
        crate::compiled::census::Census::domain(operation, rows, 0);
        Bits::of(rows, |i| {
            let mut cell = self.source.origin(self.positions.at(i));
            while let Some((Leaf::Dated(date), at)) = cell {
                cell = date.raw().origin(at);
            }
            cell.is_some_and(|(field, at)| probe(field, at))
        })
    }

    // Physical indices and occurrence ownership must be composed together,
    // whether a reader gathers a column or projects through its parent.
    fn compose(&self, outer: &Positions, mode: &Occurrences) -> (Positions, Occurrences) {
        let occurrences = if self.source.can_lend() {
            mode.through(outer, &self.positions, &self.occurrences)
        } else {
            Occurrences::Borrowed
        };
        (outer.through(&self.positions), occurrences)
    }

    // A composed selection may have the same physical keys as the caller
    // but name another receiver. A plain input pick needs an injectivity
    // proof too. A borrowed issue never introduces new occurrences.
    fn direct_from(&self, source: &Leaf<'a>) -> bool {
        self.source.same(source)
            && (matches!(self.occurrences, Occurrences::Borrowed)
                || !source.can_lend()
                || matches!(self.occurrences, Occurrences::New(_)) && !source.plain_lists())
    }

    pub(crate) fn returns_to(&self, source: &Leaf<'a>, rows: &Rc<[usize]>) -> bool {
        self.direct_from(source)
            && self.positions.matches(rows)
            && (matches!(self.occurrences, Occurrences::Borrowed)
                || !source.can_lend()
                || rows.is_sorted_by(|a, b| a < b))
    }
}

impl<'a> Leaf<'a> {
    pub fn records(&self) -> Option<Rc<Records<'a>>> {
        self.records_ref().cloned()
    }

    // Public readers can borrow the compact directory from its owning
    // selection. Probing a scalar or an unresolved date must stay lazy.
    pub(crate) fn record_view(&self) -> Option<&Records<'a>> {
        match self {
            Leaf::Records(records) => Some(records),
            Leaf::Picked(_) | Leaf::Scattered(_) | Leaf::Masked(_)
                if matches!(self.physical_base(), Some(Self::Records(_))) =>
            {
                self.records_ref().map(Rc::as_ref)
            }
            _ => None,
        }
    }

    fn records_ref(&self) -> Option<&Rc<Records<'a>>> {
        if let Leaf::Dated(dated) = self {
            return dated.dense().records_ref();
        }
        match self {
            Leaf::Records(records) => Some(records),
            Leaf::Picked(picked) => {
                if picked.dense.get().is_none() {
                    let selected = picked.source.records_ref()?.select(&picked.positions)?;
                    let _ = picked.dense.set(Leaf::Records(Rc::new(selected)));
                }
                match picked.dense.get()? {
                    Leaf::Records(records) => Some(records),
                    _ => None,
                }
            }
            Leaf::Scattered(scattered) => {
                if scattered.dense.get().is_none() {
                    let spread = scattered
                        .inner
                        .records_ref()?
                        .spread(&scattered.positions, scattered.rows)?;
                    let _ = scattered.dense.set(Leaf::Records(Rc::new(spread)));
                    crate::compiled::census::Census::domain("full scatter", scattered.rows, 0);
                }
                match scattered.dense.get()? {
                    Leaf::Records(records) => Some(records),
                    _ => None,
                }
            }
            // Eligibility and the restricted directory belong to this
            // immutable view. Its field handles still read live payloads.
            Leaf::Masked(masked) => masked
                .records
                .get_or_init(|| Some(Rc::new(masked.inner.record_view()?.masked(&masked.mask))))
                .as_ref(),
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
        if matches!(&inner, Leaf::Stitched(s) if s.aligned_lists()) {
            return if Bits::full(mask, 0, rows) {
                inner
            } else {
                inner.restrict_lists(mask)
            };
        }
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
            records: OnceCell::new(),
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
            Leaf::Joined(join) => join.dense(),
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
            return Self::stitched(vec![inner, Self::missing(1)], map.into());
        }
        Self::ordered_scatter(inner, positions, rows)
    }

    fn ordered_scatter(inner: Leaf<'a>, positions: Rc<[usize]>, rows: usize) -> Leaf<'a> {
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

    // A typed result of a scalar map has no stored array or item
    // receivers. Its dedicated result load can borrow the offsets and
    // selection. Do not resolve dates, inspect cells or open a list here.
    pub(crate) fn immutable_scalar_list(&self) -> bool {
        self.physical_base().and_then(Self::scalar_items).is_some()
    }

    fn scalar_items(&self) -> Option<&Rc<Array>> {
        let Self::Typed(array) = self else {
            return None;
        };
        let Store::List { child, .. } = array.store() else {
            return None;
        };
        matches!(
            child.store(),
            Store::Scaled { .. } | Store::Dec(_) | Store::Bool(_) | Store::Text { .. }
        )
        .then_some(child)
    }

    pub(crate) fn scalar_span(&self, row: usize) -> Option<ScalarSpan> {
        let (base, at) = self.origin(row)?;
        let items = base.scalar_items()?;
        let (start, end) = base.native_storage()?.list_range(at)?;
        Some(ScalarSpan {
            items: items.clone(),
            range: start..end,
        })
    }

    // Picks, scatters and masks can all wrap a rejoin. A physical list
    // with no such rejoin still uses the ordinary child-column transfer.
    pub(crate) fn routed_container(&self) -> bool {
        self.physical_base().is_none() && self.reconstructs(true)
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
                .stored_member(path, MemberUse::Value)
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
            Leaf::Any(_) | Leaf::Joined(_) => false,
        }
    }

    pub fn same(&self, other: &Leaf<'a>) -> bool {
        match (self, other) {
            (Leaf::Scattered(a), Leaf::Scattered(b)) => Rc::ptr_eq(a, b),
            (Leaf::Masked(a), Leaf::Masked(b)) => Rc::ptr_eq(a, b),
            (Leaf::Input(a), Leaf::Input(b)) => Rc::ptr_eq(a, b),
            (Leaf::Any(a), Leaf::Any(b)) => Rc::ptr_eq(a, b),
            (Leaf::Typed(a), Leaf::Typed(b)) => Rc::ptr_eq(a, b),
            (Leaf::Joined(a), Leaf::Joined(b)) => Rc::ptr_eq(a, b),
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
        crate::compiled::census::Census::domain("full scatter", rows, 0);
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
            dates: OnceCell::new(),
            column,
            rows,
            valued: OnceCell::new(),
            bound: OnceCell::new(),
        }))
    }

    pub(super) fn missing(rows: usize) -> Self {
        // No payload and no live bits, even beyond the first mask word.
        // A hole must not make a scalar selection opaque.
        Self::input(
            Column::with_validity(
                Values::Bool {
                    bits: &[0],
                    offset: 0,
                },
                &[0],
                0,
            ),
            rows,
        )
    }

    fn contains_stitch(&self) -> bool {
        match self {
            Leaf::Stitched(_) => true,
            Leaf::Scattered(s) => s.inner.contains_stitch(),
            Leaf::Picked(p) => p.source.contains_stitch(),
            Leaf::Masked(m) => m.inner.contains_stitch(),
            _ => false,
        }
    }

    // A later point read may open an existing descriptor and expose one
    // occurrence of a repeated gather. Keep that path even before the
    // first read. Only the capability is stable across owners.
    pub(crate) fn can_lend(&self) -> bool {
        match self {
            Self::Input(input) => NativeRows::structural(input.column),
            Self::Records(_) | Self::Object(_) | Self::Dated(_) | Self::List(_) => true,
            Self::Masked(mask) => mask.inner.can_lend(),
            Self::Picked(pick) => pick.source.can_lend(),
            Self::Scattered(view) => view.inner.can_lend(),
            Self::Stitched(view) => *view
                .structural
                .get_or_init(|| view.sources.iter().any(Self::can_lend)),
            Self::Any(_) | Self::Typed(_) | Self::Joined(_) => false,
        }
    }

    // A reconstructed single-value list owns an array even on an
    // injective pick. Cache the structural capability on wide sources.
    pub(crate) fn plain_lists(&self) -> bool {
        match self {
            Self::List(_) => true,
            Self::Object(object) => object.plain_lists(),
            Self::Masked(m) => m.inner.plain_lists(),
            Self::Scattered(s) => s.inner.plain_lists(),
            Self::Picked(p) => p.source.plain_lists(),
            Self::Stitched(s) => *s
                .plain
                .get_or_init(|| s.sources.iter().any(Self::plain_lists)),
            Self::Dated(d) => d.active().plain_lists(),
            _ => false,
        }
    }

    // A first escaping read must include unopened native lists. Probes,
    // publication and live guards consider only an existing directory.
    pub(crate) fn receiver_source(&self) -> bool {
        self.contains_records(true, |_| true)
    }

    pub(crate) fn any_records(&self, test: impl Fn(Origin<'_, 'a>) -> bool + Copy) -> bool {
        self.contains_records(false, test)
    }

    fn contains_records(
        &self,
        unopened: bool,
        test: impl Fn(Origin<'_, 'a>) -> bool + Copy,
    ) -> bool {
        let child = |field: &Self| field.contains_records(unopened, test);
        match self {
            Self::Records(r) => test(Origin::Packed(r)),
            Self::List(_) => unopened,
            Self::Object(o) => o.fields().any(|(_, field)| child(field)),
            Self::Input(i) if unopened => i.descriptor.native_lists(i.column),
            Self::Input(i) => match i.receivers.get() {
                Some(NativeReceivers::Members(members)) => {
                    members.slots.borrow().values().any(child)
                }
                _ => i.origin().is_some_and(test),
            },
            Self::Masked(m) => child(&m.inner),
            Self::Picked(p) => child(&p.source),
            Self::Scattered(s) => child(&s.inner),
            Self::Stitched(s) => s.sources.iter().any(child),
            Self::Dated(d) => !std::ptr::eq(d.active(), d.raw()) && child(d.active()),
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
        self.route_member(path, MemberUse::Value)
    }

    pub(crate) fn route_member(&self, path: &str, usage: MemberUse) -> Option<Self> {
        let route = |source: &Self| source.route_member(path, usage);
        Some(match self {
            Self::Object(object) => object.stored_member(path, usage)?,
            Self::Masked(mask) => Self::masked(mask.inner.route_member(path, usage)?, &mask.mask),
            Self::Picked(pick) => {
                route(&pick.source)?.select_as(&pick.positions, &pick.occurrences)
            }
            Self::Scattered(scattered) => {
                let field = route(&scattered.inner)?;
                // Expanding a nested weave to every outer row would
                // discard the sparse issue's coordinates.
                if field.contains_stitch() {
                    if usage == MemberUse::Length {
                        return None;
                    }
                    return Some(Self::scattered(
                        field,
                        scattered.positions.clone(),
                        scattered.rows,
                    ));
                }
                // The immutable parent already proved the ordering.
                Self::ordered_scatter(field, scattered.positions.clone(), scattered.rows)
            }
            Self::Stitched(stitched) => {
                if let Some(rows) = &stitched.record_rows {
                    let record = stitched.sources[0].route_member(path, usage)?;
                    return Some(Self::masked(record, rows));
                }
                // An ordinary value load must not replace a layered or
                // duplicate member lookup with a physical label match.
                let exact = usage == MemberUse::Value && self.list_parent();
                let sources = stitched
                    .sources
                    .iter()
                    .map(|piece| match piece {
                        Self::Object(object) if exact => match object.projected_slot(path)? {
                            ObjectSlot::Stored(slot) => Some(object.field_at(slot).clone()),
                            ObjectSlot::Missing => None,
                        },
                        _ => route(piece),
                    })
                    .collect::<Option<Vec<_>>>()?;
                if let (
                    Locations::Patched { positions, .. },
                    Occurrences::New(_),
                    [list @ Self::List(_), Self::Picked(pick)],
                ) = (&stitched.located, &stitched.occurrences, sources.as_slice())
                {
                    if pick.returns_to(list, positions) {
                        return Some(list.clone());
                    }
                }
                if usage == MemberUse::Length && sources.iter().any(Self::contains_stitch) {
                    return None;
                }
                stitched.with_pieces(sources)
            }
            _ => return None,
        })
    }

    // Uniform selections share one descriptor, including scattered parents.
    pub(crate) fn base(&self) -> Option<&Self> {
        match self.physical_base()? {
            Self::Dated(d) => d.dense().base(),
            source => Some(source),
        }
    }

    pub(super) fn physical_base(&self) -> Option<&Self> {
        match self {
            Self::Masked(m) => m.inner.physical_base(),
            Self::Picked(p) => p.source.physical_base(),
            Self::Scattered(s) => s.inner.physical_base(),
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
                let (piece, at) = s.located.at(row);
                s.sources[piece].origin(at)
            }
            _ => Some((self, row)),
        }
    }

    // Only present cells may be replaced this way. Absent slots and
    // untouched rows still use the source's presence and receiver identity.
    pub(crate) fn replace_present(&self, rows: usize, cells: Vec<(usize, Variable)>) -> Self {
        if cells.len() == rows && cells.iter().enumerate().all(|(i, (row, _))| i == *row) {
            return Self::Any(cells.into_iter().map(|(_, value)| value).collect());
        }
        self.overlay_rows(rows, cells.into_iter())
    }

    // A sealed point read reaches at most one item per parent. Keep
    // only these absolute positions, even for very long untouched spans.
    pub(crate) fn captured_items(&self, positions: Vec<usize>, values: Vec<Variable>) -> Self {
        let (positions, values) = if positions.is_sorted() {
            (positions, values)
        } else {
            let mut cells: Vec<_> = positions.into_iter().zip(values).collect();
            cells.sort_unstable_by_key(|(row, _)| *row);
            cells.into_iter().unzip()
        };
        debug_assert!(positions.is_sorted_by(|a, b| a < b));
        if positions.len() == self.len() {
            return Self::Any(values.into());
        }
        self.with_captures(positions.into(), Self::Any(values.into()))
    }

    // Sorted, distinct overrides in this exact item domain. A pair of
    // mapped siblings can share both the ordinals and the captured cells.
    pub(crate) fn with_captures(&self, positions: Rc<[usize]>, cells: Self) -> Self {
        debug_assert_eq!(positions.len(), cells.len());
        debug_assert!(positions.len() < self.len());
        Self::routed(
            vec![self.clone(), cells],
            Locations::Patched {
                len: self.len(),
                positions,
            },
            Occurrences::Borrowed,
        )
    }

    pub(crate) fn captured_objects(&self) -> Option<(&Self, &Rc<[usize]>, &Self)> {
        let Self::Stitched(route) = self else {
            return None;
        };
        let Locations::Patched { len, positions } = &route.located else {
            return None;
        };
        let [base @ Self::Object(object), cells @ Self::Any(_)] = route.sources.as_slice() else {
            return None;
        };
        (matches!(route.occurrences, Occurrences::Borrowed)
            && base.len() == *len
            && cells.len() == positions.len()
            && object.fields().all(|(_, field)| field.len() == *len))
        .then_some((base, positions, cells))
    }

    // Nullable records and earlier captures already have an item route.
    // A borrowed route owns no occurrences, so reuse its pieces and patch
    // the copied coordinates directly. Keep real gathers and projected
    // paths intact even when their current physical keys are injective.
    pub(crate) fn overlay_rows(
        &self,
        rows: usize,
        cells: impl Iterator<Item = (usize, Variable)>,
    ) -> Self {
        let borrowed = match self {
            Self::Stitched(prior) if matches!(prior.occurrences, Occurrences::Borrowed) => {
                Some(prior.parts())
            }
            _ => None,
        };
        let (mut sources, mut locations) = match borrowed {
            Some((prior, Locations::Dense(at))) if at.len() == rows => {
                let mut sources = Vec::with_capacity(prior.len() + 1);
                sources.extend_from_slice(prior);
                (sources, at.clone())
            }
            _ => {
                let mut sources = Vec::with_capacity(2);
                sources.push(self.clone());
                (sources, (0..rows).map(|row| (0, row)).collect())
            }
        };
        let piece = sources.len();
        let routes = Rc::make_mut(&mut locations);
        let values = cells
            .enumerate()
            .map(|(i, (row, value))| {
                routes[row] = (piece, i);
                value
            })
            .collect();
        sources.push(Self::Any(values));
        Self::overlay(sources, locations)
    }

    // A sparse structural receiver can still have other stored handles
    // outside the winners. Never fold this route into a source or a
    // dictionary. Dense readers assemble logical positions only. The
    // separate packed reader checks every physical column before rejoin.
    pub(crate) fn borrowed_route(sources: Vec<Self>, located: Rc<[(usize, usize)]>) -> Self {
        Self::routed(sources, Locations::Dense(located), Occurrences::Borrowed)
    }

    pub(crate) fn overlay(sources: Vec<Self>, located: Rc<[(usize, usize)]>) -> Self {
        if sources.iter().any(Self::can_lend) {
            Self::borrowed_route(sources, located)
        } else {
            Self::stitched(sources, located)
        }
    }

    pub(crate) fn nullable_record(record: Self, live: Rc<[u64]>) -> Self {
        let located = (0..record.len())
            .map(|row| {
                if Bits::get(&live, row) {
                    (0, row)
                } else {
                    (1, 0)
                }
            })
            .collect();
        Self::route(
            vec![record, Self::nulls(1)],
            Locations::Dense(located),
            Occurrences::Borrowed,
            Some(live),
        )
    }

    // A physical permutation can still omit the primary occurrence of a
    // repeated pick. Only discard simple picks covered in full. The
    // physical identity test below then proves that each was injective.
    fn complete_rejoin(&self, pieces: &[Self]) -> bool {
        if !self.can_lend() || pieces.iter().all(|piece| self.same(piece)) {
            return true;
        }
        let mut rows = 0usize;
        for piece in pieces {
            match piece {
                Self::Picked(pick) if pick.direct_from(self) => {}
                _ => return false,
            }
            rows = rows.saturating_add(piece.len());
        }
        rows == self.len()
    }

    // These compact parents replace their corresponding full-width
    // patches. Retain exactly the same shells and logical coordinates.
    pub(crate) fn patched_record(&self, compact: Self, positions: Rc<[usize]>) -> Self {
        Self::routed(
            vec![self.clone(), compact],
            Locations::Patched {
                len: self.len(),
                positions,
            },
            Occurrences::weave(true),
        )
    }

    // Called only by Data's disjoint wave builder. Keep the proof through
    // structural fields, never through a pick, absent piece or overlay.
    pub(crate) fn woven(sources: Vec<Self>, located: Rc<[(usize, usize)]>) -> Self {
        if sources.iter().all(|s| match s {
            Self::List(_) | Self::Object(_) => true,
            Self::Stitched(s) => {
                matches!(s.located, Locations::Patched { .. })
                    && matches!(s.occurrences, Occurrences::New(_))
            }
            _ => false,
        }) {
            let plain = sources.iter().any(Self::plain_lists);
            let locations = if plain {
                Locations::Partition(located)
            } else {
                Locations::Dense(located)
            };
            return Self::routed(sources, locations, Occurrences::weave(plain));
        }
        Self::stitched(sources, located)
    }

    pub(crate) fn list_parent(&self) -> bool {
        matches!(self, Self::Stitched(s)
            if matches!(s.located, Locations::Partition(_) | Locations::Patched { .. })
                && matches!(s.occurrences, Occurrences::New(_)))
    }

    pub(crate) fn joined_lists(&self) -> Option<&Rc<Stitched<'a>>> {
        let Self::Stitched(route) = self else {
            return None;
        };
        (matches!(route.located, Locations::Partition(_))
            && route.sources.iter().all(|s| matches!(s, Self::List(_))))
        .then_some(route)
    }

    // Ordered scalar writers often fill one more disjoint group after
    // building a dense route. Its earlier sources and coordinates are
    // already final. Extending requires exclusive ownership of *both*
    // the descriptor and its addresses. A published or structural view
    // retains its original occurrence and uses the normal weave.
    pub(crate) fn fill_holes(&mut self, rows: &[usize], values: &Self) -> bool {
        let Self::Stitched(view) = self else {
            return false;
        };
        let Some(view) = Rc::get_mut(view) else {
            return false;
        };
        let Locations::Dense(locations) = &mut view.located else {
            return false;
        };
        let Some(locations) = Rc::get_mut(locations) else {
            return false;
        };
        if view.record_rows.is_some()
            || !matches!(view.occurrences, Occurrences::New(_))
            || !values.always_present()
            || values.can_lend()
            || values.contains_stitch()
            || *view
                .structural
                .get_or_init(|| view.sources.iter().any(Self::can_lend))
            || !rows.is_sorted_by(|a, b| a < b)
        {
            return false;
        }
        debug_assert_eq!(rows.len(), values.len());
        // Only fill previously absent rows. Every new piece then owns at
        // least one live row, even with repeated writes to the same key.
        let occupied = |&row: &usize| match view.present.get() {
            Some(mask) => mask.as_ref().is_none_or(|bits| Bits::get(bits, row)),
            None => {
                let (piece, at) = locations[row];
                view.sources[piece].present_at(at)
            }
        };
        if rows.iter().any(occupied) {
            return false;
        }
        let piece = view.sources.len();
        view.sources.push(values.clone());
        for (at, &row) in rows.iter().enumerate() {
            locations[row] = (piece, at);
        }
        if let Some(mask @ Some(_)) = view.present.get_mut() {
            let bits = Rc::make_mut(mask.as_mut().unwrap());
            for &row in rows {
                Bits::set(bits, row, true);
            }
            if Bits::full(bits, 0, locations.len()) {
                *mask = None;
            }
        }
        view.dense.take();
        crate::compiled::census::Census::domain("scalar route holes filled", rows.len(), 0);
        true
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
                    && base.complete_rejoin(&sources)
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
        if let Some(aligned) = Self::stitched_lists(&sources, &located) {
            return aligned;
        }
        // Flattening a nested weave discards its owning coordinates.
        // A piece can lend a receiver *after* this view was created.
        // Keep the original piece whenever it could lend a receiver.
        let (sources, located) =
            if sources.iter().any(Self::contains_stitch) && !sources.iter().any(Self::can_lend) {
                let mut ids = ahash::HashMap::default();
                let mut flat = Vec::new();
                let mut missing = None;
                let positions = located
                    .iter()
                    .map(|&(piece, row)| {
                        let Some((leaf, at)) = sources[piece].origin(row) else {
                            return *missing.get_or_insert_with(|| {
                                flat.push(Self::missing(1));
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
        let plain = sources.iter().any(Self::plain_lists);
        Self::routed(
            sources,
            Locations::Dense(located),
            Occurrences::weave(plain),
        )
    }

    pub(super) fn routed(sources: Vec<Self>, located: Locations, occurrences: Occurrences) -> Self {
        Self::route(sources, located, occurrences, None)
    }

    fn route(
        sources: Vec<Self>,
        located: Locations,
        occurrences: Occurrences,
        record_rows: Option<Rc<[u64]>>,
    ) -> Self {
        Leaf::Stitched(Rc::new(Stitched {
            sources,
            located,
            occurrences,
            structural: OnceCell::new(),
            plain: OnceCell::new(),
            present: OnceCell::new(),
            record_rows,
            dense: OnceCell::new(),
        }))
    }

    fn source(&self, row: usize) -> Option<(&Leaf<'a>, usize)> {
        match self {
            Leaf::Stitched(stitched) => {
                let (piece, at) = stitched.located.get(row)?;
                Some((stitched.sources.get(piece)?, at))
            }
            Leaf::Picked(picked) => {
                (row < picked.positions.len()).then(|| (&picked.source, picked.positions.at(row)))
            }
            _ => Some((self, row)),
        }
    }

    // Raw conversion can observe an existing shell, but never creates
    // one in a different view's directory. In particular, an independent
    // gather cannot fall through to the source's lent array.
    pub(super) fn selected_value(&self, row: usize, mut path: OccurrencePath) -> Variable {
        let Some((base, at)) = path.extend(self, row) else {
            return Variable::Null;
        };
        match base {
            Self::List(list) => path.lent(list, at).unwrap_or_else(|| list.materialize(at)),
            Self::Object(object) if object.plain_lists() => object.materialize_with(at, |field| {
                if field.plain_lists() {
                    field.selected_value(at, path.clone())
                } else {
                    field.materialize(at)
                }
            }),
            Self::Dated(date) => {
                let value = date.active().selected_value(at, path);
                if std::ptr::eq(date.active(), date.raw()) {
                    date.convert(at, &value).unwrap_or(value)
                } else {
                    value
                }
            }
            _ => base.materialize(at),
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
            Leaf::Picked(_) | Leaf::Stitched(_) if self.plain_lists() => {
                self.selected_value(row, OccurrencePath::default())
            }
            Leaf::Picked(_) | Leaf::Stitched(_) => self
                .source(row)
                .map_or(Variable::Null, |(leaf, at)| leaf.materialize(at)),
            Leaf::Records(records) => records.materialize(row),
            Leaf::Object(object) => object.materialize(row),
            Leaf::List(list) => list.lent(row).unwrap_or_else(|| list.materialize(row)),
            Leaf::Dated(dated) => dated.materialize(row),
            Leaf::Input(input) => super::materialize_native(input.column, row),
            Leaf::Typed(array) => array.materialize(row),
            Leaf::Joined(join) => join.array().column().variable(row),
        }
    }

    pub fn objects(&self) -> bool {
        match self {
            Leaf::List(_) | Leaf::Joined(_) => false,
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

    // Structural names need cleaning even in a column without a single
    // stored handle. Dynamic objects always go through request isolation.
    // Never open them here, especially in an unselected backing row.
    pub fn holds_key(&self, keys: &[&str]) -> bool {
        match self {
            Leaf::Any(_) | Leaf::Joined(_) => false,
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
            Leaf::Dated(dated) => dated.active().holds_key(keys),
            Leaf::List(list) => list.child.holds_key(keys),
        }
    }

    fn keyed_values(values: &Values, keys: &[&str]) -> bool {
        match values {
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
            Self::Input(_) | Self::Typed(_) | Self::Any(_) | Self::Joined(_) => false,
        }
    }

    // A composed pick or weave can own a list independently of its
    // source. This probe is local to the selection, without descending
    // into the sources that the storage walk visits separately.
    pub(crate) fn lent_selection(&self) -> bool {
        match self {
            Leaf::Picked(p) => p.occurrences.active() == Some(true) && self.plain_lists(),
            Leaf::Stitched(s) => s.occurrences.active() == Some(true) && self.plain_lists(),
            _ => false,
        }
    }

    pub fn scalar(&self) -> bool {
        self.scalar_kind(true)
    }

    // A shared column can prove that all values are immutable from its
    // layout alone. Never open a lazy declaration or bind a validity mask
    // merely to skip reading it.
    pub(crate) fn known_scalar(&self) -> bool {
        self.scalar_kind(false)
    }

    fn scalar_kind(&self, resolve_dates: bool) -> bool {
        match self {
            Leaf::Dated(dated) => resolve_dates && dated.dense().scalar(),
            Leaf::Joined(join) => join.scalar(),
            Leaf::Typed(typed) => match &typed.values {
                Store::Scaled { .. } | Store::Dec(_) | Store::Bool(_) | Store::Text { .. } => true,
                Store::Coded { .. } => true,
                Store::Any(_) | Store::List { .. } | Store::Date(_) => false,
            },
            Leaf::Masked(masked) => masked.inner.scalar_kind(resolve_dates),
            Leaf::Scattered(scattered) => scattered.inner.scalar_kind(resolve_dates),
            Leaf::Picked(picked) => picked.source.scalar_kind(resolve_dates),
            Leaf::Stitched(stitched) => stitched
                .sources
                .iter()
                .all(|leaf| leaf.scalar_kind(resolve_dates)),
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
        ) || self.routed_container()
        {
            return None;
        }
        let column = self.materialize_column();
        (!matches!(column.values, Values::Any(_)) || self.stable_cells()).then_some(column)
    }

    // A borrowed issue can see a shell lent before or after it was
    // built. Inspect the actual gather directories, never its own cache.
    pub(crate) fn has_lent_list(&self) -> bool {
        match self {
            Self::Masked(m) => m.inner.has_lent_list(),
            Self::Scattered(s) => s.inner.has_lent_list(),
            Self::List(list) => list.has_lent_cells(),
            Self::Object(o) => o.plain_lists() && o.fields().any(|(_, leaf)| leaf.has_lent_list()),
            Self::Dated(d) => d.active().has_lent_list(),
            Self::Picked(p) => p
                .occurrences
                .active()
                .unwrap_or_else(|| p.source.has_lent_list()),
            Self::Stitched(s) => s
                .occurrences
                .active()
                .unwrap_or_else(|| s.sources.iter().any(Self::has_lent_list)),
            _ => false,
        }
    }

    pub(crate) fn exposed_lists(&self) -> bool {
        self.plain_lists() && self.has_lent_list()
    }

    // Only for rows proved free of live handles (or replaced in an
    // overlay). Their first Lane loan can still happen *after* capture.
    // Rebuild just the paths to list directories, including through item
    // domains. Keep buffers and coordinates, never a mutable shell cache.
    pub(in crate::compiled) fn fresh_lists(&self) -> Option<Self> {
        match self {
            Self::List(list) => Some(List::packed(
                list.child
                    .fresh_lists()
                    .unwrap_or_else(|| list.child.clone()),
                list.offsets.clone(),
                list.parents.clone(),
            )),
            Self::Records(records) if records.receivers().any(|(_, f, _)| f.can_lend()) => records
                .map_fields(|field, _| field.fresh_lists().unwrap_or(field))
                .map(|next| Self::Records(Rc::new(next))),
            Self::Object(object) if object.receivers().any(Self::can_lend) => {
                object.map_fields(|field| field.fresh_lists().unwrap_or(field))
            }
            Self::Masked(m) => Some(Self::masked(m.inner.fresh_lists()?, &m.mask)),
            Self::Scattered(s) => Some(Self::ordered_scatter(
                s.inner.fresh_lists()?,
                s.positions.clone(),
                s.rows,
            )),
            Self::Picked(p) => Some(p.source.fresh_lists()?.select(&p.positions)),
            Self::Stitched(s) => {
                let mut changed = None;
                for (i, source) in s.sources.iter().enumerate() {
                    if let Some(next) = source.fresh_lists() {
                        changed.get_or_insert_with(|| s.sources.clone())[i] = next;
                    }
                }
                let sources = changed?;
                let occurrences = match &s.occurrences {
                    Occurrences::Borrowed => Occurrences::Borrowed,
                    _ => Occurrences::weave(sources.iter().any(Self::plain_lists)),
                };
                Some(Self::route(
                    sources,
                    s.located.clone(),
                    occurrences,
                    s.record_rows.clone(),
                ))
            }
            Self::Dated(d) => {
                let next = d.active().fresh_lists()?;
                Some(d.snapshot(|_| next))
            }
            _ => None,
        }
    }

    pub(super) fn plain_row(&self, row: usize, lend: bool) -> Option<Variable> {
        let mut path = OccurrencePath::default();
        let (mut base, mut at) = path.extend(self, row)?;
        while let Self::Dated(date) = base {
            let source = if lend { date.dense() } else { date.active() };
            (base, at) = path.extend(source, at)?;
        }
        let Self::List(list) = base else { return None };
        path.list(list, at, lend)
    }

    pub(crate) fn lent_row(&self, row: usize) -> Option<Variable> {
        self.plain_row(row, false)
    }

    // Dense promotion is still a read of these logical occurrences.
    // Preserve presence independently of whether a value is null.
    fn dense_lists(&self) -> Self {
        let rows = self.len();
        if matches!(self, Self::Stitched(_)) {
            crate::compiled::census::Census::domain("woven cells", rows, 0);
        }
        let values = Self::Any(
            (0..rows)
                .map(|row| {
                    self.plain_row(row, true)
                        .unwrap_or_else(|| self.materialize(row))
                })
                .collect(),
        );
        match self.presence(rows) {
            Some(mask) if !Bits::full(&mask, 0, rows) => Self::masked(values, &mask.into()),
            _ => values,
        }
    }

    fn dense(&self, positions: &[usize]) -> Leaf<'a> {
        match self {
            Leaf::Any(values) => Leaf::Any(positions.iter().map(|&i| values[i].clone()).collect()),
            Leaf::Typed(typed) => Leaf::typed(typed.pick(positions)),
            Leaf::Joined(join) => Leaf::typed(join.array().pick(positions)),
            Leaf::Input(input) => Leaf::typed(Array::gather(&input.resolved(), positions)),
            Leaf::Masked(_) | Leaf::Scattered(_) => {
                if let Some(column) = self.gather_source() {
                    return Leaf::typed(Array::gather(&column, positions));
                }
                let mut array =
                    Array::from_values(positions.iter().map(|&at| self.materialize(at)).collect());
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
            Leaf::List(_) | Leaf::Object(_) => {
                Leaf::Any(positions.iter().map(|&i| self.materialize(i)).collect())
            }
            Leaf::Picked(picked) => {
                let composed: Vec<usize> =
                    positions.iter().map(|&i| picked.positions.at(i)).collect();
                picked.source.dense(&composed)
            }
            Leaf::Stitched(stitched) => {
                let located = positions.iter().map(|&row| stitched.located.get(row));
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
            || self.routed_container()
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
        self.select_with(
            Positions::Rows(positions.clone()),
            codes,
            Occurrences::gather(self.plain_lists()),
        )
    }

    pub fn select(&self, positions: &Positions) -> Self {
        self.select_as(positions, &Occurrences::gather(self.plain_lists()))
    }

    // Moving item coordinates across a container boundary must retain
    // the child's existing occurrences, including previously lent arrays.
    pub(super) fn rebase_items(&self, positions: &Positions) -> Self {
        self.select_as(positions, &Occurrences::Borrowed)
    }

    pub(crate) fn borrow_rows(&self, positions: &Rc<[usize]>) -> Self {
        self.select_with(
            Positions::Rows(positions.clone()),
            None,
            Occurrences::Borrowed,
        )
    }

    pub(crate) fn select_as(&self, positions: &Positions, occurrences: &Occurrences) -> Self {
        self.select_with(positions.clone(), None, occurrences.clone())
    }

    // A caller subset borrows rows. Only stored views encountered on
    // the way to the physical record can define their own occurrences.
    pub(crate) fn selected_source(
        &self,
        selected: Option<&Rc<[usize]>>,
        mut mask: impl FnMut(&[u64], usize, Option<&Positions>),
    ) -> (&Self, Option<Positions>, Occurrences) {
        let mut source = self;
        let mut positions = selected.cloned().map(Positions::Rows);
        let mut occurrences = Occurrences::Borrowed;
        loop {
            match source {
                Self::Masked(view) => {
                    mask(&view.mask, view.inner.len(), positions.as_ref());
                    source = &view.inner;
                }
                Self::Picked(view) => {
                    let (at, mode) = match &positions {
                        Some(outer) => view.compose(outer, &occurrences),
                        None => (view.positions.clone(), view.occurrences.clone()),
                    };
                    positions = Some(at);
                    occurrences = mode;
                    source = &view.source;
                }
                _ => return (source, positions, occurrences),
            }
        }
    }

    fn select_with(
        &self,
        positions: Positions,
        codes: Option<Rc<[i32]>>,
        mut occurrences: Occurrences,
    ) -> Self {
        crate::compiled::census::Census::movement("gather view", positions.len(), 0);
        // Keep ranges intact through further projections. Point selections
        // over a range still touch only the requested items.
        let (source, positions, codes) = match self {
            Leaf::Picked(picked) => {
                let (positions, mode) = picked.compose(&positions, &occurrences);
                occurrences = mode;
                (picked.source.clone(), positions, None)
            }
            _ => (self.clone(), positions, codes),
        };
        Leaf::Picked(Rc::new(Picked {
            source,
            positions,
            occurrences,
            codes: codes
                .map(|keys| OnceCell::from(Some(keys)))
                .unwrap_or_default(),
            validity: OnceCell::new(),
            present: OnceCell::new(),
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
            Leaf::Joined(join) => join.array().column(),
            Leaf::Picked(picked) => picked
                .dense
                .get_or_init(|| {
                    crate::compiled::census::Census::movement(
                        "dense gather",
                        picked.positions.len(),
                        0,
                    );
                    if picked.source.plain_lists() {
                        self.dense_lists()
                    } else {
                        picked.source.dense(picked.positions.dense())
                    }
                })
                .materialize_column(),
            Leaf::Stitched(stitched) => stitched
                .dense
                .get_or_init(|| {
                    if self.plain_lists() {
                        self.dense_lists()
                    } else {
                        self.dense(&(0..stitched.located.len()).collect::<Vec<_>>())
                    }
                })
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
            Leaf::List(list) => !Bits::get(list.parents.spans(), row),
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
            Leaf::Stitched(_) | Leaf::Joined(_) => {
                Bits::present(self.materialize_column().validity, rows)
            }
            Leaf::Dated(dated) => dated.raw().validity(rows),
        }
    }

    fn routed_fields(&self) -> bool {
        match self {
            Self::Stitched(_) | Self::Scattered(_) => true,
            Self::Masked(mask) => mask.inner.routed_fields(),
            Self::Picked(pick) => pick.source.routed_fields(),
            Self::Dated(date) => date.raw().routed_fields(),
            _ => false,
        }
    }

    // Only storage or an already completed proof may establish density.
    // Never ask a value adapter to materialize its cells for this check.
    fn always_present(&self) -> bool {
        match self {
            Self::Any(_) | Self::Typed(_) | Self::Joined(_) | Self::Object(_) => true,
            Self::Input(input) => Self::unmasked(input.column),
            Self::Dated(date) => date.raw().always_present(),
            Self::Stitched(view) => matches!(view.present.get(), Some(None)),
            Self::Picked(view) => matches!(view.present.get(), Some(None)),
            _ => false,
        }
    }

    // Rank changes and record publication can retain an exact mask. Only
    // views with immutable routes own a computed proof, never a layout.
    pub(crate) fn field_presence(&self) -> Option<Rc<[u64]>> {
        match self {
            Self::Stitched(view) => view
                .present
                .get_or_init(|| {
                    let rows = view.located.len();
                    if view.sources.iter().all(Self::always_present)
                        && (0..rows).all(|row| {
                            let (piece, at) = view.located.at(row);
                            view.sources.get(piece).is_some_and(|s| at < s.len())
                        })
                    {
                        return None;
                    }
                    crate::compiled::census::Census::domain("stitched field presence", rows, 0);
                    let bits = Bits::of(rows, |row| self.present_at(row));
                    (!Bits::full(&bits, 0, rows)).then(|| bits.into())
                })
                .clone(),
            Self::Picked(pick) => {
                if let Self::Input(input) = &pick.source {
                    return input
                        .column
                        .validity
                        .or_else(|| input.column.resolved_validity())
                        .and_then(|_| pick.selected_validity().cloned());
                }
                if pick.source.always_present() {
                    return None;
                }
                pick.present
                    .get_or_init(|| {
                        let bits = match &pick.source {
                            Self::Records(records) => pick.positions.gather(records.presence()),
                            Self::List(list) => pick.positions.gather(list.parents.presence()),
                            Self::Masked(mask) if mask.inner.always_present() => {
                                pick.positions.gather(&mask.mask)
                            }
                            Self::Stitched(view) => match view.present.get() {
                                Some(Some(mask)) => pick.positions.gather(mask),
                                Some(None) => return None,
                                None => {
                                    pick.field_bits("selected field presence", Self::present_at)
                                }
                            },
                            _ => pick.field_bits("selected field presence", Self::present_at),
                        };
                        // A dense selection of a weave has no missing fields.
                        (!matches!(pick.source, Self::Stitched(_))
                            || !Bits::full(&bits, 0, pick.positions.len()))
                        .then(|| bits.into())
                    })
                    .clone()
            }
            Self::Dated(date) => date.raw().field_presence(),
            Self::Masked(view) if view.inner.always_present() => {
                let rows = view.inner.len();
                let mask = &view.mask;
                if mask.len() == rows.div_ceil(64)
                    && (rows.is_multiple_of(64) || *mask.last()? >> (rows % 64) == 0)
                {
                    Some(mask.clone())
                } else {
                    Some(Bits::window(mask, 0, rows).into())
                }
            }
            Self::Scattered(view) => Some(
                view.present
                    .get_or_init(|| self.presence(view.rows).expect("sparse column").into())
                    .clone(),
            ),
            _ => self.presence(self.len()).map(Into::into),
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
                if let Some(mask) = scattered.present.get() {
                    return Some(Bits::window(mask, 0, rows));
                }
                let inner = scattered.inner.presence(scattered.inner.len());
                let mut bits = vec![0u64; rows.div_ceil(64)];
                for (at, &row) in scattered.positions.iter().enumerate() {
                    if row < rows && inner.as_ref().is_none_or(|inner| Bits::get(inner, at)) {
                        Bits::set(&mut bits, row, true);
                    }
                }
                Some(bits)
            }
            Leaf::Picked(_) => self.field_presence().map(|bits| bits.to_vec()),
            Leaf::Stitched(view) if rows == view.located.len() => {
                self.field_presence().map(|bits| bits.to_vec())
            }
            Leaf::Stitched(_) => {
                let bits = Bits::of(rows, |row| self.present_at(row));
                (!Bits::full(&bits, 0, rows)).then_some(bits)
            }
            Leaf::Dated(dated) => dated.raw().presence(rows),
            Leaf::Input(input) => input
                .validity()
                .map(|(bits, offset)| Bits::window(bits, offset, rows)),
            Leaf::Records(records) => Some(Bits::window(records.presence(), 0, rows)),
            Leaf::List(list) => Some(Bits::window(list.parents.presence(), 0, rows)),
            Leaf::Any(_) | Leaf::Typed(_) | Leaf::Joined(_) | Leaf::Object(_) => None,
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
                    .get_or_init(|| self.presence(scattered.rows).expect("sparse column").into());
                Bits::get(mask, row)
            }
            Leaf::Picked(picked) => {
                row >= picked.positions.len()
                    || match picked.present.get() {
                        Some(mask) => mask.as_ref().is_none_or(|bits| Bits::get(bits, row)),
                        None => picked.source.present_at(picked.positions.at(row)),
                    }
            }
            Leaf::Stitched(view) => match view.present.get() {
                Some(mask) => {
                    row < view.located.len()
                        && mask.as_ref().is_none_or(|bits| Bits::get(bits, row))
                }
                None => self
                    .source(row)
                    .is_some_and(|(part, at)| part.present_at(at)),
            },
            Leaf::Dated(dated) => dated.raw().present_at(row),
            Leaf::Input(input) => match input.column.validity {
                Some((_, usize::MAX)) => true,
                _ => input.column.valid(row),
            },
            Leaf::Records(records) => Bits::get(records.presence(), row),
            Leaf::List(list) => Bits::get(list.parents.presence(), row),
            Leaf::Any(_) | Leaf::Typed(_) | Leaf::Joined(_) | Leaf::Object(_) => true,
        }
    }

    // A full validity bitmap alone is insufficient. Dynamic values, dictionary
    // codes and text offsets can still produce null even on a valid row.
    // Only return true when presence and a value are both guaranteed.
    pub(in crate::compiled) fn dense_values(&self) -> bool {
        match self {
            Leaf::Joined(join) => join.dense(),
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
            Leaf::List(list) => Bits::full(list.parents.spans(), 0, self.len()),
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

    // Mirror valued() at a reached physical cell. Internal codes already
    // denote normalized values. Foreign dictionaries can have missing
    // codes, present null entries or another column with its own masks.
    fn valued_at(&self, row: usize) -> bool {
        match self {
            Self::Input(input) => {
                if let Some(bits) = input.valued.get() {
                    return Bits::get(bits, row);
                }
                if let Values::Dict { values, .. } = input.column.values {
                    if !matches!(values, Dictionary::Column(_)) && values.len() <= input.rows {
                        return input.column.valid(row)
                            && input.column.code(row).is_some_and(|code| {
                                code < values.len() && Self::dictionary_valued(values, code)
                            });
                    }
                }
            }
            Self::Typed(array) => {
                if let Store::Coded { codes, .. } = &array.values {
                    return array.valid(row) && codes.get(row).is_some_and(|&code| code >= 0);
                }
            }
            Self::Joined(join) if join.dense() => return true,
            _ => {}
        }
        !self.null(row)
    }

    fn dictionary_valued(values: Dictionary<'_>, code: usize) -> bool {
        values.valid(code)
            && !matches!(values, Dictionary::Any(v) if v.get(code).is_none_or(|v| matches!(v, Variable::Null)))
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
                    if picked.source.routed_fields() {
                        return picked.field_bits("selected field values", Self::valued_at);
                    }
                    picked
                        .positions
                        .gather(&picked.source.valued(picked.source.len()))
                }),
            },
            // Packed parents already carry exact span validity. Read
            // one bit per winner, not a full mask for every live piece.
            Leaf::Stitched(stitched) if stitched.aligned_lists() => {
                Bits::of(rows, |row| !self.null(row))
            }
            Leaf::Stitched(stitched) => {
                let parts: Vec<Vec<u64>> = stitched
                    .sources
                    .iter()
                    .map(|leaf| leaf.valued(leaf.len()))
                    .collect();
                Bits::of(rows, |row| {
                    stitched.located.get(row).is_some_and(|(piece, at)| {
                        parts.get(piece).is_some_and(|bits| Bits::get(bits, at))
                    })
                })
            }
            Leaf::Records(records) => Bits::window(records.validity(), 0, rows),
            Leaf::List(list) => Bits::window(list.parents.spans(), 0, rows),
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
                    .map(|code| Self::dictionary_valued(values, code))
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

    // Irregular predicate results keep their own logical coordinates.
    // A missing or nonboolean value is distinct from a valid false for
    // ordered unary tests. Resolve the row once without a shape probe.
    pub(crate) fn boolean(&self, row: usize) -> Option<bool> {
        let (leaf, at) = self.origin(row)?;
        let column = match leaf {
            Self::Any(values) => Column::new(Values::Any(values)),
            Self::Input(input) => input.column,
            Self::Typed(array) => array.column(),
            Self::Joined(join) => join.array().column(),
            Self::Dated(dated) => return dated.active().boolean(at),
            Self::Records(_) | Self::List(_) | Self::Object(_) => return None,
            _ => unreachable!("origin peels selections"),
        };
        column.valid(at).then(|| column.boolean(at)).flatten()
    }

    pub fn len(&self) -> usize {
        match self {
            Leaf::Input(input) => input.rows,
            Leaf::Masked(masked) => masked.inner.len(),
            Leaf::Scattered(scattered) => scattered.rows,
            Leaf::Any(values) => values.len(),
            Leaf::Typed(typed) => typed.len(),
            Leaf::Joined(join) => join.rows,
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
    fn compact_rejoin_masks_visit_only_the_selected_ordinals() {
        use crate::compiled::core::list::Offsets;
        use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};

        let cells = [
            Variable::Bool(true),
            Variable::Null,
            Variable::Bool(false),
            Variable::Bool(true),
        ];
        let raw = Leaf::input(Column::with_validity(Values::Any(&cells), &[0b10110], 1), 4);
        let sparse = Leaf::scattered(raw.clone(), Rc::from([3, 65, 70, 4095]), 4096);
        let dictionary = Leaf::input(
            Column::new(Values::Dict {
                keys: &[1, 0, 2, -1],
                values: Dictionary::Any(&cells),
            }),
            4,
        );
        let mut route = vec![(0, 0); 4096];
        route[21..28].copy_from_slice(&[
            (0, 3),
            (0, 65),
            (0, 70),
            (1, 0),
            (1, 1),
            (1, 3),
            (0, 4095),
        ]);
        let source = Leaf::stitched(vec![sparse.clone(), dictionary.clone()], route.into());
        let mask = Bits::of(4096, |i| i != 25);
        let masked = Leaf::masked(source.clone(), &mask.into());
        let picked = masked.pick(&Rc::from([27, 21, 22, 23, 24, 25, 26, 21, 0]));
        let ranges = source.select(&Positions::ranges(
            Rc::new(Offsets::new(Rc::from([0, 3, 3, 7, 9]))),
            Some(vec![21, 0, 24, 21]),
        ));

        inspect::record_columns();
        // A null payload and a missing dictionary code still name fields.
        assert_eq!(picked.presence(9), Some(vec![0b011010111]));
        assert_eq!(picked.valued(9), vec![0b010000011]);
        assert_eq!(ranges.presence(9), Some(vec![0b111111011]));
        assert_eq!(ranges.valued(9), vec![0b011010001]);
        let log = inspect::columns();
        for operation in ["selected field presence", "selected field values"] {
            assert_eq!(
                log.iter().filter(|e| **e == Domain(operation, 9)).count(),
                2
            );
        }
        let Leaf::Scattered(view) = &sparse else {
            unreachable!()
        };
        assert!(view.present.get().is_none());
        assert!(view.dense.get().is_none());
        for field in [&raw, &dictionary] {
            let Leaf::Input(input) = field else {
                unreachable!()
            };
            assert!(input.valued.get().is_none());
        }
        // Compare against the full masks only after checking cold work.
        for selection in [&picked, &ranges] {
            let Leaf::Picked(pick) = selection else {
                unreachable!()
            };
            let full = &pick.source;
            assert_eq!(
                selection.presence(9),
                Some(pick.positions.gather(&full.presence(4096).unwrap()))
            );
            assert_eq!(
                selection.valued(9),
                pick.positions.gather(&full.valued(4096))
            );
        }
    }

    #[test]
    fn dense_foreign_picks_keep_implicit_presence_and_null_routes_check_coverage() {
        use zen_expression::lane::{Decimal128, Temporal};

        let days = Temporal::date32(&[0, 1]);
        let amounts = Decimal128::new(&[2, 7], 0);
        for values in [Values::Temporal(&days), Values::Decimal128(&amounts)] {
            let leaf = Leaf::input(Column::new(values), 2);
            let picked = leaf.pick(&Rc::from([1, 0, 1]));
            assert!(picked.field_presence().is_none());
            assert!(picked.presence(3).is_none());
            let Leaf::Picked(pick) = picked else {
                unreachable!()
            };
            assert!(pick.validity.get().is_none());
        }
        // Present null is dense, but a missing source cannot inherit that proof.
        let route = Leaf::borrowed_route(vec![Leaf::nulls(1)], Rc::from([(0, 0), (1, 0)]));
        assert_eq!(route.presence(2), Some(vec![1]));
        assert!(route.present_at(0));
        assert!(!route.present_at(1));
    }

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
            assert!(leaf.known_scalar());
            let masked = Leaf::masked(leaf.clone(), &Rc::from([5]));
            assert!(masked.known_scalar());
            let Leaf::Masked(mask) = &masked else {
                unreachable!()
            };
            assert!(mask.bits.get().is_none());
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
            let route = Leaf::stitched(vec![leaf.clone()], Rc::from([(0, 2), (0, 0), (0, 1)]));
            let selected = route.pick(&Rc::from([0, 1, 0, 2]));
            assert_eq!(selected.presence(4), Some(vec![present]));
            assert_eq!(selected.valued(4), vec![5]);
            assert!(input.valued.get().is_none());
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
