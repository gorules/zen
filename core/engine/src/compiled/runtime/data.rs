//! A row domain of physically independent fields. The empty path denotes a
//! scalar or an already materialized receiver. Structural presence is separate
//! from value validity: a null result may still occupy its place in a record.
use super::domain::Tracking;
use super::{layout, Key};
use crate::compiled::core::list::Positions;
use crate::compiled::leaf::{Bits, Field, Leaf, NativeRows, Shape};
use crate::compiled::merge::{self, Merge};
use ahash::{HashMap, HashSet};
use std::rc::Rc;
use zen_expression::lane::{Column, Columns, Values};
use zen_expression::Variable;
use zen_types::path::DotPath;
use zen_types::symbol::Symbol;

mod publication;

type Mask = Rc<[u64]>;
type Order = Vec<(Key, Mask)>;
type Locations = Rc<[(usize, usize)]>;

// Only record operands need storage for suffixes. Keep the other operands
// compact even in a wide import list. Probes only require the ordinals.
#[derive(Debug)]
pub(super) enum Read<R = Box<[(usize, Key)]>> {
    Field(usize),
    Member(usize, usize),
    Record(R),
    Whole,
    Missing,
}

// A selector binds just one path. Keep short projections inline.
type RecordFields = smallvec::SmallVec<[(usize, Key); 4]>;
pub(super) type SelectedPath = Read<RecordFields>;

// Metadata for one operand in this domain. A record has structural
// presence when any descendant is present. Keep the positions once for
// a gate rather than discovering the field set for each selected row.
pub(super) struct Probe<'s, 'a> {
    data: &'s Data<'a>,
    path: &'s str,
    read: Read<layout::Slots>,
}

impl Probe<'_, '_> {
    pub fn shape(&self, row: usize) -> Shape {
        let data = self.data;
        match self.read {
            Read::Field(slot) => data.fields[slot].1.read().shape(row),
            Read::Member(slot, offset) => {
                data.fields[slot].1.read().member(row, &self.path[offset..])
            }
            Read::Missing => Shape::Null,
            _ if data.nulls.as_ref().is_some_and(|bits| Bits::get(bits, row)) => Shape::Null,
            Read::Record(ref slots) if !slots.iter().any(|&i| data.fields[i].1.present_at(row)) => {
                Shape::Null
            }
            // Without ranked slots each present root replaces the row.
            // Subsequent escaped inserts can change its fields, not its kind.
            Read::Whole if data.order.is_none() => data
                .fields
                .iter()
                .rev()
                .find(|(key, leaf)| key.is_empty() && leaf.present_at(row))
                .map_or(Shape::Object, |(_, leaf)| leaf.read().shape(row)),
            Read::Record(_) | Read::Whole => Shape::Object,
        }
    }

    pub fn null(&self, row: usize) -> bool {
        self.shape(row) == Shape::Null
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Data<'a> {
    pub rows: usize,
    pub fields: layout::Fields<'a>,
    // Usually all records have one insertion order. A sparse patch may append
    // the same key in different positions. The masks of its slots are disjoint.
    pub(super) order: Option<Order>,
    pub(super) nulls: Option<Mask>,
    pub(super) tracking: Option<Tracking>,
}

pub(super) fn masked<'a>(leaf: Leaf<'a>, bits: Vec<u64>) -> Leaf<'a> {
    if Bits::full(&bits, 0, leaf.len()) {
        leaf
    } else {
        Leaf::masked(leaf, &bits.into())
    }
}

pub(super) fn absent<'a>(rows: usize) -> Leaf<'a> {
    Leaf::masked(Leaf::nulls(rows), &vec![0; rows.div_ceil(64)].into())
}

pub(super) fn head(key: &str) -> &str {
    key.split_once('.').map_or(key, |(first, _)| first)
}

// Resolve struct eligibility on the original paths, then collisions on
// the escaped physical paths. Repeated receivers replace each other even
// when their member sets differ, so the input binder checks both passes.
pub(super) fn overlaps<'k>(
    keys: impl Iterator<Item = &'k str>,
    duplicates: bool,
) -> HashSet<&'k str> {
    let mut affected = HashSet::default();
    let mut inline = smallvec::SmallVec::<[&str; 8]>::new();
    if keys
        .size_hint()
        .1
        .is_some_and(|n| n <= inline.inline_size())
    {
        for key in keys {
            for &other in &inline {
                if (duplicates || key != other) && DotPath::overlaps(key, other) {
                    affected.extend([key, other]);
                }
            }
            inline.push(key);
        }
        return affected;
    }
    let mut names = HashSet::default();
    names.reserve(keys.size_hint().0);
    for key in keys {
        if !names.insert(key) && duplicates {
            affected.insert(key);
        }
    }
    for &key in &names {
        for (end, _) in key.match_indices('.') {
            if names.contains(&key[..end]) {
                affected.extend([key, &key[..end]]);
            }
        }
    }
    affected
}

fn below<'k>(key: &'k str, path: &str) -> Option<&'k str> {
    if path.is_empty() {
        (!key.is_empty()).then_some(key)
    } else {
        DotPath::tail(key, path)
    }
}

fn exact(leaf: &Leaf<'_>) -> Mask {
    leaf.presence(leaf.len())
        .unwrap_or_else(|| Bits::ones(leaf.len()))
        .into()
}

pub(super) fn identity(rows: usize, picks: &[usize]) -> bool {
    rows == picks.len() && picks.iter().enumerate().all(|(i, &row)| i == row)
}

// Write-through access requires an exclusive borrow of the receiver
// column after frame protection. No mutable handle is returned by a probe.
// Updates preserve aliases to the original shell within this request.
pub(super) struct MutableReceiver<'s, 'a>(&'s mut Leaf<'a>);

impl<'a> MutableReceiver<'_, 'a> {
    fn assign(
        self,
        count: usize,
        path: &str,
        key: &str,
        value: &Leaf<'a>,
        tracking: Option<&Tracking>,
    ) -> Leaf<'a> {
        let target = &*self.0;
        let mut rows = Vec::with_capacity(count);
        let mut present = exact(target).to_vec();
        let active = value.presence(count);
        for row in 0..count {
            let mut receiver = target.materialize(row);
            if active.as_ref().is_none_or(|bits| Bits::get(bits, row)) {
                if !Bits::get(&present, row) {
                    receiver = Variable::empty_object();
                    Bits::on(&mut present, row);
                }
                let mut item = value.materialize(row);
                let reaches_target = tracking
                    .as_ref()
                    .is_some_and(|track| track.prepare(row, key, &item));
                if reaches_target || receiver.dot_insert_cycles(path, &item) {
                    item = item.deep_clone();
                }
                // An existing non-object ancestor blocks insertion, including
                // when that ancestor is a native field instead of a row member.
                receiver.dot_insert(path, item);
            }
            rows.push(receiver);
        }
        masked(Leaf::Any(rows.into()), present)
    }

    pub fn update(&mut self, index: usize, updated: Variable) -> Variable {
        let target = self.0.materialize(index);
        let (Variable::Object(receiver), Variable::Object(object)) = (&target, &updated) else {
            return updated;
        };
        if !Rc::ptr_eq(receiver, object) {
            let id = Rc::as_ptr(receiver).cast::<()>();
            let replacement = object.borrow().map_values(|v| {
                if matches!(v, Variable::Object(_) | Variable::Array(_)) && v.reaches_any(&[id]) {
                    v.deep_clone()
                } else {
                    v.clone()
                }
            });
            *receiver.borrow_mut() = replacement;
        }
        target
    }
}

impl<'a> Data<'a> {
    pub fn from_fields(rows: usize, fields: Vec<(Key, Leaf<'a>)>) -> Self {
        Self {
            rows,
            fields: fields.into(),
            order: None,
            nulls: None,
            tracking: None,
        }
    }

    pub fn empty(rows: usize) -> Self {
        Self::from_fields(rows, Vec::new())
    }

    pub fn whole(values: Vec<Variable>) -> Self {
        Self::one(Key::from(""), Leaf::Any(values.into()))
    }

    pub fn one(key: Key, leaf: Leaf<'a>) -> Self {
        Self::from_fields(leaf.len(), vec![(key, leaf)])
    }

    // Public dots separate segments. A backslash in any segment is data,
    // including a single backslash (the encoded empty member). Only an
    // already identified whole receiver can use the empty physical path.
    pub fn field_path(path: &str) -> Key {
        if path.is_empty() || path.split('.').all(DotPath::plain) {
            return Key::from(path);
        }
        Key::from(
            path.split('.')
                .map(DotPath::escape)
                .collect::<Vec<_>>()
                .join("."),
        )
    }

    pub fn input(columns: &Columns<'a>) -> Self {
        layout::columns(columns)
    }

    fn resolve_layers(&mut self, mut layers: HashMap<Key, Vec<usize>>) {
        for (i, (key, _)) in self.fields.iter().enumerate() {
            if let Some(group) = layers.get_mut(head(key)) {
                group.push(i);
            }
        }
        layers.retain(|_, group| !group.is_empty());
        self.apply_layers(&layers);
    }

    pub(super) fn apply_layers(&mut self, layers: &HashMap<Key, Vec<usize>>) {
        let rows = self.rows;
        for (root, group) in layers {
            let mut present = vec![0; rows.div_ceil(64)];
            let values = (0..rows)
                .map(|row| {
                    let mut current: Option<Variable> = None;
                    for &slot in group {
                        let (key, leaf) = &self.fields[slot];
                        if !leaf.present_at(row) {
                            continue;
                        }
                        Bits::on(&mut present, row);
                        let value = leaf.materialize(row).deep_clone();
                        if let Some(path) = DotPath::tail(key, root) {
                            current
                                .get_or_insert_with(Variable::empty_object)
                                .escaped_insert(path, value);
                        } else {
                            current = Some(value);
                        }
                    }
                    current.unwrap_or(Variable::Null)
                })
                .collect();
            // A layered input can declare the receiver before or after
            // its descendants. Replace all layers at their first position.
            self.fields[group[0]] = (root.clone(), masked(Leaf::Any(values), present));
        }
        let mut i = 0;
        self.fields.retain(|(key, _)| {
            let keep = layers.get(head(key)).is_none_or(|group| group[0] == i);
            i += 1;
            keep
        });
    }

    pub(super) fn root(&self) -> Option<&Leaf<'a>> {
        self.fields.root().map(|slot| &self.fields[slot].1)
    }

