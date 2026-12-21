//! Physical column operands for a run of instructions with one row domain.
//! Slot numbers name whole records only at the edges. A new definition of
//! the same field always receives a different register, including in-place
//! policy writes. Only the last visible version escapes the block.
mod branches;
mod inline;
pub(in crate::compiled::runtime) use branches::{Branch, Masked};
use inline::Code;
pub(super) use inline::Inline;

use super::effects::{Retention, Storage};
use super::faults::Capture;
use super::scratch::Bound;
use super::*;
use crate::compiled::leaf::{Bits, Leaf};
use ahash::{HashMap, HashSet};
use zen_types::path::DotPath;

#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Reg(pub(super) usize);

#[derive(Default)]
enum RecordRequirement {
    #[default]
    Lexical,
    Independent,
}

impl RecordRequirement {
    fn include(&mut self, program: &Expression) {
        if program.record_roots() {
            *self = Self::Independent;
        }
    }

    fn admits(&self, input: &Data<'_>) -> bool {
        matches!(self, Self::Lexical) || input.fields.record_layout()
    }
}

// A physical argument is just the register for each distinct read. Site
// indices, length proofs and hint mappings stay on the expression.
pub(super) struct Arguments {
    columns: Box<[Reg]>,
}

impl Arguments {
    pub fn link(
        program: expression::ColumnExpression<'_>,
        resolve: impl FnMut(&str) -> Reg,
    ) -> Self {
        Self {
            columns: program.reads().map(resolve).collect(),
        }
    }

    pub fn columns(&self) -> &[Reg] {
        &self.columns
    }

    pub fn evaluate<'a>(
        &self,
        kernel: &mut Kernel<'_, 'a>,
        program: &Expression,
        file: &File<'a>,
        selection: Option<&[usize]>,
        stage: usize,
        capture: &Capture<'_>,
    ) -> kernel::Evaluation<'a> {
        kernel.evaluate(
            program,
            kernel::Inputs::Registers(file, self),
            &Bound::blank(file.rows, selection),
            stage,
            capture,
        )
    }
}

#[derive(Clone, Copy)]
enum StoreMode {
    Direct,
    Merge(Option<Reg>),
    Nested,
}

// Only an immediate, non-fused member patch can merge an existing
// flat slot before its next read. Other nested collisions need the
// enclosing receiver, or a merge between fused source stages.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Destination {
    Field,
    Member,
    Nested,
}

struct Store {
    reg: Reg,
    // A later operand and the carried version may both escape.
    record: Storage,
    // Only the first definition of a visible path allocates its position.
    // It exports the final version, which can be a later definition.
    publish: Option<Reg>,
    // A top-level patch reads the old field even if the expression does
    // not. Merge before any subsequent read, including equality and nulls.
    mode: StoreMode,
}

enum Programs {
    Compute(Arguments),
    // Use the source stage for both tests and values. An invalid or
    // empty cell has no Lane operands even when it is selected.
    Choice(Box<[Option<Arguments>]>),
}

impl Programs {
    fn link(op: &Op, mut link: impl FnMut(&Expression) -> Arguments) -> Self {
        match op {
            Op::Compute(c) => Self::Compute(link(&c.program)),
            Op::Choose(c) => {
                let mut cells = Vec::with_capacity(c.tests.len() + c.values.len());
                for test in &c.tests {
                    cells.push(match test {
                        Test::Expr(p) => Some(link(p)),
                        _ => None,
                    });
                }
                for value in &c.values {
                    cells.push(value.as_ref().map(&mut link));
                }
                Self::Choice(cells.into())
            }
            _ => unreachable!("linear schedule"),
        }
    }
}

fn choose<'a>(
    cells: &[Option<Arguments>],
    choice: &Choice,
    delivery: &plan::ChoiceDelivery,
    file: &File<'a>,
    kernel: &mut Kernel<'_, 'a>,
    active: Option<&Rc<[usize]>>,
    domain: Option<&Domain<'a>>,
    observed: &mut observation::Writes<'a>,
) -> Leaf<'a> {
    let prior = kernel.failures.count();
    let (mut decisions, passes) = kernel.decide(
        choice,
        file.rows,
        kernel::Candidates::ordered(file.rows, active),
        delivery,
        |k, p, rows, stage, capture| {
            let args = cells[stage].as_ref().expect("linked predicate");
            let count = rows.map_or(file.rows, <[usize]>::len);
            Census::domain("register choice predicate", count, 0);
            #[cfg(test)]
            inspect::column(inspect::ColumnEvent::Operand {
                reads: args.columns.to_vec(),
                rows: count,
            });
            args.evaluate(k, p, file, rows, stage, capture)
        },
    );
    // A member match tests the entire sibling set before committing
    // values. Even a value fault at item zero must not take precedence
    // over a later sibling's predicate fault.
    if let Some(domain) = domain.filter(|_| kernel.failures.count() != prior) {
        let mut hits = decisions.into_hits(file.rows);
        let kernel::Hits::First(arms) = &mut hits else {
            unreachable!()
        };
        // Faults arrive in item order. Earlier issues transferred all
        // their item errors before narrowing the next live selection.
        let mut through = 0;
        for (i, fault) in kernel.failures.iter().enumerate() {
            if i >= through && fault.is_some() {
                let range = domain.range(domain.offsets.owner(i));
                through = range.end;
                Census::domain("choice cancelled items", range.len(), 0);
                arms[range].fill(None);
            }
        }
        decisions = kernel::Decisions::Rows(hits);
    }
    let groups = match decisions {
        kernel::Decisions::Groups(groups) => groups,
        kernel::Decisions::Rows(hits) => {
            let groups = kernel.groups(choice, file.rows, &hits);
            if kernel.trace {
                observed.choice = Some((hits, passes));
            }
            groups
        }
    };
    let result = kernel.values(choice, file.rows, groups, |k, p, rows, stage| {
        let args = cells[stage].as_ref().expect("linked value");
        let count = rows.map_or(file.rows, <[usize]>::len);
        Census::domain("register choice value", count, 0);
        #[cfg(test)]
        inspect::column(inspect::ColumnEvent::Operand {
            reads: args.columns.to_vec(),
            rows: count,
        });
        args.evaluate(k, p, file, rows, stage, &Capture::Commit)
    });
    #[cfg(test)]
    inspect::committed();
    result
}

pub(super) struct Issue {
    project: Vec<(Reg, Key, Reg)>,
    inputs: Programs,
    observed: Vec<Box<[Reg]>>,
    // When a patch may merge a pre-existing value, retain the original
    // stage bindings. They share the same versions, stores and lifetime.
    stages: Vec<Programs>,
    outputs: Vec<Store>,
    group_patch: bool,
    retire: Vec<Reg>,
}

#[derive(Default)]
struct Linear {
    reject: bool,
    objects: smallvec::SmallVec<[(usize, Storage); 4]>,
    separate: layout::Slots,
    overwritten: smallvec::SmallVec<[(usize, Reg); 2]>,
}

// A single replacing issue has no intermediate versions. A compute
// without register-only receiver bindings can also borrow its operands
// directly from the admitted call argument.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Delivery {
    #[default]
    Registers,
    Direct,
    Fields,
}

#[derive(Default)]
pub(super) struct Block {
    admission: layout::Site<Linear>,
    record: RecordRequirement,
    operands: layout::Site<layout::Reads>,
    pub probes: observation::ProbePlan,
    pub members: Option<Box<Members>>,
    scope_probes: bool,
    pub inplace: bool,
    imports: HashMap<Key, Reg>,
    optional: HashSet<Reg>,
    // A non-optional merge has a live register even when its value is
    // absent. Otherwise only an exact optional import forces staged issue.
    guards: Vec<(usize, Option<Vec<Key>>)>,
    missing: Option<Reg>,
    // Guard the assumptions used to resolve paths before executing Lane.
    destinations: HashMap<Key, Destination>,
    ancestors: HashSet<Prefix>,
    retain: HashMap<Key, Storage>,
    pub issues: Vec<Issue>,
    registers: usize,
    // A sole replacing issue can target its final fields directly.
    // A projected invocation still needs the linked subset of stores.
    delivery: Delivery,
    replace: bool,
    // From the last replacement onward, only insertion order and final
    // values escape. Earlier overwritten payloads need not stay resident.
    visible: usize,
    exports: HashMap<Key, Reg>,
    repeated: bool,
    dotted_patch: bool,
}

// Only external reads need parent positions. All other registers address
// the items of this single collection throughout the block.
pub(super) struct Members {
    pub proof: proof::Member,
    pub residual: bindings::Writer,
    inputs: bindings::MemberInputs,
}

// Keep the exact offsets whose item fields passed admission. A plain
// row binding cannot start a member block or borrow a different list.
pub(super) struct BoundMembers<'p, 'a> {
    pub block: BoundBlock<'p, 'a, 'p>,
    pub domain: Domain<'a>,
}

