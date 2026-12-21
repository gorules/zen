//! Lane owns expression semantics. Freeze the answers once, while we still
//! have the unspecialized program. Neither specialization nor an input mask
//! may erase a possible write or draw. The frontend can provide Lane code,
//! never the answers. Cloning a graph or importing a table keeps the proof.
use super::*;
use ahash::HashMap;
use zen_expression::lane::{
    Binding, FetchProjection, Op as Lane, PackedAccess, PackedRead, Program as Code,
};
use zen_types::path::DotPath;

mod shape;
pub(super) use shape::Signature;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Time {
    Timeless,
    Clock,
    Draw,
}

// Row materialization and the ability to project a caller are different.
// For example, a local assignment requires ordered row execution, but may
// read exclusively from a finite set of named inputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    Columns,
    Ordered,
    Dynamic,
    Local,
    Shared,
    SharedLocal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Items {
    Plain,
    Escaping,
    Consumed,
    // The list is a real operand (e.g. items ?? []), but only
    // projected members, never the list itself, can be forwarded.
    LoadedProjection,
    Projected,
}

#[derive(Debug)]
struct Input {
    key: Key,
    items: Items,
    length_only: bool,
    record: RecordUse,
    exposure: Exposure,
    // Load the container itself, as distinct from a length, fold, key
    // enumeration or point read. A second site can observe the same handle.
    loaded: bool,
    repeated: bool,
}

// Every named Lane site contributes to its operand. A direct result is
// transferable only when no other site also needs this column. View sites
// can share one dense record, but a value load needs the actual object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RecordUse {
    Value,
    View,
    // A dynamic key can lend a receiver even on its first read.
    Lookup,
    // A second site consumes the shell, so a view cannot satisfy it.
    WholeLookup,
    Return(usize),
}

impl RecordUse {
    fn include(self, site: Self) -> Self {
        match (self, site) {
            (Self::View, Self::View) => Self::View,
            (Self::Lookup, Self::View | Self::Lookup) | (Self::View, Self::Lookup) => Self::Lookup,
            (Self::Lookup | Self::WholeLookup, _) | (_, Self::Lookup | Self::WholeLookup) => {
                Self::WholeLookup
            }
            _ => Self::Value,
        }
    }
}

// A record view or a scalar result can still observe a previously lent
// array. A projected path can expose a container only on some layouts.
// Decide this before specialization, after joining every use of the input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Exposure {
    Observe,
    Projected,
    Value,
}

impl Exposure {
    fn link(input: &Input, scalar: bool, packed: Option<&Packed>) -> Self {
        if input.length_only || input.record == RecordUse::View {
            return Self::Observe;
        }
        match packed.map(|plan| &plan.read) {
            Some(read) if read.access() == PackedAccess::Fields => {
                if read.fields().is_empty() {
                    Self::Observe
                } else {
                    Self::Projected
                }
            }
            Some(read) if matches!(read.access(), PackedAccess::Forward(_)) => Self::Value,
            _ if matches!(
                input.record,
                RecordUse::Lookup | RecordUse::WholeLookup | RecordUse::Return(_)
            ) =>
            {
                Self::Value
            }
            _ if scalar || packed.is_none() && input.items == Items::Consumed => Self::Observe,
            _ => Self::Value,
        }
    }
}

// A single column can have several Lane sites, and a single site can
// contribute several type hints (list, element, element fields). Number
// each independently. These arrays survive linking, cloning and fusion.
#[derive(Debug)]
struct Operands {
    positions: layout::Site<Positions>,
    // Repeated caller coordinates can be projected independently if no
    // site exposes a receiver, consumes a draw or writes through a scope.
    independent_lengths: bool,
    has_lengths: bool,
    columns: Box<[Input]>,
    returns: Box<[(usize, usize)]>,
    indexed_return: Option<usize>,
    sites: Box<[Binding]>,
    // A closure's element fields are local operations. Their projected
    // item source is relevant only while executing a packed binding.
    packed_sites: Option<Box<[Binding]>>,
    packed: Box<[Option<Packed>]>,
    hints: shape::Plan,
}

#[derive(Debug)]
pub(super) struct Packed {
    pub read: PackedRead,
    pub site: layout::Site<crate::compiled::leaf::ProjectedItems>,
    pub native: layout::Site<crate::compiled::leaf::NativePlan>,
    pub mixed: Option<crate::compiled::leaf::MixedPlan>,
}

