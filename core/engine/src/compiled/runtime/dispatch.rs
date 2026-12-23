use super::matching::Pick;
use super::*;
use compiler::{Address, Classes, Hit, Source};

#[derive(Default)]
pub(super) struct Candidates {
    pub rows: Vec<usize>,
    pub open: Vec<usize>,
}

impl Classes {
    fn classify(
        &self,
        reader: &lane::Reader,
        rows: impl Iterator<Item = usize>,
        out: &mut Vec<usize>,
    ) {
        match reader.direct() {
            Some(Column::Dictionary(ids, values)) if values.len() <= ids.len() => {
                let mut known = vec![None; values.len()];
                out.extend(rows.map(|r| {
                    let find = |i: usize| self.find(&values.at(i));
                    match ids.get(r).and_then(|&i| Some((i, known.get_mut(i)?))) {
                        Some((i, class)) => *class.get_or_insert_with(|| find(i)),
                        None => self.find(&reader.at(r)),
                    }
                }))
            }
            Some(column) => out.extend(rows.map(|r| self.of(column, r))),
            None => out.extend(rows.map(|r| self.find(&reader.at(r)))),
        }
    }
    fn of(&self, column: Column, row: usize) -> usize {
        match column {
            Column::I64(v) if row < v.len() => self.integer(v[row]),
            Column::Refs(v) if row < v.len() => self.find(&v[row]),
            Column::Utf8(ends, data) if row + 1 < ends.len() => {
                match data.get(ends[row]..ends[row + 1]) {
                    Some(text) => self.text(text),
                    None => self.find(&Cell::Missing),
                }
            }
            Column::Present(v, present) if present.get(row) == Some(&true) => self.of(*v, row),
            _ => self.find(&column.at(row)),
        }
    }
}

impl<'a> Frame<'a> {
    fn classes(
        &mut self,
        s: &Switch,
        address: &Address,
        rows: &[usize],
        ready: &mut [Vec<bool>],
        cx: &mut Context,
    ) -> Vec<usize> {
        let mut found = Vec::with_capacity(rows.len());
        match address.source {
            Source::Slot { slot, root } => {
                let reader = self.data.reader(slot);
                (address.classes).classify(&reader, rows.iter().copied(), &mut found);
                let root = self.data.reader(root);
                if !root.scoped() {
                    for (class, &r) in found.iter_mut().zip(rows) {
                        if !root.observe(r).is_record() {
                            *class = Classes::OPEN
                        }
                    }
                }
            }
            Source::Input(j) => {
                let input = &s.inputs[j];
                let source = input.source.as_ref().expect("field");
                let mut out = self.eval(source, rows, Site::Quiet, cx);
                out.resolve_missing();
                (address.classes).classify(&(&out).into(), 0..rows.len(), &mut found);
                for &k in self.vm.failed_rows() {
                    found[k] = Classes::OPEN
                }
                for (class, &r) in found.iter().zip(rows) {
                    ready[j][r] = *class != Classes::OPEN
                }
                self.scatter(input.slot, rows, out);
            }
        }
        found
    }

