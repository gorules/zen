use super::{Bits, Leaf, ListMask, Store};
use crate::compiled::core::list::{Layout, Positions};
use crate::compiled::core::special::Specialized;
use crate::compiled::runtime::lookup::CollectCodes;
use std::cell::OnceCell;
use std::rc::Rc;
use zen_expression::lane::{Column, Values};
use zen_expression::Variable;
use zen_types::path::DotPath;
use zen_types::symbol::Symbol;
use zen_types::variable::VariableMap;

pub(super) mod nested;
pub(super) mod packed;

// Names are the runtime's escaped physical paths. Literal names enter at
// external struct boundaries and are decoded only for literal-member views.
pub(crate) type Field<'a, K = Symbol> = (K, Leaf<'a>, Rc<[u64]>);

// Only ambiguous layouts need this directory. Each group names one
// literal member. A single slot can itself contain a layered struct.
pub(crate) struct FieldLayers {
    groups: Vec<smallvec::SmallVec<[usize; 1]>>,
    positions: Vec<usize>,
}

impl FieldLayers {
    pub(crate) fn bind<'s>(names: impl Iterator<Item = &'s str>) -> Self {
        let mut slots = ahash::HashMap::default();
        let mut groups = Vec::new();
        let mut positions = Vec::new();
        for (slot, name) in names.enumerate() {
            let group = *slots.entry(name).or_insert_with(|| {
                groups.push(smallvec::SmallVec::<[usize; 1]>::new());
                groups.len() - 1
            });
            groups[group].push(slot);
            positions.push(group);
        }
        Self { groups, positions }
    }

    pub(crate) fn position(&self, slot: usize) -> usize {
        self.positions[slot]
    }

    // A later read through the original native parent needs the same
    // conflict groups as a member exposed by a date projection.
    pub(crate) fn retain_conflicts<'a>(
        &self,
        input: &super::Input<'a>,
        fields: &'a [(&'a str, Column<'a>)],
    ) {
        if self.positions.len() == self.groups.len() {
            return;
        }
        let Some(packed::NativeReceivers::Members(members)) = input.receivers.get() else {
            return;
        };
        members.conflicts.get_or_init(|| {
            let slots = self
                .groups
                .iter()
                .filter(|slots| slots.len() > 1)
                .map(|slots| (fields[slots[0]].0, Box::from(slots.as_slice())))
                .collect();
            Box::new(slots)
        });
    }

    // Lane inserts a name at its first present occurrence but reads the
    // last present payload. An explicit null wins too. Resolve only those
    // payloads, before a hidden date or receiver can enter a packed view.
    pub(crate) fn resolve<'a>(
        &self,
        count: usize,
        fields: Vec<Field<'a>>,
        nested: impl Fn(usize) -> bool,
    ) -> (Vec<Field<'a>>, Option<Vec<Field<'a>>>) {
        self.merge(count, fields, nested, |group, fields| {
            let cells = (0..count)
                .map(|row| {
                    group
                        .iter()
                        .rev()
                        .find(|&&i| Bits::get(&fields[i].2, row))
                        .map_or(Variable::Null, |&slot| fields[slot].1.materialize(row))
                })
                .collect();
            crate::compiled::census::Census::domain(
                "layered member cells",
                count,
                size_of::<Variable>(),
            );
            Leaf::Any(cells)
        })
    }

    // Input records have already bound any ambiguous descendants. Route
    // each repeated member to its winning column without opening lists or
    // copying dynamic cells. All-missing rows keep the first (absent) slot.
    pub(crate) fn projected<'a, K: Clone>(
        &self,
        count: usize,
        fields: Vec<Field<'a, K>>,
    ) -> (Vec<Field<'a, K>>, Option<Vec<Field<'a, K>>>) {
        self.merge(
            count,
            fields,
            |_| false,
            |group, fields| {
                // Ordered receiver edits have already produced one payload.
                // Their original masks still determine the insertion rank.
                let first = &fields[group[0]].1;
                if group[1..].iter().all(|&slot| first.same(&fields[slot].1)) {
                    return first.clone();
                }
                // A uniform winner can lend its entire column, retaining
                // direct list kernels and the original receiver directory.
                for &slot in group.iter().rev() {
                    let mask = &fields[slot].2;
                    if Bits::full(mask, 0, count) || slot == group[0] {
                        return fields[slot].1.clone();
                    }
                    if !Bits::none(mask) {
                        break;
                    }
                }
                let mut locations: Vec<_> = (0..count).map(|row| (0, row)).collect();
                for (piece, &slot) in group.iter().enumerate().skip(1) {
                    for row in Bits::rows(&fields[slot].2).take_while(|&row| row < count) {
                        locations[row].0 = piece;
                    }
                }
                let sources = group.iter().map(|&i| fields[i].1.clone()).collect();
                Leaf::stitched(sources, locations.into())
            },
        )
    }

    fn merge<'a, K: Clone>(
        &self,
        count: usize,
        mut fields: Vec<Field<'a, K>>,
        nested: impl Fn(usize) -> bool,
        combine: impl Fn(&[usize], &[Field<'a, K>]) -> Leaf<'a>,
    ) -> (Vec<Field<'a, K>>, Option<Vec<Field<'a, K>>>) {
        let mut unique = Vec::with_capacity(self.groups.len());
        let mut split = false;
        for group in &self.groups {
            let first = group[0];
            if group.len() == 1 && !nested(first) {
                unique.push(fields[first].clone());
                continue;
            }
            let mut value = combine(group, &fields);
            // Reuse the source slots for publication. The union forms
            // the read mask, and only newly inserted bits retain a rank.
            let mut present = fields[first].2.clone();
            for &slot in &group[1..] {
                let mask = Rc::make_mut(&mut fields[slot].2);
                for (bits, used) in mask.iter_mut().zip(Rc::make_mut(&mut present)) {
                    *bits &= !*used;
                    *used |= *bits;
                    split |= *bits != 0;
                }
            }
            if !Bits::full(&present, 0, count) {
                value = Leaf::masked(value, &present);
            }
            unique.push((fields[first].0.clone(), value.clone(), present));
            for &slot in group {
                fields[slot].1 = value.clone();
            }
        }
        (unique, split.then_some(fields))
    }
}

