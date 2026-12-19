//! Physical column operands for a run of instructions with one row domain.
//! Slot numbers name whole records only at the edges. A new definition of
//! the same field always receives a different register, including in-place
//! policy writes. Only the last visible version escapes the block.
mod branches;
pub(in crate::compiled::runtime) use branches::{Branch, Masked};

use super::scratch::Bound;
use super::*;
use crate::compiled::leaf::{Bits, Leaf};
use ahash::{HashMap, HashSet};
use zen_types::path::DotPath;

#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Reg(pub(super) usize);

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
        suppress: bool,
    ) -> Vec<Leaf<'a>> {
        kernel.evaluate(
            program,
            kernel::Inputs::Registers(file, self),
            &Bound::blank(file.rows, selection),
            stage,
            suppress,
        )
    }
}

#[derive(Clone, Copy)]
enum StoreMode {
    Direct,
    Merge(Option<Reg>),
    Nested,
}

struct Store {
    reg: Reg,
    // Only the first definition of a visible path allocates its position.
    // It exports the final version, which can be a later definition.
    publish: Option<Reg>,
    // A top-level patch reads the old field even if the expression does
    // not. Merge before any subsequent read, including equality and nulls.
    mode: StoreMode,
}

pub(super) struct Issue {
    project: Vec<(Reg, Key, Reg)>,
    inputs: Arguments,
    // When a patch may merge a pre-existing value, retain the original
    // stage bindings. They share the same versions, stores and lifetime.
    stages: Vec<Arguments>,
    outputs: Vec<Store>,
    group_patch: bool,
    retire: Vec<Reg>,
}

#[derive(Default)]
struct Linear {
    reject: bool,
    objects: layout::Slots,
    separate: layout::Slots,
    overwritten: smallvec::SmallVec<[(usize, Reg); 2]>,
}

