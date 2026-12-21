use super::{Bits, FieldLayers, Leaf, Occurrences, Records};
use crate::compiled::census::Census;
use crate::compiled::core::list::{Layout, Offsets, Positions};
use std::cell::{OnceCell, RefCell};
use std::rc::Rc;
use zen_expression::lane::{Column, Dictionary, Values};
use zen_expression::Variable;

// External list coordinates are logical, unlike the offsets of Records
// and List. A short child need not decode to null beyond its declared
// length (structs, booleans and nested lists are examples). Keep the
// actual coordinates and let each selected Lane column decode them.
pub(crate) struct NativeLayout {
    layout: Layout,
    physical: usize,
    extent: usize,
    beyond: usize,
}

pub(crate) struct NativeRows {
    extent: usize,
    pick: Option<Positions>,
}

impl NativeLayout {
    pub(crate) fn new(rows: usize, physical: usize) -> Self {
        Self {
            layout: Layout::new(rows),
            physical,
            extent: 0,
            beyond: 0,
        }
    }

    pub(crate) fn push(&mut self, span: Option<(usize, usize)>) -> bool {
        if !self.layout.push(span) {
            return false;
        }
        if let Some((start, end)) = span {
            if start < end {
                self.extent = self.extent.max(end);
                self.beyond += end.saturating_sub(start.max(self.physical));
            }
        }
        true
    }

    pub(crate) fn padded(&self) -> bool {
        self.beyond != 0
    }

    pub(crate) fn finish(self) -> (Rc<Offsets>, Vec<u64>, NativeRows) {
        if self.padded() {
            Census::domain("list ordinals beyond child", self.beyond, 0);
        }
        // The extent is metadata only. In particular, a one-element span
        // starting at i32::MAX - 1 must not allocate a source-sized mask.
        let (offsets, valid, pick) = self.layout.finish(self.extent);
        (
            offsets,
            valid,
            NativeRows {
                extent: self.extent,
                pick,
            },
        )
    }
}

impl NativeRows {
    // Structs can lend structural children, and lists can lend their
    // array or items. Look through borrowed dictionaries without reading
    // a code, walking member names or opening a receiver directory.
    pub(crate) fn structural(mut column: Column<'_>) -> bool {
        while let Values::Dict {
            values: Dictionary::Column(next),
            ..
        } = column.values
        {
            column = *next;
        }
        matches!(column.values, Values::Struct { .. } | Values::List { .. })
    }

    pub(crate) fn selection(extent: usize, pick: Option<&Positions>) -> Self {
        Self {
            extent,
            pick: pick.cloned(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.pick.as_ref().map_or(self.extent, Positions::len)
    }

    pub(crate) fn bind<'a>(&self, column: Column<'a>) -> Leaf<'a> {
        let source = Leaf::input(column, self.extent);
        match &self.pick {
            Some(pick) => source.select(pick),
            None => source,
        }
    }

    // A projected child and its caller must see the same native receiver
    // directory, including when their selections are different.
    pub(crate) fn member<'a>(
        &self,
        input: &Input<'a>,
        slot: usize,
        field: Column<'a>,
        occurrences: &Occurrences,
    ) -> Leaf<'a> {
        if !Self::structural(field) {
            return self.bind(field);
        }
        let source = input.structural_member(slot, field, self.extent);
        match &self.pick {
            Some(at) => source.select_as(at, occurrences),
            None => source,
        }
    }

    pub(crate) fn mask(&self, column: Column<'_>) -> Option<Vec<u64>> {
        if let Some(pick) = &self.pick {
            column.validity.or_else(|| column.resolved_validity())?;
            return Some(Bits::of(pick.len(), |i| column.valid(pick.at(i))));
        }
        let (bits, offset) = column.resolved_validity()?;
        Some(Bits::window(bits, offset, self.extent))
    }
}

// A present field can contain null (e.g. a missing dictionary code).
// Only spans admit child ordinals, including a valid empty range for [].
// Keep one bitmap unless a parent actually needs the distinction. Both
// kinds of packed list share it, independently of the child null mask.
#[derive(Clone, Debug)]
pub(crate) struct ListMask {
    spans: Rc<[u64]>,
    present: Option<Rc<[u64]>>,
}