#[derive(Debug)]
pub(crate) struct Records<'a> {
    pub(crate) descriptor: crate::compiled::runtime::Descriptor,
    pub(super) rows: usize,
    pub(super) offsets: Rc<[i32]>,
    pub(super) parents: ListMask,
    pub(super) fields: Vec<Field<'a>>,
    // A sparse patch can place the same key at different positions.
    // Reads use fields, with one binding per key. Writers visit the
    // ordered slots, sharing the values but with disjoint presence masks.
    order: Option<Rc<[Field<'a>]>>,
    collect: Option<CollectCodes>,
    pub(super) nulled: Option<Rc<[u64]>>,
    dense: OnceCell<Rc<[Variable]>>,
    aliases: OnceCell<std::cell::RefCell<packed::Aliases>>,
    rebuilt: OnceCell<bool>,
    independent: OnceCell<bool>,
    dynamic_fields: OnceCell<Box<[usize]>>,
    alive: OnceCell<Option<Vec<u64>>>,
    maker: OnceCell<Option<Maker>>,
    // Assigned only when an indexed trace return proves every field
    // immutable. An untouched trace can still share this physical span.
    pub(super) observed: OnceCell<super::occurrence::Identity>,
    labels: OnceCell<Vec<Box<str>>>,
    nested: OnceCell<Option<nested::Group<'a>>>,
}

#[derive(Debug)]
pub(crate) struct Maker {
    shapes: RowShapes,
    cached: Vec<Option<Decoded>>,
    lists: OnceCell<bool>,
}

type Decoded = (Rc<[i32]>, Vec<Variable>);

// Packed records and structural objects have the same row construction
// rule. Cache only the ordered keys. Every read still creates a fresh
// shell and obtains the current value of each visible member.
#[derive(Debug)]
pub(crate) struct RowShapes {
    width: usize,
    uniform: Option<Rc<zen_types::variable::Shape>>,
    sparse: std::cell::RefCell<Specialized<u64, Option<Rc<zen_types::variable::Shape>>, 64>>,
}

impl RowShapes {
    pub(crate) fn bind<'k>(
        width: usize,
        key: impl Fn(usize) -> &'k str,
        dense: impl FnOnce() -> bool,
    ) -> Option<Self> {
        if width > 64 || (0..width).any(|i| !DotPath::plain(key(i))) {
            return None;
        }
        let uniform = if dense() {
            Self::shape(width, &key, u64::MAX)
        } else {
            None
        };
        Some(Self {
            width,
            uniform,
            sparse: Default::default(),
        })
    }

    fn shape<'k>(
        width: usize,
        key: impl Fn(usize) -> &'k str,
        pattern: u64,
    ) -> Option<Rc<zen_types::variable::Shape>> {
        let mut map = VariableMap::with_capacity(width);
        for i in 0..width {
            if pattern >> i & 1 == 1 && map.insert_str(key(i), Variable::Null).is_some() {
                return None;
            }
        }
        map.shape().cloned()
    }

    pub(crate) fn object<'k>(
        &self,
        key: impl Fn(usize) -> &'k str,
        present: impl Fn(usize) -> bool,
        mut value: impl FnMut(usize) -> Variable,
    ) -> Variable {
        if let Some(shape) = &self.uniform {
            return Variable::from_object(VariableMap::from_shape(
                shape.clone(),
                (0..self.width).map(value),
            ));
        }
        let pattern = (0..self.width).fold(0u64, |bits, i| bits | u64::from(present(i)) << i);
        let shape = self.sparse.borrow_mut().get_or_insert_with(&pattern, || {
            crate::compiled::census::Census::domain("item presence pattern bound", self.width, 0);
            Self::shape(self.width, &key, pattern)
        });
        let live = (0..self.width).filter(|&i| pattern >> i & 1 == 1);
        match shape {
            Some(shape) => Variable::from_object(VariableMap::from_shape(shape, live.map(value))),
            None => {
                // Repeated keys and wide dictionaries require ordered inserts.
                let mut map = VariableMap::with_capacity(self.width);
                for i in live {
                    map.insert_str(key(i), value(i));
                }
                Variable::from_object(map)
            }
        }
    }
}

