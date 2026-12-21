//! A row domain of physically independent fields. The empty path denotes a
//! scalar or an already materialized receiver. Structural presence is separate
//! from value validity: a null result may still occupy its place in a record.
use super::domain::{ListReturn, Tracking};
use super::effects::{Retention, Storage};
use super::{layout, Key};
use crate::compiled::core::list::Positions;
use crate::compiled::leaf::{
    Bits, Field, FieldLayers, Group, Leaf, NativeRows, Occurrences, OrderedRows, Picked, RowShapes,
    Shape,
};
use crate::compiled::merge::{self, Merge};
use ahash::{HashMap, HashSet};
use std::rc::Rc;
use zen_expression::lane::{Column, Columns, LaneRunner, Values};
use zen_expression::Variable;
use zen_types::path::DotPath;
use zen_types::symbol::Symbol;

mod field;
mod publication;

pub(super) use field::{MergeResult, Opened};

type Mask = Rc<[u64]>;
type Order = Vec<(Key, Mask)>;
type Locations = Rc<[(usize, usize)]>;

// A projection joins records into an initially empty scope. An unaligned
// execution wave publishes completed values, with null at skipped positions.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Disjoint {
    Projection,
    Wave,
}

// Binding a partial return is independent of the fields it carries.
// Repeat consumers share both the residual selection and its inverse.
pub(super) struct Scatter {
    pub at: Rc<[usize]>,
    locations: Locations,
}

impl Scatter {
    pub fn new(rows: usize, at: Rc<[usize]>) -> Self {
        Self {
            locations: Self::locations(rows, &at),
            at,
        }
    }

    fn locations(rows: usize, at: &[usize]) -> Locations {
        let mut locations: Vec<_> = (0..rows).map(|row| (0, row)).collect();
        for (i, &row) in at.iter().enumerate() {
            locations[row] = (1, i);
        }
        locations.into()
    }

    pub fn apply<'a>(&self, base: &mut Data<'a>, part: Data<'a>) {
        debug_assert_eq!(part.rows, self.at.len());
        debug_assert_eq!(base.rows, self.locations.len());
        base.scatter_bound(&self.at, part, Some(self.locations.clone()));
    }
}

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

// An offset projection must never become a receiver register. A different
// issue can consume or expose the real value of the very same import.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemberUse {
    Value,
    Length,
}

// A materialized Lane operand may expose its children even on the first
// read. Ordinary snapshots still reconstruct the stored version.
#[derive(Clone, Copy)]
pub(super) enum RowAccess<'s> {
    Stored,
    Lane(&'s LaneRunner),
}

impl RowAccess<'_> {
    fn field(self, leaf: &Leaf<'_>, row: usize) -> Variable {
        match self {
            Self::Lane(runner) if leaf.can_lend() => {
                leaf.lane_value(runner.packed_owner(), row, None)
            }
            _ => leaf.materialize(row),
        }
    }
}

// A selector binds just one path. Keep short projections inline.
type RecordFields = smallvec::SmallVec<[(usize, Key); 4]>;
pub(super) type SelectedPath = Read<RecordFields>;

pub(super) struct ReceiverFields {
    key: Key,
    slots: RecordFields,
}

// Only genuine ancestor conflicts need ordered edits. Resolve suffixes
// once, treating an exact replacement separately from a descendant.
pub(super) struct ReceiverEdits {
    pub(super) root: Key,
    steps: Box<[(usize, Option<Key>)]>,
}

impl ReceiverEdits {
    pub(super) fn link<'s>(root: Key, fields: impl Iterator<Item = (usize, &'s str)>) -> Self {
        let steps = fields
            .map(|(slot, key)| (slot, DotPath::tail(key, &root).map(Key::from)))
            .collect();
        Self { root, steps }
    }

    pub(super) fn slots(&self) -> impl Iterator<Item = usize> + '_ {
        self.steps.iter().map(|(slot, _)| *slot)
    }

    // Each competing path owns its replacement shells, but untouched
    // children (including arrays shared by another input column) retain
    // their identity. An existing non-object blocks the entire edit.
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn insert(receiver: &mut Variable, path: &str, value: Variable) -> bool {
        let Variable::Object(object) = receiver else {
            return false;
        };
        let (part, tail) = path
            .split_once('.')
            .map_or((path, None), |(a, b)| (a, Some(b)));
        let part = DotPath::unescape(part);
        let value = if let Some(tail) = tail {
            let mut child = merge::member(&object.borrow(), &part)
                .cloned()
                .unwrap_or_else(Variable::empty_object);
            if !Self::insert(&mut child, tail, value) {
                return false;
            }
            child
        } else {
            value
        };
        // A blocked descendant must leave the original shell alone.
        // Only detach an irregular prefix once this write will commit.
        let repaired = merge::repaired(&object.borrow());
        if let Some(map) = repaired {
            *object = Rc::new(std::cell::RefCell::new(map));
        }
        merge::write_member(Rc::make_mut(object).get_mut(), &part, value);
        true
    }

    pub(super) fn apply<'s, 'a: 's>(
        &self,
        rows: usize,
        field: impl Fn(usize) -> &'s Leaf<'a>,
    ) -> Leaf<'a> {
        let mut present = vec![0; rows.div_ceil(64)];
        let values = (0..rows)
            .map(|row| {
                // A later full replacement hides all preceding payloads.
                // Their first-live insertion rank is still kept separately.
                let start = self
                    .steps
                    .iter()
                    .rposition(|(slot, path)| path.is_none() && field(*slot).present_at(row))
                    .unwrap_or(0);
                let mut current: Option<Variable> = None;
                for (slot, path) in &self.steps[start..] {
                    let leaf = field(*slot);
                    if !leaf.present_at(row) {
                        continue;
                    }
                    Bits::on(&mut present, row);
                    let value = leaf.materialize(row);
                    if let Some(path) = path {
                        Self::insert(
                            current.get_or_insert_with(Variable::empty_object),
                            path,
                            value,
                        );
                    } else {
                        current = Some(value);
                    }
                }
                current.unwrap_or(Variable::Null)
            })
            .collect();
        masked(Leaf::Any(values), present)
    }
}

impl Storage {
    // A native primitive has no identity. An Any buffer already contains
    // the stable handles, including when indexed through a dictionary.
    fn builds_items(mut child: Column<'_>) -> bool {
        while let Values::Dict { values, .. } = child.values {
            child = values.column();
        }
        matches!(child.values, Values::Struct { .. } | Values::List { .. })
    }

    // Existing dynamic handles and packed item receivers already provide
    // identity. A primitive list has no mutable item to stabilize.
    pub(super) fn required(self, leaf: &Leaf<'_>) -> bool {
        match self {
            Self::Borrowed | Self::Projected => false,
            Self::Operand => {
                // A dense point/return issue can borrow a disjoint list
                // directory. Kernel::adapt owns the fallback cells when
                // the actual issue is sparse or has a live receiver.
                !matches!(leaf, Leaf::List(_) | Leaf::Records(_))
                    && leaf.joined_lists().is_none()
                    && leaf.reconstructs_at("")
            }
            Self::Shared => leaf.reconstructs_at(""),
            Self::Items => match leaf.base() {
                Some(Leaf::Input(input)) => input
                    .column
                    .items()
                    .map_or_else(|| leaf.reconstructs_at(""), Self::builds_items),
                _ => leaf.reconstructs_at(""),
            },
            Self::Point => match leaf.list_base() {
                Some(Leaf::Records(_)) => false,
                Some(Leaf::Input(input)) if input.origin().is_some() => false,
                Some(Leaf::List(list)) => list.child.reconstructs_at(""),
                Some(Leaf::Input(input)) => input
                    .column
                    .items()
                    .map_or_else(|| leaf.reconstructs_object(), Self::builds_items),
                _ => leaf.reconstructs_at(""),
            },
        }
    }

    pub(super) fn bind<'a>(self, value: Leaf<'a>, owner: Option<&Rc<()>>) -> Leaf<'a> {
        if !self.required(&value) {
            return value;
        }
        if self == Self::Point && value.native_receivers().is_some() {
            return value;
        }
        // A point read may have run in another block, branch or callee.
        // Promotion borrows its live descendants from this runner alone.
        if let Some(owner) = owner.filter(|owner| value.any_records(|r| r.escaped(owner))) {
            let cells = Leaf::Any(value.lane_rows(owner, None).into());
            crate::compiled::census::Census::domain("packed receivers promoted", value.len(), 0);
            return match value.presence(value.len()) {
                Some(bits) => masked(cells, bits),
                None => cells,
            };
        }
        owned_cells(&value)
    }
}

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

// An ordered table or call can consume the wave's field vector. A
// staged member still needs its original coordinates and receiver for
// the subsequent commit. Read-only instructions need neither a copy nor
// a replacement record.
pub(super) enum WaveInput<'s, 'a> {
    Staged(&'s Data<'a>),
    Last(&'s mut Data<'a>),
}

impl<'a> WaveInput<'_, 'a> {
    pub(super) fn read(&self) -> &Data<'a> {
        match self {
            Self::Staged(data) => data,
            Self::Last(data) => data,
        }
    }

    pub(super) fn into_data(self) -> Data<'a> {
        match self {
            Self::Staged(data) => data.clone(),
            Self::Last(data) => {
                let rows = data.rows;
                std::mem::replace(data, Data::empty(rows))
            }
        }
    }
}

// An immutable record version, including the unselected half of a sparse
// receiver return. Keep fields, insertion masks and presence until a
// consumer actually asks for a shell. Only fields with stored containers
// can require isolation when this version is published.
#[derive(Debug)]
pub(crate) struct Object<'a> {
    data: Data<'a>,
    mutable: std::cell::OnceCell<Vec<usize>>,
    fixed_handles: std::cell::OnceCell<bool>,
    plain: std::cell::OnceCell<bool>,
    members: std::cell::RefCell<HashMap<Key, (Data<'a>, Vec<u64>)>>,
    independent: std::cell::OnceCell<bool>,
    group: std::cell::OnceCell<Group<'a>>,
    row_layout: std::cell::OnceCell<Option<Box<ObjectRows>>>,
    dense: std::cell::OnceCell<Vec<Variable>>,
}

// Split insertion ranks can refer to a field more than once, with
// disjoint masks. Resolve those ordinals once, without gathering the
// values or reading any other row's presence for a point conversion.
#[derive(Debug)]
struct ObjectRows {
    shapes: RowShapes,
    ranked: Box<[usize]>,
}

impl ObjectRows {
    fn bind(data: &Data<'_>) -> Option<Box<Self>> {
        let fields = &data.fields;
        let (shapes, ranked) = match &data.order {
            Some(order) => {
                let shapes = RowShapes::bind(order.len(), |i| order[i].0.as_ref(), || false)?;
                let ranked = order
                    .iter()
                    .enumerate()
                    .map(|(i, (key, _))| data.ranked_slot(i, key))
                    .collect::<Option<Box<[_]>>>()?;
                (shapes, ranked)
            }
            None => {
                let shapes = RowShapes::bind(
                    fields.len(),
                    |i| fields[i].0.as_ref(),
                    || {
                        fields.iter().all(|(_, leaf)| {
                            matches!(
                                leaf,
                                Leaf::Any(_) | Leaf::Typed(_) | Leaf::Joined(_) | Leaf::Object(_)
                            )
                        })
                    },
                )?;
                (shapes, Box::default())
            }
        };
        crate::compiled::census::Census::domain(
            "structural row slots bound",
            data.order.as_ref().map_or(fields.len(), Vec::len),
            0,
        );
        Some(Box::new(Self { shapes, ranked }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ObjectSlot {
    Stored(usize),
    Missing,
}

impl<'a> Object<'a> {
    fn presence(data: &Data<'_>) -> Vec<u64> {
        let rows = data.rows;
        let mut present = vec![0; rows.div_ceil(64)];
        for (_, value) in &data.fields {
            match value.presence(rows) {
                Some(bits) => Bits::or(&mut present, &bits),
                None => return Bits::ones(rows),
            }
        }
        present
    }

    fn structural(data: Data<'a>) -> Leaf<'a> {
        let present = Self::presence(&data);
        masked(Self::record(data), present)
    }

    // The caller supplies presence separately. A named result or Lane
    // local can be an object even when every selected field is absent.
    pub(crate) fn record(mut data: Data<'a>) -> Leaf<'a> {
        let nulls = data.nulls.take();
        crate::compiled::census::Census::domain("structural receiver fields", data.fields.len(), 0);
        let record = Leaf::Object(Rc::new(Self {
            data,
            mutable: Default::default(),
            fixed_handles: Default::default(),
            plain: Default::default(),
            members: Default::default(),
            independent: Default::default(),
            group: Default::default(),
            row_layout: Default::default(),
            dense: Default::default(),
        }));
        // A nullable record can occupy its key even on a null row. Keep
        // the row value separate from structural presence, as in aggregate.
        if let Some(nulls) = nulls {
            let mut live = Bits::ones(record.len());
            for (bits, null) in live.iter_mut().zip(nulls.iter()) {
                *bits &= !*null;
            }
            Leaf::nullable_record(record, live.into())
        } else {
            record
        }
    }

    pub(crate) fn rows(&self) -> usize {
        self.data.rows
    }

    pub(crate) fn fields(&self) -> impl Iterator<Item = &(Key, Leaf<'a>)> {
        self.data.fields.iter()
    }

    // A missing exact name is a guaranteed null only if no other
    // declaration can supply it when the receiver is assembled.
    pub(crate) fn projected_slot(&self, path: &str) -> Option<ObjectSlot> {
        let fields = &self.data.fields;
        let slot = fields.first_slot(path);
        if path.is_empty()
            || fields.last_slot(path) != slot
            || fields.below(path)
            || fields.ancestor(path, true).is_some()
        {
            return None;
        }
        Some(slot.map_or(ObjectSlot::Missing, ObjectSlot::Stored))
    }

    pub(crate) fn field_at(&self, slot: usize) -> &Leaf<'a> {
        &self.data.fields[slot].1
    }

    pub(in crate::compiled) fn receiver_slots(&self) -> &[usize] {
        // A sparse call can select just one row of this shell. Index
        // possible receiver fields by storage without reading other rows.
        self.mutable.get_or_init(|| {
            self.data
                .fields
                .iter()
                .enumerate()
                .filter_map(|(i, (_, value))| value.receiver_storage().then_some(i))
                .collect()
        })
    }

    pub(in crate::compiled) fn receivers(&self) -> impl Iterator<Item = &Leaf<'a>> {
        self.receiver_slots().iter().map(move |&i| self.field_at(i))
    }

    pub(crate) fn plain_lists(&self) -> bool {
        *self
            .plain
            .get_or_init(|| self.fields().any(|(_, field)| field.plain_lists()))
    }

    pub(crate) fn project_rows(&self, rows: &Positions, occurrences: &Occurrences) -> Data<'a> {
        self.data.select_as(rows, occurrences)
    }

    pub(super) fn snapshot(&self) -> &Data<'a> {
        &self.data
    }

    // The declared-date boundary acts on fields of a record. Keep
    // current masks and order, replacing only fields that actually change.
    pub(crate) fn map_fields(&self, mut map: impl FnMut(Leaf<'a>) -> Leaf<'a>) -> Option<Leaf<'a>> {
        let mut changed = None;
        for (slot, (_, field)) in self.data.fields.iter().enumerate() {
            let value = map(field.clone());
            if !value.same(field) {
                let data = changed.get_or_insert_with(|| self.data.clone());
                *data.fields.leaf_mut(slot) = value;
            }
        }
        changed.map(Self::record)
    }

    // Only disjoint declarations describe a set of independent members.
    // A layered shell must apply its writes in order at the selected row.
    fn independent_fields(&self) -> Option<&Data<'a>> {
        let independent = self
            .independent
            .get_or_init(|| self.data.root().is_none() && self.data.fields.record_layout());
        independent.then_some(&self.data)
    }

    pub(crate) fn comparison_group(&self) -> Option<&Group<'a>> {
        self.independent_fields().map(|_| self.group())
    }

