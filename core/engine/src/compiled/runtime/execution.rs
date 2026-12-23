use super::*;

impl<'a> Frame<'a> {
    pub(super) fn total(&self, e: &Expr, rows: &[usize], cx: &Context) -> bool {
        let (Ok(map), Ok(code)) = (&e.linked, &cx.code[e.id.0]) else {
            return false;
        };
        if code.facts.unconditional {
            return true;
        }
        if e.records.is_some() {
            return false;
        }
        if let Some(s) = code.facts.projection {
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
        code.facts.integer.is_some_and(|s| {
            let slot = map[s];
            matches!(self.data.column(slot),Some(Column::I64(v)) if v.len()>=self.data.len())
        })
    }

    // All expression execution, including unary predicates, passes here.
    pub(super) fn eval(
        &mut self,
        e: &Expr,
        rows: &[usize],
        site: Site,
        cx: &mut Context,
    ) -> Output<'a> {
        let mut out = self.data.buffer();
        if rows.is_empty() {
            out.clear();
            return out;
        }
        match &e.linked {
            Ok(map) => {
                let code = cx.code[e.id.0].as_ref().expect("linked code");
                let whole = Default::default();
                let records;
                let mut bound = code
                    .link(map, &self.data)
                    .with_context(cx.evaluation)
                    .with_origins(&self.origins);
                if let Some(bindings) = &e.records {
                    records = history::Records {
                        bindings,
                        data: &self.data,
                        history: cx.history,
                        whole: &whole,
                    };
                    bound = bound.with_records(&records)
                }
                if rows.len() != self.data.len() || !rows.iter().copied().eq(0..rows.len()) {
                    bound = bound.select(rows);
                }
                if cx.options.trace
                    && code.has_steps()
                    && matches!(site,Site::Node(n) if matches!(n.op,Op::Assign(_)))
                {
                    self.vm.run_with_steps(&bound, &mut out)
                } else {
                    self.vm.run(&bound, &mut out)
                }
                cx.observe(|d| {
                    d.histories += whole.get();
                    d.submissions.push(Submission {
                        execution: self.vm.diagnostics().expect("enabled diagnostics"),
                        id: e.id,
                        width: rows.len(),
                    })
                });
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
    pub(super) fn assign(&mut self, op: &Assign, rows: &[usize], site: Site, cx: &mut Context) {
        let traced = cx.options.trace;
        let record = match site {
            Site::Node(n) if op.overlapping => Some(n.value),
            _ => None,
        };
        if let Some(slot) = record {
            self.write(slot, rows, |_, _| Variable::empty_object().into())
        }
        for (list, rows, _) in op.span.batches(op, rows) {
            let mut active = std::borrow::Cow::Borrowed(rows);
            if self.failed > 0 {
                active.to_mut().retain(|&r| self.live(r))
            }
            for a in list {
                if active.is_empty() {
                    break;
                }
                let before = self.failed;
                let mut out = self.eval(&a.source, &active, site, cx);
                out.resolve_missing();
                // The expression result may be patched by a later assignment
                // or passed to a mutable consumer. Do not mutate a scoped alias.
                if record.is_some() || a.source.reads_context && matches!(site, Site::Node(_)) {
                    out.detach(record.is_some() || cx.mutable)
                }
                let stepped = |p: &lane::Program| p.has_steps();
                let stepped = traced && cx.code[a.source.id.0].as_ref().is_ok_and(stepped);
                let position = || op.iter().position(|other| std::ptr::eq(other, a));
                let noted = traced && op.clash;
                if stepped || noted || record.is_some() {
                    for (i, &r) in active.iter().enumerate() {
                        if !self.live(r) {
                            continue;
                        }
                        if stepped {
                            let steps = self.vm.take_steps(i);
                            if !steps.is_empty() {
                                self.notes
                                    .push(r, Note::Steps(a.target.path.clone(), steps))
                            }
                        }
                        if !noted && record.is_none() {
                            continue;
                        }
                        let value = out.at(i).materialize();
                        if noted {
                            let k = position().expect("assignment");
                            self.notes.push(r, Note::Value(k, value.clone()))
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
                    self.scatter(a.target.slot, &active, out)
                } else {
                    self.data.recycle(out)
                }
                if self.failed != before {
                    if traced {
                        let k = position().expect("assignment");
                        for &r in active.iter().filter(|&&r| self.errors[r].is_some()) {
                            self.notes.push(r, Note::Stopped(k))
                        }
                    }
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
        picks: &mut Vec<Pick>,
        cx: &mut Context,
    ) {
        if cx.options.trace {
            picks.resize_with(self.data.len(), Pick::default)
        }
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
                if let Some(pick) = picks.get_mut(r) {
                    pick.conditions.push(flag)
                }
            }
            self.data.recycle(out);
            active.retain(|&r| self.live(r));
        }
        let mut out = self.data.buffer();
        let dst = out.booleans();
        for i in 0..rows.len() {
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
        }
        self.scatter(target.slot, rows, out);
    }
}
