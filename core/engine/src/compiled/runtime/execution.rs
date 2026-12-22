use super::*;

// A staged submission may cover several sites, including repeated logical
// rows. Offsets identify each actual invocation, independent of fault order.
struct Part {
    site: usize,
    start: usize,
    end: usize,
}
pub(super) struct Ready<'a> {
    parts: Vec<Part>,
    out: Output<'a>,
    errors: Vec<(usize, IsolateError)>,
    steps: Vec<Vec<lane::ExpressionStep>>,
}

// Generations avoid clearing domain-sized masks between small windows.
// A frame cannot flush two interleaved windows.
#[derive(Default)]
pub(super) struct Masks {
    failed: Vec<usize>,
    uncertain: Vec<usize>,
    generation: usize,
}
impl Masks {
    fn begin(&mut self, n: usize) {
        self.failed.resize(n, 0);
        self.uncertain.resize(n, 0);
        self.generation += 1;
    }
}
struct Group<'e> {
    source: &'e Expr,
    parts: Vec<Part>,
    rows: Vec<usize>,
}

impl<'a> Frame<'a> {
    pub(super) fn total(&self, e: &Expr, rows: &[usize], cx: &Context) -> bool {
        let (Ok(map), Ok(code)) = (&e.linked, &cx.code[e.id.0]) else {
            return false;
        };
        if code.unconditional() {
            return true;
        }
        if e.records.is_some() {
            return false;
        }
        if let Some(s) = code.projection() {
            if matches!(code.slots()[s].step, Step::Field(_))
                && code.slots()[s].parent == Slot::ROOT
            {
                let root = map[Slot::ROOT];
                return map[s] != root
                    && self.data.layout()[map[s]].parent == root
                    && (matches!(self.data.input(root), Some(Column::Struct(_)))
                        || rows.iter().all(|&r| self.data.at(root, r).is_record()));
            }
        }
        code.total_integer_input().is_some_and(|s| {
            let slot = map[s];
            matches!(self.data.column(slot),Some(Column::I64(v)) if v.len()>=self.data.len())
        })
    }

