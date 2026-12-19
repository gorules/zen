//! A closed interval of the normal instruction stream. A slot here names
//! a reach mask and a compile-time environment. Equal field versions cross
//! a join without an operand. Only different versions need a merge.
use super::*;
use std::ops::Range;

type Mask = usize;
type BitsRef = Rc<[u64]>;

#[derive(Clone, Default)]
struct Scope {
    replaced: bool,
    fields: HashMap<Key, Reg>,
}

struct View {
    scope: Scope,
    mask: Mask,
    arms: Range<Mask>,
}

struct Merge {
    key: Key,
    dst: Reg,
    // Runs avoid a dense table of identical inherited fields on wide forks.
    sources: Vec<(Range<usize>, Reg)>,
}

impl Merge {
    fn visits(range: &Range<usize>, repeated: bool, value: &Leaf<'_>) -> Range<usize> {
        // Preserve the first live occurrence and one later merge when
        // explicit nulls are possible. The first retains null, the second
        // deletes it. Later identical scalars are idempotent on these rows.
        if repeated && range.len() > 1 && value.scalar() {
            let again = range.start == 0 && !value.dense_values();
            range.start..range.start + 1 + usize::from(again)
        } else {
            range.clone()
        }
    }
}

struct Definition {
    key: Key,
    dst: Reg,
    old: Option<Reg>,
    record: Storage,
    // A dotted patch constructs just this top-level subtree. Siblings from
    // one expression enter together, consecutive patches enter separately.
    parts: Vec<(Key, usize)>,
}

// One caller instruction can issue several stages. Child coordinates
// name the original Lane program and its observation sites, never a slot
// or a mask in the caller. Only the first stage can import shared fields.
#[derive(Default)]
enum Origin {
    #[default]
    Caller,
    Stage(usize),
    Child {
        stage: proof::CallStage,
        imports: Option<Box<[(Reg, Reg)]>>,
    },
}

#[derive(Default)]
struct Dispatch {
    incoming: Vec<Mask>,
    same_rows: bool,
    mask: Mask,
    arms: Range<Mask>,
    merges: Vec<Merge>,
    project: Vec<(Reg, Key, Reg)>,
    inputs: Vec<Option<Arguments>>,
    outputs: Vec<Definition>,
    retire: Vec<Reg>,
    release: Vec<Mask>,
    origin: Origin,
}

#[derive(Default)]
struct Admission {
    reject: bool,
    nullable: layout::Slots,
    observed: layout::Slots,
    retained: layout::Slots,
    receivers: layout::Slots,
    seeds: smallvec::SmallVec<[(usize, Reg); 4]>,
}

#[derive(Default)]
pub(in crate::compiled::runtime) struct Branch {
    admission: layout::Site<Admission>,
    record: RecordRequirement,
    operands: layout::Site<layout::Reads>,
    imports: HashMap<Key, Reg>,
    optional: HashSet<Reg>,
    missing: Option<Reg>,
    modified: HashSet<Key>,
    fresh: HashSet<Key>,
    retain: HashMap<Key, Storage>,
    ending: bool,
    registers: usize,
    masks: usize,
    issues: Vec<Dispatch>,
    exports: Scope,
    competing: bool,
    observed: bool,
    calls: bool,
    enhanced_scope: bool,
}

#[derive(Default)]
struct Link {
    plan: Branch,
    last: Vec<usize>,
    mask_last: Vec<usize>,
}

fn top(key: &str) -> &str {
    key.split_once('.').map_or(key, |(name, _)| name)
}

impl Link {
    fn alloc(&mut self) -> Reg {
        self.last.push(self.plan.issues.len());
        Reg(self.last.len() - 1)
    }

    fn mask(&mut self) -> Mask {
        self.mask_last.push(self.plan.issues.len());
        self.mask_last.len() - 1
    }

    fn source(&mut self, scope: &Scope, key: &str, optional: bool) -> Reg {
        let reg = if let Some(&reg) = scope.fields.get(key) {
            reg
        } else if scope.replaced {
            if let Some(reg) = self.plan.missing {
                reg
            } else {
                let reg = self.alloc();
                self.plan.missing = Some(reg);
                reg
            }
        } else if let Some(&reg) = self.plan.imports.get(key) {
            if !optional {
                self.plan.optional.remove(&reg);
            }
            reg
        } else {
            let reg = self.alloc();
            self.plan.imports.insert(Key::from(key), reg);
            if optional {
                self.plan.optional.insert(reg);
            }
            reg
        };
        self.last[reg.0] = self.plan.issues.len();
        reg
    }

    fn arguments(&mut self, scope: &Scope, issue: &mut Dispatch, p: &Expression) -> Arguments {
        self.plan.record.include(p);
        Arguments::link(p.columns().expect("branch inputs"), |key| {
            if let Some((root, tail)) = key.split_once('.') {
                if let Some(&base) = scope.fields.get(root) {
                    self.last[base.0] = self.plan.issues.len();
                    let dst = self.alloc();
                    issue.project.push((base, Key::from(tail), dst));
                    return dst;
                }
            }
            self.source(scope, key, false)
        })
    }

