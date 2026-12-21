//! Rebind the reached parents of a list with escaped receivers. Offsets
//! belong to this issue, because a lent array can change both length and
//! order. Keep one route per parent, never a cell or a key per item. A
//! directory with no raw fields makes Lane use its linked projections
//! even in the masked body behind a fold, tally or simple map.
use super::OccurrencePath;
use super::{
    mixed, Bits, BoundLayout, Census, Directory as Items, Handle, Keys, LaneRunner, LayoutSite,
    Leaf, ListParents, Origin, PackedList, PackedRead, Path, Projected, ProjectedItems, Projection,
    Records, Row, Target, Variable,
};
use crate::compiled::leaf::occurrence::Identity;
use ahash::HashMap;
use std::borrow::Cow;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::{LengthInput, LengthView};

type Array = Rc<RefCell<Vec<Variable>>>;

// Resolve from the innermost view out. A reorder retains both shells
// of a repeated child, while a parent that actually repeats *that same*
// shell can create a further independent occurrence of its own.
pub(super) type Duplicate = Option<(Identity, usize)>;
type Parent = (usize, Duplicate);

impl OccurrencePath {
    fn resolve(
        &self,
        at: usize,
        mut first: impl FnMut(Identity, Parent, usize) -> usize,
    ) -> Duplicate {
        let mut duplicate = None;
        for (coordinates, logical) in self.0.iter().rev() {
            if first(coordinates.id, (at, duplicate), *logical) != *logical {
                duplicate = Some((coordinates.id, *logical));
            }
        }
        duplicate
    }
}

#[derive(Debug, Default)]
pub(super) struct Selection {
    first: HashMap<Parent, usize>,
}

impl Selection {
    fn assign(&mut self, parent: Parent, logical: usize) -> usize {
        *self.first.entry(parent).or_insert(logical)
    }
}

// Admission can still reject a later mixed cell or an offset overflow.
// Stage only *new* coordinate assignments until every reached span fits.
#[derive(Default)]
struct Pending<'s, 'a> {
    selections: HashMap<(*const (), Identity), (Origin<'s, 'a>, Selection)>,
}

impl<'s, 'a> Pending<'s, 'a> {
    fn duplicate(
        &mut self,
        origin: Origin<'s, 'a>,
        owner: &Rc<()>,
        source: &Leaf<'_>,
        at: usize,
        row: usize,
    ) -> Duplicate {
        OccurrencePath::of(source, row).resolve(at, |id, parent, logical| {
            if origin.escaped(owner) {
                let aliases = origin.aliases().get().expect("live directory").borrow();
                if let Some(&first) = aliases
                    .selections
                    .get(&id)
                    .and_then(|s| s.first.get(&parent))
                {
                    return first;
                }
            }
            let key = (std::ptr::from_ref(origin.aliases()).cast(), id);
            let (_, staged) = self
                .selections
                .entry(key)
                .or_insert_with(|| (origin, Selection::default()));
            staged.assign(parent, logical)
        })
    }

    fn commit(self, owner: &Rc<()>) {
        for ((_, id), (origin, selection)) in self.selections {
            if let Some(cache) = origin.aliases().get() {
                let mut aliases = cache.borrow_mut();
                if aliases.owner.ptr_eq(&Rc::downgrade(owner)) {
                    match aliases.selections.get_mut(&id) {
                        Some(prior) => prior.first.extend(selection.first),
                        None => {
                            aliases.selections.insert(id, selection);
                        }
                    }
                }
            }
        }
    }
}

impl Origin<'_, '_> {
    pub(super) fn duplicate(self, at: usize, path: &OccurrencePath) -> Duplicate {
        path.resolve(at, |id, parent, logical| {
            self.aliases()
                .get()
                .expect("linked receiver")
                .borrow_mut()
                .selections
                .entry(id)
                .or_default()
                .assign(parent, logical)
        })
    }

    // Never reconstitute a row to inspect its current length.
    fn lent(self, owner: &Rc<()>, at: usize, duplicate: Duplicate) -> (Option<Array>, bool) {
        if !self.escaped(owner) {
            return (None, false);
        }
        let cache = self.aliases().get().expect("live directory").borrow();
        let Some(row) = cache.rows.get(&(at, duplicate)) else {
            return (None, false);
        };
        let array = match self {
            Origin::Packed(_) => row.list.upgrade(),
            Origin::Decoded(_) => row
                .items
                .get(&(0, 0))
                .and_then(Handle::get)
                .and_then(|list| list.as_array()),
        };
        (array, !row.items.is_empty())
    }
}

pub(crate) struct Lengths<'s, 'a> {
    source: &'s Leaf<'a>,
    owner: Rc<()>,
}

impl LengthView for Lengths<'_, '_> {
    fn length_input(&self, row: usize) -> LengthInput {
        if let Some((origin, at)) = self.source.escaped_origin(row) {
            if !origin.escaped(&self.owner) {
                return self.source.length_input(row);
            }
            let duplicate = origin.duplicate(at, &OccurrencePath::of(self.source, row));
            if let (Some(array), _) = origin.lent(&self.owner, at, duplicate) {
                Census::domain("packed live lengths", 1, 0);
                return LengthInput::Items(array.borrow().len());
            }
        }
        self.source.length_input(row)
    }
}

