//! Physical column operands for a run of instructions with one row domain.
//! Slot numbers name whole records only at the edges. A new definition of
//! the same field always receives a different register, including in-place
//! policy writes. Only the last visible version escapes the block.
mod branches;
pub(in crate::compiled::runtime) use branches::Branch;

use super::scratch::Bound;
use super::*;
use crate::compiled::leaf::{Bits, Leaf};
use ahash::{HashMap, HashSet};
use smallvec::SmallVec;
use zen_expression::lane::Binding;
use zen_types::path::DotPath;

pub(super) type Reg = usize;

// Lane's site indices and specialization keys are different namespaces.
// Both point into the same compact argument vector.
pub(super) struct Arguments {
    pub columns: Vec<(Key, Reg)>,
    sites: Vec<Binding>,
    hints: Vec<Binding>,
}

impl Arguments {
    pub fn link(program: &LaneProgram, mut resolve: impl FnMut(&str) -> Reg) -> Self {
        let p = program.program();
        let mut columns = Vec::<(Key, Reg)>::new();
        let mut sites = Vec::with_capacity(p.sites as usize);
        for key in p.read_sites() {
            let Some(key) = key else {
                sites.push(Binding::Row);
                continue;
            };
            let index = columns
                .iter()
                .position(|(k, _)| &**k == key)
                .unwrap_or_else(|| {
                    columns.push((Key::from(key), resolve(key)));
                    columns.len() - 1
                });
            sites.push(Binding::Column(index));
        }
        let hints = p
            .keys
            .iter()
            .map(|key| {
                columns
                    .iter()
                    .position(|(k, _)| &**k == key.as_str())
                    .map_or(Binding::Row, Binding::Column)
            })
            .collect();
        Self {
            columns,
            sites,
            hints,
        }
    }

    pub fn evaluate<'a>(
        &self,
        kernel: &mut Kernel<'_, 'a>,
        program: &LaneProgram,
        file: &File<'a>,
        selection: Option<&[usize]>,
        stage: usize,
        suppress: bool,
    ) -> Vec<Leaf<'a>> {
        let leaves: SmallVec<[(&str, Leaf<'a>); 4]> = self
            .columns
            .iter()
            .map(|(key, reg)| (key.as_ref(), file.get(*reg).clone()))
            .collect();
        kernel.evaluate(
            program,
            &leaves,
            &self.sites,
            Some(&self.hints),
            &Bound::blank(file.rows),
            selection,
            stage,
            suppress,
        )
    }
}

struct Store {
    reg: Reg,
    // Only the first definition of a visible path allocates its position.
    // It exports the final version, which can be a later definition.
    publish: Option<Reg>,
    // A top-level patch reads the old field even if the expression does
    // not. Merge before any subsequent read, including equality and nulls.
    merge: Option<Reg>,
}

pub(super) struct Issue {
    project: Vec<(Reg, Key, Reg)>,
    inputs: Arguments,
    // When a patch may merge a pre-existing value, retain the original
    // stage bindings. They share the same versions, stores and lifetime.
    stages: Vec<Arguments>,
    outputs: Vec<Store>,
    retire: Vec<Reg>,
}

