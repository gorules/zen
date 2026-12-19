//! The only expression call convention in the runtime. The columns own
//! their buffers through the end of the Lane call, including list children.
use super::scratch::{Bound, Outs, Scopes};
use super::*;
use crate::compiled::census::Census;
use crate::compiled::leaf::{Bits, Leaf};
use smallvec::SmallVec;
use zen_expression::context::EvaluationContext;
use zen_expression::lane::{Binding, Column, Columns, Dictionary, LaneRunner, Values};
use zen_expression::Scope;

pub(crate) struct Kernel<'k, 'a> {
    bound: Option<(&'k registers::Layout, registers::File<'a>)>,
    pub context: &'k EvaluationContext,
    pub runner: &'k mut LaneRunner,
    pub failures: &'k mut [Option<Failure>],
    pub trace: bool,
    pub enhanced: bool,
}

impl<'k, 'a> Kernel<'k, 'a> {
    pub fn new(
        context: &'k EvaluationContext,
        runner: &'k mut LaneRunner,
        failures: &'k mut [Option<Failure>],
        trace: bool,
        enhanced: bool,
    ) -> Self {
        Self {
            bound: None,
            context,
            runner,
            failures,
            trace,
            enhanced,
        }
    }

    pub(super) fn bind(&mut self, step: &'k Step, data: &Data<'a>) {
        self.bound = step
            .inputs
            .as_deref()
            .map(|layout| (layout, layout.bind(data)));
    }

    pub(super) fn refresh(&mut self, data: &Data<'a>) {
        if let Some((layout, file)) = &mut self.bound {
            *file = layout.bind(data);
        }
    }

    pub(super) fn reference(&mut self, value: &Leaf<'a>) {
        if let Some((layout, file)) = &mut self.bound {
            layout.reference(file, value);
        }
    }

    pub fn fail(&mut self, row: usize, stage: usize, err: IsolateError) {
        self.failures[row]
            .get_or_insert_with(|| Failure::new(stage, Reason::Evaluation(Rc::new(err))));
    }