impl<'a> Leaf<'a> {
    // A transfer crosses a parent boundary without introducing fresh
    // occurrences for the *original* members. Existing member loans
    // belong to those occurrences, even when a parent was picked twice.
    // Callers handle any live outer array before asking for its span.
    pub(crate) fn transfer_spans(&self) -> Result<Option<Self>, ()> {
        let base = self.physical_base();
        let count = match base {
            Some(Self::Records(records)) => records.count(),
            Some(Self::List(list)) => list.child.len(),
            _ => return Ok(None),
        };
        // A malformed short field has no physical position at its
        // missing tail. Keep cell semantics for such spans. A longer
        // field must still be trimmed before exposing raw values.
        let available = match base {
            Some(Self::Records(records)) => records
                .fields
                .iter()
                .fold(count, |n, (_, field, _)| n.min(field.len())),
            _ => count,
        };
        let mut layout = Layout::new(self.len());
        for row in 0..self.len() {
            let range = self.origin(row).and_then(|(source, at)| match source {
                Self::Records(records) => records.range(at),
                Self::List(list) => list.range(at),
                _ => unreachable!("uniform selected list"),
            });
            if range.is_some_and(|(start, end)| start < end && end > available)
                || !layout.push(range)
            {
                return Err(());
            }
        }
        let (offsets, valid, pick) = layout.finish(count);
        let parents = ListMask::bind(valid, self);
        let result = match base {
            Some(Self::Records(records)) => Self::Records(Rc::new(records.select_items(
                offsets.ends.clone(),
                parents,
                pick.as_ref(),
                Self::rebase_items,
            ))),
            Some(Self::List(list)) => {
                let child = match pick {
                    Some(pick) => list.child.rebase_items(&pick),
                    None => list.child.clone(),
                };
                super::List::packed(child, offsets.ends.clone(), parents)
            }
            _ => unreachable!("uniform selected list"),
        };
        Ok(Some(result))
    }
}

impl<'a> Records<'a> {
    fn same_layout(&self, other: &Self) -> bool {
        self.fields
            .iter()
            .map(|f| &f.0)
            .eq(other.fields.iter().map(|f| &f.0))
    }

    // A later sparse writer can cover the last live position of an older
    // piece. Discover only the *selected* directories, never concatenate
    // dead payloads and gather the surviving positions afterwards.
    pub(crate) fn rejoin(source: &Leaf<'a>, safe: impl Fn(&Self) -> bool) -> Option<Leaf<'a>> {
        let rows = source.len();
        let mut ids = ahash::HashMap::default();
        let mut parts = Vec::<&Self>::new();
        let mut valid = vec![0; rows.div_ceil(64)];
        let mut present = vec![0; rows.div_ceil(64)];
        let mut offsets = Vec::with_capacity(rows + 1);
        let mut spans = Vec::with_capacity(rows);
        let mut count = 0usize;
        offsets.push(0i32);
        for row in 0..rows {
            if let Some((origin, at)) = source.origin(row) {
                let Leaf::Records(part) = origin else {
                    return None;
                };
                let id = match ids.entry(Rc::as_ptr(part)) {
                    std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        if parts.first().is_some_and(|first| !first.same_layout(part))
                            || !safe(part)
                        {
                            return None;
                        }
                        let index = parts.len();
                        parts.push(part);
                        entry.insert(index);
                        index
                    }
                };
                Bits::set(&mut present, row, Bits::get(part.presence(), at));
                if part.valid(at) {
                    let (start, end) = part.range(at)?;
                    if end > part.count() {
                        return None;
                    }
                    count = count.checked_add(end.checked_sub(start)?)?;
                    Bits::on(&mut valid, row);
                    spans.push((id, start..end));
                }
            }
            offsets.push(i32::try_from(count).ok()?);
        }
        // Allocate item routes only after all reached rows have passed.
        let mut items = Vec::with_capacity(count);
        for (id, span) in spans {
            items.extend(span.map(|i| (id, i)));
        }
        let parents = ListMask::new(valid, Some(present));
        crate::compiled::census::Census::domain(
            "record output routes",
            items.len(),
            size_of::<(usize, usize)>(),
        );
        Self::assemble(&parts, offsets, parents, items.into(), false)
    }