impl Packed {
    fn item_fields(&self) -> Option<&[Key]> {
        (self.read.access() == PackedAccess::Fields && !self.read.item_keys())
            .then(|| self.read.fields())
    }

    // Lane proves the receiver has no other consumer, even under a
    // different mask. Length reads can coexist with one point projection.
    fn indexed_projection(&self, fetch: Option<u32>, unnamed: usize) -> bool {
        let [path] = self.read.paths() else {
            return false;
        };
        // A sealed Fetch chain has one local Field site per key. Indexed
        // embeds the keys in the named read. Neither covers other row reads.
        let locals = if fetch == Some(path.site) {
            path.keys.len()
        } else {
            0
        };
        unnamed == locals
            && !path.element
            && self.item_fields().is_some()
            && path.keys.iter().all(|key| DotPath::plain(key))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RootRead {
    None,
    Fields,
    Scope,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RecordAccess {
    Columns,
    // A member decode or a nested object must see just the selected rows.
    Gather,
    // A local can hide a property, or several layers can contribute to it.
    Scope,
}

#[derive(Debug)]
pub(super) struct Positions {
    reads: layout::Reads,
    pub access: RecordAccess,
}

impl std::ops::Deref for Positions {
    type Target = layout::Reads;

    fn deref(&self) -> &Self::Target {
        &self.reads
    }
}

impl Positions {
    fn record(input: &Data<'_>, reads: &layout::Reads, columns: &[Input]) -> RecordAccess {
        use data::Read;
        let mut access = RecordAccess::Columns;
        let fields = &input.fields;
        let base = fields.root();
        // An explicit base makes '$' a real local. Even if every later
        // dollar read links to an output, this local can alias the base or
        // block a dotted insertion. Let Lane guard the selected scopes.
        if input.has_dollar_local() {
            return RecordAccess::Scope;
        }
        for (read, column) in reads.iter().zip(columns) {
            let slot = match read {
                Read::Whole
                    if column.record == RecordUse::View
                        && base.is_none()
                        && fields.record_layout() =>
                {
                    // Key queries inspect insertion ranks and presence.
                    // Keep the same selected record as other structural reads.
                    access = RecordAccess::Gather;
                    continue;
                }
                Read::Whole => return RecordAccess::Scope,
                Read::Missing => continue,
                Read::Field(slot) => *slot,
                Read::Member(slot, _) => {
                    access = RecordAccess::Gather;
                    if Some(*slot) == base {
                        if fields.last_slot("") != base
                            || fields.first_slot(data::head(&column.key)).is_some()
                        {
                            return RecordAccess::Scope;
                        }
                        continue;
                    }
                    *slot
                }
                Read::Record(parts) => {
                    if base.is_some()
                        || !data::overlaps(parts.iter().map(|(_, k)| k.as_ref()), true).is_empty()
                    {
                        return RecordAccess::Scope;
                    }
                    access = RecordAccess::Gather;
                    continue;
                }
            };
            let key = &fields[slot].0;
            // With an opaque base the other slots are scope locals, not
            // escaped record paths. An absent local reveals the base.
            if base.is_some()
                || fields.first_slot(key) != Some(slot)
                || fields.below(key)
                || fields.ancestor(key, true) != base
            {
                return RecordAccess::Scope;
            }
        }
        access
    }
}

// Table cells may consume a freshly installed '$' or observe a previous
// binding. A direct read can alias one Lane operand. A descendant, a
// whole root read or a mutable scope requires the real reference environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReferenceRead {
    Independent,
    Column(usize),
    Scope,
}

#[derive(Clone, Debug)]
pub(crate) struct Expression {
    lane: LaneProgram,
    operands: Arc<Operands>,
    time: Time,
    scope: Scope,
    chain: bool,
    check_receiver: bool,
    root: RootRead,
    unnamed: bool,
    empty_path: bool,
    scalar: bool,
    distinct_inputs: bool,
    projected: bool,
    reference: ReferenceRead,
}

impl From<LaneProgram> for Expression {
    fn from(lane: LaneProgram) -> Self {
        let lane = lane.with_record_roots();
        let p = lane.program();
        let time = if p.draws {
            Time::Draw
        } else if p.timeless() {
            Time::Timeless
        } else {
            Time::Clock
        };
        let scope = match (p.shared_writes, p.writes_env) {
            (true, true) => Scope::SharedLocal,
            (true, false) => Scope::Shared,
            (false, true) => Scope::Local,
            // Lane seals a program against its named sites in finish().
            // This is needs_rows for exactly the bindings we construct.
            _ if p.opaque() => Scope::Dynamic,
            _ if p.needs_scope() => Scope::Ordered,
            _ => Scope::Columns,
        };
        let root = if p.record_roots() {
            RootRead::Fields
        } else if (0..).map_while(|i| lane.effects(i)).any(|e| e.reads_root()) {
            RootRead::Scope
        } else {
            RootRead::None
        };
        let mut unnamed_sites = 0;
        // A linked prior result has no external read site. A table
        // reference can still supply the chain's initial dollar object.
        let mut reference = if p.record_roots()
            && p.output_count() > 1
            && (0..)
                .map_while(|i| lane.effects(i))
                .any(|e| e.reads_dollar())
        {
            ReferenceRead::Scope
        } else {
            ReferenceRead::Independent
        };
        let mut empty_path = false;
        let mut indices = HashMap::default();
        let mut columns = Vec::<Input>::new();
        let mut sites = Vec::with_capacity(p.site_keys.len());
        let scalar = p.scalar_outputs();
        let usage = Usage::inspect(p, !scalar);
        let chain = root == RootRead::None && p.column_chain();
        for (at, key) in p.read_sites().enumerate() {
            let Some(key) = key else {
                unnamed_sites += 1;
                sites.push(Binding::Row);
                continue;
            };
            if chain && (key == "$" || key.starts_with("$.")) {
                sites.push(Binding::Row);
                continue;
            }
            let use_site = usage.records.get(at).copied().unwrap_or(RecordUse::Value);
            let index = *indices
                .entry(key)
                .and_modify(|i: &mut usize| {
                    let input: &mut Input = &mut columns[*i];
                    input.record = input.record.include(use_site);
                    input.repeated = true;
                })
                .or_insert_with(|| {
                    empty_path |= key.is_empty();
                    if key.starts_with("$.") {
                        reference = ReferenceRead::Scope;
                    } else if key == "$" && reference == ReferenceRead::Independent {
                        reference = ReferenceRead::Column(columns.len());
                    }
                    // Only a closure or segmented fold can read item fields.
                    // Avoid Lane's per-source escape walk on wide scalar programs.
                    let items = if usage.items {
                        match p.source_items(key) {
                            Some(items) if !items.escapes && !items.fields.is_empty() => {
                                if items.loaded {
                                    Items::LoadedProjection
                                } else {
                                    Items::Projected
                                }
                            }
                            Some(items) if !items.escapes => Items::Consumed,
                            _ => Items::Escaping,
                        }
                    } else {
                        Items::Plain
                    };
                    columns.push(Input {
                        key: key.into(),
                        items,
                        length_only: true,
                        record: use_site,
                        exposure: Exposure::Observe,
                        loaded: false,
                        repeated: false,
                    });
                    columns.len() - 1
                });
            columns[index].length_only &= p.length_site(at);
            columns[index].loaded |= usage.loads.get(at) == Some(&true);
            sites.push(Binding::Column(index));
        }
        let mut returns: Vec<_> = columns
            .iter()
            .enumerate()
            .filter_map(|(slot, column)| {
                let RecordUse::Return(output) = column.record else {
                    return None;
                };
                Some((output, slot))
            })
            .collect();
        let packed = if usage.items || usage.subscript {
            p.packed_reads(&sites, columns.len(), |site| usage.export(site))
                .into_iter()
                .enumerate()
                .map(|(slot, proof)| {
                    proof.map(|read| {
                        if let PackedAccess::Forward(output) = read.access() {
                            if !matches!(columns[slot].record, RecordUse::Return(_)) {
                                returns.push((output, slot));
                            }
                        }
                        Packed {
                            mixed: crate::compiled::leaf::MixedPlan::link(&read),
                            read,
                            site: Default::default(),
                            native: Default::default(),
                        }
                    })
                })
                .collect::<Vec<_>>()
                .into_boxed_slice()
        } else {
            Box::default()
        };
        let projected = scope == Scope::Columns
            && root != RootRead::Scope
            && !columns.is_empty()
            && if usage.items {
                columns.iter().all(|c| c.items == Items::Projected)
            } else {
                !chain
                    && !empty_path
                    && matches!(&*packed, [Some(plan)]
                        if plan.indexed_projection(usage.fetch, unnamed_sites))
            };
        let mut packed_sites = None;
        for (slot, input) in columns.iter_mut().enumerate() {
            let plan = packed.get(slot).and_then(Option::as_ref);
            input.exposure = Exposure::link(input, scalar, plan);
            let Some(plan) = plan else { continue };
            for path in plan.read.paths().iter().filter(|path| path.element) {
                let bindings = packed_sites.get_or_insert_with(|| sites.clone().into_boxed_slice());
                bindings[path.site as usize] = Binding::Column(slot);
            }
        }
        // A field on a closure element has no standalone environment key.
        // Lane's element paths tie it to its named list, even alongside
        // ordinary scalar reads. Keep any unresolved receiver opaque.
        let mut unnamed = unnamed_sites != 0;
        if unnamed && scope == Scope::Columns {
            if let Some(bindings) = &packed_sites {
                unnamed = bindings.contains(&Binding::Row);
            }
        }
        // A second payload operand can expose the same receiver through
        // a different path. Pure offset reads cannot observe that identity.
        let mut indexed_return = None;
        if usage.subscript && !usage.items && scope == Scope::Columns {
            let mut payloads = columns.iter().enumerate().filter(|(_, c)| !c.length_only);
            if let (Some((slot, _)), None) = (payloads.next(), payloads.next()) {
                if let Some(output) = packed
                    .get(slot)
                    .and_then(Option::as_ref)
                    .and_then(|p| p.read.indexed_return())
                {
                    returns.push((output, slot));
                    indexed_return = Some(slot);
                }
            }
        }
        returns.sort_unstable_by_key(|pair| pair.0);
        let operands = Arc::new(Operands {
            positions: Default::default(),
            independent_lengths: scope == Scope::Columns
                && time != Time::Draw
                && !columns.is_empty()
                && columns.iter().all(|c| c.length_only),
            has_lengths: columns.iter().any(|c| c.length_only),
            columns: columns.into_boxed_slice(),
            returns: returns.into_boxed_slice(),
            indexed_return,
            sites: sites.into_boxed_slice(),
            packed_sites,
            hints: shape::Plan::link(&p.keys, &indices).with_mixed(&packed),
            packed,
        });
        let mut linked = Self {
            time,
            scope,
            distinct_inputs: false,
            chain,
            check_receiver: p.sites != 0 && !p.shared_writes && !p.writes_env,
            root,
            unnamed,
            empty_path,
            scalar,
            projected,
            reference: if scope != Scope::Columns || root == RootRead::Scope || empty_path {
                ReferenceRead::Scope
            } else {
                reference
            },
            operands,
            lane,
        };
        linked.distinct_inputs = linked.indexable() && linked.repeatable() && !linked.unnamed;
        linked
    }
}

// Only a column-bound expression can be assigned physical register inputs.
// Scope-free does not imply repeatable: a draw can bind columns in a table.
#[derive(Clone, Copy)]
pub(super) struct ColumnExpression<'a>(&'a Expression);

impl<'a> ColumnExpression<'a> {
    pub fn lane(self) -> &'a LaneProgram {
        &self.0.lane
    }

