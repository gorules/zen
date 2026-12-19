//! Lane receives one immutable item directory in the source coordinates.
//! Parent picks change the offsets consulted by Lane, never the child
//! payload, the order slots, or the visibility masks of individual keys.
use super::nested::{Group, Member, Source};
use super::{Bits, Column, Leaf, ListView, Records, Values};
use crate::compiled::census::Census;
use crate::compiled::runtime::{BoundLayout, Descriptor, LayoutSite};
use ahash::HashMap;
use std::borrow::Cow;
use std::cell::{OnceCell, RefCell};
use std::rc::{Rc, Weak};
use zen_expression::lane::{
    Dictionary, LaneRunner, PackedAccess, PackedRead, PackedView, Projected, Projection,
};
use zen_expression::Variable;
use zen_types::variable::VariableMap;

// Native lists already carry Lane's item offsets. A deep scalar path can
// keep those coordinates and read the final column directly. An escaping
// container uses the ordinary packed receiver protocol instead.
#[derive(Debug)]
pub(crate) enum NativePlan {
    Direct,
    Receivers,
    Columns(Vec<NativePath>),
}

#[derive(Debug)]
pub(crate) struct NativePath {
    site: u32,
    depth: usize,
    column: Option<NativeColumn>,
    codes: Option<Box<[i32]>>,
}

#[derive(Debug)]
struct NativeColumn {
    slots: smallvec::SmallVec<[usize; 4]>,
    mask: Visibility,
}

fn native_column<'s>(mut column: Column<'s>, slots: &[usize]) -> &'s Column<'s> {
    let (&last, parents) = slots.split_last().expect("projected native field");
    for &slot in parents {
        let Values::Struct { fields, .. } = column.values else {
            unreachable!("bound native path")
        };
        column = fields[slot].1;
    }
    let Values::Struct { fields, .. } = column.values else {
        unreachable!("bound native parent")
    };
    &fields[last].1
}

// The common dictionary needs only its original keys and the final
// field column. Compose nested dictionaries or validity in code space
// once per bound site. Each occurrence keeps its logical item ordinal.
fn native_codes(child: Column<'_>, leaf: &NativeColumn) -> Option<Box<[i32]>> {
    let Values::Dict { keys, values, .. } = child.values else {
        return None;
    };
    let payload = values.column();
    if matches!(payload.values, Values::Struct { .. })
        && payload.validity.is_none()
        && matches!(leaf.mask, Visibility::Column)
    {
        return None;
    }
    let resolve = |key: i32| {
        let mut at = usize::try_from(key).ok()?;
        let mut column = payload;
        while let Values::Dict { values, .. } = column.values {
            if !column.valid(at) {
                return None;
            }
            at = column.code(at)?;
            column = values.column();
        }
        if !column.valid(at) || matches!(&leaf.mask, Visibility::Both(bits) if !Bits::get(bits, at))
        {
            return None;
        }
        i32::try_from(at).ok()
    };
    Some(keys.iter().map(|&key| resolve(key).unwrap_or(-1)).collect())
}

// Resolve native descendants once, retaining visibility at every level.
// The caller checks the item itself. A mapped field also contributes a
// presence bitmap, independently of its native payload's validity.
fn native_path(
    root: &Descriptor,
    mut column: Column<'_>,
    keys: &[std::sync::Arc<str>],
    mapped: Option<(&[u64], usize)>,
) -> Result<Option<NativeColumn>, ()> {
    // A native list offset can address cells beyond a struct's
    // advertised length. Preserve every visible bit in the field
    // buffers, including when one validity bitmap is shorter.
    let window = |bits: &[u64], offset: usize| {
        let available = bits.len().saturating_mul(64).saturating_sub(offset);
        Bits::window(
            bits,
            offset,
            mapped.map_or(available, |(_, count)| count.min(available)),
        )
    };
    let mut visible: Option<Vec<u64>> = None;
    let mut slots = smallvec::SmallVec::<[usize; 4]>::new();
    for (depth, key) in keys.iter().enumerate() {
        let Values::Struct { fields, .. } = column.values else {
            return Err(());
        };
        // The descriptor's names belong to exactly one struct layout.
        let nested = Descriptor::default();
        let layout = if depth == 0 { root } else { &nested };
        let Some(slot) = layout.member_slot(fields, key)? else {
            return Ok(None);
        };
        if depth != 0 || mapped.is_some() {
            if let Some((bits, offset)) = column.validity {
                let valid = window(bits, offset);
                if let Some(mask) = &mut visible {
                    mask.truncate(valid.len());
                    Bits::and(mask, &valid);
                } else {
                    visible = Some(valid);
                }
            }
        }
        slots.push(slot);
        column = fields[slot].1;
    }
    let mut terminal = column;
    while let Values::Dict { values, .. } = terminal.values {
        terminal = values.column();
    }
    if matches!(terminal.values, Values::Struct { .. } | Values::List { .. }) {
        return Err(());
    }
    let mask = match (visible, mapped) {
        (None, None) => Visibility::Column,
        (None, Some((bits, count))) => Visibility::bind(column, bits, count),
        (Some(mut mask), presence) => {
            if let Some((bits, _)) = presence {
                mask.truncate(bits.len());
                Bits::and(&mut mask, bits);
            }
            if let Some((bits, offset)) = column.validity {
                let valid = window(bits, offset);
                mask.truncate(valid.len());
                Bits::and(&mut mask, &valid);
            }
            Visibility::Both(mask)
        }
    };
    Ok(Some(NativeColumn { slots, mask }))
}