impl<'p, 'a> BoundMembers<'p, 'a> {
    pub fn bind(
        code: &'p [Instruction],
        parent: &Data<'a>,
        group: Option<&Rc<[usize]>>,
        enhanced: bool,
    ) -> Option<Self> {
        let block = code.first()?.block.as_deref()?;
        let members = block.members.as_deref()?;
        // The proof covers one slot on the actual parent. A split must
        // keep its selection on that slot, including validity and offsets.
        if !members.proof.projectable(parent) {
            return None;
        }
        let domain = members.proof.bind(parent)?.open(group)?;
        let parents = members.inputs.fields(enhanced).bind(parent, group);
        let mut scope = if parents.fields.is_empty() {
            domain.member_fields()
        } else {
            domain.member_scope(&parents, None)
        };
        let code = Code::local(&code[..block.issues.len()]);
        let block = BoundBlock::admit(block, code, &mut scope, None, plan::Ownership::Take, None)?;
        Some(Self { block, domain })
    }
}

// Independent stores may be selected in advance, in publication order.
// This controls only export from the completed register file. Every issue,
// conditional merge, intermediate read and observation still runs.
pub(super) struct Exports(Vec<(Key, Reg)>);

impl Exports {
    pub fn selected(&self, fields: &bindings::Projection) -> Self {
        Self(
            self.0
                .iter()
                .filter(|(key, _)| fields.includes(key))
                .cloned()
                .collect(),
        )
    }
}

#[derive(Default)]
struct Allocator {
    parents: HashSet<Prefix>,
    read_parents: HashSet<Prefix>,
    plan: Block,
    // Reads of a projected path share one import or projection until a
    // write to that path or an ancestor invalidates the binding.
    reads: HashMap<Key, Reg>,
    retained: HashMap<Reg, Storage>,
    last: Vec<usize>,
}

impl Allocator {
    fn alloc(&mut self) -> Reg {
        let reg = Reg(self.last.len());
        self.last.push(self.plan.issues.len());
        reg
    }

    fn read(&mut self, key: &str, project: &mut Vec<(Reg, Key, Reg)>) -> Reg {
        let reg = if let Some(&reg) = self.reads.get(key) {
            reg
        } else {
            let parent = key.match_indices('.').find_map(|(at, _)| {
                self.plan
                    .exports
                    .get(&key[..at])
                    .map(|&reg| (reg, &key[at + 1..]))
            });
            let reg = if let Some((base, tail)) = parent {
                self.last[base.0] = self.plan.issues.len();
                let reg = self.alloc();
                project.push((base, Key::from(tail), reg));
                reg
            } else if self.plan.replace {
                // A replacement severs the outer scope. A later read of an
                // unbound name must never recover an earlier input field.
                if let Some(reg) = self.plan.missing {
                    reg
                } else {
                    let reg = self.alloc();
                    self.plan.missing = Some(reg);
                    reg
                }
            } else {
                let reg = self.alloc();
                self.plan.imports.insert(Key::from(key), reg);
                reg
            };
            let key = Key::from(key);
            self.read_parents.extend(Prefix::ancestors(&key));
            self.reads.insert(key, reg);
            reg
        };
        self.last[reg.0] = self.plan.issues.len();
        reg
    }

    fn push(&mut self, op: &Instruction) -> bool {
        let step = &op.step;
        if matches!(op.schedule, proof::Schedule::Members) {
            if !op.release.is_empty() || op.sources().iter().any(|s| s.observation.full()) {
                return false;
            }
            let member = step.proof.member.as_ref().unwrap();
            if let Some(plan) = &self.plan.members {
                if &plan.proof != member {
                    return false;
                }
            } else if self.plan.issues.is_empty() {
                self.plan.members = Some(Box::new(Members {
                    proof: member.clone(),
                    residual: Default::default(),
                    inputs: Default::default(),
                }));
            } else {
                return false;
            }
        } else if !op.schedule.linear() || self.plan.members.is_some() {
            return false;
        }
        let keys = step.action.op.columns_written();
        let mode = step.action.publish.mode;
        // Repeated stores assign ranks during issue. Dotted patches can
        // fold siblings into a single slot, so rank them during publication.
        // A mixed issue can introduce both conditions at once.
        let dotted_patch = mode == Write::Patch && keys.iter().any(|k| k.contains('.'));
        if mode != Write::Replace
            && (self.plan.dotted_patch || dotted_patch)
            && (self.plan.repeated || keys.iter().any(|k| self.plan.exports.contains_key(k)))
        {
            return false;
        }
        if self.plan.dotted_patch
            && mode == Write::Assign
            && keys.iter().any(|key| key.contains('.'))
        {
            // A preceding nested patch may have collapsed the destination
            // to a shared parent. Recheck assignment after publication.
            return false;
        }
        // Reading a constructed parent, writing through a previously
        // computed receiver or forwarding a recursively merged patch calls
        // for a publication boundary. Reads *below* a result are projections.
        let fields = &self.plan.exports;
        let mut parent_read = false;
        step.action.op.expressions(|program, _| {
            parent_read |= program.reads().any(|k| self.parents.contains(k));
        });
        if parent_read
            || mode != Write::Replace
                && keys.iter().any(|k| {
                    self.parents.contains(k.as_ref())
                        || k.match_indices('.')
                            .any(|(i, _)| fields.contains_key(&k[..i]))
                        || (mode == Write::Patch
                            && (op.fusion.is_some() || k.contains('.'))
                            && fields.contains_key(k))
                })
        {
            return false;
        }
        let mut project = Vec::new();
        let inputs = Programs::link(&step.action.op, |program| {
            self.plan.record.include(program);
            Arguments::link(program.columns().expect("linear inputs"), |key| {
                self.read(key, &mut project)
            })
        });
        // Bind retention to the definition visible at this issue. A prior
        // replacement may itself have forwarded a structural argument.
        // Checking the entry layout cannot protect that new version.
        for Retention(key, mode) in &step.retain {
            let source = self.plan.exports.get(key).or_else(|| {
                key.match_indices('.')
                    .find_map(|(end, _)| self.plan.exports.get(&key[..end]))
            });
            if let Some(&reg) = source {
                let prior = self.retained.entry(reg).or_insert(*mode);
                *prior = (*prior).max(*mode);
            } else if !self.plan.replace {
                let prior = self.plan.retain.entry(key.clone()).or_insert(*mode);
                *prior = (*prior).max(*mode);
            }
        }
        if mode == Write::Replace {
            self.reads.clear();
            self.parents.clear();
            self.read_parents.clear();
            self.plan.exports.clear();
            self.plan.replace = true;
            self.plan.repeated = false;
            self.plan.dotted_patch = false;
            self.plan.visible = self.plan.issues.len();
        }
        let mut outputs = Vec::with_capacity(keys.len());
        let mut observed = Vec::new();
        let mut stages = Vec::new();
        let guarded = mode == Write::Patch
            && !self.plan.replace
            && op.fusion.is_some()
            && keys.iter().any(|k| !k.contains('.'));
        // Nullable members commit only at valid ordinals. Link the
        // original stage reads as well as the dense forwarding region.
        // Fused matches export their value only. A trace also needs the
        // selected index and, in enhanced mode, the skipped test facts.
        let staged = guarded
            || self.plan.members.is_some() && op.fusion.is_some()
            || matches!(step.plan.choice, plan::ChoiceDelivery::Fused(_));
        self.plan.dotted_patch |= dotted_patch;
        for (i, key) in keys.iter().enumerate() {
            if staged {
                stages.push(Programs::link(&op.stages()[i].action.op, |p| {
                    Arguments::link(p.columns().expect("fused inputs"), |k| {
                        self.read(k, &mut project)
                    })
                }));
            }
            let dotted = dotted_patch && key.contains('.');
            if !self.plan.replace {
                self.plan.ancestors.extend(Prefix::ancestors(key));
                let destination = if !dotted {
                    Destination::Field
                } else if op.fusion.is_none()
                    && self.plan.members.is_none()
                    && key.split_once('.').is_some_and(|(root, member)| {
                        DotPath::plain(root) && DotPath::plain(member)
                    })
                {
                    Destination::Member
                } else {
                    Destination::Nested
                };
                self.plan.destinations.insert(key.clone(), destination);
            }
            let store = if dotted {
                StoreMode::Nested
            } else if mode == Write::Patch {
                let merge = if let Some(&old) = self.reads.get(key) {
                    self.last[old.0] = self.plan.issues.len();
                    Some(old)
                } else if !self.plan.replace {
                    // A patch-only input absent from the external schema has
                    // no buffer to allocate, gather or merge.
                    let reg = self.read(key, &mut project);
                    self.plan.optional.insert(reg);
                    Some(reg)
                } else {
                    None
                };
                StoreMode::Merge(merge)
            } else {
                StoreMode::Direct
            };
            let reg = self.alloc();
            // Most policy fields are siblings. Invalidate a projected
            // subtree only when that receiver has actually been read.
            if self.read_parents.remove(key.as_ref()) {
                self.reads.retain(|path, _| !DotPath::under(path, key));
            }
            for (end, _) in key.match_indices('.') {
                self.reads.remove(&key[..end]);
            }
            self.reads.insert(key.clone(), reg);
            self.parents.extend(Prefix::ancestors(key));
            if !op.stages().is_empty() {
                self.observe(&op.stages()[i], &mut observed);
            }
            let first = self.plan.exports.insert(key.clone(), reg).is_none();
            self.plan.repeated |= !first;
            outputs.push(Store {
                reg,
                record: Storage::Borrowed,
                mode: store,
                publish: first.then_some(reg),
            });
        }
        // Lowering and fusion emit only disjoint patch outputs.
        debug_assert!(!self.plan.dotted_patch || !self.plan.repeated);
        if op.stages().is_empty() {
            self.observe(step, &mut observed);
        }
        if guarded {
            let mut paths = Some(Vec::new());
            for (store, key) in outputs.iter().zip(keys) {
                if let StoreMode::Merge(Some(reg)) = store.mode {
                    if !self.plan.optional.contains(&reg) {
                        paths = None;
                        break;
                    }
                    paths.as_mut().unwrap().push(key.clone());
                }
            }
            self.plan.guards.push((self.plan.issues.len(), paths));
        }
        self.plan.issues.push(Issue {
            project,
            inputs,
            observed,
            stages,
            outputs,
            group_patch: dotted_patch && op.fusion.is_none(),
            retire: vec![],
        });
        true
    }