    pub fn reads(self) -> impl Iterator<Item = &'a str> {
        self.0.reads()
    }
}

impl Expression {
    pub(crate) fn lane(&self) -> &LaneProgram {
        &self.lane
    }

    pub(super) fn detached_outputs(&self) -> bool {
        (0..self.lane.program().output_count()).all(|i| self.lane.detached_output(i))
    }

    pub(crate) fn reads(&self) -> impl Iterator<Item = &str> {
        self.operands.columns.iter().map(|input| input.key.as_ref())
    }

    pub(super) fn key(&self, index: usize) -> &Key {
        &self.operands.columns[index].key
    }

    pub(super) fn positions(&self, input: &Data<'_>) -> layout::Bound<Positions> {
        self.operands.positions.bind(&input.fields, || {
            layout::count("Lane positions bound", self.operands.columns.len());
            let reads: layout::Reads = self.reads().map(|key| input.resolve(key)).collect();
            let access = if self.record_roots() {
                layout::count("root operand positions", self.operands.columns.len());
                Positions::record(input, &reads, &self.operands.columns)
            } else if !self.materialize()
                && reads.iter().any(|r| matches!(r, data::Read::Member(..)))
            {
                RecordAccess::Gather
            } else {
                RecordAccess::Columns
            };
            Positions { reads, access }
        })
    }

