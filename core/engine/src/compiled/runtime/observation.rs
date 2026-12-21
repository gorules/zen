//! A trace is indexed by request, but its values stay in the domain that
//! produced them. Freeze escaping handles here. Only a reader of the trace
//! needs a graph record, including for intermediate results of a fused wire.
use super::events::Payload;
use super::*;
use crate::compiled::core::list::Offsets;
use crate::compiled::core::special::Specialized;
use crate::compiled::leaf::{Bits, Leaf, ListRow, ScalarSpan};
use crate::compiled::merge::{self, Merge};
use ahash::{HashMap, HashSet};
use std::sync::OnceLock;
use zen_types::path::DotPath;
use zen_types::variable::VariableMap;

pub(super) fn movement(operation: &'static str, count: usize, width: usize) {
    Census::movement(operation, count, count.saturating_mul(width));
    #[cfg(test)]
    inspect::column(inspect::ColumnEvent::Trace(operation, count));
}

fn freeze<'a>(leaf: &Leaf<'a>) -> Leaf<'a> {
    if let Leaf::Dated(dated) = leaf {
        return dated.snapshot(freeze);
    }
    leaf.freeze_stored()
}

// A policy write is observed before receiver publication. Immutable list
// spans can be encoded directly, even when a later rule overwrites this
// path. Opaque values still need an independent snapshot at commit time.
#[derive(Clone, Debug)]
pub(crate) enum Written {
    Value(Variable),
    List(ScalarSpan),
    Records(Arc<crate::compiled::trace::RecordWrite>),
}

impl Written {
    pub(super) fn capture(leaf: &Leaf<'_>, row: usize) -> Self {
        match leaf.scalar_span(row) {
            Some(span) => Self::List(span),
            None => crate::compiled::trace::RecordWrite::capture(leaf, row)
                .map(Self::Records)
                .unwrap_or_else(|| Self::Value(leaf.materialize(row).deep_clone())),
        }
    }

    fn frozen(leaf: &Leaf<'_>, row: usize) -> Self {
        match leaf.scalar_span(row) {
            Some(span) => Self::List(span),
            None => crate::compiled::trace::RecordWrite::capture(leaf, row)
                .map(Self::Records)
                .unwrap_or_else(|| Self::Value(leaf.materialize(row))),
        }
    }

    #[cfg(test)]
    fn value(&self) -> Variable {
        match self {
            Self::Value(value) => value.clone(),
            Self::List(span) => Variable::from_array(span.iter().collect()),
            Self::Records(rows) => rows.variable(),
        }
    }

    #[cfg(test)]
    pub(crate) fn to_value(&self) -> serde_json::Value {
        self.value().to_value()
    }
}

#[cfg(test)]
impl PartialEq for Written {
    fn eq(&self, other: &Self) -> bool {
        self.value() == other.value()
    }
}

// Raw expression results are distinct from published patches. In particular,
// a null can be a recorded result even when it deletes the destination.
#[derive(Clone, Debug, Default)]
pub(crate) struct Results<'a> {
    columns: Option<Rc<[Leaf<'a>]>>,
    row: usize,
}

// A whole replacement wave can reuse its one detached field across
// private readers. Retain the collected offsets and masks, never a live
// handle or an item shell that execution might still lend.
pub(super) struct Collected(usize);

impl Collected {
    pub(super) fn capture<'a>(
        values: &[Leaf<'a>],
        offsets: &Offsets,
        shared: &mut Option<Self>,
    ) -> Option<Rc<[Leaf<'a>]>> {
        let mut dynamic = None;
        for (slot, leaf) in values.iter().enumerate() {
            // Direct Lane outputs always install every key, including
            // a null. A projected hole could change V1's output base.
            if leaf.len() != offsets.len() || !matches!(leaf, Leaf::Any(_) | Leaf::Typed(_)) {
                return None;
            }
            if !leaf.known_scalar() {
                if dynamic.is_some() {
                    return None;
                }
                dynamic = Some(slot);
            }
        }
        let slot = dynamic?;
        let (frozen, share) = values[slot].item_snapshot(offsets)?;
        if share {
            *shared = Some(Self(slot));
        }
        movement("trace results", values.len(), size_of::<Leaf>());
        let mut columns = Rc::<[Leaf<'a>]>::from(values);
        Rc::get_mut(&mut columns).unwrap()[slot] = frozen;
        Some(columns)
    }

    pub(super) fn view<'a>(
        self,
        step: &LinkedStep,
        output: &Data<'a>,
        payload: &Payload<'a>,
    ) -> Option<View<'a>> {
        let (Leaf::Records(records), Payload::Results(columns)) = (output.root()?, payload) else {
            return None;
        };
        let names = step.action.op.columns_written();
        let frozen = columns.get(self.0)?;
        if columns.len() != names.len()
            || records.fields().len() != names.len()
            || records.count() != frozen.len()
            || records.fields()[self.0].0.as_str() != names[self.0].as_ref()
        {
            return None;
        }
        let mut slot = 0;
        let mut same = true;
        let records = records.map_fields(|field, _| {
            let current = slot;
            slot += 1;
            if current == self.0 {
                frozen.clone()
            } else {
                same &= field.same(&columns[current]);
                field
            }
        })?;
        if !same {
            return None;
        }
        movement("trace shared mapped result fields", 1, size_of::<Leaf>());
        let data = Data::one(Arc::from(""), Leaf::Records(Rc::new(records)));
        Some(View::new(Source::Columns(data)))
    }
}

impl<'a> Results<'a> {
    pub(super) fn columns(values: &[Leaf<'a>]) -> Rc<[Leaf<'a>]> {
        movement("trace results", values.len(), size_of::<Leaf>());
        values.iter().map(freeze).collect()
    }

    pub(super) fn at(columns: &Rc<[Leaf<'a>]>, row: usize) -> Self {
        Self {
            columns: Some(columns.clone()),
            row,
        }
    }

    pub(crate) fn observed<'s>(
        &'s self,
        reader: &'s mut Reader,
    ) -> impl Iterator<Item = Variable> + use<'s, 'a> {
        self.columns
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(move |leaf| reader.cell(leaf, self.row))
    }

    // An output path with a new head appends its leaves to the whole
    // frozen input. Check both halves, including holes in retained fields.
    // A folded receiver, reordered commit or changed register must still
    // use the ordinary V1 merge and edit pricer.
    pub(crate) fn appended(
        &self,
        requests: &Requests<'a>,
        output: &Sample<'a>,
        input: &Sample<'a>,
        path: &str,
        keys: &[(Key, Key)],
    ) -> bool {
        let (view, row) = output.origin();
        let (base, at) = input.origin();
        let (Some(published), Some(before), Some(columns)) =
            (&view.0, &base.0, self.columns.as_deref())
        else {
            return false;
        };
        let (Source::Columns(after), Source::Columns(old)) = (&**published, &**before) else {
            return false;
        };
        let head = data::head(path);
        if row != self.row
            || row != at
            || row >= after.rows
            || columns.len() != keys.len()
            || after.fields.len() != old.fields.len() + keys.len()
            || head == "$nodes"
            || !path.split('.').all(DotPath::plain)
            || keys.is_empty()
        {
            return false;
        }
        // The frozen prefix and the head of the first new key don't
        // depend on this row. Do not rescan a wide caller for each result.
        // A different pair gets its own check. The suffix below must
        // still match this event's exact result names, cells and presence.
        let check = || {
            let first = &after.fields[old.fields.len()].0;
            Census::domain("trace wrapped prefix fields checked", old.fields.len(), 0);
            scalar_layout(old)
                && old.fields.within(data::head(first)).is_none()
                && same_prefix(old, after)
        };
        let retained = if after.rows > 1 {
            let (before, published, valid) = requests
                .appended
                .get_or_init(|| (Rc::downgrade(before), Rc::downgrade(published), check()));
            if base.denotes(before) && view.denotes(published) {
                *valid
            } else {
                check()
            }
        } else {
            check()
        };
        retained
            && after.fields[old.fields.len()..]
                .iter()
                .zip(keys)
                .zip(columns)
                .all(|(((key, leaf), (_, name)), cell)| {
                    DotPath::tail(key, path) == Some(name.as_ref())
                        && leaf.same(cell)
                        && leaf.present_at(row)
                })
    }

    // A native date materializes as Dynamic. Its wire value is always
    // text. Do not invoke a user-defined DynamicVariable to test this.
    pub(crate) fn native_date(&self, index: usize) -> bool {
        self.columns
            .as_deref()
            .and_then(|columns| columns.get(index))
            .filter(|leaf| matches!(leaf, Leaf::Input(_) | Leaf::Typed(_)))
            .and_then(Leaf::native_storage)
            .is_some_and(|c| matches!(c.values, zen_expression::lane::Values::Date(_)))
    }

    // Probes and shared publications can use the same frozen cells.
    // Check the exact occurrence and the entire flat write, including
    // holes. A committed collision or a different base needs the reader.
    pub(crate) fn published(
        &self,
        output: &Sample<'a>,
        input: &Sample<'a>,
        keys: &[(Key, Key)],
        patch: bool,
    ) -> bool {
        let (view, row) = output.origin();
        let Some(columns) = self.columns.as_deref() else {
            return false;
        };
        if row != self.row || columns.len() != keys.len() {
            return false;
        }
        let data = match view.0.as_deref() {
            Some(Source::Columns(data)) if !patch => data,
            Some(Source::Patch(base, data, merged))
                if patch && merged.is_empty() && base.at(row).same_occurrence(input) =>
            {
                data
            }
            Some(Source::Overlay(base, value)) if patch && base.at(row).same_occurrence(input) => {
                let Some(Source::Columns(data)) = value.0.as_deref() else {
                    return false;
                };
                data
            }
            _ => return false,
        };
        row < data.rows
            && data.order.is_none()
            && data.nulls.is_none()
            && data.fields.len() == keys.len()
            && data
                .fields
                .iter()
                .zip(keys)
                .zip(columns)
                .all(|(((key, leaf), (_, name)), cell)| {
                    key == name && leaf.same(cell) && leaf.present_at(row)
                })
    }

    pub(super) fn writes(&self) -> impl Iterator<Item = Written> + use<'_, 'a> {
        self.columns
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|leaf| Written::frozen(leaf, self.row))
    }
}

// Keep an exact patch collision's committed register as well as the
// expression result. Once an object is frozen, pointer equality can no
// longer tell whether its recursive merge was a no-op.
#[derive(Default)]
pub(super) struct Writes<'a> {
    pub raw: kernel::Outputs<'a>,
    pub merged: Vec<(Key, Leaf<'a>)>,
    pub choice: Option<(kernel::Hits, Vec<Vec<u8>>)>,
    pub operands: Vec<Vec<Leaf<'a>>>,
}

pub(super) type Positions = Vec<(usize, Rc<[u64]>)>;

// Provenance identifies a cached row or a live sample. Weak references
// keep the identity unique without retaining superseded column versions.
type Version<'a> = std::rc::Weak<Source<'a>>;