#[derive(Default)]
pub(super) struct Block {
    admission: layout::Site<Linear>,
    operands: layout::Site<layout::Reads>,
    pub probes: observation::ProbePlan,
    pub inplace: bool,
    imports: HashMap<Key, Reg>,
    optional: HashSet<Reg>,
    // A non-optional merge has a live register even when its value is
    // absent. Otherwise only an exact optional import forces staged issue.
    guards: Vec<(usize, Option<Vec<Key>>)>,
    missing: Option<Reg>,
    // Guard the assumptions used to resolve paths before executing Lane.
    destinations: HashMap<Key, bool>,
    ancestors: HashSet<Prefix>,
    retain: HashSet<Key>,
    pub issues: Vec<Issue>,
    registers: usize,
    replace: bool,
    // From the last replacement onward, only insertion order and final
    // values escape. Earlier overwritten payloads need not stay resident.
    visible: usize,
    exports: HashMap<Key, Reg>,
    repeated: bool,
    dotted_patch: bool,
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
    plan: Block,
    // Reads of a projected path share one import or projection until a
    // write to that path or an ancestor invalidates the binding.
    reads: HashMap<Key, Reg>,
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
            self.reads.insert(Key::from(key), reg);
            reg
        };
        self.last[reg.0] = self.plan.issues.len();
        reg
    }

    fn push(&mut self, op: &Instruction) -> bool {
        if !op.schedule.linear() {
            return false;
        }
        let step = &op.step;
        let Op::Compute(c) = &step.action.op else {
            unreachable!("linear schedule");
        };
        let mode = step.action.publish.mode;
        if mode != Write::Replace
            && (self.plan.dotted_patch
                && c.outputs.iter().any(|k| self.plan.exports.contains_key(k))
                || mode == Write::Patch
                    && self.plan.repeated
                    && c.outputs.iter().any(|k| k.contains('.')))
        {
            return false;
        }
        if self.plan.dotted_patch
            && mode == Write::Assign
            && c.outputs.iter().any(|key| key.contains('.'))
        {
            // A preceding nested patch may have collapsed the destination
            // to a shared parent. Recheck assignment after publication.
            return false;
        }
        // Reading a constructed parent, writing through a previously
        // computed receiver or forwarding a recursively merged patch calls
        // for a publication boundary. Reads *below* a result are projections.
        let fields = &self.plan.exports;
        if c.program
            .reads()
            .any(|k| fields.keys().any(|w| DotPath::under(w, k)))
            || mode != Write::Replace
                && c.outputs.iter().any(|k| {
                    fields.keys().any(|w| DotPath::nested(w, k))
                        || (mode == Write::Patch
                            && (op.fusion.is_some() || k.contains('.'))
                            && fields.contains_key(k))
                })
        {
            return false;
        }
        let mut project = Vec::new();
        let inputs = Arguments::link(c.program.columns().expect("linear inputs"), |key| {
            self.read(key, &mut project)
        });
        if !self.plan.replace {
            self.plan.retain.extend(step.retain.iter().cloned());
        }
        if mode == Write::Replace {
            self.reads.clear();
            self.plan.exports.clear();
            self.plan.replace = true;
            self.plan.repeated = false;
            self.plan.dotted_patch = false;
            self.plan.visible = self.plan.issues.len();
        }
        let mut outputs = Vec::with_capacity(c.outputs.len());
        let mut stages = Vec::new();
        let guarded = mode == Write::Patch
            && !self.plan.replace
            && op.fusion.is_some()
            && c.outputs.iter().any(|k| !k.contains('.'));
        let mut group_patch = false;
        for (i, key) in c.outputs.iter().enumerate() {
            if guarded {
                let Op::Compute(stage) = &op.stages()[i].action.op else {
                    unreachable!()
                };
                stages.push(Arguments::link(
                    stage.program.columns().expect("fused inputs"),
                    |k| self.read(k, &mut project),
                ));
            }
            let dotted = mode == Write::Patch && key.contains('.');
            self.plan.dotted_patch |= dotted;
            if !self.plan.replace {
                self.plan.ancestors.extend(Prefix::ancestors(key));
                *self.plan.destinations.entry(key.clone()).or_default() |= dotted;
            }
            let store = if dotted {
                group_patch = op.fusion.is_none();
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
            self.reads.retain(|path, _| !DotPath::nested(path, key));
            self.reads.insert(key.clone(), reg);
            let first = self.plan.exports.insert(key.clone(), reg).is_none();
            self.plan.repeated |= !first;
            outputs.push(Store {
                reg,
                mode: store,
                publish: first.then_some(reg),
            });
        }
        if guarded {
            let mut paths = Some(Vec::new());
            for (store, key) in outputs.iter().zip(&c.outputs) {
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
            stages,
            outputs,
            group_patch,
            retire: vec![],
        });
        true
    }

    fn finish(mut self, code: &[Instruction]) -> Block {
        self.plan.probes = observation::ProbePlan::link(code.iter().flat_map(Instruction::sources));
        self.plan.inplace =
            code[0].step.plan.input.direct().0 == code.last().unwrap().step.action.dst;
        self.plan.registers = self.last.len();
        for (issue, op) in self
            .plan
            .issues
            .iter_mut()
            .zip(code)
            .skip(self.plan.visible)
        {
            let Op::Compute(c) = &op.step.action.op else {
                unreachable!()
            };
            for (store, key) in issue.outputs.iter_mut().zip(&c.outputs) {
                if store.publish.is_some() {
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
                    if prev.fork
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
                let block = alloc.finish(&code[pc..end]);
                code[pc].block = Some(Box::new(block));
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
                if self.ancestors.contains(key.as_ref())
                    || self.destinations.get(key) == Some(&true)
                    || key.match_indices('.').any(|(at, _)| {
                        self.destinations.contains_key(&key[..at])
                            || self.retain.contains(&key[..at])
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
                        if self.dotted_patch || data.fields.first_slot(key) != Some(slot) {
                            plan.reject = true;
                            break;
                        }
                        plan.overwritten.push((slot, reg));
                    }
                }
                if self.retain.iter().any(|path| DotPath::within(path, key)) {
                    plan.objects.push(slot);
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

    fn admit(&self, data: &Data<'_>, selected: Option<&[usize]>) -> Option<layout::Bound<Linear>> {
        if data.nulls.is_some()
            || data.tracking.is_some()
            || self.dotted_patch && !self.replace && data.order.is_some()
        {
            return None;
        }
        if let Some(root) = data.root() {
            // An opaque record can supply read-only imports. Only the
            // active receivers can fault on an ordinary Lane name read.
            let irregular = |i| root.read().shape(i).irregular();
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
        let plan = self.layout(data);
        (!plan.reject
            && !plan
                .objects
                .iter()
                .any(|&i| data.fields[i].1.reconstructs_object()))
        .then_some(plan)
    }
}

// Admission consumes the actual selection. Only a dense writer can use
// its guarded prefix in place of a block layout. The same index is lent
// to imports, probes and publication for the lifetime of this issue.
enum Access<'s> {
    Independent(layout::Bound<Linear>),
    Indexed(&'s mut bindings::Index),
}

pub(super) struct BoundBlock<'p, 'a, 's> {
    code: &'p [Instruction],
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
        let code = &code[..block.issues.len()];
        let index = scope
            .filter(|_| selected.is_none() && !block.replace && block.optional.is_empty())
            .and_then(|scope| scope.refresh(input));
        let access = match index {
            Some(index) => Access::Indexed(index),
            None => {
                let Some(layout) = block.admit(input, selected.map(AsRef::as_ref)) else {
                    layout::count("linear layout rejected", 1);
                    return None;
                };
                Access::Independent(layout)
            }
        };
        let input = match selected {
            Some(rows) => input.pick(rows),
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

    pub fn into_input(self) -> Data<'a> {
        self.input
    }

    pub fn code(&self) -> &'p [Instruction] {
        self.code
    }

    pub fn open(
        mut self,
        view: &mut observation::View<'a>,
        host: &dyn Host,
        trace: bool,
        enhanced: bool,
        scratch: &mut Scratch<'a>,
    ) -> (Live<'p, 'a, 's>, Option<observation::Probes<'a>>) {
        if matches!(self.code[0].step.plan.input, plan::Input::Join(..)) {
            self.input = execute::joined(self.input, view);
        }
        let (plan, index) = match self.access {
            Access::Independent(plan) => (Some(plan), None),
            Access::Indexed(index) => (None, Some(index)),
        };
        let probes = (trace && self.block.probes.needed(view)).then(|| {
            observation::Probes::open(
                &self.block.probes,
                &self.input,
                &self.input,
                view,
                index.as_deref(),
                host,
                enhanced,
            )
        });
        let live = self.block.open(self.code, self.input, plan, index, scratch);
        (live, probes)
    }
}

pub(super) fn width(op: &Instruction) -> usize {
    let file = op.step.inputs.as_ref().map_or(0, |layout| layout.width);
    let straight = op.block.as_ref().map_or(0, |b| b.registers);
    let masked = op.branch.as_ref().map_or(0, |b| b.registers);
    file.max(straight).max(masked)
}

#[derive(Default)]
pub(super) struct Scratch<'a> {
    width: usize,
    values: Vec<Option<Leaf<'a>>>,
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
        File { rows, values }
    }

    pub fn release(&mut self, mut file: File<'a>) {
        // Discard optional imports and live registers even on a fault.
        file.values.clear();
        self.values = file.values;
    }
}

pub(super) struct File<'a> {
    pub rows: usize,
    values: Vec<Option<Leaf<'a>>>,
}

impl<'a> File<'a> {
    pub fn get(&self, reg: Reg) -> &Leaf<'a> {
        self.values[reg.0]
            .as_ref()
            .expect("retired column register")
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
        scratch: &mut Scratch<'a>,
    ) -> Self {
        let mut file = scratch.open(data.rows, registers);
        let values = &mut file.values;
        if let Some(index) = index {
            Census::domain("writer register imports", imports.len(), 0);
            for (key, &reg) in imports {
                if !optional.contains(&reg) {
                    values[reg.0] = Some(index.bind_field(data, key));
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
                values[reg.0] = Some(data.materialize_operand(key, read));
                #[cfg(test)]
                inspect::column(inspect::ColumnEvent::Bind(key.clone(), reg));
            }
        }
        if let Some(reg) = missing {
            values[reg.0] = Some(data::absent(data.rows));
        }
        file
    }
}

// Untouched columns have no register traffic. Keep them only when the
// function's next consumer can see them. Remove overwritten payloads now,
// retaining positions and, only for sparse updates, their presence masks.
pub(super) struct Live<'p, 'a, 's> {
    block: &'p Block,
    code: &'p [Instruction],
    index: Option<&'s mut bindings::Index>,
    file: File<'a>,
    carry: Data<'a>,
    overwritten: smallvec::SmallVec<[(usize, Key, Reg); 2]>,
    separate: layout::Slots,
}

