//! A Column is a public capability. Even a validity mask cannot hide a
//! borrowed Variable from a caller inspecting the underlying Values::Any.
//! Establish ownership before exporting a row, column or record view, or
//! retaining mutable operands for a later trace reader.
use super::super::observation::movement;
use super::super::Domain;
use super::{contains_handles, detach, masked, Copies, Data, Leaf, Rc, Variable};
use crate::compiled::census::Census;
use crate::compiled::core::list::{Offsets, Positions};
use crate::compiled::leaf::{Bits, List, ListMask, NativeRows, ObservedRows, Occurrences, Records};
use crate::compiled::shred::Members;
use std::ops::Range;
use zen_types::path::DotPath;

#[derive(Clone, Copy)]
enum Destination {
    Output,
    Snapshot,
    Observation,
    History,
}

// Visit only physical leaves with mutable payloads. All positions reached
// through one outer row, even through nested lists, share a single memo.
// Changing a leaf also discards caches containing the original handles.
enum Transfer<'a> {
    Sealed(Leaf<'a>),
    Buffer(Leaf<'a>),
    Selected(Vec<Variable>, Option<Vec<u64>>, Option<Box<Overlay<'a>>>),
    Captures(Leaf<'a>, Rc<[usize]>, Box<Self>),
    Records(Rc<Records<'a>>, Vec<(usize, Self)>),
    List(Rc<[i32]>, ListMask, Box<Self>, Option<Box<ObservedRows>>),
    Object(Box<Data<'a>>, Vec<(usize, Self)>),
}

// Nested records are never host projection sites. In particular, when
// an indexed return retains one stored receiver beside structural items,
// the remaining items can be transferred one member column at a time.
#[derive(Clone, Copy)]
enum Site {
    Host,
    Root,
    Member,
}

impl Site {
    fn project(self, object: &super::Object<'_>) -> bool {
        match self {
            Self::Host => false,
            Self::Root => object.fields().any(|(_, field)| field.reconstructs_at("")),
            Self::Member => true,
        }
    }
}

// A conditional write can leave several packed layouts, explicit receiver
// cells and holes in one column. Each structural piece gets *only* its
// winning rows, in encounter order. Its fields may in turn be overlays.
// The last piece is reserved for the compact, opaque slots in Selected.
struct Overlay<'a> {
    pieces: Vec<Transfer<'a>>,
    locations: Vec<(usize, usize)>,
}

struct Winners<'s, 'a> {
    source: &'s Leaf<'a>,
    outputs: Vec<usize>,
    inputs: Vec<usize>,
}

impl<'a> Winners<'_, 'a> {
    fn project(&mut self, leaf: &Leaf<'a>, site: Site) -> Result<Option<Leaf<'a>>, ()> {
        let mut rows = || Rc::<[usize]>::from(std::mem::take(&mut self.inputs));
        let view = match self.source {
            Leaf::Records(_) | Leaf::List(_) => {
                // Loaned shells were excluded before grouping. For immutable
                // items keep the original spans and select just the winning
                // parents on a fresh directory. Repeated picks can still
                // acquire independent shells after the transfer.
                let compact = match self.source {
                    Leaf::List(list) if list.child.known_scalar() => List::packed(
                        list.child.clone(),
                        list.offsets.clone(),
                        list.parents.clone(),
                    )
                    .pick(&rows()),
                    source => source.borrow_rows(&rows()).transfer_spans()?.ok_or(())?,
                };
                Census::domain("transfer packed parents", self.outputs.len(), 0);
                compact
            }
            Leaf::Object(object) if site.project(object) => {
                let occurrences = if object.plain_lists() {
                    leaf.member_occurrences(&self.outputs)
                } else {
                    Occurrences::Borrowed
                };
                let data = object.project_rows(&Positions::Rows(rows()), &occurrences);
                Census::domain("transfer structural items", self.outputs.len(), 0);
                super::Object::record(data)
            }
            Leaf::Input(input)
                if !matches!(site, Site::Host)
                    && matches!(input.column.values, zen_expression::lane::Values::Struct { fields, .. }
                    if matches!(site, Site::Member)
                        || fields.iter().any(|(_, field)| NativeRows::structural(*field))) =>
            {
                let data = Data::native_record(self.source, "", None, Some(&rows())).ok_or(())?;
                Census::domain("transfer native records", self.outputs.len(), 0);
                super::Object::record(data)
            }
            Leaf::Input(_) | Leaf::Typed(_)
                if self
                    .source
                    .native_storage()
                    .is_some_and(|col| col.items().is_some()) =>
            {
                Domain::transfer_list(&self.source.borrow_rows(&rows())).ok_or(())?
            }
            _ => return Ok(None),
        };
        Ok(Some(view))
    }
}

impl<'a> Overlay<'a> {
    fn bind(
        leaf: &Leaf<'a>,
        hidden: &[&str],
        destination: Destination,
        site: Site,
    ) -> Option<(Self, usize)> {
        let mut groups = Vec::<Winners<'_, 'a>>::new();
        let mut slots = ahash::HashMap::default();
        let mut pieces = Vec::new();
        let mut hole = None;
        let mut locations = vec![(usize::MAX, 0); leaf.len()];
        let exposed = leaf.exposed_lists();
        for (row, location) in locations.iter_mut().enumerate() {
            let Some((source, at)) = leaf.origin(row) else {
                let empty = *hole.get_or_insert_with(|| {
                    pieces.push(Transfer::Sealed(Leaf::nulls(1)));
                    pieces.len() - 1
                });
                *location = (empty, 0);
                continue;
            };
            // A live outer shell supersedes its entire original span.
            // Resolve it through the original occurrence path before
            // grouping. A sibling gather can have the same physical row.
            if matches!(source, Leaf::Dated(_))
                || source.stable_cells()
                || exposed && matches!(source, Leaf::List(_)) && leaf.lent_row(row).is_some()
            {
                continue;
            }
            let slot = *slots.entry(std::ptr::from_ref(source)).or_insert_with(|| {
                groups.push(Winners {
                    source,
                    outputs: Vec::new(),
                    inputs: Vec::new(),
                });
                groups.len() - 1
            });
            groups[slot].outputs.push(row);
            groups[slot].inputs.push(at);
        }
        for mut group in groups {
            let slot = pieces.len();
            let observed = match (destination, group.source) {
                (Destination::Observation, Leaf::List(list)) => list
                    .observations(&group.inputs, |field| {
                        !field.can_lend() && !contains_handles(field)
                    }),
                _ => None,
            };
            match group.project(leaf, site) {
                Ok(Some(view)) => {
                    for (local, row) in group.outputs.into_iter().enumerate() {
                        locations[row] = (slot, local);
                    }
                    let mut piece = Transfer::projected(view, hidden, destination, site);
                    if let Transfer::List(_, _, _, rows) = &mut piece {
                        *rows = observed;
                    }
                    pieces.push(piece);
                    continue;
                }
                // Unsupported spans and layered native declarations keep
                // the original cell semantics, just for their own rows.
                Err(()) => continue,
                Ok(None) => {}
            }
            // For a flat receiver or host projection, retain cold rows
            // behind the route. An exposed occurrence or a structural
            // key to clean requires the effective logical cell.
            let source = group.source;
            if source.plain_lists() && exposed
                || !hidden.is_empty() && source.reconstructs_at("") && source.holds_key(hidden)
            {
                continue;
            }
            let mut used = false;
            let dynamic = source.receiver_storage();
            for (&row, at) in group.outputs.iter().zip(group.inputs) {
                if !dynamic || !super::super::identity::stores_handle(source, at) {
                    locations[row] = (slot, at);
                    used = true;
                }
            }
            if used {
                pieces.push(Transfer::sealed(source.clone()));
            }
        }
        if pieces.is_empty() {
            return None;
        }
        let mut count = 0;
        for location in &mut locations {
            if location.0 == usize::MAX {
                *location = (pieces.len(), count);
                count += 1;
            }
        }
        Census::domain(
            "transfer routed rows",
            locations.len(),
            size_of::<(usize, usize)>(),
        );
        Some((Self { pieces, locations }, count))
    }

    // Most top-level calls visit a single winner. A nested item range
    // can alternate between many pieces. Dispatch consecutive runs, so
    // work depends on reached rows, never pieces times parent count.
    fn append<'v>(
        &'v mut self,
        rows: Range<usize>,
        request: &mut Request<'_>,
        pending: &mut Pending<'v>,
    ) {
        let mut locations = &self.locations[rows];
        if let &[(piece, at)] = locations {
            if let Some(child) = self.pieces.get_mut(piece) {
                child.append(at..at + 1, request, pending, unchanged);
            }
            return;
        }
        while let Some((&(piece, start), rest)) = locations.split_first() {
            locations = rest;
            let Some(child) = self.pieces.get_mut(piece) else {
                continue;
            };
            if matches!(child, Transfer::Sealed(_)) {
                continue;
            }
            let mut end = start + 1;
            while locations.first() == Some(&(piece, end)) {
                locations = &locations[1..];
                end += 1;
            }
            // A later run may reborrow this same piece. Flush only its
            // exclusive-slot candidates. Copies remain pinned to the
            // current request across runs, levels and other fields.
            let mut local = Pending::new();
            child.append(start..end, request, &mut local, unchanged);
            request.resolve(&mut local);
        }
    }

    fn finish(self, owned: Leaf<'a>, destination: Destination) -> Leaf<'a> {
        let mut sources: Vec<_> = self
            .pieces
            .into_iter()
            .map(|piece| piece.finish(destination))
            .collect();
        if owned.len() != 0 {
            sources.push(owned);
        }
        Leaf::borrowed_route(sources, self.locations.into())
    }
}

impl<'a> Transfer<'a> {
    fn sealed(mut leaf: Leaf<'a>) -> Self {
        leaf.seal_lists();
        Self::Sealed(leaf)
    }

    // A projection can exclude the last handle in the backing storage.
    // Even when it needs no further work the compact view must replace
    // the old one. A public reader can inspect raw values behind masks.
    fn projected(view: Leaf<'a>, hidden: &[&str], destination: Destination, site: Site) -> Self {
        Self::bind(&view, view.len(), hidden, destination, site)
            .unwrap_or_else(|| Self::sealed(view))
    }

    // Both the outer frame and a structural object own their field
    // directory. Seal cold siblings here without entering the row loop.
    fn fields(
        data: &mut Data<'a>,
        hidden: &[&str],
        destination: Destination,
        site: Site,
    ) -> Vec<(usize, Self)> {
        let rows = data.rows;
        data.fields
            .values_mut()
            .enumerate()
            .filter_map(|(i, (_, leaf))| {
                if let Some(transfer) = Self::bind(leaf, rows, hidden, destination, site) {
                    Some((i, transfer))
                } else {
                    leaf.seal_lists();
                    None
                }
            })
            .collect()
    }

    fn bind(
        leaf: &Leaf<'a>,
        rows: usize,
        hidden: &[&str],
        destination: Destination,
        site: Site,
    ) -> Option<Self> {
        // A physical tail beyond the enclosing list is not an additional
        // request. Never export it unvisited, even behind a presence mask.
        let len = leaf.len();
        if len != rows {
            let live = |i| i < len && leaf.present_at(i);
            let present = Bits::of(rows, live);
            let values = (0..rows)
                .map(|i| {
                    if live(i) {
                        leaf.materialize(i)
                    } else {
                        Variable::Null
                    }
                })
                .collect();
            return Some(Self::Selected(values, Some(present), None));
        }
        // An unchanged receiver in a mapped sibling occupies one sorted
        // override. Its surrounding item columns can stay in place even
        // when both outputs share those receivers. Seal unopened list
        // directories separately so a later loan cannot edit the output.
        if matches!(site, Site::Member) {
            if let Some((base, positions, cells)) = leaf.captured_objects() {
                if !contains_handles(base) && (hidden.is_empty() || !base.holds_key(hidden)) {
                    Census::domain("transfer captured items", positions.len(), 0);
                    let changes = Self::projected(cells.clone(), hidden, destination, site);
                    let base = base.fresh_lists().unwrap_or_else(|| base.clone());
                    return Some(Self::Captures(base, positions.clone(), Box::new(changes)));
                }
            }
        }
        let mutable = || match (destination, leaf) {
            // A capture can only reach these aligned winners. Publication
            // still checks the entire backing storage for public readers.
            (
                Destination::Observation | Destination::History | Destination::Snapshot,
                Leaf::Stitched(route),
            ) if route.aligned_lists() => {
                leaf.receiver_storage() && super::super::identity::selected_handles(leaf)
            }
            (
                Destination::Observation | Destination::History | Destination::Snapshot,
                Leaf::Picked(_),
            ) => super::super::identity::selected_handles(leaf),
            _ => contains_handles(leaf),
        };
        match leaf {
            Leaf::Object(object)
                if matches!(destination, Destination::History)
                    || !matches!(site, Site::Host) && leaf.exposed_lists()
                    || site.project(object)
                    || matches!(destination, Destination::Output)
                        && !hidden.is_empty()
                        && object.fields().any(|(name, _)| {
                            hidden.contains(&DotPath::unescape(super::head(name)).as_ref())
                        }) =>
            {
                if matches!(destination, Destination::History) && !contains_handles(leaf) {
                    return None;
                }
                // Never descend into hidden parent history. A hidden key
                // below a dotted parent can also be its only evidence of
                // presence, so retain the established cleaning rule there.
                let mut data = object.snapshot().clone();
                let keep =
                    |path: &str| !hidden.contains(&DotPath::unescape(super::head(path)).as_ref());
                let before = data.fields.len();
                if !hidden.is_empty() {
                    data.fields.retain(|(path, _)| keep(path));
                    if let Some(order) = &mut data.order {
                        order.retain(|(path, _)| keep(path));
                    }
                    if data.fields.iter().any(|(path, _)| {
                        path.split('.')
                            .skip(1)
                            .any(|key| hidden.contains(&DotPath::unescape(key).as_ref()))
                    }) {
                        return Some(Self::selected(leaf, None));
                    }
                    Census::domain(
                        "record hidden fields removed",
                        before - data.fields.len(),
                        0,
                    );
                }
                let changes = Self::fields(&mut data, hidden, destination, Site::Member);
                (before != data.fields.len() || !changes.is_empty())
                    .then(|| Self::Object(Box::new(data), changes))
            }
            _ if leaf.exposed_lists() => Some(Self::selected(
                leaf,
                Overlay::bind(leaf, hidden, destination, site),
            )),
            Leaf::Records(records) => {
                if records.offsets().first() != Some(&0) {
                    return Some(Self::selected(leaf, None));
                }
                if !hidden.is_empty() {
                    if let Some(visible) = records.retain_fields(|path| {
                        !hidden.contains(&DotPath::unescape(super::head(path)).as_ref())
                    }) {
                        Census::domain(
                            "record hidden fields removed",
                            records.fields().len() - visible.fields().len(),
                            0,
                        );
                        return Some(Self::projected(
                            Leaf::Records(Rc::new(visible)),
                            hidden,
                            destination,
                            site,
                        ));
                    }
                    // A nested hidden member may be the only evidence of
                    // a present, empty dotted parent. Retain that parent.
                    if records.fields().iter().any(|(key, _, _)| {
                        key.as_str()
                            .split('.')
                            .skip(1)
                            .any(|k| hidden.contains(&DotPath::unescape(k).as_ref()))
                    }) {
                        return Some(Self::selected(leaf, None));
                    }
                }
                let fields: Vec<_> = records
                    .fields()
                    .iter()
                    .enumerate()
                    .filter_map(|(i, (_, value, _))| {
                        let field =
                            Self::bind(value, records.count(), hidden, destination, Site::Member)?;
                        Some((i, field))
                    })
                    .collect();
                (!fields.is_empty()).then(|| Self::Records(records.clone(), fields))
            }
            Leaf::List(list) => {
                if list.offsets.first() != Some(&0) {
                    return Some(Self::selected(leaf, None));
                }
                let count = list.offsets[rows] as usize;
                let child = Self::bind(&list.child, count, hidden, destination, Site::Member)?;
                Some(Self::List(
                    list.offsets.clone(),
                    list.parents.clone(),
                    Box::new(child),
                    None,
                ))
            }
            Leaf::Dated(dated) => Self::bind(dated.dense(), rows, hidden, destination, site),
            // A sparse frozen result owns only its selected positions.
            // Inspect those origins before asking for a dense date column
            // or scanning dynamic cells elsewhere in a shared buffer.
            Leaf::Picked(_) | Leaf::Scattered(_) | Leaf::Masked(_) | Leaf::Stitched(_)
                if leaf.has_dating() =>
            {
                Some(Self::selection(leaf, hidden, destination, site))
            }
            _ if leaf.scalar() => None,
            // Never search through dynamic history. Detachment below drops
            // hidden keys before processing their values. Structural native
            // keys also need cleaning when there are no mutable handles.
            _ if !mutable() && (hidden.is_empty() || !leaf.holds_key(hidden)) => None,
            Leaf::Any(_) | Leaf::Typed(_)
                if matches!(destination, Destination::Output) && leaf.stable_cells() =>
            {
                Some(Self::Buffer(leaf.clone()))
            }
            _ => Some(Self::selection(leaf, hidden, destination, site)),
        }
    }

    fn selection(leaf: &Leaf<'a>, hidden: &[&str], destination: Destination, site: Site) -> Self {
        // A uniform selection needs just one offsets directory. A route
        // with different sources needs a compact directory per winner.
        match leaf.transfer_spans() {
            Ok(Some(view)) => return Self::projected(view, hidden, destination, site),
            Err(()) => return Self::selected(leaf, None),
            Ok(None) => {}
        }
        if leaf.reconstructs_object() || leaf.routed_container() {
            return Self::selected(leaf, Overlay::bind(leaf, hidden, destination, site));
        }
        if !leaf.has_dating() {
            if let Some(list) = Domain::transfer_list(leaf) {
                return Self::projected(list, hidden, destination, site);
            }
        }
        Self::selected(leaf, None)
    }

    // Always seal a selection in logical coordinates. A repeated position
    // has a handle per occurrence and unselected backing cells are absent.
    // A sparse overlay keeps structural cells in their original columns.
    fn selected(leaf: &Leaf<'a>, overlay: Option<(Overlay<'a>, usize)>) -> Self {
        let present = leaf.presence(leaf.len());
        let (values, overlay) = match overlay {
            Some((overlay, count)) => {
                let mut values = Vec::with_capacity(count);
                for (i, &(piece, _)) in overlay.locations.iter().enumerate() {
                    if piece == overlay.pieces.len() {
                        values.push(leaf.materialize(i));
                    }
                }
                (values, Some(Box::new(overlay)))
            }
            None => ((0..leaf.len()).map(|i| leaf.materialize(i)).collect(), None),
        };
        Self::Selected(values, present, overlay)
    }

    // Release the physical sources and their caches before isolating the
    // first request. Another field can own the last reference to a result.
    fn consume(&mut self, empty: &Leaf<'a>) {
        match self {
            Self::Object(data, fields) => {
                for (slot, field) in fields {
                    *data.fields.leaf_mut(*slot) = empty.clone();
                    field.consume(empty);
                }
            }
            Self::Records(records, fields) => {
                if let Some(records) = Rc::get_mut(records) {
                    records.release_payloads(fields.iter().map(|(slot, _)| *slot), empty);
                }
                for (_, field) in fields {
                    field.consume(empty);
                }
            }
            Self::List(_, _, child, _) | Self::Captures(_, _, child) => child.consume(empty),
            Self::Buffer(source) => {
                if source.unique_cells().is_none() {
                    *self = Self::selected(source, None);
                }
            }
            Self::Selected(_, _, Some(overlay)) => {
                for piece in &mut overlay.pieces {
                    piece.consume(empty);
                }
            }
            Self::Selected(_, _, None) | Self::Sealed(_) => {}
        }
    }

    fn append<'v>(
        &'v mut self,
        rows: Range<usize>,
        request: &mut Request<'_>,
        pending: &mut Pending<'v>,
        mut project: impl FnMut(usize, Variable) -> Variable,
    ) {
        // Internal list offsets are rebased and monotone. The complete
        // physical range, including masked items, is public in records().
        let children = |offsets: &[i32]| offsets[rows.start] as usize..offsets[rows.end] as usize;
        match self {
            Self::Object(_, fields) => {
                for (_, field) in fields {
                    field.append(rows.clone(), request, pending, unchanged);
                }
            }
            Self::Records(records, fields) => {
                let items = children(records.offsets());
                for (_, field) in fields {
                    field.append(items.clone(), request, pending, unchanged);
                }
            }
            Self::List(offsets, _, child, _) => {
                child.append(children(offsets), request, pending, unchanged)
            }
            Self::Captures(_, positions, cells) => {
                let lo = positions.partition_point(|&i| i < rows.start);
                let hi = lo + positions[lo..].partition_point(|&i| i < rows.end);
                if lo != hi {
                    cells.append(lo..hi, request, pending, unchanged);
                }
            }
            Self::Buffer(leaf) => {
                let cells = leaf.unique_cells().expect("exclusive output buffer");
                for value in &mut cells[rows] {
                    request.isolate(value, pending);
                }
            }
            Self::Sealed(_) => {}
            Self::Selected(values, _, overlay) => {
                // Selection and overlay both pack owned slots in logical
                // order. Each mutable slot can enter the request only once.
                let mut values = values.iter_mut();
                let mut next = 0;
                for i in rows.clone() {
                    let at = if let Some(overlay) = overlay.as_ref() {
                        let (piece, at) = overlay.locations[i];
                        if piece < overlay.pieces.len() {
                            continue;
                        }
                        at
                    } else {
                        i
                    };
                    let value = values.nth(at - next).expect("packed output slot");
                    next = at + 1;
                    *value = project(i, std::mem::replace(value, Variable::Null));
                    request.isolate(value, pending);
                }
                if let Some(overlay) = overlay {
                    overlay.append(rows, request, pending);
                }
            }
        }
    }

    fn finish(self, destination: Destination) -> Leaf<'a> {
        match self {
            Self::Sealed(leaf) => leaf,
            Self::Captures(base, positions, cells) => {
                base.with_captures(positions, cells.finish(destination))
            }
            Self::Object(mut data, fields) => {
                for (slot, change) in fields {
                    *data.fields.leaf_mut(slot) = change.finish(destination);
                }
                super::Object::record(*data)
            }
            Self::Buffer(leaf) => {
                Census::domain("output cells transferred", leaf.len(), 0);
                leaf
            }
            Self::Selected(values, present, overlay) => {
                let count = values.len();
                let width = size_of::<Variable>();
                match destination {
                    Destination::Output => Census::domain("output cells adapted", count, width),
                    Destination::Snapshot => Census::domain("snapshot cells adapted", count, width),
                    Destination::Observation => movement("trace frozen cells", count, width),
                    Destination::History => Census::domain("history detached cells", count, width),
                }
                Self::assembled(values, present, overlay, destination)
            }
            Self::List(offsets, parents, child, observed) => {
                let mut value = List::packed(child.finish(destination), offsets, parents);
                if let (Some(rows), Leaf::List(list)) = (observed, &mut value) {
                    Rc::get_mut(list).expect("fresh list").observed = Some(rows);
                }
                value
            }
            Self::Records(records, fields) => {
                let mut changes = fields.into_iter().peekable();
                let mut slot = 0;
                let result = records.map_fields(|leaf, _| {
                    let i = slot;
                    slot += 1;
                    match changes.next_if(|(index, _)| *index == i) {
                        Some((_, field)) => field.finish(destination),
                        None => leaf.fresh_lists().unwrap_or(leaf),
                    }
                });
                Leaf::Records(Rc::new(result.expect("changed record field")))
            }
        }
    }

    fn assembled(
        values: Vec<Variable>,
        present: Option<Vec<u64>>,
        overlay: Option<Box<Overlay<'a>>>,
        destination: Destination,
    ) -> Leaf<'a> {
        let output = Leaf::Any(values.into());
        let output = match overlay {
            Some(overlay) => overlay.finish(output, destination),
            None => output,
        };
        match present {
            Some(bits) => masked(output, bits),
            None => output,
        }
    }
}

