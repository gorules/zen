//! A public graph or a child with its own schema sees source-text dates
//! as strings. Resolve dynamic member positions once per physical input.
//! Validity, dictionary hits and changed rows belong to this visit only.
use super::occurrence::{Path as OccurrencePath, Projection};
use super::views::Locations;
use super::{Bits, Dated, Dating, Input, Leaf, List, ListMask, Occurrences, Records, Store};
use crate::compiled::census::Census;
use crate::compiled::core::list::{Layout, Positions};
use crate::compiled::host::input::dates::DeclaredDates;
use crate::compiled::runtime::{NativeRecord, Object};
use crate::compiled::shred::Normalizer;
use ahash::HashMap;
use smallvec::SmallVec;
use std::cell::OnceCell;
use std::rc::Rc;
use zen_expression::lane::{Column, Dictionary, Values};
use zen_expression::Variable;

// Lists and dictionaries have exactly one child, so their selectors need
// no allocated plan. A struct needs only the members that can lead to Any
// and any later occurrences of those names, which can shadow them.
#[derive(Debug)]
pub(super) enum Sources {
    Fixed,
    // An otherwise static struct needs no allocation. A lazy entity
    // declaration can still request the same projection more than once.
    StaticRecord(OnceCell<Box<NativeRecord>>),
    Cells,
    Members(Rc<Members>),
}

#[derive(Debug, Default)]
pub(super) struct Members {
    groups: Vec<SmallVec<[(usize, Sources); 1]>>,
    // Physical ordinals, including every declaration of a repeated
    // name. This index stays empty for flat records.
    nested: SmallVec<[(usize, Rc<Members>); 1]>,
    extent: usize,
    record: OnceCell<Box<NativeRecord>>,
}

impl Sources {
    fn bind(mut column: Column<'_>) -> Self {
        loop {
            match column.values {
                Values::List { child, .. } | Values::Dict { values: child, .. } => {
                    column = child.column();
                }
                Values::Struct { fields, .. } => {
                    return Self::members(fields);
                }
                Values::Any(_) => return Self::Cells,
                _ => return Self::Fixed,
            }
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn members(fields: &[(&str, Column<'_>)]) -> Self {
        let mut members = Members::default();
        let mut slots: Option<HashMap<&str, usize>> = None;
        for (slot, &(name, field)) in fields.iter().enumerate() {
            let source = Self::bind(field);
            if let Self::Members(child) = &source {
                members.nested.push((slot, child.clone()));
            }
            let group = if source.dynamic() {
                members.extent = members.extent.max(source.extent(field));
                *slots
                    .get_or_insert_with(Default::default)
                    .entry(name)
                    .or_insert_with(|| {
                        let next = members.groups.len();
                        members.groups.push(SmallVec::new());
                        next
                    })
            } else if let Some(&group) = slots.as_ref().and_then(|slots| slots.get(name)) {
                group
            } else {
                continue;
            };
            members.groups[group].push((slot, source));
        }
        Census::domain("date member positions bound", fields.len(), 0);
        if members.groups.is_empty() {
            return Self::StaticRecord(OnceCell::new());
        }
        Self::Members(Rc::new(members))
    }

    fn dynamic(&self) -> bool {
        matches!(self, Self::Cells | Self::Members(_))
    }

    // Struct.len is not a bound on its member coordinates. Lane still
    // decodes those beyond len. Empty/short lists and absent codes, in
    // contrast, cannot reach more cells beyond their physical offsets.
    fn extent(&self, column: Column<'_>) -> usize {
        match (self, column.values) {
            (Self::Members(members), Values::Struct { .. }) => members.extent,
            _ => column.len(),
        }
    }
}

fn record<'s>(plan: &'s OnceCell<Box<NativeRecord>>, column: Column<'_>) -> &'s NativeRecord {
    plan.get_or_init(|| {
        Census::domain("date receiver plans bound", 1, 0);
        NativeRecord::link(column)
    })
}

impl Input<'_> {
    fn sources(&self) -> &Sources {
        self.dates.get_or_init(|| Sources::bind(self.column))
    }

    // The parent probe has already descended through these exact raw
    // columns. Projecting a dictionary changes the logical coordinates,
    // never the field ordinals in its target. Share only the plan. Each
    // input still owns its receivers, codes and validity.
    pub(super) fn share_dates(&self, slot: usize, child: &Input<'_>) {
        let Some(source) = self.dates.get() else {
            return;
        };
        if child.dates.get().is_some() {
            return;
        }
        if let Sources::Members(members) = source {
            let nested = &members.nested;
            if let Ok(index) = nested.binary_search_by_key(&slot, |(at, _)| *at) {
                let _ = child.dates.set(Sources::Members(nested[index].1.clone()));
                return;
            }
        }
        // Input::structural_member admits only lists and records. A
        // list might end in Any. A record absent from the nested index
        // has already been proved free of dynamic members.
        if child.column.items().is_none() {
            let _ = child.dates.set(Sources::StaticRecord(OnceCell::new()));
        }
    }
}

impl<'a> Leaf<'a> {
    // Also used by receiver identity. An opaque descriptor may hold
    // handles even when none of its selected cells holds a date.
    pub(crate) fn dynamic_storage(&self) -> bool {
        self.storage::<false>()
    }

    // Cached slot directories outlive a Lane issue. A list can acquire
    // its first mutable shell later, even below another item domain.
    pub(crate) fn receiver_storage(&self) -> bool {
        self.storage::<true>()
    }

    fn storage<const FUTURE: bool>(&self) -> bool {
        match self {
            Self::Input(i) => match i.column.values {
                Values::Any(_) => true,
                Values::Struct { .. } | Values::List { .. } | Values::Dict { .. } => {
                    i.sources().dynamic()
                }
                _ => false,
            },
            Self::Any(_) | Self::Dated(_) => true,
            Self::Typed(array) => Sources::bind(array.column()).dynamic(),
            Self::Joined(_) => false,
            Self::Masked(m) => m.inner.storage::<FUTURE>(),
            Self::Picked(p) => {
                p.source.storage::<FUTURE>() || !FUTURE && p.occurrences.active() == Some(true)
            }
            Self::Scattered(s) => s.inner.storage::<FUTURE>(),
            Self::Stitched(s) => {
                s.sources.iter().any(Self::storage::<FUTURE>)
                    || !FUTURE && s.occurrences.active() == Some(true)
            }
            Self::Object(o) if FUTURE => !o.receiver_slots().is_empty(),
            Self::Object(o) => o.fields().any(|(_, field)| field.dynamic_storage()),
            Self::List(list) => FUTURE || list.has_lent_cells() || list.child.dynamic_storage(),
            Self::Records(r) if FUTURE => !r.dynamic_fields().is_empty(),
            Self::Records(r) => r.fields.iter().any(|(_, field, _)| field.dynamic_storage()),
        }
    }

    pub(crate) fn source_dates(&self, operation: &'static str) -> Option<Self> {
        if !self.dynamic_storage() {
            return None;
        }
        let mut scan = Scan::default();
        let result = scan.map(self, &Rows::All(self.len()));
        for (name, count) in [
            ("date source cells inspected", scan.cells),
            ("date dictionary hits", scan.hits),
            ("child date rows inspected", scan.selected),
            (operation, scan.changed),
        ] {
            if count != 0 {
                Census::domain(name, count, 0);
            }
        }
        result
    }
}

// A packed child owns a different coordinate system. Follow only the
// enclosing live spans, then the item nulls and the member presence. A
// shared payload may have additional, unrelated rows on either side.
enum Rows<'s> {
    All(usize),
    Masked(&'s Self, &'s [u64]),
    Items {
        outer: &'s Self,
        parents: &'s ListMask,
        offsets: &'s [i32],
        nulls: Option<&'s [u64]>,
    },
}

impl Rows<'_> {
    fn item_domain(&self) -> bool {
        match self {
            Self::All(_) => false,
            Self::Masked(outer, _) => outer.item_domain(),
            Self::Items { .. } => true,
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::All(n) => *n,
            Self::Masked(outer, _) => outer.len(),
            Self::Items { offsets, .. } => offsets.last().copied().unwrap_or(0).max(0) as usize,
        }
    }

    fn visit(&self, emit: &mut dyn FnMut(usize)) {
        match self {
            Self::All(n) => (0..*n).for_each(emit),
            Self::Masked(outer, mask) => match outer {
                Self::All(n) => Bits::rows(mask).take_while(|i| i < n).for_each(emit),
                _ => outer.visit(&mut |i| {
                    if Bits::get(mask, i) {
                        emit(i);
                    }
                }),
            },
            Self::Items {
                outer,
                parents,
                offsets,
                nulls,
            } => outer.visit(&mut |row| {
                if !Bits::get(parents.spans(), row) || !Bits::get(parents.presence(), row) {
                    return;
                }
                let Some(&[start, end]) = offsets.get(row..=row + 1) else {
                    return;
                };
                let (Ok(start), Ok(end)) = (usize::try_from(start), usize::try_from(end)) else {
                    return;
                };
                for item in start..end {
                    if !nulls.is_some_and(|bits| Bits::get(bits, item)) {
                        emit(item);
                    }
                }
            }),
        }
    }
}

// Memoize field positions, never a decoded value. Repeated codes can name a
// long list of records, but their reconstructed receivers must stay distinct.
// Dictionary addresses are used only while all sources are live in map().
#[derive(Clone, Copy, Hash, PartialEq, Eq)]
enum Code {
    Cells(*const Variable, usize, usize),
    Column(*const (), usize),
}

// Only hits allocate member paths. Ordinals refer to the same merged
// layout as the projected object, even when the winning declaration
// differs per row. A native list keeps the full logical span, including
// any tail beyond the last possible dynamic cell.
#[derive(Clone)]
enum Hit {
    Cell,
    // Only an already exposed plain array can supply a live payload.
    // It belongs to a selection and never enters the dictionary memo.
    Live(Rc<std::cell::RefCell<Vec<Variable>>>),
    Member(usize),
    Record(Rc<[(usize, Hit)]>),
    Items(Rc<Span>),
}

struct Span {
    start: usize,
    end: usize,
    hits: Vec<(usize, Hit)>,
}

fn rebased<'s>(spans: &'s [Rc<Span>], ends: &'s [i32]) -> impl Iterator<Item = (usize, Hit)> + 's {
    spans.iter().enumerate().flat_map(move |(row, span)| {
        let start = ends[row] as usize;
        span.hits
            .iter()
            .map(move |(at, hit)| (start + (*at - span.start), hit.clone()))
    })
}

impl Hit {
    fn items(
        (start, end): (usize, usize),
        mut items: impl Iterator<Item = (usize, Hit)>,
    ) -> Option<Self> {
        let first = items.next()?;
        Some(Self::Items(Rc::new(Span {
            start,
            end,
            hits: std::iter::once(first).chain(items).collect(),
        })))
    }

    fn fields(mut fields: impl Iterator<Item = (usize, Hit)>) -> Option<Self> {
        let first = fields.next()?;
        let mut fields = fields.peekable();
        if matches!(first.1, Self::Cell) && fields.peek().is_none() {
            return Some(Self::Member(first.0));
        }
        Some(Self::Record(std::iter::once(first).chain(fields).collect()))
    }