    // The list writer and a standalone object use the same escaped
    // member names, present masks and first-live insertion ranks.
    pub(crate) fn group(&self) -> &Group<'a> {
        self.group.get_or_init(|| {
            let (fields, order) = self.data.record_fields();
            let slots = order.as_ref().unwrap_or(&fields);
            crate::compiled::census::Census::domain("record key ranks", slots.len(), 0);
            Group::new(slots)
        })
    }

    pub(crate) fn stored_member(&self, path: &str, usage: MemberUse) -> Option<Leaf<'a>> {
        if let Some(slot) = self.data.fields.last_slot(path) {
            return Some(self.data.fields[slot].1.clone());
        }
        // Inherited and shadowing history versions can be nested. Cross
        // immutable shells only. Opaque/native receiver lookup must retain
        // the decoded member rule (last live duplicate, not first label).
        let slot = self.data.fields.ancestor(path, false)?;
        let (prefix, leaf) = &self.data.fields[slot];
        leaf.route_member(DotPath::tail(path, prefix)?, usage)
    }

    // Follow only a stored field or a true ancestor. A virtual subrecord
    // still needs its ordinary record-presence and insertion rules.
    pub(crate) fn member_source<'s>(&self, path: &'s str) -> Option<(&Leaf<'a>, &'s str)> {
        match self.data.direct::<()>(path)? {
            Read::Field(slot) => Some((&self.data.fields[slot].1, "")),
            Read::Member(slot, offset) => Some((&self.data.fields[slot].1, &path[offset..])),
            _ => None,
        }
    }

    // An implicit object such as box in box.items needs a presence
    // mask and its member directory, even if no row shell is requested.
    pub(crate) fn subrecord(&self, path: &str) -> Option<Leaf<'a>> {
        let fields: RecordFields = self.data.descendants(path)?;
        Some(Self::structural(self.data.record_view(path, &fields)))
    }

    pub(crate) fn materialize(&self, row: usize) -> Variable {
        self.materialize_with(row, |field| field.materialize(row))
    }

    pub(crate) fn materialize_with(
        &self,
        row: usize,
        mut read: impl FnMut(&Leaf<'a>) -> Variable,
    ) -> Variable {
        crate::compiled::census::Census::domain("structural receiver materialized", 1, 0);
        if self.rows() > 1 && row < self.rows() {
            if let Some(rows) = self.row_layout.get_or_init(|| ObjectRows::bind(&self.data)) {
                crate::compiled::census::Census::domain("record row materialized", 1, 0);
                let fields = &self.data.fields;
                return match &self.data.order {
                    Some(order) => rows.shapes.object(
                        |i| order[i].0.as_ref(),
                        |i| Bits::get(&order[i].1, row),
                        |i| read(&fields[rows.ranked[i]].1),
                    ),
                    None => rows.shapes.object(
                        |i| fields[i].0.as_ref(),
                        |i| fields[i].1.present_at(row),
                        |i| read(&fields[i].1),
                    ),
                };
            }
        }
        self.data.row_with(row, read)
    }

    // A structural parent can lend the same item as a separate member
    // read. Only rebuild rows with live handles, retaining their first
    // insertion ranks and the original masks of all other fields.
    pub(crate) fn with_live_members(
        &self,
        row: usize,
        mut read: impl FnMut(&Leaf<'a>) -> Option<Variable>,
        mut unchanged: impl FnMut(&Leaf<'a>) -> Variable,
    ) -> Option<Variable> {
        // Split ranks can visit fields out of physical order. The
        // immutable slot itself identifies each receiver without a gather.
        let mut changed = HashMap::default();
        for (_, field) in self.fields() {
            if field.present_at(row) {
                if let Some(value) = read(field) {
                    changed.insert(std::ptr::from_ref(field), value);
                }
            }
        }
        if changed.is_empty() {
            return None;
        }
        crate::compiled::census::Census::domain("native parents with live members", 1, 0);
        Some(self.data.row_with(row, |field| {
            changed
                .get(&std::ptr::from_ref(field))
                .cloned()
                .unwrap_or_else(|| unchanged(field))
        }))
    }

    pub(crate) fn dense(&self) -> &[Variable] {
        // Only a dense column consumer reads this cache. Picks, direct row
        // reads and frozen views reconstruct their own object shell.
        self.dense
            .get_or_init(|| (0..self.rows()).map(|row| self.materialize(row)).collect())
    }

    // The physical source of a stitched cell depends on the selected row.
    // Exact and ancestor paths use Fields' index (inline up to four fields).
    // Bind a requested subrecord once per immutable source. Only presence
    // depends on the current row and the cached views never retain shells.
    fn select<T>(
        &self,
        row: usize,
        path: &str,
        member: impl FnOnce(&Leaf<'a>, &str) -> T,
        object: impl FnOnce(&Data<'a>) -> T,
    ) -> Option<T> {
        match self.data.direct::<()>(path) {
            Some(Read::Field(slot)) => {
                let field = &self.data.fields[slot].1;
                return field.present_at(row).then(|| member(field, ""));
            }
            Some(Read::Member(slot, offset)) => {
                return Some(member(&self.data.fields[slot].1, &path[offset..]));
            }
            Some(Read::Whole) => return Some(object(&self.data)),
            _ => {}
        }
        let mut members = self.members.borrow_mut();
        if !members.contains_key(path) {
            let fields: RecordFields = self.data.descendants(path)?;
            let view = self.data.record_view(path, &fields);
            let present = Self::presence(&view);
            members.insert(path.into(), (view, present));
        }
        let (view, present) = &members[path];
        Bits::get(present, row).then(|| object(view))
    }

    pub(crate) fn shape(&self, row: usize, path: &str) -> Shape {
        self.select(
            row,
            path,
            |field, tail| field.read().member(row, tail),
            |_| Shape::Object,
        )
        .unwrap_or(Shape::Null)
    }

    fn field_value(field: &Leaf<'a>, row: usize, tail: &str) -> Option<Variable> {
        if tail.is_empty() {
            Some(field.materialize(row))
        } else {
            field.materialize_member_at(row, tail)
        }
    }

    pub(crate) fn member(&self, row: usize, path: &str) -> Option<Variable> {
        self.select(
            row,
            path,
            |field, tail| Self::field_value(field, row, tail),
            |view| Some(view.materialize_row(row)),
        )
        .flatten()
    }

    fn lookup(
        &self,
        row: usize,
        key: &str,
        field: Option<&str>,
        member: impl FnOnce(&Leaf<'a>, &str) -> Option<Variable>,
        object: impl FnOnce(&Data<'a>) -> Option<Variable>,
    ) -> Variable {
        let key = DotPath::escape(key);
        let joined;
        let path: &str = if let Some(field) = field {
            let suffix = DotPath::escape(field);
            // A dynamic key is one literal segment, including dots,
            // slashes and empty names. Only the statically proven next
            // field can be read without exposing the record.
            if let Some(slot) = self.data.fields.last_slot(&key) {
                return member(&self.data.fields[slot].1, &suffix).unwrap_or(Variable::Null);
            }
            joined = format!("{key}.{suffix}");
            &joined
        } else {
            &key
        };
        self.select(row, path, member, object)
            .flatten()
            .unwrap_or(Variable::Null)
    }
}

// The record and its member directory remain immutable. Consult the
// current owner only on a value lookup, never for keys or null probes.
pub(super) struct LiveRecord<'s, 'a> {
    record: &'s Object<'a>,
    pick: Option<&'s Picked<'a>>,
    owner: Rc<()>,
}

impl<'s, 'a> LiveRecord<'s, 'a> {
    pub(super) fn bind(leaf: &'s Leaf<'a>, runner: &LaneRunner) -> Option<Self> {
        let (base, pick) = match leaf {
            Leaf::Picked(pick) => (pick.parts().0, Some(pick.as_ref())),
            _ => (leaf, None),
        };
        let Leaf::Object(record) = base else {
            return None;
        };
        Some(Self {
            record,
            pick,
            owner: runner.packed_owner().clone(),
        })
    }

    fn at(&self, row: usize) -> usize {
        self.pick.map_or(row, |pick| pick.parts().1.at(row))
    }

    fn value(&self, row: usize, field: &Leaf<'a>, suffix: &str) -> Option<Variable> {
        let at = self.at(row);
        if !field.can_lend() {
            return Object::field_value(field, at, suffix);
        }
        let parent = self.pick.map(|pick| (pick, row));
        if suffix.is_empty() {
            return Some(field.lane_value(&self.owner, at, parent));
        }
        let reached = field.borrow_rows(&Rc::from([at]));
        let member = Data::materialize_member(&reached, suffix);
        Some(member.lane_value(&self.owner, 0, parent))
    }
}

impl zen_expression::lane::RecordView for LiveRecord<'_, '_> {
    fn member(&self, row: usize, key: &str, field: Option<&str>) -> Variable {
        self.record.lookup(
            self.at(row),
            key,
            field,
            |leaf, tail| self.value(row, leaf, tail),
            // Read the selected subrecord directly. The parent selection
            // still owns every list the subrecord may expose.
            |view| {
                let at = self.at(row);
                let parent = self.pick.map(|pick| (pick, row));
                Some(view.row_with(at, |field| field.lane_value(&self.owner, at, parent)))
            },
        )
    }

    fn member_is_null(&self, row: usize, key: &str) -> bool {
        self.record.shape(self.at(row), &DotPath::escape(key)) == Shape::Null
    }

    fn keys(&self, row: usize) -> Vec<Variable> {
        self.record.group().keys(self.at(row))
    }
}

impl zen_expression::lane::RecordView for Object<'_> {
    fn member(&self, row: usize, key: &str, field: Option<&str>) -> Variable {
        self.lookup(
            row,
            key,
            field,
            |leaf, tail| Self::field_value(leaf, row, tail),
            |view| Some(view.materialize_row(row)),
        )
    }

    fn member_is_null(&self, row: usize, key: &str) -> bool {
        self.shape(row, &DotPath::escape(key)) == Shape::Null
    }

    fn keys(&self, row: usize) -> Vec<Variable> {
        self.group().keys(row)
    }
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
    leaf.field_presence()
        .unwrap_or_else(|| Bits::ones(leaf.len()).into())
}

// Each successful collect fragment installs these destinations in order,
// including absent cells. A short name can be copied directly into the
// output Symbol. Longer names need a worker-local shared allocation.
#[derive(Clone, Copy)]
pub(super) struct IndependentFields {
    inline: bool,
}

impl IndependentFields {
    pub(super) fn link<'s>(mut names: impl Iterator<Item = &'s str> + Clone) -> Option<Self> {
        if names.clone().any(str::is_empty) || !overlaps(names.clone(), true).is_empty() {
            return None;
        }
        Some(Self {
            inline: names.all(|name| name.len() <= Symbol::inline_capacity()),
        })
    }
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

impl ListReturn<'_, '_> {
    pub(super) fn install(self) {
        let (parent, slot, packed, defaulted) = self.into_parts();
        crate::compiled::census::Census::domain("packed list return", packed.len(), 0);
        if defaulted {
            // Reuse the insertion masks for new occurrences, without
            // comparing either the old list or its already merged items.
            parent.replace_at(parent.fields[slot].0.clone(), packed.clone(), Some(slot));
        } else {
            *parent.fields.leaf_mut(slot) = packed.clone();
        }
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
        for (root, group) in &layers {
            let edits = ReceiverEdits::link(
                root.clone(),
                group
                    .iter()
                    .map(|&slot| (slot, self.fields[slot].0.as_ref())),
            );
            let value = edits.apply(self.rows, |slot| &self.fields[slot].1);
            self.fields[group[0]] = (root.clone(), value);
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
    fn ranked_slot(&self, rank: usize, key: &str) -> Option<usize> {
        match self.fields.get(rank) {
            Some(field) if field.0.as_ref() == key => Some(rank),
            _ => self.fields.last_slot(key),
        }
    }

    fn ranked(&self, rank: usize, key: &str) -> Option<&(Key, Leaf<'a>)> {
        self.ranked_slot(rank, key).map(|slot| &self.fields[slot])
    }

    pub fn materialize_row(&self, row: usize) -> Variable {
        self.read_row(row, RowAccess::Stored)
    }

    fn read_row(&self, row: usize, access: RowAccess<'_>) -> Variable {
        self.row_with(row, |leaf| access.field(leaf, row))
    }

    // Only a layered scope can supply a dollar receiver to Lane. A
    // record property is part of the base, never an injected local.
    pub(super) fn has_dollar_local(&self) -> bool {
        self.fields.root().is_some() && self.fields.first_slot("$").is_some()
    }

    // An explicit base owns $root. Named locals shadow its members for
    // lexical loads only. A shredded record uses its actual insertion ranks.
    pub(super) fn lane_scope(&self, row: usize, access: RowAccess<'_>) -> zen_expression::Scope {
        if let Some(base) = self.root() {
            let mut scope = zen_expression::Scope::new(access.field(base, row));
            for (key, field) in &self.fields {
                if !key.is_empty() && field.present_at(row) {
                    scope.set_local(key.as_ref().into(), access.field(field, row));
                }
            }
            scope
        } else {
            zen_expression::Scope::new(self.read_row(row, access))
        }
    }

    pub(super) fn row_with(
        &self,
        row: usize,
        mut read: impl FnMut(&Leaf<'a>) -> Variable,
    ) -> Variable {
        if row >= self.rows || self.nulls.as_ref().is_some_and(|bits| Bits::get(bits, row)) {
            return Variable::Null;
        }
        if let [(key, leaf)] = self.fields.as_slice() {
            if key.is_empty() {
                return read(leaf);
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
                    result.escaped_insert(key, read(leaf));
                }
            }
        } else {
            for (key, value) in &self.fields {
                if !value.present_at(row) {
                    continue;
                }
                if key.is_empty() {
                    result = read(value).depth_clone(1);
                } else {
                    result.escaped_insert(key, read(value));
                }
            }
        }
        result
    }

    pub(super) fn history_object(self) -> Leaf<'a> {
        // A root can be a scalar, array or opaque object. Preserve its
        // actual value, including an empty or null result.
        if self.root().is_some() || !self.fields.record_layout() {
            return self.materialize_field("");
        }
        Object::record(self)
    }

    // A structural projection keeps native child buffers and their field
    // masks. Crossing an opaque container decodes only the requested field.
    pub(super) fn materialize_member(value: &Leaf<'a>, path: &str) -> Leaf<'a> {
        Self::bind_member(value, path, MemberUse::Value)
    }

    pub(super) fn bind_member(value: &Leaf<'a>, path: &str, usage: MemberUse) -> Leaf<'a> {
        if path.is_empty() {
            return value.clone();
        }
        let indirect = || {
            if usage == MemberUse::Length && !value.stable_cells() {
                value.project_lengths(path)
            } else if usage == MemberUse::Value && value.can_lend() {
                value.project_list_members(path)
            } else {
                Self::decoded_member(value, path)
            }
        };
        let (base, pick, occurrences) = match value {
            Leaf::Picked(pick) => {
                let (source, positions) = pick.parts();
                (source, Some(positions), &pick.occurrences)
            }
            Leaf::Masked(mask) if usage == MemberUse::Value => {
                let (inner, bits) = mask.parts();
                return Leaf::masked(Self::materialize_member(inner, path), bits);
            }
            _ => (value, None, &Occurrences::Borrowed),
        };
        // Route the original view, including every mask, pick and
        // scatter above the stored field. A mixed source that cannot
        // share one route keeps the reached fields by row instead.
        if usage == MemberUse::Value && value.list_parent() {
            if let Some(field) = value
                .stored_member(path)
                .filter(|v| matches!(v, Leaf::List(_)) || v.joined_lists().is_some())
            {
                return field;
            }
        }
        if matches!(base, Leaf::Object(_))
            || usage == MemberUse::Length
                && matches!(
                    base,
                    Leaf::Masked(_) | Leaf::Scattered(_) | Leaf::Stitched(_)
                )
        {
            if let Some(field) = value.route_member(path, usage) {
                return field;
            }
        }
        if let Leaf::Input(input) = base {
            let col = input.column;
            if let Values::Struct { fields, .. } = col.values {
                let (key, tail) = path.split_once('.').unwrap_or((path, ""));
                // A hidden ancestor must not open an opaque grandchild.
                if usage == MemberUse::Length && !tail.is_empty() && col.validity.is_some() {
                    return indirect();
                }
                let slot = match input
                    .descriptor
                    .member_slot(fields, &DotPath::unescape(key))
                {
                    Ok(Some(slot)) => slot,
                    Ok(None) => return absent(value.len()),
                    Err(()) => return indirect(),
                };
                // Project the selection first. Building a mask or decoding an
                // opaque descendant over the unselected extent can be huge.
                let selection = NativeRows::selection(input.rows, pick);
                let member = selection.member(input, slot, fields[slot].1, occurrences);
                let out = Self::bind_member(&member, tail, usage);
                return match selection.mask(col) {
                    Some(bits) => masked(out, bits),
                    None => out,
                };
            }
        }
        indirect()
    }

    // A saved receiver follows the semantics of its decoded object.
    // Repeated native labels use the last present occurrence here.
    pub(super) fn decoded_member(value: &Leaf<'a>, path: &str) -> Leaf<'a> {
        let rows = value.len();
        crate::compiled::census::Census::domain("decoded member rows", rows, 0);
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

    fn aggregate(&self, selected: Option<&[usize]>, access: RowAccess<'_>) -> Leaf<'a> {
        let rows = selected.map_or(self.rows, <[usize]>::len);
        crate::compiled::census::Census::domain("record aggregate", rows, size_of::<Variable>());
        // Presence and ranks belong to this projection of the live data.
        let mut present = vec![0; rows.div_ceil(64)];
        let values = (0..rows)
            .map(|i| {
                let row = selected.map_or(i, |at| at[i]);
                if self.fields.iter().any(|(_, leaf)| leaf.present_at(row)) {
                    Bits::on(&mut present, i);
                    self.read_row(row, access)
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

    // A register imports a version, never a mutable receiver. Preserve
    // sparse presence and rank masks separately from an object's nulls.
    // Expose/normalize and ordered scopes retain their concrete reads.
    pub(super) fn borrowed_operand(
        &self,
        path: &str,
        read: &Read,
        selected: Option<&Rc<[usize]>>,
    ) -> Leaf<'a> {
        self.borrowed_in(path, read, selected, RowAccess::Stored)
    }

    pub(super) fn borrowed_in(
        &self,
        path: &str,
        read: &Read,
        selected: Option<&Rc<[usize]>>,
        access: RowAccess<'_>,
    ) -> Leaf<'a> {
        let view = match read {
            Read::Record(fields) => self.record_view(path, fields),
            Read::Whole if self.root().is_none() => self.clone(),
            _ => return self.operand_in(path, read, selected, access),
        };
        let view = match selected {
            Some(at) => view.borrow_rows(at),
            None => view,
        };
        if !view.fields.record_layout() {
            return self.operand_in(path, read, selected, access);
        }
        crate::compiled::census::Census::domain("record versions bound", view.rows, 0);
        if matches!(read, Read::Whole) {
            Object::record(view)
        } else {
            Object::structural(view)
        }
    }

    pub(super) fn selected_operand<R: AsRef<[(usize, Key)]>>(
        &self,
        path: &str,
        read: &Read<R>,
        selected: Option<&Rc<[usize]>>,
    ) -> Leaf<'a> {
        self.operand_in(path, read, selected, RowAccess::Stored)
    }

    pub(super) fn operand_in<R: AsRef<[(usize, Key)]>>(
        &self,
        path: &str,
        read: &Read<R>,
        selected: Option<&Rc<[usize]>>,
        access: RowAccess<'_>,
    ) -> Leaf<'a> {
        let rows = selected.map_or(self.rows, |at| at.len());
        match *read {
            Read::Field(slot) => {
                let field = &self.fields[slot].1;
                selected.map_or_else(|| field.clone(), |at| field.borrow_rows(at))
            }
            Read::Member(slot, offset) => {
                let field = &self.fields[slot].1;
                let picked = selected.map(|at| field.borrow_rows(at));
                Self::materialize_member(picked.as_ref().unwrap_or(field), &path[offset..])
            }
            Read::Record(ref fields) => self
                .record_view(path, fields.as_ref())
                .aggregate(selected.map(AsRef::as_ref), access),
            Read::Whole => Leaf::Any(
                (0..rows)
                    .map(|i| self.read_row(selected.map_or(i, |at| at[i]), access))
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

    // An independent member already has a shell mask. Inferring it from
    // its fields would drop empty objects and could revive null ordinals.
    pub(super) fn project_member(&self, path: &str, nulls: Option<Mask>) -> Self {
        let mut data = match self.descendants::<RecordFields>(path) {
            Some(slots) => self.record_view(path, &slots),
            None => match self.direct::<RecordFields>(path) {
                Some(read) => {
                    return Self::one(Key::from(""), self.selected_operand(path, &read, None))
                }
                None => Self::empty(self.rows),
            },
        };
        data.nulls = nulls;
        data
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

    fn selector(
        &self,
        path: &str,
        site: Option<&layout::Site<SelectedPath>>,
    ) -> layout::Bound<SelectedPath> {
        // A selector projects descendants first, even on layered data.
        // Ordinary expression operands prefer an exact or opaque receiver.
        let resolve = || {
            self.descendants(path)
                .map(Read::Record)
                .or_else(|| self.direct(path))
                .unwrap_or(Read::Missing)
        };
        match site {
            Some(site) => site.bind(&self.fields, || {
                layout::count("call selector bound", 1);
                resolve()
            }),
            None => layout::Bound::Inline(resolve()),
        }
    }

    fn selected_record(&self, path: &str, read: &SelectedPath) -> Self {
        let mut data = match read {
            Read::Record(slots) => self.record_view(path, slots),
            read => return Self::one(Key::from(""), self.selected_operand(path, read, None)),
        };
        data.mark_absent_record();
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
        self.selected_record(path, &self.selector(path, site))
    }

    // A replacing list call owns this argument vector. Preserve its
    // allocation on an exact read. Dropping unrelated fields also drops
    // the old layout, ranks and record masks, just like Self::one.
    pub(super) fn take_path(mut self, path: &str, site: &layout::Site<SelectedPath>) -> Self {
        if path.is_empty() {
            return self;
        }
        let read = self.selector(path, Some(site));
        let Read::Field(slot) = &*read else {
            return self.selected_record(path, &read);
        };
        self.fields.swap(0, *slot);
        self.fields.truncate(1);
        self.fields[0].0 = Key::from("");
        let rows = self.fields[0].1.len();
        crate::compiled::census::Census::domain("transferred selector field", rows, 0);
        Self {
            fields: self.fields,
            ..Self::empty(rows)
        }
    }

    // Borrow only the operands under a native record selector. Resolve
    // each level against its own immutable descriptor. Selections and
    // validity are live data, including masks from an earlier projection.
    // Decline an opaque path before touching any receiver.
    pub(super) fn native_argument(
        source: &Leaf<'a>,
        path: &str,
        projection: &super::bindings::Projection,
        selected: Option<&Rc<[usize]>>,
    ) -> Option<Self> {
        Self::native_record(source, path, Some(projection), selected)
    }

    fn native_record(
        source: &Leaf<'a>,
        path: &str,
        projection: Option<&super::bindings::Projection>,
        selected: Option<&Rc<[usize]>>,
    ) -> Option<Self> {
        let mut live: Option<Vec<u64>> = None;
        let mut intersect = |bits: Vec<u64>| match &mut live {
            Some(valid) => Bits::and(valid, &bits),
            None => live = Some(bits),
        };
        let (base, pick, occurrences) = source.selected_source(selected, |mask, rows, at| {
            intersect(at.map_or_else(|| Bits::window(mask, 0, rows), |at| at.gather(mask)));
        });
        let Leaf::Input(base) = base else {
            return None;
        };
        let mut input = base.clone();
        let rows = NativeRows::selection(input.rows, pick.as_ref());
        let mut tail = path.split_terminator('.');
        loop {
            let Values::Struct { fields, .. } = input.column.values else {
                return None;
            };
            if let Some(bits) = rows.mask(input.column) {
                intersect(bits);
            }
            let Some(name) = tail.next() else {
                let mut data = Self::empty(rows.len());
                data.fields = input
                    .descriptor
                    .projected_members(fields, projection, |slot| {
                        rows.member(&input, slot, fields[slot].1, &occurrences)
                    })?;
                // A present empty object is still an object. An absent
                // parent becomes empty only at the child's own graph join.
                if let Some(valid) = live.as_ref().filter(|v| !Bits::full(v, 0, data.rows)) {
                    data.nulls = Some(Bits::of(data.rows, |i| !Bits::get(valid, i)).into());
                }
                let op = if projection.is_some() {
                    "native selector fields"
                } else {
                    "native receiver fields"
                };
                crate::compiled::census::Census::domain(op, data.fields.len(), 0);
                return Some(data);
            };
            let slot = input
                .descriptor
                .member_slot(fields, &DotPath::unescape(name))
                .ok()??;
            if !matches!(fields[slot].1.values, Values::Struct { .. }) {
                return None;
            }
            let Leaf::Input(next) = input.structural_member(slot, fields[slot].1, input.rows)
            else {
                return None;
            };
            input = next;
        }
    }

    // A projected record with no present fields on a row is absent.
    // An explicit empty object is a whole leaf, handled by its caller.
    pub(super) fn mark_absent_record(&mut self) {
        let mut fields = self.fields.iter();
        let Some(mut alive) = fields
            .next()
            .and_then(|(_, field)| field.presence(self.rows))
        else {
            // A dense descendant proves record presence. The inherited
            // parent null mask, if any, is already on the record view.
            return;
        };
        for (_, field) in fields {
            let Some(bits) = field.presence(self.rows) else {
                return;
            };
            Bits::or(&mut alive, &bits);
        }
        if !Bits::full(&alive, 0, self.rows) {
            self.nulls = Some(
                Bits::of(self.rows, |row| {
                    !Bits::get(&alive, row)
                        || self.nulls.as_ref().is_some_and(|bits| Bits::get(bits, row))
                })
                .into(),
            );
        }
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
        let pick = |leaf: &Leaf<'a>| at.map_or_else(|| leaf.clone(), |rows| leaf.borrow_rows(rows));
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
                    if pick.returns_to(previous, at) {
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

    pub(super) fn borrow_rows(&self, at: &Rc<[usize]>) -> Self {
        if identity(self.rows, at) {
            return self.clone();
        }
        self.borrow_positions(&Positions::Rows(at.clone()))
    }

    pub(super) fn borrow_positions(&self, at: &Positions) -> Self {
        self.select_as(at, &Occurrences::Borrowed)
    }

    pub fn pick(&self, at: &Rc<[usize]>) -> Self {
        if identity(self.rows, at) {
            return self.clone();
        }
        self.select(&Positions::Rows(at.clone()))
    }

    pub(super) fn select(&self, at: &Positions) -> Self {
        let plain = self.fields.iter().any(|(_, leaf)| leaf.plain_lists());
        self.select_as(at, &Occurrences::gather(plain))
    }

    fn select_as(&self, at: &Positions, occurrences: &Occurrences) -> Self {
        let gather = |bits: &Mask| Rc::<[u64]>::from(at.gather(bits));
        let fields = self.fields.map(|leaf| leaf.select_as(at, occurrences));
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
        self.restrict_mask(&bits.into());
    }

    pub(super) fn restrict_mask(&mut self, mask: &Mask) {
        for (_, leaf) in self.fields.values_mut() {
            *leaf = Leaf::masked(leaf.clone(), mask);
        }
        for (_, bits) in self.order.iter_mut().flatten() {
            Bits::and(Rc::make_mut(bits), mask);
        }
    }

    pub(super) fn slots(&self) -> Order {
        self.order.clone().unwrap_or_else(|| self.field_slots(None))
    }

    // Reuse the field that triggered the first split. Dense siblings can
    // share one bitmap until a later deletion changes an individual rank.
    fn field_slots(&self, known: Option<(usize, Mask)>) -> Order {
        let mut dense: Option<Mask> = None;
        self.fields
            .iter()
            .enumerate()
            .map(|(i, (key, leaf))| {
                let mask = match &known {
                    Some((slot, mask)) if *slot == i => mask.clone(),
                    _ => leaf.field_presence().unwrap_or_else(|| {
                        dense
                            .get_or_insert_with(|| Bits::ones(self.rows).into())
                            .clone()
                    }),
                };
                (key.clone(), mask)
            })
            .collect()
    }

    fn normalize(&mut self, path: &str) {
        let value = if path.is_empty() {
            if !self.fields.below(path) {
                return;
            }
            self.aggregate(None, RowAccess::Stored)
        } else {
            let Some(fields) = self.descendants::<RecordFields>(path) else {
                return;
            };
            self.record_view(path, &fields)
                .aggregate(None, RowAccess::Stored)
        };
        self.replace(Key::from(path), value);
    }

    pub(super) fn receiver_fields(&self, key: &Key) -> Option<ReceiverFields> {
        if key.is_empty() || self.fields.receiver(key).is_some() {
            return None;
        }
        Some(ReceiverFields {
            key: key.clone(),
            slots: self.descendants(key)?,
        })
    }

    // The writer opens its receivers only on the selected domain. Align a
    // flattened caller with an actual receiver return while leaving skipped
    // rows structural. Resolve every view before changing any positions,
    // since dotted siblings can be interleaved in the physical layout.
    pub(super) fn align_receivers(&mut self, groups: &[ReceiverFields], part: &Self) {
        let views: smallvec::SmallVec<[_; 2]> = groups
            .iter()
            .filter(|group| part.fields.first_slot(&group.key).is_some())
            .map(|group| {
                let view = self.record_view(&group.key, &group.slots);
                (group.key.clone(), Object::structural(view))
            })
            .collect();
        for (key, value) in views {
            self.replace(key, value);
        }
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

    // A fork can split one sparse field among several predecessor sets.
    // Returning the original version requires the very same selected
    // rows, not just the same count or a common backing buffer.
    fn rejoin_scatter(
        rows: usize,
        groups: &[(Rc<[usize]>, Self)],
        parts: &[(usize, Leaf<'a>)],
    ) -> Option<Leaf<'a>> {
        let (_, Leaf::Picked(first)) = parts.first()? else {
            return None;
        };
        let source = first.parts().0;
        let Leaf::Scattered(scatter) = source else {
            return None;
        };
        if source.len() != rows || source.can_lend() {
            return None;
        }
        if let [(group, _)] = parts {
            let at = &groups[*group].0;
            if !first.returns_to(source, at) || at.as_ref() != scatter.positions() {
                return None;
            }
        } else {
            let mut ordinals = smallvec::SmallVec::<[usize; 8]>::new();
            for (group, piece) in parts {
                let at = &groups[*group].0;
                if !matches!(piece, Leaf::Picked(p) if p.returns_to(source, at)) {
                    return None;
                }
                ordinals.extend_from_slice(at);
            }
            if ordinals.len() != scatter.positions().len() {
                return None;
            }
            ordinals.sort_unstable();
            if ordinals.as_slice() != scatter.positions() {
                return None;
            }
        }
        crate::compiled::census::Census::domain(
            "sparse field rows rejoined",
            scatter.positions().len(),
            0,
        );
        Some(source.clone())
    }

    // Each group at a control-flow join owns disjoint output positions.
    // Merge insertion masks by local rank and key, then weave once. In
    // particular, never rescan previous groups' order masks for a new row.
    pub(super) fn projections(rows: usize, groups: Vec<(Rc<[usize]>, Self)>) -> Self {
        if groups.len() < 2 {
            return Self::weave(rows, groups);
        }
        Self::weave_groups(rows, groups, Disjoint::Projection)
    }

    fn weave_groups(rows: usize, groups: Vec<(Rc<[usize]>, Self)>, kind: Disjoint) -> Self {
        use crate::compiled::census::Census;
        let mut aligned = kind == Disjoint::Projection;
        let mut covered = 0;
        let width = groups[0].1.fields.len();
        let mut index = HashMap::default();
        let mut columns = Vec::<(Key, Vec<(usize, Leaf<'a>)>)>::new();
        let mut conflict = false;
        let mut inputs = 0;
        for (group, (at, part)) in groups.iter().enumerate() {
            debug_assert_eq!(part.rows, at.len());
            covered += at.len();
            aligned &= part.order.is_none() && part.fields.len() == width;
            for (slot, (key, leaf)) in part.fields.iter().enumerate() {
                let field = *index.entry(key.clone()).or_insert_with(|| {
                    columns.push((key.clone(), Vec::new()));
                    columns.len() - 1
                });
                aligned &= field == slot;
                let sources = &mut columns[field].1;
                conflict |= key.is_empty() || sources.last().is_some_and(|(g, _)| *g == group);
                sources.push((group, leaf.clone()));
                inputs += 1;
            }
        }
        if kind == Disjoint::Projection {
            Census::domain("join groups", groups.len(), 0);
        }
        if conflict || !overlaps(index.keys().map(|k| k.as_ref()), false).is_empty() {
            // Opaque values, duplicate physical keys and receiver overlaps
            // need the original per-part semantics. A projection normalizes
            // receivers while a completed wave must preserve its actual row.
            if kind == Disjoint::Wave {
                Census::domain("wave rows materialized", covered, size_of::<Variable>());
                let mut items = vec![Variable::Null; rows];
                for (positions, part) in groups {
                    for (i, &row) in positions.iter().enumerate() {
                        items[row] = part.materialize_row(i);
                    }
                }
                return Self::whole(items);
            }
            let mut result = Self::empty(rows);
            for (at, part) in groups {
                result.scatter(&at, part);
            }
            return result;
        }
        let (fields_op, slots_op) = match kind {
            Disjoint::Projection => ("join source fields", "join order slots"),
            Disjoint::Wave => ("wave source fields", "wave order slots"),
        };
        Census::domain(fields_op, inputs, size_of::<Leaf>());
        if aligned {
            return Self::weave_aligned(rows, &groups);
        }
        if kind == Disjoint::Wave {
            Census::domain("wave rows ranked", covered, 0);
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
        Census::domain(slots_op, slots.len(), rows.div_ceil(64) * size_of::<u64>());
        let mut slots: Vec<_> = slots.into_iter().collect();
        slots.sort_unstable_by_key(|((rank, _), _)| *rank);
        let mut result = Self::from_fields(rows, Vec::with_capacity(columns.len()));
        let gaps = result.weave_layout(&groups, kind == Disjoint::Wave && covered < rows);
        // Explicit ranks can make a value's presence narrower than its
        // source group. Missing groups likewise need their own routing.
        let partition = !gaps || groups.iter().all(|(_, part)| part.order.is_none());
        let presence = std::cell::OnceCell::new();
        let mut positions = None;
        let mut missing = None;
        for (key, parts) in columns {
            let leaf = if let Some(original) = Self::rejoin_scatter(rows, &groups, &parts) {
                original
            } else if let [(group, leaf)] = parts.as_slice() {
                Leaf::scattered(leaf.clone(), groups[*group].0.clone(), rows)
            } else if let Some(value) = (partition && parts.len() == groups.len())
                .then(|| {
                    let pieces = parts
                        .iter()
                        .map(|(group, leaf)| (groups[*group].0.clone(), leaf.clone()));
                    Leaf::partition_fields(rows, pieces, gaps.then_some(&presence))
                })
                .flatten()
            {
                value
            } else {
                let at = positions.get_or_insert_with(|| Self::weave_positions(rows, &groups));
                // Full columns already have one source per group in order.
                // Only a missing group needs an absent source.
                let mut sources = if parts.len() == groups.len() {
                    parts.into_iter().map(|(_, leaf)| leaf).collect::<Vec<_>>()
                } else {
                    let empty = missing.get_or_insert_with(|| vec![None; groups.len()]);
                    let mut parts = parts.into_iter().peekable();
                    let mut sources = Vec::with_capacity(groups.len() + usize::from(gaps));
                    for (i, (_, part)) in groups.iter().enumerate() {
                        if parts.peek().is_some_and(|(group, _)| *group == i) {
                            sources.push(parts.next().unwrap().1);
                        } else {
                            sources.push(empty[i].get_or_insert_with(|| absent(part.rows)).clone());
                        }
                    }
                    sources
                };
                if gaps {
                    sources.push(absent(1));
                }
                Leaf::woven(sources, at.clone())
            };
            result.fields.push((key, leaf));
        }
        result.order = Some(slots.into_iter().map(|((_, k), m)| (k, m.into())).collect());
        result
    }

    // Execution waves are disjoint. Compatible fields reuse their row
    // sets. The remaining fields share one inverse map, including holes.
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
        if first.order.is_some()
            || waves[1..].iter().any(|(_, part)| {
                part.order.is_some()
                    || part.fields.len() != first.fields.len()
                    || first
                        .fields
                        .iter()
                        .zip(&part.fields)
                        .any(|(a, b)| a.0 != b.0)
            })
        {
            return Self::weave_groups(rows, waves, Disjoint::Wave);
        }
        Self::weave_aligned(rows, &waves)
    }

    fn weave_aligned(rows: usize, waves: &[(Rc<[usize]>, Self)]) -> Self {
        let fields = &waves[0].1.fields;
        let mut values = Self::from_fields(rows, Vec::with_capacity(fields.len()));
        let gaps = values.weave_layout(waves, false);
        let partition =
            !gaps || IndependentFields::link(fields.iter().map(|(key, _)| key.as_ref())).is_some();
        let presence = std::cell::OnceCell::new();
        let mut locations = None;
        for (i, (key, _)) in fields.iter().enumerate() {
            if partition {
                let parts = waves
                    .iter()
                    .map(|(at, d)| (at.clone(), d.fields[i].1.clone()));
                if let Some(value) = Leaf::partition_fields(rows, parts, gaps.then_some(&presence))
                {
                    values.fields.push((key.clone(), value));
                    continue;
                }
            }
            let mut sources: Vec<_> = waves.iter().map(|(_, d)| d.fields[i].1.clone()).collect();
            if gaps {
                sources.push(absent(1));
            }
            let at = locations.get_or_insert_with(|| Self::weave_positions(rows, waves));
            values
                .fields
                .push((key.clone(), Leaf::woven(sources, at.clone())));
        }
        values
    }

    // Keep the parent mask separate from field presence and insertion rank.
    // Unaligned waves formerly filled a whole-value buffer with nulls.
    fn weave_layout(&mut self, waves: &[(Rc<[usize]>, Self)], null_holes: bool) -> bool {
        let mut count = 0;
        let mut nulls = null_holes.then(|| Bits::ones(self.rows));
        for (positions, part) in waves {
            debug_assert_eq!(positions.len(), part.rows);
            count += positions.len();
            if null_holes {
                let bits = nulls.as_mut().unwrap();
                for (i, &row) in positions.iter().enumerate() {
                    if !part.nulls.as_ref().is_some_and(|mask| Bits::get(mask, i)) {
                        Bits::set(bits, row, false);
                    }
                }
            } else if let Some(mask) = &part.nulls {
                for i in Bits::rows(mask).take_while(|&i| i < part.rows) {
                    let bits = nulls.get_or_insert_with(|| vec![0; self.rows.div_ceil(64)]);
                    Bits::on(bits, positions[i]);
                }
            }
        }
        self.nulls = nulls.map(Into::into);
        count < self.rows
    }

    fn weave_positions(rows: usize, waves: &[(Rc<[usize]>, Self)]) -> Locations {
        crate::compiled::census::Census::domain(
            "join output mapping",
            rows,
            size_of::<(usize, usize)>(),
        );
        let mut locations = vec![(waves.len(), 0); rows];
        for (index, (positions, _)) in waves.iter().enumerate() {
            for (i, &row) in positions.iter().enumerate() {
                locations[row] = (index, i);
            }
        }
        locations.into()
    }

    // Each output position chooses exactly one input row. All fields share
    // this mapping, including skipped fields and newly introduced columns.
    pub fn scatter(&mut self, at: &Rc<[usize]>, part: Self) {
        debug_assert_eq!(part.rows, at.len());
        if at.is_empty() {
            return;
        }
        if identity(self.rows, at) {
            *self = part;
            return;
        }
        self.scatter_bound(at, part, None);
    }

    fn scatter_bound(&mut self, at: &Rc<[usize]>, mut part: Self, mut loc: Option<Locations>) {
        // A fresh field has no previous value to route. Prove the ordinal
        // order once per selection and defer the inverse map until a real
        // collision or receiver requires it.
        let rows = self.rows;
        let mut locations = || {
            loc.get_or_insert_with(|| Scatter::locations(rows, at))
                .clone()
        };
        if self.root().is_some() || part.root().is_some() {
            let whole = |d: &Self| d.materialize_field("");
            let mut data = Self::one(
                Key::from(""),
                Leaf::stitched(vec![whole(self), whole(&part)], locations()),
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
            // The general return path (whole scope, diagnostics or layout
            // guard rejection) uses the same structural alignment.
            let receivers: Vec<_> = part
                .fields
                .iter()
                .filter_map(|(key, _)| self.receiver_fields(key))
                .collect();
            self.align_receivers(&receivers, &part);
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
        // Each selected position replaces its earlier bit. Visiting the
        // input in order also retains the last write on repeated rows.
        let spread = |prior: Option<&Mask>, next: Option<&Mask>| {
            let mut bits = prior.map_or_else(
                || vec![0; rows.div_ceil(64)],
                |mask| Bits::window(mask, 0, rows),
            );
            for (i, &row) in at.iter().enumerate() {
                Bits::set(&mut bits, row, next.is_some_and(|b| Bits::get(b, i)));
            }
            bits
        };
        if !common {
            let mut slots = Vec::new();
            for (side, data) in [(&*self), &part].into_iter().enumerate() {
                for (key, mask) in data.slots() {
                    let present =
                        spread((side == 0).then_some(&mask), (side == 1).then_some(&mask));
                    if !Bits::none(&present) {
                        slots.push((key, present.into()));
                    }
                }
            }
            self.order = Some(slots);
        }
        if self.nulls.is_some() || part.nulls.is_some() {
            self.nulls = Some(spread(self.nulls.as_ref(), part.nulls.as_ref()).into());
        }
        let existing = self.fields.len();
        let ordered = std::cell::OnceCell::new();
        let union = std::cell::OnceCell::new();
        for (i, (key, left)) in self.fields.values_mut().enumerate() {
            let right = if prefix {
                part.fields[i].1.clone()
            } else {
                part.fields
                    .first_slot(key)
                    .map_or_else(|| absent(part.rows), |slot| part.fields[slot].1.clone())
            };
            if let Leaf::Picked(pick) = &right {
                if pick.returns_to(left, at) {
                    continue;
                }
            }
            if let Leaf::Scattered(old) = &*left {
                let sorted = ordered.get_or_init(|| OrderedRows::checked(at.clone(), rows));
                if let Some(field) = sorted
                    .as_ref()
                    .and_then(|at| at.extend_field(old, &right, &union))
                {
                    *left = field;
                    continue;
                }
            }
            *left = Leaf::stitched(vec![left.clone(), right], locations());
        }
        for (key, right) in part
            .fields
            .into_iter()
            .skip(if prefix { existing } else { 0 })
        {
            if prefix || !self.fields.iter().any(|(k, _)| k == &key) {
                let sorted = ordered.get_or_init(|| OrderedRows::checked(at.clone(), rows));
                let field = match sorted {
                    Some(selected) if selected.accepts_field(&right) => {
                        crate::compiled::census::Census::domain("fresh scatter rows", at.len(), 0);
                        selected.scatter(right)
                    }
                    _ => Leaf::stitched(vec![absent(rows), right], locations()),
                };
                self.fields.push((key, field));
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
                if self.order.is_none() {
                    if let Some(previous) = old.1.field_presence() {
                        self.order = Some(self.field_slots(Some((i, previous))));
                    }
                }
                // Collapsing an entire subtree retains its first slot.
                if let Some(order) = &mut self.order {
                    let mut remain = value
                        .presence(self.rows)
                        .unwrap_or_else(|| Bits::ones(self.rows));
                    for (k, mask) in order.iter_mut().filter(|(k, _)| DotPath::within(k, &key)) {
                        *k = key.clone();
                        let bits = Rc::make_mut(mask);
                        Bits::and(bits, &remain);
                        for (rest, &taken) in remain.iter_mut().zip(bits.iter()) {
                            *rest &= !taken;
                        }
                    }
                    if !Bits::none(&remain) {
                        order.push((key.clone(), remain.into()));
                    }
                }
                self.fields.retain(|(k, _)| !DotPath::under(k, &key));
                self.fields.insert(i, (key, value));
                return;
            }
            if self.order.is_some() || i + 1 < self.fields.len() {
                if old.1.same(&value) {
                    return;
                }
                let previous = old.1.field_presence();
                if self.order.is_some() || previous.is_some() {
                    self.replace_ranks(i, &key, previous, value.field_presence());
                }
            }
            *self.fields.leaf_mut(i) = value;
        } else {
            self.append(key, value);
        }
    }

    fn replace_ranks(&mut self, i: usize, key: &Key, previous: Option<Mask>, next: Option<Mask>) {
        if previous == next {
            return;
        }
        // No bitmap means all rows. A replacement can simultaneously
        // delete an old occurrence and append the key on another row.
        let added = previous.as_ref().is_some_and(|old| {
            next.as_ref().map_or_else(
                || !Bits::full(old, 0, self.rows),
                |bits| bits.iter().zip(old.iter()).any(|(n, p)| n & !p != 0),
            )
        });
        if !added && self.order.is_none() {
            return;
        }
        let mut slots = self
            .order
            .take()
            .unwrap_or_else(|| self.field_slots(previous.clone().map(|mask| (i, mask))));
        if let Some(next) = &next {
            let removed = previous.as_ref().map_or_else(
                || !Bits::full(next, 0, self.rows),
                |bits| bits.iter().zip(next.iter()).any(|(p, n)| p & !n != 0),
            );
            if removed {
                for (_, mask) in slots.iter_mut().filter(|(k, _)| k == key) {
                    Bits::and(Rc::make_mut(mask), next);
                }
            }
        }
        if let Some(previous) = previous.filter(|_| added) {
            let mut mask = next.unwrap_or_else(|| Bits::ones(self.rows).into());
            for (word, old) in Rc::make_mut(&mut mask).iter_mut().zip(previous.iter()) {
                *word &= !old;
            }
            slots.push((key.clone(), mask));
        }
        self.order = Some(slots);
    }

    // A proven new field gets its insertion rank from its final presence.
    // An earlier structural merge can have split the physical order.
    pub(super) fn append(&mut self, key: Key, value: Leaf<'a>) {
        if let Some(slots) = &mut self.order {
            slots.push((key.clone(), exact(&value)));
        }
        self.fields.push((key, value));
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
        result.append_fields(other.prefix(key));
        result
    }

    pub(super) fn append_fields(&mut self, added: Self) {
        debug_assert_eq!(self.rows, added.rows);
        if self.order.is_some() || added.order.is_some() {
            let mut order = self.slots();
            order.extend(added.slots());
            self.order = Some(order);
        }
        self.fields.extend(added.fields);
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
        let value = if let Some(slot) = self.fields.within(&key) {
            // Read and write must name the same physical column. An
            // ancestor, an earlier descendant or a repeated declaration
            // still needs the full receiver and replacement rules.
            if matches!(self.fields[slot].1, Leaf::Stitched(_))
                && !key.is_empty()
                && self.fields.last_slot(&key) == Some(slot)
                && self.fields.ancestor(&key, false).is_none()
            {
                let ranks = self.order.is_some() || slot + 1 < self.fields.len();
                let previous = ranks
                    .then(|| self.fields[slot].1.field_presence())
                    .flatten();
                if self.fields.leaf_mut(slot).fill_holes(rows, &value) {
                    if let Some(prior) = previous {
                        self.replace_ranks(
                            slot,
                            &key,
                            Some(prior),
                            self.fields[slot].1.field_presence(),
                        );
                    }
                    return;
                }
            }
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

    // At the root, both joins and patches replace with an incoming array
    // even on equality. A member instead keeps the old equal receiver.
    // A mixed root still needs value-by-value merge semantics. Inspect
    // actual validity and offsets without constructing either operand.
    fn array_root(&self) -> bool {
        let [(key, leaf)] = self.fields.as_slice() else {
            return false;
        };
        if !key.is_empty()
            || self.nulls.is_some()
            || self.tracking.is_some()
            || self.order.is_some()
            || leaf.len() != self.rows
        {
            return false;
        }
        match leaf {
            Leaf::Records(records) => Bits::full(records.validity(), 0, self.rows),
            Leaf::List(list) => Bits::full(list.parents.spans(), 0, self.rows),
            Leaf::Any(cells) => cells.iter().all(|v| matches!(v, Variable::Array(_))),
            // Do not force a deferred conversion to prove a root shape.
            _ if leaf.stable_cells() => {
                let read = leaf.read();
                (0..self.rows).all(|row| matches!(read.shape(row), Shape::List(_)))
            }
            _ => false,
        }
    }

    fn combine(self, patch: &Self, pass: bool, opened: &[Opened<'a>]) -> Self {
        use crate::compiled::census::Census;
        debug_assert_eq!(patch.rows, self.rows);
        // A missed table row has no top-level patch. Never turn it into
        // a delete or insert an empty wrapper at a dotted destination.
        if patch
            .nulls
            .as_ref()
            .is_some_and(|bits| Bits::full(bits, 0, self.rows))
        {
            Census::domain("null patch skipped", self.rows, 0);
            return self;
        }
        if patch.array_root() {
            Census::domain("root arrays replaced", self.rows, 0);
            return patch.clone();
        }
        if self.root().is_some() || patch.root().is_some() || self.nulls.is_some() {
            Census::domain("whole value merge", self.rows, size_of::<Variable>());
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
        self.combine_fields(patch, None, opened)
    }

    // Merging inside a stored receiver also needs the exact set of changed
    // rows. Equal writes must keep the earlier receiver and its aliases.
    fn combine_fields(
        mut self,
        patch: &Self,
        mut changed: Option<&mut [u64]>,
        opened: &[Opened<'a>],
    ) -> Self {
        use crate::compiled::census::Census;
        let selected;
        let patch = if patch.nulls.is_some() || patch.order.is_some() {
            // Mask the incoming fields alone. The original table and its
            // row-level nulls stay available for history and observation.
            selected = patch.clone().writes();
            &selected
        } else {
            patch
        };
        // Resolve against the original layout. Exact, rank-preserving
        // changes can commit immediately. Defer structural writes so the
        // siblings of a new object enter intact, including null members.
        let mut updates = smallvec::SmallVec::<[(Key, Leaf<'a>); 2]>::new();
        let mut folded = HashSet::default();
        let mut absent_top = None;
        let mut reused = 0;
        let mut dotted = 0;
        for (path, leaf) in &patch.fields {
            let top = head(path);
            let slot = if absent_top == Some(top) {
                reused += 1;
                None
            } else {
                self.fields.within(top)
            };
            if top != path.as_ref() {
                // Absent subtrees are inserted intact, including null leaves.
                if slot.is_none() {
                    absent_top = Some(top);
                    dotted += 1;
                    if let Some(changed) = changed.as_deref_mut() {
                        Bits::or(changed, &exact(leaf));
                    }
                    updates.push((path.clone(), leaf.clone()));
                    continue;
                }
                if !folded.insert(top) {
                    continue;
                }
            }
            let (key, incoming) = if path.as_ref() == top {
                (path.clone(), leaf.clone())
            } else {
                (Key::from(top), patch.subtree(top))
            };
            let left = slot.map(|i| {
                let (name, old) = &self.fields[i];
                if name == &key {
                    old.clone()
                } else {
                    self.subtree(top)
                }
            });
            let merged = Self::merge_member(
                left.as_ref(),
                &incoming,
                None,
                changed.as_deref_mut(),
                opened,
            );
            if left.as_ref().is_some_and(|old| old.same(&merged.value)) {
                continue;
            }
            if let Some(i) = slot.filter(|&i| merged.same_positions() && self.fields[i].0 == key) {
                // Only this exact version changes. Avoid a second sparse
                // presence scan or a visit to unrelated order masks.
                *self.fields.leaf_mut(i) = merged.value;
            } else {
                updates.push((key, merged.value));
            }
        }
        if updates.is_empty() {
            return self;
        }
        // When dotted siblings were folded into a single field, even a
        // physical order can have different first occurrences per row.
        let physical = (patch.order.is_none() && !folded.is_empty()).then(|| patch.slots());
        let ranks = patch.order.as_ref().or(physical.as_ref());
        let start = ranks.map(|_| {
            if self.order.is_none() {
                self.order = Some(self.slots());
            }
            self.order.as_ref().unwrap().len()
        });
        if reused != 0 {
            Census::domain("merge absent top reused", reused, 0);
        }
        // Only absent subtrees still have dotted keys here. For indexed
        // layouts, prove once that no sibling in this patch can replace
        // one of them. Append in place to retain prefix IDs.
        let append = dotted > layout::INLINE && changed.is_none() && patch.fields.record_layout();
        if append {
            Census::domain("merge fresh dotted appends", dotted, 0);
        }
        for (key, leaf) in updates {
            if append && key.contains('.') {
                self.append(key, leaf);
            } else {
                self.replace(key, leaf);
            }
        }
        // A ranked patch can insert A before B on one row and B before
        // A on another. Reorder just the newly appended occurrences.
        if let (Some(start), Some(order)) = (start, ranks) {
            let slots = self.order.as_mut().unwrap();
            let mut added = HashMap::default();
            for (key, mask) in slots.drain(start..) {
                added.insert(key.clone(), (key, mask));
            }
            for (key, active) in order {
                let root = head(key);
                let path = if folded.contains(root) {
                    root
                } else {
                    key.as_ref()
                };
                if let Some((name, remaining)) = added.get_mut(path) {
                    let mut bits = active.to_vec();
                    Bits::and(&mut bits, remaining);
                    if !Bits::none(&bits) {
                        for (mask, used) in Rc::make_mut(remaining).iter_mut().zip(&bits) {
                            *mask &= !used;
                        }
                        slots.push((name.clone(), bits.into()));
                    }
                }
            }
            Census::domain("merge appended ranks", slots.len() - start, 0);
        }
        self
    }

    fn subtree(&self, top: &str) -> Leaf<'a> {
        let slots: RecordFields = self.descendants(top).expect("dotted merge source");
        Object::structural(self.record_view(top, &slots))
    }

    // A ranked input's effective mask is the union of its insertion slots,
    // bounded by the enclosing record validity. Use this same projection for
    // a subsequent patch and for the first live predecessor of a join.
    fn writes(mut self) -> Self {
        let live: Option<Mask> = self.nulls.take().map(|nulls| {
            let mut bits = Bits::ones(self.rows);
            for (word, excluded) in bits.iter_mut().zip(nulls.iter()) {
                *word &= !excluded;
            }
            crate::compiled::census::Census::domain("nullable merge fields", self.fields.len(), 0);
            bits.into()
        });
        if let Some(order) = &mut self.order {
            let mut by_key = HashMap::<Key, Mask>::default();
            for (key, bits) in order {
                if let Some(live) = &live {
                    Bits::and(Rc::make_mut(bits), live);
                }
                by_key
                    .entry(key.clone())
                    .and_modify(|mask| Bits::or(Rc::make_mut(mask), bits))
                    .or_insert_with(|| bits.clone());
            }
            for (key, value) in self.fields.values_mut() {
                match by_key.get(key) {
                    None => *value = absent(self.rows),
                    Some(mask) if !Bits::full(mask, 0, self.rows) => {
                        *value = Leaf::masked(value.clone(), mask);
                    }
                    _ => {}
                }
            }
        } else if let Some(live) = live {
            for (_, value) in self.fields.values_mut() {
                *value = Leaf::masked(value.clone(), &live);
            }
        }
        self
    }

    pub fn patch(&self, other: &Self) -> Self {
        self.clone().into_patch(other)
    }

    pub(super) fn into_patch(self, other: &Self) -> Self {
        self.patch_opened(other, &[])
    }

    pub(super) fn patch_opened(self, other: &Self, opened: &[Opened<'a>]) -> Self {
        self.combine(other, true, opened)
    }

    // Recollect linked plain destinations. Check the physical patch too:
    // only disjoint stores make the union of member changes exact. A later
    // write to the same member could undo an earlier one.
    pub(super) fn patch_sibling(
        self,
        patch: &Self,
        opened: &[Opened<'a>],
    ) -> (Self, Option<Vec<u64>>) {
        if self.root().is_some()
            || self.nulls.is_some()
            || self.rows != patch.rows
            || patch.root().is_some()
            || patch.nulls.is_some()
            || patch.order.is_some()
            || !patch.fields.record_layout()
            || !patch.fields.iter().all(|(_, value)| {
                value.len() == self.rows && (value.known_scalar() || value.stable_cells())
            })
        {
            return (self.patch_opened(patch, opened), None);
        }
        let mut changed = vec![0; self.rows.div_ceil(64)];
        let items = self.combine_fields(patch, Some(&mut changed), opened);
        (items, Some(changed))
    }

    // A null table result becomes an empty record at its next join.
    // The producer retains its original value for observation.
    pub(super) fn into_join(self) -> Self {
        if self.root().is_some() {
            if self.array_root() {
                crate::compiled::census::Census::domain("root arrays forwarded", self.rows, 0);
                return self;
            }
            return Self::whole(
                (0..self.rows)
                    .map(|row| match self.materialize_row(row) {
                        value @ (Variable::Object(_) | Variable::Array(_)) => value,
                        _ => Variable::empty_object(),
                    })
                    .collect(),
            );
        }
        if self.nulls.is_some() {
            self.writes()
        } else {
            self
        }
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
        if self.root().is_some() {
            return Self::join(std::slice::from_ref(&self), true);
        }
        if self.nulls.is_some() {
            self = self.writes();
        }
        self.end_fields();
        if let Some(order) = &mut self.order {
            let sparse: ahash::HashMap<_, _> = self
                .fields
                .iter()
                .filter_map(|(k, v)| Some((k, v.field_presence()?)))
                .collect();
            for (key, bits) in order {
                if let Some(present) = sparse.get(&*key) {
                    if bits.iter().zip(present.iter()).any(|(a, b)| a & !b != 0) {
                        Bits::and(Rc::make_mut(bits), present);
                    }
                }
            }
        }
        self
    }

    pub(super) fn end_fields(&mut self) {
        for (path, leaf) in self.fields.values_mut() {
            if !path.contains('.') {
                Self::end_field(leaf);
            }
        }
    }

    pub fn join(parts: &[Self], ending: bool) -> Self {
        let Some(first) = parts.first() else {
            return Self::empty(0);
        };
        if ending && parts.len() == 1 && first.root().is_none() {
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
            && Self::competing_roots(parts)
        {
            crate::compiled::census::Census::domain("ending alias merge", first.rows, 0);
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
            out = out.combine(part, false, &[]);
        }
        out
    }

    // An object shared under two untouched names still shares its handle
    // after a column transfer. Relinking can only be needed if another
    // ending modifies that subtree or supplies a whole receiver.
    fn competing_roots(parts: &[Self]) -> bool {
        let mut roots = HashMap::default();
        for (index, part) in parts.iter().enumerate() {
            for (key, _) in &part.fields {
                if key.is_empty()
                    || roots
                        .insert(head(key), index)
                        .is_some_and(|prior| prior != index)
                {
                    return true;
                }
            }
        }
        false
    }

    // A synthesized item can be the same receiver as a separate return
    // register. Physical fields are immutable, so only the rows that
    // still observe an alias need a mutable overlay at write or export.
    pub(super) fn bind_escaped_lists(&mut self, owner: &Rc<()>) {
        let mut candidates: smallvec::SmallVec<[_; 2]> = self
            .fields
            .iter()
            .enumerate()
            .filter(|(_, (_, leaf))| leaf.any_records(|records| records.escaped(owner)))
            .map(|(slot, _)| (slot, Vec::new(), Vec::new()))
            .collect();
        if candidates.is_empty() {
            return;
        }
        for row in 0..self.rows {
            // One index across all lists. Stored descendants count even
            // when another list or structural member contains the alias.
            let mut ids = None;
            for (slot, positions, lists) in &mut candidates {
                if let Some(list) = self.fields[*slot].1.exposed_value(owner, row, |id| {
                    ids.get_or_insert_with(|| super::identity::handles(self, row))
                        .contains(&id)
                }) {
                    positions.push(row);
                    lists.push(list);
                }
            }
        }
        for (slot, positions, lists) in candidates {
            if lists.is_empty() {
                continue;
            }
            crate::compiled::census::Census::domain("packed aliased lists", lists.len(), 0);
            self.bind_lists(slot, positions, lists);
        }
    }

    pub(super) fn bind_lists(&mut self, slot: usize, positions: Vec<usize>, lists: Vec<Variable>) {
        let bound =
            Self::overlay_cells(self.rows, &positions, lists, || self.fields[slot].1.clone());
        *self.fields.leaf_mut(slot) = bound;
    }

    // Whole lists and individual items use the same sparse routing. A
    // fully retained selection has no need for a second physical source.
    pub(super) fn overlay_cells(
        rows: usize,
        positions: &[usize],
        cells: Vec<Variable>,
        source: impl FnOnce() -> Leaf<'a>,
    ) -> Leaf<'a> {
        debug_assert_eq!(positions.len(), cells.len());
        if positions.len() == rows {
            return Leaf::Any(cells.into());
        }
        source().overlay_rows(rows, positions.iter().copied().zip(cells))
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

    pub(super) fn fork(&mut self, fork: &super::bindings::Fork, owner: Option<&Rc<()>>) {
        let mut opaque = None;
        for path in &fork.records {
            if path.0.is_empty() {
                opaque = Some((path.1, owner));
            } else {
                self.retain(path, owner);
            }
        }
        let fields = fork.fields.as_deref();
        self.fork_scope(fields.is_none(), fields, opaque);
    }

    pub(super) fn fork_fields(
        &mut self,
        share_root: bool,
        fields: Option<&super::bindings::Projection>,
    ) {
        self.fork_scope(share_root, fields, None);
    }

    fn fork_scope(
        &mut self,
        share_root: bool,
        fields: Option<&super::bindings::Projection>,
        opaque: Option<(Storage, Option<&Rc<()>>)>,
    ) {
        if let Some(slot) = self.fields.root() {
            if let Some((kind, owner)) = opaque {
                self.retain_slot(slot, kind, owner);
            }
            return;
        }
        let mut roots = Vec::new();
        let selected = fields.map(|projection| projection.slots(self));
        let width = selected
            .as_ref()
            .map_or(self.fields.len(), |slots| slots.len());
        crate::compiled::census::Census::domain("fork field candidates", width, 0);
        for i in 0..width {
            let slot = selected.as_ref().map_or(i, |slots| slots[i]);
            let (path, field) = &self.fields[slot];
            if field.reconstructs_object()
                || matches!(opaque, Some((Storage::Shared, _))) && path.contains('.')
            {
                roots.push(Key::from(head(path)));
                continue;
            }
            // Bind potential lists during the existing fork walk. Items
            // still skips native primitives and already stable handles.
            if let Some((kind, owner)) = opaque {
                self.retain_slot(slot, kind, owner);
            }
            let (path, field) = &self.fields[slot];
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
                crate::compiled::census::Census::domain("nullable fork root", self.rows, 0);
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

    pub(super) fn retain_slot(&mut self, slot: usize, kind: Storage, owner: Option<&Rc<()>>) {
        let leaf = &self.fields[slot].1;
        let bound = kind.bind(leaf.clone(), owner);
        if !leaf.same(&bound) {
            *self.fields.leaf_mut(slot) = bound;
        }
    }

    pub(super) fn retain(&mut self, Retention(key, kind): &Retention, owner: Option<&Rc<()>>) {
        if matches!(kind, Storage::Borrowed | Storage::Projected) {
            return;
        }
        if !key.is_empty() {
            if let Some(slot) = self.fields.first_slot(key) {
                self.retain_slot(slot, *kind, owner);
                return;
            }
            // The same list can be stored below a structural receiver
            // after a dotted patch. Lane borrows that exact child version.
            if *kind == Storage::Operand {
                if let Some(slot) = self.fields.receiver(key) {
                    let (parent, leaf) = &self.fields[slot];
                    if DotPath::tail(key, parent)
                        .and_then(|tail| leaf.stored_member(tail))
                        .is_some_and(|child| !kind.required(&child))
                    {
                        return;
                    }
                }
            }
        }
        if let Some(owner) = owner {
            // A relay of a structural parent also materializes list
            // descendants. Bind just the ones with prior point reads.
            if let Some(fields) = self.descendants::<RecordFields>(key) {
                for (slot, _) in fields {
                    let field = &self.fields[slot].1;
                    if field.any_records(|r| r.escaped(owner)) {
                        *self.fields.leaf_mut(slot) =
                            Storage::Shared.bind(field.clone(), Some(owner));
                    }
                }
            }
        }
        self.retain_object(key);
    }

    // An output may forward a projected object, even through a conditional
    // or a second alias. Collapse only the shared subtree. Preserving the
    // siblings as columns is important for a later projected selection.
    pub(super) fn retain_object(&mut self, path: &str) {
        if let Some(slot) = self.fields.root() {
            if self.fields[slot].1.reconstructs_at(path) {
                *self.fields.leaf_mut(slot) = owned_cells(&self.fields[slot].1);
            }
            return;
        }
        if path.is_empty() {
            // A wrapped, whole-input relay shares its children with the
            // parent. The two top-level objects themselves stay distinct.
            let roots: HashSet<_> = self
                .fields
                .iter()
                .filter_map(|(key, leaf)| {
                    (!head(key).is_empty() && (key.contains('.') || leaf.reconstructs_at("")))
                        .then(|| Key::from(head(key)))
                })
                .collect();
            for root in roots {
                self.retain_object(&root);
            }
        } else if self.fields.below(path) {
            self.normalize(path);
        } else if let Some(slot) = self.fields.receiver(path) {
            let (key, leaf) = &self.fields[slot];
            let tail = DotPath::tail(path, key).unwrap_or("");
            if leaf.reconstructs_at(tail) {
                self.replace(key.clone(), owned_cells(leaf));
            }
        }
    }

    // Graph table outputs have value semantics even for two occurrences
    // of one shared object. Request isolation instead preserves aliases.
    pub(super) fn detached(value: Leaf<'a>) -> Leaf<'a> {
        // Single-row Lane results use dynamic cells even for numbers and
        // text. Only plain values can share that storage across snapshots.
        if value.scalar()
            || matches!(&value, Leaf::Any(cells) if cells.iter().all(|cell| matches!(
                cell,
                Variable::Null | Variable::Bool(_) | Variable::Number(_) | Variable::String(_)
            )))
        {
            return value;
        }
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
        self.collect_fields(None)
    }

    pub(super) fn collect_fields(
        &self,
        declaration: Option<IndependentFields>,
    ) -> (Vec<Field<'a>>, Option<Vec<Field<'a>>>) {
        if declaration.is_some_and(|fields| fields.inline) && self.order.is_none() {
            layout::count("record inline symbols published", self.fields.len());
            let columns = self
                .fields
                .iter()
                .map(|(key, leaf)| (Symbol::from(key.as_ref()), leaf.clone(), exact(leaf)))
                .collect();
            return (columns, None);
        }
        // Ordinary writers and lookup scatter already resolve overlaps.
        // Hand-built physical layouts can also declare a receiver beside
        // its descendants. Resolve those layers in insertion order before
        // a struct consumer sees them as independent paths.
        // The declaration, including its order, is a property of a layout.
        // The masks and live cells can change on each selection.
        thread_local! {
            static RECORD: layout::Site<RecordLayout> = layout::Site::default();
        }
        let bind = || RecordLayout::bind(&self.fields, declaration);
        let layout = RECORD.with(|plan| match declaration {
            Some(_) => plan.bind_ordered(&self.fields, bind),
            None => plan.bind(&self.fields, bind),
        });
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
        let RecordLayout::Fields(names, layers) = &*layout else {
            unreachable!()
        };
        let columns: Vec<_> = self
            .fields
            .iter()
            .zip(names)
            .map(|((_, leaf), name)| (name.clone(), leaf.clone(), exact(leaf)))
            .collect();
        let (columns, insertion) = match layers {
            Some(layers) => layers.resolve(self.rows, columns, |_| false),
            None => (columns, None),
        };
        let Some(slots) = &self.order else {
            return (columns, insertion);
        };
        let order = slots
            .iter()
            .filter_map(|(key, bits)| {
                let slot = self.fields.last_slot(key)?;
                let (name, leaf, _) = &columns[layers.as_ref().map_or(slot, |l| l.position(slot))];
                Some((name.clone(), leaf.clone(), bits.clone()))
            })
            .collect();
        (columns, Some(order))
    }
}

enum RecordLayout {
    Fields(smallvec::SmallVec<[Symbol; 4]>, Option<Box<FieldLayers>>),
    Layered(Box<[Key]>),
}

impl RecordLayout {
    fn bind(fields: &layout::Fields<'_>, declaration: Option<IndependentFields>) -> Self {
        layout::count("record layout fields bound", fields.len());
        let mut layers = None;
        if declaration.is_none() && fields.len() >= 2 {
            let affected = overlaps(fields.iter().map(|(key, _)| key.as_ref()), true);
            if !affected.is_empty() {
                // Repeated declarations alone have one winning payload
                // per row. Only a parent and descendant require edits to
                // a receiver in declaration order.
                if affected.len() > 1 && !overlaps(affected.iter().copied(), false).is_empty() {
                    return Self::Layered(
                        affected
                            .into_iter()
                            .map(|key| Key::from(head(key)))
                            .collect(),
                    );
                }
                layers = Some(Box::new(FieldLayers::bind(
                    fields.iter().map(|(key, _)| key.as_ref()),
                )));
            }
        }
        Self::Fields(
            fields
                .iter()
                .map(|(key, _)| Symbol::from(key.as_ref()))
                .collect(),
            layers,
        )
    }
}

fn owned_cells<'a>(leaf: &Leaf<'a>) -> Leaf<'a> {
    crate::compiled::census::Census::domain(
        "receiver cells owned",
        leaf.len(),
        size_of::<Variable>(),
    );
    let values = Leaf::Any((0..leaf.len()).map(|row| leaf.materialize(row)).collect());
    match leaf.presence(leaf.len()) {
        Some(bits) => masked(values, bits),
        None => values,
    }
}

// Count the prefix actually inspected, including the first hit, without
// putting instrumentation in the scan loop. Only whole-column decisions
// should use this probe. Row decisions use identity's selected traversal.
fn dynamic_cells(values: &[Variable]) -> bool {
    let mut cells = values.iter();
    let found = cells.any(|v| matches!(v, Variable::Object(_) | Variable::Array(_)));
    crate::compiled::census::Census::domain(
        "identity dynamic cells inspected",
        values.len() - cells.len(),
        0,
    );
    found
}

pub(super) fn contains_handles(leaf: &Leaf<'_>) -> bool {
    // Walk structural storage once, crossing item domains without
    // carrying a parent's occurrence into its children. The narrower
    // plain_lists() predicate deliberately stops at those boundaries.
    match leaf {
        Leaf::Object(object) => {
            // Buffer contents are stable. A candidate that can lend a
            // shell must consult its current directory on every visit.
            *object.fixed_handles.get_or_init(|| {
                object
                    .receivers()
                    .any(|field| !field.can_lend() && contains_handles(field))
            }) || object
                .receivers()
                .any(|field| field.can_lend() && contains_handles(field))
        }
        Leaf::Masked(mask) => contains_handles(mask.parts().0),
        Leaf::Scattered(scatter) => contains_handles(scatter.source()),
        Leaf::Picked(pick) => leaf.lent_selection() || contains_handles(pick.parts().0),
        Leaf::Stitched(stitch) => {
            leaf.lent_selection() || stitch.parts().0.iter().any(contains_handles)
        }
        Leaf::Records(records) => records
            .receivers()
            .any(|(_, field, _)| contains_handles(field)),
        Leaf::List(list) => list.has_lent_cells() || contains_handles(&list.child),
        Leaf::Input(input) => dynamic(input.column),
        Leaf::Typed(array) => dynamic(array.column()),
        Leaf::Joined(_) => false,
        Leaf::Any(values) => dynamic_cells(values),
        // A declaration can replace handles. Avoid opening unrelated
        // rows here. The selected probe examines the effective value.
        Leaf::Dated(_) => true,
    }
}

fn dynamic(column: Column<'_>) -> bool {
    match column.values {
        Values::List { child, .. } | Values::Dict { values: child, .. } => dynamic(child.column()),
        Values::Struct { fields, .. } => fields.iter().any(|(_, col)| dynamic(*col)),
        Values::Any(items) => dynamic_cells(items),
        _ => false,
    }
}

#[derive(Default)]
struct Copies {
    // Pin memo keys even when a temporary native container is consumed.
    // A back edge reads null until the new container is complete.
    shared: ahash::HashMap<*const (), (Variable, Variable)>,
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
fn detach(
    value: &Variable,
    seen: &mut Copies,
    hidden: &[&str],
    scalar: &mut impl FnMut(&Variable) -> Variable,
) -> Variable {
    let ptr = match value {
        Variable::Object(o) => (Rc::strong_count(o) > 1).then(|| Rc::as_ptr(o).cast()),
        Variable::Array(a) => (Rc::strong_count(a) > 1).then(|| Rc::as_ptr(a).cast()),
        _ => return scalar(value),
    };
    if let Some(ptr) = ptr {
        use std::collections::hash_map::Entry;
        match seen.shared.entry(ptr) {
            Entry::Occupied(slot) => return slot.get().1.clone(),
            Entry::Vacant(slot) => {
                slot.insert((value.clone(), Variable::Null));
            }
        }
    }
    seen.containers += 1;
    // Only a container re-enters the stack guard. Ordinary publication
    // clones scalars directly. A trace can inspect them during that copy.
    let mut child = |value: &Variable, seen: &mut Copies| match value {
        Variable::Object(_) | Variable::Array(_) => detach(value, seen, hidden, scalar),
        _ => scalar(value),
    };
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
            Variable::from_object(fields.map_values(|v| child(v, seen)))
        }
        Variable::Array(items) => {
            let items = items.borrow();
            seen.slots += items.len();
            Variable::from_array(items.iter().map(|v| child(v, seen)).collect())
        }
        _ => unreachable!(),
    };
    if let Some(ptr) = ptr {
        seen.shared.get_mut(&ptr).unwrap().1 = copy.clone();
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
            // Memoize only during this one merge, before advancing to
            // another ending or releasing the input versions.
            let linked = relink(&next, &mut changes, &mut HashMap::default());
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
        let Some(new @ Variable::Object(updated)) = merge::member(&right, key) else {
            continue;
        };
        if !Rc::ptr_eq(original, updated) {
            changes.insert(Rc::as_ptr(original) as usize, new.clone());
            changed_children(old, new, changes);
        }
    }
}

#[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
fn relink(
    value: &Variable,
    changes: &mut Changes,
    copies: &mut HashMap<usize, Option<Variable>>,
) -> Variable {
    let key = match value {
        Variable::Object(o) => Rc::as_ptr(o) as usize,
        Variable::Array(a) => Rc::as_ptr(a) as usize,
        _ => return value.clone(),
    };
    if let Some(updated) = changes.remove(&key) {
        // A back-reference in the patch sees the previous value. This
        // also applies when the updated object was visited first.
        let active = matches!(&updated, Variable::Object(o)
            if matches!(copies.get(&(Rc::as_ptr(o) as usize)), Some(None)));
        let result = relink(if active { value } else { &updated }, changes, copies);
        changes.insert(key, updated);
        return result;
    }
    if let Some(copy) = copies.get(&key) {
        return copy.clone().unwrap_or(Variable::Null);
    }
    copies.insert(key, None);
    let result = match value {
        Variable::Object(o) => {
            Variable::from_object(o.borrow().map_values(|v| relink(v, changes, copies)))
        }
        Variable::Array(items) => Variable::from_array(
            items
                .borrow()
                .iter()
                .map(|v| relink(v, changes, copies))
                .collect(),
        ),
        _ => unreachable!(),
    };
    copies.insert(key, Some(result.clone()));
    result
}

#[cfg(test)]
mod tests {
    use super::super::{identity, inspect};
    use super::*;
    use crate::compiled::leaf::Records;
    use serde_json::json;

    #[test]
    fn fresh_pass_through_siblings_append_in_rank_order_and_retain_aliases() {
        use inspect::ColumnEvent::Domain;

        let owner = Variable::from(json!({"n":1}));
        let shared = Leaf::Any(Rc::from([owner.clone(), owner.clone()]));
        let number = Leaf::Any(Rc::from([json!(1).into(), json!(2).into()]));
        let base = Data::from_fields(
            2,
            ["a", "b", "c", "d", "gone"]
                .map(|key| (key.into(), number.clone()))
                .to_vec(),
        );
        let prefix = base.fields.prefix();
        let mut patch = Data::from_fields(
            2,
            vec![
                ("p0.value".into(), number.clone()),
                ("p0.link".into(), shared.clone()),
                ("p0.extra".into(), masked(Leaf::nulls(2), vec![2])),
                ("gone".into(), Leaf::nulls(2)),
                ("p1.value".into(), number),
                ("p1.link".into(), shared),
                ("p1.inner.null".into(), Leaf::nulls(2)),
            ],
        );
        let mut sequential = base.clone();
        for (key, value) in &patch.fields {
            if key.contains('.') {
                sequential.write(key.clone(), value.clone());
            } else {
                sequential = sequential.into_patch(&Data::one(key.clone(), value.clone()));
            }
        }
        inspect::record_columns();
        let merged = base.patch(&patch);
        let log = inspect::columns();
        assert!(
            log.contains(&Domain("merge absent top reused", 4)),
            "{log:?}"
        );
        assert!(
            log.contains(&Domain("merge fresh dotted appends", 6)),
            "{log:?}"
        );
        assert!(prefix.matches(&merged.fields, base.fields.len()));
        for row in 0..2 {
            let record = merged.materialize_row(row);
            let value = record.to_value();
            assert_eq!(value, sequential.materialize_row(row).to_value());
            assert!(value.get("gone").is_none());
            assert_eq!(value["p0"].get("extra").is_some(), row == 1);
            assert_eq!(value["p1"]["inner"], json!({"null":null}));
            for path in ["p0.link", "p1.link"] {
                let link = record.dot(path).unwrap();
                assert!(Rc::ptr_eq(
                    &link.as_object().unwrap(),
                    &owner.as_object().unwrap()
                ));
            }
        }
        let mut order = patch.slots();
        order.reverse();
        patch.order = Some(order);
        let ranked = base.patch(&patch).materialize_row(1).as_object().unwrap();
        assert!(ranked
            .borrow()
            .keys()
            .map(|k| k.as_str())
            .eq(["a", "b", "c", "d", "p1", "p0"]));

        patch.order = None;
        inspect::record_columns();
        let mut changed = [0u64];
        let tracked = base.clone().combine_fields(&patch, Some(&mut changed), &[]);
        assert_eq!(changed[0] & 3, 3);
        assert_eq!(
            tracked.materialize_row(0).to_value(),
            merged.materialize_row(0).to_value()
        );
        patch.fields.push(("p0.link".into(), Leaf::nulls(2)));
        let duplicate = base.patch(&patch).materialize_row(0).to_value();
        assert_eq!(duplicate["p0"].get("link"), Some(&json!(null)));
        assert!(!inspect::columns()
            .iter()
            .any(|event| matches!(event, Domain("merge fresh dotted appends", _))));
    }

    #[test]
    fn projected_slots_distinguish_absence_from_receiver_construction() {
        for width in [0, 5] {
            let lookup = |names: &[&str], path: &str| {
                let fields = names
                    .iter()
                    .map(|&name| (Key::from(name), Leaf::nulls(1)))
                    .chain((0..width).map(|i| (format!("cold{i}").into(), Leaf::nulls(1))))
                    .collect();
                let Leaf::Object(object) = Object::record(Data::from_fields(1, fields)) else {
                    unreachable!()
                };
                object.projected_slot(path)
            };
            assert_eq!(lookup(&["a.b"], "a.b"), Some(ObjectSlot::Stored(0)));
            assert_eq!(lookup(&["a.b"], "a.c"), Some(ObjectSlot::Missing));
            assert_eq!(
                lookup(&["a.b"], &DotPath::escape("a.b")),
                Some(ObjectSlot::Missing)
            );
            assert_eq!(lookup(&["a", "a"], "a"), None);
            assert_eq!(lookup(&["a"], "a.b"), None);
            assert_eq!(lookup(&["a.b"], "a"), None);
            assert_eq!(lookup(&["a", "a.b"], "a"), None);
            assert_eq!(lookup(&["a", "a.b"], "a.b"), None);
            assert_eq!(lookup(&[""], "a"), None);
            assert_eq!(lookup(&["a"], ""), None);
        }
    }

    #[test]
    fn array_roots_replace_even_equal_arrays_but_members_preserve_their_receiver() {
        let old = Variable::from(json!([{"v":1}]));
        let new = Variable::from(json!([{"v":1}]));
        let previous = Data::whole(vec![old.clone(), old.clone()]);
        let incoming = Data::whole(vec![new.clone(), new.clone()]);
        let same =
            |a: Variable, b: &Variable| Rc::ptr_eq(&a.as_array().unwrap(), &b.as_array().unwrap());
        let left = previous.root().unwrap();
        let right = incoming.root().unwrap();
        let member =
            Data::one("at".into(), left.clone()).patch(&Data::one("at".into(), right.clone()));
        assert!(same(member.materialize_row(0).dot("at").unwrap(), &old));
        let masked = Data::one("".into(), Leaf::masked(right.clone(), &Rc::from([1])));
        assert!(!masked.array_root());
        let mixed = previous.patch(&masked);
        assert!(same(mixed.materialize_row(0), &new));
        assert!(same(mixed.materialize_row(1), &old));
        let records = Leaf::Records(Rc::new(Records::new(
            2,
            vec![0, 1, 1],
            vec![3],
            Vec::new(),
            None,
        )));
        let arrays = Data::one("".into(), records.clone());
        assert!(previous.patch(&arrays).root().unwrap().same(&records));
        assert!(arrays.into_join().root().unwrap().same(&records));
        for merged in [
            previous.patch(&incoming),
            Data::join(&[previous.clone(), incoming.clone()], false),
            Data::join(std::slice::from_ref(&incoming), true),
        ] {
            let root = merged.root().unwrap();
            assert!(root.same(right));
            let mut returned = Data::from_fields(
                2,
                vec![("all".into(), root.clone()), ("also".into(), right.clone())],
            );
            returned.isolate_output(&[]);
            let row = returned.materialize_row(0);
            let array = row.dot("all").unwrap().as_array().unwrap();
            array.borrow_mut()[0].dot_insert("v", json!(7).into());
            assert_eq!(row.to_value()["also"][0]["v"], 7);
            assert_eq!(returned.materialize_row(1).to_value()["all"][0]["v"], 1);
            assert_eq!(new.to_value()[0]["v"], 1);
        }
    }

    #[test]
    fn structural_identity_follows_selected_record_slots_without_rebuilding_shells() {
        use inspect::ColumnEvent::Domain;

        let target = Variable::from(json!({"n":8}));
        let ids = identity::handles(&Data::whole(vec![target.clone()]), 0);
        let raw = Leaf::Any(Rc::from([
            target.clone(), // absent field
            target.clone(), // null item
            Variable::Null,
            target.clone(), // invalid parent
            Variable::empty_object(),
            Variable::from_array(vec![target.clone()]),
            target, // masked field
        ]));
        let tag = Leaf::masked(raw, &Rc::from([0b0111111]));
        let slot = |mask| (Symbol::from("tag"), tag.clone(), Rc::<[u64]>::from([mask]));
        let records = Records::new(
            4,
            vec![0, 3, 4, 4, 7],
            vec![0b1101],
            vec![slot(0b1111110)],
            Some(Rc::from([0b10])),
        )
        .with_order(Some(vec![slot(0b0011110), slot(0b1100000)]));
        let object = Object::structural(Data::one("items".into(), Leaf::Records(Rc::new(records))));
        let picked = object.pick(&Rc::from([3, 0, 1, 2, 3]));
        let sparse = Leaf::scattered(picked, Rc::from([0, 1, 2, 3, 5]), 6);
        let value = Leaf::stitched(
            vec![sparse, Leaf::nulls(1)],
            Rc::from([(0, 1), (0, 2), (0, 3), (0, 4), (1, 0), (0, 5), (0, 0)]),
        );
        let data = Data::one("cart".into(), value.clone());
        for row in 0..5 {
            assert!(!identity::stores_handle(&value, row));
            assert!(!identity::observes(&data, row, None, &ids));
        }

        // Both positions select the final parent. Publication can stop at
        // the first object. Alias detection needs the other slot as well.
        inspect::record_columns();
        assert!(identity::stores_handle(&value, 5));
        assert!(identity::observes(&data, 6, None, &ids));
        assert_eq!(
            inspect::columns(),
            [
                Domain("identity row cells inspected", 1),
                Domain("identity row cells inspected", 2),
            ]
        );
    }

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
        assert!(Data::merge_field(None, &empty, Some(&[1]))
            .value
            .present_at(0));
        assert!(!Data::field(None, &empty).present_at(0));
    }

    #[test]
    fn disjoint_scalar_cells_extend_a_private_route_and_keep_ranks() {
        use inspect::ColumnEvent::Domain;
        let mut data = Data::empty(66);
        let numbers = |n: usize| Leaf::Any(vec![Variable::from(json!(9)); n].into());
        data.write_rows("a".into(), &[0, 62], numbers(2));
        data.write_rows("a".into(), &[65], numbers(1));
        data.write("b".into(), numbers(66));
        let old = data.fields[0].1.field_presence().unwrap();
        inspect::record_columns();
        data.write_rows("a".into(), &[1, 63, 64], numbers(3));
        let log = inspect::columns();
        assert!(
            log.contains(&Domain("scalar route holes filled", 3)),
            "{log:?}"
        );
        let new = data.fields[0].1.field_presence().unwrap();
        assert_eq!(&*old, &[1 | (1 << 62), 2]);
        assert_eq!(&*new, &[3 | (3 << 62), 3]);
        let render = |row| serde_json::to_string(&data.materialize_row(row)).unwrap();
        assert_eq!(render(0), r#"{"a":9,"b":9}"#);
        assert_eq!(render(64), r#"{"b":9,"a":9}"#);
        assert_eq!(render(2), r#"{"b":9}"#);
        let missing: Vec<_> = (2..62).collect();
        data.write_rows("a".into(), &missing, numbers(missing.len()));
        assert!(data.fields[0].1.field_presence().is_none());
        assert_eq!(data.materialize_row(61).to_value(), json!({"b":9, "a":9}));
    }

    #[test]
    fn scalar_routes_never_edit_a_snapshot_or_extend_over_an_existing_value() {
        use inspect::ColumnEvent::Domain;
        let value = |n: i64| Leaf::Any(Rc::from([Variable::from(json!(n))]));
        let mut data = Data::empty(5);
        data.write_rows("a".into(), &[1], value(1));
        data.write_rows("a".into(), &[4], value(4));
        let snapshot = data.clone();
        inspect::record_columns();
        data.write_rows("a".into(), &[0], value(0));
        data.write_rows("a".into(), &[1], value(8));
        data.write_rows("a".into(), &[3], masked(value(3), vec![0]));
        let log = inspect::columns();
        assert!(
            !log.iter()
                .any(|e| matches!(e, Domain("scalar route holes filled", _))),
            "{log:?}"
        );
        assert_eq!(snapshot.materialize_row(0).to_value(), json!({}));
        assert_eq!(snapshot.materialize_row(1).to_value(), json!({"a":1}));
        assert_eq!(data.materialize_row(0).to_value(), json!({"a":0}));
        assert_eq!(data.materialize_row(1).to_value(), json!({"a":8}));
        assert_eq!(data.materialize_row(3).to_value(), json!({}));
        data.write_rows("a".into(), &[2], Leaf::Any(Rc::from([Variable::Null])));
        assert_eq!(data.materialize_row(2).to_value(), json!({"a":null}));
    }

    #[test]
    fn sparse_table_results_keep_hit_positions_through_join_and_ending() {
        use inspect::ColumnEvent::Domain;

        let rows = 130;
        let batch = |name: &str, at: Rc<[usize]>| {
            let values = Leaf::input(Column::new(Values::I64(&[1, 2, 3])), 3);
            let mut field = Data::weave(rows, vec![(at.clone(), Data::one(name.into(), values))]);
            field.nulls = Some(Bits::of(rows, |row| !at.contains(&row)).into());
            field
        };
        inspect::record_columns();
        let first = batch("left", Rc::from([3, 63, 129]));
        let second = batch("right", Rc::from([1, 63, 64]));
        let result = Data::join(&[first, second], false).into_ending();
        let log = inspect::columns();
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("fresh scatter rows", 3))
                .count(),
            2,
            "{log:?}"
        );
        assert!(
            log.contains(&Domain("compact fresh field rows", 3)),
            "{log:?}"
        );
        assert!(
            !log.iter().any(|e| matches!(
                e,
                Domain(
                    "stitched field presence" | "full scatter" | "field merge masks",
                    _
                )
            )),
            "{log:?}"
        );
        for (row, want) in [
            (0, json!({})),
            (1, json!({"right":1})),
            (3, json!({"left":1})),
            (63, json!({"left":2, "right":2})),
            (64, json!({"right":3})),
            (129, json!({"left":3})),
        ] {
            assert_eq!(result.materialize_row(row).to_value(), want);
        }
    }

    #[test]
    fn sparse_join_reuses_complete_writer_coordinates_and_ends_only_selected_rows() {
        use inspect::ColumnEvent::Domain;

        let rows = 4096;
        let owner = Variable::from(json!({"n":1}));
        let cells = Leaf::Any(Rc::from([owner.clone(), Variable::Null, owner.clone()]));
        let selected: Rc<[usize]> = Rc::from([1, 63, 64]);
        inspect::record_columns();
        let mut source = Data::empty(rows);
        source.scatter(
            &selected,
            Data::from_fields(3, vec![("a".into(), cells.clone()), ("b".into(), cells)]),
        );
        let left: Rc<[usize]> = Rc::from([1, 64]);
        let right: Rc<[usize]> = Rc::from([63]);
        let mut one = source.borrow_rows(&left);
        one.fields.push(("other".into(), Leaf::nulls(2)));
        let mut two = source.borrow_rows(&right);
        two.order = Some(vec![
            ("b".into(), Rc::from([1])),
            ("a".into(), Rc::from([1])),
        ]);
        let result = Data::projections(
            rows,
            vec![
                (right, two),
                (left, one),
                (Rc::from([2048]), Data::empty(1)),
            ],
        );
        for key in ["a", "b"] {
            assert!(result
                .materialize_field(key)
                .same(&source.materialize_field(key)));
        }
        let earlier = result.clone();
        let mut output = result.into_ending();
        let log = inspect::columns();
        for name in [
            "fresh scatter rows",
            "sparse field rows rejoined",
            "compact fresh field rows",
        ] {
            assert_eq!(
                log.iter().filter(|e| **e == Domain(name, 3)).count(),
                2,
                "{name} {log:?}"
            );
        }
        assert!(
            !log.iter().any(|event| matches!(
                event,
                Domain(
                    "join output mapping" | "stitched field presence" | "full scatter",
                    _
                ) | Domain("field merge masks", 4096)
            )),
            "{log:?}"
        );
        let prior = earlier.materialize_row(63).as_object().unwrap();
        assert!(prior.borrow().keys().map(|k| k.as_str()).eq(["b", "a"]));
        assert_eq!(output.materialize_row(63).to_value(), json!({}));
        assert_eq!(output.materialize_row(2048).to_value(), json!({}));
        assert!(!output.materialize_field("a").present_at(0));
        output.isolate_output(&[]);
        let first = output.materialize_row(1);
        first.dot("a").unwrap().dot_insert("n", json!(9).into());
        assert_eq!(first.to_value()["b"]["n"], 9);
        assert_eq!(output.materialize_row(64).to_value()["a"]["n"], 1);
        assert_eq!(owner.to_value()["n"], 1);
    }

    #[test]
    fn disjoint_returns_share_only_compact_routes_through_join_and_publication() {
        use crate::compiled::leaf::ColumnBuilder;
        use inspect::ColumnEvent::Domain;

        let rows = 4096;
        let first: Rc<[usize]> = Rc::from([1, 64]);
        let second: Rc<[usize]> = Rc::from([63, 4095]);
        let values = Leaf::input(Column::new(Values::I64(&[1, 2])), 2);
        let mut nullable = ColumnBuilder::default();
        nullable.push_null();
        nullable.push_scaled(4, 0);
        let sparse = Leaf::input(Column::with_validity(Values::I64(&[3, 4]), &[1], 0), 2);
        let mut source = Data::empty(rows);
        inspect::record_columns();
        source.scatter(
            &first,
            Data::from_fields(2, vec![("a".into(), values.clone()), ("b".into(), values)]),
        );
        let previous = source.clone();
        source.scatter(
            &second,
            Data::from_fields(
                2,
                vec![
                    ("b".into(), sparse),
                    ("a".into(), Leaf::typed(nullable.finish())),
                ],
            ),
        );
        let result = Data::projections(
            rows,
            vec![
                (second.clone(), source.borrow_rows(&second)),
                (first.clone(), source.borrow_rows(&first)),
                (Rc::from([2048]), Data::empty(1)),
            ],
        );
        for key in ["a", "b"] {
            assert!(result
                .materialize_field(key)
                .same(&source.materialize_field(key)));
        }
        let earlier = result.clone();
        let output = result.into_ending();
        let log = inspect::columns();
        for (name, count) in [
            ("scatter union rows", 1),
            ("scatter union field rows", 2),
            ("sparse field rows rejoined", 2),
            ("compact fresh field rows", 2),
        ] {
            assert_eq!(
                log.iter().filter(|e| **e == Domain(name, 4)).count(),
                count,
                "{log:?}"
            );
        }
        assert!(
            !log.iter().any(|event| matches!(
                event,
                Domain(
                    "stitched field presence" | "full scatter" | "field merge masks",
                    4096
                ) | Domain("woven cells", _)
            )),
            "{log:?}"
        );
        assert_eq!(previous.materialize_row(63).to_value(), json!({}));
        assert_eq!(
            earlier.materialize_row(63).to_value(),
            json!({"b":3, "a":null})
        );
        let row = earlier.materialize_row(63).as_object().unwrap();
        assert!(row.borrow().keys().map(|k| k.as_str()).eq(["b", "a"]));
        assert!(!earlier.materialize_field("b").present_at(4095));
        for (row, want) in [
            (1, json!({"a":1, "b":1})),
            (63, json!({"b":3})),
            (64, json!({"a":2, "b":2})),
            (2048, json!({})),
            (4095, json!({"a":4})),
        ] {
            assert_eq!(output.materialize_row(row).to_value(), want);
        }
    }

    #[test]
    fn scatter_union_requires_matching_prior_ordinals_for_siblings() {
        use inspect::ColumnEvent::Domain;

        let values = Leaf::input(Column::new(Values::I64(&[1, 2])), 2);
        let a = Leaf::scattered(values.clone(), Rc::from([1, 64]), 128);
        let b = Leaf::scattered(values.clone(), Rc::from([2, 64]), 128);
        let mut data = Data::from_fields(128, vec![("a".into(), a), ("b".into(), b)]);
        inspect::record_columns();
        data.scatter(
            &Rc::from([63, 90]),
            Data::from_fields(2, vec![("a".into(), values.clone()), ("b".into(), values)]),
        );
        assert_eq!(
            inspect::columns()
                .iter()
                .filter(|e| **e == Domain("scatter union field rows", 4))
                .count(),
            1
        );
        assert_eq!(data.materialize_row(1).to_value(), json!({"a":1}));
        assert_eq!(data.materialize_row(2).to_value(), json!({"b":1}));
        assert_eq!(data.materialize_row(63).to_value(), json!({"a":1,"b":1}));
    }

    #[test]
    fn third_return_flattens_the_compact_pair_without_reusing_its_map() {
        use crate::compiled::leaf::ColumnBuilder;
        use inspect::ColumnEvent::Domain;

        let mut pair = Data::empty(128);
        for (at, values) in [([1, 64], &[1, 2]), ([63, 90], &[3, 4])] {
            let leaf = Leaf::input(Column::new(Values::I64(values)), 2);
            pair.scatter(&Rc::from(at), Data::one("n".into(), leaf));
        }
        assert!(matches!(pair.fields[0].1, Leaf::Scattered(_)));
        inspect::record_columns();
        for row in [62, 63] {
            let mut next = ColumnBuilder::default();
            next.push_null();
            next.push_scaled(5, 0);
            let mut data = pair.clone();
            data.scatter(
                &Rc::from([row, 127]),
                Data::one("n".into(), Leaf::typed(next.finish())),
            );
            assert!(matches!(data.fields[0].1, Leaf::Stitched(_)));
            assert_eq!(data.materialize_row(row).to_value(), json!({"n":null}));
            assert_eq!(data.materialize_row(64).to_value(), json!({"n":2}));
            assert_eq!(data.materialize_row(127).to_value(), json!({"n":5}));
            assert_eq!(data.materialize_row(91).to_value(), json!({}));
            assert_eq!(
                data.into_ending().materialize_row(row).to_value(),
                json!({})
            );
        }
        assert_eq!(pair.materialize_row(63).to_value(), json!({"n":3}));
        assert!(!inspect::columns()
            .iter()
            .any(|e| matches!(e, Domain("scatter union rows", _))));
    }

    #[test]
    fn intersecting_unordered_and_mutable_returns_keep_original_scatter_semantics() {
        use inspect::ColumnEvent::Domain;

        let values = Leaf::input(Column::new(Values::I64(&[1, 2])), 2);
        let mut source = Data::empty(128);
        source.scatter(&Rc::from([1, 64]), Data::one("n".into(), values));
        inspect::record_columns();
        for (at, row, want) in [([1, 63], 1, 3), ([63, 63], 63, 4), ([63, 2], 2, 4)] {
            let mut data = source.clone();
            let next = Leaf::input(Column::new(Values::I64(&[3, 4])), 2);
            data.scatter(&Rc::from(at), Data::one("n".into(), next));
            assert_eq!(data.materialize_row(row).to_value(), json!({"n":want}));
            assert_eq!(data.materialize_row(64).to_value(), json!({"n":2}));
        }
        let owner = Variable::from(json!({"v":1}));
        let cells = Leaf::Any(Rc::from([owner.clone(), owner.clone()]));
        source.scatter(&Rc::from([2, 63]), Data::one("n".into(), cells));
        owner.dot_insert("v", json!(7).into());
        assert_eq!(source.materialize_row(63).to_value(), json!({"n":{"v":7}}));
        assert!(!inspect::columns()
            .iter()
            .any(|e| matches!(e, Domain("scatter union rows", _))));
    }

    #[test]
    fn scatter_rejects_repetition_and_a_partial_rejoin_cannot_expose_an_omitted_row() {
        use inspect::ColumnEvent::Domain;

        let values = Leaf::Any(Rc::from([
            json!(2).into(),
            json!(3).into(),
            json!(4).into(),
        ]));
        inspect::record_columns();
        let mut repeated = Data::empty(66);
        repeated.scatter(
            &Rc::from([64, 1, 64]),
            Data::one("n".into(), values.clone()),
        );
        assert_eq!(repeated.materialize_row(64).to_value(), json!({"n":4}));
        assert_eq!(repeated.materialize_row(1).to_value(), json!({"n":3}));
        assert!(!inspect::columns()
            .iter()
            .any(|e| matches!(e, Domain("fresh scatter rows", _))));

        let mut source = Data::empty(66);
        source.scatter(&Rc::from([1, 63, 64]), Data::one("n".into(), values));
        let project = |row| {
            let at: Rc<[usize]> = Rc::from([row]);
            let part = source.borrow_rows(&at);
            (at, part)
        };
        inspect::record_columns();
        let result = Data::projections(
            66,
            vec![project(64), project(1), (Rc::from([63]), Data::empty(1))],
        );
        let log = inspect::columns();
        assert!(!log
            .iter()
            .any(|e| matches!(e, Domain("sparse field rows rejoined", _))));
        assert!(!result.materialize_field("n").present_at(63));
        assert_eq!(result.materialize_row(64).to_value(), json!({"n":4}));
        assert_eq!(source.materialize_row(63).to_value(), json!({"n":3}));
    }

    #[test]
    fn disjoint_waves_share_ordinals_and_keep_parent_nulls_and_field_ranks() {
        use inspect::ColumnEvent::Domain;

        let field = |name: &str, a: i64, b: i64| {
            let values = Leaf::Any(Rc::from([json!(a).into(), json!(b).into()]));
            (Key::from(name), values)
        };
        for reverse in [false, true] {
            let left = Data::from_fields(2, vec![field("a", 1, 2), field("b", 3, 4)]);
            let fields = if reverse {
                vec![field("b", 7, 8), field("a", 5, 6)]
            } else {
                vec![field("a", 5, 6), field("b", 7, 8)]
            };
            let mut right = Data::from_fields(2, fields);
            right.nulls = Some(Rc::from([2]));
            let groups = vec![(Rc::from([3, 0]), left), (Rc::from([2, 1]), right)];
            inspect::record_columns();
            let result = Data::projections(4, groups);
            let log = inspect::columns();
            assert_eq!(
                log.iter()
                    .filter(|e| **e == Domain("partition typed rows", 4))
                    .count(),
                2
            );
            assert!(
                !log.iter().any(|e| matches!(
                    e,
                    Domain(
                        "join output mapping" | "choice scaled destination" | "woven cells",
                        _
                    )
                )),
                "{log:?}"
            );
            assert_eq!(result.materialize_row(0).to_value(), json!({"a":2,"b":4}));
            assert_eq!(result.materialize_row(1), Variable::Null);
            let row = result.materialize_row(2);
            assert_eq!(row.to_value(), json!({"a":5,"b":7}));
            let text = row.to_string();
            assert_eq!(
                text.find(r#""b""#).unwrap() < text.find(r#""a""#).unwrap(),
                reverse
            );
            assert_eq!(result.materialize_row(3).to_value(), json!({"a":1,"b":3}));
        }
    }

    #[test]
    fn sparse_scalar_siblings_share_one_mask_across_waves_and_trace() {
        use super::super::{observation::View, Closed};
        use inspect::ColumnEvent::Domain;

        for (aligned, projection) in [(true, false), (false, false), (false, true)] {
            let left = Data::from_fields(
                2,
                vec![
                    (
                        "grade".into(),
                        Leaf::Any(Rc::from([json!("A").into(), Variable::Null])),
                    ),
                    (
                        "score".into(),
                        Leaf::Any(Rc::from([json!(99).into(), json!(91).into()])),
                    ),
                ],
            );
            let mut right = Data::from_fields(
                2,
                vec![
                    (
                        "grade".into(),
                        Leaf::Any(Rc::from([json!("B").into(), json!("B").into()])),
                    ),
                    (
                        "score".into(),
                        Leaf::Any(Rc::from([json!(85).into(), json!(76).into()])),
                    ),
                ],
            );
            if !aligned {
                right.fields.push(("extra".into(), Leaf::nulls(2)));
            }
            let parts: Vec<(Rc<[usize]>, _)> =
                vec![(Rc::from([0, 63]), left), (Rc::from([65, 64]), right)];
            let hole = if !aligned && !projection {
                json!(null)
            } else {
                json!({})
            };
            let mut expected = vec![hole; 67];
            for (at, part) in &parts {
                for (i, &row) in at.iter().enumerate() {
                    expected[row] = part.materialize_row(i).to_value();
                }
            }
            inspect::record_columns();
            let data = if projection {
                Data::projections(67, parts)
            } else {
                Data::weave(67, parts)
            };
            let grade = data.materialize_field("grade");
            let score = data.materialize_field("score");
            let (Leaf::Masked(a), Leaf::Masked(b)) = (&grade, &score) else {
                panic!("sparse fields must have an outer presence mask");
            };
            assert!(Rc::ptr_eq(a.parts().1, b.parts().1));
            assert_eq!(grade.presence(67).unwrap(), [1 | (1u64 << 63), 3]);
            assert!(grade.present_at(63));
            assert!(!grade.present_at(62));
            let log = inspect::columns();
            let count = |event| log.iter().filter(|e| **e == event).count();
            assert_eq!(count(Domain("partition presence words", 2)), 1, "{log:?}");
            assert_eq!(count(Domain("partition presence reused", 1)), 1);
            assert_eq!(count(Domain("sparse partition rows", 4)), 2);
            assert_eq!(count(Domain("join output mapping", 67)), 0);
            assert_eq!(count(Domain("choice scaled destination", 67)), 0);
            assert_eq!(count(Domain("choice text keys", 67)), 0);

            let trace = View::capture(&data, &Closed);
            for (row, expected) in expected.into_iter().enumerate() {
                assert_eq!(data.materialize_row(row).to_value(), expected, "row {row}");
                assert_eq!(trace.at(row).to_value(), expected, "trace row {row}");
            }
            assert!(grade.null(63) && grade.null(62));
            assert_eq!(
                score.materialize_column().variable(64).to_value(),
                json!(76)
            );
        }
    }

    #[test]
    fn sparse_receiver_and_missing_group_keep_their_routes() {
        use inspect::ColumnEvent::Domain;
        let object = Variable::from(json!({"n":1}));
        let part = |with_value: bool| {
            let mut data = Data::one("obj".into(), Leaf::Any(Rc::from([object.clone()])));
            if with_value {
                data.fields.push(("value".into(), Leaf::nulls(1)));
            }
            data
        };
        inspect::record_columns();
        let result = Data::weave(
            67,
            vec![
                (Rc::from([63]), part(true)),
                (Rc::from([64]), part(false)),
                (Rc::from([65]), part(true)),
            ],
        );
        let work = inspect::columns();
        assert!(work.contains(&Domain("join output mapping", 67)));
        assert!(!work
            .iter()
            .any(|e| matches!(e, Domain("partition presence words", _))));
        let value = result.materialize_field("value");
        assert!(value.present_at(63) && !value.present_at(64) && value.present_at(65));
        let receiver = result.materialize_field("obj");
        for row in [63, 64, 65] {
            assert!(Rc::ptr_eq(
                &receiver.materialize(row).as_object().unwrap(),
                &object.as_object().unwrap()
            ));
        }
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
    fn ranked_execution_waves_keep_nested_lists_lent_aliases_and_null_holes() {
        use crate::compiled::leaf::List;
        use inspect::ColumnEvent::Domain;

        let nested = |n: i64| {
            let values = Leaf::Any(Rc::from([
                json!(n).into(),
                json!(n + 1).into(),
                Variable::Null,
            ]));
            let hits = Records::new(
                2,
                vec![0, 1, 3],
                vec![3],
                vec![("score".into(), values, Rc::from([7]))],
                None,
            );
            List::leaf(
                Leaf::Records(Rc::new(hits)),
                Rc::from([0, 1, 2]),
                Rc::from([3]),
            )
        };
        let list = nested(10);
        let owner = Rc::new(());
        let held = list.lane_value(&owner, 1, None).as_array().unwrap();
        let mut left = Data::from_fields(
            2,
            vec![
                ("dst.hits".into(), list.clone()),
                ("tag".into(), Leaf::nulls(2)),
                ("copy".into(), list),
            ],
        );
        left.order = Some(vec![
            ("dst.hits".into(), Rc::from([1])),
            ("tag".into(), Rc::from([3])),
            ("dst.hits".into(), Rc::from([2])),
            ("copy".into(), Rc::from([3])),
        ]);
        let mut right = Data::from_fields(
            2,
            vec![
                ("tag".into(), Leaf::nulls(2)),
                ("dst.hits".into(), nested(20)),
                ("extra".into(), Leaf::nulls(2)),
            ],
        );
        right.nulls = Some(Rc::from([2]));
        let sparse = Data::one("tag".into(), Leaf::nulls(1));
        let waves: Vec<(Rc<[usize]>, _)> = vec![
            (Rc::from([65, 0]), left),
            (Rc::from([1, 64]), right),
            (Rc::from([2]), sparse),
        ];
        let mut expected = vec![Variable::Null; 67];
        for (positions, data) in &waves {
            for (i, &row) in positions.iter().enumerate() {
                expected[row] = data.materialize_row(i);
            }
        }
        inspect::record_columns();
        let result = Data::weave(67, waves);
        let work = inspect::columns();
        assert!(work.contains(&Domain("wave rows ranked", 5)), "{work:?}");
        assert!(work.contains(&Domain("wave order slots", 7)), "{work:?}");
        assert_eq!(
            work.iter()
                .filter(|e| **e == Domain("join output mapping", 67))
                .count(),
            1
        );
        assert!(
            !work.iter().any(|e| matches!(
                e,
                Domain(
                    "join groups"
                        | "wave rows materialized"
                        | "record row materialized"
                        | "list items materialized"
                        | "record item objects"
                        | "list dense cells"
                        | "woven cells",
                    _
                )
            )),
            "{work:?}"
        );
        assert!(result.root().is_none());
        for (row, want) in expected.iter().enumerate() {
            assert_eq!(
                result.materialize_row(row).to_string(),
                want.to_string(),
                "{row}"
            );
        }
        let dst = result.materialize_field("dst.hits");
        assert!(!dst.present_at(2));
        assert!(!dst.present_at(66));
        assert!(result.materialize_field("extra").present_at(1));
        let copy = result.materialize_field("copy");
        for field in [&dst, &copy] {
            assert!(Rc::ptr_eq(
                &field.lane_value(&owner, 0, None).as_array().unwrap(),
                &held
            ));
        }
        held.borrow_mut().clear();
        assert_eq!(
            result.materialize_row(0).to_value(),
            json!({"tag":null,"dst":{"hits":[]},"copy":[]})
        );
        let joined = result.into_join();
        for row in [3, 64, 66] {
            assert_eq!(joined.materialize_row(row).to_value(), json!({}));
        }
    }

    #[test]
    fn unaligned_waves_keep_opaque_overlapping_and_duplicate_writes_in_row_order() {
        use inspect::ColumnEvent::Domain;

        let value = || Leaf::Any(Rc::from([Variable::Bool(true)]));
        for first in [
            Data::whole(vec![json!(["opaque"]).into()]),
            Data::one("dst".into(), value()),
            Data::from_fields(1, vec![("x".into(), value()), ("x".into(), Leaf::nulls(1))]),
        ] {
            let next = Data::one("dst.hits".into(), value());
            let expected = [
                next.materialize_row(0),
                Variable::Null,
                first.materialize_row(0),
            ];
            inspect::record_columns();
            let result = Data::weave(3, vec![(Rc::from([2]), first), (Rc::from([0]), next)]);
            let work = inspect::columns();
            assert!(
                work.contains(&Domain("wave rows materialized", 2)),
                "{work:?}"
            );
            assert!(!work
                .iter()
                .any(|e| matches!(e, Domain("wave rows ranked", _))));
            assert!(result.root().is_some());
            for (row, want) in expected.iter().enumerate() {
                assert_eq!(result.materialize_row(row).to_string(), want.to_string());
            }
        }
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
    fn layered_replacements_do_not_follow_the_original_duplicate_shape() {
        use zen_types::variable::{Shape, VariableMap};
        let x = Symbol::from("x");
        let duplicate = Shape::of([&x, &x]);
        let short = Variable::from_object(VariableMap::from_shape(
            duplicate.clone(),
            [json!(1).into()],
        ));
        let base = [short.clone()];
        let columns = Columns::new(1)
            .column("p", Column::new(Values::Any(&base)))
            .column("p.x", Column::new(Values::I64(&[2])));
        let row = Data::input(&columns).materialize_row(0);
        assert_eq!(row.to_value(), json!({"p":{"x":2}}));
        assert_eq!(row.dot("p.x").unwrap().to_value(), json!(2));
        let p = row.dot("p").unwrap().as_object().unwrap();
        assert!(p.borrow().keys().eq([&x]));

        // Revisit the repaired child alongside an ordinary sibling with
        // the same shape and a third child with two real occupied slots.
        let parent = Variable::from(json!({"ordinary":{"x":1}}));
        parent.dot_insert("short", short.clone());
        parent.dot_insert(
            "both",
            Variable::from_object(VariableMap::from_shape(
                duplicate.clone(),
                [json!(1).into(), json!(9).into()],
            )),
        );
        let nested = [parent];
        let columns = Columns::new(1)
            .column("p", Column::new(Values::Any(&nested)))
            .column("p.short.x", Column::new(Values::I64(&[2])))
            .column("p.ordinary.x", Column::new(Values::I64(&[4])))
            .column("p.both.x", Column::new(Values::I64(&[5])))
            .column("p.short.x", Column::new(Values::I64(&[3])));
        let row = Data::input(&columns).materialize_row(0);
        assert_eq!(row.dot("p.short.x").unwrap().to_value(), json!(3));
        let fixed = row.dot("p.short").unwrap().as_object().unwrap();
        assert!(fixed.borrow().keys().eq([&x]));
        let ordinary = row.dot("p.ordinary").unwrap().as_object().unwrap();
        assert!(ordinary.borrow().keys().eq([&x]));
        assert_eq!(row.dot("p.ordinary.x").unwrap().to_value(), json!(4));
        let both = row.dot("p.both").unwrap().as_object().unwrap();
        assert!(both.borrow().keys().eq([&x, &x]));
        assert_eq!(row.dot("p.both.x").unwrap().to_value(), json!(5));
        assert_eq!(
            row.to_value(),
            json!({"p":{"short":{"x":3},"ordinary":{"x":4},"both":{"x":9}}})
        );
        assert_eq!(short.dot("x").unwrap().to_value(), json!(1));
    }

    #[test]
    fn layered_inputs_repair_only_the_receivers_touched_by_an_edit() {
        use zen_types::variable::{Shape, VariableMap};
        let short =
            Variable::from_object(VariableMap::from_shape(Shape::of(&[Symbol::from("x")]), []));
        let base = [Variable::from_object(VariableMap::from_shape(
            Shape::of(&[Symbol::from("inner"), Symbol::from("missing")]),
            [short],
        ))];
        let extra = [Variable::from_object(VariableMap::from_shape(
            Shape::root(),
            [Variable::Bool(false)],
        ))];
        let columns = Columns::new(1)
            .column("p", Column::new(Values::Any(&base)))
            .column("p.missing.y", Column::new(Values::I64(&[1])))
            .column("p.inner.x", Column::new(Values::I64(&[2])))
            .column("q", Column::new(Values::Any(&extra)))
            .column("q.add", Column::new(Values::I64(&[3])));
        let row = Data::input(&columns).materialize_row(0);
        assert_eq!(
            row.to_value(),
            json!({"p":{"inner":{"x":2},"missing":{"y":1}},"q":{"add":3}})
        );
        assert_eq!(base[0].to_value(), json!({"inner":{}}));
        assert_eq!(extra[0].to_value(), json!({}));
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
    fn narrow_collect_declarations_share_long_symbols_but_keep_live_masks_and_order() {
        let key = Key::from("long_collect_field_that_requires_shared_storage");
        let tag = Key::from("tag");
        let linked = IndependentFields::link([key.as_ref(), tag.as_ref()].into_iter()).unwrap();
        let mut data = Data::from_fields(
            2,
            vec![(key.clone(), Leaf::nulls(2)), (tag.clone(), Leaf::nulls(2))],
        );
        for (at, value, mask) in [(0, 1, 1u64), (1, 2, 2), (0, 3, 3), (1, 4, 1)] {
            if data.fields[at].0 != key {
                data.fields.swap(0, 1);
            }
            let leaf = Leaf::Any(vec![Variable::from(json!(value)); 2].into());
            *data.fields.leaf_mut(at) = Leaf::masked(leaf, &Rc::from([mask]));
            layout::record();
            let (fields, order) = data.collect_fields(Some(linked));
            let log = layout::counts();
            assert!(order.is_none());
            assert_eq!(fields[at].0.as_str(), key.as_ref());
            assert_eq!(fields[1 - at].0.as_str(), tag.as_ref());
            assert_eq!(fields[at].2.as_ref(), &[mask]);
            let row = mask.trailing_zeros() as usize;
            assert_eq!(fields[at].1.materialize(row).to_value(), value);
            assert_eq!(log.contains(&("record layout fields bound", 2)), value <= 2);
            assert_eq!(log.contains(&("layout binding hit", 1)), value > 2);
        }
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
    fn replacements_share_presence_without_losing_deleted_or_reinserted_ranks() {
        use inspect::ColumnEvent::Domain;
        let source = Leaf::stitched(
            vec![Leaf::nulls(1), absent(1)],
            (0..130).map(|i| (i % 2, 0)).collect(),
        );
        let first = source.pick(&Rc::from([0, 1, 64, 65]));
        let second = source.pick(&Rc::from([1, 0, 64, 65]));
        let mut data = Data::from_fields(
            4,
            vec![
                ("a".into(), first.clone()),
                ("b".into(), Leaf::nulls(4)),
                ("c".into(), Leaf::nulls(4)),
            ],
        );
        inspect::record_columns();
        // Delete row zero while adding row one on the first rank split.
        data.write("a".into(), second.clone());
        assert_eq!(first.presence(4), Some(vec![5]));
        assert!(Rc::ptr_eq(&exact(&second), &exact(&data.fields[0].1)));
        let original = data.slots();
        assert!(Rc::ptr_eq(&original[1].1, &original[2].1));
        let log = inspect::columns();
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("selected field presence", 4))
                .count(),
            2,
            "{log:?}"
        );
        assert!(!log
            .iter()
            .any(|e| matches!(e, Domain("stitched field presence", _))));
        let render =
            |data: &Data<'_>, row| serde_json::to_string(&data.materialize_row(row)).unwrap();
        assert_eq!(render(&data, 0), r#"{"b":null,"c":null}"#);
        assert_eq!(render(&data, 1), r#"{"b":null,"c":null,"a":null}"#);
        assert_eq!(render(&data, 2), r#"{"a":null,"b":null,"c":null}"#);
        data.write("b".into(), first);
        data.write("b".into(), Leaf::nulls(4));
        assert_eq!(render(&data, 1), r#"{"c":null,"a":null,"b":null}"#);
        assert_eq!(original[1].1.as_ref(), &[15]);

        inspect::record_columns();
        let full = exact(&source);
        assert!(Rc::ptr_eq(&full, &exact(&source.clone())));
        let repeated = source.pick(&Rc::from([65, 64, 64, 1]));
        assert_eq!(repeated.presence(4), Some(vec![6]));
        assert_eq!(second.presence(4), Some(vec![6]));
        let log = inspect::columns();
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("stitched field presence", 130))
                .count(),
            1
        );
        assert!(!log
            .iter()
            .any(|e| matches!(e, Domain("selected field presence", _))));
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