    pub(super) fn receiver(&mut self) -> Option<MutableReceiver<'_, 'a>> {
        let slot = self.fields.root()?;
        Some(MutableReceiver(self.fields.leaf_mut(slot)))
    }

    // Split ranks can refer to a field out of its physical position.
    fn ranked(&self, rank: usize, key: &str) -> Option<&(Key, Leaf<'a>)> {
        match self.fields.get(rank) {
            Some(field) if field.0.as_ref() == key => Some(field),
            _ => self.fields.last_slot(key).map(|slot| &self.fields[slot]),
        }
    }

    pub fn materialize_row(&self, row: usize) -> Variable {
        if row >= self.rows || self.nulls.as_ref().is_some_and(|bits| Bits::get(bits, row)) {
            return Variable::Null;
        }
        if let [(key, leaf)] = self.fields.as_slice() {
            if key.is_empty() {
                return leaf.materialize(row);
            }
        }
        crate::compiled::census::Census::domain("record row materialized", 1, 0);
        let mut result = Variable::empty_object();
        if let Some(order) = &self.order {
            // Ranks normally coincide with physical slots. Split ranks
            // use the same field index as Lane and the other observers.
            for (slot, (key, bits)) in order.iter().enumerate() {
                if !Bits::get(bits, row) {
                    continue;
                }
                if let Some((_, leaf)) = self.ranked(slot, key) {
                    result.escaped_insert(key, leaf.materialize(row));
                }
            }
        } else {
            for (key, value) in &self.fields {
                if !value.present_at(row) {
                    continue;
                }
                if key.is_empty() {
                    result = value.materialize(row).depth_clone(1);
                } else {
                    result.escaped_insert(key, value.materialize(row));
                }
            }
        }
        result
    }

    // A structural projection keeps native child buffers and their field
    // masks. Crossing an opaque container decodes only the requested field.
    pub(super) fn materialize_member(value: &Leaf<'a>, path: &str) -> Leaf<'a> {
        if path.is_empty() {
            return value.clone();
        }
        let rows = value.len();
        let (base, pick) = match value {
            Leaf::Picked(pick) => {
                let (source, positions) = pick.parts();
                (source, Some(positions))
            }
            Leaf::Masked(mask) => {
                let (inner, bits) = mask.parts();
                return Leaf::masked(Self::materialize_member(inner, path), bits);
            }
            _ => (value, None),
        };
        if let Leaf::Input(input) = base {
            let col = input.column.resolved();
            if let Values::Struct { fields, .. } = col.values {
                let (key, tail) = path.split_once('.').unwrap_or((path, ""));
                let Some(field) = input.descriptor.member(fields, &DotPath::unescape(key)) else {
                    return absent(rows);
                };
                // Project the selection first. Building a mask or decoding an
                // opaque descendant over the unselected extent can be huge.
                let selection = NativeRows::selection(input.rows, pick);
                let out = Self::materialize_member(&selection.bind(field), tail);
                return match selection.mask(col) {
                    Some(bits) => masked(out, bits),
                    None => out,
                };
            }
        }
        let mut present = vec![0; rows.div_ceil(64)];
        let values = (0..rows)
            .map(|row| {
                let found = value.materialize_member_at(row, path);
                if found.is_some() {
                    Bits::on(&mut present, row);
                }
                found.unwrap_or(Variable::Null)
            })
            .collect();
        masked(Leaf::Any(values), present)
    }

    fn aggregate(&self, selected: Option<&[usize]>) -> Leaf<'a> {
        let rows = selected.map_or(self.rows, <[usize]>::len);
        crate::compiled::census::Census::domain("record aggregate", rows, size_of::<Variable>());
        // Presence and ranks belong to this projection of the live data.
        let mut present = vec![0; rows.div_ceil(64)];
        let values = (0..rows)
            .map(|i| {
                let row = selected.map_or(i, |at| at[i]);
                if self.fields.iter().any(|(_, leaf)| leaf.present_at(row)) {
                    Bits::on(&mut present, i);
                    self.materialize_row(row)
                } else {
                    Variable::Null
                }
            })
            .collect();
        masked(Leaf::Any(values), present)
    }

    fn direct<R>(&self, path: &str) -> Option<Read<R>> {
        if path.is_empty() && self.fields.len() != 1 {
            return Some(Read::Whole);
        }
        if let Some(slot) = self.fields.last_slot(path) {
            return Some(Read::Field(slot));
        }
        if path.is_empty() {
            return Some(Read::Whole);
        }
        let slot = self.fields.ancestor(path, true)?;
        let key = &self.fields[slot].0;
        let offset = if key.is_empty() { 0 } else { key.len() + 1 };
        Some(Read::Member(slot, offset))
    }

    // Bind suffixes in declaration order. No rank, mask, descriptor or
    // borrowed leaf may outlive a particular execution of this layout.
    fn descendants<R: FromIterator<(usize, Key)>>(&self, path: &str) -> Option<R> {
        let slots = self.fields.descendants(path);
        if slots.is_empty() {
            return None;
        }
        crate::compiled::census::Census::domain("record fields bound", slots.len(), 0);
        let fields = slots.into_iter().map(|slot| {
            let key = &self.fields[slot].0;
            (slot, Key::from(&key[path.len() + 1..]))
        });
        Some(fields.collect())
    }

    fn operand<R: FromIterator<(usize, Key)>>(&self, path: &str) -> Read<R> {
        self.direct(path)
            .or_else(|| self.descendants(path).map(Read::Record))
            .unwrap_or(Read::Missing)
    }

    pub(super) fn resolve(&self, path: &str) -> Read {
        self.operand(path)
    }