impl From<Vec<u64>> for ListMask {
    fn from(spans: Vec<u64>) -> Self {
        Self::new(spans, None)
    }
}

impl ListMask {
    pub(super) fn new(spans: Vec<u64>, present: Option<Vec<u64>>) -> Self {
        let present = present.filter(|bits| bits != &spans).map(Rc::from);
        Self {
            spans: spans.into(),
            present,
        }
    }

    pub(crate) fn bind(spans: Vec<u64>, source: &Leaf<'_>) -> Self {
        // Reopening an unselected packed member preserves both masks.
        // A selection or a rejected range still needs its own coordinates.
        let packed = match source {
            Leaf::Records(records) => Some(&records.parents),
            Leaf::List(list) => Some(&list.parents),
            _ => None,
        };
        if let Some(mask) = packed.filter(|mask| mask.spans.as_ref() == spans.as_slice()) {
            return mask.clone();
        }
        let rows = source.len();
        let present = (!Bits::full(&spans, 0, rows))
            .then(|| source.presence(rows).unwrap_or_else(|| Bits::ones(rows)));
        Self::new(spans, present)
    }

    pub(crate) fn spans(&self) -> &Rc<[u64]> {
        &self.spans
    }

    pub(crate) fn presence(&self) -> &Rc<[u64]> {
        self.present.as_ref().unwrap_or(&self.spans)
    }

    pub(super) fn distinct(&self) -> Option<&[u64]> {
        self.present.as_deref()
    }

    pub(super) fn masked(&self, mask: &[u64], rows: usize) -> Self {
        let restrict = |bits: &[u64]| {
            let mut out = Bits::window(bits, 0, rows);
            for (i, word) in out.iter_mut().enumerate() {
                *word &= mask.get(i).copied().unwrap_or(0);
            }
            out
        };
        Self::new(restrict(self.spans()), self.distinct().map(restrict))
    }

    pub(crate) fn allow_empty(&mut self, row: usize) {
        Bits::on(Rc::make_mut(&mut self.spans), row);
        if let Some(present) = &mut self.present {
            Bits::on(Rc::make_mut(present), row);
        }
    }
}

// Lane can expose a reconstructed list before a dense reader runs.
// Keep rows on the same view that would own the dense cells. In
// particular, separate gather positions can refer to the same parent
// while owning different reconstructed arrays.
#[derive(Debug, Default)]
pub(super) struct ListCells(OnceCell<Box<RefCell<ahash::HashMap<usize, Variable>>>>);

impl ListCells {
    pub(super) fn active(&self) -> bool {
        self.0.get().is_some()
    }

    pub(super) fn lent(&self, row: usize) -> Option<Variable> {
        self.0.get()?.borrow().get(&row).cloned()
    }

    pub(super) fn row(&self, row: usize, build: impl FnOnce() -> Variable) -> Variable {
        self.0
            .get_or_init(Default::default)
            .borrow_mut()
            .entry(row)
            .or_insert_with(build)
            .clone()
    }

    pub(super) fn rows(
        &self,
        len: usize,
        build: impl Fn(usize) -> Variable,
    ) -> impl Iterator<Item = Variable> {
        let mut cells = self.0.get().map(|selected| selected.take());
        (0..len).map(move |row| {
            cells
                .as_mut()
                .and_then(|map| map.remove(&row))
                .unwrap_or_else(|| build(row))
        })
    }
}

// A trace projection can compact the same partition several times.
// Coordinates belong to the physical source, never to an offsets buffer.
// A patched list uses the immutable record directory and absolute start.
// The reader checks span length and the one possibly altered slot.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub(crate) struct ListRow(super::occurrence::Identity, usize);

#[derive(Debug)]
pub(crate) struct ObservedRows {
    source: super::occurrence::Identity,
    rows: Vec<(usize, usize)>,
}

// Unlike Records, the immediate child of this list is a single value
// (possibly another list). Consumers can open it without decoding cells.
#[derive(Debug)]
pub(crate) struct List<'a> {
    pub(super) id: super::occurrence::Identity,
    pub child: Leaf<'a>,
    pub offsets: Rc<[i32]>,
    pub parents: ListMask,
    pub(super) projected: crate::compiled::runtime::ItemCache,
    pub(crate) observed: Option<Box<ObservedRows>>,
    selected: ListCells,
    editable: std::cell::Cell<bool>,
    dense: OnceCell<Vec<Variable>>,
}