fn unchanged(_: usize, value: Variable) -> Variable {
    value
}

struct Request<'h> {
    hidden: &'h [&'h str],
    copies: Copies,
    transferred: usize,
    output: bool,
    probed: usize,
    aliased: usize,
}

// Only the first shared handles below already exclusive storage qualify.
// Hold their actual output slots, never clones that inflate the owner count.
// Flush in encounter order at inline capacity, even for very wide lists.
type Slots<T> = smallvec::SmallVec<[T; 8]>;
type Pending<'v> = Slots<Option<&'v mut Variable>>;

fn shared(value: &mut Variable) -> bool {
    match value {
        Variable::Object(o) => Rc::get_mut(o).is_none(),
        Variable::Array(a) => Rc::get_mut(a).is_none(),
        _ => false,
    }
}

impl Request<'_> {
    fn root(&mut self, value: &mut Variable) {
        let mut pending = Pending::new();
        self.isolate(value, &mut pending);
        self.resolve(&mut pending);
    }

    fn resolve(&mut self, pending: &mut Pending<'_>) {
        if !pending.is_empty() {
            self.resolve_shared(pending);
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn resolve_shared(&mut self, pending: &mut Pending<'_>) {
        self.probed += pending.len();
        let mut slots = pending.as_mut_slice();
        while let Some((next, tail)) = slots.split_first_mut() {
            slots = tail;
            let Some(first) = next.take() else { continue };
            // Leave a hole for each consumed alias. Unrelated candidates
            // retain their exact encounter order, including across flushes.
            let mut aliases = Slots::new();
            for candidate in &mut *slots {
                let same = match (&*first, candidate.as_deref()) {
                    (Variable::Object(a), Some(Variable::Object(b))) => Rc::ptr_eq(a, b),
                    (Variable::Array(a), Some(Variable::Array(b))) => Rc::ptr_eq(a, b),
                    _ => false,
                };
                if same {
                    let slot = candidate.take().unwrap();
                    *slot = Variable::Null;
                    aliases.push(slot);
                }
            }
            // With the local duplicates out of the way, get_mut is the
            // proof. Another row, a weak owner, a back edge or an earlier
            // detach memo pin all prevent transfer. Only a proven parent
            // can start a new group for its children.
            if shared(first) {
                *first = detach(first, &mut self.copies, self.hidden, &mut Variable::clone);
            } else {
                self.aliased += usize::from(!aliases.is_empty());
                self.root(first);
            }
            for slot in aliases {
                *slot = first.clone();
            }
        }
        pending.clear();
    }

    // The graph row adapter and native columns construct fresh shells.
    // Transfer them directly and visit only their mutable descendants.
    // A borrowed field must be copied even if its parent was unique.
    #[inline]
    fn isolate<'v>(&mut self, slot: &'v mut Variable, pending: &mut Pending<'v>) {
        if matches!(slot, Variable::Object(_) | Variable::Array(_)) {
            self.isolate_container(slot, pending);
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn isolate_container<'v>(&mut self, slot: &'v mut Variable, pending: &mut Pending<'v>) {
        // Move the slot out of the stack-growth closure for the full row lifetime.
        let value = slot;
        if shared(value) {
            if self.output {
                if pending.len() == pending.capacity() {
                    self.resolve_shared(pending);
                }
                pending.push(Some(value));
            } else {
                *value = detach(value, &mut self.copies, self.hidden, &mut Variable::clone);
            }
            return;
        }
        match value {
            Variable::Object(object) => {
                self.transferred += 1;
                let fields = Rc::get_mut(object).unwrap().get_mut();
                for key in self.hidden {
                    fields.remove_str(key);
                }
                for child in fields.values_mut() {
                    self.isolate(child, pending);
                }
            }
            Variable::Array(items) => {
                self.transferred += 1;
                for child in Rc::get_mut(items).unwrap().get_mut() {
                    self.isolate(child, pending);
                }
            }
            _ => {}
        }
    }
}

fn report(rows: usize, containers: usize, slots: usize, request: &Request<'_>) {
    if request.probed != 0 {
        Census::domain("output shared slots inspected", request.probed, 0);
    }
    if request.aliased != 0 {
        Census::domain("output aliased containers transferred", request.aliased, 0);
    }
    if request.transferred != 0 {
        Census::domain("output containers transferred", request.transferred, 0);
    }
    if containers != 0 {
        Census::domain("output rows isolated", rows, 0);
        Census::domain("output containers copied", containers, 0);
        Census::domain(
            "output container slots copied",
            slots,
            size_of::<Variable>(),
        );
    }
}

impl Data<'_> {
    // Row reconstruction creates fresh shells for native records and
    // lists. A tree with no stored handles and no hidden keys needs no
    // second traversal after the caller has built those shells.
    pub(crate) fn requires_isolation(&self, hidden: &[&str]) -> bool {
        self.fields.iter().any(|(path, leaf)| {
            path.split('.')
                .any(|k| hidden.contains(&DotPath::unescape(k).as_ref()))
                || !leaf.scalar() && (contains_handles(leaf) || leaf.holds_key(hidden))
        })
    }

    pub(crate) fn isolate_rows<E>(values: &mut [Result<Variable, E>], hidden: &[&str]) {
        Destination::Output.copy_rows(values.len(), hidden, |row, request| {
            if let Ok(value) = &mut values[row] {
                request.root(value);
            }
        });
    }

    pub(crate) fn public_value(mut value: Variable, hidden: &[&str]) -> Variable {
        Destination::Output.copy_rows(1, hidden, |_, request| request.root(&mut value));
        value
    }

    pub(crate) fn snapshot(&self) -> Self {
        let mut snapshot = self.clone();
        snapshot.transfer(&[], Destination::Snapshot);
        snapshot
    }

    // An escaping read must not share any stored handle with a future
    // writer. Isolate the actual mutable fields with the same per-request
    // memo, retaining the immutable shell and every typed sibling.
    pub fn private(mut self) -> Self {
        self.transfer(&[], Destination::History);
        self
    }

    pub(crate) fn isolate_output(&mut self, hidden: &[&str]) {
        self.transfer(hidden, Destination::Output);
    }

    fn transfer(&mut self, hidden: &[&str], destination: Destination) {
        let mut work = Transfer::fields(self, hidden, destination, Site::Root);
        if work.is_empty() {
            return;
        }
        if matches!(destination, Destination::Output) {
            let empty = Leaf::nulls(0);
            for (i, _) in &work {
                *self.fields.leaf_mut(*i) = empty.clone();
            }
            for (_, transfer) in &mut work {
                transfer.consume(&empty);
            }
        }
        destination.copy_fields(self.rows, hidden, &mut work);
        for (i, transfer) in work {
            *self.fields.leaf_mut(i) = transfer.finish(destination);
        }
    }
}

