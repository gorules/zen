use super::*;

#[derive(Default)]
pub(super) struct Routing {
    routes: Vec<Route>,
    stopped: Vec<bool>,
    selected: Vec<usize>,
}
#[derive(Default)]
struct Route {
    all: bool,
    active: Vec<bool>,
    picks: Vec<matching::Pick>,
    selected: Vec<usize>,
}
impl Route {
    fn active(&self, r: usize) -> bool {
        self.all || self.active.get(r) == Some(&true)
    }
    fn mark(&mut self, rows: &[usize], len: usize) {
        if rows.len() == len {
            self.all = true;
            return;
        }
        if !rows.is_empty() {
            self.active.resize(len, false);
            for &r in rows {
                self.active[r] = true
            }
        }
    }
    fn passes(&self, edge: &Edge, r: usize) -> bool {
        self.active(r)
            && if edge.branches.is_empty() {
                edge.branch.is_none_or(|i| self.picks[r].hits.contains(&i))
            } else {
                self.picks[r]
                    .hits
                    .first()
                    .is_some_and(|&i| edge.branches[i])
            }
    }
}
impl<'a> Frame<'a> {
    pub(super) async fn graph(
        &mut self,
        g: &Graph,
        rows: &[usize],
        depth: u8,
        parent: Option<Slot>,
        cx: &mut Context<'_>,
    ) {
        if depth >= cx.options.max_depth {
            for &r in rows {
                self.fail(r, EvaluationError::DepthLimitExceeded)
            }
            return;
        }
        let n = self.data.len();
        let Routing {
            mut routes,
            mut stopped,
            mut selected,
        } = if g.straight {
            Routing::default()
        } else {
            self.routing.pop().unwrap_or_default()
        };
        if !g.straight {
            if routes.len() < g.nodes.len() {
                routes.resize_with(g.nodes.len(), Route::default)
            }
            for r in &mut routes[..g.nodes.len()] {
                r.active.clear();
                r.all = false;
                r.picks.clear();
                r.selected.clear()
            }
            stopped.clear();
            stopped.resize(n, false)
        }
        let mut observations = cx
            .options
            .trace
            .then(|| (0..n).map(|_| Observation::default()).collect::<Vec<_>>());
        let all_rows = rows;
        for (offset, visits, rows, serial) in g.span.batches(&g.visits, rows) {
            let opened = cx.enter(serial);
            let mut straight = std::borrow::Cow::Borrowed(rows);
            if g.straight && self.failed > 0 {
                straight.to_mut().retain(|&r| self.live(r))
            }
            for (position, visit) in visits.iter().enumerate() {
                let index = visit.node.0;
                let node = &g.nodes[index];
                let width = g.windows.get(offset + position).copied().unwrap_or(0);
                if width > 0
                    && (!serial || (rows.first() == all_rows.first() && all_rows.len() > 1))
                {
                    let mut sources: Vec<usize> = Vec::with_capacity(width);
                    let mut sets = Vec::new();
                    for (i, n) in g.nodes[index..index + width].iter().enumerate() {
                        let edge = &n.edges[0];
                        if edge.from.0 >= index {
                            sources.push(sources[edge.from.0 - index]);
                            continue;
                        }
                        sources.push(sets.len());
                        let candidates = if !g.straight && edge.branch.is_some() {
                            routes[index + i].selected.as_slice()
                        } else {
                            all_rows
                        };
                        let eligible = |r: usize| {
                            g.straight || (!stopped[r] && routes[edge.from.0].passes(edge, r))
                        };
                        sets.push(if g.straight || candidates.iter().copied().all(eligible) {
                            std::borrow::Cow::Borrowed(candidates)
                        } else {
                            std::borrow::Cow::Owned(
                                candidates
                                    .iter()
                                    .copied()
                                    .filter(|&r| eligible(r))
                                    .collect(),
                            )
                        })
                    }
                    self.prepare(
                        g.nodes[index..index + width]
                            .iter()
                            .zip(sources)
                            .flat_map(|(n, i)| {
                                let live = sets[i].as_ref();
                                n.op.assignments()
                                    .expect("assignment region")
                                    .iter()
                                    .map(move |a| (&a.source, live))
                            }),
                        cx,
                    )
                }
                let live = if g.straight {
                    straight.as_ref()
                } else {
                    selected.clear();
                    let candidates =
                        if !serial && matches!(node.edges.as_slice(),[e] if e.branch.is_some()) {
                            routes[index].selected.as_slice()
                        } else {
                            rows
                        };
                    selected.extend(candidates.iter().copied().filter(|&r| {
                        !stopped[r]
                            && !routes[index].active(r)
                            && visit.after.is_none_or(|id| routes[id.0].active(r))
                            && self.live(r)
                            && (node.edges.is_empty()
                                || node.edges.iter().any(|e| routes[e.from.0].passes(e, r)))
                    }));
                    let passes = |edge: usize, r: usize| {
                        let e = &node.edges[edge];
                        routes[e.from.0].passes(e, r)
                    };
                    if node.edges.len() > 1 && !selected.is_empty() {
                        let shared = node
                            .join_base
                            .filter(|_| !cx.mutable && !serial && all_rows.len() == n);
                        if let Some(base) = shared {
                            self.data.forward(node.input, base);
                            self.changed(node.input)
                        }
                        let conflict = |r: usize| {
                            if let Some(base) = shared {
                                // A single live route does not merge duplicate base keys.
                                if (0..node.edges.len())
                                    .filter(|&i| passes(i, r))
                                    .nth(1)
                                    .is_none()
                                {
                                    return false;
                                }
                                if !self.data.flat_row(base, r, None)
                                    || node.join.iter().any(|f| {
                                        f.prior.is_some_and(|s| {
                                            !matches!(self.data.at(s, r), Cell::Missing)
                                        })
                                    })
                                {
                                    return true;
                                }
                            }
                            node.join.iter().any(|f| {
                                f.sources.len() > 1
                                    && f.sources
                                        .iter()
                                        .filter(|(e, _)| passes(*e, r))
                                        .take(2)
                                        .count()
                                        > 1
                            })
                        };
                        let mut normal = std::borrow::Cow::Borrowed(selected.as_slice());
                        let mut fallback = std::borrow::Cow::Borrowed(selected.as_slice());
                        if node.join_base.is_some() && shared.is_none() {
                            normal = std::borrow::Cow::Borrowed(&[]);
                        } else if !node.join.is_empty() {
                            let exceptions: Vec<_> =
                                selected.iter().copied().filter(|&r| conflict(r)).collect();
                            if !exceptions.is_empty() {
                                normal.to_mut().retain(|&r| !conflict(r))
                            }
                            cx.observe(|d| d.joined_exceptions += exceptions.len());
                            fallback = std::borrow::Cow::Owned(exceptions);
                        }
                        if !fallback.is_empty() {
                            cx.observe(|d| d.records += fallback.len());
                            self.write(node.input, &fallback, cx, |data, r| {
                                let mut incoming = node
                                    .edges
                                    .iter()
                                    .filter(|e| routes[e.from.0].passes(e, r))
                                    .map(|e| data.at(g.nodes[e.from.0].output, r).materialize());
                                let head = incoming
                                    .next()
                                    .filter(|v| v.is_object() || v.is_array())
                                    .unwrap_or_else(Variable::empty_object);
                                incoming
                                    .fold(head, |mut left, right| left.merge_clone(&right))
                                    .into()
                            })
                        }
                        if !normal.is_empty() {
                            for f in &node.join {
                                let mut result = self.buffer();
                                result.collect_typed(normal.len(), |i| {
                                    let r = normal[i];
                                    let Some(&(edge, source)) =
                                        f.sources.iter().find(|(e, _)| passes(*e, r))
                                    else {
                                        return f
                                            .prior
                                            .map(|p| self.data.at(p, r))
                                            .unwrap_or_default();
                                    };
                                    let v = self.data.at(source, r);
                                    if v.is_null() && (0..edge).any(|e| passes(e, r)) {
                                        Cell::Missing
                                    } else {
                                        v
                                    }
                                });
                                self.scatter(f.target, &normal, result, cx);
                                cx.observe(|d| {
                                    d.joined_fields += 1;
                                    d.copied += normal.len()
                                })
                            }
                        }
                    }
                    &selected
                };
                let before = self.failed;
                let mut choices = Vec::new();
                if !g.straight {
                    routes[index].mark(live, n)
                }
                if !live.is_empty() {
                    if let Some(slot) = node.incoming {
                        if !cx.mutable
                            && live.len() == n
                            // A direct table with no matched rule can have
                            // linked fields but no record on that row.
                            && live.iter().all(|&r| self.data.at(slot, r).is_record())
                        {
                            self.data.forward(node.input, slot);
                            self.changed(node.input)
                        } else if let Some(v) = self.data.input_view(slot).filter(|v| {
                            matches!(v.column(), Column::Struct(_) | Column::List(..))
                                && matches!(v.selection(), lane::Selection::All)
                        }) {
                            self.data.bind_view(node.input, v);
                        } else {
                            self.write(node.input, live, cx, |data, r| {
                                let v = data.at(slot, r);
                                if v.is_record() || v.list_len().is_some() {
                                    v
                                } else {
                                    Variable::empty_object().into()
                                }
                            })
                        }
                    }
                    if node.needs_history {
                        cx.observe(|d| d.histories += live.len());
                        self.write(node.history, live, cx, |data, r| {
                            let history = Variable::empty_object();
                            for (id, prev) in g.nodes[..index].iter().enumerate() {
                                if !g.straight && !routes[id].active(r) {
                                    continue;
                                }
                                // A switch with every outgoing edge removed has
                                // a trace event, but the walker never publishes it.
                                if !prev.connected.is_empty()
                                    && !routes[id].picks[r].hits.iter().any(|&i| prev.connected[i])
                                {
                                    continue;
                                }
                                let mut value = data.at(prev.output, r).materialize();
                                if let Some(p) = parent
                                    .filter(|_| matches!(prev.model.kind, Kind::InputNode { .. }))
                                {
                                    value = value.depth_clone(1);
                                    value.dot_insert("$nodes", data.at(p, r).materialize());
                                }
                                if let Some(fields) = history.as_object() {
                                    fields
                                        .borrow_mut()
                                        .insert(prev.model.name.as_ref().into(), value);
                                }
                            }
                            history.into()
                        });
                    }
                    let start = cx.options.trace.then(Instant::now);
                    let mut events = observations.as_deref_mut();
                    if let Some(select) = &node.select {
                        if select.projection().is_none() || select.environment.is_some() {
                            let out = self.eval(select, live, Site::Node(node), cx);
                            self.scatter(node.arg, live, out, cx)
                        } else if !self.data.record_scope(node.input)
                            && live
                                .iter()
                                .any(|&r| !self.data.at(node.input, r).is_record())
                        {
                            let out = self.eval(select, live, Site::Node(node), cx);
                            self.pool.push(out)
                        }
                    }
                    let remaining;
                    let active = if self.failed == before {
                        live
                    } else {
                        remaining = live
                            .iter()
                            .copied()
                            .filter(|&r| self.live(r))
                            .collect::<Vec<_>>();
                        &remaining
                    };
                    if let Some(item) = node.each {
                        self.each(node, item, active, depth, events.as_deref_mut(), cx)
                            .await;
                    } else if !active.is_empty() {
                        choices = self
                            .execute(node, active, depth, events.as_deref_mut(), cx)
                            .await;
                        if node.output != node.value &&
                            // An ordered child invocation can normalize its result
                            // before the next invocation writes to the same slot.
                            ((all_rows.len()!=n || serial) && active.len()!=n || !self.forward(node,active,cx))
                        {
                            cx.observe(|d| d.records += active.len());
                            self.write(node.output, active, cx, |data, r| {
                                node.transform(data, r, data.at(node.value, r).materialize())
                                    .into()
                            })
                        }
                    }
                    if !cx.mutable && (node.retain || cx.options.trace) {
                        self.data.retain(node.output)
                    } else if node.retain
                        && !matches!(
                            self.data.input(node.output),
                            Some(Column::Struct(_) | Column::List(..))
                        )
                    {
                        self.write(node.output, live, cx, |data, r| {
                            data.at(node.output, r).materialize().into()
                        });
                        cx.observe(|d| d.records += live.len());
                    }
                    if let (Some(start), Some(events)) = (start, events) {
                        let perf = start.elapsed().as_nanos() as u64;
                        for &r in live {
                            if matches!(&node.op,Op::Assign(list) if list.iter().any(|a|cx.code[a.source.id.0].as_ref().is_ok_and(lane::Program::has_steps)))
                            {
                                events[r].detailed = true;
                            }
                            let event = NodeEvent {
                                model: node.model.clone(),
                                incoming: node
                                    .edges
                                    .iter()
                                    .filter(|e| g.straight || routes[e.from.0].passes(e, r))
                                    .map(|e| g.nodes[e.from.0].model.id.clone())
                                    .collect(),
                                perf,
                                slots: (node.input, node.output),
                                values: Default::default(),
                                error: self.errors[r].as_ref().map(|e| e.to_string()),
                                detail: std::mem::take(&mut events[r]),
                            };
                            if cx.mutable {
                                event.resolve(&self.data, r);
                                cx.observe(|d| d.snapshot_nodes += 1)
                            } else {
                                cx.observe(|d| d.lazy_nodes += 1)
                            }
                            self.traces[r].record(Event::Node(event))
                        }
                    }
                    if !g.straight && matches!(node.model.kind, Kind::OutputNode { .. }) {
                        for &r in live {
                            stopped[r] = true
                        }
                    }
                }
                if !g.straight {
                    if !choices.is_empty() {
                        if !node.fanout.is_empty() {
                            for &r in live {
                                for &hit in &choices[r].hits {
                                    for id in &node.fanout[hit] {
                                        routes[id.0].selected.push(r)
                                    }
                                }
                            }
                        }
                        let previous = &mut routes[index].picks;
                        if previous.is_empty() {
                            *previous = choices
                        } else {
                            for &r in live {
                                previous[r] = std::mem::take(&mut choices[r])
                            }
                        }
                    }
                } else if before != self.failed {
                    straight.to_mut().retain(|&r| self.live(r));
                    if straight.is_empty() {
                        break;
                    }
                }
            }
            cx.leave(opened);
        }
        if !g.straight && g.terminals.len() == 1 && g.nodes[g.terminals[0].0].output == g.result {
            let missing: Vec<_> = rows
                .iter()
                .copied()
                .filter(|&r| !routes[g.terminals[0].0].active(r))
                .collect();
            if !missing.is_empty() {
                self.write(g.result, &missing, cx, |_, _| {
                    Variable::empty_object().into()
                })
            }
        }
        if !g.straight
            && !g
                .terminals
                .iter()
                .any(|id| g.nodes[id.0].output == g.result)
        {
            self.write(g.result, rows, cx, |data, r| {
                let mut result = Variable::empty_object();
                for id in &g.terminals {
                    if routes[id.0].active(r) {
                        result = result.merge_clone(&data.at(g.nodes[id.0].output, r).materialize())
                    }
                }
                result.into()
            })
        }
        if !g.straight {
            self.routing.push(Routing {
                routes,
                stopped,
                selected,
            })
        }
    }
    fn forward(&mut self, node: &Node, rows: &[usize], cx: &mut Context) -> bool {
        if cx.mutable || rows.len() != self.data.len() && node.patches.is_empty() {
            return false;
        }
        if let Some(target) = node.wrap {
            if matches!(&node.op,Op::Switch(s) if s.dispatch.as_ref().is_some_and(|p|p.direct.is_some()))
            {
                // A missed direct table has no bound fields. Publication
                // under an explicit output path still creates a null key.
                self.write(target, rows, cx, |data, r| match data.at(node.value, r) {
                    Cell::Missing => Cell::Null,
                    v => v,
                });
            } else {
                self.data.forward(target, node.value);
                self.changed(target);
            }
        } else if !node.patches.is_empty()
            && (self.data.record_scope(node.input)
                || rows
                    .iter()
                    .all(|&r| self.data.at(node.input, r).is_record()))
        {
            self.data.forward(node.output, node.input);
            self.changed(node.output);
            for &(target, prior, value) in &node.patches {
                let mut out = self.buffer();
                out.collect_typed(rows.len(), |i| {
                    let r = rows[i];
                    let v = self.data.at(value, r);
                    if v.is_null() {
                        return Cell::Missing;
                    }
                    if v.is_record() {
                        let old = self.data.at(prior, r);
                        if old.is_record() {
                            return old.materialize().merge_clone(&v.materialize()).into();
                        }
                    }
                    v
                });
                self.scatter(target, rows, out, cx);
            }
        } else {
            return false;
        }
        cx.observe(|d| d.forwarded += rows.len());
        true
    }
    async fn execute(
        &mut self,
        node: &Node,
        rows: &[usize],
        depth: u8,
        mut obs: Option<&mut [Observation]>,
        cx: &mut Context<'_>,
    ) -> Vec<matching::Pick> {
        let site = Site::Node(node);
        match &node.op {
            Op::Bind => {
                if depth > 0
                    && matches!(node.model.kind, Kind::InputNode { .. })
                    && !self.data.record_scope(node.value)
                {
                    let mut changes = Vec::new();
                    let mut out = self.buffer();
                    let values = out.values();
                    for &r in rows {
                        let cell = self.data.at(node.value, r);
                        if let Cell::Owned(v) = cell {
                            if let Some(value) =
                                crate::nodes::input::dates::DeclaredDates::prepare(&v, None)
                            {
                                changes.push(r);
                                values.push(value.into())
                            }
                        }
                    }
                    if changes.is_empty() {
                        self.pool.push(out)
                    } else {
                        self.scatter(node.value, &changes, out, cx)
                    }
                }
            }
            Op::Assign(list) => {
                if list.is_empty() {
                    self.write(node.value, rows, cx, |_, _| Variable::empty_object().into())
                }
                self.assign(list, rows, site, obs, cx)
            }
            Op::Switch(s) => {
                let picks = self.select(s, rows, site, cx);
                if let Some(events) = obs {
                    for &r in rows {
                        events[r].hits.extend_from_slice(&picks[r].hits);
                        for field in &s.inputs {
                            if let Some(expr) = &field.source {
                                let v = self.data.at(field.slot, r);
                                if !matches!(v, Cell::Missing) {
                                    events[r]
                                        .references
                                        .push((expr.source.clone(), v.materialize()));
                                }
                            }
                        }
                    }
                }
                return picks;
            }
            Op::Call(Child::Linked(g)) => {
                cx.observe(|d| d.linked_calls += 1);
                let marks: Vec<_> = if cx.options.trace {
                    rows.iter().map(|&r| self.traces[r].len()).collect()
                } else {
                    vec![]
                };
                Box::pin(self.graph(g, rows, depth + 1, Some(node.history), cx)).await;
                let normalize = !self.data.normalized(g.result);
                if let Some(events) = obs.as_deref_mut() {
                    for (k, &r) in rows.iter().enumerate() {
                        let child = self.traces[r].split(marks[k]);
                        if normalize {
                            child.resolve(&self.data, r)
                        }
                        events[r].sub = Some(child);
                    }
                }
                if normalize && !self.data.omit_null_fields(g.result, rows) {
                    self.write(g.result, rows, cx, |data, r| {
                        Variable::empty_object()
                            .merge(&data.at(g.result, r).materialize())
                            .into()
                    })
                }
                for &r in rows {
                    if let Some(err) = self.errors[r].take() {
                        self.errors[r] = Some(Box::new(node.error(err.to_string())))
                    }
                }
            }
            Op::Call(Child::Dynamic(key)) => {
                self.dynamic(node, key, rows, None, depth, obs, cx).await
            }
            Op::Call(Child::Invalid(message)) => {
                for &r in rows {
                    self.fail(r, node.error(message.clone()))
                }
            }
            Op::Host => self.host(node, rows, depth, obs, cx).await,
            Op::Assert(..) => unreachable!(),
        }
        vec![]
    }

