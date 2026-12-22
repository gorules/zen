use super::*;
use crate::policy::{evaluator::StoreOps, refs::RefPoolIndex};
use matching::Pick;

impl<'a> Frame<'a> {
    pub(super) fn admit(&mut self, p: &Policy, cx: &mut Context) {
        let schema = &p.schema.input_schema;
        let refs = &p.schema.reference_fields;
        let n = self.data.len();
        let typed = matches!(self.data.input(Slot::ROOT),Some(Column::Struct(c)) if schema.accepts_columns(c));
        let mut converted = vec![];
        if !typed || !refs.is_empty() || p.members {
            for r in 0..n {
                let raw = self.data.at(Slot::ROOT, r);
                cx.observe(|d| d.records += 1);
                let input = raw.materialize();
                let dates = schema.convert_dates(&input);
                let store = dates.as_ref().unwrap_or(&input);
                let errors = schema.validate(store);
                if !errors.is_empty() {
                    self.fail(
                        r,
                        EvaluationError::Policy(PolicyError::InputValidationFailed { errors }),
                    );
                    continue;
                }
                if !refs.is_empty() {
                    let store = store.deep_clone();
                    let index =
                        RefPoolIndex::from_input(&store, refs.iter().map(|f| f.target.clone()));
                    store.hydrate_references(refs, &index);
                    converted.push((r, store));
                } else if p.members {
                    // A computed list can alias members subsequently written in
                    // another block. Establish isolation once before those reads.
                    converted.push((
                        r,
                        if matches!(raw, Cell::Json(_)) {
                            store.clone()
                        } else {
                            store.deep_clone()
                        },
                    ));
                } else if let Some(v) = dates {
                    converted.push((r, v))
                }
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
        for r in 0..n {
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
        for (offset, roots, group, serial) in p.span.batches(&p.roots, rows) {
            for (i, &root) in roots.iter().enumerate() {
                let width = p.windows.get(offset + i).copied().unwrap_or(0);
                if width > 0 && (!serial || (group.first() == rows.first() && rows.len() > 1)) {
                    let mut sets = vec![];
                    for id in &roots[i..i + width] {
                        let live = if visited[id.0].contains(&true) {
                            std::borrow::Cow::Owned(
                                rows.iter()
                                    .copied()
                                    .filter(|&r| !visited[id.0][r])
                                    .collect(),
                            )
                        } else {
                            std::borrow::Cow::Borrowed(rows)
                        };
                        sets.push((p.blocks[id.0].op.assignments().expect("root region"), live))
                    }
                    self.prepare(
                        sets.iter().flat_map(|(a, live)| {
                            a.iter().map(move |a| (&a.source, live.as_ref()))
                        }),
                        cx,
                    )
                }
                self.demand(p, root, group, &mut visited, cx)
            }
        }
        self.visited = visited;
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
        let mut active = std::borrow::Cow::Borrowed(rows);
        if self.failed != 0 || rows.iter().any(|&r| seen[r]) {
            active = std::borrow::Cow::Owned(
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
        if let Some(member) = &b.member {
            self.members(p, b, member, &active, visited, cx);
            return;
        }
        let mut picks = if let Op::Switch(s) = &b.op {
            let picks = self.select(s, &active, Site::Policy(b), cx);
            self.conditional(p, s, &picks, &active, None, visited, cx);
            if self.failed != 0 {
                active.to_mut().retain(|&r| self.live(r));
            }
            picks
        } else {
            vec![]
        };
        self.block(p, b, &active, &mut picks, cx);
    }
    // Coalesce the next requested writer of each parent. Different
    // dependency orders must not reorder a parent's first failure.
    fn conditional(
        &mut self,
        p: &Policy,
        s: &Switch,
        picks: &[Pick],
        rows: &[usize],
        offsets: Option<(&[usize], bool)>,
        visited: &mut [Vec<bool>],
        cx: &mut Context,
    ) {
        let mut waves: Vec<Vec<(BlockId, Vec<usize>)>> = Vec::new();
        let mut writers = Vec::new();
        for (i, &r) in rows.iter().enumerate().filter(|(_, r)| self.live(**r)) {
            writers.clear();
            let mut add = |read: &Read| {
                for &id in &read.writers {
                    if !visited[id.0][r] && !writers.contains(&id) {
                        writers.push(id)
                    }
                }
            };
            if let Some((o, absolute)) = offsets {
                let index = if absolute { r } else { i };
                let mut reads: Vec<_> = picks[o[index]..o[index + 1]]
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
            cx.observe(|d| d.dependency_widths.push(batch.len()));
            self.demand(p, id, &batch, visited, cx)
        }
    }
    fn block(
        &mut self,
        p: &Policy,
        b: &Block,
        rows: &[usize],
        picks: &mut [Pick],
        cx: &mut Context,
    ) {
        let mut events = cx.options.trace.then(|| {
            (0..self.data.len())
                .map(|_| Observation::default())
                .collect::<Vec<_>>()
        });
        let site = Site::Policy(b);
        match &b.op {
            Op::Assign(a) => self.assign(a, rows, site, events.as_deref_mut(), cx),
            Op::Assert(t, c) => self.assertion(b, t, c, rows, events.as_deref_mut(), cx),
            Op::Switch(s) => self.commit(s, rows, site, picks, events.as_deref_mut(), cx),
            _ => unreachable!(),
        }
        if let Some(mut events) = events {
            for &r in rows {
                if !self.live(r) {
                    continue;
                }
                let mut detail = std::mem::take(&mut events[r]);
                let mut reads: Vec<_> = b.needs.iter().map(|rd| rd.path.clone()).collect();
                if let Op::Switch(s) = &b.op {
                    let pick = &picks[r];
                    detail.hits.extend_from_slice(&pick.hits);
                    detail.evaluated.extend_from_slice(&pick.cells);
                    detail.conditions.clone_from(&pick.conditions);
                    detail.failed.clone_from(&pick.failed);
                    reads.extend(pick.reads(s).map(|rd| rd.path.clone()));
                }
                reads.sort();
                reads.dedup();
                let mut operands: Vec<_> = b
                    .operands
                    .iter()
                    .filter(|(_, slot)| !matches!(self.data.at(*slot, r), Cell::Missing))
                    .map(|(name, _)| name.clone())
                    .collect();
                if b.member.is_none() && !operands.is_empty() {
                    operands.extend(
                        reads
                            .iter()
                            .filter(|name| {
                                name.split_once('.').is_some_and(|(entity, _)| {
                                    p.schema.entity_sources.contains_key(entity)
                                })
                            })
                            .cloned(),
                    );
                }
                self.traces[r].record(Event::Execution(Execution::new(
                    p, b, reads, operands, detail,
                )))
            }
        }
    }
    // Select across the entire member domain first. Demand matched dependencies
    // in parent space, then refresh the bindings before publishing member writes.
    fn members(
        &mut self,
        p: &Policy,
        b: &Block,
        m: &Member,
        rows: &[usize],
        visited: &mut [Vec<bool>],
        cx: &mut Context,
    ) {
        if let Some(inputs) = &m.parents {
            let k = self.member_domain(m, cx);
            let exceptions = self.data.list_rows(m.source).unwrap().3;
            if exceptions.is_empty() {
                self.member_block(k, p, b, m, inputs, rows, visited, cx);
                return;
            }
            let irregular = |r: &usize| {
                exceptions
                    .binary_search_by_key(r, |v| v.0)
                    .ok()
                    .is_some_and(|i| !exceptions[i].1.is_null())
            };
            let extra: Vec<_> = rows.iter().copied().filter(irregular).collect();
            if !extra.is_empty() && p.blocks.iter().any(|b| b.effects != 0) {
                // Conditional dependencies may be observable. Never reorder
                // different requests around an exceptional member in this case.
                let mut exceptional = extra.iter().peekable();
                for &r in rows {
                    if exceptional.next_if(|&&id| id == r).is_some() {
                        self.reconstruct(p, b, m, &[r], visited, cx)
                    } else {
                        self.member_block(k, p, b, m, inputs, &[r], visited, cx)
                    }
                }
            } else {
                // The exceptional ranges are empty, so the entire regular
                // domain still forms one submission even with holes.
                self.member_block(k, p, b, m, inputs, rows, visited, cx);
                if !extra.is_empty() {
                    self.reconstruct(p, b, m, &extra, visited, cx)
                }
            }
        } else {
            self.reconstruct(p, b, m, rows, visited, cx)
        }
    }
    fn reconstruct(
        &mut self,
        p: &Policy,
        b: &Block,
        m: &Member,
        rows: &[usize],
        visited: &mut [Vec<bool>],
        cx: &mut Context,
    ) {
        cx.observe(|d| d.member_fallbacks += 1);
        let mut offsets = vec![0];
        let mut parents = vec![];
        let mut single = vec![];
        for &r in rows {
            let v = self.data.at(m.source, r);
            single.push(v.is_record());
            parents.resize(
                parents.len() + v.list_len().unwrap_or(v.is_record() as usize),
                r,
            );
            offsets.push(parents.len());
        }
        if parents.is_empty() {
            return;
        }
        let mut child = self.take_child(cx);
        child.start_child(parents.len(), cx);
        let domain: Vec<_> = (0..parents.len()).collect();
        let bind = |parent: &Self, child: &mut Self| {
            let mut root = child.data.buffer();
            let mut entity = child.data.buffer();
            let base = root.values();
            let members = entity.values();
            for (k, &r) in rows.iter().enumerate() {
                let env = parent.data.at(Slot::ROOT, r);
                let items = parent.data.at(m.source, r);
                for i in offsets[k]..offsets[k + 1] {
                    base.push(env.clone());
                    let item = if single[k] {
                        items.clone()
                    } else {
                        items.element(i - offsets[k])
                    };
                    members.push(if let Some((name, source)) = &m.owner {
                        if item.is_record() && matches!(item.field(name), Cell::Missing) {
                            let wrapped = item.materialize().depth_clone(1);
                            wrapped.dot_insert(name, parent.data.at(*source, r).materialize());
                            wrapped.into()
                        } else {
                            item
                        }
                    } else {
                        item
                    })
                }
            }
            child.publish(Slot::ROOT, root);
            child.publish(m.entity, entity)
        };
        bind(self, &mut child);
        let mut picks = if let Op::Switch(s) = &b.op {
            let picks = child.select(s, &domain, Site::Policy(b), cx);
            for (k, &r) in rows.iter().enumerate() {
                let range = offsets[k]..offsets[k + 1];
                if let Some(err) = range.clone().find_map(|i| child.errors[i].take()) {
                    self.fail(r, *err);
                    continue;
                }
            }
            self.conditional(p, s, &picks, rows, Some((&offsets, false)), visited, cx);
            bind(self, &mut child);
            picks
        } else {
            vec![]
        };
        let live: Vec<_> = domain
            .into_iter()
            .filter(|&i| self.live(parents[i]))
            .collect();
        child.block(p, b, &live, &mut picks, cx);
        let mut output = self.data.buffer();
        let dst = output.values();
        for (k, &r) in rows.iter().enumerate() {
            let source = self.data.at(m.source, r);
            let mut values = vec![];
            let mut records = vec![];
            for i in offsets[k]..offsets[k + 1] {
                if let Some(err) = child.errors[i].take() {
                    self.fail(r, *err);
                    break;
                }
                let v = child.data.at(m.entity, i).materialize();
                if let Some((name, _)) = &m.owner {
                    let old = if single[k] {
                        source.clone()
                    } else {
                        source.element(i - offsets[k])
                    };
                    if matches!(old.field(name), Cell::Missing) {
                        if let Some(obj) = v.as_object() {
                            obj.borrow_mut().remove_str(name);
                        }
                    }
                }
                cx.observe(|d| d.records += 1);
                // Only an escaping alias needs identity-preserving mutation.
                // Irregular lists can enter here directly from borrowed columns.
                if m.parents.is_none() && matches!(&source, Cell::Owned(_)) {
                    let old = if single[k] {
                        source.clone()
                    } else {
                        source.element(i - offsets[k])
                    }
                    .materialize();
                    if let (Some(dst), Some(src)) = (old.as_object(), v.as_object()) {
                        let fields = src.borrow().clone();
                        *dst.borrow_mut() = fields;
                        values.push(old);
                    } else {
                        values.push(v)
                    }
                } else {
                    values.push(v)
                }
                if cx.options.trace {
                    if let Some(record) = child.traces[i].take_execution() {
                        records.push(record)
                    }
                }
            }
            if !records.is_empty() {
                self.traces[r].record(Event::Execution(Execution::members(m, single[k], records)))
            }
            dst.push(if single[k] {
                values.pop().unwrap_or_default().into()
            } else if source.list_len().is_some() {
                Variable::from_array(values).into()
            } else {
                source
            });
        }
        if m.parents.is_some() {
            self.data.replace_list_exceptions(m.source, rows, &output);
            self.data.recycle(output);
            self.changed(m.source)
        } else {
            self.scatter(m.source, rows, output, cx);
        }
        self.children.push(child);
    }
}

// Offsets and the published fields live in Storage. The execution frame
// borrows the list back for one block and returns it before demanding a
// conditional writer, which may itself work on this same domain.
pub(super) struct Members<'a> {
    source: Slot,
    parents: std::rc::Rc<[usize]>,
    all: Vec<usize>,
    bound: Vec<Slot>,
    pub(super) frame: Box<Frame<'a>>,
}
impl<'a> Members<'a> {
    pub(super) fn invalidate(&mut self, layout: &Slots, write: Slot) {
        self.bound.retain(|&s| {
            s != write
                && !layout.ancestors(s).any(|a| a == write)
                && !layout.ancestors(write).any(|a| a == s)
        })
    }
    fn bind(&mut self, parent: &Storage<'a>, inputs: &[Slot], cx: &mut Context) {
        for &slot in inputs {
            if self.bound.contains(&slot) {
                continue;
            }
            self.frame.data.bind_parent(slot, parent, &self.parents);
            self.frame.changed(slot);
            self.bound.push(slot);
            cx.observe(|d| d.parent_bindings += 1);
        }
    }
}
impl<'a> Frame<'a> {
    fn member_domain(&mut self, m: &Member, cx: &mut Context) -> usize {
        if let Some(k) = self.members.iter().position(|s| s.source == m.source) {
            cx.observe(|d| d.member_reuses += 1);
            return k;
        }
        let n = self.data.len();
        let mut offsets = vec![0];
        let mut absent = vec![];
        let mut frame = self.take_child(cx);
        let mut items = frame.data.buffer();
        let direct = match self.data.input(m.source).and_then(Column::items) {
            Some((o, c)) if matches!(c, Column::Struct(_)) && o.len() == n + 1 => {
                offsets = o.to_vec();
                Some(*c)
            }
            _ => {
                let dst = items.values();
                for r in 0..n {
                    let v = self.data.at(m.source, r);
                    if let Some(len) = v.list_len() {
                        let start = dst.len();
                        for j in 0..len {
                            let item = v.element(j);
                            if !item.is_record() {
                                dst.truncate(start);
                                absent.push((r, v));
                                break;
                            }
                            dst.push(item)
                        }
                    } else {
                        absent.push((r, v))
                    }
                    offsets.push(dst.len())
                }
                None
            }
        };
        let len = offsets[n];
        frame.start_child(len, cx);
        if let Some(c) = direct {
            frame.data.bind(m.entity, c);
            frame.data.recycle(items)
        } else {
            frame.publish(m.entity, items)
        }
        let mut parents = Vec::with_capacity(len);
        for (r, &end) in offsets[1..].iter().enumerate() {
            parents.resize(end, r)
        }
        self.data
            .publish_list(m.source, offsets, &mut frame.data, m.entity);
        if !absent.is_empty() {
            cx.observe(|d| d.exceptional_parents += absent.len());
            self.data.list_exceptions(m.source, absent)
        }
        cx.observe(|d| {
            d.list_domains += 1;
            d.member_items += len
        });
        let index = self.members.len();
        self.members.push(Members {
            source: m.source,
            parents: parents.into(),
            all: (0..len).collect(),
            bound: vec![],
            frame,
        });
        index
    }

    fn member_block(
        &mut self,
        k: usize,
        p: &Policy,
        b: &Block,
        m: &Member,
        inputs: &[Slot],
        rows: &[usize],
        visited: &mut [Vec<bool>],
        cx: &mut Context,
    ) {
        let offsets = self.data.list_offsets(m.source).expect("linked collection");
        let state = &mut self.members[k];
        let selected = if rows.len() == self.data.len() {
            None
        } else {
            Some(
                rows.iter()
                    .flat_map(|&r| offsets[r]..offsets[r + 1])
                    .collect::<Vec<_>>(),
            )
        };
        if selected.as_deref().unwrap_or(&state.all).is_empty() {
            return;
        }
        self.data.exchange_list(m.source, &mut state.frame.data);
        state.bind(&self.data, inputs, cx);
        let mut picks = if let Op::Switch(s) = &b.op {
            let picks = state.frame.select(
                s,
                selected.as_deref().unwrap_or(&state.all),
                Site::Policy(b),
                cx,
            );
            self.data.exchange_list(m.source, &mut state.frame.data);
            let offsets = self
                .data
                .list_offsets(m.source)
                .expect("linked collection")
                .to_vec();
            if state.frame.failed > 0 {
                for &r in rows {
                    if let Some(err) = (offsets[r]..offsets[r + 1])
                        .find_map(|i| self.members[k].frame.errors[i].take())
                    {
                        self.fail(r, *err)
                    }
                }
            }
            self.conditional(p, s, &picks, rows, Some((&offsets, true)), visited, cx);
            let state = &mut self.members[k];
            self.data.exchange_list(m.source, &mut state.frame.data);
            state.bind(&self.data, inputs, cx);
            picks
        } else {
            vec![]
        };
        let state = &mut self.members[k];
        let mut domain = std::borrow::Cow::Borrowed(selected.as_deref().unwrap_or(&state.all));
        if self.failed > 0 && !picks.is_empty() {
            domain
                .to_mut()
                .retain(|&i| self.errors[state.parents[i]].is_none());
        }
        state.frame.block(p, b, &domain, &mut picks, cx);
        self.data.exchange_list(m.source, &mut state.frame.data);
        if state.frame.failed > 0 || cx.options.trace {
            let offsets = self.data.list_offsets(m.source).expect("linked collection");
            for &r in rows {
                let mut records = vec![];
                for i in offsets[r]..offsets[r + 1] {
                    if let Some(err) = state.frame.errors[i].take() {
                        if self.errors[r].is_none() {
                            self.errors[r] = Some(err);
                            self.failed += 1
                        }
                        break;
                    }
                    if cx.options.trace {
                        if let Some(event) = state.frame.traces[i].take_execution() {
                            records.push(event)
                        }
                    }
                }
                if !records.is_empty() {
                    self.traces[r].record(Event::Execution(Execution::members(m, false, records)))
                }
            }
        }
        self.changed(m.source);
    }
}
