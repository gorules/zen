//! Instruction guarantees. Lane establishes what an expression can see
//! and change. Linking combines that with publication, observation and
//! transitive receiver effects. Actual input aliases remain a runtime fact.
use super::*;
use zen_types::path::DotPath;

impl Op {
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

// Eligibility for direct member stores. This never proves independence of
// the actual rows. Promotion still needs the dynamic shape and alias check.
#[derive(Clone)]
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

impl MemberInput<'_, '_> {
    pub fn path(&self) -> &Key {
        &self.member.path
    }

    pub fn proof(&self) -> Member {
        self.member.clone()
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
            && !a.history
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
        let issue = if !columns || !timeless || a.remember.is_some() {
            Issue::Ordinary
        } else if matches!(&a.op, Op::Compute(c) if c.outputs.len() == 1 && !c.outputs[0].is_empty())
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
        let repeatable = !a.history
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
}

// A block can commit assignments and overwrite a register version. A
// branch can route masks, accept an empty object, or finish at a terminal.
// Both require the same proof for expression timing and receiver visibility.
#[derive(Clone, Copy)]
pub(super) enum Schedule {
    Generic,
    Linear,
    Masked,
    Either,
}

impl Schedule {
    pub fn derive(step: &LinkedStep, receivers: &[Key]) -> Self {
        let a = &step.action;
        if step.proof.issue == Issue::Ordinary || a.map.is_some() || a.gate.is_some() {
            return Self::Generic;
        }
        match &a.op {
            Op::Copy | Op::Fail(_) if a.publish.mode == Write::Replace => Self::Masked,
            Op::Choose(c) if c.output.is_none() && a.publish.mode == Write::Replace => Self::Masked,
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
                    || c.outputs.iter().any(|key| {
                        key.split('.').any(str::is_empty)
                            || receivers
                                .iter()
                                .any(|r| r.is_empty() || DotPath::overlaps(key, r))
                    })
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
        matches!(self, Self::Masked | Self::Either)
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
                && !step.fork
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
        if last.fork {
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
        (result == fun.result).then_some(Self { start, end })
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
