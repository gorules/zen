use super::matching::Pick;
use super::*;
use std::collections::BTreeMap;

type Candidates = smallvec::SmallVec<[usize; 4]>;

impl compiler::Dispatch {
    fn candidates(&self, cell: Cell<'_>, first: bool) -> Option<Candidates> {
        let mut result = Candidates::new();
        let exact = self.keys.find(&cell)?;
        if first {
            if let Some(&i) = exact.first() {
                result.push(i)
            }
        } else {
            result.extend_from_slice(exact)
        }
        if !self.ranges.is_empty() {
            self.ranges.find(cell.number()?, first, &mut result);
            result.sort_unstable();
            if first {
                result.truncate(1)
            }
        }
        Some(result)
    }
}

impl<'a> Frame<'a> {
    pub(super) fn dispatch(
        &mut self,
        s: &Switch,
        rows: &[usize],
        picks: &mut [Pick],
        site: Site,
        cx: &mut Context,
        lists: &mut matching::Collections<'a>,
    ) {
        let trace = cx.options.trace && matches!(site, Site::Policy(_));
        let Some(plan) = s.dispatch.as_deref().filter(|p| !trace || p.traceable) else {
            return self.evaluate_cases(s, rows, picks, site, cx, lists, None);
        };
        let first = plan.direct.is_some() && !trace && s.mode != Mode::Routes;
        let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        let column = self.data.column(plan.source);
        let records = self.data.record_scope(plan.root);
        let mut dictionary = match column {
            Some(Column::Dictionary(_, values)) if values.len() <= rows.len() => {
                vec![None; values.len()]
            }
            _ => Vec::new(),
        };
        let mut exceptional = Vec::new();
        let mut regular = std::borrow::Cow::Borrowed(rows);
        // Classify before any Lane execution. Indices here are logical, even
        // when several positions refer to the same physical dictionary entry.
        for (pos, &r) in rows.iter().enumerate() {
            let owned;
            let found = if !records && !self.data.observe(plan.root, r).is_record() {
                None
            } else {
                match column {
                    Some(Column::I64(nums)) if plan.ranges.is_empty() && r < nums.len() => {
                        Some(plan.keys.integer(nums[r]))
                    }
                    Some(Column::Dictionary(ids, values))
                        if r < ids.len() && ids[r] < dictionary.len() =>
                    {
                        let entry = &mut dictionary[ids[r]];
                        entry
                            .get_or_insert_with(|| plan.candidates(values.at(ids[r]), first))
                            .as_deref()
                    }
                    _ => {
                        owned = plan.candidates(self.data.at(plan.source, r), first);
                        owned.as_deref()
                    }
                }
            };
            let Some(bucket) = found else {
                if exceptional.is_empty() {
                    regular = std::borrow::Cow::Owned(rows[..pos].to_vec())
                }
                exceptional.push(r);
                continue;
            };
            if !exceptional.is_empty() {
                regular.to_mut().push(r)
            }
            if trace {
                // All non-keyed tests here are unconditional. Emit the
                // complete logical condition vector, including later arms.
                let mut hits = bucket.iter().copied().peekable();
                for (i, case) in s.cases.iter().enumerate() {
                    let pass = !case.keyed || hits.next_if_eq(&i).is_some();
                    if !pass {
                        picks[r].failed.push((i, 0))
                    }
                    if s.mode == Mode::Match {
                        picks[r].conditions.push(pass)
                    }
                }
            }
            if plan.direct.is_some() {
                for &i in bucket.iter().chain(&plan.residual) {
                    if s.satisfied(&picks[r]) {
                        break;
                    }
                    picks[r].accept(s, i);
                }
            } else {
                for &i in bucket.iter().chain(&plan.residual) {
                    groups.entry(i).or_default().push(r)
                }
            }
        }
        cx.observe(|d| d.lookups += regular.len());
        if !regular.is_empty() {
            if cx.options.trace {
                if let Some(field) = plan.field {
                    self.write(field, &regular, |data, r| match data.at(plan.source, r) {
                        Cell::Missing => Cell::Null,
                        v => v,
                    });
                }
            }
            if plan.direct.is_none() {
                self.evaluate_cases(s, &regular, picks, site, cx, lists, Some(groups))
            } else if s.mode == Mode::First {
                self.direct_output(s, &regular, picks, site, None, cx);
            }
        }
        if !exceptional.is_empty() {
            self.evaluate_cases(s, &exceptional, picks, site, cx, lists, None)
        }
    }

    /// Only single-field first hits without output effects are admitted here.
    /// All other cases use the ordinary selection and publication paths.
    pub(super) fn direct_output(
        &mut self,
        s: &Switch,
        rows: &[usize],
        picks: &[Pick],
        site: Site,
        mut obs: Option<&mut [Observation]>,
        cx: &mut Context,
    ) {
        let field = &s.outputs[0];
        let empty = if matches!(site, Site::Policy(_)) {
            Cell::Null
        } else {
            Cell::Missing
        };
        let mut out = self.data.buffer();
        out.collect_numeric(rows.len(), |i| {
            let Some(&index) = picks[rows[i]].hits.first() else {
                return empty.clone();
            };
            let expr = s.cases[index].values[0].as_ref().expect("constant case");
            cx.code[expr.id.0]
                .as_ref()
                .expect("linked constant")
                .facts
                .literal
                .as_ref()
                .expect("literal case")
                .cell()
        });
        if let Some(events) = obs.as_deref_mut() {
            for (i, &r) in rows.iter().enumerate() {
                events[r]
                    .writes
                    .push((field.target.path.clone(), out.at(i).materialize()))
            }
        }
        self.scatter(field.target.slot, rows, out);
    }
}