    fn observe(&mut self, step: &LinkedStep, observed: &mut Vec<Box<[Reg]>>) {
        if self.plan.scope_probes {
            return;
        }
        // Enhanced capture follows publication. Bind to that version when
        // possible. Whole records and observation-only paths retain the
        // existing scope projection without widening ordinary execution.
        let keys = step.observation.operands().unwrap_or_default();
        if keys.is_empty() {
            observed.push(Box::default());
            return;
        }
        let fields: Option<Box<[Reg]>> = keys
            .iter()
            .map(|key| self.reads.get(key).copied())
            .collect();
        if let Some(fields) = fields.filter(|_| step.action.publish.mode == Write::Assign) {
            for reg in &fields {
                self.last[reg.0] = self.plan.issues.len();
            }
            observed.push(fields);
        } else {
            self.plan.scope_probes = true;
        }
    }

    fn finish(mut self, code: Code<'_>) -> Block {
        let outer = code.outer();
        if !code.replacing() {
            self.plan.probes =
                observation::ProbePlan::link(outer.iter().flat_map(Instruction::sources));
        }
        if let Some(member) = &mut self.plan.members {
            for key in self.plan.imports.keys() {
                member.inputs.read(&member.proof, key);
            }
            if self.plan.scope_probes {
                for source in outer.iter().flat_map(Instruction::sources) {
                    member.inputs.observe(&member.proof, &source.observation);
                }
            }
            member.residual = bindings::Writer::members(&member.proof, &member.inputs);
        }
        self.plan.inplace =
            outer[0].step.action.src.direct() == Some(outer.last().unwrap().step.action.dst);
        let direct = self.plan.issues.len() == 1
            && self.plan.replace
            && !self.plan.repeated
            && self.plan.members.is_none()
            && self.plan.issues[0]
                .observed
                .iter()
                .all(|fields| fields.is_empty());
        // Replacing stores occupy the final contiguous register range.
        // The input file need not reserve or initialize those return slots.
        self.plan.registers = self.last.len();
        if direct {
            let step = &code.op(0).step;
            // Retention of an entry operand is checked by admission. Any
            // retained output still needs Storage::bind at the store.
            self.plan.delivery = if matches!(step.action.op, Op::Compute(_))
                && !self.plan.exports.is_empty()
                && step.inputs.is_none()
                && self.plan.issues[0].project.is_empty()
                && self.retained.is_empty()
            {
                Delivery::Fields
            } else {
                Delivery::Direct
            };
            self.plan.registers -= self.plan.exports.len();
        }
        for (i, (issue, op)) in self.plan.issues.iter_mut().zip(code.iter()).enumerate() {
            for (store, key) in issue
                .outputs
                .iter_mut()
                .zip(op.step.action.op.columns_written())
            {
                if let Some(&storage) = self.retained.get(&store.reg) {
                    store.record = storage;
                }
                if i >= self.plan.visible && store.publish.is_some() {
                    store.publish = Some(self.plan.exports[key]);
                }
            }
        }
        for &reg in self.plan.exports.values() {
            self.last[reg.0] = usize::MAX;
        }
        for (reg, last) in self.last.into_iter().enumerate() {
            if let Some(issue) = self.plan.issues.get_mut(last) {
                issue.retire.push(Reg(reg));
            }
        }
        self.plan
    }
}

impl Block {
    pub fn link(code: &mut [Instruction]) {
        let mut pc = 0;
        while pc < code.len() {
            let mut alloc = Allocator::default();
            let mut end = pc;
            while let Some(op) = code.get(end) {
                if end != pc {
                    let prev = &code[end - 1].step;
                    if prev.fork.is_some()
                        || op.step.action.src.direct() != Some(prev.action.dst)
                        || (op.step.action.dst != prev.action.dst
                            && !op.release.contains(&prev.action.dst))
                    {
                        break;
                    }
                }
                if !alloc.push(op) {
                    break;
                }
                end += 1;
            }
            if end == pc {
                pc += 1;
            } else {
                // A single mapped issue already owns its domain.
                if end > pc + 1
                    || alloc.plan.members.is_none()
                    || matches!(code[pc].step.plan.choice, plan::ChoiceDelivery::Fused(_))
                {
                    let block = alloc.finish(Code::local(&code[pc..end]));
                    code[pc].block = Some(Box::new(block));
                }
                pc = end;
            }
        }
    }

    fn layout(&self, data: &Data<'_>) -> layout::Bound<Linear> {
        self.admission.bind(&data.fields, || {
            let mut plan = Linear::default();
            let mut scanned = 0;
            for (slot, (key, _)) in data.fields.iter().enumerate() {
                scanned += 1;
                let destination = self.destinations.get(key);
                if self.ancestors.contains(key.as_ref())
                    || destination == Some(&Destination::Nested)
                    || self.replace && destination == Some(&Destination::Member)
                    || key.match_indices('.').any(|(at, _)| {
                        self.destinations.contains_key(&key[..at])
                            || self.retain.contains_key(&key[..at])
                    })
                {
                    plan.reject = true;
                    break;
                }
                if !self.replace {
                    if let Some(&reg) = self.exports.get(key) {
                        // One final register cannot fill two old positions.
                        // Duplicate hand-built declarations must retain the
                        // separate first-store and last-read semantics.
                        if self.dotted_patch && destination != Some(&Destination::Member)
                            || data.fields.first_slot(key) != Some(slot)
                        {
                            plan.reject = true;
                            break;
                        }
                        plan.overwritten.push((slot, reg));
                    }
                }
                if let Some(&storage) = self.retain.get(key) {
                    plan.objects.push((slot, storage));
                } else if self.retain.keys().any(|path| DotPath::under(path, key)) {
                    plan.objects.push((slot, Storage::Shared));
                }
            }
            if !plan.reject {
                for (issue, paths) in &self.guards {
                    if paths.as_ref().is_none_or(|keys| {
                        keys.iter().any(|key| data.fields.last_slot(key).is_some())
                    }) {
                        plan.separate.push(*issue);
                    }
                }
            }
            layout::count("linear fields scanned", scanned);
            plan
        })
    }

    fn admit(
        &self,
        data: &Data<'_>,
        selected: Option<&[usize]>,
        joined: bool,
    ) -> Option<layout::Bound<Linear>> {
        // A projected record can be absent on some rows. Its first
        // graph join masks just those rows before operands are opened.
        if data.nulls.is_some() && (!joined || data.root().is_some())
            || data.tracking.is_some()
            || self.dotted_patch && !self.replace && data.order.is_some()
        {
            return None;
        }
        if let Some(root) = data.root() {
            // An opaque record can supply read-only imports. Only the
            // active receivers can fault on an ordinary Lane name read.
            let irregular = |i| {
                let shape = root.read().shape(i);
                // A sole graph edge treats scalars as empty objects. A
                // list stays a list and can still fault on a named read.
                if joined {
                    matches!(shape, crate::compiled::leaf::Shape::List(_))
                } else {
                    shape.irregular()
                }
            };
            if !self.replace
                || !self.destinations.is_empty()
                || data.fields.len() != 1
                || selected.map_or_else(
                    || (0..data.rows).any(irregular),
                    |at| at.iter().copied().any(irregular),
                )
            {
                return None;
            }
        }
        // A replacing block with no patch before it needs only the
        // operand positions. Its outputs cannot collide with any input.
        if self.replace
            && self.destinations.is_empty()
            && self.retain.is_empty()
            && self.guards.is_empty()
        {
            return Some(layout::Bound::Inline(Linear::default()));
        }
        let plan = self.layout(data);
        // A complete member proves that its enclosing object exists on
        // every row. Check storage on each invocation, even on a name hit.
        (!plan.reject
            && (!self.dotted_patch
                || plan.overwritten.is_empty()
                // A sole join masks the fields on null parents after admission.
                || data.nulls.is_none()
                    && plan.overwritten.iter().all(|&(slot, _)| {
                        let field = &data.fields[slot].1;
                        field.len() == data.rows
                            && field.known_scalar()
                            && field.presence(data.rows).is_none()
                    }))
            && !plan
                .objects
                .iter()
                .any(|&(i, storage)| storage.required(&data.fields[i].1)))
        .then_some(plan)
    }
}

