//! Bind external structural transformations once. A non-expandable struct
//! is an opaque executable field. Expandable structs contribute ordered
//! child names to the guard. Nested names also guard the decision to
//! resolve overlapping members before exposing a field to Lane.
use super::{count, Bound, Key, OnceCell, Rc, RefCell, Shape, Site, SmallVec, Specialized, HASH};
use crate::compiled::core::list::Positions;
use crate::compiled::leaf::{Bits, Field, FieldLayers, Leaf, NativeRows, Occurrences};
use crate::compiled::runtime::{data, Data};
use ahash::HashMap;
use zen_expression::lane::{Column, Columns, Dictionary, Values};
use zen_types::path::DotPath;

#[derive(Hash, PartialEq, Eq)]
enum Name<T> {
    // Shredded rows reserve None for a whole value. A public column
    // always has a dotted path, even when its only segment is empty.
    Column(Option<T>),
    Member(T),
    // A policy can bind checks inside opaque structs, lists and dictionaries.
    // These tokens never contribute slots to the executable record.
    Branch(Branch),
    Property(T),
}

#[derive(Hash, PartialEq, Eq, Clone, Copy)]
enum Branch {
    Struct(usize),
    List,
    Dictionary,
}

impl Name<&str> {
    fn owned(&self) -> Name<Key> {
        match self {
            Name::Column(key) => Name::Column(key.map(Key::from)),
            Name::Member(key) => Name::Member((*key).into()),
            Name::Property(key) => Name::Property((*key).into()),
            Name::Branch(branch) => Name::Branch(*branch),
        }
    }

    fn matches(&self, other: &Name<Key>) -> bool {
        match (self, other) {
            (Name::Column(a), Name::Column(b)) => *a == b.as_deref(),
            (Name::Member(a), Name::Member(b)) | (Name::Property(a), Name::Property(b)) => {
                *a == b.as_ref()
            }
            (Name::Branch(a), Name::Branch(b)) => a == b,
            _ => false,
        }
    }
}

struct Input {
    guard: Box<[Name<Key>]>,
    sources: Box<[Source]>,
    shape: Rc<Shape>,
    raw: OnceCell<Rc<Shape>>,
    layers: Option<Box<Layers>>,
}

// A physical path has one read slot and potentially several insertion
// ranks. Only paths that compete with a descendant require receiver edits.
// Bind those groups at their shortest declared ancestor, so siblings of
// that ancestor remain ordinary borrowed fields.
struct Layers {
    fields: FieldLayers,
    edits: Box<[data::ReceiverEdits]>,
    shape: OnceCell<Rc<Shape>>,
}

impl Layers {
    fn paths(names: &[Key]) -> Option<Box<Self>> {
        if names.len() < 2 {
            return None;
        }
        let affected = data::overlaps(names.iter().map(|k| k.as_ref()), true);
        if affected.is_empty() {
            return None;
        }
        let mut groups = HashMap::<&str, Vec<usize>>::default();
        for &path in &affected {
            if let Some((end, _)) = path
                .match_indices('.')
                .find(|&(end, _)| affected.contains(&path[..end]))
            {
                groups.entry(&path[..end]).or_default();
            }
        }
        let fields = FieldLayers::bind(names.iter().enumerate().map(|(slot, key)| {
            let path = key.as_ref();
            if !groups.is_empty() && affected.contains(path) {
                for end in path.match_indices('.').map(|(i, _)| i).chain([path.len()]) {
                    let root = &path[..end];
                    if let Some(group) = groups.get_mut(root) {
                        group.push(slot);
                        return root;
                    }
                }
            }
            path
        }));
        let edits = groups
            .into_iter()
            .map(|(key, slots)| {
                data::ReceiverEdits::link(
                    key.into(),
                    slots.into_iter().map(|slot| (slot, names[slot].as_ref())),
                )
            })
            .collect();
        Some(Box::new(Self {
            fields,
            edits,
            shape: OnceCell::new(),
        }))
    }

