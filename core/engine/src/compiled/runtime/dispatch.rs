use super::matching::Pick;
use super::*;
use compiler::{Address, Classes, Source};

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
            Some(Column::I64(v)) => out.extend(rows.map(|r| match v.get(r) {
                Some(&n) => self.integer(n),
                None => self.find(&Cell::Missing),
            })),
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
            _ => out.extend(rows.map(|r| self.find(&reader.at(r)))),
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
                if !self.data.record_scope(root) {
                    let root = self.data.reader(root);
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
        picks: &mut [Pick],
        site: Site,
        cx: &mut Context,
        lists: &mut matching::Collections<'a>,
    ) {
        let policy = matches!(site, Site::Policy(_));
        let traced = cx.options.trace && policy;
        let mut ready = vec![vec![false; self.data.len()]; s.inputs.len()];
        let plan = s.dispatch.as_deref().filter(|p| match policy {
            true => !traced || p.residual.iter().all(|set| *set == 0),
            false => !cx.options.trace || !p.lazy,
        });
        let Some(plan) = plan else {
            return self.evaluate_cases(s, rows, picks, site, cx, lists, None, &mut ready);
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
        let width = plan.width;
        let mut live = vec![!0u64; rows.len() * width];
        let mut open = vec![0u64; rows.len() * width];
        let mut missed: Vec<Vec<(usize, usize)>> = vec![];
        if traced {
            missed.resize_with(rows.len(), Vec::new)
        }
        for address in &plan.addresses {
            let found = self.classes(s, address, rows, &mut ready, cx);
            for (k, class) in found.into_iter().enumerate() {
                for (w, (pass, unknown)) in address.sets(class).enumerate() {
                    let i = k * width + w;
                    live[i] &= pass | unknown | open[i];
                    open[i] |= unknown;
                    if traced {
                        let cases = Bits(!pass).filter(|bit| w * 64 + bit < s.cases.len());
                        missed[k].extend(cases.map(|bit| (w * 64 + bit, address.column)))
                    }
                }
            }
        }
        let mut groups: Vec<Candidates> = vec![];
        let mut fallback = vec![];
        let graph = matches!(s.mode, Mode::First | Mode::Collect);
        let mut settled = vec![];
        let mut lookups = 0;
        for (k, &r) in rows.iter().enumerate() {
            let words = k * width..(k + 1) * width;
            let exact = open[words.clone()].iter().all(|set| *set == 0);
            lookups += usize::from(exact);
            if traced {
                if !exact {
                    fallback.push(r);
                    continue;
                }
                let mut failed = std::mem::take(&mut missed[k]);
                failed.sort_unstable();
                failed.dedup();
                if s.mode == Mode::Match {
                    let failed = |i| failed.iter().any(|&(case, _)| case == i);
                    picks[r].conditions = (0..s.cases.len()).map(|i| !failed(i)).collect()
                }
                picks[r].failed = failed
            }
            let mut direct = true;
            let hits = words
                .enumerate()
                .flat_map(|(w, i)| Bits(live[i]).map(move |b| (w, i, b)));
            for (w, i, bit) in hits {
                let case = w * 64 + bit;
                if case >= s.cases.len() {
                    break;
                }
                let sure = (open[i] | plan.residual[w]) >> bit & 1 == 0;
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
                if last && matches!(s.mode, Mode::First | Mode::Route | Mode::Match) {
                    break;
                }
            }
            if direct && graph && !picks[r].hits.is_empty() {
                settled.push(r)
            }
        }
        cx.observe(|d| d.lookups += lookups);
        if !groups.is_empty() {
            self.evaluate_cases(s, rows, picks, site, cx, lists, Some(groups), &mut ready)
        }
        if !fallback.is_empty() {
            self.evaluate_cases(s, &fallback, picks, site, cx, lists, None, &mut ready)
        }
        if let (false, Site::Node(node)) = (settled.is_empty(), site) {
            for (j, field) in s.outputs.iter().enumerate() {
                self.constants(
                    s,
                    field,
                    &settled,
                    |r| Some((picks[r].hits[0], j)),
                    None,
                    cx,
                )
            }
            settled.retain(|&r| s.cases[picks[r].hits[0]].values.iter().all(Option::is_none));
            if !settled.is_empty() {
                self.write(node.value, &settled, |_, _| Cell::EmptyRecord)
            }
        }
    }

    pub(super) fn constants(
        &mut self,
        s: &Switch,
        field: &Field,
        rows: &[usize],
        cell: impl Fn(usize) -> Option<(usize, usize)>,
        absent: Option<Cell<'a>>,
        cx: &Context,
    ) {
        let mut known = vec![None; s.cases.len()];
        let mut value = |r: usize| {
            let (i, j) = cell(r)?;
            let e = s.cases[i].values[j].as_ref()?;
            Some(Cell::clone(known[i].get_or_insert_with(|| {
                e.literal(cx.code).expect("constant").cell()
            })))
        };
        let mut active = std::borrow::Cow::Borrowed(rows);
        if absent.is_none() {
            let covered = |r: &usize| cell(*r).is_some_and(|(i, j)| s.cases[i].values[j].is_some());
            if !rows.iter().all(covered) {
                active.to_mut().retain(covered)
            }
        }
        if active.is_empty() {
            return;
        }
        let mut out = self.data.buffer();
        out.collect_typed(active.len(), |k| {
            value(active[k])
                .or_else(|| absent.clone())
                .unwrap_or_default()
        });
        self.scatter(field.target.slot, &active, out)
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