    // Rebase list offsets at tile boundaries. The flat payloads still
    // belong to the individual tiles and use one shared child index.
    pub fn concatenate(leaves: &[Leaf<'a>], rows: &Rc<[(usize, usize)]>) -> Option<Leaf<'a>> {
        let parts = leaves
            .iter()
            .map(Leaf::record_view)
            .collect::<Option<Vec<_>>>()?;
        let first = parts.first()?;
        if !parts.iter().all(|part| first.same_layout(part)) {
            return None;
        }
        let mut offsets = Vec::with_capacity(rows.len() + 1);
        offsets.push(0i32);
        for part in &parts {
            let base = *offsets.last()?;
            for &offset in &part.offsets[1..] {
                offsets.push(base.checked_add(offset)?);
            }
        }
        let valid = Bits::of(rows.len(), |i| {
            let (part, at) = rows[i];
            parts[part].valid(at)
        });
        let present = parts
            .iter()
            .any(|p| p.parents.distinct().is_some())
            .then(|| {
                Bits::of(rows.len(), |i| {
                    let (part, at) = rows[i];
                    Bits::get(parts[part].presence(), at)
                })
            });
        let items: Rc<[(usize, usize)]> = parts
            .iter()
            .enumerate()
            .flat_map(|(n, part)| (0..part.count()).map(move |i| (n, i)))
            .collect();
        Self::assemble(&parts, offsets, ListMask::new(valid, present), items, true)
    }

    fn assemble(
        parts: &[&Self],
        offsets: Vec<i32>,
        parents: ListMask,
        items: Rc<[(usize, usize)]>,
        contiguous: bool,
    ) -> Option<Leaf<'a>> {
        let first = parts.first()?;
        let mask = |f: &dyn Fn(&Self, usize) -> bool| -> Rc<[u64]> {
            Bits::of(items.len(), |i| {
                let (part, at) = items[i];
                f(parts[part], at)
            })
            .into()
        };
        let nulled = parts
            .iter()
            .any(|p| p.nulled.is_some())
            .then(|| mask(&|p, i| p.nulled.as_ref().is_some_and(|bits| Bits::get(bits, i))));
        let fields: Vec<Field<'a>> = first
            .fields
            .iter()
            .enumerate()
            .map(|(index, (name, _, _))| {
                let leaves = parts.iter().map(|p| p.fields[index].1.clone()).collect();
                let present = mask(&|p, i| Bits::get(&p.fields[index].2, i));
                (name.clone(), Leaf::stitched(leaves, items.clone()), present)
            })
            .collect();
        let mut output = Self::new(offsets.len() - 1, offsets, parents, fields, nulled);
        if parts.iter().any(|part| part.order.is_some()) {
            // Preserve insertion ranks for interleaved selections too.
            // A tile has one contiguous span and can splice masks directly.
            let routes = (!contiguous).then(|| {
                let mut routes = vec![Vec::new(); parts.len()];
                for (dst, &(part, src)) in items.iter().enumerate() {
                    routes[part].push((dst, src));
                }
                routes
            });
            // Embed each tile's slots in the same sequence. A tile can
            // skip slots introduced by an insertion in a different tile.
            let mut slots: Vec<Field<'a>> = Vec::new();
            let mut positions = ahash::HashMap::<&str, smallvec::SmallVec<[usize; 1]>>::default();
            let mut base = 0;
            for (piece, part) in parts.iter().enumerate() {
                let mut next = 0;
                for (name, _, mask) in part.ordered_fields() {
                    let occurrences = positions.entry(name.as_str()).or_default();
                    let at = occurrences.partition_point(|&i| i < next);
                    let index = if let Some(&index) = occurrences.get(at) {
                        index
                    } else {
                        let field = output.descriptor.record_slot(&output.fields, name)?;
                        let bits = vec![0u64; items.len().div_ceil(64)];
                        let index = slots.len();
                        occurrences.push(index);
                        slots.push((name.clone(), output.fields[field].1.clone(), bits.into()));
                        index
                    };
                    let present = Rc::make_mut(&mut slots[index].2);
                    if let Some(routes) = &routes {
                        for &(dst, src) in &routes[piece] {
                            if Bits::get(mask, src) {
                                Bits::on(present, dst);
                            }
                        }
                    } else {
                        Bits::splice(present, base, mask, part.count());
                    }
                    next = index + 1;
                }
                base += part.count();
            }
            output.order = Some(slots.into());
        }
        Some(Leaf::Records(Rc::new(output)))
    }

    // A removed top-level member needs no decoding, even when it was
    // an item's only key. Keep the same nulls, spans and insertion ranks.
    pub(crate) fn retain_fields(&self, keep: impl Fn(&str) -> bool) -> Option<Self> {
        if self.fields.iter().all(|(key, _, _)| keep(key.as_str())) {
            return None;
        }
        let visible = |fields: &[Field<'a>]| {
            fields
                .iter()
                .filter(|(key, _, _)| keep(key.as_str()))
                .cloned()
                .collect::<Vec<_>>()
        };
        Some(
            Self::new(
                self.rows,
                self.offsets.clone(),
                self.parents.clone(),
                visible(&self.fields),
                self.nulled.clone(),
            )
            .with_order(self.order.as_deref().map(visible)),
        )
    }

    pub fn with_order(mut self, order: Option<Vec<Field<'a>>>) -> Self {
        self.collect = None;
        self.order = order.map(Rc::from);
        self
    }

    pub(crate) fn with_collect_codes(mut self, codes: Option<CollectCodes>) -> Self {
        debug_assert!(codes.as_ref().is_none_or(|c| c.view().0.len() == self.rows));
        self.collect = codes;
        self
    }

    // Transforms start with Records::new. On the original directory both
    // a packed loan and a cached decoded list can expose mutable handles.
    pub(crate) fn collect_codes(&self) -> Option<&CollectCodes> {
        let codes = self.collect.as_ref()?;
        if self.aliases.get().is_some() || self.dense.get().is_some() {
            return None;
        }
        Some(codes)
    }

    pub fn ordered_fields(&self) -> &[Field<'a>] {
        self.order.as_deref().unwrap_or(&self.fields)
    }

    // A selected parent can reach the same record directory repeatedly.
    // Only the storage kinds are stable, never the item or member masks.
    pub(super) fn dynamic_fields(&self) -> &[usize] {
        self.dynamic_fields.get_or_init(|| {
            self.fields
                .iter()
                .enumerate()
                .filter_map(|(slot, (_, leaf, _))| leaf.receiver_storage().then_some(slot))
                .collect()
        })
    }

    pub(crate) fn receivers(&self) -> impl Iterator<Item = &Field<'a>> {
        self.dynamic_fields()
            .iter()
            .map(move |&slot| &self.fields[slot])
    }

