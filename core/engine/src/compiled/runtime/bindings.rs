//! Link call operands in caller coordinates. The selected fields keep their
//! original leaves, presence and insertion order. The child still executes its
//! ordinary instructions (including blocks, branches and nested calls).
use super::*;
use crate::compiled::leaf::Leaf;
use ahash::{HashMap, HashSet};
use zen_types::path::DotPath;

#[derive(Clone, Default)]
pub(super) struct Projection {
    pub(super) selected: layout::Site<layout::Slots>,
    paths: HashSet<Key>,
    parents: HashSet<Prefix>,
    // Only selectors introduce parent-only reads. Other ancestors can be
    // derived from the translated paths without expanding every suffix.
    selectors: Vec<Key>,
}

// Named item fields shadow the entire local name. Only the other
// operands belong to the parent domain. Keep diagnostic-only reads
// off the ordinary binding, including for a lazily demanded writer.
#[derive(Default)]
pub(super) struct MemberInputs {
    parents: Projection,
    enhanced: Option<Box<Projection>>,
}

impl MemberInputs {
    pub fn link(step: &Step, member: &proof::Member) -> Self {
        let mut inputs = Self::default();
        step.action.op.expressions(|p, _| {
            for key in p.reads() {
                inputs.read(member, key);
            }
        });
        inputs.observe(member, &step.observation);
        inputs
    }

    pub fn read(&mut self, member: &proof::Member, key: &str) {
        if !DotPath::under(key, member.name()) {
            self.parents.add(key);
        }
    }

    pub fn observe(&mut self, member: &proof::Member, observation: &Observation) {
        for key in observation.operands().into_iter().flatten() {
            if !DotPath::under(key, member.name()) && !self.parents.covers(key) {
                self.enhanced
                    .get_or_insert_with(|| Box::new(self.parents.clone()))
                    .add(key);
            }
        }
    }

    pub fn fields(&self, enhanced: bool) -> &Projection {
        self.enhanced
            .as_deref()
            .filter(|_| enhanced)
            .unwrap_or(&self.parents)
    }
}

impl Projection {
    pub(super) fn add(&mut self, key: &str) {
        if !self.paths.contains(key) {
            let key = Key::from(key);
            self.parents.extend(Prefix::ancestors(&key));
            self.paths.insert(key);
        }
    }

    fn selector(&mut self, key: Key) {
        if self.parents.insert(Prefix::whole(key.clone())) {
            self.parents.extend(Prefix::ancestors(&key));
            self.selectors.push(key);
        }
    }

    fn extend(&mut self, other: &Self) {
        self.paths.extend(other.paths.iter().cloned());
        for key in &other.selectors {
            if !self.parents.contains(key.as_ref()) {
                self.selectors.push(key.clone());
            }
        }
        self.parents.extend(other.parents.iter().cloned());
    }

    // Bind a record's reads under a static selector. An opaque scalar or
    // array can change Lane's receiver checks even for a zero-operand child.
    fn under(&mut self, path: &str, reads: &Self) {
        if path.is_empty() {
            self.extend(reads);
            return;
        }
        for key in &reads.paths {
            let key = prefix(path, key);
            self.parents.extend(Prefix::ancestors(&key));
            self.paths.insert(key);
        }
        for key in &reads.selectors {
            self.selector(prefix(path, key));
        }
        self.selector(Key::from(path));
    }

    // Translate a consumer's reads back through outputPath. A read at or
    // above the wrapper means that the complete return is visible.
    pub(super) fn relative(&self, path: Option<&str>) -> Option<Self> {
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
        // A path selector with no named child reads still needs to see a
        // scalar or array receiver. Keep that requirement across wrappers.
        for key in &self.selectors {
            if let Some(tail) = DotPath::tail(key, path) {
                fields.selector(Key::from(tail));
            }
        }
        Some(fields)
    }

    fn observe(&mut self, op: &Instruction) -> Option<()> {
        for source in op.sources() {
            self.observation(&source.observation)?;
        }
        Some(())
    }

    fn observation(&mut self, observation: &Observation) -> Option<()> {
        for key in observation.operands().into_iter().flatten() {
            if key.is_empty() {
                return None;
            }
            self.add(key);
        }
        Some(())
    }

    fn inputs(&mut self, action: &Action, proof: &proof::Operation) -> Option<()> {
        if !proof.projectable {
            return None;
        }
        action.op.expressions(|p, _| {
            for key in p.reads() {
                if !action.history.body.injected(key) {
                    self.add(key);
                }
            }
        });
        Some(())
    }

    // These are reads of the published version, in output coordinates.
    // A replacing calculation satisfies them locally. Copies, patches and
    // pass-through callees can instead owe them to the caller.
    fn snapshot(&mut self, step: &LinkedStep) {
        if let Some(plan::Save::Versions { fields, .. }) = &step.plan.save {
            self.extend(fields.inputs());
        }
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

    // Two selectors of the same inherited scope can share a field without
    // ever loading the enclosing object. Stabilize the shared subrecords
    // before the fork. A whole read or opaque selector keeps its old proof.
    fn narrow_fork(&self, records: &mut Box<[effects::Retention]>) {
        use effects::{Retention, Storage};
        let mut split = HashMap::<Key, Vec<Key>>::default();
        for Retention(key, kind) in records.iter() {
            if *kind == Storage::Shared && self.parents.contains(key.as_ref()) && !self.covers(key)
            {
                split.entry(key.clone()).or_default();
            }
        }
        if split.is_empty() {
            return;
        }
        for path in self.paths.iter().filter(|path| !self.below(path)) {
            for parent in Prefix::ancestors(path) {
                if let Some(fields) = split.get_mut(parent.as_ref()) {
                    fields.push(path.clone());
                }
            }
        }
        let mut projected = Vec::new();
        for record in records.iter() {
            if let Some(mut fields) = split
                .get_mut(&record.0)
                .filter(|f| record.1 == Storage::Shared && !f.is_empty())
                .map(std::mem::take)
            {
                fields.sort_unstable();
                projected.extend(
                    fields
                        .into_iter()
                        .map(|key| Retention(key, Storage::Shared)),
                );
            } else {
                projected.push(record.clone());
            }
        }
        *records = projected.into();
    }

    // A plain map key has neither a dot nor an empty segment. Lend the
    // projected name from the program, even for an opaque ancestor.
    pub(super) fn plain_name(&self, key: &str) -> Option<&str> {
        self.paths
            .get(key)
            .map(Key::as_ref)
            .or_else(|| self.parents.get(key).map(Prefix::as_ref))
    }

    fn positions(&self, data: &Data<'_>, writer: bool) -> layout::Bound<layout::Slots> {
        self.selected.bind(&data.fields, || {
            let fields = &data.fields;
            let width = self.paths.len() + self.parents.len() + 1;
            if width < fields.len() / 2 {
                // A narrow projection can collect just the requested
                // subtrees. Hand-built duplicate declarations require a
                // complete ordered selection including every occurrence.
                let mut slots = layout::Slots::new();
                let mut duplicate = false;
                for key in self
                    .paths
                    .iter()
                    .map(Key::as_ref)
                    .chain(self.parents.iter().map(Prefix::as_ref))
                    .chain(std::iter::once(""))
                {
                    if let Some(i) = fields.first_slot(key) {
                        if fields.last_slot(key) != Some(i) {
                            duplicate = true;
                            break;
                        }
                        slots.push(i);
                    }
                }
                if !duplicate {
                    for path in &self.paths {
                        slots.extend(fields.descendants(path));
                    }
                    slots.sort_unstable();
                    slots.dedup();
                    layout::count("projection positions bound", slots.len());
                    return slots;
                }
            }
            if writer {
                Census::domain("writer scanned fields", fields.len(), 0);
            } else {
                layout::count("projection fields scanned", fields.len());
            }
            fields
                .iter()
                .enumerate()
                .filter_map(|(slot, (key, _))| self.includes(key).then_some(slot))
                .collect()
        })
    }

    pub(super) fn slots(&self, data: &Data<'_>) -> layout::Bound<layout::Slots> {
        self.positions(data, false)
    }

    fn writer<'a>(&self, data: &Data<'a>, at: Option<&Rc<[usize]>>) -> Data<'a> {
        let slots = self.positions(data, true);
        data.selected_fields(at, &slots, |key| self.includes(key))
    }

    pub fn bind<'a>(&self, data: &Data<'a>, at: Option<&Rc<[usize]>>) -> Data<'a> {
        let slots = self.slots(data);
        data.selected_fields(at, &slots, |key| self.includes(key))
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

// A replacing relay may expose a child's input under a different name.
// Keep one edge per signature. Joining the paths here would duplicate a
// growing prefix in every intermediate function of a generated chain.
enum Inheritance {
    None,
    Input,
    Relay {
        target: Id,
        selector: Option<Key>,
        wrapper: Option<Key>,
        // When the entire return escapes, all reads below this first
        // selector are covered by the selector itself. No chain walk.
        selected: Option<Key>,
    },
}

impl Inheritance {
    fn relay(step: &LinkedStep, target: Id, child: &Signature) -> Option<Self> {
        // Exit proves a sole, frozen return. Only a static selection of
        // the inherited scope can translate demand in the other direction.
        step.action.src.direct()?;
        child.exit.as_ref()?;
        child.reads.as_ref()?;
        let selector = match &step.action.select {
            None => None,
            Some(Selector::Path(p)) => Some(Key::from(p.path().filter(|s| !s.is_empty())?)),
            _ => return None,
        };
        let wrapper = step.action.publish.path.clone();
        let selected = match &child.inherited {
            Self::None => return None,
            Self::Input if selector.is_none() && wrapper.is_none() => return None,
            Self::Input => selector.clone(),
            Self::Relay { selected, .. } => selector.clone().or_else(|| selected.clone()),
        };
        Some(Self::Relay {
            target,
            selector,
            wrapper,
            selected,
        })
    }
}