    fn bind<'a>(&self, count: usize, source: impl Iterator<Item = (Key, Leaf<'a>)>) -> Data<'a> {
        let full = OnceCell::new();
        let mut inputs: Vec<Field<'a, Key>> = source
            .map(|(name, field)| {
                let mask = field.presence(count).map_or_else(
                    || {
                        full.get_or_init(|| Rc::<[u64]>::from(Bits::ones(count)))
                            .clone()
                    },
                    Rc::from,
                );
                (name, field, mask)
            })
            .collect();
        for edits in &self.edits {
            let value = edits.apply(count, |slot| &inputs[slot].1);
            for slot in edits.slots() {
                // Keep each occurrence's original mask. The first live
                // edit fixes the receiver's rank relative to other paths.
                inputs[slot].0 = edits.root.clone();
                inputs[slot].1 = value.clone();
            }
        }
        let (members, ranks) = self.fields.projected(count, inputs);
        let mut data = Data::from_fields(
            count,
            members
                .into_iter()
                .map(|(name, value, _)| (name, value))
                .collect(),
        );
        if data.fields.len() > super::INLINE {
            let shape = self.shape.get_or_init(|| {
                Shape::new(data.fields.iter().map(|(key, _)| key.clone()).collect())
            });
            data.fields.layout = OnceCell::from(shape.clone());
        }
        data.order = ranks.map(|r| r.into_iter().map(|(name, _, bits)| (name, bits)).collect());
        data
    }
}

struct Source {
    slot: usize,
    member: Option<usize>,
    plan: SourcePlan,
}

enum SourcePlan {
    Direct,
    ScalarLayers,
    Record(Box<Record>),
}

// Keep literal labels and their conflicts in the layout. Never cache
// validity, dictionary codes, winning slots or insertion ranks here.
pub(crate) struct Record {
    members: Box<[(Key, Option<Box<Record>>)]>,
    layers: Layers,
}

// A dictionary can refer to the same record repeatedly. Carry the
// original logical positions separately from its physical target rows.
#[derive(Clone, Copy)]
struct Codes<'a, 's> {
    keys: &'a [i32],
    selected: Option<&'s Positions>,
}

type Owner<'a, 's> = (&'s crate::compiled::leaf::Input<'a>, &'s Occurrences);

impl std::fmt::Debug for Record {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Record").finish_non_exhaustive()
    }
}

impl Record {
    pub(crate) fn link(mut column: Column<'_>) -> Box<Self> {
        while let Values::Dict { values, .. } = column.values {
            column = values.column();
        }
        let Values::Struct { fields, .. } = column.values else {
            unreachable!("guarded layered record")
        };
        Box::new(Self {
            members: fields
                .iter()
                .map(|&(key, child)| {
                    let nested = layered(child).then(|| Self::link(child));
                    (Key::from(DotPath::escape(key).as_ref()), nested)
                })
                .collect(),
            layers: Layers {
                fields: FieldLayers::bind(fields.iter().map(|(key, _)| *key)),
                edits: Box::default(),
                shape: OnceCell::new(),
            },
        })
    }

    pub(crate) fn position(&self, slot: usize) -> usize {
        self.layers.fields.position(slot)
    }