    // The final publisher already holds each changing field. Retain just
    // the layout for those fields until map_fields installs their results.
    // Insertion slots and decoded caches can otherwise pin the old payload
    // even after its last use in the program.
    pub(crate) fn release_payloads(
        &mut self,
        slots: impl Iterator<Item = usize>,
        empty: &Leaf<'a>,
    ) {
        self.collect = None;
        self.dense.take();
        self.aliases.take();
        self.rebuilt.take();
        self.dynamic_fields.take();
        self.nested.take();
        self.maker.take();
        for i in slots {
            self.fields[i].1 = empty.clone();
        }
        if let Some(order) = self.order.as_mut().and_then(Rc::get_mut) {
            for (_, field, _) in order {
                *field = empty.clone();
            }
        }
    }

    // A change to a payload must be visible through every insertion-order
    // slot for its key. Leave the original record and its caches intact.
    pub(crate) fn map_fields(
        &self,
        mut map: impl FnMut(Leaf<'a>, &[u64]) -> Leaf<'a>,
    ) -> Option<Self> {
        let mut changed = None;
        for (index, (_, field, present)) in self.fields.iter().enumerate() {
            let next = map(field.clone(), present);
            if !next.same(field) {
                changed.get_or_insert_with(|| self.fields.clone())[index].1 = next;
            }
        }
        let fields = changed?;
        let order = self.order.as_ref().map(|order| {
            order
                .iter()
                .map(|(name, _, mask)| {
                    let slot = self
                        .descriptor
                        .record_slot(&self.fields, name)
                        .expect("ordered field");
                    let field = &fields[slot];
                    (name.clone(), field.1.clone(), mask.clone())
                })
                .collect()
        });
        Some(Self {
            order,
            ..Self::new(
                self.rows,
                self.offsets.clone(),
                self.parents.clone(),
                fields,
                self.nulled.clone(),
            )
        })
    }

    fn selected_order(&self, fields: &[Field<'a>], picks: &Positions) -> Option<Vec<Field<'a>>> {
        let order = self.order.as_deref()?;
        Some(
            order
                .iter()
                .map(|(name, _, mask)| {
                    let slot = self
                        .descriptor
                        .record_slot(&self.fields, name)
                        .expect("ordered field");
                    let field = &fields[slot];
                    (name.clone(), field.1.clone(), picks.gather(mask).into())
                })
                .collect(),
        )
    }

    pub(super) fn masked(&self, mask: &[u64]) -> Self {
        Self {
            order: self.order.clone(),
            ..Self::new(
                self.rows,
                self.offsets.clone(),
                self.parents.masked(mask, self.rows),
                self.fields.clone(),
                self.nulled.clone(),
            )
        }
    }

    pub fn spread(&self, positions: &[usize], rows: usize) -> Option<Records<'a>> {
        if positions.len() != self.rows
            || positions.windows(2).any(|w| w[0] >= w[1])
            || positions.last().is_some_and(|&last| last >= rows)
        {
            return None;
        }
        let mut offsets = Vec::with_capacity(rows + 1);
        let mut valid = vec![0u64; rows.div_ceil(64)];
        let mut present = self
            .parents
            .distinct()
            .map(|_| vec![0u64; rows.div_ceil(64)]);
        offsets.push(0i32);
        for (at, &row) in positions.iter().enumerate() {
            let start = *self.offsets.get(at)?;
            offsets.resize(row + 1, start);
            offsets.push(*self.offsets.get(at + 1)?);
            Bits::set(&mut valid, row, self.valid(at));
            if let Some(bits) = &mut present {
                Bits::set(bits, row, Bits::get(self.presence(), at));
            }
        }
        let end = self.offsets.last().copied().unwrap_or(0);
        offsets.resize(rows + 1, end);
        Some(Records {
            order: self.order.clone(),
            ..Records::new(
                rows,
                offsets,
                ListMask::new(valid, present),
                self.fields.clone(),
                self.nulled.clone(),
            )
        })
    }

    pub fn pick(&self, positions: &[usize]) -> Option<Records<'a>> {
        self.select(&Positions::Rows(Rc::from(positions)))
    }

    pub(super) fn select(&self, positions: &Positions) -> Option<Self> {
        self.select_with(positions, Leaf::select)
    }

    pub(super) fn select_with(
        &self,
        positions: &Positions,
        bind: impl Fn(&Leaf<'a>, &Positions) -> Leaf<'a>,
    ) -> Option<Self> {
        let rows = positions.len();
        let mut layout = Layout::new(rows);
        for row in positions.iter() {
            if !layout.push(self.range(row)) {
                return None;
            }
        }
        let (offsets, valid, items) = layout.finish(self.count());
        let present = self.parents.distinct().map(|bits| positions.gather(bits));
        let parents = ListMask::new(valid, present);
        Some(self.select_items(offsets.ends.clone(), parents, items.as_ref(), bind))
    }

    pub(super) fn select_items(
        &self,
        offsets: Rc<[i32]>,
        parents: ListMask,
        items: Option<&Positions>,
        bind: impl Fn(&Leaf<'a>, &Positions) -> Leaf<'a>,
    ) -> Self {
        let rows = offsets.len() - 1;
        let Some(items) = items else {
            return Self {
                order: self.order.clone(),
                ..Self::new(
                    rows,
                    offsets,
                    parents,
                    self.fields.clone(),
                    self.nulled.clone(),
                )
            };
        };
        let fields: Vec<_> = self
            .fields
            .iter()
            .map(|(key, leaf, present)| {
                (key.clone(), bind(leaf, items), items.gather(present).into())
            })
            .collect();
        let nulled = self.nulled.as_ref().map(|bits| items.gather(bits).into());
        Self {
            order: self.selected_order(&fields, items).map(Rc::from),
            ..Self::new(rows, offsets, parents, fields, nulled)
        }
    }

    pub(crate) fn nulls(&self) -> Option<Rc<[u64]>> {
        self.nulled.clone()
    }

    pub(super) fn labels(&self) -> &[Box<str>] {
        self.labels.get_or_init(|| {
            self.ordered_fields()
                .iter()
                .map(|(key, _, _)| {
                    let mut text = serde_json::to_string(key.as_str()).unwrap_or_default();
                    text.push(':');
                    text.into_boxed_str()
                })
                .collect()
        })
    }

    pub fn new(
        rows: usize,
        offsets: impl Into<Rc<[i32]>>,
        parents: impl Into<ListMask>,
        fields: Vec<Field<'a>>,
        nulled: Option<Rc<[u64]>>,
    ) -> Records<'a> {
        Records {
            descriptor: Default::default(),
            rows,
            offsets: offsets.into(),
            parents: parents.into(),
            fields,
            order: None,
            collect: None,
            nulled,
            dense: OnceCell::new(),
            aliases: OnceCell::new(),
            rebuilt: OnceCell::new(),
            independent: OnceCell::new(),
            dynamic_fields: OnceCell::new(),
            alive: OnceCell::new(),
            maker: OnceCell::new(),
            observed: OnceCell::new(),
            labels: OnceCell::new(),
            nested: OnceCell::new(),
        }
    }

    pub(super) fn nested(&self) -> Option<&nested::Group<'a>> {
        self.nested
            .get_or_init(|| {
                self.fields
                    .iter()
                    .any(|(key, _, _)| !DotPath::plain(key.as_str()))
                    .then(|| nested::Group::new(self.ordered_fields()))
            })
            .as_ref()
    }

    // The caller sees literal immediate members, even though maps keep
    // paths all the way down to the independently selected leaves.
    pub(crate) fn columns(&self) -> Vec<(&str, Column<'_>, &[u64])> {
        if let Some(group) = self.nested() {
            let count = self.count();
            return group
                .members
                .iter()
                .map(|m| (&*m.name, m.column(count), &*m.present))
                .collect();
        }
        self.fields
            .iter()
            .map(|(key, leaf, mask)| {
                let column = leaf
                    .object_column()
                    .unwrap_or_else(|| leaf.materialize_column());
                (key.as_str(), column, &**mask)
            })
            .collect()
    }

    fn maker(&self) -> Option<&Maker> {
        self.maker
            .get_or_init(|| {
                let fields = self.ordered_fields();
                if self.nulled.is_some() {
                    return None;
                }
                let shapes = RowShapes::bind(
                    fields.len(),
                    |i| fields[i].0.as_str(),
                    || {
                        fields
                            .iter()
                            .all(|(_, _, bits)| Bits::full(bits, 0, self.count()))
                    },
                )?;
                let cached = fields
                    .iter()
                    .map(|(_, leaf, _)| match leaf {
                        Leaf::Typed(array) => match (&array.values, &array.valid) {
                            (Store::Coded { codes, dict }, None) => {
                                let values = dict.dictionary();
                                Some((
                                    codes.clone(),
                                    (0..values.len())
                                        .map(|code| values.variable(code))
                                        .collect(),
                                ))
                            }
                            _ => None,
                        },
                        _ => None,
                    })
                    .collect();
                Some(Maker {
                    shapes,
                    cached,
                    lists: OnceCell::new(),
                })
            })
            .as_ref()
    }

    fn made(
        &self,
        maker: &Maker,
        item: usize,
        mut read: impl FnMut(&Leaf<'a>, usize) -> Variable,
    ) -> Variable {
        let fields = self.ordered_fields();
        maker.shapes.object(
            |i| fields[i].0.as_str(),
            |i| Bits::get(&fields[i].2, item),
            |i| match &maker.cached[i] {
                Some((codes, values)) => codes
                    .get(item)
                    .and_then(|&code| usize::try_from(code).ok())
                    .and_then(|code| values.get(code))
                    .cloned()
                    .unwrap_or(Variable::Null),
                None => read(&fields[i].1, item),
            },
        )
    }

    fn domain<'s>(&'s self, fields: Vec<(&'s str, Column<'s>)>) -> ListView<'s> {
        let count = self.count();
        let alive = self.alive.get_or_init(|| {
            self.nulled.as_ref().map(|nulled| {
                let mut bits: Vec<u64> = nulled.iter().map(|w| !w).collect();
                bits.resize(count.div_ceil(64), u64::MAX);
                Bits::trim(&mut bits, count);
                bits
            })
        });
        ListView {
            fields,
            children: count,
            items: alive.as_ref().map(|bits| (bits.as_slice(), 0)),
        }
    }