    pub(super) fn read<'s>(&'s self, path: &'s str) -> Probe<'s, 'a> {
        Probe {
            data: self,
            path,
            read: self.direct(path).unwrap_or_else(|| {
                let slots = self.fields.descendants(path);
                if slots.is_empty() {
                    Read::Missing
                } else {
                    Read::Record(slots)
                }
            }),
        }
    }

    // An index is exact only for the guarded writer layout. Missing
    // slots in that layout are known absent and have no opaque ancestor.
    pub(super) fn indexed_probe(&self, slot: Option<usize>) -> Probe<'_, 'a> {
        Probe {
            data: self,
            path: "",
            read: slot.map_or(Read::Missing, Read::Field),
        }
    }

    pub(super) fn materialize_operand(&self, path: &str, read: &Read) -> Leaf<'a> {
        self.selected_operand(path, read, None)
    }

    pub(super) fn selected_operand<R: AsRef<[(usize, Key)]>>(
        &self,
        path: &str,
        read: &Read<R>,
        selected: Option<&Rc<[usize]>>,
    ) -> Leaf<'a> {
        let rows = selected.map_or(self.rows, |at| at.len());
        match *read {
            Read::Field(slot) => {
                let field = &self.fields[slot].1;
                selected.map_or_else(|| field.clone(), |at| field.pick(at))
            }
            Read::Member(slot, offset) => {
                let field = &self.fields[slot].1;
                let picked = selected.map(|at| field.pick(at));
                Self::materialize_member(picked.as_ref().unwrap_or(field), &path[offset..])
            }
            Read::Record(ref fields) => self
                .record_view(path, fields.as_ref())
                .aggregate(selected.map(AsRef::as_ref)),
            Read::Whole => Leaf::Any(
                (0..rows)
                    .map(|i| self.materialize_row(selected.map_or(i, |at| at[i])))
                    .collect(),
            ),
            Read::Missing => absent(rows),
        }
    }

    pub fn materialize_field(&self, path: &str) -> Leaf<'a> {
        let read: SelectedPath = self.operand(path);
        self.selected_operand(path, &read, None)
    }

    pub fn project(&self, path: &str) -> Self {
        self.select_path(path, None)
    }

    fn record_view(&self, path: &str, slots: &[(usize, Key)]) -> Self {
        let fields = slots
            .iter()
            .map(|(slot, key)| (key.clone(), self.fields[*slot].1.clone()))
            .collect();
        let mut data = Self::from_fields(self.rows, fields);
        data.nulls = self.nulls.clone();
        data.order = self.order.as_ref().map(|order| {
            order
                .iter()
                .filter_map(|(key, mask)| Some((DotPath::tail(key, path)?, mask)))
                .enumerate()
                .map(|(rank, (tail, mask))| {
                    // Ranks can split or move between calls. Reuse the
                    // bound name wherever the physical field still exists.
                    let name = data
                        .ranked(rank, tail)
                        .map_or_else(|| Key::from(tail), |(key, _)| key.clone());
                    (name, mask.clone())
                })
                .collect()
        });
        data
    }

    pub(super) fn select_path(
        &self,
        path: &str,
        site: Option<&layout::Site<SelectedPath>>,
    ) -> Self {
        if path.is_empty() {
            return self.clone();
        }
        // A selector projects descendants first, even on layered data.
        // Ordinary expression operands prefer an exact or opaque receiver.
        let resolve = || {
            self.descendants(path)
                .map(Read::Record)
                .or_else(|| self.direct(path))
                .unwrap_or(Read::Missing)
        };
        let bound = match site {
            Some(site) => site.bind(&self.fields, || {
                layout::count("call selector bound", 1);
                resolve()
            }),
            None => layout::Bound::Inline(resolve()),
        };
        let mut data = match &*bound {
            Read::Record(slots) => self.record_view(path, slots),
            read => return Self::one(Key::from(""), self.selected_operand(path, read, None)),
        };
        // A projected record with no present fields on a row is absent.
        // An explicit empty object is a whole leaf, handled above.
        let mut alive = vec![0; self.rows.div_ceil(64)];
        for (_, field) in &data.fields {
            if let Some(bits) = field.presence(self.rows) {
                Bits::or(&mut alive, &bits);
            } else {
                alive = Bits::ones(self.rows);
                break;
            }
        }
        if !Bits::full(&alive, 0, self.rows) {
            data.nulls = Some(
                Bits::of(self.rows, |row| {
                    !Bits::get(&alive, row)
                        || self.nulls.as_ref().is_some_and(|bits| Bits::get(bits, row))
                })
                .into(),
            );
        }
        data
    }

    pub fn prefix(&self, path: &str) -> Self {
        self.clone().into_prefix(path, None)
    }

    pub(super) fn into_prefix(self, path: &str, call: Option<&super::bindings::Call>) -> Self {
        if path.is_empty() {
            return self;
        }
        if self.fields.is_empty()
            || self.nulls.is_some()
            || (self
                .fields
                .iter()
                .all(|(_, leaf)| leaf.presence(self.rows).is_some())
                && (0..self.rows)
                    .any(|row| self.fields.iter().all(|(_, leaf)| !leaf.present_at(row))))
        {
            return Self::one(Key::from(path), self.materialize_field(""));
        }
        self.prefix_fields(path, call)
    }

    // A caller that reads only named descendants never needs the enclosing
    // object merely to keep an empty row alive. Keep sparse masks on the
    // individual leaves instead of assembling every row of the wrapper.
    pub(super) fn prefix_fields(self, path: &str, call: Option<&super::bindings::Call>) -> Self {
        if path.is_empty() {
            return self;
        }
        let prefix = |key: &Key| {
            if let Some(bound) = call.and_then(|call| call.returns.get(key)) {
                return bound.clone();
            }
            if key.is_empty() {
                Key::from(path)
            } else {
                Key::from(format!("{path}.{key}"))
            }
        };
        let mut data = self;
        if let Some(call) = call.filter(|_| data.fields.len() > 4) {
            let names = call.prefixed.bind(&data.fields, || {
                layout::count("call return names bound", data.fields.len());
                data.fields.iter().map(|(key, _)| prefix(key)).collect()
            });
            for ((key, _), name) in data.fields.iter_mut().zip(names.iter()) {
                *key = name.clone();
            }
        } else {
            for (key, _) in data.fields.iter_mut() {
                *key = prefix(key);
            }
        }
        if let Some(order) = &mut data.order {
            for (key, _) in order {
                *key = prefix(key);
            }
        }
        data
    }

    pub(super) fn retain_fields(&mut self, fields: &super::bindings::Projection) {
        let slots = fields.slots(self);
        if slots.len() != self.fields.len() {
            // Slots follow physical order. A swap only touches an earlier
            // position, never a member that has yet to be taken.
            for (dst, &src) in slots.iter().enumerate() {
                self.fields.swap(dst, src);
            }
            self.fields.truncate(slots.len());
        }
        if let Some(order) = &mut self.order {
            order.retain(|(key, _)| fields.includes(key));
        }
    }

    // Select the physical columns before indexing rows or copying order
    // masks. An identity selection only lends the bound leaf handles.
    pub(super) fn selected_fields(
        &self,
        at: Option<&Rc<[usize]>>,
        slots: &[usize],
        includes: impl Fn(&str) -> bool,
    ) -> Self {
        let at = at.filter(|rows| !identity(self.rows, rows));
        let mask =
            |bits: &Mask| at.map_or_else(|| bits.clone(), |rows| Bits::gather(bits, rows).into());
        let pick = |leaf: &Leaf<'a>| at.map_or_else(|| leaf.clone(), |rows| leaf.pick(rows));
        let fields = if slots.len() == self.fields.len() {
            self.fields.map(pick)
        } else {
            slots
                .iter()
                .map(|&slot| {
                    let (key, leaf) = &self.fields[slot];
                    (key.clone(), pick(leaf))
                })
                .collect::<Vec<_>>()
                .into()
        };
        Self {
            rows: at.map_or(self.rows, |rows| rows.len()),
            fields,
            order: self.order.as_ref().map(|order| {
                order
                    .iter()
                    .filter(|(key, _)| includes(key))
                    .map(|(key, bits)| (key.clone(), mask(bits)))
                    .collect()
            }),
            nulls: self.nulls.as_ref().map(mask),
            tracking: self
                .tracking
                .as_ref()
                .map(|t| at.map_or_else(|| t.clone(), |rows| t.pick(rows))),
        }
    }

    // A demanded writer owns only its declared stores. Merge those physical
    // fields once in the caller's coordinates. Replaying a dotted assignment
    // here would write through the same mutable receiver twice.
    pub(super) fn commit_fields(
        &mut self,
        writer: &super::bindings::Admitted<'_>,
        at: &Rc<[usize]>,
        mut part: Self,
        mut index: Option<&mut super::bindings::Index>,
    ) {
        part.retain_fields(writer.writes());
        // A projected writer never owns the caller's whole record, even
        // when all its destination rows are active.
        debug_assert!(part.root().is_none());
        debug_assert_eq!(at.len(), part.rows);
        if at.is_empty() {
            return;
        }
        let dense = identity(self.rows, at);
        let mut locations: Option<Rc<[(usize, usize)]>> = None;
        let mut count = 0;
        #[cfg(test)]
        let mut keys = Vec::new();
        // If different writer orders reached different rows, replay only
        // *new* positions in that order. Surviving keys retain caller ranks.
        let mut added = ahash::HashMap::<Key, Mask>::default();
        let ordered = part.order.is_some();
        let start = if ordered {
            if self.order.is_none() {
                self.order = Some(self.slots());
            }
            self.order.as_ref().unwrap().len()
        } else {
            0
        };
        for (key, value) in part.fields {
            let old = if let Some(index) = &index {
                index.slot(&key).map(|slot| &self.fields[slot].1)
            } else {
                self.fields
                    .first_slot(&key)
                    .map(|slot| &self.fields[slot].1)
            };
            if let Some(previous) = old {
                if dense && value.same(previous) {
                    continue;
                }
                if let Leaf::Picked(pick) = &value {
                    let (base, positions) = pick.parts();
                    if previous.same(base) && positions.matches(at) {
                        continue;
                    }
                }
            }
            let value = if dense {
                value
            } else if let Some(previous) = old {
                let loc = locations.get_or_insert_with(|| {
                    let mut loc: Vec<_> = (0..self.rows).map(|r| (0, r)).collect();
                    for (i, &row) in at.iter().enumerate() {
                        loc[row] = (1, i);
                    }
                    loc.into()
                });
                Leaf::stitched(vec![previous.clone(), value], loc.clone())
            } else {
                Leaf::scattered(value, at.clone(), self.rows)
            };
            count += 1;
            #[cfg(test)]
            keys.push(key.clone());
            if let Some(index) = index.as_deref_mut() {
                index.store(self, key, value);
            } else {
                self.replace(key, value);
            }
        }
        if let Some(order) = part.order {
            let slots = self.order.as_mut().unwrap();
            for (key, mask) in slots.drain(start..) {
                added.insert(key, mask);
            }
            for (key, bits) in order {
                let Some(mask) = added.get(&key) else {
                    continue;
                };
                let mut present = vec![0; self.rows.div_ceil(64)];
                for (i, &row) in at.iter().enumerate() {
                    if Bits::get(&bits, i) && Bits::get(mask, row) {
                        Bits::on(&mut present, row);
                    }
                }
                if !Bits::none(&present) {
                    slots.push((key, present.into()));
                }
            }
        }
        crate::compiled::census::Census::movement("writer return fields", count, 0);
        #[cfg(test)]
        super::inspect::column(super::inspect::ColumnEvent::WriterReturn {
            keys,
            rows: at.len(),
        });
    }

    pub fn pick(&self, at: &Rc<[usize]>) -> Self {
        if identity(self.rows, at) {
            return self.clone();
        }
        self.select(&Positions::Rows(at.clone()))
    }

    pub(super) fn select(&self, at: &Positions) -> Self {
        let gather = |bits: &Mask| Rc::<[u64]>::from(at.gather(bits));
        let fields = self.fields.map(|leaf| leaf.select(at));
        Self {
            rows: at.len(),
            fields,
            order: self.order.as_ref().map(|order| {
                order
                    .iter()
                    .map(|(key, mask)| (key.clone(), gather(mask)))
                    .collect()
            }),
            nulls: self
                .nulls
                .as_ref()
                .map(gather)
                .filter(|bits| !Bits::none(bits)),
            tracking: self.tracking.as_ref().map(|t| t.pick(at.dense())),
        }
    }

    pub(super) fn restrict(&mut self, at: &[usize]) {
        let mut bits = vec![0; self.rows.div_ceil(64)];
        for &row in at {
            Bits::on(&mut bits, row);
        }
        let mask: Mask = bits.into();
        for (_, leaf) in self.fields.values_mut() {
            *leaf = Leaf::masked(leaf.clone(), &mask);
        }
        for (_, bits) in self.order.iter_mut().flatten() {
            Bits::and(Rc::make_mut(bits), &mask);
        }
    }

    pub(super) fn slots(&self) -> Order {
        self.order.clone().unwrap_or_else(|| {
            self.fields
                .iter()
                .map(|(key, leaf)| (key.clone(), exact(leaf)))
                .collect()
        })
    }

    fn normalize(&mut self, path: &str) {
        let value = if path.is_empty() {
            if !self.fields.below(path) {
                return;
            }
            self.aggregate(None)
        } else {
            let Some(fields) = self.descendants::<RecordFields>(path) else {
                return;
            };
            self.record_view(path, &fields).aggregate(None)
        };
        self.replace(Key::from(path), value);
    }

    // A named map has already written the collection into each partition.
    // Keep the caller's other bindings and order slots intact. If a dotted
    // write went through an opaque ancestor, publish that physical receiver
    // once, without replaying the write through its aliases.
    pub(super) fn weave_member(mut self, path: &Key, parts: Vec<(Rc<[usize]>, Self)>) -> Self {
        let destination = self
            .fields
            .ancestor(path, false)
            .map_or(path, |slot| &self.fields[slot].0)
            .clone();
        let mut locations = vec![(0, 0); self.rows];
        let mut sources = Vec::with_capacity(parts.len());
        for (positions, part) in parts {
            debug_assert_eq!(positions.len(), part.rows);
            for (i, &row) in positions.iter().enumerate() {
                locations[row] = (sources.len(), i);
            }
            sources.push(part.materialize_field(&destination));
        }
        self.replace(destination, Leaf::stitched(sources, locations.into()));
        self
    }

    // Each group at a control-flow join owns disjoint output positions.
    // Merge insertion masks by local rank and key, then weave once. In
    // particular, never rescan previous groups' order masks for a new row.
    pub(super) fn projections(rows: usize, groups: Vec<(Rc<[usize]>, Self)>) -> Self {
        use crate::compiled::census::Census;
        if groups.len() < 2 {
            return Self::weave(rows, groups);
        }
        Census::domain("join groups", groups.len(), 0);
        let mut index = HashMap::default();
        let mut columns = Vec::<(Key, Vec<(usize, Leaf<'a>)>)>::new();
        let mut conflict = false;
        let mut inputs = 0;
        for (group, (at, part)) in groups.iter().enumerate() {
            debug_assert_eq!(part.rows, at.len());
            for (key, leaf) in &part.fields {
                let field = *index.entry(key.clone()).or_insert_with(|| {
                    columns.push((key.clone(), Vec::new()));
                    columns.len() - 1
                });
                let sources = &mut columns[field].1;
                conflict |= key.is_empty() || sources.last().is_some_and(|(g, _)| *g == group);
                sources.push((group, leaf.clone()));
                inputs += 1;
            }
        }
        if conflict || !overlaps(index.keys().map(|k| k.as_ref()), false).is_empty() {
            // Opaque values, duplicates and parent/child conflicts need scatter's
            // receiver normalization. Never treat those as missing fields.
            let mut result = Self::empty(rows);
            for (at, part) in groups {
                result.scatter(&at, part);
            }
            return result;
        }
        Census::domain("join source fields", inputs, size_of::<Leaf>());
        if Self::aligned(&groups) {
            return Self::weave(rows, groups);
        }
        let mut slots = HashMap::<(usize, Key), Vec<u64>>::default();
        for (at, part) in &groups {
            let mut insert = |rank, key: &Key, i| {
                let bits = slots
                    .entry((rank, key.clone()))
                    .or_insert_with(|| vec![0; rows.div_ceil(64)]);
                Bits::on(bits, at[i]);
            };
            if let Some(order) = &part.order {
                for (rank, (key, mask)) in order.iter().enumerate() {
                    for i in Bits::rows(mask).take_while(|&i| i < part.rows) {
                        insert(rank, key, i);
                    }
                }
            } else {
                for (rank, (key, leaf)) in part.fields.iter().enumerate() {
                    for i in 0..part.rows {
                        if leaf.present_at(i) {
                            insert(rank, key, i);
                        }
                    }
                }
            }
        }
        Census::domain(
            "join order slots",
            slots.len(),
            rows.div_ceil(64) * size_of::<u64>(),
        );
        let mut slots: Vec<_> = slots.into_iter().collect();
        slots.sort_unstable_by_key(|((rank, _), _)| *rank);
        let mut result = Self::empty(rows);
        let (locations, gaps) = result.weave_positions(&groups);
        let mut missing: Vec<_> = groups.iter().map(|(_, part)| absent(part.rows)).collect();
        if gaps {
            missing.push(absent(1));
        }
        for (key, parts) in columns {
            let leaf = if let [(group, leaf)] = parts.as_slice() {
                Leaf::scattered(leaf.clone(), groups[*group].0.clone(), rows)
            } else {
                let mut sources = missing.clone();
                for (group, leaf) in parts {
                    sources[group] = leaf;
                }
                Leaf::stitched(sources, locations.clone())
            };
            result.fields.push((key, leaf));
        }
        result.order = Some(slots.into_iter().map(|((_, k), m)| (k, m.into())).collect());
        result
    }

    fn aligned(waves: &[(Rc<[usize]>, Self)]) -> bool {
        waves.iter().all(|(_, part)| {
            part.order.is_none()
                && waves[0]
                    .1
                    .fields
                    .iter()
                    .map(|(k, _)| k)
                    .eq(part.fields.iter().map(|(k, _)| k))
        })
    }

    // Execution waves are disjoint. Locate every result once, then share
    // that mapping across the output fields. Scattering every ordinal back
    // into a full column would do quadratic work for a single long list.
    pub(super) fn weave(rows: usize, mut waves: Vec<(Rc<[usize]>, Self)>) -> Self {
        if waves.is_empty() {
            return Self::empty(rows);
        }
        if waves.len() == 1 {
            let (at, data) = waves.pop().unwrap();
            if identity(rows, &at) {
                return data;
            }
            let mut result = Self::empty(rows);
            result.scatter(&at, data);
            return result;
        }
        let first = &waves[0].1;
        if !Self::aligned(&waves) {
            // Different object layouts require the actual per-item key order
            // at publication. No input fields or earlier stages are rebuilt.
            let mut items = vec![Variable::Null; rows];
            for (positions, part) in waves {
                for (i, &row) in positions.iter().enumerate() {
                    items[row] = part.materialize_row(i);
                }
            }
            return Self::whole(items);
        }
        let mut values = Self::empty(rows);
        let (locations, gaps) = values.weave_positions(&waves);
        for (i, (key, _)) in first.fields.iter().enumerate() {
            let mut sources: Vec<_> = waves.iter().map(|(_, d)| d.fields[i].1.clone()).collect();
            if gaps {
                sources.push(absent(1));
            }
            values
                .fields
                .push((key.clone(), Leaf::stitched(sources, locations.clone())));
        }
        values
    }

    fn weave_positions(&mut self, waves: &[(Rc<[usize]>, Self)]) -> (Locations, bool) {
        let mut locations = vec![(waves.len(), 0); self.rows];
        let mut nulls = vec![0; self.rows.div_ceil(64)];
        let mut count = 0;
        for (index, (positions, part)) in waves.iter().enumerate() {
            count += positions.len();
            for (i, &row) in positions.iter().enumerate() {
                locations[row] = (index, i);
                if part.nulls.as_ref().is_some_and(|mask| Bits::get(mask, i)) {
                    Bits::on(&mut nulls, row);
                }
            }
        }
        if !Bits::none(&nulls) {
            self.nulls = Some(nulls.into());
        }
        (locations.into(), count < self.rows)
    }

    // Each output position chooses exactly one input row. All fields share
    // this mapping, including skipped fields and newly introduced columns.
    pub fn scatter(&mut self, at: &Rc<[usize]>, mut part: Self) {
        debug_assert_eq!(part.rows, at.len());
        if at.is_empty() {
            return;
        }
        if identity(self.rows, at) {
            *self = part;
            return;
        }
        let mut loc: Vec<_> = (0..self.rows).map(|row| (0, row)).collect();
        for (i, &row) in at.iter().enumerate() {
            loc[row] = (1, i);
        }
        let loc: Rc<[(usize, usize)]> = loc.into();
        if self.root().is_some() || part.root().is_some() {
            let whole = |d: &Self| d.materialize_field("");
            let mut data = Self::one(
                Key::from(""),
                Leaf::stitched(vec![whole(self), whole(&part)], loc),
            );
            data.tracking = self.tracking.clone();
            *self = data;
            return;
        }
        // A conditional writer usually returns the selected input columns
        // plus its new outputs. Match the unchanged prefix positionally and
        // append sparse fields without splitting the entire record order.
        let prefix = self.fields.len() <= part.fields.len()
            && self
                .fields
                .iter()
                .zip(&part.fields)
                .all(|(l, r)| l.0 == r.0);
        if !prefix {
            let mut conflicts = Vec::new();
            for (path, _) in &part.fields {
                if self
                    .fields
                    .iter()
                    .any(|(key, _)| DotPath::nested(key, path))
                {
                    conflicts.push(Key::from(head(path)));
                }
            }
            for path in conflicts {
                self.normalize(&path);
                part.normalize(&path);
            }
        }
        let common =
            self.order.is_none() && part.order.is_none() && (prefix || part.fields.is_empty());
        if !common {
            let mut slots = Vec::new();
            for (side, data) in [(&*self), &part].into_iter().enumerate() {
                for (key, mask) in data.slots() {
                    let present = Bits::of(self.rows, |r| {
                        loc[r].0 == side && Bits::get(&mask, loc[r].1)
                    });
                    if !Bits::none(&present) {
                        slots.push((key, present.into()));
                    }
                }
            }
            self.order = Some(slots);
        }
        if self.nulls.is_some() || part.nulls.is_some() {
            self.nulls = Some(
                Bits::of(self.rows, |r| {
                    let (side, row) = loc[r];
                    let source = if side == 0 { &self.nulls } else { &part.nulls };
                    source.as_ref().is_some_and(|bits| Bits::get(bits, row))
                })
                .into(),
            );
        }
        let existing = self.fields.len();
        for (i, (key, left)) in self.fields.values_mut().enumerate() {
            let right = if prefix {
                part.fields[i].1.clone()
            } else {
                part.fields
                    .first_slot(key)
                    .map_or_else(|| absent(part.rows), |slot| part.fields[slot].1.clone())
            };
            if let Leaf::Picked(pick) = &right {
                let (source, positions) = pick.parts();
                if left.same(source) && positions.matches(at) {
                    continue;
                }
            }
            *left = Leaf::stitched(vec![left.clone(), right], loc.clone());
        }
        for (key, right) in part
            .fields
            .into_iter()
            .skip(if prefix { existing } else { 0 })
        {
            if prefix || !self.fields.iter().any(|(k, _)| k == &key) {
                self.fields.push((
                    key,
                    Leaf::stitched(vec![absent(self.rows), right], loc.clone()),
                ));
            }
        }
    }

    // Preserve the position of an existing field and append its new
    // occurrences only on rows where the field did not previously exist.
    fn replace(&mut self, key: Key, value: Leaf<'a>) {
        debug_assert_eq!(value.len(), self.rows);
        if key.is_empty() {
            self.fields.clear();
            self.order = None;
            self.nulls = None;
            self.fields.push((key, value));
            return;
        }
        let index = self.fields.within(&key);
        self.replace_at(key, value, index);
    }

    // Independent writer layouts already know whether the key is present.
    // Keep a single implementation of presence and insertion-order updates.
    pub(super) fn store(&mut self, target: super::bindings::Destination, value: Leaf<'a>) {
        let (key, slot) = target.parts();
        self.replace_at(key, value, slot);
    }

    fn replace_at(&mut self, key: Key, value: Leaf<'a>, index: Option<usize>) {
        debug_assert!(!key.is_empty());
        debug_assert_eq!(value.len(), self.rows);
        if let Some(i) = index {
            let old = &self.fields[i];
            if old.0 != key {
                if self.order.is_none() && old.1.presence(self.rows).is_some() {
                    self.order = Some(self.slots());
                }
                // Collapsing an entire subtree retains its first slot.
                if let Some(order) = &mut self.order {
                    let mut remain = exact(&value).to_vec();
                    for (k, mask) in order.iter_mut().filter(|(k, _)| DotPath::within(k, &key)) {
                        *k = key.clone();
                        let mut bits = mask.to_vec();
                        Bits::and(&mut bits, &remain);
                        for (rest, &taken) in remain.iter_mut().zip(&bits) {
                            *rest &= !taken;
                        }
                        *mask = bits.into();
                    }
                    if !Bits::none(&remain) {
                        order.push((key.clone(), remain.into()));
                    }
                }
                self.fields.retain(|(k, _)| !DotPath::under(k, &key));
                self.fields.insert(i, (key, value));
                return;
            }
            if self.order.is_some()
                || (i + 1 < self.fields.len() && old.1.presence(self.rows).is_some())
            {
                let previous = exact(&old.1);
                let next = exact(&value);
                let added: Vec<_> = next
                    .iter()
                    .zip(previous.iter())
                    .map(|(n, p)| n & !p)
                    .collect();
                let removed = previous.iter().zip(next.iter()).any(|(p, n)| p & !n != 0);
                // Updating a live slot or filling absent rows leaves every
                // existing order mask intact. Only deletions need to revisit it.
                if self.order.is_some() && removed || !Bits::none(&added) {
                    let mut slots = self.order.take().unwrap_or_else(|| self.slots());
                    if removed {
                        for (_, mask) in slots.iter_mut().filter(|(k, _)| k == &key) {
                            Bits::and(Rc::make_mut(mask), &next);
                        }
                    }
                    if !Bits::none(&added) {
                        slots.push((key.clone(), added.into()));
                    }
                    self.order = Some(slots);
                }
            }
            *self.fields.leaf_mut(i) = value;
        } else {
            if let Some(slots) = &mut self.order {
                slots.push((key.clone(), exact(&value)));
            }
            self.fields.push((key, value));
        }
    }

    // Scope overlays do not write through the parent. A nested wrapper owns
    // just the path it changes; other members keep their receiver handles.
    pub fn overlay(&self, key: &str, other: &Self) -> Self {
        debug_assert_eq!(self.rows, other.rows);
        if key.is_empty() {
            return other.clone();
        }
        if self.root().is_some() {
            return self.local(Key::from(key), other.materialize_field(""));
        }
        if let Some(slot) = self.fields.ancestor(key, false) {
            let (parent, leaf) = &self.fields[slot];
            let mut result = self.clone();
            let tail = DotPath::tail(key, parent).expect("prefix");
            let values = (0..self.rows)
                .map(|row| {
                    let value = other.materialize_row(row);
                    leaf.materialize(row)
                        .dot_insert_detached(tail, value.clone())
                        .unwrap_or_else(|| {
                            let object = Variable::empty_object();
                            object.dot_insert(tail, value);
                            object
                        })
                })
                .collect();
            result.replace(parent.clone(), Leaf::Any(values));
            return result;
        }
        let mut result = self.without(key);
        let added = other.prefix(key);
        if result.order.is_some() || added.order.is_some() {
            let mut order = result.slots();
            order.extend(added.slots());
            result.order = Some(order);
        }
        result.fields.extend(added.fields);
        result
    }

    pub fn without(&self, key: &str) -> Self {
        if key.is_empty() {
            return Self::empty(self.rows);
        }
        let mut result = self.clone();
        result
            .fields
            .retain(|(name, _)| !DotPath::within(name, key));
        if let Some(order) = &mut result.order {
            order.retain(|(name, _)| !DotPath::within(name, key));
        }
        for (name, value) in result.fields.values_mut() {
            let Some(tail) = below(key, name) else {
                continue;
            };
            let values = (0..self.rows)
                .map(|row| {
                    let receiver = value.materialize(row);
                    if receiver.dot(tail).is_none() {
                        return receiver;
                    }
                    let copy = receiver
                        .dot_insert_detached(tail, Variable::Null)
                        .expect("existing field has an object parent");
                    copy.dot_remove(tail);
                    copy
                })
                .collect();
            let owned = Leaf::Any(values);
            *value = match value.presence(self.rows) {
                Some(bits) => masked(owned, bits),
                None => owned,
            };
        }
        result
    }

    pub fn local(&self, key: Key, value: Leaf<'a>) -> Self {
        let mut data = self.clone();
        if let Some(root) = data.root() {
            // Lane locals shadow root properties but do not turn an array
            // or scalar into an object. Retain the base for $root reads.
            if matches!(key.as_ref(), "$nodes" | "$") {
                data.replace(key, value);
                return data;
            }
            let rows = (0..self.rows)
                .map(|row| {
                    let receiver = root.materialize(row);
                    if key.contains('.') && receiver.is_object() {
                        return receiver
                            .dot_insert_detached(&key, value.materialize(row))
                            .expect("object");
                    }
                    let overlay = if receiver.is_object() {
                        receiver.depth_clone(1)
                    } else {
                        Variable::empty_object()
                    };
                    overlay.dot_insert(&key, value.materialize(row));
                    overlay
                })
                .collect();
            return Self::whole(rows);
        }
        data.replace(key, value);
        data
    }

    // A partial table cell affects only its own destination. Do not
    // gather and re-scatter every previously written field for each cell.
    pub(super) fn write_rows(&mut self, key: Key, rows: &[usize], value: Leaf<'a>) {
        if rows.is_empty() {
            return;
        }
        if rows.len() == self.rows {
            self.write(key, value);
            return;
        }
        let value = if self.fields.within(&key).is_some() {
            let previous = self.materialize_field(&key);
            let mut loc: Vec<_> = (0..self.rows).map(|r| (0, r)).collect();
            for (i, &row) in rows.iter().enumerate() {
                loc[row] = (1, i);
            }
            Leaf::stitched(vec![previous, value], loc.into())
        } else {
            Leaf::scattered(value, rows.into(), self.rows)
        };
        self.write(key, value)
    }

    // Assignments mutate private receivers so references that escaped before
    // the write can see it. A cycle-closing value is frozen just before that
    // write. Absence at a masked path is distinct from a committed null.
    pub fn write(&mut self, key: Key, value: Leaf<'a>) {
        debug_assert_eq!(value.len(), self.rows);
        if key.is_empty() {
            self.replace(key, value);
            return;
        }
        let Some(at) = self.fields.ancestor(&key, false) else {
            self.replace(key, value);
            return;
        };
        let path = below(&key, &self.fields[at].0).expect("bound receiver");
        let value = MutableReceiver(self.fields.leaf_mut(at)).assign(
            self.rows,
            path,
            &key,
            &value,
            self.tracking.as_ref(),
        );
        self.replace(self.fields[at].0.clone(), value);
    }

    fn combine(mut self, patch: &Self, pass: bool) -> Self {
        debug_assert_eq!(patch.rows, self.rows);
        if self.root().is_some()
            || patch.root().is_some()
            || self.nulls.is_some()
            || patch.nulls.is_some()
        {
            return Self::whole(
                (0..self.rows)
                    .map(|row| {
                        let left = self.materialize_row(row);
                        let right = patch.materialize_row(row);
                        if pass {
                            left.patch_value(&right)
                        } else {
                            left.join_value(&right)
                        }
                    })
                    .collect(),
            );
        }
        // Compute against the unmodified left side. Disjoint siblings of a
        // newly inserted object all enter intact, including null members.
        let mut updates = smallvec::SmallVec::<[(Key, Leaf<'a>); 2]>::new();
        let mut folded = Vec::<&str>::new();
        for (path, leaf) in &patch.fields {
            let top = head(path);
            if top != path.as_ref() {
                if folded.contains(&top) {
                    continue;
                }
                // Absent subtrees are inserted intact, including null leaves.
                if self.fields.within(top).is_none() {
                    updates.push((path.clone(), leaf.clone()));
                    continue;
                }
                folded.push(top);
            }
            let incoming = if path.as_ref() == top {
                leaf.clone()
            } else {
                patch.materialize_field(top)
            };
            let left = self.fields.within(top).map(|_| self.materialize_field(top));
            let merged = Self::field(left.as_ref(), &incoming);
            updates.push((Key::from(top), merged));
        }
        for (key, leaf) in updates {
            self.replace(key, leaf);
        }
        self
    }

    pub(super) fn field(old: Option<&Leaf<'a>>, patch: &Leaf<'a>) -> Leaf<'a> {
        Self::merge_field(old, patch, None)
    }

    // A join takes its first live predecessor intact. In subsequent
    // predecessors explicit null deletes, while missing never writes.
    pub(super) fn merge_field(
        old: Option<&Leaf<'a>>,
        patch: &Leaf<'a>,
        first: Option<&[u64]>,
    ) -> Leaf<'a> {
        let rows = patch.len();
        // A distinct predecessor still needs equality and nested merge
        // semantics, even when every row of the patch is populated.
        if old.is_none_or(|value| value.same(patch)) && patch.dense_values() {
            crate::compiled::census::Census::domain("dense field transfer", rows, 0);
            return patch.clone();
        }
        crate::compiled::census::Census::domain("field merge masks", rows, 0);
        let written = patch.presence(rows);
        let mut valued = patch.valued(rows);
        if let Some(first) = first {
            Bits::or(&mut valued, first);
        }
        if let Some(bits) = &written {
            Bits::and(&mut valued, bits);
        }
        let Some(old) = old else {
            return masked(patch.clone(), valued);
        };
        if old.same(patch) || written.as_ref().is_some_and(|b| Bits::none(b)) {
            if old.same(patch) && written.as_ref() != Some(&valued) {
                return masked(old.clone(), valued);
            }
            return old.clone();
        }
        let previous = old.presence(rows);
        // Only the conflicting field can require object recursion or a
        // comparison to keep the original representation of an equal value.
        let mut changes = Vec::new();
        let mut positions = Vec::with_capacity(rows);
        let mut all_patch = true;
        let mut all_old = true;
        for row in 0..rows {
            let present = previous.as_ref().is_none_or(|bits| Bits::get(bits, row));
            let source = if written.as_ref().is_some_and(|bits| !Bits::get(bits, row)) {
                Bits::set(&mut valued, row, present);
                0
            } else if !present || !Bits::get(&valued, row) {
                1
            } else {
                let a = old.materialize(row);
                if matches!(patch, Leaf::Records(r) if r.replaces(row, &a)) {
                    crate::compiled::census::Census::domain("list structural replacement", 1, 0);
                    positions.push((1, row));
                    all_old = false;
                    continue;
                }
                let b = patch.materialize(row);
                if a.is_object() && b.is_object() {
                    positions.push((2, changes.len()));
                    changes.push(a.merge_nested(&b));
                    all_old = false;
                    all_patch = false;
                    continue;
                }
                // An empty array has no element representation to preserve.
                // Keep the packed list rather than stitching in empty rows.
                usize::from(
                    a != b
                        || (matches!(patch, Leaf::Records(_))
                            && b.as_array().is_some_and(|v| v.borrow().is_empty())),
                )
            };
            all_patch &= source == 1;
            all_old &= source == 0;
            positions.push((source, row));
        }
        let values = if all_patch {
            patch.clone()
        } else if all_old {
            old.clone()
        } else {
            let mut sources = vec![old.clone(), patch.clone()];
            if !changes.is_empty() {
                sources.push(Leaf::Any(changes.into()));
            }
            Leaf::stitched(sources, positions.into())
        };
        masked(values, valued)
    }

    pub fn patch(&self, other: &Self) -> Self {
        self.clone().into_patch(other)
    }

    pub(super) fn into_patch(self, other: &Self) -> Self {
        self.combine(other, true)
    }

    // A null table result becomes an empty record at its next join.
    // The producer retains its original value for observation.
    pub(super) fn into_join(mut self) -> Self {
        if let Some(nulls) = self.nulls.take() {
            let live: Mask = Bits::of(self.rows, |row| !Bits::get(&nulls, row)).into();
            for (_, leaf) in self.fields.values_mut() {
                *leaf = Leaf::masked(leaf.clone(), &live);
            }
            if let Some(order) = &mut self.order {
                for (_, bits) in order {
                    Bits::and(Rc::make_mut(bits), &live);
                }
            }
        } else if let Some(root) = self.root() {
            return Self::whole(
                (0..self.rows)
                    .map(|row| match root.materialize(row) {
                        value @ (Variable::Object(_) | Variable::Array(_)) => value,
                        _ => Variable::empty_object(),
                    })
                    .collect(),
            );
        }
        self
    }

    // A fused patch has disjoint destinations. Append new top-level
    // fields directly, but keep publication order for nested siblings.
    pub(super) fn apply_fields(mut self, patch: Self) -> Self {
        for (key, value) in patch.fields {
            if !key.contains('.') && self.order.is_none() && self.nulls.is_none() {
                self.fields.push((key, Self::field(None, &value)));
            } else {
                self = self.patch(&Self::one(key, value));
            }
        }
        self
    }

    // A sole ending has no competing writers. Top-level nulls are
    // deleted by the ending merge. Dotted subtrees enter intact. A dead
    // return slot can transfer its existing field vector, even when wide.
    pub(super) fn into_ending(mut self) -> Self {
        if self.root().is_some() || self.nulls.is_some() {
            return Self::join(std::slice::from_ref(&self), true);
        }
        for (path, leaf) in self.fields.values_mut() {
            if !path.contains('.') {
                *leaf = Self::field(None, leaf);
            }
        }
        if let Some(order) = &mut self.order {
            let sparse: ahash::HashMap<_, _> = self
                .fields
                .iter()
                .filter_map(|(k, v)| Some((k, v.presence(self.rows)?)))
                .collect();
            for (key, bits) in order {
                if let Some(present) = sparse.get(&*key) {
                    Bits::and(Rc::make_mut(bits), present);
                }
            }
        }
        self
    }

    pub fn join(parts: &[Self], ending: bool) -> Self {
        let Some(first) = parts.first() else {
            return Self::empty(0);
        };
        if ending && parts.len() == 1 && first.root().is_none() && first.nulls.is_none() {
            return first.clone().into_ending();
        }
        // Distinct endings may reference a single writable object at several
        // paths. A write through one of those paths reaches all of them.
        if ending
            && parts.len() > 1
            && parts.iter().any(|p| {
                p.fields
                    .iter()
                    .any(|(_, leaf)| !leaf.scalar() && leaf.objects())
            })
        {
            return Self::whole(
                (0..first.rows)
                    .map(|row| {
                        let values: Vec<_> = parts.iter().map(|p| p.materialize_row(row)).collect();
                        ending_merge(&values)
                    })
                    .collect(),
            );
        }
        let (mut out, rest) = if ending {
            (Self::empty(first.rows), parts)
        } else {
            let base = first.clone().into_join();
            (base, &parts[1..])
        };
        for part in rest {
            out = out.combine(part, false);
        }
        out
    }

    // Only containers backed by mutable handles need copying. The memo is
    // per request, shared across its fields, and discarded before another row.
    pub fn private(&self) -> Self {
        let mut data = self.clone();
        let mutable: Vec<_> = self
            .fields
            .iter()
            .enumerate()
            .filter(|(_, (_, leaf))| contains_handles(leaf))
            .map(|(i, _)| i)
            .collect();
        if mutable.is_empty() {
            return data;
        }
        let mut values = vec![Vec::with_capacity(self.rows); mutable.len()];
        let mut known = Copies::default();
        for row in 0..self.rows {
            known.clear();
            for (&i, column) in mutable.iter().zip(&mut values) {
                column.push(detach(&self.fields[i].1.materialize(row), &mut known, &[]));
            }
        }
        for (i, values) in mutable.into_iter().zip(values) {
            let field = data.fields.leaf_mut(i);
            let owned = Leaf::Any(values.into());
            *field = match field.presence(self.rows) {
                Some(bits) => masked(owned, bits),
                None => owned,
            };
        }
        data
    }

    // An escaping reference needs stable identity. Materialize just its
    // outer field, once, before binding it into a scope. Reading a native
    // struct or list twice would otherwise produce two unrelated handles.
    pub fn expose(&mut self, path: &str) {
        if self.root().is_some() {
            if !self.root().is_some_and(Leaf::stable_cells) {
                let leaf = self.materialize_field("");
                if !leaf.scalar() {
                    self.replace(Key::from(""), owned_cells(&leaf));
                }
            }
            return;
        }
        if path.is_empty() {
            self.replace(Key::from(""), self.materialize_field(""));
            return;
        }
        if let Some(slot) = self.fields.receiver(path) {
            let (key, leaf) = &self.fields[slot];
            if !leaf.scalar() && !leaf.stable_cells() {
                self.replace(key.clone(), owned_cells(leaf));
            }
        } else {
            self.normalize(path);
        }
    }

    pub(super) fn fork(&mut self, share_root: bool) {
        self.fork_fields(share_root, None);
    }

    pub(super) fn fork_fields(
        &mut self,
        share_root: bool,
        fields: Option<&super::bindings::Projection>,
    ) {
        if self.root().is_some() {
            return;
        }
        let mut roots = Vec::new();
        let selected = fields.map(|projection| projection.slots(self));
        let width = selected
            .as_ref()
            .map_or(self.fields.len(), |slots| slots.len());
        for i in 0..width {
            let slot = selected.as_ref().map_or(i, |slots| slots[i]);
            let (path, field) = &self.fields[slot];
            if field.reconstructs_object() {
                roots.push(Key::from(head(path)));
                continue;
            }
            if !share_root && (!path.contains('.') || fields.is_some_and(|p| !p.below(path))) {
                // Reading only the scalar/null leaf does not forward its
                // enclosing object. A read of an ancestor can do so.
                continue;
            }
            // A missing key is inert. An explicit null deletes that key
            // only when its receiver is merged with a different object.
            if !(0..self.rows).any(|r| field.null(r) && field.present_at(r)) {
                continue;
            }
            let Some((name, _)) = path.split_once('.') else {
                if !share_root {
                    continue;
                }
                // Top-level identity decides whether a join is a no-op.
                crate::compiled::census::Census::movement("nullable fork root", self.rows, 0);
                self.replace(Key::from(""), self.materialize_field(""));
                return;
            };
            if !roots.iter().any(|k: &Key| k.as_ref() == name) {
                roots.push(Key::from(name));
            }
        }
        for root in roots {
            self.retain_object(&root);
        }
    }

    // An output may forward a projected object, even through a conditional
    // or a second alias. Bind only actual objects. Scalar values and lists
    // do not need receiver identity for object merge.
    pub(super) fn retain_object(&mut self, path: &str) {
        if self.root().is_some() {
            return;
        }
        if self.fields.below(path) {
            self.normalize(head(path));
        } else if let Some(slot) = self.fields.receiver(path) {
            let (key, leaf) = &self.fields[slot];
            if leaf.reconstructs_object() {
                self.replace(key.clone(), owned_cells(leaf));
            }
        }
    }

    // Graph table outputs have value semantics even for two occurrences
    // of one shared object. Request isolation instead preserves aliases.
    pub(super) fn detached(value: &Leaf<'a>) -> Leaf<'a> {
        let leaf = Leaf::Any(
            (0..value.len())
                .map(|i| value.materialize(i).deep_clone())
                .collect(),
        );
        match value.presence(value.len()) {
            Some(bits) => masked(leaf, bits),
            None => leaf,
        }
    }

    pub(super) fn record_fields(&self) -> (Vec<Field<'a>>, Option<Vec<Field<'a>>>) {
        // Ordinary writers and lookup scatter already resolve overlaps.
        // Hand-built physical layouts can also declare a receiver beside
        // its descendants. Resolve those layers in insertion order before
        // a struct consumer sees them as independent paths.
        // The declaration, including its order, is a property of a layout.
        // The masks and live cells can change on each selection.
        thread_local! {
            static RECORD: layout::Site<RecordLayout> = layout::Site::default();
        }
        let layout =
            RECORD.with(|plan| plan.bind(&self.fields, || RecordLayout::bind(&self.fields)));
        if let RecordLayout::Layered(roots) = &*layout {
            let layers: HashMap<_, _> = roots.iter().map(|k| (k.clone(), Vec::new())).collect();
            let mut data = self.clone();
            let mut slots = data.slots();
            if data.order.is_some() {
                data.fields.retain(|(k, _)| !layers.contains_key(head(k)));
                data.fields.extend(slots.iter().filter_map(|(k, mask)| {
                    if !layers.contains_key(head(k)) {
                        return None;
                    }
                    let leaf = self.fields[self.fields.last_slot(k)?].1.clone();
                    Some((k.clone(), Leaf::masked(leaf, mask)))
                }));
            }
            let mut seen = HashMap::<Key, Vec<u64>>::default();
            for (key, mask) in &mut slots {
                if let Some((root, _)) = layers.get_key_value(head(key)) {
                    *key = root.clone();
                    let taken = seen
                        .entry(root.clone())
                        .or_insert_with(|| vec![0; mask.len()]);
                    for (active, used) in Rc::make_mut(mask).iter_mut().zip(taken) {
                        *active &= !*used;
                        *used |= *active;
                    }
                }
            }
            data.resolve_layers(layers);
            data.order = Some(slots);
            return data.record_fields();
        }
        let RecordLayout::Fields(names) = &*layout else {
            unreachable!()
        };
        let columns: Vec<_> = self
            .fields
            .iter()
            .zip(names)
            .map(|((_, leaf), name)| (name.clone(), leaf.clone(), exact(leaf)))
            .collect();
        let order = self.order.as_ref().map(|slots| {
            slots
                .iter()
                .filter_map(|(key, bits)| {
                    let (name, leaf, _) = &columns[self.fields.last_slot(key)?];
                    Some((name.clone(), leaf.clone(), bits.clone()))
                })
                .collect()
        });
        (columns, order)
    }
}

enum RecordLayout {
    Fields(smallvec::SmallVec<[Symbol; 4]>),
    Layered(Box<[Key]>),
}

impl RecordLayout {
    fn bind(fields: &layout::Fields<'_>) -> Self {
        layout::count("record layout fields bound", fields.len());
        if fields.iter().any(|(key, _)| key.contains('.')) {
            let affected = overlaps(fields.iter().map(|(key, _)| key.as_ref()), true);
            if !affected.is_empty() {
                return Self::Layered(
                    affected
                        .into_iter()
                        .map(|key| Key::from(head(key)))
                        .collect(),
                );
            }
        }
        Self::Fields(
            fields
                .iter()
                .map(|(key, _)| Symbol::from(key.as_ref()))
                .collect(),
        )
    }
}

fn owned_cells<'a>(leaf: &Leaf<'a>) -> Leaf<'a> {
    let values = Leaf::Any((0..leaf.len()).map(|row| leaf.materialize(row)).collect());
    match leaf.presence(leaf.len()) {
        Some(bits) => masked(values, bits),
        None => values,
    }
}