impl<'a> List<'a> {
    #[cfg(test)]
    pub fn leaf(child: Leaf<'a>, offsets: Rc<[i32]>, valid: Rc<[u64]>) -> Leaf<'a> {
        Self::packed(
            child,
            offsets,
            ListMask {
                spans: valid,
                present: None,
            },
        )
    }

    pub fn packed(child: Leaf<'a>, offsets: Rc<[i32]>, parents: ListMask) -> Leaf<'a> {
        Leaf::List(Rc::new(Self {
            id: Default::default(),
            child,
            offsets,
            parents,
            projected: Default::default(),
            observed: None,
            selected: Default::default(),
            editable: Default::default(),
            dense: OnceCell::new(),
        }))
    }

    pub fn range(&self, row: usize) -> Option<(usize, usize)> {
        Bits::get(self.parents.spans(), row)
            .then(|| (self.offsets[row] as usize, self.offsets[row + 1] as usize))
    }

    // IndexedReturn installed at most one captured item in each parent.
    // The caller proves that the untouched record fields are immutable.
    // Retain just the winning coordinates and the slot to verify on read.
    pub(crate) fn observations(
        &self,
        rows: &[usize],
        immutable: impl Fn(&Leaf<'a>) -> bool,
    ) -> Option<Box<ObservedRows>> {
        let Leaf::Stitched(route) = &self.child else {
            return None;
        };
        let Locations::Patched { positions, .. } = &route.located else {
            return None;
        };
        let [Leaf::Records(records), Leaf::Any(_)] = route.sources.as_slice() else {
            return None;
        };
        if !rows.is_sorted_by(|a, b| a < b)
            || !records
                .ordered_fields()
                .iter()
                .all(|(_, field, _)| immutable(field))
        {
            return None;
        }
        let mut selected = Vec::with_capacity(rows.len());
        for &row in rows {
            let (a, b) = self.range(row).unwrap_or_default();
            let i = positions.partition_point(|&at| at < a);
            if positions.get(i + 1).is_some_and(|&at| at < b) {
                return None;
            }
            let check = positions
                .get(i)
                .filter(|&&at| at < b)
                .map_or(usize::MAX, |&at| at - a);
            selected.push((a, check));
        }
        Census::domain(
            "trace indexed list coordinates",
            rows.len(),
            size_of::<(usize, usize)>(),
        );
        Some(Box::new(ObservedRows {
            source: *records.observed.get_or_init(Default::default),
            rows: selected,
        }))
    }

    pub(crate) fn observed_row(&self, row: usize) -> Option<(ListRow, Option<usize>)> {
        if let Some(source) = &self.observed {
            let (at, check) = source.rows[row];
            return Some((
                ListRow(source.source, at),
                (check != usize::MAX).then_some(check),
            ));
        }
        if let Leaf::Records(records) = &self.child {
            return Some((ListRow(*records.observed.get()?, self.range(row)?.0), None));
        }
        self.child
            .plain_lists()
            .then_some((ListRow(self.id, row), None))
    }

    pub fn materialize(&self, row: usize) -> Variable {
        // The array needs an independent shell, but its stored items
        // already carry the request's identities. Keep them in order.
        if let Leaf::Any(values) = &self.child {
            let Some((a, b)) = self.range(row) else {
                return Variable::Null;
            };
            if let Some(items) = values.get(a..b) {
                Census::domain(
                    "list items materialized",
                    items.len(),
                    size_of::<Variable>(),
                );
                return Variable::from_array(items.to_vec());
            }
        }
        self.materialize_with(row, Leaf::materialize)
    }

    pub(crate) fn materialize_with(
        &self,
        row: usize,
        mut read: impl FnMut(&Leaf<'a>, usize) -> Variable,
    ) -> Variable {
        match self.range(row) {
            Some((a, b)) => {
                crate::compiled::census::Census::domain(
                    "list items materialized",
                    b - a,
                    size_of::<Variable>(),
                );
                // A whole read crosses each override once. For a real
                // gather retain its occurrence directory as usual.
                if let Leaf::Stitched(parts) = &self.child {
                    if matches!(parts.occurrences, Occurrences::Borrowed) {
                        if let Some(rows) = parts.located.span(a..b) {
                            return Variable::from_array(
                                rows.map(|(piece, at)| read(&parts.sources[piece], at))
                                    .collect(),
                            );
                        }
                    }
                }
                Variable::from_array((a..b).map(|i| read(&self.child, i)).collect())
            }
            None => Variable::Null,
        }
    }

    // A private dense cache is disposable. A Lane consumer may edit
    // any lent cell, even if the handle is dropped and its length never
    // changes. Remember the operation, not a guess from the refcount.
    pub(crate) fn has_lent_cells(&self) -> bool {
        self.editable.get() || self.selected.active()
    }

    pub(super) fn lend_dense(&self) {
        self.editable.set(true);
    }

    pub(super) fn lent(&self, row: usize) -> Option<Variable> {
        if !self.has_lent_cells() {
            return None;
        }
        match self.dense.get() {
            Some(cells) => cells.get(row).cloned(),
            None => self.selected.lent(row),
        }
    }

    pub(super) fn lane_row(&self, row: usize) -> Variable {
        match self.dense.get() {
            Some(cells) => {
                self.lend_dense();
                cells[row].clone()
            }
            None => self.selected.row(row, || self.materialize(row)),
        }
    }

    pub(super) fn dense(&self) -> &[Variable] {
        self.dense.get_or_init(|| {
            let rows = self.offsets.len() - 1;
            crate::compiled::census::Census::domain(
                "list dense cells",
                rows,
                size_of::<Variable>(),
            );
            self.selected
                .rows(rows, |row| self.materialize(row))
                .collect()
        })
    }
}

#[derive(Debug)]
pub(crate) struct Picked<'a> {
    pub(super) source: Leaf<'a>,
    pub(super) positions: Positions,
    pub(crate) occurrences: Occurrences,
    pub(super) codes: OnceCell<Option<Rc<[i32]>>>,
    pub(super) validity: OnceCell<Rc<[u64]>>,
    // Immutable field membership, independent of gathered value validity.
    pub(super) present: OnceCell<Option<Rc<[u64]>>>,
    pub(super) dense: OnceCell<Leaf<'a>>,
}

#[derive(Debug)]
pub(crate) struct Stitched<'a> {
    pub(super) sources: Vec<Leaf<'a>>,
    pub(super) located: Locations,
    // A transient projection borrows each existing occurrence. An
    // ordinary weave has logical occurrences of its own.
    pub(super) occurrences: Occurrences,
    pub(super) structural: OnceCell<bool>,
    pub(super) plain: OnceCell<bool>,
    pub(super) present: OnceCell<Option<Rc<[u64]>>>,
    // Source zero is an aligned record on these rows. Other rows
    // are explicit nulls, independent of an enclosing presence mask.
    pub(super) record_rows: Option<Rc<[u64]>>,
    pub(super) dense: OnceCell<Leaf<'a>>,
}

// A general weave has an arbitrary destination for each row. A sparse
// replacement borrows source zero in order except at the sorted positions
// of source one. In particular, a single edited item in a long span does
// not need an item-sized routing table.
#[derive(Clone, Debug)]
pub(crate) enum Locations {
    Dense(Rc<[(usize, usize)]>),
    // A complete disjoint wave, in the original coordinates of its
    // pieces. Projecting an exact stored member preserves this proof.
    Partition(Rc<[(usize, usize)]>),
    // Only the piece changes. The physical and logical parent ordinal
    // are identical. See aligned for the construction proof.
    Aligned(super::aligned::Aligned),
    Patched { len: usize, positions: Rc<[usize]> },
}

impl Locations {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Dense(rows) | Self::Partition(rows) => rows.len(),
            Self::Aligned(rows) => rows.len(),
            Self::Patched { len, .. } => *len,
        }
    }