    // Only reached, valid records enter this projection. Unlike the
    // external binding, absence and nulls stay in the original source.
    // The same field directory resolves literal duplicates and ranks.
    pub(crate) fn selected<'a>(
        &self,
        input: &crate::compiled::leaf::Input<'a>,
        mut pick: Positions,
        occurrences: &Occurrences,
    ) -> Data<'a> {
        let mut column = input.column;
        let mut dictionary = None;
        let mut ancestry = None;
        while let Values::Dict { keys, values } = column.values {
            if let Some((_, logical)) = &dictionary {
                ancestry.get_or_insert_with(|| occurrences.dictionary(input, logical));
            }
            let target = Positions::Rows(
                pick.iter()
                    .map(|row| column.code(row).expect("live date receiver"))
                    .collect(),
            );
            dictionary = Some((keys, pick));
            pick = target;
            column = values.column();
        }
        let keys = dictionary.as_ref().map(|(codes, at)| Codes {
            keys: *codes,
            selected: Some(at),
        });
        let owner = (input, ancestry.as_ref().unwrap_or(occurrences));
        self.project(column, pick.len(), Some(pick), keys, Some(owner))
    }

    fn bind<'a>(
        &self,
        mut column: Column<'a>,
        count: usize,
        mut pick: Option<Positions>,
        mut keys: Option<Codes<'a, '_>>,
        owner: Option<Owner<'a, '_>>,
    ) -> Leaf<'a> {
        crate::compiled::census::Census::domain("layered parent rows", count, 0);
        // Only the outer mask controls membership. A present dictionary
        // with a missing code or invalid target occupies its key with null.
        let present = NativeRows::selection(count, pick.as_ref()).mask(column);
        let mut nulls = None;
        let mut projected = None;
        let mut ancestry = None;
        while let Values::Dict {
            keys: codes,
            values,
        } = column.values
        {
            let target = values.column();
            keys = pick.is_none().then_some(Codes {
                keys: codes,
                selected: None,
            });
            let at = (0..count)
                .map(|row| {
                    let index = pick.as_ref().map_or(row, |p| p.at(row));
                    if let Some(code) = column.code(index).filter(|&code| target.valid(code)) {
                        return code;
                    }
                    let bits = nulls.get_or_insert_with(|| vec![0; count.div_ceil(64)]);
                    Bits::on(bits, row);
                    0
                })
                .collect();
            if let Some((input, occurrences)) = owner {
                if let Some((_, Some(logical))) = &projected {
                    ancestry.get_or_insert_with(|| occurrences.dictionary(input, logical));
                }
                projected = Some((codes, pick));
            }
            pick = Some(Positions::Rows(at));
            column = target;
        }
        let keys = projected
            .as_ref()
            .map(|(codes, at)| Codes {
                keys: *codes,
                selected: at.as_ref(),
            })
            .or(keys);
        let owner =
            owner.map(|(input, occurrences)| (input, ancestry.as_ref().unwrap_or(occurrences)));
        let mut data = self.project(column, count, pick, keys, owner);
        data.nulls = nulls.map(Rc::from);
        let record = data.history_object();
        match present {
            Some(bits) => data::masked(record, bits),
            None => record,
        }
    }

    fn project<'a>(
        &self,
        column: Column<'a>,
        count: usize,
        pick: Option<Positions>,
        keys: Option<Codes<'a, '_>>,
        owner: Option<Owner<'a, '_>>,
    ) -> Data<'a> {
        let Values::Struct { fields, len } = column.values else {
            unreachable!("guarded layered record")
        };
        let rows = NativeRows::selection(if pick.is_some() { len } else { count }, pick.as_ref());
        let inputs = self.members.iter().zip(fields).enumerate().map(
            |(slot, ((name, nested), (_, child)))| {
                let coded = |keys: &'a [i32]| {
                    Column::new(Values::Dict {
                        keys,
                        values: Dictionary::Column(child),
                    })
                };
                let value = if let Some((input, occurrences)) = owner {
                    // The owner and raw slot uniquely determine the source,
                    // including its last dictionary wrapper. Only the pick
                    // and validity depend on this visit. Never cache either.
                    let (source, extent, selected) = match keys {
                        Some(Codes { keys, selected }) => (coded(keys), keys.len(), selected),
                        None => (*child, input.rows, pick.as_ref()),
                    };
                    if let Some(record) = nested {
                        let Leaf::Input(member) = input.structural_member(slot, source, extent)
                        else {
                            unreachable!("native record child")
                        };
                        record.bind(
                            source,
                            count,
                            selected.cloned(),
                            None,
                            Some((&member, occurrences)),
                        )
                    } else {
                        NativeRows::selection(extent, selected).member(
                            input,
                            slot,
                            source,
                            occurrences,
                        )
                    }
                } else if let Some(record) = nested {
                    // The raw binding already carries the target selection.
                    return (
                        name.clone(),
                        record.bind(*child, count, pick.clone(), keys, None),
                    );
                } else if let Some(codes) = keys {
                    Leaf::input(coded(codes.keys), count)
                } else {
                    rows.bind(*child)
                };
                let field = match keys.and_then(|_| rows.mask(*child)) {
                    Some(bits) => data::masked(value, bits),
                    None => value,
                };
                (name.clone(), field)
            },
        );
        let projected = self.layers.bind(count, inputs);
        if let Some((input, _)) = owner {
            self.layers.fields.retain_conflicts(input, fields);
        }
        projected
    }
}