pub(super) fn contains_handles(leaf: &Leaf<'_>) -> bool {
    if leaf.scalar() {
        return false;
    }
    match leaf {
        Leaf::Masked(mask) => contains_handles(mask.parts().0),
        Leaf::Picked(pick) => contains_handles(pick.parts().0),
        Leaf::Records(records) => records
            .fields()
            .iter()
            .any(|(_, leaf, _)| contains_handles(leaf)),
        Leaf::List(list) => contains_handles(&list.child),
        Leaf::Input(input) => dynamic(input.column),
        // A sparse hit may select an explicit null or an absent slot in
        // an otherwise numeric column. Inspect its sources without asking
        // the enclosing record list for materialized cells.
        Leaf::Scattered(_) | Leaf::Stitched(_) | Leaf::Typed(_) => leaf.any_storage(dynamic),
        Leaf::Any(values) => values
            .iter()
            .any(|v| matches!(v, Variable::Object(_) | Variable::Array(_))),
        _ => true,
    }
}

fn dynamic(column: Column<'_>) -> bool {
    match column.values {
        Values::List { child, .. } | Values::Dict { values: child, .. } => dynamic(child.column()),
        Values::Struct { fields, .. } => fields.iter().any(|(_, col)| dynamic(*col)),
        Values::Any(items) => items
            .iter()
            .any(|v| matches!(v, Variable::Object(_) | Variable::Array(_))),
        _ => false,
    }
}