#[derive(Default)]
pub(super) struct Block {
    imports: HashMap<Key, Reg>,
    optional: HashSet<Reg>,
    missing: Option<Reg>,
    // Guard the assumptions used to resolve paths before executing Lane.
    destinations: HashMap<Key, bool>,
    ancestors: HashSet<Key>,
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
        let reg = self.last.len();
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
                self.last[base] = self.plan.issues.len();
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
        self.last[reg] = self.plan.issues.len();
        reg
    }

    fn push(&mut self, op: &Instruction, receivers: &[Key]) -> bool {
        let step = &op.step;
        let Op::Compute(c) = &step.op else {
            return false;
        };
        let p = c.program.program();
        if step.src.direct().is_none()
            || step.select.is_some()
            || step.map.is_some()
            || step.gate.is_some()
            || step.history
            || step.remember.is_some()
            || !step.needs.is_empty()
            || !step.expose.is_empty()
            || step.publish.path.is_some()
            || step.terminal
            || p.needs_scope()
            || p.shared_writes
            || p.draws
            || !p.timeless()
            || c.outputs.len() != p.output_count()
            || c.outputs.iter().any(|path| {
                path.split('.').any(str::is_empty)
                    || receivers
                        .iter()
                        .any(|r| r.is_empty() || DotPath::overlaps(path, r))
            })
        {
            return false;
        }
        let mode = step.publish.mode;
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
        if p.reads()
            .any(|k| k.is_empty() || fields.keys().any(|w| DotPath::under(w, k)))
            || mode != Write::Replace
                && c.outputs.iter().any(|k| {
                    fields.keys().any(|w| DotPath::nested(w, k))
                        || (mode == Write::Patch
                            && (!op.stages.is_empty() || k.contains('.'))
                            && fields.contains_key(k))
                })
        {
            return false;
        }
        let mut project = Vec::new();
        let inputs = Arguments::link(&c.program, |key| self.read(key, &mut project));
        debug_assert!(!p.needs_rows(&inputs.sites));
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
            && !op.stages.is_empty()
            && c.outputs.iter().any(|k| !k.contains('.'));
        for (i, key) in c.outputs.iter().enumerate() {
            if guarded {
                let Op::Compute(stage) = &op.stages[i].op else {
                    unreachable!()
                };
                stages.push(Arguments::link(&stage.program, |k| {
                    self.read(k, &mut project)
                }));
            }
            let dotted = mode == Write::Patch && key.contains('.');
            self.plan.dotted_patch |= dotted;
            if !self.plan.replace {
                for (at, _) in key.match_indices('.') {
                    self.plan.ancestors.insert(Key::from(&key[..at]));
                }
                *self.plan.destinations.entry(key.clone()).or_default() |= dotted;
            }
            let merge = if mode == Write::Patch && !dotted {
                if let Some(&old) = self.reads.get(key) {
                    self.last[old] = self.plan.issues.len();
                    Some(old)
                } else if !self.plan.replace {
                    // A patch-only input absent from the external schema has
                    // no buffer to allocate, gather or merge.
                    let reg = self.read(key, &mut project);
                    self.plan.optional.insert(reg);
                    Some(reg)
                } else {
                    None
                }
            } else {
                None
            };
            let reg = self.alloc();
            self.reads.retain(|path, _| !DotPath::nested(path, key));
            self.reads.insert(key.clone(), reg);
            let first = self.plan.exports.insert(key.clone(), reg).is_none();
            self.plan.repeated |= !first;
            outputs.push(Store {
                reg,
                merge,
                publish: first.then_some(reg),
            });
        }
        self.plan.issues.push(Issue {
            project,
            inputs,
            stages,
            outputs,
            retire: vec![],
        });
        true
    }

    fn finish(mut self, code: &[Instruction]) -> Block {
        self.plan.registers = self.last.len();
        for (issue, op) in self
            .plan
            .issues
            .iter_mut()
            .zip(code)
            .skip(self.plan.visible)
        {
            let Op::Compute(c) = &op.step.op else {
                unreachable!()
            };
            for (store, key) in issue.outputs.iter_mut().zip(&c.outputs) {
                if store.publish.is_some() {
                    store.publish = Some(self.plan.exports[key]);
                }
            }
        }
        for &reg in self.plan.exports.values() {
            self.last[reg] = usize::MAX;
        }
        for (reg, last) in self.last.into_iter().enumerate() {
            if let Some(issue) = self.plan.issues.get_mut(last) {
                issue.retire.push(reg);
            }
        }
        self.plan
    }
}