// None in reads requires the whole input, e.g. a dynamic scope, schema
// check, inherited history or opaque host. Inheritance is separate from
// those mandatory reads and depends on each caller's live return.
struct Signature {
    transitions: bool,
    registers: Option<proof::RegisterCall>,
    mapped: Option<proof::MappedCall>,
    exit: Option<Exit>,
    reads: Option<Projection>,
    inherited: Inheritance,
    result: Option<Vec<Key>>,
}

impl Signature {
    fn describe(
        function: &Function,
        known: &[Option<Self>],
        enhanced: bool,
        registers: Option<proof::RegisterCall>,
    ) -> Self {
        let exit = Exit::link(function, registers);
        let mut relay = None;
        let mut carries = vec![false; function.scratch.slots];
        carries[Slot::INPUT.0] = true;
        let mut shapes: Vec<Option<Vec<Key>>> = vec![None; function.scratch.slots];
        let mut reads = (!function.receivers.iter().any(|k| k.is_empty())).then(|| {
            let mut projection = Projection::default();
            for path in function.receivers.iter() {
                projection.add(path);
            }
            projection
        });
        for (pc, op) in function.code.iter().enumerate() {
            let step = &op.step;
            let mut input = false;
            step.action.src.reads(|s| input |= carries[s.0]);
            let child = match &step.action.op {
                Op::Call(id) => known[id.0].as_ref(),
                _ => None,
            };
            // An unwrapped pass-through call preserves field coordinates
            // even when this function does more work after the call.
            let inherited_call = function.effects.frozen
                && child.is_some_and(|c| matches!(c.inherited, Inheritance::Input))
                && step.action.publish.mode == Write::Replace
                && step.action.select.is_none()
                && step.action.map.is_none()
                && step.action.publish.path.is_none();
            if input {
                let alias = exit
                    .as_ref()
                    .and_then(|e| e.relay.as_ref())
                    .filter(|(at, _, _)| *at == pc)
                    .and_then(|(_, target, _)| Inheritance::relay(step, *target, child?));
                reads = reads.and_then(|mut fields| {
                    if let Some(Inheritance::Relay {
                        selector, wrapper, ..
                    }) = &alias
                    {
                        // Include mandatory reads up to the first selector.
                        // Reads below it are translated once at the user,
                        // after the full chain of input names is known.
                        if selector.is_none() {
                            fields.extend(child?.reads.as_ref()?);
                        }
                        if enhanced && step.observation.operands().is_some_and(|p| !p.is_empty()) {
                            let mut probes = Projection::default();
                            probes.observe(op)?;
                            let demand = probes.relative(wrapper.as_deref());
                            let required = child?.required(demand.as_ref(), known);
                            fields.extend(&Self::inputs(step, required.as_ref())?);
                        }
                        return Some(fields);
                    }
                    if enhanced {
                        fields.observe(op)?;
                    }
                    if let Binding::Call(call) = &step.binding {
                        let call = call.projection(enhanced);
                        if inherited_call && call.arguments.is_none() {
                            fields.extend(&Self::inputs(step, child?.reads.as_ref())?);
                        } else {
                            fields.extend(call.arguments.as_ref()?);
                        }
                    } else {
                        fields.extend(&Self::inputs(step, None)?);
                    }
                    if step.action.publish.mode == Write::Patch {
                        Self::patch_inputs(&mut fields, step, child, enhanced)?;
                    }
                    Some(fields)
                });
                if alias.is_some() {
                    relay = alias;
                }
            }
            let forward = matches!(&step.action.op, Op::Copy | Op::Demand(_))
                || matches!(&step.action.op, Op::Choose(c) if c.output.is_none());
            carries[step.action.dst.0] = input
                && (step.action.publish.mode != Write::Replace
                    || inherited_call
                    || forward && step.action.select.is_none() && step.action.map.is_none());
            if carries[step.action.dst.0] {
                if let Some(fields) = &mut reads {
                    fields.snapshot(step);
                }
            }
            let source = match &step.action.src {
                Source::Ending(edges) if edges.len() == 1 => Some(edges[0].slot),
                _ => step.action.src.direct(),
            };
            shapes[step.action.dst.0] = if step.action.publish.mode != Write::Replace {
                None
            } else if forward
                && step.action.select.is_none()
                && step.action.map.is_none()
                && step.action.publish.path.is_none()
            {
                source.and_then(|src| shapes[src.0].clone())
            } else {
                Self::outputs(step, child)
            };
        }
        Self {
            transitions: function.effects.transitions,
            registers,
            mapped: proof::MappedCall::derive(function),
            exit,
            reads,
            inherited: relay.unwrap_or(if carries[function.result.0] {
                Inheritance::Input
            } else {
                Inheritance::None
            }),
            result: shapes[function.result.0].take(),
        }
    }

    // A patch can recursively merge an existing object, even when no
    // expression mentions it. Keep just those roots and the other live
    // fields. An unwrapped, dynamic output can change any root.
    fn patch_inputs(
        fields: &mut Projection,
        step: &LinkedStep,
        child: Option<&Self>,
        enhanced: bool,
    ) -> Option<()> {
        if let Some(path) = step.action.publish.path.as_ref().filter(|p| !p.is_empty()) {
            fields.add(path.split('.').next()?);
        } else if let Some(outputs) = Self::outputs(step, child) {
            for key in outputs {
                if key.is_empty() {
                    return None;
                }
                fields.add(key.split('.').next()?);
            }
        } else {
            let Binding::Call(call) = &step.binding else {
                return None;
            };
            let visible = call.projection(enhanced).visible.as_ref()?;
            for key in visible.paths.iter().chain(&visible.selectors) {
                fields.add(key.split('.').next()?);
            }
        }
        Some(())
    }

    fn required<'s>(
        &'s self,
        requested: Option<&Projection>,
        known: &'s [Option<Self>],
    ) -> Option<Projection> {
        let mut fields = self.reads.clone()?;
        match &self.inherited {
            Inheritance::None => {}
            Inheritance::Input => fields.extend(requested?),
            Inheritance::Relay { selected, .. } if requested.is_none() => {
                fields.add(selected.as_deref()?);
            }
            Inheritance::Relay { .. } => {
                // Resolve once per finite caller demand. Neither the
                // signatures nor the candidate keys carry copied suffixes.
                fn append(path: &mut String, part: &str) {
                    if !part.is_empty() {
                        if !path.is_empty() {
                            path.push('.');
                        }
                        path.push_str(part);
                    }
                }
                let mut input = String::new();
                let mut output = String::new();
                let mut current = self;
                while let Inheritance::Relay {
                    target,
                    selector,
                    wrapper,
                    ..
                } = &current.inherited
                {
                    let child = known[target.0].as_ref()?;
                    if let Some(path) = wrapper {
                        append(&mut output, path);
                    }
                    if let Some(path) = selector {
                        append(&mut input, path);
                        let reads = child.reads.as_ref()?;
                        if !reads.paths.is_empty() || !reads.selectors.is_empty() {
                            fields.under(&input, reads);
                        }
                    }
                    current = child;
                }
                // A read at or above the wrapper takes the entire selected
                // value. The enclosing input can still have unrelated keys.
                let requested = requested?;
                if output.is_empty() {
                    fields.under(&input, requested);
                } else if let Some(relative) = requested.relative(Some(&output)) {
                    fields.under(&input, &relative);
                } else if !input.is_empty() {
                    fields.add(&input);
                } else {
                    return None;
                }
            }
        }
        Some(fields)
    }

    fn inputs(step: &LinkedStep, required: Option<&Projection>) -> Option<Projection> {
        if step.whole_history()
            || !step.action.needs.is_empty()
            || step
                .action
                .map
                .as_ref()
                .is_some_and(|map| map.name.is_some())
            || matches!(step.action.op, Op::Copy) && step.action.publish.path.is_some()
            || matches!(
                step.action.op,
                Op::Demand(_) | Op::Host(_) | Op::Validate(_)
            )
        {
            return None;
        }
        let mut fields = Projection::default();
        for path in &step.expose {
            fields.add(path);
        }
        if let Some(key) = &step.action.gate {
            fields.add(key);
        }
        match &step.action.select {
            Some(Selector::Expr(p)) => {
                if !p.projectable() {
                    return None;
                }
                for key in p.reads() {
                    if !step.action.history.selector.injected(key) {
                        fields.add(key);
                    }
                }
            }
            Some(Selector::List { path, .. }) => fields.add(path),
            Some(Selector::Path(p)) => {
                let path = p.path()?;
                // A selector can consume a saved version of this path.
                if !step.action.history.selector.injected(path) {
                    if let Some(reads) = required.filter(|_| step.action.map.is_none()) {
                        fields.under(path, reads);
                    } else {
                        fields.add(path);
                    }
                }
            }
            None => {
                if let Some(map) = &step.action.map {
                    fields.add(&map.path);
                } else if matches!(step.action.op, Op::Call(_)) {
                    fields.extend(required?);
                } else {
                    fields.inputs(&step.action, &step.proof)?;
                }
            }
        }
        (!fields.paths.contains("")).then_some(fields)
    }

    fn outputs(step: &LinkedStep, child: Option<&Self>) -> Option<Vec<Key>> {
        let keys = if step.action.map.is_some() {
            vec![Key::from("")]
        } else {
            match &step.action.op {
                Op::Compute(c) if !c.outputs.is_empty() => c.outputs.clone(),
                Op::Lookup(t) if t.mode == lookup::Mode::First => {
                    t.outputs().iter().map(|(key, _)| key.clone()).collect()
                }
                Op::Choose(c) => vec![c.output.clone()?],
                Op::Assert(a) => vec![a.output.clone()],
                Op::Call(_) => child?.result.clone()?,
                _ => return None,
            }
        };
        match &step.action.publish.path {
            Some(path) => Some(keys.iter().map(|k| prefix(path, k)).collect()),
            None => Some(keys),
        }
    }
}