#[derive(Default)]
struct Copies {
    // Pin memo keys even when a temporary native container is consumed.
    // A missing result marks a back edge in the current traversal.
    shared: ahash::HashMap<*const (), (Variable, Option<Variable>)>,
    containers: usize,
    slots: usize,
}

impl Copies {
    fn clear(&mut self) {
        self.shared.clear();
        self.containers = 0;
        self.slots = 0;
    }
}

#[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
fn detach(value: &Variable, seen: &mut Copies, hidden: &[&str]) -> Variable {
    let ptr = match value {
        Variable::Object(o) => (Rc::strong_count(o) > 1).then(|| Rc::as_ptr(o).cast()),
        Variable::Array(a) => (Rc::strong_count(a) > 1).then(|| Rc::as_ptr(a).cast()),
        _ => return value.clone(),
    };
    if let Some(ptr) = ptr {
        if let Some((_, copy)) = seen.shared.get(&ptr) {
            return copy.clone().unwrap_or(Variable::Null);
        }
        seen.shared.insert(ptr, (value.clone(), None));
    }
    seen.containers += 1;
    let copy = match value {
        Variable::Object(object) => {
            let object = object.borrow();
            // Filter before descending. Host history may refer back to the
            // enclosing request or retain every previous version of it.
            let mut visible;
            let fields = if hidden.iter().any(|k| object.contains_key_str(k)) {
                visible = object.clone();
                for key in hidden {
                    visible.remove_str(key);
                }
                &visible
            } else {
                &*object
            };
            seen.slots += fields.len();
            Variable::from_object(fields.map_values(|v| detach(v, seen, hidden)))
        }
        Variable::Array(items) => {
            let items = items.borrow();
            seen.slots += items.len();
            Variable::from_array(items.iter().map(|v| detach(v, seen, hidden)).collect())
        }
        _ => unreachable!(),
    };
    if let Some(ptr) = ptr {
        seen.shared.get_mut(&ptr).unwrap().1 = Some(copy.clone());
    }
    copy
}

