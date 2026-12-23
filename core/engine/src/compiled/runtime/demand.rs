use super::*;
use crate::compiled::wire::Json;
use crate::policy::refs::Pools;
use std::borrow::Cow;

impl<'a> Frame<'a> {
    pub(super) fn admit(&mut self, p: &Policy, cx: &mut Context) {
        let schema = &p.schema.input_schema;
        let n = self.data.len();
        let typed = p.references.is_empty()
            && matches!(self.data.input(Slot::ROOT),Some(Column::Struct(c)) if schema.accepts_columns(c));
        let mut converted = vec![];
        let mut pools = vec![];
        for r in 0..if typed { 0 } else { n } {
            let raw = self.data.at(Slot::ROOT, r);
            pools.push(Pools::new(&raw, &p.pools));
            if schema.accepts(&raw, &pools[r]) {
                continue;
            }
            cx.observe(|d| d.records += 1);
            let input = raw.materialize();
            let dates = schema.convert_dates(&input, cx.evaluation.timezone);
            let errors = schema.validate(dates.as_ref().unwrap_or(&input));
            if !errors.is_empty() {
                self.fail(
                    r,
                    EvaluationError::Policy(PolicyError::InputValidationFailed { errors }),
                );
            } else if let Some(v) = dates {
                converted.push((r, v))
            }
        }
        if !converted.is_empty() {
            let mut out = self.data.buffer();
            out.values()
                .extend((0..n).map(|r| self.data.at(Slot::ROOT, r)));
            for (r, v) in converted {
                out.replace(r, v.into())
            }
            self.publish(Slot::ROOT, out)
        }
        let pooled = |t: &Table| p.references.iter().any(|f| f.pool == t.source);
        for &i in p.written.iter().filter(|&&i| pooled(&p.tables[i])) {
            self.table(p, i, cx);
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
        for &i in p.written.iter().filter(|&&i| !pooled(&p.tables[i])) {
            self.table(p, i, cx);
        }
    }
    fn require(&mut self, p: &Policy) {
        let dense = |slots: &[Slot]| {
            slots.iter().all(|&s| {
                matches!(
                    self.data.input(s),
                    Some(
                        Column::I64(_)
                            | Column::Decimal(_)
                            | Column::Bool(_)
                            | Column::Struct(_)
                            | Column::Text(_)
                    )
                )
            })
        };
        if p.required
            .iter()
            .all(|req| dense(&req.steps) || dense(&req.fallback))
        {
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
            let missing: Vec<_> = p
                .required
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
    }
    // Coalesce the next requested writer of each parent. Different
    // dependency orders must not reorder a parent's first failure.
    fn conditional(
        &mut self,
        p: &Policy,
        s: &Switch,
        picks: &[Pick],
        rows: &[usize],
        table: Option<usize>,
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
            if let Some(k) = table {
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
        let Some(k) = self.table(p, m.table, cx) else {
            return;
        };
        let table = &p.tables[m.table];
        let id = self.members[k].id;
        let spans = |f: &Self, r: usize| f.members[k].spans[r].0.clone();
        let mut selected: Vec<_> = rows.iter().flat_map(|&r| spans(self, r)).collect();
        selected.sort_unstable();
        if selected.is_empty() {
            return;
        }
        // Items share the draws of their row, so each one finishes in turn.
        let step = match b.effects {
            0 | 1 => selected.len(),
            _ => 1,
        };
        self.bind(k, table, b, m, cx);
        self.data.lend(id, &mut self.members[k].frame.data);
        let mut picks = vec![];
        let mut rows = Cow::Borrowed(rows);
        if let Op::Switch(s) = &b.op {
            let frame = &mut self.members[k].frame;
            for items in selected.chunks(step) {
                frame.select(s, items, Site::Policy(b), &mut picks, cx)
            }
            self.data.lend(id, &mut frame.data);
            if frame.failed > 0 {
                for &r in &*rows {
                    let span = spans(self, r);
                    let mut errors = self.members[k].frame.errors[span].iter_mut();
                    if let Some(err) = errors.find_map(Option::take) {
                        self.fail(r, *err)
                    }
                }
            }
            self.conditional(p, s, &picks, &rows, Some(k), visited, cx);
            if self.failed > 0 {
                rows.to_mut().retain(|&r| self.live(r))
            }
            self.bind(k, table, b, m, cx);
            self.data.lend(id, &mut self.members[k].frame.data);
        }
        let state = &mut self.members[k];
        if self.failed > 0 {
            selected.retain(|&i| self.errors[state.parents[i]].is_none())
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
                let mut path = Json::path(&table.path);
                if !single && items.len() == 1 {
                    path.push_str("/0")
                }
                if !items.is_empty() {
                    executions.write(&mut self.traces[r], &items, Some(&path))
                }
            }
        }
        for &item in &m.writes {
            state.frame.write(item, &state.bare, |_, _| Cell::Missing)
        }
        self.data.lend(id, &mut state.frame.data);
        if state.frame.failed > 0 {
            for &r in &*rows {
                let span = spans(self, r);
                let mut errors = self.members[k].frame.errors[span].iter_mut();
                if let Some(err) = errors.find_map(Option::take) {
                    self.fail(r, *err)
                }
            }
        }
        self.report(&rows, cx);
        let escaped = self.data.items(id).escaped();
        for members in &mut self.members {
            members.release(
                self.data.layout(),
                if escaped { Slot::ROOT } else { table.source },
            )
        }
    }
    fn table(&mut self, p: &Policy, index: usize, cx: &mut Context) -> Option<usize> {
        if let Some(k) = self.members.iter().position(|m| m.table == index) {
            return Some(k);
        }
        let table = &p.tables[index];
        let n = self.data.len();
        let mut frame = self.take_child();
        let mut items = frame.data.buffer();
        let mut offsets = vec![0];
        let mut absent = vec![];
        let mut singles = vec![];
        let direct = (self.data.input(table.source).and_then(Column::items))
            .filter(|(o, c)| matches!(c, Column::Struct(_)) && o.len() == n + 1);
        let values = items.values();
        if let Some((o, _)) = direct {
            offsets = o.to_vec()
        } else {
            for r in 0..n {
                let v = self.data.at(table.source, r);
                if let Some(len) = v.list_len() {
                    values.extend((0..len).map(|i| v.element(i)))
                } else {
                    if v.is_record() {
                        singles.push((absent.len(), v.clone()))
                    }
                    absent.push((r, v))
                }
                offsets.push(values.len())
            }
            values.extend(singles.iter().map(|v| v.1.clone()))
        }
        let len = offsets[n] + singles.len();
        if len == 0 {
            self.children.push(frame);
            return None;
        }
        let bare = (values.iter().enumerate())
            .filter_map(|(i, v)| (!v.is_record()).then_some(i))
            .collect();
        frame.start_child(len, cx);
        match direct {
            Some((_, column)) => frame.data.bind(table.item, *column),
            None => frame.data.set(table.item, items),
        }
        frame.data.share(table.item);
        let mut spans: Vec<_> = offsets.windows(2).map(|w| (w[0]..w[1], false)).collect();
        for (i, &(k, _)) in (offsets[n]..).zip(&singles) {
            let (r, v) = &mut absent[k];
            *v = frame.data.at(table.item, i);
            spans[*r] = (i..i + 1, true)
        }
        let mut parents = vec![0; len];
        for (r, (span, _)) in spans.iter().enumerate() {
            parents[span.clone()].fill(r)
        }
        frame.descend(self, parents.iter().copied(), cx);
        let id = (self.data).publish_list(table.source, offsets, &mut frame.data, table.item);
        self.data.list_exceptions(table.source, absent);
        self.members.push(Members {
            table: index,
            id,
            parents: parents.into(),
            spans,
            bare,
            bound: vec![],
            frame,
        });
        Some(self.members.len() - 1)
    }
    fn bind(&mut self, k: usize, table: &Table, b: &Block, m: &Member, cx: &Context) {
        let layout = self.data.layout();
        let state = &mut self.members[k];
        let entity = |s: Slot| s == table.entity || layout.ancestors(s).any(|a| a == table.entity);
        let traced = (b.operands.iter())
            .map(|(_, slot)| slot)
            .filter(|&&s| cx.options.trace && !entity(s));
        for &slot in m.parents.iter().chain(traced) {
            if state.claim(layout, slot, slot, Slot::ROOT) {
                self.data.bind_items(state.id, slot, slot, &state.parents)
            }
        }
        let items = self.data.items(state.id);
        items.forward(table.entity, table.item);
        for &(view, item, parent) in &m.owners {
            if !state.claim(layout, view, parent, table.entity) {
                continue;
            }
            self.data.bind_items(state.id, view, parent, &state.parents);
            let items = self.data.items(state.id);
            let own: Vec<_> = (0..items.len())
                .filter(|&i| {
                    let v = items.observe(table.item, i);
                    let name = table.owner.as_ref().expect("owner");
                    !v.is_record() || !matches!(v.field(name), Cell::Missing)
                })
                .collect();
            items.write(view, &own, |data, i| data.at(item, i))
        }
    }
}

pub(super) struct Members<'a> {
    table: usize,
    id: usize,
    parents: std::rc::Rc<[usize]>,
    spans: Vec<(std::ops::Range<usize>, bool)>,
    bare: Vec<usize>,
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
