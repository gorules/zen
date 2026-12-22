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
        if !typed || !refs.is_empty() {
            for r in 0..n {
                let raw = self.data.at(Slot::ROOT, r);
                if let Some(d) = &mut cx.metrics {
                    d.records += 1
                }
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
            let mut out = self.buffer();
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
                    if !self.data.at(parent, r).is_record() {
                        return false;
                    }
                    if self.data.at(slot, r).is_null() {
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
        let mut visited = vec![vec![false; self.data.len()]; p.blocks.len()];
        for (offset, roots, group, serial) in p.span.batches(&p.roots, rows) {
            for (i, &root) in roots.iter().enumerate() {
                let width = p.windows.get(offset + i).copied().unwrap_or(0);
                if width > 0 && (!serial || (group.first() == rows.first() && rows.len() > 1)) {
                    let mut sets = vec![];
                    for id in &roots[i..i + width] {
                        let live: Vec<_> = rows
                            .iter()
                            .copied()
                            .filter(|&r| !visited[id.0][r])
                            .collect();
                        sets.push((p.blocks[id.0].op.assignments().expect("root region"), live))
                    }
                    self.prepare(
                        sets.iter().flat_map(|(a, live)| {
                            a.iter().map(move |a| (&a.source, live.as_slice()))
                        }),
                        cx,
                    )
                }
                self.demand(p, root, group, &mut visited, cx)
            }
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
        let mut active: Vec<_> = rows
            .iter()
            .copied()
            .filter(|&r| self.live(r) && !std::mem::replace(&mut visited[id.0][r], true))
            .collect();
        if active.is_empty() {
            return;
        }
        for read in &b.needs {
            for &dep in &read.writers {
                self.demand(p, dep, &active, visited, cx)
            }
        }
        active.retain(|&r| self.live(r));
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
            active.retain(|&r| self.live(r));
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
        offsets: Option<&[usize]>,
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
            if let Some(o) = offsets {
                let mut reads: Vec<_> = picks[o[i]..o[i + 1]]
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
            if let Some(d) = &mut cx.metrics {
                d.dependency_widths.push(batch.len())
            }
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
        if m.local && rows.len() == self.data.len() {
            let binding = match self.data.input(m.source) {
                Some(Column::List(o, c))
                    if matches!(c, Column::Struct(_))
                        && o.len() == rows.len() + 1
                        && o.first() == Some(&0)
                        && o.last() == Some(&c.len())
                        && o.windows(2).all(|p| p[0] <= p[1]) =>
                {
                    Some((o.to_vec(), Some(*c)))
                }
                _ => self
                    .data
                    .list(m.source)
                    .filter(|(_, _, s)| *s == m.entity)
                    .map(|(o, _, _)| (o.to_vec(), None)),
            };
            if let Some((offsets, column)) = binding {
                let len = offsets[rows.len()];
                let mut child = self.child(len, cx);
                if let Some(c) = column {
                    child.data.bind(m.entity, c)
                } else {
                    self.data.exchange_list(m.source, &mut child.data)
                }
                let domain: Vec<_> = (0..len).collect();
                child.block(p, b, &domain, &mut [], cx);
                if child.failed > 0 || cx.options.trace {
                    for &r in rows {
                        let mut records = vec![];
                        for i in offsets[r]..offsets[r + 1] {
                            if let Some(e) = child.errors[i].take() {
                                self.fail(r, *e);
                                break;
                            }
                            if cx.options.trace {
                                if let Some(e) = child.traces[i].take_execution() {
                                    records.push(e)
                                }
                            }
                        }
                        if !records.is_empty() {
                            self.traces[r]
                                .record(Event::Execution(Execution::members(m, false, records)))
                        }
                    }
                }
                if column.is_some() {
                    self.data
                        .publish_list(m.source, offsets, &mut child.data, m.entity)
                } else {
                    self.data.exchange_list(m.source, &mut child.data)
                }
                if let Some(d) = &mut cx.metrics {
                    self.changed(m.source);
                    d.list_domains += 1
                }
                self.child = Some(child);
                return;
            }
        }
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
        let mut child = self.child(parents.len(), cx);
        let domain: Vec<_> = (0..parents.len()).collect();
        let bind = |parent: &Self, child: &mut Self| {
            let mut root = child.buffer();
            let mut entity = child.buffer();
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
            self.conditional(p, s, &picks, rows, Some(&offsets), visited, cx);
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
        let mut output = self.buffer();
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
                if let Some(d) = &mut cx.metrics {
                    d.records += 1
                }
                if matches!(&source, Cell::Owned(_)) {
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
        self.scatter(m.source, rows, output, cx);
        self.child = Some(child);
    }
}
