use super::*;
use compiler::{Address, Classes, Hit, Subject};
use std::borrow::Cow;
use zen_expression::lane::rows::{ByRow, BySlot, Observe};

/// The cases that rows hit and, if a policy is traced, the tests they failed.
#[derive(Default)]
pub(super) struct Picks {
    hits: Vec<smallvec::SmallVec<[usize; 1]>>,
    failed: Vec<Vec<(usize, usize)>>,
}
impl Picks {
    pub fn hits(&self, row: usize) -> &[usize] {
        self.hits.get(row).map_or(&[], |hits| hits)
    }
    pub fn failed(&self, row: usize) -> &[(usize, usize)] {
        self.failed.get(row).map_or(&[], |failed| failed)
    }
    pub fn fail(&mut self, row: usize, test: (usize, usize)) {
        self.failed.resize(self.failed.len().max(row + 1), vec![]);
        self.failed[row].push(test)
    }
    pub fn clear(&mut self) {
        self.hits.clear();
        self.failed.clear()
    }
}
/// The rows which can still hit a case, and those with tests left to run.
#[derive(Default, Clone)]
struct Open<'r> {
    rows: Cow<'r, [usize]>,
    tested: Cow<'r, [usize]>,
}
/// What the cells of one output gave: the case, the rows it was evaluated
/// on, and their values.
type Cells<'a> = Vec<(usize, Vec<usize>, Output<'a>)>;
type Hits<'h> = (usize, &'h [usize]);