// Admission consumes the actual selection. Only a dense writer can use
// its guarded prefix in place of a block layout. The same index is lent
// to imports, probes and publication for the lifetime of this issue.
enum Access<'s> {
    Independent(layout::Bound<Linear>),
    Indexed(&'s mut bindings::Index),
    Argument(layout::Bound<Linear>),
}

pub(super) struct BoundBlock<'p, 'a, 's> {
    code: Code<'p>,
    block: &'p Block,
    input: Data<'a>,
    access: Access<'s>,
}

impl<'p, 'a, 's> BoundBlock<'p, 'a, 's> {
    pub fn bind(
        code: &'p [Instruction],
        input: &mut Data<'a>,
        selected: Option<&Rc<[usize]>>,
        ownership: plan::Ownership,
        scope: Option<&'s mut bindings::Scope>,
    ) -> Option<Self> {
        let block = code.first()?.block.as_deref()?;
        if block.members.is_some() {
            return None;
        }
        let code = Code::local(&code[..block.issues.len()]);
        Self::admit(block, code, input, selected, ownership, scope)
    }

    fn admit(
        block: &'p Block,
        code: Code<'p>,
        input: &mut Data<'a>,
        selected: Option<&Rc<[usize]>>,
        ownership: plan::Ownership,
        scope: Option<&'s mut bindings::Scope>,
    ) -> Option<Self> {
        let joined = matches!(code.op(0).step.plan.input, plan::Input::Join(..));
        // Includes composed child code and the indexed writer convention.
        // The ordinary block guard below handles sole opaque receivers.
        if !block.record.admits(input) {
            layout::count("linear root overlay", 1);
            return None;
        }
        let index = scope
            .filter(|_| selected.is_none() && !block.replace && block.optional.is_empty())
            .and_then(|scope| scope.refresh(input));
        let access = match index {
            // The writer index proves exact names, not scalar storage.
            // A native object can occupy a formerly numeric exact slot.
            Some(index)
                if block.retain.iter().any(|(key, storage)| {
                    index
                        .slot(key)
                        .is_some_and(|i| storage.required(&input.fields[i].1))
                }) =>
            {
                return None
            }
            Some(index) => Access::Indexed(index),
            None => {
                let Some(layout) = block.admit(input, selected.map(AsRef::as_ref), joined) else {
                    layout::count("linear layout rejected", 1);
                    return None;
                };
                Access::Independent(layout)
            }
        };
        let input = match selected {
            Some(rows) => input.borrow_rows(rows),
            None if ownership.transfers() => std::mem::replace(input, Data::empty(0)),
            None => input.clone(),
        };
        Some(Self {
            code,
            block,
            input,
            access,
        })
    }

    pub fn input(&self) -> &Data<'a> {
        &self.input
    }

    // Reachable only after admission of the actual child input. This
    // replacement cannot need an overwrite, a rank or a writer index.
    pub fn call(mut self) -> Self {
        if self.block.delivery == Delivery::Fields {
            let Access::Independent(plan) = self.access else {
                unreachable!("independent replacement")
            };
            self.access = Access::Argument(plan);
        }
        self
    }

    pub fn prepare_argument(
        &mut self,
        call: &bindings::Call,
        mapped: bool,
        dates: dates::Bound<'_>,
    ) {
        call.prepare(&mut self.input, mapped, dates);
    }

    pub fn into_input(self) -> Data<'a> {
        self.input
    }

    pub fn code(&self) -> Code<'p> {
        self.code
    }

    pub fn open(
        mut self,
        view: &mut observation::View<'a>,
        host: &dyn Host,
        trace: bool,
        enhanced: bool,
        projected: bool,
        access: data::RowAccess<'_>,
        scratch: &mut Scratch<'a>,
    ) -> (Live<'p, 'a, 's>, Option<observation::Probes<'a>>) {
        if matches!(self.code.op(0).step.plan.input, plan::Input::Join(..)) {
            // Admission ruled out array receivers. On a sole dynamic
            // root a named read on a scalar and on its empty joined
            // object is equally absent. Keep the original cells. A full
            // trace still sees the logical join through its frozen view.
            if self.code.replacing() && self.input.nulls.is_some() {
                // The linked child joins a nullable projected receiver.
                // The outer view still describes the unprojected caller.
                self.input = self.input.into_join();
            } else if (!trace || view.present() && !enhanced)
                && self.input.root().is_some_and(Leaf::stable_cells)
            {
                Census::domain("joined receiver view", self.input.rows, 0);
                *view = view.joined(false);
            } else {
                self.input = execute::joined(self.input, view);
            }
        }
        let probes = if trace && self.code.replacing() {
            // A caller with graph transitions already holds the full
            // immutable view. Projected diagnostics see the replacing
            // output, never an eager snapshot of the argument.
            Some(observation::Probes::replacing(
                view.clone(),
                enhanced && self.block.scope_probes,
            ))
        } else if trace && self.block.probes.needed(view) {
            Some(observation::Probes::open(
                &self.block.probes,
                &self.input,
                &self.input,
                view,
                match &self.access {
                    Access::Indexed(index) => Some(&**index),
                    _ => None,
                },
                host,
                enhanced && self.block.scope_probes,
            ))
        } else {
            None
        };
        let (plan, index) = match self.access {
            Access::Argument(_) if !projected => {
                let Op::Compute(compute) = &self.code.op(0).step.action.op else {
                    unreachable!("single replacing call")
                };
                let (dates, ending) = self.code.entry(0);
                let live = Live::Fields {
                    data: self.input,
                    compute,
                    dates,
                    ending,
                };
                return (live, probes);
            }
            Access::Argument(plan) | Access::Independent(plan) => (Some(plan), None),
            Access::Indexed(index) => (None, Some(index)),
        };
        let live = self.block.open(
            self.code, self.input, plan, index, projected, access, scratch,
        );
        (Live::Registers(live), probes)
    }
}

pub(super) fn width(op: &Instruction) -> usize {
    let file = op.step.inputs.as_ref().map_or(0, |layout| layout.width);
    let straight = op.block.as_ref().map_or(0, |b| b.registers);
    file.max(straight)
}

#[derive(Default)]
pub(super) struct Scratch<'a> {
    width: usize,
    values: Vec<Option<Leaf<'a>>>,
    members: HashMap<Reg, MemberRead<'a>>,
}

impl<'a> Scratch<'a> {
    pub fn plan(&mut self, width: usize) {
        self.width = self.width.max(width);
    }

    fn open(&mut self, rows: usize, count: usize) -> File<'a> {
        let mut values = std::mem::take(&mut self.values);
        scratch::reserve(
            &mut values,
            count.max(self.width),
            "register storage allocated",
            "register storage reused",
        );
        values.resize_with(count, || None);
        File {
            rows,
            values,
            members: std::mem::take(&mut self.members),
        }
    }

    pub fn release(&mut self, mut file: File<'a>) {
        // Discard optional imports and live registers even on a fault.
        file.values.clear();
        self.values = file.values;
        file.members.clear();
        self.members = file.members;
    }
}

pub(super) struct File<'a> {
    pub rows: usize,
    values: Vec<Option<Leaf<'a>>>,
    // Only non-direct imports need an activation-local binding. Capturing
    // the source version here lets its register retire normally.
    members: HashMap<Reg, MemberRead<'a>>,
}

struct MemberRead<'a> {
    source: Leaf<'a>,
    // A direct date argument also borrows its source until the gather.
    // It has no member path and never needs a temporary field name.
    member: Option<(Key, usize)>,
    normalize: bool,
    dense: std::cell::OnceCell<Leaf<'a>>,
}

impl<'a> MemberRead<'a> {
    fn read(&self, selected: Option<&Rc<[usize]>>, usage: data::MemberUse) -> Leaf<'a> {
        let mut value = match &self.member {
            Some((path, start)) => {
                let source = selected.map(|at| self.source.borrow_rows(at));
                let leaf = source.as_ref().unwrap_or(&self.source);
                Census::domain("register member rows", leaf.len(), 0);
                Data::bind_member(leaf, &path[*start..], usage)
            }
            None => self.source.operand_view(selected, usage),
        };
        if self.normalize {
            Census::domain("child argument rows normalized", value.len(), 0);
            crate::compiled::shred::Normalizer::normalize(&mut value);
        }
        value
    }
}