// Only the masked register file knows how these positions were made.
// An arbitrary ranked edit can move an existing key, even at equal value.
#[derive(Debug)]
enum Ranks<'a> {
    Store,
    Shadow(Version<'a>),
    Join {
        edges: smallvec::SmallVec<[(Version<'a>, Rc<[u64]>); 2]>,
        appended: usize,
    },
    Ordered,
}

impl<'a> Ranks<'a> {
    // Keep the actual edge masks, including duplicate and overlapping
    // edges. A single live edge retained its complete committed scope:
    // common roots use the same registers, every differing root (including
    // holes and explicit nulls) kept that edge's original insertion rank.
    fn first(&self, row: usize) -> Option<(&Version<'a>, bool)> {
        let Self::Join { edges, .. } = self else {
            return None;
        };
        let mut hits = edges.iter().filter(|(_, mask)| Bits::get(mask, row));
        let (first, _) = hits.next()?;
        Some((first, hits.next().is_none()))
    }
}

type Ranked<'a> = (Key, Leaf<'a>, Positions);

#[derive(Debug)]
enum Source<'a> {
    Columns(Data<'a>),
    // Picks and scatters carry only coordinates. The original field order
    // and presence masks belong to the frozen columns, not to the call.
    Pick(View<'a>, Rc<[usize]>),
    Scatter(View<'a>, Rc<[usize]>, View<'a>),
    Join(Vec<(View<'a>, Option<Rc<[u64]>>)>, bool),
    Path(View<'a>, Key),
    Items(View<'a>, Rc<Offsets>, Vec<(Key, Key)>),
    Collected(View<'a>, Rc<Offsets>, Rc<[u64]>),
    Child(View<'a>),
    Prefix(View<'a>, Key),
    Overlay(View<'a>, View<'a>),
    Committed(View<'a>, Vec<(Key, Leaf<'a>)>),
    // The register file supplies insertion ranks as well as the final value
    // for each changed root. A join does not need one copy of each arm.
    Ranked(View<'a>, Vec<Ranked<'a>>, Ranks<'a>),
    Patch(View<'a>, Data<'a>, Vec<(Key, Leaf<'a>)>),
    Assign(View<'a>, Data<'a>),
    Members {
        base: View<'a>,
        path: Key,
        field: Key,
        offsets: Rc<crate::compiled::core::list::Offsets>,
        values: Leaf<'a>,
    },
}

#[derive(Clone, Debug, Default)]
pub(super) struct View<'a>(Option<Rc<Source<'a>>>);

#[derive(Clone, Debug)]
pub(crate) struct Sample<'a> {
    view: View<'a>,
    row: usize,
}

fn scalar_layout(input: &Data<'_>) -> bool {
    input.nulls.is_none()
        && input.order.is_none()
        && input.root().is_none()
        && input.fields.record_layout()
        && input.fields.iter().all(|(key, leaf)| {
            leaf.native_storage().is_some()
                && (leaf.known_scalar() || input.rows == 1 && leaf.singleton_scalar())
                && key.split('.').all(DotPath::plain)
                && !DotPath::within(key, "$nodes")
        })
}

// Name, order and presence must survive capture even on a known layout.
fn same_prefix<'a>(input: &Data<'a>, data: &Data<'a>) -> bool {
    data.rows == input.rows
        && data.nulls.is_none()
        && data.order.is_none()
        && input.fields.len() <= data.fields.len()
        && input
            .fields
            .iter()
            .zip(&data.fields)
            .all(|((key, leaf), (name, frozen))| key == name && leaf.same(frozen))
}

pub(super) enum RequestSharing {
    Separate,
    PackedOnly,
    AllowDetached,
    MappedOutput(Key),
}

impl RequestSharing {
    // Called only on a plain, disjoint root layout. No escaped path or
    // descendant can conceal a pre-existing output at this position.
    fn detached(&self, input: &Data<'_>) -> bool {
        match self {
            Self::AllowDetached => true,
            Self::MappedOutput(key) => input.fields.first_slot(key).is_none(),
            Self::PackedOnly | Self::Separate => false,
        }
    }
}

// A graph's wire request precedes host projection and receiver exposure.
// A plain request with one isolated field can also serve as the root
// observation. Both consumers are private, read-only trace projections.
pub(crate) struct Requests<'a> {
    data: Data<'a>,
    shared: View<'a>,
    layout: std::cell::OnceCell<bool>,
    // Separately captured input events can still share every scalar
    // column. Cache the proof for that exact frozen version, never merely
    // its field names. No values or event buffers are retained here.
    scalar: std::cell::OnceCell<Option<Version<'a>>>,
    appended: std::cell::OnceCell<(Version<'a>, Version<'a>, bool)>,
}

impl<'a> Requests<'a> {
    pub(super) fn capture(input: &Data<'a>, sharing: &RequestSharing) -> Self {
        // Without a second reader the wire request needs its original
        // representation. Packing it here just makes every encoder rebuild
        // all the item objects, even for a replacing table.
        let (mut data, shared) = match sharing {
            RequestSharing::Separate => None,
            _ => Self::single_dynamic(input, sharing),
        }
        .unwrap_or_else(|| (input.snapshot(), false));
        let shared = if shared {
            movement("trace request rows shared", input.rows, 0);
            data.tracking = None;
            View::new(Source::Columns(data.clone()))
        } else {
            View::default()
        };
        Self {
            data,
            shared,
            layout: Default::default(),
            scalar: Default::default(),
            appended: Default::default(),
        }
    }

    fn single_dynamic(input: &Data<'a>, sharing: &RequestSharing) -> Option<(Data<'a>, bool)> {
        // Another dynamic field could alias an item or the outer list.
        // In that case the request-wide memo must still visit them together.
        let mut dynamic = None;
        for (slot, (_, leaf)) in input.fields.iter().enumerate() {
            if leaf.len() != input.rows {
                return None;
            }
            if !leaf.known_scalar() {
                if dynamic.is_some()
                    || !matches!(leaf, Leaf::Any(_) | Leaf::Input(_) | Leaf::Typed(_))
                {
                    return None;
                }
                dynamic = Some(slot);
            }
        }
        let slot = dynamic?;
        if !input.fields.plain_trace_fields()
            || !input.fields.record_layout()
            || input.fields.first_slot("$nodes").is_some()
        {
            return None;
        }
        let field = &input.fields[slot].1;
        let (frozen, shared) = if let Some(records) = field.frozen_records() {
            (records, true)
        } else if sharing.detached(input) {
            let (snapshot, shared) = field.request_snapshot()?;
            if shared {
                movement("trace detached request rows shared", input.rows, 0);
            }
            (snapshot, shared)
        } else {
            return None;
        };
        let mut data = input.clone();
        *data.fields.leaf_mut(slot) = frozen;
        Some((data, shared))
    }

    pub(super) fn view(&self) -> View<'a> {
        self.shared.clone()
    }

    pub(crate) fn materialize_row(&self, row: usize) -> Variable {
        self.data.materialize_row(row)
    }

    pub(crate) fn owns(&self, row: usize, sample: &Sample<'a>) -> bool {
        let (view, at) = sample.origin();
        row == at && self.shared.present() && self.shared.same(view)
    }

    pub(crate) fn scalar_layout(&self) -> bool {
        *self.layout.get_or_init(|| scalar_layout(&self.data))
    }

    pub(crate) fn scalar_record(&self, row: usize, sample: &Sample<'a>) -> bool {
        let (view, at) = sample.origin();
        if self.shared.present() || row != at || row >= self.data.rows {
            return false;
        }
        let version = self.scalar.get_or_init(|| {
            let source = view.0.as_ref()?;
            let Source::Columns(data) = &**source else {
                return None;
            };
            let input = &self.data;
            if input.fields.len() != data.fields.len()
                || !self.scalar_layout()
                || !same_prefix(input, data)
            {
                return None;
            }
            Census::domain("trace request scalar fields bound", input.fields.len(), 0);
            Some(Rc::downgrade(source))
        });
        version.as_ref().is_some_and(|v| view.denotes(v))
    }

    // Each dotted result needs an actual object receiver. A live column
    // underneath it proves that object exists even if the cell itself is
    // null. The linked site supplies one witness key per disjoint receiver.
    pub(crate) fn scalar_receivers(&self, row: usize, sample: &Sample<'a>, keys: &[Key]) -> bool {
        self.scalar_record(row, sample)
            && keys.iter().all(|key| {
                self.data
                    .fields
                    .last_slot(key)
                    .is_some_and(|slot| self.data.fields[slot].1.present_at(row))
            })
    }

    // Only after scalar_layout. A descendant also occupies its entire
    // top-level name. Even an absent cell is a conservative collision.
    pub(crate) fn fresh_member(&self, key: &str) -> bool {
        self.data.fields.within(key).is_none()
    }

    // Only after scalar_record. A complete replacement needs exactly one
    // present field per distinct result key, irrespective of key order.
    pub(crate) fn scalar_field(
        &self,
        row: usize,
        width: usize,
        ordinal: usize,
        key: &str,
    ) -> Option<&Leaf<'a>> {
        let fields = &self.data.fields;
        if fields.len() != width {
            return None;
        }
        let slot = if fields.get(ordinal)?.0.as_ref() == key {
            ordinal
        } else {
            fields.last_slot(key)?
        };
        let leaf = &fields[slot].1;
        leaf.present_at(row).then_some(leaf)
    }
}

impl<'a> View<'a> {
    fn new(source: Source<'a>) -> Self {
        Self(Some(Rc::new(source)))
    }

    pub fn at(&self, row: usize) -> Sample<'a> {
        Sample {
            view: self.clone(),
            row,
        }
    }

    pub fn capture(data: &Data<'a>, host: &dyn Host) -> Self {
        movement(
            "trace base fields",
            data.fields.len(),
            size_of::<(Key, Leaf)>(),
        );
        // Projection precedes detachment so the host can still identify its
        // own history. A list or record list can never be that root object.
        let mut view = data.clone();
        view.tracking = None;
        for (key, value) in view.fields.values_mut() {
            if key.is_empty() {
                *value = value.freeze_with(|_, v| match v {
                    Variable::Object(_) => host.project_trace(v),
                    _ => v,
                });
            } else if key.as_ref() == "$nodes" {
                let mut keep = None;
                *value = value.freeze_with(|i, v| {
                    if matches!(v, Variable::Object(_)) && host.injected(&v) {
                        let bits = keep.get_or_insert_with(|| Bits::ones(data.rows));
                        Bits::set(bits, i, false);
                        Variable::Null
                    } else {
                        v
                    }
                });
                if let Some(bits) = keep {
                    *value = data::masked(value.clone(), bits);
                }
                if let Some(order) = &mut view.order {
                    if let Some(mask) = value.presence(data.rows) {
                        for (_, bits) in
                            order.iter_mut().filter(|(k, _)| k.as_ref() == key.as_ref())
                        {
                            Bits::and(Rc::make_mut(bits), &mask);
                        }
                    }
                }
            } else {
                *value = freeze(value);
            }
        }
        Self::new(Source::Columns(view))
    }

    pub fn present(&self) -> bool {
        self.0.is_some()
    }

    // The linked plain names use exactly the same freeze as Results.
    // Share the immutable leaves only. Publication still owns the live
    // fields, and the caller applies the ordinary overlay and merge.
    pub(super) fn results(&self, step: &LinkedStep, raw: &Data<'a>, columns: &[Leaf<'a>]) -> Self {
        debug_assert!(matches!(step.plan.view, plan::ResultView::Results));
        let names = step.action.op.columns_written();
        if raw.fields.len() != columns.len()
            || names.len() != columns.len()
            || columns.iter().any(|leaf| leaf.len() != raw.rows)
        {
            return Self::default();
        }
        if step.action.publish.mode == Write::Patch && !self.fresh_roots(raw) {
            return Self::default();
        }
        movement(
            "trace shared result fields",
            columns.len(),
            size_of::<(Key, Leaf)>(),
        );
        Self::new(Source::Columns(Data::from_fields(
            raw.rows,
            names.iter().cloned().zip(columns.iter().cloned()).collect(),
        )))
    }

    // V1 prices edits using retained handles. Even an equal empty array
    // inside a colliding object can change the chosen edit. Prove fresh
    // roots on the complete frozen input, including any wider caller view.
    fn fresh_roots(&self, raw: &Data<'a>) -> bool {
        let mut base = self;
        // Child date normalization preserves root names. A prefixed call
        // changes only its named root. Bound this walk independently of
        // the number of preceding calls and never inspect their payloads.
        for _ in 0..4 {
            base = match base.0.as_deref() {
                Some(Source::Child(parent)) => parent,
                Some(Source::Overlay(parent, patch)) => {
                    let Some(Source::Prefix(_, path)) = patch.0.as_deref() else {
                        return false;
                    };
                    if !DotPath::plain(path)
                        || path.as_ref() == "$nodes"
                        || raw.fields.last_slot(path).is_some()
                    {
                        return false;
                    }
                    parent
                }
                _ => break,
            };
        }
        let Some(Source::Columns(data)) = base.0.as_deref() else {
            return false;
        };
        data.rows == raw.rows
            && data.nulls.is_none()
            && data.order.is_none()
            && data.fields.plain_trace_fields()
            && data.fields.record_layout()
            && raw
                .fields
                .iter()
                .all(|(key, _)| data.fields.last_slot(key).is_none())
    }

    pub fn pick(&self, rows: Option<&Rc<[usize]>>) -> Self {
        match rows.filter(|_| self.present()) {
            Some(at) => Self::new(Source::Pick(self.clone(), at.clone())),
            None => self.clone(),
        }
    }

    pub fn scatter(&mut self, rows: &Rc<[usize]>, part: Self) {
        if part.present() && !rows.is_empty() {
            *self = Self::new(Source::Scatter(self.clone(), rows.clone(), part));
        }
    }

    pub fn join(parts: Vec<(Self, Option<Rc<[u64]>>)>, ending: bool) -> Self {
        Self::new(Source::Join(parts, ending))
    }

    pub fn joined(&self, ending: bool) -> Self {
        if !self.present() {
            return Self::default();
        }
        Self::join(vec![(self.clone(), None)], ending)
    }

    // A path or literal list projection is metadata. Expression selectors
    // provide their already evaluated value. No expression runs on read.
    pub fn path(&self, path: &str) -> Self {
        if path.is_empty() {
            return self.clone();
        }
        Self::new(Source::Path(self.clone(), Key::from(path)))
    }

    pub fn items(&self, domain: &Domain<'a>, select: Option<&Selector>) -> Self {
        let fields = match select {
            Some(Selector::List { fields, .. }) => fields.clone(),
            _ => Vec::new(),
        };
        Self::new(Source::Items(self.clone(), domain.offsets.clone(), fields))
    }

    // The nested view already contains the actual ordered patches,
    // collisions and ending merge. Keep that version rather than opening
    // unrelated fields for execution or replaying a merge at collection.
    pub fn collected(self, domain: Domain<'a>) -> Self {
        let (offsets, valid) = domain.into_list_layout();
        movement("trace collected items", offsets.len(), 0);
        Self::new(Source::Collected(self, offsets, valid))
    }

    pub fn child(self, normalize: bool) -> Self {
        if normalize && self.present() {
            Self::new(Source::Child(self))
        } else {
            self
        }
    }

    pub fn publish(self, parent: &Self, publish: &Publish) -> Self {
        let value = match publish.path.as_ref().filter(|path| !path.is_empty()) {
            Some(path) => Self::new(Source::Prefix(self, path.clone())),
            None => self,
        };
        if publish.mode == Write::Patch {
            Self::new(Source::Overlay(parent.clone(), value))
        } else {
            value
        }
    }

    // Freezing two occurrences separately destroys pointer equality. Keep
    // the actual merge of colliding handles, but never replace an observer's
    // full root with a subset of its descendants from a return binding.
    pub fn patch(
        &mut self,
        parent: Data<'a>,
        output: &Data<'a>,
        visible: Option<&bindings::Projection>,
        opened: &[data::Opened<'a>],
    ) -> Data<'a> {
        let mut collisions = HashSet::default();
        for (key, value) in &output.fields {
            if !key.is_empty() && data::contains_handles(value) {
                let root = key.split('.').next().unwrap();
                if visible.is_none_or(|fields| fields.covers(root))
                    && parent.fields.iter().any(|(name, old)| {
                        DotPath::within(name, root) && data::contains_handles(old)
                    })
                {
                    collisions.insert(root);
                }
            }
        }
        let result = parent.patch_opened(output, opened);
        if !collisions.is_empty() {
            let committed = result
                .fields
                .iter()
                .filter(|(key, _)| collisions.contains(key.as_ref()))
                .cloned()
                .collect();
            *self = self.committed(committed);
        }
        result
    }

    // Committed roots have already undergone recursive merge and deletion
    // against the actual receiver, before its identity was detached.
    pub fn committed(&self, fields: Vec<(Key, Leaf<'a>)>) -> Self {
        movement("trace delta fields", fields.len(), size_of::<(Key, Leaf)>());
        Self::new(Source::Committed(
            self.clone(),
            fields
                .into_iter()
                .map(|(key, leaf)| (key, freeze(&leaf)))
                .collect(),
        ))
    }

    fn plain_roots(&self) -> bool {
        match self.0.as_deref() {
            None => true,
            Some(Source::Ranked(_, _, ranks)) => !matches!(ranks, Ranks::Ordered),
            Some(Source::Columns(data)) => {
                data.nulls.is_none()
                    && data.fields.plain_trace_fields()
                    && data.fields.record_layout()
            }
            _ => false,
        }
    }

    pub fn ranked(&self, fields: Vec<Ranked<'a>>) -> Self {
        self.capture_ranks(fields, Ranks::Ordered)
    }

    // Masked::store preserves occupied positions and assigns new ranks
    // in definition order. A general ranked replacement has no such proof.
    pub fn stored(&self, fields: Vec<Ranked<'a>>) -> Self {
        self.capture_ranks(fields, Ranks::Store)
    }

    pub fn ranked_join(
        mut inputs: impl Iterator<Item = (Self, Rc<[u64]>)>,
        fields: Vec<Ranked<'a>>,
        appended: usize,
    ) -> Self {
        let (base, mask) = inputs.next().expect("reached predecessor");
        let Some(source) = &base.0 else {
            return base.ranked(fields);
        };
        let mut edges = smallvec::SmallVec::new();
        edges.push((Rc::downgrade(source), mask));
        for (view, mask) in inputs {
            let Some(source) = view.0.as_ref().filter(|_| view.plain_roots()) else {
                return base.ranked(fields);
            };
            edges.push((Rc::downgrade(source), mask));
        }
        movement(
            "trace ranked edges",
            edges.len(),
            size_of::<(Version, Rc<[u64]>)>(),
        );
        base.capture_ranks(fields, Ranks::Join { edges, appended })
    }

    fn capture_ranks(&self, fields: Vec<Ranked<'a>>, mut ranks: Ranks<'a>) -> Self {
        movement(
            "trace ranked fields",
            fields.len(),
            size_of::<(Key, Leaf, Positions)>(),
        );
        // Escaped descendants, overlays and host-injected history require
        // exact rank reconstruction. A projected caller has no physical
        // ranks for its hidden fields and uses committed() instead.
        if !self.plain_roots()
            || fields
                .iter()
                .any(|(key, ..)| !DotPath::plain(key) || key.as_ref() == "$nodes")
        {
            ranks = Ranks::Ordered;
        }
        // The complete roots and insertion masks supersede this version.
        // Incremental readers must still apply the store to its actual
        // predecessor: a deletion may be followed by a new insertion.
        let base = match self.0.as_deref() {
            Some(Source::Ranked(parent, old, _)) if same_roots(old, &fields) => {
                if matches!(ranks, Ranks::Store) {
                    ranks = Ranks::Shadow(Rc::downgrade(self.0.as_ref().unwrap()));
                }
                movement("trace shadowed rank versions", 1, 0);
                parent
            }
            _ => self,
        };
        let fields = fields
            .into_iter()
            .map(|(k, v, p)| (k, freeze(&v), p))
            .collect();
        Self::new(Source::Ranked(base.clone(), fields, ranks))
    }

    fn change(
        &self,
        step: &LinkedStep,
        values: Data<'a>,
        domain: Option<&Domain<'a>>,
        merged: &[(Key, Leaf<'a>)],
    ) -> Self {
        movement(
            "trace delta fields",
            values.fields.len(),
            size_of::<(Key, Leaf)>(),
        );
        if let (Some(map), Some(d)) = (&step.action.map, domain) {
            let (key, value) = values.fields.into_iter().next().unwrap();
            let field = DotPath::tail(&key, map.name.as_deref().unwrap()).unwrap();
            return Self::new(Source::Members {
                base: self.clone(),
                path: map.path.clone(),
                field: Key::from(field),
                offsets: d.offsets.clone(),
                values: value,
            });
        }
        Self::new(match step.action.publish.mode {
            Write::Replace => Source::Columns(values),
            Write::Patch => Source::Patch(
                self.clone(),
                values,
                merged
                    .iter()
                    .map(|(key, leaf)| (key.clone(), freeze(leaf)))
                    .collect(),
            ),
            Write::Assign => Source::Assign(self.clone(), values),
        })
    }
}

impl<'a> View<'a> {
    fn denotes(&self, version: &Version<'a>) -> bool {
        self.0
            .as_ref()
            .is_some_and(|source| Rc::as_ptr(source) == version.as_ptr())
    }

    fn same(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (None, None) => true,
            (Some(a), Some(b)) => Rc::ptr_eq(a, b),
            _ => false,
        }
    }
}

fn scalar(value: &Variable, expected: &Variable) -> bool {
    match (value, expected) {
        (Variable::Bool(a), Variable::Bool(b)) => a == b,
        (Variable::Number(a), Variable::Number(b)) => a == b,
        (Variable::String(a), Variable::String(b)) => a == b,
        _ => false,
    }
}

fn same_roots(a: &[Ranked<'_>], b: &[Ranked<'_>]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.0 == b.0)
}

fn position(positions: &Positions, row: usize) -> Option<usize> {
    positions
        .iter()
        .find_map(|(rank, bits)| Bits::get(bits, row).then_some(*rank))
}

fn ranked_value(field: &Ranked<'_>, row: usize) -> Option<Variable> {
    position(&field.2, row).map(|_| field.1.materialize(row))
}

// A projected branch uses real edge masks instead of insertion ranks.
// Preserve duplicate edges: even two occurrences of the same object can
// require a merge. The first live edge alone is insufficient.
fn only_edge<'s, 'a>(
    parts: &'s [(View<'a>, Option<Rc<[u64]>>)],
    row: usize,
) -> Option<&'s View<'a>> {
    let mut active = parts
        .iter()
        .filter(|(_, mask)| mask.as_ref().is_none_or(|bits| Bits::get(bits, row)));
    let (edge, _) = active.next()?;
    active.next().is_none().then_some(edge)
}

// A public from_shape record can be wider than a map grown by ordinary
// insertions, or contain repeated keys. Ask the same empty-base merge
// planner as join_value. A spill or duplicate rejects its shaped plan.
// Cache only immutable layout evidence, never the candidate or its cells.
fn preserves_ending(fields: &VariableMap) -> bool {
    thread_local! {
        static ENDINGS: std::cell::RefCell<Specialized<u64, bool, 128>> =
            std::cell::RefCell::new(Default::default());
    }
    let Some((shape, values)) = fields.slots() else {
        return false;
    };
    // Value count is independent of the public shape. Checking iter()
    // would see only the common prefix of keys and values.
    if shape.len() != values.len()
        || values
            .iter()
            .any(|v| matches!(v, Variable::Null | Variable::Dynamic(_)))
    {
        return false;
    }
    ENDINGS.with_borrow_mut(|cache| {
        cache.get_or_insert_with(&shape.id(), || {
            movement("trace ending layouts bound", 1, 0);
            let empty = VariableMap::new();
            match empty.merge_cow(fields, |_, _| unreachable!("empty base")) {
                Some(Some(result)) => result.shape_id() == Some(shape.id()),
                Some(None) => shape.is_empty(),
                None => false,
            }
        })
    })
}

// An irregular shell still needs the normal commit to repair its arity.
// Occupied slots are replaced independently of live shape transitions.
fn ordinary_commit(fields: &VariableMap) -> bool {
    fields
        .shape()
        .is_none_or(|shape| shape.len() == fields.len())
}

// Both growing and reserved maps use the same spill boundary. Bind the
// first dictionary width once, stopping at the first actual spill rather
// than reserving a trace's (potentially enormous) physical directory.
static FIRST_SPILL: OnceLock<usize> = OnceLock::new();

impl Reader {
    pub(crate) fn dictionary(width: usize) -> bool {
        width
            >= *FIRST_SPILL.get_or_init(|| {
                let mut probe = VariableMap::new();
                while probe.shape().is_some() {
                    let next = probe.len();
                    probe.insert_new_str(itoa::Buffer::new().format(next), Variable::Null);
                }
                probe.len()
            })
    }
}

// Only a shrinking ranked dictionary can need its insertion order restored.
// Its keys are unique, so the first natural spill while reinserting them
// proves the minimum dictionary width for every such reconstruction. Keep
// only that width. A spill leaves the original dictionary intact.
fn restore_ranked_shape(result: &mut VariableMap, first_spill: &OnceLock<usize>) {
    if first_spill
        .get()
        .is_some_and(|&width| result.len() >= width)
    {
        return;
    }
    let mut rebuilt = VariableMap::new();
    let mut visited = 0;
    for (key, value) in result.iter() {
        visited += 1;
        rebuilt.insert_new(key.clone(), value.shallow_clone());
        if rebuilt.shape().is_none() {
            let _ = first_spill.set(rebuilt.len());
            break;
        }
    }
    movement(
        "trace ranked dictionary entries visited",
        visited,
        size_of::<Variable>(),
    );
    if rebuilt.shape().is_some() {
        movement("trace ranked dictionary rebuilds", 1, 0);
        *result = rebuilt;
    }
}

// A committed root can override even a single live edge. Compare its
// frozen register against the *actual* input, including absence, numeric
// form and container identity. No dynamic equality or recursive merge.
fn unchanged_roots(value: &Variable, writes: &[(Key, Leaf<'_>)], row: usize) -> bool {
    let Variable::Object(object) = value else {
        return false;
    };
    let fields = object.borrow();
    if !ordinary_commit(&fields) {
        return false;
    }
    writes.iter().all(|(key, leaf)| {
        if !DotPath::plain(key) || key.as_ref() == "$nodes" {
            return false;
        }
        let old = crate::compiled::trace::native::Members::first(&fields, key);
        if !leaf.present_at(row) {
            return old.is_none();
        }
        let Some(old) = old else { return false };
        let next = leaf.materialize(row);
        match (old, &next) {
            (Variable::Number(a), Variable::Number(b)) => a.serialize() == b.serialize(),
            (Variable::Array(a), Variable::Array(b)) => Rc::ptr_eq(a, b),
            (Variable::Object(a), Variable::Object(b)) => Rc::ptr_eq(a, b),
            (Variable::Null, Variable::Null) => true,
            _ => scalar(old, &next),
        }
    })
}

fn plain_scope(data: &Data<'_>, at: usize) -> bool {
    at < data.rows
        && data.order.is_none()
        && !data.nulls.as_ref().is_some_and(|bits| Bits::get(bits, at))
        && data.fields.plain_trace_fields()
        && data.fields.record_layout()
}

// A mapped return can be captured as a column before the output prefix
// is applied. Only a sole unnamed field supplies the row itself. A named
// member, even one containing a list, would produce an object instead.
fn sole_root<'s, 'a>(data: &'s Data<'a>, row: usize) -> Option<&'s Leaf<'a>> {
    let [(name, leaf)] = data.fields.as_slice() else {
        return None;
    };
    (name.is_empty()
        && data.order.is_none()
        && row < data.rows
        && row < leaf.len()
        && !data.nulls.as_ref().is_some_and(|bits| Bits::get(bits, row)))
    .then_some(leaf)
}

// A routed table can be selected into a new record directory. Verify
// the actual item span, masks and ordered payloads, including duplicate
// insertion slots. Never compare opaque handles or call a dynamic value.
fn same_records<'a>(
    left: &crate::compiled::leaf::Records<'a>,
    row: usize,
    right: &crate::compiled::leaf::Records<'a>,
    at: usize,
) -> bool {
    let mut items = 0;
    let mut cells = 0;
    let matched = (|| {
        let (Some((a, b)), Some((x, y))) = (left.range(row), right.range(at)) else {
            return false;
        };
        let (l, r) = (left.ordered_fields(), right.ordered_fields());
        if b - a != y - x || l.len() != r.len() {
            return false;
        }
        let (ln, rn) = (left.nulls(), right.nulls());
        let null = |i| ln.as_ref().is_some_and(|mask| Bits::get(mask, i));
        if (a..b).zip(x..y).any(|(i, j)| {
            items += 1;
            null(i) != rn.as_ref().is_some_and(|m| Bits::get(m, j))
        }) {
            return false;
        }
        l.iter().zip(r).all(|((key, left, lm), (name, right, rm))| {
            key == name
                && (a..b).zip(x..y).all(|(i, j)| {
                    cells += 1;
                    let live = Bits::get(lm, i);
                    null(i)
                        || live == Bits::get(rm, j)
                            && (!live
                                || i == j && left.same(right)
                                || left.scalar_equal(i, right, j) == Some(true))
                })
        })
    })();
    Census::domain("trace routed records compared", 1, 0);
    Census::domain("trace routed record items inspected", items, 0);
    Census::domain("trace routed record cells inspected", cells, 0);
    matched
}

fn same_column<'a>(x: &Leaf<'a>, row: usize, y: &Leaf<'a>, at: usize) -> bool {
    if row == at && x.same(y) {
        return true;
    }
    if x.present_at(row) != y.present_at(at) {
        return false;
    }
    match (x.origin(row), y.origin(at)) {
        (None, None) => true,
        // Freezing separates list loan directories. The same immutable
        // span still describes both values unless a loan shadows it.
        (Some((Leaf::List(l), i)), Some((Leaf::List(r), j))) => {
            i == j
                && Rc::ptr_eq(&l.offsets, &r.offsets)
                && Rc::ptr_eq(l.parents.spans(), r.parents.spans())
                && Rc::ptr_eq(l.parents.presence(), r.parents.presence())
                && l.child.same(&r.child)
                && x.lent_row(row).is_none()
                && y.lent_row(at).is_none()
        }
        (Some((Leaf::Records(l), i)), Some((Leaf::Records(r), j))) => {
            i == j && Rc::ptr_eq(l, r) || same_records(l, i, r, j)
        }
        (Some((l, i)), Some((r, j))) => {
            i == j && l.same(r) || l.scalar_equal(i, r, j) == Some(true)
        }
        _ => false,
    }
}

impl<'a> Sample<'a> {
    // For disjoint result writes, a preceding list under one fresh root
    // contributes only its name. The caller checks the object's arity,
    // that the name is new, and that at least one old member survives.
    pub(crate) fn list_base(&self) -> Option<(Self, &str)> {
        let (view, row) = self.origin();
        let view = match view.0.as_deref()? {
            Source::Join(parts, false) => only_edge(parts, row)?,
            _ => view,
        };
        let Source::Overlay(base, patch) = view.0.as_deref()? else {
            return None;
        };
        let Source::Prefix(values, key) = patch.0.as_deref()? else {
            return None;
        };
        let Source::Columns(data) = values.0.as_deref()? else {
            return None;
        };
        if !DotPath::plain(key) || key.starts_with('$') {
            return None;
        }
        match sole_root(data, row)?.origin(row)? {
            (Leaf::List(_) | Leaf::Records(_), _) => Some((base.at(row), key)),
            _ => None,
        }
    }

    // Two observer boundaries may have captured the same frozen registers
    // separately. A picked row is still the same cell. Resolve coordinates
    // before comparing identities and never infer inheritance from a subset
    // of the fields, the layout alone or a replay of the original request.
    pub(crate) fn shares_columns(&self, prior: &Self) -> bool {
        let (view, row) = self.origin();
        let (old, at) = prior.origin();
        let (Some(Source::Columns(after)), Some(Source::Columns(before))) =
            (view.0.as_deref(), old.0.as_deref())
        else {
            return false;
        };
        if after.order.is_some()
            || before.order.is_some()
            || row >= after.rows
            || at >= before.rows
            || after
                .nulls
                .as_ref()
                .is_some_and(|mask| Bits::get(mask, row))
            || before
                .nulls
                .as_ref()
                .is_some_and(|mask| Bits::get(mask, at))
            || after.fields.len() != before.fields.len()
        {
            return false;
        }
        after
            .fields
            .iter()
            .zip(&before.fields)
            .all(|((a, x), (b, y))| a == b && same_column(x, row, y, at))
    }

    // A pass-through table can publish an entire Data or a prefix over
    // the actual predecessor. For Data, prove every other member was
    // preserved, including holes. Read the *committed* list on collisions.
    // A reordered, opaque or overlapping scope needs the ordinary reader.
    pub(crate) fn list_change<'s>(
        &'s self,
        prior: &'s Self,
        key: &str,
    ) -> Option<((&'s Leaf<'a>, usize), Option<(&'s Leaf<'a>, usize)>)> {
        if key == "$nodes" || !DotPath::plain(key) {
            return None;
        }
        let (view, row) = self.origin();
        let (before, at) = prior.origin();
        let Some(Source::Columns(old)) = before.0.as_deref() else {
            return None;
        };
        if !plain_scope(old, at) {
            return None;
        }
        let old_slot = old.fields.last_slot(key);
        let previous = old_slot.and_then(|slot| {
            let value = &old.fields[slot].1;
            value.present_at(at).then_some((value, at))
        });
        let leaf = match view.0.as_deref()? {
            Source::Columns(after) if plain_scope(after, row) => {
                let slot = after.fields.last_slot(key)?;
                if old.fields.len() + usize::from(old_slot.is_none()) != after.fields.len() {
                    return None;
                }
                for (i, (name, value)) in after.fields.iter().enumerate() {
                    if i == slot {
                        continue;
                    }
                    let (old_key, old_value) = old.fields.get(i)?;
                    if name != old_key || !same_column(value, row, old_value, at) {
                        return None;
                    }
                }
                &after.fields[slot].1
            }
            Source::Overlay(base, patch) if base.at(row).inherits(prior) => {
                let Source::Prefix(values, path) = patch.0.as_deref()? else {
                    return None;
                };
                let Source::Columns(data) = values.0.as_deref()? else {
                    return None;
                };
                if path.as_ref() != key {
                    return None;
                }
                sole_root(data, row)?
            }
            _ => return None,
        };
        if !leaf.present_at(row) || leaf.lent_row(row).is_some() {
            return None;
        }
        Some((leaf.origin(row)?, previous))
    }

    // Like Reader::committed, use the surviving list, never the provisional
    // item shells that preceded a collision. The caller checks the actual
    // object receiver and every item against the proposed wire result.
    pub(crate) fn committed_list(&self, prior: &Self, key: &str) -> Option<(&Leaf<'a>, usize)> {
        let (view, row) = self.origin();
        let Source::Committed(base, fields) = view.0.as_deref()? else {
            return None;
        };
        let input = Reader::replaced_list(base, fields, row)?;
        let (name, leaf) = &fields[0];
        if name.as_ref() != key || !input.at(row).inherits(prior) || leaf.lent_row(row).is_some() {
            return None;
        }
        leaf.origin(row)
    }

    // A known object or list survives an ordinary sole-edge join intact.
    // An ending or committed write needs a separate proof.
    pub(crate) fn receives_container(&self, prior: &Self) -> bool {
        let (view, row) = self.origin();
        let Some(Source::Join(parts, false)) = view.0.as_deref() else {
            return false;
        };
        only_edge(parts, row).is_some_and(|edge| edge.at(row).inherits(prior))
    }

    fn same_occurrence(&self, prior: &Self) -> bool {
        let (a, i) = self.origin();
        let (b, j) = prior.origin();
        i == j && a.same(b)
    }

    // Check the silent ending against this caller's actual child terminal.
    pub(crate) fn returns_results(&self, terminal: &Self) -> bool {
        let (view, row) = self.origin();
        let Some(Source::Join(parts, true)) = view.0.as_deref() else {
            return false;
        };
        only_edge(parts, row).is_some_and(|edge| edge.at(row).same_occurrence(terminal))
    }

    // A sole ordinary edge retains a proved record, including the
    // non-null scalar return of a nested call.
    pub(crate) fn ends_record(&self, result: &Self) -> bool {
        if self.same_occurrence(result) {
            return true;
        }
        let (view, row) = self.origin();
        let Some(Source::Join(parts, false)) = view.0.as_deref() else {
            return false;
        };
        only_edge(parts, row).is_some_and(|edge| edge.at(row).same_occurrence(result))
    }

    // The current child stream has proved a non-null flat replacement
    // with publishes(). Verify the insertion order and terminal edge while
    // both samples are still open. Only the terminal needs to survive.
    pub(crate) fn ends_results(&self, result: &Self) -> bool {
        if !self.ends_record(result) {
            return false;
        }
        let (view, row) = result.origin();
        match view.0.as_deref() {
            Some(Source::Columns(_) | Source::Committed(..)) => true,
            Some(Source::Ranked(_, fields, Ranks::Store)) => {
                let mut last = None;
                fields.iter().all(|(_, _, ranks)| {
                    let Some(rank) = position(ranks, row) else {
                        return false;
                    };
                    last.replace(rank).is_none_or(|prev| prev < rank)
                })
            }
            _ => false,
        }
    }

    // The visible child terminal still precedes the silent ending.
    // Only the caller can prove the result has no nullable top-level
    // members. Follow that exact return through wrappers and item offsets.
    pub(crate) fn returns_collection(
        &self,
        terminal: &Self,
        inherited: Option<&Self>,
        prefix: Option<&str>,
        item: Option<(usize, usize)>,
    ) -> bool {
        let (mut view, mut row) = self.origin();
        if let Some(input) = inherited {
            let Some(Source::Overlay(base, patch)) = view.0.as_deref() else {
                return false;
            };
            if prefix.is_none() || !base.at(row).inherits(input) {
                return false;
            }
            view = patch;
        }
        if let Some(path) = prefix {
            let Some(Source::Prefix(base, key)) = view.0.as_deref() else {
                return false;
            };
            if path != key.as_ref() {
                return false;
            }
            view = base;
        }
        if let Some((ordinal, count)) = item {
            let Some(Source::Collected(items, offsets, valid)) = view.0.as_deref() else {
                return false;
            };
            let range = offsets.range(row);
            if !Bits::get(valid, row) || range.len() != count || ordinal >= count {
                return false;
            }
            view = items;
            row = range.start + ordinal;
        }
        let published = view.at(row);
        let (owner, row) = published.origin();
        if let Some(Source::Join(parts, true)) = owner.0.as_deref() {
            return only_edge(parts, row).is_some_and(|edge| edge.at(row).inherits(terminal));
        }
        published.inherits(terminal)
    }

    // Columns from the actual event, before a structural outputPath and
    // optionally a patch against the exact input version. A committed edit
    // or a new insertion rank supersedes the raw writes and needs a reader.
    pub(crate) fn publication(
        &self,
        prior: &Self,
    ) -> Option<(&super::layout::Fields<'a>, usize, Option<&str>, bool)> {
        let (view, row) = self.origin();
        let mut source = view.0.as_deref()?;
        let overlay = if let Source::Overlay(parent, patch) = source {
            if !parent.at(row).inherits(prior) {
                return None;
            }
            source = patch.0.as_deref()?;
            true
        } else {
            false
        };
        let prefix = if let Source::Prefix(base, path) = source {
            source = base.0.as_deref()?;
            Some(path.as_ref())
        } else {
            None
        };
        let Source::Columns(data) = source else {
            return None;
        };
        if data.order.is_some()
            || row >= data.rows
            || data.nulls.as_ref().is_some_and(|bits| Bits::get(bits, row))
        {
            return None;
        }
        Some((&data.fields, row, prefix, overlay))
    }

    // A fault can narrow the next instruction to surviving rows. Follow
    // coordinate changes only. A join, a publication or a missing scatter
    // row has its own value, even if just one predecessor is still live.
    fn origin(&self) -> (&View<'a>, usize) {
        let (mut view, mut row) = (&self.view, self.row);
        loop {
            match view.0.as_deref() {
                Some(Source::Pick(parent, at)) => {
                    view = parent;
                    row = at[row];
                }
                Some(Source::Scatter(parent, at, part)) => match at.binary_search(&row) {
                    Ok(local) => {
                        view = part;
                        row = local;
                    }
                    Err(_) if parent.present() => view = parent,
                    Err(_) => break,
                },
                _ => break,
            }
        }
        (view, row)
    }

    // An identical cell or the exact first and only predecessor of a
    // masked join. Equal scalar values do not prove equal positions.
    pub(crate) fn inherits(&self, prior: &Self) -> bool {
        if self.row == prior.row && self.view.same(&prior.view) {
            return true;
        }
        let (view, row) = self.origin();
        let (old, previous_row) = prior.origin();
        if row != previous_row {
            return false;
        }
        if view.same(old) {
            return true;
        }
        let Some(Source::Ranked(_, _, ranks)) = view.0.as_deref() else {
            return false;
        };
        if matches!(ranks.first(row), Some((selected, true)) if old.denotes(selected)) {
            movement("trace selected transitions", 1, 0);
            return true;
        }
        false
    }

    // Unrelated snapshots at a frame boundary may need a value check.
    // A ranked or projected transition without a provenance proof must
    // stay explicit. Object equality ignores insertion order.
    pub(crate) fn comparable(&self) -> bool {
        let (view, _) = self.origin();
        match view.0.as_deref() {
            Some(Source::Ranked(..) | Source::Committed(..)) => false,
            Some(Source::Join(parts, _)) => matches!(&parts[..], [(_, None)]),
            _ => true,
        }
    }

    // A table-fed route can rejoin through several selected edges. If
    // the actual input still equals the sole open output, the decoder
    // inherits it. Plain scalar assignments then need only the changed
    // registers. Any lost field or conflicting receiver rejects the proof.
    pub(crate) fn scalar_patch(
        &self,
        prior: &Self,
        values: &[Variable],
        slot: impl Fn(&str) -> Option<usize>,
    ) -> bool {
        let (view, row) = self.origin();
        let (base, at) = prior.origin();
        let (Some(Source::Columns(after)), Some(Source::Columns(old))) =
            (view.0.as_deref(), base.0.as_deref())
        else {
            return false;
        };
        if !plain_scope(after, row) || !plain_scope(old, at) {
            return false;
        }
        let mut kept = 0;
        let mut writes = 0;
        for (name, leaf) in &after.fields {
            let prior = old.fields.last_slot(name);
            if let Some(i) = slot(name) {
                if !leaf.present_at(row)
                    || !values
                        .get(i)
                        .is_some_and(|v| scalar(&leaf.materialize(row), v))
                {
                    return false;
                }
                writes += 1;
            } else if prior.is_none_or(|i| !same_column(leaf, row, &old.fields[i].1, at)) {
                return false;
            }
            kept += usize::from(prior.is_some());
        }
        kept == old.fields.len() && writes == values.len()
    }

    // The writer can inherit a flat result or a non-null root patch only
    // when the published fields agree with the raw result columns. Caller
    // proves distinct plain names and, for a patch, an object receiver.
    pub(crate) fn publishes(
        &self,
        prior: &Self,
        keys: &[(Key, Key)],
        values: &[Variable],
        patch: bool,
    ) -> bool {
        if self.row != prior.row || keys.len() != values.len() {
            return false;
        }
        let row = self.row;
        let fields =
            |data: &Data<'_>| {
                data.order.is_none()
                    && data.nulls.is_none()
                    && data.fields.len() == keys.len()
                    && data.fields.iter().zip(keys).zip(values).all(
                        |(((key, leaf), (_, name)), v)| {
                            key == name && leaf.present_at(row) && scalar(&leaf.materialize(row), v)
                        },
                    )
            };
        match self.view.0.as_deref() {
            Some(Source::Ranked(base, writes, ranks)) => {
                let parent = match (ranks, patch) {
                    (Ranks::Store, true) => base.same(&prior.view),
                    (Ranks::Store, false) => !base.present(),
                    (Ranks::Shadow(parent), true) => prior.view.denotes(parent),
                    _ => false,
                };
                parent
                    && writes.len() == keys.len()
                    && writes
                        .iter()
                        .zip(keys)
                        .zip(values)
                        .all(|((field, (_, name)), v)| {
                            &field.0 == name
                                && ranked_value(field, row).is_some_and(|x| scalar(&x, v))
                        })
            }
            Some(Source::Columns(data)) => !patch && fields(data),
            Some(Source::Overlay(base, value)) => {
                patch
                    && base.same(&prior.view)
                    && matches!(value.0.as_deref(), Some(Source::Columns(data)) if fields(data))
            }
            Some(Source::Patch(base, data, merged)) => {
                patch && merged.is_empty() && base.same(&prior.view) && fields(data)
            }
            Some(Source::Committed(base, writes)) => {
                let parent = if patch {
                    base.same(&prior.view)
                } else {
                    !base.present()
                };
                parent
                    && writes.len() == keys.len()
                    && writes
                        .iter()
                        .zip(keys)
                        .zip(values)
                        .all(|(((key, leaf), (_, name)), v)| {
                            key == name && leaf.present_at(row) && scalar(&leaf.materialize(row), v)
                        })
            }
            _ => false,
        }
    }
}

