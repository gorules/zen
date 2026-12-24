use super::*;
use crate::compiled::intake::Intake;
use crate::compiled::wire::Json;
use crate::policy::refs::Pools;
use std::borrow::Cow;
use zen_expression::lane::rows::{BySlot, Observe};

impl<'a> Frame<'a> {
    pub(super) fn admit(&mut self, p: &Policy, cx: &mut Context) {
        let schema = &p.schema.input_schema;
        let n = self.data.len();
        let zone = cx.evaluation.timezone;
        let mut pools = vec![];
        if !p.pools.is_empty() {
            pools.extend((0..n).map(|r| Pools::new(&self.data.at(Slot::ROOT, r), &p.pools)))
        }
        let mut intake = Intake {
            schema,
            layout: self.data.layout(),
            lists: &p.lists,
            pools: &pools,
            zone,
            passed: vec![false; n],
            dates: vec![],
        };
        if let Some(Column::Struct(columns)) = self.data.input(Slot::ROOT) {
            intake.passed.fill(true);
            intake.check(columns)
        }
        let Intake { passed, dates, .. } = intake;
        let mut converted = vec![];
        for r in (0..n).filter(|&r| !passed[r]) {
            let raw = self.data.at(Slot::ROOT, r);
            if schema.accepts(&raw, pools.get(r)) {
                continue;
            }
            cx.observe(|d| d.records += 1);
            let input = raw.materialize();
            let date = schema.convert_dates(&input, zone);
            let valid = |v: &Variable| schema.accepts(&v.clone().into(), pools.get(r));
            if !date.as_ref().is_some_and(valid) {
                let errors = schema.validate(date.as_ref().unwrap_or(&input));
                if !errors.is_empty() {
                    let error = PolicyError::InputValidationFailed { errors };
                    self.fail(r, EvaluationError::Policy(error));
                    continue;
                }
            }
            converted.extend(date.map(|v| (r, v)))
        }
        if converted.is_empty() {
            for d in dates {
                let mut out = self.data.buffer();
                *out.values() = d.values;
                match d.list {
                    None => self.publish(d.slot, out),
                    Some(list) => {
                        let k = self.expand(p, list, cx).expect("items with dates");
                        let id = self.members[k].id;
                        self.data.items(id).set(d.slot, out)
                    }
                }
            }
        } else {
            for r in (0..n).filter(|&r| passed[r] && !dates.is_empty()) {
                let input = self.data.at(Slot::ROOT, r).materialize();
                converted.extend(schema.convert_dates(&input, zone).map(|v| (r, v)))
            }
            let mut out = self.data.buffer();
            out.values()
                .extend((0..n).map(|r| self.data.at(Slot::ROOT, r)));
            for (r, v) in converted {
                out.replace(r, v.into())
            }
            self.publish(Slot::ROOT, out)
        }
        let pooled = |t: &EntityList| p.references.iter().any(|f| f.pool == t.source);
        for &i in p.written.iter().filter(|&&i| pooled(&p.lists[i])) {
            self.expand(p, i, cx);
        }
        for field in &p.references {
            let mut out = self.data.buffer();
            out.values().extend((0..n).map(|r| {
                let resolve = |v: Cell<'a>| {
                    let found = v.text().and_then(|id| pools[r].find(&field.target, id));
                    found.map_or(v, |i| {
                        (self.data.element(field.pool, r, i))
                            .unwrap_or_else(|| self.data.at(field.pool, r).element(i))
                    })
                };
                let v = self.data.at(field.slot, r);
                match v.list_len().filter(|_| field.array) {
                    Some(len) => Variable::from_array(
                        (0..len)
                            .map(|i| resolve(v.element(i)).materialize())
                            .collect(),
                    )
                    .into(),
                    None if field.array => v,
                    None => resolve(v),
                }
            }));
            self.publish(field.slot, out)
        }
        self.require(p);
        for &i in p.written.iter().filter(|&&i| !pooled(&p.lists[i])) {
            self.expand(p, i, cx);
        }
    }
    fn require(&mut self, p: &Policy) {
        let rows: Vec<_> = (0..self.data.len()).collect();
        let mut gaps = vec![];
        for (record, fields) in &p.asked {
            if self.data.reader(*record).kinds(&rows).has(Kinds::RECORD) {
                gaps.extend(fields.iter().filter(|&&s| self.data.absent(s, &rows)))
            }
        }
        let open = |steps: &[Slot]| steps.iter().any(|s| gaps.contains(s));
        let open = |req: &&Required| open(&req.steps) && open(&req.fallback);
        let open: Vec<_> = p.required.iter().filter(open).collect();
        if open.is_empty() {
            return;
        }
        for r in 0..self.data.len() {
            let missing = |steps: &[Slot]| {
                for &slot in steps {
                    let parent = self.data.layout()[slot].parent;
                    if !self.data.observe(parent, r).is_record() {
                        return false;
                    }
                    if self.data.observe(slot, r).is_null() {
                        return true;
                    }
                }
                false
            };
            let missing: Vec<_> = open
                .iter()
                .filter(|req| missing(&req.steps) && missing(&req.fallback))
                .map(|req| req.path.clone())
                .collect();
            if !missing.is_empty() {
                self.fail(
                    r,
                    EvaluationError::Policy(PolicyError::MissingRequiredInputs {
                        goals: p.goals.clone(),
                        missing,
                    }),
                )
            }
        }
    }
    pub(super) fn policy(&mut self, p: &Policy, rows: &[usize], cx: &mut Context) {
        // Imports are linked into the same block address space. Reuse
        // per-block demand masks across runs, including partial selections.
        let mut visited = std::mem::take(&mut self.visited);
        visited.resize_with(p.blocks.len(), Vec::new);
        for mask in &mut visited {
            mask.clear();
            mask.resize(self.data.len(), false)
        }
        for (roots, group, _) in p.span.batches(&p.roots, rows) {
            for &root in roots {
                self.demand(p, root, group, &mut visited, cx)
            }
        }
        self.visited = visited;
        for members in &self.members {
            self.data.items(members.id).unshare()
        }
    }
    fn demand(
        &mut self,
        p: &Policy,
        id: BlockId,
        rows: &[usize],
        visited: &mut [Vec<bool>],
        cx: &mut Context,
    ) {
        let b = &p.blocks[id.0];
        let seen = &mut visited[id.0];
        let mut active = Cow::Borrowed(rows);
        if self.failed != 0 || rows.iter().any(|&r| seen[r]) {
            active = Cow::Owned(
                rows.iter()
                    .copied()
                    .filter(|&r| self.live(r) && !std::mem::replace(&mut seen[r], true))
                    .collect(),
            );
        } else {
            for &r in rows {
                seen[r] = true
            }
        }
        if active.is_empty() {
            return;
        }
        for read in &b.needs {
            for &dep in &read.writers {
                self.demand(p, dep, &active, visited, cx)
            }
        }
        if self.failed != 0 {
            active.to_mut().retain(|&r| self.live(r));
        }
        if active.is_empty() {
            return;
        }
        let caller = cx.journal.as_deref_mut().and_then(|journal| {
            let rows = active.iter().copied();
            journal.enter(Some(&b.owner.policy_path), &b.owner.block_id, rows)
        });
        match &b.member {
            Some(member) => self.member(p, b, member, &active, visited, cx),
            None => self.single(p, b, active, visited, cx),
        }
        if let Some(journal) = cx.journal.as_deref_mut() {
            journal.leave(caller, std::iter::empty())
        }
    }
    fn single(
        &mut self,
        p: &Policy,
        b: &Block,
        mut active: Cow<[usize]>,
        visited: &mut [Vec<bool>],
        cx: &mut Context,
    ) {
        let mut picks = if let Op::Switch(s) = &b.op {
            let mut picks = vec![];
            self.select(s, &active, Site::Policy(b), &mut picks, cx);
            self.conditional(p, s, &picks, &active, None, visited, cx);
            if self.failed != 0 {
                active.to_mut().retain(|&r| self.live(r));
            }
            picks
        } else {
            vec![]
        };
        self.block(b, &active, &mut picks, cx);
        self.report(&active, cx);
        if cx.options.trace {
            let notes = self.notes.take();
            let mut executions = Executions::new(p, b, &self.data, &picks, notes);
            for &r in active.iter().filter(|&&r| self.errors[r].is_none()) {
                executions.write(&mut self.traces[r], &[r], None)
            }
        }
        self.withhold(b, &active)
    }
    /// Nothing is stored below a null or any other value without fields.
    fn withhold(&mut self, b: &Block, rows: &[usize]) {
        let without = Kinds::from_iter([Kinds::NULL, Kinds::FIELDLESS]);
        for &slot in &b.writes {
            for parent in self.data.layout().ancestors(slot) {
                let parent = self.data.reader(parent);
                if parent.kinds(rows).has(without) {
                    let bare = |r: &usize| parent.observe(*r).kind().has(without);
                    let bare: Vec<_> = rows.iter().copied().filter(bare).collect();
                    drop(parent);
                    self.write(slot, &bare, |_, _| Cell::Missing)
                }
            }
        }
    }
    // Coalesce the next requested writer of each parent. Different
    // dependency orders must not reorder a parent's first failure.
    fn conditional(
        &mut self,
        p: &Policy,
        s: &Switch,
        picks: &[Pick],
        rows: &[usize],
        list: Option<usize>,
        visited: &mut [Vec<bool>],
        cx: &mut Context,
    ) {
        self.report(rows, cx);
        let mut waves: Vec<Vec<(BlockId, Vec<usize>)>> = Vec::new();
        let mut writers = Vec::new();
        for &r in rows.iter().filter(|r| self.live(**r)) {
            writers.clear();
            let mut add = |read: &Read| {
                for &id in &read.writers {
                    if !visited[id.0][r] && !writers.contains(&id) {
                        writers.push(id)
                    }
                }
            };
            if let Some(k) = list {
                let mut reads: Vec<_> = picks[self.members[k].spans[r].0.clone()]
                    .iter()
                    .flat_map(|pick| pick.reads(s))
                    .collect();
                reads.sort_by_key(|rd| &rd.path);
                reads.into_iter().for_each(add);
            } else {
                picks[r].reads(s).for_each(&mut add)
            }
            for (j, &id) in writers.iter().enumerate() {
                if j == waves.len() {
                    waves.push(vec![])
                }
                let wave = &mut waves[j];
                if let Some((_, batch)) = wave.iter_mut().find(|(dep, _)| *dep == id) {
                    batch.push(r)
                } else {
                    wave.push((id, vec![r]))
                }
            }
        }
        for (id, mut batch) in waves.into_iter().flatten() {
            batch.retain(|&r| self.live(r) && !visited[id.0][r]);
            if batch.is_empty() {
                continue;
            }
            self.demand(p, id, &batch, visited, cx)
        }
    }
    fn block(&mut self, b: &Block, rows: &[usize], picks: &mut Vec<Pick>, cx: &mut Context) {
        let site = Site::Policy(b);
        match &b.op {
            Op::Assign(a) => self.assign(a, rows, site, cx),
            Op::Assert(t, c) => self.assertion(b, t, c, rows, picks, cx),
            Op::Switch(s) => self.commit(s, rows, site, picks, cx),
            _ => unreachable!(),
        }
    }
    fn member(
        &mut self,
        p: &Policy,
        b: &Block,
        m: &Member,
        rows: &[usize],
        visited: &mut [Vec<bool>],
        cx: &mut Context,
    ) {
        let Some(k) = self.expand(p, m.list, cx) else {
            return;
        };
        let list = &p.lists[m.list];
        let id = self.members[k].id;
        let spans = |f: &Self, r: usize| f.members[k].spans[r].0.clone();
        let mut selected: Vec<_> = rows.iter().flat_map(|&r| spans(self, r)).collect();
        selected.sort_unstable();
        if selected.is_empty() {
            return;
        }
        // Items share the draws of their row, so each one finishes in turn.
        let step = match b.effects > 0 && b.op.in_turn() {
            true => 1,
            false => selected.len(),
        };
        let mut picks = vec![];
        let mut rows = Cow::Borrowed(rows);
        if let Op::Switch(s) = &b.op {
            self.bind(k, list, b, m, cx);
            self.lend(k, &rows, |_, state| {
                for items in selected.chunks(step) {
                    (state.frame).select(s, items, Site::Policy(b), &mut picks, cx)
                }
            });
            self.conditional(p, s, &picks, &rows, Some(k), visited, cx);
            if self.failed > 0 {
                rows.to_mut().retain(|&r| self.live(r))
            }
        }
        self.bind(k, list, b, m, cx);
        self.lend(k, &rows, |parent, state| {
            if parent.failed > 0 {
                selected.retain(|&i| parent.errors[state.parents[i]].is_none())
            }
            for items in selected.chunks(step) {
                state.frame.block(b, items, &mut picks, cx)
            }
            if cx.options.trace {
                let notes = state.frame.notes.take();
                let mut executions = Executions::new(p, b, &state.frame.data, &picks, notes);
                for &r in &*rows {
                    let (span, single) = state.spans[r].clone();
                    let items: Vec<_> = span
                        .take_while(|&i| state.frame.live(i))
                        .filter(|i| selected.binary_search(i).is_ok())
                        .collect();
                    let mut path = Json::path(&list.path);
                    if !single && items.len() == 1 {
                        path.push_str("/0")
                    }
                    if !items.is_empty() {
                        executions.write(&mut parent.traces[r], &items, Some(&path))
                    }
                }
            }
            state.frame.withhold(b, &selected);
        });
        self.report(&rows, cx);
        let escaped = self.data.items(id).escaped();
        self.changed(if escaped { Slot::ROOT } else { list.source })
    }
    /// Lend the list domain to its items while `run` executes, then raise
    /// their errors to the parent rows.
    fn lend(&mut self, k: usize, rows: &[usize], run: impl FnOnce(&mut Self, &mut Members<'a>)) {
        let mut members = std::mem::take(&mut self.members);
        let state = &mut members[k];
        self.data.lend(state.id, &mut state.frame.data);
        run(self, state);
        self.data.lend(state.id, &mut state.frame.data);
        let spans = rows.iter().map(|&r| (r, state.spans[r].0.clone()));
        self.raise(&mut state.frame, spans);
        self.members = members
    }
    fn expand(&mut self, p: &Policy, index: usize, cx: &mut Context) -> Option<usize> {
        if let Some(k) = self.members.iter().position(|m| m.list == index) {
            return Some(k);
        }
        let list = &p.lists[index];
        let n = self.data.len();
        let mut frame = self.take_child();
        let data = &mut frame.data;
        let (offsets, mut items, mut absent) = self.data.spread(list.source, 0..n, data);
        let mut singles = vec![];
        for (k, (_, v)) in absent.iter().enumerate() {
            if v.is_record() {
                items.push(v.clone());
                singles.push(k)
            }
        }
        let len = offsets[n] + singles.len();
        if len == 0 {
            self.children.push(frame);
            return None;
        }
        frame.start_child(len, cx);
        frame.data.adopt(list.item, items);
        frame.data.share(list.item);
        let mut parents = Column::parents(&offsets, 0..n);
        let mut spans: Vec<_> = offsets.windows(2).map(|w| (w[0]..w[1], false)).collect();
        for (i, k) in (offsets[n]..).zip(singles) {
            let (r, v) = &mut absent[k];
            *v = frame.data.at(list.item, i);
            spans[*r] = (i..i + 1, true);
            parents.push(*r)
        }
        frame.descend(self, parents.iter().copied());
        let id = (self.data).publish_list(list.source, offsets, &mut frame.data, list.item);
        self.data.list_exceptions(list.source, absent);
        self.members.push(Members {
            list: index,
            id,
            parents: parents.into(),
            spans,
            bound: vec![],
            frame,
        });
        Some(self.members.len() - 1)
    }
    fn bind(&mut self, k: usize, list: &EntityList, b: &Block, m: &Member, cx: &Context) {
        let layout = self.data.layout();
        let state = &mut self.members[k];
        let entity = |s: Slot| s == list.entity || layout.ancestors(s).any(|a| a == list.entity);
        let traced = (b.operands.iter())
            .map(|(_, slot)| slot)
            .filter(|&&s| cx.options.trace && !entity(s));
        for &slot in m.parents.iter().chain(traced) {
            if state.claim(layout, slot, slot, Slot::ROOT) {
                self.data.bind_items(state.id, slot, slot, &state.parents)
            }
        }
        let items = self.data.items(state.id);
        items.forward(list.entity, list.item);
        for &(view, item, parent) in &m.owners {
            if !state.claim(layout, view, parent, list.entity) {
                continue;
            }
            self.data.bind_items(state.id, view, parent, &state.parents);
            let items = self.data.items(state.id);
            let own: Vec<_> = (0..items.len())
                .filter(|&i| {
                    let v = items.observe(list.item, i);
                    let name = list.owner.as_ref().expect("owner");
                    !v.is_record() || !matches!(v.field(name), Cell::Missing)
                })
                .collect();
            items.copy(view, item, &own)
        }
    }
}

pub(super) struct Members<'a> {
    list: usize,
    id: usize,
    parents: std::rc::Rc<[usize]>,
    spans: Vec<(std::ops::Range<usize>, bool)>,
    bound: Vec<(Slot, Slot)>,
    pub(super) frame: Box<Frame<'a>>,
}
impl Members<'_> {
    pub(super) fn release(&mut self, layout: &Slots, write: Slot) {
        self.bound.retain(|&(_, s)| {
            s != write
                && !layout.ancestors(s).any(|a| a == write)
                && !layout.ancestors(write).any(|a| a == s)
        })
    }
    fn claim(&mut self, layout: &Slots, slot: Slot, source: Slot, root: Slot) -> bool {
        let within = |a: Slot, b: Slot| a == b || layout.ancestors(a).any(|s| s == b);
        if (self.bound.iter()).any(|&(b, _)| within(slot, b) && within(b, root)) {
            return false;
        }
        self.bound.retain(|&(b, _)| !within(b, slot));
        self.bound.push((slot, source));
        true
    }
}