impl<'a> File<'a> {
    fn optional(&self, reg: Reg) -> Option<&Leaf<'a>> {
        self.values[reg.0].as_ref().or_else(|| {
            let member = self.members.get(&reg)?;
            Some(
                member
                    .dense
                    .get_or_init(|| member.read(None, data::MemberUse::Value)),
            )
        })
    }

    pub fn get(&self, reg: Reg) -> &Leaf<'a> {
        self.optional(reg).expect("retired column register")
    }

    pub fn has_members(&self) -> bool {
        !self.members.is_empty()
    }

    pub fn deferred(&self, reg: Reg) -> bool {
        self.values[reg.0].is_none()
            && self
                .members
                .get(&reg)
                .is_some_and(|m| m.dense.get().is_none())
    }

    pub fn projected(
        &self,
        reg: Reg,
        selected: Option<&Rc<[usize]>>,
        usage: data::MemberUse,
    ) -> Leaf<'a> {
        if (selected.is_some() || usage == data::MemberUse::Length) && self.deferred(reg) {
            return self.members[&reg].read(selected, usage);
        }
        self.get(reg).operand_view(selected, usage)
    }

    fn retire(&mut self, reg: Reg) -> bool {
        self.values[reg.0].take().is_some() || self.members.remove(&reg).is_some()
    }

    fn member(&mut self, dst: Reg, source: Leaf<'a>, path: Key, start: usize) {
        self.members.insert(
            dst,
            MemberRead {
                source,
                member: Some((path, start)),
                normalize: false,
                dense: Default::default(),
            },
        );
    }

    // A masked call has a private argument register. Preserve a deferred
    // member through that register until its actual child mask is known.
    fn lend(&mut self, src: Reg, dst: Reg) {
        if self.deferred(src) {
            let member = &self.members[&src];
            let binding = MemberRead {
                source: member.source.clone(),
                member: member.member.clone(),
                normalize: member.normalize,
                dense: Default::default(),
            };
            self.members.insert(dst, binding);
        } else {
            self.values[dst.0] = Some(self.get(src).clone());
        }
    }

    fn import(
        &mut self,
        dst: Reg,
        key: &Key,
        data: &Data<'a>,
        read: &data::Read,
        access: data::RowAccess<'_>,
    ) {
        match read {
            data::Read::Member(slot, start) => {
                self.member(dst, data.fields[*slot].1.clone(), key.clone(), *start);
            }
            _ => self.values[dst.0] = Some(data.borrowed_in(key, read, None, access)),
        }
    }

    // Only candidate registers may need changing. A straight interval
    // consumes them. A branch lends private versions for those operands
    // so that sibling masks cannot see a conversion.
    fn enter(
        &mut self,
        args: &Arguments,
        op: &Compute,
        dates: dates::Bound<'_>,
        rows: usize,
        strategy: &'static str,
    ) {
        let count = args.columns.len();
        argument(op, rows, count, strategy);
        dates.visit(count, |i| {
            use crate::compiled::shred::Normalizer;
            let reg = args.columns[i];
            if self.deferred(reg) {
                let member = self.members.get_mut(&reg).expect("bound argument");
                member.normalize = Normalizer::may_convert(&member.source);
                return member.normalize;
            }
            if !Normalizer::may_convert(self.get(reg)) {
                return false;
            }
            if self.values[reg.0].is_none() {
                self.values[reg.0] = Some(self.get(reg).clone());
                self.members.remove(&reg);
            }
            if rows < self.rows {
                Census::domain("child argument rows deferred", rows, 0);
                Census::domain("child argument rows bypassed", self.rows - rows, 0);
                self.members.insert(
                    reg,
                    MemberRead {
                        source: self.values[reg.0].take().unwrap(),
                        member: None,
                        normalize: true,
                        dense: Default::default(),
                    },
                );
            } else {
                Census::domain("child argument rows normalized", rows, 0);
                Normalizer::normalize(self.values[reg.0].as_mut().expect("live call operand"));
            }
            true
        });
    }

    fn take(&mut self, reg: Reg) -> Leaf<'a> {
        self.values[reg.0].take().expect("retired column register")
    }

    fn bind(
        data: &Data<'a>,
        site: &layout::Site<layout::Reads>,
        imports: &HashMap<Key, Reg>,
        optional: &HashSet<Reg>,
        missing: Option<Reg>,
        registers: usize,
        index: Option<&bindings::Index>,
        access: data::RowAccess<'_>,
        scratch: &mut Scratch<'a>,
    ) -> Self {
        let mut file = scratch.open(data.rows, registers);
        if let Some(index) = index {
            Census::domain("writer register imports", imports.len(), 0);
            for (key, &reg) in imports {
                if !optional.contains(&reg) {
                    file.values[reg.0] = Some(index.bind_field(data, key));
                    #[cfg(test)]
                    inspect::column(inspect::ColumnEvent::Bind(key.clone(), reg));
                }
            }
        } else {
            // This map is frozen at link time. Positions have its iteration
            // order, including missing and opaque-member operands.
            let reads = site.bind(&data.fields, || {
                layout::count("register positions bound", imports.len());
                imports.keys().map(|key| data.resolve(key)).collect()
            });
            for ((key, &reg), read) in imports.iter().zip(reads.iter()) {
                if !matches!(read, data::Read::Field(_)) && optional.contains(&reg) {
                    continue;
                }
                file.import(reg, key, data, read, access);
                #[cfg(test)]
                inspect::column(inspect::ColumnEvent::Bind(key.clone(), reg));
            }
        }
        if let Some(reg) = missing {
            file.values[reg.0] = Some(data::absent(data.rows));
        }
        file
    }
}

pub(super) fn argument(_op: &Compute, rows: usize, count: usize, strategy: &'static str) {
    Census::domain(strategy, rows, 0);
    Census::domain("register child", rows, 0);
    Census::domain("call argument fields", count, 0);
    #[cfg(test)]
    inspect::column(inspect::ColumnEvent::CallInput {
        keys: _op.program.reads().map(Key::from).collect(),
        rows,
    });
}

pub(super) enum Live<'p, 'a, 's> {
    Fields {
        data: Data<'a>,
        compute: &'p Compute,
        dates: Option<dates::Bound<'p>>,
        ending: bool,
    },
    Registers(Registers<'p, 'a, 's>),
}

// Untouched columns have no register traffic. Keep them only when the
// function's next consumer can see them. Exact overwrites keep their
// positions. Only sparse overwrites and repeated stores need rank lookup.
pub(super) struct Registers<'p, 'a, 's> {
    block: &'p Block,
    code: Code<'p>,
    index: Option<&'s mut bindings::Index>,
    file: File<'a>,
    direct_return: bool,
    carry: Data<'a>,
    overwritten: smallvec::SmallVec<[(usize, Reg); 2]>,
    ranks: HashMap<Key, layout::Slots>,
    separate: layout::Slots,
}

impl<'a> Live<'_, 'a, '_> {
    pub fn parts(&self, i: usize, separate: bool) -> usize {
        match self {
            Self::Registers(live) if separate || live.separate.binary_search(&i).is_ok() => {
                live.block.issues[i].stages.len()
            }
            _ => 0,
        }
    }

    pub fn issue(
        &mut self,
        i: usize,
        part: Option<usize>,
        kernel: &mut Kernel<'_, 'a>,
        active: Option<&Rc<[usize]>>,
        domain: Option<&Domain<'a>>,
    ) -> observation::Writes<'a> {
        match self {
            Self::Fields {
                data,
                compute,
                dates,
                ending,
            } => {
                debug_assert!(i == 0 && part.is_none() && active.is_none() && domain.is_none());
                let writes = kernel.field_call(compute, data, *dates);
                if *ending {
                    data.end_fields();
                }
                writes
            }
            Self::Registers(live) => {
                let op = live.code.op(i);
                let step = part.map_or(&op.step, |n| &op.stages()[n]);
                live.block
                    .issue(i, part, live, step, kernel, active, domain)
            }
        }
    }

    pub fn publish(self, scratch: &mut Scratch<'a>, demand: Option<&bindings::Return>) -> Data<'a> {
        match self {
            Self::Fields { data, .. } => {
                debug_assert!(demand.is_none());
                data
            }
            Self::Registers(live) => live.block.publish(live, scratch, demand),
        }
    }

    pub fn discard(self, scratch: &mut Scratch<'a>) {
        if let Self::Registers(live) = self {
            scratch.release(live.file);
        }
    }
}

