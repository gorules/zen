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

struct Definition {
    key: Key,
    dst: Reg,
    old: Option<Reg>,
    // A dotted patch constructs just this top-level subtree. Siblings from
    // one expression enter together, consecutive patches enter separately.
    parts: Vec<(Key, usize)>,
}

#[derive(Default)]
struct Dispatch {
    incoming: Vec<Mask>,
    mask: Mask,
    arms: Range<Mask>,
    merges: Vec<Merge>,
    project: Vec<(Reg, Key, Reg)>,
    inputs: Vec<Option<Arguments>>,
    outputs: Vec<Definition>,
    retire: Vec<Reg>,
    release: Vec<Mask>,
    stage: Option<usize>,
}

#[derive(Default)]
pub(in crate::compiled::runtime) struct Branch {
    pub len: usize,
    imports: HashMap<Key, Reg>,
    optional: HashSet<Reg>,
    missing: Option<Reg>,
    modified: HashSet<Key>,
    fresh: HashSet<Key>,
    retain: HashSet<Key>,
    ending: bool,
    registers: usize,
    masks: usize,
    issues: Vec<Dispatch>,
    exports: Scope,
    competing: bool,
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
        self.last.len() - 1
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
        self.last[reg] = self.plan.issues.len();
        reg
    }

    fn arguments(&mut self, scope: &Scope, issue: &mut Dispatch, p: &LaneProgram) -> Arguments {
        Arguments::link(p, |key| {
            if let Some((root, tail)) = key.split_once('.') {
                if let Some(&base) = scope.fields.get(root) {
                    self.last[base] = self.plan.issues.len();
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

    fn lower(&mut self, step: &Step, mut issue: Dispatch, mut scope: Scope) -> View {
        match &step.op {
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
                let args = self.arguments(&scope, &mut issue, &c.program);
                issue.inputs.push(Some(args));
                if step.publish.mode == Write::Replace {
                    scope.fields.clear();
                    scope.replaced = true;
                }
                let mut by_root = HashMap::default();
                for (i, key) in c.outputs.iter().enumerate() {
                    let root = top(key);
                    let index = *by_root.entry(root).or_insert_with(|| {
                        let old = (step.publish.mode == Write::Patch
                            && (!scope.replaced || scope.fields.contains_key(root)))
                        .then(|| self.source(&scope, root, true));
                        let dst = self.alloc();
                        self.plan.modified.insert(Key::from(root));
                        scope.fields.insert(Key::from(root), dst);
                        issue.outputs.push(Definition {
                            key: Key::from(root),
                            dst,
                            old,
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

    fn build(mut self, code: &[Instruction]) -> Option<Branch> {
        let src = code[0].step.src.direct()?;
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
            let step = &op.step;
            self.plan.competing |= matches!(&step.op, Op::Choose(c) if !c.first);
            self.plan
                .retain
                .extend(step.retain.iter().map(|key| Key::from(top(key))));
            let direct;
            let edges: &[Edge] = match &step.src {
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
            let fused = op.stages.is_empty()
                || matches!(&step.op, Op::Compute(c)
                if c.outputs.iter().all(|k| !k.contains('.') && !scope.fields.contains_key(k)));
            let view = if fused {
                if !op.stages.is_empty() && !scope.replaced {
                    let Op::Compute(c) = &step.op else {
                        unreachable!()
                    };
                    self.plan.fresh.extend(c.outputs.iter().cloned());
                }
                self.lower(step, issue, scope)
            } else {
                issue.stage = Some(0);
                let mut view = self.lower(&op.stages[0], issue, scope);
                for (i, stage) in op.stages.iter().enumerate().skip(1) {
                    self.mask_last[view.mask] = self.plan.issues.len();
                    let next = Dispatch {
                        mask: view.mask,
                        stage: Some(i),
                        ..Default::default()
                    };
                    view = self.lower(stage, next, view.scope);
                }
                view
            };
            replacement_fork |= step.fork && view.scope.replaced;
            views.insert(step.dst, view);
        }
        let last = &code.last()?.step;
        // A replacement can introduce a shared root with explicit nulls.
        // Object identity then controls a later competing join.
        if !branched || matches!(last.op, Op::Choose(_)) || replacement_fork && self.plan.competing
        {
            return None;
        }
        let output = views.remove(&last.dst)?;
        self.mask_last[output.mask] = usize::MAX;
        for &reg in output.scope.fields.values() {
            self.last[reg] = usize::MAX;
        }
        self.plan.registers = self.last.len();
        self.plan.masks = self.mask_last.len();
        for (reg, pc) in self.last.into_iter().enumerate() {
            if let Some(op) = self.plan.issues.get_mut(pc) {
                op.retire.push(reg);
            }
        }
        for (mask, pc) in self.mask_last.into_iter().enumerate() {
            if let Some(op) = self.plan.issues.get_mut(pc) {
                op.release.push(mask);
            }
        }
        self.plan.exports = output.scope;
        self.plan.len = code.len();
        Some(self.plan)
    }
}

impl Branch {
    fn supports(step: &Step, receivers: &[Key]) -> bool {
        if step.history
            || step.remember.is_some()
            || !step.expose.is_empty()
            || step.select.is_some()
            || step.map.is_some()
            || step.publish.path.is_some()
            || !step.needs.is_empty()
            || step.gate.is_some()
            || step.publish.mode == Write::Assign
        {
            return false;
        }
        let eligible = |p: &LaneProgram| {
            let code = p.program();
            !code.needs_scope()
                && !code.shared_writes
                && !code.draws
                && !code.writes_env
                && code.timeless()
                && !code.reads().any(str::is_empty)
        };
        match &step.op {
            Op::Choose(choice) => {
                choice.output.is_none()
                    && step.publish.mode == Write::Replace
                    && choice.tests.iter().all(|test| match test {
                        Test::Expr(p) => eligible(p),
                        _ => true,
                    })
            }
            Op::Copy | Op::Fail(_) => step.publish.mode == Write::Replace,
            Op::Compute(c) => {
                eligible(&c.program)
                    && (!c.outputs.is_empty()
                        && c.outputs.len() == c.program.program().output_count()
                        || c.outputs.is_empty()
                            && c.program.literal().is_some_and(|v| {
                                v.as_object().is_some_and(|o| o.borrow().is_empty())
                            }))
                    && c.outputs.iter().enumerate().all(|(i, key)| {
                        !key.split('.').any(str::is_empty)
                            && !receivers
                                .iter()
                                .any(|r| r.is_empty() || DotPath::overlaps(r, key))
                            && !c.outputs[..i].iter().any(|old| DotPath::overlaps(old, key))
                    })
            }
            _ => false,
        }
    }

    // No slot defined in the interior can be observed outside the interval.
    // The last step alone may be a terminal. Other observation and effect
    // boundaries use the existing instruction, with its original source.
    pub fn link(code: &mut [Instruction], slots: usize, result: Slot, receivers: &[Key]) {
        let mut last = vec![0; slots];
        for (pc, op) in code.iter().enumerate() {
            op.step.src.reads(|id| last[id] = pc);
        }
        last[result] = usize::MAX;
        let mut start = 0;
        while start < code.len() {
            let Some(src) = code[start].step.src.direct() else {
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
                if matches!(&step.src, Source::Ending(_))
                    || matches!(&step.src, Source::Join(e) if e.is_empty())
                    || !Self::supports(step, receivers)
                {
                    break;
                }
                let mut closed = true;
                step.src.reads(|id| closed &= bound.contains(&id));
                if !closed || !bound.insert(step.dst) {
                    break;
                }
                split |= matches!(&step.src, Source::Join(e) if e.len() > 1 || e[0].arm.is_some());
                if through <= i && !matches!(step.op, Op::Choose(_)) {
                    end = i + 1;
                }
                through = through.max(last[step.dst]);
                if step.terminal {
                    break;
                }
            }
            if split && end > start {
                if let Some(mut plan) = Link::default().build(&code[start..end]) {
                    plan.ending = code.get(end).is_some_and(|op| {
                        matches!(&op.step.src,
                        Source::Ending(e) if e.len() == 1 && e[0].slot == code[end - 1].step.dst)
                    });
                    code[start].branch = Some(Box::new(plan));
                    start = end;
                    continue;
                }
            }
            start = end.max(start + 1);
        }
    }

    pub fn accepts(&self, data: &Data<'_>, trace: bool) -> bool {
        if data.root().is_some() || data.tracking.is_some() || data.nulls.is_some() {
            return false;
        }
        !data.fields.iter().any(|(k, value)| {
            if self.fresh.contains(top(k)) {
                return true;
            }
            // An unmodified top-level null is removed by the sole ending
            // in either case, but an intermediate trace may still see it
            // before an ending or a replacement. Elsewhere a shared nullable
            // root can make a second join identity-sensitive.
            self.competing
                && !k.contains('.')
                && (trace || !self.exports.replaced && (!self.ending || self.modified.contains(k)))
                && present(value)
                    .iter()
                    .zip(value.valued(data.rows))
                    .any(|(p, v)| *p & !v != 0)
        })
    }
}

// Positions are shared with the original record until an insertion. A
// deletion can split a key's positions, never an unrelated field's order.
type Positions = observation::Positions;

pub(in crate::compiled::runtime) struct Masked<'p, 'a> {
    plan: &'p Branch,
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
    pub fn open<'a>(
        &self,
        mut data: Data<'a>,
        active: Rc<[usize]>,
        trace: Option<(Slot, &dyn Host)>,
        view: observation::View<'a>,
    ) -> Masked<'_, 'a> {
        let rows = data.rows;
        // Native struct receivers otherwise produce a distinct object on
        // each load. Preserve the same handles for competing paths.
        let receivers: HashSet<Key> = data
            .fields
            .iter()
            .filter_map(|(k, value)| {
                let root = top(k);
                let retain = self.retain.contains(root) || self.modified.contains(root);
                ((k.contains('.') && retain)
                    || value.reconstructs_object() && (retain || self.competing))
                    .then(|| Key::from(root))
            })
            .collect();
        for key in receivers {
            data.retain_object(&key);
        }
        let file = File::bind(
            &data,
            &self.imports,
            &self.optional,
            self.missing,
            self.registers,
            None,
        );
        let mut positions = vec![vec![]; self.registers];
        let mut seed = |i, key: &Key, mask: Option<&BitsRef>| {
            if let Some(&reg) = self
                .imports
                .get(key)
                .filter(|_| self.modified.contains(key))
            {
                let bits = mask
                    .cloned()
                    .unwrap_or_else(|| present(file.get(reg)).into());
                positions[reg].push((i, bits));
            }
        };
        let next = if let Some(order) = &data.order {
            for (i, (key, mask)) in order.iter().enumerate() {
                seed(i, key, Some(mask));
            }
            order.len()
        } else {
            for (i, (key, _)) in data.fields.iter().enumerate() {
                seed(i, key, None);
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
        let same_rows = issue.incoming.iter().all(|id| *id == issue.incoming[0]);
        let mut append = Vec::new();
        for merge in &issue.merges {
            let mut value = None;
            let mut positions = Vec::new();
            for (range, reg) in &merge.sources {
                let Some(src) = &self.file.values[*reg] else {
                    continue;
                };
                // An identical scalar on identical rows is idempotent.
                // A wide fan-out can have hundreds of such edges per key.
                let end = if same_rows && src.scalar() && !self.plan.exports.replaced {
                    range.start + 1
                } else {
                    range.end
                };
                for i in range.start..end {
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
                    let merged = if value.is_none() && &*first[i] == edge.as_ref() {
                        input
                    } else {
                        Data::merge_field(value.as_ref(), &input, Some(&first[i]))
                    };
                    let mut added = present(&merged);
                    // Retain surviving slots. A new key from the first live
                    // edge keeps its original rank. Later edges append in
                    // their own insertion order, including restored keys.
                    keep(&mut positions, &mut added);
                    for (rank, bits) in &self.positions[*reg] {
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
                    value = Some(merged);
                }
            }
            self.positions[merge.dst] = positions;
            self.file.values[merge.dst] =
                Some(value.unwrap_or_else(|| data::absent(self.file.rows)));
        }
        append.sort_unstable_by_key(|(edge, rank, ..)| (*edge, *rank));
        for (_, _, dst, token) in append {
            if let Some((rank, _)) = self.positions[dst].iter_mut().find(|p| p.0 == token) {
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

    fn store(&mut self, output: &Definition, values: &[Leaf<'a>], step: &Step, rows: &Rc<[usize]>) {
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
            Data::from_fields(rows.len(), children).read("")
        };
        if rows.len() != self.file.rows {
            value = Leaf::scattered(value, rows.clone(), self.file.rows);
        }
        let mut positions = Vec::new();
        if step.publish.mode == Write::Patch {
            let old = output.old.and_then(|reg| self.file.values[reg].as_ref());
            value = Data::field(old, &value);
            if let Some(reg) = output.old {
                positions.clone_from(&self.positions[reg]);
            }
        }
        let mut added = present(&value);
        keep(&mut positions, &mut added);
        if !Bits::none(&added) {
            positions.push((self.next, added.into()));
            self.next += 1;
        }
        self.positions[output.dst] = positions;
        self.file.values[output.dst] = Some(value);
        Census::movement("branch store", rows.len(), 0);
    }

    // All incoming scopes agree on every register outside the merge list.
    // Use any issued predecessor for that shared history, replacing exactly
    // the different roots with the already merged values and order masks.
    fn observe(
        &mut self,
        step: &Step,
        stages: &[Step],
        rows: &[usize],
        raw: &[Leaf<'a>],
        mut hits: Vec<Vec<usize>>,
        mut passes: Vec<Vec<u8>>,
        failures: &[Option<Failure>],
        events: &mut [Vec<Event<'a>>],
        elapsed: u64,
    ) {
        let Some(views) = self.views.as_mut() else {
            return;
        };
        let issue = &self.plan.issues[self.pc];
        let mut input = match &step.src {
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
                            self.positions[merge.dst].clone(),
                        )
                    })
                    .collect(),
            );
        }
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
            let output = if matches!(source.op, Op::Compute(_)) {
                let definitions = if fused {
                    &issue.outputs[stage..=stage]
                } else {
                    &issue.outputs[..]
                };
                let base = match source.publish.mode {
                    Write::Replace => observation::View::default(),
                    _ => input.clone(),
                };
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
                                    self.positions[field.dst].clone(),
                                )
                            })
                            .collect(),
                    )
                }
            } else {
                input.clone()
            };
            if let Some(site) = source.site {
                let columns =
                    observation::Results::columns(if fused { &raw[stage..=stage] } else { raw });
                for (local, &row) in rows.iter().enumerate() {
                    let fault = failures[row].as_ref();
                    if fused && fault.is_some_and(|e| e.stage < stage) {
                        continue;
                    }
                    let failed = fault.is_some_and(|e| !fused || e.stage == stage);
                    let fact = Facts {
                        skipped: failed,
                        values: observation::Results::at(&columns, local),
                        hits: hits.get_mut(row).map(std::mem::take).unwrap_or_default(),
                        passes: passes.get_mut(row).map(std::mem::take).unwrap_or_default(),
                        ..Default::default()
                    };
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
        views.insert(step.dst, input);
    }

    // Return true at the sole escape point. Each VM instruction still owns
    // its issue, observation coordinate, error stage and release schedule.
    pub fn issue(
        &mut self,
        op: &Instruction,
        kernel: &mut Kernel<'_, 'a>,
        laned: &mut usize,
        events: &mut [Vec<Event<'a>>],
        mut locate: impl FnMut(&mut Failure, &Step, &[Step]),
    ) -> bool {
        loop {
            let plan = self.plan;
            let issue = &plan.issues[self.pc];
            let (step, stages) = match issue.stage {
                Some(i) => (&op.stages[i], &[][..]),
                None => (&op.step, op.stages.as_slice()),
            };
            if issue.incoming.len() > 1 {
                self.join(issue);
            }
            let mask = &self.masks[issue.mask];
            let rows: Rc<[usize]> = if !self.failed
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
                    self.file.values[dst] = Some(Data::member(self.file.get(src), key));
                }
                #[cfg(test)]
                inspect::issue(step);
                let start = kernel.trace.then(std::time::Instant::now);
                let mut raw = Vec::new();
                let mut hits = Vec::new();
                let mut passes = Vec::new();
                let operation = match &step.op {
                    Op::Choose(c) => {
                        *laned += 1;
                        let masks = &mut self.masks[issue.arms.clone()];
                        if kernel.trace {
                            hits.resize_with(self.file.rows, Vec::new);
                        }
                        passes = kernel.route(
                            c,
                            self.file.rows,
                            rows.to_vec(),
                            |k, p, selected, arm, suppress| {
                                let args = issue.inputs[arm].as_ref().unwrap();
                                Census::movement("branch predicate", selected.len(), 0);
                                #[cfg(test)]
                                inspect::column(inspect::ColumnEvent::Operand {
                                    reads: args.columns.iter().map(|(_, r)| *r).collect(),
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
                        let at = (rows.len() != self.file.rows).then_some(rows.as_ref());
                        let values = args.evaluate(kernel, &c.program, &self.file, at, 0, false);
                        Census::movement("register issue", rows.len(), 0);
                        #[cfg(test)]
                        inspect::column(inspect::ColumnEvent::Issue {
                            reads: args.columns.iter().map(|(_, r)| *r).collect(),
                            writes: issue.outputs.iter().map(|s| s.dst).collect(),
                            rows: rows.len(),
                        });
                        for output in &issue.outputs {
                            self.store(output, &values, step, &rows);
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
                            kernel.failures[row] =
                                Some(Failure::new(0, Reason::Message(message.clone())));
                        }
                        "vm Fail"
                    }
                    _ => unreachable!(),
                };
                Census::movement(operation, rows.len(), 0);
                if let Some(start) = start {
                    self.observe(
                        step,
                        stages,
                        &rows,
                        &raw,
                        hits,
                        passes,
                        kernel.failures,
                        events,
                        start.elapsed().as_nanos() as u64,
                    );
                }
                for &row in rows.iter() {
                    if let Some(e) = &mut kernel.failures[row] {
                        self.failed = true;
                        locate(e, step, stages);
                    }
                }
            }
            for &reg in &issue.retire {
                self.positions[reg].clear();
                if self.file.values[reg].take().is_some() {
                    Census::movement("register retire", 1, 0);
                    #[cfg(test)]
                    inspect::column(inspect::ColumnEvent::Retire(reg));
                }
            }
            for &id in &issue.release {
                self.masks[id] = Rc::from([]);
            }
            self.pc += 1;
            if issue.stage.is_none_or(|i| i + 1 == op.stages.len()) {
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

    pub fn publish(mut self) -> (Data<'a>, Rc<[usize]>) {
        let last = self.plan.issues.last().unwrap();
        let at = Bits::rows(&self.masks[last.mask]).collect();
        let exports = &self.plan.exports.fields;
        let mut output = self.carry;
        let ordered =
            output.order.is_some() || exports.values().any(|&reg| self.positions[reg].len() > 1);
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
            let Some(value) = self.file.values[reg].take() else {
                continue;
            };
            let positions = &self.positions[reg];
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
                for (rank, mask) in self.positions[reg].drain(..) {
                    slots.push((rank, (key.clone(), mask)));
                }
            }
            slots.sort_by_key(|p| p.0);
            Census::movement("branch order slots", slots.len(), 0);
            output.order = Some(slots.into_iter().map(|(_, slot)| slot).collect());
        }
        fields.sort_by_key(|p| p.0);
        output
            .fields
            .extend(fields.into_iter().map(|(_, field)| field));
        Census::movement("branch publish", exports.len(), 0);
        #[cfg(test)]
        inspect::column(inspect::ColumnEvent::Publish(exports.len()));
        (output, at)
    }
}

fn keep(positions: &mut Positions, added: &mut [u64]) {
    positions.retain_mut(|(_, mask)| {
        for (was, new) in Rc::make_mut(mask).iter_mut().zip(&mut *added) {
            *was &= *new;
            *new &= !*was;
        }
        !Bits::none(mask)
    });
}