impl Source {
    fn column<'a>(&self, columns: &Columns<'a>) -> Column<'a> {
        let column = columns[self.slot].1;
        let Some(index) = self.member else {
            return column;
        };
        let Values::Struct { fields, .. } = column.values else {
            unreachable!("guarded struct member")
        };
        fields[index].1
    }

    fn bind<'a>(&self, columns: &Columns<'a>) -> Leaf<'a> {
        let column = self.column(columns);
        let leaf = match &self.plan {
            SourcePlan::Direct => return Leaf::input(column, columns.rows),
            SourcePlan::Record(record) => {
                return record.bind(column, columns.rows, None, None, None)
            }
            SourcePlan::ScalarLayers => Leaf::input(column, columns.rows),
        };
        // Lane addresses a struct by a single member ordinal. Repeated
        // names instead mean the last *present* value at each row, even
        // when that value is explicitly null. Decode just this source.
        crate::compiled::census::Census::domain("duplicate member source rows", columns.rows, 0);
        let decoded = Leaf::Any((0..columns.rows).map(|i| leaf.materialize(i)).collect());
        match leaf.presence(columns.rows) {
            Some(bits) => Leaf::masked(decoded, &bits.into()),
            None => decoded,
        }
    }
}

fn repeated(fields: &[(&str, Column<'_>)]) -> bool {
    if fields.len() <= super::INLINE {
        fields
            .iter()
            .enumerate()
            .any(|(i, (k, _))| fields[..i].iter().any(|(prev, _)| prev == k))
    } else {
        let mut seen = ahash::HashSet::default();
        fields.iter().any(|(key, _)| !seen.insert(*key))
    }
}

fn contains_list(column: Column<'_>) -> bool {
    match column.values {
        Values::List { .. } => true,
        Values::Struct { fields, .. } => fields.iter().any(|(_, child)| contains_list(*child)),
        Values::Dict { values, .. } => contains_list(values.column()),
        _ => false,
    }
}

// A list starts a new item domain. Repeated names in that domain are
// resolved on a field read or loop, never by loading the parent list.
pub(super) fn layered(column: Column<'_>) -> bool {
    match column.values {
        Values::Struct { fields, .. } => {
            repeated(fields) || fields.iter().any(|(_, child)| layered(*child))
        }
        Values::Dict { values, .. } => layered(values.column()),
        _ => false,
    }
}

thread_local! {
    static INPUTS: RefCell<Specialized<u64, Rc<Input>, 16>> = RefCell::new(Default::default());
}

pub(in crate::compiled::runtime) fn columns<'a>(columns: &Columns<'a>) -> Data<'a> {
    lookup(columns, false, false).bind(columns)
}

// Keep raw ordinals distinct from field slots. A struct can expand to
// several fields and a set of layers can collapse to one receiver.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ColumnSlot(usize);

impl ColumnSlot {
    pub(crate) fn read<'a>(self, columns: &Columns<'a>) -> Column<'a> {
        columns[self.0].1
    }
}

pub(crate) struct RawLayout<'s> {
    raw: &'s Shape,
    repeated: OnceCell<HashMap<Key, Vec<ColumnSlot>>>,
    // Expanded names before repeated positions and receiver edits
    // collapse. The current winning leaf is not a layout guarantee.
    expanded: &'s Shape,
}

impl<'s> RawLayout<'s> {
    fn new(raw: &'s Shape, expanded: &'s Shape) -> Self {
        Self {
            raw,
            repeated: OnceCell::new(),
            expanded,
        }
    }

    pub(crate) fn columns(&self) -> impl Iterator<Item = (ColumnSlot, &str)> {
        self.raw
            .names
            .iter()
            .enumerate()
            .map(|(i, name)| (ColumnSlot(i), name.as_ref()))
    }

    pub(crate) fn first(&self, name: &str) -> Option<ColumnSlot> {
        self.raw
            .positions()
            .get(name)
            .map(|&(first, _)| ColumnSlot(first))
    }

