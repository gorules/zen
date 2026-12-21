//! Physical choices for one issue. Lowering supplies neither a transfer
//! permission nor a representation. The linker derives them from access,
//! lifetime and the schedule that will actually execute this issue.
use super::*;

// The enclosing request owns the external handles. A root receiver
// can require a boundary even when every declared write is top-level.
#[derive(Clone, Copy)]
pub(super) enum Intake {
    Read,
    Root,
    Isolate,
}

impl Intake {
    pub fn link(effects: &effects::Effects) -> Self {
        if effects.history || effects.watch && !effects.writes.is_empty() {
            Self::Isolate
        } else if !effects.writes.is_empty() {
            Self::Root
        } else {
            Self::Read
        }
    }
}

// A partial in-place store must leave the old rows in the frame even
// when this is the last instruction to read that slot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Ownership {
    Share,
    Take,
    Update,
    Partial,
}

impl Ownership {
    pub fn transfers(self) -> bool {
        matches!(self, Self::Take | Self::Update)
    }

    pub fn inplace(self) -> bool {
        matches!(self, Self::Update | Self::Partial)
    }
}

#[derive(Clone, Copy)]
pub(super) enum Input {
    Slot(Slot, Ownership),
    Join(Slot, Ownership),
    Arm(Slot, usize, Ownership),
    Merge,
    Sink(Slot, Ownership, proof::Ending),
    Endings,
}

impl Input {
    fn link(a: &Action) -> Self {
        let usage = |id| {
            if a.dst != id {
                Ownership::Share
            } else if a.gate.is_some() {
                Ownership::Partial
            } else {
                Ownership::Update
            }
        };
        match &a.src {
            Source::Slot(id) => Self::Slot(*id, usage(*id)),
            Source::Join(e) if e.len() == 1 => match e[0].arm {
                Some(arm) => Self::Arm(e[0].slot, arm, Ownership::Share),
                None => Self::Join(e[0].slot, usage(e[0].slot)),
            },
            Source::Ending(e) if e.len() == 1 && e[0].arm.is_none() => {
                Self::Sink(e[0].slot, Ownership::Share, proof::Ending::Merge)
            }
            Source::Ending(_) => Self::Endings,
            Source::Join(_) => Self::Merge,
        }
    }

    // Fallback stages share one outer release list. Only their in-place
    // updates can take the old value before the entire region has issued.
    pub fn retire(&mut self, release: &[Slot]) {
        match self {
            Self::Slot(id, access)
            | Self::Join(id, access)
            | Self::Arm(id, _, access)
            | Self::Sink(id, access, _)
                if *access == Ownership::Share && release.contains(id) =>
            {
                *access = Ownership::Take;
            }
            _ => {}
        }
    }

    pub fn direct(self) -> (Slot, Ownership) {
        match self {
            Self::Slot(id, access) | Self::Join(id, access) => (id, access),
            _ => unreachable!("direct input required by schedule"),
        }
    }