impl NativePlan {
    pub(crate) fn bind(child: Column<'_>, read: &PackedRead) -> Self {
        let mut fields = child;
        while let Values::Dict { values, .. } = fields.values {
            fields = values.column();
        }
        if !matches!(fields.values, Values::Struct { .. }) {
            return Self::Direct;
        }
        if matches!(read.access(), PackedAccess::Shared | PackedAccess::Indexed) {
            return Self::Receivers;
        }
        let root = Descriptor::default();
        let mut paths = Vec::new();
        for path in read.paths() {
            let Ok(column) = native_path(&root, fields, &path.keys, None) else {
                // Ambiguous labels and container results both require
                // the row-aware receiver semantics.
                return Self::Receivers;
            };
            if path.keys.len() > 1 || matches!(child.values, Values::Dict { .. }) {
                let codes = column.as_ref().and_then(|leaf| native_codes(child, leaf));
                paths.push(NativePath {
                    site: path.site,
                    depth: path.keys.len(),
                    column,
                    codes,
                });
            }
        }
        if paths.is_empty() {
            Self::Direct
        } else {
            Census::domain("native deep paths bound", paths.len(), 0);
            Self::Columns(paths)
        }
    }
}

pub(crate) struct NativeView<'s> {
    pub child: Column<'s>,
    pub plan: BoundLayout<NativePlan>,
    pub forward: bool,
}

impl PackedView for NativeView<'_> {
    fn forwarded(&self) -> bool {
        self.forward
    }
    fn element_receivers(&self) -> bool {
        false
    }

    fn projection(&self, site: u32) -> Option<Projection<'_>> {
        let NativePlan::Columns(paths) = &*self.plan else {
            unreachable!("native columns")
        };
        let path = &paths[paths.binary_search_by_key(&site, |path| path.site).ok()?];
        let read = if let Some(leaf) = &path.column {
            let mut root = self.child;
            while let Values::Dict { values, .. } = root.values {
                root = values.column();
            }
            let column = native_column(root, &leaf.slots);
            Census::domain("native projected column", 1, 0);
            Projected::Column(match self.child.values {
                Values::Dict { keys, .. } => Column {
                    values: Values::Dict {
                        keys: path.codes.as_deref().unwrap_or(keys),
                        values: Dictionary::Column(column),
                    },
                    validity: self.child.validity,
                },
                _ => leaf.mask.apply(*column, &[]),
            })
        } else {
            Projected::Missing
        };
        Some(Projection {
            fields: path.depth,
            read,
        })
    }

    fn receiver(&self, _: usize, _: usize, _: usize) -> Variable {
        unreachable!("scalar member")
    }
    fn item(&self, _: usize, _: usize, _: usize) -> Variable {
        unreachable!("field-only input")
    }
    fn list(&self, _: usize, _: usize, _: usize) -> Variable {
        unreachable!("field-only input")
    }
}

#[derive(Debug)]
pub(crate) struct ProjectedItems {
    // The directory remains available for typed direct fields and folds.
    fields: Vec<(usize, Visibility)>,
    // Only deep or reconstructed members need a separate read strategy.
    paths: Vec<(u32, Path)>,
    receivers: bool,
    element_receivers: bool,
}

#[derive(Debug)]
struct Path {
    fields: usize,
    slots: Box<[usize]>,
    target: Target,
}

#[derive(Debug)]
enum Target {
    Missing,
    Column(Visibility),
    Native(Box<[usize]>, Visibility),
    Stored(usize, Visibility),
    Receiver,
}

#[derive(Debug)]
enum Visibility {
    Column,
    Present,
    Both(Vec<u64>),
}