    fn group(&self, row: usize, fields: &mut HashMap<usize, Vec<(usize, Hit)>>) {
        match self {
            Self::Member(slot) => fields.entry(*slot).or_default().push((row, Self::Cell)),
            Self::Record(members) => {
                for (slot, hit) in members.iter() {
                    fields.entry(*slot).or_default().push((row, hit.clone()));
                }
            }
            _ => unreachable!("record member hits"),
        }
    }
}

// Group only changed occurrences. A repeated source row gets a distinct
// output coordinate and conversion. Untouched fields retain their original
// descriptors and the same selection as the other members of this version.
#[derive(Default)]
struct Changes<'a> {
    cells: Vec<(usize, Variable)>,
    parents: Option<Box<Parents<'a>>>,
}

#[derive(Default)]
struct Parents<'a> {
    slots: HashMap<(*const Leaf<'a>, *const Leaf<'a>), usize>,
    pieces: Vec<Piece<'a>>,
    count: usize,
    declared: usize,
}

enum Piece<'a> {
    Record(Record<'a>),
    Lists(Lists<'a>),
}

struct Lists<'a> {
    source: Leaf<'a>,
    spans: Vec<Rc<Span>>,
    outputs: Vec<usize>,
    items: usize,
}

struct Record<'a> {
    source: Leaf<'a>,
    declaration: Option<Rc<dyn Dating>>,
    rows: Vec<usize>,
    outputs: Vec<usize>,
    occurrences: Projection,
    fields: HashMap<usize, Vec<(usize, Hit)>>,
}

// A pending entity can be projected through an arbitrary choice of
// receivers. A missing code is a present null, not an empty record.
fn pending<'s, 'a>(
    date: &'s Dated<'a>,
    row: usize,
) -> Option<(&'s Leaf<'a>, usize, &'s Rc<dyn Dating>)> {
    let declaration = date.pending_record()?;
    let (source, at) = date.raw().origin(row)?;
    match source {
        Leaf::Object(_) => {}
        Leaf::Input(input) => {
            let (column, _) = super::access::resolve(input.column, at)?;
            if !matches!(column.values, Values::Struct { .. }) {
                return None;
            }
        }
        _ => return None,
    }
    Some((source, at, declaration))
}

impl<'a> Changes<'a> {
    fn push(&mut self, leaf: &Leaf<'a>, row: usize, hit: Hit) {
        self.push_at(leaf, row, row, hit);
    }

    fn push_at(&mut self, leaf: &Leaf<'a>, row: usize, output: usize, hit: Hit) {
        if let Hit::Live(value) = hit {
            self.cells
                .push((output, Normalizer::original(Variable::Array(value))));
            return;
        }
        let (base, at) = leaf.origin(row).expect("present date receiver");
        let declared = match base {
            Leaf::Dated(date) => pending(date, at),
            _ => None,
        };
        if declared.is_none() && matches!(hit, Hit::Cell) {
            self.cells
                .push((output, Normalizer::original(base.materialize(at))));
            return;
        }
        let (source, at) = declared.map_or((base, at), |(source, at, _)| (source, at));
        let parents = self.parents.get_or_insert_with(Default::default);
        parents.count += 1;
        let key = (std::ptr::from_ref(base), std::ptr::from_ref(source));
        let pieces = &mut parents.pieces;
        if let Hit::Items(span) = hit {
            // Repeating a valid span may exceed the compact offset type.
            // Start another directory rather than narrowing the sum or
            // decoding the repeated row.
            let width = span.end - span.start;
            let slot = parents.slots.entry(key).or_insert(pieces.len());
            if !matches!(pieces.get(*slot), Some(Piece::Lists(part))
                if width <= i32::MAX as usize - part.items)
            {
                *slot = pieces.len();
                pieces.push(Piece::Lists(Lists {
                    source: source.clone(),
                    spans: Vec::new(),
                    outputs: Vec::new(),
                    items: 0,
                }));
            }
            let Piece::Lists(part) = &mut pieces[*slot] else {
                unreachable!("list projection")
            };
            part.items += width;
            part.spans.push(span);
            part.outputs.push(output);
            return;
        }
        let index = *parents.slots.entry(key).or_insert_with(|| {
            pieces.push(Piece::Record(Record {
                source: source.clone(),
                declaration: declared.map(|(_, _, declaration)| declaration.clone()),
                rows: Vec::new(),
                outputs: Vec::new(),
                occurrences: Projection::default(),
                fields: HashMap::default(),
            }));
            pieces.len() - 1
        });
        let Piece::Record(part) = &mut pieces[index] else {
            unreachable!("record projection")
        };
        let local = part.rows.len();
        part.occurrences
            .retain(local, OccurrencePath::of(leaf, row));
        part.rows.push(at);
        part.outputs.push(output);
        if matches!(hit, Hit::Cell) {
            parents.declared += 1;
        } else {
            hit.group(local, &mut part.fields);
        }
    }

    fn len(&self) -> usize {
        self.cells.len() + self.parents.as_ref().map_or(0, |parents| parents.count)
    }

    // Direct packed fields scan in their own logical coordinates. Only
    // after the scan do we know whether sparse storage is worthwhile.
    // Merge the destinations of the changed pieces without touching the
    // payloads again. Their source rows and occurrence paths stay intact.
    fn compact(&mut self) -> Option<Vec<usize>> {
        let mut slots = Vec::with_capacity(self.len());
        slots.extend(self.cells.iter_mut().map(|(row, _)| row));
        if let Some(parents) = &mut self.parents {
            for piece in &mut parents.pieces {
                let outputs = match piece {
                    Piece::Record(part) => &mut part.outputs,
                    Piece::Lists(part) => &mut part.outputs,
                };
                slots.extend(outputs.iter_mut());
            }
        }
        slots.sort_unstable();
        if slots.windows(2).any(|pair| pair[0] == pair[1]) {
            // A malformed overlapping span needs the general last-write
            // rule. Only replace destinations once uniqueness is proven.
            return None;
        }
        Some(
            slots
                .into_iter()
                .enumerate()
                .map(|(local, row)| std::mem::replace(row, local))
                .collect(),
        )
    }
}

#[derive(Default)]
struct Scan {
    cells: usize,
    selected: usize,
    changed: usize,
    hits: usize,
    first: Option<(Code, Option<Hit>)>,
    codes: Option<HashMap<Code, Option<Hit>>>,
}

impl Scan {
    fn dated(&mut self, value: &Variable) -> bool {
        self.cells += 1;
        DeclaredDates::dated(value)
    }