    pub(super) fn dispatch(
        &mut self,
        s: &Switch,
        rows: &[usize],
        picks: &mut Vec<Pick>,
        site: Site,
        cx: &mut Context,
        lists: &mut matching::Collections<'a>,
    ) -> Vec<Hit> {
        let policy = matches!(site, Site::Policy(_));
        let traced = cx.options.trace && policy;
        let mut ready = vec![vec![false; self.data.len()]; s.inputs.len()];
        let plan = s.dispatch.as_deref().filter(|p| match policy {
            true => !traced || p.residual.iter().all(|set| *set == 0),
            false => !cx.options.trace || !p.lazy,
        });
        let Some(plan) = plan else {
            picks.resize_with(self.data.len(), Pick::default);
            self.evaluate_cases(s, rows, picks, site, cx, lists, None, &mut ready);
            return vec![];
        };
        if cx.options.trace {
            for input in &s.inputs {
                if let Some(slot) = input.traced().and_then(Expr::projection) {
                    self.write(input.slot, rows, |data, r| match data.at(slot, r) {
                        Cell::Missing => Cell::Null,
                        v => v,
                    })
                }
            }
        }
        let found: Vec<_> = (plan.addresses.iter())
            .map(|address| self.classes(s, address, rows, &mut ready, cx))
            .collect();
        let (verdicts, cells) = plan.resolve(&found);
        cx.observe(|d| d.lookups += cells.iter().filter(|&&i| verdicts.exact(i)).count());
        let hits: Vec<_> = cells.iter().map(|&i| verdicts.hits[i]).collect();
        let picked = s.mode != Mode::First || cx.options.trace || hits.contains(&Hit::Undecided);
        if picked {
            picks.resize_with(self.data.len(), Pick::default)
        }
        let mut groups: Vec<Candidates> = vec![];
        let mut fallback = vec![];
        for (k, (&r, &i)) in rows.iter().zip(&cells).enumerate().filter(|_| picked) {
            if traced {
                if !verdicts.exact(i) {
                    fallback.push(r);
                    continue;
                }
                let mut failed = vec![];
                for (address, classes) in plan.addresses.iter().zip(&found) {
                    for (w, (pass, _)) in address.sets(classes[k]).enumerate() {
                        let cases = Bits(!pass).map(|bit| w * 64 + bit);
                        let cases = cases.take_while(|case| *case < s.cases.len());
                        failed.extend(cases.map(|case| (case, address.column)))
                    }
                }
                failed.sort_unstable();
                failed.dedup();
                if s.mode == Mode::Match {
                    let failed = |i| failed.iter().any(|&(case, _)| case == i);
                    picks[r].conditions = (0..s.cases.len()).map(|i| !failed(i)).collect()
                }
                picks[r].failed = failed
            }
            match hits[k] {
                Hit::Miss => {}
                Hit::Case(case) => picks[r].accept(s, case),
                Hit::Undecided => {
                    let mut direct = true;
                    let words = verdicts.words(i).iter().zip(&plan.residual).enumerate();
                    let live = words.flat_map(|(w, (&(live, open), residual))| {
                        Bits(live).map(move |bit| (w * 64 + bit, (open | residual) >> bit & 1 == 0))
                    });
                    for (case, sure) in live {
                        let last = sure && plan.settled[case];
                        if direct && last {
                            picks[r].accept(s, case);
                            if s.satisfied(&picks[r]) {
                                break;
                            }
                            continue;
                        }
                        direct = false;
                        if groups.is_empty() {
                            groups.resize_with(s.cases.len(), Candidates::default)
                        }
                        groups[case].rows.push(r);
                        if !sure {
                            groups[case].open.push(r)
                        }
                        if last && plan.single {
                            break;
                        }
                    }
                }
            }
        }
        if !groups.is_empty() {
            self.evaluate_cases(s, rows, picks, site, cx, lists, Some(groups), &mut ready)
        }
        if !fallback.is_empty() {
            self.evaluate_cases(s, &fallback, picks, site, cx, lists, None, &mut ready)
        }
        let (Site::Node(node), Mode::First) = (site, s.mode) else {
            return hits;
        };
        for j in 0..s.outputs.len() {
            self.constants(s, j, rows, |k| hits[k].case(), None, cx)
        }
        let bare = |hit: Hit| match hit {
            Hit::Miss if !picked => Some(Cell::Null),
            Hit::Case(i) if s.cases[i].values.iter().all(Option::is_none) => {
                Some(Cell::EmptyRecord)
            }
            _ => None,
        };
        let chosen = rows.iter().zip(&hits);
        let (chosen, mut values): (Vec<_>, Vec<_>) = chosen
            .filter_map(|(&r, &hit)| Some((r, bare(hit)?)))
            .unzip();
        if !chosen.is_empty() {
            let mut out = self.data.buffer();
            out.values().append(&mut values);
            self.scatter(node.value, &chosen, out)
        }
        hits
    }

    pub(super) fn constants(
        &mut self,
        s: &Switch,
        j: usize,
        rows: &[usize],
        case: impl Fn(usize) -> Option<usize>,
        absent: Option<Cell<'a>>,
        cx: &Context,
    ) {
        let mut known = vec![None; s.cases.len()];
        let mut value = |k: usize| {
            let i = case(k)?;
            let e = s.cases[i].values[j].as_ref()?;
            Some(Cell::clone(known[i].get_or_insert_with(|| {
                e.literal(cx.code).expect("constant").cell()
            })))
        };
        let slot = s.outputs[j].target.slot;
        let mut out = self.data.buffer();
        let covered = |k: &usize| case(*k).is_some_and(|i| s.cases[i].values[j].is_some());
        if absent.is_some() || (0..rows.len()).all(|k| covered(&k)) {
            out.collect_typed(rows.len(), |k| {
                value(k).or_else(|| absent.clone()).unwrap_or_default()
            });
            return self.scatter(slot, rows, out);
        }
        let active: Vec<_> = (0..rows.len()).filter(covered).collect();
        if !active.is_empty() {
            out.collect_typed(active.len(), |k| value(active[k]).unwrap_or_default());
            let rows: Vec<_> = active.iter().map(|&k| rows[k]).collect();
            self.scatter(slot, &rows, out)
        }
    }
}

struct Bits(u64);
impl Iterator for Bits {
    type Item = usize;
    fn next(&mut self) -> Option<usize> {
        let bit = self.0.trailing_zeros() as usize;
        self.0 &= self.0.checked_sub(1)?;
        Some(bit)
    }
}