    fn join(&mut self, parents: &[&View], issue: &mut Dispatch) -> Option<Scope> {
        for &id in &issue.incoming {
            self.mask_last[id] = self.plan.issues.len();
        }
        let mut scope = parents[0].scope.clone();
        if parents.len() == 1 {
            issue.mask = issue.incoming[0];
            return Some(scope);
        }
        issue.mask = self.mask();
        issue.same_rows = issue.incoming.iter().all(|id| *id == issue.incoming[0]);
        // A replacement of the whole external record on only some paths
        // changes the inherited schema itself. Leave that join to Data.
        if parents.iter().any(|v| v.scope.replaced != scope.replaced) {
            return None;
        }
        let keys: HashSet<_> = parents.iter().flat_map(|p| p.scope.fields.keys()).collect();
        for key in keys {
            let old = scope.fields.get(key);
            if parents.iter().all(|p| p.scope.fields.get(key) == old) {
                continue;
            }
            let mut sources: Vec<(Range<usize>, Reg)> = Vec::new();
            for (i, parent) in parents.iter().enumerate() {
                if parent.scope.replaced && !parent.scope.fields.contains_key(key) {
                    continue;
                }
                let reg = self.source(&parent.scope, key, true);
                if let Some((range, last)) = sources.last_mut() {
                    if *last == reg && range.end == i {
                        range.end += 1;
                        continue;
                    }
                }
                sources.push((i..i + 1, reg));
            }
            let dst = self.alloc();
            issue.merges.push(Merge {
                key: key.clone(),
                dst,
                sources,
            });
            scope.fields.insert(key.clone(), dst);
        }
        Some(scope)
    }

    fn lower(&mut self, step: &LinkedStep, mut issue: Dispatch, mut scope: Scope) -> View {
        // Lower the actual reader, including each embedded child stage.
        // A shared source may be either an import or an earlier definition.
        for Retention(key, storage) in step.retain.iter().chain(step.fork_records()) {
            let prior = self
                .plan
                .retain
                .entry(Key::from(top(key)))
                .or_insert(*storage);
            *prior = (*prior).max(*storage);
        }
        match &step.action.op {
            Op::Choose(choice) => {
                let start = self.mask_last.len();
                for test in &choice.tests {
                    self.mask();
                    let args = match test {
                        Test::Expr(p) => Some(self.arguments(&scope, &mut issue, p)),
                        _ => None,
                    };
                    issue.inputs.push(args);
                }
                issue.arms = start..self.mask_last.len();
            }
            Op::Compute(c) => {
                let mut args = self.arguments(&scope, &mut issue, &c.program);
                if let Origin::Child {
                    imports: Some(imports),
                    ..
                } = &mut issue.origin
                {
                    // Another edge can still read the original declared
                    // date. A child normalizes only its private handles.
                    *imports = args
                        .columns
                        .iter_mut()
                        .map(|reg| {
                            let src = *reg;
                            *reg = self.alloc();
                            (src, *reg)
                        })
                        .collect();
                }
                issue.inputs.push(Some(args));
                if step.action.publish.mode == Write::Replace {
                    scope.fields.clear();
                    scope.replaced = true;
                }
                let mut by_root = HashMap::default();
                for (i, key) in c.outputs.iter().enumerate() {
                    let root = top(key);
                    let index = *by_root.entry(root).or_insert_with(|| {
                        let old = (step.action.publish.mode == Write::Patch
                            && (!scope.replaced || scope.fields.contains_key(root)))
                        .then(|| self.source(&scope, root, true));
                        let dst = self.alloc();
                        self.plan.modified.insert(Key::from(root));
                        scope.fields.insert(Key::from(root), dst);
                        issue.outputs.push(Definition {
                            key: Key::from(root),
                            dst,
                            old,
                            record: Storage::Borrowed,
                            parts: vec![],
                        });
                        issue.outputs.len() - 1
                    });
                    let tail = DotPath::tail(key, root).unwrap_or_default();
                    issue.outputs[index].parts.push((Key::from(tail), i));
                }
            }
            Op::Copy | Op::Fail(_) => {}
            _ => unreachable!(),
        }
        let view = View {
            scope,
            mask: issue.mask,
            arms: issue.arms.clone(),
        };
        self.plan.issues.push(issue);
        view
    }

    fn child(
        &mut self,
        mut issue: Dispatch,
        scope: Scope,
        body: proof::Embedded,
        functions: &[Function],
    ) -> View {
        let proof::Embedded { target, range } = body;
        let code = &functions[target.0].code;
        self.plan.calls = true;
        let origin = |pc| {
            let stage = body.stage(functions, pc);
            Origin::Child {
                stage,
                imports: stage.first.then(Box::default),
            }
        };
        issue.origin = origin(range.start());
        let mut view = self.lower(&code[range.start()].step, issue, scope);
        for pc in range.start() + 1..range.end() {
            // The outer join belongs to the first issue alone. Every
            // subsequent stage sees its surviving rows in the same mask.
            self.mask_last[view.mask] = self.plan.issues.len();
            let next = Dispatch {
                mask: view.mask,
                origin: origin(pc),
                ..Default::default()
            };
            view = self.lower(&code[pc].step, next, view.scope);
        }
        view
    }