impl Sample<'_> {
    #[cfg(test)]
    pub(crate) fn to_value(&self) -> serde_json::Value {
        Reader::default().get(self).to_value()
    }
}

#[cfg(test)]
mod tests;

struct CachedList {
    items: std::rc::Weak<std::cell::RefCell<Vec<Variable>>>,
    patched: Option<usize>,
}

type ListCells = HashMap<ListRow, CachedList>;

// A reader is private to one requested row. Input and output can name the
// same version, including hundreds of outgoing edges from a single node.
#[derive(Default)]
pub(crate) struct Reader {
    project_aliases: bool,
    rows: HashMap<(*const (), usize), Variable>,
    lists: Option<ListCells>,
}

// V1 treats pointer equality as a retained value. Two distinct copies
// have that same effect only if diff sees a scalar and can unambiguously
// traverse every member. In particular, [[]] has no retained leaf.
fn diff_keeps(value: &Variable, remaining: &mut usize) -> Option<bool> {
    *remaining = remaining.checked_sub(1)?;
    let mut kept = false;
    match value {
        Variable::Array(items) => {
            let items = items.borrow();
            if items.len() > *remaining {
                return None;
            }
            for item in items.iter() {
                kept |= diff_keeps(item, remaining)?;
            }
        }
        Variable::Object(fields) => {
            let fields = fields.borrow();
            if fields.len() > *remaining {
                return None;
            }
            crate::compiled::trace::native::Members::bind(&fields)?;
            for (_, field) in fields.iter() {
                kept |= diff_keeps(field, remaining)?;
            }
        }
        Variable::Null | Variable::Number(_) | Variable::String(_) | Variable::Bool(_) => {
            kept = true
        }
        _ => return None,
    }
    Some(kept)
}

