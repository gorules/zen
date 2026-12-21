//! A closed interval of the normal instruction stream. A slot here names
//! a reach mask and a compile-time environment. Equal field versions cross
//! a join without an operand. Only different versions need a merge.
use super::*;
use crate::compiled::leaf::OrderedRows;
use std::ops::Range;

mod scopes;
use scopes::{Scope, Scopes};

type Mask = usize;
type BitsRef = Rc<[u64]>;

// A linked mask has one producer. Its bits keep the original reached
// rows for merges and observation, even when a failure removes a row
// from subsequent issues. Faults only accumulate during this interval.
#[derive(Clone)]
struct Reach {
    bits: BitsRef,
    live: Option<(usize, OrderedRows)>,
}

impl Reach {
    fn new(bits: BitsRef) -> Self {
        Self { bits, live: None }
    }

    fn selection(
        &mut self,
        rows: usize,
        initial: Option<&OrderedRows>,
        failures: &Faults,
    ) -> Option<OrderedRows> {
        let count = failures.count();
        if let Some((prior, live)) = &self.live {
            if *prior == count {
                Census::domain("branch selection reused", live.indices().len(), 0);
                return Some(live.clone());
            }
        }
        if let Some(initial) = initial.filter(|_| Bits::full(&self.bits, 0, rows)) {
            return Some(initial.clone());
        }
        if Bits::none(&self.bits) {
            return None;
        }
        let live = OrderedRows::selected(&self.bits, rows, |i| count == 0 || failures[i].is_none());
        Census::domain(
            "branch selection built",
            live.indices().len(),
            size_of::<usize>(),
        );
        self.live = Some((count, live.clone()));
        Some(live)
    }
}

#[derive(Default)]
struct Exports {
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
    exports: Exports,
    competing: bool,
    observed: bool,
    calls: bool,
    enhanced_scope: bool,
}

#[derive(Default)]
struct Link {
    plan: Branch,
    scopes: Scopes,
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