    pub fn inplace(self) -> bool {
        match self {
            Self::Slot(_, access) | Self::Join(_, access) => access.inplace(),
            _ => false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Memo {
    Once,
    // A candidate only. A completed wave must prove the ownership of
    // its actual return before it can be shared with another caller.
    Save,
    Reuse(Slot),
}

impl Memo {
    pub fn source(self) -> Option<Slot> {
        match self {
            Self::Reuse(slot) => Some(slot),
            _ => None,
        }
    }
}

// Selector effects execute here. A scalar child's own writes invalidate
// pending caches here but redirect external handles only inside the child,
// after its masks and gates. Mapped writes use parent coordinates here.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Targets {
    None,
    Fields,
    IncludingHistory,
}

impl Targets {
    pub fn link(paths: &[effects::Target], history: bool) -> Self {
        if history {
            Self::IncludingHistory
        } else if paths.is_empty() {
            Self::None
        } else {
            Self::Fields
        }
    }
}

#[derive(Clone)]
pub(super) enum Protection {
    Read,
    Local(Targets),
    Child { selector: Targets, callee: Targets },
    Members(proof::Member),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Predicates {
    Dense,
    Filter,
    Preselect,
    Demand,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Waves {
    Together,
    Conflicts,
    Ordered,
    ParentStreams,
    ItemStreams,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Partition {
    Whole,
    Lists,
    Members,
    // A promoted subset has its own list source. Rebind each physical
    // group to that source or use the ordered receiver for that group.
    Peers,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Receiver {
    Scoped,
    Candidate,
    Ordered,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Commit {
    Assign,
    Written,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ItemInput {
    Writable,
    Borrow,
    Transfer,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Items {
    Rows,
    Collect(ItemInput),
    Patch { borrow: bool, classify: bool },
    Named(Receiver, Commit),
}

// Bind all three together. An observed or aliased peer collection
// cannot use the partition or commit protocol of a field-only issue.
#[derive(Clone, Copy)]
pub(super) struct Mapping {
    pub items: Items,
    pub waves: Waves,
    pub partition: Partition,
}

impl Mapping {
    pub fn ordered(self) -> Self {
        let Items::Named(Receiver::Candidate, commit) = self.items else {
            unreachable!("ordered peer requires a named candidate")
        };
        Self {
            items: Items::Named(Receiver::Ordered, commit),
            waves: Waves::Ordered,
            partition: Partition::Whole,
        }
    }
}

// A declared field snapshot is a read of the published output, after
// patches and joins. Opaque consumers and functions with live aliases
// continue to capture the original receivers at the same instruction.
pub(super) enum Save {
    Name(Key),
    Whole {
        key: Key,
        inherit: bool,
        storage: Storage,
    },
    Versions {
        key: Key,
        fields: Box<Versions>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Storage {
    Receivers,
    Versions,
}

// Only the linker may issue a projected snapshot of a frozen activation.
// The field demand consumed by signature analysis is the exact projection
// later bound against the published value.
pub(super) struct Versions(bindings::Projection);

impl Versions {
    pub fn inputs(&self) -> &bindings::Projection {
        &self.0
    }

    pub fn capture<'a>(
        &self,
        output: &Data<'a>,
        selected: Option<&Rc<[usize]>>,
    ) -> crate::compiled::leaf::Leaf<'a> {
        let versions = self.0.bind(output, selected);
        Census::domain("history version fields", versions.fields.len(), 0);
        versions.history_object()
    }
}

impl Save {
    pub fn link(action: &Action, effects: &effects::Effects) -> Option<Self> {
        let snapshot = action.remember.as_ref()?;
        let key = snapshot.name().clone();
        if matches!(snapshot, Snapshot::Name(_)) {
            return Some(Self::Name(key));
        }
        if let Snapshot::Fields(_, paths) = snapshot {
            if effects.frozen {
                let mut fields = bindings::Projection::default();
                for path in paths.iter() {
                    fields.add(path);
                }
                return Some(Self::Versions {
                    key,
                    fields: Box::new(Versions(fields)),
                });
            }
        }
        let storage = if !effects.frozen || effects.host {
            Storage::Receivers
        } else {
            Storage::Versions
        };
        Some(Self::Whole {
            key,
            inherit: action.inherit,
            storage,
        })
    }
}

// Selectors and writers use receivers protected by the frame. A snapshot
// belongs to the result of each expression, before any later writes.
#[derive(Clone, Copy)]
pub(super) enum HistoryAccess {
    Live,
    Detached,
    Private,
    Projected,
    Inspect,
}

impl HistoryAccess {
    pub fn bind<'a>(
        self,
        data: Data<'a>,
        projected_for: Option<&Data<'_>>,
    ) -> crate::compiled::leaf::Leaf<'a> {
        match self {
            Self::Live => data.materialize_field(""),
            Self::Detached => data.private().materialize_field(""),
            // A guarded row binding can still write through a supplied dollar.
            Self::Projected if projected_for.is_some_and(|scope| !scope.has_dollar_local()) => {
                Census::domain("history projected loans", data.rows, 0);
                data.history_object()
            }
            Self::Private | Self::Projected => data.private().history_object(),
            Self::Inspect => data.history_object(),
        }
    }
}

pub(super) enum History {
    None,
    KeyOnly,
    Kind,
    Names,
    Fields(Box<HistoryFields>, HistoryAccess),
    Whole(HistoryAccess),
    Inherit,
}

impl History {
    // Frozen paths and Lane writes with their own output snapshots can
    // inspect the original version. A mutable activation still needs the
    // live selector or the detached expression operand.
    pub fn specialize(&mut self, effects: &effects::Effects, inspect: bool) {
        if !effects.frozen || effects.host {
            if let Self::Whole(HistoryAccess::Private) = self {
                *self = Self::Whole(HistoryAccess::Detached);
            }
            return;
        }
        match self {
            Self::Whole(access) if inspect => *access = HistoryAccess::Inspect,
            Self::Fields(_, access @ HistoryAccess::Private) if inspect => {
                *access = HistoryAccess::Projected;
            }
            // A finite selector can only expose projected members. The
            // read-only activation can lend those handles straight to Lane.
            Self::Fields(_, access @ HistoryAccess::Live) => *access = HistoryAccess::Inspect,
            _ => {}
        }
    }

    fn local(read: &HistoryRead, access: HistoryAccess) -> Self {
        match read {
            HistoryRead::None => Self::None,
            HistoryRead::Fields(paths) if paths.is_empty() => Self::KeyOnly,
            HistoryRead::Fields(paths) => {
                Self::Fields(Box::new(HistoryFields::link(paths)), access)
            }
            HistoryRead::Sites(sites)
                if !sites.all() && sites.versions.is_empty() && sites.named.is_empty() =>
            {
                Self::Kind
            }
            HistoryRead::Sites(sites) if sites.names_only() => Self::Names,
            HistoryRead::Sites(sites) => {
                Self::Fields(Box::new(HistoryFields::sites(sites)), access)
            }
            HistoryRead::Whole | HistoryRead::ReturnedRoot => Self::Whole(access),
        }
    }
}

// Snapshot keys belong to the logical graph, their positions to the
// current activation's history layout. Several fields may use one snapshot.
pub(super) struct HistoryFields {
    sources: Box<[VersionSource]>,
    // The shared default source is used by every site not mentioned by
    // name. Its presence also requires preserving the actual site order.
    wildcard: Option<usize>,
    positions: layout::Site<Option<HistorySlots>>,
}

type HistorySlots = smallvec::SmallVec<[(usize, usize); 4]>;

struct VersionSource {
    name: Key,
    read: VersionRead,
    members: layout::Site<VersionBinding>,
}

enum VersionBinding {
    Exact,
    Read(layout::Reads),
}

enum VersionRead {
    Name,
    Presence,
    // Preserve the whole saved value, including its validity, masks
    // and any inherited versions. This subsumes reads below the site.
    Whole,
    // Static sites need no intermediate shell. Emit the full path.
    Fields(Box<[Key]>),
    // A dynamic lookup or a presence test needs the original site.
    // Store paths relative to it, even when all its members are absent.
    Record(Box<[Key]>),
}

impl HistoryFields {
    fn link(paths: &[Key]) -> Self {
        Self::compile(paths, None)
    }

    fn sites(sites: &HistorySites) -> Self {
        Self::compile(&sites.named, Some(sites))
    }

    fn compile(paths: &[Key], sites: Option<&HistorySites>) -> Self {
        let mut indices = ahash::HashMap::default();
        let mut sources = Vec::<(Key, bool, Vec<Key>)>::new();
        for name in sites.into_iter().flat_map(|s| &s.versions) {
            indices.insert(name.as_ref(), sources.len());
            sources.push((name.clone(), false, Vec::new()));
        }
        let versions = sources.len();
        let sites = sites.filter(|s| s.all());
        for path in paths {
            let (name, presence) = path
                .split_once('.')
                .map_or((path.as_ref(), true), |(site, _)| (site, false));
            let index = *indices.entry(name).or_insert_with(|| {
                sources.push((Key::from(name), false, Vec::new()));
                sources.len() - 1
            });
            if index < versions {
                continue;
            }
            if presence {
                sources[index].1 = true;
            } else {
                sources[index].2.push(path.clone());
            }
        }
        let mut sources: Vec<_> = sources
            .into_iter()
            .enumerate()
            .map(|(index, (name, presence, keys))| {
                let read = if index < versions {
                    VersionRead::Whole
                } else if presence || sites.is_some() {
                    let mut members = sites.map_or_else(Vec::new, |s| s.members.clone());
                    for key in keys {
                        add_member(&mut members, Key::from(&key[name.len() + 1..]));
                    }
                    if members.is_empty() {
                        VersionRead::Presence
                    } else {
                        VersionRead::Record(members.into())
                    }
                } else {
                    VersionRead::Fields(keys.into())
                };
                VersionSource {
                    name,
                    read,
                    members: Default::default(),
                }
            })
            .collect();
        let wildcard = sites.map(|s| {
            let read = if !s.members.is_empty() {
                VersionRead::Record(s.members.clone().into())
            } else if s.presence {
                VersionRead::Presence
            } else {
                VersionRead::Name
            };
            let index = sources.len();
            sources.push(VersionSource {
                name: Key::default(),
                read,
                members: Default::default(),
            });
            index
        });
        Self {
            sources: sources.into(),
            wildcard,
            positions: Default::default(),
        }
    }

    pub fn project<'a>(&self, data: &Data<'a>, selected: Option<&Rc<[usize]>>) -> Option<Data<'a>> {
        use crate::compiled::leaf::{Leaf, Shape};
        let bound = self.positions.bind(&data.fields, || {
            let mut slots = HistorySlots::new();
            let mut named = self.sources.len();
            if let Some(default) = self.wildcard {
                // Bind by the actual order of live declarations. Literal
                // dots and empty names are escaped single segments here.
                if !data.fields.record_layout()
                    || data
                        .fields
                        .iter()
                        .any(|(k, _)| k.is_empty() || k.contains('.'))
                {
                    return None;
                }
                layout::count("history name positions bound", data.fields.len());
                slots.extend((0..data.fields.len()).map(|slot| (slot, default)));
                named = default;
            }
            layout::count("history positions bound", named);
            for (i, source) in self.sources[..named].iter().enumerate() {
                // A missing site on this route is a real missing value.
                // Reject layered definitions crossing the requested site.
                match data.resolve(&source.name) {
                    data::Read::Field(slot) if !data.fields.below(&source.name) => {
                        if self.wildcard.is_some() {
                            slots[slot].1 = i;
                        } else {
                            slots.push((slot, i));
                        }
                    }
                    data::Read::Missing => {}
                    _ => return None,
                }
            }
            Some(slots)
        });
        let positions = bound.as_ref()?;
        let rows = selected.map_or(data.rows, |at| at.len());
        let mut fields = Vec::with_capacity(positions.len());
        for &(slot, index) in positions {
            let source = &self.sources[index];
            let (site, leaf) = &data.fields[slot];
            let pick = || selected.map_or_else(|| leaf.clone(), |at| leaf.borrow_rows(at));
            let mut members = Vec::new();
            let (paths, start, destination) = match &source.read {
                VersionRead::Whole => {
                    Census::domain("history named version rows", rows, 0);
                    fields.push((site.clone(), pick()));
                    continue;
                }
                VersionRead::Name | VersionRead::Presence => {
                    let original = pick();
                    let mut value = if matches!(source.read, VersionRead::Name) {
                        Leaf::nulls(rows)
                    } else {
                        original.null_test_operand()
                    };
                    if self.wildcard.is_some() {
                        if let Some(mask) = original.presence(rows) {
                            value = data::masked(value, mask);
                        }
                    }
                    fields.push((site.clone(), value));
                    continue;
                }
                VersionRead::Fields(paths) => (paths, site.len() + 1, &mut fields),
                VersionRead::Record(paths) => (paths, 0, &mut members),
            };
            // Each declared snapshot can have a different layout,
            // even on consecutive writes of the same logical name.
            let mut sparse = None;
            if let Leaf::Object(record) = leaf {
                let stored = record.snapshot();
                let reads = source.members.bind(&stored.fields, || {
                    layout::count("history field positions bound", paths.len());
                    if start == 0
                        && paths.len() == stored.fields.len()
                        && paths
                            .iter()
                            .zip(stored.fields.iter())
                            .all(|(a, (b, _))| a == b)
                    {
                        return VersionBinding::Exact;
                    }
                    VersionBinding::Read(
                        paths
                            .iter()
                            .map(|key| stored.resolve(&key[start..]))
                            .collect(),
                    )
                });
                let VersionBinding::Read(reads) = &*reads else {
                    fields.push((site.clone(), pick()));
                    continue;
                };
                for (key, read) in paths.iter().zip(reads.iter()) {
                    let path = &key[start..];
                    let value = match read {
                        data::Read::Member(slot, offset) => {
                            let field = &stored.fields[*slot].1;
                            let picked = selected.map(|at| field.borrow_rows(at));
                            Data::decoded_member(picked.as_ref().unwrap_or(field), &path[*offset..])
                        }
                        _ => stored.borrowed_operand(path, read, selected),
                    };
                    destination.push((key.clone(), value));
                }
            } else {
                let snapshot = pick();
                // Mixed reads keep the original non-object cells below.
                // Fields alone require an object on every live row.
                let mut guarded = matches!(source.read, VersionRead::Record(_));
                for key in paths {
                    let suffix = &key[start..];
                    let value = if let Some(field) = snapshot.stored_member(suffix) {
                        field
                    } else {
                        if !guarded
                            && (0..rows).any(|i| {
                                snapshot.present_at(i) && snapshot.read().shape(i) != Shape::Object
                            })
                        {
                            return None;
                        }
                        guarded = true;
                        Data::materialize_member(&snapshot, suffix)
                    };
                    destination.push((key.clone(), value));
                }
                sparse = Some(snapshot);
            }
            if !members.is_empty() {
                let record = Data::from_fields(rows, members).history_object();
                let value = match sparse {
                    Some(snapshot) => Self::preserve_site(record, snapshot),
                    None => record,
                };
                fields.push((site.clone(), value));
            }
        }
        layout::count("history sources selected", positions.len());
        let mut projected = Data::from_fields(rows, fields);
        if self.wildcard.is_some() {
            // Guarded sites can have different insertion ranks on each
            // row. These masks follow the selection, never a cached shape.
            projected.order = data.order.as_ref().map(|order| {
                order
                    .iter()
                    .map(|(k, mask)| {
                        let mask = selected.map_or_else(
                            || mask.clone(),
                            |at| crate::compiled::leaf::Bits::gather(mask, at).into(),
                        );
                        (k.clone(), mask)
                    })
                    .collect()
            });
        }
        Some(projected)
    }

    // Keep the site's presence separate from the validity of its fields.
    // Sparse definitions need only a mask. A present null or a non-object
    // keeps its own value and must not turn into an empty object.
    fn preserve_site<'a>(
        record: crate::compiled::leaf::Leaf<'a>,
        snapshot: crate::compiled::leaf::Leaf<'a>,
    ) -> crate::compiled::leaf::Leaf<'a> {
        use crate::compiled::leaf::{Bits, Leaf, Shape};
        let rows = snapshot.len();
        let mut present = None;
        let mut extra = Vec::new();
        let mut lists = false;
        for row in 0..rows {
            match snapshot.read().shape(row) {
                Shape::Object => {}
                Shape::Null if !snapshot.present_at(row) => {
                    let bits = present.get_or_insert_with(|| Bits::ones(rows));
                    Bits::set(bits, row, false);
                }
                shape => {
                    lists |= matches!(shape, Shape::List(_));
                    extra.push(row);
                }
            }
        }
        let mut value = record;
        if !extra.is_empty() {
            let mut locations: Vec<_> = (0..rows).map(|i| (0, i)).collect();
            for (at, &row) in extra.iter().enumerate() {
                locations[row] = (1, at);
            }
            // Keep lists borrowed. Extract standalone nulls and scalars so
            // handle discovery cannot reach the discarded object rows.
            let exceptions = if lists {
                snapshot.borrow_rows(&extra.into())
            } else {
                Leaf::Any(
                    extra
                        .into_iter()
                        .map(|row| snapshot.materialize(row))
                        .collect(),
                )
            };
            value = Leaf::stitched(vec![value, exceptions], locations.into());
        }
        match present {
            Some(bits) => data::masked(value, bits),
            None => value,
        }
    }
}

#[test]
fn a_supplied_dollar_or_failed_projection_keeps_the_private_history_copy() {
    use crate::compiled::leaf::Leaf;
    use serde_json::json;

    let receiver = Variable::from(json!({"v":5}));
    let column = Leaf::Any(Rc::from([receiver.clone()]));
    let data = Data::one("prior".into(), column.clone());
    let base = Data::one("".into(), Leaf::Any(Rc::from([Variable::empty_object()])));
    let local = base.local("$".into(), column.clone());
    let field = Data::one("$".into(), column);
    for (scope, private) in [(Some(&local), true), (None, true), (Some(&field), false)] {
        let version = HistoryAccess::Projected
            .bind(data.clone(), scope)
            .materialize(0);
        let prior = version.dot("prior").unwrap();
        assert_eq!(prior.to_value(), receiver.to_value());
        assert_eq!(
            Rc::ptr_eq(&prior.as_object().unwrap(), &receiver.as_object().unwrap()),
            !private
        );
    }
}

#[test]
fn projected_history_preserves_site_presence_independently_of_members() {
    use crate::compiled::leaf::Leaf;
    use serde_json::json;

    let plan = HistoryFields::link(&["prior".into(), "prior.o.k".into()]);
    let values = Leaf::Any(
        vec![
            json!({"o":{"k":9,"unused":22}}).into(),
            json!({}).into(),
            Variable::Null,
            json!(42).into(),
            json!({"o":{"k":7}}).into(),
            json!({"o":{"k":null}}).into(),
            json!([1, 2]).into(),
        ]
        .into(),
    );
    let prior = Leaf::masked(values, &Rc::from([0b110_1111]));
    let data = Data::from_fields(7, vec![("prior".into(), prior)]);
    let selected: Rc<[usize]> = Rc::from([4, 2, 3, 1, 5, 0, 6, 1]);
    let out = plan.project(&data, Some(&selected)).unwrap();
    for (row, expected) in [
        json!({}),
        json!({"prior":null}),
        json!({"prior":42}),
        json!({"prior":{}}),
        json!({"prior":{"o":{"k":null}}}),
        json!({"prior":{"o":{"k":9}}}),
        json!({"prior":[1, 2]}),
        json!({"prior":{}}),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(out.materialize_row(row).to_value(), expected);
    }
}

#[test]
fn complete_history_members_keep_the_version_and_subsume_narrower_reads() {
    use crate::compiled::leaf::Leaf;
    use serde_json::json;

    let plan = HistoryFields::sites(&HistorySites {
        versions: vec!["seed".into()],
        named: vec!["seed.x".into(), "seed".into()],
        members: vec!["x".into()],
        ..Default::default()
    });
    let version = Data::from_fields(
        2,
        vec![
            (
                "x".into(),
                Leaf::Any(vec![json!(1).into(), json!(2).into()].into()),
            ),
            ("other".into(), Leaf::nulls(2)),
        ],
    )
    .history_object();
    let mut history = Data::one("first".into(), version.clone());
    history.write("seed".into(), version);
    let projected = plan.project(&history, None).unwrap();
    let (Leaf::Object(original), Leaf::Object(loan)) =
        (&history.fields[1].1, &projected.fields[1].1)
    else {
        panic!("complete record")
    };
    assert!(Rc::ptr_eq(original, loan));
    let selected = Rc::<[usize]>::from([1, 0, 1]);
    let picked = plan.project(&history, Some(&selected)).unwrap();
    for (row, x) in [2, 1, 2].into_iter().enumerate() {
        assert_eq!(
            picked.materialize_row(row).to_value(),
            json!({"first":{"x":x},"seed":{"x":x,"other":null}})
        );
    }
}

#[test]
fn ordered_history_rebinds_wildcards_per_version_shape_and_selects_live_keys() {
    use crate::compiled::leaf::Leaf;
    use serde_json::json;
    use zen_expression::lane::RecordView;

    let plan = HistoryFields::sites(&HistorySites {
        members: vec!["x".into()],
        keys: true,
        ..Default::default()
    });
    let version = |at: usize, value: i64| {
        let mut fields = ["a", "b", "c", "d"]
            .into_iter()
            .map(|key| (Key::from(key), Leaf::nulls(2)))
            .collect::<Vec<_>>();
        fields.insert(
            at,
            (
                "x".into(),
                Leaf::Any(
                    vec![
                        Variable::from(json!(value)),
                        Variable::from(json!(value + 1)),
                    ]
                    .into(),
                ),
            ),
        );
        Data::from_fields(2, fields).history_object()
    };
    let selected = Rc::<[usize]>::from([1, 0, 1]);
    layout::record();
    for i in [1, 10, 20] {
        let mut history = Data::from_fields(
            2,
            vec![
                ("first".into(), version(0, i)),
                ("last".into(), version(4, i + 10)),
                ("left".into(), version(0, i + 20)),
                ("right".into(), version(4, i + 30)),
                ("empty".into(), Leaf::nulls(2)),
            ],
        );
        history.write_rows("sparse".into(), &[0], Leaf::nulls(1));
        let projected = plan.project(&history, Some(&selected)).unwrap();
        let Leaf::Object(record) = projected.history_object() else {
            panic!("history record")
        };
        let keys = |row| {
            record
                .keys(row)
                .into_iter()
                .map(|v| v.to_value())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            json!(keys(0)),
            json!(["first", "last", "left", "right", "empty"])
        );
        assert_eq!(
            json!(keys(1)),
            json!(["first", "last", "left", "right", "empty", "sparse"])
        );
        assert_eq!(keys(0), keys(2));
        assert_eq!(
            RecordView::member(record.as_ref(), 0, "first", Some("x")).to_value(),
            json!(i + 1)
        );
        assert_eq!(
            RecordView::member(record.as_ref(), 1, "last", Some("x")).to_value(),
            json!(i + 10)
        );
    }
    let counts = layout::counts();
    assert_eq!(
        counts
            .iter()
            .filter(|e| **e == ("history name positions bound", 6))
            .count(),
        1,
        "{counts:?}"
    );
    assert_eq!(
        counts
            .iter()
            .filter(|e| **e == ("history field positions bound", 1))
            .count(),
        2,
        "{counts:?}"
    );
}

#[test]
fn bound_history_uses_current_snapshot_and_selection() {
    use crate::compiled::leaf::Leaf;
    use serde_json::json;
    let plan = HistoryFields::link(&["prior.x".into(), "prior.y".into()]);
    let selected: Rc<[usize]> = Rc::from([1]);
    let input = |at: usize, value: i64| {
        let mut fields: Vec<_> = ["a", "b", "c", "d", "e"]
            .into_iter()
            .map(|key| (Key::from(key), Leaf::nulls(2)))
            .collect();
        fields.insert(
            at,
            (
                Key::from("prior"),
                Leaf::Any(
                    vec![
                        Variable::Null,
                        json!({"x": value, "y": 1, "unused": 99}).into(),
                    ]
                    .into(),
                ),
            ),
        );
        Data::from_fields(2, fields)
    };
    layout::record();
    for (at, value) in [(1, 17), (5, 21), (1, 29)] {
        let data = input(at, value);
        assert!(plan.project(&data, None).is_none());
        let out = plan.project(&data, Some(&selected)).unwrap();
        assert_eq!(
            out.materialize_row(0).to_value(),
            json!({"prior":{"x":value,"y":1}})
        );
    }
    let log = layout::counts();
    assert_eq!(
        log.iter()
            .filter(|e| **e == ("history positions bound", 1))
            .count(),
        2
    );
    assert_eq!(
        log.iter()
            .filter(|e| **e == ("history sources selected", 1))
            .count(),
        3
    );
    // An exact field inserted over the opaque receiver invalidates this
    // shape. A later ordinary invocation must still use its current slot.
    let mut layered = input(5, 14);
    layered.fields.push(("prior.x".into(), Leaf::nulls(2)));
    assert!(plan.project(&layered, Some(&selected)).is_none());
    let current = plan.project(&input(1, 34), Some(&selected)).unwrap();
    assert_eq!(
        current.materialize_row(0).to_value(),
        json!({"prior":{"x":34,"y":1}})
    );
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Publication {
    Pass,
    PassUnlessEnhanced,
    Replace,
    Patch,
    PatchStages,
    Assign,
    Written,
}

#[derive(Clone, Copy)]
pub(super) enum ResultView {
    Parent,
    Capture,
    Return,
    Results,
    Collected,
}

// The proof describes paths, not ordinal positions or cell ownership.
// A different entry layout or item schema has independent guards.
pub(super) struct ItemReturn {
    pub source: proof::Recollect,
    pub parent: layout::Site<Option<usize>>,
    pub items: layout::Site<bool>,
}

impl ItemReturn {
    // A caller or a demanded writer could retain another reference to
    // the original array. Walk the linear suffix of an entry backwards.
    // Complete item patches and pure scalar readers can both retire their
    // input. Only the patches need a layout binding at publication.
    pub fn link(function: &mut Function) {
        if !function.effects.frozen || function.effects.host || function.flow.is_some() {
            return;
        }
        let mut result = function.result;
        let mut scalar_tail = true;
        for op in function.code.iter_mut().rev() {
            let step = &op.step;
            if step.action.dst != result || step.fork.is_some() || step.plan.save.is_some() {
                break;
            }
            if step.plan.publication == Publication::Pass {
                result = match step.plan.input {
                    Input::Slot(id, _) | Input::Join(id, _) | Input::Sink(id, ..) => id,
                    _ => break,
                };
                continue;
            }
            if let Some(source) = proof::Recollect::derive(step, scalar_tail) {
                scalar_tail = false;
                op.step.plan.item_return = Some(Box::new(Self {
                    source,
                    parent: Default::default(),
                    items: Default::default(),
                }));
            } else if !proof::Recollect::consumer(op) {
                break;
            }
            result = match op.step.plan.input {
                Input::Slot(id, access) | Input::Join(id, access)
                    if access.transfers() && op.step.memo == Memo::Once =>
                {
                    id
                }
                _ => break,
            };
        }
    }
}

// The two domains use different ordinals. A field of an item is never a
// parent assignment operand, even when the names happen to coincide.
pub(super) enum Operands {
    All,
    Assignment(Box<bindings::Projection>),
    Members(Box<bindings::MemberInputs>),
    Items(Box<bindings::ItemOperands>),
}

impl Operands {
    pub fn items<'s>(
        &'s self,
        call: Option<&'s bindings::Call>,
    ) -> Option<&'s bindings::ItemOperands> {
        match self {
            Self::Items(items) => Some(items),
            _ => call.map(|call| &call.items),
        }
    }
}

// First-hit outputs are disjoint. Traces and deferred writers request
// row hits even if an immediate value could consume the groups directly.
pub(super) enum ChoiceDelivery {
    Rows,
    Groups,
    Switch(Box<Expression>),
    // One range per logical match. Lane reports the source stage for
    // computations and consecutive test/value sites for each arm.
    Fused(Box<[MatchSite]>),
}

pub(super) struct MatchSite {
    pub first: usize,
    pub stage: usize,
}

impl ChoiceDelivery {
    pub fn separate(&self, trace: bool) -> bool {
        trace && matches!(self, Self::Fused(_))
    }

    fn arm(&self, site: usize) -> Option<(usize, usize)> {
        let Self::Fused(sites) = self else {
            return None;
        };
        let end = sites.partition_point(|s| s.first <= site);
        let source = sites[..end].last()?;
        Some((source.stage, site - source.first))
    }

    // Siblings select before any value commits. Within either phase
    // preserve item order, independent of which arm an item reached.
    pub fn priority(&self, site: usize) -> (usize, bool) {
        self.arm(site)
            .map_or((site, false), |(stage, offset)| (stage, offset % 2 != 0))
    }

    pub fn locate(&self, site: usize, sources: &[LinkedStep]) -> (usize, usize) {
        let Some((stage, offset)) = self.arm(site) else {
            return (site, 0);
        };
        let Op::Choose(choice) = &sources[stage].action.op else {
            unreachable!("linked arm")
        };
        (stage, offset / 2 + (offset % 2) * choice.tests.len())
    }
}

pub(super) struct Execution {
    pub input: Input,
    pub operands: Operands,
    pub protection: Protection,
    pub items: Items,
    pub item_return: Option<Box<ItemReturn>>,
    pub waves: Waves,
    pub partition: Partition,
    pub predicates: Predicates,
    pub choice: ChoiceDelivery,
    pub lookup: lookup::Demand,
    pub history: History,
    pub selector_history: History,
    pub save: Option<Save>,
    pub publication: Publication,
    pub view: ResultView,
}

impl Execution {
    pub fn mapping(&self) -> Mapping {
        Mapping {
            items: self.items,
            waves: self.waves,
            partition: self.partition,
        }
    }

    pub fn link(step: &Step, access: &effects::Access, proof: &proof::Operation) -> Self {
        let a = &step.action;
        let targets = Targets::link(&access.writes, access.history);
        let protection = if let Some(member) = proof.member.clone() {
            Protection::Members(member)
        } else if targets == Targets::None {
            Protection::Read
        } else if matches!(a.op, Op::Call(_)) && a.map.is_none() {
            let (selector, callee) = access.writes.split_at(access.selector);
            Protection::Child {
                selector: Targets::link(
                    selector,
                    a.history.selector.needed() && !selector.is_empty(),
                ),
                callee: Targets::link(callee, access.history),
            }
        } else {
            Protection::Local(targets)
        };
        let mut waves = Waves::Together;
        let mut partition = Partition::Whole;
        let mut predicates = if !a.needs.is_empty() {
            Predicates::Demand
        } else if a.select.is_some() || a.map.is_some() {
            Predicates::Filter
        } else {
            Predicates::Dense
        };
        let items = if let Some(map) = &a.map {
            let named = map.name.is_some();
            if !access.barrier && !access.ordered && a.needs.is_empty() {
                partition = if named {
                    Partition::Members
                } else {
                    Partition::Lists
                };
            }
            waves = if access.barrier {
                if named {
                    Waves::ParentStreams
                } else {
                    Waves::ItemStreams
                }
            } else if access.ordered {
                Waves::Ordered
            } else if !access.items.is_empty() {
                Waves::Conflicts
            } else {
                Waves::Together
            };
            if named {
                if a.needs.is_empty() && matches!(a.op, Op::Lookup(_) | Op::Choose(_)) {
                    predicates = Predicates::Preselect;
                }
                let receiver = if access.ordered {
                    Receiver::Ordered
                } else if proof.member.is_some() {
                    Receiver::Candidate
                } else {
                    Receiver::Scoped
                };
                let commit = if matches!(a.op, Op::Lookup(_)) {
                    Commit::Written
                } else {
                    Commit::Assign
                };
                Items::Named(receiver, commit)
            } else {
                let borrow = access.items.is_empty();
                if matches!(access.shells, effects::ItemShells::Discarded) {
                    // A later demand can rebind the item scope. Otherwise
                    // only the spans survive a read-only replacement.
                    Items::Collect(if !borrow {
                        ItemInput::Writable
                    } else if a.needs.is_empty() {
                        ItemInput::Transfer
                    } else {
                        ItemInput::Borrow
                    })
                } else {
                    Items::Patch {
                        borrow,
                        classify: matches!(a.op, Op::Compute(_)),
                    }
                }
            }
        } else {
            Items::Rows
        };
        let history = match &a.op {
            Op::Call(_) if a.history.body.whole() => History::Inherit,
            Op::Copy | Op::Host(_) | Op::Validate(_) => History::None,
            Op::Compute(c) if c.outputs.is_empty() => {
                History::local(&a.history.body, HistoryAccess::Live)
            }
            _ if access.history => History::local(&a.history.body, HistoryAccess::Live),
            _ => History::local(&a.history.body, HistoryAccess::Private),
        };
        let view = match &a.op {
            // The raw fact has one frozen column per declared destination.
            // Exclude host projection sites and ambiguous or nested writes.
            Op::Compute(c)
                if step.observation.full()
                    && !c.program.shared()
                    && a.publish.mode != Write::Assign
                    && (a.map.is_none() && a.publish.path.is_none()
                        || matches!(items, Items::Collect(_))
                            && a.map.as_ref().is_some_and(|map| !map.singleton)
                            && a.publish.mode == Write::Replace
                            && a.publish.path.as_deref().is_none_or(|path| {
                                path != "$nodes" && zen_types::path::DotPath::plain(path)
                            }))
                    && !c.outputs.is_empty()
                    && c.outputs.iter().all(|key| {
                        key.as_ref() != "$nodes" && zen_types::path::DotPath::plain(key)
                    })
                    && data::overlaps(c.outputs.iter().map(Key::as_ref), true).is_empty() =>
            {
                if a.map.is_some() {
                    ResultView::Collected
                } else {
                    ResultView::Results
                }
            }
            _ if a.map.is_some() => ResultView::Capture,
            Op::Call(_) => ResultView::Return,
            Op::Copy if a.select.is_none() => ResultView::Parent,
            Op::Choose(c) if c.output.is_none() && a.select.is_none() => ResultView::Parent,
            _ => ResultView::Capture,
        };
        let publication = match a.publish.mode {
            Write::Replace
                if matches!(a.op, Op::Copy)
                    && a.remember.is_none()
                    && a.publish.path.is_none()
                    && predicates == Predicates::Dense =>
            {
                if step.observation.operands().is_some() {
                    Publication::PassUnlessEnhanced
                } else {
                    Publication::Pass
                }
            }
            Write::Replace => Publication::Replace,
            Write::Patch => Publication::Patch,
            Write::Assign if matches!(a.op, Op::Lookup(_)) => Publication::Written,
            Write::Assign => Publication::Assign,
        };
        let operands = if let Some(member) = &proof.member {
            Operands::Members(Box::new(bindings::MemberInputs::link(step, member)))
        } else if let Some(fields) = bindings::ItemOperands::inline(step, access, proof, items) {
            Operands::Items(fields)
        } else if publication == Publication::Assign
            && a.map.is_none()
            && proof.columns()
            && proof.projectable
            && matches!(a.op, Op::Choose(_) | Op::Compute(_))
            && !a.op.shared()
        {
            // A failed independent-store guard still has exactly these reads.
            // Keep the owning parent outside the expression kernel.
            let mut inputs = Box::<bindings::Projection>::default();
            a.op.expressions(|p, _| {
                for key in p.reads() {
                    inputs.add(key);
                }
            });
            Operands::Assignment(inputs)
        } else {
            Operands::All
        };
        Self {
            input: Input::link(a),
            operands,
            protection,
            items,
            item_return: None,
            waves,
            partition,
            predicates,
            choice: match &a.op {
                Op::Choose(c) if c.first && c.output.is_some() && c.invalid_values.is_empty() => {
                    ChoiceDelivery::Groups
                }
                Op::Choose(c) if proof.columns() && a.map.is_none() => c
                    .routing()
                    .map_or(ChoiceDelivery::Rows, ChoiceDelivery::Switch),
                _ => ChoiceDelivery::Rows,
            },
            lookup: lookup::Demand::link(&a.needs),
            history,
            selector_history: History::local(&a.history.selector, HistoryAccess::Live),
            save: None,
            publication,
            view,
        }
    }
}

// A forwarded match, patch or dotted write needs the actual receiver
// layout. A member region can promote the source only with exclusive use.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Forward {
    Direct,
    Patch,
    Checked,
    Members,
    Promote,
}

pub(super) enum Forwarding {
    Direct,
    Members(usize),
    Separate,
}

impl Forward {
    pub fn link(step: &LinkedStep) -> Self {
        let Op::Compute(c) = &step.action.op else {
            unreachable!("fused computation")
        };
        if step.proof.member.is_some() {
            Self::Members
        } else if step.action.publish.mode == Write::Patch {
            Self::Patch
        } else if c.outputs.iter().any(|k| k.contains('.'))
            || c.outputs.len() > 1 && matches!(step.plan.choice, ChoiceDelivery::Fused(_))
        {
            Self::Checked
        } else {
            Self::Direct
        }
    }
}
