//! Instruction guarantees. Lane establishes what an expression can see
//! and change. Linking combines that with publication, observation and
//! transitive receiver effects. Actual input aliases remain a runtime fact.
use super::*;
use zen_types::path::DotPath;

// First-hit routing assigns at most one arm to a row. A repeated arm
// can still expose the same row to several consumers. An unguarded edge
// overlaps every arm and must share the same identity analysis.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Fanout {
    #[default]
    Shared,
    PerArm,
    Exclusive,
}

impl Fanout {
    pub fn arm(self, arm: Option<usize>) -> Option<usize> {
        match self {
            Self::Shared => None,
            Self::PerArm | Self::Exclusive => arm,
        }
    }
}

impl Action {
    pub(super) fn fanout(&self, arms: impl Iterator<Item = Option<usize>>) -> Fanout {
        if self.map.is_some() || !matches!(&self.op, Op::Choose(c) if c.first && c.output.is_none())
        {
            return Fanout::Shared;
        }
        let mut seen = ahash::HashSet::default();
        let mut routing = Fanout::Exclusive;
        for arm in arms {
            let Some(arm) = arm else {
                return Fanout::Shared;
            };
            if !seen.insert(arm) {
                routing = Fanout::PerArm;
            }
        }
        routing
    }
}

impl<C> Op<C> {
    // A choice without a destination routes edges. A value-producing
    // choice defines a single version after its selected value has run.
    pub(super) fn columns_written(&self) -> &[Key] {
        match self {
            Self::Compute(c) => &c.outputs,
            Self::Choose(c) => c.output.as_slice(),
            _ => &[],
        }
    }

    // Preserve declaration order and mark the programs whose result can
    // escape. A header, assertion or predicate can still draw or mutate.
    // Visitors borrow the original operands, even for a large shared table.
    pub(crate) fn expressions<'e>(&'e self, mut visit: impl FnMut(&'e Expression, bool)) {
        match self {
            Self::Compute(c) => visit(&c.program, true),
            Self::Assert(a) => {
                for p in a.tests.iter().flatten() {
                    visit(p, false);
                }
            }
            Self::Choose(c) => {
                for test in &c.tests {
                    if let Test::Expr(p) = test {
                        visit(p, false);
                    }
                }
                for p in c.values.iter().flatten() {
                    visit(p, true);
                }
            }
            Self::Lookup(table) => {
                for cell in table
                    .inputs()
                    .iter()
                    .chain(table.rules.iter().flat_map(|r| &r.tests))
                    .flatten()
                {
                    if let Some(p) = &cell.program {
                        visit(p, false);
                    }
                }
                for cell in table.rules.iter().flat_map(|r| &r.values).flatten() {
                    if let Some(p) = &cell.program {
                        visit(p, true);
                    }
                }
            }
            _ => {}
        }
    }

    pub(super) fn shared(&self) -> bool {
        let mut shared = false;
        self.expressions(|p, _| shared |= p.shared());
        shared
    }
}

impl<C> Action<C> {
    pub(crate) fn resolve_history(&mut self) {
        // A selector, predicate or table cell feeds another operation;
        // only an expression result can be a transparent root return.
        if matches!(self.history.selector, HistoryRead::ReturnedRoot) {
            self.history.selector = HistoryRead::Whole;
        }
        if matches!(self.history.body, HistoryRead::ReturnedRoot)
            && !matches!(self.op, Op::Compute(_))
        {
            self.history.body = HistoryRead::Whole;
        }
        // History analysis records root shape observations as an empty
        // field set. A proven field-only read cannot see the injected key.
        // Discharge this for the entire scope, never just one table cell.
        if matches!(&self.history.selector, HistoryRead::Fields(keys) if keys.is_empty())
            && matches!(&self.select, Some(Selector::Expr(p)) if p.record_fields_only())
        {
            self.history.selector = HistoryRead::None;
        }
        if matches!(&self.history.body, HistoryRead::Fields(keys) if keys.is_empty()) {
            let mut fields = false;
            let mut observes = false;
            self.op.expressions(|p, _| {
                fields |= p.record_fields_only();
                observes |= p.root() && !p.record_fields_only()
                    || p.reads().any(|key| self.history.body.injected(key));
            });
            if fields && !observes {
                self.history.body = HistoryRead::None;
            }
        }
        if self.history.selector.needed()
            && matches!(&self.select, Some(Selector::Expr(p)) if p.shared())
        {
            self.history.selector = HistoryRead::Whole;
        }
        if self.history.body.needed() && self.op.shared() {
            // An earlier table cell can write through an alias visible
            // at a later site. Both must bind the same complete snapshot.
            self.history.body = HistoryRead::Whole;
        }
    }
}

// A patch can retain a previous equal value, including the aliases of its
// visible siblings. Comparing a stripped copy instead could change which
// receiver wins. Prove absence on the actual parent AND item layouts.
struct Vacant {
    fields: Arc<[Key]>,
    site: layout::Site<bool>,
}

impl Vacant {
    fn new(fields: Arc<[Key]>) -> Self {
        Self {
            fields,
            site: Default::default(),
        }
    }

