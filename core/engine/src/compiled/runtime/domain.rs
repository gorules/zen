//! A map owns the mapping from each compact child row to the row and local
//! index in its immediate caller. Applying this same mapping at each call
//! depth composes selection, zero-length lists, faults and observation.
use super::bindings::Projection;
use super::effects::ItemShells;
use super::layout::{self, Item};
use super::{proof, Data, Key};
use crate::compiled::census::Census;
use crate::compiled::core::list::{Layout, Offsets, Positions};
use crate::compiled::leaf::{
    Bits, ColumnBuilder, Leaf, List, ListComparison, ListMask, ListParents, NativeLayout,
    NativeRows, Records, Shape, Stitched, Store,
};
use crate::compiled::shred::{too_sparse, Members};
use smallvec::SmallVec;
use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use zen_expression::lane::{Column, Values};
use zen_expression::Variable;
use zen_types::path::DotPath;
use zen_types::variable::VariableMap;

pub(super) enum PeerAccess {
    Fields,
    Groups(Vec<usize>),
    Ordered,
}

// The proof permits direct member stores. The mask belongs to this
// opening, never to the layout or the linked instruction. A null still
// participates in Lane, error ordering and trace, but has no store.
struct Member<'a> {
    proof: proof::Member,
    writable: Option<Rc<[u64]>>,
    native: Option<Leaf<'a>>,
}

pub(crate) struct Domain<'a> {
    pub items: Data<'a>,
    // Installed only when this exact selection opened independent shells.
    // Native structs have none to alias. Dynamic shells first have to pass
    // promotion, including the caller's live alias and history checks.
    member: Option<Member<'a>>,
    pub(super) offsets: Rc<Offsets>,
    parent_mask: ListMask,
    // A default makes the output span valid without proving the input
    // field existed. A new occurrence needs the parent's insertion rank.
    defaulted: bool,
    singles: Vec<u64>,
    named: bool,
    // An optional receiver of another type is untouched by a named map.
    untouched: Option<Leaf<'a>>,
    pub(super) owner_store: bool,
    staged: bool,
    pending: Vec<Deferred>,
}

// One direct return and one point load can share an item without giving
// Lane all the other payloads. Lane resolves the subscript on its actual
// mask. Keep the resulting handles in absolute item coordinates, including
// when only a descendant survives in an output.
pub(super) enum IndexedReturn<'a> {
    Direct(IndexedPiece<'a>),
    Joined {
        route: Rc<Stitched<'a>>,
        pieces: Vec<IndexedPiece<'a>>,
    },
}

pub(super) struct IndexedPiece<'a> {
    items: Leaf<'a>,
    captured: RefCell<(Vec<usize>, Vec<Variable>)>,
}

impl<'a> IndexedPiece<'a> {
    fn new(items: Leaf<'a>) -> Self {
        Self {
            items,
            captured: Default::default(),
        }
    }

    fn bind(source: &Leaf<'a>, owner: Option<&Rc<()>>) -> Option<Self> {
        let items = match source {
            // A dense adapter can already have lent a list or item.
            Leaf::List(list) if !list.has_lent_cells() => list.child.clone(),
            Leaf::Records(records) => {
                // A previous instruction may already have handed out this
                // receiver. Use its directory and weak handles in that case.
                if owner.is_some_and(|id| source.any_records(|r| r.escaped(id))) {
                    return None;
                }
                let items = Domain::packed(records, None);
                if items.root().is_some() || !items.fields.record_layout() {
                    return None;
                }
                items.history_object()
            }
            // A pick may repeat an item for independent requests. Only
            // direct domains guarantee a unique absolute position here.
            _ => return None,
        };
        Some(Self::new(items))
    }

    fn item(&self, item: usize) -> Variable {
        let value = self.items.materialize(item);
        if matches!(value, Variable::Array(_) | Variable::Object(_)) {
            let mut captured = self.captured.borrow_mut();
            captured.0.push(item);
            captured.1.push(value.clone());
        }
        value
    }

    fn publish(&self, source: &Leaf<'a>, joined: bool) -> Leaf<'a> {
        let (positions, values) = self.captured.take();
        if positions.is_empty() {
            return source.clone();
        }
        Census::domain(
            "indexed list receivers",
            positions.len(),
            size_of::<Variable>(),
        );
        let items = if joined {
            self.items.captured_items(positions, values)
        } else {
            Data::overlay_cells(self.items.len(), &positions, values, || self.items.clone())
        };
        match source {
            Leaf::List(list) => List::packed(items, list.offsets.clone(), list.parents.clone()),
            Leaf::Records(records) => records.with_items(items),
            _ => unreachable!("direct item coordinates"),
        }
    }
}

impl<'a> IndexedReturn<'a> {
    // A disjoint partition proves unique ordinals within each piece.
    // It does not prove distinct list directories, or rule out a loan
    // after the join. Check those at the actual dense issue.
    pub fn cold_join<'s>(
        source: &'s Leaf<'a>,
        owner: Option<&Rc<()>>,
    ) -> Option<&'s Rc<Stitched<'a>>> {
        let route = source.joined_lists()?;
        if source.has_lent_list() {
            return None;
        }
        let pieces = route.parts().0;
        if matches!(pieces, [left, right] if left.same(right)) {
            return None;
        }
        let mut seen = (pieces.len() > 2).then(ahash::HashSet::default);
        for piece in pieces {
            let Leaf::List(list) = piece else { return None };
            // The outer shell check stops at List. Inner arrays may
            // have a separate loan, or already contain a sparse edit.
            if seen
                .as_mut()
                .is_some_and(|ids| !ids.insert(Rc::as_ptr(list)))
                || matches!(list.child, Leaf::Stitched(_))
                || list.child.has_lent_list()
                || owner.is_some_and(|id| list.child.any_records(|r| r.escaped(id)))
            {
                return None;
            }
        }
        Some(route)
    }

    pub fn bind<'s>(
        source: &'s Leaf<'a>,
        owner: Option<&Rc<()>>,
    ) -> Option<(Self, ListParents<'s>)> {
        if matches!(source, Leaf::Stitched(_)) {
            let route = Self::cold_join(source, owner)?;
            let parents = ListParents::joined(route)?;
            let pieces = route
                .parts()
                .0
                .iter()
                .map(|piece| match piece {
                    Leaf::List(list) => IndexedPiece::new(list.child.clone()),
                    _ => unreachable!("bound list partition"),
                })
                .collect();
            let view = Self::Joined {
                route: route.clone(),
                pieces,
            };
            return Some((view, parents));
        }
        let piece = IndexedPiece::bind(source, owner)?;
        Some((Self::Direct(piece), ListParents::bind(source)?))
    }

    pub fn publish(&self, source: &Leaf<'a>) -> Leaf<'a> {
        Census::domain("indexed list forwarded", source.len(), 0);
        match self {
            Self::Direct(piece) => piece.publish(source, false),
            Self::Joined { route, pieces } => route.with_pieces(
                pieces
                    .iter()
                    .zip(route.parts().0)
                    .map(|(piece, source)| piece.publish(source, true))
                    .collect(),
            ),
        }
    }
}

impl zen_expression::lane::PackedView for IndexedReturn<'_> {
    fn forwarded(&self) -> bool {
        true
    }

    fn projection(&self, _: u32) -> Option<zen_expression::lane::Projection<'_>> {
        None
    }

    fn element_receivers(&self) -> bool {
        false
    }

    fn receiver(&self, _: usize, _: usize, _: usize) -> Variable {
        unreachable!("no projected fields")
    }

    fn item(&self, row: usize, start: usize, item: usize) -> Variable {
        match self {
            Self::Direct(piece) => piece.item(item),
            Self::Joined { route, pieces } => {
                let (sources, rows) = route.parts();
                let (piece, at) = rows.at(row);
                let Leaf::List(list) = &sources[piece] else {
                    unreachable!("bound list partition")
                };
                pieces[piece].item(list.offsets[at] as usize + (item - start))
            }
        }
    }

    fn list(&self, _: usize, _: usize, _: usize) -> Variable {
        unreachable!("dedicated return")
    }
}

// Keep both ends of the validated transfer borrowed until installation.
// Neither the input slot nor its effective occurrence can be rebound.
pub(super) struct ListReturn<'s, 'a> {
    parent: &'s mut Data<'a>,
    slot: usize,
    packed: &'s Leaf<'a>,
    defaulted: bool,
}

// Only a successful return binding can supply the original item version.
// Its merge mask is meaningful in the exact domain collected by this map.
pub(super) struct Sibling<'d, 'a> {
    slot: usize,
    original: &'d Data<'a>,
    changed: Option<Vec<u64>>,
}

impl<'s, 'a> ListReturn<'s, 'a> {
    pub(super) fn sibling<'d>(
        self,
        domain: &'d Domain<'a>,
        changed: Option<Vec<u64>>,
    ) -> Sibling<'d, 'a> {
        let changed = changed.filter(|bits| {
            matches!(self.packed, Leaf::Records(records)
                if std::ptr::eq(records.offsets(), domain.offsets.ends.as_ref())
                    && std::ptr::eq(records.validity(), domain.parent_mask.spans().as_ref())
                    && records.count() == domain.items.rows
                    && records.nulls().is_none()
                    && bits.len() == records.count().div_ceil(64))
        });
        Sibling {
            slot: self.slot,
            original: &domain.items,
            changed,
        }
    }

    pub(super) fn into_parts(self) -> (&'s mut Data<'a>, usize, &'s Leaf<'a>, bool) {
        (self.parent, self.slot, self.packed, self.defaulted)
    }
}

// A scope can wrap an actual mutable item to inject a parent. A reference
// to that parent reaches the real receiver without necessarily reaching
// the wrapper. Keep that distinction through row selection.
#[derive(Clone, Debug)]
pub(super) struct Tracking {
    targets: Rc<[Variable]>,
    injected: Option<Rc<[Option<Variable>]>>,
    writes: Rc<Writes>,
}

#[derive(Debug)]
struct Writes {
    name: Key,
    owner: Option<Key>,
    saved: RefCell<Vec<Deferred>>,
}

#[derive(Debug)]
struct Deferred {
    receiver: Variable,
    field: Key,
    value: Option<Variable>,
}

impl Deferred {
    fn swap(mut self) -> Self {
        if let Variable::Object(object) = &self.receiver {
            let mut object = object.borrow_mut();
            self.value = match self.value {
                Some(value) => object.insert_str(&self.field, value),
                None => object.remove_str(&self.field),
            };
        }
        self
    }
}

impl Tracking {
    pub(super) fn pick(&self, rows: &[usize]) -> Self {
        Self {
            targets: rows.iter().map(|&row| self.targets[row].clone()).collect(),
            injected: self
                .injected
                .as_ref()
                .map(|owners| rows.iter().map(|&row| owners[row].clone()).collect()),
            writes: self.writes.clone(),
        }
    }

    fn original_owner(&self, row: usize, value: &Variable) -> bool {
        let Some(owners) = &self.injected else {
            return false;
        };
        match (&owners[row], value) {
            (Some(Variable::Object(a)), Variable::Object(b)) => Rc::ptr_eq(a, b),
            (Some(Variable::Array(a)), Variable::Array(b)) => Rc::ptr_eq(a, b),
            _ => false,
        }
    }

    pub(super) fn prepare(&self, row: usize, key: &str, value: &Variable) -> bool {
        if !matches!(value, Variable::Object(_) | Variable::Array(_)) {
            return false;
        }
        let Some(path) = DotPath::tail(key, &self.writes.name) else {
            return false;
        };
        // The parent reaches the original member, never its wrapper.
        // Freezing it here would turn an unchanged binding into a write.
        if self.writes.owner.as_deref() == Some(path) && self.original_owner(row, value) {
            return false;
        }
        let original = &self.targets[row];
        let Variable::Object(target) = original else {
            return false;
        };
        if !value.reaches_any(&[Rc::as_ptr(target).cast()]) {
            return false;
        }
        // Remember the leaf or the first ancestor that will be created.
        let mut receiver = original.clone();
        let mut fields = path.split('.').peekable();
        while let Some(field) = fields.next() {
            let Variable::Object(object) = &receiver else {
                break;
            };
            let prior = object.borrow().get_str(field).cloned();
            match prior {
                Some(next) if fields.peek().is_some() => receiver = next,
                value => {
                    self.writes.saved.borrow_mut().push(Deferred {
                        receiver,
                        field: Key::from(field),
                        value,
                    });
                    break;
                }
            }
        }
        true
    }
}

// Distinguish the physical arrays behind a stitched/masked projection
// without asking a list for its Variable. Dynamic cells already hold handles.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Source {
    Native(*const (), bool),
    Objects,
    Other,
}

// Borrow the selected cells in their original coordinates. Native Any
// storage may hide an arbitrary handle under a null bit. Both the alias
// guard and the packer must see the same logical item in that position.
#[derive(Clone, Copy)]
struct Cells<'s> {
    values: &'s [Variable],
    validity: Option<(&'s [u64], usize)>,
}

impl<'s> Cells<'s> {
    fn dense(values: &'s [Variable]) -> Self {
        Self {
            values,
            validity: None,
        }
    }

    fn iter(self) -> impl ExactSizeIterator<Item = &'s Variable> + Clone {
        self.values.iter().enumerate().map(move |(i, value)| {
            if self
                .validity
                .is_some_and(|(bits, offset)| !Bits::get(bits, offset + i))
            {
                &Variable::Null
            } else {
                value
            }
        })
    }
}

// Dictionaries have no shape ID. While checking the actual keys, keep
// a small common order of *program* names on the stack. This is valid
// only until the immediate unsplit opening, never across another issue.
#[derive(Default)]
enum Dictionaries<'p> {
    #[default]
    Unchecked,
    Plain,
    Ordered(SmallVec<[&'p str; 4]>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Packing {
    List,
    Collision,
    // A single current receiver layout shared by the expression and
    // publication. Irregular input keeps its normal per-member reads.
    Receiver,
}

#[derive(Default)]
pub(super) struct Inspection<'p> {
    last: Option<u64>,
    projection: Option<&'p Projection>,
    dictionaries: Dictionaries<'p>,
}

