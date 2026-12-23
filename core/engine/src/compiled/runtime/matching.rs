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
        self.hits.push(i);
        if !matches!(s.mode, Mode::Fields | Mode::Match) {
            return;
        }
        for (j, field) in s.outputs.iter().enumerate() {
            let taken = !field.collect && self.cells.iter().any(|&(_, col)| col == j);
            if s.cases[i].values[j].is_some() && !taken {
                self.cells.push((i, j))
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
/// What the cells of one output gave: the case, the rows it was evaluated
/// on, and their values.
pub(super) type Cells<'a> = Vec<(usize, Vec<usize>, Output<'a>)>;
type Hits<'h> = (usize, &'h [usize]);

#[derive(Clone)]
enum Won<'a> {
    Literal(Cell<'a>),
    Computed(usize, usize),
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
        if let Some((dollar, given)) = s.reference {
            self.write(dollar, rows, |data, r| data.at(given, r))
        }
        let mut cells: Vec<_> = s.outputs.iter().map(|_| Cells::new()).collect();
        let found = self.dispatch(s, rows, picks, site, cx, &mut cells);
        let hits = || {
            rows.iter().enumerate().map(|(k, &r)| match picks.get(r) {
                Some(pick) => (r, &pick.hits[..]),
                None => (r, found[k].as_slice()),
            })
        };
        if let Some(journal) = cx.journal.as_deref_mut() {
            for (r, hits) in hits() {
                journal.matched(self.origin(r), hits.iter().copied())
            }
        }
        if let (Site::Node(node), Mode::First | Mode::Collect) = (site, s.mode) {
            self.conclude(s, node, hits().collect(), cells, cx);
            if !cx.options.trace {
                picks.clear()
            }
        }
    }
    /// Publish a table once, every output in the same order for all rows.
    fn conclude(
        &mut self,
        s: &Switch,
        node: &Node,
        mut rows: Vec<Hits>,
        mut cells: Vec<Cells<'a>>,
        cx: &Context,
    ) {
        let list = s.mode == Mode::Collect;
        let active: Vec<_> = rows.iter().filter(|_| list).map(|(r, _)| *r).collect();
        let records: Vec<_> = if list {
            let each = rows
                .iter()
                .flat_map(|&(r, hits)| hits.chunks(1).map(move |hit| (r, hit)));
            each.collect()
        } else {
            let bare = |&(r, hits): &Hits| match hits.first() {
                None => Some((r, Cell::Null)),
                Some(&i) if s.cases[i].values.iter().all(Option::is_none) => {
                    Some((r, Cell::EmptyRecord))
                }
                _ => None,
            };
            let (bare, mut values): (Vec<_>, Vec<_>) = rows.iter().filter_map(bare).unzip();
            if !bare.is_empty() {
                let mut out = self.data.buffer();
                out.values().append(&mut values);
                self.scatter(node.value, &bare, out)
            }
            rows.retain(|(_, hits)| !hits.is_empty());
            rows
        };
        let mut column = |j| {
            (
                j,
                self.column(s, j, &records, &mut cells[j], Cell::Missing, cx),
            )
        };
        let columns: Vec<_> = s.columns().map(&mut column).collect();
        let parents: Vec<_> = records.iter().map(|(r, _)| *r).collect();
        let whole = s.clash.then(|| {
            let mut out = self.data.buffer();
            let record = |k| {
                let record = Variable::empty_object();
                for (j, column) in &columns {
                    let value = column.at(k);
                    if !matches!(value, Cell::Missing) {
                        let value = value.materialize().deep_clone();
                        record.dot_insert(&s.outputs[*j].target.path, value);
                    }
                }
                record.into()
            };
            out.values().extend((0..parents.len()).map(record));
            out
        });
        if list {
            self.changed(node.value);
            let build = |data: &mut Storage<'a>, _: &[usize], fields: &[Slot]| {
                if let Some(whole) = whole {
                    return data.set(Slot::ROOT, whole);
                }
                let mut bare = data.buffer();
                bare.values().resize(parents.len(), Cell::EmptyRecord);
                data.set(Slot::ROOT, bare);
                for (j, column) in columns {
                    data.set(fields[j], column)
                }
            };
            return self.data.group(node.value, &active, &parents, build);
        }
        if let Some(whole) = whole {
            return self.scatter(node.value, &parents, whole);
        }
        for (j, column) in columns {
            self.scatter(s.outputs[j].target.slot, &parents, column)
        }
    }
    /// One buffer for an output, with the cell or the list each row won.
    fn column(
        &mut self,
        s: &Switch,
        j: usize,
        rows: &[Hits],
        cells: &mut Cells<'a>,
        absent: Cell<'a>,
        cx: &Context,
    ) -> Output<'a> {
        let mut out = self.data.buffer();
        let mut wins = Vec::with_capacity(rows.len());
        if s.outputs[j].collect {
            let mut ends = vec![0];
            for &(r, hits) in rows {
                wins.extend(s.winners(hits, j).map(|i| (r, Some(i))));
                ends.push(wins.len())
            }
            self.gather(s, j, &wins, cells, absent, cx, out.lists(&ends))
        } else {
            wins.extend(rows.iter().map(|&(r, hits)| (r, s.winners(hits, j).next())));
            self.gather(s, j, &wins, cells, absent, cx, &mut out)
        }
        out
    }
    fn gather(
        &mut self,
        s: &Switch,
        j: usize,
        wins: &[(usize, Option<usize>)],
        cells: &mut Cells<'a>,
        absent: Cell<'a>,
        cx: &Context,
        out: &mut Output<'a>,
    ) {
        match &mut cells[..] {
            [(case, rows, all)]
                if rows.len() == wins.len()
                    && wins
                        .iter()
                        .all(|w| w.1.map(|i| s.first(i, j)) == Some(*case)) =>
            {
                std::mem::swap(out, all)
            }
            _ => {
                let mut won = vec![None; s.cases.len()];
                for (k, (case, ..)) in cells.iter().enumerate() {
                    won[*case] = Some(Won::Computed(k, 0))
                }
                out.collect_typed(wins.len(), |k| {
                    let (r, Some(i)) = wins[k] else {
                        return absent.clone();
                    };
                    let literal = || {
                        let cell = s.cases[i].values[j].as_ref();
                        let literal = cell.and_then(|e| e.literal(cx.code));
                        Won::Literal(literal.expect("literal").cell())
                    };
                    match won[s.first(i, j)].get_or_insert_with(literal) {
                        Won::Computed(k, at) => {
                            let (_, rows, out) = &cells[*k];
                            *at += rows[*at..].iter().position(|&row| row == r).expect("row");
                            out.at(*at)
                        }
                        Won::Literal(value) => value.clone(),
                    }
                })
            }
        }
        for (.., out) in cells.drain(..) {
            self.data.recycle(out)
        }
    }
    pub(super) fn evaluate_cases(
        &mut self,
        s: &Switch,
        rows: &[usize],
        picks: &mut [Pick],
        site: Site,
        cx: &mut Context,
        cells: &mut [Cells<'a>],
        groups: Option<Vec<dispatch::Candidates>>,
        ready: &mut [Vec<bool>],
    ) {
        let n = self.data.len();
        let predicate = match site {
            Site::Policy(_) => site,
            _ => Site::Quiet,
        };
        let graph_table = matches!(s.mode, Mode::First | Mode::Collect);
        let extras = groups.is_none() && cx.options.trace && matches!(site, Site::Policy(_));
        let mut test_rows = Vec::new();
        let mut matched = vec![false; n];
        let mut cache = vec![vec![None::<bool>; n]; s.predicates];
        let indexed = groups.is_some();
        for (i, case) in s.cases.iter().enumerate() {
            let (rows, tested) = match &groups {
                Some(groups) => (groups[i].rows.as_slice(), groups[i].open.as_slice()),
                None => (rows, rows),
            };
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
                    && !test.draws
                    && s.inputs
                        .get(j)
                        .and_then(|f| f.source.as_ref())
                        .is_none_or(|e| !e.draws);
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
                    if let Some((dollar, _)) = s.reference {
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
                let drawn = case.tests.iter().flatten().any(|e| e.draws);
                for &r in rows {
                    let failed = picks[r].failed.iter().any(|&(a, _)| a == i);
                    let passed = !failed && (matched[r] || !drawn);
                    picks[r].conditions.push(passed)
                }
            }
            if graph_table {
                // A bad output rejects the whole case, so nothing is published
                // before every table row has its hits.
                for (j, cell) in case.values.iter().enumerate() {
                    let Some(cell) = cell.as_ref().filter(|e| e.literal(cx.code).is_none()) else {
                        continue;
                    };
                    let all = s.mode == Mode::Collect || s.outputs[j].collect;
                    let wins = |&r: &usize| matched[r] && (all || picks[r].hits.is_empty());
                    let active: Vec<_> = rows.iter().copied().filter(wins).collect();
                    if active.is_empty() {
                        continue;
                    }
                    let mut out = self.eval(cell, &active, Site::Quiet, cx);
                    out.resolve_missing();
                    out.detach(cx.mutable);
                    if cell.linked.is_err() {
                        active.iter().for_each(|&r| matched[r] = false)
                    } else {
                        for &k in self.vm.failed_rows() {
                            matched[active[k]] = false
                        }
                    }
                    cells[j].push((i, active, out))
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
        let cell = |i: usize, j: usize| s.cases[i].values[j].as_ref().expect("cell");
        let mut cells: Vec<_> = s.outputs.iter().map(|_| Cells::new()).collect();
        let mut groups = std::collections::BTreeMap::<(usize, usize), Vec<usize>>::new();
        for &r in rows {
            for j in 0..s.outputs.len() {
                for i in s.winners(&picks[r].hits, j) {
                    if s.chained || cell(i, j).literal(cx.code).is_none() {
                        groups.entry((s.first(i, j), j)).or_default().push(r)
                    }
                }
            }
        }
        if s.chained {
            (s.columns()).for_each(|j| self.data.declare(s.outputs[j].target.slot))
        }
        for ((i, j), mut active) in groups {
            active.retain(|&r| self.live(r));
            if active.is_empty() {
                continue;
            }
            let mut out = self.eval(cell(i, j), &active, site, cx);
            out.resolve_missing();
            if !s.chained || s.outputs[j].collect {
                cells[j].push((i, active, out));
                continue;
            }
            if noted {
                for (k, &r) in active.iter().enumerate() {
                    self.notes.push(r, Note::Value(j, out.at(k).materialize()))
                }
            }
            self.scatter(s.outputs[j].target.slot, &active, out)
        }
        for j in s.columns() {
            let slot = s.outputs[j].target.slot;
            let written = |hits| s.winners(hits, j).next().is_some();
            let written = |hits| s.chained && !s.outputs[j].collect && written(hits);
            let open: Vec<_> = (rows.iter())
                .map(|&r| (r, &picks[r].hits[..]))
                .filter(|&(r, hits)| self.live(r) && !written(hits))
                .collect();
            if open.is_empty() {
                continue;
            }
            let active: Vec<_> = open.iter().map(|(r, _)| *r).collect();
            let out = self.column(s, j, &open, &mut cells[j], Cell::Null, cx);
            self.scatter(slot, &active, out);
            if noted {
                for &r in &active {
                    let value = self.data.at(slot, r).materialize();
                    self.notes.push(r, Note::Value(j, value))
                }
            }
        }
    }
}