impl Leaf<'_> {
    // Expanded typed lists already have distinct occurrences. A dynamic
    // Lane result can hold real mutable handles, shared by several outputs.
    // Copy only those fields, using one memo per logical caller.
    pub(in crate::compiled::runtime) fn isolate_repeats(values: &mut [Self], rows: usize) {
        let destination = Destination::Snapshot;
        let mut work = Vec::new();
        for (slot, leaf) in values.iter().enumerate() {
            if leaf.known_scalar() || leaf.immutable_scalar_list() {
                continue;
            }
            if let Some(transfer) = Transfer::bind(leaf, rows, &[], destination, Site::Root) {
                work.push((slot, transfer));
            }
        }
        if work.is_empty() {
            return;
        }
        destination.copy_fields(rows, &[], &mut work);
        for (slot, transfer) in work {
            values[slot] = transfer.finish(destination);
        }
    }

    // The only handle-bearing column of a plain request. Keep the normal
    // snapshot even on rejection. Shared container identity short-circuits
    // V1 equality, so it must never hide a call into an opaque descendant.
    pub(in crate::compiled::runtime) fn request_snapshot(&self) -> Option<(Self, bool)> {
        self.shared_snapshot(Destination::Snapshot, None)
    }

    pub(in crate::compiled::runtime) fn item_snapshot(
        &self,
        offsets: &Offsets,
    ) -> Option<(Self, bool)> {
        self.shared_snapshot(Destination::Observation, Some(offsets))
    }

    fn shared_snapshot(
        &self,
        destination: Destination,
        offsets: Option<&Offsets>,
    ) -> Option<(Self, bool)> {
        let zen_expression::lane::Values::Any(values) = self.native_storage()?.values else {
            return None;
        };
        if values.len() < self.len() {
            return None;
        }
        let Some(mut transfer) = Transfer::bind(self, self.len(), &[], destination, Site::Root)
        else {
            // Scalar-only Any columns still use the scalar request proof.
            return Some((self.clone(), false));
        };
        let Transfer::Selected(cells, _, None) = &mut transfer else {
            return None;
        };
        let mut opaque = false;
        let mut detached = false;
        // An item field can contain aliases between siblings of one
        // parent. Preserve the very same memo scope as a Records capture.
        let rows = offsets.map_or(self.len(), Offsets::rows);
        destination.copy_rows(rows, &[], |row, request| {
            let range = offsets.map_or(row..row + 1, |offsets| offsets.range(row));
            for value in &mut cells[range] {
                match value {
                    Variable::Array(_) | Variable::Object(_) => {
                        *value = detach(value, &mut request.copies, &[], &mut |v| {
                            opaque |= matches!(v, Variable::Dynamic(_));
                            v.clone()
                        });
                        detached = true;
                    }
                    Variable::Dynamic(_) => opaque = true,
                    _ => {}
                }
            }
        });
        Some((transfer.finish(destination), detached && !opaque))
    }

    // An observation owns values, never the mutable array or map shells.
    // Bind offsets before opening items so sparse field and insertion masks
    // use the same ordinals, including null items and empty objects. Only
    // direct dynamic storage is authoritative here, never a dense cache.
    pub(in crate::compiled::runtime) fn frozen_records(&self) -> Option<Self> {
        if !matches!(self, Self::Any(_) | Self::Input(_) | Self::Typed(_)) {
            return None;
        }
        let column = self.native_storage()?;
        let zen_expression::lane::Values::Any(values) = column.values else {
            return None;
        };
        let rows = self.len();
        let values = values.get(..rows)?;
        // Probe without reserving a parent directory for scalar columns,
        // whole objects, all-null rows or ordinary lists of scalar items.
        let records = values.iter().enumerate().find_map(|(row, value)| {
            if !column.valid(row) || matches!(value, Variable::Null) {
                return None;
            }
            let Variable::Array(items) = value else {
                return Some(false);
            };
            items.borrow().iter().find_map(|item| match item {
                Variable::Null => None,
                _ => Some(matches!(item, Variable::Object(_))),
            })
        });
        if records != Some(true) {
            return None;
        }
        let mut valid = vec![0; rows.div_ceil(64)];
        let mut offsets = Vec::with_capacity(rows + 1);
        let mut total = 0i32;
        offsets.push(total);
        for (row, value) in values.iter().enumerate() {
            if column.valid(row) {
                match value {
                    Variable::Null => {}
                    Variable::Array(items) => {
                        total = total.checked_add(i32::try_from(items.borrow().len()).ok()?)?;
                        Bits::on(&mut valid, row);
                    }
                    _ => return None,
                }
            }
            offsets.push(total);
        }
        let count = total as usize;
        let mut members = Members::new(count, None);
        let mut nulls = None;
        let mut last = None;
        let mut shared = ahash::HashSet::default();
        for row in Bits::rows(&valid) {
            let Variable::Array(items) = &values[row] else {
                unreachable!()
            };
            shared.clear();
            for item in items.borrow().iter() {
                let object = match item {
                    Variable::Null => {
                        members.push_null(&mut nulls);
                        continue;
                    }
                    Variable::Object(object) => object,
                    _ => return None,
                };
                // A second external owner is harmless. Two occurrences in
                // this request need the normal identity-preserving detach.
                if Rc::strong_count(object) > 1 && !shared.insert(Rc::as_ptr(object)) {
                    return None;
                }
                let object = object.borrow();
                let (shape, slots) = object.slots()?;
                // Bound both fields and insertion ranks. A dictionary-sized
                // reservation could reorder even a narrow shaped record.
                if !super::layout::Item::plain_slots(shape, slots.len(), &mut last)
                    || !slots.iter().all(|field| {
                        matches!(
                            field,
                            Variable::Null
                                | Variable::Number(_)
                                | Variable::Bool(_)
                                | Variable::String(_)
                        )
                    })
                    || !members.shaped_bounded(shape, slots, super::super::Reader::dictionary)
                {
                    return None;
                }
            }
        }
        let (fields, order) = members.finish();
        let mut data = Data::from_fields(count, fields);
        data.order = order;
        let (fields, order) = data.record_fields();
        let parents = ListMask::bind(valid, self);
        let records =
            Records::new(rows, offsets, parents, fields, nulls.map(Into::into)).with_order(order);
        movement("trace record items frozen", count, 0);
        Some(Self::Records(Rc::new(records)))
    }

    // No current handles remain on these rows. Typed leaves can be
    // shared forever, but an as-yet empty loan directory cannot.
    fn seal_lists(&mut self) {
        if let Some(cold) = self.fresh_lists() {
            *self = cold;
        }
    }

    // A record directory exposes physical slots even under a missing
    // member bit. Only lend directories whose entire payload, including
    // hidden slots and nested caches, is safe for a public column reader.
    pub(in crate::compiled) fn joined_output(&self) -> Option<Self> {
        if !self.routed_container() || !self.any_records(|_| true) {
            return None;
        }
        Records::rejoin(self, |part| {
            part.fields().iter().all(|(_, field, _)| {
                field.len() == part.count()
                    && !field.can_lend()
                    && !field.reconstructs_at("")
                    && !contains_handles(field)
            })
        })
    }

    // A raw result or changed register has no host projection.
    pub(in crate::compiled::runtime) fn freeze_stored(&self) -> Self {
        self.freeze_at(Site::Root, unchanged)
    }

    // A structural root can contain an injected opaque $nodes. Resolve
    // the host projection while the original handle is still identifiable,
    // even beside live arrays. Nested objects are never projection sites.
    pub(in crate::compiled::runtime) fn freeze_with(
        &self,
        project: impl FnMut(usize, Variable) -> Variable,
    ) -> Self {
        self.freeze_at(Site::Host, project)
    }

    fn freeze_at(&self, site: Site, mut project: impl FnMut(usize, Variable) -> Variable) -> Self {
        let Some(mut transfer) =
            Transfer::bind(self, self.len(), &[], Destination::Observation, site)
        else {
            return self.fresh_lists().unwrap_or_else(|| self.clone());
        };
        Destination::Observation.copy_rows(self.len(), &[], |row, request| {
            transfer.append(row..row + 1, request, &mut Pending::new(), &mut project);
        });
        transfer.finish(Destination::Observation)
    }
}

