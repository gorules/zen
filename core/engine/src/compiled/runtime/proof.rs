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
    pub(crate) fn expressions(&self, mut visit: impl FnMut(&Expression, bool)) {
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
                    .inputs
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
        // History analysis records root shape observations as an empty
        // field set. A proven field-only read cannot see the injected key.
        // Discharge this for the entire scope, never just one table cell.
        if matches!(&self.history.selector, HistoryRead::Fields(keys) if keys.is_empty())
            && matches!(&self.select, Some(Selector::Expr(p)) if p.record_roots())
        {
            self.history.selector = HistoryRead::None;
        }
        if matches!(&self.history.body, HistoryRead::Fields(keys) if keys.is_empty()) {
            let mut fields = false;
            let mut observes = false;
            self.op.expressions(|p, _| {
                fields |= p.record_roots();
                observes |= p.root() && !p.record_roots()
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

// Eligibility for direct member stores. This never proves independence of
// the actual rows. Promotion still needs the dynamic shape and alias check.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Member {
    path: Key,
    name: Key,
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
        let picked = group.map(|rows| self.source.pick(rows));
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
        (domain.independent() && invalid.is_empty() && domain.items.nulls.is_none())
            .then_some(domain)
    }
}

impl Member {
    fn derive(step: &Step, access: &effects::Access) -> Option<Self> {
        let a = &step.action;
        let map = a.map.as_ref()?;
        let name = map.name.as_deref()?;
        if !map.singleton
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
                        && !DotPath::tail(&write.path, &map.path).is_some_and(DotPath::plain)
            })
        {
            return None;
        }
        // This checks whole items and their parents, including a synthetic
        // owner read by a later cell or by enhanced observation.
        let observes = |key: &str| {
            key.is_empty()
                || DotPath::within(name, key)
                || DotPath::overlaps(&map.path, key)
                || map.owner.as_ref().is_some_and(|(owner, _)| {
                    DotPath::tail(key, name).is_some_and(|p| DotPath::overlaps(owner, p))
                })
        };
        let mut visible = step
            .observation
            .operands()
            .into_iter()
            .flatten()
            .any(|key| observes(key));
        a.op.expressions(|p, _| visible |= p.reads().any(observes));
        (!visible).then(|| Self {
            path: map.path.clone(),
            name: map.name.as_ref().unwrap().clone(),
        })
    }

    pub fn path(&self) -> &Key {
        &self.path
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn slot(&self, parent: &Data<'_>) -> Option<usize> {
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
    Candidate,
    Composable,
}

// A pass-through map folds each patch against the original item before
// collecting the list. When this very list replaces its source, comparing
// the two arrays again can only choose the previous representation on
// equality. Only a complete, unaliased collection can prove that redundant.
// Dynamic aliases and completeness are checked at the selected layout.
pub(super) struct Recollect(Key);

impl Recollect {
    pub fn derive(step: &LinkedStep) -> Option<Self> {
        let a = &step.action;
        let map = a.map.as_ref()?;
        let path = a.publish.path.as_ref()?;
        if a.publish.mode != Write::Patch
            || !matches!(step.access.shells, effects::ItemShells::Replaced(_))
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
        (source == path.as_ref()).then(|| Self(path.clone()))
    }

    pub fn path(&self) -> &str {
        &self.0
    }
}

pub(super) struct Operation {
    issue: Issue,
    pub member: Option<Member>,
    pub repeatable: bool,
    // A subset of the caller can be bound even when ordered Lane execution
    // still needs a row scope. This excludes observation and the selector,
    // which live in different coordinates and are projected separately.
    pub projectable: bool,
}

impl Operation {
    pub fn derive(
        step: &Step,
        access: &effects::Access,
        callee: Option<&effects::Effects>,
    ) -> Self {
        let a = &step.action;
        let mut projectable = true;
        let mut columns = a.select.is_none()
            && a.publish.path.is_none()
            && !a.history.needed()
            && a.needs.is_empty()
            && step.shared.is_empty();
        let mut timeless = true;
        a.op.expressions(|p, _| {
            projectable &= p.projectable();
            columns &= p.columns().is_some();
            timeless &= p.repeatable();
        });
        // A member store can read the pinned clock. Combining programs or
        // moving them into a different register schedule requires more.
        let member = if columns {
            Member::derive(step, access)
        } else {
            None
        };
        // Region relocation currently rewires lexical reads only. Keep
        // Root paths (and chained snapshots) as register issues.
        let issue = if !columns || !timeless || a.remember.is_some() {
            Issue::Ordinary
        } else if matches!(&a.op, Op::Compute(c) if c.outputs.len() == 1
            && !c.outputs[0].is_empty() && !c.program.record_roots())
            && a.publish.mode != Write::Replace
            && !a.terminal
            && (a.map.is_none() || member.is_some())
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
        }
    }

    pub fn fusion(&self) -> bool {
        self.issue == Issue::Composable
    }

    pub fn columns(&self) -> bool {
        self.issue != Issue::Ordinary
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
    pub block: registers::BoundBlock<'p, 'a, 'p>,
    pub ending: Option<(&'p LinkedStep, &'p LinkedStep)>,
}

impl RegisterCall {
    pub fn derive(fun: &Function) -> Option<Self> {
        if !fun.effects.frozen
            || !fun.effects.repeatable
            || fun.flow.is_some()
            || !fun.receivers.is_empty()
        {
            return None;
        }
        let pass = |step: &LinkedStep| {
            step.plan.publication == plan::Publication::Pass
                && step.action.gate.is_none()
                && step.expose.is_empty()
                && step.fork.is_none()
        };
        let first = &fun.code.first()?.step;
        let (start, input) = if first.action.inherit
            && matches!(first.plan.input, plan::Input::Slot(Slot::INPUT, _))
            && !first.action.terminal
            && pass(first)
        {
            (1, first.action.dst)
        } else {
            (0, Slot::INPUT)
        };
        let head = fun.code.get(start)?;
        let block = head.block.as_deref()?;
        if head.step.action.src.direct() != Some(input) {
            return None;
        }
        let end = start + block.issues.len();
        let last = &fun.code[end - 1].step;
        if last.fork.is_some() {
            return None;
        }
        let result = match &fun.code[end..] {
            [] => last.action.dst,
            [output, sink]
                if pass(&output.step)
                    && output.step.action.terminal
                    && matches!(output.step.plan.input, plan::Input::Join(id, _) if id == last.action.dst)
                    && pass(&sink.step)
                    && matches!(sink.step.plan.input, plan::Input::Sink(id, _) if id == output.step.action.dst)
                    && sink.step.observation.site().is_none() =>
            {
                sink.step.action.dst
            }
            _ => return None,
        };
        // Retention belongs to the definition of the read operand. Both
        // allocators carry it into their own layout and store guards. A
        // repeated read alone does not keep the incoming scope alive.
        let replacing = fun.code[start..end].iter().all(|op| {
            op.step.plan.publication == plan::Publication::Replace
                && op.step.proof.projectable
                && op.step.fork.is_none()
        });
        (result == fun.result).then_some(Self {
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
            entry: (self.start() != 0).then(|| &fun.code[0].step),
            block,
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
                plan::Items::Rows | plan::Items::Collect { borrow: true }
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