impl Visibility {
    fn bind(column: Column<'_>, present: &[u64], count: usize) -> Self {
        if Bits::full(present, 0, count) {
            Self::Column
        } else if let Some((valid, offset)) = column.validity {
            let mut mask = Bits::window(valid, offset, count);
            Bits::and(&mut mask, present);
            mask.iter_mut()
                .skip(present.len())
                .for_each(|word| *word = 0);
            Self::Both(mask)
        } else {
            Self::Present
        }
    }

    fn apply<'s>(&'s self, mut column: Column<'s>, present: &'s [u64]) -> Column<'s> {
        match self {
            Self::Column => {}
            Self::Present => column.validity = Some((present, 0)),
            Self::Both(mask) => column.validity = Some((mask, 0)),
        }
        column
    }
}

#[derive(Clone, Copy)]
enum Value<'s, 'a> {
    Column(&'s Leaf<'a>),
    Group(&'s Group<'a>),
}

#[derive(Clone, Copy)]
struct Field<'s, 'a> {
    name: &'s str,
    present: &'s [u64],
    source: Value<'s, 'a>,
    id: usize,
}

impl<'s, 'a> From<&'s Member<'a>> for Field<'s, 'a> {
    fn from(member: &'s Member<'a>) -> Self {
        let source = match &member.source {
            Source::Field(leaf) => Value::Column(leaf),
            Source::Children(group) => Value::Group(group),
        };
        Self {
            name: &member.name,
            present: &member.present,
            source,
            id: member.id,
        }
    }
}

impl<'s, 'a> Field<'s, 'a> {
    fn column(self) -> Column<'s> {
        let Value::Column(leaf) = self.source else {
            unreachable!("linked field")
        };
        leaf.materialize_lane_column()
    }

    fn reconstructs(self) -> bool {
        match self.source {
            Value::Column(leaf) => leaf.reconstructs(true),
            Value::Group(_) => true,
        }
    }

    // A mapped payload can itself be a native struct or immutable field
    // version. Resolve unique scalar descendants without converting their
    // parent, retaining its validity at every level. Duplicate names have
    // row-dependent precedence and use the ordinary object semantics.
    fn descendant(self, keys: &[std::sync::Arc<str>], count: usize) -> Option<Target> {
        let Value::Column(leaf) = self.source else {
            return None;
        };
        if let Leaf::Object(object) = leaf {
            let path = keys
                .iter()
                .map(|key| zen_types::path::DotPath::escape(key))
                .collect::<Vec<_>>()
                .join(".");
            let (slot, field) = object.unique_field(&path)?;
            if field.reconstructs(true) {
                return None;
            }
            let mask = Visibility::bind(field.materialize_lane_column(), self.present, count);
            return Some(Target::Stored(slot, mask));
        }
        let Leaf::Input(input) = leaf else {
            return None;
        };
        let column = native_path(
            &input.descriptor,
            input.column,
            keys,
            Some((self.present, count)),
        );
        Some(match column.ok()? {
            None => Target::Missing,
            Some(leaf) => Target::Native(leaf.slots.into_vec().into_boxed_slice(), leaf.mask),
        })
    }
}

impl<'a> Records<'a> {
    fn slot(&self, key: &str) -> Option<usize> {
        match self.nested() {
            Some(group) => group.slot(key),
            None => self.descriptor.record_slot(&self.fields, key),
        }
    }

    fn field(&self, index: usize) -> Field<'_, 'a> {
        if let Some(group) = self.nested() {
            return Field::from(&group.members[index]);
        }
        let (name, leaf, present) = &self.fields[index];
        Field {
            name: name.as_str(),
            present,
            source: Value::Column(leaf),
            id: index + 1,
        }
    }

    // A missing member consumes the remaining literal suffix. A physical
    // payload consumes only its own prefix. Lane retains any remaining
    // string, key or index operations in their original order.
    fn path(&self, keys: &[std::sync::Arc<str>]) -> Option<Path> {
        let first = self.slot(&keys[0])?;
        let mut field = self.field(first);
        if !field.reconstructs() {
            return None;
        }
        let mut slots = vec![first];
        for key in &keys[1..] {
            let Value::Group(group) = field.source else {
                break;
            };
            let Some(index) = group.slot(key) else {
                return Some(Path {
                    fields: keys.len(),
                    slots: Box::default(),
                    target: Target::Missing,
                });
            };
            slots.push(index);
            field = Field::from(&group.members[index]);
        }
        if keys.len() > slots.len() {
            if let Some(target) = field.descendant(&keys[slots.len()..], self.count()) {
                return Some(Path {
                    fields: keys.len(),
                    slots: slots.into_boxed_slice(),
                    target,
                });
            }
        }
        let target = if field.reconstructs() {
            Target::Receiver
        } else {
            Target::Column(Visibility::bind(
                field.column(),
                field.present,
                self.count(),
            ))
        };
        Some(Path {
            fields: slots.len(),
            slots: slots.into_boxed_slice(),
            target,
        })
    }