// A sole return may pass through an output node and a silent graph
// ending. A chain of replacing calls can carry the caller's demand back
// through those copies, in each child's own coordinates. Neither multiple
// endings nor a patch may be treated as a rename.
struct Exit {
    ending: Option<usize>,
    relay: Option<(usize, Id, Option<Key>)>,
    exports: Option<registers::Exports>,
}

impl Exit {
    fn link(fun: &Function, registers: Option<proof::RegisterCall>) -> Option<Self> {
        if !fun.effects.frozen
            || fun.effects.host
            || fun.effects.history
            || fun.code.iter().any(|op| {
                let a = &op.step.action;
                op.step.whole_history() || matches!(a.op, Op::Validate(_))
            })
        {
            return None;
        }
        let exports = registers.and_then(|plan| {
            let code = &fun.code[plan.start()..plan.end()];
            code[0].block.as_deref()?.exports(code)
        });
        let mut exit = Self {
            ending: None,
            relay: None,
            exports,
        };
        if fun.flow.is_some() {
            // A routed result can still be projected at return, after
            // competing producers and order masks have been resolved.
            return Some(exit);
        }
        let mut source = fun.result;
        for (pc, op) in fun.code.iter().enumerate().rev() {
            let step = &op.step;
            let a = &step.action;
            if a.dst != source
                || step.fork.is_some()
                || a.gate.is_some()
                || a.map.is_some()
                || !step.expose.is_empty()
                || !a.needs.is_empty()
            {
                break;
            }
            if let Op::Call(target) = a.op {
                if a.publish.mode == Write::Replace
                    && step.memo == plan::Memo::Once
                    && !a.history.needed()
                    && a.remember.is_none()
                {
                    exit.relay = Some((pc, target, a.publish.path.clone()));
                }
                break;
            }
            if step.plan.publication != plan::Publication::Pass {
                break;
            }
            source = match step.plan.input {
                plan::Input::Sink(slot, plan::Ownership::Take, _) if pc + 1 == fun.code.len() => {
                    exit.ending = Some(pc);
                    slot
                }
                plan::Input::Join(slot, plan::Ownership::Take)
                | plan::Input::Slot(slot, plan::Ownership::Take) => slot,
                _ => break,
            };
        }
        Some(exit)
    }
}

// One immutable slice per caller. A child borrows the suffix at its relay
// instruction. No global state is changed when different parents ask for
// different projections of the same function.
pub(super) struct Return {
    pub fields: Arc<Projection>,
    pub exports: Option<registers::Exports>,
    pub ending: Option<usize>,
    pub relay: Option<usize>,
}

impl Return {
    fn link(mut target: Id, fields: Projection, signatures: &[Option<Signature>]) -> Box<[Self]> {
        let mut returns = Vec::new();
        let mut fields = Arc::new(fields);
        // Long generated chains with a prefix at every boundary must not
        // replicate a deep set of ancestors at every call site. Exhaustion
        // stops only the optional earlier narrowing. The current return
        // still applies the complete demand supplied by its caller.
        let mut remaining = 4096usize;
        while let Some(exit) = signatures[target.0].as_ref().and_then(|s| s.exit.as_ref()) {
            let next = exit.relay.as_ref().and_then(|(pc, child, prefix)| {
                let output = match prefix.as_deref().filter(|p| !p.is_empty()) {
                    Some(path) => {
                        remaining =
                            remaining.checked_sub(fields.parents.len() + fields.paths.len())?;
                        Arc::new(fields.relative(Some(path))?)
                    }
                    None => fields.clone(),
                };
                remaining = remaining.checked_sub(1)?;
                Some((*pc, *child, output))
            });
            returns.push(Self {
                exports: exit.exports.as_ref().map(|stores| stores.selected(&fields)),
                fields,
                ending: exit.ending,
                relay: next.as_ref().map(|(pc, _, _)| *pc),
            });
            let Some((_, child, output)) = next else {
                break;
            };
            target = child;
            fields = output;
        }
        returns.into_boxed_slice()
    }

    pub fn retain(&self, data: &mut Data<'_>) {
        let width = data.fields.len();
        data.retain_fields(&self.fields);
        Census::domain("call fields omitted", width - data.fields.len(), 0);
    }
}

// Item observations are in a separate domain from the list's own field.
// A single replacing consumer may need only these fields of the producer's
// records. Even when the projection is empty, ordinals and offsets survive.
struct ItemDemand {
    path: Key,
    fields: Projection,
}

impl ItemDemand {
    // The only use of this exact list must be an anonymous, replacing
    // map. A patch also reads the original items at publication. A named
    // map, singleton, gate or routed join can retain the original receiver.
    fn source(step: &LinkedStep, readers: &[usize]) -> Option<(Slot, Key)> {
        let a = &step.action;
        let slot = a.src.direct()?;
        if readers[slot.0] != 1 {
            return None;
        }
        let map = a.map.as_ref()?;
        let path = match &a.select {
            None => map.path.clone(),
            Some(Selector::Path(p)) => prefix(p.path()?, &map.path),
            Some(Selector::List { path, .. }) if map.path.is_empty() => path.clone(),
            _ => return None,
        };
        Some((slot, path))
    }

    // A literal list has a closed set of destination names. Even a
    // whole-scope child can see only the explicitly selected sources.
    fn literal(fields: &[(Key, Key)], items: Option<&Projection>) -> Projection {
        let mut input = Projection::default();
        for (dst, src) in fields {
            if items.is_none_or(|items| items.includes(dst)) {
                input.add(src);
            }
        }
        input
    }

    fn reads(
        action: &Action,
        proof: &proof::Operation,
        observation: Option<&Observation>,
    ) -> Option<Projection> {
        match &action.op {
            Op::Lookup(t) if t.mode == lookup::Mode::Ordered => return None,
            Op::Compute(_) | Op::Assert(_) | Op::Lookup(_) => {}
            Op::Choose(c) if c.output.is_some() => {}
            _ => return None,
        }
        let mut items = Projection::default();
        items.inputs(action, proof)?;
        if let Some(observation) = observation {
            items.observation(observation)?;
        }
        Some(items)
    }

    fn expression(step: &LinkedStep, enhanced: bool) -> Option<Projection> {
        if matches!(&step.action.op, Op::Lookup(t) if t.mode == lookup::Mode::Ordered) {
            return None;
        }
        let projected = Self::reads(
            &step.action,
            &step.proof,
            enhanced.then_some(&step.observation),
        );
        if let Some(Selector::List { fields, .. }) = &step.action.select {
            if !fields.is_empty() {
                return Some(Self::literal(fields, projected.as_ref()));
            }
        }
        projected
    }
}

// A literal map may introduce several names for one receiver. Resolve
// its sources in the original item layout, before renaming or retaining
// individual outputs. Only the first occurrence opens a physical read.
enum LiteralRead {
    Source(Key, effects::Storage),
    Alias(usize),
}

struct Literal {
    fields: Vec<(Key, LiteralRead)>,
    positions: layout::Site<layout::Reads>,
}

impl Literal {
    fn link(fields: &[(Key, Key)], visible: Option<&Projection>) -> Self {
        use effects::Storage;
        let mut first = HashMap::<&str, usize>::default();
        let mut outputs: Vec<(Key, LiteralRead)> = Vec::with_capacity(fields.len());
        for (dst, src) in fields {
            if visible.is_some_and(|d| !d.includes(dst)) {
                continue;
            }
            let read = if let Some(&slot) = first.get(src.as_ref()) {
                let LiteralRead::Source(_, storage) = &mut outputs[slot].1 else {
                    unreachable!("first read is a source")
                };
                *storage = Storage::Shared;
                LiteralRead::Alias(slot)
            } else {
                first.insert(src, outputs.len());
                LiteralRead::Source(src.clone(), Storage::Borrowed)
            };
            outputs.push((dst.clone(), read));
        }
        Self {
            fields: outputs,
            positions: Default::default(),
        }
    }

    fn bind<'a>(&self, input: &Data<'a>, owner: Option<&Rc<()>>) -> Data<'a> {
        let reads = self.positions.bind(&input.fields, || {
            layout::count("literal item slots bound", self.fields.len());
            self.fields
                .iter()
                .filter_map(|(_, read)| match read {
                    LiteralRead::Source(path, _) => Some(input.resolve(path)),
                    LiteralRead::Alias(_) => None,
                })
                .collect()
        });
        let mut reads = reads.iter();
        let mut fields: Vec<(Key, Leaf<'a>)> = Vec::with_capacity(self.fields.len());
        for (key, read) in &self.fields {
            let value = match read {
                LiteralRead::Source(path, storage) => {
                    let slot = reads.next().expect("linked literal field");
                    let value = input.selected_operand(path, slot, None);
                    storage.bind(value, owner).explicit()
                }
                LiteralRead::Alias(slot) => fields[*slot].1.clone(),
            };
            fields.push((key.clone(), value));
        }
        Data::from_fields(input.rows, fields)
    }
}

// Reads in item coordinates. A pass-through operation keeps every
// inherited field for publication, but only its readers need a common
// receiver with the body. A replacing child may omit dead names.
pub(super) struct ItemOperands {
    pub fields: Option<Projection>,
    literal: Option<Literal>,
    opening: Opening,
}