    pub(super) fn sites(&self) -> &[Binding] {
        &self.operands.sites
    }

    pub(super) fn packed_sites(&self) -> &[Binding] {
        self.operands
            .packed_sites
            .as_deref()
            .unwrap_or(self.sites())
    }

    pub(super) fn signature<'d>(
        &self,
        columns: &zen_expression::lane::Columns<'_>,
        kinds: &mut Signature,
        descriptor: impl Fn(usize) -> Option<ItemLayout<'d>>,
    ) {
        self.operands.hints.signature(columns, kinds, descriptor);
    }

    pub(crate) fn escaping_inputs(&self) -> impl Iterator<Item = &str> {
        self.operands
            .columns
            .iter()
            .filter(move |c| match c.items {
                // Only the policy member-order linker needs this stronger
                // distinction for an ordinary read (e.g. a null test).
                Items::Plain => self
                    .lane
                    .program()
                    .source_items(&c.key)
                    .is_none_or(|s| s.escapes),
                Items::Escaping => true,
                _ => false,
            })
            .map(|c| c.key.as_ref())
    }

    fn storage(&self, slot: usize, c: &Input) -> effects::Storage {
        use effects::Storage;
        if matches!(c.items, Items::Consumed | Items::LoadedProjection) {
            Storage::Borrowed
        } else if c.loaded {
            Storage::Shared
        } else if let Some(p) = self.packed(slot) {
            match p.read.access() {
                PackedAccess::Indexed | PackedAccess::Shared => Storage::Point,
                _ if !p.read.paths().is_empty() => Storage::Projected,
                _ => Storage::Borrowed,
            }
        } else {
            Storage::Borrowed
        }
    }

    pub(super) fn origins(&self) -> impl Iterator<Item = (&Key, effects::Storage)> {
        self.operands
            .columns
            .iter()
            .enumerate()
            .filter_map(move |(slot, c)| {
                use effects::Storage;
                let mut kind = self.storage(slot, c);
                // A filter can forward the entire item without reading
                // any member. A closure over a loaded list can return a
                // member even when the item shell itself is consumed.
                // Both can compete with another reader of that list.
                if kind == Storage::Borrowed
                    && !c.length_only
                    && matches!(
                        c.items,
                        Items::Escaping | Items::Projected | Items::LoadedProjection
                    )
                {
                    kind = Storage::Projected;
                }
                (self.projected || c.items != Items::Projected || kind == Storage::Projected)
                    .then_some((&c.key, kind))
            })
    }

    pub(super) fn containers(
        &self,
    ) -> impl Iterator<Item = (&Key, effects::Storage, Option<effects::Storage>)> {
        self.operands
            .columns
            .iter()
            .enumerate()
            .filter_map(move |(slot, c)| {
                let kind = self.storage(slot, c);
                if kind == effects::Storage::Borrowed {
                    return None;
                }
                let repeated = if !c.repeated
                    || self
                        .packed(slot)
                        .is_some_and(|p| matches!(p.read.access(), PackedAccess::Forward(_)))
                {
                    None
                } else if self.operands.indexed_return == Some(slot) {
                    Some(effects::Storage::Operand)
                } else {
                    Some(kind)
                };
                Some((&c.key, kind, repeated))
            })
    }

    pub(crate) fn path(&self) -> Option<&str> {
        self.lane.path()
    }

    pub(crate) fn root(&self) -> bool {
        self.root != RootRead::None
    }

    pub(crate) fn record_roots(&self) -> bool {
        self.root == RootRead::Fields
    }

    // Metadata observes all visible names, including injected history.
    // Only named field reads permit narrowing the enclosing record.
    pub(crate) fn record_fields_only(&self) -> bool {
        self.record_roots() && !self.empty_path
    }

    pub(crate) fn shared(&self) -> bool {
        matches!(self.scope, Scope::Shared | Scope::SharedLocal)
    }

    pub(super) fn check_receiver(&self) -> bool {
        self.check_receiver
    }

    pub(super) fn column_chain(&self, data: &Data<'_>) -> bool {
        self.chain
            && data.nulls.is_none()
            && match data.root() {
                Some(crate::compiled::leaf::Leaf::Object(_)) => data.fields.len() == 1,
                Some(_) => false,
                None => data.fields.record_layout() && data.fields.first_slot("$").is_none(),
            }
    }

    pub(super) fn mutable(&self) -> bool {
        matches!(
            self.scope,
            Scope::Local | Scope::Shared | Scope::SharedLocal
        )
    }

    pub(super) fn materialize(&self) -> bool {
        !matches!(self.scope, Scope::Columns | Scope::Ordered)
    }

    pub(super) fn draws(&self) -> bool {
        self.time == Time::Draw
    }

    // The clock is fixed within an activation. Diagnostics may inspect
    // skipped clock predicates but must never advance a stream or assign.
    pub(super) fn diagnostic(&self) -> bool {
        !self.mutable() && !self.draws()
    }

    pub(super) fn repeatable(&self) -> bool {
        self.time == Time::Timeless && !self.mutable()
    }

    pub(super) fn reference(&self) -> ReferenceRead {
        self.reference
    }

    // A standard '$' consumer constrains *when* a rule can be skipped.
    // It does not by itself invalidate the classification of a plain key.
    pub(super) fn indexable(&self) -> bool {
        self.scope == Scope::Columns && !self.draws() && !self.root() && !self.empty_path
    }

    pub(super) fn columns(&self) -> Option<ColumnExpression<'_>> {
        // Unnamed sites can be local operations (e.g. Field after Fetch).
        // Lane's scope proof accounts for those internal reads.
        (self.scope == Scope::Columns && !self.empty_path).then_some(ColumnExpression(self))
    }

    pub(super) fn projectable(&self) -> bool {
        // Lane seals column programs against all environment reads, including
        // those in closures. A local Field after Fetch has no site key, but
        // needs no additional caller fields. Writers lack that scope proof.
        !self.empty_path
            && self.root != RootRead::Scope
            && match self.scope {
                Scope::Columns => true,
                Scope::Local | Scope::SharedLocal => !self.unnamed,
                _ => false,
            }
    }

    pub(super) fn length_only(&self, column: usize) -> bool {
        self.operands.columns[column].length_only
    }

    pub(super) fn independent_lengths(&self) -> bool {
        self.operands.independent_lengths
    }

    pub(super) fn has_lengths(&self) -> bool {
        self.operands.has_lengths
    }

    // A non-monotone selection can repeat a caller. A primitive sibling
    // carries no shell or stream whose identity could change on a gather.
    pub(super) fn gather_lengths(&self, scalar: impl Fn(usize) -> bool) -> bool {
        self.independent_lengths()
            || self.has_lengths()
                && self.indexable()
                && self
                    .operands
                    .columns
                    .iter()
                    .enumerate()
                    .all(|(i, c)| c.length_only || scalar(i))
    }

    pub(super) fn member_use(&self, column: usize) -> data::MemberUse {
        if self.length_only(column) {
            data::MemberUse::Length
        } else {
            data::MemberUse::Value
        }
    }

    pub(super) fn indexed_return(&self) -> Option<usize> {
        self.operands.indexed_return
    }

    pub(super) fn exposure(&self, column: usize) -> Exposure {
        self.operands.columns[column].exposure
    }

    pub(super) fn record_use(&self, column: usize) -> RecordUse {
        self.operands.columns[column].record
    }

    pub(super) fn record_returns(&self) -> &[(usize, usize)] {
        &self.operands.returns
    }

    pub(super) fn packed(&self, column: usize) -> Option<&Packed> {
        self.operands.packed.get(column)?.as_ref()
    }

    // Lane's directory covers every occurrence of this input, including
    // masked fallbacks and nested closures. An export or a point load of
    // a whole item cannot substitute its directory for the receiver.
    pub(super) fn item_fields(&self, column: usize) -> Option<&[Key]> {
        if self.length_only(column) {
            return Some(&[]);
        }
        self.packed(column)?.item_fields()
    }

    // Check once on a kind-cache miss. Identical names alone do not
    // guarantee that a new lowering still consumes a dedicated result
    // or a computed subscript at that site.
    pub(super) fn compatible_records(&self, code: &Code) -> bool {
        if self.chain && !code.column_chain() {
            return false;
        }
        if self.operands.packed.is_empty()
            && self
                .operands
                .columns
                .iter()
                .all(|c| c.record == RecordUse::Value && !c.length_only)
        {
            return true;
        }
        let usage = Usage::inspect(code, false);
        if !self.operands.packed.is_empty() {
            let next = code.packed_reads(self.sites(), self.operands.columns.len(), |site| {
                usage.export(site)
            });
            if !self
                .operands
                .packed
                .iter()
                .map(|p| p.as_ref().map(|p| &p.read))
                .eq(next.iter().map(Option::as_ref))
            {
                return false;
            }
        }
        self.sites().iter().enumerate().all(|(site, binding)| {
            let Binding::Column(slot) = binding else {
                return true;
            };
            if self.length_only(*slot) && !code.length_site(site) {
                return false;
            }
            match (self.record_use(*slot), usage.records.get(site)) {
                (RecordUse::Value | RecordUse::WholeLookup, _)
                | (RecordUse::Lookup, Some(RecordUse::View)) => true,
                (required, Some(found)) => required == *found,
                _ => false,
            }
        })
    }

    // Only external columns participate in the key. Unnamed row reads
    // would require reconstructing and comparing the entire scope.
    pub(super) fn distinct_inputs(&self) -> bool {
        self.distinct_inputs
    }

    pub(super) fn scalar(&self) -> bool {
        self.scalar
    }

    pub(super) fn opaque_inputs(&self) -> bool {
        // Knowing which fields to bind does not identify the receiver of
        // a dynamic lookup for alias tracking.
        self.root() && !self.record_fields_only() || self.unnamed
    }

    // An item can be consumed without a packed lowering, for example
    // through a closure over a separately loaded list. Keep the original
    // per-operand Lane escape proof in that case.
    pub(super) fn consumes_items(&self, slot: usize) -> bool {
        matches!(
            self.operands.columns[slot].items,
            Items::Consumed | Items::Projected | Items::LoadedProjection
        ) || self.item_fields(slot).is_some()
    }

    pub(super) fn projected_items(&self) -> bool {
        self.projected
    }

    // Policy knows which destinations may later receive descendant writes.
    // An indexed field can expose its result, never its containing item.
    pub(crate) fn exposures(
        &self,
        destination_aliases: bool,
    ) -> impl Iterator<Item = (&str, bool)> {
        let expose = self.shared() || !self.scalar && (destination_aliases || !self.projected);
        self.operands.columns.iter().map(move |input| {
            (
                input.key.as_ref(),
                expose && input.items != Items::Projected,
            )
        })
    }
}