impl Block {
    pub fn link(code: &mut [Instruction], receivers: &[Key]) {
        let mut pc = 0;
        while pc < code.len() {
            let mut alloc = Allocator::default();
            let mut end = pc;
            while let Some(op) = code.get(end) {
                if end != pc {
                    let prev = &code[end - 1].step;
                    if prev.fork
                        || op.step.src.direct() != Some(prev.dst)
                        || (op.step.dst != prev.dst && !op.release.contains(&prev.dst))
                    {
                        break;
                    }
                }
                if !alloc.push(op, receivers) {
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

    pub fn accepts(&self, data: &Data<'_>) -> bool {
        if let Some(root) = data.root() {
            // An opaque record can supply read-only imports. An array or
            // scalar may require Lane's receiver fault under a row mask.
            if !self.replace
                || !self.destinations.is_empty()
                || data.fields.len() != 1
                || (0..data.rows)
                    .any(|i| !matches!(root.get(i), Variable::Object(_) | Variable::Null))
            {
                return false;
            }
        }
        if data.nulls.is_some()
            || data.tracking.is_some()
            || self.dotted_patch
                && !self.replace
                && (data.order.is_some()
                    || data
                        .fields
                        .iter()
                        .any(|(k, _)| self.exports.contains_key(k)))
        {
            return false;
        }
        // Only disjoint fresh patch fields may forward the raw Lane value
        // through a fused wire. Assignments can overwrite an exact column,
        // but never bypass insertion through an existing receiver.
        !data.fields.iter().any(|(key, leaf)| {
            self.ancestors.contains(key)
                || self.destinations.get(key) == Some(&true)
                || key.match_indices('.').any(|(at, _)| {
                    self.destinations.contains_key(&key[..at]) || self.retain.contains(&key[..at])
                })
                || leaf.reconstructs_object()
                    && self.retain.iter().any(|path| DotPath::within(path, key))
        })
    }
}

pub(super) struct File<'a> {
    pub rows: usize,
    values: Vec<Option<Leaf<'a>>>,
}

impl<'a> File<'a> {
    pub fn get(&self, reg: Reg) -> &Leaf<'a> {
        self.values[reg].as_ref().expect("retired column register")
    }

    fn take(&mut self, reg: Reg) -> Leaf<'a> {
        self.values[reg].take().expect("retired column register")
    }

    fn inputs(data: &Data<'a>, imports: &HashMap<Key, Reg>, count: usize) -> Self {
        let mut values = vec![None; count];
        for (key, field) in &data.fields {
            if let Some(&reg) = imports.get(key) {
                values[reg] = Some(field.clone());
            }
        }
        Self {
            rows: data.rows,
            values,
        }
    }

    fn bind(
        data: &Data<'a>,
        imports: &HashMap<Key, Reg>,
        optional: &HashSet<Reg>,
        missing: Option<Reg>,
        registers: usize,
        index: Option<&bindings::Index>,
    ) -> Self {
        let mut file = if index.is_some() {
            Census::domain("writer register imports", imports.len(), 0);
            Self {
                rows: data.rows,
                values: vec![None; registers],
            }
        } else {
            Self::inputs(data, imports, registers)
        };
        let values = &mut file.values;
        for (key, &reg) in imports {
            if values[reg].is_none() {
                if optional.contains(&reg) {
                    continue;
                }
                // Resolve structural projections or absent paths once.
                values[reg] = Some(index.map_or_else(|| data.read(key), |i| i.read(data, key)));
            }
            #[cfg(test)]
            inspect::column(inspect::ColumnEvent::Bind(key.clone(), reg));
        }
        if let Some(reg) = missing {
            values[reg] = Some(data::absent(data.rows));
        }
        file
    }
}

// Untouched columns have no register traffic. Keep them only when the
// function's next consumer can see them. Remove overwritten payloads now,
// retaining positions and, only for sparse updates, their presence masks.
pub(super) struct Live<'a> {
    file: File<'a>,
    carry: Data<'a>,
    overwritten: Vec<(usize, Key)>,
    indexed: bool,
}

