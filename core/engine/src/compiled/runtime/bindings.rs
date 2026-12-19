//! Link call operands in caller coordinates. The selected fields keep their
//! original leaves, presence and insertion order. The child still executes its
//! ordinary instructions (including blocks, branches and nested calls).
use super::*;
use crate::compiled::leaf::Leaf;
use ahash::{HashMap, HashSet};
use zen_types::path::DotPath;

#[derive(Clone, Default)]
pub(super) struct Projection {
    paths: HashSet<Key>,
    parents: HashSet<Key>,
}

impl Projection {
    pub(super) fn add(&mut self, key: &str) {
        if self.paths.insert(Key::from(key)) {
            for (end, _) in key.match_indices('.') {
                self.parents.insert(Key::from(&key[..end]));
            }
        }
    }

    fn extend(&mut self, other: &Self) {
        self.paths.extend(other.paths.iter().cloned());
        self.parents.extend(other.parents.iter().cloned());
    }

    // Translate a consumer's reads back through outputPath. A read at or
    // above the wrapper means that the complete return is visible.
    fn relative(&self, path: Option<&str>) -> Option<Self> {
        let Some(path) = path.filter(|p| !p.is_empty()) else {
            return Some(self.clone());
        };
        let mut fields = Self::default();
        for key in &self.paths {
            if DotPath::within(path, key) {
                return None;
            }
            if let Some(tail) = DotPath::tail(key, path) {
                fields.add(tail);
            }
        }
        Some(fields)
    }

    fn reads(&mut self, code: &LaneProgram) -> Option<()> {
        let p = code.program();
        // A local or ordered Lane expression can still have a finite
        // input layout. Dynamic keys and whole-root access need the scope.
        if p.read_sites().any(|site| site.is_none_or(str::is_empty))
            || (0..).map_while(|i| code.effects(i)).any(|e| e.reads_root())
            || p.needs_scope() && !p.writes_env
        {
            return None;
        }
        for key in p.reads() {
            self.add(key);
        }
        Some(())
    }

    pub fn covers(&self, key: &str) -> bool {
        self.paths.contains(key) || self.below(key)
    }

    pub fn below(&self, key: &str) -> bool {
        key.match_indices('.')
            .any(|(end, _)| self.paths.contains(&key[..end]))
    }

    // A read of a record needs every descendant. A read of one descendant
    // may be backed by an opaque ancestor. Siblings of that path stay put.
    pub fn includes(&self, key: &str) -> bool {
        key.is_empty() || self.parents.contains(key) || self.covers(key)
    }

    pub fn bind<'a>(&self, data: &Data<'a>, at: Option<&Rc<[usize]>>) -> Data<'a> {
        data.selected_fields(at, self.paths.len(), |key| self.includes(key))
    }
}

fn prefix(path: &str, key: &str) -> Key {
    if key.is_empty() {
        Key::from(path)
    } else if path.is_empty() {
        Key::from(key)
    } else {
        Key::from(format!("{path}.{key}"))
    }
}

// None means the whole record escapes, e.g. as a pass-through result,
// dynamic scope, schema check, inherited history, or opaque host input.
struct Signature {
    observes: bool,
    frozen: bool,
    reads: Option<Projection>,
    inherited: bool,
    result: Option<Vec<Key>>,
}

impl Signature {
    // A graph site can expose a complete environment, including the input
    // of a descendant. A policy projection needs only its named operands.
    fn observes(fun: &Function, known: &[Option<Self>]) -> bool {
        fun.code
            .iter()
            .flat_map(|op| std::iter::once(&op.step).chain(&op.stages))
            .any(|s| {
                s.site.is_some() && s.observe.is_none()
                    || matches!(s.op, Op::Call(id) if known[id].as_ref().is_none_or(|c| c.observes))
            })
    }

    fn frozen(fun: &Function, known: &[Option<Self>]) -> bool {
        !fun.effects.watch && fun.effects.writes.is_empty() && fun.code.iter().all(|op| {
            let step = &op.step;
            step.publish.mode != Write::Assign
                && step.needs.is_empty()
                && step.access.writes.is_empty()
                && !matches!(step.op, Op::Demand(_))
                && !matches!(step.op, Op::Call(id) if !known[id].as_ref().is_some_and(|s| s.frozen))
        })
    }

