//! A map owns the mapping from each compact child row to the row and local
//! index in its immediate caller. Applying this same mapping at each call
//! depth composes selection, zero-length lists, faults and observation.
use super::bindings::Projection;
use super::data::masked;
use super::effects::ItemShells;
use super::layout::{self, Item};
use super::{proof, Data, Key};
use crate::compiled::census::Census;
use crate::compiled::core::list::{Layout, Offsets, Positions};
use crate::compiled::leaf::{
    Bits, ColumnBuilder, Leaf, List, NativeLayout, NativeRows, Records, Shape, Store,
};
use crate::compiled::shred::Members;
use smallvec::SmallVec;
use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use zen_expression::lane::{Column, Values};
use zen_expression::Variable;
use zen_types::path::DotPath;
use zen_types::variable::VariableMap;

pub(crate) struct Domain<'a> {
    pub items: Data<'a>,
    // Installed only when this exact selection opened independent shells.
    // Native structs have none to alias. Dynamic shells first have to pass
    // promotion, including the caller's live alias and history checks.
    member: Option<proof::Member>,
    pub(super) offsets: Rc<Offsets>,
    valid: Vec<u64>,
    // A default makes the output span valid without proving the input
    // field existed. A new occurrence needs the parent's insertion rank.
    defaulted: bool,
    singles: Vec<u64>,
    // Missing and explicit null singleton receivers have no child. An empty
    // array also has no child, but is valid and must produce an empty array.
    present: Option<Vec<u64>>,
    // An optional receiver of another type is untouched by a named map.
    untouched: Option<Leaf<'a>>,
    staged: bool,
    pending: Vec<Deferred>,
}

// Keep both ends of the validated transfer borrowed until installation.
// Neither the input slot nor its effective occurrence can be rebound.
pub(super) struct ListReturn<'s, 'a> {
    parent: &'s mut Data<'a>,
    slot: usize,
    packed: &'s Leaf<'a>,
    defaulted: bool,
}

impl<'s, 'a> ListReturn<'s, 'a> {
    pub(super) fn into_parts(self) -> (&'s mut Data<'a>, usize, &'s Leaf<'a>, bool) {
        (self.parent, self.slot, self.packed, self.defaulted)
    }
}