    pub fn eval(
        &mut self,
        program: &LaneProgram,
        input: &Data<'a>,
        selection: Option<&[usize]>,
        stage: usize,
        suppress: bool,
    ) -> Vec<Leaf<'a>> {
        // A bare name on a non-object can fault, while a path on the
        // same value can simply be missing. Let Lane decide on the active
        // masks. Choose the binding before executing either set of rows.
        let p = program.program();
        if selection.map_or(input.rows, <[usize]>::len) == 0 {
            return (0..p.output_count().max(1))
                .map(|_| Leaf::nulls(0))
                .collect();
        }
        if let Some(root) = input
            .root()
            .filter(|_| p.sites != 0 && !p.writes_env && !p.shared_writes)
        {
            let rows = selection.map_or(input.rows, <[usize]>::len);
            let index = |i| selection.map_or(i, |s| s[i]);
            let irregular = |i| !matches!(root.get(index(i)), Variable::Object(_) | Variable::Null);
            if let Some(first) = (0..rows).find(|&i| irregular(i)) {
                let mut scoped = Vec::new();
                let mut bound = Vec::new();
                let map: Rc<[(usize, usize)]> = (0..rows)
                    .map(|i| {
                        if i == first || i > first && irregular(i) {
                            scoped.push(index(i));
                            (1, scoped.len() - 1)
                        } else {
                            bound.push(index(i));
                            (0, bound.len() - 1)
                        }
                    })
                    .collect();
                if bound.is_empty() {
                    return self.bind_eval(program, input, selection, stage, suppress, true);
                }
                let typed = self.bind_eval(program, input, Some(&bound), stage, suppress, false);
                let other = self.bind_eval(program, input, Some(&scoped), stage, suppress, true);
                return typed
                    .into_iter()
                    .zip(other)
                    .map(|(a, b)| Leaf::stitched(vec![a, b], map.clone()))
                    .collect();
            }
        }
        if let Some((layout, mut file)) = self.bound.take() {
            if let Some(args) = layout.arguments(program, &mut file, input) {
                let result = args.evaluate(self, program, &file, selection, stage, suppress);
                Census::movement(
                    "register operand",
                    selection.map_or(input.rows, <[usize]>::len),
                    0,
                );
                #[cfg(test)]
                inspect::column(inspect::ColumnEvent::Operand {
                    reads: args.columns.iter().map(|(_, r)| *r).collect(),
                    rows: selection.map_or(input.rows, <[usize]>::len),
                });
                self.bound = Some((layout, file));
                return result;
            }
            self.bound = Some((layout, file));
        }
        let result = self.bind_eval(program, input, selection, stage, suppress, false);
        if p.shared_writes {
            self.refresh(input);
        }
        result
    }

    pub(super) fn bind_eval(
        &mut self,
        program: &LaneProgram,
        input: &Data<'a>,
        selection: Option<&[usize]>,
        stage: usize,
        suppress: bool,
        dynamic: bool,
    ) -> Vec<Leaf<'a>> {
        let p = program.program();
        let count = selection.map_or(input.rows, <[usize]>::len);
        if count == 0 {
            return (0..p.output_count().max(1))
                .map(|_| Leaf::nulls(0))
                .collect();
        }
        let mut leaves = SmallVec::<[(&str, Leaf<'a>); 4]>::new();
        let mut sites = SmallVec::<[Binding; 8]>::with_capacity(p.sites as usize);
        for site in p.read_sites() {
            let Some(key) = site else {
                sites.push(Binding::Row);
                continue;
            };
            // Mutable scope reads observe writes that precede this load.
            if dynamic || p.writes_env || p.shared_writes {
                sites.push(Binding::Row);
                continue;
            }
            let id = leaves
                .iter()
                .position(|(k, _)| *k == key)
                .unwrap_or_else(|| {
                    leaves.push((key, input.read(key)));
                    leaves.len() - 1
                });
            sites.push(Binding::Column(id));
        }
        let scopes = if dynamic || p.needs_rows(&sites) || p.shared_writes || p.writes_env {
            let mut scopes = vec![Scope::default(); input.rows];
            let bind = |i: usize| {
                if let Some(base) = input.root() {
                    let mut scope = Scope::new(base.get(i));
                    for (key, field) in &input.fields {
                        if !key.is_empty() && field.present_at(i) {
                            scope.set_local(key.as_ref().into(), field.get(i));
                        }
                    }
                    scope
                } else {
                    Scope::new(input.row(i))
                }
            };
            if let Some(selected) = selection {
                for &i in selected {
                    scopes[i] = bind(i);
                }
            } else {
                for (i, scope) in scopes.iter_mut().enumerate() {
                    *scope = bind(i);
                }
            }
            Census::movement("scope materialization", count, 0);
            Scopes::Owned(scopes)
        } else {
            Bound::blank(input.rows)
        };
        self.evaluate(
            program, &leaves, &sites, None, &scopes, selection, stage, suppress,
        )
    }

    // A length-only operand needs parent validity and segment boundaries.
    // Check every site, including uses in the same multi-output program.
    // Ordinary Len and guarded Len both execute in Lane's list reducer.
    fn lengths(program: &LaneProgram, sites: &[Binding], index: usize) -> bool {
        use zen_expression::functions::{FunctionKind, InternalFunction};
        use zen_expression::lane::Op;
        let mut used = false;
        for (site, binding) in sites.iter().enumerate() {
            if *binding != Binding::Column(index) {
                continue;
            }
            if !program.program().steps.iter().any(|s| {
                matches!(
                    &s.op,
                    Op::LoadCall(call) if call.site as usize == site
                        && matches!(call.kind, FunctionKind::Internal(InternalFunction::Len))
                )
            }) {
                return false;
            }
            used = true;
        }
        used
    }

    // Dynamic scopes and statically allocated registers meet at the same
    // Lane entry. No scope, name lookup or site assignment in the latter.
    pub(super) fn evaluate(
        &mut self,
        program: &LaneProgram,
        leaves: &[(&str, Leaf<'a>)],
        sites: &[Binding],
        hints: Option<&[Binding]>,
        scopes: &Scopes,
        selection: Option<&[usize]>,
        stage: usize,
        suppress: bool,
    ) -> Vec<Leaf<'a>> {
        let rows = scopes.slice().len();
        let count = selection.map_or(rows, <[usize]>::len);
        // Only list operands need a borrowed record layout and an item
        // column. Scalar-only programs allocate none of these buffers.
        let lengths: SmallVec<[_; 2]> = leaves
            .iter()
            .enumerate()
            .filter_map(|(i, (_, leaf))| {
                let (offsets, valid) = match leaf {
                    Leaf::Records(r) => (r.offsets(), r.validity()),
                    Leaf::List(l) => (l.offsets.as_ref(), l.valid.as_ref()),
                    _ => return None,
                };
                if !Self::lengths(program, sites, i) {
                    return None;
                }
                let child = Column::new(Values::Struct {
                    fields: &[],
                    len: *offsets.last()? as usize,
                });
                Some((i, offsets, valid, child))
            })
            .collect();
        let records: Vec<_> = leaves
            .iter()
            .enumerate()
            .filter(|(i, _)| !lengths.iter().any(|(slot, ..)| slot == i))
            .filter_map(|(i, (_, leaf))| Some((i, leaf.records().filter(|r| r.viewable())?)))
            .collect();
        let domains: Vec<_> = records.iter().map(|(_, r)| r.domain()).collect();
        let items: Vec<_> = domains.iter().map(|d| d.item()).collect();
        let mut columns = Columns::with_capacity(rows, leaves.len());
        let mut next = 0;
        for (i, (key, leaf)) in leaves.iter().enumerate() {
            let col = if let Some((_, offsets, valid, child)) =
                lengths.iter().find(|(slot, ..)| *slot == i)
            {
                Census::domain("list length view", count, 0);
                Column::with_validity(
                    Values::List {
                        offsets,
                        child: Dictionary::Column(child),
                    },
                    valid,
                    0,
                )
            } else if records.get(next).is_some_and(|(index, _)| *index == i) {
                let column = domains[next].list(&items[next]);
                next += 1;
                column
            } else {
                leaf.lane_column()
            };
            columns = columns.column(key, col);
        }
        let special = if count > 1 && !leaves.is_empty() {
            Bound::specialized_over(&columns, program, hints)
        } else {
            None
        };
        let code = special.as_deref().unwrap_or(program);
        Census::movement("program vector", count, 0);
        if Census::on() {
            for step in &code.program().steps {
                if let zen_expression::lane::Op::Fold(fold) = &step.op {
                    if let Some(Binding::Column(index)) = sites.get(fold.site as usize) {
                        if columns
                            .get(*index)
                            .is_some_and(|(_, col)| col.items().is_some())
                        {
                            Census::movement("bound segmented fold", count, 0);
                        }
                    }
                }
            }
        }
        let mut outs = Outs::take();
        let failures = &mut *self.failures;
        self.runner.evaluate_sites(
            code,
            self.context,
            scopes.slice(),
            &columns,
            sites,
            selection,
            &mut outs,
            |local, at, error| {
                let row = selection.map_or(local, |s| s[local]);
                if !suppress && failures[row].is_none() {
                    let err = IsolateError::VMError { source: error.vm() };
                    failures[row] = Some(Failure::new(
                        stage.saturating_add(at),
                        Reason::Evaluation(Rc::new(err)),
                    ));
                }
            },
        );
        outs.iter_mut().map(Leaf::output).collect()
    }

    pub(super) fn choose(
        &mut self,
        choice: &Choice,
        input: &Data<'a>,
    ) -> (Vec<Vec<usize>>, Vec<Vec<u8>>) {
        let mut hits = vec![Vec::new(); input.rows];
        let active = (0..input.rows)
            .filter(|&i| self.failures[i].is_none())
            .collect();
        let passes = self.route(
            choice,
            input.rows,
            active,
            |kernel, program, rows, arm, suppress| {
                kernel.eval(program, input, Some(rows), arm, suppress)
            },
            |row, arm| hits[row].push(arm),
        );
        (hits, passes)
    }

    // The register schedule writes directly to edge masks. Observed and
    // value-producing choices record the same decisions in row coordinates.
    pub(super) fn route(
        &mut self,
        choice: &Choice,
        rows: usize,
        mut active: Vec<usize>,
        mut evaluate: impl FnMut(&mut Self, &LaneProgram, &[usize], usize, bool) -> Vec<Leaf<'a>>,
        mut hit: impl FnMut(usize, usize),
    ) -> Vec<Vec<u8>> {
        let mut passes = if self.enhanced {
            vec![vec![0; choice.tests.len()]; rows]
        } else {
            Vec::new()
        };
        let mut seen = if self.enhanced {
            vec![false; rows]
        } else {
            vec![]
        };

        for (arm, test) in choice.tests.iter().enumerate() {
            // Extra diagnostics can read only untouched rows of a pure
            // predicate. An unreachable failure cannot change the choice.
            if self.enhanced && choice.first {
                let skipped: Vec<_> = (0..rows)
                    .filter(|&r| seen[r] && self.failures[r].is_none())
                    .collect();
                match test {
                    Test::Always => {
                        for &r in &skipped {
                            passes[r][arm] = 1;
                        }
                    }
                    Test::Expr(program)
                        if !skipped.is_empty() && {
                            let p = program.program();
                            !p.shared_writes && !p.writes_env && !p.draws && p.stable()
                        } =>
                    {
                        let vals = evaluate(self, program, &skipped, arm, true).remove(0);
                        for (j, &r) in skipped.iter().enumerate() {
                            passes[r][arm] = vals.truthy(j) as u8;
                        }
                    }
                    _ => {}
                }
            }
            if active.is_empty() {
                if self.enhanced {
                    continue;
                }
                break;
            }
            let result = match test {
                Test::Always => None,
                Test::Invalid(message) => {
                    if !choice.suppress {
                        for &row in &active {
                            self.failures[row] =
                                Some(Failure::new(arm, Reason::Message(message.clone())));
                        }
                        break;
                    }
                    continue;
                }
                Test::Expr(p) => Some(evaluate(self, p, &active, arm, choice.suppress).remove(0)),
            };
            let mut local = 0;
            active.retain(|&row| {
                let success = self.failures[row].is_none();
                let yes = success && result.as_ref().is_none_or(|leaf| leaf.truthy(local));
                if yes {
                    hit(row, arm);
                    if self.enhanced {
                        seen[row] = true;
                        passes[row][arm] = 1;
                    }
                }
                local += 1;
                success && !(yes && choice.first)
            });
        }
        passes
    }

    pub(super) fn values(
        &mut self,
        choice: &Choice,
        input: &Data<'a>,
        hits: &[Vec<usize>],
    ) -> Data<'a> {
        let Some(key) = &choice.output else {
            return input.clone();
        };
        let mut result = Data::one(key.clone(), Leaf::nulls(input.rows));
        for (arm, message) in &choice.invalid_values {
            for (i, chosen) in hits.iter().enumerate() {
                if chosen.first() == Some(arm) && self.failures[i].is_none() {
                    self.failures[i] = Some(Failure::new(
                        choice.tests.len() + *arm,
                        Reason::Message(message.clone()),
                    ));
                }
            }
        }
        for (arm, program) in choice.values.iter().enumerate() {
            let Some(program) = program else { continue };
            let rows: Rc<[usize]> = (0..input.rows)
                .filter(|&r| hits[r].first() == Some(&arm) && self.failures[r].is_none())
                .collect();
            if rows.is_empty() {
                continue;
            }
            let out = self
                .eval(program, input, Some(&rows), choice.tests.len() + arm, false)
                .remove(0);
            result.scatter(&rows, Data::one(key.clone(), out));
        }
        result
    }

    pub(super) fn assertion(
        &mut self,
        assertion: &Assertion,
        input: &Data<'a>,
        facts: &mut [Facts<'a>],
    ) -> Data<'a> {
        let n = input.rows;
        let mut tests = Vec::with_capacity(assertion.tests.len());
        for (i, program) in assertion.tests.iter().enumerate() {
            let mut bits = vec![0u64; n.div_ceil(64)];
            let rows: Vec<_> = (0..n).filter(|&r| self.failures[r].is_none()).collect();
            match program {
                Ok(program) => {
                    let out = self.eval(program, input, Some(&rows), i, false).remove(0);
                    for (at, &r) in rows.iter().enumerate() {
                        Bits::set(&mut bits, r, out.truthy(at));
                    }
                }
                Err(message) => {
                    for &r in &rows {
                        self.failures[r] = Some(Failure::new(i, Reason::Message(message.clone())));
                    }
                }
            }
            if self.trace {
                for (r, f) in facts.iter_mut().enumerate() {
                    f.passes.push(Bits::get(&bits, r) as u8);
                }
            }
            tests.push(bits);
        }
        let mut stack = Vec::new();
        let values = (0..n)
            .map(|row| {
                stack.clear();
                for op in &assertion.reduce {
                    match op {
                        Reduce::Input(i) => stack.push(Bits::get(&tests[*i], row)),
                        Reduce::All | Reduce::Any => {
                            let b = stack.pop().unwrap();
                            let a = stack.pop().unwrap();
                            stack.push(if matches!(op, Reduce::All) {
                                a && b
                            } else {
                                a || b
                            });
                        }
                    }
                }
                Variable::Bool(stack.pop().unwrap_or(false))
            })
            .collect::<Rc<[_]>>();
        Data::one(assertion.output.clone(), Leaf::Any(values))
    }
}

