//! A trace is indexed by request, but its values stay in the domain that
//! produced them. Freeze escaping handles here. Only a reader of the trace
//! needs a graph record, including for intermediate results of a fused wire.
use super::*;
use crate::compiled::core::list::Offsets;
use crate::compiled::leaf::{Bits, Leaf, ScalarSpan};
use crate::compiled::merge::Merge;
use ahash::{HashMap, HashSet};
use zen_types::path::DotPath;

pub(super) fn movement(operation: &'static str, count: usize, width: usize) {
    Census::movement(operation, count, count.saturating_mul(width));
    #[cfg(test)]
    inspect::column(inspect::ColumnEvent::Trace(operation, count));
}

fn freeze<'a>(leaf: &Leaf<'a>) -> Leaf<'a> {
    if let Leaf::Dated(dated) = leaf {
        return dated.snapshot(freeze);
    }
    leaf.freeze_with(|_, value| value)
}

// A policy write is observed before receiver publication. Immutable list
// spans can be encoded directly, even when a later rule overwrites this
// path. Opaque values still need an independent snapshot at commit time.
#[derive(Clone, Debug)]
pub(crate) enum Written {
    Value(Variable),
    List(ScalarSpan),
}

impl Written {
    pub(super) fn capture(leaf: &Leaf<'_>, row: usize) -> Self {
        match leaf.scalar_span(row) {
            Some(span) => Self::List(span),
            None => Self::Value(leaf.materialize(row).deep_clone()),
        }
    }

    fn frozen(leaf: &Leaf<'_>, row: usize) -> Self {
        match leaf.scalar_span(row) {
            Some(span) => Self::List(span),
            None => Self::Value(leaf.materialize(row)),
        }
    }