    fn resolve(&self, path: &Path) -> Field<'_, 'a> {
        let mut field = self.field(path.slots[0]);
        for &index in &path.slots[1..] {
            let Value::Group(group) = field.source else {
                unreachable!("linked member")
            };
            field = Field::from(&group.members[index]);
        }
        field
    }

    fn projected(&self, read: &PackedRead) -> ProjectedItems {
        Census::domain("packed projection bound", read.fields().len(), 0);
        let mut fields = Vec::with_capacity(read.fields().len());
        for key in read.fields() {
            let Some(index) = self.slot(key) else {
                continue;
            };
            let field = self.field(index);
            if !field.reconstructs() {
                fields.push((
                    index,
                    Visibility::bind(field.column(), field.present, self.count()),
                ));
            }
        }
        let mut receivers = matches!(read.access(), PackedAccess::Shared | PackedAccess::Indexed);
        let mut element_receivers = false;
        let paths = read
            .paths()
            .iter()
            .filter_map(|path| {
                let target = self.path(&path.keys)?;
                if matches!(target.target, Target::Receiver) {
                    receivers = true;
                    element_receivers |= path.element;
                }
                Some((path.site, target))
            })
            .collect();
        ProjectedItems {
            fields,
            paths,
            receivers,
            element_receivers,
        }
    }
}

pub(crate) struct PackedList<'s, 'a> {
    pub records: &'s Records<'a>,
    projection: BoundLayout<ProjectedItems>,
    pub parents: ListParents<'s>,
    exposure: PackedAccess,
    occurrences: Option<RefCell<HashMap<usize, usize>>>,
}

/// No reference to a child payload. Both record and value lists can
/// lend their offsets without decoding item validity, fields or handles.
pub(crate) struct ListParents<'s> {
    offsets: &'s [i32],
    keys: Option<Cow<'s, [i32]>>,
    validity: Cow<'s, [u64]>,
    selected_mask: Option<&'s [u64]>,
}

// Captures belong to the immutable source version, across kernels and
// picks. No lifetime edge back to an activation or to a result. Plain
// scalar reads never open this table.
#[derive(Debug, Default)]
pub(super) struct Aliases {
    owner: Weak<()>,
    rows: HashMap<(usize, Option<usize>), Row>,
}

#[derive(Debug, Default)]
struct Row {
    list: Weak<RefCell<Vec<Variable>>>,
    items: HashMap<(usize, usize), Handle>,
}

#[derive(Debug)]
enum Handle {
    Object(Weak<RefCell<VariableMap>>),
    Array(Weak<RefCell<Vec<Variable>>>),
    Nested(Box<Descendants>),
}

#[derive(Debug)]
struct Descendants {
    root: Handle,
    children: Vec<(usize, Handle)>,
}

impl Handle {
    fn get(&self) -> Option<Variable> {
        match self {
            Self::Object(v) => v.upgrade().map(Variable::Object),
            Self::Array(v) => v.upgrade().map(Variable::Array),
            Self::Nested(tree) => tree.root.get(),
        }
    }