// Separate captures of a lent item can disagree even when all its
// siblings are immutable. Compare only the captured slot, including
// decimal form and key order. An opaque value never proves equivalence.
// Bound total work even on deeply shared subgraphs. Exhaustion takes
// the ordinary materialization path for this one parent.
fn same_snapshot(left: &Variable, right: &Variable, remaining: &mut usize) -> bool {
    if *remaining == 0 {
        return false;
    }
    *remaining -= 1;
    match (left, right) {
        (Variable::Array(a), Variable::Array(b)) => {
            let (a, b) = (a.borrow(), b.borrow());
            a.len() == b.len()
                && a.iter()
                    .zip(b.iter())
                    .all(|(a, b)| same_snapshot(a, b, remaining))
        }
        (Variable::Object(a), Variable::Object(b)) => {
            let (a, b) = (a.borrow(), b.borrow());
            a.len() == b.len()
                && ordinary_commit(&a)
                && ordinary_commit(&b)
                && a.shape().is_some() == b.shape().is_some()
                && a.iter()
                    .zip(b.iter())
                    .all(|((k, a), (l, b))| k == l && same_snapshot(a, b, remaining))
        }
        (Variable::Number(a), Variable::Number(b)) => a.serialize() == b.serialize(),
        (Variable::Null, Variable::Null) => true,
        _ => scalar(left, right),
    }
}