impl<'a> Live<'_, 'a, '_> {
    pub fn parts(&self, i: usize) -> usize {
        if self.separate.binary_search(&i).is_ok() {
            self.block.issues[i].stages.len()
        } else {
            1
        }
    }

    pub fn issue(
        &mut self,
        i: usize,
        part: Option<usize>,
        kernel: &mut Kernel<'_, 'a>,
        active: Option<&Rc<[usize]>>,
    ) -> observation::Writes<'a> {
        let (block, code) = (self.block, self.code);
        let op = &code[i];
        let step = part.map_or(&op.step, |n| &op.stages()[n]);
        block.issue(i, part, self, step, kernel, active)
    }

    pub fn publish(self, scratch: &mut Scratch<'a>, demand: Option<&bindings::Return>) -> Data<'a> {
        self.block.publish(self, scratch, demand)
    }

    pub fn discard(self, scratch: &mut Scratch<'a>) {
        scratch.release(self.file);
    }
}

impl Block {
    fn open<'p, 'a, 's>(
        &'p self,
        code: &'p [Instruction],
        data: Data<'a>,
        plan: Option<layout::Bound<Linear>>,
        index: Option<&'s mut bindings::Index>,
        scratch: &mut Scratch<'a>,
    ) -> Live<'p, 'a, 's> {
        let file = File::bind(
            &data,
            &self.operands,
            &self.imports,
            &self.optional,
            self.missing,
            self.registers,
            index.as_deref(),
            scratch,
        );
        Census::movement("register block", file.rows, 0);
        // Independent exact assignments keep their existing positions.
        // Leave the carry intact and commit by slot at the block boundary.
        if index.is_some() {
            debug_assert!(!self.replace && self.optional.is_empty());
            return Live {
                file,
                carry: data,
                overwritten: Default::default(),
                separate: Default::default(),
                block: self,
                code,
                index,
            };
        }
        let mut carry = if self.replace {
            Data::empty(data.rows)
        } else {
            data
        };
        let mut overwritten = smallvec::SmallVec::<[(usize, Key, Reg); 2]>::new();
        let mut ordered = self.repeated;
        if let Some(plan) = &plan {
            for &(slot, reg) in &plan.overwritten {
                let (key, leaf) = &carry.fields[slot];
                overwritten.push((slot, key.clone(), reg));
                ordered |= leaf.presence(carry.rows).is_some();
            }
        }
        if ordered && carry.order.is_none() {
            carry.order = Some(carry.slots());
        }
        if !overwritten.is_empty() {
            // Compact surviving payloads without searching the export map.
            let mut removed = overwritten.iter().peekable();
            let mut at = 0;
            carry.fields.retain(|_| {
                let take = removed.next_if(|entry| entry.0 == at).is_some();
                at += 1;
                !take
            });
        }
        Live {
            file,
            carry,
            overwritten,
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
        live: &mut Live<'_, 'a, '_>,
        step: &LinkedStep,
        kernel: &mut Kernel<'_, 'a>,
        active: Option<&Rc<[usize]>>,
    ) -> observation::Writes<'a> {
        let file = &mut live.file;
        let issue = &self.issues[i];
        let Op::Compute(c) = &step.action.op else {
            unreachable!()
        };
        if part.unwrap_or(0) == 0 {
            for &(src, ref path, dst) in &issue.project {
                file.values[dst.0] = Some(Data::materialize_member(file.get(src), path));
                #[cfg(test)]
                inspect::column(inspect::ColumnEvent::Project {
                    source: src,
                    path: path.clone(),
                    dst,
                });
            }
        }
        let (inputs, outputs) = match part {
            None => (&issue.inputs, issue.outputs.as_slice()),
            Some(n) => (&issue.stages[n], &issue.outputs[n..=n]),
        };
        let count = active.map_or(file.rows, |s| s.len());
        Census::movement("register issue", count, 0);
        #[cfg(test)]
        inspect::issue(step);
        let values = inputs.evaluate(
            kernel,
            &c.program,
            file,
            active.map(|rows| rows.as_ref()),
            0,
            false,
        );
        #[cfg(test)]
        inspect::column(inspect::ColumnEvent::Issue {
            reads: inputs.columns.to_vec(),
            writes: outputs.iter().map(|s| s.reg).collect(),
            rows: count,
        });
        debug_assert_eq!(values.len(), outputs.len());
        let mut observed = observation::Writes::default();
        for ((store, mut value), key) in outputs.iter().zip(values).zip(&c.outputs) {
            if let Some(active) = active {
                value = Leaf::scattered(value, active.clone(), file.rows);
            }
            if kernel.trace {
                observed.raw.push(value.clone());
            }
            if let StoreMode::Merge(merge) = store.mode {
                let old = merge.and_then(|reg| file.values[reg.0].as_ref());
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
                for (_, mask) in slots.iter_mut().filter(|(k, _)| k == key) {
                    for (was, now) in Rc::make_mut(mask).iter_mut().zip(&mut added) {
                        *was &= *now;
                        *now &= !*was;
                    }
                }
                if !Bits::none(&added) {
                    slots.push((key.clone(), added.into()));
                }
            }
            file.values[store.reg.0] = Some(value);
        }
        if part.is_some_and(|n| n + 1 < issue.stages.len()) {
            return observed;
        }
        let mut retired = 0;
        for &reg in &issue.retire {
            if file.values[reg.0].take().is_some() {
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
        if self.dotted_patch {
            return None;
        }
        let mut stores = Vec::with_capacity(self.exports.len());
        for (issue, op) in self.issues.iter().zip(code).skip(self.visible) {
            let Op::Compute(c) = &op.step.action.op else {
                unreachable!()
            };
            for (store, key) in issue.outputs.iter().zip(&c.outputs) {
                if let Some(reg) = store.publish {
                    stores.push((key.clone(), reg));
                }
            }
        }
        Some(Exports(stores))
    }

    fn publish<'a>(
        &self,
        mut live: Live<'_, 'a, '_>,
        scratch: &mut Scratch<'a>,
        demand: Option<&bindings::Return>,
    ) -> Data<'a> {
        let mut output = live.carry;
        let mut index = live.index;
        for (at, key, reg) in live.overwritten {
            output.fields.insert(at, (key, live.file.take(reg)));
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
        for (issue, op) in self.issues.iter().zip(live.code).skip(self.visible) {
            let Op::Compute(c) = &op.step.action.op else {
                unreachable!()
            };
            let mut group = Vec::new();
            for (store, key) in issue.outputs.iter().zip(&c.outputs) {
                let Some(reg) = store.publish else { continue };
                let Some(value) = live.file.values[reg.0].take() else {
                    continue;
                };
                if let Some(index) = index.as_deref_mut() {
                    index.store(&mut output, key.clone(), value);
                } else if issue.group_patch {
                    group.push((key.clone(), value));
                } else if matches!(store.mode, StoreMode::Nested) {
                    output = output.patch(&Data::one(key.clone(), value));
                } else {
                    output.fields.push((key.clone(), value));
                }
            }
            if !group.is_empty() {
                output = output.patch(&Data::from_fields(output.rows, group));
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
}

impl Layout {
    pub fn link(step: &Action) -> Option<Arc<Self>> {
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
        if matches!(&step.op, Op::Choose(_) | Op::Assert(_) | Op::Lookup(_))
            || step.map.is_some()
            || step.select.is_some()
            || step.gate.is_some()
        {
            step.op.expressions(|program, _| add(program));
        }
        (!programs.is_empty()).then(|| {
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
            })
        })
    }

    pub fn bind<'a>(&self, input: &Data<'a>, scratch: &mut Scratch<'a>) -> File<'a> {
        // Predicate and table slots are lazy. Unreached operands neither
        // decode a receiver nor search the input for unused columns.
        scratch.open(input.rows, self.width)
    }

    pub fn refresh<'a>(&self, input: &Data<'a>, file: &mut File<'a>) {
        file.rows = input.rows;
        file.values.fill_with(|| None);
    }

    pub fn reference<'a>(&self, file: &mut File<'a>, value: &Leaf<'a>) {
        if let Some(reg) = self.reference {
            file.values[reg.0] = Some(value.clone());
        }
        for &reg in &self.members {
            file.values[reg.0] = None;
        }
    }

    pub fn arguments<'a>(
        &self,
        program: &Expression,
        file: &mut File<'a>,
        data: &Data<'a>,
    ) -> Option<&Arguments> {
        let args = self.programs.get(&program.lane().program().id)?;
        let mut positions = None;
        for (i, (key, &reg)) in program.reads().zip(&args.columns).enumerate() {
            file.values[reg.0].get_or_insert_with(|| {
                let reads = positions.get_or_insert_with(|| program.positions(data));
                data.materialize_operand(key, &reads[i])
            });
        }
        Some(args)
    }
}

#[cfg(test)]
mod access_tests {
    use super::*;

    #[test]
    fn a_register_export_cannot_replace_two_occurrences_of_one_key() {
        let mut block = Block::default();
        block.exports.insert(Key::from("x"), Reg(0));
        let one = Data::one("x".into(), Leaf::nulls(1));
        let duplicate = Data::from_fields(
            1,
            vec![("x".into(), Leaf::nulls(1)), ("x".into(), Leaf::nulls(1))],
        );
        assert!(block.admit(&one, None).is_some());
        assert!(block.admit(&duplicate, None).is_none());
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
        assert!(block.admit(&input, Some(&[0, 2])).is_some());
        assert!(block.admit(&input, Some(&[1])).is_none());
        assert!(block.admit(&input, None).is_none());
        assert!(block.admit(&input, Some(&[2, 0, 0])).is_some());
    }
}