impl<'a> Leaf<'a> {
    pub(crate) fn live_lengths(&self, owner: &Rc<()>) -> Option<Lengths<'_, 'a>> {
        self.any_records(|origin| origin.escaped(owner))
            .then(|| Lengths {
                source: self,
                owner: owner.clone(),
            })
    }

    // A dedicated return normally shares its input. Install only still
    // observable receivers over the selected version, in result order.
    pub(crate) fn live_return(
        &self,
        owner: &Rc<()>,
        selected: Option<&[usize]>,
        output: Self,
    ) -> Self {
        if !self.any_records(|origin| origin.escaped(owner)) {
            return output;
        }
        let mut cells = Vec::new();
        for result in 0..output.len() {
            let row = selected.map_or(result, |rows| rows[result]);
            if let Some(value) = self.exposed_value(owner, row, |_| true) {
                cells.push((result, value));
            }
        }
        if cells.is_empty() {
            return output;
        }
        Census::domain("packed return overlays", cells.len(), 0);
        output.replace_present(output.len(), cells)
    }
}

fn member(mut value: Variable, keys: &[Arc<str>]) -> Variable {
    for key in keys {
        let Variable::Object(object) = value else {
            return Variable::Null;
        };
        value = object
            .borrow()
            .get_str(key)
            .cloned()
            .unwrap_or(Variable::Null);
    }
    value
}

impl Row {
    // Consult the outermost surviving ancestor first. If it no longer
    // contains the member, a detached child must not resurrect the key.
    fn inherited(
        &mut self,
        records: &Records<'_>,
        item: usize,
        path: &Path,
        keys: &[Arc<str>],
    ) -> Option<Variable> {
        if let Some(root) = self.items.get(&(item, 0)).and_then(Handle::get) {
            return Some(member(root, keys));
        }
        for (depth, slot) in path.slots.iter().enumerate() {
            if let Some(handle) = self.items.get(&(item, slot.id)) {
                let value = if let Some(value) = handle.get() {
                    value
                } else if matches!(handle, Handle::Nested(_)) && handle.exposed(&mut |_| true) {
                    // A native field may have lent just a grandchild.
                    // Reattach surviving handles to this field alone.
                    self.field(records.resolve(path), item)
                } else {
                    continue;
                };
                return Some(member(value, &keys[depth + 1..]));
            }
        }
        None
    }
}

struct Source<'s, 'a> {
    records: &'s Records<'a>,
    projection: BoundLayout<ProjectedItems>,
}

enum Route {
    Stored {
        source: usize,
        parent: usize,
        duplicate: Duplicate,
        start: usize,
        end: usize,
        live: bool,
    },
    Array(Array),
}

pub(super) struct Directory<'s, 'a> {
    read: &'s PackedRead,
    sources: Vec<Source<'s, 'a>>,
    rows: Vec<Route>,
}

impl Directory<'_, '_> {
    pub(super) fn projection(&self, site: u32) -> Option<Projection<'_>> {
        let paths = self.read.paths();
        let position = paths.binary_search_by_key(&site, |path| path.site).ok()?;
        Some(Projection {
            fields: paths[position].keys.len(),
            read: Projected::Receiver(position),
        })
    }

    pub(super) fn field(&self, at: usize, local: usize, projection: usize) -> Variable {
        let keys = &self.read.paths()[projection].keys;
        let (source, parent, duplicate, item, live) = match &self.rows[at] {
            Route::Array(items) => {
                Census::domain("packed live fields", 1, 0);
                return member(items.borrow()[local].clone(), keys);
            }
            Route::Stored {
                source,
                parent,
                duplicate,
                start,
                live,
                ..
            } => (
                &self.sources[*source],
                *parent,
                *duplicate,
                *start + local,
                *live,
            ),
        };
        let records = source.records;
        if records
            .nulled
            .as_ref()
            .is_some_and(|bits| Bits::get(bits, item))
        {
            return Variable::Null;
        }
        let path = &source.projection.paths[projection].1;
        let origin = Origin::Packed(records);
        if live {
            let mut cache = records.aliases.get().expect("live records").borrow_mut();
            if let Some(row) = cache.rows.get_mut(&(parent, duplicate)) {
                if let Some(value) = row.inherited(records, item, path, keys) {
                    Census::domain("packed live fields", 1, 0);
                    return value;
                }
            }
        }
        // Untouched items keep their physical scalar operand, including
        // projected validity. Never insert a row just to read a field.
        Census::domain("packed stored fields", 1, 0);
        let value = match &path.target {
            Target::Missing => return Variable::Null,
            Target::Direct => {
                let field = records.resolve(path);
                if !Bits::get(field.present, item) {
                    return Variable::Null;
                }
                field.column().variable(item)
            }
            Target::Receiver => origin
                .row(parent, duplicate)
                .field(records.resolve(path), item),
            _ => path.column(records).variable(item),
        };
        member(value, &keys[path.fields..])
    }

    pub(super) fn item(&self, at: usize, local: usize) -> Variable {
        match &self.rows[at] {
            Route::Array(items) => items.borrow()[local].clone(),
            Route::Stored {
                source,
                parent,
                duplicate,
                start,
                ..
            } => {
                let records = self.sources[*source].records;
                Origin::Packed(records)
                    .row(*parent, *duplicate)
                    .item(records, *start + local, true)
            }
        }
    }

    pub(super) fn list(&self, at: usize) -> Variable {
        match &self.rows[at] {
            Route::Array(items) => Variable::Array(items.clone()),
            Route::Stored {
                source,
                parent,
                duplicate,
                start,
                end,
                ..
            } => {
                let records = self.sources[*source].records;
                Origin::Packed(records)
                    .row(*parent, *duplicate)
                    .list(records, *start, *end)
            }
        }
    }
}