impl Reader {
    pub(crate) fn get(&mut self, sample: &Sample<'_>) -> Variable {
        self.materialize(&sample.view, sample.row)
    }

    // A projected child and its callers may reach the same frozen array
    // via raw results, a published record and a selected return. Only
    // borrow arrays still owned by this request's read-only projection.
    fn cell(&mut self, leaf: &Leaf<'_>, row: usize) -> Variable {
        if !self.project_aliases
            || matches!(
                leaf,
                Leaf::Any(_) | Leaf::Typed(_) | Leaf::Input(_) | Leaf::Joined(_)
            )
            || row >= leaf.len()
        {
            return leaf.materialize(row);
        }
        let Some((source, at)) = leaf.origin(row) else {
            return Variable::Null;
        };
        match source {
            Leaf::List(list) if !leaf.exposed_lists() => {
                let Some((key, check)) = list.observed_row(at) else {
                    return list.materialize(at);
                };
                let Some((a, b)) = list.range(at) else {
                    return Variable::Null;
                };
                // A previous override must never leak back into the base
                // or into a view patched at a different position.
                if let Some(items) = self
                    .lists
                    .as_ref()
                    .and_then(|m| m.get(&key))
                    .filter(|entry| entry.patched.is_none() || entry.patched == check)
                    .and_then(|entry| entry.items.upgrade())
                {
                    let same = items.borrow().len() == b - a
                        && check.is_none_or(|slot| {
                            items.borrow().get(slot).is_some_and(|old| {
                                same_snapshot(old, &list.child.materialize(a + slot), &mut 64)
                            })
                        });
                    if same {
                        movement("trace list items reused", b - a, 0);
                        return Variable::Array(items);
                    }
                }
                let value = list.materialize_with(at, |child, i| self.cell(child, i));
                if let Variable::Array(items) = &value {
                    if diff_keeps(&value, &mut 128) == Some(true) {
                        self.lists.get_or_insert_with(HashMap::default).insert(
                            key,
                            CachedList {
                                items: Rc::downgrade(items),
                                patched: check,
                            },
                        );
                    }
                }
                value
            }
            Leaf::Object(object) if leaf.plain_lists() && !leaf.exposed_lists() => {
                object.materialize_with(at, |field| self.cell(field, at))
            }
            Leaf::Records(records) if records.projects_lists() && !leaf.exposed_lists() => {
                records.materialize_with(at, |field, i| self.cell(field, i))
            }
            _ => leaf.materialize(row),
        }
    }