    fn admits(&self, data: &Data<'_>) -> bool {
        *self.site.bind(&data.fields, || {
            data.root().is_none()
                && data.fields.record_layout()
                && self
                    .fields
                    .iter()
                    .all(|key| data.fields.within(key).is_none())
        })
    }
}

// A root returned inside a graph result still has its full $nodes until
// the last caller. Propagate a second, public return convention only over
// single-source copies and terminal calls. Ordinary callers of the same
// function, validation, intermediate readers and traces use the full plan.
pub(super) struct RootReturn {
    pub dst: Slot,
    fields: Arc<[Key]>,
    patch: Option<(Vacant, Option<Vacant>)>,
    operand: plan::History,
}

impl RootReturn {
    pub fn derive(
        steps: &[LinkedStep],
        mut result: Slot,
        known: &[Option<effects::Effects>],
    ) -> Option<Box<Self>> {
        use plan::History;
        let mut prefix = steps;
        let terminal = loop {
            let (step, rest) = prefix.split_last()?;
            prefix = rest;
            let a = &step.action;
            if a.dst != result || a.gate.is_some() || a.history.selector.needed() {
                return None;
            }
            if !matches!(a.op, Op::Copy) {
                break step;
            }
            if a.select.is_some() || a.map.is_some() || a.publish != Publish::default() {
                return None;
            }
            result = match step.plan.input {
                plan::Input::Join(src, _) | plan::Input::Sink(src, ..) => src,
                _ => return None,
            };
        };
        let action = &terminal.action;
        if !action.history.body.whole()
            || prefix
                .iter()
                .any(|s| s.action.history.needed() || matches!(s.action.op, Op::Validate(_)))
            || action
                .map
                .as_ref()
                .is_some_and(|m| m.name.is_some() || m.singleton)
        {
            return None;
        }
        let (operand, fields): (_, Arc<[Key]>) = match &action.op {
            Op::Compute(c)
                if matches!(action.history.body, HistoryRead::ReturnedRoot)
                    && !c.outputs.is_empty()
                    && terminal.proof.detached_history =>
            {
                // Keep the injected key even on an irregular scope. This
                // shadows a user $nodes without converting a scalar to a record.
                (History::KeyOnly, Arc::from(c.outputs.as_slice()))
            }
            Op::Call(id) => {
                let child = known[id.0].as_ref()?.root_return.as_ref()?;
                // If the child may encounter its own collision, retain
                // inherited versions until that layout has been checked.
                let history = if child.retain() {
                    History::Inherit
                } else {
                    History::None
                };
                (history, child.fields.clone())
            }
            _ => return None,
        };
        let mapped = action.map.is_some();
        let published: Arc<[Key]> = match &action.publish.path {
            Some(path) => Arc::from([path.clone()]),
            None if mapped => Arc::from([]),
            None => fields.clone(),
        };
        let patch = if action.publish.mode == Write::Patch {
            let plain = |keys: &[Key]| !keys.is_empty() && keys.iter().all(|k| DotPath::plain(k));
            if !plain(&published) || mapped && !plain(&fields) {
                return None;
            }
            Some((
                Vacant::new(published.clone()),
                mapped.then(|| Vacant::new(fields)),
            ))
        } else {
            None
        };
        Some(Box::new(Self {
            dst: action.dst,
            fields: published,
            patch,
            operand,
        }))
    }

    pub fn retain(&self) -> bool {
        self.patch.is_some() || matches!(self.operand, plan::History::Inherit)
    }

    pub fn bind(
        &self,
        dst: Slot,
        parent: &Data<'_>,
        domain: Option<&Domain<'_>>,
    ) -> Option<&plan::History> {
        if self.dst != dst {
            return None;
        }
        if let Some((root, items)) = &self.patch {
            if !root.admits(parent)
                || items
                    .as_ref()
                    .is_some_and(|guard| domain.is_none_or(|domain| !guard.admits(&domain.items)))
            {
                return None;
            }
        }
        Some(&self.operand)
    }
}

// Eligibility for direct member stores. This never proves independence of
// the actual rows. Promotion still needs the dynamic shape and alias check.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Member {
    path: Key,
    name: Key,
    peers: Peers,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Peers {
    None,
    Fields,
    // Enhanced operand snapshots include the whole list as it existed
    // after earlier ordinals. A field-only Lane read cannot satisfy that.
    Observed,
}

// The promotion pass gets the selected receiver itself. A cached field
// number alone cannot authorize promotion on a different layout.
pub(super) struct MemberInput<'s, 'a> {
    pub slot: usize,
    pub source: &'s crate::compiled::leaf::Leaf<'a>,
    member: &'s Member,
}

impl<'a> MemberInput<'_, 'a> {
    pub fn path(&self) -> &Key {
        &self.member.path
    }

    pub fn proof(&self) -> Member {
        self.member.clone()
    }

    pub fn open(self, group: Option<&Rc<[usize]>>) -> Option<Domain<'a>> {
        let picked = group.map(|rows| self.source.borrow_rows(rows));
        let source = picked.as_ref().unwrap_or(self.source);
        if !source
            .base()
            .or_else(|| {
                (source.len() > 0)
                    .then(|| source.origin(0))
                    .flatten()
                    .map(|(base, _)| base)
            })
            .is_some_and(Domain::fields_only)
        {
            return None;
        }
        let target = MemberInput {
            slot: self.slot,
            source,
            member: self.member,
        };
        let (domain, invalid) = Domain::open_fields(
            source,
            true,
            domain::Inspection::new(None),
            false,
            Some(target),
        );
        (domain.independent() && invalid.is_empty()).then_some(domain)
    }
}