    #[cfg(test)]
    fn value(&self) -> Variable {
        match self {
            Self::Value(value) => value.clone(),
            Self::List(span) => Variable::from_array(span.iter().collect()),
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

    pub(crate) fn iter(&self) -> impl Iterator<Item = Variable> + use<'_, 'a> {
        self.columns
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|leaf| leaf.materialize(self.row))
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
        let result = parent.into_patch(output);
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

impl<'a> Sample<'a> {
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
            .all(|((a, x), (b, y))| {
                a == b
                    && x.present_at(row) == y.present_at(at)
                    && match (x.origin(row), y.origin(at)) {
                        (None, None) => true,
                        // Freezing separates list loan directories. The same
                        // immutable span still describes both values unless
                        // a loan shadows it on either logical occurrence.
                        (Some((Leaf::List(l), i)), Some((Leaf::List(r), j))) => {
                            i == j
                                && Rc::ptr_eq(&l.offsets, &r.offsets)
                                && Rc::ptr_eq(l.parents.spans(), r.parents.spans())
                                && Rc::ptr_eq(l.parents.presence(), r.parents.presence())
                                && l.child.same(&r.child)
                                && x.lent_row(row).is_none()
                                && y.lent_row(at).is_none()
                        }
                        (Some((l, i)), Some((r, j))) => i == j && l.same(r),
                        _ => false,
                    }
            })
    }

    // Columns from the actual event, before a structural outputPath and
    // optionally a patch against the exact input version. A committed edit
    // or a new insertion rank supersedes the raw writes and needs a reader.
    pub(crate) fn publication(
        &self,
        prior: &Self,
    ) -> Option<(&[(Key, Leaf<'a>)], usize, Option<&str>, bool)> {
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

// A reader is private to one requested row. Input and output can name the
// same version, including hundreds of outgoing edges from a single node.
#[derive(Default)]
pub(crate) struct Reader {
    project_aliases: bool,
    rows: HashMap<(*const (), usize), Variable>,
}

impl Reader {
    pub(crate) fn get(&mut self, sample: &Sample<'_>) -> Variable {
        self.materialize(&sample.view, sample.row)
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
                let item = fields.borrow().get_str(&DotPath::unescape(key)).cloned();
                item
            })
            .unwrap_or(Variable::Null)
    }

    fn committed(input: Variable, fields: &[(Key, Leaf<'_>)], row: usize) -> Variable {
        let result = input.depth_clone(1);
        for (key, leaf) in fields {
            if leaf.present_at(row) {
                result.escaped_insert(key, leaf.materialize(row));
            } else if let Variable::Object(map) = &result {
                map.borrow_mut().remove_str(&DotPath::unescape(key));
            }
        }
        result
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
                Source::Join(parts, false) if matches!(parts.as_slice(), [(_, None)]) => {
                    let input = self.materialize(&parts[0].0, row);
                    if matches!(input, Variable::Array(_) | Variable::Object(_)) {
                        movement("trace projected edges", 1, 0);
                        return input;
                    }
                }
                _ => {}
            }
        }
        let id = (Rc::as_ptr(source).cast(), row);
        if let Some(value) = self.rows.get(&id) {
            return value.clone();
        }
        movement("trace materialized row", 1, size_of::<Variable>());
        let value = match &**source {
            Source::Columns(data) => data.materialize_row(row),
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
            Source::Overlay(base, patch) => self
                .materialize(base, row)
                .patch_value(&self.materialize(patch, row)),
            Source::Committed(base, fields) => {
                let value = if base.present() {
                    self.materialize(base, row)
                } else {
                    Variable::empty_object()
                };
                Self::committed(value, fields, row)
            }
            Source::Ranked(base, fields, ranks) => self
                .advance(base, fields, ranks, row)
                .unwrap_or_else(|| Self::ranked(view, row)),
            Source::Patch(parent, fields, merged) => {
                let input = self.materialize(parent, row);
                let value = input.patch_value(&fields.materialize_row(row));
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
        if single {
            movement("trace selected versions reused", 1, 0);
            return Some(previous.clone());
        }
        let Variable::Object(map) = previous else {
            return None;
        };
        let mut result = map.borrow().clone();
        movement("trace ranked ancestors", 1, 0);
        movement("trace ranked fields consulted", fields.len(), 0);
        movement(
            "trace ranked slots copied",
            result.len(),
            size_of::<Variable>(),
        );
        let mut additions = Vec::new();
        for (key, value, positions) in fields {
            match position(positions, row) {
                None => {
                    result.remove_str(key);
                }
                Some(rank) if rank >= appended => {
                    // A later edge can delete and restore the same key.
                    // New ranks append in edge order, not merge-list order.
                    result.remove_str(key);
                    additions.push((rank, key, value));
                }
                Some(_) => {
                    result.insert_str(key, value.materialize(row));
                }
            }
        }
        additions.sort_unstable_by_key(|(rank, ..)| *rank);
        for (_, key, value) in additions {
            result.insert_str(key, value.materialize(row));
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
    events: &mut Vec<Event<'a>>,
    before: &View<'a>,
    row: usize,
    ns: u64,
) {
    let Some(site) = step.observation.site() else {
        return;
    };
    let transition = step.observation.full() && (step.action.inherit || step.action.terminal);
    let facts = if transition {
        Vec::new()
    } else {
        vec![Facts::default()]
    };
    push(events, site, before, before, row, facts, ns, false);
}

pub(super) fn push<'a>(
    events: &mut Vec<Event<'a>>,
    site: Site,
    input: &View<'a>,
    output: &View<'a>,
    row: usize,
    facts: Vec<Facts<'a>>,
    ns: u64,
    failed: bool,
) {
    movement("trace event", 1, size_of::<Event>());
    movement("trace facts", facts.len(), size_of::<Facts>());
    events.push(Event {
        site,
        input: input.at(row),
        output: output.at(row),
        facts,
        ns,
        failed,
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
    errors: &'r [Option<Failure>],
    positions: Option<&'r [usize]>,
}

impl<'r> FaultRows<'r> {
    pub fn dense(errors: &'r [Option<Failure>]) -> Self {
        Self {
            errors,
            positions: None,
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
        events: &mut [Vec<Event<'a>>],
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
                if self.graph {
                    self.current = prior.change(source, patch.clone(), domain, &writes.merged);
                }
                if let Some(scope) = &mut self.scope {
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
                }
            }
            let Some(site) = source.observation.site() else {
                continue;
            };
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
            for local in 0..active.map_or(rows, <[usize]>::len) {
                let row = active.map_or(local, |rows| rows[local]);
                let fault = failures.get(row);
                if fused && fault.is_some_and(|e| e.stage < stage) {
                    continue;
                }
                let failed = fault.is_some_and(|e| !fused || e.stage == stage);
                let range = domain.map_or(row..row + 1, |d| d.range(row));
                let mut facts = Vec::with_capacity(range.len());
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
                    facts.push(fact);
                }
                // Lane times one region. Charge it once at the first visible
                // source, never once per constituent expression.
                push(
                    &mut events[at.map_or(row, |at| at[row])],
                    site,
                    &prior,
                    &self.current,
                    row,
                    facts,
                    if stage == 0 { ns } else { 0 },
                    failed,
                );
            }
        }
    }
}

// A logical frame for one replacing child. Its entry and every subsequent
// source see precisely the surviving cells from the previous issue. Only
// the final caller view needs to bridge back to the file's coordinates.
pub(super) struct ChildTrace<'a> {
    input: View<'a>,
    probes: Probes<'a>,
    events: Vec<Vec<Event<'a>>>,
    elapsed: u64,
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
        events: &mut [Vec<Event<'a>>],
        traces: &mut scratch::Rows<Vec<Event<'a>>>,
        elapsed: u64,
    ) -> Option<View<'a>> {
        let faults = FaultRows {
            errors: rows.failures,
            positions: rows.selected.map(AsRef::as_ref),
        };
        let len = faults.len();
        if stage.first {
            let input = input().pick(rows.selected);
            let argument = match &caller.action.select {
                Some(Selector::Path(p)) => input.path(p.path().expect("linked path")),
                _ => input.clone(),
            };
            let view = argument.child(!caller.dates.bind(normalized).ready());
            let mut nested = traces.take(len);
            movement("trace child event slots", len, size_of::<Vec<Event>>());
            if let Some(entry) = stage.entry(functions) {
                for (local, log) in nested.iter_mut().enumerate() {
                    pass(entry, log, &view, local, 0);
                }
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
                elapsed: 0,
            });
        }
        let child = activation.as_mut().expect("linked child entry");
        debug_assert_eq!(child.events.len(), len);
        debug_assert!(writes.raw.iter().all(|field| field.len() == len));
        child.elapsed += elapsed;
        movement("trace child result rows", len, 0);
        child.probes.compute(
            &mut child.events,
            &stage.instruction(functions).step,
            &[],
            None,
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
        for (local, log) in child.events.iter_mut().enumerate() {
            let failed = faults.get(local).is_some();
            if !failed {
                if !stage.last {
                    continue;
                }
                if let Some(terminal) = terminal {
                    pass(terminal, log, &raw, local, 0);
                }
            }
            if let Some(site) = caller.observation.site() {
                let mut fact = Facts {
                    skipped: failed,
                    children: Children::Owned(std::mem::take(log)),
                    ..Default::default()
                };
                if !failed {
                    for &(key, ref field) in &observed {
                        if field.present_at(local) {
                            fact.operands
                                .push((key.clone(), field.materialize(local).deep_clone()));
                        }
                    }
                }
                let row = faults.row(local);
                let event = rows.outer.map_or(row, |at| at[row]);
                let silent = View::default();
                let (before, after) = if caller.observation.full() {
                    (&child.input, &output)
                } else {
                    (&silent, &silent)
                };
                push(
                    &mut events[event],
                    site,
                    before,
                    after,
                    local,
                    vec![fact],
                    child.elapsed,
                    failed,
                );
            }
        }
        if !stage.last {
            // Compact in original order. The immutable samples emitted
            // above still refer to the previous local row numbers.
            let kept: Rc<[usize]> = (0..len).filter(|&i| faults.get(i).is_none()).collect();
            movement("trace child survivors", kept.len(), 0);
            let mut index = 0;
            child.events.retain(|_| {
                let keep = faults.get(index).is_none();
                index += 1;
                keep
            });
            child.input = child.input.pick(Some(&kept));
            child.probes.replace(raw.pick(Some(&kept)));
            if !kept.is_empty() {
                return None;
            }
        }
        traces.recycle(activation.take().unwrap().events);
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