    pub fn valid(&self, row: usize) -> bool {
        Bits::get(self.validity(), row)
    }

    pub fn range(&self, row: usize) -> Option<(usize, usize)> {
        match self.valid(row) {
            true => Some((
                usize::try_from(*self.offsets.get(row)?).ok()?,
                usize::try_from(*self.offsets.get(row + 1)?).ok()?,
            )),
            false => None,
        }
    }

    pub fn count(&self) -> usize {
        self.offsets
            .last()
            .and_then(|o| usize::try_from(*o).ok())
            .unwrap_or(0)
    }

    pub fn fields(&self) -> &[Field<'a>] {
        &self.fields
    }

    pub fn offsets(&self) -> &[i32] {
        &self.offsets
    }

    // A mixture of stored receivers and structural rows no longer has
    // one immutable directory. It still has exactly the same item spans.
    pub(crate) fn with_items(&self, items: Leaf<'a>) -> Leaf<'a> {
        debug_assert_eq!(items.len(), self.count());
        super::List::packed(items, self.offsets.clone(), self.parents.clone())
    }

    pub fn validity(&self) -> &[u64] {
        self.parents.spans()
    }

    pub(super) fn presence(&self) -> &[u64] {
        self.parents.presence()
    }

    pub fn object(fields: &[Field<'a>], item: usize) -> Variable {
        if fields
            .iter()
            .any(|(key, _, _)| !DotPath::plain(key.as_str()))
        {
            let object = Variable::empty_object();
            for (key, leaf, present) in fields {
                if Bits::get(present, item) {
                    object.escaped_insert(key.as_str(), leaf.materialize(item));
                }
            }
            return object;
        }
        let mut map = VariableMap::with_capacity(fields.len());
        for (key, leaf, present) in fields {
            if Bits::get(present, item) {
                map.insert(key.clone(), leaf.materialize(item));
            }
        }
        Variable::from_object(map)
    }

    // A field reader uses the unique directory, even when the publisher
    // must replay separate insertion ranks for individual rows.
    pub(in crate::compiled) fn plain_fields(&self) -> bool {
        *self.independent.get_or_init(|| {
            self.fields.iter().enumerate().all(|(slot, (key, _, _))| {
                DotPath::plain(key.as_str())
                    && self.descriptor.record_slot(&self.fields, key) == Some(slot)
            })
        })
    }

    pub(super) fn independent(&self) -> bool {
        self.order.is_none() && self.plain_fields()
    }

    fn decode(&self, item: usize, maker: Option<&Maker>) -> Variable {
        if let Some(maker) = maker {
            return self.made(maker, item, Leaf::materialize);
        }
        if self.nulled.as_ref().is_some_and(|n| Bits::get(n, item)) {
            return Variable::Null;
        }
        match self.nested() {
            Some(group) => group.object(item),
            None => Self::object(self.ordered_fields(), item),
        }
    }

    pub fn materialize(&self, row: usize) -> Variable {
        self.materialize_with(row, Leaf::materialize)
    }

    // Only trace projection asks whether field reads can visit a list.
    // Irregular records retain the normal null and dotted-path decoder.
    pub(crate) fn projects_lists(&self) -> bool {
        self.maker().is_some_and(|maker| {
            *maker.lists.get_or_init(|| {
                self.ordered_fields()
                    .iter()
                    .any(|(_, field, _)| field.plain_lists())
            })
        })
    }

    pub(crate) fn materialize_with(
        &self,
        row: usize,
        mut read: impl FnMut(&Leaf<'a>, usize) -> Variable,
    ) -> Variable {
        self.range(row).map_or(Variable::Null, |(start, end)| {
            let maker = self.maker();
            crate::compiled::census::Census::domain("record item objects", end - start, 0);
            Variable::from_array(
                (start..end)
                    .map(|item| match maker {
                        Some(maker) => self.made(maker, item, &mut read),
                        None => self.decode(item, None),
                    })
                    .collect(),
            )
        })
    }

    pub(super) fn dense(&self) -> &Rc<[Variable]> {
        self.dense.get_or_init(|| {
            crate::compiled::census::Census::domain(
                "list dense records",
                self.rows,
                size_of::<Variable>(),
            );
            (0..self.rows).map(|row| self.materialize(row)).collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn masked_record_layouts_are_shared_without_freezing_handles_or_shortening_masks() {
        let value = Variable::from(json!({"n":1}));
        let mut offsets = vec![1; 67];
        offsets[0] = 0;
        let field = Leaf::Any(Rc::from([value.clone()]));
        let records = Records::new(
            66,
            offsets,
            ListMask::new(vec![1, 1], Some(vec![3, 3])),
            vec![("box".into(), field.clone(), Rc::from([1]))],
            None,
        );
        let source = Leaf::Records(Rc::new(records));
        let masked = Leaf::masked(source.clone(), &Rc::from([3]));
        let first = masked.records().unwrap();
        assert_eq!(first.validity(), &[1, 0]);
        assert_eq!(first.presence(), &[3, 0]);
        assert_eq!(first.materialize(0).to_value(), json!([{"box":{"n":1}}]));
        value.dot_insert("n", json!(2).into());
        let next = masked.records().unwrap();
        assert!(Rc::ptr_eq(&first, &next));
        assert_eq!(next.materialize(0).to_value(), json!([{"box":{"n":2}}]));
        let other = Leaf::masked(source, &Rc::from([0, 3])).records().unwrap();
        assert_eq!(other.validity(), &[0, 1]);
        assert_eq!(other.presence(), &[0, 3]);
        let dynamic = Leaf::masked(field, &Rc::from([1]));
        assert!(dynamic.records().is_none());
        let Leaf::Masked(view) = &dynamic else {
            unreachable!()
        };
        assert!(matches!(view.records.get(), Some(None)));
    }

    #[test]
    fn sparse_record_patterns_survive_cache_rotation_and_tile_reordering() {
        let count = 260usize;
        let fields: Vec<Field<'_>> = (0..8)
            .map(|j| {
                let mask = Bits::of(count, |i| (i >> j) & 1 != 0);
                let values = Leaf::Any((0..count).map(|i| Variable::from(json!(i))).collect());
                (Symbol::from(format!("f{j}")), values, mask.into())
            })
            .collect();
        let order = fields.iter().rev().cloned().collect();
        let regular = Records::new(1, vec![0, count as i32], vec![1], fields.clone(), None);
        let reversed =
            Records::new(1, vec![0, count as i32], vec![1], fields, None).with_order(Some(order));
        let parts = [
            Leaf::Records(Rc::new(regular)),
            Leaf::Records(Rc::new(reversed)),
        ];
        let rows: Rc<[(usize, usize)]> = Rc::from([(0, 0), (1, 0)]);
        let Some(Leaf::Records(combined)) = Records::concatenate(&parts, &rows) else {
            panic!()
        };
        let picked = combined.pick(&[1, 0]).unwrap();
        for row in 0..2 {
            let value = picked.materialize(row).to_value();
            for i in 0..count {
                for j in 0..8 {
                    let cell = value[i].get(format!("f{j}"));
                    if (i >> j) & 1 != 0 {
                        assert_eq!(cell, Some(&json!(i)));
                    } else {
                        assert!(cell.is_none());
                    }
                }
            }
            assert_eq!(
                picked.materialize(row).to_string(),
                parts[1 - row].materialize(0).to_string()
            );
        }
    }

    #[test]
    fn record_rows_are_materialized_lazily_and_shared() {
        let records = Records::new(1, vec![0, 1], vec![1], Vec::new(), None);
        assert_eq!(records.materialize(0).to_value(), json!([{}]));
        assert!(records.dense.get().is_none());
        let rows = records.dense();
        assert_eq!(rows[0].to_value(), json!([{}]));
        assert!(Rc::ptr_eq(rows, records.dense()));
    }
}

/// The projected children are independent of the parent selection.
/// A length-only read does not even construct this directory.
pub(in crate::compiled) struct ListView<'a> {
    pub fields: Vec<(&'a str, Column<'a>)>,
    pub children: usize,
    pub items: Option<(&'a [u64], usize)>,
}

impl ListView<'_> {
    pub fn item(&self) -> Column<'_> {
        Column {
            values: Values::Struct {
                fields: &self.fields,
                len: self.children,
            },
            validity: self.items,
        }
    }
}
