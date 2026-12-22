use super::*;

#[derive(Default)]
pub(super) struct Pick {
    pub hits: smallvec::SmallVec<[usize; 1]>,
    pub cells: smallvec::SmallVec<[(usize, usize); 1]>,
    pub conditions: Vec<bool>,
    pub failed: Vec<(usize, usize)>,
}
impl Pick {
    pub(super) fn accept(&mut self, s: &Switch, i: usize) {
        let p = self;
        let case = &s.cases[i];
        p.hits.push(i);
        if s.mode == Mode::Match {
            p.cells.push((i, 0))
        }
        if s.mode == Mode::Fields {
            for (j, field) in s.outputs.iter().enumerate() {
                if case.values[j].is_some()
                    && (field.collect || !p.cells.iter().any(|&(_, col)| col == j))
                {
                    p.cells.push((i, j))
                }
            }
        }
    }
    pub fn reads<'b>(&'b self, s: &'b Switch) -> impl Iterator<Item = &'b Read> {
        self.cells
            .iter()
            .flat_map(move |&(i, j)| s.cases[i].needs[j].iter())
    }
}
impl Switch {
    pub(super) fn satisfied(&self, pick: &Pick) -> bool {
        if pick.hits.is_empty() {
            return false;
        }
        match self.mode {
            Mode::Route | Mode::Match => true,
            Mode::Routes | Mode::Collect => false,
            Mode::First => !self.outputs.iter().any(|o| o.collect),
            Mode::Fields => {
                self.outputs.iter().all(|o| !o.collect) && pick.cells.len() == self.outputs.len()
            }
        }
    }
}
#[derive(Default)]
struct Groups<'a> {
    parents: Vec<usize>,
    columns: Vec<Vec<Cell<'a>>>,
}
impl<'a> Groups<'a> {
    fn append(&mut self, rows: &[usize], j: usize, out: &Output<'a>, start: usize) {
        if self.columns.len() <= j {
            self.columns.resize_with(j + 1, Vec::new)
        }
        let v = &mut self.columns[j];
        v.resize(start, Cell::Missing);
        v.extend((0..rows.len()).map(|i| out.at(i)));
    }
    fn collect(&mut self, rows: &[usize], out: &Output<'a>) {
        self.append(rows, 0, out, self.parents.len());
        self.parents.extend_from_slice(rows)
    }
    fn publish(
        self,
        frame: &mut Frame<'a>,
        slot: Slot,
        rows: &[usize],
        records: bool,
        cx: &mut Context,
    ) {
        frame.changed(slot);
        frame
            .data
            .group(slot, rows, &self.parents, |data, order, fields| {
                if records {
                    let mut root = data.buffer();
                    root.values().resize(order.len(), Cell::EmptyRecord);
                    data.set(Slot::ROOT, root)
                }
                for (j, col) in self.columns.into_iter().enumerate() {
                    if col.is_empty() {
                        continue;
                    }
                    let target = if records { fields[j] } else { Slot::ROOT };
                    let mut out = data.buffer();
                    if col.len() == order.len() && !col.iter().any(|v| matches!(v, Cell::Missing)) {
                        out.collect_typed(order.len(), |i| col[order[i]].clone());
                        data.set(target, out);
                    } else {
                        let mut active = Vec::new();
                        let values = out.values();
                        for (i, &j) in order.iter().enumerate() {
                            if let Some(v) = col.get(j).filter(|v| !matches!(v, Cell::Missing)) {
                                active.push(i);
                                values.push(v.clone())
                            }
                        }
                        data.commit(target, &active, out);
                    }
                }
            });
        cx.observe(|d| d.list_domains += 1)
    }
}
#[derive(Default)]
pub(super) struct Collections<'a> {
    records: Groups<'a>,
    fields: Vec<Groups<'a>>,
}
impl<'a> Collections<'a> {
    fn field(&mut self, j: usize) -> &mut Groups<'a> {
        if self.fields.len() <= j {
            self.fields.resize_with(j + 1, Groups::default)
        }
        &mut self.fields[j]
    }
}
impl<'a> Frame<'a> {
    pub(super) fn select(
        &mut self,
        s: &Switch,
        rows: &[usize],
        site: Site,
        cx: &mut Context,
    ) -> Vec<Pick> {
        let n = self.data.len();
        let mut picks: Vec<Pick> = (0..n).map(|_| Pick::default()).collect();
        let mut lists = Collections::default();
        self.dispatch(s, rows, &mut picks, site, cx, &mut lists);
        if let Site::Node(node) = site {
            match s.mode {
                Mode::Collect => lists.records.publish(self, node.value, rows, true, cx),
                Mode::First => {
                    let missing: Vec<_> = rows
                        .iter()
                        .copied()
                        .filter(|&r| picks[r].hits.is_empty())
                        .collect();
                    if !missing.is_empty() {
                        self.write(node.value, &missing, cx, |_, _| Cell::Null)
                    }
                    for (j, field) in s.outputs.iter().enumerate().filter(|(_, f)| f.collect) {
                        let live: Vec<_> = rows
                            .iter()
                            .copied()
                            .filter(|&r| !picks[r].hits.is_empty())
                            .collect();
                        std::mem::take(lists.field(j)).publish(
                            self,
                            field.target.slot,
                            &live,
                            false,
                            cx,
                        )
                    }
                }
                _ => {}
            }
        }
        picks
    }
    pub(super) fn evaluate_cases(
        &mut self,
        s: &Switch,
        rows: &[usize],
        picks: &mut [Pick],
        site: Site,
        cx: &mut Context,
        lists: &mut Collections<'a>,
        groups: Option<std::collections::BTreeMap<usize, Vec<usize>>>,
    ) {
        let n = self.data.len();
        let predicate = match site {
            Site::Policy(_) => site,
            _ => Site::Quiet,
        };
        let graph_table = matches!(s.mode, Mode::First | Mode::Collect);
        let mut pending = Vec::new();
        let mut subsets: Vec<Vec<usize>> = Vec::new();
        let mut ready = vec![vec![false; n]; s.inputs.len()];
        let extras = groups.is_none() && cx.options.trace && matches!(site, Site::Policy(_));
        let mut test_rows = Vec::new();
        let mut skip = 0;
        let mut matched = vec![false; n];
        let mut cache = vec![vec![None::<bool>; n]; s.predicates];
        let indexed = groups.is_some();
        let mut batches = groups.map(|g| g.into_iter());
        let mut next = 0;
        loop {
            let batch;
            let (i, rows) = if let Some(groups) = &mut batches {
                let Some((i, group)) = groups.next() else {
                    break;
                };
                batch = group;
                (i, batch.as_slice())
            } else {
                if next == s.cases.len() {
                    break;
                }
                next += 1;
                (next - 1, rows)
            };
            let case = &s.cases[i];
            if i < skip {
                continue;
            }
            cx.observe(|d| d.rule_checks += rows.len());
            let mut any = false;
            for &r in rows {
                matched[r] = self.live(r) && !s.satisfied(&picks[r]);
                any |= matched[r];
            }
            cx.observe(|d| d.candidates += rows.iter().filter(|&&r| matched[r]).count());
            if !any && indexed {
                continue;
            }
            if !any && !extras {
                break;
            }
            for (j, test) in case.tests.iter().enumerate() {
                if indexed && j == 0 && case.keyed {
                    continue;
                }
                let Some(test) = test else { continue };
                test_rows.clear();
                let observe = extras
                    && !test.ordered()
                    && s.inputs
                        .get(j)
                        .and_then(|f| f.source.as_ref())
                        .is_none_or(|e| !e.ordered());
                test_rows.extend(
                    rows.iter()
                        .copied()
                        .filter(|&r| self.live(r) && (matched[r] || observe)),
                );
                if test_rows.is_empty() {
                    continue;
                }
                if let Some(input) = s.inputs.get(j).filter(|f| f.source.is_some()) {
                    let source = input.source.as_ref().expect("field");
                    let pending: Vec<_> = test_rows
                        .iter()
                        .copied()
                        .filter(|&r| !ready[j][r])
                        .collect();
                    if !pending.is_empty() {
                        let mut out = self.eval(source, &pending, Site::Quiet, cx);
                        for (k, &r) in pending.iter().enumerate() {
                            if matches!(out.at(k), Cell::Missing) {
                                let err = source.linked.as_ref().err().or_else(|| self.vm.error(k));
                                if let Some(err) = err {
                                    if matched[r] {
                                        if let Some(e) = predicate.error(source, err.clone()) {
                                            self.fail(r, e)
                                        }
                                    }
                                    matched[r] = false;
                                    if extras {
                                        picks[r].failed.push((i, j))
                                    }
                                    continue;
                                } else {
                                    out.replace(k, Cell::Null)
                                }
                            }
                            ready[j][r] = true;
                        }
                        self.scatter(input.slot, &pending, out, cx);
                        test_rows.retain(|&r| ready[j][r]);
                    }
                    if let Some(dollar) = s.reference {
                        self.write(dollar, &test_rows, cx, |data, r| data.at(input.slot, r));
                    }
                }
                if test_rows.is_empty() {
                    continue;
                }
                if let Some(slot) = test.predicate {
                    let before = test_rows.len();
                    test_rows.retain(|&r| {
                        let Some(flag) = cache[slot][r] else {
                            return true;
                        };
                        if !flag {
                            matched[r] = false;
                            if extras {
                                picks[r].failed.push((i, j))
                            }
                        }
                        false
                    });
                    cx.observe(|d| d.reused_tests += before - test_rows.len());
                    if test_rows.is_empty() {
                        continue;
                    }
                }
                let out = self.eval(test, &test_rows, Site::Quiet, cx);
                for (k, &r) in test_rows.iter().enumerate() {
                    let passed = matches!(out.at(k), Cell::Bool(true));
                    if let Some(slot) = test.predicate {
                        if self.vm.error(k).is_none() {
                            cache[slot][r] = Some(passed)
                        }
                    }
                    if !passed {
                        if matched[r] {
                            let err = test.linked.as_ref().err().or_else(|| self.vm.error(k));
                            if let Some(error) =
                                err.and_then(|err| predicate.error(test, err.clone()))
                            {
                                self.fail(r, error)
                            }
                        }
                        matched[r] = false;
                        if extras {
                            picks[r].failed.push((i, j))
                        }
                    }
                }
                self.data.recycle(out);
            }
            if extras && s.mode == Mode::Match {
                for &r in rows {
                    let passed = !picks[r].failed.iter().any(|&(a, _)| a == i);
                    picks[r].conditions.push(passed)
                }
            }
            if graph_table {
                // A bad output invalidates the entire candidate, so defer its
                // publication until every used cell has succeeded.
                if !rows.iter().any(|&r| matched[r]) {
                    skip = i + 1 + case.duplicates;
                    cx.observe(|d| d.skipped_rules += case.duplicates);
                    continue;
                }
                subsets.clear();
                for (j, cell) in case.values.iter().enumerate() {
                    let Some(cell) = cell else { continue };
                    test_rows.clear();
                    test_rows.extend(rows.iter().copied().filter(|&r| {
                        matched[r]
                            && (s.mode == Mode::Collect
                                || s.outputs[j].collect
                                || picks[r].hits.is_empty())
                    }));
                    if test_rows.is_empty() {
                        continue;
                    }
                    let mut out = self.eval(cell, &test_rows, Site::Quiet, cx);
                    out.resolve_missing();
                    if cell.linked.is_err() {
                        for &r in &test_rows {
                            matched[r] = false
                        }
                    } else {
                        for &k in self.vm.failed_rows() {
                            matched[test_rows[k]] = false
                        }
                    }
                    if cx.mutable {
                        for k in 0..out.len() {
                            let v = out.at(k);
                            if v.is_record() || v.list_len().is_some() {
                                out.replace(k, v.materialize().deep_clone().into())
                            }
                        }
                    }
                    // Several fields normally share one active selection.
                    // Only a rejection or a first/collect transition changes it.
                    let subset = (test_rows.len() != rows.len()).then(|| {
                        if subsets.last() != Some(&test_rows) {
                            subsets.push(test_rows.clone())
                        }
                        subsets.len() - 1
                    });
                    pending.push((j, out, subset));
                }
                let start = lists.records.parents.len();
                if s.mode == Mode::Collect {
                    lists
                        .records
                        .parents
                        .extend(rows.iter().copied().filter(|&r| matched[r]))
                } else if pending.is_empty() {
                    let Site::Node(node) = site else {
                        unreachable!()
                    };
                    test_rows.clear();
                    test_rows.extend(
                        rows.iter()
                            .copied()
                            .filter(|&r| matched[r] && picks[r].hits.is_empty()),
                    );
                    if !test_rows.is_empty() {
                        self.write(node.value, &test_rows, cx, |_, _| Cell::EmptyRecord)
                    }
                }
                for (j, mut out, subset) in pending.drain(..) {
                    let submitted = subset.map_or(rows, |id| subsets[id].as_slice());
                    let mut valid = submitted;
                    if submitted.iter().any(|&r| !matched[r]) {
                        test_rows.clear();
                        let mut filtered = self.data.buffer();
                        let dst = filtered.values();
                        for (i, &r) in submitted.iter().enumerate() {
                            if matched[r] {
                                test_rows.push(r);
                                dst.push(out.at(i))
                            }
                        }
                        self.data.recycle(out);
                        out = filtered;
                        valid = &test_rows
                    }
                    let field = &s.outputs[j];
                    if s.mode == Mode::Collect {
                        lists.records.append(valid, j, &out, start)
                    } else if field.collect {
                        lists.field(j).collect(valid, &out)
                    } else if !valid.is_empty() {
                        self.scatter(field.target.slot, valid, out, cx);
                        continue;
                    }
                    self.data.recycle(out)
                }
            }
            for &r in rows.iter().filter(|&&r| matched[r]) {
                picks[r].accept(s, i)
            }
        }
    }