// A scope can wrap an actual mutable item to inject a parent. A reference
// to that parent reaches the real receiver without necessarily reaching
// the wrapper. Keep that distinction through row selection.
#[derive(Clone, Debug)]
pub(super) struct Tracking {
    name: Key,
    targets: Rc<[Variable]>,
    saved: Rc<RefCell<Vec<Deferred>>>,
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
            name: self.name.clone(),
            targets: rows.iter().map(|&row| self.targets[row].clone()).collect(),
            saved: self.saved.clone(),
        }
    }

    pub(super) fn prepare(&self, row: usize, key: &str, value: &Variable) -> bool {
        if !matches!(value, Variable::Object(_) | Variable::Array(_)) {
            return false;
        }
        let Some(path) = DotPath::tail(key, &self.name) else {
            return false;
        };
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
                    self.saved.borrow_mut().push(Deferred {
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
            if shape.len() != values.len() {
                return false;
            }
            if self.last == Some(shape.id()) {
                return true;
            }
            if !Item::plain(shape) {
                return false;
            }
            self.last = Some(shape.id());
            return true;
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
        members: &mut Members,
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
    fn native(
        input: &crate::compiled::leaf::Input<'a>,
        child: Column<'a>,
        rows: NativeRows,
        projection: Option<&Projection>,
    ) -> Data<'a> {
        if input.descriptor.layered_items(child) {
            // An item directory cannot encode row-dependent precedence.
            // Only selected spans belong to this activation.
            let source = rows.bind(child);
            Census::domain("duplicate member item rows", rows.len(), 0);
            let cells = (0..rows.len()).map(|row| source.materialize(row)).collect();
            return Data::one(Key::from(""), Leaf::Any(cells));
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
                data.nulls = alive.map(|bits| Bits::of(len, |row| !Bits::get(&bits, row)).into());
                data
            }
            _ => Data::one(Key::from(""), rows.bind(child)),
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
        let (domain, invalid) = Self::open_fields(leaf, false, Inspection::default(), false, None);
        // A packed list's validity represents absence. Keep explicit null
        // dictionary references and duplicate member precedence in cells.
        if invalid.into_iter().any(|row| leaf.present_at(row))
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

    // A physical list can itself contain dynamic children. Named scopes
    // also need a distinct receiver for a null item (it cannot be written).
    fn irregular(
        leaf: &Leaf<'a>,
        named: bool,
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
            Values::Struct { fields, .. } if named => {
                // An empty object needs an explicit receiver even when
                // every other row can bind the same fields directly.
                // A field without a mask stays present beyond its buffer.
                if row.is_none() {
                    return column.validity.is_some()
                        || !fields.is_empty()
                            && fields.iter().all(|(_, field)| !Leaf::unmasked(*field));
                }
                live().is_some_and(|(a, b)| {
                    (a..b).any(|i| {
                        !column.valid(i) || fields.iter().all(|(_, field)| !field.valid(i))
                    })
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
            Leaf::Records(records) if named => records.nulls().is_some_and(|nulls| {
                row.is_none() || live().is_some_and(|(a, b)| !Bits::range(&nulls, a, b, false))
            }),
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
        let mut inspection = Inspection::new(projection);
        if leaf.len() < 2
            || leaf.base().is_some_and(|base| {
                Self::source(base) && !Self::irregular(base, named, None, &mut inspection)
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
                    Self::irregular(base, named, Some(at), &mut inspection),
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
        Self::fields_only(leaf)
            && leaf
                .base()
                .is_some_and(|base| !Self::irregular(base, true, None, &mut Inspection::default()))
    }

    // Inspect the selected span of an Any child directly. Asking the list
    // for its value would allocate an array and clone every child handle.
    fn objects<T>(
        leaf: &Leaf<'a>,
        row: usize,
        visit: impl FnOnce(Option<&Variable>, &[Variable]) -> T,
    ) -> Option<T> {
        let (base, at) = Self::origin(leaf, row)?;
        if let Some(child) = base.native_storage().and_then(|col| col.items()) {
            let Values::Any(values) = child.values else {
                return None;
            };
            let (a, b) = Self::span(base, at)?;
            if a == b {
                return Some(visit(None, &[]));
            }
            // An implicit trailing null cannot be promoted as an object.
            let selected = values.get(a..b)?;
            if child.validity.is_some() && (a..b).any(|i| !child.valid(i)) {
                return None;
            }
            return Some(visit(None, selected));
        }
        if !base.stable_cells() {
            return None;
        }
        let value = base.materialize(at);
        let Variable::Array(items) = &value else {
            return None;
        };
        let items = items.borrow();
        Some(visit(Some(&value), &items))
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
        for row in 0..leaf.len() {
            let len = Self::objects(leaf, row, |list, items| {
                super::identity::independent(list, items, |ids| observed(row, ids))
                    .then_some(items.len())
            })
            .flatten();
            if let Some(len) = len {
                ends.push(ends.last()?.checked_add(i32::try_from(len).ok()?)?);
                keep.push(row);
            }
        }
        if keep.is_empty() {
            return None;
        }
        let mut parts = vec![leaf.clone()];
        let mut at = Vec::new();
        let mut pending = vec![(0, keep.len())];
        while let Some((start, end)) = pending.pop() {
            let count = (ends[end] - ends[start]) as usize;
            let mut members = Members::new(count);
            let rows = &keep[start..end];
            if !rows.iter().all(|&row| {
                Self::objects(leaf, row, |_, items| {
                    // Independence checked every key before admission.
                    // No store or child issue intervenes between passes.
                    items.iter().all(|item| {
                        let Variable::Object(object) = item else {
                            return false;
                        };
                        let object = object.borrow();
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
            let (fields, order) = Self::members(count, members).record_fields();
            let offsets: Vec<_> = ends[start..=end].iter().map(|n| n - ends[start]).collect();
            let records = Leaf::Records(Rc::new(
                Records::new(rows.len(), offsets, Bits::ones(rows.len()), fields, None)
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
        let present = singleton.then(|| leaf.presence(rows).unwrap_or_else(|| Bits::ones(rows)));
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
        let (mut items, offsets, valid, typed) = if let Some((input, child)) = native {
            // Bind fields only after all logical spans have been checked.
            // Apply child validity in compact coordinates, even when the
            // source skipped the entire physical buffer.
            let mut layout = NativeLayout::new(rows, child.len());
            Self::spans(leaf, singleton, &mut invalid, |span| layout.push(span));
            let (offsets, valid, selection) = layout.finish();
            let items = Self::native(input, child, selection, projection);
            (items, offsets, valid, true)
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
            .map(|bound| bound.proof());
        if member.is_some() {
            Census::domain("independent member rows", items.rows, 0);
        }
        let domain = Self {
            member,
            items,
            offsets,
            valid,
            defaulted: false,
            singles,
            present,
            untouched,
            staged: false,
            pending: Vec::new(),
        };
        (domain, invalid)
    }

    fn members(count: usize, members: Members) -> Data<'a> {
        Census::domain("list dynamic fields", count, 0);
        let (fields, order) = members.finish();
        let mut data = Data::from_fields(count, fields);
        data.order = order;
        data
    }

    // Different source shapes can still fill the same final Lane columns
    // when their projected names agree in order. No expression has run if
    // missing fields or a different order require sparse packing.
    fn fields(
        count: usize,
        projection: Option<&Projection>,
        dictionaries: &Dictionaries<'_>,
        visit: impl Fn(&mut dyn FnMut(&Variable) -> bool) -> bool,
    ) -> Option<Data<'a>> {
        let mut bound: Option<Rc<Item>> = None;
        let mut columns = Vec::new();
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
                let Some(plan) = Item::bind(shape, projection) else {
                    return false;
                };
                if let Some(previous) = &bound {
                    if !previous.compatible(&plan) {
                        general = true;
                        return false;
                    }
                } else {
                    columns.resize_with(plan.slots().len(), || ColumnBuilder::with_capacity(count));
                }
                bound = Some(plan);
            }
            let plan = bound.as_ref().unwrap();
            for (&slot, column) in plan.slots().iter().zip(&mut columns) {
                match &values[slot] {
                    Variable::Null => column.push_any(Variable::Null),
                    value => column.push_variable(value.clone()),
                }
            }
            true
        }) {
            Census::domain("list dynamic fields", count, 0);
            Census::domain("list bound slots", columns.len(), 0);
            let mut data = Data::empty(count);
            if let Some(plan) = bound {
                data.fields = plan.fields(columns.into_iter().map(|c| Leaf::typed(c.finish())));
            }
            return Some(data);
        }
        if !general {
            layout::count("list irregular fallback", 1);
            return None;
        }
        drop(columns);
        layout::count("list general packing", 1);
        let mut members = Members::new(count);
        if visit(&mut |item| {
            let Variable::Object(object) = item else {
                return false;
            };
            let object = object.borrow();
            let Some((shape, values)) = object.slots() else {
                return dictionaries.push(&mut members, &object, projection);
            };
            let Some(plan) = Item::bind(shape, projection) else {
                return false;
            };
            shape.len() == values.len()
                && members.push(
                    values.len(),
                    plan.names()
                        .iter()
                        .zip(plan.slots())
                        .map(|(key, &slot)| Some((key.as_ref(), &values[slot]))),
                )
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
        let visit = |accept: &mut dyn FnMut(&Variable) -> bool| {
            (0..leaf.len()).filter(|&row| layout.valid(row)).all(|row| {
                match leaf.materialize(row) {
                    Variable::Array(items) => items.borrow().iter().all(&mut *accept),
                    object @ Variable::Object(_) if singleton => accept(&object),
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
        Bits::on(&mut self.valid, row);
        if let Some(present) = &mut self.present {
            Bits::on(present, row);
        }
    }

    pub fn range(&self, parent: usize) -> Range<usize> {
        self.offsets.range(parent)
    }

    // Transfer the original owner ranges and validity to a frozen list
    // observation after the physical result has been collected.
    pub(super) fn into_list_layout(self) -> (Rc<Offsets>, Vec<u64>) {
        debug_assert!(self.present.is_none());
        (self.offsets, self.valid)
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

    pub(super) fn named(&self, parent: &Data<'a>, map: &super::Map) -> Data<'a> {
        match &self.member {
            Some(member) => self.scope(parent, member.name(), None),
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
                let result = self.collect(scope.project(member.name()));
                parent.write(member.path().clone(), result);
            }
            None => {
                let name = map.name.as_ref().expect("named map");
                parent.write(
                    map.path.clone(),
                    self.finish(name, map.owner.as_ref(), scope),
                );
            }
        }
    }

    pub(super) fn parents(&self, parent: &Data<'a>) -> Data<'a> {
        Census::domain("list parent view", self.items.rows, 0);
        parent.select(&Positions::ranges(self.offsets.clone(), None))
    }

    // Bind a named item beside the caller fields. Inject a parent reference
    // only where the item does not declare that field, including explicit null.
    pub fn scope(&self, parent: &Data<'a>, name: &str, owner: Option<&(Key, Key)>) -> Data<'a> {
        Self::wrap(self.parents(parent), self.items.clone(), name, owner)
    }

    pub(super) fn scope_at(
        &self,
        parent: &Data<'a>,
        name: &str,
        owner: Option<&(Key, Key)>,
        at: &Rc<[usize]>,
    ) -> Data<'a> {
        let owners = at.iter().map(|&i| self.offsets.owner(i)).collect();
        Self::wrap(parent.pick(&owners), self.items.pick(at), name, owner)
    }

    fn wrap(
        base: Data<'a>,
        mut items: Data<'a>,
        name: &str,
        owner: Option<&(Key, Key)>,
    ) -> Data<'a> {
        let targets: Option<Rc<[Variable]>> = items
            .root()
            .map(|leaf| (0..items.rows).map(|row| leaf.materialize(row)).collect());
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
                if Bits::none(&present) {
                    items = items.overlay(alias, &base.project(path));
                } else if !Bits::full(&present, 0, items.rows) {
                    let at: Rc<[usize]> = (0..items.rows)
                        .filter(|&row| !Bits::get(&present, row))
                        .collect();
                    let injected = items
                        .pick(&at)
                        .overlay(alias, &base.project(path).pick(&at));
                    items.scatter(&at, injected);
                }
            }
        }
        let mut scope = base.overlay(name, &items);
        if let Some(targets) = targets {
            scope.tracking = Some(Tracking {
                name: Key::from(name),
                targets,
                saved: Rc::default(),
            });
        }
        scope
    }

    fn strip(
        &self,
        mut data: Data<'a>,
        owner: Option<&(Key, Key)>,
        at: Option<&Rc<[usize]>>,
    ) -> Data<'a> {
        let Some((alias, _)) = owner else { return data };
        let field = match at {
            Some(rows) => self.items.pick(rows).materialize_field(alias),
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
            let clean = data.pick(&injected).without(alias);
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
        let written = self.strip(scope.project(name), owner, Some(at));
        let mut receiver = self.items.receiver().expect("writable items");
        for (index, &item) in at.iter().enumerate() {
            receiver.update(item, written.materialize_row(index));
        }
        if let Some(tracking) = &scope.tracking {
            let pending = &mut self.pending;
            let start = pending.len();
            for saved in tracking.saved.borrow_mut().drain(..).rev() {
                pending.push(saved.swap());
            }
            pending[start..].reverse();
        }
        self.staged = true;
    }

    pub fn finish(&mut self, name: &str, owner: Option<&(Key, Key)>, scope: Data<'a>) -> Leaf<'a> {
        if self.staged {
            for field in self.pending.drain(..) {
                field.swap();
            }
            return self.collect(self.items.clone());
        }
        self.commit(self.strip(scope.project(name), owner, None))
    }

    // Publish an updated item through the private receiver, if it has one.
    // Typed records have no external handles and keep their column layout.
    fn commit(&mut self, output: Data<'a>) -> Leaf<'a> {
        let rows = self.items.rows;
        let Some(mut receiver) = self.items.receiver() else {
            return self.collect(output);
        };
        let values = (0..rows)
            .map(|row| receiver.update(row, output.materialize_row(row)))
            .collect();
        self.collect(Data::whole(values))
    }

    // A flat record item retains every scalar's form through a COW merge.
    // A nullable item, hidden receiver or ordered write needs the ordinary
    // comparison. Only ordinals and plain-key checks survive a layout hit.
    pub(super) fn bind_return<'s>(
        &self,
        plan: &super::plan::ItemReturn,
        parent: &'s mut Data<'a>,
        output: &'s Data<'a>,
    ) -> Option<ListReturn<'s, 'a>> {
        use super::identity;
        let [(key, packed @ Leaf::Records(records))] = output.fields.as_slice() else {
            return None;
        };
        if parent.nulls.is_some()
            || key.as_ref() != plan.source.path()
            || self.items.nulls.is_some()
            || !Bits::full(&self.valid, 0, parent.rows)
        {
            return None;
        }
        let path = plan.source.path();
        let slot = (*plan.parent.bind(&parent.fields, || {
            layout::count("list return parent bound", 1);
            let slot = parent.fields.first_slot(path)?;
            (parent.root().is_none()
                && parent.fields.last_slot(path) == Some(slot)
                && !parent.fields.below(path))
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
        parent: &Data<'a>,
        source: Leaf<'a>,
        shells: &ItemShells,
        caller: Option<super::identity::Observer<'_>>,
        output: &mut Data<'a>,
    ) {
        let [(_, result)] = output.fields.as_slice() else {
            return;
        };
        let mut positions = Vec::new();
        let mut lists = Vec::new();
        for row in 0..output.rows {
            let _ = Self::objects(&source, row, |array, old| {
                if old.is_empty() {
                    return;
                }
                if let ItemShells::Replaced(path) = shells {
                    if super::identity::private_shells(parent, row, path, array, old, true, caller)
                    {
                        return;
                    }
                }
                let Variable::Array(mut items) = result.materialize(row) else {
                    return;
                };
                // A packed row decodes into an owned array. Reuse it even
                // when all its items changed, without a second decode.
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
                lists.push(Variable::Array(items));
            });
        }
        if !lists.is_empty() {
            Census::domain("mapped item receivers", lists.len(), 0);
            output.bind_lists(0, positions, lists);
        }
    }

    pub fn collect(&self, output: Data<'a>) -> Leaf<'a> {
        debug_assert_eq!(output.rows, self.items.rows);
        let rows = self.offsets.rows();
        if Bits::none(&self.singles)
            && output.root().is_none()
            && self.present.as_ref().is_none_or(|bits| {
                bits.iter()
                    .zip(&self.valid)
                    .all(|(&present, &valid)| (present & !valid) == 0)
            })
        {
            Census::domain("list record output", output.rows, 0);
            let (fields, order) = output.record_fields();
            let records = Records::new(
                rows,
                self.offsets.ends.clone(),
                self.valid.clone(),
                fields,
                output.nulls,
            )
            .with_order(order);
            return Leaf::Records(Rc::new(records));
        }
        if self.present.is_none() && output.nulls.is_none() {
            if let [(key, child)] = output.fields.as_slice() {
                if key.is_empty() {
                    Census::domain("list value output", output.rows, 0);
                    return List::leaf(
                        child.clone(),
                        self.offsets.ends.clone(),
                        self.valid.clone().into(),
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
                if !Bits::get(&self.valid, row) {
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
        match &self.present {
            Some(bits) => masked(leaf, bits.clone()),
            None => leaf,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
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

    fn projected<'a>(leaf: &Leaf<'a>, projection: &Projection) -> Data<'a> {
        let (groups, inspection) = Domain::groups(leaf, false, Some(projection));
        assert!(groups.is_empty());
        let (domain, errors) = Domain::open_fields(leaf, false, inspection, true, None);
        assert!(errors.is_empty());
        domain.items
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
        let output = domain
            .finish("item", Some(&owner), scope)
            .materialize(0)
            .to_value();
        assert_eq!(output[0]["saved"], source["group"]);
        assert_eq!(
            output[1]["saved"],
            json!({"members":[{"n":1,"ok":true},{"n":3}]})
        );
        assert!(output[1].get("group").is_none());
    }
}