impl ItemOperands {
    fn link(action: &Action, fields: Option<Projection>, items: plan::Items) -> Self {
        // Only a read-only replacement can omit fields while opening the
        // source. Literal projections bind source names before the rename.
        let mut opening = if matches!(items, plan::Items::Collect(plan::ItemInput::Transfer))
            && (fields.is_some() || matches!(action.op, Op::Call(_)))
        {
            Opening::Items
        } else {
            Opening::All
        };
        let literal = match &action.select {
            Some(Selector::List { fields: names, .. }) if !names.is_empty() => {
                if matches!(opening, Opening::Items) {
                    opening = Opening::Source(ItemDemand::literal(names, fields.as_ref()));
                }
                let visible = if matches!(items, plan::Items::Patch { .. }) {
                    None
                } else {
                    fields.as_ref()
                };
                Some(Literal::link(names, visible))
            }
            _ => None,
        };
        Self {
            fields,
            literal,
            opening,
        }
    }

    pub fn opening(&self) -> Option<&Projection> {
        match &self.opening {
            Opening::Items => self.fields.as_ref(),
            Opening::Source(input) => Some(input),
            Opening::All => None,
        }
    }

    pub fn inline(
        step: &Step,
        access: &effects::Access,
        proof: &proof::Operation,
        items: plan::Items,
    ) -> Option<Box<Self>> {
        let a = &step.action;
        if !a.map.as_ref().is_some_and(|map| map.name.is_none()) || matches!(a.op, Op::Call(_)) {
            return None;
        }
        let fields = if access.items.is_empty() && a.needs.is_empty() && step.shared.is_empty() {
            ItemDemand::reads(a, proof, Some(&step.observation))
        } else {
            None
        };
        let operands = Self::link(a, fields, items);
        (operands.fields.is_some() || operands.literal.is_some()).then(|| Box::new(operands))
    }

    pub fn rename<'a>(&self, items: &mut Data<'a>, owner: Option<&Rc<()>>) {
        if let Some(literal) = &self.literal {
            *items = literal.bind(items, owner);
        }
    }
}

pub(super) enum Binding {
    None,
    Call(Box<Call>),
    Writer(WriterSelection, Box<Writer>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WriterSelection {
    Sparse,
    Selected,
}

// A projected argument can travel with the slot or be bound later from
// a wider parent. A patch must preserve the destination and its receivers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Argument {
    Move,
    // A static list selector is the only consumer of the parent.
    Select,
    Keep,
    Bind,
    Fork,
}

enum Opening {
    All,
    Items,
    Source(Projection),
}

enum Gather {
    Argument,
    Parent,
    Patch(Option<Projection>),
}

#[derive(Clone, Copy)]
pub(super) enum ArgumentView {
    Selected,
    Path,
}

// Assign responsibility for receiver isolation once. A mapped
// invocation can span several owners and ordinals. Its parent redirects
// aliases before opening items, never independently in each child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Access {
    Borrowed,
    Receiver,
    Mapped,
}