    fn new(value: &Variable) -> Option<Self> {
        match value {
            Variable::Object(v) => Some(Self::Object(Rc::downgrade(v))),
            Variable::Array(v) => Some(Self::Array(Rc::downgrade(v))),
            _ => None,
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn exposed(&self, seen: &mut impl FnMut(*const ()) -> bool) -> bool {
        match self {
            Self::Object(o) => o.strong_count() != 0 && seen(o.as_ptr().cast()),
            Self::Array(a) => a.strong_count() != 0 && seen(a.as_ptr().cast()),
            Self::Nested(tree) => {
                tree.root.exposed(seen)
                    || tree.children.iter().any(|(_, child)| child.exposed(seen))
            }
        }
    }

    // Lane can keep just a grandchild after discarding a native struct or
    // list. Its freshly decoded shells have stable positions in this one
    // immutable field version. Reuse any surviving descendants on rebuild.
    // Rc::get_mut stops before stored/shared values (including cycles).
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn capture(value: &mut Variable, previous: Option<Self>) -> Option<Self> {
        if let Some(live) = previous.as_ref().and_then(Self::get) {
            *value = live;
            return previous;
        }
        let mut old = match previous {
            Some(Self::Nested(tree)) => tree.children,
            _ => Vec::new(),
        }
        .into_iter()
        .peekable();
        let mut children = Vec::new();
        let mut visit = |(i, child): (usize, &mut Variable)| {
            if matches!(child, Variable::Object(_) | Variable::Array(_)) {
                let prior = old.next_if(|(at, _)| *at == i).map(|(_, handle)| handle);
                if let Some(handle) = Self::capture(child, prior) {
                    children.push((i, handle));
                }
            }
        };
        match value {
            Variable::Object(object) => {
                Rc::get_mut(object)?
                    .get_mut()
                    .values_mut()
                    .enumerate()
                    .for_each(&mut visit);
            }
            Variable::Array(items) => {
                Rc::get_mut(items)?
                    .get_mut()
                    .iter_mut()
                    .enumerate()
                    .for_each(&mut visit);
            }
            _ => return None,
        }
        let handle = Self::new(value)?;
        Some(if children.is_empty() {
            handle
        } else {
            Self::Nested(Box::new(Descendants {
                root: handle,
                children,
            }))
        })
    }
}

impl Row {
    fn exposed(&self, mut seen: impl FnMut(*const ()) -> bool) -> bool {
        self.list.strong_count() != 0 && seen(self.list.as_ptr().cast())
            || self.items.values().any(|handle| handle.exposed(&mut seen))
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn group(&mut self, group: &Group<'_>, item: usize) -> Variable {
        let mut map = VariableMap::with_capacity(group.members.len());
        for (index, mask) in &group.slots {
            if Bits::get(mask, item) {
                let field = Field::from(&group.members[*index]);
                map.insert_str(field.name, self.field(field, item));
            }
        }
        Variable::from_object(map)
    }

    fn field(&mut self, field: Field<'_, '_>, item: usize) -> Variable {
        if !Bits::get(field.present, item) {
            return Variable::Null;
        }
        if let Value::Column(leaf) = field.source {
            if !leaf.reconstructs(true) {
                return leaf.materialize(item);
            }
        }
        let key = (item, field.id);
        if let Some(value) = self.items.get(&key).and_then(Handle::get) {
            return value;
        }
        let mut value = match field.source {
            Value::Column(leaf) => leaf.materialize(item),
            Value::Group(group) => self.group(group, item),
        };
        let handle = match field.source {
            Value::Column(_) => Handle::capture(&mut value, self.items.remove(&key)),
            Value::Group(_) => Handle::new(&value),
        };
        if let Some(handle) = handle {
            Census::domain("packed member receivers", 1, 0);
            self.items.insert(key, handle);
        }
        value
    }

    fn item(&mut self, records: &Records<'_>, item: usize, indexed: bool) -> Variable {
        if let Some(value) = self.items.get(&(item, 0)).and_then(Handle::get) {
            Census::domain("packed receiver reused", 1, 0);
            return value;
        }
        if records
            .nulled
            .as_ref()
            .is_some_and(|bits| Bits::get(bits, item))
        {
            return Variable::Null;
        }
        if indexed {
            Census::domain("packed indexed item", 1, 0);
        }
        Census::domain("record item objects", 1, 0);
        let value = if let Some(group) = records.nested() {
            self.group(group, item)
        } else if *records.rebuilt.get_or_init(|| {
            records
                .fields
                .iter()
                .any(|(_, leaf, _)| leaf.reconstructs(true))
        }) {
            let mut map = VariableMap::with_capacity(records.fields.len());
            for (key, _, present) in records.ordered_fields() {
                if Bits::get(present, item) {
                    let index = records.slot(key.as_str()).expect("ordered field");
                    map.insert(key.clone(), self.field(records.field(index), item));
                }
            }
            Variable::from_object(map)
        } else {
            records.decode(item, if indexed { None } else { records.maker() })
        };
        if let Some(handle) = Handle::new(&value) {
            self.items.insert((item, 0), handle);
        }
        value
    }

    fn list(&mut self, records: &Records<'_>, start: usize, end: usize) -> Variable {
        if let Some(list) = self.list.upgrade() {
            return Variable::Array(list);
        }
        Census::domain("packed list rows", 1, 0);
        let list = Variable::from_array(
            (start..end)
                .map(|item| self.item(records, item, false))
                .collect(),
        );
        if let Variable::Array(items) = &list {
            self.list = Rc::downgrade(items);
        }
        list
    }
}

// A native item with repeated or empty labels, indirect dictionary
// values or irregular list masks cannot be a unique field directory.
// Decode just the active parent through Column's last-live semantics.
// Like a packed list, only weak handles survive the kernel.
#[derive(Debug)]
pub(crate) enum NativeReceivers<'a> {
    Packed(Rc<Records<'a>>),
    Decoded(Box<DecodedLists<'a>>),
    // A retained native parent can be read whole and through a projected
    // list. Bind only requested structural slots to this source version.
    Members(Box<RefCell<HashMap<usize, Leaf<'a>>>>),
}

impl<'a> NativeReceivers<'a> {
    pub(crate) fn packed(&self) -> Option<&Rc<Records<'a>>> {
        match self {
            Self::Packed(records) => Some(records),
            Self::Decoded(_) | Self::Members(_) => None,
        }
    }
}

#[derive(Debug)]
pub(crate) struct DecodedLists<'a> {
    column: Column<'a>,
    aliases: OnceCell<RefCell<Aliases>>,
}

impl<'a> DecodedLists<'a> {
    pub(in crate::compiled::leaf) fn new(column: Column<'a>) -> Self {
        Self {
            column,
            aliases: OnceCell::new(),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Origin<'s, 'a> {
    Packed(&'s Records<'a>),
    Decoded(&'s DecodedLists<'a>),
}

impl<'s, 'a> Origin<'s, 'a> {
    fn aliases(self) -> &'s OnceCell<RefCell<Aliases>> {
        match self {
            Self::Packed(list) => &list.aliases,
            Self::Decoded(list) => &list.aliases,
        }
    }

    fn list(self, row: usize, state: &mut Row) -> Variable {
        match self {
            Self::Packed(records) => match records.range(row) {
                Some((start, end)) => state.list(records, start, end),
                None => Variable::Null,
            },
            Self::Decoded(input) => {
                // This row is one recursive capture. Descendant positions
                // are logical occurrences, never dictionary value codes.
                let key = (0, 0);
                if let Some(list) = state.items.get(&key).and_then(Handle::get) {
                    return list;
                }
                Census::domain("irregular native list rows", 1, 0);
                let mut list = input.column.variable(row);
                if let Some(handle) = Handle::capture(&mut list, state.items.remove(&key)) {
                    state.items.insert(key, handle);
                }
                list
            }
        }
    }

    fn begin(self, owner: &Rc<()>) {
        let mut aliases = self.aliases().get_or_init(Default::default).borrow_mut();
        if !aliases.owner.ptr_eq(&Rc::downgrade(owner)) {
            aliases.rows.clear();
            aliases.owner = Rc::downgrade(owner);
        }
    }

    fn row(self, row: usize, duplicate: Option<usize>) -> std::cell::RefMut<'s, Row> {
        let aliases = self.aliases().get().expect("linked receiver");
        std::cell::RefMut::map(aliases.borrow_mut(), |aliases| {
            aliases.rows.entry((row, duplicate)).or_default()
        })
    }

    pub(crate) fn escaped(self, owner: &Rc<()>) -> bool {
        self.aliases().get().is_some_and(|cache| {
            let aliases = cache.borrow();
            !aliases.rows.is_empty() && aliases.owner.ptr_eq(&Rc::downgrade(owner))
        })
    }
}

impl<'a> Leaf<'a> {
    // An opaque native struct stays intact until a consumer asks for the
    // parent or a write/publication observes one of its child handles.
    // Install replacements by slot before decoding any other member.
    pub(crate) fn receiver_row(
        &self,
        row: usize,
        read: &mut impl FnMut(Origin<'_, 'a>, usize) -> Option<Variable>,
    ) -> Option<Variable> {
        if let Some((records, at)) = self.escaped_origin(row) {
            return read(records, at);
        }
        let (Leaf::Input(input), at) = self.origin(row)? else {
            return None;
        };
        let NativeReceivers::Members(members) = input.receivers.get()? else {
            return None;
        };
        let Values::Struct { fields, .. } = input.column.values else {
            return None;
        };
        if !input.column.valid(at) {
            return None;
        }
        let mut changes = smallvec::SmallVec::<[_; 2]>::new();
        for (&slot, child) in members.borrow().iter() {
            if fields[slot].1.valid(at) {
                if let Some(value) = child.receiver_row(at, read) {
                    changes.push((slot, value));
                }
            }
        }
        if changes.is_empty() {
            return None;
        }
        Census::domain("native parents with live members", 1, 0);
        changes.sort_unstable_by_key(|&(slot, _)| slot);
        let mut changes = changes.into_iter().peekable();
        let mut map = VariableMap::with_capacity(fields.len());
        for (slot, (name, field)) in fields.iter().enumerate() {
            if field.valid(at) {
                let value = changes
                    .next_if(|(index, _)| *index == slot)
                    .map_or_else(|| field.variable(at), |(_, value)| value);
                map.insert_str(name, value);
            }
        }
        Some(Variable::from_object(map))
    }

    // A consumer that needs whole objects (e.g. map(..., #)) uses the
    // same identity table as a point read. Keep the adapted array local
    // to this kernel. No cached decoded list can pin an escaped result.
    pub(crate) fn lane_rows(&self, owner: &Rc<()>, selection: Option<&[usize]>) -> Vec<Variable> {
        let mut seen = HashMap::default();
        let mut previous = None;
        let mut cells = vec![Variable::Null; self.len()];
        let read = |row: usize| {
            cells[row] = self
                .receiver_row(row, &mut |records, at| {
                    let origin = std::ptr::from_ref(records.aliases());
                    if previous.replace(origin) != Some(origin) {
                        records.begin(owner);
                    }
                    let duplicate =
                        (*seen.entry((origin, at)).or_insert(row) != row).then_some(row);
                    Some(records.list(at, &mut records.row(at, duplicate)))
                })
                .unwrap_or_else(|| self.materialize(row));
        };
        if let Some(rows) = selection {
            rows.iter().copied().for_each(read);
        } else {
            (0..self.len()).for_each(read);
        }
        Census::domain("packed object adapter", cells.len(), size_of::<Variable>());
        cells
    }
}

impl Origin<'_, '_> {
    // Reconstitute only a still-observable list. Binding it into the
    // physical version before a write protects an alias even if its last
    // separate register dies immediately after the write.
    pub(crate) fn exposed_list(
        self,
        owner: &Rc<()>,
        row: usize,
        logical: usize,
        mut observed: impl FnMut(*const ()) -> bool,
    ) -> Option<Variable> {
        let mut cache = self.aliases().get()?.borrow_mut();
        if !cache.owner.ptr_eq(&Rc::downgrade(owner)) {
            return None;
        }
        for duplicate in [None, Some(logical)] {
            if let Some(found) = cache.rows.get_mut(&(row, duplicate)) {
                if found.exposed(&mut observed) {
                    return Some(self.list(row, found));
                }
            }
        }
        None
    }
}

impl<'s> ListParents<'s> {
    fn source(&self, row: usize) -> usize {
        self.keys.as_ref().map_or(row, |keys| keys[row] as usize)
    }

    pub fn bind(source: &'s Leaf<'_>) -> Option<Self> {
        let base = source.list_base()?;
        let (offsets, valid) = match base {
            Leaf::List(l) => (l.offsets.as_ref(), l.valid.as_ref()),
            _ => {
                let r = base.bound_receivers()?;
                (r.offsets(), r.validity())
            }
        };
        let mut validity = Cow::Borrowed(valid);
        let mut selected_mask = None;
        // Leaf::validity for a list of records describes its opaque
        // Variable storage. Offsets carry an independent parent mask.
        let masked = |mask: &[u64]| {
            valid
                .iter()
                .zip(mask)
                .map(|(live, visible)| live & visible)
                .collect::<Vec<_>>()
        };
        let direct =
            |leaf: &Leaf<'_>| matches!(leaf, Leaf::List(_)) || leaf.bound_receivers().is_some();
        let keys = match source {
            leaf if direct(leaf) => None,
            Leaf::Masked(m) if direct(&m.inner) => {
                validity = Cow::Owned(masked(&m.mask));
                None
            }
            Leaf::Masked(m) if matches!(&m.inner, Leaf::Picked(p) if direct(&p.source)) => {
                let Leaf::Picked(p) = &m.inner else {
                    unreachable!()
                };
                selected_mask = Some(m.mask.as_ref());
                Some(Cow::Borrowed(p.positions.keys(&p.codes)?))
            }
            Leaf::Picked(p) if direct(&p.source) => {
                Some(Cow::Borrowed(p.positions.keys(&p.codes)?))
            }
            Leaf::Picked(p) if matches!(&p.source, Leaf::Masked(m) if direct(&m.inner)) => {
                let Leaf::Masked(m) = &p.source else {
                    unreachable!()
                };
                validity = Cow::Owned(masked(&m.mask));
                Some(Cow::Borrowed(p.positions.keys(&p.codes)?))
            }
            Leaf::Scattered(s) if direct(&s.inner) => {
                let mut keys = vec![-1; s.rows];
                for (i, &row) in s.positions.iter().enumerate() {
                    *keys.get_mut(row)? = i32::try_from(i).ok()?;
                }
                Some(Cow::Owned(keys))
            }
            _ => {
                // A missing or masked parent has no dictionary key. These
                // positions are shared across every field and closure.
                let mut keys = Vec::with_capacity(source.len());
                for row in 0..source.len() {
                    let key = match source.origin(row) {
                        None => -1,
                        Some((leaf, at)) => {
                            if !leaf.base()?.same(base) {
                                return None;
                            }
                            i32::try_from(at).ok()?
                        }
                    };
                    keys.push(key);
                }
                Some(Cow::Owned(keys))
            }
        };
        Some(Self {
            offsets,
            keys,
            validity,
            selected_mask,
        })
    }

    pub fn empty_items(&self) -> Column<'static> {
        Column::new(Values::Struct {
            fields: &[],
            len: self
                .offsets
                .last()
                .and_then(|&n| usize::try_from(n).ok())
                .unwrap_or(0),
        })
    }

    pub fn list<'c>(&'c self, child: &'c Column<'c>) -> Column<'c> {
        Column::with_validity(
            Values::List {
                offsets: self.offsets,
                child: Dictionary::Column(child),
            },
            &self.validity,
            0,
        )
    }

    pub fn selected<'c>(&'c self, list: &'c Column<'c>) -> Column<'c> {
        match &self.keys {
            None => *list,
            Some(keys) => {
                Census::domain("packed selected parents", keys.len(), 0);
                Column {
                    values: Values::Dict {
                        keys,
                        values: Dictionary::Column(list),
                    },
                    validity: self.selected_mask.map(|bits| (bits, 0)),
                }
            }
        }
    }
}

