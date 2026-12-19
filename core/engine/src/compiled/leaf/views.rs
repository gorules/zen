use super::{Bits, Leaf, Records};
use crate::compiled::census::Census;
use crate::compiled::core::list::{Layout, Offsets, Positions};
use std::cell::OnceCell;
use std::rc::Rc;
use zen_expression::lane::{Column, Values};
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

    pub(crate) fn finish(self) -> (Rc<Offsets>, Vec<u64>, NativeRows) {
        if self.beyond != 0 {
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
    pub(crate) fn member<'a>(&self, input: &Input<'a>, slot: usize, field: Column<'a>) -> Leaf<'a> {
        if !matches!(field.values, Values::Struct { .. }) && field.items().is_none() {
            return self.bind(field);
        }
        let source = input.structural_member(slot, field);
        match &self.pick {
            Some(at) => source.select(at),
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

// Unlike Records, the immediate child of this list is a single value
// (possibly another list). Consumers can open it without decoding cells.
#[derive(Debug)]
pub(crate) struct List<'a> {
    pub child: Leaf<'a>,
    pub offsets: Rc<[i32]>,
    pub valid: Rc<[u64]>,
    dense: OnceCell<Vec<Variable>>,
}

impl<'a> List<'a> {
    pub fn leaf(child: Leaf<'a>, offsets: Rc<[i32]>, valid: Rc<[u64]>) -> Leaf<'a> {
        Leaf::List(Rc::new(Self {
            child,
            offsets,
            valid,
            dense: OnceCell::new(),
        }))
    }

    pub fn range(&self, row: usize) -> Option<(usize, usize)> {
        Bits::get(&self.valid, row)
            .then(|| (self.offsets[row] as usize, self.offsets[row + 1] as usize))
    }

    pub fn materialize(&self, row: usize) -> Variable {
        match self.range(row) {
            Some((a, b)) => {
                crate::compiled::census::Census::domain(
                    "list items materialized",
                    b - a,
                    size_of::<Variable>(),
                );
                Variable::from_array((a..b).map(|i| self.child.materialize(i)).collect())
            }
            None => Variable::Null,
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
            (0..rows).map(|row| self.materialize(row)).collect()
        })
    }
}

#[derive(Debug)]
pub(crate) struct Picked<'a> {
    pub(super) source: Leaf<'a>,
    pub(super) positions: Positions,
    pub(super) codes: OnceCell<Option<Rc<[i32]>>>,
    pub(super) validity: OnceCell<Rc<[u64]>>,
    pub(super) dense: OnceCell<Leaf<'a>>,
}

#[derive(Debug)]
pub(crate) struct Stitched<'a> {
    pub(super) sources: Vec<Leaf<'a>>,
    pub(super) located: Rc<[(usize, usize)]>,
    pub(super) dense: OnceCell<Leaf<'a>>,
}

#[derive(Debug)]
pub(crate) struct Input<'a> {
    pub(crate) descriptor: crate::compiled::runtime::Descriptor,
    // Logical source identity, never the address of the borrowed buffers.
    // Allocate an item directory only for a reached receiver projection.
    pub(super) receivers: OnceCell<super::records::packed::NativeReceivers<'a>>,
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
}

impl<'a> Picked<'a> {
    pub(crate) fn parts(&self) -> (&Leaf<'a>, &Positions) {
        (&self.source, &self.positions)
    }
}

impl<'a> Stitched<'a> {
    pub(crate) fn parts(&self) -> (&[Leaf<'a>], &[(usize, usize)]) {
        (&self.sources, &self.located)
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
    pub(super) present: OnceCell<Vec<u64>>,
    pub(super) inner: Leaf<'a>,
    pub(super) positions: Rc<[usize]>,
    pub(super) rows: usize,
    pub(super) dense: OnceCell<Leaf<'a>>,
}

pub(crate) trait Dating {
    fn convert(&self, value: &Variable) -> Option<Variable>;

    fn within(&self, field: &str) -> Option<Rc<dyn Dating>>;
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

    // A materialized conversion can already have exposed mutable cells.
    // Until then, freeze the source and retain the declaration and zone.
    // A fresh descriptor must never share the live conversion cache.
    pub(crate) fn snapshot(&self, freeze: impl FnOnce(&Leaf<'a>) -> Leaf<'a>) -> Leaf<'a> {
        if let Some(value) = self.dense.get() {
            return freeze(value);
        }
        Self::leaf(freeze(&self.raw), self.len, self.dating.clone())
    }

    pub fn materialize(&self, row: usize) -> Variable {
        if let Some(dense) = self.dense.get() {
            return dense.materialize(row);
        }
        let value = self.raw.materialize(row);
        self.dating.convert(&value).unwrap_or(value)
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
        if dating.is_none() {
            let mut names = ahash::HashSet::default();
            if fields
                .iter()
                .any(|(name, _)| name.is_empty() || !names.insert(*name))
            {
                return None;
            }
        }
        let count_rows = dating.map_or_else(|| self.len(), |d| d.len);
        let mut layout = NativeLayout::new(count_rows, len);
        for row in 0..count_rows {
            let span = self
                .origin(row)
                .and_then(|(_, at)| input.column.list_range(at));
            if dating.is_none() && span.is_none() && self.present_at(row) {
                // Records uses its list mask for presence. A present
                // dictionary code pointing at null is a different value.
                return None;
            }
            if !layout.push(span) {
                return None;
            }
        }
        let (offsets, valid, rows) = layout.finish();
        let count = rows.len();
        let alive = rows.mask(child);
        let mut dated = false;
        let fields = fields
            .iter()
            .map(|&(name, column)| {
                let leaf = rows.bind(column);
                let value = match dating.and_then(|d| d.dating.within(name)) {
                    Some(dating) => {
                        dated = true;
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
        let nulls = alive.and_then(|bits| {
            (!Bits::full(&bits, 0, count))
                .then(|| Bits::of(count, |row| !Bits::get(&bits, row)).into())
        });
        Some(Leaf::Records(Rc::new(Records::new(
            count_rows,
            offsets.ends.clone(),
            valid,
            fields,
            nulls,
        ))))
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
                    match self.dating.convert(&value) {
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