    fn read(&mut self, scope: &Scope, key: &str, version: Option<Reg>, optional: bool) -> Reg {
        let reg = if let Some(reg) = version {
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
                if let Some(base) = self.scopes.get(scope, root) {
                    self.last[base.0] = self.plan.issues.len();
                    let dst = self.alloc();
                    issue.project.push((base, Key::from(tail), dst));
                    return dst;
                }
            }
            self.read(scope, key, self.scopes.get(scope, key), false)
        })
    }

    fn join(&mut self, parents: &[&View], issue: &mut Dispatch) -> Option<Scope> {
        for &id in &issue.incoming {
            self.mask_last[id] = self.plan.issues.len();
        }
        let mut scope = parents[0].scope;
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
        for (key, runs) in self.scopes.runs(parents) {
            let mut sources = Vec::with_capacity(runs.len());
            for (range, version) in runs {
                if version.is_some() || !scope.replaced {
                    let reg = self.read(&scope, &key, version, true);
                    sources.push((range, reg));
                }
            }
            let dst = self.alloc();
            self.scopes.define(&mut scope, &key, dst);
            issue.merges.push(Merge { key, dst, sources });
        }
        Some(scope)
    }

    fn lower(
        &mut self,
        step: &LinkedStep,
        mut issue: Dispatch,
        mut scope: Scope,
        argument: Option<&dates::Argument>,
    ) -> View {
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
                if let plan::ChoiceDelivery::Switch(program) = &step.plan.choice {
                    let args = self.arguments(&scope, &mut issue, program);
                    issue.inputs.push(Some(args));
                }
            }
            Op::Compute(c) => {
                let mut args = self.arguments(&scope, &mut issue, &c.program);
                if let Origin::Child {
                    imports: Some(imports),
                    ..
                } = &mut issue.origin
                {
                    // A sibling may still see the declared date. Lend
                    // private registers only where either entry convention
                    // can require conversion. Other reads use their source.
                    let mut private = Vec::new();
                    argument.expect("child entry").bind(false).candidates(
                        args.columns.len(),
                        |i| {
                            let dst = self.alloc();
                            private.push((args.columns[i], dst));
                            args.columns[i] = dst;
                        },
                    );
                    *imports = private.into_boxed_slice();
                }
                issue.inputs.push(Some(args));
                if step.action.publish.mode == Write::Replace {
                    scope = Scope::default();
                    scope.replaced = true;
                }
                let mut by_root = HashMap::default();
                for (i, key) in c.outputs.iter().enumerate() {
                    let root = top(key);
                    let index = *by_root.entry(root).or_insert_with(|| {
                        let old = if step.action.publish.mode == Write::Patch {
                            let prior = self.scopes.get(&scope, root);
                            (prior.is_some() || !scope.replaced)
                                .then(|| self.read(&scope, root, prior, true))
                        } else {
                            None
                        };
                        let dst = self.alloc();
                        let key = Key::from(root);
                        self.plan.modified.insert(key.clone());
                        self.scopes.define(&mut scope, &key, dst);
                        issue.outputs.push(Definition {
                            key,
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
        argument: &dates::Argument,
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
        let mut view = self.lower(&code[range.start()].step, issue, scope, Some(argument));
        for pc in range.start() + 1..range.end() {
            // The outer join belongs to the first issue alone. Every
            // subsequent stage sees its surviving rows in the same mask.
            self.mask_last[view.mask] = self.plan.issues.len();
            let next = Dispatch {
                mask: view.mask,
                origin: origin(pc),
                ..Default::default()
            };
            view = self.lower(&code[pc].step, next, view.scope, None);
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
                    if c.outputs.iter().all(|k| !k.contains('.')
                        && self.scopes.get(&scope, k).is_none()));
            let view = if let Some(body) = op.embedded() {
                self.child(issue, scope, body, &step.dates, functions)
            } else if fused {
                if op.fusion.is_some() && !scope.replaced {
                    let Op::Compute(c) = &step.action.op else {
                        unreachable!()
                    };
                    self.plan.fresh.extend(c.outputs.iter().cloned());
                }
                self.lower(step, issue, scope, None)
            } else {
                issue.origin = Origin::Stage(0);
                let mut view = self.lower(&op.stages()[0], issue, scope, None);
                for (i, stage) in op.stages().iter().enumerate().skip(1) {
                    self.mask_last[view.mask] = self.plan.issues.len();
                    let next = Dispatch {
                        mask: view.mask,
                        origin: Origin::Stage(i),
                        ..Default::default()
                    };
                    view = self.lower(stage, next, view.scope, None);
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
        self.plan.exports = self.scopes.exports(output.scope);
        for &reg in self.plan.exports.fields.values() {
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
    masks: Vec<Reach>,
    inactive: BitsRef,
    initial: OrderedRows,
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
        runner: &zen_expression::lane::LaneRunner,
        scratch: &mut Scratch<'a>,
    ) -> Option<Masked<'p, 'a>> {
        let trace = trace.filter(|_| self.observed || view.present());
        let plan = self.admit(input, trace.is_some())?;
        let active = OrderedRows::checked(active(), input.rows)?;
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
            active,
            trace.map(|host| (src, host)),
            view,
            runner,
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
        active: OrderedRows,
        trace: Option<(Slot, &dyn Host)>,
        view: observation::View<'a>,
        runner: &zen_expression::lane::LaneRunner,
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
            data.retain(&Retention(key, storage), runner.active_packed_owner());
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
            data::RowAccess::Lane(runner),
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
        let inactive: BitsRef = std::iter::repeat_n(0, rows.div_ceil(64)).collect();
        let mut masks = vec![Reach::new(inactive.clone()); self.masks];
        if active.indices().len() == rows {
            masks[0].bits = Bits::ones(rows).into();
        } else {
            let bits = Rc::make_mut(&mut masks[0].bits);
            for &row in active.indices().iter() {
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
            inactive,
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
        type Words = smallvec::SmallVec<[u64; 1]>;
        let mut reached = Words::from_elem(0, self.file.rows.div_ceil(64));
        let mut disjoint = !self.failed;
        let first: smallvec::SmallVec<[_; 2]> = issue
            .incoming
            .iter()
            .map(|&id| {
                let mut new = Words::from_slice(&self.masks[id].bits);
                for (seen, mask) in reached.iter_mut().zip(&mut new) {
                    let hit = *mask;
                    disjoint &= hit & *seen == 0;
                    *mask &= !*seen;
                    *seen |= hit;
                }
                new
            })
            .collect();
        if Bits::none(&reached) {
            return;
        }
        let complete = disjoint && Bits::full(&reached, 0, self.file.rows);
        let mut append = Vec::new();
        for merge in &issue.merges {
            if complete && merge.sources.len() > 1 {
                if let Some((value, ranks)) = self.partition(issue, merge) {
                    self.positions[merge.dst.0] = ranks;
                    self.file.values[merge.dst.0] = Some(value);
                    continue;
                }
            }
            let mut value = None;
            let mut positions = Vec::new();
            for (range, reg) in &merge.sources {
                let Some(src) = self.file.optional(*reg) else {
                    continue;
                };
                let repeated = issue.same_rows && !self.plan.exports.replaced;
                for i in Merge::visits(range, repeated, src) {
                    let edge = &self.masks[issue.incoming[i]].bits;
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
        self.masks[issue.mask] = Reach::new(Rc::from(reached.as_slice()));
        Census::movement("branch join", rows, 0);
        Census::movement("branch merged fields", issue.merges.len(), 0);
        #[cfg(test)]
        inspect::column(inspect::ColumnEvent::Join {
            fields: issue.merges.len(),
            rows,
        });
    }

    // On a full disjoint join each row inherits the sole live edge's
    // original rank, including a present null. Reuse the very selection
    // that scattered the register. A missing field, inherited whole column
    // or multi-rank source leaves the partition incomplete and uses merge.
    fn partition(&self, issue: &Dispatch, merge: &Merge) -> Option<(Leaf<'a>, Positions)> {
        let mut ranks = Vec::new();
        let pieces = merge
            .sources
            .iter()
            .flat_map(|(range, reg)| range.clone().map(move |i| (i, *reg)))
            .filter_map(|(i, reg)| {
                let reach = &self.masks[issue.incoming[i]];
                let (_, live) = reach.live.as_ref()?;
                let [(rank, bits)] = &self.positions[reg.0][..] else {
                    return None;
                };
                if !Rc::ptr_eq(bits, &reach.bits) && bits != &reach.bits {
                    return None;
                }
                let source = self.file.optional(reg)?;
                let (positions, inner) = source.compact_operand(live.indices())?;
                ranks.push((*rank, bits.clone()));
                Some((positions.clone(), inner.clone()))
            });
        let value = Leaf::partition(self.file.rows, pieces)?;
        Census::domain("branch partition rows", self.file.rows, 0);
        Some((value, ranks))
    }

    fn store(
        &mut self,
        output: &Definition,
        values: &[Leaf<'a>],
        step: &LinkedStep,
        selected: &OrderedRows,
        ending: bool,
        owner: Option<&Rc<()>>,
    ) {
        let rows = selected.indices();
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
        // A replacement publishes explicit nulls too. Its typed or dynamic
        // buffer occupies the entire reach mask until a prior fault has
        // narrowed it. Share that bitmap with the insertion rank.
        let fresh = !self.failed
            && step.action.publish.mode == Write::Replace
            && matches!(value, Leaf::Typed(_) | Leaf::Joined(_) | Leaf::Any(_));
        value = selected.scatter(value);
        Census::movement("branch store", rows.len(), 0);
        if fresh {
            let mask = &self.masks[self.plan.issues[self.pc].mask].bits;
            self.positions[output.dst.0].push((self.next, mask.clone()));
            self.next += 1;
            self.file.values[output.dst.0] = Some(value);
            Census::domain("branch rank mask reused", rows.len(), 0);
            return;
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
    }

    // All incoming scopes agree on every register outside the merge list.
    // Use any issued predecessor for that shared history, replacing exactly
    // the different roots with the already merged values and order masks.
    fn observed_input(&self, step: &LinkedStep, appended: usize) -> observation::View<'a> {
        let views = self.views.as_ref().expect("observed interval");
        let issue = &self.plan.issues[self.pc];
        let edges = match &step.action.src {
            Source::Slot(slot) => return views[slot].clone(),
            Source::Join(edges) => edges,
            Source::Ending(_) => unreachable!(),
        };
        if issue.incoming.len() < 2 || !self.projected && issue.merges.is_empty() {
            return edges
                .iter()
                .find_map(|e| views.get(&e.slot))
                .expect("reached predecessor")
                .clone();
        }
        // Preserve the same edge ordering and masks that established
        // first[] in join(). A row with one live edge keeps that
        // predecessor's entire version, including unmodified imports.
        let edges = edges
            .iter()
            .zip(&issue.incoming)
            .filter_map(|(edge, &mask)| {
                Some((
                    views.get(&edge.slot)?.clone(),
                    self.masks[mask].bits.clone(),
                ))
            });
        if self.projected {
            // The physical insertion ranks of a projected argument omit
            // hidden keys. Use its real incoming edges and committed roots
            // in the observer, retaining the compact masks until rendering.
            let parts = edges.map(|(view, mask)| (view, Some(mask))).collect();
            let input = observation::View::join(parts, false);
            if issue.merges.is_empty() {
                return input;
            }
            input.committed(
                issue
                    .merges
                    .iter()
                    .map(|merge| (merge.key.clone(), self.file.get(merge.dst).clone()))
                    .collect(),
            )
        } else {
            observation::View::ranked_join(
                edges,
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
                appended,
            )
        }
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
            base.stored(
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
        appended: usize,
        rows: &[usize],
        raw: &[Leaf<'a>],
        mut hits: Vec<Vec<usize>>,
        mut passes: Vec<Vec<u8>>,
        failures: &Faults,
        events: &mut Events<'a>,
        elapsed: u64,
    ) {
        let mut input = self.observed_input(step, appended);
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
                let locate = |local: usize| {
                    let row = rows[local];
                    let fault = failures[row].as_ref();
                    if fused && fault.is_some_and(|e| e.stage < stage) {
                        return None;
                    }
                    Some((row, fault.is_some_and(|e| !fused || e.stage == stage)))
                };
                let simple = source.observation.full() && hits.is_empty() && passes.is_empty();
                let payload = if simple {
                    events::Payload::Results(columns)
                } else {
                    let mut facts = events::facts(rows.len());
                    for local in 0..rows.len() {
                        let Some((row, failed)) = locate(local) else {
                            continue;
                        };
                        let mut fact = Facts {
                            skipped: failed,
                            values: observation::Results::at(&columns, local),
                            hits: hits.get_mut(row).map(std::mem::take).unwrap_or_default(),
                            passes: passes.get_mut(row).map(std::mem::take).unwrap_or_default(),
                            ..Default::default()
                        };
                        if !failed && source.observation.operands().is_some() {
                            if let Op::Compute(c) = &source.action.op {
                                fact.writes = c
                                    .outputs
                                    .iter()
                                    .cloned()
                                    .zip(fact.values.writes())
                                    .collect();
                            }
                        }
                        events::push_fact(&mut facts, fact);
                    }
                    events::Payload::full(facts)
                };
                let mut next = 0;
                events.push(
                    site,
                    &input,
                    &output,
                    if stage == 0 { elapsed } else { 0 },
                    payload,
                    None,
                    rows.len(),
                    rows.len() == events.len() && !failures.any(),
                    |local| {
                        let (row, failed) = locate(local)?;
                        let fact = if simple { local } else { next };
                        next += 1;
                        Some((row, row, fact, failed))
                    },
                );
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
        events: &mut Events<'a>,
        mut locate: impl FnMut(&mut Failure, &LinkedStep, &[LinkedStep]),
    ) -> bool {
        let (op, remaining) = self.code.split_first().expect("linked masked interval");
        self.code = remaining;
        let mut child = None;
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
            let appended = self.next;
            if issue.incoming.len() > 1 {
                self.join(issue);
            }
            let initial = (!self.failed).then_some(&self.initial);
            let selected = if issue.mask == 0 && !self.failed {
                Some(self.initial.clone())
            } else {
                self.masks[issue.mask].selection(
                    self.file.rows,
                    initial.filter(|s| s.indices().len() == self.file.rows),
                    kernel.failures,
                )
            };
            if let Some(selected) = selected.filter(|s| !s.indices().is_empty()) {
                let rows = selected.indices();
                for &(src, ref key, dst) in &issue.project {
                    self.file
                        .member(dst, self.file.get(src).clone(), key.clone(), 0);
                }
                #[cfg(test)]
                inspect::issue(step);
                let prior = kernel.failures.count();
                let start = self.views.is_some().then(std::time::Instant::now);
                let mut raw = kernel::Outputs::new();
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
                        (_, passes) = kernel.route(
                            c,
                            &step.plan.choice,
                            self.file.rows,
                            kernel::Candidates::ordered(self.file.rows, Some(rows)),
                            observe && kernel.enhanced,
                            |k, p, selected, arm, capture| {
                                let args = issue.inputs[arm].as_ref().unwrap();
                                let count = selected.map_or(self.file.rows, <[usize]>::len);
                                Census::movement("branch predicate", count, 0);
                                #[cfg(test)]
                                inspect::column(inspect::ColumnEvent::Operand {
                                    reads: args.columns.to_vec(),
                                    rows: count,
                                });
                                args.evaluate(k, p, &self.file, selected, arm, capture)
                            },
                            Some(|row: usize, arm: usize| {
                                Bits::on(Rc::make_mut(&mut masks[arm].bits), row);
                                if let Some(taken) = hits.get_mut(row) {
                                    taken.push(arm);
                                }
                            }),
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
                                c,
                                op.step.dates.bind(self.normalized),
                                rows.len(),
                                "masked child",
                            );
                        }
                        let at = (rows.len() != self.file.rows).then_some(rows.as_ref());
                        let values = args
                            .evaluate(kernel, &c.program, &self.file, at, 0, &Capture::Commit)
                            .columns();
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
                                &selected,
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
                        let selected = (rows.len() != self.file.rows).then_some(rows);
                        let output = observation::ChildTrace::issue(
                            &mut child,
                            self.functions,
                            *stage,
                            &op.step,
                            || self.observed_input(&op.step, appended),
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
                            appended,
                            rows,
                            &raw,
                            hits,
                            passes,
                            kernel.failures,
                            events,
                            elapsed,
                        );
                    }
                }
                if kernel.failures.count() != prior {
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
                self.masks[id] = Reach::new(self.inactive.clone());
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
        let at = Bits::rows(&self.masks[last.mask].bits).collect();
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
    fn a_fault_narrows_cached_live_ordinals_but_not_observed_reach() {
        let mut faults = Faults::empty(69);
        let mut mask = Reach::new(Rc::from([0b1010, 0b10100]));
        let first = mask.selection(69, None, &faults).unwrap();
        assert_eq!(first.indices().as_ref(), &[1, 3, 66, 68]);
        let next = mask.selection(69, None, &faults).unwrap();
        assert!(Rc::ptr_eq(first.indices(), next.indices()));
        faults.record(3, || Failure::new(7, Reason::Message("fault".into())));
        let narrowed = mask.selection(69, None, &faults).unwrap();
        assert_eq!(narrowed.indices().as_ref(), &[1, 66, 68]);
        assert_eq!(mask.bits.as_ref(), &[0b1010, 0b10100]);
        let saved = first.scatter(Leaf::nulls(4));
        assert!(saved.compact_operand(narrowed.indices()).is_none());
        let later = mask.selection(69, None, &faults).unwrap();
        assert!(Rc::ptr_eq(narrowed.indices(), later.indices()));
    }

    #[test]
    fn growing_joins_compare_only_the_changed_paths() {
        let mut link = Link::default();
        let mut base = Scope::default();
        let count = Key::from("c");
        layout::record();
        for i in 0..120 {
            let before = link.scopes.get(&base, &count);
            let mut arm = |key: String| {
                let reg = link.alloc();
                let mut scope = base;
                link.scopes.define(&mut scope, &Key::from(key), reg);
                View {
                    scope,
                    mask: link.mask(),
                    arms: 0..0,
                }
            };
            let p = arm(format!("p{i}"));
            let q = arm(format!("q{i}"));
            let mut issue = Dispatch {
                incoming: vec![p.mask, q.mask],
                ..Default::default()
            };
            base = link.join(&[&p, &q], &mut issue).unwrap();
            assert_eq!(issue.merges.len(), 2);
            assert_eq!(link.scopes.get(&base, &count), before);
            for m in &issue.merges {
                assert_eq!(link.scopes.get(&base, &m.key), Some(m.dst));
                let import = link.plan.imports[&m.key];
                assert!(link.plan.optional.contains(&import));
                let versions = [&p, &q].map(|v| link.scopes.get(&v.scope, &m.key));
                assert_eq!(versions.iter().flatten().count(), 1);
                assert_eq!(
                    m.sources,
                    [
                        (0..1, versions[0].unwrap_or(import)),
                        (1..2, versions[1].unwrap_or(import)),
                    ]
                );
            }
            let dst = link.alloc();
            link.scopes.define(&mut base, &count, dst);
            link.plan.issues.push(issue);
        }
        let exports = link.scopes.exports(base);
        assert_eq!(exports.fields.len(), 241);
        for issue in &link.plan.issues {
            for m in &issue.merges {
                assert_eq!(exports.fields[&m.key], m.dst);
            }
        }
        let log = layout::counts();
        let work = |name| {
            log.iter()
                .filter(|(key, _)| *key == name)
                .map(|(_, count)| *count)
                .sum::<usize>()
        };
        // At most eight levels for these 241 distinct names.
        assert!((120..=120 * 2 * 8).contains(&work("branch scope nodes compared")));
        assert!((600..=120 * 5 * 8).contains(&work("branch scope nodes linked")));
    }

    #[test]
    fn equal_register_runs_keep_replacement_gaps_and_nonadjacent_reuse() {
        let mut link = Link::default();
        let key = Key::from("x");
        let a = link.alloc();
        let b = link.alloc();
        let mut branch = |field| {
            let mut scope = Scope::default();
            scope.replaced = true;
            if let Some(reg) = field {
                link.scopes.define(&mut scope, &key, reg);
            }
            View {
                scope,
                mask: link.mask(),
                arms: 0..0,
            }
        };
        let first = branch(Some(a));
        let second = branch(Some(b));
        let empty = branch(None);
        let parents = [&first, &first, &empty, &second, &second, &empty, &first];
        let mut issue = Dispatch {
            incoming: parents.iter().map(|v| v.mask).collect(),
            ..Default::default()
        };
        let result = link.join(&parents, &mut issue).unwrap();
        assert_eq!(link.scopes.get(&result, "x"), Some(Reg(2)));
        assert_eq!(issue.merges[0].sources, [(0..2, a), (3..5, b), (6..7, a)]);
        assert!(link.plan.imports.is_empty());
    }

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
