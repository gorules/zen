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
    fn publish(self, frame: &mut Frame<'a>, slot: Slot, rows: &[usize], records: bool) {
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
        picks: &mut Vec<Pick>,
        cx: &mut Context,
    ) {
        let mut lists = Collections::default();
        let hits = self.dispatch(s, rows, picks, site, cx, &mut lists);
        if let Some(journal) = cx.journal.as_deref_mut() {
            for (k, &r) in rows.iter().enumerate() {
                match picks.get(r) {
                    Some(pick) => journal.matched(self.origin(r), pick.hits.iter().copied()),
                    None => journal.matched(self.origin(r), hits[k].case()),
                }
            }
        }
        if let Site::Node(node) = site {
            match s.mode {
                Mode::Collect => lists.records.publish(self, node.value, rows, true),
                Mode::First => {
                    let missing: Vec<_> = rows
                        .iter()
                        .copied()
                        .filter(|&r| picks.get(r).is_some_and(|p: &Pick| p.hits.is_empty()))
                        .collect();
                    if !missing.is_empty() {
                        self.write(node.value, &missing, |_, _| Cell::Null)
                    }
                    for (j, field) in s.outputs.iter().enumerate().filter(|(_, f)| f.collect) {
                        let live: Vec<_> = rows
                            .iter()
                            .copied()
                            .filter(|&r| picks.get(r).is_some_and(|p| !p.hits.is_empty()))
                            .collect();
                        std::mem::take(lists.field(j)).publish(
                            self,
                            field.target.slot,
                            &live,
                            false,
                        )
                    }
                }
                _ => return,
            }
            if !cx.options.trace {
                picks.clear()
            }
        }
    }
    pub(super) fn evaluate_cases(
        &mut self,
        s: &Switch,
        rows: &[usize],
        picks: &mut [Pick],
        site: Site,
        cx: &mut Context,
        lists: &mut Collections<'a>,
        groups: Option<Vec<dispatch::Candidates>>,
        ready: &mut [Vec<bool>],
    ) {
        let n = self.data.len();
        let predicate = match site {
            Site::Policy(_) => site,
            _ => Site::Quiet,
        };
        let graph_table = matches!(s.mode, Mode::First | Mode::Collect);
        let mut pending = Vec::new();
        let mut subsets: Vec<Vec<usize>> = Vec::new();
        let extras = groups.is_none() && cx.options.trace && matches!(site, Site::Policy(_));
        let mut test_rows = Vec::new();
        let mut skip = 0;
        let mut matched = vec![false; n];
        let mut cache = vec![vec![None::<bool>; n]; s.predicates];
        let indexed = groups.is_some();
        for (i, case) in s.cases.iter().enumerate() {
            let (rows, tested) = match &groups {
                Some(groups) => (groups[i].rows.as_slice(), groups[i].open.as_slice()),
                None => (rows, rows),
            };
            if i < skip {
                continue;
            }
            let mut any = false;
            for &r in rows {
                matched[r] = self.live(r) && !s.satisfied(&picks[r]);
                any |= matched[r];
            }
            if !any && indexed {
                continue;
            }
            if !any && !extras {
                break;
            }
            // A failed cell only counts if no other cell rules the case out.
            let mut faults = std::collections::BTreeMap::new();
            for (j, test) in case.tests.iter().enumerate() {
                let Some(test) = test else { continue };
                test_rows.clear();
                let observe = extras
                    && !test.ordered()
                    && s.inputs
                        .get(j)
                        .and_then(|f| f.source.as_ref())
                        .is_none_or(|e| !e.ordered());
                test_rows.extend(
                    tested
                        .iter()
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
                                    match predicate.error(source, err.clone()) {
                                        Some(e) if matched[r] => {
                                            faults.entry(r).or_insert(e);
                                        }
                                        _ => matched[r] = false,
                                    }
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
                        self.scatter(input.slot, &pending, out);
                        test_rows.retain(|&r| ready[j][r]);
                    }
                    if let Some(dollar) = s.reference {
                        self.write(dollar, &test_rows, |data, r| data.at(input.slot, r));
                    }
                }
                if test_rows.is_empty() {
                    continue;
                }
                if let Some(slot) = test.predicate {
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
                        let err = test.linked.as_ref().err().or_else(|| self.vm.error(k));
                        match err.and_then(|err| predicate.error(test, err.clone())) {
                            Some(e) if matched[r] => {
                                faults.entry(r).or_insert(e);
                            }
                            _ => matched[r] = false,
                        }
                        if extras {
                            picks[r].failed.push((i, j))
                        }
                    }
                }
                self.data.recycle(out);
            }
            for (r, error) in faults {
                if matched[r] {
                    self.fail(r, error);
                    matched[r] = false
                }
            }
            if extras && s.mode == Mode::Match {
                // Random conditions after the match are not drawn.
                let drawn = case.tests.iter().flatten().any(Expr::ordered);
                for &r in rows {
                    let failed = picks[r].failed.iter().any(|&(a, _)| a == i);
                    let passed = !failed && (matched[r] || !drawn);
                    picks[r].conditions.push(passed)
                }
            }
            if graph_table {
                // A bad output invalidates the entire candidate, so defer its
                // publication until every used cell has succeeded.
                if !rows.iter().any(|&r| matched[r]) {
                    skip = i + 1 + case.duplicates;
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
                    out.detach(cx.mutable);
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
                        self.write(node.value, &test_rows, |_, _| Cell::EmptyRecord)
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
                        self.scatter(field.target.slot, valid, out);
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
        picks: &[Pick],
        cx: &mut Context,
    ) {
        let noted = cx.options.trace && s.clash;
        let constant = |i: usize, j: usize| {
            let value = s.cases[i].values[j].as_ref();
            s.outputs[j].exclusive && value.is_some_and(|e| e.literal(cx.code).is_some())
        };
        let written = |r: usize, j: usize| {
            let mut cells = picks[r].cells.iter().copied();
            cells.find(|&(i, c)| c == j && s.cases[i].values[c].is_some())
        };
        let mut collected = Collections::default();
        let mut groups = std::collections::BTreeMap::<(usize, usize), Vec<usize>>::new();
        for &r in rows {
            for &(i, j) in picks[r].cells.iter().filter(|&&(i, j)| !constant(i, j)) {
                groups
                    .entry((s.cases[i].shares.unwrap_or(i), j))
                    .or_default()
                    .push(r)
            }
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
            let mut out = self.eval(value, &active, site, cx);
            out.resolve_missing();
            if field.collect {
                collected.field(j).collect(&active, &out);
                self.data.recycle(out)
            } else {
                if noted {
                    for (k, &r) in active.iter().enumerate() {
                        self.notes.push(r, Note::Value(j, out.at(k).materialize()))
                    }
                }
                self.scatter(field.target.slot, &active, out)
            }
        }
        let mut active = vec![];
        for (j, field) in s.outputs.iter().enumerate() {
            active.clear();
            active.extend(rows.iter().copied().filter(|&r| {
                self.live(r) && (field.collect || written(r, j).is_none_or(|(i, j)| constant(i, j)))
            }));
            if active.is_empty() {
                continue;
            }
            if field.collect {
                std::mem::take(collected.field(j)).publish(self, field.target.slot, &active, false)
            } else {
                let case = |k: usize| written(active[k], j).map(|(i, _)| i);
                self.constants(s, j, &active, case, Some(Cell::Null), cx)
            }
            if noted {
                for &r in &active {
                    let value = self.data.at(field.target.slot, r).materialize();
                    self.notes.push(r, Note::Value(j, value))
                }
            }
        }
    }
}