impl Block {
    pub fn open<'a>(&self, data: Data<'a>, index: Option<&bindings::Index>) -> Live<'a> {
        let file = File::bind(
            &data,
            &self.imports,
            &self.optional,
            self.missing,
            self.registers,
            index,
        );
        // Independent exact assignments keep their existing positions.
        // Leave the carry intact and commit by slot at the block boundary.
        if index.is_some() {
            debug_assert!(!self.replace && self.optional.is_empty());
            return Live {
                file,
                carry: data,
                overwritten: Vec::new(),
                indexed: true,
            };
        }
        let mut carry = if self.replace {
            Data::empty(data.rows)
        } else {
            data
        };
        let mut overwritten = Vec::new();
        let mut ordered = self.repeated;
        for (i, (key, leaf)) in carry.fields.iter().enumerate() {
            if self.exports.contains_key(key) {
                overwritten.push((i, key.clone()));
                ordered |= leaf.presence(carry.rows).is_some();
            }
        }
        if ordered && carry.order.is_none() {
            carry.order = Some(carry.slots());
        }
        if !overwritten.is_empty() {
            carry
                .fields
                .retain(|(key, _)| !self.exports.contains_key(key));
        }
        Census::movement(
            "register block",
            file.rows,
            self.registers * std::mem::size_of::<Option<Leaf>>(),
        );
        Live {
            file,
            carry,
            overwritten,
            indexed: false,
        }
    }

    // Select the schedule before issuing any stage. Forwarding a raw value
    // over a recursively merged field could hide members from its consumer.
    pub fn parts(&self, i: usize, live: &Live<'_>) -> usize {
        let issue = &self.issues[i];
        if !issue.stages.is_empty()
            && issue
                .outputs
                .iter()
                .any(|s| s.merge.is_some_and(|reg| live.file.values[reg].is_some()))
        {
            issue.stages.len()
        } else {
            1
        }
    }

    pub fn issue<'a>(
        &self,
        i: usize,
        part: Option<usize>,
        live: &mut Live<'a>,
        step: &Step,
        kernel: &mut Kernel<'_, 'a>,
        active: Option<&Rc<[usize]>>,
    ) -> observation::Writes<'a> {
        let file = &mut live.file;
        let issue = &self.issues[i];
        let Op::Compute(c) = &step.op else {
            unreachable!()
        };
        if part.unwrap_or(0) == 0 {
            for &(src, ref path, dst) in &issue.project {
                file.values[dst] = Some(Data::member(file.get(src), path));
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
            reads: inputs.columns.iter().map(|(_, r)| *r).collect(),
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
            if step.publish.mode == Write::Patch && !key.contains('.') {
                let old = store.merge.and_then(|reg| file.values[reg].as_ref());
                value = Data::field(old, &value);
                if kernel.trace && old.is_some() && store.merge != self.missing {
                    observed.merged.push((key.clone(), value.clone()));
                }
            }
            if let Some(slots) = live
                .carry
                .order
                .as_mut()
                .filter(|_| !live.indexed && i >= self.visible)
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
            file.values[store.reg] = Some(value);
        }
        if part.is_some_and(|n| n + 1 < issue.stages.len()) {
            return observed;
        }
        let mut retired = 0;
        for &reg in &issue.retire {
            if file.values[reg].take().is_some() {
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

    pub fn publish<'a>(
        &self,
        mut live: Live<'a>,
        code: &[Instruction],
        mut index: Option<&mut bindings::Index>,
    ) -> Data<'a> {
        let mut output = live.carry;
        debug_assert_eq!(index.is_some(), live.indexed);
        for (at, key) in live.overwritten {
            let reg = self.exports[&key];
            output.fields.insert(at, (key, live.file.take(reg)));
        }
        // Replay only escaping fields. Nested patches may collapse a whole
        // subtree, and a later sibling can delete a null from that subtree.
        // Keep source patch boundaries for those merges.
        for (issue, op) in self.issues.iter().zip(code).skip(self.visible) {
            let Op::Compute(c) = &op.step.op else {
                unreachable!()
            };
            let group_patch = op.stages.is_empty()
                && op.step.publish.mode == Write::Patch
                && c.outputs.iter().any(|k| k.contains('.'));
            let mut group = Vec::new();
            for (store, key) in issue.outputs.iter().zip(&c.outputs) {
                let Some(reg) = store.publish else { continue };
                let Some(value) = live.file.values[reg].take() else {
                    continue;
                };
                if let Some(index) = index.as_deref_mut() {
                    index.store(&mut output, key.clone(), value);
                } else if group_patch {
                    group.push((key.clone(), value));
                } else if op.step.publish.mode == Write::Patch && key.contains('.') {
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
    fields: HashMap<Key, Reg>,
    programs: HashMap<u64, Arguments>,
}

impl Layout {
    pub fn link(step: &Step) -> Option<Arc<Self>> {
        let mut fields = HashMap::default();
        let mut programs = HashMap::default();
        let mut add = |program: &LaneProgram| {
            let p = program.program();
            if p.needs_scope() || p.shared_writes || p.reads().any(str::is_empty) {
                return;
            }
            programs.entry(p.id).or_insert_with(|| {
                Arguments::link(program, |key| {
                    let next = fields.len();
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
            for (program, _) in step.op.programs() {
                add(program);
            }
        }
        (!programs.is_empty()).then(|| Arc::new(Self { fields, programs }))
    }

    pub fn bind<'a>(&self, input: &Data<'a>) -> File<'a> {
        File::inputs(input, &self.fields, self.fields.len())
    }

    pub fn reference<'a>(&self, file: &mut File<'a>, value: &Leaf<'a>) {
        for (key, &reg) in &self.fields {
            if key.as_ref() == "$" {
                file.values[reg] = Some(value.clone());
            } else if DotPath::under(key, "$") {
                file.values[reg] = None;
            }
        }
    }

    pub fn arguments<'a>(
        &self,
        program: &LaneProgram,
        file: &mut File<'a>,
        data: &Data<'a>,
    ) -> Option<&Arguments> {
        let args = self.programs.get(&program.program().id)?;
        for (key, reg) in &args.columns {
            file.values[*reg].get_or_insert_with(|| data.read(key));
        }
        Some(args)
    }
}