    fn describe(function: &Function, known: &[Option<Self>]) -> Self {
        let mut carries = vec![false; function.slots];
        carries[0] = true;
        let mut shapes: Vec<Option<Vec<Key>>> = vec![None; function.slots];
        let mut reads = (!function.receivers.iter().any(|k| k.is_empty())).then(|| {
            let mut projection = Projection::default();
            for path in function.receivers.iter() {
                projection.add(path);
            }
            projection
        });
        for op in &function.code {
            let step = &op.step;
            let mut input = false;
            step.src.reads(|s| input |= carries[s]);
            let child = match &step.op {
                Op::Call(id) => known[*id].as_ref(),
                _ => None,
            };
            if input {
                reads = reads.and_then(|mut fields| {
                    for s in std::iter::once(step).chain(&op.stages) {
                        for key in s.observe.iter().flatten() {
                            if key.is_empty() {
                                return None;
                            }
                            fields.add(key);
                        }
                    }
                    if let Some(call) = &step.call {
                        fields.extend(call.arguments.as_ref()?);
                    } else {
                        fields.extend(&Self::inputs(step, None, None)?);
                    }
                    if step.publish.mode == Write::Patch {
                        Self::patch_inputs(&mut fields, step, child)?;
                    }
                    Some(fields)
                });
            }
            let forward = matches!(&step.op, Op::Copy | Op::Demand(_))
                || matches!(&step.op, Op::Choose(c) if c.output.is_none());
            carries[step.dst] = input
                && (step.publish.mode != Write::Replace
                    || forward && step.select.is_none() && step.map.is_none());
            let source = match &step.src {
                Source::Ending(edges) if edges.len() == 1 => Some(edges[0].slot),
                _ => step.src.direct(),
            };
            shapes[step.dst] = if step.publish.mode != Write::Replace {
                None
            } else if forward
                && step.select.is_none()
                && step.map.is_none()
                && step.publish.path.is_none()
            {
                source.and_then(|src| shapes[src].clone())
            } else {
                Self::outputs(step, child)
            };
        }
        Self {
            observes: Self::observes(function, known),
            frozen: Self::frozen(function, known),
            reads,
            inherited: carries[function.result],
            result: shapes[function.result].take(),
        }
    }

    // A patch can recursively merge an existing object, even when no
    // expression mentions it. Keep just those roots and the other live
    // fields. An unwrapped, dynamic output can change any root.
    fn patch_inputs(fields: &mut Projection, step: &Step, child: Option<&Self>) -> Option<()> {
        if let Some(path) = step.publish.path.as_ref().filter(|p| !p.is_empty()) {
            fields.add(path.split('.').next()?);
        } else if let Some(outputs) = Self::outputs(step, child) {
            for key in outputs {
                if key.is_empty() {
                    return None;
                }
                fields.add(key.split('.').next()?);
            }
        } else {
            let visible = step.call.as_ref()?.visible.as_ref()?;
            for key in &visible.paths {
                fields.add(key.split('.').next()?);
            }
        }
        Some(())
    }

    fn required(&self, requested: Option<&Projection>) -> Option<Projection> {
        let mut fields = self.reads.clone()?;
        if self.inherited {
            fields.extend(requested?);
        }
        Some(fields)
    }

    fn inputs(
        step: &Step,
        child: Option<&Self>,
        requested: Option<&Projection>,
    ) -> Option<Projection> {
        if step.history
            || step.remember.is_some()
            || !step.needs.is_empty()
            || step.map.as_ref().is_some_and(|map| map.name.is_some())
            || matches!(step.op, Op::Copy) && step.publish.path.is_some()
            || matches!(step.op, Op::Demand(_) | Op::Host(_) | Op::Validate(_))
        {
            return None;
        }
        let mut fields = Projection::default();
        for path in &step.expose {
            fields.add(path);
        }
        if let Some(key) = &step.gate {
            fields.add(key);
        }
        match &step.select {
            Some(Selector::Expr(p)) => fields.reads(p)?,
            Some(Selector::List { path, .. }) => fields.add(path),
            Some(Selector::Path(p)) => {
                let path = p.path()?;
                if let Some(reads) = child
                    .and_then(|c| c.required(requested))
                    .filter(|_| step.map.is_none())
                {
                    for key in &reads.paths {
                        fields.add(&prefix(path, key));
                    }
                    // Keep an actual scalar/array receiver even for a
                    // zero-operand child. Its shape can affect Lane faults.
                    fields.parents.insert(Key::from(path));
                } else {
                    fields.add(path);
                }
            }
            None => {
                if let Some(map) = &step.map {
                    fields.add(&map.path);
                } else if matches!(step.op, Op::Call(_)) {
                    fields.extend(&child?.required(requested)?);
                } else {
                    for (p, _) in step.op.programs() {
                        fields.reads(p)?;
                    }
                }
            }
        }
        (!fields.paths.contains("")).then_some(fields)
    }