    fn dictionary(&mut self, values: Dictionary<'_>, row: usize, source: &Sources) -> Option<Hit> {
        let key = match values {
            Dictionary::Any(cells) => Code::Cells(cells.as_ptr(), cells.len(), row),
            Dictionary::Column(column) => Code::Column(std::ptr::from_ref(column).cast(), row),
            _ => return None,
        };
        if let Some((first, hit)) = &self.first {
            if *first == key {
                self.hits += 1;
                return hit.clone();
            }
            if let Some(hit) = self.codes.as_ref().and_then(|codes| codes.get(&key)) {
                self.hits += 1;
                return hit.clone();
            }
        }
        let hit = self.native(values.column(), row, source);
        if self.first.is_none() {
            self.first = Some((key, hit.clone()));
        } else {
            self.codes
                .get_or_insert_with(Default::default)
                .insert(key, hit.clone());
        }
        hit
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn native(&mut self, column: Column<'_>, row: usize, source: &Sources) -> Option<Hit> {
        if !source.dynamic() || !column.valid(row) {
            return None;
        }
        match column.values {
            Values::Any(values) => self.dated(values.get(row)?).then_some(Hit::Cell),
            Values::Dict { values, .. } => column
                .code(row)
                .and_then(|code| self.dictionary(values, code, source)),
            Values::List { child, .. } => {
                let span @ (start, end) = column.list_range(row)?;
                let child = child.column();
                let end = end.min(source.extent(child));
                if let Column {
                    values: Values::Any(values),
                    validity: None,
                } = child
                {
                    let items = values.get(start..end)?;
                    return Hit::items(
                        span,
                        items
                            .iter()
                            .enumerate()
                            .filter_map(|(i, v)| self.dated(v).then_some((start + i, Hit::Cell))),
                    );
                }
                Hit::items(
                    span,
                    (start..end).filter_map(|item| Some((item, self.native(child, item, source)?))),
                )
            }
            Values::Struct { fields, .. } => {
                let Sources::Members(members) = source else {
                    unreachable!("bound native struct")
                };
                Hit::fields(members.groups.iter().filter_map(|group| {
                    // A present null also shadows an earlier occurrence.
                    let (slot, path) = group
                        .iter()
                        .rev()
                        .find(|(slot, _)| fields[*slot].1.valid(row))?;
                    let hit = self.native(fields[*slot].1, row, path)?;
                    Some((record(&members.record, column).position(*slot), hit))
                }))
            }
            _ => None,
        }
    }

    // Selection coordinates may repeat or arrive in any order. Probe
    // origins without asking a view for its dense backing column.
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn selected(
        &mut self,
        leaf: &Leaf<'_>,
        row: usize,
        parent: Option<&OccurrencePath>,
    ) -> Option<Hit> {
        let mut path = None;
        let (base, at) = if leaf.plain_lists() {
            path.get_or_insert_with(|| parent.cloned().unwrap_or_default())
                .extend(leaf, row)?
        } else {
            leaf.origin(row)?
        };
        match base {
            Leaf::Any(values) => self.dated(values.get(at)?).then_some(Hit::Cell),
            Leaf::Joined(_) => None,
            Leaf::Input(input) => self.native(input.column, at, input.sources()),
            Leaf::Typed(array) => {
                let column = array.column();
                self.native(column, at, &Sources::bind(column))
            }
            Leaf::Object(o) => Hit::fields(o.receiver_slots().iter().filter_map(|&slot| {
                Some((slot, self.selected(o.field_at(slot), at, path.as_ref())?))
            })),
            Leaf::List(list) => {
                if !Bits::get(list.parents.presence(), at) {
                    return None;
                }
                // Once lent, a plain array may have been reordered or
                // edited without changing length. Its occurrence owns the
                // payload, so the original ordinals are no longer a proof.
                if let Some(Variable::Array(items)) = path.as_ref()?.lent(list, at) {
                    return (self.dated(&Variable::Array(items.clone()))
                        || list.child.has_dating())
                    .then_some(Hit::Live(items));
                }
                let span @ (start, end) = list.range(at)?;
                Hit::items(
                    span,
                    (start..end)
                        .filter_map(|item| Some((item, self.selected(&list.child, item, None)?))),
                )
            }
            Leaf::Records(records) => {
                if !Bits::get(records.presence(), at) {
                    return None;
                }
                let fields = records.dynamic_fields();
                if fields.is_empty() {
                    return None;
                }
                let span @ (start, end) = records.range(at)?;
                Hit::items(
                    span,
                    (start..end).filter_map(|item| {
                        if records.nulled.as_ref().is_some_and(|n| Bits::get(n, item)) {
                            return None;
                        }
                        let hit = Hit::fields(fields.iter().filter_map(|&slot| {
                            let (_, field, present) = &records.fields[slot];
                            if !Bits::get(present, item) {
                                return None;
                            }
                            Some((slot, self.selected(field, item, None)?))
                        }))?;
                        Some((item, hit))
                    }),
                )
            }
            // Retire only the selected declarations, including a present
            // null. The actual conversion must run once, in materialize().
            Leaf::Dated(dated) => dated.raw().present_at(at).then_some(Hit::Cell),
            _ => unreachable!("origin peels selections"),
        }
    }

    fn records<'a>(&mut self, records: &Records<'a>, rows: &Rows<'_>) -> Option<Leaf<'a>> {
        let items = Rows::Items {
            outer: rows,
            parents: &records.parents,
            offsets: records.offsets(),
            nulls: records.nulled.as_deref(),
        };
        let mapped = records.map_fields(|field, present| {
            self.map(&field, &Rows::Masked(&items, present))
                .unwrap_or(field)
        })?;
        Some(Leaf::Records(Rc::new(mapped)))
    }

    // All selected, present declarations already have replacements.
    // A dense gather can open even an unused piece of a stitch. Retire
    // its declarations using the same structural mapping with no live
    // rows, preserving clean siblings, coordinates and their identities.
    fn retire_sources<'a>(&mut self, leaf: &Leaf<'a>) -> Leaf<'a> {
        let mut retire = |source: &Leaf<'a>| {
            let all = Rows::All(source.len());
            self.map(source, &Rows::Masked(&all, &[]))
                .unwrap_or_else(|| source.clone())
        };
        match leaf {
            Leaf::Picked(p) => retire(&p.source).select_as(&p.positions, &p.occurrences),
            Leaf::List(_) => retire(leaf),
            Leaf::Scattered(s) => Leaf::scattered(retire(&s.inner), s.positions.clone(), s.rows),
            Leaf::Stitched(s) => Leaf::routed(
                s.sources.iter().map(retire).collect(),
                s.located.clone(),
                s.occurrences.clone(),
            ),
            _ => unreachable!("mixed declaration view"),
        }
    }

    fn map<'a>(&mut self, leaf: &Leaf<'a>, rows: &Rows<'_>) -> Option<Leaf<'a>> {
        match leaf {
            Leaf::Masked(m) => {
                let next = self.map(&m.inner, &Rows::Masked(rows, &m.mask))?;
                return Some(Leaf::masked(next, &m.mask));
            }
            Leaf::List(list)
                if !list.has_lent_cells()
                    || matches!(rows, Rows::Masked(_, mask) if mask.is_empty()) =>
            {
                let items = Rows::Items {
                    outer: rows,
                    parents: &list.parents,
                    offsets: &list.offsets,
                    nulls: None,
                };
                let child = self.map(&list.child, &items)?;
                return Some(List::packed(
                    child,
                    list.offsets.clone(),
                    list.parents.clone(),
                ));
            }
            Leaf::Records(records) => return self.records(records, rows),
            Leaf::Joined(_) => return None,
            Leaf::Object(object) => {
                return object.map_fields(|field| self.map(&field, rows).unwrap_or(field));
            }
            Leaf::Stitched(parts) if parts.record_rows.is_some() => {
                // A date on a live sibling must not reconstruct the
                // record's lists just because another row is null.
                let live = parts.record_rows.as_ref()?;
                let record = self.map(&parts.sources[0], &Rows::Masked(rows, live))?;
                return Some(Leaf::nullable_record(record, live.clone()));
            }
            Leaf::Dated(date)
                if matches!(rows, Rows::All(_))
                    && date.pending_record().is_none()
                    && !date.raw().has_dating() =>
            {
                let dense = date.dense();
                return Some(self.map(dense, rows).unwrap_or_else(|| dense.clone()));
            }
            Leaf::Scattered(part) if matches!(rows, Rows::All(_)) => {
                let inner = self.map(&part.inner, &Rows::All(part.positions.len()))?;
                return Some(Leaf::scattered(inner, part.positions.clone(), part.rows));
            }
            Leaf::Picked(pick) => {
                // Keep a uniform record selection columnar. Its ordinary
                // gather cache owns independent member arrays. Rebase the
                // original members here and leave that cache untouched.
                // Wrapped and mixed selections follow selected() below.
                if let Leaf::Records(records) = &pick.source {
                    if let Some(selected) = records.select_with(&pick.positions, Leaf::rebase_items)
                    {
                        return self.records(&selected, rows);
                    }
                }
            }
            _ => {}
        }
        let typed;
        let cells = Sources::Cells;
        let direct = match leaf {
            Leaf::Input(input) => Some((input.column, input.sources())),
            Leaf::Any(values) => Some((Column::new(Values::Any(values)), &cells)),
            Leaf::Typed(array) => {
                let column = array.column();
                typed = Sources::bind(column);
                Some((column, &typed))
            }
            _ => None,
        };
        let mut changes = Changes::default();
        match direct {
            Some((_, source)) if !source.dynamic() => return None,
            Some((column, source)) => match column.values {
                Values::Any(values) => {
                    // No recursive descent, row reconstruction or index
                    // allocation on the common unmasked dynamic column.
                    if let (Rows::All(n), None) = (rows, column.validity) {
                        for (row, value) in values.iter().take(*n).enumerate() {
                            if self.dated(value) {
                                changes
                                    .cells
                                    .push((row, Normalizer::original(value.clone())));
                            }
                        }
                    } else {
                        rows.visit(&mut |row| {
                            if column.valid(row) && values.get(row).is_some_and(|v| self.dated(v)) {
                                changes
                                    .cells
                                    .push((row, Normalizer::original(values[row].clone())));
                            }
                        });
                    }
                }
                _ => rows.visit(&mut |row| {
                    if let Some(hit) = self.native(column, row, source) {
                        changes.push(leaf, row, hit);
                    }
                }),
            },
            None => {
                if !leaf.dynamic_storage() {
                    return None;
                }
                rows.visit(&mut |row| {
                    self.selected += 1;
                    if let Some(hit) = self.selected(leaf, row, None) {
                        changes.push(leaf, row, hit);
                    }
                });
            }
        }
        // Split declarations will count the actual converted members.
        let count = changes.len();
        self.changed += count - changes.parents.as_ref().map_or(0, |p| p.declared);
        // A mixed compact piece can need its own pair of coordinates
        // per change in addition to the retained item positions. Leave
        // dense domains on their direct route, with no extra index.
        if count != 0 && count <= rows.len() / 2 && rows.item_domain() {
            if let Some(positions) = changes.compact() {
                return Some(self.finish_items(leaf.clone(), rows.len(), positions, changes));
            }
        }
        self.apply(leaf, rows.len(), changes)
    }

    // No second date probe. A native dictionary may lend the same hit
    // path to several input descriptors, but never its mutable payload.
    fn lists<'a>(&mut self, part: Lists<'a>) -> (Vec<usize>, Leaf<'a>) {
        let Lists {
            source,
            spans,
            outputs,
            items,
        } = part;
        let mut layout = Layout::new(spans.len());
        let mut extent = 0;
        let mut count = 0;
        for span in &spans {
            // Grouping already split any overflow between occurrences.
            assert!(layout.push(Some((span.start, span.end))));
            extent = extent.max(span.end);
            count += span.hits.len();
        }
        Census::domain("date list items converted", count, 0);
        if let Leaf::Records(records) = &source {
            let (offsets, valid, pick) = layout.finish(records.count());
            let selected = records.select_items(
                offsets.ends.clone(),
                valid.into(),
                pick.as_ref(),
                Leaf::rebase_items,
            );
            let mut fields = HashMap::default();
            for (item, hit) in rebased(&spans, &offsets.ends) {
                hit.group(item, &mut fields);
            }
            // Reuse the selection's field masks and insertion ranks. The
            // changed directory owns fresh decoder and receiver caches.
            let mut slot = 0;
            let mapped = selected.map_fields(|field, _| {
                let hits = fields.remove(&slot).unwrap_or_default();
                slot += 1;
                self.patch(field, items, hits.len(), hits.into_iter())
            });
            debug_assert!(fields.is_empty());
            return (outputs, Leaf::Records(Rc::new(mapped.unwrap_or(selected))));
        }
        let child = match &source {
            Leaf::Input(input) => {
                let column = input.column.items().expect("native date list");
                let child = Leaf::input(column, extent);
                // Lists and dictionaries have one child. Its record slots
                // were bound before the probe, including nested lists.
                if let (Leaf::Input(raw), Sources::Members(members)) = (&child, input.sources()) {
                    let _ = raw.dates.set(Sources::Members(members.clone()));
                }
                child
            }
            Leaf::Typed(array) => {
                let Store::List { child, .. } = array.store() else {
                    unreachable!("owned date list")
                };
                Leaf::Typed(child.clone())
            }
            Leaf::List(list) => list.child.clone(),
            _ => unreachable!("structural date list"),
        };
        let (offsets, valid, pick) = layout.finish(child.len());
        let child = match pick {
            Some(pick) if matches!(source, Leaf::List(_)) => child.rebase_items(&pick),
            // Native spans have no stored child owner. Repeated dictionary
            // entries still require distinct synthetic item occurrences.
            Some(pick) => child.select(&pick),
            None => child,
        };
        let child = self.patch(child, items, count, rebased(&spans, &offsets.ends));
        (
            outputs,
            List::packed(child, offsets.ends.clone(), valid.into()),
        )
    }

    fn patch<'a>(
        &mut self,
        child: Leaf<'a>,
        items: usize,
        count: usize,
        hits: impl Iterator<Item = (usize, Hit)>,
    ) -> Leaf<'a> {
        // A hit names a physical ordinal. Give each occurrence its own
        // output coordinate, even for a repeated dictionary span. Store
        // the converted payload in hit order, leaving all gaps borrowed.
        let mut changes = Changes::default();
        let mut positions = Vec::with_capacity(if count == items { 0 } else { count });
        for (item, hit) in hits {
            if count != items {
                positions.push(item);
            }
            changes.push_at(&child, item, changes.len(), hit);
        }
        self.finish_items(child, items, positions, changes)
    }

    fn finish_items<'a>(
        &mut self,
        child: Leaf<'a>,
        items: usize,
        positions: Vec<usize>,
        changes: Changes<'a>,
    ) -> Leaf<'a> {
        let count = changes.len();
        debug_assert!(count == items || positions.len() == count);
        let converted =
            (count != 0).then(|| self.apply(&child, count, changes).expect("date list hits"));
        let raw = if count != items && child.has_dating() {
            // Retire hidden declarations without reading them. The
            // selected declarations are already in the compact piece.
            let all = Rows::All(items);
            self.map(&child, &Rows::Masked(&all, &[])).unwrap_or(child)
        } else {
            child
        };
        let Some(converted) = converted else {
            return raw;
        };
        if count == items {
            return converted;
        }
        Census::domain("date list positions", count, size_of::<usize>());
        Leaf::routed(
            vec![raw, converted],
            Locations::Patched {
                len: items,
                positions: positions.into(),
            },
            Occurrences::Borrowed,
        )
    }

    fn project<'a>(&mut self, part: Record<'a>) -> (Vec<usize>, Leaf<'a>) {
        let Record {
            source,
            declaration,
            rows,
            outputs,
            occurrences,
            mut fields,
        } = part;
        let occurrences = occurrences.finish();
        let positions = Positions::Rows(rows.into());
        let mut data = match &source {
            Leaf::Object(object) => object.project_rows(&positions, &occurrences),
            Leaf::Input(input) => {
                let plan = match input.sources() {
                    Sources::Members(members) => &members.record,
                    Sources::StaticRecord(plan) => plan,
                    _ => unreachable!("native date members"),
                };
                record(plan, input.column).selected(input, positions, &occurrences)
            }
            _ => unreachable!("structural date receiver"),
        };
        Census::domain("date receiver rows projected", data.rows, 0);
        for (slot, (name, field)) in data.fields.values_mut().enumerate() {
            if let Some(rule) = &declaration {
                if let Some(member) = rule.member(name) {
                    *field = Dated::leaf(field.clone(), data.rows, member);
                }
                if let Some(next) = self.map(field, &Rows::All(data.rows)) {
                    *field = next;
                }
            } else if let Some(hits) = fields.remove(&slot) {
                let mut changes = Changes::default();
                for (row, hit) in hits {
                    changes.push(field, row, hit);
                }
                *field = self
                    .apply(field, data.rows, changes)
                    .expect("changed date field");
            } else if field.has_dating() {
                // This selected object's field can be absent on every
                // reached row. Neither a dense consumer nor a nested call
                // may open its hidden declaration later.
                let all = Rows::All(data.rows);
                if let Some(next) = self.map(field, &Rows::Masked(&all, &[])) {
                    *field = next;
                }
            }
        }
        debug_assert!(fields.is_empty());
        (outputs, Object::record(data))
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn apply<'a>(&mut self, leaf: &Leaf<'a>, len: usize, changes: Changes<'a>) -> Option<Leaf<'a>> {
        let count = changes.len();
        let partial = count == 0 || count != len;
        let retired = if partial && leaf.has_dating() {
            // Even an empty selection must retire the declaration. Its
            // missing slots must never turn into present null values.
            if matches!(leaf.physical_base(), Some(Leaf::Dated(_))) {
                if count == 0 {
                    return Some(Leaf::missing(len));
                }
                if changes.parents.is_none() {
                    let (at, values): (Vec<_>, Vec<_>) = changes.cells.into_iter().unzip();
                    return Some(Leaf::scattered(Leaf::Any(values.into()), at.into(), len));
                }
                Some(Leaf::missing(len))
            } else {
                Some(self.retire_sources(leaf))
            }
        } else {
            None
        };
        if count == 0 {
            return retired;
        }
        if partial {
            Census::domain("date overlay rows", len, size_of::<(usize, usize)>());
        }
        let base = retired.as_ref().unwrap_or(leaf);
        let Some(parents) = changes.parents else {
            return Some(base.replace_present(len, changes.cells));
        };
        let mut sources = Vec::with_capacity(parents.pieces.len() + 2);
        if partial {
            sources.push(base.clone());
        }
        let mut located = Vec::new();
        for part in parents.pieces {
            let (outputs, record) = match part {
                Piece::Record(part) => self.project(part),
                Piece::Lists(part) => self.lists(part),
            };
            if outputs.len() == len && outputs.iter().copied().eq(0..len) {
                return Some(record);
            }
            if located.is_empty() {
                located.extend((0..len).map(|row| (0, row)));
            }
            for (local, row) in outputs.into_iter().enumerate() {
                located[row] = (sources.len(), local);
            }
            sources.push(record);
        }
        if !changes.cells.is_empty() {
            let mut cells = Vec::with_capacity(changes.cells.len());
            for (row, value) in changes.cells {
                located[row] = (sources.len(), cells.len());
                cells.push(value);
            }
            sources.push(Leaf::Any(cells.into()));
        }
        Some(Leaf::routed(
            sources,
            Locations::Dense(located.into()),
            Occurrences::Borrowed,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiled::runtime::inspect::{self, ColumnEvent, ColumnEvent::Domain};
    use serde_json::json;

    const TEXT: &str = "2025-03-22T13:15:00+02:00";

    fn date() -> Variable {
        zen_expression::DateValue::from_text(TEXT).unwrap()
    }

    fn work(log: &[ColumnEvent], operation: &str) -> usize {
        log.iter()
            .filter_map(|event| match event {
                Domain(name, n) if *name == operation => Some(*n),
                _ => None,
            })
            .sum()
    }

    fn unchanged(leaf: Leaf<'_>, cells: usize) {
        for public in [true, false] {
            let mut value = leaf.clone();
            inspect::record_columns();
            if public {
                Normalizer::input(&mut value);
            } else {
                Normalizer::normalize(&mut value);
            }
            let log = inspect::columns();
            assert!(value.same(&leaf), "{log:?}");
            assert_eq!(work(&log, "date source cells inspected"), cells, "{log:?}");
            assert!(
                !log.iter().any(|event| matches!(
                    event,
                    Domain(
                        "source date conversion"
                            | "child date conversion"
                            | "native list materialized"
                            | "native object materialized"
                            | "list items materialized"
                            | "record item objects"
                            | "structural receiver materialized",
                        _
                    )
                )),
                "{log:?}"
            );
        }
    }

    #[test]
    fn only_selected_cells_can_retire_an_external_descriptor() {
        let cells = [json!(1).into(), json!(2).into(), date()];
        let lists = Column::new(Values::List {
            offsets: &[0, 2],
            child: Dictionary::Any(&cells),
        });
        unchanged(Leaf::input(lists, 1), 2);
        let coded = Column::new(Values::Dict {
            keys: &[0, 0, -1, 19],
            values: Dictionary::Any(&cells),
        });
        unchanged(Leaf::input(coded, 4), 1);
        let any = Column::with_validity(Values::Any(&cells), &[0b0110], 1);
        unchanged(Leaf::input(any, 3), 2);
        let masked = Column::with_validity(
            Values::Dict {
                keys: &[2, 0, 2],
                values: Dictionary::Column(&any),
            },
            &[0b110],
            0,
        );
        unchanged(Leaf::input(masked, 3), 1);

        // Negative, reversed and missing spans decode as in Column::variable.
        // A very large start must not size a source-indexed bitmap.
        let offsets = [-2, 2, 0, -1, i32::MAX - 1, i32::MAX];
        let sparse = Column::with_validity(
            Values::List {
                offsets: &offsets,
                child: Dictionary::Any(&cells),
            },
            &[0b110111],
            0,
        );
        unchanged(Leaf::input(sparse, 6), 2);
    }

    #[test]
    fn selected_members_use_the_last_visible_name_and_physical_child_coordinates() {
        let cells = [date(), date(), date(), date()];
        let fields = [
            ("on", Column::new(Values::Any(&cells))),
            ("on", Column::with_validity(Values::I64(&[]), &[0b0001], 0)),
            ("n", Column::new(Values::I64(&[1, 2, 3, 4]))),
        ];
        let records = Column::with_validity(
            Values::Struct {
                fields: &fields,
                len: 1,
            },
            &[0b1101],
            0,
        );
        let inner = Column::new(Values::List {
            offsets: &[0, 2, 3, 4],
            child: Dictionary::Column(&records),
        });
        let coded = Column::new(Values::Dict {
            keys: &[0, 0, -1, 1, 2],
            values: Dictionary::Column(&inner),
        });
        let input = Leaf::input(coded, 5);
        let hidden = input.pick(&Rc::from([2, 0, 1, 0]));
        inspect::record_columns();
        assert!(Normalizer::child(hidden.clone()).same(&hidden));
        let first = inspect::columns();
        assert_eq!(work(&first, "date member positions bound"), fields.len());
        unchanged(hidden, 0);
        unchanged(Leaf::masked(input.clone(), &Rc::from([7])), 0);
        let selected = input.pick(&Rc::from([2, 3, 0, 3]));
        inspect::record_columns();
        let changed = Normalizer::child(selected.clone());
        let log = inspect::columns();
        assert_eq!(work(&log, "date member positions bound"), 0);
        assert_eq!(work(&log, "date source cells inspected"), 1);
        assert_eq!(work(&log, "child date conversion"), 2);
        assert_eq!(work(&log, "date list items converted"), 2);
        assert_eq!(work(&log, "date receiver rows projected"), 2);
        for op in [
            "native list materialized",
            "native object materialized",
            "structural receiver materialized",
            "list items materialized",
        ] {
            assert_eq!(work(&log, op), 0, "{op} {log:?}");
        }
        assert!(changed.present_at(0));
        assert_eq!(changed.materialize(0), Variable::Null);
        assert_eq!(
            changed.materialize(2).to_value(),
            json!([{"on":null,"n":1},null])
        );
        for at in [1, 3] {
            let value = changed.materialize(at);
            assert_eq!(value.to_value(), json!([{"on":TEXT,"n":3}]));
            assert!(matches!(
                value.as_array().unwrap().borrow()[0].dot("on"),
                Some(Variable::String(_))
            ));
        }
        assert!(zen_expression::DateValue::is(&cells[2]));
    }

    #[test]
    fn sparse_conversions_keep_clean_origins_nulls_and_shared_children() {
        let shared: Variable = json!({"x":2}).into();
        let items = [
            shared.clone(),
            date(),
            shared.clone(),
            date(),
            Variable::Null,
        ];
        let native = Column::with_validity(
            Values::List {
                offsets: &[0, 1, 3, 4, 5],
                child: Dictionary::Any(&items),
            },
            &[0b1011],
            0,
        );
        let source = Leaf::input(native, 4);
        let mut input = source.clone();
        inspect::record_columns();
        Normalizer::input(&mut input);
        let log = inspect::columns();
        // Every visible item is counted once. Previously the probe
        // stopped at the first date and the rebuild revisited that span.
        assert_eq!(work(&log, "date source cells inspected"), 4, "{log:?}");
        assert_eq!(work(&log, "source date conversion"), 1);
        assert_eq!(work(&log, "date list items converted"), 1);
        assert_eq!(work(&log, "date list positions"), 1);
        assert_eq!(work(&log, "native list materialized"), 0);
        assert_eq!(work(&log, "list items materialized"), 0);
        for i in [0, 2, 3] {
            let (base, at) = input.origin(i).unwrap();
            assert!(base.same(&source) && at == i);
        }
        assert!(!input.present_at(2));
        assert_eq!(input.materialize(3).to_value(), json!([null]));
        let row = input.materialize(1);
        assert_eq!(row.to_value(), json!([TEXT, {"x":2}]));
        let array = row.as_array().unwrap();
        let same = array.borrow()[1].as_object().unwrap();
        assert!(Rc::ptr_eq(&same, &shared.as_object().unwrap()));
        assert!(zen_expression::DateValue::is(&items[1]));
        assert!(Normalizer::child(input.clone()).same(&input));
    }

    #[test]
    fn repeated_list_members_lend_the_converted_values_without_expanding_clean_items() {
        use crate::compiled::runtime::Data;
        use zen_expression::lane::{LengthInput, LengthView};

        for width in [1usize, 65, 4096] {
            let shared = Variable::from(json!({"x":2}));
            let changed = Variable::empty_object();
            changed.dot_insert("on", date());
            changed.dot_insert("same", shared.clone());
            let hidden = Variable::empty_object();
            hidden.dot_insert("on", date());
            let mut values = vec![Variable::Null; width + 3];
            values[0] = hidden.clone();
            values[1] = changed.clone();
            if width > 1 {
                values[2] = shared.clone();
                values[width] = date();
            }
            values[width + 1] = Variable::Bool(true);
            values[width + 2] = hidden.clone();
            let end = width as i32 + 1;
            let offsets = [1, end, end + 1, end + 1, end + 2];
            let native = Column::with_validity(
                Values::List {
                    offsets: &offsets,
                    child: Dictionary::Any(&values),
                },
                &[7],
                0,
            );
            let fields = [(
                "items",
                Column::new(Values::Dict {
                    keys: &[0, 1, -1, 2, 3],
                    values: (&native).into(),
                }),
            )];
            let parent = Column::new(Values::Struct {
                fields: &fields,
                len: 5,
            });
            let source = Leaf::input(
                Column::new(Values::Dict {
                    keys: &[1, 0, 2, 0, 3, 4, -1],
                    values: (&parent).into(),
                }),
                7,
            );
            let lock = hidden.as_object().unwrap();
            let held = lock.borrow_mut();
            unchanged(source.pick(&Rc::from([0, 2, 4, 5, 6])), 1);
            inspect::record_columns();
            let input = Normalizer::child(source);
            let lengths = input.project_lengths("items");
            let member = input.project_list_members("items");
            for (row, n) in [(0, 1), (1, width), (3, width), (4, 0)] {
                assert!(matches!(lengths.length_input(row), LengthInput::Items(v) if v == n));
            }
            for row in [2, 5, 6] {
                assert!(matches!(
                    lengths.length_input(row),
                    LengthInput::Scalar(Variable::Null)
                ));
            }
            let log = inspect::columns();
            let hits = if width == 1 { 2 } else { 4 };
            assert_eq!(
                work(&log, "date source cells inspected"),
                width + 1,
                "{log:?}"
            );
            assert_eq!(work(&log, "child date conversion"), 2, "{log:?}");
            assert_eq!(work(&log, "date list items converted"), hits, "{log:?}");
            assert_eq!(
                work(&log, "date list positions"),
                if width == 1 { 0 } else { hits }
            );
            for op in [
                "native list materialized",
                "native object materialized",
                "structural receiver materialized",
                "list items materialized",
                "list dense indices",
                "woven cells",
            ] {
                assert_eq!(work(&log, op), 0, "{op} {log:?}");
            }
            drop(held);
            assert_eq!(member.materialize(0).to_value(), json!([true]));
            assert_eq!(member.materialize(4).to_value(), json!([]));
            for row in [2, 5] {
                assert_eq!(input.materialize(row).to_value(), json!({"items":null}));
            }
            assert_eq!(input.materialize(6), Variable::Null);
            let owner = Rc::new(());
            let lent = member.lane_rows(&owner, Some(&[1, 3]));
            let whole = input.lane_rows(&owner, Some(&[1, 3]));
            for row in [1, 3] {
                let array = lent[row].as_array().unwrap();
                let parent = whole[row].dot("items").unwrap().as_array().unwrap();
                assert!(Rc::ptr_eq(&array, &parent));
                let items = array.borrow();
                assert_eq!(items.len(), width);
                assert!(matches!(items[0].dot("on"), Some(Variable::String(_))));
                assert_eq!(items[0].dot("on").unwrap().to_value(), TEXT);
                assert!(Rc::ptr_eq(
                    &items[0].dot("same").unwrap().as_object().unwrap(),
                    &shared.as_object().unwrap(),
                ));
                if width > 1 {
                    assert_eq!(items[width - 1].to_value(), TEXT);
                    assert!(Rc::ptr_eq(
                        &items[1].as_object().unwrap(),
                        &shared.as_object().unwrap(),
                    ));
                }
            }
            let first = lent[1].as_array().unwrap();
            let second = lent[3].as_array().unwrap();
            assert!(!Rc::ptr_eq(&first, &second));
            first.borrow()[0].dot_insert("on", Variable::Null);
            assert_eq!(second.borrow()[0].dot("on").unwrap().to_value(), TEXT);
            assert!(zen_expression::DateValue::is(&changed.dot("on").unwrap()));
            let mut output = Data::one("items".into(), member.pick(&Rc::from([1, 3])));
            output.isolate_output(&[]);
            let published = |row| {
                output
                    .materialize_row(row)
                    .dot("items")
                    .unwrap()
                    .as_array()
                    .unwrap()
            };
            let array = published(0);
            array.borrow()[0].dot_insert("same.x", json!(9).into());
            if width > 1 {
                assert_eq!(array.borrow()[1].to_value(), json!({"x":9}));
            }
            assert_eq!(
                published(1).borrow()[0].dot("same.x").unwrap().to_value(),
                2
            );
            assert_eq!(shared.to_value(), json!({"x":2}));
            first.borrow_mut().clear();
            assert!(matches!(lengths.length_input(1), LengthInput::Items(0)));
            assert!(matches!(lengths.length_input(3), LengthInput::Items(n) if n == width));
        }
    }

    #[test]
    fn repeated_date_spans_split_at_offset_overflow_without_expanding_the_tail() {
        use zen_expression::lane::{LengthInput, LengthView};

        let values = [date()];
        let list = Column::new(Values::List {
            offsets: &[0, i32::MAX, i32::MAX],
            child: Dictionary::Any(&values),
        });
        let mut input = Leaf::input(
            Column::new(Values::Dict {
                keys: &[0, 1, 0, -1],
                values: (&list).into(),
            }),
            4,
        );
        inspect::record_columns();
        Normalizer::input(&mut input);
        for row in [0, 2] {
            assert!(matches!(
                input.length_input(row),
                LengthInput::Items(n) if n == i32::MAX as usize
            ));
            let (Leaf::List(list), at) = input.origin(row).unwrap() else {
                panic!("expected compact span")
            };
            assert_eq!(list.range(at), Some((0, i32::MAX as usize)));
            assert_eq!(list.child.materialize(0).to_value(), TEXT);
            assert_eq!(
                list.child.materialize(i32::MAX as usize - 1),
                Variable::Null
            );
        }
        assert!(matches!(input.length_input(1), LengthInput::Items(0)));
        assert!(input.present_at(3) && input.null(3));
        let log = inspect::columns();
        assert_eq!(work(&log, "date source cells inspected"), 1, "{log:?}");
        assert_eq!(work(&log, "source date conversion"), 2, "{log:?}");
        assert_eq!(work(&log, "date list positions"), 2, "{log:?}");
        assert_eq!(work(&log, "native list materialized"), 0, "{log:?}");
        assert_eq!(work(&log, "list items materialized"), 0, "{log:?}");
    }

    #[test]
    fn nested_dictionary_spans_patch_only_visible_descendants() {
        let values = [date(), date(), date(), Variable::Null];
        let masked = Column::with_validity(Values::Any(&values), &[9], 0);
        let inner = Column::new(Values::List {
            offsets: &[0, 2, 2, 4],
            child: (&masked).into(),
        });
        let codes = Column::new(Values::Dict {
            keys: &[0, -1, 1, 0, 2, 2],
            values: (&inner).into(),
        });
        let outer = Column::new(Values::List {
            offsets: &[0, 5, 6],
            child: (&codes).into(),
        });
        let mut input = Leaf::input(outer, 2);
        inspect::record_columns();
        Normalizer::input(&mut input);
        let log = inspect::columns();
        assert_eq!(work(&log, "date source cells inspected"), 2, "{log:?}");
        assert_eq!(work(&log, "source date conversion"), 1, "{log:?}");
        assert_eq!(work(&log, "date list items converted"), 4, "{log:?}");
        assert_eq!(work(&log, "date list positions"), 4, "{log:?}");
        assert_eq!(work(&log, "native list materialized"), 0, "{log:?}");
        assert_eq!(work(&log, "list items materialized"), 0, "{log:?}");
        assert_eq!(
            input.materialize(0).to_value(),
            json!([[TEXT, null], null, [], [TEXT, null], [null, null]])
        );
        assert_eq!(input.materialize(1).to_value(), json!([[null, null]]));
    }

    #[test]
    fn selected_record_lists_keep_item_masks_and_decode_only_on_demand() {
        use crate::compiled::runtime::Data;
        use zen_expression::lane::{LengthInput, LengthView};

        let on = Leaf::Any(Rc::from([date(), date(), date(), Variable::Null]));
        let ids = Leaf::input(Column::new(Values::I64(&[1, 2, 3, 4])), 4);
        for nulled in [None, Some(Rc::<[u64]>::from([2]))] {
            let records = Leaf::Records(Rc::new(Records::new(
                2,
                vec![0, 3, 4],
                vec![3],
                vec![
                    ("id".into(), ids.clone(), Rc::from([15])),
                    ("on".into(), on.clone(), Rc::from([11])),
                ],
                nulled.clone(),
            )));
            // Prime the old decoder, including the flat maker when no
            // item is null. A changed directory must not borrow its cache.
            let original = records.materialize(0);
            let parent = Object::record(Data::one("items".into(), records));
            let view = Leaf::stitched(
                vec![parent, Leaf::nulls(1)],
                Rc::from([(0, 1), (0, 0), (1, 0), (0, 0)]),
            );
            inspect::record_columns();
            let input = Normalizer::child(view);
            let member = input.project_list_members("items");
            assert!(matches!(member.length_input(1), LengthInput::Items(3)));
            let log = inspect::columns();
            let hits = if nulled.is_some() { 2 } else { 4 };
            assert_eq!(work(&log, "child date conversion"), 2, "{log:?}");
            assert_eq!(work(&log, "date list items converted"), hits, "{log:?}");
            assert_eq!(work(&log, "date list positions"), hits, "{log:?}");
            for op in [
                "record item objects",
                "list items materialized",
                "structural receiver materialized",
                "list dense indices",
                "woven cells",
            ] {
                assert_eq!(work(&log, op), 0, "{op} {log:?}");
            }
            let owner = Rc::new(());
            let arrays = member.lane_rows(&owner, Some(&[1, 3]));
            let whole = input.lane_rows(&owner, Some(&[1, 3]));
            for row in [1, 3] {
                let (Leaf::Records(records), at) = member.origin(row).unwrap() else {
                    panic!("lost packed record list")
                };
                assert_eq!(
                    records.range(at),
                    Some(if row == 1 { (0, 3) } else { (3, 6) })
                );
                let second = if nulled.is_some() {
                    json!(null)
                } else {
                    json!({"id":2,"on":TEXT})
                };
                let expected = json!([{"id":1,"on":TEXT}, second, {"id":3}]);
                let array = arrays[row].as_array().unwrap();
                assert_eq!(arrays[row].to_value(), expected);
                assert!(matches!(
                    array.borrow()[0].dot("on"),
                    Some(Variable::String(_))
                ));
                assert!(Rc::ptr_eq(
                    &array,
                    &whole[row].dot("items").unwrap().as_array().unwrap()
                ));
            }
            arrays[1].as_array().unwrap().borrow_mut().clear();
            assert_eq!(arrays[3].as_array().unwrap().borrow().len(), 3);
            assert!(zen_expression::DateValue::is(
                &original.as_array().unwrap().borrow()[0].dot("on").unwrap()
            ));
            assert_eq!(
                member.materialize(0).to_value(),
                json!([{"id":4,"on":null}])
            );
            assert_eq!(input.materialize(2), Variable::Null);
        }
    }

    #[test]
    fn a_lent_array_replaces_the_original_ordinals_only_for_its_occurrence() {
        use crate::compiled::runtime::Data;

        let raw = Leaf::input(Column::new(Values::I64(&[7, 8])), 2);
        let list = List::leaf(raw, Rc::from([0, 2]), Rc::from([1]));
        let parent = Object::record(Data::one("items".into(), list)).pick(&Rc::from([0, 0]));
        let rows = parent.lane_rows(&Rc::new(()), None);
        let active = rows[0].dot("items").unwrap().as_array().unwrap();
        active.borrow_mut()[1] = date();
        inspect::record_columns();
        let input = Normalizer::child(parent);
        let log = inspect::columns();
        assert_eq!(work(&log, "child date conversion"), 1, "{log:?}");
        assert_eq!(work(&log, "list items materialized"), 0, "{log:?}");
        assert_eq!(input.materialize(0).to_value(), json!({"items":[7,TEXT]}));
        assert_eq!(input.materialize(1).to_value(), json!({"items":[7,8]}));
        assert!(zen_expression::DateValue::is(&active.borrow()[1]));
    }

    #[test]
    fn rebased_list_items_retain_lent_siblings_and_their_original_gather() {
        for gathered in [false, true] {
            for clear in [false, true] {
                let owner = Rc::new(());
                let cells = Leaf::Any(Rc::from([
                    json!(0).into(),
                    date(),
                    json!(2).into(),
                    json!(3).into(),
                ]));
                let source = List::leaf(cells, Rc::from([0, 1, 2, 4]), Rc::from([7]));
                let keys = Rc::<[usize]>::from([0, 1, 2]);
                let inner = if gathered {
                    source.pick(&keys)
                } else {
                    source.clone()
                };
                let live = inner.lane_rows(&owner, Some(&[2]))[2].as_array().unwrap();
                if clear {
                    live.borrow_mut().clear();
                } else {
                    live.borrow_mut().swap(0, 1);
                }
                let expected = if clear { json!([]) } else { json!([3, 2]) };
                let outer = List::leaf(inner, Rc::from([0, 1, 3]), Rc::from([3]));
                let view = outer.borrow_rows(&Rc::from([1]));
                let before = view.materialize(0).as_array().unwrap();
                assert!(zen_expression::DateValue::is(
                    &before.borrow()[0].as_array().unwrap().borrow()[0]
                ));
                assert!(Rc::ptr_eq(&before.borrow()[1].as_array().unwrap(), &live));
                inspect::record_columns();
                let mapped = Normalizer::child(view);
                let log = inspect::columns();
                assert_eq!(work(&log, "child date conversion"), 1, "{log:?}");
                assert_eq!(work(&log, "list items materialized"), 0, "{log:?}");
                assert_eq!(work(&log, "list dense indices"), 0, "{log:?}");
                let result = mapped.materialize(0);
                assert_eq!(result.to_value(), json!([[TEXT], expected]));
                let items = result.as_array().unwrap();
                assert!(matches!(
                    items.borrow()[0].as_array().unwrap().borrow()[0],
                    Variable::String(_)
                ));
                assert!(Rc::ptr_eq(&items.borrow()[1].as_array().unwrap(), &live));
                // Reusing the same positions to make another gather still
                // gives it fresh shells, independent of this rebase.
                let fresh = source.pick(&keys).lane_rows(&owner, Some(&[2]));
                assert_eq!(fresh[2].to_value(), json!([2, 3]));
                assert!(!Rc::ptr_eq(&fresh[2].as_array().unwrap(), &live));
            }
        }
    }

    #[test]
    fn picked_and_stitched_records_rebase_live_members_before_date_updates() {
        for clear in [false, true] {
            let owner = Rc::new(());
            let values = Leaf::input(Column::new(Values::I64(&[1, 2, 3])), 3);
            let inner = List::leaf(values, Rc::from([0, 1, 3]), Rc::from([3]));
            let live = inner.lane_rows(&owner, Some(&[1]))[1].as_array().unwrap();
            if clear {
                live.borrow_mut().clear();
            } else {
                live.borrow_mut().swap(0, 1);
            }
            let expected = if clear { json!([]) } else { json!([3, 2]) };
            let dates = Leaf::Any(Rc::from([json!(0).into(), date()]));
            let records = Leaf::Records(Rc::new(Records::new(
                2,
                vec![0, 1, 2],
                vec![3],
                vec![
                    ("when".into(), dates, Rc::from([3])),
                    ("items".into(), inner, Rc::from([3])),
                ],
                None,
            )));
            let picked = records.borrow_rows(&Rc::from([1]));
            let mixed = Leaf::stitched(vec![records, Leaf::nulls(1)], Rc::from([(0, 1), (1, 0)]));
            for view in [picked, mixed] {
                let before = view.materialize(0).as_array().unwrap();
                let original = before.borrow()[0].dot("items").unwrap().as_array().unwrap();
                assert!(Rc::ptr_eq(&original, &live));
                inspect::record_columns();
                let mapped = Normalizer::child(view);
                let log = inspect::columns();
                assert_eq!(work(&log, "child date conversion"), 1, "{log:?}");
                for op in [
                    "record item objects",
                    "list items materialized",
                    "woven cells",
                ] {
                    assert_eq!(work(&log, op), 0, "{op} {log:?}");
                }
                let (Leaf::Records(selected), at) = mapped.origin(0).unwrap() else {
                    panic!("packed record projection")
                };
                let item = selected.range(at).unwrap().0;
                let member = selected.fields[1].1.lent_row(item).unwrap();
                assert!(Rc::ptr_eq(&member.as_array().unwrap(), &live));
                let result = mapped.materialize(0);
                assert_eq!(result.to_value(), json!([{"when":TEXT, "items":expected}]));
                let row = result.as_array().unwrap().borrow()[0].clone();
                assert!(matches!(row.dot("when"), Some(Variable::String(_))));
                assert!(Rc::ptr_eq(
                    &row.dot("items").unwrap().as_array().unwrap(),
                    &live
                ));
            }
        }
    }

    #[test]
    fn cold_packed_dates_store_only_sparse_changes_and_keep_dense_payloads_direct() {
        for width in [65usize, 4096] {
            for changed in [0, 1, width - 1, width] {
                let cells = Leaf::Any(
                    (0..width)
                        .map(|i| {
                            if i >= width - changed {
                                date()
                            } else {
                                Variable::Null
                            }
                        })
                        .collect(),
                );
                let list = List::leaf(cells.clone(), Rc::from([0, width as i32]), Rc::from([1]));
                let records = Leaf::Records(Rc::new(Records::new(
                    1,
                    vec![0, width as i32],
                    vec![1],
                    vec![("on".into(), cells.clone(), Bits::ones(width).into())],
                    None,
                )));
                for source in [list, records] {
                    inspect::record_columns();
                    let mapped = Normalizer::child(source.clone());
                    let log = inspect::columns();
                    assert_eq!(work(&log, "date source cells inspected"), width);
                    assert_eq!(work(&log, "child date conversion"), changed);
                    assert_eq!(work(&log, "date list positions"), usize::from(changed == 1));
                    assert_eq!(
                        work(&log, "date overlay rows"),
                        if changed == width - 1 { width } else { 0 }
                    );
                    for op in [
                        "record item objects",
                        "list items materialized",
                        "woven cells",
                    ] {
                        assert_eq!(work(&log, op), 0, "{op} {log:?}");
                    }
                    let items = match &mapped {
                        Leaf::List(list) => &list.child,
                        Leaf::Records(records) => &records.fields[0].1,
                        _ => panic!("lost structural list"),
                    };
                    if changed == 0 {
                        assert!(mapped.same(&source));
                        continue;
                    }
                    assert_eq!(items.len(), width);
                    assert!(matches!(items.materialize(width - 1), Variable::String(_)));
                    if changed == width {
                        assert!(matches!(items, Leaf::Any(_)));
                    } else {
                        let Leaf::Stitched(parts) = items else {
                            panic!("missing date overlay")
                        };
                        if changed == 1 {
                            let Locations::Patched { len, positions } = &parts.located else {
                                panic!("expanded a sparse change")
                            };
                            assert_eq!(*len, width);
                            assert_eq!(positions.as_ref(), &[width - 1]);
                        } else {
                            assert!(matches!(parts.located, Locations::Dense(_)));
                        }
                        assert!(items.origin(0).unwrap().0.same(&cells));
                        assert_eq!(items.materialize(0), Variable::Null);
                    }
                }
            }
        }
    }

    #[test]
    fn sparse_packed_updates_keep_destination_order_across_different_sources() {
        use crate::compiled::runtime::Data;

        let changed = Leaf::Any(Rc::from([date()]));
        let record = Object::record(Data::one("on".into(), changed.clone()));
        let nested = List::leaf(changed.clone(), Rc::from([0, 1]), Rc::from([1]));
        let mut at = vec![(0, 0); 65];
        at[1] = (2, 0);
        at[32] = (1, 0);
        at[64] = (3, 0);
        let items = Leaf::stitched(vec![Leaf::nulls(1), changed, record, nested], at.into());
        let list = List::leaf(items.clone(), Rc::from([0, 65]), Rc::from([1]));
        inspect::record_columns();
        let mapped = Normalizer::child(list);
        let log = inspect::columns();
        assert_eq!(work(&log, "child date conversion"), 3, "{log:?}");
        assert_eq!(work(&log, "date list positions"), 3, "{log:?}");
        assert_eq!(work(&log, "date overlay rows"), 0, "{log:?}");
        assert_eq!(work(&log, "list items materialized"), 0, "{log:?}");
        let Leaf::List(mapped) = mapped else {
            panic!("lost packed values")
        };
        let Leaf::Stitched(view) = &mapped.child else {
            panic!("lost sparse projection")
        };
        let Locations::Patched { positions, .. } = &view.located else {
            panic!("expanded unrelated ordinals")
        };
        assert!(view.sources[0].same(&items));
        assert_eq!(positions.as_ref(), &[1, 32, 64]);
        assert_eq!(mapped.child.materialize(1).to_value(), json!({"on":TEXT}));
        assert_eq!(mapped.child.materialize(32).to_value(), TEXT);
        assert_eq!(mapped.child.materialize(63), Variable::Null);
        assert_eq!(mapped.child.materialize(64).to_value(), json!([TEXT]));
    }

    #[test]
    fn dictionary_answers_are_local_to_one_selected_call() {
        let visible = Variable::empty_object();
        let hidden = Variable::empty_object();
        hidden.dot_insert("on", date());
        let cells = [visible.clone(), hidden.clone()];
        let values = Column::new(Values::Dict {
            keys: &[0, 1, 0],
            values: Dictionary::Any(&cells),
        });
        let picked = Leaf::input(values, 3).pick(&Rc::from([2, 0, 1]));
        let spread = Leaf::scattered(picked, Rc::from([1, 3, 4]), 5);
        let view = Leaf::masked(spread, &Rc::from([0b01111]));
        // Accessing the hidden object, even just to test its contents,
        // would conflict with this exclusive borrow.
        let object = hidden.as_object().unwrap();
        let _held = object.borrow_mut();
        unchanged(view.clone(), 1);
        visible.dot_insert("on", date());
        inspect::record_columns();
        let changed = Normalizer::child(view);
        let log = inspect::columns();
        assert_eq!(work(&log, "date source cells inspected"), 1);
        assert_eq!(work(&log, "date dictionary hits"), 1);
        assert_eq!(work(&log, "child date conversion"), 2);
        assert_eq!(changed.presence(5).unwrap(), vec![0b01010]);
        let first = changed.materialize(1);
        assert_eq!(first.to_value(), json!({"on":TEXT}));
        first.dot_insert("on", Variable::Null);
        assert_eq!(changed.materialize(3).to_value(), json!({"on":TEXT}));
        assert!(zen_expression::DateValue::is(&visible.dot("on").unwrap()));
    }

    #[test]
    fn selected_dictionary_dates_keep_live_fields_and_distinct_converted_receivers() {
        let pin = Variable::empty_object();
        let visible = Variable::empty_object();
        visible.dot_insert("on", date());
        visible.dot_insert("pin", pin.clone());
        let hidden = Variable::empty_object();
        hidden.dot_insert("bad", date());
        let values = [visible.clone(), hidden.clone(), hidden.clone()];
        let nulls = [Variable::Null, Variable::Null, Variable::Null];
        let items = vec![7; 4097];
        let numbers = Column::new(Values::I64(&items));
        let lists = Column::new(Values::List {
            offsets: &[0, 4096, 4097, 4097],
            child: (&numbers).into(),
        });
        let fields = [
            ("when", Column::new(Values::Any(&values))),
            ("items", lists),
            ("when", Column::with_validity(Values::Any(&nulls), &[2], 0)),
        ];
        let records = Column::with_validity(
            Values::Struct {
                fields: &fields,
                len: 3,
            },
            &[3],
            0,
        );
        let coded = Column::with_validity(
            Values::Dict {
                keys: &[0, 1, 0, -1, 2, 0],
                values: (&records).into(),
            },
            &[0b011111],
            0,
        );
        // Hold the shadowed value exclusively, including on the row
        // whose dictionary target is invalid. Even probing it would fail.
        let held = hidden.as_object().unwrap();
        let _borrow = held.borrow_mut();
        let raw = Leaf::input(coded, 6).pick(&Rc::from([5, 3, 0, 1, 2, 4, 0]));
        inspect::record_columns();
        let normalized = Normalizer::child(raw.clone());
        let log = inspect::columns();
        assert_eq!(work(&log, "date source cells inspected"), 2, "{log:?}");
        assert_eq!(work(&log, "date dictionary hits"), 2, "{log:?}");
        assert_eq!(work(&log, "date receiver rows projected"), 3, "{log:?}");
        assert_eq!(work(&log, "child date conversion"), 3, "{log:?}");
        for op in [
            "native object materialized",
            "native list materialized",
            "woven cells",
            "structural receiver materialized",
        ] {
            assert_eq!(work(&log, op), 0, "{log:?}");
        }
        assert!(!normalized.present_at(0));
        for row in [1, 5] {
            assert!(normalized.present_at(row) && normalized.null(row));
        }
        assert_eq!(
            normalized.materialize(3).to_value(),
            json!({"when":null, "items":[7]})
        );
        for row in [2, 4, 6] {
            let (Leaf::Object(parent), at) = normalized.origin(row).unwrap() else {
                panic!("projected receiver")
            };
            let field = parent.field_at(1);
            let (Leaf::Input(list), index) = field.origin(at).unwrap() else {
                panic!("retained list")
            };
            assert_eq!(list.column.list_range(index), Some((0, 4096)));
            let value = parent.field_at(0).materialize(at);
            assert_eq!(value.dot("on").unwrap().to_value(), TEXT);
            assert!(Rc::ptr_eq(
                &pin.as_object().unwrap(),
                &value.dot("pin").unwrap().as_object().unwrap()
            ));
            value.dot_insert("on", Variable::Null);
            assert_eq!(
                parent.field_at(0).materialize(at).dot("on"),
                Some(Variable::Null)
            );
        }
        assert!(zen_expression::DateValue::is(&visible.dot("on").unwrap()));
    }

    #[test]
    fn several_native_dates_patch_nested_winners_without_rereading_clean_lists() {
        let dates = [date(), date()];
        let both = Column::new(Values::Any(&dates));
        let items = vec![7; 4097];
        let numbers = Column::new(Values::I64(&items));
        let fields = [
            ("on", Column::with_validity(both.values, &[2], 0)),
            (
                "items",
                Column::new(Values::List {
                    offsets: &[0, 4096, 4097],
                    child: (&numbers).into(),
                }),
            ),
            ("on", Column::with_validity(both.values, &[1], 0)),
        ];
        let parent = [
            ("day", both),
            (
                "detail",
                Column::new(Values::Struct {
                    fields: &fields,
                    len: 2,
                }),
            ),
        ];
        let source = Leaf::input(
            Column::new(Values::Struct {
                fields: &parent,
                len: 2,
            }),
            2,
        );
        inspect::record_columns();
        let child = Normalizer::child(source);
        let log = inspect::columns();
        assert_eq!(work(&log, "date source cells inspected"), 4, "{log:?}");
        assert_eq!(work(&log, "date receiver rows projected"), 4, "{log:?}");
        assert_eq!(work(&log, "child date conversion"), 2, "{log:?}");
        for op in [
            "native object materialized",
            "native list materialized",
            "structural receiver materialized",
            "woven cells",
        ] {
            assert_eq!(work(&log, op), 0, "{log:?}");
        }
        for (row, first) in ["items", "on"].into_iter().enumerate() {
            let value = child.materialize(row);
            for key in ["day", "detail.on"] {
                assert!(matches!(value.dot(key), Some(Variable::String(_))));
                assert_eq!(value.dot(key).unwrap().to_value(), TEXT);
            }
            let detail = value.dot("detail").unwrap().as_object().unwrap();
            assert_eq!(detail.borrow().keys().next().unwrap().as_str(), first);
        }
    }

    #[test]
    fn nested_date_plans_follow_physical_fields_across_warm_dictionary_picks() {
        struct Declaration(u8);
        impl Dating for Declaration {
            fn convert(&self, value: &Variable) -> Option<Variable> {
                assert_eq!(self.0, 0, "whole receiver");
                assert_eq!(value.to_value(), TEXT, "hidden declaration");
                Some(date())
            }

            fn within(&self, _: &str) -> Option<Rc<dyn Dating>> {
                None
            }

            fn record(&self) -> bool {
                self.0 != 0
            }

            fn member(&self, path: &str) -> Option<Rc<dyn Dating>> {
                matches!((self.0, path), (2, "detail") | (1, "on"))
                    .then(|| Rc::new(Self(self.0 - 1)) as Rc<dyn Dating>)
            }
        }

        let numbers = vec![7; 4097];
        let items = Column::new(Values::I64(&numbers));
        let list = Column::new(Values::List {
            offsets: &[0, 4096, 4097],
            child: (&items).into(),
        });
        let hidden = Variable::empty_object();
        hidden.dot_insert("bad", date());
        let lock = hidden.as_object().unwrap();
        let _borrow = lock.borrow_mut();
        let dates = [date(), hidden.clone()];
        let duplicate = [hidden.clone(), hidden.clone()];
        for lazy in [false, true] {
            let on = if lazy {
                Column::new(Values::Strs(&[TEXT, "unselected"]))
            } else {
                Column::new(Values::Any(&dates))
            };
            let earlier = if lazy {
                Values::Strs(&["shadowed", "unselected"])
            } else {
                Values::Any(&duplicate)
            };
            let flat = [("on", on), ("items", list)];
            let layers = [
                ("on", Column::with_validity(earlier, &[2], 0)),
                ("items", list),
                ("on", on),
            ];
            for (fields, first) in [(flat.as_slice(), "on"), (layers.as_slice(), "items")] {
                let detail = Column::new(Values::Struct { fields, len: 2 });
                let coded = Column::new(Values::Dict {
                    keys: &[0, 0, 1],
                    values: (&detail).into(),
                });
                let parent = [("detail", detail)];
                let indirect = [("detail", coded)];
                let outer = Column::new(Values::Struct {
                    fields: &parent,
                    len: 2,
                });
                let inner = Column::new(Values::Struct {
                    fields: &indirect,
                    len: 3,
                });
                let top = Column::new(Values::Dict {
                    keys: &[0, 0, 1],
                    values: (&outer).into(),
                });
                let both = Column::new(Values::Dict {
                    keys: &[0, 1, 2],
                    values: (&inner).into(),
                });
                for column in [top, inner, both] {
                    let raw = Leaf::input(column, 3);
                    for (visit, pick) in [[0, 1, 2], [1, 0, 2], [0, 0, 2]].into_iter().enumerate() {
                        let input = if lazy {
                            Dated::leaf(raw.clone(), 3, Rc::new(Declaration(2)))
                        } else {
                            raw.clone()
                        };
                        inspect::record_columns();
                        let selected = Leaf::masked(input.pick(&Rc::from(pick)), &Rc::from([3]));
                        let child = Normalizer::child(selected);
                        let log = inspect::columns();
                        for op in ["date member positions bound", "date receiver plans bound"] {
                            if visit == 0 {
                                assert!(work(&log, op) > 0, "{op} {log:?}");
                            } else {
                                assert_eq!(work(&log, op), 0, "{op} {log:?}");
                            }
                        }
                        assert_eq!(work(&log, "date receiver rows projected"), 4, "{log:?}");
                        assert_eq!(work(&log, "child date conversion"), 2, "{log:?}");
                        for op in [
                            "native object materialized",
                            "native list materialized",
                            "structural receiver materialized",
                            "list items materialized",
                        ] {
                            assert_eq!(work(&log, op), 0, "{op} {log:?}");
                        }
                        assert!(!child.present_at(2));
                        for row in [0, 1] {
                            let value = child.materialize(row);
                            let detail = value.dot("detail").unwrap().as_object().unwrap();
                            assert_eq!(detail.borrow().keys().next().unwrap().as_str(), first);
                            assert_eq!(value.dot("detail.on").unwrap().to_value(), TEXT);
                            assert_eq!(
                                value
                                    .dot("detail.items")
                                    .unwrap()
                                    .as_array()
                                    .unwrap()
                                    .borrow()
                                    .len(),
                                4096
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn repeated_parent_members_cache_their_own_winning_ordinals() {
        let hidden = Variable::empty_object();
        hidden.dot_insert("unused", date());
        let lock = hidden.as_object().unwrap();
        let _borrow = lock.borrow_mut();
        let left = [hidden.clone(), date()];
        let right = [date(), hidden.clone()];
        let a = [
            ("on", Column::new(Values::Any(&left))),
            ("id", Column::new(Values::I64(&[7, 8]))),
        ];
        let b = [
            ("id", Column::new(Values::I64(&[9, 10]))),
            ("on", Column::new(Values::Any(&right))),
        ];
        let fields = [
            ("detail", Column::new(Values::Struct { fields: &a, len: 2 })),
            ("marker", Column::new(Values::I64(&[1, 2]))),
            (
                "detail",
                Column::with_validity(Values::Struct { fields: &b, len: 2 }, &[1], 0),
            ),
        ];
        let parent = Column::new(Values::Struct {
            fields: &fields,
            len: 2,
        });
        let raw = Leaf::input(
            Column::new(Values::Dict {
                keys: &[0, 1],
                values: (&parent).into(),
            }),
            2,
        );
        for (cold, picks) in [(1, [0, 1]), (0, [1, 0])] {
            inspect::record_columns();
            let value = Normalizer::child(raw.pick(&Rc::from(picks)));
            let log = inspect::columns();
            assert_eq!(
                work(&log, "date member positions bound"),
                7 * cold,
                "{log:?}"
            );
            assert_eq!(work(&log, "date receiver plans bound"), 3 * cold, "{log:?}");
            assert_eq!(work(&log, "date receiver rows projected"), 4, "{log:?}");
            assert_eq!(work(&log, "date source cells inspected"), 2, "{log:?}");
            for (row, source) in picks.into_iter().enumerate() {
                let record = value.materialize(row);
                let detail = record.dot("detail").unwrap();
                assert_eq!(
                    record
                        .as_object()
                        .unwrap()
                        .borrow()
                        .keys()
                        .next()
                        .unwrap()
                        .as_str(),
                    "detail"
                );
                let member = detail.as_object().unwrap();
                assert_eq!(
                    member.borrow().keys().next().unwrap().as_str(),
                    ["id", "on"][source]
                );
                assert_eq!(detail.dot("id").unwrap().to_value(), [9, 8][source]);
                assert_eq!(detail.dot("on").unwrap().to_value(), TEXT);
            }
        }
    }

    #[test]
    fn mixed_nullable_dates_split_only_pending_entities_and_keep_exposed_conversions() {
        use crate::compiled::runtime::Data;
        use std::cell::Cell;

        struct Declaration(Rc<Cell<usize>>, bool);
        impl Dating for Declaration {
            fn convert(&self, value: &Variable) -> Option<Variable> {
                if self.1 {
                    assert_eq!(value.to_value(), TEXT, "hidden declaration");
                    self.0.set(self.0.get() + 1);
                    return Some(date());
                }
                let converted = Variable::empty_object();
                converted.dot_insert("when", date());
                Some(converted)
            }

            fn within(&self, _: &str) -> Option<Rc<dyn Dating>> {
                None
            }

            fn record(&self) -> bool {
                !self.1
            }

            fn member(&self, path: &str) -> Option<Rc<dyn Dating>> {
                (path == "when").then(|| Rc::new(Self(self.0.clone(), true)) as Rc<dyn Dating>)
            }
        }

        let visits = Rc::new(Cell::new(0));
        let numbers = vec![7; 4097];
        let items = Column::new(Values::I64(&numbers));
        let list = List::leaf(
            Leaf::input(items, 4097),
            Rc::from([0, 1, 4097]),
            Rc::from([3]),
        );
        let raw = Leaf::input(Column::new(Values::Strs(&["hidden", TEXT])), 2);
        let object = |when| {
            Object::record(Data::from_fields(
                2,
                vec![("items".into(), list.clone()), ("when".into(), when)],
            ))
        };
        let pending = Dated::leaf(
            object(raw.clone()),
            2,
            Rc::new(Declaration(visits.clone(), false)),
        );
        let member = Dated::leaf(raw, 2, Rc::new(Declaration(visits.clone(), true)));
        let nullable = Leaf::nullable_record(object(member), Rc::from([2]));
        let spread = Leaf::scattered(pending, Rc::from([1, 4]), 5);
        let mixed = Leaf::stitched(
            vec![spread, nullable, Leaf::Any(Rc::from([date()]))],
            Rc::from([(0, 1), (1, 1), (0, 4), (1, 0), (2, 0), (0, 0)]),
        );
        let selected = mixed.pick(&Rc::from([0, 3, 1, 2, 5, 2, 4]));
        inspect::record_columns();
        let input = Normalizer::child(Leaf::masked(selected, &Rc::from([0b1111110])));
        let log = inspect::columns();
        assert_eq!(visits.get(), 3);
        assert!(!input.has_dating());
        assert!(!input.present_at(0) && !input.present_at(4));
        assert!(input.present_at(1) && input.null(1));
        assert_eq!(input.materialize(6).to_value(), TEXT);
        assert_eq!(work(&log, "date receiver rows projected"), 3, "{log:?}");
        assert_eq!(work(&log, "child date conversion"), 4, "{log:?}");
        for op in [
            "list items materialized",
            "woven cells",
            "structural receiver materialized",
        ] {
            assert_eq!(work(&log, op), 0, "{op} {log:?}");
        }
        for row in [2, 3, 5] {
            let (Leaf::Object(parent), at) = input.origin(row).unwrap() else {
                panic!("projected receiver")
            };
            let (base, ordinal) = parent.field_at(0).origin(at).unwrap();
            assert!(base.same(&list) && ordinal == 1);
            assert_eq!(parent.field_at(1).materialize(at).to_value(), TEXT);
        }
        let fields = [
            (
                "items",
                Column::new(Values::List {
                    offsets: &[0, 1, 4097],
                    child: (&items).into(),
                }),
            ),
            ("when", Column::new(Values::Strs(&["hidden", TEXT]))),
        ];
        let parent = Column::new(Values::Struct {
            fields: &fields,
            len: 2,
        });
        let primitive = Leaf::input(
            Column::new(Values::Dict {
                keys: &[0, 1, 1],
                values: (&parent).into(),
            }),
            3,
        );
        inspect::record_columns();
        assert!(!primitive.dynamic_storage());
        assert_eq!(work(&inspect::columns(), "date receiver plans bound"), 0);
        for (cold, picks) in [(1, [2, 1]), (0, [1, 2])] {
            let lazy = Dated::leaf(
                primitive.clone(),
                3,
                Rc::new(Declaration(visits.clone(), false)),
            );
            inspect::record_columns();
            let selected = Normalizer::child(lazy.pick(&Rc::from(picks)));
            let log = inspect::columns();
            assert_eq!(work(&log, "date receiver plans bound"), cold, "{log:?}");
            assert_eq!(work(&log, "date receiver rows projected"), 2, "{log:?}");
            assert_eq!(work(&log, "child date conversion"), 2, "{log:?}");
            assert_eq!(work(&log, "native object materialized"), 0, "{log:?}");
            assert_eq!(work(&log, "native list materialized"), 0, "{log:?}");
            let field = selected.stored_member("when").unwrap();
            for row in 0..2 {
                assert_eq!(field.materialize(row).to_value(), TEXT);
            }
            assert!(!selected.has_dating());
        }
        // A dense conversion has already exposed the effective value.
        // Splitting the original declaration now would discard its edits.
        let active = Dated::leaf(
            Object::record(Data::one("when".into(), Leaf::nulls(1))),
            1,
            Rc::new(Declaration(visits, false)),
        );
        let Leaf::Dated(declared) = &active else {
            unreachable!()
        };
        let value = declared.dense().materialize(0);
        value.dot_insert("added", Variable::Bool(true));
        let child = Normalizer::child(active.pick(&Rc::from([0])));
        assert_eq!(
            child.materialize(0).to_value(),
            json!({"when":TEXT,"added":true})
        );
    }

    #[test]
    fn masked_declarations_never_force_unselected_rows_even_on_a_dense_read() {
        struct Selected;
        impl Dating for Selected {
            fn convert(&self, value: &Variable) -> Option<Variable> {
                assert_eq!(value.to_value(), TEXT, "unselected declaration");
                Some(date())
            }

            fn within(&self, _: &str) -> Option<Rc<dyn Dating>> {
                None
            }
        }

        let raw = Leaf::input(Column::new(Values::Strs(&["hidden", TEXT, "other"])), 3);
        let declared = Dated::leaf(raw, 3, Rc::new(Selected)).pick(&Rc::from([2, 1, 0]));
        let masked = Leaf::masked(declared.clone(), &Rc::from([2]));
        let child = Normalizer::child(masked);
        assert!(!child.has_dating());
        assert_eq!(child.presence(3).unwrap(), vec![2]);
        let column = child.materialize_lane_column();
        assert!(!column.valid(0) && column.valid(1) && !column.valid(2));
        assert_eq!(column.variable(1).to_value(), TEXT);

        let missing = Leaf::input(
            Column::with_validity(Values::Strs(&["hidden", TEXT, "other"]), &[2], 0),
            3,
        );
        let picks = Rc::<[usize]>::from([2, 0]);
        let absent = Dated::leaf(missing.clone(), 3, Rc::new(Selected)).pick(&picks);
        for hidden in [
            Leaf::masked(declared.clone(), &Rc::from([0])),
            absent.clone(),
            Dated::leaf(missing.pick(&picks), 2, Rc::new(Selected)),
        ] {
            inspect::record_columns();
            let child = Normalizer::child(hidden);
            assert!(!child.has_dating());
            let dense = child.materialize_lane_column();
            for row in 0..child.len() {
                assert!(!child.present_at(row) && !dense.valid(row));
                assert_eq!(dense.variable(row), Variable::Null);
            }
            assert_eq!(work(&inspect::columns(), "child date conversion"), 0);
        }

        // Open the field itself too. An empty field mask cannot protect
        // a lazy payload from a subsequent request for a dense column.
        let records = Records::new(
            1,
            vec![0, 3],
            vec![1],
            vec![("when".into(), declared.clone(), Rc::from([0]))],
            None,
        );
        let packed = Normalizer::child(Leaf::Records(Rc::new(records)));
        assert!(!packed.has_dating());
        let field = &packed.record_view().unwrap().fields()[0].1;
        let dense = field.materialize_lane_column();
        assert!((0..3).all(|i| !dense.valid(i)));
        assert_eq!(packed.materialize(0).to_value(), json!([{}, {}, {}]));

        let null_list = List::packed(
            declared.clone(),
            Rc::from([0, 3]),
            ListMask::new(vec![0], Some(vec![1])),
        );
        let child = Normalizer::child(null_list);
        assert!(child.present_at(0) && child.null(0) && !child.has_dating());
        let Leaf::List(packed) = child else {
            panic!("lost packed list")
        };
        let dense = packed.child.materialize_lane_column();
        assert!((0..3).all(|i| !dense.valid(i)));

        // A stitch may contain a wholly unused piece, a selected missing
        // declaration and one visible date alongside a clean source.
        let clean = Leaf::input(Column::new(Values::I64(&[7])), 1);
        let pieces = vec![declared, absent, clean.clone()];
        for visible in [false, true] {
            let at = if visible { (0, 1) } else { (2, 0) };
            let mixed = Leaf::stitched(pieces.clone(), Rc::from([(1, 0), at, (2, 0)]));
            let child = Normalizer::child(mixed.pick(&Rc::from([2, 0, 1])));
            assert!(!child.has_dating());
            assert!(child.origin(0).unwrap().0.same(&clean));
            let column = child.materialize_lane_column();
            assert_eq!(column.variable(0).to_value(), 7);
            assert!(!child.present_at(1) && !column.valid(1));
            let last = if visible { json!(TEXT) } else { json!(7) };
            assert_eq!(column.variable(2).to_value(), last);
        }
    }

    #[test]
    fn packed_dates_follow_parent_spans_item_nulls_and_member_presence() {
        for visible in [false, true] {
            let cell = if visible { date() } else { Variable::Null };
            let field = Leaf::Any(Rc::from([date(), date(), date(), date(), cell, date()]));
            let parents = ListMask::new(vec![0b101], Some(vec![0b111]));
            let records = Records::new(
                3,
                vec![0, 1, 2, 5],
                parents.clone(),
                vec![("on".into(), field.clone(), Rc::from([0b11011]))],
                Some(Rc::from([0b01000])),
            );
            let list = List::packed(field, Rc::from([0, 1, 4, 5]), parents);
            for source in [Leaf::Records(Rc::new(records)), list] {
                let selected = Leaf::masked(source, &Rc::from([0b110]));
                if !visible {
                    unchanged(selected.clone(), 1);
                }
                inspect::record_columns();
                let mapped = Normalizer::child(selected.clone());
                let log = inspect::columns();
                assert_eq!(work(&log, "date source cells inspected"), 1);
                assert_eq!(work(&log, "child date conversion"), usize::from(visible));
                assert_eq!(work(&log, "record item objects"), 0);
                assert_eq!(work(&log, "list items materialized"), 0);
                assert!(!mapped.present_at(0));
                assert!(mapped.present_at(1) && mapped.null(1));
                let value = if visible { json!(TEXT) } else { json!(null) };
                let expected = match selected.record_view() {
                    Some(_) => json!([{}, null, {"on":value}]),
                    None => json!([value]),
                };
                assert_eq!(mapped.materialize(2).to_value(), expected);
                assert!(mapped.present_at(2));
            }
        }
    }
}
