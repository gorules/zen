use super::{
    history, lane, Assign, Block, Cell, Condition, Context, Cow, EvaluationError, Expr, Frame,
    Kinds, Note, Op, Output, Picks, Site, Submission, Target, Variable,
};
use zen_expression::lane::rows::ByRow;

impl<'a> Frame<'a> {
    // All expression execution, including unary predicates, passes here.
    pub(super) fn eval(
        &mut self,
        e: &Expr,
        rows: &[usize],
        site: Site,
        cx: &mut Context,
    ) -> Box<Output<'a>> {
        let mut out = self.data.buffer();
        if rows.is_empty() {
            out.clear();
            return out;
        }
        match &e.program {
            Ok(code) => {
                let whole = Default::default();
                let records;
                let mut bound = code
                    .link(&self.data)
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
        let mut results = vec![];
        let record = match site {
            Site::Node(n) if self.data.layout().references => {
                if op.iter().any(|a| a.source.stores()) {
                    results.resize_with(rows.len(), || Variable::from_object(Default::default()))
                }
                self.write(n.value, rows, |_, _| Cell::EmptyRecord);
                None
            }
            Site::Node(n) if op.reopens => Some(n.value),
            _ => None,
        };
        if let Some(slot) = record {
            self.write(slot, rows, |_, _| Cell::EmptyRecord)
        }
        let mut active = self.lively(Cow::Borrowed(rows));
        for a in op.iter() {
            if active.is_empty() {
                break;
            }
            let before = self.failed;
            let mut out = self.eval(&a.source, &active, site, cx);
            out.resolve_missing();
            if matches!(site, Site::Node(_)) && self.data.layout().references {
                if a.source.source.contains('$') {
                    self.detach(&active, &mut out)
                }
                for (i, _) in active.iter().enumerate().filter(|(_, &r)| !self.live(r)) {
                    out.replace(i, Cell::Missing)
                }
            }
            if !results.is_empty() {
                for (i, r) in active.iter().enumerate().filter(|(_, &r)| self.live(r)) {
                    let at = rows.binary_search(r).expect("a row of the node");
                    results[at].dot_insert(&a.target.path, out.at(i).into());
                }
            }
            let stepped = |p: &&lane::Program| traced && p.has_steps();
            let stepped = a.source.program.as_ref().ok().filter(stepped);
            let position = || op.iter().position(|other| std::ptr::eq(other, a));
            let noted = traced && op.clash;
            if stepped.is_some() || noted {
                for (i, &r) in active.iter().enumerate() {
                    if !self.live(r) {
                        continue;
                    }
                    if let Some(program) = stepped {
                        let steps = self.vm.steps(program, i);
                        if !steps.is_empty() {
                            self.notes
                                .push(r, Note::Steps(a.target.path.clone(), steps))
                        }
                    }
                    if noted {
                        let k = position().expect("assignment");
                        self.notes.push(r, Note::Value(k, out.at(i).into()))
                    }
                }
            }
            match record {
                Some(slot) => {
                    self.changed(slot);
                    self.data
                        .update(slot, &active, |i, record| match self.errors[active[i]] {
                            Some(_) => record,
                            None => Target::insert(record.into(), &a.target.path, out.at(i).into())
                                .into(),
                        });
                    self.data.recycle(out)
                }
                None => self.scatter(a.target.slot, &active, out),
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
        if let (Site::Node(n), false) = (site, results.is_empty()) {
            let mut results = results.into_iter().map(Cell::from);
            self.write(n.value, rows, |_, _| results.next().unwrap_or_default())
        }
    }
    /// Copy the records, as a node does with what an expression with a `$`
    /// gives and a table with its cells.
    pub(super) fn detach(&mut self, rows: &[usize], out: &mut Output<'a>) {
        for (i, &r) in rows.iter().enumerate() {
            if !out.at(i).kind().has(Kinds::NESTED) {
                continue;
            }
            let own = out.at(i).materialize().separate();
            if own.is_none() {
                self.fail(r, EvaluationError::DepthLimitExceeded)
            }
            out.replace(i, own.map_or(Cell::Missing, Cell::from))
        }
    }
    pub(super) fn assertion(
        &mut self,
        b: &Block,
        target: &Target,
        conditions: &[Condition],
        rows: &[usize],
        picks: &mut Picks,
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
        for (at, c) in conditions.iter().enumerate() {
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
                let flag = out.holds(i);
                let pos = rows.binary_search(&r).expect("active row");
                groups[d][pos].push(flag);
                groups[d][pos].and = c.and;
                if cx.options.trace && !flag {
                    picks.fail(r, (at, 0))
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