impl Member {
    fn derive(step: &Step, access: &mut effects::Access, columns: bool) -> Option<Self> {
        let a = &step.action;
        let map = a.map.as_ref()?;
        let name = map.name.as_deref()?;
        // A peer read uses the published collection, not the current
        // item's local name. Every site for that operand must consume
        // disjoint fields. Even one whole-item load, opaque result or
        // overlapping write requires the original ordered convention.
        let observes = |key: &str| {
            key.is_empty()
                || DotPath::within(name, key)
                || map.owner.as_ref().is_some_and(|(owner, _)| {
                    DotPath::tail(key, name).is_some_and(|p| DotPath::overlaps(owner, p))
                })
        };
        // In a root entity pool the item shadows the collection at
        // exactly the same name. A dotted read (also in a probe) is of
        // the current item. Whole-item reads still fail observes below.
        let local = |key: &str| map.path.as_ref() == name && DotPath::under(key, name);
        let mut peers = Peers::None;
        let mut visible = false;
        a.op.expressions(|p, escapes| {
            for (slot, key) in p.reads().enumerate() {
                visible |= observes(key);
                if !local(key) && DotPath::overlaps(&map.path, key) {
                    peers = Peers::Fields;
                    visible |= key != map.path.as_ref()
                        || escapes && !p.scalar()
                        || !p
                            .item_fields(slot)
                            .is_some_and(|fields| access.disjoint_items(map, fields));
                }
            }
        });
        for key in step.observation.operands().into_iter().flatten() {
            visible |= observes(key);
            if peers != Peers::None && key == &map.path {
                peers = Peers::Observed;
            } else {
                visible |= !local(key) && DotPath::overlaps(&map.path, key);
            }
        }
        if visible
            || !columns
            || peers != Peers::None && (!DotPath::plain(name) || DotPath::overlaps(name, &map.path))
            || !map.singleton
            || a.select.is_some()
            || !matches!(
                a.op,
                Op::Compute(_) | Op::Choose(_) | Op::Lookup(_) | Op::Assert(_)
            )
            || map.path.is_empty()
            || access.ordered
            || access.barrier
            || a.publish.mode != Write::Assign
            || access.items.is_empty()
            || !access.writes.first().is_some_and(|write| {
                DotPath::tail(&write.path, &map.path).is_some_and(DotPath::plain)
            })
            || access.items.iter().any(|write| {
                write.tree
                    || !DotPath::plain(&write.path)
                    || map
                        .owner
                        .as_ref()
                        .is_some_and(|(key, _)| key == &write.path)
            })
            || access.writes.iter().any(|write| {
                write.tree
                    || write.path != map.path
                        && !DotPath::tail(&write.path, &map.path).is_some_and(|key| {
                            // A collection publication is separate from a
                            // store. Every peer-visible store must belong
                            // to the named item we checked above.
                            DotPath::plain(key)
                                && (peers == Peers::None
                                    || access.items.iter().any(|w| w.path.as_ref() == key))
                        })
            })
        {
            access.ordered |= peers != Peers::None;
            return None;
        }
        Some(Self {
            path: map.path.clone(),
            name: map.name.as_ref().unwrap().clone(),
            peers,
        })
    }

    pub fn peers(&self) -> bool {
        self.peers != Peers::None
    }

    pub fn ordered(&self, enhanced: bool) -> bool {
        enhanced && self.peers == Peers::Observed
    }