impl<'s, 'a> PackedList<'s, 'a> {
    pub(crate) fn live(
        source: &'s Leaf<'a>,
        read: &'s PackedRead,
        site: &LayoutSite<ProjectedItems>,
        selected: Option<&'s [usize]>,
        runner: &LaneRunner,
    ) -> Option<Self> {
        if read.item_keys() {
            return None;
        }
        let owner = runner.packed_owner();
        let count = selected.map_or(source.len(), <[usize]>::len);
        let mut rows = Vec::with_capacity(count);
        let mut offsets = Vec::with_capacity(count + 1);
        offsets.push(0i32);
        let mut sources = Vec::new();
        let mut slots = HashMap::default();
        let mut pending = Pending::default();
        let visit = |row| -> Option<i32> {
            let Some((base, at)) = source.origin(row) else {
                return Some(-1);
            };
            // A mixed selection may be the first read of a native list.
            // Bind only physical sources reached by this issue. Ownership
            // and duplicate assignments still wait for complete admission.
            if matches!(base, Leaf::Input(input) if input.column.items().is_some()) {
                base.native_receivers()?;
            }
            let (route, len) = if let Some((origin, parent)) = base.escaped_origin(at) {
                let duplicate = pending.duplicate(origin, owner, source, parent, row);
                let (array, live) = origin.lent(owner, parent, duplicate);
                if let Some(items) = array {
                    let len = items.borrow().len();
                    (Route::Array(items), len)
                } else {
                    let Origin::Packed(records) = origin else {
                        // The irregular adapter retains last-live label
                        // precedence and reattaches native descendants.
                        return None;
                    };
                    let Some((start, end)) = records.range(parent) else {
                        return Some(-1);
                    };
                    let source = *slots.entry(std::ptr::from_ref(records)).or_insert_with(|| {
                        let projection = records
                            .descriptor
                            .item_hints(site, || records.projected(read));
                        sources.push(Source {
                            records,
                            projection,
                        });
                        sources.len() - 1
                    });
                    let route = Route::Stored {
                        source,
                        parent,
                        duplicate,
                        start,
                        end,
                        live,
                    };
                    (route, end.checked_sub(start)?)
                }
            } else if base.stable_cells() || matches!(base, Leaf::List(_)) {
                let value = if matches!(base, Leaf::List(_)) {
                    source.lent_row(row)?
                } else {
                    base.materialize(at)
                };
                match value {
                    Variable::Null => return Some(-1),
                    Variable::Array(items) => {
                        let len = items.borrow().len();
                        (Route::Array(items), len)
                    }
                    _ => return None,
                }
            } else {
                return None;
            };
            let key = i32::try_from(rows.len()).ok()?;
            let end = offsets.last()?.checked_add(i32::try_from(len).ok()?)?;
            offsets.push(end);
            rows.push(route);
            Some(key)
        };
        let keys = match selected {
            Some(at) => Keys::Selected(mixed::Selected::bind(source.len(), at, visit)?),
            None => Keys::Owned((0..source.len()).map(visit).collect::<Option<Vec<_>>>()?),
        };
        for source in &sources {
            if source.projection.receivers {
                Origin::Packed(source.records).begin(owner);
            }
        }
        pending.commit(owner);
        Census::domain("packed routed parents", rows.len(), size_of::<Route>());
        // A capture in another parent must not demote a wholly untouched
        // selection to scalar callbacks or inhibit a typed segmented fold.
        if let [binding] = sources.as_slice() {
            if rows
                .iter()
                .all(|row| matches!(row, Route::Stored { live: false, .. }))
                && source.list_base().and_then(Leaf::bound_receivers).is_some()
            {
                Census::domain("packed unchanged parents", rows.len(), 0);
                return Self::bind(source, binding.records, read, site, runner);
            }
        }
        Some(Self {
            exposure: read.access(),
            parents: ListParents {
                offsets: Cow::Owned(offsets),
                keys: Some(keys),
                validity: None,
                selected_mask: None,
            },
            directory: Items::Live(Directory {
                read,
                sources,
                rows,
            }),
        })
    }
}