impl Block {
    fn open<'p, 'a, 's>(
        &'p self,
        code: Code<'p>,
        data: Data<'a>,
        plan: Option<layout::Bound<Linear>>,
        index: Option<&'s mut bindings::Index>,
        projected: bool,
        access: data::RowAccess<'_>,
        scratch: &mut Scratch<'a>,
    ) -> Registers<'p, 'a, 's> {
        let extra = if self.delivery != Delivery::Registers && projected {
            self.exports.len()
        } else {
            0
        };
        let mut file = File::bind(
            &data,
            &self.operands,
            &self.imports,
            &self.optional,
            self.missing,
            self.registers + extra,
            index.as_deref(),
            access,
            scratch,
        );
        Census::movement("register block", file.rows, 0);
        // Independent exact assignments keep their existing positions.
        // Leave the carry intact and commit by slot at the block boundary.
        if index.is_some() {
            debug_assert!(!self.replace && self.optional.is_empty());
            return Registers {
                file,
                direct_return: false,
                carry: data,
                overwritten: Default::default(),
                ranks: Default::default(),
                separate: Default::default(),
                block: self,
                code,
                index,
            };
        }
        let direct_return = self.delivery != Delivery::Registers && !projected;
        // A full replacing block knows the exact escape width even when
        // intermediate definitions required the general register file.
        let mut carry = if direct_return || (self.replace && !projected && !self.dotted_patch) {
            Data::from_fields(data.rows, Vec::with_capacity(self.exports.len()))
        } else if self.replace {
            Data::empty(data.rows)
        } else {
            data
        };
        let mut overwritten = smallvec::SmallVec::<[(usize, Reg); 2]>::new();
        let mut ordered = self.repeated;
        if let Some(plan) = &plan {
            for &(slot, reg) in &plan.overwritten {
                let (_, leaf) = &carry.fields[slot];
                overwritten.push((slot, reg));
                if self.dotted_patch {
                    // Each visible member has a single definition. Its
                    // destination is unused until that issue, even when
                    // another register already reads the old value.
                    debug_assert!(file.values[reg.0].is_none());
                    file.values[reg.0] = Some(leaf.clone());
                } else {
                    ordered |= leaf.presence(carry.rows).is_some();
                }
            }
        }
        if ordered && carry.order.is_none() {
            carry.order = Some(carry.slots());
        }
        let mut ranks = HashMap::<Key, layout::Slots>::default();
        if let Some(order) = carry.order.as_ref().filter(|_| !overwritten.is_empty()) {
            for (rank, (key, _)) in order.iter().enumerate() {
                if self.exports.contains_key(key) {
                    ranks.entry(key.clone()).or_default().push(rank);
                }
            }
        }
        Registers {
            file,
            direct_return,
            carry,
            overwritten,
            ranks,
            separate: plan.map_or_else(Default::default, |p| p.separate.clone()),
            block: self,
            code,
            index,
        }
    }

    fn issue<'a>(
        &self,
        i: usize,
        part: Option<usize>,
        live: &mut Registers<'_, 'a, '_>,
        step: &LinkedStep,
        kernel: &mut Kernel<'_, 'a>,
        active: Option<&Rc<[usize]>>,
        domain: Option<&Domain<'a>>,
    ) -> observation::Writes<'a> {
        let file = &mut live.file;
        let issue = &self.issues[i];
        if part.unwrap_or(0) == 0 {
            for &(src, ref path, dst) in &issue.project {
                file.member(dst, file.get(src).clone(), path.clone(), 0);
                #[cfg(test)]
                inspect::column(inspect::ColumnEvent::Project {
                    source: src,
                    path: path.clone(),
                    dst,
                });
            }
        }
        let outputs = part.map_or(issue.outputs.as_slice(), |n| &issue.outputs[n..=n]);
        let count = active.map_or(file.rows, |s| s.len());
        Census::movement("register issue", count, 0);
        let mut observed = observation::Writes::default();
        let programs = part.map_or(&issue.inputs, |n| &issue.stages[n]);
        let (values, ending, scatter) = match (programs, &step.action.op) {
            (Programs::Compute(inputs), Op::Compute(c)) => {
                let (dates, ending) = live.code.entry(i);
                if let Some(dates) = dates {
                    file.enter(inputs, c, dates, count, "inline child");
                }
                if active.is_none() && part.is_none() {
                    if let Some(layout) = step.inputs.as_deref() {
                        for receiver in &layout.receivers {
                            receiver.registers(file, inputs);
                        }
                    }
                }
                let values = inputs.evaluate(
                    kernel,
                    &c.program,
                    file,
                    active.map(AsRef::as_ref),
                    0,
                    &Capture::Commit,
                );
                #[cfg(test)]
                inspect::column(inspect::ColumnEvent::Issue {
                    reads: inputs.columns.to_vec(),
                    writes: outputs.iter().map(|s| s.reg).collect(),
                    rows: count,
                });
                (values.columns(), ending, active)
            }
            (Programs::Choice(cells), Op::Choose(choice)) => {
                Census::domain("register choice rows", count, 0);
                let value = choose(
                    cells,
                    choice,
                    &step.plan.choice,
                    file,
                    kernel,
                    active,
                    domain,
                    &mut observed,
                );
                // The disjoint-arm mapping already uses file coordinates.
                (kernel::Outputs::from_buf([value]), false, None)
            }
            _ => unreachable!("linked register kernel"),
        };
        debug_assert_eq!(values.len(), outputs.len());
        let compact = kernel.trace && live.code.child(i).is_some();
        for ((store, mut value), key) in outputs
            .iter()
            .zip(values)
            .zip(step.action.op.columns_written())
        {
            if compact {
                observed.raw.push(value.clone());
            }
            if let Some(active) = scatter {
                value = Leaf::scattered(value, active.clone(), file.rows);
            }
            if kernel.trace && !compact {
                observed.raw.push(value.clone());
            }
            if let Some(writable) = domain.and_then(Domain::writable) {
                value = Leaf::masked(value, writable);
            }
            if ending && !key.contains('.') {
                Data::end_field(&mut value);
            }
            if matches!(store.mode, StoreMode::Nested) {
                if let Some(old) = file.values[store.reg.0].take() {
                    Census::domain("register member merge", file.rows, 0);
                    value = Data::field(Some(&old), &value);
                }
            } else if let StoreMode::Merge(merge) = store.mode {
                let old = merge.and_then(|reg| file.optional(reg));
                value = Data::field(old, &value);
                if kernel.trace && old.is_some() && merge != self.missing {
                    observed.merged.push((key.clone(), value.clone()));
                }
            }
            if let Some(slots) = live
                .carry
                .order
                .as_mut()
                .filter(|_| live.index.is_none() && i >= self.visible)
            {
                let mut added = value
                    .presence(file.rows)
                    .unwrap_or_else(|| Bits::ones(file.rows));
                for &rank in live.ranks.get(key).into_iter().flatten() {
                    let mask = &mut slots[rank].1;
                    for (was, now) in Rc::make_mut(mask).iter_mut().zip(&mut added) {
                        *was &= *now;
                        *now &= !*was;
                    }
                }
                if !Bits::none(&added) {
                    if self.repeated {
                        live.ranks.entry(key.clone()).or_default().push(slots.len());
                    }
                    slots.push((key.clone(), added.into()));
                }
            }
            let value = store
                .record
                .bind(value, kernel.runner.active_packed_owner());
            if live.direct_return {
                live.carry.fields.push((key.clone(), value));
            } else {
                file.values[store.reg.0] = Some(value);
            }
        }
        if kernel.enhanced && !self.scope_probes && issue.observed.iter().any(|f| !f.is_empty()) {
            let stages = part.map_or(issue.observed.as_slice(), |n| &issue.observed[n..=n]);
            for fields in stages {
                observed
                    .operands
                    .push(fields.iter().map(|&reg| file.get(reg).clone()).collect());
            }
        }
        if part.is_some_and(|n| n + 1 < issue.stages.len()) {
            return observed;
        }
        let mut retired = 0;
        for &reg in &issue.retire {
            if file.retire(reg) {
                retired += 1;
                #[cfg(test)]
                inspect::column(inspect::ColumnEvent::Retire(reg));
            } else {
                debug_assert!(self.optional.contains(&reg));
            }
        }
        if retired > 0 {
            Census::movement("register retire", retired, 0);
        }
        observed
    }

    pub fn exports(&self, code: &[Instruction]) -> Option<Exports> {
        self.stores(Code::local(code))
    }

    fn stores(&self, code: Code<'_>) -> Option<Exports> {
        if self.dotted_patch {
            return None;
        }
        let mut stores = Vec::with_capacity(self.exports.len());
        for (issue, op) in self.issues.iter().zip(code.iter()).skip(self.visible) {
            for (store, key) in issue
                .outputs
                .iter()
                .zip(op.step.action.op.columns_written())
            {
                if let Some(reg) = store.publish {
                    stores.push((key.clone(), reg));
                }
            }
        }
        Some(Exports(stores))
    }

    fn publish<'a>(
        &self,
        mut live: Registers<'_, 'a, '_>,
        scratch: &mut Scratch<'a>,
        demand: Option<&bindings::Return>,
    ) -> Data<'a> {
        let mut output = live.carry;
        let mut index = live.index;
        if live.direct_return {
            debug_assert!(demand.is_none() && index.is_none());
            debug_assert_eq!(output.fields.len(), self.exports.len());
            Census::domain("direct register return", output.fields.len(), 0);
            Census::movement("register publish", output.fields.len(), 0);
            #[cfg(test)]
            inspect::column(inspect::ColumnEvent::Publish(output.fields.len()));
            scratch.release(live.file);
            return output;
        }
        debug_assert!(!self.dotted_patch || index.is_some() || output.order.is_none());
        for (at, reg) in live.overwritten {
            let value = live.file.take(reg);
            if self.dotted_patch && value.presence(output.rows).is_some() {
                // An occupied member can disappear only by deletion. Let
                // the original patch group apply those explicit nulls so
                // the enclosing object keeps its rank even when emptied.
                Census::domain("register member patch replay", output.rows, 0);
                live.file.values[reg.0] = Some(value.explicit());
            } else {
                *output.fields.leaf_mut(at) = value;
            }
        }
        if let Some((fields, stores)) =
            demand.and_then(|d| d.exports.as_ref().map(|e| (&d.fields, &e.0)))
        {
            debug_assert!(index.is_none() && !self.dotted_patch);
            if !output.fields.is_empty() || output.order.is_some() {
                output.retain_fields(fields);
            }
            for (key, reg) in stores {
                // A carry replacement already occupied its original slot.
                if let Some(value) = live.file.values[reg.0].take() {
                    output.fields.push((key.clone(), value));
                }
            }
            Census::domain(
                "register exports omitted",
                self.exports.len() - stores.len(),
                0,
            );
            Census::movement("register publish", stores.len(), 0);
            #[cfg(test)]
            inspect::column(inspect::ColumnEvent::Publish(stores.len()));
            scratch.release(live.file);
            return output;
        }
        // Replay only escaping fields. Nested patches may collapse a whole
        // subtree, and a later sibling can delete a null from that subtree.
        // Keep source patch boundaries for those merges.
        for (issue, op) in self.issues.iter().zip(live.code.iter()).skip(self.visible) {
            let mut group = Vec::new();
            for (store, key) in issue
                .outputs
                .iter()
                .zip(op.step.action.op.columns_written())
            {
                let Some(reg) = store.publish else { continue };
                let Some(value) = live.file.values[reg.0].take() else {
                    continue;
                };
                if let Some(index) = index.as_deref_mut() {
                    index.store(&mut output, key.clone(), value);
                } else if issue.group_patch {
                    group.push((key.clone(), value));
                } else if matches!(store.mode, StoreMode::Nested) {
                    output = output.into_patch(&Data::one(key.clone(), value));
                } else if self.dotted_patch {
                    // The merge above can introduce explicit ranks. Append
                    // this already-merged value once, in source order.
                    output.append(key.clone(), value);
                } else {
                    output.fields.push((key.clone(), value));
                }
            }
            if !group.is_empty() {
                let patch = Data::from_fields(output.rows, group);
                output = output.into_patch(&patch);
            }
        }
        debug_assert!(live.file.values.iter().all(Option::is_none));
        scratch.release(live.file);
        if let Some(demand) = demand {
            demand.retain(&mut output);
        }
        Census::movement("register publish", self.exports.len(), 0);
        #[cfg(test)]
        inspect::column(inspect::ColumnEvent::Publish(self.exports.len()));
        output
    }
}