    pub fn path(&self) -> &Key {
        &self.path
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn projectable(&self, parent: &Data<'_>) -> bool {
        DotPath::plain(self.name())
            && parent.root().is_none()
            && parent.nulls.is_none()
            && parent.tracking.is_none()
            && parent.fields.record_layout()
    }

    pub fn slot(&self, parent: &Data<'_>) -> Option<usize> {
        if self.peers() && !self.projectable(parent) {
            return None;
        }
        let slot = parent.fields.first_slot(&self.path)?;
        // Reads choose the last exact occurrence. Stores choose the
        // first one or write through an existing ancestor. Require the
        // two to address one and the same independent collection.
        (parent.fields.last_slot(&self.path) == Some(slot)
            && parent.fields.ancestor(&self.path, false).is_none())
        .then_some(slot)
    }

    pub fn bind<'s, 'a>(&'s self, parent: &'s Data<'a>) -> Option<MemberInput<'s, 'a>> {
        let slot = self.slot(parent)?;
        Some(MemberInput {
            slot,
            source: &parent.fields[slot].1,
            member: self,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Issue {
    Ordinary,
    Conditional,
    Candidate,
    Composable,
}

// A pass-through map folds each patch against the original item before
// collecting the list. When this very list replaces its source, comparing
// the two arrays again can only choose the previous representation on
// equality. Only a complete, unaliased collection can prove that redundant.
// Dynamic aliases and completeness are checked at the selected layout.
pub(super) enum Recollect {
    Replace(Key),
    // Both complete lists survive, with each unchanged receiver shared.
    Sibling {
        path: Key,
        // Nested outputs can still forward, but require item comparisons.
        flat: bool,
    },
}

impl Recollect {
    // A scalar publication can replace a field, but cannot export an item
    // handle or write through the list. Check the original computations too:
    // a layout collision can issue a fused patch as separate stages.
    pub fn consumer(op: &Instruction) -> bool {
        let scalar = |step: &LinkedStep| {
            step.proof.columns()
                && step.proof.repeatable
                && matches!(&step.action.op, Op::Compute(c)
                    if c.program.scalar() && !c.outputs.is_empty()
                        && c.outputs.iter().all(|key| DotPath::plain(key)))
        };
        op.step.action.gate.is_none()
            && op.step.retain.is_empty()
            && scalar(&op.step)
            && op.stages().iter().all(scalar)
    }

    pub fn derive(step: &LinkedStep, scalar_tail: bool) -> Option<Self> {
        let a = &step.action;
        let map = a.map.as_ref()?;
        let path = a.publish.path.as_ref()?;
        if a.publish.mode != Write::Patch
            || !DotPath::plain(path)
            || map.name.is_some()
            || map.singleton
            || step.access.ordered
            || !step.access.items.is_empty()
            || !step.access.writes.is_empty()
            || a.history.needed()
            || !a.needs.is_empty()
            || a.gate.is_some()
            || !step.expose.is_empty()
        {
            return None;
        }
        let source = match &a.select {
            Some(Selector::Path(program)) if map.path.is_empty() => program.path()?,
            // A default can supply an empty span, but never rewrites an
            // existing item. A literal projection creates new item shells.
            Some(Selector::List { path, fields, .. })
                if map.path.is_empty() && fields.is_empty() =>
            {
                path.as_ref()
            }
            None => map.path.as_ref(),
            _ => return None,
        };
        match &step.access.shells {
            effects::ItemShells::Replaced(_) if source == path.as_ref() => {
                Some(Self::Replace(path.clone()))
            }
            effects::ItemShells::Siblings(effects::Retention(input, _))
                if scalar_tail
                    && input.as_ref() == source
                    && input != path
                    && DotPath::plain(source) =>
            {
                let Op::Compute(compute) = &a.op else {
                    return None;
                };
                Some(Self::Sibling {
                    path: input.clone(),
                    flat: !compute.outputs.is_empty()
                        && compute.outputs.iter().all(|key| DotPath::plain(key)),
                })
            }
            _ => None,
        }
    }

    pub fn path(&self) -> &str {
        match self {
            Self::Replace(path) | Self::Sibling { path, .. } => path,
        }
    }
}

pub(super) struct Operation {
    issue: Issue,
    pub member: Option<Member>,
    pub repeatable: bool,
    // Lane snapshots every output that can observe the injected binding.
    // Whole history and root forwarding still require every output.
    pub detached_history: bool,
    // A subset of the caller can be bound even when ordered Lane execution
    // still needs a row scope. This excludes observation and the selector,
    // which live in different coordinates and are projected separately.
    pub projectable: bool,
}

impl Operation {
    pub fn derive(
        step: &Step,
        access: &mut effects::Access,
        callee: Option<&effects::Effects>,
    ) -> Self {
        let a = &step.action;
        let mut projectable = true;
        let mut columns = a.select.is_none()
            && a.publish.path.is_none()
            && !a.history.needed()
            && step.shared.is_empty();
        let mut timeless = true;
        let mut record = false;
        a.op.expressions(|p, _| {
            projectable &= p.projectable();
            columns &= p.columns().is_some();
            timeless &= p.repeatable();
            record |= p.record_roots();
        });
        // A member store can read the pinned clock. Combining programs or
        // moving them into a different register schedule requires more.
        let member = Member::derive(step, access, columns && a.needs.is_empty());
        // Region relocation currently rewires lexical reads only. Keep
        // Root paths (and chained snapshots) as register issues.
        let issue = if !columns || !timeless || a.remember.is_some() {
            Issue::Ordinary
        } else if !a.needs.is_empty() {
            if record {
                Issue::Ordinary
            } else {
                Issue::Conditional
            }
        } else if !record
            && matches!(a.op.columns_written(), [key] if !key.is_empty())
            && match &a.op {
                Op::Compute(_) => true,
                Op::Choose(c) => {
                    a.publish.mode == Write::Assign
                        && c.first
                        && !c.suppress
                        && c.invalid_values.is_empty()
                        && c.tests.len() == c.values.len()
                        && c.tests.iter().all(|t| !matches!(t, Test::Invalid(_)))
                }
                _ => false,
            }
            && a.publish.mode != Write::Replace
            && !a.terminal
            && (a.map.is_none() || member.as_ref().is_some_and(|m| !m.peers()))
            && a.src.direct().is_some()
        {
            Issue::Composable
        } else {
            Issue::Candidate
        };
        // Replay only deterministic work. In particular a pure selector
        // cannot make a nested writer, a clock, or a demand repeatable.
        // Publication, slot lifetime and actual receiver aliasing impose
        // additional constraints before a sibling may reuse this result.
        let repeatable = !a.history.needed()
            && a.needs.is_empty()
            && a.map.is_none()
            && match (&a.op, &a.select) {
                (Op::Copy | Op::Compute(_), None) => timeless,
                (Op::Call(_), None | Some(Selector::Path(_))) => {
                    callee.is_some_and(|c| c.repeatable && c.frozen)
                }
                _ => false,
            };
        Self {
            issue,
            member,
            projectable,
            repeatable,
            detached_history: match (&a.history.body, &a.op) {
                (read, Op::Compute(c)) if read.whole() => {
                    !c.program.mutable() && c.program.detached_outputs()
                }
                (HistoryRead::Fields(_) | HistoryRead::Sites(_), Op::Compute(c)) => {
                    !c.outputs.is_empty() && c.program.lane().snapshots_local("$nodes")
                }
                _ => false,
            },
        }
    }

    pub fn fusion(&self) -> bool {
        self.issue == Issue::Composable
    }

    pub fn columns(&self) -> bool {
        matches!(self.issue, Issue::Candidate | Issue::Composable)
    }
}

// A single first-hit choice may suspend between two register issues. A
// common dependency still runs *after* the predicate, never before it.
// Keep the original demand ordinal even for two groups naming one writer.
// Distinct groups must still visit in order on their own surviving rows.
#[derive(Clone)]
pub(super) enum Continuation {
    Common(Id),
    ByArm(Box<[Option<usize>]>),
}

impl Continuation {
    pub fn link(step: &LinkedStep) -> Option<Self> {
        let action = &step.action;
        let Op::Choose(choice) = &action.op else {
            return None;
        };
        let key = choice.output.as_ref()?;
        if step.proof.issue != Issue::Conditional
            || !choice.first
            || key.is_empty()
            || step.access.writes.iter().any(|w| w.tree || &w.path != key)
            || action.map.is_some()
            || action.gate.is_some()
            || !matches!(
                step.plan.input,
                plan::Input::Slot(_, plan::Ownership::Update)
            )
            || step.observation.full()
            || step.plan.publication != plan::Publication::Assign
        {
            return None;
        }
        let mut arms = vec![None; choice.tests.len()];
        for (group, need) in action.needs.iter().enumerate() {
            if need.targets.len() != 1 {
                return None;
            }
            for &condition in &need.any {
                let Condition::Hit(i) = condition else {
                    return None;
                };
                if arms.get_mut(i)?.replace(group).is_some() {
                    return None;
                }
            }
        }
        if action.needs.len() == 1
            && arms.iter().all(Option::is_some)
            && choice.tests.iter().any(|test| matches!(test, Test::Always))
        {
            return Some(Self::Common(action.needs[0].targets[0]));
        }
        Some(Self::ByArm(arms.into()))
    }
}

// A block can commit assignments and overwrite a register version. A
// branch can route masks, accept an empty object, or finish at a terminal.
// Both require the same proof for expression timing and receiver visibility.
#[derive(Clone, Copy)]
pub(super) enum Schedule {
    Generic,
    Linear,
    Members,
    Masked,
    Either,
    // The resolved body lives on the call binding. A straight body can
    // still contain overlapping stores that require its own allocator.
    Embedded { masked: bool },
}

impl Schedule {
    pub fn derive(step: &LinkedStep, receivers: &[Key]) -> Self {
        let a = &step.action;
        if !step.proof.columns() || a.gate.is_some() {
            return Self::Generic;
        }
        let independent = |key: &str| {
            !key.split('.').any(str::is_empty)
                && !receivers
                    .iter()
                    .any(|r| r.is_empty() || DotPath::overlaps(key, r))
        };
        // The member proof includes all predicates, escaping value
        // programs and enhanced operands. Never defer an assignment
        // across a visibility, visitation or item ordering boundary.
        if a.map.is_some() {
            let Some(member) = &step.proof.member else {
                return Self::Generic;
            };
            // Registers hold item-local versions until publication. A
            // peer read must see prior stores through the parent list.
            if member.peers() {
                return Self::Generic;
            }
            let fields = a.op.columns_written();
            return if !a.terminal
                && matches!(a.src, Source::Slot(slot) if slot == a.dst)
                && !step.observation.full()
                && step.fork.is_none()
                && !fields.is_empty()
                && independent(member.path())
                && DotPath::plain(member.name())
                && fields
                    .iter()
                    .all(|key| DotPath::tail(key, member.name()).is_some_and(DotPath::plain))
                && match &a.op {
                    Op::Compute(c) => fields.len() == c.program.lane().program().output_count(),
                    Op::Choose(c) => c.first,
                    _ => false,
                } {
                Self::Members
            } else {
                Self::Generic
            };
        }
        match &a.op {
            Op::Copy | Op::Fail(_) if a.publish.mode == Write::Replace => Self::Masked,
            Op::Choose(c) if c.output.is_none() && a.publish.mode == Write::Replace => Self::Masked,
            Op::Choose(c)
                if c.first
                    && !a.terminal
                    && a.publish.mode == Write::Assign
                    && a.src.direct().is_some()
                    && c.output.as_deref().is_some_and(independent) =>
            {
                Self::Linear
            }
            Op::Compute(c) if c.outputs.is_empty() => {
                if a.publish.mode != Write::Assign
                    && c.program
                        .lane()
                        .literal()
                        .is_some_and(|v| v.as_object().is_some_and(|o| o.borrow().is_empty()))
                {
                    Self::Masked
                } else {
                    Self::Generic
                }
            }
            Op::Compute(c) => {
                if c.outputs.len() != c.program.lane().program().output_count()
                    || c.outputs.iter().any(|key| !independent(key))
                {
                    return Self::Generic;
                }
                let linear = !a.terminal && a.src.direct().is_some();
                let masked = a.publish.mode != Write::Assign
                    && (c.outputs.len() == 1
                        || data::overlaps(c.outputs.iter().map(|k| k.as_ref()), true).is_empty());
                match (linear, masked) {
                    (true, true) => Self::Either,
                    (true, false) => Self::Linear,
                    (false, true) => Self::Masked,
                    (false, false) => Self::Generic,
                }
            }
            _ => Self::Generic,
        }
    }

    pub fn linear(self) -> bool {
        matches!(self, Self::Linear | Self::Either)
    }

    pub fn masked(self) -> bool {
        matches!(
            self,
            Self::Masked | Self::Either | Self::Embedded { masked: true }
        )
    }
}

// One entire child fits a synchronous register issue. No call, demand,
// condition or externally writable receiver is hidden inside the interval.
// Graphs can also have a leading input and a terminal plus a sole ending.
// These still have join, null deletion and observation semantics. Keep
// their original instructions outside the interval for the caller to use.
// This is never a proof of success: run every stage on its surviving rows
// and report faults at its original site, even for an unused return field.
#[derive(Clone, Copy, Debug)]
pub(super) struct RegisterCall {
    start: usize,
    end: usize,
    // Every stage severs the incoming record after its column reads. A
    // subsequent activation can take the resulting versions directly.
    replacing: bool,
}

// Borrow the original instructions. The caller cannot start a graph
// transition until the block guard has admitted this actual argument.
pub(super) struct RegisterIssue<'p, 'a> {
    pub entry: Option<&'p LinkedStep>,
    pub events: usize,
    pub block: registers::BoundBlock<'p, 'a, 'p>,
    pub ending: Option<(&'p LinkedStep, &'p LinkedStep)>,
}

// Only transfer-only graph edges may disappear. The physical instruction
// between them still consumes a real join (including scalar inputs), and
// its observable terminal precedes the null-removing sink.
struct Linear;

impl Linear {
    fn pass(step: &LinkedStep) -> bool {
        step.plan.publication == plan::Publication::Pass
            && step.action.gate.is_none()
            && step.expose.is_empty()
            && step.fork.is_none()
    }

    fn start(fun: &Function) -> Option<usize> {
        if !fun.effects.frozen || fun.flow.is_some() || !fun.receivers.is_empty() {
            return None;
        }
        let first = &fun.code.first()?.step;
        let (start, input) = if first.action.inherit
            && matches!(first.plan.input, plan::Input::Slot(Slot::INPUT, _))
            && !first.action.terminal
            && Self::pass(first)
        {
            (1, first.action.dst)
        } else {
            (0, Slot::INPUT)
        };
        (fun.code.get(start)?.step.action.src.direct() == Some(input)).then_some(start)
    }

    fn end(fun: &Function, end: usize) -> Option<()> {
        let last = &fun.code[end - 1].step;
        if last.fork.is_some() {
            return None;
        }
        let result = match &fun.code[end..] {
            [] => last.action.dst,
            [output, sink]
                if Self::pass(&output.step)
                    && output.step.action.terminal
                    && matches!(output.step.plan.input, plan::Input::Join(id, _) if id == last.action.dst)
                    && Self::pass(&sink.step)
                    && matches!(sink.step.plan.input, plan::Input::Sink(id, ..) if id == output.step.action.dst)
                    && sink.step.observation.site().is_none() =>
            {
                sink.step.action.dst
            }
            _ => return None,
        };
        (result == fun.result).then_some(())
    }
}

// A sole graph ending removes explicit top-level nulls and narrows
// insertion ranks to the surviving fields. After an unwrapped replacing
// call, a contiguous chain of transfers can only select those fields and
// rows. An opaque root still needs the actual merge at each boundary.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Ending {
    Merge,
    Forward,
}

impl Ending {
    fn sink(fun: &Function) -> Option<(Slot, &[Instruction])> {
        let (last, code) = fun.code.split_last()?;
        let sink = &last.step;
        let plan::Input::Sink(slot, plan::Ownership::Take, _) = sink.plan.input else {
            return None;
        };
        (fun.flow.is_none()
            && fun.receivers.is_empty()
            && sink.action.dst == fun.result
            && sink.retain.is_empty()
            && Linear::pass(sink))
        .then_some((slot, code))
    }

    pub fn forward(fun: &Function, functions: &[Function]) -> Option<plan::Input> {
        let (sink, code) = Self::sink(fun)?;
        let mut slot = sink;
        for op in code.iter().rev() {
            let step = &op.step;
            if step.action.dst != slot {
                return None;
            }
            if Linear::pass(step) && step.retain.is_empty() {
                slot = match step.plan.input {
                    plan::Input::Join(id, plan::Ownership::Take)
                    | plan::Input::Slot(id, plan::Ownership::Take) => id,
                    _ => return None,
                };
                continue;
            }
            let Op::Call(target) = step.action.op else {
                return None;
            };
            // A straight register composition may deliberately defer
            // the child's deletion to this very sink.
            if step.plan.publication != plan::Publication::Replace
                || step.action.publish.path.is_some()
                || step.plan.items != plan::Items::Rows
                || step.plan.input.inplace()
                || step.plan.save.is_some()
                || step.action.gate.is_some()
                || !step.action.needs.is_empty()
                || step.fork.is_some()
                || step.memo != plan::Memo::Once
                || Embedded::straight(step).is_some()
            {
                return None;
            }
            Self::sink(&functions[target.0])?;
            return Some(plan::Input::Sink(
                sink,
                plan::Ownership::Take,
                Self::Forward,
            ));
        }
        None
    }
}

// A single anonymous map or a direct relay into another such body.
// This is not a replay proof: maps are not repeatable. Each selection,
// child call and Lane issue still executes once at its original site.
#[derive(Clone, Copy)]
pub(super) struct MappedCall {
    entry: bool,
    join: bool,
    terminal: bool,
    relay: bool,
    pub nested_list: bool,
    activation: effects::Activation,
}

impl MappedCall {
    pub fn derive(fun: &Function) -> Option<Self> {
        let pc = Linear::start(fun)?;
        Linear::end(fun, pc + 1)?;
        let op = &fun.code[pc];
        let s = &op.step;
        if fun.effects.host
            || fun.effects.history
            || fun.effects.barrier
            || op.fusion.is_some()
            || s.action.gate.is_some()
            || s.action.terminal
            || s.action.inherit
            || s.action.history.needed()
            || !s.action.needs.is_empty()
            || s.plan.save.is_some()
            || !s.expose.is_empty()
            || !s.retain.is_empty()
            || s.memo != plan::Memo::Once
            || s.plan.publication != plan::Publication::Replace
            || !matches!(s.plan.protection, plan::Protection::Read)
            || !matches!(s.plan.waves, plan::Waves::Together)
            || !s.plan.input.direct().1.transfers()
        {
            return None;
        }
        let map = match s.plan.items {
            plan::Items::Collect(plan::ItemInput::Transfer) => true,
            plan::Items::Rows => false,
            _ => return None,
        };
        let mut activation = fun.effects.activation;
        let mut relay = false;
        match (&s.action.op, &s.binding) {
            (Op::Compute(_), _) if map => {}
            (Op::Call(_), bindings::Binding::Call(call))
                if call.access == bindings::Access::Borrowed
                    && (call.mapped.is_some() || map && call.registers.is_some()) =>
            {
                // Only an unconditional, whole-domain move has no work
                // between the linked argument and the returned columns.
                // Prove this for every observation variant. A selector,
                // prefix or enhanced operand still needs the ordinary issue.
                if let Some(child) = call.mapped {
                    relay = !map
                        && s.action.select.is_none()
                        && s.action.publish.path.is_none()
                        && s.observation.operands().is_none()
                        && s.access.selected_records.is_empty()
                        && [
                            call.as_ref(),
                            call.binding(true, false),
                            call.binding(true, true),
                        ]
                        .iter()
                        .all(|c| c.argument == bindings::Argument::Move);
                    if relay {
                        activation = child.activation;
                    } else if map {
                        activation = effects::Activation::default().include(child.activation);
                    }
                }
            }
            _ => return None,
        }
        Some(Self {
            entry: pc != 0,
            join: matches!(s.plan.input, plan::Input::Join(..)),
            terminal: pc + 1 < fun.code.len(),
            relay,
            // A mapped decision's consumer already reads the nested
            // decision return. Reuse that version via the owner offsets.
            // A scalar leaf or an inline expression can be encoded from
            // packed columns without first rebuilding each item record.
            nested_list: map
                && matches!(s.action.op, Op::Call(_))
                && s.observation.full()
                && s.action.map.as_ref().is_some_and(|m| !m.singleton)
                && s.action
                    .publish
                    .path
                    .as_deref()
                    .is_some_and(|path| DotPath::plain(path) && path != "$nodes"),
            activation,
        })
    }

    pub fn activation(self) -> effects::Activation {
        self.activation
    }

    pub fn relay(self) -> bool {
        self.relay
    }

    pub fn pc(self) -> usize {
        usize::from(self.entry)
    }

    pub fn joins(self) -> bool {
        self.join
    }

    pub fn ending(self, fun: &Function) -> Option<(&LinkedStep, &LinkedStep)> {
        self.terminal.then(|| {
            let pc = self.pc();
            (&fun.code[pc + 1].step, &fun.code[pc + 2].step)
        })
    }
}

impl RegisterCall {
    pub fn derive(fun: &Function) -> Option<Self> {
        if !fun.effects.repeatable {
            return None;
        }
        let start = Linear::start(fun)?;
        let end = start + fun.code[start].block.as_deref()?.issues.len();
        Linear::end(fun, end)?;
        // Retention belongs to the definition of the read operand. Both
        // allocators carry it into their own layout and store guards. A
        // repeated read alone does not keep the incoming scope alive.
        let replacing = fun.code[start..end].iter().all(|op| {
            op.step.plan.publication == plan::Publication::Replace
                && op.step.proof.projectable
                && op.step.fork.is_none()
        });
        Some(Self {
            start,
            end,
            replacing,
        })
    }

    pub fn start(self) -> usize {
        self.start
    }

    pub fn end(self) -> usize {
        self.end
    }

    pub fn bind<'p, 'a>(
        self,
        fun: &'p Function,
        input: &mut Data<'a>,
    ) -> Option<RegisterIssue<'p, 'a>> {
        let code = &fun.code[self.start()..self.end()];
        let block = registers::BoundBlock::bind(code, input, None, plan::Ownership::Take, None)?;
        Some(RegisterIssue {
            events: fun.scratch.events,
            entry: (self.start() != 0).then(|| &fun.code[0].step),
            block: block.call(),
            ending: (self.end() != fun.code.len())
                .then(|| (&fun.code[self.end()].step, &fun.code[self.end() + 1].step)),
        })
    }
}

// A read-only replacement can be scheduled in either a straight or
// masked caller. The caller must still check current depth, observation
// requirements and the live layout before executing the interval.
#[derive(Clone, Copy)]
pub(super) struct Embedded {
    pub target: Id,
    pub range: RegisterCall,
}

impl Embedded {
    pub fn caller(fun: &Function) -> bool {
        fun.flow.is_none()
            && fun.effects.frozen
            && !fun.effects.history
            && !fun.effects.host
            && fun.receivers.is_empty()
    }

    // A selector or list changes the coordinate system before the child.
    // It can still enter a replacing body with a single wave after the
    // selector, item groups and failure guards have run. Nothing here
    // licenses replay, including of the selector itself.
    pub fn selected(s: &LinkedStep) -> Option<Self> {
        let (Op::Call(target), bindings::Binding::Call(call)) = (&s.action.op, &s.binding) else {
            return None;
        };
        let range = call.registers.filter(|r| r.replacing)?;
        if s.plan.publication != plan::Publication::Replace
            || s.fork.is_some()
            || !s.expose.is_empty()
            || !s.retain.is_empty()
            || s.memo != plan::Memo::Once
            || !s.action.needs.is_empty()
            || s.action.remember.is_some()
            || s.action.gate.is_some()
            || s.action.terminal
            || s.action.inherit
            || s.action.history.needed()
            || !matches!(
                s.plan.items,
                plan::Items::Rows | plan::Items::Collect(plan::ItemInput::Transfer)
            )
            || !matches!(s.plan.waves, plan::Waves::Together)
            || !matches!(s.plan.protection, plan::Protection::Read)
            || call.access != bindings::Access::Borrowed
            || call.arguments.is_none()
        {
            return None;
        }
        Some(Self {
            target: *target,
            range,
        })
    }

    // A static path can be resolved before the first instruction and a
    // wrapper can be supplied at publication. The straight linker must
    // discharge both at the interval edges or match the two paths exactly.
    pub fn straight(s: &LinkedStep) -> Option<Self> {
        if !s.proof.repeatable || s.action.map.is_some() {
            return None;
        }
        let bindings::Binding::Call(call) = &s.binding else {
            return None;
        };
        call.selected
    }

    pub fn derive(s: &LinkedStep) -> Option<Self> {
        if s.action.publish.path.is_some() || s.action.select.is_some() {
            return None;
        }
        Self::straight(s)
    }

    pub fn stage(self, functions: &[Function], pc: usize) -> CallStage {
        debug_assert!((self.range.start()..self.range.end()).contains(&pc));
        let last = pc + 1 == self.range.end();
        CallStage {
            target: self.target,
            pc,
            first: pc == self.range.start(),
            last,
            ending: last && self.range.end() < functions[self.target.0].code.len(),
        }
    }
}

// These coordinates name the original child instructions even when
// consecutive scopes share an allocator or a predicate supplies the rows.
// Only a proven replacing body can construct one.
#[derive(Clone, Copy)]
pub(super) struct CallStage {
    target: Id,
    pc: usize,
    pub first: bool,
    pub last: bool,
    pub ending: bool,
}

impl CallStage {
    pub fn events(self, functions: &[Function]) -> usize {
        functions[self.target.0].scratch.events
    }

    pub fn instruction(self, functions: &[Function]) -> &Instruction {
        &functions[self.target.0].code[self.pc]
    }

    pub fn entry(self, functions: &[Function]) -> Option<&LinkedStep> {
        (self.first && self.pc != 0).then(|| &functions[self.target.0].code[0].step)
    }

    pub fn terminal(self, functions: &[Function]) -> Option<&LinkedStep> {
        self.ending
            .then(|| &functions[self.target.0].code[self.pc + 1].step)
    }

    pub fn operands(self, functions: &[Function]) -> bool {
        functions[self.target.0].effects.operands
    }
}

impl Instruction {
    pub(super) fn embedded(&self) -> Option<Embedded> {
        if !matches!(self.schedule, Schedule::Embedded { .. }) {
            return None;
        }
        let bindings::Binding::Call(call) = &self.step.binding else {
            unreachable!("embedded call without a binding")
        };
        call.selected
    }
}
