use super::matching::Pick;
use super::*;
use compiler::{Address, Classes, Hit, Subject};
use zen_expression::lane::rows::{ByRow, BySlot, Observe};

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
        if let Some(values) = reader.entries().filter(|v| v.len() <= reader.len()) {
            let mut known = vec![None; values.len()];
            return out.extend(rows.map(|r| {
                match reader.entry(r).and_then(|i| Some((i, known.get_mut(i)?))) {
                    Some((i, class)) => *class.get_or_insert_with(|| self.of(values, i)),
                    None => self.find(&Cell::Missing),
                }
            }));
        }
        match reader.view() {
            Some(view) => out.extend(rows.map(|r| match view.physical(r) {
                Some(row) => self.of(view.base(), row),
                None => self.find(&Cell::Missing),
            })),
            None => out.extend(rows.map(|r| self.find(&reader.at(r)))),
        }
    }
    fn of(&self, column: Column, row: usize) -> usize {
        match column {
            Column::I64(v) if row < v.len() => self.integer(v[row]),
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
        match address.subject {
            Subject::Slot { slot, root } => {
                let reader = self.data.reader(slot);
                (address.classes).classify(&reader, rows.iter().copied(), &mut found);
                let root = root.map(|s| self.data.reader(s));
                if let Some(root) = root.filter(|root| !root.scoped()) {
                    for (class, &r) in found.iter_mut().zip(rows) {
                        if !root.observe(r).is_record() {
                            *class = Classes::OPEN
                        }
                    }
                }
            }
            Subject::Input(j) => {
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
        cells: &mut [matching::Cells<'a>],
    ) -> Vec<Option<usize>> {
        let policy = matches!(site, Site::Policy(_));
        let traced = cx.options.trace && policy;
        let mut ready = vec![vec![false; self.data.len()]; s.inputs.len()];
        let plan = s.dispatch.as_deref().filter(|p| match policy {
            true => !traced || p.residual.iter().all(|set| *set == 0),
            false => !cx.options.trace || !p.lazy,
        });
        let Some(plan) = plan else {
            picks.resize_with(self.data.len(), Pick::default);
            self.evaluate_cases(s, rows, picks, site, cx, cells, None, &mut ready);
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
        let (verdicts, places) = plan.resolve(&found);
        cx.observe(|d| d.lookups += places.iter().filter(|&&i| verdicts.exact(i)).count());
        let hits: Vec<_> = places.iter().map(|&i| verdicts.hits[i]).collect();
        let picked = s.mode != Mode::First || cx.options.trace || hits.contains(&Hit::Undecided);
        if picked {
            picks.resize_with(self.data.len(), Pick::default)
        }
        let mut groups: Vec<Candidates> = vec![];
        let mut fallback = vec![];
        for (k, (&r, &i)) in rows.iter().zip(&places).enumerate().filter(|_| picked) {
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
            self.evaluate_cases(s, rows, picks, site, cx, cells, Some(groups), &mut ready)
        }
        if !fallback.is_empty() {
            self.evaluate_cases(s, &fallback, picks, site, cx, cells, None, &mut ready)
        }
        hits.into_iter().map(Hit::case).collect()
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