    pub(crate) fn below(&self, name: &str) -> impl Iterator<Item = ColumnSlot> + '_ {
        self.raw.below(name).iter().copied().map(ColumnSlot)
    }

    // A direct executable binding must have one possible source for
    // every mask. Include collisions between an expanded member and a
    // dotted input, competing ancestors, and duplicate native labels.
    pub(crate) fn direct(&self, name: &str, present: bool) -> bool {
        let positions = self.expanded.positions();
        let source = positions.get(name);
        source.is_some() == present
            && source.is_none_or(|(first, last)| first == last)
            && self.expanded.below(name).is_empty()
            && self.repeated(name).is_none()
            && !name.match_indices('.').any(|(end, _)| {
                let parent = &name[..end];
                positions.contains_key(parent) || self.repeated(parent).is_some()
            })
    }

    // Last declaration first. Probes inspect only the validity of these
    // positions to find the same winner as the executable field.
    pub(crate) fn repeated(&self, name: &str) -> Option<&[ColumnSlot]> {
        let &(first, last) = self.raw.positions().get(name)?;
        if first == last {
            return None;
        }
        let repeated = self.repeated.get_or_init(|| {
            count("repeated input positions indexed", self.raw.names.len());
            let positions = self.raw.positions();
            let mut repeated = HashMap::<Key, Vec<ColumnSlot>>::default();
            for (slot, key) in self.raw.names.iter().enumerate().rev() {
                let (first, last) = positions[key];
                if first != last {
                    repeated
                        .entry(key.clone())
                        .or_default()
                        .push(ColumnSlot(slot));
                }
            }
            repeated
        });
        repeated.get(name).map(Vec::as_slice)
    }

    // Only actual ancestor edits need ordered row diagnostics. If the
    // ancestor itself is repeated, any of its occurrences can be live.
    pub(crate) fn layers(&self) -> Box<[ColumnSlot]> {
        let mut layers = Vec::new();
        for (_, name) in self.columns() {
            for (end, _) in name.match_indices('.') {
                if let Some(parent) = self.first(&name[..end]) {
                    layers.push(parent);
                }
            }
        }
        layers.sort_unstable();
        layers.dedup();
        let parents = layers.len();
        for i in 0..parents {
            let first = layers[i];
            if let Some(slots) = self.repeated(&self.raw.names[first.0]) {
                layers.extend(slots.iter().copied().filter(|&slot| slot != first));
            }
        }
        if layers.len() != parents {
            layers.sort_unstable();
        }
        layers.into_boxed_slice()
    }
}

pub(crate) struct InputSite<T>(Site<T>);

impl<T> Default for InputSite<T> {
    fn default() -> Self {
        Self(Site::default())
    }
}

impl<T: 'static> InputSite<T> {
    pub(in crate::compiled) fn bind<'a>(
        &self,
        source: crate::compiled::input::Input<'a, '_, '_>,
        nested: bool,
        build: impl FnOnce(&RawLayout<'_>, &Data<'a>) -> T,
    ) -> (Data<'a>, Bound<T>) {
        let columns = source.columns;
        let input = lookup(columns, nested, source.originals.is_some());
        let data = input.bind(columns);
        // Even a tiny raw layout can serve a large policy. Cache its
        // policy bindings independently of the executable field shape.
        let raw = input.raw.get_or_init(|| {
            Shape::new(
                input
                    .guard
                    .iter()
                    .filter_map(|token| match token {
                        Name::Column(key) => Some(key.clone().unwrap_or_default()),
                        _ => None,
                    })
                    .collect(),
            )
        });
        let bound = self.0.resolve(&raw.plans, || {
            build(&RawLayout::new(raw, &input.shape), &data)
        });
        (data, bound)
    }
}

type Guard<'a> = SmallVec<[Name<&'a str>; 12]>;

fn structure<'a>(column: Column<'a>, guard: &mut Guard<'a>) {
    match column.values {
        Values::Struct { fields, .. } => {
            guard.push(Name::Branch(Branch::Struct(fields.len())));
            for &(key, field) in fields {
                guard.push(Name::Property(key));
                structure(field, guard);
            }
        }
        Values::List { child, .. } => {
            guard.push(Name::Branch(Branch::List));
            structure(child.column(), guard);
        }
        Values::Dict { values, .. } => {
            guard.push(Name::Branch(Branch::Dictionary));
            structure(values.column(), guard);
        }
        _ => {}
    }
}