impl Destination {
    fn copy_fields(self, rows: usize, hidden: &[&str], work: &mut [(usize, Transfer<'_>)]) {
        self.copy_rows(rows, hidden, |row, request| {
            let mut pending = Pending::new();
            for (_, transfer) in work.iter_mut() {
                transfer.append(row..row + 1, request, &mut pending, unchanged);
            }
            request.resolve(&mut pending);
        });
    }

    fn copy_rows(
        self,
        len: usize,
        hidden: &[&str],
        mut append: impl FnMut(usize, &mut Request<'_>),
    ) {
        let mut request = Request {
            hidden,
            copies: Copies::default(),
            transferred: 0,
            output: matches!(self, Destination::Output),
            probed: 0,
            aliased: 0,
        };
        let mut rows = 0;
        let mut containers = 0;
        let mut slots = 0;
        for row in 0..len {
            append(row, &mut request);
            rows += usize::from(request.copies.containers != 0);
            containers += request.copies.containers;
            slots += request.copies.slots;
            request.copies.clear();
        }
        match self {
            Destination::Output => report(rows, containers, slots, &request),
            _ if containers == 0 => {}
            Destination::History => {
                Census::domain("history copied slots", slots, size_of::<Variable>())
            }
            Destination::Snapshot => {
                Census::domain("snapshot rows isolated", rows, 0);
                Census::domain("snapshot containers copied", containers, 0);
                Census::domain(
                    "snapshot container slots copied",
                    slots,
                    size_of::<Variable>(),
                );
            }
            Destination::Observation => {
                movement("trace rows isolated", rows, 0);
                movement("trace containers copied", containers, 0);
                movement("trace container slots copied", slots, size_of::<Variable>());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    use crate::compiled::{ColumnarOutput, OutputColumn};
    use serde_json::json;
    use zen_expression::lane::{Column, Dictionary, Values};
    use zen_types::symbol::Symbol;

    fn publish<'a>(mut data: Data<'a>) -> ColumnarOutput<'a> {
        data.isolate_output(&["$nodes"]);
        ColumnarOutput {
            rows: data.rows,
            columns: data
                .fields
                .into_iter()
                .map(|(key, leaf)| OutputColumn::field(key, leaf))
                .collect(),
            errors: vec![None; data.rows],
            paths: Default::default(),
            traces: None,
        }
    }

    #[test]
    fn unique_dynamic_buffers_and_nested_cache_payloads_transfer_in_place() {
        use crate::compiled::leaf::Array;
        for typed in [false, true] {
            let fresh = Variable::from(json!({"v":[{"x":7,"$nodes":{"history":1}}]}));
            let root = Rc::as_ptr(&fresh.as_object().unwrap());
            let array = Rc::as_ptr(&fresh.dot("v").unwrap().as_array().unwrap());
            let field = if typed {
                Leaf::typed(Array::from_values(vec![fresh]))
            } else {
                Leaf::Any(Rc::from([fresh]))
            };
            let Values::Any(before) = field.materialize_column().values else {
                panic!()
            };
            let buffer = before.as_ptr();
            let fields = vec![(Symbol::from("z.value"), field, Rc::<[u64]>::from([1]))];
            let records =
                Records::new(1, vec![0, 1], vec![1], fields.clone(), None).with_order(Some(fields));
            let items = Leaf::Records(Rc::new(records));
            let _ = items.materialize_column();
            let lists = List::leaf(items, Rc::from([0, 1]), Rc::from([1]));
            let _ = lists.materialize_column();
            inspect::record_columns();
            let out = publish(Data::one("items".into(), lists));
            let events = inspect::columns();
            assert!(
                events.contains(&Domain("output cells transferred", 1)),
                "{events:?}"
            );
            assert!(
                events.contains(&Domain("output containers transferred", 3)),
                "{events:?}"
            );
            assert!(
                !events.iter().any(|e| matches!(
                    e,
                    Domain(
                        "output containers copied"
                            | "output shared slots inspected"
                            | "output cells adapted"
                            | "record item objects",
                        _
                    )
                )),
                "{events:?}"
            );
            let Leaf::List(list) = &out.columns[0].1 .0 else {
                panic!()
            };
            let Leaf::Records(records) = &list.child else {
                panic!()
            };
            for field in [records.fields(), records.ordered_fields()] {
                let Values::Any(cells) = field[0].1.materialize_column().values else {
                    panic!()
                };
                assert_eq!(cells.as_ptr(), buffer);
                assert_eq!(Rc::as_ptr(&cells[0].as_object().unwrap()), root);
                assert_eq!(
                    Rc::as_ptr(&cells[0].dot("v").unwrap().as_array().unwrap()),
                    array
                );
            }
            assert_eq!(
                out.row(0).to_value(),
                json!({"items":[[{"z":{"value":{"v":[{"x":7}]}}}]]})
            );
        }
    }

    #[test]
    fn consumption_pins_the_first_copy_across_nested_aliases_in_either_order() {
        for (reversed, external) in [(false, false), (true, false), (false, true), (true, true)] {
            let head = Variable::from(json!({"n":1}));
            let original = Rc::as_ptr(&head.as_object().unwrap());
            let retained = external.then(|| head.clone());
            let all = Variable::from_array(vec![head.clone(), Variable::from(json!({"n":2}))]);
            let array = Rc::as_ptr(&all.as_array().unwrap());
            let mut fields = vec![
                ("all".into(), Leaf::Any(Rc::from([all]))),
                ("head".into(), Leaf::Any(Rc::from([head]))),
            ];
            if reversed {
                fields.reverse();
            }
            inspect::record_columns();
            let output = publish(Data::from_fields(1, fields));
            let events = inspect::columns();
            assert!(events.contains(&Domain("output shared slots inspected", 2)));
            if external {
                assert!(
                    events.contains(&Domain("output containers copied", 1)),
                    "{events:?}"
                );
                assert!(
                    events.contains(&Domain("output containers transferred", 2)),
                    "{events:?}"
                );
            } else {
                assert!(!events.iter().any(|e| matches!(
                    e,
                    Domain(
                        "output containers copied" | "output container slots copied",
                        _
                    )
                )));
                assert!(
                    events.contains(&Domain("output containers transferred", 3)),
                    "{events:?}"
                );
                assert!(events.contains(&Domain("output aliased containers transferred", 1)));
            }
            let row = output.row(0);
            let items = row.dot("all").unwrap().as_array().unwrap();
            assert_eq!(Rc::as_ptr(&items), array);
            let first = items.borrow()[0].as_object().unwrap();
            assert_eq!(Rc::as_ptr(&first) == original, !external);
            assert!(Rc::ptr_eq(
                &first,
                &row.dot("head").unwrap().as_object().unwrap()
            ));
            row.dot_insert("head.n", json!(19).into());
            assert_eq!(output.row(0).to_value()["all"][0]["n"], 19);
            if let Some(retained) = retained {
                assert_eq!(retained.to_value(), json!({"n":1}));
            }
        }
    }

    #[test]
    fn private_aliases_transfer_at_both_depths_but_a_host_descendant_detaches_once() {
        for host_first in [true, false] {
            let host = Variable::from(json!({"n":1,"$nodes":{"hidden":true}}));
            let item = Variable::from_array(vec![host.clone()]);
            let array = Rc::as_ptr(&item.as_array().unwrap());
            let head = Variable::empty_object();
            head.dot_insert("all", Variable::from_array(vec![item.clone()]));
            head.dot_insert("first", item);
            head.dot_insert("$nodes", host.clone());
            let row = Variable::empty_object();
            if host_first {
                row.dot_insert("host", host.clone());
            }
            row.dot_insert("all", Variable::from_array(vec![head.clone()]));
            row.dot_insert("head", head);
            if !host_first {
                row.dot_insert("host", host.clone());
            }
            inspect::record_columns();
            let output = Data::public_value(row, &["$nodes"]);
            let events = inspect::columns();
            assert!(events.contains(&Domain("output containers copied", 1)));
            assert!(events.contains(&Domain("output containers transferred", 5)));
            assert!(events.contains(&Domain("output aliased containers transferred", 2)));
            let first = output.dot("head.first").unwrap().as_array().unwrap();
            assert_eq!(Rc::as_ptr(&first), array);
            output.dot_insert("host.n", json!(7).into());
            assert_eq!(first.borrow()[0].to_value(), json!({"n":7}));
            assert_eq!(
                output.to_value()["all"][0],
                json!({"all":[[{"n":7}]],"first":[{"n":7}]})
            );
            assert_eq!(host.to_value(), json!({"n":1,"$nodes":{"hidden":true}}));
        }
    }

    #[test]
    fn crossed_rows_and_a_repeated_selection_isolate_per_request_and_keep_the_trace_frozen() {
        let item = Variable::from(json!({"n":1}));
        let all = Leaf::Any(Rc::from([
            Variable::from_array(vec![item.clone()]),
            Variable::from_array(vec![item.clone()]),
        ]));
        let heads = Leaf::Any(Rc::from([item])).pick(&Rc::from([0, 0]));
        let frozen = heads.freeze_with(|_, value| value);
        inspect::record_columns();
        let output = publish(Data::from_fields(
            2,
            vec![("head".into(), heads), ("all".into(), all)],
        ));
        let events = inspect::columns();
        // The second request owns the last two original occurrences.
        assert!(events.contains(&Domain("output containers copied", 1)));
        assert!(events.contains(&Domain("output containers transferred", 3)));
        assert!(events.contains(&Domain("output aliased containers transferred", 1)));
        for row in 0..2 {
            output.row(row).dot_insert("head.n", json!(row + 3).into());
            assert_eq!(output.row(row).to_value()["all"][0]["n"], row + 3);
            assert_eq!(frozen.materialize(row).to_value(), json!({"n":1}));
        }
        assert_eq!(output.row(0).to_value()["head"]["n"], 3);
    }

    #[test]
    fn weak_owners_back_edges_and_aliases_past_capacity_keep_the_copy_path() {
        let item = Variable::from(json!({"n":1}));
        let weak = Rc::downgrade(&item.as_object().unwrap());
        let weak_pair = Variable::from_array(vec![item.clone(), item]);
        let cycle = Variable::empty_object();
        cycle.dot_insert("back", cycle.clone());
        let cycle_pair = Variable::from_array(vec![cycle.clone(), cycle.clone()]);
        let wide = Variable::from_array(vec![Variable::from(json!({"n":1})); 17]);
        for (values, cyclic) in [(weak_pair, false), (cycle_pair, true), (wide, false)] {
            inspect::record_columns();
            let output = Data::public_value(values, &[]);
            assert!(weak.upgrade().is_none());
            let events = inspect::columns();
            assert!(events.contains(&Domain("output containers copied", 1)));
            assert!(events.contains(&Domain("output containers transferred", 1)));
            let slots = output.as_array().unwrap();
            let slots = slots.borrow();
            slots[0].dot_insert("n", json!(7).into());
            for slot in slots.iter() {
                assert_eq!(matches!(slot.dot("back"), Some(Variable::Null)), cyclic);
                assert_eq!(slot.to_value()["n"], 7);
            }
        }
        cycle.as_object().unwrap().borrow_mut().remove_str("back");
        assert_eq!(cycle.to_value(), json!({}));
    }

    #[test]
    fn interleaved_slots_keep_local_handles_and_pin_copies_across_two_flushes() {
        fn address(value: &Variable) -> *const () {
            match value {
                Variable::Object(map) => Rc::as_ptr(map).cast(),
                Variable::Array(items) => Rc::as_ptr(items).cast(),
                _ => panic!("expected a container"),
            }
        }
        let a = Variable::from(json!({"n":1,"$nodes":[0]}));
        let b = Variable::from(json!([2]));
        let external = Variable::from(json!({"n":3,"$nodes":[0]}));
        let across = Variable::from(json!({"n":4,"$nodes":[0]}));
        let c = Variable::from(json!([5]));
        let d = Variable::from(json!({"n":6}));
        let originals = [&a, &b, &external, &across, &c, &d].map(address);
        let input = Variable::from_array(vec![
            // Only a and b can transfer in the first eight slots.
            a.clone(),
            b.clone(),
            external.clone(),
            across.clone(),
            b.clone(),
            a.clone(),
            b,
            a,
            // The memo must still pin across when its last local copies
            // have been taken. c and then d can transfer independently.
            across.clone(),
            external.clone(),
            c.clone(),
            across.clone(),
            c,
            across,
            external.clone(),
            external.clone(),
            external.clone(),
            d.clone(),
            d,
        ]);
        inspect::record_columns();
        let output = Data::public_value(input, &["$nodes"]);
        let log = inspect::columns();
        for event in [
            Domain("output shared slots inspected", 19),
            Domain("output containers transferred", 5),
            Domain("output aliased containers transferred", 4),
            Domain("output containers copied", 2),
            Domain("output container slots copied", 2),
        ] {
            assert!(log.contains(&event), "{log:?}");
        }
        let array = output.as_array().unwrap();
        let values = array.borrow();
        let first = [0, 1, 2, 3, 10, 17];
        for (id, position) in first.into_iter().enumerate() {
            assert_eq!(
                address(&values[position]) == originals[id],
                id != 2 && id != 3
            );
        }
        let order = [0, 1, 2, 3, 1, 0, 1, 0, 3, 2, 4, 3, 4, 3, 2, 2, 2, 5, 5];
        for (value, id) in values.iter().zip(order) {
            assert_eq!(address(value), address(&values[first[id]]));
            assert!(value.to_value().get("$nodes").is_none());
        }
        values[16].dot_insert("n", json!(9).into());
        assert_eq!(values[2].to_value(), json!({"n":9}));
        assert_eq!(external.to_value(), json!({"n":3,"$nodes":[0]}));
    }

    #[test]
    fn the_first_nested_occurrence_owns_the_forward_edge_across_flushes() {
        for reverse in [false, true] {
            let left = Variable::empty_object();
            let right = Variable::empty_object();
            left.dot_insert("other", right.clone());
            right.dot_insert("other", left.clone());
            let (first, next) = if reverse {
                (&right, &left)
            } else {
                (&left, &right)
            };
            let mut items = vec![Variable::from_array(vec![first.clone()])];
            for i in 1..18 {
                items.push(if i % 2 == 0 {
                    first.clone()
                } else {
                    next.clone()
                });
            }
            inspect::record_columns();
            let output = Data::public_value(Variable::from_array(items), &[]);
            let log = inspect::columns();
            left.as_object().unwrap().borrow_mut().remove_str("other");
            right.as_object().unwrap().borrow_mut().remove_str("other");
            assert!(
                log.contains(&Domain("output shared slots inspected", 18)),
                "{log:?}"
            );
            assert!(
                log.contains(&Domain("output containers copied", 2)),
                "{log:?}"
            );
            let array = output.as_array().unwrap();
            let slots = array.borrow();
            let head = slots[0].as_array().unwrap().borrow()[0].clone();
            let second = slots[1].as_object().unwrap();
            assert!(Rc::ptr_eq(
                &head.dot("other").unwrap().as_object().unwrap(),
                &second
            ));
            assert!(matches!(slots[1].dot("other"), Some(Variable::Null)));
            for pair in slots[2..].chunks_exact(2) {
                assert!(Rc::ptr_eq(
                    &pair[0].as_object().unwrap(),
                    &head.as_object().unwrap()
                ));
                assert!(Rc::ptr_eq(&pair[1].as_object().unwrap(), &second));
            }
        }
    }

    #[test]
    fn physical_record_masks_cannot_export_a_borrowed_child_or_a_surplus_tail() {
        let input = Variable::from(json!({"n":7,"$nodes":{"secret":8}}));
        let cells = Leaf::Any(Rc::from([input.clone(), input.clone(), input.clone()]));
        let records = Records::new(
            2,
            vec![0, 1, 2],
            vec![1],
            vec![(Symbol::from("value"), cells, Rc::from([1]))],
            None,
        );
        let result = publish(Data::one("items".into(), Leaf::Records(Rc::new(records))));
        let view = result.columns[0].1.records().unwrap();
        let Values::Any(values) = view.fields[0].1.values else {
            panic!()
        };
        assert_eq!(values.len(), 2);
        assert_eq!(values[1].to_value(), json!({"n":7}));
        values[1].dot_insert("n", json!(99).into());
        assert_eq!(values[0].to_value(), json!({"n":7}));
        assert_eq!(result.row(1).to_value(), json!({}));
        assert_eq!(input.to_value(), json!({"n":7,"$nodes":{"secret":8}}));
    }

    fn work(log: &[inspect::ColumnEvent], operation: &str) -> usize {
        log.iter()
            .filter_map(|event| match event {
                Domain(name, count) if *name == operation => Some(*count),
                _ => None,
            })
            .sum()
    }

    #[test]
    fn mapped_siblings_keep_unopened_list_spans_and_share_only_captured_items() {
        let counts = Leaf::input(Column::new(Values::I64(&[4, 6, 8])), 3);
        let nested = List::leaf(counts.clone(), Rc::from([0, 2, 2, 3, 3]), Rc::from([15]));
        let caller = Variable::from(json!({"n":2,"l":[9],"$nodes":"hidden"}));
        let captured = Leaf::Any(Rc::from([caller.clone(), caller.clone()]));
        let positions: Rc<[usize]> = Rc::from([1, 3]);
        let sibling = |n: i64| {
            let items = Data::from_fields(
                4,
                vec![
                    ("n".into(), Leaf::Any(vec![json!(n).into(); 4].into())),
                    ("l".into(), nested.clone()),
                ],
            )
            .history_object()
            .with_captures(positions.clone(), captured.clone());
            List::leaf(items, Rc::from([0, 2, 2, 4]), Rc::from([7]))
        };
        let data = Data::from_fields(
            3,
            vec![("old".into(), sibling(1)), ("new".into(), sibling(3))],
        );
        inspect::record_columns();
        let out = publish(data);
        let log = inspect::columns();
        assert_eq!(work(&log, "transfer captured items"), 4, "{log:?}");
        assert_eq!(work(&log, "output containers copied"), 4, "{log:?}");
        for op in [
            "transfer routed rows",
            "list items materialized",
            "structural receiver materialized",
        ] {
            assert_eq!(work(&log, op), 0, "{op} {log:?}");
        }
        for (_, column) in &out.columns {
            let Leaf::List(list) = &column.0 else {
                panic!()
            };
            let (Leaf::Object(base), at, _) = list.child.captured_objects().unwrap() else {
                panic!()
            };
            let Leaf::List(member) = base.field_at(1) else {
                panic!()
            };
            assert!(Rc::ptr_eq(at, &positions));
            assert!(member.child.same(&counts));
        }
        // A subsequent loan edits the source directory only.
        nested.lane_rows(&Rc::new(()), Some(&[0]))[0]
            .as_array()
            .unwrap()
            .borrow_mut()
            .reverse();
        let first = out.row(0);
        let old = first.dot("old").unwrap().as_array().unwrap();
        old.borrow()[0].dot_insert("n", json!(12).into());
        old.borrow()[1].dot_insert("n", json!(13).into());
        assert_eq!(
            first.to_value()["new"],
            json!([{"n":3,"l":[4,6]},{"n":13,"l":[9]}])
        );
        assert_eq!(out.row(0).to_value()["old"][0]["n"], 1);
        assert_eq!(out.row(1).to_value(), json!({"old":[],"new":[]}));
        assert_eq!(
            out.row(2).to_value()["old"],
            json!([{"n":1,"l":[8]},{"n":2,"l":[9]}])
        );
        assert_eq!(caller.to_value(), json!({"n":2,"l":[9],"$nodes":"hidden"}));
    }

    #[test]
    fn changed_objects_keep_nested_aliases_and_split_ranks_when_read_as_rows() {
        let shared = Variable::from(json!([1]));
        let other = Variable::from(json!([1]));
        let lists = Leaf::Any(Rc::from([shared.clone(), other.clone(), shared.clone()]));
        let mut changed = Data::from_fields(
            3,
            vec![
                (
                    "k".into(),
                    Leaf::input(Column::new(Values::I64(&[2, 3, 4])), 3),
                ),
                ("l".into(), lists.clone()),
                ("optional".into(), Leaf::Any(vec![Variable::Null; 3].into())),
            ],
        );
        changed.order = Some(vec![
            ("l".into(), Rc::from([2])),
            ("k".into(), Rc::from([7])),
            ("l".into(), Rc::from([5])),
            ("optional".into(), Rc::from([5])),
        ]);
        let values = Leaf::Records(Rc::new(Records::new(
            2,
            vec![0, 2, 3],
            vec![3],
            vec![("o".into(), changed.history_object(), Rc::from([7]))],
            None,
        )));
        let original = List::leaf(lists, Rc::from([0, 2, 3]), Rc::from([3]));
        inspect::record_columns();
        let out = publish(Data::from_fields(
            2,
            vec![("original".into(), original), ("out".into(), values)],
        ));
        let log = inspect::columns();
        assert_eq!(work(&log, "output containers copied"), 3, "{log:?}");
        assert_eq!(work(&log, "record item objects"), 0, "{log:?}");
        assert_eq!(work(&log, "structural receiver materialized"), 0, "{log:?}");
        inspect::record_columns();
        let row = out.row(0);
        let items = row.dot("out").unwrap().as_array().unwrap();
        for (item, expected) in items.borrow().iter().zip(["k,l,optional", "l,k"]) {
            let object = item.dot("o").unwrap().as_object().unwrap();
            assert!(object
                .borrow()
                .keys()
                .map(|k| k.as_str())
                .eq(expected.split(',')));
        }
        let original = row.dot("original").unwrap().as_array().unwrap();
        original.borrow()[0]
            .as_array()
            .unwrap()
            .borrow_mut()
            .clear();
        original.borrow_mut().reverse();
        items.borrow()[0].dot_insert("o.k", json!(8).into());
        assert_eq!(
            out.row(0).to_value(),
            json!({
                "original":[[],[1]],
                "out":[{"o":{"k":2,"l":[],"optional":null}},{"o":{"l":[1],"k":3}}]
            })
        );
        assert_eq!(
            out.row(1).to_value()["out"],
            json!([{"o":{"k":4,"l":[1],"optional":null}}])
        );
        let log = inspect::columns();
        assert_eq!(work(&log, "structural row slots bound"), 4, "{log:?}");
        assert_eq!(work(&log, "item presence pattern bound"), 8, "{log:?}");
        assert_eq!(shared.to_value(), json!([1]));
        assert_eq!(other.to_value(), json!([1]));
    }

    #[test]
    fn nested_equal_arrays_keep_their_receiver_and_rebase_only_the_winning_items() {
        use crate::compiled::leaf::{Dated, Dating, Field};

        struct Declare(Rc<std::cell::Cell<usize>>);
        impl Dating for Declare {
            fn convert(&self, value: &Variable) -> Option<Variable> {
                self.0.set(self.0.get() + 1);
                assert_eq!(value, &Variable::Bool(true), "visited a masked date");
                zen_expression::DateValue::from_text("2025-03-22T13:15:00+02:00")
            }

            fn within(&self, _: &str) -> Option<Rc<dyn Dating>> {
                None
            }
        }

        let calls = Rc::new(std::cell::Cell::new(0));
        let dates = Dated::leaf(
            Leaf::Any(Rc::from([
                Variable::Bool(true),
                Variable::Bool(true),
                Variable::Bool(false),
            ])),
            3,
            Rc::new(Declare(calls.clone())),
        );
        let stale = Variable::from(json!({"unselected":1}));
        let live = Variable::from(json!({"n":2}));
        let empty = Variable::from(json!([]));
        let receivers = |rows| Leaf::Any(vec![empty.clone(); rows].into());
        let fields: Vec<Field<'_>> = vec![
            (
                "v".into(),
                Leaf::Any(Rc::from([live.clone(), live.clone(), stale.clone()])),
                Rc::from([7]),
            ),
            (
                Symbol::from(DotPath::escape("a.b").as_ref()),
                dates,
                Rc::from([7]),
            ),
            (
                "$nodes".into(),
                Leaf::Any(Rc::from([json!(5).into(), json!(6).into(), stale.clone()])),
                Rc::from([7]),
            ),
        ];
        let order = vec![
            (
                fields[0].0.clone(),
                fields[0].1.clone(),
                Rc::<[u64]>::from([1]),
            ),
            fields[1].clone(),
            (
                fields[0].0.clone(),
                fields[0].1.clone(),
                Rc::<[u64]>::from([6]),
            ),
            fields[2].clone(),
        ];
        let items = Leaf::Records(Rc::new(
            Records::new(4, vec![0, 1, 1, 2, 3], vec![15], fields, None).with_order(Some(order)),
        ));
        let items = Data::field(Some(&receivers(4)), &items);
        let groups = Leaf::Records(Rc::new(Records::new(
            3,
            vec![0, 3, 3, 4],
            vec![7],
            vec![
                ("items".into(), items, Rc::from([15])),
                ("same".into(), receivers(4), Rc::from([15])),
            ],
            None,
        )));
        let merged = Data::field(Some(&receivers(3)), &groups);
        let view = Leaf::masked(merged.pick(&Rc::from([0, 1, 0, 2])), &Rc::from([7]));
        let data = Data::from_fields(
            4,
            vec![
                ("groups".into(), view.clone()),
                (
                    "first".into(),
                    Leaf::Any(Rc::from([
                        live.clone(),
                        Variable::Null,
                        live.clone(),
                        Variable::Null,
                    ])),
                ),
            ],
        );
        let stale_map = stale.as_object().unwrap();
        let _unreadable = stale_map.borrow_mut();
        calls.set(0);
        inspect::record_columns();
        let snapshot = data.snapshot();
        let private = data.clone().private();
        let observed = view.freeze_stored();
        let output = publish(data);
        let log = inspect::columns();
        assert_eq!(
            work(&log, "transfer packed parents"),
            4 * (2 + 4),
            "{log:?}"
        );
        assert_eq!(work(&log, "transfer routed rows"), 4 * (4 + 6), "{log:?}");
        assert_eq!(work(&log, "record hidden fields removed"), 1, "{log:?}");
        assert_eq!(work(&log, "output containers copied"), 5, "{log:?}");
        assert_eq!(work(&log, "record item objects"), 0, "{log:?}");
        assert_eq!(work(&log, "list items materialized"), 0, "{log:?}");
        assert_eq!(calls.get(), 4 * 4);

        let groups = output.columns[0].1.get(0).as_array().unwrap();
        let selected = groups.borrow();
        let original = selected[1].dot("items").unwrap().as_array().unwrap();
        let alias = selected[0].dot("same").unwrap().as_array().unwrap();
        assert!(Rc::ptr_eq(&original, &alias));
        original.borrow_mut().push(json!(17).into());
        output.columns[1].1.get(0).dot_insert("n", json!(9).into());
        inspect::record_columns();
        let mut lines = String::new();
        output.write_rows(&mut lines);
        let encoded = inspect::columns();
        assert_eq!(work(&encoded, "record item objects"), 0, "{encoded:?}");
        assert_eq!(work(&encoded, "list items materialized"), 0, "{encoded:?}");
        assert!(!lines.contains("$nodes") && !lines.contains("unselected"));
        assert!(lines.contains(r#"{"v":{"n":9},"a.b":"#), "{lines}");
        assert!(lines.contains(r#"{"a.b":"#), "{lines}");
        assert_eq!(
            output.row(0).to_value()["groups"][2]["items"][0]["v"]["n"],
            9
        );
        assert_eq!(output.row(0).to_value()["groups"][2]["same"], json!([17]));
        assert_eq!(output.row(1).to_value()["groups"], json!([]));
        assert_eq!(output.row(2).to_value()["groups"][1]["items"], json!([]));
        assert_eq!(
            output.row(2).to_value()["groups"][2]["items"][0]["v"]["n"],
            2
        );
        assert!(output.row(3).dot("groups").is_none());
        assert_eq!(live.to_value(), json!({"n":2}));
        assert_eq!(empty.to_value(), json!([]));
        live.dot_insert("n", json!(99).into());
        for frozen in [&snapshot.fields[0].1, &private.fields[0].1, &observed] {
            let row = frozen.materialize(0).to_value();
            assert_eq!(row[0]["items"][0]["v"]["n"], 2);
            assert_eq!(row[2]["items"][0]["$nodes"], 6);
            assert_eq!(row[1]["items"], json!([]));
        }
    }

    #[test]
    fn repeated_native_records_cross_only_the_selected_spans_and_seal_surplus_cells() {
        let poison = Variable::from(json!({"secret":true}));
        let live = Variable::from(json!({"n":7}));
        let mut physical = vec![poison.clone(); 4099];
        physical[4096] = live.clone();
        let values = Column::new(Values::Any(&physical));
        let keys = [4096, 4096, -1, 1];
        let child = Column::new(Values::Dict {
            keys: &keys,
            values: Dictionary::Column(&values),
        });
        let lists = Column::new(Values::List {
            offsets: &[0, 3, 3, 4],
            child: Dictionary::Column(&child),
        });
        let members = [("a.b", lists)];
        let source = Leaf::input(
            Column::new(Values::Struct {
                fields: &members,
                len: 3,
            }),
            3,
        );
        let selected = source.pick(&Rc::from([1, 0, 2, 0]));
        let view = Leaf::masked(selected, &Rc::from([0b1011]));
        let object = poison.as_object().unwrap();
        let _unreadable = object.borrow_mut();
        inspect::record_columns();
        let out = publish(Data::one("record".into(), view));
        let log = inspect::columns();
        assert_eq!(work(&log, "transfer native records"), 3, "{log:?}");
        assert_eq!(work(&log, "output containers copied"), 2, "{log:?}");
        assert_eq!(work(&log, "native list materialized"), 0, "{log:?}");
        assert_eq!(work(&log, "native object materialized"), 0, "{log:?}");
        assert_eq!(work(&log, "list items materialized"), 0, "{log:?}");
        let Values::Any(raw) = out.columns[0].1.column().values else {
            panic!()
        };
        assert_eq!(raw.len(), 4);
        assert_eq!(raw[0].to_value(), json!({"a.b":[]}));
        assert_eq!(raw[2], Variable::Null);
        let held = raw[1].as_object().unwrap();
        let array = held.borrow().get_str("a.b").unwrap().as_array().unwrap();
        array.borrow()[0].dot_insert("n", json!(9).into());
        assert_eq!(
            out.row(1).to_value()["record"]["a.b"],
            json!([{"n":9},{"n":9},null])
        );
        assert_eq!(
            out.row(3).to_value()["record"]["a.b"],
            json!([{"n":7},{"n":7},null])
        );
        assert_eq!(live.to_value(), json!({"n":7}));
    }

    #[test]
    fn an_irregular_winner_never_publishes_hidden_backing_through_a_struct_member() {
        let secret = Variable::from(json!({"secret":1}));
        let shared = Variable::from(json!({"n":3}));
        let cells = [secret.clone(), shared.clone(), json!(4).into()];
        let field = Leaf::input(Column::new(Values::Any(&cells)), 3);
        let object = Data::one("x".into(), field).history_object();
        let other = Leaf::Any(Rc::from([
            secret.clone(),
            json!(true).into(),
            shared.clone(),
        ]));
        let mixed = Leaf::stitched(
            vec![object, other],
            Rc::from([(0, 1), (1, 2), (1, 1), (0, 2), (1, 0), (0, 0)]),
        );
        let masked = Leaf::masked(mixed, &Rc::from([15]));
        let records = Leaf::Records(Rc::new(Records::new(
            2,
            vec![0, 3, 6],
            vec![3],
            vec![("nested.item".into(), masked, Rc::from([15]))],
            None,
        )));
        let secret_map = secret.as_object().unwrap();
        let _unreadable = secret_map.borrow_mut();
        inspect::record_columns();
        let output = publish(Data::one("items".into(), records));
        let log = inspect::columns();
        assert_eq!(work(&log, "transfer structural items"), 2, "{log:?}");
        assert_eq!(work(&log, "output containers copied"), 1, "{log:?}");
        assert_eq!(work(&log, "structural receiver materialized"), 0, "{log:?}");
        let directory = output.columns[0].1.records().unwrap();
        let Values::Struct { fields, .. } = directory.fields[0].1.values else {
            panic!()
        };
        let Values::Any(raw) = fields[0].1.values else {
            panic!()
        };
        assert_eq!(raw.len(), 6);
        assert_eq!(raw[4], Variable::Null);
        assert_eq!(raw[5], Variable::Null);
        assert_eq!(raw[2], Variable::Bool(true));
        assert_eq!(raw[3].to_value(), json!({"x":4}));
        raw[1].dot_insert("n", json!(23).into());
        assert_eq!(raw[0].to_value()["x"]["n"], 23);
        assert_eq!(shared.to_value(), json!({"n":3}));
        assert_eq!(
            output.row(1).to_value()["items"],
            json!([{"nested":{"item":{"x":4}}},{},{}])
        );
    }

    #[test]
    fn earlier_writer_retains_only_the_reached_alias_across_masks_and_repeated_picks() {
        let live = Variable::from(json!({"n":5}));
        let hidden = Variable::from(json!({"secret":true}));
        let original = Leaf::Any(Rc::from([
            Variable::from_array(vec![hidden.clone()]),
            Variable::from_array(vec![live.clone()]),
            Variable::from_array(vec![hidden.clone()]),
            Variable::from_array(vec![hidden.clone()]),
        ]));
        let packed = |numbers: &[i64]| {
            let cells = Leaf::Any(numbers.iter().map(|n| Variable::from(json!(n))).collect());
            let rows = numbers.len();
            Leaf::Records(Rc::new(Records::new(
                rows,
                (0..=rows as i32).collect::<Vec<_>>(),
                Bits::ones(rows),
                vec![(Symbol::from("n"), cells, Bits::ones(rows).into())],
                None,
            )))
        };
        let earlier = Leaf::stitched(
            vec![original, packed(&[1, 2])],
            Rc::from([(1, 0), (0, 1), (1, 1), (0, 3)]),
        );
        let later = Leaf::stitched(
            vec![earlier, packed(&[3])],
            Rc::from([(0, 0), (0, 1), (0, 2), (1, 0)]),
        );
        let picked = later.pick(&Rc::from([1, 2, 0, 1, 3, 1]));
        let picked = Leaf::masked(picked, &Rc::from([0b011111]));
        // Warm the dense reader before isolation. Only the two effective
        // mutable positions may escape, each in its own request.
        let _ = picked.materialize_column();
        let aliases = Leaf::Any(Rc::from([
            live.clone(),
            Variable::Null,
            Variable::Null,
            live.clone(),
            Variable::Null,
            Variable::Null,
        ]));
        inspect::record_columns();
        let output = publish(Data::from_fields(
            6,
            vec![("items".into(), picked), ("alias".into(), aliases)],
        ));
        let log = inspect::columns();
        assert!(log.contains(&Domain("output cells adapted", 2)), "{log:?}");
        assert!(
            !log.iter()
                .any(|e| matches!(e, Domain("record item objects", _))),
            "{log:?}"
        );
        assert!(output.columns[0].1.records().is_none());
        let public = output.columns[0].1.column();
        public.variable(0).as_array().unwrap().borrow()[0].dot_insert("n", json!(42).into());
        assert_eq!(output.row(0).to_value()["alias"]["n"], 42);
        assert_eq!(output.row(3).to_value()["alias"]["n"], 5);
        assert_eq!(live.to_value(), json!({"n":5}));
        assert_eq!(public.variable(5), Variable::Null);
        let Values::Any(cells) = public.values else {
            panic!("a mixed result must have sealed cells");
        };
        assert_eq!(cells[5], Variable::Null);
        let mut lines = String::new();
        output.write_rows(&mut lines);
        assert!(!lines.contains("secret"));
        for (row, line) in lines.lines().enumerate() {
            let decoded = serde_json::from_str::<serde_json::Value>(line).unwrap();
            assert_eq!(decoded, output.row(row).to_value());
            if row == 5 {
                assert!(decoded.get("items").is_none());
            } else {
                assert_eq!(decoded["items"][0]["n"], [42, 2, 1, 5, 3][row]);
            }
        }
    }

    #[test]
    fn interleaved_roots_keep_picked_list_order_and_fall_back_for_a_missing_first_child() {
        let part = |number: i64, reverse: bool| {
            let cells = |value| Leaf::Any(Rc::from([Variable::from(json!(value))]));
            let fields = vec![
                (Symbol::from("n"), cells(number), Rc::<[u64]>::from([1])),
                (Symbol::from("v"), cells(number + 1), Rc::<[u64]>::from([1])),
            ];
            let order = reverse.then(|| fields.iter().rev().cloned().collect());
            Leaf::Records(Rc::new(
                Records::new(1, vec![0, 1], vec![1], fields, None).with_order(order),
            ))
        };
        let stale = Leaf::Any(Rc::from([Variable::from(json!([{"private":7}]))]));
        let earlier = Leaf::stitched(vec![stale, part(1, false)], Rc::from([(1, 0), (0, 0)]));
        let both = Leaf::stitched(vec![earlier, part(3, true)], Rc::from([(0, 0), (1, 0)]));
        let picked = both.pick(&Rc::from([1, 0, 1, 0]));
        let picked = Leaf::masked(picked, &Rc::from([0b0111]));
        let flags = Leaf::Any(vec![Variable::Bool(true); 4].into());
        let output = publish(Data::from_fields(
            4,
            vec![
                ("a.items".into(), picked),
                ("b.flag".into(), flags.clone()),
                ("a.done".into(), flags),
            ],
        ));
        inspect::record_columns();
        let records = output.columns[0].1.records().unwrap();
        assert_eq!(records.offsets, [0, 1, 2, 3, 3]);
        assert_eq!(records.valid, [7]);
        for (index, n) in [3, 1, 3].iter().enumerate() {
            assert_eq!(records.fields[0].1.variable(index).to_value(), json!(n));
        }
        let mut lines = String::new();
        output.write_rows(&mut lines);
        let log = inspect::columns();
        assert!(!log
            .iter()
            .any(|event| matches!(event, Domain("record item objects", _))));
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("output row materialized", 1))
                .count(),
            1
        );
        let lines: Vec<_> = lines.lines().collect();
        assert_eq!(
            lines[0],
            r#"{"a":{"items":[{"v":4,"n":3}],"done":true},"b":{"flag":true}}"#
        );
        assert_eq!(
            lines[1],
            r#"{"a":{"items":[{"n":1,"v":2}],"done":true},"b":{"flag":true}}"#
        );
        assert_eq!(lines[2], lines[0]);
        assert_eq!(lines[3], serde_json::to_string(&output.row(3)).unwrap());
        assert!(!lines[3].contains("items"));
    }

    #[test]
    fn a_rejoined_field_cannot_expose_an_absent_physical_handle() {
        let hidden = Variable::from(json!({"private":7}));
        let field = Leaf::Any(Rc::from([hidden.clone(), json!(3).into()]));
        let records = Leaf::Records(Rc::new(Records::new(
            2,
            vec![0, 1, 2],
            vec![3],
            vec![(Symbol::from("x"), field, Rc::from([2]))],
            None,
        )));
        let mixed = Leaf::stitched(vec![records], Rc::from([(0, 1), (0, 0)]));
        let out = publish(Data::one("items".into(), mixed));
        assert!(out.columns[0].1.records().is_none());
        assert_eq!(
            out.columns[0].1.column().variable(1).to_value(),
            json!([{}])
        );
        let mut lines = String::new();
        out.write_rows(&mut lines);
        assert!(!lines.contains("private"));
        assert_eq!(out.row(0).to_value(), json!({"items":[{"x":3}]}));
        assert_eq!(out.row(1).to_value(), json!({"items":[{}]}));
    }

    #[test]
    fn selections_seal_masked_positions_and_cross_request_aliases() {
        let hidden = Variable::from(json!({"secret":7}));
        let kept = Variable::from(json!({"v":5}));
        let mask = Leaf::masked(
            Leaf::Any(Rc::from([kept.clone(), hidden.clone()])),
            &Rc::from([1]),
        );
        let repeated = mask.pick(&Rc::from([0, 1, 0]));
        let sparse = Leaf::scattered(
            Leaf::Any(Rc::from([kept.clone(), kept.clone()])),
            Rc::from([0, 2]),
            3,
        );
        let stitched = Leaf::stitched(vec![mask], Rc::from([(0, 0), (0, 1), (0, 0)]));
        let output = publish(Data::from_fields(
            3,
            vec![
                ("a".into(), repeated),
                ("b".into(), sparse),
                ("c".into(), stitched),
            ],
        ));
        for (_, column) in &output.columns {
            let Values::Any(cells) = column.column().values else {
                panic!()
            };
            assert_eq!(cells.len(), 3);
            assert_eq!(cells[1], Variable::Null);
        }
        output.columns[0].1.get(0).dot_insert("v", json!(9).into());
        for (_, column) in &output.columns {
            assert_eq!(column.get(0).to_value()["v"], 9);
            assert_eq!(column.get(2).to_value()["v"], 5);
        }
        assert_eq!(kept.to_value(), json!({"v":5}));
        assert_eq!(hidden.to_value(), json!({"secret":7}));
    }

    #[test]
    fn structural_receivers_keep_picks_and_trace_snapshots_independent() {
        use super::super::Object;
        use crate::compiled::leaf::Shape;
        let numbers = Leaf::input(Column::new(Values::I64(&[4, 5])), 2);
        let typed = Object::structural(Data::from_fields(
            2,
            vec![
                ("nested.code".into(), numbers.clone()),
                ("n".into(), numbers),
            ],
        ));
        let Leaf::Object(object) = &typed else {
            panic!("expected structural receiver")
        };
        inspect::record_columns();
        for row in [0, 1, 0] {
            assert_eq!(object.shape(row, "nested"), Shape::Object);
            assert_eq!(
                object.member(row, "nested").unwrap().to_value()["code"],
                row + 4
            );
            assert_eq!(
                object.member(row, "nested.code").unwrap().to_value(),
                row + 4
            );
        }
        let events = inspect::columns();
        assert_eq!(
            events
                .iter()
                .filter(|e| **e == Domain("record fields bound", 1))
                .count(),
            1
        );
        // Warm the cache, then mutate its shell. Neither the gathered
        // column nor a second occurrence of the same row can share it.
        typed
            .materialize_column()
            .variable(0)
            .dot_insert("n", json!(90).into());
        let picked = typed.pick(&Rc::from([0, 0, 1]));
        let dense = picked.materialize_column();
        assert_eq!(dense.variable(0).to_value()["n"], 4);
        dense.variable(0).dot_insert("n", json!(91).into());
        assert_eq!(dense.variable(1).to_value()["n"], 4);
        let changed = Variable::from(json!({"n":6}));
        let overlay = Leaf::stitched(
            vec![typed, Leaf::Any(Rc::from([changed.clone()]))],
            Rc::from([(0, 0), (1, 0), (0, 1)]),
        );
        inspect::record_columns();
        let frozen = overlay.freeze_with(|_, value| value);
        let out = publish(Data::one("target".into(), overlay));
        let events = inspect::columns();
        assert!(
            events.contains(&Domain("output cells adapted", 1)),
            "{events:?}"
        );
        assert!(
            events.contains(&Domain("output containers copied", 1)),
            "{events:?}"
        );
        changed.dot_insert("n", json!(92).into());
        let public = out.columns[0].1.column();
        assert_eq!(public.variable(1).to_value()["n"], 6);
        public.variable(1).dot_insert("n", json!(93).into());
        public.variable(0).dot_insert("n", json!(94).into());
        for (row, expected) in [4, 6, 5].into_iter().enumerate() {
            assert_eq!(frozen.materialize(row).to_value()["n"], expected);
            assert_eq!(
                frozen.materialize_column().variable(row).to_value()["n"],
                expected
            );
        }
        assert_eq!(out.row(2).to_value()["target"]["n"], 5);
        assert_eq!(changed.to_value()["n"], 92);
    }

    #[test]
    fn one_stored_descendant_leaves_other_rows_structural() {
        use super::super::Object;
        let alias = Variable::from(json!({"x":1}));
        let mut cells = vec![Variable::Null; 1024];
        cells[65] = alias.clone();
        let dynamic = Column::new(Values::Any(&cells));
        let fields = [("a", dynamic), ("b", dynamic)];
        for native in [false, true] {
            inspect::record_columns();
            let target = if native {
                Leaf::input(
                    Column::new(Values::Struct {
                        fields: &fields,
                        len: 1024,
                    }),
                    1024,
                )
            } else {
                let field = Leaf::input(dynamic, 1024);
                Object::structural(Data::from_fields(
                    1024,
                    vec![("a".into(), field.clone()), ("b".into(), field)],
                ))
            };
            let untouched = publish(Data::one("target".into(), target.clone()));
            let log = inspect::columns();
            assert!(log.contains(&Domain("output cells adapted", 1)), "{log:?}");
            assert_eq!(untouched.row(65).to_value()["target"]["b"]["x"], 1);
            inspect::record_columns();
            let changed = Variable::from(json!({"new":42}));
            let mut positions: Vec<_> = (0..1024).map(|i| (0, i)).collect();
            positions[400] = (1, 0);
            let overlay = Leaf::stitched(
                vec![target, Leaf::Any(Rc::from([changed]))],
                positions.into(),
            );
            let out = publish(Data::one("target".into(), overlay));
            let log = inspect::columns();
            assert!(log.contains(&Domain("output cells adapted", 2)), "{log:?}");
            // The two source aliases require one common copy. The selected
            // record shell and the writer's fresh result pass through.
            assert!(
                log.contains(&Domain("output containers copied", 1)),
                "{log:?}"
            );
            assert!(
                log.contains(&Domain("output containers transferred", 2)),
                "{log:?}"
            );
            assert!(!log
                .iter()
                .any(|e| matches!(e, Domain("record aggregate", _))));
            assert_eq!(out.row(66).to_value()["target"], json!({"a":null,"b":null}));
            assert_eq!(out.row(400).to_value()["target"], json!({"new":42}));
            let record = out.columns[0].1.get(65);
            record.dot_insert("a.x", json!(7).into());
            assert_eq!(record.to_value()["b"]["x"], 7);
            assert_eq!(alias.to_value()["x"], 1);
        }
    }

    #[test]
    fn nullable_structural_receivers_distinguish_null_and_missing() {
        use super::super::Object;
        let mut fields = Data::one(
            "n".into(),
            Leaf::input(Column::with_validity(Values::I64(&[1, 2, 3]), &[3], 0), 3),
        );
        fields.nulls = Some(Rc::from([2]));
        let target = Object::structural(fields);
        let output = publish(Data::one("target".into(), target));
        assert_eq!(output.row(0).to_value(), json!({"target":{"n":1}}));
        assert_eq!(output.row(1).to_value(), json!({"target":null}));
        assert_eq!(output.row(2).to_value(), json!({}));
    }

    #[test]
    fn structural_receivers_isolate_mutable_descendants_and_clean_hidden_members() {
        use super::super::Object;
        let shared = Variable::from(json!({"n":1}));
        let original = Leaf::Any(Rc::from([shared.clone()]));
        let mutable = Object::structural(Data::one("alias".into(), original.clone()));
        assert!(matches!(&mutable, Leaf::Object(_)));
        let out = publish(Data::from_fields(
            1,
            vec![("target".into(), mutable), ("copy".into(), original)],
        ));
        out.columns[1].1.get(0).dot_insert("n", json!(2).into());
        assert_eq!(out.row(0).to_value()["target"]["alias"]["n"], 2);
        assert_eq!(shared.to_value()["n"], 1);

        let hidden = Object::structural(Data::one(
            "$nodes".into(),
            Leaf::input(Column::new(Values::I64(&[1])), 1),
        ));
        let overlay = Leaf::stitched(
            vec![hidden, Leaf::Any(Rc::from([shared]))],
            Rc::from([(0, 0), (1, 0)]),
        );
        let out = publish(Data::one("target".into(), overlay));
        assert_eq!(out.row(0).to_value()["target"], json!({}));
        assert_eq!(out.row(1).to_value()["target"], json!({"n":1}));
    }

    #[test]
    fn record_views_copy_only_mutable_fields_with_the_outer_request() {
        let original = Variable::from(json!({"x":1,"$nodes":{"hidden":true}}));
        let handles = Leaf::Any(vec![original.clone(); 3].into());
        let values = [3, 5, 8];
        let numbers = Leaf::input(Column::new(Values::I64(&values)), 3);
        let fields: Vec<crate::compiled::leaf::Field<'_>> = vec![
            (Symbol::from("count"), numbers, Rc::from([7])),
            (Symbol::from("target"), handles.clone(), Rc::from([7])),
            (Symbol::from("more.alias"), handles, Rc::from([7])),
        ];
        let records = Records::new(2, vec![0, 2, 3], vec![3], fields, None);
        let list = Leaf::Records(Rc::new(records));
        // Warm the dense cache before taking either independent snapshot.
        assert_eq!(
            list.materialize_column().variable(1).to_value()[0]["target"]["x"],
            1
        );
        let nested = List::leaf(list.clone(), Rc::from([0, 1, 2]), Rc::from([3]));
        let data = Data::from_fields(
            2,
            vec![
                ("items".into(), list),
                ("nested".into(), nested),
                ("alias".into(), Leaf::Any(vec![original.clone(); 2].into())),
            ],
        );
        inspect::record_columns();
        let frozen = data.snapshot();
        let output = publish(data);
        let events = inspect::columns();
        assert!(
            events.contains(&Domain("output containers copied", 2)),
            "{events:?}"
        );
        assert!(
            events.contains(&Domain("snapshot containers copied", 4)),
            "{events:?}"
        );
        assert!(!events
            .iter()
            .any(|e| matches!(e, Domain("record item objects" | "list dense records", _))));
        assert!(matches!(&frozen.fields[0].1, Leaf::Records(_)));
        let records = output.columns[0].1.records().unwrap();
        let Values::I64(buffer) = records.fields[0].1.values else {
            panic!("lost primitive")
        };
        assert!(std::ptr::eq(buffer, values.as_slice()));
        let target = records.fields[1].1.variable(0);
        target.dot_insert("x", json!(7).into());
        assert_eq!(target.to_value(), json!({"x":7}));
        assert_eq!(
            records.fields[2].1.variable(1).to_value(),
            json!({"alias":{"x":7}})
        );
        assert_eq!(records.fields[1].1.variable(2).to_value(), json!({"x":1}));
        assert_eq!(output.row(0).to_value()["nested"][0][1]["target"]["x"], 7);
        assert_eq!(output.columns[2].1.get(0).to_value()["x"], 7);
        assert_eq!(
            output.columns[0].1.column().variable(1).to_value()[0]["target"]["x"],
            1
        );
        assert_eq!(original.to_value()["x"], 1);
        original.dot_insert("x", json!(11).into());
        assert_eq!(
            frozen.materialize_row(0).to_value()["items"][0]["target"]["x"],
            1
        );
        assert_eq!(output.row(1).to_value()["alias"]["x"], 1);
    }

    #[test]
    fn empty_selections_do_not_publish_unselected_backing_handles() {
        let hidden = [Variable::from(json!({"x":1}))];
        let list = Column::with_validity(
            Values::List {
                offsets: &[0, 1, 1],
                child: Dictionary::Any(&hidden),
            },
            &[2],
            0,
        );
        let coded = Values::Dict {
            keys: &[0, 1],
            values: Dictionary::Column(&list),
        };
        for (column, first) in [
            (list, json!({})),
            (Column::with_validity(coded, &[2], 0), json!({})),
            // A valid reference to a null list is an explicit null.
            (Column::new(coded), json!({"items":null})),
        ] {
            let output = publish(Data::one("items".into(), Leaf::input(column, 2)));
            assert_eq!(output.row(0).to_value(), first);
            assert_eq!(output.row(1).to_value(), json!({"items":[]}));
            let Values::Any(cells) = output.columns[0].1.column().values else {
                panic!("exposed the source list or dictionary");
            };
            assert_eq!(cells.len(), 2);
            assert_eq!(cells[0], Variable::Null);
            assert_eq!(cells[1].to_value(), json!([]));
        }

        let field = Leaf::input(Column::new(Values::Any(&hidden)), 1);
        let records = Records::new(
            2,
            vec![0, 1, 1],
            vec![3],
            vec![(Symbol::from("item"), field, Rc::from([1]))],
            None,
        );
        let picked = Leaf::Records(Rc::new(records)).pick(&Rc::from([1]));
        let _ = picked.records().unwrap();
        let output = publish(Data::one("items".into(), picked));
        let compact = output.columns[0].1.records().unwrap();
        assert_eq!(compact.offsets, [0, 0]);
        assert!(matches!(compact.fields[0].1.values, Values::Any(cells) if cells.is_empty()));
    }

    #[test]
    fn a_lent_array_inside_a_repeated_record_never_crosses_requests() {
        for warm in [false, true] {
            let numbers = Leaf::input(Column::new(Values::I64(&[1, 2])), 2);
            let inner = List::leaf(numbers, Rc::from([0, 2]), Rc::from([1]));
            let records = Leaf::Records(Rc::new(Records::new(
                1,
                vec![0, 1],
                vec![1],
                vec![("items".into(), inner.clone(), Rc::from([1]))],
                None,
            )));
            let mixed = Leaf::stitched(vec![records], Rc::from([(0, 0), (0, 0)]));
            if warm {
                assert!(!contains_handles(&mixed));
                let _ = mixed.materialize_column();
            }
            let owner = Rc::new(());
            let held = inner.lane_rows(&owner, None)[0].as_array().unwrap();
            held.borrow_mut().swap(0, 1);
            assert!(!mixed.plain_lists());
            assert!(contains_handles(&mixed));
            let mut data = Data::one("players".into(), mixed);
            data.isolate_output(&[]);
            let get = |row| {
                let players = data.fields[0].1.materialize(row).as_array().unwrap();
                let first = players.borrow()[0].clone();
                first.dot("items").unwrap().as_array().unwrap()
            };
            let left = get(0);
            let right = get(1);
            assert!(!Rc::ptr_eq(&left, &held));
            assert!(!Rc::ptr_eq(&left, &right));
            left.borrow_mut().clear();
            held.borrow_mut().clear();
            assert_eq!(
                data.materialize_row(0).to_value()["players"][0]["items"],
                json!([])
            );
            assert_eq!(
                data.materialize_row(1).to_value()["players"][0]["items"],
                json!([2, 1])
            );
        }
    }

    #[test]
    fn selected_record_publication_borrows_live_members_before_date_conversion() {
        for dated in [false, true] {
            for warm in [false, true] {
                let numbers = Leaf::input(Column::new(Values::I64(&[1, 2, 3])), 3);
                let inner = List::leaf(numbers, Rc::from([0, 1, 3]), Rc::from([3]));
                let sibling = if dated {
                    let date =
                        zen_expression::DateValue::from_text("2025-03-22T13:15:00+02:00").unwrap();
                    Leaf::Any(Rc::from([json!(0).into(), date]))
                } else {
                    Leaf::input(Column::new(Values::I64(&[0, 7])), 2)
                };
                let records = Leaf::Records(Rc::new(Records::new(
                    2,
                    vec![0, 1, 2],
                    vec![3],
                    vec![
                        ("when".into(), sibling, Rc::from([3])),
                        ("items".into(), inner.clone(), Rc::from([3])),
                    ],
                    None,
                )));
                let picked = records.borrow_rows(&Rc::from([1]));
                if warm {
                    let _ = picked.records().unwrap();
                    let _ = picked.materialize_column();
                }
                let owner = Rc::new(());
                let alias = inner.lane_rows(&owner, Some(&[1]))[1].clone();
                let live = alias.as_array().unwrap();
                live.borrow_mut().swap(0, 1);
                let expected = picked.materialize(0).to_value();
                let mut data = Data::from_fields(
                    1,
                    vec![
                        ("players".into(), picked),
                        ("alias".into(), Leaf::Any(Rc::from([alias]))),
                    ],
                );
                inspect::record_columns();
                let frozen = data.snapshot();
                data.isolate_output(&[]);
                let log = inspect::columns();
                assert!(
                    !log.iter().any(|e| matches!(
                        e,
                        Domain(
                            "record item objects"
                                | "list dense records"
                                | "list items materialized",
                            _
                        )
                    )),
                    "{log:?}"
                );
                let view = OutputColumn::exact(data.fields[0].1.clone());
                let directory = view.records().expect("selected directory");
                assert_eq!(directory.offsets, [0, 1]);
                let when = directory.fields[0].1.variable(0);
                assert_eq!(zen_expression::DateValue::is(&when), dated);
                assert_eq!(view.get(0).to_value(), expected);
                let items = directory.fields[1].1.variable(0).as_array().unwrap();
                assert!(!Rc::ptr_eq(&items, &live));
                assert!(Rc::ptr_eq(
                    &items,
                    &data.fields[1].1.materialize(0).as_array().unwrap()
                ));
                items.borrow_mut().clear();
                assert_eq!(data.materialize_row(0).to_value()["alias"], json!([]));
                assert_eq!(live.borrow().len(), 2);
                assert_eq!(frozen.materialize_row(0).to_value()["players"], expected);
            }
        }
    }

    #[test]
    fn nested_loans_survive_warmed_slot_directories_and_mixed_parent_selections() {
        use crate::compiled::runtime::identity;

        let owner = Rc::new(());
        let values = Leaf::input(Column::new(Values::I64(&[1, 2, 3])), 3);
        let raw = List::leaf(values, Rc::from([0, 1, 3]), Rc::from([3]));
        let inner = raw.pick(&Rc::from([0, 1]));
        let wrap = |key: &'static str, field| {
            Leaf::Records(Rc::new(Records::new(
                2,
                vec![0, 1, 2],
                vec![3],
                vec![(Symbol::from(key), field, Rc::from([3]))],
                None,
            )))
        };
        let players = wrap("items", inner.clone());
        let team = Data::one("players".into(), players).history_object();
        let groups = List::leaf(team.clone(), Rc::from([0, 1, 2]), Rc::from([3]));
        let outer = wrap("groups", groups);
        let mixed = Leaf::stitched(
            vec![outer.clone(), outer],
            Rc::from([(1, 1), (0, 0), (1, 0)]),
        );
        let picked = mixed.pick(&Rc::from([0, 1, 0, 0]));
        let view = Leaf::masked(picked, &Rc::from([7]));
        assert!(!team.plain_lists());
        assert!(!contains_handles(&team));
        assert!(!contains_handles(&view));
        assert!(!identity::selected_handles(&view));
        let _ = view.materialize_column();

        // Lend from the earlier gather only. The raw array remains cold.
        let held = inner.lane_rows(&owner, Some(&[1]))[1].clone();
        held.as_array().unwrap().borrow_mut().reverse();
        assert!(!raw.exposed_lists());
        assert!(contains_handles(&team));
        assert!(contains_handles(&view));
        assert!(identity::selected_handles(&view));
        assert!(identity::stores_handle(&view, 0));
        assert!(!identity::stores_handle(&view, 1));
        assert!(!identity::stores_handle(&view, 3));
        let aliases = Leaf::Any(Rc::from([
            held.clone(),
            Variable::Null,
            held.clone(),
            Variable::Null,
        ]));
        let mut data = Data::from_fields(4, vec![("root".into(), view), ("alias".into(), aliases)]);
        let path =
            |row: &serde_json::Value| row["root"][0]["groups"][0]["players"][0]["items"].clone();
        inspect::record_columns();
        data.isolate_output(&[]);
        let log = inspect::columns();
        // Each active array is reached in item coordinates. Neither
        // record level needs a shell, even on a repeated parent.
        let built = log
            .iter()
            .map(|event| match event {
                Domain("record item objects", n) => *n,
                _ => 0,
            })
            .sum::<usize>();
        assert_eq!(built, 0, "{log:?}");
        assert!(
            log.contains(&Domain("transfer structural items", 2)),
            "{log:?}"
        );
        assert!(log.contains(&Domain("output cells adapted", 2)), "{log:?}");
        let output = OutputColumn::exact(data.fields[0].1.clone());
        assert!(output.records().is_none());
        let alias = data.fields[1].1.materialize(0).as_array().unwrap();
        alias.borrow_mut().clear();
        assert_eq!(path(&data.materialize_row(0).to_value()), json!([]));
        assert_eq!(path(&data.materialize_row(1).to_value()), json!([1]));
        assert_eq!(path(&data.materialize_row(2).to_value()), json!([3, 2]));
        assert!(data.materialize_row(3).dot("root").is_none());
        assert_eq!(held.to_value(), json!([3, 2]));
        let public = output.column();
        assert_eq!(
            public.variable(0).to_value()[0]["groups"][0]["players"][0]["items"],
            json!([])
        );
        assert_eq!(public.variable(3), Variable::Null);
    }

    #[test]
    fn a_live_weave_keeps_its_own_repeated_array_and_skips_the_cold_record() {
        let values = Leaf::input(Column::new(Values::I64(&[1, 2])), 2);
        let list = List::leaf(values, Rc::from([0, 2]), Rc::from([1]));
        let records = Leaf::Records(Rc::new(Records::new(
            1,
            vec![0, 1],
            vec![1],
            vec![("x".into(), Leaf::nulls(1), Rc::from([1]))],
            None,
        )));
        let mixed = Leaf::stitched(vec![records, list], Rc::from([(1, 0), (0, 0), (1, 0)]));
        let held = mixed.lane_rows(&Rc::new(()), Some(&[0, 2]));
        let first = held[0].as_array().unwrap();
        let second = held[2].as_array().unwrap();
        assert!(!Rc::ptr_eq(&first, &second));
        first.borrow_mut().reverse();
        second.borrow_mut().clear();
        inspect::record_columns();
        let out = publish(Data::from_fields(
            3,
            vec![
                ("list".into(), mixed),
                ("alias".into(), Leaf::Any(held.into())),
            ],
        ));
        let log = inspect::columns();
        assert!(
            !log.iter()
                .any(|e| matches!(e, Domain("record item objects", _))),
            "{log:?}"
        );
        assert_eq!(out.row(0).to_value()["list"], json!([2, 1]));
        assert_eq!(out.row(1).to_value()["list"], json!([{"x":null}]));
        assert_eq!(out.row(2).to_value()["list"], json!([]));
        let copied = out.columns[0].1.get(2).as_array().unwrap();
        assert!(Rc::ptr_eq(
            &copied,
            &out.columns[1].1.get(2).as_array().unwrap()
        ));
        assert!(!Rc::ptr_eq(&copied, &second));
    }

    #[test]
    fn an_outer_and_an_inner_loan_leave_the_unreached_record_span_cold() {
        let owner = Rc::new(());
        let numbers = Leaf::input(Column::new(Values::I64(&[1, 2, 3, 4])), 4);
        let inner = List::leaf(numbers, Rc::from([0, 1, 3, 4]), Rc::from([7]));
        let records = Leaf::Records(Rc::new(Records::new(
            3,
            vec![0, 1, 2, 3],
            vec![7],
            vec![("items".into(), inner.clone(), Rc::from([7]))],
            None,
        )));
        let outer = List::leaf(records, Rc::from([0, 1, 2, 3]), Rc::from([7]));
        let first = outer.lane_rows(&owner, Some(&[0]))[0].clone();
        let second = inner.lane_rows(&owner, Some(&[1]))[1].clone();
        first.as_array().unwrap().borrow_mut().clear();
        second.as_array().unwrap().borrow_mut().reverse();
        let aliases = Leaf::Any(Rc::from([first, second.clone(), Variable::Null]));
        let data = Data::from_fields(3, vec![("nested".into(), outer), ("alias".into(), aliases)]);
        let frozen = data.snapshot();
        let private = data.clone().private();
        let observed = data.fields[0].1.freeze_with(|_, value| value);
        inspect::record_columns();
        let out = publish(data);
        let log = inspect::columns();
        let built: Vec<_> = log
            .iter()
            .filter_map(|event| match event {
                Domain("record item objects", count) => Some(*count),
                _ => None,
            })
            .collect();
        assert!(built.is_empty(), "{log:?}");
        assert!(
            log.contains(&Domain("transfer packed parents", 2)),
            "{log:?}"
        );
        // The third inner array had no handle at capture. Its first
        // loan must not retroactively edit the untouched outer span.
        let third = inner.lane_rows(&owner, Some(&[2]))[2].as_array().unwrap();
        third.borrow_mut().clear();
        assert_eq!(inner.materialize(2).to_value(), json!([]));
        for snapshot in [&frozen, &private] {
            let alias = snapshot.fields[1].1.materialize(1).as_array().unwrap();
            alias.borrow_mut().clear();
            assert_eq!(
                snapshot.materialize_row(1).to_value()["nested"],
                json!([[{"items":[]}]])
            );
            assert_eq!(
                snapshot.materialize_row(2).to_value()["nested"],
                json!([[{"items":[4]}]])
            );
        }
        assert_eq!(
            observed.materialize(1).to_value(),
            json!([[{"items":[3, 2]}]])
        );
        assert_eq!(observed.materialize(2).to_value(), json!([[{"items":[4]}]]));
        assert_eq!(out.row(0).to_value()["nested"], json!([]));
        assert_eq!(out.row(1).to_value()["nested"], json!([[{"items":[3, 2]}]]));
        out.columns[1]
            .1
            .get(1)
            .as_array()
            .unwrap()
            .borrow_mut()
            .clear();
        assert_eq!(out.row(1).to_value()["nested"], json!([[{"items":[]}]]));
        assert_eq!(out.row(2).to_value()["nested"], json!([[{"items":[4]}]]));
        assert_eq!(second.to_value(), json!([3, 2]));
    }

    #[test]
    fn cold_snapshots_survive_the_first_loan_through_wrapped_and_repeated_selections() {
        for warm in [false, true] {
            let values = Leaf::input(Column::new(Values::I64(&[1, 2, 3, 4])), 4);
            let list = List::leaf(values.clone(), Rc::from([0, 2, 4]), Rc::from([3]));
            let items = list.pick(&Rc::from([1, 0]));
            let records = Leaf::Records(Rc::new(Records::new(
                2,
                vec![0, 1, 2],
                vec![3],
                vec![("items".into(), items.clone(), Rc::from([3]))],
                None,
            )));
            let object = Data::one("players".into(), records).history_object();
            let sparse = Leaf::scattered(object, Rc::from([0, 2]), 3);
            let view = Leaf::stitched(
                vec![sparse, Leaf::nulls(1)],
                Rc::from([(0, 2), (0, 0), (0, 2), (1, 0)]),
            );
            let root = Leaf::masked(view, &Rc::from([7]));
            let mut data = Data::from_fields(
                4,
                vec![("team".into(), root.clone()), ("n".into(), values.clone())],
            );
            if warm {
                let _ = root.materialize_column();
                let _ = list.materialize_column();
                assert!(!contains_handles(&root));
            }
            inspect::record_columns();
            let trace = root.freeze_with(|_, value| value);
            let snapshot = data.snapshot();
            let private = data.clone().private();
            data.isolate_output(&[]);
            let log = inspect::columns();
            assert!(
                !log.iter().any(|e| matches!(
                    e,
                    Domain(
                        "record item objects"
                            | "list items materialized"
                            | "output cells adapted"
                            | "history detached cells"
                            | "snapshot cells adapted",
                        _
                    )
                )),
                "{log:?}"
            );
            for copy in [&snapshot, &private, &data] {
                assert!(copy.fields[1].1.same(&values));
            }
            let live = items.lane_rows(&Rc::new(()), None);
            live[0].as_array().unwrap().borrow_mut().clear();
            live[1].as_array().unwrap().borrow_mut().swap(0, 1);
            assert_eq!(
                root.materialize(0).to_value()["players"][0]["items"],
                json!([2, 1])
            );
            assert_eq!(
                root.materialize(1).to_value()["players"][0]["items"],
                json!([])
            );
            for captured in [
                &trace,
                &snapshot.fields[0].1,
                &private.fields[0].1,
                &data.fields[0].1,
            ] {
                assert!(!contains_handles(captured));
                for (row, expected) in [json!([1, 2]), json!([3, 4]), json!([1, 2])]
                    .into_iter()
                    .enumerate()
                {
                    assert_eq!(
                        captured.materialize(row).to_value()["players"][0]["items"],
                        expected
                    );
                    let dense = captured.materialize_column().variable(row);
                    assert_eq!(dense.to_value()["players"][0]["items"], expected);
                }
                assert!(!captured.present_at(3));
            }
        }
    }

    #[test]
    fn changing_one_field_also_seals_the_unlent_record_and_object_siblings() {
        let values = Leaf::input(Column::new(Values::I64(&[1, 2, 3])), 3);
        let items = List::leaf(values, Rc::from([0, 1, 3]), Rc::from([3]));
        let held = Variable::from(json!([8]));
        let alias = Leaf::Any(Rc::from([held.clone(), Variable::Null]));
        let record = Leaf::Records(Rc::new(Records::new(
            2,
            vec![0, 1, 2],
            vec![3],
            vec![
                ("items".into(), items.clone(), Rc::from([3])),
                ("alias".into(), alias.clone(), Rc::from([3])),
            ],
            None,
        )));
        let object = Data::from_fields(
            2,
            vec![
                ("items".into(), items.clone()),
                ("alias".into(), alias.clone()),
            ],
        )
        .history_object();
        let mut data = Data::from_fields(
            2,
            vec![
                ("r".into(), record),
                ("o".into(), object),
                ("alias".into(), alias),
            ],
        );
        inspect::record_columns();
        let snapshot = data.snapshot();
        let private = data.clone().private();
        data.isolate_output(&[]);
        let log = inspect::columns();
        assert!(
            !log.iter()
                .any(|e| matches!(e, Domain("record item objects", _))),
            "{log:?}"
        );
        held.as_array().unwrap().borrow_mut().clear();
        let later = items.lane_rows(&Rc::new(()), Some(&[1]))[1]
            .as_array()
            .unwrap();
        later.borrow_mut().swap(0, 1);
        assert_eq!(items.materialize(1).to_value(), json!([3, 2]));
        for copy in [&snapshot, &private, &data] {
            let own = copy.fields[2].1.materialize(0).as_array().unwrap();
            assert_eq!(copy.materialize_row(0).to_value()["alias"], json!([8]));
            own.borrow_mut().clear();
            let first = copy.materialize_row(0).to_value();
            assert_eq!(first["r"][0]["alias"], json!([]));
            assert_eq!(first["o"]["alias"], json!([]));
            let second = copy.materialize_row(1).to_value();
            assert_eq!(second["r"][0]["items"], json!([2, 3]));
            assert_eq!(second["o"]["items"], json!([2, 3]));
        }
    }

    #[test]
    fn scatter_and_pick_of_nested_lists_preserve_the_child_loan_only_in_reached_rows() {
        let numbers = Leaf::input(Column::new(Values::I64(&[1, 2, 3])), 3);
        let child = List::leaf(numbers, Rc::from([0, 1, 3]), Rc::from([3]));
        let outer = List::leaf(child.clone(), Rc::from([0, 1, 2]), Rc::from([3]));
        let sparse = Leaf::scattered(outer, Rc::from([1, 2]), 3);
        let picked = sparse.pick(&Rc::from([2, 1, 0, 2]));
        assert!(!contains_handles(&picked));
        let held = child.lane_rows(&Rc::new(()), Some(&[1]))[1].clone();
        held.as_array().unwrap().borrow_mut().reverse();
        assert!(contains_handles(&picked));
        let aliases = Leaf::Any(Rc::from([
            held.clone(),
            Variable::Null,
            Variable::Null,
            held.clone(),
        ]));
        let output = publish(Data::from_fields(
            4,
            vec![("nested".into(), picked), ("alias".into(), aliases)],
        ));
        assert_eq!(output.row(0).to_value()["nested"], json!([[3, 2]]));
        output.columns[1]
            .1
            .get(0)
            .as_array()
            .unwrap()
            .borrow_mut()
            .clear();
        assert_eq!(output.row(0).to_value()["nested"], json!([[]]));
        assert_eq!(output.row(1).to_value()["nested"], json!([[1]]));
        assert!(output.row(2).dot("nested").is_none());
        assert_eq!(output.row(3).to_value()["nested"], json!([[3, 2]]));
        assert_eq!(held.to_value(), json!([3, 2]));
    }

    #[test]
    fn a_dense_lane_loan_survives_a_same_length_edit_after_its_handle_drops() {
        for dense in [false, true] {
            let child = Leaf::input(Column::new(Values::I64(&[2, 4])), 2);
            let list = List::leaf(child, Rc::from([0, 2]), Rc::from([1]));
            let _ = list.materialize_column();
            assert!(!list.exposed_lists());
            {
                let array = if dense {
                    list.materialize_lane_column().variable(0)
                } else {
                    list.lane_rows(&Rc::new(()), None).remove(0)
                };
                array.as_array().unwrap().borrow_mut().reverse();
            }
            assert!(list.exposed_lists());
            let frozen = list.freeze_with(|_, value| value);
            assert_eq!(frozen.materialize(0).to_value(), json!([4, 2]));
            let output = publish(Data::one("items".into(), list));
            assert_eq!(output.columns[0].1.get(0).to_value(), json!([4, 2]));
            output.columns[0]
                .1
                .column()
                .variable(0)
                .as_array()
                .unwrap()
                .borrow_mut()
                .clear();
            assert_eq!(frozen.materialize(0).to_value(), json!([4, 2]));
        }
    }

    #[test]
    fn publication_seals_only_the_lent_plain_list_and_preserves_repeated_request_isolation() {
        let child = Leaf::input(Column::new(Values::I64(&[3; 4099])), 4099);
        let list = List::leaf(child, Rc::from([0, 4096, 4099]), Rc::from([3]));
        let current = list.lane_rows(&Rc::new(()), Some(&[1]))[1]
            .as_array()
            .unwrap();
        current.borrow_mut().pop();
        let repeated = list.borrow_rows(&Rc::from([1, 0, 1]));
        inspect::record_columns();
        let output = publish(Data::one("items".into(), repeated));
        let log = inspect::columns();
        assert!(log.contains(&Domain("output cells adapted", 2)), "{log:?}");
        assert!(!log
            .iter()
            .any(|event| matches!(event, Domain("list items materialized", _))));
        current.borrow_mut().clear();
        let left = output.columns[0].1.get(0).as_array().unwrap();
        let right = output.columns[0].1.get(2).as_array().unwrap();
        assert!(!Rc::ptr_eq(&left, &right));
        assert_eq!(left.borrow().len(), 2);
        left.borrow_mut().clear();
        assert_eq!(right.borrow().len(), 2);
    }

    #[test]
    fn repeated_positions_never_publish_a_cached_list_shell_twice() {
        let child = Leaf::input(Column::new(Values::I64(&[1])), 1);
        let list = List::leaf(child, Rc::from([0, 1]), Rc::from([1]));
        let _ = list.materialize_column();
        let picked = Leaf::masked(list.clone(), &Rc::from([1])).pick(&Rc::from([0, 0]));
        let stitched = Leaf::stitched(vec![list], Rc::from([(0, 0), (0, 0)]));
        for leaf in [picked, stitched] {
            inspect::record_columns();
            let output = publish(Data::one("items".into(), leaf));
            assert!(inspect::columns().is_empty());
            let column = output.columns[0].1.column();
            column.variable(0).as_array().unwrap().borrow_mut().clear();
            assert_eq!(column.variable(1).to_value(), json!([1]));
            assert_eq!(output.columns[0].1.get(1).to_value(), json!([1]));
        }
    }

    #[test]
    fn irregular_nested_dictionary_lists_keep_aliases_after_mixed_tile_scatter() {
        let shared = Variable::from(json!({"x":1}));
        let cells = [shared.clone()];
        let base = Column::new(Values::Any(&cells));
        let fields = [("a.b", base)];
        let record = Column::new(Values::Struct {
            fields: &fields,
            len: 1,
        });
        let list = Column::new(Values::List {
            offsets: &[0, 2],
            child: Dictionary::Column(&record),
        });
        let repeated = Leaf::input(
            Column::new(Values::Dict {
                keys: &[0, 0, -1],
                values: Dictionary::Column(&list),
            }),
            3,
        );
        let data = Data::from_fields(
            3,
            vec![
                ("items".into(), repeated),
                ("base".into(), Leaf::Any(vec![shared.clone(); 3].into())),
            ],
        );
        let mixed = ColumnarOutput::concatenate(vec![
            publish(data.clone()),
            publish(Data::one(
                "different".into(),
                Leaf::Any(Rc::from([shared.clone()])),
            )),
            publish(data),
        ]);
        let first = mixed.columns[0].1.column().variable(0);
        let item = first.as_array().unwrap().borrow()[0].clone();
        item.as_object()
            .unwrap()
            .borrow()
            .get_str("a.b")
            .unwrap()
            .dot_insert("x", json!(99).into());
        assert_eq!(mixed.row(0).to_value()["base"]["x"], 99);
        assert_eq!(mixed.row(0).to_value()["items"][1], json!({"a.b":null}));
        assert_eq!(mixed.row(1).to_value()["base"]["x"], 1);
        assert_eq!(mixed.row(2).to_value()["items"], json!(null));
        assert_eq!(mixed.row(3).to_value()["different"]["x"], 1);
        assert_eq!(mixed.row(4).to_value()["items"][0]["a.b"]["x"], 1);
        assert_eq!(shared.to_value(), json!({"x":1}));
    }
}