#[derive(Default)]
struct Usage {
    loads: Vec<bool>,
    records: Vec<RecordUse>,
    fetch: Option<u32>,
    subscript: bool,
    items: bool,
}

impl Usage {
    fn export(&self, site: u32) -> Option<usize> {
        match self.records.get(site as usize)? {
            RecordUse::Return(output) => Some(*output),
            _ => None,
        }
    }

    fn inspect(p: &Code, track_loads: bool) -> Self {
        let mut usage = Self::default();
        p.borrowed_results(|site, out| {
            if usage.records.is_empty() {
                usage.records.resize(p.site_keys.len(), RecordUse::Value);
            }
            usage.records[site as usize] = RecordUse::Return(out);
        });
        // Closure bodies share their parent's site numbers.
        let mut pending: smallvec::SmallVec<[&Code; 4]> = smallvec::smallvec![p];
        while let Some(body) = pending.pop() {
            for step in &body.steps {
                if let Some(site) = body.record_site(&step.op) {
                    if usage.records.is_empty() {
                        usage.records.resize(p.site_keys.len(), RecordUse::Value);
                    }
                    if let Some(slot) = usage.records.get_mut(site as usize) {
                        if *slot != RecordUse::Lookup {
                            *slot = RecordUse::View;
                        }
                    }
                }
                if let Lane::Fetch {
                    source: Some(site),
                    projection,
                    ..
                } = &step.op
                {
                    if matches!(projection, Some(FetchProjection::Field(_))) {
                        usage.fetch = Some(*site);
                    }
                    if !matches!(projection, Some(FetchProjection::NullTest)) {
                        if let Some(slot) = usage.records.get_mut(*site as usize) {
                            if *slot == RecordUse::View {
                                *slot = RecordUse::Lookup;
                            }
                        }
                    }
                }
                match &step.op {
                    Lane::Env { site, .. } | Lane::Path { site, .. } if track_loads => {
                        if usage.loads.is_empty() {
                            usage.loads.resize(p.site_keys.len(), false);
                        }
                        if let Some(loaded) = usage.loads.get_mut(*site as usize) {
                            *loaded = true;
                        }
                    }
                    Lane::IndexSource { .. } | Lane::Indexed { .. } => usage.subscript = true,
                    Lane::Closure(c) => {
                        usage.items = true;
                        pending.push(&c.body);
                    }
                    Lane::Fold(_) => usage.items = true,
                    _ => {}
                }
            }
        }
        usage
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zen_expression::lane::Binding::{Column, Row};

    #[test]
    fn indexed_projection_requires_one_field_path_and_no_receiver_use() {
        let expr = |source| Expression::from(LaneProgram::standard(source).unwrap());
        for source in ["xs[0].v ?? 0", "xs[len(xs) - 1].v"] {
            let read = expr(source);
            assert!(read.projected_items(), "{source}");
            assert_eq!(read.exposures(false).next(), Some(("xs", false)));
            assert_eq!(read.exposures(true).next(), Some(("xs", true)));
        }
        for source in [
            "xs[0]",
            "xs[0].v ?? xs",
            "xs[0].v ?? xs[1]",
            "xs[0].v ?? xs[1].v",
            "xs[0].v ?? $root",
            "xs[0].v ?? $root['literal.key']",
            "xs[0]['literal.key']",
            "xs[which].v",
        ] {
            assert!(!expr(source).projected_items(), "{source}");
        }
    }

    #[test]
    fn local_field_reads_preserve_projection_without_proving_receiver_identity() {
        let expr = |source| Expression::from(LaneProgram::standard(source).unwrap());
        let lookup = expr("catalog[which].x");
        assert!(lookup.sites().contains(&Row));
        assert!(lookup.projectable());
        assert!(lookup.opaque_inputs());
        let mut reads = lookup.reads().collect::<Vec<_>>();
        reads.sort_unstable();
        assert_eq!(reads, ["catalog", "which"]);
        assert!(expr("$root.catalog").projectable());
        assert!(!expr("$root[which].x").projectable());
        let keys = expr("keys($root)");
        assert!(keys.record_roots() && !keys.record_fields_only());
        assert!(keys.opaque_inputs() && !keys.projectable() && keys.columns().is_none());
    }

    #[test]
    fn named_item_fields_do_not_hide_the_origins_of_sibling_reads() {
        let expr = |source| Expression::from(LaneProgram::standard(source).unwrap());
        let mixed = expr("{many: map(cart.picks as p, p.price), one: cart.primary.price}");
        assert!(mixed.sites().contains(&Row));
        assert!(!mixed.opaque_inputs());
        let mut origins = mixed
            .origins()
            .map(|(key, _)| key.as_ref())
            .collect::<Vec<_>>();
        origins.sort_unstable();
        assert_eq!(origins, ["cart.picks", "cart.primary.price"]);
        let dynamic = expr("{many: map(cart.picks as p, p.price), one: catalog[which].x}");
        assert!(dynamic.opaque_inputs());
    }

    #[test]
    fn sites_keep_instruction_order_but_registers_resolve_each_key_once() {
        let expression =
            Expression::from(LaneProgram::standard("len(xs) + n + len(xs ?? [])").unwrap());
        assert_eq!(expression.sites(), &[Column(0), Column(1), Column(0)]);
        assert!(expression.length_only(0));
        assert!(!expression.length_only(1));
        let mut keys = Vec::new();
        let args = registers::Arguments::link(expression.columns().unwrap(), |key| {
            keys.push(key.to_owned());
            registers::Reg(keys.len())
        });
        assert_eq!(keys, ["xs", "n"]);
        assert_eq!(args.columns(), &[registers::Reg(1), registers::Reg(2)]);
        let cloned = expression.clone();
        assert!(Arc::ptr_eq(&expression.operands, &cloned.operands));

        let mixed = Expression::from(
            LaneProgram::compile_many(&[("n", "len(xs)"), ("list", "xs")], false).unwrap(),
        );
        assert_eq!(mixed.reads().collect::<Vec<_>>(), ["xs"]);
        assert!(!mixed.length_only(0));
        let nested = Expression::from(LaneProgram::standard("map(items, #.v + len(xs))").unwrap());
        assert!(nested.sites().contains(&Row));
        assert_eq!(nested.reads().collect::<Vec<_>>(), ["items", "xs"]);
        assert!(nested.length_only(1));
        let both =
            Expression::from(LaneProgram::standard("map(items, #.v + len(xs) + xs[0])").unwrap());
        assert_eq!(both.reads().collect::<Vec<_>>(), ["items", "xs"]);
        assert!(!both.length_only(1));
    }
}