impl Failure {
    pub fn new(stage: usize, reason: Reason) -> Self {
        Self {
            site: None,
            stage,
            reason,
            child: None,
        }
    }
}

/// Tests and value publication can be separated by a conditional writer.
/// Keep the original per-item picks so neither tests nor draws are replayed.
#[derive(Default)]
pub(super) struct Picks<'a> {
    table: Option<lookup::Picks<'a>>,
    hits: Option<Vec<Vec<usize>>>,
    flags: Vec<Vec<u8>>,
}

impl<'a> Picks<'a> {
    pub(super) fn select(op: &Op, kernel: &mut Kernel<'_, 'a>, data: &Data<'a>) -> Self {
        let mut picks = Self::default();
        match op {
            Op::Lookup(t) => picks.table = Some(t.select(kernel, data)),
            Op::Choose(c) => {
                let (h, p) = kernel.choose(c, data);
                picks.hits = Some(h);
                picks.flags = p;
            }
            _ => {}
        }
        picks
    }
    pub(super) fn matched(&self, condition: Condition, i: usize) -> bool {
        match condition {
            Condition::Hit(arm) => self.hits.as_ref().map_or_else(
                || {
                    self.table
                        .as_ref()
                        .is_some_and(|p| p.hits[i].contains(&arm))
                },
                |h| h[i].contains(&arm),
            ),
            Condition::Cell(r, c) => self
                .table
                .as_ref()
                .is_some_and(|p| p.cells[i].contains(&(r, c))),
        }
    }
    pub(super) fn pick(&self, rows: &[usize]) -> Self {
        Self {
            table: self.table.as_ref().map(|p| p.pick(rows)),
            hits: self
                .hits
                .as_ref()
                .map(|h| rows.iter().map(|&i| h[i].clone()).collect()),
            flags: if self.flags.is_empty() {
                Vec::new()
            } else {
                rows.iter().map(|&i| self.flags[i].clone()).collect()
            },
        }
    }
}