impl<'p> Inspection<'p> {
    // The guard and the projection it checked travel together. A caller
    // starting a new selection can construct only an unchecked opening.
    pub(super) fn new(projection: Option<&'p Projection>) -> Self {
        Self {
            projection,
            ..Default::default()
        }
    }

    fn plain(&mut self, item: &Variable, named: bool) -> bool {
        let Variable::Object(object) = item else {
            return false;
        };
        let object = object.borrow();
        if named && object.is_empty() {
            return false;
        }
        if let Some((shape, values)) = object.slots() {
            return Item::plain_slots(shape, values.len(), &mut self.last);
        }
        let mut selected = SmallVec::<[&str; 4]>::new();
        let mut projection = self
            .projection
            .filter(|_| !matches!(self.dictionaries, Dictionaries::Plain));
        let mut scanned = 0;
        let plain = object.keys().all(|key| {
            scanned += 1;
            if !DotPath::plain(key) {
                return false;
            }
            if let Some(name) = projection.and_then(|p| p.plain_name(key)) {
                if selected.len() == selected.inline_size() {
                    projection = None;
                } else {
                    selected.push(name);
                }
            }
            true
        });
        layout::count("list dictionary guard keys", scanned);
        if !plain {
            return false;
        }
        if projection.is_none()
            || matches!(&self.dictionaries, Dictionaries::Ordered(keys) if keys != &selected)
        {
            self.dictionaries = Dictionaries::Plain;
        } else if matches!(self.dictionaries, Dictionaries::Unchecked) {
            self.dictionaries = Dictionaries::Ordered(selected);
        }
        true
    }
}

impl Dictionaries<'_> {
    fn push(
        &self,
        members: &mut Members<'_>,
        object: &VariableMap,
        projection: Option<&Projection>,
    ) -> bool {
        if let Self::Ordered(keys) = self {
            let mut reads = 0;
            let ok = members.push(
                object.len(),
                keys.iter().map(|&key| {
                    reads += 1;
                    object.get_str(key).map(|field| (key, field))
                }),
            );
            layout::count("list dictionary projected reads", reads);
            return ok;
        }
        // A change in visible key order needs the actual order masks.
        // Only an unclassified dictionary also needs a plain-key guard.
        let mut scanned = 0;
        let ok = members.push(
            object.len(),
            object.iter().filter_map(|(key, field)| {
                scanned += 1;
                if matches!(self, Self::Unchecked) && !DotPath::plain(key) {
                    return Some(None);
                }
                projection
                    .is_none_or(|p| p.plain_name(key).is_some())
                    .then_some(Some((key.as_str(), field)))
            }),
        );
        let operation = if matches!(self, Self::Unchecked) {
            "list dictionary combined keys"
        } else {
            "list dictionary packing keys"
        };
        layout::count(operation, scanned);
        ok
    }
}

impl<'a> Domain<'a> {
    // Struct validity and packed-record nulls have complementary senses.
    // Keep both in selected coordinates, including the partial last word.
    fn complement(bits: &[u64], rows: usize) -> Rc<[u64]> {
        let mut out = Bits::ones(rows);
        for (word, &bits) in out.iter_mut().zip(bits) {
            *word &= !bits;
        }
        out.into()
    }

    fn native(
        input: &crate::compiled::leaf::Input<'a>,
        child: Column<'a>,
        rows: &NativeRows,
        projection: Option<&Projection>,
    ) -> (Data<'a>, Option<Rc<[u64]>>) {
        if input.descriptor.layered_items(child) {
            // An item directory cannot encode row-dependent precedence.
            // Only selected spans belong to this activation.
            let source = rows.bind(child);
            Census::domain("duplicate member item rows", rows.len(), 0);
            let cells = (0..rows.len()).map(|row| source.materialize(row)).collect();
            return (Data::one(Key::from(""), Leaf::Any(cells)), None);
        }
        match child.values {
            Values::Struct { fields, .. } => {
                let len = rows.len();
                let alive: Option<Rc<[u64]>> = rows
                    .mask(child)
                    .filter(|bits| !Bits::full(bits, 0, len))
                    .map(Rc::from);
                let mut data = Data::empty(len);
                data.fields = input.descriptor.columns(
                    fields.iter().map(|(name, _)| DotPath::escape(name)),
                    projection,
                    |slot| {
                        let leaf = rows.bind(fields[slot].1);
                        match &alive {
                            Some(bits) => Leaf::masked(leaf, bits),
                            None => leaf,
                        }
                    },
                );
                data.nulls = alive.as_ref().map(|bits| Self::complement(bits, len));
                (data, alive)
            }
            _ => (Data::one(Key::from(""), rows.bind(child)), None),
        }
    }

    fn packed(records: &Records<'a>, projection: Option<&Projection>) -> Data<'a> {
        let count = records.count();
        let keep = |path: &str| projection.is_none_or(|p| p.includes(path));
        let fields = records.fields();
        let mut children = Data::empty(count);
        children.fields = records.descriptor.columns(
            fields
                .iter()
                .map(|(path, _, _)| std::borrow::Cow::Borrowed(path.as_str())),
            projection,
            |slot| {
                let (_, leaf, mask) = &fields[slot];
                if Bits::full(mask, 0, count) {
                    leaf.clone()
                } else {
                    Leaf::masked(leaf.clone(), mask)
                }
            },
        );
        if !std::ptr::eq(records.fields(), records.ordered_fields()) {
            children.order = Some(
                records
                    .ordered_fields()
                    .iter()
                    .filter(|(path, _, _)| keep(path.as_str()))
                    .map(|(path, _, mask)| (Key::from(path.as_str()), mask.clone()))
                    .collect(),
            );
        }
        children.nulls = records.nulls();
        children
    }

    fn source(leaf: &Leaf<'a>) -> bool {
        match leaf {
            Leaf::Input(input) => input.column.items().is_some(),
            Leaf::Typed(array) => matches!(array.store(), Store::List { .. }),
            Leaf::Records(_) | Leaf::List(_) => true,
            _ => false,
        }
    }

    // Reuse the loop decoder for lists crossing an ownership boundary.
    // Never open dynamic cells here. Their array or object can itself be
    // aliased by another result in the same request.
    pub(super) fn transfer_list(leaf: &Leaf<'a>) -> Option<Leaf<'a>> {
        match leaf.base()? {
            Leaf::Input(input) => {
                input.column.items()?;
            }
            Leaf::List(_) => {}
            Leaf::Typed(array) => {
                // Dictionary::Any doesn't carry an independent child mask.
                let Store::List { child, .. } = array.store() else {
                    return None;
                };
                if !matches!(child.store(), Store::Any(_)) || child.column().validity.is_some() {
                    return None;
                }
            }
            _ => return None,
        }
        // The source is a physical list. Preserve its member presence,
        // including explicit nulls. An unrepresentable span or duplicate
        // member precedence still needs the original cell semantics.
        let (domain, invalid) = Self::open_fields(leaf, true, Inspection::default(), false, None);
        if !invalid.is_empty()
            || domain
                .items
                .fields
                .iter()
                .enumerate()
                .any(|(i, (key, _))| domain.items.fields.first_slot(key) != Some(i))
        {
            return None;
        }
        Some(domain.collect(domain.items.clone()))
    }

    // Resolve the actual source behind a join. Picking or masking a list
    // never requires gathering the unselected children.
    fn origin<'s>(leaf: &'s Leaf<'a>, row: usize) -> Option<(&'s Leaf<'a>, usize)> {
        let (source, at) = leaf.origin(row)?;
        match source {
            Leaf::Dated(dated) => Self::origin(dated.dense(), at),
            _ => Some((source, at)),
        }
    }

    // A physical list can itself contain dynamic children. A native
    // receiver scope also distinguishes nullable spans. Field-only
    // groups carry that validity as a store mask instead.
    fn irregular(
        leaf: &Leaf<'a>,
        named: bool,
        receiver: bool,
        row: Option<usize>,
        inspection: &mut Inspection<'_>,
    ) -> bool {
        let live = || row.and_then(|at| Self::span(leaf, at));
        let mut cells = |column: Column<'_>| match column.values {
            Values::Any(values) => {
                row.is_none()
                    || live().is_some_and(|(a, b)| {
                        a < b
                            && (b > values.len()
                                || (a..b).any(|i| {
                                    !column.valid(i) || !inspection.plain(&values[i], named)
                                }))
                    })
            }
            // Masked fields can all be absent on a valid object. Only
            // the struct mask determines whether the shell exists. Never
            // scan the child directory for each parent in a stitch.
            Values::Struct { len, .. } if named => {
                let padded = || {
                    matches!(leaf, Leaf::Input(input)
                        if input.descriptor.padded_receivers(input.column))
                };
                if row.is_none() {
                    return receiver && column.validity.is_some() || padded();
                }
                live().is_some_and(|(a, b)| {
                    a < b
                        && (b > len && padded()
                            || receiver
                                && column.validity.is_some_and(|(bits, offset)| {
                                    !Bits::full(bits, offset + a, b - a)
                                }))
                })
            }
            _ => false,
        };
        match leaf {
            Leaf::Input(input) => input.column.items().is_some_and(cells),
            Leaf::Typed(array) => match array.store() {
                Store::List { child, .. } => cells(child.column()),
                _ => false,
            },
            _ => false,
        }
    }