    pub(crate) fn at(&self, row: usize) -> (usize, usize) {
        match self {
            Self::Dense(rows) | Self::Partition(rows) => rows[row],
            Self::Aligned(rows) => (rows.piece(row), row),
            Self::Patched { positions, .. } => match positions.binary_search(&row) {
                Ok(i) => (1, i),
                Err(_) => (0, row),
            },
        }
    }

    pub(super) fn get(&self, row: usize) -> Option<(usize, usize)> {
        (row < self.len()).then(|| self.at(row))
    }

    pub(super) fn span(
        &self,
        range: std::ops::Range<usize>,
    ) -> Option<impl Iterator<Item = (usize, usize)> + '_> {
        if range.start > range.end || range.end > self.len() {
            return None;
        }
        let mut next = match self {
            Self::Dense(_) | Self::Partition(_) | Self::Aligned(_) => 0,
            Self::Patched { positions, .. } => positions.partition_point(|&i| i < range.start),
        };
        Some(range.map(move |row| match self {
            Self::Dense(rows) | Self::Partition(rows) => rows[row],
            Self::Aligned(rows) => (rows.piece(row), row),
            Self::Patched { positions, .. } if positions.get(next) == Some(&row) => {
                next += 1;
                (1, next - 1)
            }
            Self::Patched { .. } => (0, row),
        }))
    }
}