    fn record(&mut self, data: &Data<'_>, row: usize) -> Variable {
        data.row_with(row, |leaf| self.cell(leaf, row))
    }

    // Single-edge joins normalize scalar inputs, and projected joins
    // additionally install the merged root registers. Resolve the actual
    // edge *and* verify those writes before inheriting this predecessor.
    pub(crate) fn selected_input<'a>(&mut self, sample: &Sample<'a>, prior: &Sample<'a>) -> bool {
        if !self.project_aliases {
            return false;
        }
        let (view, row) = sample.origin();
        let (base, writes) = match view.0.as_deref() {
            Some(Source::Committed(base, fields)) => (base, fields.as_slice()),
            _ => (view, &[][..]),
        };
        let Some(Source::Join(parts, false)) = base.0.as_deref() else {
            return false;
        };
        let Some(edge) = only_edge(parts, row) else {
            return false;
        };
        let sample = edge.at(row);
        let (selected, at) = sample.origin();
        let (old, previous) = prior.origin();
        if at != previous || !old.same(selected) {
            return false;
        }
        let value = self.get(prior);
        if !unchanged_roots(&value, writes, row) {
            return false;
        }
        movement("trace projected joins verified", 1, 0);
        true
    }

    pub(crate) fn for_calls(project_aliases: bool) -> Self {
        Self {
            project_aliases,
            ..Self::default()
        }
    }

    fn item(items: Variable, ordinal: usize) -> Variable {
        match items {
            Variable::Array(items) => items
                .borrow()
                .get(ordinal)
                .cloned()
                .unwrap_or(Variable::Null),
            item => item,
        }
    }

    fn project(value: Variable, path: &str) -> Variable {
        path.split('.')
            .try_fold(value, |value, key| {
                let fields = value.as_object()?;
                let item = merge::member(&fields.borrow(), &DotPath::unescape(key)).cloned();
                item
            })
            .unwrap_or(Variable::Null)
    }

    fn committed(input: Variable, fields: &[(Key, Leaf<'_>)], row: usize) -> Variable {
        let result = match &input {
            Variable::Object(fields) => {
                merge::repaired(&fields.borrow()).map(Variable::from_object)
            }
            _ => None,
        }
        .unwrap_or_else(|| input.depth_clone(1));
        for (key, leaf) in fields {
            match (&result, leaf.present_at(row)) {
                (Variable::Object(map), true) if !key.contains('.') => {
                    let value = leaf.materialize(row);
                    merge::write_member(&mut map.borrow_mut(), &DotPath::unescape(key), value);
                }
                (_, true) => {
                    result.escaped_insert(key, leaf.materialize(row));
                }
                (Variable::Object(map), false) => {
                    map.borrow_mut().remove_str(&DotPath::unescape(key));
                }
                _ => {}
            }
        }
        result
    }

    // The committed root already includes the exact recursive merge. A
    // single live list underneath it can only replace that one root
    // in place or append it. An invalid list could delete and reinsert a
    // key, changing order, and a dotted path could affect other aliases.
    fn replaced_list<'s, 'a>(
        base: &'s View<'a>,
        fields: &[(Key, Leaf<'a>)],
        row: usize,
    ) -> Option<&'s View<'a>> {
        let [(name, root)] = fields else { return None };
        let Source::Overlay(input, patch) = base.0.as_deref()? else {
            return None;
        };
        let Source::Prefix(list, path) = patch.0.as_deref()? else {
            return None;
        };
        if name != path || !DotPath::plain(path) || path.as_ref() == "$nodes" {
            return None;
        }
        let live = match list.0.as_deref()? {
            Source::Collected(_, offsets, valid) => row < offsets.rows() && Bits::get(valid, row),
            Source::Columns(data) => {
                let leaf = sole_root(data, row)?;
                // Presence includes explicit nulls. Probe the frozen row's
                // actual shape without rebuilding any of its items.
                leaf.present_at(row)
                    && leaf.lent_row(row).is_none()
                    && matches!(
                        leaf.read().shape(row),
                        crate::compiled::leaf::Shape::List(_)
                    )
            }
            _ => false,
        };
        (live && row < root.len() && root.present_at(row)).then_some(input)
    }

    fn overlay(&mut self, base: &View<'_>, patch: &View<'_>, row: usize) -> Variable {
        let input = self.materialize(base, row);
        if self.project_aliases {
            if let (Variable::Object(map), Some(Source::Prefix(value, path))) =
                (&input, patch.0.as_deref())
            {
                // A fresh field needs no singleton wrapper or merge.
                // Existing members retain equality and deletion semantics.
                if DotPath::plain(path)
                    && path.as_ref() != "$nodes"
                    && ordinary_commit(&map.borrow())
                    && !map.borrow().contains_key_str(path)
                {
                    let value = self.materialize(value, row);
                    if matches!(value, Variable::Null) {
                        return input;
                    }
                    let mut output = map.borrow().clone();
                    output.insert_str(path, value);
                    movement("trace fresh observation roots", 1, 0);
                    return Variable::from_object(output);
                }
            }
        }
        input.patch_value(&self.materialize(patch, row))
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn materialize(&mut self, view: &View<'_>, row: usize) -> Variable {
        let Some(source) = &view.0 else {
            return Variable::Null;
        };
        // Within a bound call, follow address-only transformations to the
        // frozen owner. Caching these aliases individually duplicates the
        // entire selection ancestry for each descendant. A projection
        // that builds an object or normalizes a scalar retains its own row.
        if self.project_aliases {
            match &**source {
                Source::Pick(parent, at) => {
                    movement("trace projected coordinates", 1, 0);
                    return self.materialize(parent, at[row]);
                }
                Source::Scatter(parent, at, part) => {
                    movement("trace projected coordinates", 1, 0);
                    match at.binary_search(&row) {
                        Ok(local) => return self.materialize(part, local),
                        Err(_) if parent.present() => return self.materialize(parent, row),
                        Err(_) => {}
                    }
                }
                Source::Items(base, offsets, fields) if fields.is_empty() => {
                    movement("trace projected items", 1, 0);
                    let owner = offsets.owner(row);
                    let items = self.materialize(base, owner);
                    return Self::item(items, row - offsets.range(owner).start);
                }
                Source::Path(base, path) => {
                    movement("trace projected paths", 1, 0);
                    return Self::project(self.materialize(base, row), path);
                }
                _ => {}
            }
        }
        let id = (Rc::as_ptr(source).cast(), row);
        if let Some(value) = self.rows.get(&id) {
            return value.clone();
        }
        if self.project_aliases {
            match &**source {
                Source::Join(parts, ending) => {
                    if let Some(edge) = only_edge(parts, row) {
                        let input = self.materialize(edge, row);
                        let unchanged = match &input {
                            Variable::Array(_) => true,
                            Variable::Object(o) if *ending => preserves_ending(&o.borrow()),
                            Variable::Object(_) => true,
                            _ => false,
                        };
                        if unchanged {
                            movement("trace projected edges", 1, 0);
                            if *ending {
                                movement("trace ending records reused", 1, 0);
                            }
                            return input;
                        }
                    }
                }
                Source::Committed(base, writes)
                    if matches!(base.0.as_deref(), Some(Source::Join(parts, false))
                        if only_edge(parts, row).is_some()) =>
                {
                    let input = self.materialize(base, row);
                    if unchanged_roots(&input, writes, row) {
                        movement("trace unchanged commits", 1, 0);
                        return input;
                    }
                }
                _ => {}
            }
        }
        movement("trace materialized row", 1, size_of::<Variable>());
        let value = match &**source {
            Source::Columns(data) => self.record(data, row),
            Source::Pick(parent, at) => self.materialize(parent, at[row]),
            Source::Scatter(parent, at, part) => match at.binary_search(&row) {
                Ok(local) => self.materialize(part, local),
                Err(_) if parent.present() => self.materialize(parent, row),
                Err(_) => Variable::empty_object(),
            },
            Source::Join(parts, ending) => {
                let mut value = ending.then(Variable::empty_object);
                for (part, mask) in parts {
                    if mask.as_ref().is_some_and(|bits| !Bits::get(bits, row)) {
                        continue;
                    }
                    let next = self.materialize(part, row);
                    value = Some(match value {
                        Some(base) => base.join_value(&next),
                        None => match next {
                            Variable::Object(_) | Variable::Array(_) => next,
                            _ => Variable::empty_object(),
                        },
                    });
                }
                value.unwrap_or_else(Variable::empty_object)
            }
            Source::Path(base, path) => Self::project(self.materialize(base, row), path),
            Source::Items(base, offsets, fields) => {
                let owner = offsets.owner(row);
                let item = Self::item(
                    self.materialize(base, owner),
                    row - offsets.range(owner).start,
                );
                if fields.is_empty() {
                    item
                } else {
                    let record = Variable::empty_object();
                    for (key, path) in fields {
                        record.escaped_insert(key, Self::project(item.clone(), path));
                    }
                    record
                }
            }
            Source::Collected(items, offsets, valid) => {
                if !Bits::get(valid, row) {
                    Variable::Null
                } else {
                    Variable::from_array(
                        offsets
                            .range(row)
                            .map(|i| self.materialize(items, i))
                            .collect(),
                    )
                }
            }
            Source::Child(base) => {
                crate::compiled::shred::Normalizer::original(self.materialize(base, row))
            }
            Source::Prefix(base, path) => {
                let result = Variable::empty_object();
                result.escaped_insert(path, self.materialize(base, row));
                result
            }
            Source::Overlay(base, patch) => self.overlay(base, patch, row),
            Source::Committed(base, fields) => {
                let value = if self.project_aliases {
                    Self::replaced_list(base, fields, row).and_then(|input| {
                        let value = self.materialize(input, row);
                        let Variable::Object(fields) = &value else {
                            return None;
                        };
                        let safe = ordinary_commit(&fields.borrow());
                        safe.then_some(value)
                    })
                } else {
                    None
                };
                let value = match value {
                    Some(input) => {
                        movement("trace superseded list overlays", 1, 0);
                        input
                    }
                    None if base.present() => self.materialize(base, row),
                    None => Variable::empty_object(),
                };
                Self::committed(value, fields, row)
            }
            Source::Ranked(base, fields, ranks) => self
                .advance(base, fields, ranks, row)
                .unwrap_or_else(|| Self::ranked(view, row)),
            Source::Patch(parent, fields, merged) => {
                let input = self.materialize(parent, row);
                let value = input.patch_value(&self.record(fields, row));
                if merged.is_empty() {
                    value
                } else {
                    Self::committed(value, merged, row)
                }
            }
            Source::Assign(parent, fields) => {
                let mut value = self.materialize(parent, row);
                for (key, leaf) in &fields.fields {
                    if leaf.present_at(row) {
                        if let Some(updated) = value.dot_insert_detached(key, leaf.materialize(row))
                        {
                            value = updated;
                        }
                    }
                }
                value
            }
            Source::Members {
                base,
                path,
                field,
                offsets,
                values,
            } => {
                let parent = self.materialize(base, row);
                let range = offsets.range(row);
                let update = |item: &Variable, i| {
                    item.dot_insert_detached(field, values.materialize(i))
                        .unwrap_or_else(|| item.clone())
                };
                let updated = match parent.dot(path) {
                    Some(Variable::Array(items)) => Variable::from_array(
                        items
                            .borrow()
                            .iter()
                            .zip(range)
                            .map(|(v, i)| update(v, i))
                            .collect(),
                    ),
                    Some(item) if !range.is_empty() => update(&item, range.start),
                    _ => return parent,
                };
                parent.dot_insert_detached(path, updated).unwrap_or(parent)
            }
        };
        self.rows.insert(id, value.clone());
        value
    }

    // An explicit reader usually owns the predecessor already. Apply the
    // actual committed roots to a private shell. Do not recursively open
    // missing parents: an isolated read needs only one ranked reconstruction.
    fn advance<'a>(
        &self,
        base: &View<'a>,
        fields: &[Ranked<'a>],
        ranks: &Ranks<'a>,
        row: usize,
    ) -> Option<Variable> {
        let (source, single, appended) = match ranks {
            Ranks::Ordered => return None,
            Ranks::Store => (Rc::as_ptr(base.0.as_ref()?), false, usize::MAX),
            Ranks::Shadow(parent) => (parent.as_ptr(), false, usize::MAX),
            Ranks::Join { appended, .. } => {
                let (first, only) = ranks.first(row)?;
                (first.as_ptr(), only, *appended)
            }
        };
        let previous = self.rows.get(&(source.cast::<()>(), row))?;
        let Variable::Object(map) = previous else {
            return None;
        };
        if single {
            // plain_roots excludes whole receivers. A cached predecessor
            // was built from distinct columns or canonical ranked roots,
            // including any earlier incremental deletion below the spill.
            movement("trace selected versions reused", 1, 0);
            return Some(previous.clone());
        }
        let mut result = map.borrow().clone();
        let dictionary_width = result.shape().is_none().then_some(result.len());
        movement("trace ranked ancestors", 1, 0);
        movement("trace ranked fields consulted", fields.len(), 0);
        movement(
            "trace ranked slots copied",
            result.len(),
            size_of::<Variable>(),
        );
        let mut additions = Vec::new();
        let mut removed = false;
        for (key, value, positions) in fields {
            match position(positions, row) {
                None => {
                    removed |= result.remove_str(key).is_some();
                }
                Some(rank) if rank >= appended => {
                    // A later edge can delete and restore the same key.
                    // New ranks append in edge order, not merge-list order.
                    removed |= result.remove_str(key).is_some();
                    additions.push((rank, key, value));
                }
                Some(_) => {
                    // An occupied rank is a replacement even if a public
                    // duplicate-key shape has installed a live transition.
                    let value = value.materialize(row);
                    if let Some(old) = result.get_mut_str(key) {
                        *old = value;
                    } else {
                        result.insert_new_str(key, value);
                    }
                }
            }
        }
        additions.sort_unstable_by_key(|(rank, ..)| *rank);
        for (_, key, value) in additions {
            result.insert_str(key, value.materialize(row));
        }
        // Removal cannot turn a dictionary back into a shape. Cold ranked
        // reconstruction inserts only the surviving keys. Rebuild when
        // the final width may fit, including transient spill before delete.
        if removed
            && result.shape().is_none()
            && dictionary_width.is_none_or(|width| result.len() < width)
        {
            restore_ranked_shape(&mut result, &FIRST_SPILL);
        }
        Some(Variable::from_object(result))
    }

    fn ranked(view: &View<'_>, row: usize) -> Variable {
        let mut next = view;
        let mut changed = HashSet::default();
        let mut fields = Vec::new();
        let mut ancestors = 0;
        let mut consulted = 0;
        while let Some(Source::Ranked(parent, writes, _)) = next.0.as_deref() {
            ancestors += 1;
            consulted += writes.len();
            for (key, value, positions) in writes {
                if changed.insert(key) {
                    if let Some(rank) = position(positions, row) {
                        fields.push((rank, key, value));
                    }
                }
            }
            next = parent;
        }
        if let Some(Source::Columns(data)) = next.0.as_deref() {
            consulted += data
                .order
                .as_ref()
                .map_or(data.fields.len(), |order| order.len());
            if let Some(order) = &data.order {
                for (rank, (key, bits)) in order.iter().enumerate() {
                    if Bits::get(bits, row) && !changed.contains(key) {
                        if let Some(slot) = data.fields.last_slot(key) {
                            fields.push((rank, key, &data.fields[slot].1));
                        }
                    }
                }
            } else {
                for (rank, (key, value)) in data.fields.iter().enumerate() {
                    if !changed.contains(key) && value.present_at(row) {
                        fields.push((rank, key, value));
                    }
                }
            }
        }
        movement("trace ranked ancestors", ancestors, 0);
        movement("trace ranked fields consulted", consulted, 0);
        fields.sort_unstable_by_key(|(rank, ..)| *rank);
        let record = Variable::empty_object();
        for (_, key, value) in fields {
            record.escaped_insert(key, value.materialize(row));
        }
        record
    }
}

// Inherited inputs and graph terminals have a transition but no
// expression facts, both in a fresh activation and in a caller's mask.
pub(super) fn pass<'a>(
    step: &LinkedStep,
    events: &mut Events<'a>,
    before: &View<'a>,
    ns: u64,
    rows: usize,
    dense: bool,
    mut destination: impl FnMut(usize) -> Option<usize>,
) {
    let Some(site) = step.observation.site() else {
        return;
    };
    let transition = step.observation.full() && (step.action.inherit || step.action.terminal);
    let facts = if transition {
        Payload::None
    } else {
        Payload::Blank
    };
    events.push(site, before, before, ns, facts, None, rows, dense, |i| {
        Some((destination(i)?, i, i, false))
    });
}

// A straight block or an independent member region has one immutable base.
// The optional operand scope is only needed for enhanced policy diagnostics.
// Advance that scope *after* each source write, before the next stage.
#[derive(Default)]
pub(super) struct ProbePlan {
    visible: bool,
    graph: bool,
    // Keep the union out of non-observing instructions. Only enhanced
    // observation reads projected operands, in their original site order.
    operands: OperandScope,
}

#[derive(Default)]
enum OperandScope {
    #[default]
    None,
    Full,
    Fields(Box<bindings::Projection>),
}

impl LinkedStep {
    pub(super) fn observed<'a>(
        &self,
        data: &Data<'a>,
        index: Option<&bindings::Index>,
    ) -> Vec<(&Key, Leaf<'a>)> {
        let Some(paths) = self.observation.operands().filter(|p| !p.is_empty()) else {
            return Vec::new();
        };
        if let Some(index) = index {
            return paths
                .iter()
                .map(|path| (path, index.bind_field(data, path)))
                .collect();
        }
        let reads = self.probes.bind(&data.fields, || {
            layout::count("trace positions bound", paths.len());
            paths.iter().map(|path| data.resolve(path)).collect()
        });
        paths
            .iter()
            .zip(reads.iter())
            .map(|(key, read)| (key, data.materialize_operand(key, read)))
            .collect()
    }
}

impl ProbePlan {
    // A projected child can need the full return view even when all
    // of this interval's instructions are silent.
    pub fn needed(&self, view: &View<'_>) -> bool {
        self.visible || view.present()
    }

    pub fn link<'s>(sources: impl Iterator<Item = &'s LinkedStep>) -> Self {
        let mut plan = Self::default();
        for source in sources {
            plan.visible |= source.observation.site().is_some();
            match &source.observation {
                Observation::Transition(_) => plan.graph = true,
                Observation::Project(_, paths) => {
                    for path in paths.iter() {
                        if path.is_empty() {
                            plan.operands = OperandScope::Full;
                            break;
                        }
                        match &mut plan.operands {
                            OperandScope::Full => break,
                            OperandScope::Fields(fields) => fields.add(path),
                            OperandScope::None => {
                                let mut fields = Box::<bindings::Projection>::default();
                                fields.add(path);
                                plan.operands = OperandScope::Fields(fields);
                            }
                        }
                    }
                }
                Observation::Silent => {}
            }
        }
        plan
    }
}

// Results and nested events are compact. Failures are owned by the
// register file, while a selected interval may itself have been gathered
// from a larger VM frame. Never use the event index as a fault position.
#[derive(Clone, Copy)]
pub(super) struct FaultRows<'r> {
    errors: &'r Faults,
    positions: Option<&'r [usize]>,
    failed: bool,
}