    fn build(mut self, code: &[Instruction], functions: &[Function]) -> Option<Branch> {
        let src = code[0].step.action.src.direct()?;
        let mut views = HashMap::default();
        views.insert(
            src,
            View {
                scope: Scope::default(),
                mask: self.mask(),
                arms: 0..0,
            },
        );
        let mut uses = HashSet::default();
        let mut replacement_fork = false;
        let mut branched = false;
        for op in code {
            for source in op.sources() {
                self.plan.observed |= source.observation.site().is_some();
                self.plan.enhanced_scope |= !matches!(source.action.op, Op::Call(_))
                    && source.observation.operands().is_some_and(|p| !p.is_empty());
            }
            let step = &op.step;
            self.plan.competing |= matches!(&step.action.op, Op::Choose(c) if !c.first);
            let direct;
            let edges: &[Edge] = match &step.action.src {
                Source::Slot(id) => {
                    direct = [Edge::from(*id)];
                    &direct
                }
                Source::Join(edges) => edges,
                Source::Ending(_) => return None,
            };
            let mut issue = Dispatch::default();
            let mut parents = Vec::new();
            for edge in edges {
                let view = views.get(&edge.slot)?;
                let mask = match edge.arm {
                    Some(arm) => {
                        branched = true;
                        if arm >= view.arms.len() {
                            // No such statement produces a hit.
                            self.mask()
                        } else {
                            view.arms.start + arm
                        }
                    }
                    None => view.mask,
                };
                self.plan.competing |= !uses.insert((edge.slot, edge.arm));
                issue.incoming.push(mask);
                parents.push(view);
            }
            branched |= parents.len() > 1;
            let scope = self.join(&parents, &mut issue)?;
            // Keep a fused wire only if its inputs cannot observe a merge.
            // Otherwise link the original stages to the same register file.
            let fused = op.fusion.is_none()
                || matches!(&step.action.op, Op::Compute(c)
                if c.outputs.iter().all(|k| !k.contains('.') && !scope.fields.contains_key(k)));
            let view = if let Some(body) = op.embedded() {
                self.child(issue, scope, body, functions)
            } else if fused {
                if op.fusion.is_some() && !scope.replaced {
                    let Op::Compute(c) = &step.action.op else {
                        unreachable!()
                    };
                    self.plan.fresh.extend(c.outputs.iter().cloned());
                }
                self.lower(step, issue, scope)
            } else {
                issue.origin = Origin::Stage(0);
                let mut view = self.lower(&op.stages()[0], issue, scope);
                for (i, stage) in op.stages().iter().enumerate().skip(1) {
                    self.mask_last[view.mask] = self.plan.issues.len();
                    let next = Dispatch {
                        mask: view.mask,
                        origin: Origin::Stage(i),
                        ..Default::default()
                    };
                    view = self.lower(stage, next, view.scope);
                }
                view
            };
            replacement_fork |= step.fork.is_some() && view.scope.replaced;
            views.insert(step.action.dst, view);
        }
        let last = &code.last()?.step;
        // A replacement can introduce a shared root with explicit nulls.
        // Object identity then controls a later competing join.
        if !branched
            || matches!(last.action.op, Op::Choose(_))
            || replacement_fork && self.plan.competing
        {
            return None;
        }
        let output = views.remove(&last.action.dst)?;
        self.mask_last[output.mask] = usize::MAX;
        for &reg in output.scope.fields.values() {
            self.last[reg.0] = usize::MAX;
        }
        self.plan.registers = self.last.len();
        self.plan.masks = self.mask_last.len();
        for issue in &mut self.plan.issues {
            for output in &mut issue.outputs {
                if let Some(&storage) = self.plan.retain.get(&output.key) {
                    output.record = storage;
                }
            }
        }
        for (reg, pc) in self.last.into_iter().enumerate() {
            if let Some(op) = self.plan.issues.get_mut(pc) {
                op.retire.push(Reg(reg));
            }
        }
        for (mask, pc) in self.mask_last.into_iter().enumerate() {
            if let Some(op) = self.plan.issues.get_mut(pc) {
                op.release.push(mask);
            }
        }
        self.plan.exports = output.scope;
        Some(self.plan)
    }
}

impl Branch {
    // No slot defined in the interior can be observed outside the interval.
    // The last step alone may be a terminal. Other observation and effect
    // boundaries use the existing instruction, with its original source.
    pub fn link(functions: &mut [Function], id: Id, retire: &[Option<usize>]) {
        if functions[id.0].flow.is_some() {
            return;
        }
        let mut start = 0;
        while start < functions[id.0].code.len() {
            let code = &functions[id.0].code;
            let Some(src) = code[start].step.action.src.direct() else {
                start += 1;
                continue;
            };
            let mut bound = HashSet::default();
            bound.insert(src);
            let mut through = start;
            let mut end = start;
            let mut split = false;
            for (i, op) in code.iter().enumerate().skip(start) {
                let step = &op.step;
                if matches!(&step.action.src, Source::Ending(_))
                    || matches!(&step.action.src, Source::Join(e) if e.is_empty())
                    || !op.schedule.masked()
                {
                    break;
                }
                let mut closed = true;
                step.action.src.reads(|id| closed &= bound.contains(&id));
                if !closed || !bound.insert(step.action.dst) {
                    break;
                }
                split |= matches!(&step.action.src, Source::Join(e) if e.len() > 1 || e[0].arm.is_some());
                if through <= i && !matches!(step.action.op, Op::Choose(_)) {
                    end = i + 1;
                }
                // Use the same post-fusion last uses as ordinary issue.
                // An escaping result has no retirement instruction.
                through = through.max(retire[step.action.dst.0].unwrap_or(usize::MAX));
                if step.action.terminal {
                    break;
                }
            }
            if split && end > start {
                if let Some(mut plan) = Link::default().build(&code[start..end], functions) {
                    plan.ending = code.get(end).is_some_and(|op| {
                        matches!(&op.step.action.src,
                        Source::Ending(e) if e.len() == 1 && e[0].slot == code[end - 1].step.action.dst)
                    });
                    let fun = &mut functions[id.0];
                    fun.scratch.registers = fun.scratch.registers.max(plan.registers);
                    fun.code[start].branch = Some(Box::new(plan));
                    start = end;
                    continue;
                }
            }
            start = end.max(start + 1);
        }
    }

    pub fn accepts(&self, calls: bool, enhanced: bool) -> bool {
        // Admission precedes the first predicate. Depth errors belong to
        // reached calls only. Replacing child probes can use their result
        // scope. Other enhanced operands still require the ordinary scope.
        (!self.calls || calls) && (!enhanced || !self.enhanced_scope)
    }