    pub(super) fn commit(
        &mut self,
        s: &Switch,
        rows: &[usize],
        site: Site,
        picks: &mut [Pick],
        mut obs: Option<&mut [Observation]>,
        cx: &mut Context,
    ) {
        if s.dispatch.as_ref().is_some_and(|p| p.direct.is_some()) {
            self.direct_output(s, rows, picks, site, obs, cx);
            return;
        }
        let mut collected = Collections::default();
        let mut groups = std::collections::BTreeMap::<(usize, usize), Vec<usize>>::new();
        for &r in rows {
            for &cell in &picks[r].cells {
                groups.entry(cell).or_default().push(r)
            }
        }
        if s.group_values && groups.len() > 1 {
            self.prepare(
                groups.iter().filter_map(|(&(i, j), rows)| {
                    Some((s.cases[i].values[j].as_ref()?, rows.as_slice()))
                }),
                cx,
            )
        }
        for ((i, j), mut active) in groups {
            let field = &s.outputs[j];
            let Some(value) = &s.cases[i].values[j] else {
                continue;
            };
            active.retain(|&r| self.live(r));
            if active.is_empty() {
                continue;
            }
            let mut out = match self.scheduled(value) {
                Some(k) => self.consume(k, value, &field.target.path, &active, site, None),
                None => self.eval(value, &active, site, cx),
            };
            out.resolve_missing();
            if field.collect {
                collected.field(j).collect(&active, &out);
                self.data.recycle(out)
            } else {
                if let Some(events) = obs.as_deref_mut() {
                    for (k, &r) in active.iter().enumerate() {
                        events[r]
                            .writes
                            .push((field.target.path.clone(), out.at(k).materialize()))
                    }
                }
                self.scatter(field.target.slot, &active, out, cx)
            }
        }
        let mut active = vec![];
        for (j, field) in s.outputs.iter().enumerate() {
            active.clear();
            active.extend(rows.iter().copied().filter(|&r| {
                self.live(r)
                    && (field.collect
                        || !picks[r]
                            .cells
                            .iter()
                            .any(|&(i, c)| c == j && s.cases[i].values[c].is_some()))
            }));
            if active.is_empty() {
                continue;
            }
            if field.collect {
                std::mem::take(collected.field(j)).publish(
                    self,
                    field.target.slot,
                    &active,
                    false,
                    cx,
                )
            } else {
                self.write(field.target.slot, &active, cx, |_, _| Cell::Null)
            }
            if let Some(events) = obs.as_deref_mut() {
                for &r in &active {
                    events[r].writes.push((
                        field.target.path.clone(),
                        self.data.at(field.target.slot, r).materialize(),
                    ))
                }
            }
        }
    }
}