fn guard_source<'a>(column: Column<'a>, nested: bool, guard: &mut Guard<'a>) {
    if !nested {
        // A primitive dictionary or list has no member ordinals.
        let mut child = column;
        loop {
            child = match child.values {
                Values::List { child, .. } => child.column(),
                Values::Dict { values, .. } => values.column(),
                Values::Struct { .. } => break,
                _ => return,
            };
        }
    }
    structure(column, guard);
}

fn lookup(columns: &Columns<'_>, nested: bool, shredded: bool) -> Rc<Input> {
    let mut guard = Guard::new();
    for &(name, col) in columns.iter() {
        guard.push(Name::Column(
            (!shredded || !name.is_empty()).then_some(name),
        ));
        if let Column {
            values: Values::Struct { fields, len },
            validity: None,
        } = col
        {
            if len == columns.rows && fields.iter().any(|(_, field)| Leaf::unmasked(*field)) {
                for &(key, field) in fields {
                    guard.push(Name::Member(key));
                    // An otherwise expandable parent with repeated labels
                    // uses a different plan when it contains native lists.
                    structure(field, &mut guard);
                }
                continue;
            }
        }
        guard_source(col, nested, &mut guard);
    }
    count("external layout descriptors hashed", guard.len());
    let hash = HASH.with(|state| state.hash_one(&guard));
    let mut hit = true;
    let binding = INPUTS.with_borrow_mut(|cache| {
        cache.get_or_insert_with(&hash, || {
            hit = false;
            Input::link(&guard, columns)
        })
    });
    if hit {
        count("external layout descriptors checked", guard.len());
        if guard.len() != binding.guard.len()
            || !guard
                .iter()
                .zip(&binding.guard)
                .all(|(name, cached)| name.matches(cached))
        {
            count("external layout collision rejected", 1);
            return Input::link(&guard, columns);
        }
        count("external layout hit", 1);
    }
    binding
}

impl Input {
    fn link(guard: &[Name<&str>], columns: &Columns<'_>) -> Rc<Self> {
        count("external layout miss", 1);
        count("external layout bound descriptors", guard.len());
        let mut nested = None;
        let mut names = Vec::with_capacity(guard.len());
        let mut sources = Vec::with_capacity(guard.len());
        let mut it = guard
            .iter()
            .filter(|name| matches!(name, Name::Column(_) | Name::Member(_)))
            .peekable();
        let mut slot = 0;
        while let Some(Name::Column(path)) = it.next() {
            let key = path.unwrap_or_default();
            let members = matches!(it.peek(), Some(Name::Member(_)));
            // A struct member is one literal label. Only a plain label
            // can be appended to a public dotted path without changing
            // its meaning. Keep the native receiver (and child masks)
            // intact otherwise. Member names are in the layout guard.
            let expand = members
                && path.is_some()
                && Self::plain_members(columns[slot].1)
                && !nested
                    .get_or_insert_with(|| {
                        data::overlaps(
                            guard.iter().filter_map(|name| match name {
                                Name::Column(key) => *key,
                                _ => None,
                            }),
                            true,
                        )
                    })
                    .contains(key);
            if !expand {
                sources.push((slot, None));
                names.push(match path {
                    None => Key::from(""),
                    Some("") => Key::from("\\"),
                    Some(key) => Data::field_path(key),
                });
            }
            let mut at = 0;
            while let Some(Name::Member(name)) = it.peek() {
                if expand {
                    let path = format!("{key}.{name}");
                    sources.push((slot, Some(at)));
                    names.push(Data::field_path(&path));
                }
                at += 1;
                it.next();
            }
            slot += 1;
        }
        let layers = Layers::paths(&names);
        Rc::new(Self {
            guard: guard.iter().map(Name::owned).collect(),
            sources: sources
                .into_iter()
                .map(|(slot, member)| {
                    let mut source = Source {
                        slot,
                        member,
                        plan: SourcePlan::Direct,
                    };
                    let column = source.column(columns);
                    if layered(column) {
                        source.plan = if contains_list(column) {
                            SourcePlan::Record(Record::link(column))
                        } else {
                            SourcePlan::ScalarLayers
                        };
                    }
                    source
                })
                .collect(),
            shape: Shape::new(names.into_boxed_slice()),
            raw: OnceCell::new(),
            layers,
        })
    }