impl<'r> FaultRows<'r> {
    pub fn dense(errors: &'r Faults) -> Self {
        Self {
            errors,
            positions: None,
            failed: errors.any(),
        }
    }

    fn len(self) -> usize {
        self.positions.map_or(self.errors.len(), <[usize]>::len)
    }

    fn row(self, local: usize) -> usize {
        self.positions.map_or(local, |positions| positions[local])
    }

    fn get(self, local: usize) -> Option<&'r Failure> {
        self.errors[self.row(local)].as_ref()
    }
}

pub(super) struct CallRows<'r> {
    pub join_entry: bool,
    pub selected: Option<&'r Rc<[usize]>>,
    pub outer: Option<&'r [usize]>,
    pub failures: &'r Faults,
    pub failed: bool,
}

pub(super) struct Probes<'a> {
    graph: bool,
    current: View<'a>,
    scope: Option<Data<'a>>,
}

impl<'a> Probes<'a> {
    // A replacing activation reads operands for projected diagnostics
    // only after its first write. No copy of the input scope is needed.
    pub fn replacing(current: View<'a>, operands: bool) -> Self {
        Self {
            graph: true,
            current,
            scope: operands.then(|| Data::empty(0)),
        }
    }

    pub fn open(
        plan: &ProbePlan,
        parent: &Data<'a>,
        scope: &Data<'a>,
        view: &View<'a>,
        positions: Option<&bindings::Index>,
        host: &dyn Host,
        enhanced: bool,
    ) -> Self {
        let graph = view.present() || plan.graph;
        Self {
            graph,
            current: if view.present() {
                view.clone()
            } else if graph {
                View::capture(parent, host)
            } else {
                View::default()
            },
            scope: match &plan.operands {
                OperandScope::None => None,
                _ if !enhanced => None,
                OperandScope::Full => Some(scope.snapshot()),
                OperandScope::Fields(operands) => Some(
                    positions
                        .and_then(|s| s.project(scope, operands, None))
                        .unwrap_or_else(|| operands.bind(scope, None))
                        .snapshot(),
                ),
            }
            .map(|mut projected| {
                projected.tracking = None;
                projected
            }),
        }
    }