    fn outputs(step: &Step, child: Option<&Self>) -> Option<Vec<Key>> {
        let keys = if step.map.is_some() {
            vec![Key::from("")]
        } else {
            match &step.op {
                Op::Compute(c) if !c.outputs.is_empty() => c.outputs.clone(),
                Op::Lookup(t) if t.mode == lookup::Mode::First => {
                    t.outputs.iter().map(|(key, _)| key.clone()).collect()
                }
                Op::Choose(c) => vec![c.output.clone()?],
                Op::Assert(a) => vec![a.output.clone()],
                Op::Call(_) => child?.result.clone()?,
                _ => return None,
            }
        };
        match &step.publish.path {
            Some(path) => Some(keys.iter().map(|k| prefix(path, k)).collect()),
            None => Some(keys),
        }
    }
}

pub(super) struct Call {
    // Live writes can change a hidden alias after the source was frozen.
    // Only such activations retain a separate binding for graph observers.
    mutable: Option<Box<Call>>,
    pub arguments: Option<Projection>,
    pub patch: Option<Projection>,
    pub items: Option<Projection>,
    pub source_items: Option<Projection>,
    pub returns: HashMap<Key, Key>,
    pub visible: Option<Projection>,
}

// None is a complete record use and dominates a finite set of readers.
fn merge(left: &mut Option<Projection>, right: &Option<Projection>) {
    match right {
        None => *left = None,
        Some(next) => {
            if let Some(fields) = left {
                fields.extend(next);
            }
        }
    }
}

impl Call {
    pub fn binding(&self, trace: bool) -> (&Self, bool) {
        match self.mutable.as_deref().filter(|_| trace) {
            Some(live) => (live, true),
            None => (self, false),
        }
    }

    fn link(
        step: &Step,
        child: Option<&Signature>,
        requested: Option<&Projection>,
        visible: Option<Projection>,
    ) -> Self {
        let arguments = Signature::inputs(step, child, requested);
        let items = step
            .map
            .as_ref()
            .filter(|map| map.name.is_none())
            .and_then(|_| child?.required(None));
        let source_items = match (&step.select, &items) {
            (Some(Selector::List { fields, .. }), Some(items)) if !fields.is_empty() => {
                let mut input = Projection::default();
                for (dst, src) in fields {
                    if items.includes(dst) {
                        input.add(src);
                    }
                }
                Some(input)
            }
            _ => None,
        };
        let mut returns = HashMap::default();
        if let Some(path) = &step.publish.path {
            if step.map.is_some() {
                returns.insert(Key::from(""), path.clone());
            } else if let Some(output) = child.and_then(|child| child.result.as_ref()) {
                for key in output {
                    returns.insert(key.clone(), prefix(path, key));
                }
            }
        }
        Self {
            mutable: None,
            arguments,
            patch: None,
            items,
            source_items,
            returns,
            visible,
        }
    }