// A selector, predicate or cell reads a fixed selection, possibly in
// several waves. Share columns between the constituent Lane calls, with
// separate environments on the two sides of a demand or ordered commit.
pub(super) struct Layout {
    pub repeated: bool,
    width: usize,
    programs: HashMap<u64, Arguments>,
    reference: Option<Reg>,
    members: Box<[Reg]>,
    receivers: Box<[Receiver]>,
}

// Group independent named reads at link time. A patch through this
// receiver also needs its untouched siblings, in their original order.
// A replacing expression only needs the requested columns.
struct Receiver {
    root: Key,
    reads: Vec<(usize, Key)>,
    projection: Option<bindings::Projection>,
}

impl Receiver {
    fn link(step: &Action) -> Box<[Self]> {
        let Op::Compute(op) = &step.op else {
            return Box::default();
        };
        if op.program.shared()
            || op.program.root()
            || step.map.as_ref().is_some_and(|m| m.name.is_some())
        {
            return Box::default();
        }
        #[derive(Default)]
        struct Group {
            reads: Vec<(usize, Key)>,
            patch: bool,
        }
        let mut groups = HashMap::<&str, Group>::default();
        for (column, path) in op.program.reads().enumerate() {
            if let Some((root, key)) = path.split_once('.') {
                if DotPath::plain(root) && !root.starts_with('$') && DotPath::plain(key) {
                    groups
                        .entry(root)
                        .or_default()
                        .reads
                        .push((column, key.into()));
                }
            }
        }
        if groups.is_empty() {
            return Box::default();
        }
        // Never substitute a projection for a whole receiver or for an
        // overlapping deeper read. Scan the linked operands once.
        for path in op.program.reads() {
            let root = match path.split_once('.') {
                Some((_, key)) if DotPath::plain(key) => continue,
                Some((root, _)) => root,
                None => path,
            };
            groups.remove(root);
        }
        // Anonymous maps patch each item before collecting and prefixing.
        // A prefixed ordinary patch writes in the enclosing record instead.
        if step.publish.mode == Write::Patch && (step.map.is_some() || step.publish.path.is_none())
        {
            for path in &op.outputs {
                if let Some((root, _)) = path.split_once('.') {
                    if let Some(group) = groups.get_mut(root) {
                        group.patch = true;
                    }
                }
            }
        }
        groups
            .into_iter()
            .filter_map(|(root, Group { reads, patch })| {
                if !patch && reads.len() < 2 {
                    return None;
                }
                let projection = (!patch).then(|| {
                    let mut fields = bindings::Projection::default();
                    for (_, key) in &reads {
                        fields.add(key);
                    }
                    fields
                });
                Some(Self {
                    root: root.into(),
                    reads,
                    projection,
                })
            })
            .collect()
    }

    // A register can already refer to a computed field, a sparse
    // occurrence or a deferred date conversion. Only consume unmodified
    // member imports of the very same physical receiver.
    fn registers(&self, file: &File<'_>, args: &Arguments) {
        let member = |column: usize, key: &Key| {
            let reg = args.columns[column];
            let read = file.members.get(&reg)?;
            let (path, offset) = read.member.as_ref()?;
            (!read.normalize && file.deferred(reg) && &path[*offset..] == key.as_ref())
                .then_some(read)
        };
        let Some(first) = member(self.reads[0].0, &self.reads[0].1) else {
            return;
        };
        if first.source.len() != file.rows
            || !self.reads[1..]
                .iter()
                .all(|(i, key)| member(*i, key).is_some_and(|read| read.source.same(&first.source)))
        {
            return;
        }
        let Some(fields) = Domain::bind_receiver(&first.source, self.projection.as_ref()) else {
            return;
        };
        for (i, key) in &self.reads {
            let read = &file.members[&args.columns[*i]];
            let value = fields.fields.last_slot(key).map_or_else(
                || data::absent(file.rows),
                |slot| fields.fields[slot].1.clone(),
            );
            let _ = read.dense.set(value);
        }
        Census::domain("member register reads", self.reads.len(), 0);
    }
}

impl Layout {
    pub fn link(step: &Action, choice: &plan::ChoiceDelivery) -> Option<Arc<Self>> {
        let mut fields = HashMap::default();
        let mut programs = HashMap::default();
        let mut guards = usize::from(matches!(step.op, Op::Lookup(_)));
        let mut add = |program: &Expression| {
            guards += usize::from(program.check_receiver());
            let Some(program) = program.columns() else {
                return;
            };
            programs
                .entry(program.lane().program().id)
                .or_insert_with(|| {
                    Arguments::link(program, |key| {
                        let next = Reg(fields.len());
                        *fields.entry(Key::from(key)).or_insert(next)
                    })
                });
        };
        if let Some(Selector::Expr(program)) = &step.select {
            add(program);
        }
        if let plan::ChoiceDelivery::Switch(program) = choice {
            add(program);
        }
        if matches!(&step.op, Op::Choose(_) | Op::Assert(_) | Op::Lookup(_))
            || step.map.is_some()
            || step.select.is_some()
            || step.gate.is_some()
        {
            step.op.expressions(|program, _| add(program));
        }
        let receivers = Receiver::link(step);
        (!programs.is_empty() || !receivers.is_empty()).then(|| {
            let reference = fields.get("$").copied();
            let members = fields
                .iter()
                .filter_map(|(key, &reg)| DotPath::under(key, "$").then_some(reg))
                .collect();
            Arc::new(Self {
                repeated: guards > 1,
                width: fields.len(),
                programs,
                reference,
                members,
                receivers,
            })
        })
    }

    pub fn registers(&self) -> bool {
        !self.programs.is_empty()
    }

    // Only the private expression input is changed. The parent retains
    // the actual receiver, including its shell and any aliases, until
    // publication has established exactly which rows changed.
    pub fn prepare<'a>(
        &self,
        program: &Expression,
        data: &mut Data<'a>,
        opened: &mut Vec<data::Opened<'a>>,
    ) {
        if self.receivers.is_empty()
            || data.root().is_some()
            || data.nulls.is_some()
            || data.tracking.is_some()
            || !data.fields.record_layout()
            || program.columns().is_none() && !program.column_chain(data)
        {
            return;
        }
        for receiver in &self.receivers {
            let Some(slot) = data.fields.last_slot(&receiver.root) else {
                continue;
            };
            let source = data.fields.leaf_mut(slot);
            if source.len() != data.rows {
                continue;
            }
            let Some(fields) = Domain::bind_receiver(source, receiver.projection.as_ref()) else {
                continue;
            };
            let members = Object::record(fields);
            if receiver.projection.is_none() {
                opened.push(data::Opened::new(source.clone(), members.clone()));
            }
            *source = members;
            Census::domain("member input reads", receiver.reads.len(), 0);
        }
    }

    pub fn bind<'a>(&self, input: &Data<'a>, scratch: &mut Scratch<'a>) -> File<'a> {
        // Predicate and table slots are lazy. Unreached operands neither
        // decode a receiver nor search the input for unused columns.
        scratch.open(input.rows, self.width)
    }

    pub fn refresh<'a>(&self, input: &Data<'a>, file: &mut File<'a>) {
        file.rows = input.rows;
        file.values.fill_with(|| None);
        file.members.clear();
    }

    pub fn reference<'a>(&self, file: &mut File<'a>, value: &Leaf<'a>) {
        if let Some(reg) = self.reference {
            file.values[reg.0] = Some(value.clone());
            file.members.remove(&reg);
        }
        for &reg in &self.members {
            file.values[reg.0] = None;
            file.members.remove(&reg);
        }
    }

    pub fn arguments<'a>(
        &self,
        program: &Expression,
        file: &mut File<'a>,
        data: &Data<'a>,
        header: Option<kernel::HeaderArgument<'_, 'a>>,
        checked: Option<&expression::Positions>,
        index: Option<&bindings::Index>,
        access: data::RowAccess<'_>,
    ) -> Option<&Arguments> {
        let args = self.programs.get(&program.lane().program().id)?;
        let mut positions = None;
        for (i, &reg) in args.columns.iter().enumerate() {
            if header.is_some_and(|header| header.replaces(i)) {
                continue;
            }
            if file.values[reg.0].is_none() && !file.members.contains_key(&reg) {
                if let Some(index) = index {
                    file.values[reg.0] = Some(index.bind_field(data, program.key(i)));
                    Census::domain("writer operand imports", 1, 0);
                    continue;
                }
                let reads: &expression::Positions = match checked {
                    Some(checked) => checked,
                    None => positions.get_or_insert_with(|| program.positions(data)),
                };
                file.import(reg, program.key(i), data, &reads[i], access);
            }
        }
        Some(args)
    }
}