#[derive(Debug)]
pub(crate) struct Input<'a> {
    pub(crate) descriptor: crate::compiled::runtime::Descriptor,
    // Logical source identity, never the address of the borrowed buffers.
    // Allocate an item directory only for a reached receiver projection.
    pub(super) receivers: OnceCell<super::records::packed::NativeReceivers<'a>>,
    pub(super) dates: OnceCell<super::dates::Sources>,
    pub column: Column<'a>,
    pub rows: usize,
    pub(super) valued: OnceCell<Vec<u64>>,
    pub(super) bound: OnceCell<Box<Column<'a>>>,
}

impl<'a> Input<'a> {
    // Only a masked foreign view may need a whole-bitmap comparison.
    // Keep the binding with this invocation's immutable input. Ordinary
    // columns and scalar row reads never allocate a binding.
    pub(super) fn resolved(&self) -> Column<'a> {
        if self.column.validity.is_some()
            && matches!(
                self.column.values,
                Values::Decimal128(_) | Values::Temporal(_) | Values::Float64(_)
            )
        {
            return **self.bound.get_or_init(|| Box::new(self.column.resolved()));
        }
        self.column.resolved()
    }

    pub(super) fn validity(&self) -> Option<(&'a [u64], usize)> {
        match self.column.values {
            Values::Decimal128(_) | Values::Temporal(_) => self.resolved().validity,
            _ => self.column.validity,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Masked<'a> {
    pub(super) inner: Leaf<'a>,
    pub(super) mask: Rc<[u64]>,
    pub(super) bits: OnceCell<Rc<[u64]>>,
    pub(super) records: OnceCell<Option<Rc<Records<'a>>>>,
}

impl<'a> Picked<'a> {
    pub(crate) fn parts(&self) -> (&Leaf<'a>, &Positions) {
        (&self.source, &self.positions)
    }
}

impl<'a> Stitched<'a> {
    pub(crate) fn parts(&self) -> (&[Leaf<'a>], &Locations) {
        (&self.sources, &self.located)
    }

    pub(crate) fn with_pieces(&self, sources: Vec<Leaf<'a>>) -> Leaf<'a> {
        debug_assert_eq!(sources.len(), self.sources.len());
        Leaf::routed(sources, self.located.clone(), self.occurrences.clone())
    }
}

impl<'a> Scattered<'a> {
    pub(crate) fn source(&self) -> &Leaf<'a> {
        &self.inner
    }
}

impl<'a> Masked<'a> {
    pub(crate) fn parts(&self) -> (&Leaf<'a>, &Rc<[u64]>) {
        (&self.inner, &self.mask)
    }

    pub(super) fn bits(&self) -> &Rc<[u64]> {
        self.bits.get_or_init(|| {
            let rows = self.inner.len();
            let mut bits = self.inner.validity(rows);
            bits.iter_mut()
                .zip(self.mask.iter())
                .for_each(|(b, m)| *b &= m);
            bits.iter_mut().skip(self.mask.len()).for_each(|b| *b = 0);
            bits.into()
        })
    }
}

#[derive(Debug)]
pub(crate) struct Scattered<'a> {
    pub(super) present: OnceCell<Rc<[u64]>>,
    pub(super) inner: Leaf<'a>,
    pub(super) positions: Rc<[usize]>,
    pub(super) rows: usize,
    pub(super) dense: OnceCell<Leaf<'a>>,
}

pub(crate) trait Dating {
    fn convert(&self, value: &Variable) -> Option<Variable>;

    fn within(&self, field: &str) -> Option<Rc<dyn Dating>>;

    // Only entity declarations whose conversion distributes over
    // physical fields can be split at a child boundary.
    fn record(&self) -> bool {
        false
    }

    fn member(&self, _path: &str) -> Option<Rc<dyn Dating>> {
        None
    }
}

pub(crate) struct Dated<'a> {
    raw: Leaf<'a>,
    len: usize,
    dating: Rc<dyn Dating>,
    dense: OnceCell<Leaf<'a>>,
}