impl<'s, 'a> PackedList<'s, 'a> {
    // Unique selections key identity by source row even across a reorder.
    // If a dictionary repeats a parent inside this binding, those logical
    // rows need independent shells. Detect repetitions only on reached reads.
    fn row(&self, row: usize) -> std::cell::RefMut<'_, Row> {
        let source = self.parents.source(row);
        let duplicate = self.occurrences.as_ref().and_then(|seen| {
            (*seen.borrow_mut().entry(source).or_insert(row) != row).then_some(row)
        });
        Origin::Packed(self.records).row(source, duplicate)
    }

    pub fn bind(
        source: &'s Leaf<'a>,
        records: &'s Records<'a>,
        read: &PackedRead,
        site: &LayoutSite<ProjectedItems>,
        runner: &LaneRunner,
    ) -> Option<Self> {
        let projection = records
            .descriptor
            .item_hints(site, || records.projected(read));
        let parents = ListParents::bind(source)?;
        if projection.receivers {
            Origin::Packed(records).begin(runner.packed_owner());
        }
        let exposure = read.access();
        let occurrences = (projection.receivers && parents.keys.is_some()).then(RefCell::default);
        Some(Self {
            records,
            projection,
            parents,
            exposure,
            occurrences,
        })
    }

    pub(in crate::compiled) fn domain(&self) -> ListView<'_> {
        let records = self.records;
        let fields = &self.projection.fields;
        Census::domain("packed Lane fields", fields.len(), 0);
        if (!fields.is_empty() || !self.projection.paths.is_empty()) && records.nested().is_some() {
            Census::domain("nested record view", records.count(), 0);
        }
        let columns = fields
            .iter()
            .map(|(index, mask)| {
                let field = records.field(*index);
                (field.name, mask.apply(field.column(), field.present))
            })
            .collect();
        records.domain(columns)
    }
}