#[derive(Clone)]
enum Won<'a> {
    Literal(Cell<'a>),
    Computed(usize, usize),
}
impl Classes {
    fn classify(&self, reader: &lane::Reader, rows: &[usize]) -> Vec<usize> {
        if let Some(values) = reader.entries().filter(|v| v.len() <= reader.len()) {
            let mut known = vec![None; values.len()];
            let class = |&r| {
                let i = reader.entry(r).filter(|&i| i < values.len());
                i.map_or(Self::NULL, |i| {
                    *known[i].get_or_insert_with(|| self.find(&values.at(i)))
                })
            };
            return rows.iter().map(class).collect();
        }
        let Some(view) = reader.view() else {
            return rows.iter().map(|&r| self.find(&reader.at(r))).collect();
        };
        let (base, held) = match view.base() {
            Column::Present(v, held) | Column::Nullable(v, held) => (*v, Some(held)),
            base => (base, None),
        };
        let place = |r| {
            let given = |&i: &usize| held.is_none_or(|held| held.get(i) == Some(&true));
            view.physical(r).filter(given)
        };
        match base {
            Column::I64(v) => Self::each(rows, place, |i| self.integer(v[i])),
            Column::Decimal(v) => Self::each(rows, place, |i| self.number(&v[i])),
            Column::Text(v) => Self::each(rows, place, |i| self.text(v[i])),
            Column::Utf8(ends, data) => Self::each(rows, place, |i| {
                let text = data.get(ends[i]..ends[i + 1]);
                text.map_or(Self::NULL, |text| self.text(text))
            }),
            _ => Self::each(rows, place, |i| self.find(&base.at(i))),
        }
    }
    fn each(
        rows: &[usize],
        place: impl Fn(usize) -> Option<usize>,
        class: impl Fn(usize) -> usize,
    ) -> Vec<usize> {
        let classes = rows.iter().map(|&r| place(r).map_or(Self::NULL, &class));
        classes.collect()
    }
}
impl<'a> Frame<'a> {
    /// Send every row to the cases it hits.
    pub(super) fn select(
        &mut self,
        s: &Switch,
        rows: &[usize],
        site: Site,
        picks: &mut Picks,
        cx: &mut Context,
    ) {
        if let Some((dollar, given)) = s.reference {
            self.copy(dollar, given, rows)
        }
        picks.hits.resize_with(self.data.len(), Default::default);
        let mut ready = vec![vec![false; self.data.len()]; s.inputs.len()];
        let open = self.narrow(s, rows, site, picks, &mut ready, cx);
        let cells = self.test(s, open, site, picks, &mut ready, cx);
        if let Some(journal) = cx.journal.as_deref_mut() {
            for &r in rows {
                journal.matched(self.origin(r), picks.hits(r).iter().copied())
            }
        }
        if let (Site::Node(node), Mode::First | Mode::Collect) = (site, s.mode) {
            self.conclude(s, node, rows, picks, cells);
            if !cx.options.trace {
                picks.clear()
            }
        }
    }
    /// Why the last run of an expression left one of its rows without a value.
    fn reason<'e>(&'e self, e: &'e Expr, k: usize) -> Option<&'e IsolateError> {
        e.program.as_ref().err().or_else(|| self.vm.error(k))
    }
    /// Evaluate the field of a column on rows which did not read it before.
    fn provide(
        &mut self,
        input: &Input,
        rows: &[usize],
        ready: &mut [bool],
        cx: &mut Context,
    ) -> Vec<(usize, IsolateError)> {
        let pending: Vec<_> = rows.iter().copied().filter(|&r| !ready[r]).collect();
        let Some(source) = input.source.as_ref().filter(|_| !pending.is_empty()) else {
            return vec![];
        };
        let mut out = self.eval(source, &pending, Site::Quiet, cx);
        let mut failed = vec![];
        for (k, &r) in pending.iter().enumerate() {
            if let Some(error) = self.reason(source, k) {
                failed.push((r, error.clone()));
                continue;
            }
            ready[r] = true;
            if out.vacant(k) {
                out.replace(k, ValueRef::Null)
            }
        }
        self.scatter(input.slot, &pending, out);
        failed
    }
    fn classes(
        &mut self,
        s: &Switch,
        address: &Address,
        rows: &[usize],
        ready: &mut [Vec<bool>],
        cx: &mut Context,
    ) -> Vec<usize> {
        let Subject { slot, root, input } = address.subject;
        if let Some(j) = input {
            self.provide(&s.inputs[j], rows, &mut ready[j], cx);
        }
        let mut found = address.classes.classify(&self.data.reader(slot), rows);
        let root = root.map(|s| self.data.reader(s));
        let root = root.filter(|root| !root.scoped());
        if input.is_some() || root.is_some() {
            for (class, &r) in found.iter_mut().zip(rows) {
                let given = input.is_none_or(|j| ready[j][r]);
                if !given || root.as_ref().is_some_and(|v| !v.observe(r).is_record()) {
                    *class = Classes::OPEN
                }
            }
        }
        found
    }
    /// Decide by the index of a switch whatever it knows. The other rows stay
    /// open to the cases that are left.
    fn narrow<'r>(
        &mut self,
        s: &Switch,
        rows: &'r [usize],
        site: Site,
        picks: &mut Picks,
        ready: &mut [Vec<bool>],
        cx: &mut Context,
    ) -> Vec<Open<'r>> {
        let policy = matches!(site, Site::Policy(_));
        let traced = cx.options.trace && policy;
        let plan = s.dispatch.as_deref().filter(|p| match policy {
            true => !traced || p.residual.iter().all(|set| *set == 0),
            false => !cx.options.trace || !p.lazy,
        });
        let mut open = vec![];
        let Some(plan) = plan else {
            let (rows, tested) = (Cow::Borrowed(rows), Cow::Borrowed(rows));
            open.resize(s.cases.len(), Open { rows, tested });
            return open;
        };
        for (input, ready) in s.inputs.iter().zip(&mut *ready) {
            if cx.options.trace && input.traced().is_some() {
                self.provide(input, rows, ready, cx);
            }
        }
        let found: Vec<_> = (plan.addresses.iter())
            .map(|address| self.classes(s, address, rows, ready, cx))
            .collect();
        let (verdicts, places) = plan.resolve(&found);
        cx.observe(|d| d.lookups += places.iter().filter(|&&i| verdicts.exact(i)).count());
        for (k, (&r, &i)) in rows.iter().zip(&places).enumerate() {
            let whole = traced && !verdicts.exact(i);
            if traced && !whole {
                for (address, classes) in plan.addresses.iter().zip(&found) {
                    let failed = address.failed(classes[k]).map(|i| (i, address.column));
                    let failed = failed.filter(|f| f.0 < s.cases.len());
                    failed.for_each(|test| picks.fail(r, test))
                }
            }
            let hits = &mut picks.hits[r];
            match verdicts.hits[i] {
                Hit::Miss if !whole => continue,
                Hit::Case(case) if !whole => {
                    hits.push(case);
                    continue;
                }
                _ => open.resize(s.cases.len(), Open::default()),
            }
            let mut direct = !whole;
            for (case, sure) in plan.open(&verdicts, i, whole) {
                let last = sure && plan.settled[case];
                if direct && last {
                    hits.push(case);
                    if s.satisfied(hits) {
                        break;
                    }
                    continue;
                }
                direct = false;
                open[case].rows.to_mut().push(r);
                if !sure {
                    open[case].tested.to_mut().push(r)
                }
                if last && plan.single {
                    break;
                }
            }
        }
        open
    }
    /// Run the tests case by case, each on the rows that no case before it
    /// satisfied. A graph rejects a case with a bad output, so its cells are
    /// evaluated here and published once every row has its hits.
    fn test(
        &mut self,
        s: &Switch,
        open: Vec<Open>,
        site: Site,
        picks: &mut Picks,
        ready: &mut [Vec<bool>],
        cx: &mut Context,
    ) -> Vec<Cells<'a>> {
        let mut cells: Vec<_> = s.outputs.iter().map(|_| Cells::new()).collect();
        if open.is_empty() {
            return cells;
        }
        let policy = matches!(site, Site::Policy(_));
        let traced = policy && cx.options.trace;
        let site = if policy { site } else { Site::Quiet };
        let n = self.data.len();
        let mut matched = vec![false; n];
        let mut known = ahash::HashMap::<(usize, ExprId), Vec<Option<bool>>>::default();
        for (i, (case, Open { rows, tested })) in s.cases.iter().zip(open).enumerate() {
            let mut any = false;
            for &r in &*rows {
                matched[r] = self.live(r) && !s.satisfied(picks.hits(r));
                any |= matched[r]
            }
            match rows {
                _ if any || traced => {}
                Cow::Borrowed(_) => break,
                Cow::Owned(_) => continue,
            }
            // A failed cell only counts if no other cell rules the case out.
            let mut faults = std::collections::BTreeMap::new();
            for (j, test) in case.tests.iter().enumerate() {
                let Some(test) = test else { continue };
                let input = s.inputs.get(j).filter(|f| f.source.is_some());
                let source = input.and_then(|f| f.source.as_ref());
                let observed = traced && !test.draws() && source.is_none_or(|e| !e.draws());
                let asked = |&r: &usize| self.live(r) && (matched[r] || observed);
                let mut asked: Vec<_> = tested.iter().copied().filter(asked).collect();
                let mut fail = |r: usize, error: Option<EvaluationError>| {
                    match error.filter(|_| matched[r]) {
                        Some(error) => drop(faults.entry(r).or_insert(error)),
                        None => matched[r] = false,
                    }
                    if traced {
                        picks.fail(r, (i, j))
                    }
                };
                if let (Some(input), Some(source)) = (input, source) {
                    for (r, error) in self.provide(input, &asked, &mut ready[j], cx) {
                        fail(r, site.error(source, error))
                    }
                    asked.retain(|&r| ready[j][r]);
                    if let Some((dollar, _)) = s.reference {
                        self.copy(dollar, input.slot, &asked)
                    }
                }
                let mut unknown = vec![];
                let again = Arc::strong_count(test) > 1;
                let known = match again && s.reference.is_none() && !test.draws() {
                    true => (known.entry((j, test.id))).or_insert_with(|| vec![None; n]),
                    false => &mut unknown,
                };
                asked.retain(|&r| {
                    let known = known.get(r).copied().flatten();
                    if known == Some(false) {
                        fail(r, None)
                    }
                    known.is_none()
                });
                let out = self.eval(test, &asked, Site::Quiet, cx);
                for (k, &r) in asked.iter().enumerate() {
                    let (passed, error) = (out.holds(k), self.reason(test, k));
                    if let Some(known) = known.get_mut(r) {
                        *known = Some(passed).filter(|_| error.is_none())
                    }
                    if !passed {
                        fail(r, error.and_then(|e| site.error(test, e.clone())))
                    }
                }
                self.data.recycle(out)
            }
            for (r, error) in faults {
                if matched[r] {
                    self.fail(r, error);
                    matched[r] = false
                }
            }
            // Random conditions after the match are not drawn.
            if traced && s.mode == Mode::Match && case.tests.iter().flatten().any(|e| e.draws()) {
                let passed = rows.iter().filter(|&&r| !matched[r]);
                passed.for_each(|&r| picks.fail(r, (i, 0)))
            }
            for (j, cell) in case.values.iter().enumerate().filter(|_| !policy) {
                let Some(cell) = cell.as_ref().filter(|e| e.literal().is_none()) else {
                    continue;
                };
                let wins = |&r: &usize| matched[r] && (s.gathers(j) || picks.hits(r).is_empty());
                let active: Vec<_> = rows.iter().copied().filter(wins).collect();
                if active.is_empty() {
                    continue;
                }
                let mut out = self.eval(cell, &active, Site::Quiet, cx);
                out.resolve_missing();
                out.detach();
                for (k, &r) in active.iter().enumerate() {
                    matched[r] = self.reason(cell, k).is_none()
                }
                cells[j].push((i, active, out))
            }
            let won = rows.iter().filter(|&&r| matched[r]);
            won.for_each(|&r| picks.hits[r].push(i))
        }
        cells
    }
    /// Publish a table once, every output in the same order for all rows.
    fn conclude(
        &mut self,
        s: &Switch,
        node: &Node,
        rows: &[usize],
        picks: &Picks,
        cells: Vec<Cells<'a>>,
    ) {
        let list = s.mode == Mode::Collect;
        let hits = |&r: &usize| (r, picks.hits(r));
        let records: Vec<_> = match list {
            true => (rows.iter().map(hits))
                .flat_map(|(r, hits)| hits.chunks(1).map(move |hit| (r, hit)))
                .collect(),
            false => {
                let blank = |&i: &usize| s.cases[i].values.iter().all(Option::is_none);
                let bare = |r: &usize| picks.hits(*r).first().is_none_or(blank);
                let bare: Vec<_> = rows.iter().copied().filter(bare).collect();
                if !bare.is_empty() {
                    self.write(node.value, &bare, |_, r| match picks.hits(r).is_empty() {
                        true => Cell::Null,
                        false => Cell::EmptyRecord,
                    })
                }
                let hits = rows.iter().map(hits);
                hits.filter(|(_, hits)| !hits.is_empty()).collect()
            }
        };
        let mut cells: Vec<_> = cells.into_iter().map(Some).collect();
        let mut column = |j: usize| {
            let cells = cells[j].take().expect("one column each");
            (j, self.column(s, j, &records, cells, Cell::Missing))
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
            return self.data.group(node.value, rows, &parents, build);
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
        mut cells: Cells<'a>,
        absent: Cell<'a>,
    ) -> Output<'a> {
        let mut out = self.data.buffer();
        let mut wins = Vec::with_capacity(rows.len());
        let mut ends = vec![0];
        let lists = s.outputs[j].collect;
        for &(r, hits) in rows {
            let mut won = s.winners(hits, j).map(|i| (r, Some(s.first(i, j))));
            if lists {
                wins.extend(won);
                ends.push(wins.len())
            } else {
                wins.push(won.next().unwrap_or((r, None)))
            }
        }
        let target = if lists { out.lists(&ends) } else { &mut out };
        match &mut cells[..] {
            [(case, rows, all)]
                if rows.len() == wins.len() && wins.iter().all(|w| w.1 == Some(*case)) =>
            {
                std::mem::swap(target, all)
            }
            _ => {
                let mut known = vec![None; s.cases.len()];
                for (k, (case, ..)) in cells.iter().enumerate() {
                    known[*case] = Some(Won::Computed(k, 0))
                }
                target.collect_typed(wins.len(), |k| {
                    let (r, Some(i)) = wins[k] else {
                        return absent.clone();
                    };
                    let literal = || {
                        let cell = s.cases[i].values[j].as_ref();
                        let literal = cell.and_then(|e| e.literal());
                        Won::Literal(literal.expect("literal").cell())
                    };
                    match known[i].get_or_insert_with(literal) {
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
        for (.., spare) in cells {
            self.data.recycle(spare)
        }
        out
    }
    /// Evaluate the cells that rows of a policy won, once what they need is
    /// known, and write them.
    pub(super) fn commit(
        &mut self,
        s: &Switch,
        rows: &[usize],
        site: Site,
        picks: &Picks,
        cx: &mut Context,
    ) {
        let noted = cx.options.trace && s.clash;
        let cell = |i: usize, j: usize| s.cases[i].values[j].as_ref().expect("cell");
        let mut cells: Vec<_> = s.outputs.iter().map(|_| Cells::new()).collect();
        let mut groups = std::collections::BTreeMap::<(usize, usize), Vec<usize>>::new();
        for &r in rows {
            for (i, j) in s.cells(picks.hits(r)) {
                if s.chained || cell(i, j).literal().is_none() {
                    groups.entry((s.first(i, j), j)).or_default().push(r)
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
            if !s.chained || s.gathers(j) {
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
            let written = |hits| s.chained && !s.gathers(j) && written(hits);
            let open: Vec<_> = (rows.iter())
                .map(|&r| (r, picks.hits(r)))
                .filter(|&(r, hits)| self.live(r) && !written(hits))
                .collect();
            if open.is_empty() {
                continue;
            }
            let active: Vec<_> = open.iter().map(|(r, _)| *r).collect();
            let cells = std::mem::take(&mut cells[j]);
            let out = self.column(s, j, &open, cells, Cell::Null);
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