impl<'a> Kernel<'_, 'a> {
    pub(super) fn apply(
        &mut self,
        op: &Op,
        data: &Data<'a>,
        observations: &mut [Facts<'a>],
        picks: Picks<'a>,
        policy: bool,
    ) -> (Data<'a>, Option<Vec<Vec<usize>>>) {
        let observe = self.trace;
        let n = data.rows;
        let Picks {
            mut table,
            hits,
            mut flags,
        } = if picks.table.is_none() && picks.hits.is_none() {
            Picks::select(op, self, data)
        } else {
            picks
        };
        let result;
        let mut routes = None;
        match op {
            Op::Compute(op) => {
                let leaves = self.eval(&op.program, data, None, 0, false);
                if observe {
                    let columns = observation::Results::columns(&leaves);
                    for (i, f) in observations.iter_mut().enumerate() {
                        f.values = observation::Results::at(&columns, i);
                        if policy {
                            f.writes = op.outputs.iter().cloned().zip(f.values.iter()).collect();
                        }
                    }
                }
                if op.outputs.is_empty() {
                    result = Data::one(
                        Arc::from(""),
                        leaves.into_iter().last().unwrap_or_else(|| Leaf::nulls(n)),
                    );
                } else {
                    result = Data::from_fields(n, op.outputs.iter().cloned().zip(leaves).collect());
                }
            }
            Op::Lookup(lookup) => {
                let picks = table.as_mut().unwrap();
                result = lookup.publish(self, data, picks);
                if observe {
                    for (i, f) in observations.iter_mut().enumerate() {
                        f.hits = picks.hits[i].clone();
                        f.cells = picks.cells[i].clone();
                        f.passes = picks.passes.get(i).cloned().unwrap_or_default();
                        f.writes = picks.writes.get(i).cloned().unwrap_or_default();
                    }
                }
            }
            Op::Choose(choice) => {
                let hits = hits.unwrap();
                result = self.values(choice, data, &hits);
                #[cfg(test)]
                if choice.output.is_some() {
                    super::inspect::committed();
                }
                if observe {
                    for (i, f) in observations.iter_mut().enumerate() {
                        f.hits = hits[i].clone();
                        if !flags.is_empty() {
                            f.passes = std::mem::take(&mut flags[i]);
                        }
                        if let Some(key) = &choice.output {
                            f.writes
                                .push((key.clone(), result.read(key).get(i).deep_clone()));
                        }
                    }
                }
                if choice.output.is_none() {
                    routes = Some(hits);
                }
            }
            Op::Assert(assertion) => {
                result = self.assertion(assertion, data, observations);
                if observe {
                    for (i, f) in observations.iter_mut().enumerate() {
                        f.writes
                            .push((assertion.output.clone(), result.fields[0].1.get(i)));
                    }
                }
            }
            _ => unreachable!("not a Lane operation"),
        }
        (result, routes)
    }
}