    // Only waive the item barrier if a previous item cannot fail or
    // mutate the next one. Draws remain in the ordinary request interval.
    fn total_items(&self, node: &Node, domain: &[usize], cx: &Context) -> bool {
        if node.overlapping || node.effects == 0 {
            return false;
        }
        let check = |n: &Node| {
            n.op.assignments().is_some_and(|list| {
                !n.overlapping
                    && list.iter().all(|a| {
                        (!a.source.ordered
                            || cx.code[a.source.id.0]
                                .as_ref()
                                .is_ok_and(lane::Program::unconditional))
                            && self.total(&a.source, domain, cx)
                    })
            })
        };
        match &node.op {
            Op::Call(Child::Linked(g)) if g.straight => g.nodes.iter().all(|n| {
                n.each.is_none() && n.select.is_none() && (matches!(n.op, Op::Bind) || check(n))
            }),
            _ => check(node),
        }
    }
    async fn each(
        &mut self,
        node: &Node,
        item: Slot,
        rows: &[usize],
        depth: u8,
        mut events: Option<&mut [Observation]>,
        cx: &mut Context<'_>,
    ) {
        let mut offsets = Vec::with_capacity(rows.len() + 1);
        offsets.push(0);
        let mut parents = Vec::new();
        let direct = match self.data.input(node.arg) {
            Some(Column::List(o, c))
                if rows.len() == self.data.len()
                    && o.len() == rows.len() + 1
                    && o.first() == Some(&0)
                    && o.last() == Some(&c.len())
                    && o.windows(2).all(|w| w[0] <= w[1]) =>
            {
                Some((*c, o))
            }
            _ => None,
        };
        let mut items = self.buffer();
        let values = items.values();
        let history = node.needs_history || !node.captures.is_empty();
        let previous = self
            .data
            .list(node.arg)
            .filter(|(_, _, s)| *s == item && rows.len() == self.data.len())
            .map(|(o, _, _)| o.to_vec());
        for (k, &r) in rows.iter().enumerate() {
            let end = if let Some(o) = &previous {
                o[k + 1]
            } else if let Some((_, o)) = direct {
                o[k + 1]
            } else {
                let list = self.data.at(node.arg, r);
                if let Some(len) = list.list_len() {
                    values.extend((0..len).map(|i| list.element(i)))
                } else {
                    self.fail(r, node.error("Expected an array"))
                }
                values.len()
            };
            offsets.push(end);
            if history {
                parents.resize(end, r)
            }
        }
        let len = offsets[rows.len()];
        let chained = previous.is_some();
        let mut frame = self.child(len, cx);
        if chained {
            self.data.exchange_list(node.arg, &mut frame.data);
            self.pool.push(items);
        } else if let Some((c, _)) = direct {
            frame.data.bind(item, c);
            self.pool.push(items)
        } else {
            cx.observe(|d| d.gathered += len);
            frame.publish(item, items)
        }
        for slot in node
            .captures
            .iter()
            .copied()
            .chain(node.needs_history.then_some(node.history))
        {
            let mut h = frame.buffer();
            h.values()
                .extend(parents.iter().map(|&r| self.data.at(slot, r)));
            frame.publish(slot, h)
        }
        let mut details = events
            .is_some()
            .then(|| (0..len).map(|_| Observation::default()).collect::<Vec<_>>());
        if len > 0 {
            let domain: Vec<_> = (0..len).collect();
            if let Op::Call(Child::Dynamic(key)) = &node.op {
                frame
                    .dynamic(
                        node,
                        key,
                        &domain,
                        Some(&offsets),
                        depth,
                        details.as_deref_mut(),
                        cx,
                    )
                    .await;
            } else if node.ordered_items && !frame.total_items(node, &domain, cx) {
                for range in offsets.windows(2) {
                    let opened = cx.enter(node.effects > 0);
                    for row in domain[range[0]..range[1]].chunks(1) {
                        Box::pin(frame.execute(node, row, depth, details.as_deref_mut(), cx)).await;
                        if !frame.live(row[0]) {
                            break;
                        }
                    }
                    cx.leave(opened);
                }
            } else {
                Box::pin(frame.execute(node, &domain, depth, details.as_deref_mut(), cx)).await;
            }
        }
        // The item domain may be swapped into another loop or recycled.
        if let Some(details) = &details {
            for (i, detail) in details.iter().enumerate() {
                if let Some(sub) = &detail.sub {
                    sub.resolve(&frame.data, i)
                }
            }
        }
        if let Some(target) = node.list.filter(|_| {
            rows.len() == self.data.len()
                && (!node.attrs.pass_through
                    || !cx.mutable
                        && rows
                            .iter()
                            .all(|&r| self.data.at(node.input, r).is_record())
                        && (0..len).all(|i| frame.data.flat_row(node.value, i, Some(item))))
        }) {
            if node.attrs.pass_through {
                self.data.forward(node.output, node.input);
                self.changed(node.output);
            }
            if frame.failed > 0 || events.is_some() {
                for (k, &r) in rows.iter().enumerate() {
                    for i in offsets[k]..offsets[k + 1] {
                        if let (Some(e), Some(d)) = (events.as_deref_mut(), details.as_deref_mut())
                        {
                            e[r].items.push(std::mem::take(&mut d[i]))
                        }
                        if let Some(error) = frame.errors[i].take() {
                            self.fail(r, *error);
                            break;
                        }
                    }
                }
            }
            if chained {
                self.data.exchange_list(node.arg, &mut frame.data);
                self.data.project_list(target, node.arg, node.value)
            } else {
                self.data
                    .publish_list(target, offsets, &mut frame.data, node.value)
            }
            if let Some(d) = &mut cx.metrics {
                self.changed(target);
                d.list_domains += 1
            }
            self.child = Some(frame);
            return;
        }
        cx.observe(|d| d.records += len);
        let mut output = self.buffer();
        let dst = output.values();
        for (k, &r) in rows.iter().enumerate() {
            let mut list = Vec::with_capacity(offsets[k + 1] - offsets[k]);
            for i in offsets[k]..offsets[k + 1] {
                if let (Some(events), Some(details)) =
                    (events.as_deref_mut(), details.as_deref_mut())
                {
                    events[r].items.push(std::mem::take(&mut details[i]));
                }
                if let Some(error) = frame.errors[i].take() {
                    self.fail(r, *error);
                    break;
                }
                let mut v = frame.data.at(node.value, i).materialize();
                if node.attrs.pass_through {
                    v = frame.data.at(item, i).materialize().merge_clone(&v)
                }
                list.push(v)
            }
            dst.push(
                node.transform(&self.data, r, Variable::from_array(list))
                    .into(),
            )
        }
        if chained {
            self.data.exchange_list(node.arg, &mut frame.data)
        }
        self.scatter(node.output, rows, output, cx);
        self.child = Some(frame)
    }
}
impl Node {
    fn transform(&self, data: &Storage<'_>, r: usize, mut v: Variable) -> Variable {
        if matches!(self.op, Op::Call(_)) && self.each.is_none() {
            v = Variable::empty_object().merge_clone(&v)
        }
        if let Some(path) = &self.attrs.output_path {
            let wrapper = Variable::empty_object();
            wrapper.dot_insert(path, v);
            v = wrapper;
        }
        if self.attrs.pass_through {
            data.at(self.input, r).materialize().merge_clone(&v)
        } else {
            v
        }
    }
}