    // Walk users in reverse so every cached result includes the fields
    // needed by *all* calls, even when the wrappers have different names.
    // Only narrow the return after the full child body has issued. The raw
    // result is still available to the cache before per-site projection.
    fn sites(fun: &mut Function, signatures: &[Option<Signature>]) {
        if !fun.code.iter().any(|op| matches!(op.step.op, Op::Call(_))) {
            return;
        }
        let observes = Signature::observes(fun, signatures);
        // Read-only scopes retain a frozen version alongside their physical
        // slots. A live receiver, including one reachable through a child,
        // must be observed again at its actual publication point.
        fun.observe_calls = observes && Signature::frozen(fun, signatures);
        let mut live = vec![Some(Projection::default()); fun.slots];
        live[fun.result] = None;
        let mut shared = HashMap::<Slot, Option<Projection>>::default();
        for op in fun.code.iter_mut().rev() {
            let step = &mut op.step;
            let mut visible = std::mem::replace(&mut live[step.dst], Some(Projection::default()));
            if step.remember.is_some()
                || step.history
                || step.fork
                || step.gate.is_some()
                || step.publish.mode == Write::Assign
            {
                visible = None;
            }
            let mut reads = if let Op::Call(target) = step.op {
                let mut requested = visible
                    .as_ref()
                    .filter(|_| step.map.is_none())
                    .and_then(|fields| fields.relative(step.publish.path.as_deref()));
                if let Some(slot) = op.reuse {
                    merge(
                        shared
                            .entry(slot)
                            .or_insert_with(|| Some(Projection::default())),
                        &requested,
                    );
                }
                if op.cache {
                    if let Some(others) = shared.remove(&step.dst) {
                        merge(&mut requested, &others);
                    }
                }
                let child = signatures[target].as_ref();
                let mut call = Self::link(step, child, requested.as_ref(), visible.clone());
                if observes && !fun.observe_calls {
                    let projected = child.filter(|c| !c.observes);
                    call.mutable = Some(Box::new(Self::link(step, projected, None, None)));
                }
                let reads = call.arguments.clone();
                step.call = Some(Arc::new(call));
                reads
            } else {
                Signature::inputs(step, None, None)
            };
            if step.publish.mode != Write::Replace
                || matches!(step.op, Op::Copy)
                || matches!(&step.op, Op::Choose(c) if c.output.is_none())
            {
                merge(&mut reads, &visible);
                if step.publish.mode == Write::Patch {
                    let child = match step.op {
                        Op::Call(target) => signatures[target].as_ref(),
                        _ => None,
                    };
                    reads = reads.and_then(|mut fields| {
                        Signature::patch_inputs(&mut fields, step, child)?;
                        Some(fields)
                    });
                    if let Some(call) = step.call.as_mut() {
                        // This includes live caller fields as well as the
                        // child argument. A fully escaping parent is moved.
                        Arc::get_mut(call).unwrap().patch = reads.clone();
                    }
                }
            }
            // A join can observe aliases and patch order across its inputs.
            if step.src.direct().is_none() {
                reads = None;
            }
            step.src.reads(|slot| merge(&mut live[slot], &reads));
        }
    }
}

// A conditional writer borrows its caller's field environment and visitation
// bits. Include its existing destinations (partial writes, gates, aliases)
// and the transitive read/write set of every possible demanded predecessor.
#[derive(Clone, Default)]
pub(super) struct Writer {
    arguments: Projection,
    writes: Projection,
    full_trace: bool,
    // A consumer needs its own operands after demand. Its dependencies'
    // intermediate columns are visible to its caller, not to its kernel.
    local: Option<Projection>,
    nested: bool,
    reshapes: bool,
}

// The index belongs to the physical field vector. Row selections only
// change the leaf coordinates. Never lend an entry's unprojected record
// to a demanded function as though it were a private writer activation.
#[derive(Default)]
pub(super) struct Scope {
    pub entry: bool,
    positions: Option<Index>,
}

#[derive(Default)]
pub(super) struct Index {
    width: usize,
    slots: HashMap<Key, usize>,
}

impl Index {
    pub fn slot(&self, key: &str) -> Option<usize> {
        self.slots.get(key).copied()
    }

    pub fn read<'a>(&self, data: &Data<'a>, key: &str) -> Leaf<'a> {
        self.slot(key).map_or_else(
            || data::absent(data.rows),
            |slot| data.fields[slot].1.clone(),
        )
    }

    pub fn store<'a>(&mut self, data: &mut Data<'a>, key: Key, value: Leaf<'a>) {
        debug_assert_eq!(self.width, data.fields.len());
        let slot = self.slot(&key);
        debug_assert!(slot.is_none_or(|i| data.fields[i].0 == key));
        if slot.is_none() {
            self.slots.insert(key.clone(), self.width);
            self.width += 1;
            Census::domain("writer indexed fields", 1, 0);
        }
        Census::domain("writer direct stores", 1, 0);
        data.replace_at(key, value, slot);
    }
}