impl std::fmt::Debug for Dated<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dated")
            .field("raw", &self.raw)
            .field("len", &self.len)
            .finish()
    }
}

impl<'a> Dated<'a> {
    pub fn leaf(raw: Leaf<'a>, len: usize, dating: Rc<dyn Dating>) -> Leaf<'a> {
        Leaf::Dated(Rc::new(Dated {
            raw,
            len,
            dating,
            dense: OnceCell::new(),
        }))
    }

    pub(super) fn active(&self) -> &Leaf<'a> {
        self.dense.get().unwrap_or(&self.raw)
    }

    pub fn raw(&self) -> &Leaf<'a> {
        &self.raw
    }

    pub(super) fn pending_record(&self) -> Option<&Rc<dyn Dating>> {
        (self.dense.get().is_none() && self.dating.record()).then_some(&self.dating)
    }

    // A materialized conversion can already have exposed mutable cells.
    // Until then, freeze the source and retain the declaration and zone.
    // A fresh descriptor must never share the live conversion cache.
    pub(crate) fn snapshot(&self, freeze: impl FnOnce(&Leaf<'a>) -> Leaf<'a>) -> Leaf<'a> {
        if let Some(value) = self.dense.get() {
            return freeze(value);
        }
        Self::leaf(freeze(&self.raw), self.len, self.dating.clone())
    }

    // A selection can precede or follow a declaration. Missing values
    // have no conversion in either order. A present null still reaches
    // the declaration as usual.
    pub(super) fn convert(&self, row: usize, value: &Variable) -> Option<Variable> {
        if matches!(value, Variable::Null) && !self.raw.present_at(row) {
            return None;
        }
        self.dating.convert(value)
    }

    pub fn materialize(&self, row: usize) -> Variable {
        if let Some(dense) = self.dense.get() {
            return dense.materialize(row);
        }
        let value = self.raw.materialize(row);
        self.convert(row, &value).unwrap_or(value)
    }
}