    fn layout(&self, data: &Data<'_>) -> layout::Bound<Admission> {
        self.admission.bind(&data.fields, || {
            let mut plan = Admission::default();
            let mut scanned = 0;
            for (slot, (key, _)) in data.fields.iter().enumerate() {
                scanned += 1;
                let root = top(key);
                if self.fresh.contains(root) {
                    plan.reject = true;
                    break;
                }
                let retain = self.retain.contains_key(root) || self.modified.contains(root);
                let dotted = key.contains('.');
                if dotted && retain {
                    plan.retained.push(slot);
                } else if retain || self.competing {
                    plan.receivers.push(slot);
                }
                if self.competing && !dotted {
                    // An intermediate trace can see an unmodified null
                    // before the sole ending or a replacement removes it.
                    if !self.exports.replaced && (!self.ending || self.modified.contains(key)) {
                        plan.nullable.push(slot);
                    } else {
                        plan.observed.push(slot);
                    }
                }
                if let Some(&reg) = self
                    .imports
                    .get(key)
                    .filter(|_| self.modified.contains(key))
                {
                    plan.seeds.push((slot, reg));
                }
            }
            layout::count("branch fields scanned", scanned);
            plan
        })
    }

    fn admit(&self, data: &Data<'_>, trace: bool) -> Option<layout::Bound<Admission>> {
        if data.root().is_some() || data.tracking.is_some() || data.nulls.is_some() {
            layout::count("branch domain rejected", 1);
            return None;
        }
        if !self.record.admits(data) {
            layout::count("branch root overlay", 1);
            return None;
        }
        let plan = self.layout(data);
        if plan.reject {
            layout::count("branch layout rejected", 1);
            return None;
        }
        let nullable = |&slot: &usize| {
            let value = &data.fields[slot].1;
            layout::count("branch validity rows", data.rows);
            present(value)
                .iter()
                .zip(value.valued(data.rows))
                .any(|(p, v)| *p & !v != 0)
        };
        if plan.nullable.iter().any(nullable) || trace && plan.observed.iter().any(nullable) {
            layout::count("branch null rejected", 1);
            return None;
        }
        Some(plan)
    }
}

// Positions are shared with the original record until an insertion. A
// deletion can split a key's positions, never an unrelated field's order.
type Positions = observation::Positions;

pub(in crate::compiled::runtime) struct Masked<'p, 'a> {
    plan: &'p Branch,
    code: &'p [Instruction],
    functions: &'p [Function],
    normalized: bool,
    file: File<'a>,
    carry: Data<'a>,
    masks: Vec<BitsRef>,
    initial: Rc<[usize]>,
    failed: bool,
    positions: Vec<Positions>,
    next: usize,
    pc: usize,
    views: Option<HashMap<Slot, observation::View<'a>>>,
    projected: bool,
}

fn present(value: &Leaf<'_>) -> Vec<u64> {
    value
        .presence(value.len())
        .unwrap_or_else(|| Bits::ones(value.len()))
}

impl Branch {
    pub fn bind<'p, 'a>(
        &'p self,
        code: &'p [Instruction],
        functions: &'p [Function],
        normalized: bool,
        input: &mut Data<'a>,
        active: impl FnOnce() -> Rc<[usize]>,
        trace: Option<&dyn Host>,
        view: observation::View<'a>,
        owner: Option<&Rc<()>>,
        scratch: &mut Scratch<'a>,
    ) -> Option<Masked<'p, 'a>> {
        let trace = trace.filter(|_| self.observed || view.present());
        let plan = self.admit(input, trace.is_some())?;
        let (src, access) = code[0].step.plan.input.direct();
        let data = if access.transfers() {
            std::mem::replace(input, Data::empty(0))
        } else {
            input.clone()
        };
        Some(self.open(
            code,
            functions,
            normalized,
            data,
            plan,
            active(),
            trace.map(|host| (src, host)),
            view,
            owner,
            scratch,
        ))
    }

    fn open<'p, 'a>(
        &'p self,
        code: &'p [Instruction],
        functions: &'p [Function],
        normalized: bool,
        mut data: Data<'a>,
        plan: layout::Bound<Admission>,
        active: Rc<[usize]>,
        trace: Option<(Slot, &dyn Host)>,
        view: observation::View<'a>,
        owner: Option<&Rc<()>>,
        scratch: &mut Scratch<'a>,
    ) -> Masked<'p, 'a> {
        let rows = data.rows;
        // Native struct receivers otherwise produce a distinct object on
        // each load. Preserve the same handles for competing paths.
        let receivers: HashSet<Key> = plan
            .retained
            .iter()
            .chain(plan.receivers.iter().filter(|&&slot| {
                let (key, value) = &data.fields[slot];
                self.retain.get(top(key)).map_or_else(
                    || value.reconstructs_object(),
                    |storage| storage.required(value),
                )
            }))
            .map(|&slot| Key::from(top(&data.fields[slot].0)))
            .collect();
        let changed = !receivers.is_empty();
        for key in receivers {
            let storage = self.retain.get(&key).copied().unwrap_or(Storage::Shared);
            data.retain(&Retention(key, storage), owner);
        }
        // Folding siblings into one receiver can change both the positions
        // and the import convention. Bind the file to the resulting layout.
        let file = File::bind(
            &data,
            &self.operands,
            &self.imports,
            &self.optional,
            self.missing,
            self.registers,
            None,
            scratch,
        );
        let mut positions = vec![vec![]; self.registers];
        let next = if let Some(order) = &data.order {
            for (i, (key, mask)) in order.iter().enumerate() {
                if let Some(&reg) = self
                    .imports
                    .get(key)
                    .filter(|_| self.modified.contains(key))
                {
                    positions[reg.0].push((i, mask.clone()));
                }
            }
            order.len()
        } else {
            let plan = if changed { self.layout(&data) } else { plan };
            for &(i, reg) in &plan.seeds {
                positions[reg.0].push((i, present(file.get(reg)).into()));
            }
            data.fields.len()
        };
        let mut masks = vec![BitsRef::from(vec![0; rows.div_ceil(64)]); self.masks];
        if active.len() == rows {
            masks[0] = Bits::ones(rows).into();
        } else {
            let bits = Rc::make_mut(&mut masks[0]);
            for &row in active.iter() {
                Bits::on(bits, row);
            }
        }
        let projected = view.present();
        let views = trace.map(|(src, host)| {
            let mut views = HashMap::default();
            let base = if projected {
                view
            } else {
                observation::View::capture(&data, host)
            };
            views.insert(src, base);
            views
        });
        let carry = if self.exports.replaced {
            Data::empty(rows)
        } else {
            data
        };
        Census::movement(
            "branch registers",
            rows,
            self.registers * std::mem::size_of::<Option<Leaf>>(),
        );
        Masked {
            plan: self,
            code,
            functions,
            normalized,
            file,
            carry,
            masks,
            positions,
            next,
            pc: 0,
            initial: active,
            failed: false,
            views,
            projected,
        }
    }
}