impl Scope {
    pub fn indexed(&mut self, data: &Data<'_>) -> bool {
        if data.tracking.is_some()
            || data.nulls.is_some()
            || self
                .positions
                .as_ref()
                .is_some_and(|index| index.width > data.fields.len())
        {
            self.invalidate();
        }
        self.positions.is_some()
    }

    pub fn invalidate(&mut self) {
        self.positions = None;
    }

    pub fn refresh(&mut self, data: &Data<'_>) -> Option<&mut Index> {
        if !self.indexed(data) {
            return None;
        }
        let index = self.positions.as_mut()?;
        // An ordered table can append fields between demands. Existing
        // fields keep their positions under exact stores.
        let start = index.width;
        for (i, (key, _)) in data.fields.iter().enumerate().skip(start) {
            index.slots.insert(key.clone(), i);
        }
        index.width = data.fields.len();
        if data.fields.len() != start {
            Census::domain("writer indexed fields", data.fields.len() - start, 0);
        }
        Some(index)
    }

    pub fn project<'a>(
        &mut self,
        data: &Data<'a>,
        fields: &Projection,
        at: Option<&Rc<[usize]>>,
    ) -> Option<Data<'a>> {
        let index = self.refresh(data)?;
        let at = at.filter(|rows| !data::identity(data.rows, rows));
        Census::domain("writer position probes", fields.paths.len(), 0);
        let mut slots = Vec::with_capacity(fields.paths.len());
        for key in &fields.paths {
            if let Some(slot) = index.slot(key) {
                if data
                    .fields
                    .get(slot)
                    .is_none_or(|(actual, _)| actual != key)
                {
                    self.invalidate();
                    return None;
                }
                slots.push(slot);
            }
        }
        slots.sort_unstable();
        // Independent leaf reads cannot see the order of the enclosing
        // record. Its old insertion masks stay with the owner. The child
        // tracks any newly inserted occurrences in publication order.
        Some(Data::from_fields(
            at.map_or(data.rows, |rows| rows.len()),
            slots
                .into_iter()
                .map(|slot| {
                    let (key, value) = &data.fields[slot];
                    (
                        key.clone(),
                        at.map_or_else(|| value.clone(), |rows| value.pick(rows)),
                    )
                })
                .collect(),
        ))
    }
}

impl Writer {
    fn include(&mut self, other: &Self) {
        self.arguments.extend(&other.arguments);
        self.writes.extend(&other.writes);
        self.full_trace |= other.full_trace;
        self.nested |= other.nested;
        self.reshapes |= other.reshapes;
    }

    fn step(step: &Step, known: &[Option<Arc<Self>>]) -> Option<Self> {
        if step.history
            || step.remember.is_some()
            || step.select.is_some()
            || step.publish.path.is_some()
            || step.terminal
            || step.fork
            || !step.retain.is_empty()
        {
            return None;
        }
        let mut result = Self {
            reshapes: step.map.is_some() || !step.expose.is_empty(),
            ..Self::default()
        };
        if let Some(gate) = &step.gate {
            if gate.is_empty() {
                return None;
            }
            result.arguments.add(gate);
        }
        let add = |result: &mut Self, targets: &[Id]| -> Option<()> {
            for &target in targets {
                result.nested = true;
                result.include(known[target].as_deref()?);
            }
            Some(())
        };
        if let Op::Demand(ids) = &step.op {
            if !step.expose.is_empty() || step.map.is_some() {
                return None;
            }
            add(&mut result, ids)?;
            return Some(result);
        }
        if step.publish.mode != Write::Assign {
            return None;
        }
        match &step.op {
            _ if step.map.is_some() => {
                let map = step.map.as_ref()?;
                // A named writer commits its collection, not a new field
                // in the enclosing record for each item-local destination.
                // An injected owner or overlapping receiver may escape.
                if map.name.is_none()
                    || map.owner.is_some() && !step.member_fields
                    || map.path.is_empty()
                    || (map.ordered || !step.expose.is_empty()) && map.path.contains('.')
                    || step.expose.iter().any(|path| path != &map.path)
                {
                    return None;
                }
                result.writes.add(&map.path);
            }
            Op::Compute(c) if !c.outputs.is_empty() => {
                for k in &c.outputs {
                    result.writes.add(k);
                }
            }
            Op::Assert(a) => result.writes.add(&a.output),
            Op::Choose(c) => result.writes.add(c.output.as_deref()?),
            Op::Lookup(t) if t.mode == lookup::Mode::Ordered => {
                for (k, _) in &t.outputs {
                    if !k.is_empty() {
                        result.writes.add(k);
                    }
                }
            }
            _ => return None,
        }
        for (p, _) in step.op.programs() {
            result.arguments.reads(p)?;
        }
        result.full_trace |= step.site.is_some() && step.observe.is_none();
        for key in step.observe.iter().flatten() {
            result.arguments.add(key);
        }
        result.arguments.extend(&result.writes);
        for key in &step.expose {
            result.arguments.add(key);
        }
        if !step.needs.is_empty() && step.map.is_none() {
            result.local = Some(result.arguments.clone());
        }
        for need in &step.needs {
            add(&mut result, &need.targets)?;
        }
        (!result.arguments.paths.contains("")).then_some(result)
    }