    fn plain_members(column: Column<'_>) -> bool {
        let Values::Struct { fields, .. } = column.values else {
            unreachable!("guarded struct members")
        };
        if fields.iter().all(|(name, _)| DotPath::plain(name)) {
            // Retain the receiver directory for repeated native members
            // with list children, including their mutable item aliases.
            return !repeated(fields) || !contains_list(column);
        }
        count("native literal structs retained", 1);
        false
    }

    fn bind<'a>(&self, columns: &Columns<'a>) -> Data<'a> {
        let fields = self
            .sources
            .iter()
            .zip(&self.shape.names)
            .map(|(source, key)| (key.clone(), source.bind(columns)));
        if let Some(layers) = &self.layers {
            crate::compiled::census::Census::domain("layered path rows", columns.rows, 0);
            return layers.bind(columns.rows, fields);
        }
        let mut data = Data::from_fields(columns.rows, fields.collect());
        if data.fields.len() > super::INLINE {
            data.fields.layout = std::cell::OnceCell::from(self.shape.clone());
        }
        data
    }
}

#[test]
fn native_member_spelling_changes_expansion_only_on_a_layout_miss() {
    use crate::compiled::runtime::layout;
    let values = [9, 7, 11];
    let number = Column::new(Values::I64(&values));
    let optional = Column::with_validity(Values::I64(&[1, 2, 3]), &[5], 0);
    let plain = [("code", optional), ("tag", number)];
    let literal = [("code.tag", optional), ("tag", number)];
    let reordered = [("tag", number), ("code.tag", optional)];
    layout::record();
    for (members, expanded) in [
        (&plain, true),
        (&literal, false),
        (&reordered, false),
        (&plain, true),
        (&literal, false),
    ] {
        let column = Column::new(Values::Struct {
            fields: members,
            len: 3,
        });
        let input = Columns::new(3).column("layout.receiver", column);
        let data = Data::input(&input);
        assert_eq!(data.fields.len(), if expanded { 2 } else { 1 });
        let key = if expanded {
            "layout.receiver.tag"
        } else {
            "layout.receiver"
        };
        let field = data.materialize_field(key);
        // Both layouts retain the original native buffers.
        match field.materialize_column().values {
            Values::I64(actual) if expanded => assert!(std::ptr::eq(actual, &values[..])),
            Values::Struct { fields, .. } if !expanded => {
                assert!(std::ptr::eq(fields, &members[..]))
            }
            _ => panic!("unexpected native storage"),
        }
        let chosen = data.pick(&Rc::from([2, 1, 0, 2]));
        for (row, original) in [2, 1, 0, 2].into_iter().enumerate() {
            assert_eq!(
                chosen.materialize_row(row).to_string(),
                input.row(original).to_string()
            );
        }
    }
    let events = layout::counts();
    assert_eq!(
        events
            .iter()
            .filter(|e| **e == ("native literal structs retained", 1))
            .count(),
        2,
        "{events:?}"
    );
}