// A writable external input cannot enter a frame without its redirect
// boundary. Private inputs include already isolated mapped receivers.
pub(super) enum FrameInput<'a> {
    Borrowed(Data<'a>),
    Protected(Data<'a>, identity::Boundary<'a>),
    Private(Data<'a>),
}

impl<'a> FrameInput<'a> {
    pub fn writable(data: Data<'a>, boundary: Option<identity::Boundary<'a>>) -> Self {
        match boundary {
            Some(boundary) => Self::Protected(data, boundary),
            None => Self::Private(data),
        }
    }
}

// A sole graph ending builds a new result object. A patching register
// child can pass its named fields through that ending, but cannot lend
// the selected root itself. Keep the ordinary fork for opaque inputs,
// nested receivers, live aliases, or an existing output subtree.
struct RecordFork {
    source: Key,
    output: Key,
    flat: layout::Site<bool>,
}

impl RecordFork {
    fn link(step: &LinkedStep, child: &Signature, fields: &Projection) -> Option<Self> {
        let Some(Selector::Path(selector)) = &step.action.select else {
            return None;
        };
        let source = selector.path()?;
        let output = step.action.publish.path.as_ref()?;
        let root = step
            .retain
            .iter()
            .find(|r| r.0.as_ref() == source && r.1 == effects::Storage::Shared)?;
        child.registers?;
        child.exit.as_ref()?.ending?;
        child.reads.as_ref()?;
        (matches!(child.inherited, Inheritance::Input)
            && step.expose.is_empty()
            && !step.action.history.needed()
            && step.action.needs.is_empty()
            // Conservative result dependencies can retain members too.
            // The same scalar guard must cover every one of them.
            && step.retain.iter().all(|r| DotPath::within(&r.0, source))
            && fields.covers(source)
            && DotPath::plain(source)
            && DotPath::plain(output)
            && !source.starts_with('$')
            && !output.starts_with('$')
            && source != output.as_ref())
        .then(|| Self {
            source: root.0.clone(),
            output: output.clone(),
            flat: Default::default(),
        })
    }

    fn admits(&self, data: &Data<'_>, fields: &Projection) -> bool {
        if data.tracking.is_some() || data.order.is_some() || data.nulls.is_some() {
            return false;
        }
        let slots = fields.slots(data);
        *self.flat.bind(&data.fields, || {
            !slots.is_empty()
                && data.fields.within(&self.output).is_none()
                && slots.iter().all(|&i| {
                    let name = &data.fields[i].0;
                    DotPath::tail(name, &self.source)
                        .is_some_and(|key| DotPath::plain(key) && !key.starts_with('$'))
                        && data.fields.first_slot(name) == Some(i)
                })
        }) && slots.iter().all(|&i| {
            // A name hit proves neither the current scalar storage nor
            // the absence of a sparse or malformed member.
            let field = &data.fields[i].1;
            field.known_scalar()
                && (field.dense_values()
                    || (0..data.rows).all(|row| !field.null(row) && field.present_at(row)))
        })
    }
}

pub(super) struct Call {
    // Live writes can change a hidden alias after the source was frozen.
    // Only such activations retain a separate binding for graph observers.
    mutable: Option<Box<Call>>,
    // Present only when a projected observation is reachable. A transition
    // already has its own logical view and never requests this variant.
    enhanced: Option<Box<Call>>,
    pub registers: Option<proof::RegisterCall>,
    pub mapped: Option<proof::MappedCall>,
    pub inline: Option<Box<registers::Inline>>,
    pub selected: Option<proof::Embedded>,
    pub arguments: Option<Projection>,
    gather: Gather,
    pub argument: Argument,
    record: Option<Box<RecordFork>>,
    pub view: ArgumentView,
    pub selector: layout::Site<data::SelectedPath>,
    pub retained: bool,
    pub access: Access,
    pub items: ItemOperands,
    pub returns: HashMap<Key, Key>,
    pub prefixed: layout::Site<smallvec::SmallVec<[Key; 4]>>,
    pub visible: Option<Projection>,
    pub demand: Box<[Return]>,
    pub observed: bool,
    // Inherited items can be physically narrower than the visible list.
    // A complete nested decision can also lend its frozen list. Both
    // retain the exact child versions under the original owner offsets.
    pub collect_view: bool,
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

// A memo stores the child result before any caller's wrapper or patch.
// Its argument has to cover every inherited field. Projecting the actual
// return also needs the publication proof from every consuming call.
struct SharedReturns {
    requested: Option<Projection>,
    project: bool,
}

// A single edge and an inherited patch consume the successor's liveness.
// Keep the larger set in place across a long chain of narrow patches.
fn carry(left: &mut Option<Projection>, mut right: Option<Projection>) {
    if let (Some(a), Some(b)) = (left.as_mut(), right.as_mut()) {
        if a.paths.len() + a.parents.len() < b.paths.len() + b.parents.len() {
            std::mem::swap(a, b);
        }
    }
    merge(left, &right);
}

// A multi-reader publication needs a common source for escaping handles.
// A whole use (including a reconverging join) also needs the root identity.
// Finite users bind only their projected fields to the current layout.
pub(super) struct Fork {
    pub records: Box<[effects::Retention]>,
    pub fields: Option<Box<Projection>>,
}

impl Fork {
    pub fn whole(records: Box<[effects::Retention]>) -> Self {
        Self {
            records,
            fields: None,
        }
    }

    fn bind(&mut self, mut live: Option<Projection>, enhanced: bool, last: bool) {
        // Keep a single safe version for ordinary and enhanced readers.
        // A full transition already has a separate immutable snapshot.
        if enhanced {
            carry(&mut live, self.fields.take().map(|fields| *fields));
        }
        self.fields = live.map(|fields| {
            if last {
                fields.narrow_fork(&mut self.records);
            }
            Box::new(fields)
        });
    }
}

impl Call {
    pub fn borrow_record(&self, data: &Data<'_>) -> bool {
        let Some(record) = &self.record else {
            return false;
        };
        let borrowed = record.admits(data, self.arguments.as_ref().expect("linked record"));
        Census::domain(
            if borrowed {
                "call record borrowed"
            } else {
                "call record rejected"
            },
            data.rows,
            0,
        );
        borrowed
    }

    fn projection(&self, enhanced: bool) -> &Self {
        self.enhanced
            .as_deref()
            .filter(|_| enhanced)
            .unwrap_or(self)
    }

    pub fn binding(&self, trace: bool, enhanced: bool) -> &Self {
        let call = self.projection(trace && enhanced);
        call.mutable.as_deref().filter(|_| trace).unwrap_or(call)
    }

    pub fn frame<'a>(
        &self,
        input: Data<'a>,
        boundary: Option<&identity::Boundary<'a>>,
        select: impl FnOnce(&identity::Boundary<'a>) -> (identity::Boundary<'a>, identity::Redirects),
    ) -> (FrameInput<'a>, Option<identity::Redirects>) {
        match self.access {
            Access::Borrowed => (FrameInput::Borrowed(input), None),
            Access::Mapped => (FrameInput::Private(input), None),
            Access::Receiver => {
                let (boundary, log) = boundary.map(select).unzip();
                (FrameInput::writable(input, boundary), log)
            }
        }
    }

    // Date conversion changes only cell values. Field names, positions,
    // presence masks and the distinction between arrays and records cannot
    // change. A rejected wave must not normalize a second time.
    pub fn prepare(&self, argument: &mut Data<'_>, mapped: bool, dates: dates::Bound<'_>) {
        let n = argument.rows;
        Census::movement(
            if mapped {
                "child loop items"
            } else {
                "bound child"
            },
            n,
            0,
        );
        let fields = argument.fields.len();
        Census::movement("call argument fields", fields, 0);
        if Census::on() {
            let projected = if mapped {
                self.items.fields.as_ref()
            } else {
                self.arguments.as_ref()
            };
            if projected.is_none() || argument.root().is_some() {
                Census::movement("call full view", fields, 0);
            }
        }
        #[cfg(test)]
        inspect::column(inspect::ColumnEvent::CallInput {
            keys: argument.fields.iter().map(|(key, _)| key.clone()).collect(),
            rows: n,
        });
        dates.prepare(argument);
    }

    pub fn gather(&self) -> Option<&Projection> {
        match &self.gather {
            Gather::Argument => self.arguments.as_ref(),
            Gather::Patch(fields) => fields.as_ref(),
            Gather::Parent => None,
        }
    }

    pub fn opening(&self) -> Option<&Projection> {
        self.items.opening()
    }

    fn link(
        step: &LinkedStep,
        child: Option<&Signature>,
        known: &[Option<Signature>],
        requested: Option<&Projection>,
        visible: Option<Projection>,
        live: bool,
        targets: plan::Targets,
    ) -> Self {
        let a = &step.action;
        let required = child
            .filter(|_| match &a.map {
                Some(map) => map.name.is_none(),
                None => matches!(a.select, None | Some(Selector::Path(_))),
            })
            .and_then(|c| c.required(requested, known));
        let arguments = Signature::inputs(step, required.as_ref());
        let gather = match a.publish.mode {
            Write::Replace if !live => Gather::Argument,
            Write::Patch => Gather::Patch(None),
            _ => Gather::Parent,
        };
        let transfer = a.publish.mode == Write::Replace
            && a.select.is_none()
            && a.needs.is_empty()
            && a.map.as_ref().is_none_or(|m| m.name.is_none());
        let argument = match a.publish.mode {
            Write::Patch if a.map.is_none() => Argument::Fork,
            Write::Patch => Argument::Bind,
            _ if live && arguments.is_some() => Argument::Bind,
            _ if transfer => Argument::Move,
            Write::Replace
                if !live
                    && targets == plan::Targets::None
                    && child.is_some_and(|child| child.exit.is_some())
                    && step.plan.items == plan::Items::Collect(plan::ItemInput::Transfer)
                    && a.gate.is_none()
                    && !a.history.needed()
                    && step.retain.is_empty()
                    && step.expose.is_empty()
                    && matches!(step.plan.protection, plan::Protection::Read)
                    && matches!(a.select, Some(Selector::Path(_) | Selector::List { .. })) =>
            {
                Argument::Select
            }
            _ => Argument::Keep,
        };
        let view = if matches!(a.select, Some(Selector::Expr(_))) || a.history.selector.needed() {
            ArgumentView::Selected
        } else {
            ArgumentView::Path
        };
        let items = required.filter(|_| a.map.as_ref().is_some_and(|map| map.name.is_none()));
        let collect_view = child.is_some_and(|child| {
            items.is_some() && requested.is_some() && !matches!(child.inherited, Inheritance::None)
                || child.mapped.is_some_and(|body| body.nested_list)
                    && matches!(
                        step.plan.items,
                        plan::Items::Collect(plan::ItemInput::Transfer)
                    )
                    && a.map.as_ref().is_some_and(|map| !map.singleton)
                    && a.publish.mode == Write::Replace
        });
        let mut returns = HashMap::default();
        if let Some(path) = &step.action.publish.path {
            if step.action.map.is_some() {
                returns.insert(Key::from(""), path.clone());
            } else if let Some(output) = child.and_then(|child| child.result.as_ref()) {
                for key in output {
                    returns.insert(key.clone(), prefix(path, key));
                }
            }
        }
        Self {
            mutable: None,
            enhanced: None,
            registers: child.and_then(|c| c.registers),
            mapped: child.and_then(|c| c.mapped),
            inline: None,
            selected: None,
            arguments,
            gather,
            argument,
            record: None,
            view,
            selector: Default::default(),
            retained: !transfer || step.memo == plan::Memo::Save,
            access: match (targets, &a.map) {
                (plan::Targets::None, _) => Access::Borrowed,
                (_, Some(_)) => Access::Mapped,
                (_, None) => Access::Receiver,
            },
            items: ItemOperands::link(a, items, step.plan.items),
            returns,
            prefixed: Default::default(),
            visible,
            demand: Default::default(),
            observed: false,
            collect_view,
        }
    }
}

impl Function {
    // Walk uses in reverse. The same field liveness governs caller
    // arguments, memoized returns and the identity needs of sibling users.
    fn bind_inputs(
        &mut self,
        signatures: &[Option<Signature>],
        called: &[plan::Targets],
        enhanced: bool,
    ) {
        let frozen = self.effects.frozen && !self.effects.history && !self.effects.host;
        if !self.effects.calls && !(frozen && self.effects.project_inputs) {
            return;
        }
        let final_projection = enhanced || !self.effects.operands;
        let observes = self.effects.transitions;
        let mut live = vec![Some(Projection::default()); self.scratch.slots];
        live[self.result.0] = None;
        let mut shared = HashMap::<Slot, SharedReturns>::default();
        let mut lists = HashMap::<Slot, ItemDemand>::default();
        // Transferring a list into a mapped caller requires sole use.
        // Include the public result, memo dependencies and ending edges.
        let mut readers = Vec::new();
        if self.effects.calls {
            readers.resize(self.scratch.slots, 0usize);
            readers[self.result.0] = 1;
            for op in &self.code {
                op.step.action.src.reads(|slot| readers[slot.0] += 1);
                if let Some(slot) = op.step.memo.source() {
                    readers[slot.0] += 1;
                }
            }
        }
        for op in self.code.iter_mut().rev() {
            let mut visible =
                std::mem::replace(&mut live[op.step.action.dst.0], Some(Projection::default()));
            // Enhanced operands observe the published value, including
            // inherited fields not read by a subsequent expression.
            if enhanced {
                visible = visible.and_then(|mut fields| {
                    fields.observe(op)?;
                    Some(fields)
                });
            }
            let step = &mut op.step;
            let list = lists.remove(&step.action.dst);
            if let Some(fields) = &mut visible {
                fields.snapshot(step);
            }
            if step.whole_history()
                || step.action.gate.is_some()
                || step.action.publish.mode == Write::Assign
            {
                visible = None;
            }
            if let Some(fork) = &mut step.fork {
                // The fork itself still publishes its full version. Only
                // the identity work before its readers can be narrowed.
                // A raw memo value has users outside the slot read set.
                if frozen && step.memo != plan::Memo::Save {
                    fork.bind(visible.take(), enhanced, final_projection);
                } else {
                    visible = None;
                }
            }
            // When the source list is dead, only separately captured
            // items can still expose an old receiver. Whole, history and
            // enhanced reads contribute to the same liveness as forks.
            if frozen && final_projection {
                if let effects::ItemShells::Siblings(effects::Retention(path, _)) =
                    &step.access.shells
                {
                    if visible
                        .as_ref()
                        .is_some_and(|fields| !fields.includes(path))
                    {
                        step.access.shells = effects::ItemShells::Replaced(path.clone());
                    }
                }
            }
            let a = &step.action;
            let mut project = self.effects.calls
                && frozen
                && step.fork.is_none()
                && a.publish.mode == Write::Replace
                && a.gate.is_none()
                && !step.whole_history()
                && a.needs.is_empty();
            let map = project
                && a.remember.is_none()
                && !a.history.selector.needed()
                && a.map
                    .as_ref()
                    .is_some_and(|m| m.name.is_none() && !m.singleton)
                && step.access.items.is_empty()
                && step.expose.is_empty();
            let source = if map {
                ItemDemand::source(step, &readers)
            } else {
                None
            };
            let mut reads = if let Op::Call(target) = a.op {
                let child = signatures[target.0].as_ref();
                // Resolve demand in child coordinates *before* binding its
                // arguments. The list itself is live in the outer scope,
                // but its consumer can need just a few inherited fields.
                let mut requested = if a.map.is_none() {
                    visible
                        .as_ref()
                        .and_then(|fields| fields.relative(a.publish.path.as_deref()))
                } else if map && child.is_some_and(|c| c.exit.is_some()) {
                    list.filter(|d| d.path.as_ref() == a.publish.path.as_deref().unwrap_or(""))
                        .map(|d| d.fields)
                } else {
                    None
                };
                if let Some(slot) = step.memo.source() {
                    let uses = shared.entry(slot).or_insert_with(|| SharedReturns {
                        requested: Some(Projection::default()),
                        project: true,
                    });
                    merge(&mut uses.requested, &requested);
                    uses.project &= project;
                }
                if step.memo == plan::Memo::Save {
                    if let Some(uses) = shared.remove(&a.dst) {
                        merge(&mut requested, &uses.requested);
                        project &= uses.project;
                    }
                }
                let targets = called[target.0];
                let mut call = Call::link(
                    step,
                    child,
                    signatures,
                    requested.as_ref(),
                    visible.clone(),
                    false,
                    targets,
                );
                if frozen && call.argument == Argument::Fork {
                    call.record = child
                        .and_then(|child| RecordFork::link(step, child, call.arguments.as_ref()?))
                        .map(Box::new);
                }
                // An earlier producer sees the source names *after*
                // translating literals and adding this child's own reads.
                if let (Some((slot, path)), Some(fields)) = (source, call.opening()) {
                    lists.insert(
                        slot,
                        ItemDemand {
                            path,
                            fields: fields.clone(),
                        },
                    );
                }
                if project {
                    if let Some(fields) = requested {
                        call.demand = Return::link(target, fields, signatures);
                        call.observed = observes || self.effects.operands;
                    }
                }
                if observes && !self.carry_trace {
                    let projected = child.filter(|c| !c.transitions);
                    let mut mutable = Call::link(
                        step,
                        projected,
                        signatures,
                        None,
                        None,
                        step.observation.full(),
                        targets,
                    );
                    // A wider observation of a mutable caller does not alter
                    // the child's proof. Guard its actual full argument.
                    mutable.registers = call.registers;
                    mutable.mapped = call.mapped;
                    call.mutable = Some(Box::new(mutable));
                }
                let reads = call.arguments.clone();
                if enhanced {
                    let Binding::Call(plain) = &mut step.binding else {
                        unreachable!()
                    };
                    plain.enhanced = Some(Box::new(call));
                } else {
                    step.binding = Binding::Call(Box::new(call));
                }
                reads
            } else {
                if let Some((slot, path)) = source {
                    if let Some(fields) = ItemDemand::expression(step, enhanced) {
                        lists.insert(slot, ItemDemand { path, fields });
                    }
                } else if project
                    && a.map.is_none()
                    && step.expose.is_empty()
                    && (step.plan.publication == plan::Publication::Pass
                        || !enhanced
                            && step.plan.publication == plan::Publication::PassUnlessEnhanced)
                {
                    if let (Some(slot), Some(demand)) = (a.src.direct(), list) {
                        if readers[slot.0] == 1 {
                            lists.insert(slot, demand);
                        }
                    }
                }
                Signature::inputs(step, None)
            };
            if step.action.publish.mode != Write::Replace
                || matches!(step.action.op, Op::Copy)
                || matches!(&step.action.op, Op::Choose(c) if c.output.is_none())
            {
                carry(&mut reads, visible);
                if step.action.publish.mode == Write::Patch {
                    let child = match step.action.op {
                        Op::Call(target) => signatures[target.0].as_ref(),
                        _ => None,
                    };
                    reads = reads.and_then(|mut fields| {
                        Signature::patch_inputs(&mut fields, step, child, enhanced)?;
                        Some(fields)
                    });
                    if let Binding::Call(call) = &mut step.binding {
                        // This includes live caller fields as well as the
                        // child argument. A fully escaping parent is moved.
                        let call = if enhanced {
                            call.enhanced.as_mut().expect("enhanced projection")
                        } else {
                            call
                        };
                        call.gather = Gather::Patch(reads.clone());
                    }
                }
            }
            // An arm is a single source plus a selection. A competing
            // join or ending can observe the original root and null keys.
            match step.plan.input {
                plan::Input::Slot(src, _)
                | plan::Input::Join(src, _)
                | plan::Input::Arm(src, _, _) => {
                    carry(&mut live[src.0], reads);
                }
                _ => step.action.src.reads(|slot| live[slot.0] = None),
            }
        }
    }
}

// A conditional writer borrows its caller's field environment and visitation
// bits. Include its existing destinations (partial writes, gates, aliases)
// and the transitive read/write set of every possible demanded predecessor.
#[derive(Clone, Default)]
pub(super) struct Writer {
    admission: layout::Site<bool>,
    positions: [layout::Site<Seed>; 2],
    arguments: Projection,
    // Only an operand outside the execution fields needs a wider binding.
    // Its presence must not widen an ordinary writer or its local kernel.
    observed: Option<Box<Projection>>,
    writes: Projection,
    // A writer can also publish through a bound receiver. It owns the
    // selected instances of that receiver, even when its explicit result
    // is a different field. Plain writers share their store projection.
    returns: Option<Box<ReceiverReturns>>,
    full_trace: bool,
    // A consumer needs its own operands after demand. Its dependencies'
    // intermediate columns are visible to its caller, not to its kernel.
    local: Option<Projection>,
    layout: Layout,
    // The instruction carries its dispatch. Only a complete one-issue
    // function may reuse the caller's activation on a dense demand.
    continuation: Option<proof::Continuation>,
    pub entry_plan: WriterEntry,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum WriterEntry {
    #[default]
    Frame,
    Registers,
    Resume,
}

// Positions in the caller can differ from the writer's compact arguments.
// Bind suffixes against the live return layout, after any nested demand.
#[derive(Clone)]
struct ReceiverReturns {
    fields: Projection,
    records: layout::Site<Vec<data::ReceiverFields>>,
}

// A leaf may transfer only a compatible subset. A nested writer carries
// its dependencies' fields. Indexing also requires a fixed, disjoint layout.
#[derive(Clone, Copy, Default)]
enum Layout {
    #[default]
    Leaf,
    ReshapedLeaf,
    Shared,
    Indexed,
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
struct Seed {
    reject: bool,
    slots: HashMap<Key, usize>,
}

pub(super) struct Index {
    width: usize,
    prefix: layout::Prefix,
    seed: layout::Bound<Seed>,
    added: HashMap<Key, usize>,
}

// Issued by the checked writer prefix only. The ordinary replacement
// API always resolves an ancestor before considering a direct slot.
pub(super) struct Destination {
    key: Key,
    slot: Option<usize>,
}

impl Destination {
    pub fn parts(self) -> (Key, Option<usize>) {
        (self.key, self.slot)
    }
}

impl Index {
    pub fn slot(&self, key: &str) -> Option<usize> {
        self.added
            .get(key)
            .or_else(|| self.seed.slots.get(key))
            .copied()
    }

    pub fn bind_field<'a>(&self, data: &Data<'a>, key: &str) -> Leaf<'a> {
        self.slot(key).map_or_else(
            || data::absent(data.rows),
            |slot| data.fields[slot].1.clone(),
        )
    }

    // The prefix proof includes every retained input, including ones not
    // yet written. A missing slot cannot hide a structural receiver.
    pub fn retain(&self, data: &mut Data<'_>, step: &LinkedStep, owner: Option<&Rc<()>>) {
        for effects::Retention(key, kind) in &step.retain {
            if let Some(slot) = self.slot(key) {
                data.retain_slot(slot, *kind, owner);
            }
        }
    }

    pub fn store<'a>(&mut self, data: &mut Data<'a>, key: Key, value: Leaf<'a>) {
        debug_assert_eq!(self.width, data.fields.len());
        // An append both resolves and installs a new physical position.
        // Avoid probing the growing suffix twice on each first definition.
        use std::collections::hash_map::Entry;
        let slot = match self.added.entry(key.clone()) {
            Entry::Occupied(entry) => Some(*entry.get()),
            Entry::Vacant(entry) => {
                let slot = self.seed.slots.get(&key).copied();
                if slot.is_none() {
                    entry.insert(self.width);
                }
                slot
            }
        };
        debug_assert!(slot.is_none_or(|i| data.fields[i].0 == key));
        if slot.is_none() {
            self.width += 1;
            Census::domain("writer indexed fields", 1, 0);
        }
        Census::domain("writer direct stores", 1, 0);
        data.store(Destination { key, slot }, value);
        if slot.is_none() {
            self.prefix = data.fields.prefix();
        }
    }
}

