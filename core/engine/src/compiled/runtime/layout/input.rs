//! Bind external structural transformations once. A non-expandable struct
//! is an opaque executable field. Expandable structs contribute ordered
//! child names to the guard. Nested names also guard the decision to
//! resolve overlapping members before exposing a field to Lane.
use super::{count, Bound, Key, OnceCell, Rc, RefCell, Shape, Site, SmallVec, Specialized, HASH};
use crate::compiled::leaf::Leaf;
use crate::compiled::runtime::{data, Data};
use ahash::HashMap;
use zen_expression::lane::{Column, Columns, Values};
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
    layers: HashMap<Key, Vec<usize>>,
}

struct Source {
    slot: usize,
    member: Option<usize>,
    layered: bool,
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
        let leaf = Leaf::input(self.column(columns), columns.rows);
        if !self.layered {
            return leaf;
        }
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

// Called only on a structural layout miss. A repeated name below a
// dictionary or list also invalidates direct Lane field loads.
fn layered(column: Column<'_>) -> bool {
    match column.values {
        Values::Struct { fields, .. } => {
            let repeated = if fields.len() <= super::INLINE {
                fields
                    .iter()
                    .enumerate()
                    .any(|(i, (k, _))| fields[..i].iter().any(|(prev, _)| prev == k))
            } else {
                let mut seen = ahash::HashSet::default();
                fields.iter().any(|(key, _)| !seen.insert(*key))
            };
            repeated || fields.iter().any(|(_, child)| layered(*child))
        }
        Values::List { child, .. } => layered(child.column()),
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

pub(crate) struct RawLayout<'s>(&'s Shape);

impl RawLayout<'_> {
    pub(crate) fn columns(&self) -> impl Iterator<Item = (ColumnSlot, &str)> {
        self.0
            .names
            .iter()
            .enumerate()
            .map(|(i, name)| (ColumnSlot(i), name.as_ref()))
    }

    pub(crate) fn first(&self, name: &str) -> Option<ColumnSlot> {
        self.0
            .positions()
            .get(name)
            .map(|&(first, _)| ColumnSlot(first))
    }

    pub(crate) fn below(&self, name: &str) -> impl Iterator<Item = ColumnSlot> + '_ {
        self.0.below(name).iter().copied().map(ColumnSlot)
    }

    // With these slots absent, each path has one source, and a parent
    // and its descendants never compete. Presence is still row-specific.
    pub(crate) fn layers(&self) -> Box<[ColumnSlot]> {
        let mut layers = Vec::new();
        for (slot, name) in self.columns() {
            if self.first(name) != Some(slot) {
                layers.push(slot);
            }
            for (end, _) in name.match_indices('.') {
                if let Some(parent) = self.first(&name[..end]) {
                    layers.push(parent);
                }
            }
        }
        layers.sort_unstable();
        layers.dedup();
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
        let bound = self.0.resolve(&raw.plans, || build(&RawLayout(raw), &data));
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
            if len == columns.rows && fields.iter().any(|(_, field)| field.validity.is_none()) {
                for &(key, field) in fields {
                    guard.push(Name::Member(key));
                    guard_source(field, nested, &mut guard);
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
        let mut layers = HashMap::<Key, Vec<usize>>::default();
        for key in data::overlaps(names.iter().map(|k| k.as_ref()), true) {
            layers.entry(data::head(key).into()).or_default();
        }
        if !layers.is_empty() {
            for (i, key) in names.iter().enumerate() {
                if let Some(group) = layers.get_mut(data::head(key)) {
                    group.push(i);
                }
            }
        }
        Rc::new(Self {
            guard: guard.iter().map(Name::owned).collect(),
            sources: sources
                .into_iter()
                .map(|(slot, member)| {
                    let mut source = Source {
                        slot,
                        member,
                        layered: false,
                    };
                    source.layered = layered(source.column(columns));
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
            return true;
        }
        count("native literal structs retained", 1);
        false
    }

    fn bind<'a>(&self, columns: &Columns<'a>) -> Data<'a> {
        let fields = self
            .sources
            .iter()
            .zip(&self.shape.names)
            .map(|(source, key)| (key.clone(), source.bind(columns)))
            .collect();
        let mut data = Data::from_fields(columns.rows, fields);
        if self.layers.is_empty() {
            if data.fields.len() > super::INLINE {
                data.fields.layout = std::cell::OnceCell::from(self.shape.clone());
            }
        } else {
            data.apply_layers(&self.layers);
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