#[cfg(test)]
mod access_tests {
    use super::*;

    #[test]
    fn member_lengths_follow_replacements_until_an_ordinary_read_lends_the_receiver() {
        use inspect::ColumnEvent::Domain;
        use serde_json::json;
        use zen_expression::lane::{Column, LaneRunner, LengthInput, LengthView, Values};

        let live = Variable::from(json!({"items":[0]}));
        let mut file = Scratch::default().open(1, 1);
        let reg = Reg(0);
        file.member(reg, Leaf::Any(Rc::from([live.clone()])), "items".into(), 0);
        fn lengths<'a>(file: &File<'a>) -> Leaf<'a> {
            file.projected(Reg(0), None, data::MemberUse::Length)
        }
        assert_eq!(lengths(&file).materialize(0).to_value(), json!([0]));
        live.dot_insert("items", json!([1, 2]).into());
        assert_eq!(lengths(&file).materialize(0).to_value(), json!([1, 2]));
        live.as_object().unwrap().borrow_mut().remove_str("items");
        assert!(!lengths(&file).present_at(0));
        let text = "2025-03-22T13:15:00+02:00";
        live.dot_insert("items", zen_expression::DateValue::from_text(text).unwrap());
        file.members.get_mut(&reg).unwrap().normalize = true;
        assert_eq!(lengths(&file).materialize(0).to_value(), text);
        live.dot_insert("items", json!([3]).into());
        assert_eq!(lengths(&file).materialize(0).to_value(), json!([3]));
        assert!(file.deferred(reg));

        let values = Column::new(Values::I64(&[7]));
        let items = Column::new(Values::List {
            offsets: &[0, 1],
            child: (&values).into(),
        });
        let fields = [("items", items)];
        let parent = Column::new(Values::Struct {
            fields: &fields,
            len: 1,
        });
        let input = Column::new(Values::Dict {
            keys: &[0, 0],
            values: (&parent).into(),
        });
        let mut file = Scratch::default().open(2, 1);
        file.member(reg, Leaf::input(input, 2), "items".into(), 0);
        let _view = lengths(&file);
        assert!(file.deferred(reg));
        let arrays = file.get(reg);
        // A raw materialize() decodes a detached native snapshot. The
        // ordinary Lane operand lends only the rows this issue reaches.
        let runner = LaneRunner::new();
        let owner = runner.packed_owner();
        inspect::record_columns();
        let first = arrays.lane_rows(owner, Some(&[0]))[0].as_array().unwrap();
        let opened = inspect::columns();
        assert_eq!(
            opened
                .iter()
                .filter(|event| matches!(event, Domain("irregular native list rows", 1)))
                .count(),
            1,
            "{opened:?}"
        );
        first.borrow_mut().push(Variable::Null);
        inspect::record_columns();
        let projected = lengths(&file);
        let view = projected.live_lengths(owner).expect("lent member");
        assert!(matches!(view.length_input(0), LengthInput::Items(2)));
        assert!(matches!(view.length_input(1), LengthInput::Items(1)));
        let log = inspect::columns();
        assert!(log.contains(&Domain("packed live lengths", 1)));
        assert!(
            !log.iter().any(|event| matches!(
                event,
                Domain(
                    "native list materialized"
                        | "irregular native list rows"
                        | "packed object adapter",
                    _
                )
            )),
            "{log:?}"
        );
        let values = projected.lane_rows(owner, None);
        assert_eq!(values[0].to_value(), json!([7, null]));
        assert_eq!(values[1].to_value(), json!([7]));
        assert!(Rc::ptr_eq(&values[0].as_array().unwrap(), &first));
        assert!(Rc::ptr_eq(
            &arrays.lane_rows(owner, Some(&[0]))[0].as_array().unwrap(),
            &first
        ));
    }

    #[test]
    fn whole_register_imports_lend_children_in_borrowed_coordinates() {
        use crate::compiled::leaf::Records;
        use zen_expression::lane::LaneRunner;

        let items = Leaf::Records(Rc::new(Records::new(
            1,
            vec![0, 1],
            vec![1],
            vec![("v".into(), Leaf::nulls(1), Rc::from([1]))],
            None,
        )))
        .pick(&Rc::from([0, 0]));
        let runner = LaneRunner::new();
        let owner = runner.packed_owner();
        let held = items.lane_rows(owner, None);
        let second = held[1].as_array().unwrap();
        second.borrow_mut().clear();
        // A base plus locals cannot be represented by a borrowed record.
        let input = Data::from_fields(
            2,
            vec![
                (
                    "".into(),
                    Leaf::Any(Rc::from([
                        Variable::empty_object(),
                        Variable::empty_object(),
                    ])),
                ),
                ("items".into(), items),
            ],
        );
        let order = Rc::<[usize]>::from([1, 0, 1]);
        let selected = input.borrow_rows(&order);
        let mut file = Scratch::default().open(order.len(), 1);
        let reg = Reg(0);
        file.import(
            reg,
            &"".into(),
            &selected,
            &data::Read::Whole,
            data::RowAccess::Lane(&runner),
        );
        for (i, &row) in order.iter().enumerate() {
            let actual = file
                .get(reg)
                .materialize(i)
                .dot("items")
                .unwrap()
                .as_array()
                .unwrap();
            assert!(Rc::ptr_eq(&actual, &held[row].as_array().unwrap()));
        }
    }

    #[test]
    fn deferred_member_reads_borrow_the_original_selected_receiver() {
        use crate::compiled::leaf::Records;
        use zen_expression::lane::{LengthInput, LengthView};

        let items = Leaf::Records(Rc::new(Records::new(
            1,
            vec![0, 1],
            vec![1],
            vec![("x".into(), Leaf::nulls(1), Rc::from([1]))],
            None,
        )))
        .pick(&Rc::from([0, 0]));
        let owner = Rc::new(());
        let held = items.lane_rows(&owner, None);
        let second = held[1].as_array().unwrap();
        second.borrow_mut().clear();
        let parent = Data::one("items".into(), items).history_object();
        let mut file = Scratch::default().open(2, 1);
        let reg = Reg(0);
        file.member(reg, parent, "items".into(), 0);
        let at = Rc::<[usize]>::from([1, 0, 1]);
        let sizes = file.projected(reg, Some(&at), data::MemberUse::Length);
        let view = sizes.live_lengths(&owner).unwrap();
        assert!(matches!(view.length_input(0), LengthInput::Items(0)));
        assert!(matches!(view.length_input(1), LengthInput::Items(1)));
        assert!(matches!(view.length_input(2), LengthInput::Items(0)));
        let field = file.projected(reg, Some(&at), data::MemberUse::Value);
        let values = field.lane_rows(&owner, None);
        for (i, &source) in at.iter().enumerate() {
            assert!(Rc::ptr_eq(
                &values[i].as_array().unwrap(),
                &held[source].as_array().unwrap()
            ));
        }
        assert!(file.deferred(reg));
    }

    #[test]
    fn a_register_export_cannot_replace_two_occurrences_of_one_key() {
        let mut block = Block::default();
        block.exports.insert(Key::from("x"), Reg(0));
        let one = Data::one("x".into(), Leaf::nulls(1));
        let duplicate = Data::from_fields(
            1,
            vec![("x".into(), Leaf::nulls(1)), ("x".into(), Leaf::nulls(1))],
        );
        assert!(block.admit(&one, None, false).is_some());
        assert!(block.admit(&duplicate, None, false).is_none());
    }

    #[test]
    fn layout_reuse_never_proves_the_shape_of_a_different_selection() {
        let block = Block {
            replace: true,
            ..Block::default()
        };
        let input = Data::whole(vec![
            Variable::empty_object(),
            Variable::Bool(true),
            Variable::Null,
        ]);
        assert!(block.admit(&input, Some(&[0, 2]), false).is_some());
        assert!(block.admit(&input, Some(&[1]), false).is_none());
        assert!(block.admit(&input, None, false).is_none());
        assert!(block.admit(&input, Some(&[2, 0, 0]), false).is_some());
    }
}