#[test]
fn input_paths_keep_live_order_and_only_edit_the_competing_subtree() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    use zen_expression::Variable;
    let values = vec![5; 4097];
    let numbers = Column::new(Values::I64(&values));
    let items = Column::new(Values::List {
        offsets: &[0, 4096, 4097],
        child: (&numbers).into(),
    });
    let marker = Column::new(Values::I64(&[3, 7]));
    let early = Column::with_validity(Values::I64(&[1, 2]), &[2], 0);
    let objects = vec![Variable::from(serde_json::json!({"n":4})); 2];
    let receiver = Column::new(Values::Any(&objects));
    let base = Columns::new(2)
        .column("parent.tag", early)
        .column("marker", marker)
        .column("parent.items", items)
        .column("parent.tag", marker);
    let edited = Columns::new(2)
        .column("parent.detail.early", early)
        .column("marker", marker)
        .column("parent.items", items)
        .column("parent.detail", receiver)
        .column("parent.detail.late", marker)
        .column("parent.extra", early)
        .column("parent.extra", marker);
    for columns in [&base, &edited, &base, &edited] {
        inspect::record_columns();
        let input = Data::input(columns);
        let log = inspect::columns();
        assert!(log.contains(&Domain("layered path rows", 2)), "{log:?}");
        assert!(
            !log.iter().any(|e| matches!(
                e,
                Domain(
                    "native list materialized" | "woven cells" | "record aggregate",
                    _
                )
            )),
            "{log:?}"
        );
        let field = input.materialize_field("parent.items");
        let Values::List { child, .. } = field.materialize_column().values else {
            panic!("unrelated list was opened")
        };
        let Values::I64(original) = child.column().values else {
            panic!("native child")
        };
        assert!(std::ptr::eq(original, &values[..]));
        for row in 0..2 {
            let value = input.materialize_row(row);
            assert_eq!(value.to_string(), columns.row(row).to_string());
            let first = if row == 0 { "marker" } else { "parent" };
            let object = value.as_object().unwrap();
            assert_eq!(object.borrow().keys().next().unwrap().as_str(), first);
        }
        let selected = input.pick(&Rc::from([1, 0, 1]));
        for (row, at) in [1, 0, 1].into_iter().enumerate() {
            assert_eq!(
                selected.materialize_row(row).to_string(),
                columns.row(at).to_string()
            );
        }
    }
    for value in objects {
        assert_eq!(value.to_value(), serde_json::json!({"n":4}));
    }
}

#[test]
fn interleaved_raw_repetitions_share_one_reverse_directory() {
    use crate::compiled::runtime::layout;
    let names: Vec<_> = (0..1024).map(|i| Key::from(format!("p.k{i}"))).collect();
    let shape = Shape::new(names.iter().chain(&names).cloned().collect());
    let raw = RawLayout::new(&shape, &shape);
    layout::record();
    assert!(raw.layers().is_empty());
    for _ in 0..2 {
        for (i, name) in names.iter().enumerate() {
            let slots = raw.repeated(name).unwrap();
            assert!(slots == [ColumnSlot(i + names.len()), ColumnSlot(i)]);
        }
    }
    let log = layout::counts();
    assert_eq!(
        log.iter()
            .filter(|&&event| event == ("repeated input positions indexed", 2048))
            .count(),
        1,
        "{log:?}"
    );
}

#[test]
fn repeated_members_guard_scalar_and_list_storage_in_warm_layouts() {
    let n = Column::new(Values::I64(&[3, 8]));
    let list = Column::new(Values::List {
        offsets: &[0, 1, 2],
        child: (&n).into(),
    });
    let first = Column::with_validity(n.values, &[1], 0);
    for opaque in [false, true] {
        for (value, projected) in [(n, false), (list, true), (n, false), (list, true)] {
            let fields = [("tag", first), ("value", value), ("tag", n)];
            let values = Values::Struct {
                fields: &fields,
                len: 2,
            };
            let column = if opaque {
                Column::with_validity(values, &[3], 0)
            } else {
                Column::new(values)
            };
            let columns = Columns::new(2).column("record", column);
            let input = Data::input(&columns);
            let receiver = input.materialize_field("record");
            assert_eq!(matches!(receiver, Leaf::Object(_)), projected);
            for row in 0..2 {
                assert_eq!(
                    input.materialize_row(row).to_string(),
                    columns.row(row).to_string()
                );
            }
        }
    }
}

#[test]
fn whole_row_and_public_empty_path_have_distinct_policy_bindings() {
    use crate::compiled::input::Input as Request;
    use zen_expression::context::EvaluationContext;
    use zen_expression::Variable;
    let values = [Variable::from(serde_json::json!({"n": 7}))];
    let columns = Columns::new(1).column("", Column::new(Values::Any(&values)));
    let context = EvaluationContext::default();
    let site = InputSite::default();
    for native in [true, false, true, false] {
        let input = if native {
            Request::native(&columns, &context)
        } else {
            Request::rows(&columns, &values, &context)
        };
        let (data, whole) = site.bind(input, false, |_, data| data.root().is_some());
        assert_eq!(*whole, !native);
        assert_eq!(data.materialize_row(0).to_value(), input.row(0).to_value());
    }
}
