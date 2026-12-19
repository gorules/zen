//! A trace is indexed by request, but its values stay in the domain that
//! produced them. Freeze escaping handles here. Only a reader of the trace
//! needs a graph record, including for intermediate results of a fused wire.
use super::*;
use crate::compiled::core::list::Offsets;
use crate::compiled::leaf::{Bits, Leaf};
use crate::compiled::merge::Merge;
use ahash::{HashMap, HashSet};
use zen_types::path::DotPath;

pub(super) fn movement(operation: &'static str, count: usize, width: usize) {
    Census::movement(operation, count, count.saturating_mul(width));
    #[cfg(test)]
    inspect::column(inspect::ColumnEvent::Trace(operation, count));
}

fn freeze<'a>(leaf: &Leaf<'a>) -> Leaf<'a> {
    leaf.freeze_with(|_, value| value)
}

// Raw expression results are distinct from published patches. In particular,
// a null can be a recorded result even when it deletes the destination.
#[derive(Clone, Debug, Default)]
pub(crate) struct Results<'a> {
    columns: Rc<[Leaf<'a>]>,
    row: usize,
}

impl<'a> Results<'a> {
    pub(super) fn columns(values: &[Leaf<'a>]) -> Rc<[Leaf<'a>]> {
        movement("trace results", values.len(), size_of::<Leaf>());
        values.iter().map(freeze).collect()
    }

    pub(super) fn at(columns: &Rc<[Leaf<'a>]>, row: usize) -> Self {
        Self {
            columns: columns.clone(),
            row,
        }
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = Variable> + use<'_, 'a> {
        self.columns.iter().map(|leaf| leaf.materialize(self.row))
    }
}

// Keep an exact patch collision's committed register as well as the
// expression result. Once an object is frozen, pointer equality can no
// longer tell whether its recursive merge was a no-op.
#[derive(Default)]
pub(super) struct Writes<'a> {
    pub raw: Vec<Leaf<'a>>,
    pub merged: Vec<(Key, Leaf<'a>)>,
}

pub(super) type Positions = Vec<(usize, Rc<[u64]>)>;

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
    Collected(View<'a>, Rc<Offsets>, Vec<u64>),
    Child(View<'a>),
    Prefix(View<'a>, Key),
    Overlay(View<'a>, View<'a>),
    Committed(View<'a>, Vec<(Key, Leaf<'a>)>),
    // The register file supplies insertion ranks as well as the final value
    // for each changed root. A join does not need one copy of each arm.
    Ranked(View<'a>, Vec<(Key, Leaf<'a>, Positions)>),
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

    pub fn ranked(&self, fields: Vec<(Key, Leaf<'a>, Positions)>) -> Self {
        movement(
            "trace ranked fields",
            fields.len(),
            size_of::<(Key, Leaf, Positions)>(),
        );
        let fields = fields
            .into_iter()
            .map(|(k, v, p)| (k, freeze(&v), p))
            .collect();
        Self::new(Source::Ranked(self.clone(), fields))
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
    rows: HashMap<(*const (), usize), Variable>,
}

impl Reader {
    pub(crate) fn get(&mut self, sample: &Sample<'_>) -> Variable {
        self.materialize(&sample.view, sample.row)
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
                let item = match self.materialize(base, owner) {
                    Variable::Array(items) => items
                        .borrow()
                        .get(row - offsets.range(owner).start)
                        .cloned()
                        .unwrap_or(Variable::Null),
                    item => item,
                };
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
            Source::Ranked(..) => Self::ranked(view, row),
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

    fn ranked(view: &View<'_>, row: usize) -> Variable {
        let mut next = view;
        let mut changed = HashSet::default();
        let mut fields = Vec::new();
        while let Some(Source::Ranked(parent, writes)) = next.0.as_deref() {
            for (key, value, positions) in writes {
                if changed.insert(key) {
                    if let Some((rank, _)) = positions.iter().find(|(_, bits)| Bits::get(bits, row))
                    {
                        fields.push((*rank, key, value));
                    }
                }
            }
            next = parent;
        }
        if let Some(Source::Columns(data)) = next.0.as_deref() {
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
        fields.sort_unstable_by_key(|(rank, ..)| *rank);
        let record = Variable::empty_object();
        for (_, key, value) in fields {
            record.escaped_insert(key, value.materialize(row));
        }
        record
    }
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

pub(super) struct Probes<'a> {
    graph: bool,
    current: View<'a>,
    scope: Option<Data<'a>>,
}

impl<'a> Probes<'a> {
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

    pub fn compute(
        &mut self,
        events: &mut [Vec<Event<'a>>],
        step: &LinkedStep,
        stages: &[LinkedStep],
        at: Option<&[usize]>,
        active: Option<&[usize]>,
        domain: Option<&Domain<'a>>,
        writes: &Writes<'a>,
        failures: &[Option<Failure>],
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
            let Op::Compute(c) = &source.action.op else {
                unreachable!()
            };
            let columns = Results::columns(if fused {
                &values[stage..=stage]
            } else {
                values
            });
            let count = domain.map_or(rows, |d| d.items.rows);
            let patch = Data::from_fields(
                count,
                c.outputs
                    .iter()
                    .cloned()
                    .zip(columns.iter().cloned())
                    .collect(),
            );
            let prior = self.current.clone();
            if self.graph {
                self.current = prior.change(source, patch.clone(), domain, &writes.merged);
            }
            if let Some(scope) = &mut self.scope {
                match source.action.publish.mode {
                    Write::Replace => *scope = patch,
                    Write::Patch => *scope = scope.patch(&patch),
                    Write::Assign => {
                        for (key, value) in patch.fields {
                            scope.write(key, value);
                        }
                    }
                }
            }
            let Some(site) = source.observation.site() else {
                continue;
            };
            let operands = self
                .scope
                .as_ref()
                .map_or_else(Vec::new, |scope| source.observed(scope, None));
            for local in 0..active.map_or(rows, <[usize]>::len) {
                let row = active.map_or(local, |rows| rows[local]);
                let fault = failures[row].as_ref();
                if fused && fault.is_some_and(|e| e.stage < stage) {
                    continue;
                }
                let failed = fault.is_some_and(|e| !fused || e.stage == stage);
                let range = domain.map_or(row..row + 1, |d| d.range(row));
                let mut facts = Vec::with_capacity(range.len());
                let mut skipped = domain.is_none() && failed;
                for (ordinal, item) in range.enumerate() {
                    skipped |= item_faults.get(item).is_some_and(|e| *e == Some(stage));
                    let mut fact = Facts {
                        skipped,
                        singleton: domain.is_some_and(|d| d.singleton(row)),
                        ordinal: domain.map(|_| ordinal),
                        values: Results::at(&columns, item),
                        ..Default::default()
                    };
                    if source.observation.operands().is_some() && !skipped {
                        fact.writes = c.outputs.iter().cloned().zip(fact.values.iter()).collect();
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