    pub fn current(&self) -> View<'a> {
        self.current.clone()
    }

    pub fn replace(&mut self, view: View<'a>) {
        // All uses after an embedded call are replacements. The enhanced
        // operand scope is overwritten by the next source before capture.
        self.current = view;
    }

    pub fn compute(
        &mut self,
        events: &mut Events<'a>,
        step: &LinkedStep,
        stages: &[LinkedStep],
        at: Option<&[usize]>,
        active: Option<&[usize]>,
        domain: Option<&Domain<'a>>,
        writes: &Writes<'a>,
        failures: FaultRows<'_>,
        item_faults: &[Option<usize>],
        ns: u64,
    ) {
        // A dense frame or an entire child interval already uses local
        // event indices. Only sparse outer selections need a row mapping.
        let rows = failures.len();
        debug_assert!(at.is_none_or(|at| at.len() == rows));
        let values = writes.raw.as_slice();
        let fused = !stages.is_empty();
        // A collision makes the register issuer select individual stages.
        debug_assert!(!fused || writes.merged.is_empty());
        let steps = if fused {
            stages
        } else {
            std::slice::from_ref(step)
        };
        if fused {
            movement("trace fused stages", steps.len(), 0);
        }
        for (stage, source) in steps.iter().enumerate() {
            if !self.graph && self.scope.is_none() && source.observation.site().is_none() {
                continue;
            }
            let keys = source.action.op.columns_written();
            let columns = Results::columns(if fused {
                &values[stage..=stage]
            } else {
                values
            });
            let count = domain.map_or(rows, |d| d.items.rows);
            let prior = self.current.clone();
            if self.graph || self.scope.is_some() {
                let patch = Data::from_fields(
                    count,
                    keys.iter().cloned().zip(columns.iter().cloned()).collect(),
                );
                if let Some(scope) = &mut self.scope {
                    if self.graph {
                        self.current = prior.change(source, patch.clone(), domain, &writes.merged);
                    }
                    match source.action.publish.mode {
                        Write::Replace => *scope = patch,
                        Write::Patch => *scope = scope.patch(&patch),
                        Write::Assign => {
                            for (key, value) in patch.fields {
                                let value = match domain.and_then(Domain::writable) {
                                    Some(writable) => Leaf::masked(value, writable),
                                    None => value,
                                };
                                scope.write(key, value);
                            }
                        }
                    }
                } else {
                    self.current = prior.change(source, patch, domain, &writes.merged);
                }
            }
            let Some(site) = source.observation.site() else {
                continue;
            };
            let reached = active.map_or(rows, <[usize]>::len);
            // Request selections are ordered and unique. As in Frame::put,
            // a full-width gather restores the original row coordinates.
            let dense = active.is_none() && rows == events.len() && !failures.failed;
            let locate = |local| {
                let row = active.map_or(local, |rows| rows[local]);
                let fault = failures.get(row);
                if fused && fault.is_some_and(|e| e.stage < stage) {
                    return None;
                }
                Some((row, fault.is_some_and(|e| !fused || e.stage == stage)))
            };
            // The first constituent owns the timing of the entire issue.
            let elapsed = if stage == 0 { ns } else { 0 };
            let simple = domain.is_none()
                || active.is_none()
                    && !failures.failed
                    && item_faults.is_empty()
                    && source.action.map.as_ref().is_some_and(|map| !map.singleton);
            if simple && source.observation.full() && writes.choice.is_none() {
                events.push(
                    site,
                    &prior,
                    &self.current,
                    elapsed,
                    Payload::Results(columns),
                    domain.map(|d| d.offsets.clone()),
                    reached,
                    dense,
                    |local| {
                        let (row, failed) = locate(local)?;
                        Some((at.map_or(row, |at| at[row]), row, row, failed))
                    },
                );
                continue;
            }
            let operands = if let Some(bound) = writes.operands.get(stage) {
                source
                    .observation
                    .operands()
                    .unwrap_or_default()
                    .iter()
                    .zip(bound.iter().cloned())
                    .collect()
            } else {
                self.scope
                    .as_ref()
                    .map_or_else(Vec::new, |scope| source.observed(scope, None))
            };
            // A selected member interval can contain very few of its
            // original items. Compact its offsets only on divergence.
            let compact = active.is_some() || fused && failures.failed;
            let mut offsets = domain.map(|d| d.offsets.clone());
            let mut size = count;
            if compact {
                if let Some(domain) = domain {
                    let mut ends = Vec::with_capacity(reached + 1);
                    ends.push(0);
                    size = 0;
                    for (row, _) in (0..reached).filter_map(locate) {
                        size += domain.range(row).len();
                        ends.push(size as i32);
                    }
                    movement("trace fact offsets", ends.capacity(), size_of::<i32>());
                    offsets = Some(Rc::new(Offsets::new(ends.into())));
                } else {
                    size = reached;
                }
            }
            let mut facts = events::facts(size);
            for (row, failed) in (0..reached).filter_map(locate) {
                let range = domain.map_or(row..row + 1, |d| d.range(row));
                let mut skipped = domain.is_none() && failed;
                for (ordinal, item) in range.enumerate() {
                    skipped |= item_faults
                        .get(item)
                        .is_some_and(|e| e.is_some_and(|at| !fused || at == stage));
                    let mut fact = Facts {
                        skipped,
                        singleton: domain.is_some_and(|d| d.singleton(row)),
                        ordinal: domain.map(|_| ordinal),
                        values: Results::at(&columns, item),
                        ..Default::default()
                    };
                    if let Some((hits, passes)) = &writes.choice {
                        fact.hits.extend_from_slice(hits.row(item));
                        if let Some(flags) = passes.get(item) {
                            fact.passes = flags.clone();
                        }
                    }
                    if (source.observation.operands().is_some() || writes.choice.is_some())
                        && !skipped
                    {
                        fact.writes = keys.iter().cloned().zip(fact.values.writes()).collect();
                        for &(key, ref value) in &operands {
                            if value.present_at(item) {
                                fact.operands
                                    .push((key.clone(), value.materialize(item).deep_clone()));
                            }
                        }
                    }
                    events::push_fact(&mut facts, fact);
                }
            }
            let mut next = 0;
            events.push(
                site,
                &prior,
                &self.current,
                elapsed,
                Payload::full(facts),
                offsets,
                reached,
                dense,
                |local| {
                    let (row, failed) = locate(local)?;
                    let fact = next;
                    next += 1;
                    Some((at.map_or(row, |at| at[row]), row, fact, failed))
                },
            );
        }
    }
}

// A logical frame for one replacing child. Its entry and every subsequent
// source see precisely the surviving cells from the previous issue. Only
// the final caller view needs to bridge back to the file's coordinates.
pub(super) struct ChildTrace<'a> {
    input: View<'a>,
    probes: Probes<'a>,
    events: Events<'a>,
    live: Option<Rc<[usize]>>,
    exits: Vec<EarlyExit<'a>>,
    elapsed: u64,
}

// A failing stage freezes its caller coordinates immediately. The
// child's immutable owner is installed when its last live row exits.
// No parent instruction can run between stages of the linked child.
struct EarlyExit<'a> {
    before: View<'a>,
    after: View<'a>,
    ns: u64,
    rows: Vec<(usize, usize, usize)>,
}

impl<'a> ChildTrace<'a> {
    pub fn issue(
        activation: &mut Option<Self>,
        functions: &[Function],
        stage: proof::CallStage,
        caller: &LinkedStep,
        input: impl FnOnce() -> View<'a>,
        normalized: bool,
        enhanced: bool,
        rows: CallRows<'_>,
        writes: &Writes<'a>,
        events: &mut Events<'a>,
        elapsed: u64,
    ) -> Option<View<'a>> {
        let faults = FaultRows {
            errors: rows.failures,
            positions: rows.selected.map(AsRef::as_ref),
            failed: rows.failed,
        };
        let len = faults.len();
        if stage.first {
            let input = input().pick(rows.selected);
            let argument = match &caller.action.select {
                Some(Selector::Path(p)) => input.path(p.path().expect("linked path")),
                _ => input.clone(),
            };
            let view = argument.child(!caller.dates.bind(normalized).ready());
            let mut nested = Events::new(len, stage.events(functions));
            movement("trace child event slots", len, 0);
            if let Some(entry) = stage.entry(functions) {
                pass(entry, &mut nested, &view, 0, len, true, Some);
            }
            // A null selected input is visible at the input node. Its
            // outgoing edge supplies an empty record to the first body.
            let view = if rows.join_entry {
                view.joined(false)
            } else {
                view
            };
            let operands = enhanced
                && (stage.operands(functions)
                    || caller.observation.operands().is_some_and(|p| !p.is_empty()));
            *activation = Some(Self {
                input,
                probes: Probes::replacing(view, operands),
                events: nested,
                live: None,
                exits: Vec::new(),
                elapsed: 0,
            });
        }
        let child = activation.as_mut().expect("linked child entry");
        debug_assert_eq!(
            child.live.as_ref().map_or(child.events.len(), |v| v.len()),
            len
        );
        debug_assert!(writes.raw.iter().all(|field| field.len() == len));
        child.elapsed += elapsed;
        movement("trace child result rows", len, 0);
        child.probes.compute(
            &mut child.events,
            &stage.instruction(functions).step,
            &[],
            child.live.as_deref(),
            None,
            None,
            writes,
            faults,
            &[],
            elapsed,
        );
        if !stage.last && !rows.failed {
            return None;
        }
        let terminal = stage.terminal(functions);
        let raw = child.probes.current();
        // The terminal sees explicit nulls. Only its silent ending
        // removes them, before the caller wraps the result.
        let output = (if stage.ending {
            raw.joined(true)
        } else {
            raw.clone()
        })
        .publish(&child.input, &caller.action.publish);
        let observed = if stage.last
            && enhanced
            && caller
                .observation
                .operands()
                .is_some_and(|paths| !paths.is_empty())
        {
            let mut data = child.probes.scope.take().expect("observed child result");
            if stage.ending {
                data = data.into_ending();
            }
            if let Some(path) = &caller.action.publish.path {
                data = data.into_prefix(path, None);
            }
            caller.observed(&data, None)
        } else {
            Vec::new()
        };
        let origins = child.live.as_deref();
        let origin = |local| origins.map_or(local, |live| live[local]);
        let target = |local| {
            let row = faults.row(local);
            rows.outer.map_or(row, |at| at[row])
        };
        let silent = View::default();
        let (before, after) = if caller.observation.full() {
            (&child.input, &output)
        } else {
            (&silent, &silent)
        };
        if !stage.last {
            let kept: Rc<[usize]> = (0..len).filter(|&i| faults.get(i).is_none()).collect();
            movement("trace child survivors", kept.len(), size_of::<usize>());
            if !kept.is_empty() {
                if caller.observation.site().is_some() {
                    let mut failed = Vec::with_capacity(len - kept.len());
                    for local in 0..len {
                        if faults.get(local).is_some() {
                            failed.push((target(local), local, origin(local)));
                        }
                    }
                    movement(
                        "trace early exit rows",
                        failed.capacity(),
                        size_of::<(usize, usize, usize)>(),
                    );
                    let capacity = child.exits.capacity();
                    child.exits.push(EarlyExit {
                        before: before.clone(),
                        after: after.clone(),
                        ns: child.elapsed,
                        rows: failed,
                    });
                    if child.exits.capacity() != capacity {
                        movement(
                            "trace early exits",
                            child.exits.capacity() - capacity,
                            size_of::<EarlyExit>(),
                        );
                    }
                }
                child.live = Some(if child.live.is_none() {
                    kept.clone()
                } else {
                    movement("trace survivor indices", kept.len(), size_of::<usize>());
                    kept.iter().copied().map(origin).collect()
                });
                child.input = child.input.pick(Some(&kept));
                child.probes.replace(raw.pick(Some(&kept)));
                return None;
            }
        }
        if let Some(terminal) = terminal {
            pass(
                terminal,
                &mut child.events,
                &raw,
                0,
                len,
                !rows.failed && child.live.is_none(),
                |i| faults.get(i).is_none().then(|| origin(i)),
            );
        }
        if let Some(site) = caller.observation.site() {
            let source = std::mem::take(&mut child.events).freeze();
            for exit in child.exits.drain(..) {
                events.push(
                    site,
                    &exit.before,
                    &exit.after,
                    exit.ns,
                    Payload::Call(source.clone()),
                    None,
                    exit.rows.len(),
                    false,
                    |i| {
                        let (target, sample, fact) = exit.rows[i];
                        Some((target, sample, fact, true))
                    },
                );
            }
            let simple = observed.is_empty();
            let payload = if simple {
                Payload::Call(source)
            } else {
                let mut facts = events::facts(len);
                for local in 0..len {
                    let mut fact = Facts {
                        skipped: faults.get(local).is_some(),
                        children: Children::new(&source, origin(local)),
                        ..Default::default()
                    };
                    if !fact.skipped {
                        for &(key, ref field) in &observed {
                            if field.present_at(local) {
                                fact.operands
                                    .push((key.clone(), field.materialize(local).deep_clone()));
                            }
                        }
                    }
                    events::push_fact(&mut facts, fact);
                }
                Payload::full(facts)
            };
            events.push(
                site,
                before,
                after,
                child.elapsed,
                payload,
                None,
                len,
                len == events.len() && !rows.failed && child.live.is_none(),
                |i| {
                    Some((
                        target(i),
                        i,
                        if simple { origin(i) } else { i },
                        faults.get(i).is_some(),
                    ))
                },
            );
        }
        *activation = None;
        if !stage.last {
            return None;
        }
        if let Some(selected) = rows.selected {
            let mut view = View::default();
            view.scatter(selected, output);
            Some(view)
        } else {
            Some(output)
        }
    }
}