impl<'a> Masked<'_, 'a> {
    fn join(&mut self, issue: &Dispatch) {
        let mut reached = vec![0; self.file.rows.div_ceil(64)];
        let first: Vec<_> = issue
            .incoming
            .iter()
            .map(|&id| {
                let mut new = self.masks[id].to_vec();
                for (seen, mask) in reached.iter_mut().zip(&mut new) {
                    let hit = *mask;
                    *mask &= !*seen;
                    *seen |= hit;
                }
                new
            })
            .collect();
        if Bits::none(&reached) {
            return;
        }
        let mut append = Vec::new();
        for merge in &issue.merges {
            let mut value = None;
            let mut positions = Vec::new();
            for (range, reg) in &merge.sources {
                let Some(src) = self.file.optional(*reg) else {
                    continue;
                };
                let repeated = issue.same_rows && !self.plan.exports.replaced;
                for i in Merge::visits(range, repeated, src) {
                    let edge = &self.masks[issue.incoming[i]];
                    if Bits::none(edge) {
                        continue;
                    }
                    let dense = Bits::full(edge, 0, self.file.rows);
                    let input = if dense {
                        src.clone()
                    } else {
                        Leaf::masked(src.clone(), edge)
                    };
                    if value.is_none() && &*first[i] == edge.as_ref() {
                        for (rank, bits) in &self.positions[reg.0] {
                            if dense || bits.iter().zip(edge.iter()).all(|(b, e)| b & !e == 0) {
                                positions.push((*rank, bits.clone()));
                            } else {
                                let mut selected = bits.to_vec();
                                Bits::and(&mut selected, edge);
                                if !Bits::none(&selected) {
                                    positions.push((*rank, selected.into()));
                                }
                            }
                        }
                        value = Some(input);
                        continue;
                    }
                    let merged = Data::merge_field(value.as_ref(), &input, Some(&first[i]));
                    let (next, added) = merged.update(&mut positions);
                    value = Some(next);
                    // Retain surviving slots. A new key from the first live
                    // edge keeps its original rank. Later edges append in
                    // their own insertion order, including restored keys.
                    let Some(added) = added else { continue };
                    for (rank, bits) in &self.positions[reg.0] {
                        let mut take = bits.to_vec();
                        Bits::and(&mut take, &added);
                        Bits::and(&mut take, edge);
                        if Bits::none(&take) {
                            continue;
                        }
                        let mut initial = take.clone();
                        Bits::and(&mut initial, &first[i]);
                        for (rest, &used) in take.iter_mut().zip(&initial) {
                            *rest &= !used;
                        }
                        if !Bits::none(&initial) {
                            if let Some((_, prev)) = positions.iter_mut().find(|p| p.0 == *rank) {
                                Bits::or(Rc::make_mut(prev), &initial);
                            } else {
                                positions.push((*rank, initial.into()));
                            }
                        }
                        if !Bits::none(&take) {
                            let token = usize::MAX - append.len();
                            positions.push((token, take.into()));
                            append.push((i, *rank, merge.dst, token));
                        }
                    }
                }
            }
            self.positions[merge.dst.0] = positions;
            self.file.values[merge.dst.0] =
                Some(value.unwrap_or_else(|| data::absent(self.file.rows)));
        }
        append.sort_unstable_by_key(|(edge, rank, ..)| (*edge, *rank));
        for (_, _, dst, token) in append {
            if let Some((rank, _)) = self.positions[dst.0].iter_mut().find(|p| p.0 == token) {
                *rank = self.next;
                self.next += 1;
            }
        }
        let rows = reached.iter().map(|b| b.count_ones() as usize).sum();
        self.masks[issue.mask] = reached.into();
        Census::movement("branch join", rows, 0);
        Census::movement("branch merged fields", issue.merges.len(), 0);
        #[cfg(test)]
        inspect::column(inspect::ColumnEvent::Join {
            fields: issue.merges.len(),
            rows,
        });
    }

    fn store(
        &mut self,
        output: &Definition,
        values: &[Leaf<'a>],
        step: &LinkedStep,
        rows: &Rc<[usize]>,
        ending: bool,
        owner: Option<&Rc<()>>,
    ) {
        let [(tail, index), ..] = &output.parts[..] else {
            unreachable!()
        };
        let mut value = if tail.is_empty() {
            values[*index].clone()
        } else {
            let children = output
                .parts
                .iter()
                .map(|(k, i)| (k.clone(), values[*i].clone()))
                .collect();
            Data::from_fields(rows.len(), children).materialize_field("")
        };
        // The child terminal observes the original result. Its silent
        // ending deletes top-level nulls, never null members of a new
        // subtree. Do this before widening the live subset.
        if ending && tail.is_empty() && !value.dense_values() {
            value = Data::field(None, &value);
        }
        value = output.record.bind(value, owner);
        if rows.len() != self.file.rows {
            value = Leaf::scattered(value, rows.clone(), self.file.rows);
        }
        let mut positions = Vec::new();
        let merged = if step.action.publish.mode == Write::Patch {
            let old = output.old.and_then(|reg| self.file.optional(reg));
            if let Some(reg) = output.old {
                positions.clone_from(&self.positions[reg.0]);
            }
            Data::merge_field(old, &value, None)
        } else {
            data::MergeResult::fresh(value)
        };
        let (value, added) = merged.update(&mut positions);
        if let Some(added) = added.filter(|bits| !Bits::none(bits)) {
            positions.push((self.next, added.into()));
            self.next += 1;
        }
        self.positions[output.dst.0] = positions;
        self.file.values[output.dst.0] = Some(value);
        Census::movement("branch store", rows.len(), 0);
    }

    // All incoming scopes agree on every register outside the merge list.
    // Use any issued predecessor for that shared history, replacing exactly
    // the different roots with the already merged values and order masks.
    fn observed_input(&self, step: &LinkedStep) -> observation::View<'a> {
        let views = self.views.as_ref().expect("observed interval");
        let issue = &self.plan.issues[self.pc];
        let mut input = match &step.action.src {
            Source::Slot(slot) => views[slot].clone(),
            // The physical insertion ranks of a projected argument omit
            // hidden keys. Use its real incoming edges and committed roots
            // in the observer, retaining the compact masks until rendering.
            Source::Join(edges) if self.projected && issue.incoming.len() > 1 => {
                let parts = edges
                    .iter()
                    .zip(&issue.incoming)
                    .filter_map(|(edge, &mask)| {
                        Some((
                            views.get(&edge.slot)?.clone(),
                            Some(self.masks[mask].clone()),
                        ))
                    })
                    .collect();
                observation::View::join(parts, false)
            }
            Source::Join(edges) => edges
                .iter()
                .find_map(|e| views.get(&e.slot))
                .expect("reached predecessor")
                .clone(),
            Source::Ending(_) => unreachable!(),
        };
        if self.projected && !issue.merges.is_empty() {
            input = input.committed(
                issue
                    .merges
                    .iter()
                    .map(|merge| (merge.key.clone(), self.file.get(merge.dst).clone()))
                    .collect(),
            );
        } else if !issue.merges.is_empty() {
            input = input.ranked(
                issue
                    .merges
                    .iter()
                    .map(|merge| {
                        (
                            merge.key.clone(),
                            self.file.get(merge.dst).clone(),
                            self.positions[merge.dst.0].clone(),
                        )
                    })
                    .collect(),
            );
        }
        input
    }

    fn observed_output(
        &self,
        base: observation::View<'a>,
        definitions: &[Definition],
    ) -> observation::View<'a> {
        if self.projected {
            base.committed(
                definitions
                    .iter()
                    .map(|field| (field.key.clone(), self.file.get(field.dst).clone()))
                    .collect(),
            )
        } else {
            base.ranked(
                definitions
                    .iter()
                    .map(|field| {
                        (
                            field.key.clone(),
                            self.file.get(field.dst).clone(),
                            self.positions[field.dst.0].clone(),
                        )
                    })
                    .collect(),
            )
        }
    }

    fn observe(
        &mut self,
        step: &LinkedStep,
        stages: &[LinkedStep],
        rows: &[usize],
        raw: &[Leaf<'a>],
        mut hits: Vec<Vec<usize>>,
        mut passes: Vec<Vec<u8>>,
        failures: &[Option<Failure>],
        events: &mut [Vec<Event<'a>>],
        elapsed: u64,
    ) {
        let mut input = self.observed_input(step);
        let issue = &self.plan.issues[self.pc];
        let fused = !stages.is_empty();
        let steps = if fused {
            stages
        } else {
            std::slice::from_ref(step)
        };
        if fused {
            observation::movement("trace fused stages", steps.len(), 0);
        }
        for (stage, source) in steps.iter().enumerate() {
            let output = if matches!(source.action.op, Op::Compute(_)) {
                let definitions = if fused {
                    &issue.outputs[stage..=stage]
                } else {
                    &issue.outputs[..]
                };
                let base = match source.action.publish.mode {
                    Write::Replace => observation::View::default(),
                    _ => input.clone(),
                };
                self.observed_output(base, definitions)
            } else {
                input.clone()
            };
            if let Some(site) = source.observation.site() {
                let columns =
                    observation::Results::columns(if fused { &raw[stage..=stage] } else { raw });
                for (local, &row) in rows.iter().enumerate() {
                    let fault = failures[row].as_ref();
                    if fused && fault.is_some_and(|e| e.stage < stage) {
                        continue;
                    }
                    let failed = fault.is_some_and(|e| !fused || e.stage == stage);
                    let mut fact = Facts {
                        skipped: failed,
                        values: observation::Results::at(&columns, local),
                        hits: hits.get_mut(row).map(std::mem::take).unwrap_or_default(),
                        passes: passes.get_mut(row).map(std::mem::take).unwrap_or_default(),
                        ..Default::default()
                    };
                    if !failed && source.observation.operands().is_some() {
                        if let Op::Compute(c) = &source.action.op {
                            fact.writes =
                                c.outputs.iter().cloned().zip(fact.values.iter()).collect();
                        }
                    }
                    observation::push(
                        &mut events[row],
                        site,
                        &input,
                        &output,
                        row,
                        vec![fact],
                        if stage == 0 { elapsed } else { 0 },
                        failed,
                    );
                }
            }
            input = output;
        }
        self.views.as_mut().unwrap().insert(step.action.dst, input);
    }

    // Return true at the sole escape point. Each VM instruction still owns
    // its issue, observation coordinate, error stage and release schedule.
    pub fn issue(
        &mut self,
        kernel: &mut Kernel<'_, 'a>,
        laned: &mut usize,
        events: &mut [Vec<Event<'a>>],
        traces: &mut scratch::Rows<Vec<Event<'a>>>,
        mut locate: impl FnMut(&mut Failure, &LinkedStep, &[LinkedStep]),
    ) -> bool {
        let (op, remaining) = self.code.split_first().expect("linked masked interval");
        self.code = remaining;
        let mut child = None;
        let mut live = None;
        loop {
            let plan = self.plan;
            let issue = &plan.issues[self.pc];
            let (step, stages, last, ending) = match &issue.origin {
                Origin::Caller => (&op.step, op.stages(), true, false),
                Origin::Stage(i) => (
                    &op.stages()[*i],
                    &[][..],
                    *i + 1 == op.stages().len(),
                    false,
                ),
                Origin::Child { stage, .. } => (
                    &stage.instruction(self.functions).step,
                    &[][..],
                    stage.last,
                    stage.ending,
                ),
            };
            if issue.incoming.len() > 1 {
                self.join(issue);
            }
            let mask = &self.masks[issue.mask];
            let rows: Rc<[usize]> = if let Some(live) = live.take() {
                live
            } else if !self.failed
                && (issue.mask == 0
                    || self.initial.len() == self.file.rows && Bits::full(mask, 0, self.file.rows))
            {
                self.initial.clone()
            } else {
                Bits::rows(mask)
                    .filter(|&i| kernel.failures[i].is_none())
                    .collect()
            };
            if !rows.is_empty() {
                for &(src, ref key, dst) in &issue.project {
                    self.file
                        .member(dst, self.file.get(src).clone(), key.clone(), 0);
                }
                #[cfg(test)]
                inspect::issue(step);
                let prior = kernel.failures.count();
                let start = self.views.is_some().then(std::time::Instant::now);
                let mut raw = Vec::new();
                let mut hits = Vec::new();
                let mut passes = Vec::new();
                let operation = match &step.action.op {
                    Op::Choose(c) => {
                        *laned += 1;
                        let masks = &mut self.masks[issue.arms.clone()];
                        let observe = kernel.trace && step.observation.site().is_some();
                        if observe {
                            observation::movement(
                                "trace branch hits",
                                self.file.rows,
                                size_of::<Vec<usize>>(),
                            );
                            hits.resize_with(self.file.rows, Vec::new);
                        }
                        passes = kernel.route(
                            c,
                            self.file.rows,
                            rows.to_vec(),
                            observe && kernel.enhanced,
                            |k, p, selected, arm, suppress| {
                                let args = issue.inputs[arm].as_ref().unwrap();
                                Census::movement("branch predicate", selected.len(), 0);
                                #[cfg(test)]
                                inspect::column(inspect::ColumnEvent::Operand {
                                    reads: args.columns.to_vec(),
                                    rows: selected.len(),
                                });
                                args.evaluate(k, p, &self.file, Some(selected), arm, suppress)
                            },
                            |row, arm| {
                                Bits::on(Rc::make_mut(&mut masks[arm]), row);
                                if let Some(taken) = hits.get_mut(row) {
                                    taken.push(arm);
                                }
                            },
                        );
                        "vm Choose"
                    }
                    Op::Compute(c) => {
                        *laned += stages.len().max(1);
                        let args = issue.inputs[0].as_ref().unwrap();
                        if let Origin::Child {
                            imports: Some(imports),
                            ..
                        } = &issue.origin
                        {
                            for &(src, dst) in imports.iter() {
                                self.file.lend(src, dst);
                            }
                            self.file.enter(
                                args,
                                step,
                                self.normalized && op.step.forwarded,
                                rows.len(),
                                "masked child",
                            );
                        }
                        let at = (rows.len() != self.file.rows).then_some(rows.as_ref());
                        let values = args.evaluate(kernel, &c.program, &self.file, at, 0, false);
                        Census::movement("register issue", rows.len(), 0);
                        #[cfg(test)]
                        inspect::column(inspect::ColumnEvent::Issue {
                            reads: args.columns.to_vec(),
                            writes: issue.outputs.iter().map(|s| s.dst).collect(),
                            rows: rows.len(),
                        });
                        for output in &issue.outputs {
                            self.store(
                                output,
                                &values,
                                step,
                                &rows,
                                ending,
                                kernel.runner.active_packed_owner(),
                            );
                        }
                        raw = values;
                        if stages.is_empty() {
                            "vm Compute"
                        } else {
                            "vm Fused"
                        }
                    }
                    Op::Copy => "vm Copy",
                    Op::Fail(message) => {
                        for &row in rows.iter() {
                            kernel
                                .failures
                                .record(row, || Failure::new(0, Reason::Message(message.clone())));
                        }
                        "vm Fail"
                    }
                    _ => unreachable!(),
                };
                Census::movement(operation, rows.len(), 0);
                if let Some(start) = start {
                    let elapsed = start.elapsed().as_nanos() as u64;
                    if let Origin::Child { stage, .. } = &issue.origin {
                        let selected = (rows.len() != self.file.rows).then_some(&rows);
                        let output = observation::ChildTrace::issue(
                            &mut child,
                            self.functions,
                            *stage,
                            &op.step,
                            || self.observed_input(&op.step),
                            self.normalized,
                            kernel.enhanced,
                            observation::CallRows {
                                join_entry: false,
                                selected,
                                outer: None,
                                failures: kernel.failures,
                                failed: kernel.failures.count() != prior,
                            },
                            &observation::Writes {
                                raw,
                                ..Default::default()
                            },
                            events,
                            traces,
                            elapsed,
                        );
                        if let Some(output) = output {
                            // A ranked view can feed an actual competing
                            // merge. The frozen graph view uses the same
                            // compact return as its caller event.
                            let output = if self.projected {
                                output
                            } else {
                                self.observed_output(observation::View::default(), &issue.outputs)
                            };
                            self.views
                                .as_mut()
                                .unwrap()
                                .insert(op.step.action.dst, output);
                        }
                    } else {
                        self.observe(
                            step,
                            stages,
                            &rows,
                            &raw,
                            hits,
                            passes,
                            kernel.failures,
                            events,
                            elapsed,
                        );
                    }
                }
                if kernel.failures.count() == prior {
                    // Adjacent stages consume the exact same mask until
                    // a fault removes a row. Keep its selection in order.
                    if !last {
                        live = Some(rows);
                    }
                } else {
                    self.failed = true;
                    Census::domain("branch failure rows", rows.len(), 0);
                    for &row in rows.iter() {
                        if let Some(e) = kernel.failures.get_mut(row) {
                            locate(e, step, stages);
                            if matches!(issue.origin, Origin::Child { .. }) {
                                let fault = kernel.failures.take(row).unwrap();
                                kernel
                                    .failures
                                    .record(row, || fault.wrapped(op.step.observation.site()));
                            }
                        }
                    }
                }
            }
            for &reg in &issue.retire {
                self.positions[reg.0].clear();
                if self.file.retire(reg) {
                    Census::movement("register retire", 1, 0);
                    #[cfg(test)]
                    inspect::column(inspect::ColumnEvent::Retire(reg));
                }
            }
            for &id in &issue.release {
                self.masks[id] = Rc::from([]);
            }
            self.pc += 1;
            if last {
                debug_assert!(child.is_none());
                return self.pc == self.plan.issues.len();
            }
        }
    }

    pub fn result_view(&self, dst: Slot) -> observation::View<'a> {
        if self.projected {
            self.views
                .as_ref()
                .and_then(|views| views.get(&dst))
                .cloned()
                .unwrap_or_default()
        } else {
            observation::View::default()
        }
    }

    pub fn publish(mut self, scratch: &mut Scratch<'a>) -> (Data<'a>, Rc<[usize]>) {
        let last = self.plan.issues.last().unwrap();
        let at = Bits::rows(&self.masks[last.mask]).collect();
        let exports = &self.plan.exports.fields;
        let mut output = self.carry;
        let ordered =
            output.order.is_some() || exports.values().any(|&reg| self.positions[reg.0].len() > 1);
        let mut slots = Vec::new();
        let mut fields = Vec::new();
        if let Some(order) = output.order.take() {
            for (rank, (key, bits)) in order.into_iter().enumerate() {
                if !exports.contains_key(&key) {
                    slots.push((rank, (key, bits)));
                }
            }
        }
        for (i, (key, value)) in output.fields.drain(..).enumerate() {
            if !exports.contains_key(&key) {
                fields.push((i, (key, value)));
            }
        }
        for (key, &reg) in exports {
            let Some(value) = self.file.values[reg.0].take() else {
                continue;
            };
            let positions = &self.positions[reg.0];
            let Some(rank) = positions.iter().map(|p| p.0).min() else {
                continue;
            };
            fields.push((rank, (key.clone(), value)));
        }
        if ordered {
            if slots.is_empty() {
                for (rank, (key, value)) in &fields {
                    if !exports.contains_key(key) {
                        slots.push((*rank, (key.clone(), present(value).into())));
                    }
                }
            }
            for (key, &reg) in exports {
                for (rank, mask) in self.positions[reg.0].drain(..) {
                    slots.push((rank, (key.clone(), mask)));
                }
            }
            slots.sort_by_key(|p| p.0);
            Census::movement("branch order slots", slots.len(), 0);
            output.order = Some(slots.into_iter().map(|(_, slot)| slot).collect());
        }
        fields.sort_by_key(|p| p.0);
        scratch.release(self.file);
        output
            .fields
            .extend(fields.into_iter().map(|(_, field)| field));
        Census::movement("branch publish", exports.len(), 0);
        #[cfg(test)]
        inspect::column(inspect::ColumnEvent::Publish(exports.len()));
        (output, at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_nullable_scalar_edges_apply_the_second_delete() {
        use crate::compiled::leaf::{Array, Store};
        let field = Leaf::typed(Array::parts(Store::Bool(vec![1]), Some(vec![1]), 2));
        let dense = Leaf::typed(Array::parts(Store::Bool(vec![1]), None, 2));
        assert_eq!(Merge::visits(&(0..8), true, &dense), 0..1);
        assert_eq!(Merge::visits(&(0..8), true, &field), 0..2);
        assert_eq!(Merge::visits(&(1..8), true, &field), 1..2);
        let apply = |count, repeated| {
            let mut result = None;
            for edge in Merge::visits(&(0..count), repeated, &field) {
                let first = [if edge == 0 { 3 } else { 0 }];
                result = Some(Data::merge_field(result.as_ref(), &field, Some(&first)).value);
            }
            result.unwrap()
        };
        for count in [1, 2, 8] {
            let fast = apply(count, true);
            let full = apply(count, false);
            assert!(fast.present_at(0));
            assert_eq!(fast.present_at(1), count == 1);
            assert_eq!(fast.presence(2), full.presence(2));
        }
    }

    #[test]
    fn competing_join_rechecks_actual_nulls_even_on_a_warm_layout() {
        let plan = Branch {
            competing: true,
            ending: true,
            ..Default::default()
        };
        let mut input = Data::from_fields(
            1,
            ["x", "y", "z", "a", "b"]
                .into_iter()
                .map(|key| (Key::from(key), Leaf::Any(Rc::from([Variable::Bool(true)]))))
                .collect(),
        );
        assert!(plan.admit(&input, true).is_some());
        *input.fields.leaf_mut(1) = Leaf::nulls(1);
        layout::record();
        assert!(plan.admit(&input, false).is_some());
        assert!(plan.admit(&input, true).is_none());
        let work = layout::counts();
        assert!(work.contains(&("layout binding hit", 1)));
        assert!(work.contains(&("branch null rejected", 1)));
        *input.fields.leaf_mut(1) = data::absent(1);
        assert!(plan.admit(&input, true).is_some());
    }
}