impl Scope {
    pub fn indexed(&mut self, data: &Data<'_>) -> bool {
        if data.tracking.is_some()
            || data.nulls.is_some()
            || self
                .positions
                .as_ref()
                .is_some_and(|index| !index.prefix.matches(&data.fields, index.width))
        {
            layout::count("writer prefix rejected", 1);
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
            index.added.insert(key.clone(), i);
        }
        index.width = data.fields.len();
        if data.fields.len() != start {
            index.prefix = data.fields.prefix();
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
        let result = index.project(data, fields, at);
        if result.is_none() {
            self.invalidate();
        }
        result
    }
}

impl Index {
    pub fn project<'a>(
        &self,
        data: &Data<'a>,
        fields: &Projection,
        at: Option<&Rc<[usize]>>,
    ) -> Option<Data<'a>> {
        let at = at.filter(|rows| !data::identity(data.rows, rows));
        Census::domain("writer position probes", fields.paths.len(), 0);
        let mut slots = layout::Slots::with_capacity(fields.paths.len());
        for key in &fields.paths {
            if let Some(slot) = self.slot(key) {
                if data
                    .fields
                    .get(slot)
                    .is_none_or(|(actual, _)| actual != key)
                {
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
                        at.map_or_else(|| value.clone(), |rows| value.borrow_rows(rows)),
                    )
                })
                .collect(),
        ))
    }
}

impl Writer {
    // A rejected member group can still borrow its linked parent reads.
    // The collection is its only output. Hidden aliases stay in the
    // caller and participate in observation and private redirection.
    pub fn members(member: &proof::Member, inputs: &MemberInputs) -> Self {
        let mut writer = Self {
            layout: Layout::ReshapedLeaf,
            arguments: inputs.parents.clone(),
            ..Self::default()
        };
        writer.arguments.add(member.path());
        writer.writes.add(member.path());
        if let Some(enhanced) = &inputs.enhanced {
            writer.observations().extend(enhanced);
        }
        writer
    }

    fn fields(&self, enhanced: bool) -> &Projection {
        self.observed
            .as_deref()
            .filter(|_| enhanced)
            .unwrap_or(&self.arguments)
    }

    fn observations(&mut self) -> &mut Projection {
        self.observed
            .get_or_insert_with(|| Box::new(self.arguments.clone()))
    }