    fn instruction(op: &Instruction, known: &[Option<Arc<Self>>]) -> Option<Self> {
        let mut result = Self::step(&op.step, known)?;
        for stage in &op.stages {
            result.full_trace |= stage.site.is_some() && stage.observe.is_none();
            for key in stage.observe.iter().flatten() {
                if key.is_empty() {
                    return None;
                }
                result.arguments.add(key);
            }
        }
        Some(result)
    }

    fn function(fun: &Function, known: &[Option<Arc<Self>>]) -> Option<Self> {
        if fun.flow.is_some() {
            return None;
        }
        let mut result = Self {
            reshapes: !fun.receivers.is_empty(),
            ..Self::default()
        };
        for path in fun.receivers.iter() {
            if path.is_empty() {
                return None;
            }
            result.arguments.add(path);
        }
        let mut slot = 0;
        for op in &fun.code {
            if op.step.src.direct() != Some(slot) {
                return None;
            }
            result.reshapes |= op.step.dst != slot;
            result.include(&Self::instruction(op, known)?);
            slot = op.step.dst;
        }
        (slot == fun.result).then_some(result)
    }

    pub fn accepts(&self, data: &Data<'_>, trace: bool) -> bool {
        // Replacing a flattened subtree may collapse multiple order slots
        // into its ancestor. Keep that receiver in the ordinary full view.
        !(trace && self.full_trace)
            && data.nulls.is_none()
            && data.tracking.is_none()
            && !data
                .fields
                .iter()
                .any(|(key, _)| key.is_empty() || self.writes.below(key))
    }

    // Nested activations share the projected field environment. A terminal
    // writer with a narrower layout only receives its own columns.
    pub fn shares(&self, data: &Data<'_>) -> bool {
        self.nested
            || data
                .fields
                .iter()
                .all(|(key, _)| self.arguments.includes(key))
    }

    // Validate the entire closure once. A physical ancestor would require
    // receiver insertion, and reading an ancestor could observe row order.
    // Unrelated input columns keep their original slots without index entries.
    fn index(&self, data: &Data<'_>) -> Option<Index> {
        if !self.nested
            || self.reshapes
            || data.tracking.is_some()
            || data.nulls.is_some()
            || !self.arguments.paths.is_disjoint(&self.arguments.parents)
        {
            return None;
        }
        let mut slots = HashMap::default();
        for (slot, (key, _)) in data.fields.iter().enumerate() {
            if self.arguments.paths.contains(key) {
                slots.insert(key.clone(), slot);
            } else if key.is_empty()
                || self.arguments.parents.contains(key)
                || self.arguments.below(key)
            {
                return None;
            }
        }
        Census::domain("writer layout fields", data.fields.len(), 0);
        Census::domain("writer indexed fields", slots.len(), 0);
        Some(Index {
            width: data.fields.len(),
            slots,
        })
    }

    pub fn entry(&self, data: &Data<'_>, trace: bool) -> Option<Scope> {
        if trace && self.full_trace {
            return None;
        }
        Some(Scope {
            entry: true,
            positions: Some(self.index(data)?),
        })
    }

    pub fn scope(&self, data: &Data<'_>) -> Scope {
        Scope {
            entry: false,
            positions: self.index(data),
        }
    }