// Both date conversion and an escaping point read need the same native
// list coordinates. Keep the item columns intact for the packed reader.
impl<'a> Leaf<'a> {
    pub(crate) fn listed(&self, dating: Option<&Dated<'a>>) -> Option<Leaf<'a>> {
        let Leaf::Input(input) = self.base()? else {
            return None;
        };
        let child = input.column.items()?;
        let Values::Struct { fields, len } = child.values else {
            return None;
        };
        // An escaping native read can decode only the reached parents.
        // Dated lists need converted member columns, so resolve conflicts
        // in the selected item coordinates before publishing a directory.
        let layered = input.descriptor.layered_items(child);
        if dating.is_none() && (layered || fields.iter().any(|(name, _)| name.is_empty())) {
            return None;
        }
        let count_rows = dating.map_or_else(|| self.len(), |d| d.len);
        let mut layout = NativeLayout::new(count_rows, len);
        for row in 0..count_rows {
            let span = self
                .origin(row)
                .and_then(|(_, at)| input.column.list_range(at));
            if !layout.push(span) {
                return None;
            }
        }
        let (offsets, valid, rows) = layout.finish();
        let count = rows.len();
        let alive: Option<Rc<[u64]>> = rows
            .mask(child)
            .filter(|bits| !Bits::full(bits, 0, count))
            .map(Rc::from);
        let mut dated = false;
        let members = fields
            .iter()
            .map(|&(name, column)| {
                let leaf = rows.bind(column);
                let value = match dating.and_then(|d| d.dating.within(name)) {
                    Some(dating) => {
                        dated = true;
                        // Dense conversion also visits null items. Hide
                        // their payloads before the declaration sees them.
                        let leaf = match &alive {
                            Some(bits) => Leaf::masked(leaf, bits),
                            None => leaf,
                        };
                        Dated::leaf(leaf, count, dating)
                    }
                    None => leaf,
                };
                let mut present = rows.mask(column).unwrap_or_else(|| Bits::ones(count));
                if let Some(alive) = &alive {
                    Bits::and(&mut present, alive);
                }
                let path = zen_types::path::DotPath::escape(name);
                (
                    zen_types::symbol::Symbol::from(path.as_ref()),
                    value,
                    present.into(),
                )
            })
            .collect();
        if dating.is_some() && !dated {
            return None;
        }
        let (members, order) = if layered {
            let layers = FieldLayers::bind(fields.iter().map(|&(name, _)| name));
            layers.resolve(count, members, |slot| {
                crate::compiled::runtime::Descriptor::layered_member(fields[slot].1)
            })
        } else {
            (members, None)
        };
        let nulls = alive.map(|bits| Bits::of(count, |row| !Bits::get(&bits, row)).into());
        Some(Leaf::Records(Rc::new(
            Records::new(
                count_rows,
                offsets.ends.clone(),
                ListMask::bind(valid, self),
                members,
                nulls,
            )
            .with_order(order),
        )))
    }
}

impl<'a> Dated<'a> {
    pub fn dense(&self) -> &Leaf<'a> {
        self.dense.get_or_init(|| {
            if let Some(listed) = self.raw.listed(Some(self)) {
                return listed;
            }
            let mut changed = false;
            let values: Vec<Variable> = (0..self.len)
                .map(|row| {
                    let value = self.raw.materialize(row);
                    match self.convert(row, &value) {
                        Some(next) => {
                            changed = true;
                            next
                        }
                        None => value,
                    }
                })
                .collect();
            if !changed {
                return self.raw.clone();
            }
            let any = Leaf::Any(values.into());
            let mut validity = self.raw.validity(self.len);
            Bits::trim(&mut validity, self.len);
            let valid = validity
                .iter()
                .map(|w| w.count_ones() as usize)
                .sum::<usize>();
            match valid == self.len {
                true => any,
                false => Leaf::masked(any, &validity.into()),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Visit;

    impl Dating for Visit {
        fn convert(&self, _: &Variable) -> Option<Variable> {
            None
        }

        fn within(&self, name: &str) -> Option<Rc<dyn Dating>> {
            (name == "when").then(|| Rc::new(Self) as Rc<dyn Dating>)
        }
    }

    #[test]
    fn dated_layers_convert_only_visible_values_and_preserve_insertion_ranks() {
        use crate::compiled::leaf::Json;
        use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
        use serde_json::json;

        struct Watch(Rc<RefCell<Vec<Variable>>>);

        impl Dating for Watch {
            fn convert(&self, value: &Variable) -> Option<Variable> {
                self.0.borrow_mut().push(value.clone());
                None
            }

            fn within(&self, name: &str) -> Option<Rc<dyn Dating>> {
                (name == "when").then(|| Rc::new(Self(self.0.clone())) as Rc<dyn Dating>)
            }
        }

        let first = ["skip", "hidden", "first", "unused", "absent", "null item"];
        let last = ["skip", "last", "ignored", "ignored", "absent", "null item"];
        let mut later = last.map(|text| Variable::from(json!(text)));
        later[3] = Variable::Null;
        let clean = [10, 11, 12, 13, 14, 15];
        let fields = [
            (
                "when",
                Column::with_validity(Values::Strs(&first), &[0b100111], 0),
            ),
            ("clean", Column::new(Values::I64(&clean))),
            (
                "when",
                Column::with_validity(Values::Any(&later), &[0b101011], 0),
            ),
        ];
        let items = Column::with_validity(
            Values::Struct {
                fields: &fields,
                len: 6,
            },
            &[0b011111],
            0,
        );
        let list = Column::new(Values::List {
            offsets: &[0, 1, 5, 6],
            child: (&items).into(),
        });
        let raw = Leaf::input(list, 3).pick(&Rc::from([1, 2]));
        let visits = Rc::new(RefCell::new(Vec::new()));
        let dated = Dated::leaf(raw.clone(), 2, Rc::new(Watch(visits.clone())));
        inspect::record_columns();
        let records = dated.records().unwrap();
        assert!(dated
            .records()
            .is_some_and(|other| Rc::ptr_eq(&records, &other)));
        let log = inspect::columns();
        assert!(log.contains(&Domain("layered member cells", 5)), "{log:?}");
        assert!(!log.iter().any(|e| matches!(
            e,
            Domain("native list materialized" | "native object materialized", _)
        )));
        assert_eq!(records.fields().len(), 2);
        assert_eq!(records.fields()[0].2.as_ref(), &[0b00111]);
        assert_eq!(records.ordered_fields()[0].2.as_ref(), &[0b00011]);
        assert_eq!(records.ordered_fields()[2].2.as_ref(), &[0b00100]);
        let borrowed = records.fields()[1].1.base().unwrap().materialize_column();
        assert!(matches!(borrowed.values, Values::I64(v) if std::ptr::eq(v, &clean[..])));
        let leaf = Leaf::Records(records);
        let json = Json::of(&leaf);
        for row in 0..2 {
            let expected = serde_json::to_string(&raw.materialize(row)).unwrap();
            assert_eq!(
                serde_json::to_string(&leaf.materialize(row)).unwrap(),
                expected
            );
            let mut bytes = Vec::new();
            assert!(json.write(row, &mut bytes));
            assert_eq!(bytes, expected.as_bytes());
        }
        assert_eq!(
            visits
                .borrow()
                .iter()
                .map(|v| v.to_value())
                .collect::<Vec<_>>(),
            [json!("last"), json!("first"), json!(null)]
        );
    }

    #[test]
    fn nested_duplicate_members_keep_clean_dated_siblings_packed() {
        use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
        let values = [
            ("v", Column::new(Values::I64(&[1, 2, 3]))),
            ("v", Column::with_validity(Values::I64(&[9, 8, 7]), &[5], 0)),
        ];
        let details = Column::new(Values::Struct {
            fields: &values,
            len: 3,
        });
        let indirect = Column::new(Values::Dict {
            keys: &[2, 1, 0],
            values: (&details).into(),
        });
        for detail in [details, indirect] {
            let fields = [
                ("details", detail),
                ("when", Column::new(Values::Strs(&["a", "b", "c"]))),
            ];
            let items = Column::new(Values::Struct {
                fields: &fields,
                len: 3,
            });
            let list = Column::new(Values::List {
                offsets: &[0, 1, 3],
                child: (&items).into(),
            });
            let raw = Leaf::input(list, 2).pick(&Rc::from([1]));
            assert!(raw.listed(None).is_none());
            let dated = Dated::leaf(raw.clone(), 1, Rc::new(Visit));
            inspect::record_columns();
            let records = dated.records().unwrap();
            let log = inspect::columns();
            assert_eq!(
                log.iter()
                    .filter(|e| **e == Domain("layered member cells", 2))
                    .count(),
                1
            );
            assert!(matches!(&records.fields()[0].1, Leaf::Any(_)));
            assert!(matches!(&records.fields()[1].1, Leaf::Dated(_)));
            assert_eq!(records.materialize(0), raw.materialize(0));
        }
    }

    #[test]
    fn dated_struct_lists_rebase_repeated_reversed_and_missing_spans_before_packing() {
        let fields = [
            ("when", Column::new(Values::Strs(&["a", "b"]))),
            ("n", Column::with_validity(Values::I64(&[1, 2]), &[1], 0)),
        ];
        let records = Column::with_validity(
            Values::Struct {
                fields: &fields,
                len: 2,
            },
            &[0b1101],
            0,
        );
        let list = Column::new(Values::List {
            offsets: &[-1, 1, 4, 2],
            child: (&records).into(),
        });
        let coded = Column::new(Values::Dict {
            keys: &[1, 0, 1, -1, 3, 2],
            values: (&list).into(),
        });
        let raw = Leaf::input(coded, 6);
        let dated = Dated::leaf(raw.clone(), 6, Rc::new(Visit));
        let packed = dated.records().unwrap();
        assert_eq!(packed.offsets(), &[0, 3, 4, 7, 7, 7, 7]);
        for i in 0..6 {
            assert_eq!(packed.materialize(i), raw.materialize(i), "row {i}");
        }
    }
}