type Changes = ahash::HashMap<usize, Variable>;

fn ending_merge(parts: &[Variable]) -> Variable {
    if parts.len() < 2 {
        return merge::merge_ending(parts.iter());
    }
    let mut current = Variable::empty_object();
    let mut changes = Changes::default();
    for part in parts {
        let next = current.join_value(part);
        changed_children(&current, &next, &mut changes);
        current = if changes.is_empty() {
            next
        } else {
            let linked = relink(&next, &mut changes);
            changes.clear();
            linked
        };
    }
    current
}

#[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
fn changed_children(before: &Variable, after: &Variable, changes: &mut Changes) {
    let (Variable::Object(left), Variable::Object(right)) = (before, after) else {
        return;
    };
    if Rc::ptr_eq(left, right) {
        return;
    }
    let right = right.borrow();
    for (key, old) in left.borrow().iter() {
        let Variable::Object(original) = old else {
            continue;
        };
        let Some(new @ Variable::Object(updated)) = right.get_str(key) else {
            continue;
        };
        if !Rc::ptr_eq(original, updated) {
            changes.insert(Rc::as_ptr(original) as usize, new.clone());
            changed_children(old, new, changes);
        }
    }
}

#[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
fn relink(value: &Variable, changes: &mut Changes) -> Variable {
    match value {
        Variable::Object(o) => {
            let key = Rc::as_ptr(o) as usize;
            if let Some(updated) = changes.remove(&key) {
                // A back-reference in the patch sees the previous value.
                let result = relink(&updated, changes);
                changes.insert(key, updated);
                return result;
            }
            Variable::from_object(o.borrow().map_values(|v| relink(v, changes)))
        }
        Variable::Array(items) => {
            Variable::from_array(items.borrow().iter().map(|v| relink(v, changes)).collect())
        }
        _ => value.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ending_can_transfer_dense_values_but_must_distinguish_missing_and_null() {
        let values = [1_i64; 65];
        let dense = Leaf::input(Column::new(Values::I64(&values)), values.len());
        assert!(dense.dense_values());
        let output = Data::one("x".into(), dense.clone()).into_ending();
        assert!(output.fields[0].1.same(&dense));
        let sparse = Leaf::input(
            Column::with_validity(Values::I64(&values), &[u64::MAX, 0], 0),
            values.len(),
        );
        assert!(!sparse.dense_values());
        let empty = Leaf::Any(Rc::from([Variable::Null]));
        assert!(!empty.dense_values());
        let output = Data::one("x".into(), sparse).into_ending();
        assert_eq!(output.materialize_row(63).to_value(), json!({"x":1}));
        assert_eq!(output.materialize_row(64).to_value(), json!({}));
        assert!(Data::merge_field(None, &empty, Some(&[1])).present_at(0));
        assert!(!Data::field(None, &empty).present_at(0));
    }

    #[test]
    fn disjoint_projections_keep_local_order_nulls_gaps_and_shared_receivers() {
        let object = Variable::from(json!({"n": 5}));
        let leaf = Leaf::Any(Rc::from([object.clone(), object]));
        let mut first = Data::from_fields(
            2,
            vec![
                ("obj".into(), leaf.clone()),
                ("copy".into(), leaf),
                ("empty".into(), Leaf::nulls(2)),
            ],
        );
        first.order = Some(vec![
            ("empty".into(), Rc::from([1])),
            ("obj".into(), Rc::from([u64::MAX])),
            ("copy".into(), Rc::from([3])),
            ("empty".into(), Rc::from([2])),
        ]);
        let mut second = Data::one("obj".into(), Leaf::nulls(2));
        second.nulls = Some(Rc::from([1]));
        let groups: Vec<(Rc<[usize]>, _)> =
            vec![(Rc::from([1, 65]), first), (Rc::from([64, 3]), second)];
        let mut reference = Data::empty(67);
        for (at, part) in &groups {
            reference.scatter(at, part.clone());
        }
        let result = Data::projections(67, groups);
        for row in 0..67 {
            assert_eq!(
                result.materialize_row(row).to_string(),
                reference.materialize_row(row).to_string()
            );
        }
        assert_eq!(result.materialize_row(64), Variable::Null);
        assert_eq!(result.materialize_row(3).to_value(), json!({"obj":null}));
        assert!(!result.materialize_field("obj").present_at(66));
        let row = result.materialize_row(65);
        assert!(Rc::ptr_eq(
            &row.dot("obj").unwrap().as_object().unwrap(),
            &row.dot("copy").unwrap().as_object().unwrap(),
        ));
    }

    #[test]
    fn reconverging_updates_keep_unwritten_fields_and_sparse_rows() {
        let mut data = Data::one(
            "base".into(),
            Leaf::Any(Rc::from([
                json!(1).into(),
                json!(2).into(),
                json!(3).into(),
            ])),
        );
        let base = data.materialize_field("base");
        for i in 0..128 {
            let rows: Rc<[usize]> = Rc::from([i % 2]);
            let mut part = data.pick(&rows);
            part.write("written".into(), Leaf::Any(Rc::from([json!(i).into()])));
            data.scatter(&rows, part);
        }
        assert!(base.same(&data.materialize_field("base")));
        assert_eq!(
            data.materialize_row(0).to_value(),
            json!({"base":1,"written":126})
        );
        assert_eq!(
            data.materialize_row(1).to_value(),
            json!({"base":2,"written":127})
        );
        assert_eq!(data.materialize_row(2).to_value(), json!({"base":3}));
    }

    #[test]
    fn partitioned_member_stores_preserve_missing_fields_and_opaque_ancestors() {
        let path = Key::from("cart.items");
        let cart = Variable::from(json!({"id":3}));
        for opaque in [true, false] {
            let mut data = Data::empty(2);
            if opaque {
                let receivers = Leaf::Any(Rc::from([cart.clone(), json!({"id":4}).into()]));
                data.write("cart".into(), receivers.clone());
                data.write("alias".into(), receivers);
            }
            // Empty order information can be inherited from a projection.
            data.order = Some(data.slots());
            let mut parts = vec![];
            for row in [1, 0] {
                let rows: Rc<[usize]> = Rc::from([row]);
                let mut part = data.pick(&rows);
                let value = if row == 0 {
                    Leaf::Any(Rc::from([json!([]).into()]))
                } else {
                    absent(1)
                };
                part.write(path.clone(), value);
                parts.push((rows, part));
            }
            let result = data.weave_member(&path, parts);
            assert_eq!(
                result.materialize_row(0).to_value()["cart"]["items"],
                json!([])
            );
            assert!(!result.materialize_field(&path).present_at(1));
            if opaque {
                let row = result.materialize_row(0);
                assert!(Rc::ptr_eq(
                    &row.dot("cart").unwrap().as_object().unwrap(),
                    &row.dot("alias").unwrap().as_object().unwrap()
                ));
                assert_eq!(
                    result.materialize_row(1).to_value(),
                    json!({"cart":{"id":4},"alias":{"id":4}})
                );
            } else {
                assert_eq!(result.materialize_row(1).to_value(), json!({}));
            }
        }
    }

    #[test]
    fn receivers_keep_internal_aliases_but_not_external_ones() {
        let source = Variable::from(json!({"customer":{"items":[{"v":1}]}}));
        let item = source
            .dot("customer.items")
            .unwrap()
            .as_array()
            .unwrap()
            .borrow()[0]
            .clone();
        source.dot_insert("customer.favorite", item);
        let mut data = Data::whole(vec![source.clone(), source.clone()]).private();
        let frozen = data.snapshot();
        let selected: Rc<[usize]> = Rc::from([1]);
        let mut second = data.pick(&selected);
        second.write(
            "customer.favorite.v".into(),
            Leaf::Any(Rc::from([json!(4).into()])),
        );
        data.scatter(&selected, second);
        assert_eq!(source.to_value()["customer"]["items"][0]["v"], 1);
        assert_eq!(
            frozen.materialize_row(1).to_value()["customer"]["items"][0]["v"],
            1
        );
        assert_eq!(
            data.materialize_row(0).to_value()["customer"]["items"][0]["v"],
            1
        );
        assert_eq!(
            data.materialize_row(1).to_value()["customer"]["items"][0]["v"],
            4
        );
        let customer = data.materialize_field("customer");
        data.write("customer.favorite.copy".into(), customer);
        assert!(data
            .materialize_row(1)
            .dot("customer.favorite.copy.favorite.copy")
            .is_none());
    }

    #[test]
    fn sparse_assignment_and_patch_have_distinct_null_rules() {
        let mut data = Data::one(
            "k".into(),
            Leaf::Any(Rc::from([json!(1).into(), json!(2).into()])),
        );
        let before = data.clone();
        data.scatter(&Rc::from([]), Data::empty(0));
        assert!(data
            .materialize_field("k")
            .same(&before.materialize_field("k")));
        data.scatter(&Rc::from([1]), Data::one("z".into(), Leaf::nulls(1)));
        assert_eq!(data.materialize_row(0).to_value(), json!({"k":1}));
        assert_eq!(data.materialize_row(1).to_value(), json!({"z":null}));
        assert_eq!(
            before.patch(&data).materialize_row(1).to_value(),
            json!({"k":2})
        );
        let reduced = Data::join(&[data], true);
        assert_eq!(reduced.materialize_row(0).to_value(), json!({"k":1}));
        assert_eq!(reduced.materialize_row(1).to_value(), json!({}));
    }

    #[test]
    fn layered_inputs_keep_declaration_order_across_disjoint_conflicts() {
        let base = [Variable::from(json!({"a": 0}))];
        for extra in [0, 32] {
            let cold: Vec<_> = (0..extra).map(|i| format!("wide.k{i}")).collect();
            let mut columns = Columns::new(1)
                .column("p.first", Column::new(Values::I64(&[1])))
                .column("n", Column::new(Values::I64(&[2])))
                .column("q", Column::new(Values::Any(&base)))
                .column("p", Column::new(Values::Any(&base)))
                .column("p.last", Column::new(Values::I64(&[3])))
                .column("q.a", Column::new(Values::I64(&[4])))
                .column("n", Column::new(Values::I64(&[5])));
            for key in &cold {
                columns = columns.column(key, Column::new(Values::I64(&[6])));
            }
            let data = Data::input(&columns);
            let keys: Vec<_> = data
                .fields
                .iter()
                .take(3)
                .map(|(k, _)| k.as_ref())
                .collect();
            assert_eq!(keys, ["p", "n", "q"]);
            assert_eq!(data.fields.len(), 3 + extra);
            let result = data.materialize_row(0).to_value();
            assert_eq!(result["p"], json!({"a": 0, "last": 3}));
            assert_eq!(result["q"], json!({"a": 4}));
            assert_eq!(result["n"], 5);
        }
    }

    #[test]
    fn a_native_projection_can_escape_and_be_reassigned() {
        let columns = Columns::new(2)
            .column("group.a", Column::new(Values::I64(&[4, 6])))
            .column("unrelated", Column::new(Values::I64(&[7, 8])));
        let mut data = Data::input(&columns).private();
        let unchanged = data.materialize_field("unrelated");
        data.expose("group");
        data.write("alias".into(), data.materialize_field("group"));
        data.write("group.b".into(), Leaf::nulls(2));
        assert_eq!(
            data.materialize_field("alias").materialize(1).to_value(),
            json!({"a":6,"b":null})
        );
        data.write(
            "group".into(),
            Leaf::Any(Rc::from([
                Variable::empty_object(),
                Variable::empty_object(),
            ])),
        );
        assert_eq!(
            data.materialize_field("alias.a").materialize(0).to_value(),
            4
        );
        assert!(unchanged.same(&data.materialize_field("unrelated")));
    }

    #[test]
    fn record_export_shares_names_without_reusing_values_or_order_masks() {
        layout::record();
        for (position, value) in [(1, 5), (4, 9), (1, 7)] {
            let mut fields: Vec<_> = ["a", "b", "c", "d", "e"]
                .into_iter()
                .map(|key| (Key::from(key), Leaf::nulls(2)))
                .collect();
            let key = Key::from("long_name_that_cannot_be_inlined.value");
            let leaf = Leaf::Any(vec![Variable::Null, json!(value).into()].into());
            fields.insert(position, (key.clone(), leaf));
            let mut data = Data::from_fields(2, fields);
            data.order = Some(vec![(key.clone(), Rc::from([2]))]);
            let (columns, order) = data.record_fields();
            assert_eq!(columns[position].0.as_str(), key.as_ref());
            assert_eq!(columns[position].1.materialize(1).to_value(), value);
            let order = order.unwrap();
            assert_eq!(order[0].1.materialize(1).to_value(), value);
            assert_eq!(order[0].2.as_ref(), &[2]);
        }
        assert_eq!(
            layout::counts()
                .iter()
                .filter(|e| **e == ("record layout fields bound", 6))
                .count(),
            2
        );
    }

    #[test]
    fn sparse_order_survives_delete_reinsert_selection_and_concatenation() {
        use crate::compiled::leaf::{Json, Records};
        let mut data = Data::empty(2);
        let mut write = |name: &str, value: i64, mask: u64| {
            let values = vec![Variable::from(json!(value)); 2];
            data.write(name.into(), masked(Leaf::Any(values.into()), vec![mask]));
        };
        write("a", 1, 1);
        write("b", 2, 3);
        write("a", 3, 3);
        write("c", 4, 3);
        write("a", 5, 2);
        write("a", 6, 3);
        let (fields, order) = data.record_fields();
        let records = Records::new(2, vec![0, 1, 2], vec![3], fields, None).with_order(order);
        let first = r#"[{"b":2,"c":4,"a":6}]"#;
        let second = r#"[{"b":2,"a":6,"c":4}]"#;
        let render = |v| serde_json::to_string(&v).unwrap();
        assert_eq!(render(records.materialize(0)), first);
        assert_eq!(render(records.materialize(1)), second);
        assert_eq!(records.fields().len(), 3);
        let selected = records.pick(&[1, 0]).unwrap();
        let spread = selected.spread(&[0, 2], 3).unwrap();
        let masked = Leaf::masked(Leaf::Records(Rc::new(spread)), &Rc::from([4]));
        assert_eq!(masked.materialize(0), Variable::Null);
        assert_eq!(render(masked.materialize(2)), first);
        let parts = [
            Leaf::Records(Rc::new(records)),
            Leaf::Records(Rc::new(selected)),
        ];
        let positions: Rc<[(usize, usize)]> = Rc::from([(0, 0), (0, 1), (1, 0), (1, 1)]);
        let output = Records::concatenate(&parts, &positions).unwrap();
        for (row, want) in [first, second, second, first].into_iter().enumerate() {
            assert_eq!(render(output.materialize(row)), want);
            let mut bytes = Vec::new();
            Json::of(&output).write(row, &mut bytes);
            assert_eq!(bytes.as_slice(), want.as_bytes());
        }
    }
}