    pub fn local<'a>(&self, data: &Data<'a>, scope: Option<&mut Scope>) -> Data<'a> {
        let fields = self.local.as_ref().expect("local writer operands");
        let projected = scope
            .and_then(|s| s.project(data, fields, None))
            .unwrap_or_else(|| {
                Census::domain("writer scanned fields", data.fields.len(), 0);
                fields.bind(data, None)
            });
        Census::domain(
            "writer kernel fields",
            projected.fields.len(),
            size_of::<(Key, Leaf)>(),
        );
        projected
    }

    pub fn has_local(&self) -> bool {
        self.local.is_some()
    }

    pub fn bind<'a>(
        &self,
        data: &Data<'a>,
        at: &Rc<[usize]>,
        scope: Option<&mut Scope>,
    ) -> Data<'a> {
        let picked = scope
            .and_then(|s| s.project(data, &self.arguments, Some(at)))
            .unwrap_or_else(|| {
                Census::domain("writer scanned fields", data.fields.len(), 0);
                self.arguments.bind(data, Some(at))
            });
        Census::movement("writer input fields", picked.fields.len(), 0);
        #[cfg(test)]
        inspect::column(inspect::ColumnEvent::WriterInput {
            keys: picked.fields.iter().map(|(k, _)| k.clone()).collect(),
            rows: picked.rows,
        });
        picked
    }

    pub fn publish<'a>(
        &self,
        data: &mut Data<'a>,
        at: &Rc<[usize]>,
        output: Data<'a>,
        scope: Option<&mut Scope>,
    ) {
        // An assignment through an opaque parent returns that same parent.
        // Never replay the assignment through an alias a second time.
        let index = scope.and_then(|s| s.refresh(data));
        data.commit_fields(at, output, index, |key| self.writes.includes(key));
    }
}

pub(super) fn link(functions: &mut [Function]) {
    let mut called = vec![false; functions.len()];
    let mut demanded = vec![false; functions.len()];
    for op in functions.iter().flat_map(|fun| &fun.code) {
        match &op.step.op {
            Op::Call(id) => called[*id] = true,
            Op::Demand(ids) => {
                for &id in ids {
                    demanded[id] = true;
                }
            }
            _ => {}
        }
        for need in &op.step.needs {
            for &id in &need.targets {
                demanded[id] = true;
            }
        }
    }
    if !called.contains(&true) && !demanded.contains(&true) {
        return;
    }
    let mut signatures: Vec<Option<Signature>> = (0..functions.len()).map(|_| None).collect();
    let mut writers = vec![None; functions.len()];
    // Unresolved cycles retain the whole argument. This pass only describes
    // data movement. Runtime depth checks and writer visits still break cycles.
    loop {
        let mut changed = false;
        for (id, fun) in functions.iter_mut().enumerate().rev() {
            if called[id]
                && signatures[id].is_none()
                && fun.code.iter().all(
                    |op| !matches!(op.step.op, Op::Call(target) if signatures[target].is_none()),
                )
            {
                // The local users determine which inherited child fields
                // escape. Propagate those actual operands to the next caller.
                Call::sites(fun, &signatures);
                signatures[id] = Some(Signature::describe(fun, &signatures));
                changed = true;
            }
            if demanded[id] && writers[id].is_none() {
                if let Some(writer) = Writer::function(fun, &writers) {
                    writers[id] = Some(Arc::new(writer));
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    for (id, fun) in functions.iter_mut().enumerate() {
        // An entry can own many independent conditional consumers without
        // ever being demanded by another function. Prove its layout too.
        fun.writer = writers[id].clone().or_else(|| {
            if demanded[id]
                || !fun
                    .code
                    .iter()
                    .any(|op| !op.step.needs.is_empty() || matches!(op.step.op, Op::Demand(_)))
            {
                return None;
            }
            Writer::function(fun, &writers).map(Arc::new)
        });
        if signatures[id].is_none() {
            Call::sites(fun, &signatures);
        }
        for op in &mut fun.code {
            let step = &op.step;
            if step.src.direct() == Some(step.dst)
                && (!step.needs.is_empty()
                    || matches!(step.op, Op::Demand(_))
                    || step.gate.is_some())
            {
                op.step.writer = Writer::instruction(op, &writers).map(Arc::new);
            }
        }
    }
}