    fn results(&self) -> &Projection {
        self.returns.as_deref().map_or(&self.writes, |r| &r.fields)
    }

    fn receivers(&mut self) -> &mut Projection {
        let returns = self.returns.get_or_insert_with(|| {
            Box::new(ReceiverReturns {
                fields: self.writes.clone(),
                records: Default::default(),
            })
        });
        &mut returns.fields
    }

    fn include(&mut self, other: &Self) {
        if self.observed.is_some() || other.observed.is_some() {
            self.observations().extend(other.fields(true));
        }
        self.arguments.extend(&other.arguments);
        if self.returns.is_some() || other.returns.is_some() {
            self.receivers().extend(other.results());
        }
        self.writes.extend(&other.writes);
        self.full_trace |= other.full_trace;
        self.layout = match (self.layout, other.layout) {
            (Layout::Leaf, Layout::Leaf) => Layout::Leaf,
            (Layout::ReshapedLeaf, Layout::Leaf | Layout::ReshapedLeaf)
            | (Layout::Leaf, Layout::ReshapedLeaf) => Layout::ReshapedLeaf,
            (Layout::Shared | Layout::ReshapedLeaf, _)
            | (_, Layout::Shared | Layout::ReshapedLeaf) => Layout::Shared,
            _ => Layout::Indexed,
        };
    }

    fn finish(mut self) -> Self {
        let fields = self.fields(true);
        if matches!(self.layout, Layout::Indexed)
            && fields
                .paths
                .iter()
                .any(|key| fields.parents.contains(key.as_ref()))
        {
            self.layout = Layout::Shared;
        }
        self
    }

    fn step(step: &LinkedStep, known: &[Option<Arc<Self>>]) -> Option<Self> {
        // A call has its own argument and result bindings. A named
        // child can see the enclosing scope beyond the written collection.
        if matches!(step.action.op, Op::Call(_))
            || step.action.history.needed()
            || step.action.remember.is_some()
            || step.action.select.is_some()
            || step.action.publish.path.is_some()
            || step.action.terminal
            || step.fork.is_some()
        {
            return None;
        }
        let mut result = Self {
            layout: if step.action.map.is_some() || !step.expose.is_empty() {
                Layout::ReshapedLeaf
            } else {
                Layout::Leaf
            },
            ..Self::default()
        };
        if let Some(gate) = &step.action.gate {
            if gate.is_empty() {
                return None;
            }
            result.arguments.add(gate);
        }
        let add = |result: &mut Self, targets: &[Id]| -> Option<()> {
            for &target in targets {
                result.layout = match result.layout {
                    Layout::Leaf | Layout::Indexed => Layout::Indexed,
                    Layout::ReshapedLeaf | Layout::Shared => Layout::Shared,
                };
                result.include(known[target.0].as_deref()?);
            }
            Some(())
        };
        if let Op::Demand(ids) = &step.action.op {
            if !step.expose.is_empty() || step.action.map.is_some() {
                return None;
            }
            add(&mut result, ids)?;
            return Some(result);
        }
        if step.action.publish.mode != Write::Assign {
            return None;
        }
        match &step.action.op {
            _ if step.action.map.is_some() => {
                let map = step.action.map.as_ref()?;
                // A named writer commits its collection, not a new field
                // in the enclosing record for each item-local destination.
                // An injected owner or overlapping receiver may escape.
                if map.name.is_none()
                    || map.owner.is_some() && step.proof.member.is_none()
                    || map.path.is_empty()
                    || (step.access.ordered || !step.expose.is_empty()) && map.path.contains('.')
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
                for (k, _) in t.outputs() {
                    if !k.is_empty() {
                        result.writes.add(k);
                    }
                }
            }
            _ => return None,
        }
        if let plan::Operands::Members(inputs) = &step.plan.operands {
            // The current item and its observed fields are supplied by
            // the collection, not by a like-named field of the caller.
            result.arguments.extend(inputs.fields(false));
        } else {
            result.arguments.inputs(&step.action, &step.proof)?;
        }
        result.arguments.extend(&result.writes);
        // A forwarded subrecord can be observable under its original
        // name in another writer, even if there is no in-program write.
        // Unchanged scalar versions need no commit or layout change.
        for key in step.expose.iter().chain(step.retain.iter().map(|r| &r.0)) {
            result.arguments.add(key);
            result.receivers().add(key);
        }
        if !step.action.needs.is_empty() && step.action.map.is_none() {
            result.local = Some(result.arguments.clone());
        }
        for need in &step.action.needs {
            add(&mut result, &need.targets)?;
        }
        (!result.arguments.paths.contains("")).then_some(result)
    }

    fn instruction(op: &Instruction, known: &[Option<Arc<Self>>]) -> Option<Self> {
        let mut result = Self::step(&op.step, known)?;
        if let plan::Operands::Members(inputs) = &op.step.plan.operands {
            result.full_trace |= op.sources().iter().any(|source| source.observation.full());
            if let Some(enhanced) = &inputs.enhanced {
                result.observations().extend(enhanced);
            }
            return Some(result.finish());
        }
        for source in op.sources() {
            result.full_trace |= source.observation.full();
            for key in source.observation.operands().into_iter().flatten() {
                if key.is_empty() {
                    result.full_trace = true;
                } else if !result.arguments.paths.contains(key) {
                    result.observations().add(key);
                }
            }
        }
        let mut result = result.finish();
        // Indexed proves that no predicate, arm, observation or transitive
        // assignment can address a physical ancestor. The only possible
        // mutations of this closure are exact replacements, whose old
        // leaves can still have live aliases. Preserve those via retain.
        if matches!(result.layout, Layout::Indexed)
            && !result.full_trace
            && op
                .step
                .action
                .needs
                .iter()
                .flat_map(|n| &n.targets)
                .all(|id| {
                    known[id.0]
                        .as_ref()
                        .is_some_and(|w| w.entry_plan != WriterEntry::Frame)
                })
        {
            result.continuation = proof::Continuation::link(&op.step);
        }
        Some(result)
    }

    fn function(fun: &Function, known: &[Option<Arc<Self>>]) -> Option<Self> {
        if fun.flow.is_some() {
            return None;
        }
        let mut result = Self {
            layout: if fun.receivers.is_empty() {
                Layout::Leaf
            } else {
                Layout::ReshapedLeaf
            },
            ..Self::default()
        };
        for path in fun.receivers.iter() {
            if path.is_empty() {
                return None;
            }
            result.arguments.add(path);
            result.receivers().add(path);
        }
        let mut slot = Slot::INPUT;
        for op in &fun.code {
            if op.step.action.src.direct() != Some(slot) {
                return None;
            }
            if op.step.action.dst != slot {
                result.layout = match result.layout {
                    Layout::Leaf | Layout::ReshapedLeaf => Layout::ReshapedLeaf,
                    Layout::Indexed | Layout::Shared => Layout::Shared,
                };
            }
            let instruction = Self::instruction(op, known)?;
            if fun.code.len() == 1
                && fun.receivers.is_empty()
                && slot == op.step.action.dst
                && !instruction.full_trace
                && !fun.effects.barrier
                && !fun.effects.history
                && !fun.effects.host
                && !fun.effects.calls
            {
                if instruction.continuation.is_some() {
                    result.entry_plan = WriterEntry::Resume;
                } else if matches!(instruction.layout, Layout::Leaf)
                    && matches!(
                        op.step.plan.input,
                        plan::Input::Slot(_, plan::Ownership::Update)
                    )
                    && op
                        .block
                        .as_ref()
                        .is_some_and(|block| block.members.is_none())
                {
                    result.entry_plan = WriterEntry::Registers;
                }
            }
            result.include(&instruction);
            slot = op.step.action.dst;
        }
        (slot == fun.result).then(|| result.finish())
    }

    // Bind the exact projection and observation requirements together.
    // A guarded prefix may already prove the structural part of admission.
    pub fn admit(
        &self,
        data: &Data<'_>,
        trace: bool,
        enhanced: bool,
        scope: Option<&mut Scope>,
    ) -> Option<Admitted<'_>> {
        let indexed = scope.is_some_and(|scope| scope.indexed(data));
        if trace && self.full_trace
            || !indexed
                && (data.nulls.is_some()
                    || data.tracking.is_some()
                    || !*self.admission.bind(&data.fields, || {
                        data.root().is_none()
                            && !self.writes.paths.iter().any(|path| data.fields.below(path))
                    }))
        {
            layout::count("writer layout rejected", 1);
            return None;
        }
        Some(Admitted {
            writer: self,
            fields: self.fields(enhanced),
            enhanced,
        })
    }

    // Validate the entire closure once. A physical ancestor would require
    // receiver insertion, and reading an ancestor could observe row order.
    // Unrelated input columns keep their original slots without index entries.
    fn index(&self, data: &Data<'_>, enhanced: bool) -> Option<Index> {
        if !matches!(self.layout, Layout::Indexed)
            || data.tracking.is_some()
            || data.nulls.is_some()
        {
            return None;
        }
        let fields = self.fields(enhanced);
        let variant = usize::from(enhanced && self.observed.is_some());
        let mut reused = true;
        let seed = self.positions[variant].bind(&data.fields, || {
            reused = false;
            let mut seed = Seed::default();
            let mut scanned = 0;
            for (slot, (key, _)) in data.fields.iter().enumerate() {
                scanned += 1;
                if fields.paths.contains(key) {
                    if seed.slots.insert(key.clone(), slot).is_some() {
                        seed.reject = true;
                        break;
                    }
                } else if key.is_empty()
                    || fields.parents.contains(key.as_ref())
                    || fields.below(key)
                {
                    seed.reject = true;
                    break;
                }
            }
            Census::domain("writer layout fields", scanned, 0);
            seed
        });
        if seed.reject {
            layout::count("writer index rejected", 1);
            return None;
        }
        if reused {
            Census::domain("writer layout reused", data.fields.len(), 0);
        }
        Census::domain("writer indexed fields", seed.slots.len(), 0);
        Some(Index {
            width: data.fields.len(),
            prefix: data.fields.prefix(),
            seed,
            added: HashMap::default(),
        })
    }

    pub fn entry(&self, data: &Data<'_>, trace: bool, enhanced: bool) -> Option<Scope> {
        if trace && self.full_trace {
            return None;
        }
        Some(Scope {
            entry: true,
            positions: Some(self.index(data, enhanced)?),
        })
    }

    pub fn has_local(&self) -> bool {
        self.local.is_some()
    }

    pub fn continuation(&self) -> Option<&proof::Continuation> {
        self.continuation.as_ref()
    }
}