    // One frame, one read epoch. No publication occurs until the original
    // visits. If a preceding operation could fail, first resolve that wave
    // and remove its failures from later demand for those rows only.
    pub(super) fn prepare<'b>(
        &mut self,
        work: impl IntoIterator<Item = (&'b Expr, &'b [usize])>,
        cx: &mut Context,
    ) {
        let mut pending: Vec<Group> = Vec::new();
        let mut ids = ahash::HashMap::default();
        let mut masks = std::mem::take(&mut self.masks);
        masks.begin(self.data.len());
        let window = masks.generation;
        for (a, rows) in work {
            let Some(key) = a.binding else { continue };
            if rows.is_empty() || self.scheduled(a).is_some() {
                continue;
            }
            if rows.iter().any(|&r| masks.uncertain[r] == masks.generation) {
                self.flush(&mut pending, &mut masks.failed, window, cx);
                ids.clear();
                masks.generation += 1;
            }
            let group = *ids.entry(key).or_insert_with(|| {
                let i = pending.len();
                pending.push(Group {
                    source: a,
                    rows: vec![],
                    parts: vec![],
                });
                i
            });
            let g = &mut pending[group];
            let start = g.rows.len();
            g.rows.extend(
                rows.iter()
                    .copied()
                    .filter(|&r| masks.failed[r] != window && self.live(r)),
            );
            if start == g.rows.len() {
                continue;
            }
            let active = &g.rows[start..];
            if !self.total(a, active, cx) {
                for &r in active {
                    masks.uncertain[r] = masks.generation
                }
            }
            g.parts.push(Part {
                site: a.site,
                start,
                end: g.rows.len(),
            });
        }
        self.flush(&mut pending, &mut masks.failed, window, cx);
        self.masks = masks
    }

    fn flush(
        &mut self,
        groups: &mut Vec<Group>,
        failed: &mut [usize],
        window: usize,
        cx: &mut Context,
    ) {
        for Group {
            source,
            parts,
            rows,
        } in groups.drain(..)
        {
            if parts.is_empty() {
                continue;
            }
            let out = self.eval(source, &rows, Site::Quiet, cx);
            if let Some(d) = &mut cx.metrics {
                if parts.len() == 1 {
                    d.independent_widths.push(rows.len())
                } else {
                    d.grouped_sites += parts.len()
                }
                d.submissions.last_mut().expect("staged program").sites =
                    parts.iter().map(|p| p.site).collect();
            }
            let mut errors: Vec<_> = self
                .vm
                .failed_rows()
                .iter()
                .filter_map(|&i| {
                    failed[rows[i]] = window;
                    Some((i, self.vm.error(i)?.clone()))
                })
                .collect();
            errors.sort_unstable_by_key(|(i, _)| *i);
            let steps = if cx.options.trace
                && cx.code[source.id.0]
                    .as_ref()
                    .is_ok_and(lane::Program::has_steps)
            {
                (0..rows.len()).map(|i| self.vm.take_steps(i)).collect()
            } else {
                vec![]
            };
            let batch = self.ready.len();
            for (i, p) in parts.iter().enumerate() {
                if self.staged.len() <= p.site {
                    self.staged.resize(p.site + 1, None)
                }
                self.staged[p.site] = Some((batch, i))
            }
            self.ready.push(Ready {
                parts,
                out,
                errors,
                steps,
            })
        }
    }

    pub(super) fn scheduled(&self, e: &Expr) -> Option<(usize, usize)> {
        self.staged.get(e.site).copied().flatten()
    }

    pub(super) fn consume(
        &mut self,
        (k, j): (usize, usize),
        e: &Expr,
        key: &Name,
        rows: &[usize],
        site: Site,
        mut obs: Option<&mut [Observation]>,
    ) -> Output<'a> {
        let mut out = self.buffer();
        let batch = &mut self.ready[k];
        let part = &mut batch.parts[j];
        let start = part.start;
        part.start += rows.len();
        debug_assert!(part.start <= part.end);
        out.collect_typed(rows.len(), |i| batch.out.at(start + i));
        for (i, &r) in rows.iter().enumerate() {
            let pos = start + i;
            if let Ok(index) = batch.errors.binary_search_by_key(&pos, |e| e.0) {
                if let Some(error) = site.error(e, batch.errors[index].1.clone()) {
                    self.errors[r] = Some(Box::new(error));
                    self.failed += 1
                }
            } else if let Some(entries) = batch.steps.get_mut(pos) {
                if let Some(events) = obs.as_deref_mut().filter(|_| !entries.is_empty()) {
                    events[r].steps.push((key.clone(), std::mem::take(entries)))
                }
            }
        }
        if part.start == part.end {
            self.staged[e.site] = None;
            batch.parts.swap_remove(j);
            if let Some(moved) = batch.parts.get(j) {
                self.staged[moved.site] = Some((k, j))
            }
            if batch.parts.is_empty() {
                self.pool.push(self.ready.swap_remove(k).out);
                if let Some(moved) = self.ready.get(k) {
                    for (index, p) in moved.parts.iter().enumerate() {
                        self.staged[p.site] = Some((k, index))
                    }
                }
            }
        }
        out
    }

    // All expression execution, including unary predicates, passes here.
    pub(super) fn eval(
        &mut self,
        e: &Expr,
        rows: &[usize],
        site: Site,
        cx: &mut Context,
    ) -> Output<'a> {
        let mut out = self.buffer();
        if rows.is_empty() {
            out.clear();
            return out;
        }
        match &e.linked {
            Ok(map) => {
                let code = cx.code[e.id.0].as_ref().expect("linked code");
                let mut bound = code.link(map, &self.data);
                let counts = history::Counts::default();
                let records;
                if let Some(bindings) = &e.records {
                    records = history::Records {
                        bindings,
                        data: &self.data,
                        history: cx.history,
                        counts: &counts,
                    };
                    bound = bound.with_records(&records)
                }
                if rows.len() != self.data.len()
                    || matches!(site, Site::Quiet) && !rows.iter().copied().eq(0..rows.len())
                {
                    bound = bound.select(rows);
                    cx.observe(|d| d.gathered += rows.len());
                }
                if cx.options.trace
                    && code.has_steps()
                    && (matches!(site, Site::Quiet)
                        || matches!(site,Site::Node(n) if matches!(n.op,Op::Assign(_))))
                {
                    self.vm.run_with_steps(&bound, &mut out)
                } else if code.is_unary() {
                    self.vm.run_unary(&bound, &mut out)
                } else {
                    self.vm.run(&bound, &mut out)
                }
                if e.records.is_some() {
                    counts.report(cx)
                }
                self.submission(cx, e, map, code, rows.len());
                if !matches!(site, Site::Quiet) {
                    for &i in self.vm.failed_rows() {
                        if let Some(error) =
                            self.vm.error(i).and_then(|err| site.error(e, err.clone()))
                        {
                            let r = rows[i];
                            if self.errors[r].is_none() {
                                self.errors[r] = Some(Box::new(error));
                                self.failed += 1
                            }
                        }
                    }
                }
            }
            Err(err) => {
                out.values().resize(rows.len(), Cell::Missing);
                for &r in rows {
                    if let Some(error) = site.error(e, err.clone()) {
                        self.fail(r, error)
                    }
                }
            }
        }
        out
    }
    pub(super) fn assign(
        &mut self,
        list: &[Assignment],
        rows: &[usize],
        site: Site,
        mut obs: Option<&mut [Observation]>,
        cx: &mut Context,
    ) {
        let record = match site {
            Site::Node(n) if n.overlapping => Some(n.value),
            _ => None,
        };
        if let Some(slot) = record {
            self.write(slot, rows, cx, |_, _| Variable::empty_object().into())
        }
        let span = match site {
            Site::Node(n) => n.span,
            _ => Span::default(),
        };
        let all_rows = rows;
        for (offset, list, rows, serial) in span.batches(list, rows) {
            let mut active = std::borrow::Cow::Borrowed(rows);
            if self.failed > 0 {
                active.to_mut().retain(|&r| self.live(r))
            }
            for (index, a) in list.iter().enumerate() {
                if let Site::Node(n) = site {
                    let width = n.windows.get(index + offset).copied().unwrap_or(0);
                    if width > 0
                        && (!serial || (rows.first() == all_rows.first() && all_rows.len() > 1))
                    {
                        self.prepare(
                            list[index..index + width]
                                .iter()
                                .map(|a| (&a.source, all_rows)),
                            cx,
                        );
                    }
                }
                if active.is_empty() {
                    break;
                }
                let before = self.failed;
                let pending = self.scheduled(&a.source);
                let mut out = match pending {
                    Some(k) => self.consume(
                        k,
                        &a.source,
                        &a.target.path,
                        &active,
                        site,
                        obs.as_deref_mut(),
                    ),
                    None => self.eval(&a.source, &active, site, cx),
                };
                out.resolve_missing();
                // The expression result may be patched by a later assignment
                // or passed to a mutable consumer. Do not mutate a scoped alias.
                let detach = a.source.reads_context
                    && (record.is_some() || cx.mutable && matches!(site, Site::Node(_)));
                if obs.is_some() || record.is_some() || detach {
                    for (i, &r) in active.iter().enumerate() {
                        if !self.live(r) {
                            continue;
                        }
                        let mut value = out.at(i).materialize();
                        if detach && (value.is_object() || value.is_array()) {
                            value = value.deep_clone();
                            out.replace(i, value.clone().into());
                        }
                        if let Some(events) = obs.as_deref_mut() {
                            if pending.is_none()
                                && cx.code[a.source.id.0]
                                    .as_ref()
                                    .is_ok_and(lane::Program::has_steps)
                            {
                                let steps = self.vm.take_steps(i);
                                if !steps.is_empty() {
                                    events[r].steps.push((a.target.path.clone(), steps))
                                }
                            }
                            events[r]
                                .writes
                                .push((a.target.path.clone(), value.clone()));
                        }
                        if let Some(slot) = record {
                            self.data
                                .at(slot, r)
                                .materialize()
                                .dot_insert(&a.target.path, value);
                        }
                    }
                }
                if record.is_none() {
                    self.scatter(a.target.slot, &active, out, cx)
                } else {
                    self.pool.push(out)
                }
                if self.failed != before {
                    active.to_mut().retain(|&i| self.live(i))
                }
            }
        }
    }
    pub(super) fn assertion(
        &mut self,
        b: &Block,
        target: &Target,
        conditions: &[Condition],
        rows: &[usize],
        mut obs: Option<&mut [Observation]>,
        cx: &mut Context,
    ) {
        #[derive(Clone, Copy, Default)]
        struct Group {
            value: Option<bool>,
            and: bool,
        }
        impl Group {
            fn push(&mut self, next: bool) {
                self.value = Some(match self.value {
                    None => next,
                    Some(prev) if self.and => prev && next,
                    Some(prev) => prev || next,
                })
            }
        }
        let mut groups = vec![vec![Group::default(); rows.len()]];
        let mut active = rows.to_vec();
        for c in conditions {
            let d = c.depth as usize;
            while groups.len() <= d {
                groups.push(vec![Group::default(); rows.len()])
            }
            while groups.len() > d + 1 {
                let child = groups.pop().expect("nested group");
                for (g, v) in groups
                    .last_mut()
                    .expect("outer group")
                    .iter_mut()
                    .zip(child)
                {
                    let and = v.and;
                    g.push(v.value.unwrap_or(false));
                    g.and = and;
                }
            }
            let out = self.eval(&c.expr, &active, Site::Policy(b), cx);
            for (i, &r) in active.iter().enumerate() {
                let flag = matches!(out.at(i), Cell::Bool(true));
                let pos = rows.binary_search(&r).expect("active row");
                groups[d][pos].push(flag);
                groups[d][pos].and = c.and;
                if let Some(events) = obs.as_deref_mut() {
                    events[r].conditions.push(flag)
                }
            }
            self.pool.push(out);
            active.retain(|&r| self.live(r));
        }
        let mut out = self.buffer();
        let dst = out.booleans();
        for (i, &r) in rows.iter().enumerate() {
            let mut value = None;
            for g in groups.iter().rev() {
                let mut acc = g[i];
                if let Some(v) = value {
                    acc.push(v)
                }
                value = acc.value;
            }
            let result = value.unwrap_or(false);
            dst.push(result);
            if let Some(events) = obs.as_deref_mut() {
                events[r]
                    .writes
                    .push((target.path.clone(), Variable::Bool(result)))
            }
        }
        self.scatter(target.slot, rows, out, cx);
    }
}