    // Classify before issuing a child, including projections whose fields
    // happen to be identical. A scalar can fault on an ordinary name read.
    // Uniform inputs don't allocate a list of parent indices.
    pub(super) fn groups<'p>(
        leaf: &Leaf<'a>,
        named: bool,
        projection: Option<&'p Projection>,
    ) -> (Vec<Rc<[usize]>>, Inspection<'p>) {
        Self::partition(leaf, named, named, projection)
    }

    pub(super) fn field_groups(leaf: &Leaf<'a>) -> Vec<Rc<[usize]>> {
        Self::partition(leaf, true, false, None).0
    }

    fn partition<'p>(
        leaf: &Leaf<'a>,
        named: bool,
        receiver: bool,
        projection: Option<&'p Projection>,
    ) -> (Vec<Rc<[usize]>>, Inspection<'p>) {
        let mut inspection = Inspection::new(projection);
        if leaf.len() < 2
            || leaf.base().is_some_and(|base| {
                Self::source(base) && !Self::irregular(base, named, receiver, None, &mut inspection)
            })
        {
            return (Vec::new(), inspection);
        }
        let mut class = |row| {
            let Some((base, at)) = Self::origin(leaf, row) else {
                return Source::Objects;
            };
            if Self::source(base) {
                return Source::Native(
                    std::ptr::from_ref(base).cast(),
                    Self::irregular(base, named, receiver, Some(at), &mut inspection),
                );
            }
            if !matches!(base.read().shape(at), Shape::List(_)) {
                return if named {
                    Source::Other
                } else {
                    Source::Objects
                };
            }
            match base.materialize(at) {
                Variable::Array(items) => {
                    let objects = items.borrow().iter().all(|v| inspection.plain(v, named));
                    if objects {
                        Source::Objects
                    } else {
                        Source::Other
                    }
                }
                _ if named => Source::Other,
                // Invalid/null anonymous receivers have no items. Keep them
                // alongside the ordinary rows, with separate validity.
                _ => Source::Objects,
            }
        };
        let first = class(0);
        let mut ids = ahash::HashMap::default();
        let mut parts = Vec::<Vec<usize>>::new();
        for row in 1..leaf.len() {
            let key = class(row);
            if parts.is_empty() {
                if first == key {
                    continue;
                }
                parts.push((0..row).collect());
                ids.insert(first, 0);
            }
            let id = *ids.entry(key).or_insert_with(|| {
                parts.push(Vec::new());
                parts.len() - 1
            });
            parts[id].push(row);
        }
        // A split can run other groups before this one. An irregular
        // classification may have stopped at the first invalid item.
        if !parts.is_empty()
            || named
            || !matches!(first, Source::Native(_, false))
                && !(first == Source::Objects && leaf.stable_cells())
        {
            inspection.dictionaries = Dictionaries::Unchecked;
        }
        (parts.into_iter().map(Rc::from).collect(), inspection)
    }

    fn children(leaf: &Leaf<'a>, projection: Option<&Projection>) -> Option<Data<'a>> {
        match leaf {
            Leaf::Typed(array) => match array.store() {
                Store::List { child, .. } => Some(Data::one("".into(), Leaf::Typed(child.clone()))),
                _ => None,
            },
            Leaf::Records(records) => Some(Self::packed(records, projection)),
            Leaf::List(list) => Some(Data::one("".into(), list.child.clone())),
            _ => None,
        }
    }

    fn span(leaf: &Leaf<'a>, row: usize) -> Option<(usize, usize)> {
        match leaf {
            Leaf::Input(input) => input.column.list_range(row),
            Leaf::Typed(array) => match array.store() {
                Store::List { offsets, .. } if array.valid(row) => {
                    Some((offsets[row] as usize, offsets[row + 1] as usize))
                }
                _ => None,
            },
            Leaf::Records(records) => records.range(row),
            Leaf::List(list) => list.range(row),
            _ => None,
        }
    }

    // A struct list has no object handles for the item shells, even when
    // one of its fields contains an opaque value.
    pub(super) fn fields_only(leaf: &Leaf<'_>) -> bool {
        leaf.base().is_some_and(|base| match base {
            Leaf::Records(_) => true,
            Leaf::Input(input) => input
                .column
                .items()
                .is_some_and(|child| matches!(child.values, Values::Struct { .. })),
            _ => false,
        })
    }

    pub(super) fn can_forward(leaf: &Leaf<'a>) -> bool {
        // A fused Lane region forwards its raw result to the next
        // expression. Null shells require a store mask between stages.
        match leaf.base() {
            Some(Leaf::Records(records)) => records.nulls().is_none(),
            Some(Leaf::Input(input)) => input.column.items().is_some_and(|child| {
                matches!(child.values, Values::Struct { .. })
                    && child.validity.is_none()
                    && !input.descriptor.padded_receivers(input.column)
                    && !input.descriptor.layered_items(child)
            }),
            _ => false,
        }
    }

    // A layered native object can only be opened as a live receiver.
    // A shared list view must resolve every field to the same version
    // that the item domain will use, including during guarded fallback.
    fn peer_layout(base: &Leaf<'a>) -> bool {
        match base {
            Leaf::Records(records) => records.plain_fields(),
            Leaf::Input(input) => input.column.items().is_some_and(|child| {
                matches!(child.values, Values::Struct { .. })
                    && !input.descriptor.layered_items(child)
            }),
            _ => false,
        }
    }

    // A direct list needs one layout guard. A partial promotion leaves
    // the other parents at their original offsets, including aliases that
    // need protection before any group can be issued.
    pub(super) fn peers(leaf: &Leaf<'a>) -> PeerAccess {
        let mut inspection = Inspection::default();
        let uniform = leaf.base();
        if let Some(base) = uniform {
            if !Self::peer_layout(base) {
                return PeerAccess::Ordered;
            }
            if !Self::irregular(base, true, false, None, &mut inspection) {
                return PeerAccess::Fields;
            }
        }
        let rejected: Vec<_> = (0..leaf.len())
            .filter(|&i| {
                Self::origin(leaf, i).is_none_or(|(base, at)| {
                    uniform.is_none() && !Self::peer_layout(base)
                        || Self::irregular(base, true, false, Some(at), &mut inspection)
                })
            })
            .collect();
        if rejected.len() == leaf.len() {
            PeerAccess::Ordered
        } else if rejected.is_empty() && uniform.is_some() {
            PeerAccess::Fields
        } else {
            PeerAccess::Groups(rejected)
        }
    }

    // A selection over stitched lists normally retains every physical
    // source. Bind a homogeneous peer group directly to its own offsets
    // so both the local columns and Lane's item directory use that list.
    pub(super) fn peer_group(leaf: &Leaf<'a>) -> Option<Leaf<'a>> {
        if leaf.len() == 0 {
            return None;
        }
        // groups() already separated irregular spans of a single source.
        let (base, first) = Self::origin(leaf, 0)?;
        if !Self::peer_layout(base)
            || Self::irregular(base, true, false, Some(first), &mut Inspection::default())
        {
            return None;
        }
        let uniform = leaf.list_base().is_some_and(|source| source.same(base));
        let mut rows = (!uniform).then(|| Vec::with_capacity(leaf.len()));
        for row in 0..leaf.len() {
            let (source, at) = Self::origin(leaf, row)?;
            if !source.same(base) {
                return None;
            }
            if let Some(rows) = &mut rows {
                rows.push(at);
            }
        }
        Some(match rows {
            Some(rows) => leaf.project_origins(base, rows.into()),
            None => leaf.clone(),
        })
    }

    // Inspect the selected span of an Any child directly. Asking the list
    // for its value would allocate an array and clone every child handle.
    fn objects<T>(
        leaf: &Leaf<'a>,
        row: usize,
        visit: impl FnOnce(Option<&Variable>, Cells<'_>) -> T,
    ) -> Option<T> {
        let (base, at) = Self::origin(leaf, row)?;
        if matches!(base, Leaf::List(_)) {
            if let Some(value @ Variable::Array(_)) = leaf.lent_row(row) {
                let items = value.as_array().expect("list");
                let items = items.borrow();
                return Some(visit(Some(&value), Cells::dense(&items)));
            }
        }
        // A previous map can retain every receiver under new offsets.
        // The array itself is fresh but its children have real identity.
        // Never infer that identity from a dense cache of decoded objects.
        let child = match base {
            Leaf::List(list) if list.child.stable_cells() => {
                if let Some(column) = list.child.native_storage() {
                    Some(column)
                } else {
                    let (a, b) = list.range(at)?;
                    let items: Vec<_> = (a..b).map(|i| list.child.materialize(i)).collect();
                    return Some(visit(None, Cells::dense(&items)));
                }
            }
            _ => base.native_storage().and_then(|col| col.items()),
        };
        if let Some(child) = child {
            let Values::Any(values) = child.values else {
                return None;
            };
            let (a, b) = Self::span(base, at)?;
            if a == b {
                return Some(visit(None, Cells::dense(&[])));
            }
            // An implicit trailing null cannot be promoted as an object.
            let values = values.get(a..b)?;
            let validity = Bits::partial(child.validity.map(|(bits, at)| (bits, at + a)), b - a);
            return Some(visit(None, Cells { values, validity }));
        }
        if !base.stable_cells() {
            return None;
        }
        let value = base.materialize(at);
        let Variable::Array(items) = &value else {
            return None;
        };
        let items = items.borrow();
        Some(visit(Some(&value), Cells::dense(&items)))
    }

    // Before any store or copy, pack only complete, independent parents.
    // Retain the other physical sources, their original positions and masks.
    // Split sparse layouts before issuing any expression or effect.
    pub(super) fn promote(
        target: &proof::MemberInput<'_, 'a>,
        observed: impl Fn(usize, &super::identity::Handles) -> bool,
    ) -> Option<Leaf<'a>> {
        let leaf = target.source;
        if Self::fields_only(leaf) {
            return None;
        }
        let mut ends = vec![0i32];
        let mut keep = Vec::new();
        let mut scratch = super::identity::Promotion::default();
        for row in 0..leaf.len() {
            let len = Self::objects(leaf, row, |list, items| {
                super::identity::independent(list, items.iter(), &mut scratch, |ids| {
                    observed(row, ids)
                })
                .then_some(items.values.len())
            })
            .flatten();
            if let Some(len) = len {
                ends.push(ends.last()?.checked_add(i32::try_from(len).ok()?)?);
                keep.push(row);
            }
        }
        scratch.finish();
        if keep.is_empty() {
            return None;
        }
        let mut parts = vec![leaf.clone()];
        let mut at = Vec::new();
        let mut pending = vec![(0, keep.len())];
        while let Some((start, end)) = pending.pop() {
            let count = (ends[end] - ends[start]) as usize;
            let mut members = Members::new(count, None);
            let mut nulls = None;
            let rows = &keep[start..end];
            if !rows.iter().all(|&row| {
                Self::objects(leaf, row, |_, items| {
                    // Independence checked every key before admission.
                    // No store or child issue intervenes between passes.
                    items.iter().all(|item| {
                        if matches!(item, Variable::Null) {
                            members.push_null(&mut nulls);
                            return true;
                        }
                        let Variable::Object(object) = item else {
                            return false;
                        };
                        let object = object.borrow();
                        if let Some((shape, values)) = object.slots() {
                            let ok = members.shaped(shape, values);
                            layout::count("list promoted fields", values.len());
                            return ok;
                        }
                        let mut packed = 0;
                        let ok = members.push(
                            object.len(),
                            object.iter().map(|(k, v)| {
                                packed += 1;
                                Some((k.as_str(), v))
                            }),
                        );
                        layout::count("list promoted fields", packed);
                        ok
                    })
                }) == Some(true)
            }) {
                if rows.len() > 1 {
                    let middle = start + rows.len() / 2;
                    pending.extend([(middle, end), (start, middle)]);
                }
                continue;
            }
            Census::domain("list dynamic fields", count, 0);
            let (fields, order) = Self::members(count, members).record_fields();
            let offsets: Vec<_> = ends[start..=end].iter().map(|n| n - ends[start]).collect();
            let records = Leaf::Records(Rc::new(
                Records::new(
                    rows.len(),
                    offsets,
                    Bits::ones(rows.len()),
                    fields,
                    nulls.map(Rc::from),
                )
                .with_order(order),
            ));
            if rows.len() == leaf.len() {
                return Some(records);
            }
            if at.is_empty() {
                at.extend((0..leaf.len()).map(|row| (0, row)));
            }
            for (i, &row) in rows.iter().enumerate() {
                at[row] = (parts.len(), i);
            }
            parts.push(records);
        }
        (!at.is_empty()).then(|| Leaf::stitched(parts, at.into()))
    }

    pub(super) fn singleton(&self, row: usize) -> bool {
        Bits::get(&self.singles, row)
    }

    #[cfg(test)]
    pub fn open(input: &Data<'a>, path: &str, singleton: bool) -> (Self, Vec<usize>) {
        Self::open_fields(
            &input.materialize_field(path),
            singleton,
            Inspection::default(),
            false,
            None,
        )
    }

    fn spans(
        leaf: &Leaf<'a>,
        singleton: bool,
        invalid: &mut Vec<usize>,
        mut push: impl FnMut(Option<(usize, usize)>) -> bool,
    ) {
        for row in 0..leaf.len() {
            let span = Self::origin(leaf, row).and_then(|(base, at)| Self::span(base, at));
            if !push(span) || span.is_none() && !singleton {
                invalid.push(row);
            }
        }
    }

    // Reopen only lent spans. The unmodified part remains in the
    // original child column, including a wide or deferred earlier row.
    fn plain_items(
        leaf: &Leaf<'a>,
        list: &List<'a>,
        singleton: bool,
        invalid: &mut Vec<usize>,
    ) -> (Data<'a>, Rc<Offsets>, Vec<u64>, bool) {
        let original = list.child.len();
        let mut arrivals = ahash::HashMap::default();
        let mut live = Vec::new();
        let mut layout = Layout::new(leaf.len());
        for row in 0..leaf.len() {
            if let Some(Variable::Array(items)) = leaf.lent_row(row) {
                let key = Rc::as_ptr(&items);
                if let Some(&span) = arrivals.get(&key) {
                    if !layout.push(Some(span)) {
                        invalid.push(row);
                    }
                    continue;
                }
                let items = items.borrow();
                let start = original + live.len();
                let Some(end) = start.checked_add(items.len()) else {
                    layout.push(None);
                    invalid.push(row);
                    continue;
                };
                if layout.push(Some((start, end))) {
                    live.extend(items.iter().cloned());
                    arrivals.insert(key, (start, end));
                } else {
                    invalid.push(row);
                }
            } else {
                let span = Self::origin(leaf, row).and_then(|(_, at)| list.range(at));
                if !layout.push(span) || span.is_none() && !singleton {
                    invalid.push(row);
                }
            }
        }
        let (offsets, valid, pick) = layout.finish(original + live.len());
        let items = if live.is_empty() {
            match pick {
                Some(rows) => list.child.select(&rows),
                None => list.child.clone(),
            }
        } else {
            Census::domain("list live item handles", live.len(), size_of::<Variable>());
            if live.len() == offsets.len() {
                Leaf::Any(live.into())
            } else {
                let locations = (0..offsets.len())
                    .map(|row| {
                        let at = pick.as_ref().map_or(row, |p| p.at(row));
                        if at < original {
                            (0, at)
                        } else {
                            (1, at - original)
                        }
                    })
                    .collect();
                Leaf::overlay(vec![list.child.clone(), Leaf::Any(live.into())], locations)
            }
        };
        (Data::one("".into(), items), offsets, valid, true)
    }

    pub(super) fn open_fields(
        leaf: &Leaf<'a>,
        singleton: bool,
        inspection: Inspection<'_>,
        borrow: bool,
        member: Option<proof::MemberInput<'_, 'a>>,
    ) -> (Self, Vec<usize>) {
        // Only the exact receiver of this parent selection can supply a
        // field-wise write. Other projections keep the general convention.
        let projection = inspection.projection;
        let dictionaries = if singleton || member.is_some() {
            Dictionaries::Unchecked
        } else {
            inspection.dictionaries
        };
        let leaf = member.as_ref().map_or(leaf, |bound| bound.source);
        let rows = leaf.len();
        let mut invalid = Vec::new();
        let mut singles = vec![0; rows.div_ceil(64)];
        let mut untouched = None;
        // An effect barrier can keep multiple stitched sources together.
        // Only reuse a child buffer if every active span addresses it.
        let source = leaf.base().or_else(|| {
            let mut bases = (0..rows).filter_map(|i| Self::origin(leaf, i).map(|(base, _)| base));
            let first = bases.next()?;
            bases.all(|next| next.same(first)).then_some(first)
        });
        let native = source.and_then(|base| match base {
            Leaf::Input(input) => Some((input, input.column.items()?)),
            _ => None,
        });
        let mut receiver = None;
        let mut writable = None;
        let (mut items, offsets, valid, typed) = if let Some((input, child)) = native {
            // Bind fields only after all logical spans have been checked.
            // Apply child validity in compact coordinates, even when the
            // source skipped the entire physical buffer.
            let mut layout = NativeLayout::new(rows, child.len());
            Self::spans(leaf, singleton, &mut invalid, |span| layout.push(span));
            let padded = member.is_some()
                && layout.padded()
                && input.descriptor.padded_receivers(input.column);
            let (offsets, valid, selection) = layout.finish();
            let (items, alive) = Self::native(input, child, &selection, projection);
            if member.is_some() && (alive.is_some() || padded) {
                receiver = Some(selection.bind(child));
                writable = alive;
            }
            (items, offsets, valid, true)
        } else if let Some(Leaf::List(list)) =
            source.filter(|base| matches!(base, Leaf::List(_)) && leaf.has_lent_list())
        {
            Self::plain_items(leaf, list, singleton, &mut invalid)
        } else if let Some(children) = source.and_then(|base| Self::children(base, projection)) {
            let mut layout = Layout::new(rows);
            Self::spans(leaf, singleton, &mut invalid, |span| layout.push(span));
            let (offsets, valid, pick) = layout.finish(children.rows);
            let items = match pick {
                Some(pick) => children.select(&pick),
                None => children,
            };
            (items, offsets, valid, true)
        } else {
            let mut layout = Layout::new(rows);
            for row in 0..rows {
                let start = layout.len();
                let size = match leaf.read().shape(row) {
                    Shape::List(len) => len,
                    Shape::Object if singleton => {
                        Bits::on(&mut singles, row);
                        1
                    }
                    other => {
                        if !singleton {
                            invalid.push(row);
                        } else if other != Shape::Null {
                            untouched.get_or_insert_with(|| leaf.clone());
                        }
                        layout.push(None);
                        continue;
                    }
                };
                if !layout.push(Some((start, start.saturating_add(size)))) {
                    invalid.push(row);
                }
            }
            let items = Self::dynamic(leaf, &layout, singleton, borrow, projection, &dictionaries);
            let (offsets, valid, pick) = layout.finish(items.rows);
            debug_assert!(pick.is_none());
            (items, offsets, valid, false)
        };
        if typed && borrow {
            if let Some(root) = items.root().filter(|root| {
                root.base()
                    .and_then(Leaf::native_storage)
                    .is_some_and(|col| matches!(col.values, Values::Any(_)))
            }) {
                let visit = |accept: &mut dyn FnMut(&Variable) -> bool| {
                    if let Some(Column {
                        values: Values::Any(values),
                        validity: None,
                    }) = root.native_storage()
                    {
                        if let Some(values) = values.get(..items.rows) {
                            return values.iter().all(accept);
                        }
                    }
                    (0..items.rows).all(|i| accept(&root.materialize(i)))
                };
                if let Some(fields) = Self::fields(items.rows, projection, &dictionaries, visit) {
                    items = fields;
                }
            }
        }
        let member = member
            .filter(|_| typed && source.is_some_and(Self::fields_only) && items.root().is_none())
            .map(|bound| {
                // A packed producer may carry hidden values and insertion
                // ranks at null ordinals. Native opening already masks both.
                if let (None, Some(nulls)) = (&writable, &items.nulls) {
                    let mask = Self::complement(nulls, items.rows);
                    items.restrict_mask(&mask);
                    writable = Some(mask);
                }
                Census::domain("independent member rows", items.rows, 0);
                Member {
                    proof: bound.proof(),
                    native: receiver,
                    writable,
                }
            });
        let parent_mask = if singleton {
            ListMask::bind(valid, leaf)
        } else {
            valid.into()
        };
        let domain = Self {
            member,
            items,
            offsets,
            parent_mask,
            defaulted: false,
            singles,
            named: singleton,
            untouched,
            owner_store: false,
            staged: false,
            pending: Vec::new(),
        };
        (domain, invalid)
    }

    fn members(count: usize, members: Members<'_>) -> Data<'a> {
        let (fields, order) = members.finish();
        let mut data = Data::from_fields(count, fields);
        data.order = order;
        data
    }

    fn fields(
        count: usize,
        projection: Option<&Projection>,
        dictionaries: &Dictionaries<'_>,
        visit: impl Fn(&mut dyn FnMut(&Variable) -> bool) -> bool,
    ) -> Option<Data<'a>> {
        let data = Self::pack_fields(count, projection, dictionaries, visit, Packing::List)?;
        Census::domain("list dynamic fields", count, 0);
        Some(data)
    }

    // Only the shells at a live collision participate. A non-object or
    // an opaque key cannot disqualify the other receivers. The resulting
    // columns own the current member values, never a live view of a map
    // which can still be modified through an alias after publication.
    pub(super) fn receiver_fields(leaf: &Leaf<'a>, active: &mut [u64]) -> Option<Data<'a>> {
        let direct = match leaf {
            Leaf::Any(_) | Leaf::Typed(_) | Leaf::Input(_) => leaf.native_storage(),
            _ => None,
        };
        let stored = |row| {
            if let Some(column) = direct {
                return column.borrowed(row);
            }
            let (source, at) = leaf.origin(row)?;
            source.native_storage()?.borrowed(at)
        };
        let mut inspection = Inspection::default();
        let mut count = 0;
        for (i, bits) in active.iter_mut().enumerate() {
            Bits::each(*bits, i * 64, |row| {
                if stored(row).is_some_and(|v| inspection.plain(v, false)) {
                    count += 1;
                } else {
                    *bits &= !(1 << (row % 64));
                }
            });
        }
        if count == 0 {
            return None;
        }
        let data = Self::pack_fields(
            count,
            None,
            &inspection.dictionaries,
            |accept| Bits::rows(active).all(|row| stored(row).is_some_and(&mut *accept)),
            Packing::Collision,
        )?;
        Census::domain("object receivers opened", count, 0);
        Some(data)
    }

    // Open only direct stored objects, never a declaration or an
    // unselected backing extent. Check arity on every row, even when
    // the object shape and slot mapping are already known.
    pub(super) fn bind_receiver(
        leaf: &Leaf<'a>,
        projection: Option<&Projection>,
    ) -> Option<Data<'a>> {
        if !matches!(leaf, Leaf::Typed(_) | Leaf::Any(_) | Leaf::Input(_)) {
            return None;
        }
        let column = leaf.native_storage()?;
        let Values::Any(values) = column.values else {
            return None;
        };
        let rows = leaf.len();
        if rows == 0 || column.validity.is_some() {
            return None;
        }
        let values = values.get(..rows)?;
        let data = Self::pack_fields(
            rows,
            projection,
            &Dictionaries::Unchecked,
            |accept| values.iter().all(accept),
            Packing::Receiver,
        );
        if data.is_some() {
            Census::domain("member receivers bound", rows, 0);
        } else {
            Census::domain("member receiver guard rejected", rows, 0);
        }
        data
    }

    // A list can keep the initial columns through gaps in the projected
    // field order. A new name or inversion still requires general packing.
    fn pack_fields(
        count: usize,
        projection: Option<&Projection>,
        dictionaries: &Dictionaries<'_>,
        visit: impl Fn(&mut dyn FnMut(&Variable) -> bool) -> bool,
        packing: Packing,
    ) -> Option<Data<'a>> {
        let mut bound: Option<Rc<Item>> = None;
        let mut columns = Vec::<ColumnBuilder>::new();
        // Match Members' bounded shape reuse. The full layout stays bound
        // while the first and last sparse shapes share their resolved slots.
        let mut subsets = SmallVec::<[(u64, SmallVec<_>); 2]>::new();
        let mut general = false;
        if visit(&mut |item| {
            let Variable::Object(object) = item else {
                return false;
            };
            let object = object.borrow();
            let Some((shape, values)) = object.slots() else {
                general = true;
                return false;
            };
            if shape.len() != values.len() {
                return false;
            }
            if bound.as_ref().is_none_or(|plan| !plan.matches(shape)) {
                if packing == Packing::Receiver && (bound.is_some() || shape.is_empty()) {
                    return false;
                }
                let mut fill = |slots: &[Option<usize>]| {
                    debug_assert_eq!(columns.len(), slots.len());
                    for (column, slot) in columns.iter_mut().zip(slots) {
                        match slot {
                            Some(at) => column.push_present(&values[*at]),
                            None => column.push_null(),
                        }
                    }
                };
                if let Some((_, slots)) = subsets.iter().find(|(id, _)| *id == shape.id()) {
                    fill(slots.as_slice());
                    return true;
                }
                let Some(plan) = Item::bind(shape, projection) else {
                    return false;
                };
                if let Some(previous) = &bound {
                    if !previous.compatible(&plan) {
                        let subset = match packing {
                            Packing::List => previous.subset(&plan),
                            Packing::Collision | Packing::Receiver => None,
                        };
                        let Some(slots) = subset else {
                            general = true;
                            return false;
                        };
                        // Match Members' check against the source object's width.
                        // Arity is guarded above, so a cached shape stays safe.
                        // Retrying general packing would build the same matrix.
                        if too_sparse(count, slots.len(), values.len()) {
                            layout::count("list sparse subset rejected", 1);
                            return false;
                        }
                        layout::count("list subset slots resolved", slots.len());
                        fill(&slots);
                        subsets.truncate(1);
                        subsets.push((shape.id(), slots));
                        return true;
                    }
                } else {
                    let width = plan.slots().len();
                    // A single wide item can precede a narrow list. When a
                    // one-key subset would exceed the limit, share the first
                    // reservation across fields. Dense vectors grow by doubling.
                    let capacity = if packing == Packing::List && too_sparse(count, width, 1) {
                        count.div_ceil(width.next_power_of_two())
                    } else {
                        count
                    };
                    columns.resize_with(width, || ColumnBuilder::with_capacity(capacity));
                }
                bound = Some(plan);
            }
            let plan = bound.as_ref().unwrap();
            for (&slot, column) in plan.slots().iter().zip(&mut columns) {
                column.push_present(&values[slot]);
            }
            true
        }) {
            let slots = match packing {
                Packing::List => "list bound slots",
                Packing::Collision => "object bound slots",
                Packing::Receiver => "member columns bound",
            };
            Census::domain(slots, columns.len(), 0);
            let mut data = Data::empty(count);
            if let Some(plan) = bound {
                data.fields = plan.fields(columns.into_iter().map(ColumnBuilder::finish_field));
            }
            return Some(data);
        }
        if packing == Packing::Receiver {
            return None;
        }
        if !general {
            layout::count("list irregular fallback", 1);
            return None;
        }
        drop(columns);
        layout::count("list general packing", 1);
        let select = |shape: &zen_types::variable::Shape, push: &mut dyn FnMut(usize)| {
            let Some(plan) = Item::bind(shape, projection) else {
                return false;
            };
            plan.slots().iter().copied().for_each(push);
            true
        };
        let mut members = Members::new(count, Some(&select));
        if visit(&mut |item| {
            let Variable::Object(object) = item else {
                return false;
            };
            let object = object.borrow();
            let Some((shape, values)) = object.slots() else {
                return dictionaries.push(&mut members, &object, projection);
            };
            members.shaped(shape, values)
        }) {
            Some(Self::members(count, members))
        } else {
            layout::count("list packing fallback", 1);
            None
        }
    }

    fn dynamic(
        leaf: &Leaf<'a>,
        layout: &Layout,
        singleton: bool,
        borrow: bool,
        projection: Option<&Projection>,
        dictionaries: &Dictionaries<'_>,
    ) -> Data<'a> {
        let count = layout.len();
        // The validated layout already masks absent parents. Borrow directly
        // stored lists for the visit, including lists from a previous level.
        let stored = leaf
            .native_storage()
            .and_then(|column| match column.values {
                Values::Any(values) => Some(values),
                _ => None,
            });
        let visit = |accept: &mut dyn FnMut(&Variable) -> bool| {
            (0..leaf.len()).filter(|&row| layout.valid(row)).all(|row| {
                let owned;
                let value = match stored.and_then(|values| values.get(row)) {
                    Some(value) => value,
                    None => {
                        owned = leaf.materialize(row);
                        &owned
                    }
                };
                match value {
                    Variable::Array(items) => items.borrow().iter().all(&mut *accept),
                    Variable::Object(_) if singleton => accept(value),
                    _ => true,
                }
            })
        };
        if borrow {
            if let Some(fields) = Self::fields(count, projection, dictionaries, visit) {
                return fields;
            }
        }
        // An irregular receiver can fault on a name read. A writable one
        // must keep the same handles across repeated members and calls.
        let mut values = Vec::with_capacity(count);
        visit(&mut |item| {
            values.push(item.clone());
            true
        });
        Census::domain("list item handles", values.len(), size_of::<Variable>());
        Data::whole(values)
    }

    pub(super) fn allow_empty(&mut self, row: usize) {
        self.defaulted = true;
        self.parent_mask.allow_empty(row);
    }

    pub fn range(&self, parent: usize) -> Range<usize> {
        self.offsets.range(parent)
    }

    // Transfer the original owner ranges and validity to a frozen list
    // observation after the physical result has been collected.
    pub(super) fn into_list_layout(self) -> (Rc<Offsets>, Rc<[u64]>) {
        debug_assert!(!self.named);
        (self.offsets, self.parent_mask.spans().clone())
    }

    // A common read-only object does not order two items. Split a
    // request only if one of the shared handles can actually be written.
    // Keep disjoint requests together even when one row has duplicates.
    pub(super) fn conflicts(&self, writes: &[super::effects::Target]) -> Vec<Rc<[usize]>> {
        use super::identity::{self, Handles};
        if self.items.rows <= 1 {
            return Vec::new();
        }
        let candidates = identity::Candidates::new(&self.items, writes);
        if candidates.empty() {
            return Vec::new();
        }
        let mut waves: Vec<Vec<usize>> = Vec::new();
        let mut read = Handles::default();
        let mut changed = Handles::default();
        for row in 0..self.offsets.rows() {
            let mut wave = 0;
            read.clear();
            changed.clear();
            let range = self.range(row);
            if range.len() <= 1 {
                if !waves.is_empty() {
                    waves[0].extend(range);
                }
                continue;
            }
            for item in range {
                let targets = candidates.targets(item);
                let all = identity::handles(&self.items, item);
                if !changed.is_disjoint(&all) || !read.is_disjoint(&targets) {
                    read.clear();
                    changed.clear();
                    wave += 1;
                    if waves.is_empty() {
                        waves.push((0..item).collect());
                    }
                    if waves.len() <= wave {
                        waves.push(Vec::new());
                    }
                }
                changed.extend(targets);
                read.extend(all);
                if !waves.is_empty() {
                    waves[wave].push(item);
                }
            }
        }
        if !waves.is_empty() {
            Census::domain("alias waves", waves.len(), 0);
        }
        waves.into_iter().map(Rc::from).collect()
    }

    pub(super) fn staged(&self) -> bool {
        self.staged
    }

    pub(super) fn independent(&self) -> bool {
        self.member.is_some()
    }

    pub(super) fn writable(&self) -> Option<&Rc<[u64]>> {
        self.member.as_ref()?.writable.as_ref()
    }

    pub(super) fn member_fields(&self) -> Data<'a> {
        let member = self.member.as_ref().expect("independent member");
        let mut fields = self.items.clone();
        // Nullability is local to the item. Parent imports and Lane's
        // active rows must remain live at these same ordinals.
        fields.nulls = None;
        fields.prefix_fields(member.proof.name(), None)
    }

    pub(super) fn member_scope(
        &self,
        parents: &Data<'a>,
        commit: Option<super::plan::Commit>,
    ) -> Data<'a> {
        let member = self.member.as_ref().expect("independent member");
        Census::domain("member parent fields", parents.fields.len(), 0);
        if member.proof.peers() {
            Census::domain("peer field rows", self.items.rows, 0);
        }
        // The local name shadows every parent occurrence. Projection has
        // already discarded those, so there is no overlay or owner to strip.
        let mut scope = self.parents(parents);
        let name = member.proof.name();
        let items = match (commit, &member.native) {
            // A native struct can hide live payloads under its null mask
            // or represent a padded empty object. Lend its selected receiver
            // to an isolated read. Dotted reads still bind native columns.
            (Some(super::plan::Commit::Assign), Some(native)) if !member.proof.peers() => {
                Data::one(Key::from(name), native.clone())
            }
            _ => self.member_fields(),
        };
        scope.append_fields(items);
        scope
    }

    // Called after evaluating the full domain and recording the raw
    // results. Publish only the stores an object could have accepted.
    pub(super) fn prepare_stores(&self, scope: &mut Data<'a>, values: &mut Data<'a>) {
        let Some(member) = &self.member else {
            return;
        };
        let name = member.proof.name();
        if let Some(native) = &member.native {
            if scope
                .fields
                .first_slot(name)
                .is_some_and(|slot| scope.fields[slot].1.same(native))
            {
                *scope = scope.without(name);
                scope.append_fields(self.member_fields());
            }
        }
        if let Some(writable) = &member.writable {
            values.restrict_mask(writable);
        }
    }

    pub(super) fn member_output(&self, scope: &Data<'a>) -> Data<'a> {
        let member = self.member.as_ref().expect("independent member");
        scope.project_member(member.proof.name(), self.items.nulls.clone())
    }

    pub(super) fn named(&self, parent: &Data<'a>, map: &super::Map) -> Data<'a> {
        match &self.member {
            Some(member) => self.scope(parent, member.proof.name(), None),
            None => self.scope(
                parent,
                map.name.as_ref().expect("named map"),
                map.owner.as_ref(),
            ),
        }
    }

    pub(super) fn publish(&mut self, parent: &mut Data<'a>, map: &super::Map, scope: Data<'a>) {
        match &self.member {
            Some(member) => {
                // No mutable receiver or injected owner in this selection.
                let result = self.collect(self.member_output(&scope));
                parent.write(member.proof.path().clone(), result);
            }
            None => {
                let name = map.name.as_ref().expect("named map");
                let output = self.finish(name, map.owner.as_ref(), scope);
                // A named map updates the member receivers. Repacking a
                // stored array would detach the outer shell from sibling
                // paths even when every item still has its original identity.
                let retained = self.retained_arrays(parent, &map.path, &output);
                if retained.len() == parent.rows {
                    return;
                }
                let mut result = self.collect(output);
                if !retained.is_empty() {
                    result = result.replace_present(parent.rows, retained);
                }
                parent.write(map.path.clone(), result);
            }
        }
    }

    // Check the current parent after redirects, including any that ran
    // during a conditional demand. Only stored arrays can have an alias.
    // Never retain an equal but distinct item or a synthesized list.
    fn retained_arrays(
        &self,
        parent: &Data<'a>,
        path: &str,
        output: &Data<'a>,
    ) -> Vec<(usize, Variable)> {
        let mut kept = Vec::new();
        let Some(root) = output.root() else {
            return kept;
        };
        let source = parent.materialize_field(path);
        let mut checked = 0;
        for row in 0..parent.rows {
            if self.singleton(row) || !Bits::get(self.parent_mask.spans(), row) {
                continue;
            }
            let range = self.range(row);
            let retained = Self::objects(&source, row, |array, items| {
                let array = array?;
                if range.len() != items.values.len() {
                    return None;
                }
                items
                    .iter()
                    .zip(range)
                    .all(|(prior, item)| {
                        checked += 1;
                        match (prior, &root.materialize(item)) {
                            (Variable::Object(a), Variable::Object(b)) => Rc::ptr_eq(a, b),
                            (Variable::Array(a), Variable::Array(b)) => Rc::ptr_eq(a, b),
                            (Variable::Dynamic(a), Variable::Dynamic(b)) => Rc::ptr_eq(a, b),
                            (Variable::Null, Variable::Null) => true,
                            (Variable::Bool(a), Variable::Bool(b)) => a == b,
                            (Variable::String(a), Variable::String(b)) => a == b,
                            (Variable::Number(a), Variable::Number(b)) => {
                                a.serialize() == b.serialize()
                            }
                            _ => false,
                        }
                    })
                    .then(|| array.clone())
            });
            if let Some(Some(array)) = retained {
                kept.push((row, array));
            }
        }
        Census::domain("named array members checked", checked, 0);
        Census::domain("named array receivers retained", kept.len(), 0);
        kept
    }

    pub(super) fn parents(&self, parent: &Data<'a>) -> Data<'a> {
        Census::domain("list parent view", self.items.rows, 0);
        parent.borrow_positions(&Positions::ranges(self.offsets.clone(), None))
    }

    // Bind a named item beside the caller fields. Inject a parent reference
    // only where the item does not declare that field, including explicit null.
    pub fn scope(&self, parent: &Data<'a>, name: &str, owner: Option<&(Key, Key)>) -> Data<'a> {
        self.wrap(self.parents(parent), self.items.clone(), name, owner)
    }

    pub(super) fn scope_at(
        &self,
        parent: &Data<'a>,
        name: &str,
        owner: Option<&(Key, Key)>,
        at: &Rc<[usize]>,
    ) -> Data<'a> {
        let owners = at.iter().map(|&i| self.offsets.owner(i)).collect();
        self.wrap(
            parent.borrow_rows(&owners),
            self.items.borrow_rows(at),
            name,
            owner,
        )
    }

    fn wrap(
        &self,
        base: Data<'a>,
        mut items: Data<'a>,
        name: &str,
        owner: Option<&(Key, Key)>,
    ) -> Data<'a> {
        let targets: Option<Rc<[Variable]>> = items
            .root()
            .map(|leaf| (0..items.rows).map(|row| leaf.materialize(row)).collect());
        let mut injected = None;
        if let Some((alias, path)) = owner {
            let original = items.materialize_field(alias);
            if let Some(mut present) = original.presence(items.rows) {
                // An explicit null element executes just like any other
                // element. Only objects can accept a synthetic owner.
                if let Some(nulls) = &items.nulls {
                    Bits::or(&mut present, nulls);
                }
                if let Some(values) = &targets {
                    for (row, value) in values.iter().enumerate() {
                        if !value.is_object() {
                            Bits::on(&mut present, row);
                        }
                    }
                }
                if self.owner_store && !Bits::full(&present, 0, items.rows) {
                    let source = base.materialize_field(path);
                    injected = Some(
                        (0..items.rows)
                            .map(|row| (!Bits::get(&present, row)).then(|| source.materialize(row)))
                            .collect(),
                    );
                }
                if Bits::none(&present) {
                    items = items.overlay(alias, &base.project(path));
                } else if !Bits::full(&present, 0, items.rows) {
                    let at: Rc<[usize]> = (0..items.rows)
                        .filter(|&row| !Bits::get(&present, row))
                        .collect();
                    let injected = items
                        .borrow_rows(&at)
                        .overlay(alias, &base.project(path).borrow_rows(&at));
                    items.scatter(&at, injected);
                }
            }
        }
        let mut scope = base.overlay(name, &items);
        if let Some(targets) = targets {
            scope.tracking = Some(Tracking {
                targets,
                writes: Rc::new(Writes {
                    name: Key::from(name),
                    owner: injected
                        .as_ref()
                        .and_then(|_| owner.map(|(key, _)| key.clone())),
                    saved: RefCell::default(),
                }),
                injected,
            });
        }
        scope
    }

    fn strip(
        &self,
        mut data: Data<'a>,
        owner: Option<&(Key, Key)>,
        at: Option<&Rc<[usize]>>,
        tracking: Option<&Tracking>,
    ) -> Data<'a> {
        let Some((alias, _)) = owner else { return data };
        if let Some(tracking) = tracking.filter(|t| t.injected.is_some()) {
            // The wrapper may have been left untouched, assigned the same
            // parent, or given a replacement, including an explicit null.
            // Only the original injection is absent on write-back.
            let field = data.materialize_field(alias);
            let clean: Rc<[usize]> = (0..data.rows)
                .filter(|&row| tracking.original_owner(row, &field.materialize(row)))
                .collect();
            if clean.len() == data.rows {
                return data.without(alias);
            }
            if !clean.is_empty() {
                data.scatter(&clean, data.borrow_rows(&clean).without(alias));
            }
            return data;
        }
        let field = match at {
            Some(rows) => self.items.borrow_rows(rows).materialize_field(alias),
            None => self.items.materialize_field(alias),
        };
        let Some(present) = field.presence(data.rows) else {
            return data;
        };
        if Bits::none(&present) {
            return data.without(alias);
        }
        let injected: Rc<[usize]> = (0..data.rows)
            .filter(|&row| !Bits::get(&present, row))
            .collect();
        if !injected.is_empty() {
            let clean = data.borrow_rows(&injected).without(alias);
            data.scatter(&injected, clean);
        }
        data
    }

    // An ordered batch commits ordinary writes before the next batch starts.
    // Recursive snapshots were visible to later cells of this batch, but
    // must not appear in the next sibling's copy of the same owner.
    pub fn stage(
        &mut self,
        name: &str,
        owner: Option<&(Key, Key)>,
        at: &Rc<[usize]>,
        scope: &Data<'a>,
    ) {
        debug_assert_eq!(scope.rows, at.len());
        if self.items.root().is_none() {
            return;
        }
        let written = self.strip(
            scope.project(name),
            owner,
            Some(at),
            scope.tracking.as_ref(),
        );
        let mut receiver = self.items.receiver().expect("writable items");
        for (index, &item) in at.iter().enumerate() {
            receiver.update(item, written.materialize_row(index));
        }
        if let Some(tracking) = &scope.tracking {
            let pending = &mut self.pending;
            let start = pending.len();
            for saved in tracking.writes.saved.borrow_mut().drain(..).rev() {
                pending.push(saved.swap());
            }
            pending[start..].reverse();
        }
        self.staged = true;
    }

    fn finish(&mut self, name: &str, owner: Option<&(Key, Key)>, scope: Data<'a>) -> Data<'a> {
        if self.staged {
            for field in self.pending.drain(..) {
                field.swap();
            }
            return self.items.clone();
        }
        self.commit(self.strip(scope.project(name), owner, None, scope.tracking.as_ref()))
    }

    // Publish an updated item through the private receiver, if it has one.
    // Typed records have no external handles and keep their column layout.
    fn commit(&mut self, output: Data<'a>) -> Data<'a> {
        let rows = self.items.rows;
        let Some(mut receiver) = self.items.receiver() else {
            return output;
        };
        let values = (0..rows)
            .map(|row| receiver.update(row, output.materialize_row(row)))
            .collect();
        Data::whole(values)
    }

    // A flat record item retains every scalar's form through a COW merge.
    // A nullable item, hidden receiver or ordered write needs the ordinary
    // comparison. Only ordinals and plain-key checks survive a layout hit.
    pub(super) fn bind_return<'s>(
        &self,
        plan: &super::plan::ItemReturn,
        parent: &'s mut Data<'a>,
        output: &'s Data<'a>,
        opened: Option<&Leaf<'a>>,
    ) -> Option<ListReturn<'s, 'a>> {
        use super::identity;
        let sibling = matches!(plan.source, proof::Recollect::Sibling { .. });
        let [(key, packed @ Leaf::Records(records))] = output.fields.as_slice() else {
            return None;
        };
        if parent.nulls.is_some()
            || !sibling && key.as_ref() != plan.source.path()
            || self.items.nulls.is_some()
            || !Bits::full(self.parent_mask.spans(), 0, parent.rows)
        {
            return None;
        }
        let path = plan.source.path();
        let slot = (*plan.parent.bind(&parent.fields, || {
            layout::count("list return parent bound", 1);
            let slot = parent.fields.first_slot(path)?;
            (parent.root().is_none()
                && parent.fields.last_slot(path) == Some(slot)
                && !parent.fields.below(path)
                && (!sibling
                    || parent.fields.first_slot(key).is_none() && !parent.fields.below(key)))
            .then_some(slot)
        }))?;
        let fields = &self.items.fields;
        if !*plan.items.bind(fields, || {
            layout::count("list return item fields bound", fields.len());
            fields
                .iter()
                .enumerate()
                .all(|(i, (key, _))| DotPath::plain(key) && fields.first_slot(key) == Some(i))
        }) {
            return None;
        }
        // An untouched nested field is already the original version, even
        // when its rank is sparse. A changed handle-bearing field can still
        // require the old representation on equality.
        let mut nested = false;
        for (key, value) in fields {
            if super::data::contains_handles(value) {
                let field = records.descriptor.record_slot(records.fields(), key)?;
                if !records.fields()[field].1.same(value) {
                    return None;
                }
                nested = true;
            }
        }
        let input = &parent.fields[slot].1;
        // A pass-through map opened all item columns, not the subset read
        // by the expression. Only substitute those columns for the exact
        // source version. A default, nested alias or live result receiver
        // still needs ordinary publication.
        if sibling
            && (nested
                || self.defaulted
                || !input.stable_cells()
                || !opened.is_some_and(|source| input.same(source))
                || super::data::contains_handles(packed))
        {
            return None;
        }
        let source = input.base()?;
        match source {
            Leaf::Records(_) => {}
            Leaf::Input(i)
                if i.column
                    .items()
                    .is_some_and(|child| matches!(child.values, Values::Struct { .. })) => {}
            _ if source.stable_cells() => {
                let column = source.native_storage()?;
                let Values::Any(values) = column.values else {
                    return None;
                };
                for row in 0..parent.rows {
                    // A default has no receiver to retain. A real empty
                    // array can still have a live alias and must be checked.
                    if self.defaulted && self.range(row).is_empty() && input.null(row) {
                        continue;
                    }
                    let (base, at) = input.origin(row)?;
                    if !base.same(source) {
                        return None;
                    }
                    let value = values.get(at)?;
                    let Variable::Array(items) = value else {
                        return None;
                    };
                    let items = items.borrow();
                    if items.len() != self.range(row).len()
                        || !identity::private_shells(
                            parent,
                            row,
                            path,
                            Some(value),
                            &items,
                            nested,
                            None,
                        )
                    {
                        Census::domain("list return alias guard rejected", 1, 0);
                        return None;
                    }
                }
                Census::domain("list return shells checked", self.items.rows, 0);
            }
            _ => return None,
        }
        Some(ListReturn {
            parent,
            slot,
            packed,
            defaulted: self.defaulted,
        })
    }

    // A column-wise merge preserves unchanged members, but synthesizes
    // fresh item records. An equal item keeps its receiver even when a
    // different item changes and the parent must install a new array.
    // Only revisit rows that can actually observe the original shells.
    pub(super) fn restore_shells(
        parent: &mut Data<'a>,
        sibling: Option<Sibling<'_, 'a>>,
        source: Leaf<'a>,
        shells: &ItemShells,
        caller: Option<super::identity::Observer<'_>>,
        output: &mut Data<'a>,
    ) {
        let [(_, result)] = output.fields.as_slice() else {
            return;
        };
        let mut comparison = ListComparison::default();
        let changed = sibling.as_ref().and_then(|s| s.changed.as_deref());
        let mut parents = 0;
        let mut checked = 0;
        let mut positions = Vec::new();
        let mut retained = Vec::new();
        for row in 0..output.rows {
            let _ = Self::objects(&source, row, |array, cells| {
                let old = cells.values;
                if old.is_empty() || cells.validity.is_some() {
                    return;
                }
                if let ItemShells::Replaced(path) = shells {
                    if super::identity::private_shells(parent, row, path, array, old, true, caller)
                    {
                        return;
                    }
                }
                if let Leaf::Records(records) = result {
                    let Some((start, end)) = records.range(row) else {
                        return;
                    };
                    if end - start != old.len() {
                        return;
                    }
                    checked += old.len();
                    let before = retained.len();
                    if let Some(changed) = changed {
                        for at in (start..end).step_by(64) {
                            let width = (end - at).min(64);
                            let equal =
                                !Bits::word(changed, at, width) & (u64::MAX >> (64 - width));
                            Bits::each(equal, at, |item| {
                                positions.push(item);
                                retained.push(old[item - start].clone());
                            });
                        }
                    } else {
                        for (item, prior) in (start..end).zip(old) {
                            if comparison.matches_item(records, item, prior) {
                                positions.push(item);
                                retained.push(prior.clone());
                            }
                        }
                    }
                    parents += usize::from(retained.len() != before);
                    return;
                }
                // Heterogeneous roots and singletons have no shared item
                // directory. Compare just the selected parent cell.
                let Variable::Array(mut items) = result.materialize(row) else {
                    return;
                };
                let values = Rc::make_mut(&mut items).get_mut();
                if values.len() != old.len() {
                    return;
                }
                for (item, prior) in values.iter_mut().zip(old) {
                    if *item == *prior {
                        *item = prior.clone();
                    }
                }
                positions.push(row);
                retained.push(Variable::Array(items));
                parents += 1;
            });
        }
        comparison.flush();
        if let Some(bits) = changed {
            if cfg!(test) || Census::on() {
                let updates = bits.iter().map(|w| w.count_ones() as usize).sum();
                Census::domain("mapped change bits", updates, 0);
                Census::domain("mapped change mask words", bits.len(), size_of::<u64>());
            }
        } else if checked != 0 {
            Census::domain("mapped items compared", checked, 0);
        }
        if let (Some(Sibling { slot, original, .. }), Leaf::Records(records)) = (sibling, result) {
            // Only complete, independent arrays qualify. An unchanged
            // item still shares one mutable receiver in both versions.
            // The request isolation pass seals these sparse overrides.
            if checked == records.count() && retained.len() < checked {
                let mut before = super::Object::record(original.clone());
                Census::domain("mapped source items forwarded", checked - retained.len(), 0);
                if !retained.is_empty() {
                    Census::domain("mapped item receivers", parents, 0);
                    Census::domain(
                        "mapped items retained",
                        retained.len(),
                        size_of::<Variable>(),
                    );
                    let positions: Rc<[usize]> = positions.into();
                    let cells = Leaf::Any(retained.into());
                    before = before.with_captures(positions.clone(), cells.clone());
                    let after = Self::packed(records, None)
                        .history_object()
                        .with_captures(positions, cells);
                    let mapped = records.with_items(after);
                    *parent.fields.leaf_mut(slot) = records.with_items(before);
                    *output.fields.leaf_mut(0) = mapped;
                } else {
                    *parent.fields.leaf_mut(slot) = records.with_items(before);
                }
                return;
            }
        }
        if retained.is_empty() {
            return;
        }
        Census::domain("mapped item receivers", parents, 0);
        if let Leaf::Records(records) = result {
            Census::domain(
                "mapped items retained",
                retained.len(),
                size_of::<Variable>(),
            );
            let items = Data::overlay_cells(records.count(), &positions, retained, || {
                Census::domain(
                    "mapped item routes",
                    records.count(),
                    size_of::<(usize, usize)>(),
                );
                Self::packed(records, None).history_object()
            });
            let list = records.with_items(items);
            *output.fields.leaf_mut(0) = list;
        } else {
            output.bind_lists(0, positions, retained);
        }
    }

    pub fn collect(&self, output: Data<'a>) -> Leaf<'a> {
        debug_assert_eq!(output.rows, self.items.rows);
        let rows = self.offsets.rows();
        // Missing and null fields have no items and both fit a packed
        // directory. Other inactive values must keep their original cells.
        let lists = self.untouched.is_none() && Bits::none(&self.singles);
        if lists && output.root().is_none() {
            Census::domain("list record output", output.rows, 0);
            let (fields, order) = output.record_fields();
            let records = Records::new(
                rows,
                self.offsets.ends.clone(),
                self.parent_mask.clone(),
                fields,
                output.nulls,
            )
            .with_order(order);
            return Leaf::Records(Rc::new(records));
        }
        if lists && output.nulls.is_none() {
            if let [(key, child)] = output.fields.as_slice() {
                if key.is_empty() {
                    Census::domain("list value output", output.rows, 0);
                    return List::packed(
                        child.clone(),
                        self.offsets.ends.clone(),
                        self.parent_mask.clone(),
                    );
                }
            }
        }
        if Bits::full(&self.singles, 0, rows) {
            return output.materialize_field("");
        }
        // Lists with heterogeneous root types or singleton receivers in the
        // same domain have no single struct layout. Only the result cell is
        // assembled here. The body is never re-executed to obtain another layout.
        Census::domain("list cell output", rows, size_of::<Variable>());
        let values = (0..rows)
            .map(|row| {
                if !Bits::get(self.parent_mask.spans(), row) {
                    return self
                        .untouched
                        .as_ref()
                        .map_or(Variable::Null, |input| input.materialize(row));
                }
                let range = self.range(row);
                if Bits::get(&self.singles, row) {
                    output.materialize_row(range.start)
                } else {
                    Variable::from_array(range.map(|item| output.materialize_row(item)).collect())
                }
            })
            .collect();
        let leaf = Leaf::Any(values);
        let present = self.parent_mask.presence();
        if self.named && !Bits::full(present, 0, rows) {
            Leaf::masked(leaf, present)
        } else {
            leaf
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use zen_expression::lane::{Columns, Dictionary};

    fn round_trip(leaf: &Leaf<'_>) {
        for named in [false, true] {
            let (domain, invalid) =
                Domain::open(&Data::one("items".into(), leaf.clone()), "items", named);
            let collected = domain.collect(domain.items.clone());
            for row in 0..leaf.len() {
                let value = leaf.materialize(row);
                assert_eq!(invalid.contains(&row), !named && value.as_array().is_none());
                assert_eq!(collected.materialize(row), value, "row {row}");
                let Some(array) = value.as_array() else {
                    assert!(domain.range(row).is_empty());
                    continue;
                };
                let array = array.borrow();
                assert_eq!(domain.range(row).len(), array.len());
                for (i, at) in domain.range(row).enumerate() {
                    assert_eq!(domain.offsets.owner(at), row);
                    assert_eq!(domain.items.materialize_row(at), array[i], "row {row}:{i}");
                }
            }
        }
    }

    #[test]
    fn logical_ranges_survive_selection_dictionary_masks_and_mixed_sources() {
        let numbers = Column::new(Values::I64(&[5, 6]));
        let fields = [
            ("always", numbers),
            ("maybe", Column::with_validity(numbers.values, &[0b1010], 1)),
            ("outer", Column::new(Values::I64(&[1, 2, 3, 4]))),
        ];
        let record = Values::Struct {
            fields: &fields,
            len: 2,
        };
        let objects = [json!({"x": 1}).into(), json!({"x": 2}).into()];
        let nested = Column::new(Values::List {
            offsets: &[0, 1, 4],
            child: (&numbers).into(),
        });
        let foreign = zen_expression::lane::Decimal128::new(&[11, 12], 1);
        for child in [
            numbers,
            nested,
            Column::new(Values::Any(&objects)),
            Column::new(Values::Decimal128(&foreign)),
            Column::new(record),
            Column::new(Values::Struct {
                fields: &[],
                len: 2,
            }),
            Column::with_validity(record, &[0b10110], 1),
            Column::new(Values::Bool {
                bits: &[],
                offset: 0,
            }),
        ] {
            for offsets in [&[0, 1][..], &[0, 1, 4, 4], &[0, -1, 3, 2], &[5, 6, 0, 1]] {
                let list = Column::new(Values::List {
                    offsets,
                    child: (&child).into(),
                });
                let masked = Column::with_validity(list.values, &[0b11010], 1);
                let coded = Column::with_validity(
                    Values::Dict {
                        keys: &[2, 0, 1, -1, 8, 0],
                        values: (&list).into(),
                    },
                    &[0b1011111],
                    0,
                );
                let repeated = Column::new(Values::Dict {
                    keys: &[2, 0, 1, 2, 3, 4, 5, 6],
                    values: (&coded).into(),
                });
                for column in [list, masked, coded, repeated] {
                    let leaf = Leaf::input(column, 8);
                    round_trip(&leaf);
                    round_trip(&leaf.pick(&Rc::from([4, 1, 0, 2, 1, 3, 7])));
                    let other = Leaf::Any(Rc::from([json!([{"x": 3}]).into()]));
                    let mixed = Leaf::stitched(
                        vec![leaf, other],
                        Rc::from([(0, 1), (1, 0), (0, 2), (0, 0)]),
                    );
                    round_trip(&mixed);
                }
            }
        }
    }

    #[test]
    fn short_child_keeps_the_typed_prefix_and_exact_work_count() {
        use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain as Work};
        let values = [5, 6];
        let child = Column::new(Values::I64(&values));
        for (offsets, beyond) in [(&[0, 1, 4, 4], 2), (&[0, 1, 2, 2], 0)] {
            let source = Column::new(Values::List {
                offsets,
                child: (&child).into(),
            });
            inspect::record_columns();
            let (domain, invalid) =
                Domain::open(&Data::one("".into(), Leaf::input(source, 3)), "", false);
            let work = inspect::columns();
            assert!(invalid.is_empty());
            assert_eq!(domain.items.rows, 2 + beyond);
            assert_eq!(
                work.contains(&Work("list ordinals beyond child", beyond)),
                beyond > 0
            );
            assert!(!work.iter().any(|e| matches!(
                e,
                Work(
                    "list dense indices" | "list item handles" | "native list materialized",
                    _
                )
            )));
            let raw = domain.items.root().unwrap();
            let Values::I64(borrowed) = raw.materialize_lane_column().values else {
                panic!("lost native child");
            };
            assert!(std::ptr::eq(borrowed, values.as_slice()));
            assert_eq!(raw.valued(2 + beyond), vec![3]);
            if beyond != 0 {
                let sparse = raw.pick(&Rc::from([3, 0, 2, 1]));
                for (row, expected) in [json!(null), json!(5), json!(null), json!(6)]
                    .into_iter()
                    .enumerate()
                {
                    assert_eq!(
                        sparse.materialize_lane_column().variable(row).to_value(),
                        expected
                    );
                    assert_eq!(
                        sparse.materialize_column().variable(row).to_value(),
                        expected
                    );
                }
            }
        }
    }

    #[test]
    fn sparse_high_coordinates_never_require_prefix_sized_masks() {
        let nested = [("x", Column::new(Values::I64(&[8])))];
        let fields = [
            (
                "optional",
                Column::with_validity(Values::I64(&[2]), &[1], 0),
            ),
            (
                "sub",
                Column::new(Values::Struct {
                    fields: &nested,
                    len: 1,
                }),
            ),
        ];
        let child = Column::new(Values::Struct {
            fields: &fields,
            len: 1,
        });
        let list = Column::new(Values::List {
            offsets: &[i32::MAX - 1, i32::MAX, 0, 1],
            child: (&child).into(),
        });
        let input = Data::one("".into(), Leaf::input(list, 3));
        let (opened, invalid) = Domain::open(&input, "", false);
        assert!(invalid.is_empty());
        assert_eq!(opened.items.rows, 2);
        assert_eq!(
            opened.items.materialize_row(0).to_value(),
            json!({"sub":{"x":null}})
        );
        let maybe = opened.items.materialize_field("optional");
        assert_eq!(maybe.presence(2), Some(vec![2]));
        assert_eq!(maybe.valued(2), vec![2]);
        let member = opened.items.materialize_field("sub.x");
        assert_eq!(member.valued(2), vec![2]);
        assert_eq!(member.materialize_column().variable(0), Variable::Null);
        assert_eq!(member.materialize_column().variable(1).to_value(), json!(8));
    }

    #[test]
    fn padded_any_cells_and_empty_native_objects_isolate_only_their_parents() {
        let values = [json!({"x":1}).into(), json!({"x":2}).into()];
        let masked = [("x", Column::with_validity(Values::I64(&[1, 2]), &[3], 0))];
        for child in [
            Column::new(Values::Any(&values)),
            Column::new(Values::Struct {
                fields: &masked,
                len: 2,
            }),
        ] {
            let list = Column::new(Values::List {
                offsets: &[0, 1, 2, 3, 3],
                child: (&child).into(),
            });
            let leaf = Leaf::input(list, 4);
            let (groups, _) = Domain::groups(&leaf, true, None);
            assert_eq!(groups, vec![Rc::<[usize]>::from([0, 1, 3]), Rc::from([2])]);
        }
    }

    #[test]
    fn sparse_struct_fields_are_not_padding_and_offset_checks_are_shared() {
        let fields = [("x", Column::with_validity(Values::I64(&[1, 2]), &[1], 0))];
        let child = Column::new(Values::Struct {
            fields: &fields,
            len: 2,
        });
        // The second object has no fields. A short child is different:
        // the first span can run beyond it even when the last end fits.
        for (offsets, padded) in [(&[0, 1, 2], false), (&[0, 3, 1], true)] {
            let list = Column::new(Values::List {
                offsets,
                child: (&child).into(),
            });
            let leaf = Leaf::input(list, 2);
            layout::record();
            for _ in 0..2 {
                assert_eq!(Domain::can_forward(&leaf), !padded);
                assert_eq!(
                    Domain::groups(&leaf, true, None).0.len(),
                    if padded { 2 } else { 0 }
                );
                assert_eq!(
                    Domain::field_groups(&leaf).len(),
                    if padded { 2 } else { 0 }
                );
                match Domain::peers(&leaf) {
                    PeerAccess::Fields => assert!(!padded),
                    PeerAccess::Groups(rows) => {
                        assert!(padded);
                        assert_eq!(rows, [0]);
                    }
                    PeerAccess::Ordered => panic!("one independent span survives"),
                }
            }
            let checked = layout::counts()
                .into_iter()
                .filter_map(|(k, n)| (k == "native list ends checked").then_some(n))
                .collect::<Vec<_>>();
            assert_eq!(checked, [if padded { 1 } else { 2 }]);
        }
    }

    fn projected<'a>(leaf: &Leaf<'a>, projection: &Projection) -> Data<'a> {
        let (groups, inspection) = Domain::groups(leaf, false, Some(projection));
        assert!(groups.is_empty());
        let (domain, errors) = Domain::open_fields(leaf, false, inspection, true, None);
        assert!(errors.is_empty());
        domain.items
    }

    #[test]
    fn oversized_sparse_subset_keeps_the_original_item_handles() {
        // A one-key row after 17 projected fields crosses both limits
        // from Members::shaped, even though its key order is compatible.
        const ROWS: usize = 61_682;
        let mut wide = VariableMap::new();
        for index in 0..17 {
            wide.insert_new_str(&format!("k{index}"), json!(index).into());
        }
        assert!(wide.slots().is_some());
        let first = Variable::from_object(wide);
        let mut narrow = VariableMap::new();
        narrow.insert_new_str("k0", json!(42).into());
        let narrow = Variable::from_object(narrow);
        let mut values = vec![narrow.clone(); ROWS];
        values[0] = first.clone();
        let leaf = Leaf::Any(Rc::from([Variable::from_array(values)]));

        layout::record();
        let (domain, errors) = Domain::open_fields(&leaf, false, Inspection::default(), true, None);
        let work = layout::counts();
        assert!(errors.is_empty());
        assert!(
            work.contains(&("list sparse subset rejected", 1)),
            "{work:?}"
        );
        assert!(!work.iter().any(|(k, _)| *k == "list general packing"));
        assert_eq!(domain.range(0), 0..ROWS);
        let root = domain.items.root().expect("whole item fallback");
        for (row, expected) in [(0, first), (ROWS - 1, narrow)] {
            let item = root.materialize(row);
            assert!(Rc::ptr_eq(
                &item.as_object().unwrap(),
                &expected.as_object().unwrap()
            ));
        }
        assert_eq!(domain.items.materialize_row(0).to_value()["k16"], 16);
        assert_eq!(
            domain.items.materialize_row(ROWS - 1).to_value(),
            json!({"k0":42})
        );
    }

    #[test]
    fn projected_subsets_preserve_gaps_explicit_nulls_and_collected_order() {
        let item = |a: bool, score: bool| {
            let mut object = VariableMap::new();
            if a {
                object.insert_new_str("a", Variable::Null);
            }
            object.insert_new_str("unused", Variable::Bool(true));
            if score {
                object.insert_new_str("score", json!(95).into());
            }
            object.insert_new_str("id", json!(7).into());
            Variable::from_object(object)
        };
        let full = item(true, true);
        let only_id = item(false, false);
        let scored = item(false, true);
        let values: Vec<_> = (0..131)
            .map(|row| match row {
                63 | 64 | 127 | 128 => only_id.clone(),
                1 | 66 | 126 | 129 => scored.clone(),
                _ => full.clone(),
            })
            .collect();
        let leaf = Leaf::input(
            Column::new(Values::List {
                offsets: &[0, 131],
                child: Dictionary::Any(&values),
            }),
            1,
        );
        let mut projection = Projection::default();
        for name in ["a", "score", "id"] {
            projection.add(name);
        }
        layout::record();
        let (domain, errors) =
            Domain::open_fields(&leaf, false, Inspection::new(Some(&projection)), true, None);
        assert!(errors.is_empty());
        let work = layout::counts();
        assert_eq!(
            work.iter()
                .filter(|(k, _)| *k == "list subset slots resolved")
                .count(),
            2,
            "{work:?}"
        );
        assert!(!work.iter().any(|(k, _)| *k == "list general packing"));
        let a = domain.items.materialize_field("a");
        let score = domain.items.materialize_field("score");
        assert!(matches!(
            score.materialize_column().values,
            Values::Scaled { .. }
        ));
        let history = domain.items.clone().history_object();
        let result = domain.collect(domain.items.clone()).materialize(0);
        let items = result.as_array().unwrap();
        let items = items.borrow();
        assert_eq!(items.len(), 131);
        for (row, item) in items.iter().enumerate() {
            let (has_a, has_score, expected) = match row {
                63 | 64 | 127 | 128 => (false, false, r#"{"id":7}"#),
                1 | 66 | 126 | 129 => (false, true, r#"{"score":95,"id":7}"#),
                _ => (true, true, r#"{"a":null,"score":95,"id":7}"#),
            };
            assert_eq!(a.present_at(row), has_a);
            assert_eq!(score.present_at(row), has_score);
            assert_eq!(serde_json::to_string(item).unwrap(), expected);
            assert_eq!(history.materialize(row), *item);
        }
        let receivers = Leaf::Any(values.clone().into());
        assert!(Domain::bind_receiver(&receivers, Some(&projection)).is_none());
    }

    #[test]
    fn subset_rows_keep_live_object_and_array_handles_without_exposing_holes() {
        let object: Variable = json!({"x":1}).into();
        let array: Variable = json!([1]).into();
        let item = |value: Option<&Variable>| {
            let mut map = VariableMap::new();
            map.insert_new_str("id", Variable::Bool(true));
            if let Some(value) = value {
                map.insert_new_str("value", value.clone());
            }
            Variable::from_object(map)
        };
        let values = [
            item(Some(&object)),
            item(None),
            item(Some(&array)),
            item(Some(&object)),
            item(None),
            item(Some(&array)),
        ];
        let leaf = Leaf::input(
            Column::new(Values::List {
                offsets: &[0, 6],
                child: Dictionary::Any(&values),
            }),
            1,
        );
        let mut projection = Projection::default();
        projection.add("value");
        let rows = projected(&leaf, &projection);
        let field = rows.materialize_field("value");
        let object = object.as_object().unwrap();
        let array = array.as_array().unwrap();
        for row in [0, 3] {
            assert!(Rc::ptr_eq(
                &object,
                &field.materialize(row).as_object().unwrap()
            ));
        }
        for row in [2, 5] {
            assert!(Rc::ptr_eq(
                &array,
                &field.materialize(row).as_array().unwrap()
            ));
        }
        object.borrow_mut().insert_str("x", json!(2).into());
        array.borrow_mut().push(json!(2).into());
        assert_eq!(rows.materialize_row(3).to_value(), json!({"value":{"x":2}}));
        assert_eq!(rows.materialize_row(5).to_value(), json!({"value":[1,2]}));
        for row in [1, 4] {
            assert_eq!(rows.materialize_row(row).to_value(), json!({}));
        }
    }

    #[test]
    fn projected_member_positions_survive_a_late_change_of_field_order() {
        use crate::compiled::runtime::inspect;

        let values: Vec<_> = (0..131)
            .map(|i| {
                let mut object = VariableMap::new();
                object.insert_new_str("unused", Variable::Bool(true));
                if i == 65 {
                    object.insert_new_str("y", Variable::Null);
                    object.insert_new_str("x", json!(i).into());
                } else {
                    object.insert_new_str("x", json!(i).into());
                    if i != 63 {
                        object.insert_new_str("y", Variable::Null);
                    }
                }
                Variable::from_object(object)
            })
            .collect();
        let leaf = Leaf::input(
            Column::new(Values::List {
                offsets: &[0, 131],
                child: Dictionary::Any(&values),
            }),
            1,
        );
        let mut projection = Projection::default();
        projection.add("x");
        projection.add("y");
        inspect::record_columns();
        let rows = projected(&leaf, &projection);
        let work = inspect::columns();
        let resolved = work
            .iter()
            .filter_map(|e| match e {
                inspect::ColumnEvent::Domain("member field positions resolved", n) => Some(*n),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(resolved, [2, 1, 2], "{work:?}");
        assert_eq!(rows.fields.len(), 2);
        for (row, expected) in [
            (63, r#"{"x":63}"#),
            (64, r#"{"x":64,"y":null}"#),
            (65, r#"{"y":null,"x":65}"#),
            (130, r#"{"x":130,"y":null}"#),
        ] {
            assert_eq!(
                serde_json::to_string(&rows.materialize_row(row)).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn native_any_items_share_guards_across_shapes_and_independent_projections() {
        let mut a = VariableMap::new();
        a.insert_new_str("x", json!(4).into());
        a.insert_new_str("y", json!(7).into());
        let mut b = VariableMap::new();
        b.insert_new_str("y", json!(8).into());
        b.insert_new_str("x", json!(5).into());
        let values = [Variable::from_object(a), Variable::from_object(b)];
        let leaf = Leaf::input(
            Column::new(Values::List {
                offsets: &[0, 1, 2],
                child: Dictionary::Any(&values),
            }),
            2,
        );
        let mut x = Projection::default();
        x.add("x");
        let mut both = x.clone();
        both.add("y");
        for _ in 0..2 {
            let rows = projected(&leaf, &x);
            assert_eq!(rows.materialize_row(0).to_value(), json!({"x":4}));
            assert_eq!(rows.materialize_row(1).to_value(), json!({"x":5}));
            let rows = projected(&leaf, &both);
            assert_eq!(
                serde_json::to_string(&rows.materialize_row(1)).unwrap(),
                r#"{"y":8,"x":5}"#
            );
        }
        layout::record();
        let rows = projected(&leaf, &x);
        let work = layout::counts();
        assert_eq!(rows.fields.len(), 1);
        assert_eq!(
            work.iter()
                .filter(|(k, _)| *k == "list projection hit")
                .count(),
            2
        );
        assert!(
            !work.iter().any(|(k, _)| matches!(
                *k,
                "list projection keys scanned" | "list shape keys scanned" | "list general packing"
            )),
            "{work:?}"
        );

        let Variable::Object(first) = &values[0] else {
            unreachable!()
        };
        first.borrow_mut().remove_str("x");
        let rows = projected(&leaf, &x);
        assert!(!rows.materialize_field("x").present_at(0));
        first.borrow_mut().insert_str("x", Variable::Null);
        let rows = projected(&leaf, &x);
        assert!(rows.materialize_field("x").present_at(0));
        assert_eq!(rows.materialize_row(0).to_value(), json!({"x":null}));
        first.borrow_mut().insert_str("unused.bad", Variable::Null);
        for warm in [false, true] {
            layout::record();
            let (groups, inspection) = Domain::groups(&leaf, false, Some(&x));
            let work = layout::counts();
            assert_eq!(groups, vec![Rc::<[usize]>::from([0]), Rc::from([1])]);
            assert!(matches!(inspection.dictionaries, Dictionaries::Unchecked));
            assert_eq!(work.contains(&("list shape keys scanned", 3)), !warm);
        }
    }

    #[test]
    fn dictionaries_guard_live_keys_and_only_revisit_the_order_when_needed() {
        let mut p = Projection::default();
        p.add("item.n");
        p.add("x");
        for width in [64, 1024] {
            let item = |x: Variable| {
                let mut map = VariableMap::new();
                map.insert_new_str("x", x);
                for i in 2..width {
                    map.insert_new_str(&format!("unused{i}"), Variable::Bool(true));
                }
                map.insert_new_str("item", json!({"n":7}).into());
                assert!(map.shape_id().is_none());
                Variable::from_object(map)
            };
            let a = item(Variable::Null);
            let b = item(json!(8).into());
            let leaf = Leaf::Any(Rc::from([
                Variable::from_array(vec![a.clone()]),
                Variable::from_array(vec![b.clone()]),
            ]));
            let Variable::Object(second) = &b else {
                unreachable!()
            };
            for value in [8, 11] {
                second.borrow_mut().insert_str("x", json!(value).into());
                layout::record();
                let rows = projected(&leaf, &p);
                let work = layout::counts();
                let total = |name: &str| {
                    work.iter()
                        .filter(|(k, _)| *k == name)
                        .map(|(_, n)| *n)
                        .sum::<usize>()
                };
                assert_eq!(total("list dictionary guard keys"), 2 * width);
                assert_eq!(total("list dictionary projected reads"), 4);
                assert_eq!(total("list dictionary packing keys"), 0);
                assert_eq!(
                    rows.materialize_row(0).to_value(),
                    json!({"x":null,"item":{"n":7}})
                );
                assert_eq!(
                    rows.materialize_row(1).to_value(),
                    json!({"x":value,"item":{"n":7}})
                );
            }
            second.borrow_mut().remove_str("x");
            assert!(!projected(&leaf, &p).materialize_field("x").present_at(1));
            second.borrow_mut().insert_str("x", json!(12).into());
            layout::record();
            let rows = projected(&leaf, &p);
            let work = layout::counts();
            assert!(work.contains(&("list dictionary packing keys", width)));
            assert_eq!(
                serde_json::to_string(&rows.materialize_row(1)).unwrap(),
                r#"{"item":{"n":7},"x":12}"#
            );
            second.borrow_mut().insert_str("bad.key", Variable::Null);
            let (groups, inspection) = Domain::groups(&leaf, false, Some(&p));
            assert_eq!(groups.len(), 2);
            assert!(matches!(inspection.dictionaries, Dictionaries::Unchecked));
            let irregular = projected(&leaf.pick(&Rc::from([1])), &p);
            assert!(irregular.root().is_some());
            assert_eq!(irregular.materialize_row(0), b);
        }
    }

    #[test]
    fn three_native_levels_compose_noncontiguous_selection_and_empty_ranges() {
        let numbers = [("n", Column::new(Values::I64(&[1, 2, 3])))];
        let number = Column::new(Values::Struct {
            fields: &numbers,
            len: 3,
        });
        let small = [(
            "c",
            Column::new(Values::List {
                offsets: &[0, 2, 2, 3],
                child: Dictionary::Column(&number),
            }),
        )];
        let small = Column::new(Values::Struct {
            fields: &small,
            len: 3,
        });
        let large = [(
            "b",
            Column::new(Values::List {
                offsets: &[0, 0, 1, 3],
                child: Dictionary::Column(&small),
            }),
        )];
        let large = Column::new(Values::Struct {
            fields: &large,
            len: 3,
        });
        let input = Columns::new(3).column(
            "a",
            Column::new(Values::List {
                offsets: &[0, 2, 2, 3],
                child: Dictionary::Column(&large),
            }),
        );
        let selected = Data::input(&input).pick(&Rc::from([2, 0, 1]));
        let (a, errors) = Domain::open(&selected, "a", false);
        assert!(errors.is_empty());
        let (b, _) = Domain::open(&a.items, "b", false);
        let (c, _) = Domain::open(&b.items, "c", false);
        assert_eq!(
            a.offsets.pairs().collect::<Vec<_>>(),
            [(0, 0), (1, 0), (1, 1)]
        );
        assert_eq!(
            b.offsets.pairs().collect::<Vec<_>>(),
            [(0, 0), (0, 1), (2, 0)]
        );
        assert_eq!(
            c.offsets.pairs().collect::<Vec<_>>(),
            [(1, 0), (2, 0), (2, 1)]
        );
        let inner = c.collect(c.items.clone());
        assert!(inner.records().is_some());
        let middle = b.collect(Data::one("c".into(), inner));
        let result = a.collect(Data::one("b".into(), middle));
        assert_eq!(result.records().unwrap().offsets(), &[0, 1, 3, 3]);
        for row in 0..3 {
            assert_eq!(
                result.materialize(row),
                selected.materialize_field("a").materialize(row)
            );
        }
    }

    #[test]
    fn named_lists_keep_presence_spans_and_item_nulls_in_their_own_coordinates() {
        use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain as Work};
        use crate::compiled::{ColumnarOutput, OutputColumn};
        let fields = [("v", Column::new(Values::I64(&[7, 99, 88])))];
        let items = Column::with_validity(
            Values::Struct {
                fields: &fields,
                len: 3,
            },
            &[0b101],
            0,
        );
        let list = Column::with_validity(
            Values::List {
                offsets: &[0, 2, 2, 3],
                child: (&items).into(),
            },
            &[0b011],
            0,
        );
        // A null item hides 99. A null referenced list hides 88.
        // The negative key is present null, the masked key is absent.
        let coded = Column::with_validity(
            Values::Dict {
                keys: &[0, -1, 1, 1, 2, 0],
                values: (&list).into(),
            },
            &[0b110111],
            0,
        );
        let source = Leaf::input(coded, 6);
        let (domain, errors) =
            Domain::open_fields(&source, true, Inspection::default(), false, None);
        assert!(errors.is_empty());
        assert_eq!(domain.items.rows, 4);
        let collected = domain.collect(domain.items.clone());
        for packed in [collected.clone(), source.listed(None).unwrap()] {
            let records = packed.records().expect("packed list");
            assert_eq!(records.offsets(), &[0, 2, 2, 2, 2, 2, 4]);
            assert_eq!(records.validity(), &[0b100101]);
            assert_eq!(records.nulls().as_deref(), Some(&[0b1010][..]));
            assert_eq!(packed.presence(6), Some(vec![0b110111]));
            assert_eq!(packed.valued(6), vec![0b100101]);
            let customer = Data::from_fields(
                6,
                vec![
                    (
                        "customer.keep".into(),
                        Leaf::input(Column::new(Values::I64(&[1; 6])), 6),
                    ),
                    ("customer.items".into(), packed.clone()),
                ],
            );
            for row in 0..6 {
                let value = customer.materialize_row(row).to_value();
                let fields = value["customer"].as_object().unwrap();
                assert_eq!(fields.contains_key("items"), row != 3);
                assert_eq!(packed.present_at(row), row != 3);
                assert_eq!(
                    value["customer"]["items"],
                    source.materialize(row).to_value()
                );
            }
            // Retaining an indexed receiver changes the item storage, never
            // which parent fields exist or which list spans can be read.
            let values = records.with_items(Leaf::nulls(4));
            assert_eq!(values.presence(6), packed.presence(6));
            assert_eq!(values.valued(6), packed.valued(6));
            assert_eq!(values.materialize(2).to_value(), json!([]));
        }
        let pick = collected.pick(&Rc::from([1, 3, 2, 5, 0, 4]));
        let masked = Leaf::masked(pick, &Rc::from([0b110111]));
        let view = masked.records().unwrap();
        assert_eq!(view.validity(), &[0b010100]);
        let spread = Leaf::scattered(masked, Rc::from([0, 2, 3, 4, 6, 7]), 8);
        assert_eq!(spread.presence(8), Some(vec![0b11001001]));
        assert_eq!(spread.valued(8), vec![0b01001000]);
        fn tile<'a>(field: Leaf<'a>) -> ColumnarOutput<'a> {
            ColumnarOutput {
                rows: field.len(),
                errors: vec![None; field.len()],
                columns: vec![OutputColumn::field("items".into(), field)],
                paths: Default::default(),
                traces: None,
            }
        }
        inspect::record_columns();
        let picked = tile(spread);
        assert_eq!(picked.columns[0].1.records().unwrap().valid, [0b01001000]);
        let mut lines = String::new();
        picked.write_rows(&mut lines);
        let output = ColumnarOutput::concatenate(vec![picked, tile(collected)]);
        let (_, column) = &output.columns[0];
        let joined = &column.0;
        assert_eq!(joined.presence(14), Some(vec![0b110111_11001001]));
        assert_eq!(joined.valued(14), vec![0b100101_01001000]);
        assert_eq!(
            output.columns[0].1.records().unwrap().valid,
            [0b100101_01001000]
        );
        let mut combined = String::new();
        output.write_rows(&mut combined);
        assert!(combined.starts_with(&lines));
        let (next, errors) = Domain::open_fields(joined, true, Inspection::default(), false, None);
        assert!(errors.is_empty());
        assert_eq!(next.items.rows, 6);
        let reissued = next.collect(next.items.clone());
        let events = inspect::columns();
        assert!(
            !events.iter().any(|e| matches!(
                e,
                Work(
                    "record item objects" | "list cell output" | "list dense records",
                    _
                )
            )),
            "{events:?}"
        );
        assert_eq!(combined.lines().count(), 14);
        for (row, line) in combined.lines().enumerate() {
            assert_eq!(reissued.present_at(row), joined.present_at(row));
            assert_eq!(reissued.materialize(row), joined.materialize(row));
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(line).unwrap(),
                output.row(row).to_value()
            );
        }
    }

    #[test]
    fn inactive_non_lists_do_not_become_null_when_the_item_result_is_packed() {
        let source = Leaf::Any(Rc::from([
            json!([]).into(),
            Variable::Null,
            json!(7).into(),
        ]));
        let (domain, errors) =
            Domain::open_fields(&source, true, Inspection::default(), false, None);
        assert!(errors.is_empty());
        let collected = domain.collect(Data::empty(0));
        for row in 0..3 {
            assert!(collected.present_at(row));
            assert_eq!(collected.materialize(row), source.materialize(row));
        }
    }

    #[test]
    fn heterogeneous_receivers_keep_empty_lists_nulls_and_missing_distinct() {
        let input = Data::whole(vec![
            json!({}).into(),
            json!({"m":null}).into(),
            json!({"m":[]}).into(),
            json!({"m":{"v":1}}).into(),
            json!({"m":[null,2,{}]}).into(),
            json!({"m":3}).into(),
        ]);
        let (members, errors) = Domain::open(&input, "m", true);
        assert!(errors.is_empty());
        assert_eq!(members.range(2), 0..0);
        assert_eq!(members.range(4), 1..4);
        let values = members.collect(members.items.clone());
        assert!(!values.present_at(0));
        assert!(values.present_at(1));
        assert_eq!(values.materialize(1), Variable::Null);
        assert_eq!(values.materialize(2).to_value(), json!([]));
        assert_eq!(values.materialize(3).to_value(), json!({"v":1}));
        assert_eq!(values.materialize(4).to_value(), json!([null, 2, {}]));
        assert_eq!(values.materialize(5).to_value(), json!(3));
        let (_, invalid) = Domain::open(&input, "m", false);
        assert_eq!(invalid, vec![0, 1, 3, 5]);
    }

    #[test]
    fn owner_writes_only_strip_the_original_injection_in_each_wave() {
        for staged in [false, true] {
            let source = json!({"group":{"members":[
                {"n":1}, {"n":2}, {"n":3}, {"n":4}, {"n":5,"group":null}
            ]}});
            let data = Data::whole(vec![source.clone().into()]).private();
            let (mut domain, _) = Domain::open(&data, "group.members", true);
            domain.owner_store = true;
            let owner = (Key::from("group"), Key::from("group"));
            let mut scope = domain.scope(&data, "item", Some(&owner));
            // Leave one binding untouched, rewrite another with the
            // original parent and one with a distinct but equal object.
            let parent = scope.materialize_field("item.group").materialize(0);
            scope.write_rows(
                "item.group".into(),
                &[1, 2, 3],
                Leaf::Any(Rc::from([parent.deep_clone(), parent, Variable::Null])),
            );
            if staged {
                let rows: Rc<[usize]> = Rc::from([3, 2, 4, 0, 1]);
                domain.stage("item", Some(&owner), &rows, &scope.pick(&rows));
            }
            let items = domain.finish("item", Some(&owner), scope);
            let output = domain.collect(items).materialize(0).to_value();
            assert!(output[0].get("group").is_none());
            assert_eq!(output[1]["group"], source["group"]);
            assert!(output[2].get("group").is_none());
            assert_eq!(output[3].get("group"), Some(&Value::Null));
            assert_eq!(output[4].get("group"), Some(&Value::Null));
        }
    }

    #[test]
    fn ordered_writes_defer_only_the_back_edge() {
        let source = json!({"group":{"members":[{"n":1},{"n":3}]}});
        let data = Data::whole(vec![source.clone().into()]).private();
        let (mut domain, _) = Domain::open(&data, "group.members", true);
        let owner = (Key::from("group"), Key::from("group"));
        let scope = domain.scope(&data, "item", Some(&owner));
        for i in 0..2 {
            let indices: Rc<[usize]> = Rc::from([i]);
            let mut active = scope.pick(&indices);
            active.write("item.saved".into(), active.materialize_field("item.group"));
            assert_eq!(
                active
                    .materialize_field("item.saved.members")
                    .materialize(0)
                    .as_array()
                    .unwrap()
                    .borrow()
                    .len(),
                2
            );
            active.write(
                "item.ok".into(),
                Leaf::Any(Rc::from([Variable::Bool(true)])),
            );
            domain.stage("item", Some(&owner), &indices, &active);
        }
        let items = domain.finish("item", Some(&owner), scope);
        let output = domain.collect(items).materialize(0).to_value();
        assert_eq!(output[0]["saved"], source["group"]);
        assert_eq!(
            output[1]["saved"],
            json!({"members":[{"n":1,"ok":true},{"n":3}]})
        );
        assert!(output[1].get("group").is_none());
    }
}