#[derive(Clone, Copy)]
pub(super) struct Admitted<'p> {
    writer: &'p Writer,
    fields: &'p Projection,
    enhanced: bool,
}

impl Admitted<'_> {
    pub fn writes(&self) -> &Projection {
        self.writer.results()
    }

    pub fn shares(&self, data: &Data<'_>) -> bool {
        matches!(self.writer.layout, Layout::Shared | Layout::Indexed)
            || self.fields.slots(data).len() == data.fields.len()
    }

    pub fn scope(&self, data: &Data<'_>) -> Scope {
        Scope {
            entry: false,
            positions: self.writer.index(data, self.enhanced),
        }
    }

    pub fn local<'a>(&self, data: &Data<'a>, scope: Option<&mut Scope>) -> Data<'a> {
        let fields = self.writer.local.as_ref().expect("local writer operands");
        let projected = scope
            .and_then(|s| s.project(data, fields, None))
            .unwrap_or_else(|| fields.writer(data, None));
        Census::domain(
            "writer kernel fields",
            projected.fields.len(),
            size_of::<(Key, Leaf)>(),
        );
        projected
    }

    pub fn bind<'a>(
        &self,
        data: &Data<'a>,
        at: &Rc<[usize]>,
        scope: Option<&mut Scope>,
    ) -> Data<'a> {
        let fields = self.fields;
        let picked = scope
            .and_then(|s| s.project(data, fields, Some(at)))
            .unwrap_or_else(|| fields.writer(data, Some(at)));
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
        if let Some(returns) = self
            .writer
            .returns
            .as_deref()
            .filter(|_| !data::identity(data.rows, at))
        {
            let records = returns.records.bind(&data.fields, || {
                returns
                    .fields
                    .paths
                    .iter()
                    .filter_map(|key| data.receiver_fields(key))
                    .collect()
            });
            data.align_receivers(&records, &output);
        }
        let index = scope.and_then(|s| s.refresh(data));
        data.commit_fields(self, at, output, index);
    }
}

pub(super) fn link(functions: &mut [Function], dependencies: effects::Dependencies) {
    let effects::Dependencies {
        order,
        called,
        demanded,
    } = dependencies;
    let calls = called.contains(&true);
    // An enhanced operand is a separate reader of the published field.
    // Reuse ordinary signatures on unaffected edges, including all graph
    // transitions. Overwrite an affected signature only after every plain
    // caller has consumed it. Cyclic targets never acquire a signature.
    let mut signatures: Vec<Option<Signature>> = Vec::new();
    if calls || functions.iter().any(|fun| fun.effects.project_inputs) {
        let targets: Vec<_> = functions.iter().map(|f| f.demand_targets).collect();
        signatures.resize_with(functions.len(), || None);
        for enhanced in [false, true] {
            for &id in &order {
                let fun = &mut functions[id.0];
                if called[id.0] && (!enhanced || fun.effects.operands) {
                    fun.bind_inputs(&signatures, &targets, enhanced);
                    let registers = match &signatures[id.0] {
                        Some(plain) => plain.registers,
                        None => fun.link_register_entry(),
                    };
                    signatures[id.0] =
                        Some(Signature::describe(fun, &signatures, enhanced, registers));
                }
            }
            for (id, fun) in functions.iter_mut().enumerate() {
                if signatures[id].is_none() && (!enhanced || fun.effects.operands) {
                    fun.bind_inputs(&signatures, &targets, enhanced);
                }
            }
        }
    }
    // Any function can be the public entry. Reuse the bound child proof
    // where available, including its physical activation height. A root
    // with a writer, protected input or special history return keeps its
    // ordinary frame and cannot borrow this calling convention.
    for (id, fun) in functions.iter_mut().enumerate() {
        if !demanded[id]
            && matches!(fun.intake, plan::Intake::Read)
            && fun.effects.root_return.is_none()
        {
            fun.mapped_root = match signatures.get(id).and_then(Option::as_ref) {
                Some(signature) => signature.mapped,
                None => proof::MappedCall::derive(fun),
            };
        }
    }
    drop(signatures);
    if !calls && !demanded.contains(&true) {
        return;
    }
    let mut writers = vec![None; functions.len()];
    for id in order {
        if demanded[id.0] {
            writers[id.0] = Writer::function(&functions[id.0], &writers).map(Arc::new);
        }
    }
    for (id, fun) in functions.iter_mut().enumerate() {
        // An entry can own many independent conditional consumers without
        // ever being demanded by another function. Prove its layout too.
        fun.writer = writers[id].clone().or_else(|| {
            if demanded[id]
                || !fun.code.iter().any(|op| {
                    !op.step.action.needs.is_empty() || matches!(op.step.action.op, Op::Demand(_))
                })
            {
                return None;
            }
            Writer::function(fun, &writers).map(Arc::new)
        });
        for op in &mut fun.code {
            let step = &op.step;
            if step.action.src.direct() == Some(step.action.dst)
                && (!step.action.needs.is_empty()
                    || matches!(step.action.op, Op::Demand(_))
                    || step.action.gate.is_some())
            {
                if let Some(writer) = Writer::instruction(op, &writers) {
                    let activation = if step.action.gate.is_some()
                        || !step.action.needs.is_empty() && writer.local.is_none()
                    {
                        WriterSelection::Selected
                    } else {
                        WriterSelection::Sparse
                    };
                    op.step.binding = Binding::Writer(activation, Box::new(writer));
                }
            }
        }
    }
}

#[cfg(test)]
#[test]
fn a_writer_or_scatter_can_replace_a_primary_row_with_its_duplicate() {
    use crate::compiled::leaf::Records;

    let source = Leaf::Records(Rc::new(Records::new(
        2,
        vec![0, 1, 2],
        vec![3],
        vec![("v".into(), Leaf::nulls(2), Rc::from([3]))],
        None,
    )));
    let owner = Rc::new(());
    let twice = source.pick(&Rc::from([0, 0]));
    let held = twice.lane_rows(&owner, None);
    let second = held[1].as_array().unwrap();
    second.borrow_mut().clear();
    let at = Rc::<[usize]>::from([0]);
    let mut writer = Writer::default();
    writer.writes.add("items");
    for projected in [false, true] {
        let mut input = Data::one("items".into(), source.clone());
        let bound = writer.admit(&input, false, false, None).unwrap();
        let publish = |data: &mut Data<'static>, part: Data<'static>| {
            if projected {
                bound.publish(data, &at, part, None);
            } else {
                data.scatter(&at, part);
            }
        };
        let unchanged = input.borrow_rows(&at);
        publish(&mut input, unchanged);
        assert!(input.fields[0].1.same(&source));
        let replacement = Data::one("items".into(), twice.pick(&Rc::from([1])));
        publish(&mut input, replacement);
        let result = input.fields[0].1.lane_rows(&owner, Some(&[0]));
        assert!(Rc::ptr_eq(&result[0].as_array().unwrap(), &second));
        assert_eq!(held[0].as_array().unwrap().borrow().len(), 1);
    }
}

#[cfg(test)]
#[test]
fn injective_plain_list_pieces_own_their_shells_after_rejoin_or_write() {
    use crate::compiled::leaf::List;

    let source = List::leaf(Leaf::nulls(4099), Rc::from([0, 4096, 4099]), Rc::from([3]));
    let at = Rc::<[usize]>::from([1]);
    let first = source.pick(&Rc::from([0]));
    let piece = source.pick(&at);
    let joined = Leaf::stitched(vec![first, piece.clone()], Rc::from([(0, 0), (1, 0)]));
    let owner = Rc::new(());
    let raw = source.lane_rows(&owner, Some(&[1]))[1].as_array().unwrap();
    let held = piece.lane_rows(&owner, None)[0].as_array().unwrap();
    assert!(!Rc::ptr_eq(&raw, &held));
    held.borrow_mut().clear();
    let mut writer = Writer::default();
    writer.writes.add("items");
    for projected in [false, true] {
        let mut input = Data::one("items".into(), source.clone());
        let bound = writer.admit(&input, false, false, None).unwrap();
        let part = Data::one("items".into(), piece.clone());
        inspect::record_columns();
        if projected {
            bound.publish(&mut input, &at, part, None);
        } else {
            input.scatter(&at, part);
        }
        for output in [&input.fields[0].1, &joined] {
            let values = output.lane_rows(&owner, Some(&[1]));
            assert!(Rc::ptr_eq(&held, &values[1].as_array().unwrap()));
            assert!(Rc::ptr_eq(
                &held,
                &output.materialize(1).as_array().unwrap()
            ));
        }
        assert!(!inspect::columns().iter().any(|event| matches!(
            event,
            inspect::ColumnEvent::Domain("list items materialized" | "list dense cells", _)
        )));
        assert_eq!(raw.borrow().len(), 3);
        held.borrow_mut().push(Variable::Null);
    }
}