impl PackedView for PackedList<'_, '_> {
    fn forwarded(&self) -> bool {
        matches!(self.exposure, PackedAccess::Forward(_))
    }

    fn projection(&self, site: u32) -> Option<Projection<'_>> {
        let paths = &self.projection.paths;
        let at = paths.binary_search_by_key(&site, |(site, _)| *site).ok()?;
        let path = &paths[at].1;
        let read = match &path.target {
            Target::Missing => Projected::Missing,
            Target::Receiver => Projected::Receiver(at),
            Target::Column(mask) | Target::Native(_, mask) | Target::Stored(_, mask) => {
                let field = self.records.resolve(path);
                let column = match &path.target {
                    Target::Native(indices, _) => *native_column(field.column(), indices),
                    Target::Stored(slot, _) => {
                        let Value::Column(Leaf::Object(object)) = field.source else {
                            unreachable!("linked structural field")
                        };
                        object.field_at(*slot).materialize_lane_column()
                    }
                    _ => field.column(),
                };
                Census::domain("packed projected column", 1, 0);
                Projected::Column(mask.apply(column, field.present))
            }
        };
        Some(Projection {
            fields: path.fields,
            read,
        })
    }

    fn element_receivers(&self) -> bool {
        self.projection.element_receivers
    }

    fn receiver(&self, projection: usize, row: usize, item: usize) -> Variable {
        let path = &self.projection.paths[projection].1;
        let field = self.records.resolve(path);
        self.row(row).field(field, item)
    }

    fn item(&self, row: usize, _start: usize, item: usize) -> Variable {
        if matches!(
            self.exposure,
            PackedAccess::Fields | PackedAccess::Forward(_)
        ) {
            unreachable!("field-only list");
        }
        self.row(row).item(self.records, item, true)
    }

    fn list(&self, row: usize, start: usize, end: usize) -> Variable {
        if !matches!(self.exposure, PackedAccess::Shared) {
            unreachable!("list without whole reads");
        }
        self.row(row).list(self.records, start, end)
    }
}
