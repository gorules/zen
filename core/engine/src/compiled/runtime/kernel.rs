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

// A register invocation borrows the file through the Lane call. Structural
// reads on the general path can create leaves and own them for that call.
// A mutable expression must see preceding writes at every load.
#[derive(Clone, Copy)]
pub(super) enum Inputs<'k, 'a> {
    Registers(&'k registers::File<'a>, &'k registers::Arguments),
    Fields(&'k [Leaf<'a>]),
    Rows,
}

impl<'k, 'a> Inputs<'k, 'a> {
    fn get(self, index: usize) -> &'k Leaf<'a> {
        match self {
            Self::Registers(file, args) => file.get(args.columns()[index]),
            Self::Fields(fields) => &fields[index],
            Self::Rows => unreachable!("row bindings have no columns"),
        }
    }
}

// Normal masks visit each row once in increasing order. If a caller
// repeats rows, use a local Lane subset so those visits still share
// the same root, mutable locals and stream within each Lane block.
fn repeated_rows(rows: &[usize]) -> Option<(Vec<usize>, Vec<usize>)> {
    if rows.is_sorted_by(|a, b| a < b) {
        return None;
    }
    let mut index = ahash::HashMap::default();
    let mut source = Vec::new();
    let mut lanes = Vec::with_capacity(rows.len());
    for &row in rows {
        let lane = *index.entry(row).or_insert_with(|| {
            source.push(row);
            source.len() - 1
        });
        lanes.push(lane);
    }
    (source.len() != rows.len()).then_some((source, lanes))
}

// Header values, tests and outputs often address the same opaque rows.
// Cache just their outer shape for the lifetime of one selection. A dense
// run of objects or nulls needs only a prefix length. One isolated row
// fits alongside it without a mask over the unvisited tail.
pub(super) struct Receivers<'a> {
    source: Leaf<'a>,
    regular: usize,
    isolated: Option<(usize, bool)>,
    mask: Vec<Option<bool>>,
    repeated: bool,
    classified: usize,
}

impl Drop for Receivers<'_> {
    fn drop(&mut self) {
        Census::domain("receiver rows classified", self.classified, 0);
    }
}

impl Receivers<'_> {
    pub fn irregular(&mut self, row: usize) -> bool {
        if row < self.regular {
            return false;
        }
        if let Some((cached, exception)) = self.isolated {
            if cached == row {
                return exception;
            }
        }
        let index = row - self.regular;
        if let Some(&Some(exception)) = self.mask.get(index) {
            return exception;
        }
        let exception = self.source.read().shape(row).irregular();
        self.classified += 1;
        if self.repeated {
            if index == 0 && !exception && self.mask.is_empty() {
                self.regular += 1;
            } else {
                if self.mask.is_empty() {
                    let Some((cached, prior)) = self.isolated.take() else {
                        self.isolated = Some((row, exception));
                        return exception;
                    };
                    let n = self.source.len() - self.regular;
                    Census::domain("receiver mask", n, size_of::<Option<bool>>());
                    self.mask.resize(n, None);
                    self.mask[cached - self.regular] = Some(prior);
                }
                self.mask[index] = Some(exception);
            }
        }
        exception
    }
}

pub(crate) struct Kernel<'k, 'a> {
    receivers: Option<Receivers<'a>>,
    bound: Option<(&'k registers::Layout, registers::File<'a>)>,
    pub context: &'k EvaluationContext,
    pub runner: &'k mut LaneRunner,
    pub failures: &'k mut Faults,
    pub trace: bool,
    pub enhanced: bool,
}

impl<'k, 'a> Kernel<'k, 'a> {
    pub fn new(
        context: &'k EvaluationContext,
        runner: &'k mut LaneRunner,
        failures: &'k mut Faults,
        trace: bool,
        enhanced: bool,
    ) -> Self {
        Self {
            receivers: None,
            bound: None,
            context,
            runner,
            failures,
            trace,
            enhanced: trace && enhanced,
        }
    }

    pub(super) fn bind(
        &mut self,
        step: &'k LinkedStep,
        data: &Data<'a>,
        scratch: &mut registers::Scratch<'a>,
    ) {
        self.receivers = None;
        self.bound = step
            .inputs
            .as_deref()
            .map(|layout| (layout, layout.bind(data, scratch)));
    }

    pub(super) fn release(self, scratch: &mut registers::Scratch<'a>) {
        if let Some((_, file)) = self.bound {
            scratch.release(file);
        }
    }

    pub(super) fn receivers(&mut self, input: &Data<'a>) -> Option<&mut Receivers<'a>> {
        let root = input.root()?;
        if self
            .receivers
            .as_ref()
            .is_none_or(|guard| !guard.source.same(root))
        {
            self.receivers = Some(Receivers {
                source: root.clone(),
                regular: 0,
                isolated: None,
                classified: 0,
                mask: Vec::new(),
                repeated: self
                    .bound
                    .as_ref()
                    .is_some_and(|(layout, _)| layout.repeated),
            });
        }
        let guard = self.receivers.as_mut().unwrap();
        (guard.regular < input.rows).then_some(guard)
    }

    pub(super) fn refresh(&mut self, data: &Data<'a>) {
        self.receivers = None;
        if let Some((layout, file)) = &mut self.bound {
            layout.refresh(data, file);
        }
    }

    pub(super) fn reference(&mut self, value: &Leaf<'a>) {
        if let Some((layout, file)) = &mut self.bound {
            layout.reference(file, value);
        }
    }

    pub fn fail(&mut self, row: usize, stage: usize, err: IsolateError) {
        self.failures.record(row, || {
            Failure::new(stage, Reason::Evaluation(Rc::new(err)))
        });
    }

    pub fn eval(
        &mut self,
        program: &Expression,
        input: &Data<'a>,
        selection: Option<&[usize]>,
        stage: usize,
        suppress: bool,
    ) -> Vec<Leaf<'a>> {
        // A bare name on a non-object can fault, while a path on the
        // same value can simply be missing. Let Lane decide on the active
        // masks. Choose the binding before executing either set of rows.
        let p = program.lane().program();
        if selection.map_or(input.rows, <[usize]>::len) == 0 {
            return (0..p.output_count().max(1))
                .map(|_| Leaf::nulls(0))
                .collect();
        }
        if let Some(receivers) = program
            .check_receiver()
            .then(|| self.receivers(input))
            .flatten()
        {
            let rows = selection.map_or(input.rows, <[usize]>::len);
            let index = |i| selection.map_or(i, |s| s[i]);
            let mut irregular = |i| receivers.irregular(index(i));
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
                    reads: args.columns().to_vec(),
                    rows: selection.map_or(input.rows, <[usize]>::len),
                });
                self.bound = Some((layout, file));
                return result;
            }
            self.bound = Some((layout, file));
        }
        let result = self.bind_eval(program, input, selection, stage, suppress, false);
        if program.shared() {
            self.refresh(input);
        }
        result
    }

    pub(super) fn bind_eval(
        &mut self,
        program: &Expression,
        input: &Data<'a>,
        selection: Option<&[usize]>,
        stage: usize,
        suppress: bool,
        dynamic: bool,
    ) -> Vec<Leaf<'a>> {
        let p = program.lane().program();
        let count = selection.map_or(input.rows, <[usize]>::len);
        if count == 0 {
            return (0..p.output_count().max(1))
                .map(|_| Leaf::nulls(0))
                .collect();
        }
        let repeated;
        let scopes = if dynamic || program.materialize() {
            let selected = selection.filter(|s| !data::identity(input.rows, s));
            repeated = selected.and_then(repeated_rows);
            let (source, repeats) = match &repeated {
                Some((source, lanes)) => (Some(source.as_slice()), Some(lanes.as_slice())),
                None => (selected, None),
            };
            let root = input.root();
            let bind = |i: usize| {
                if let Some(base) = root {
                    let mut scope = Scope::new(base.materialize(i));
                    for (key, field) in &input.fields {
                        if !key.is_empty() && field.present_at(i) {
                            scope.set_local(key.as_ref().into(), field.materialize(i));
                        }
                    }
                    scope
                } else {
                    Scope::new(input.materialize_row(i))
                }
            };
            let values: Vec<_> = match source {
                Some(rows) => rows.iter().copied().map(bind).collect(),
                None => (0..input.rows).map(bind).collect(),
            };
            Census::domain("scope slots", values.capacity(), size_of::<Scope>());
            Census::movement("scope materialization", values.len(), 0);
            Scopes::Owned {
                values,
                source,
                repeats,
            }
        } else {
            Bound::blank(input.rows, selection)
        };
        let leaves: SmallVec<[Leaf<'a>; 4]>;
        let inputs = if dynamic || program.mutable() {
            Inputs::Rows
        } else {
            let positions = program.positions(input);
            // Only mixed programs need compact field views alongside a
            // real scope. Project before decoding opaque member operands.
            let picked = scopes
                .source()
                .filter(|_| !positions.is_empty())
                .map(Rc::<[usize]>::from);
            leaves = program
                .reads()
                .zip(positions.iter())
                .map(|(key, read)| input.selected_operand(key, read, picked.as_ref()))
                .collect();
            Inputs::Fields(&leaves)
        };
        self.evaluate(program, inputs, &scopes, stage, suppress)
    }

    // Dynamic scopes and statically allocated registers meet at the same
    // Lane entry. No scope, name lookup or site assignment in the latter.
    pub(super) fn evaluate(
        &mut self,
        program: &Expression,
        inputs: Inputs<'_, 'a>,
        scopes: &Scopes<'_>,
        stage: usize,
        suppress: bool,
    ) -> Vec<Leaf<'a>> {
        let rows = scopes.slice().len();
        let selection = scopes.subset();
        let count = selection.map_or(rows, <[usize]>::len);
        // An empty site slice is Lane's row convention. Unnamed operations
        // inside mixed programs keep their own explicit Binding::Row.
        let (sites, width) = match inputs {
            Inputs::Rows => (&[][..], 0),
            Inputs::Fields(fields) => (program.sites(), fields.len()),
            Inputs::Registers(_, args) => (program.sites(), args.columns().len()),
        };
        if Census::on() {
            let source = match inputs {
                Inputs::Rows => "Lane row bindings",
                Inputs::Fields(_) => "Lane field bindings",
                Inputs::Registers(_, _) => "Lane register bindings",
            };
            Census::movement(source, program.sites().len(), 0);
        }
        // Only list operands need a borrowed record layout and item column.
        // Each sparse list of descriptors is produced and consumed in
        // operand order, without searching it again for every column.
        let mut lengths = SmallVec::<[_; 2]>::new();
        let mut records = Vec::new();
        for i in 0..width {
            let leaf = inputs.get(i);
            if program.length_only(i) {
                let list = match leaf {
                    Leaf::Records(r) => Some((r.offsets(), r.validity())),
                    Leaf::List(l) => Some((l.offsets.as_ref(), l.valid.as_ref())),
                    _ => None,
                };
                if let Some((offsets, valid)) = list {
                    let child = Column::new(Values::Struct {
                        fields: &[],
                        len: offsets.last().copied().unwrap_or_default() as usize,
                    });
                    lengths.push((i, offsets, valid, child));
                    continue;
                }
            }
            if let Some(record) = leaf.records().filter(|r| r.viewable()) {
                records.push((i, record));
            }
        }
        let domains: Vec<_> = records.iter().map(|(_, r)| r.domain()).collect();
        let items: Vec<_> = domains.iter().map(|d| d.item()).collect();
        let mut columns = Columns::with_capacity(rows, width);
        let mut length = 0;
        let mut next = 0;
        for (i, key) in program.reads().take(width).enumerate() {
            let col = if let Some((_, offsets, valid, child)) =
                lengths.get(length).filter(|(slot, ..)| *slot == i)
            {
                length += 1;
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
                inputs.get(i).materialize_lane_column()
            };
            columns = columns.column(key, col);
        }
        let special = if count > 1 && width != 0 {
            Bound::specialized_over(&columns, program, |i| {
                if let Leaf::Input(input) = inputs.get(i) {
                    return Some(&input.descriptor);
                }
                records
                    .binary_search_by_key(&i, |(slot, _)| *slot)
                    .ok()
                    .map(|at| &records[at].1.descriptor)
            })
        } else {
            None
        };
        let code = special.as_deref().unwrap_or(program.lane());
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
        let projected = scopes
            .source()
            .filter(|_| program.draws())
            .map(|rows| match rows {
                [row] => self.context.at(*row),
                _ => self.context.rows(rows),
            });
        self.runner.evaluate_sites(
            code,
            projected.as_ref().unwrap_or(self.context),
            scopes.slice(),
            &columns,
            sites,
            selection,
            &mut outs,
            |local, at, error| {
                if !suppress {
                    failures.record(scopes.caller(local), || {
                        let err = IsolateError::VMError { source: error.vm() };
                        Failure::new(stage.saturating_add(at), Reason::Evaluation(Rc::new(err)))
                    });
                }
            },
        );
        outs.iter_mut().map(Leaf::output).collect()
    }

    pub(super) fn active(&self, rows: usize) -> Vec<usize> {
        if self.failures.any() {
            (0..rows).filter(|&i| self.failures[i].is_none()).collect()
        } else {
            (0..rows).collect()
        }
    }

    fn choose(&mut self, choice: &Choice, input: &Data<'a>) -> (Hits, Vec<Vec<u8>>) {
        let mut hits = Hits::empty(choice.first, input.rows);
        let active = self.active(input.rows);
        let passes = self.route(
            choice,
            input.rows,
            active,
            self.enhanced,
            |kernel, program, rows, arm, suppress| {
                kernel.eval(program, input, Some(rows), arm, suppress)
            },
            |row, arm| hits.push(row, arm),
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
        diagnostics: bool,
        mut evaluate: impl FnMut(&mut Self, &Expression, &[usize], usize, bool) -> Vec<Leaf<'a>>,
        mut hit: impl FnMut(usize, usize),
    ) -> Vec<Vec<u8>> {
        let mut passes = if diagnostics {
            observation::movement(
                "trace choice passes",
                rows,
                size_of::<Vec<u8>>() + choice.tests.len(),
            );
            vec![vec![0; choice.tests.len()]; rows]
        } else {
            Vec::new()
        };
        // Only first-hit choices can leave previously matched rows to
        // diagnose. The extra probes cannot draw or write, so an ordinal
        // list suffices and needs no full-mask scan on each arm.
        let mut skipped = Vec::<usize>::new();

        for (arm, test) in choice.tests.iter().enumerate() {
            // Extra diagnostics can read only untouched rows of a pure
            // predicate. An unreachable failure cannot change the choice.
            if !skipped.is_empty() {
                match test {
                    Test::Always => {
                        for &r in &skipped {
                            passes[r][arm] = 1;
                        }
                    }
                    Test::Expr(program) if program.diagnostic() => {
                        let vals = evaluate(self, program, &skipped, arm, true).remove(0);
                        for (j, &r) in skipped.iter().enumerate() {
                            passes[r][arm] = vals.truthy(j) as u8;
                        }
                    }
                    _ => {}
                }
            }
            if active.is_empty() {
                if skipped.is_empty() {
                    break;
                }
                continue;
            }
            let prior = self.failures.count();
            let result = match test {
                Test::Always => None,
                Test::Invalid(message) => {
                    if !choice.suppress {
                        for &row in &active {
                            self.failures.record(row, || {
                                Failure::new(arm, Reason::Message(message.clone()))
                            });
                        }
                        break;
                    }
                    continue;
                }
                Test::Expr(p) => Some(evaluate(self, p, &active, arm, choice.suppress).remove(0)),
            };
            let failed = self.failures.count() != prior;
            let mut local = 0;
            active.retain(|&row| {
                let success = !failed || self.failures[row].is_none();
                let yes = success && result.as_ref().is_none_or(|leaf| leaf.truthy(local));
                if yes {
                    hit(row, arm);
                    if diagnostics {
                        if choice.first {
                            skipped.push(row);
                        }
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
        hits: &Hits,
        key: &Key,
    ) -> Data<'a> {
        for (arm, message) in &choice.invalid_values {
            for i in 0..input.rows {
                if hits.row(i).first() == Some(arm) {
                    self.failures.record(i, || {
                        Failure::new(choice.tests.len() + *arm, Reason::Message(message.clone()))
                    });
                }
            }
        }
        let mut selected: SmallVec<[Vec<usize>; 4]> = SmallVec::new();
        selected.resize_with(choice.values.len(), Vec::new);
        for row in 0..input.rows {
            if let Some(&arm) = hits.row(row).first() {
                if choice.values.get(arm).is_some_and(Option::is_some)
                    && self.failures[row].is_none()
                {
                    selected[arm].push(row);
                }
            }
        }
        // Commit in declaration order, preserving the order of rows
        // inside each arm, even after a conditional writer narrowed it.
        let mut parts = Vec::new();
        let mut locations = Vec::new();
        for (arm, rows) in selected.into_iter().enumerate() {
            if rows.is_empty() {
                continue;
            }
            let program = choice.values[arm].as_ref().expect("selected value");
            let dense = rows.len() == input.rows;
            let out = self
                .eval(
                    program,
                    input,
                    (!dense).then_some(&rows[..]),
                    choice.tests.len() + arm,
                    false,
                )
                .remove(0);
            if dense {
                return Data::one(key.clone(), out);
            }
            // One shared mapping for disjoint arms. The default is a
            // present null, including a matched arm with no value cell.
            if parts.is_empty() {
                parts.push(Leaf::nulls(1));
                locations.resize(input.rows, (0, 0));
            }
            for (i, row) in rows.into_iter().enumerate() {
                locations[row] = (parts.len(), i);
            }
            parts.push(out);
        }
        let output = if parts.is_empty() {
            Leaf::nulls(input.rows)
        } else {
            Census::domain(
                "choice output mapping",
                input.rows,
                size_of::<(usize, usize)>(),
            );
            Leaf::stitched(parts, locations.into())
        };
        Data::one(key.clone(), output)
    }

    pub(super) fn assertion(
        &mut self,
        assertion: &Assertion,
        input: &Data<'a>,
        facts: &mut [Facts<'a>],
    ) -> Data<'a> {
        let n = input.rows;
        let mut tests = Vec::with_capacity(assertion.tests.len());
        let mut active = self.failures.any().then(|| self.active(n));
        if self.trace {
            observation::movement("trace assertion passes", n, assertion.tests.len());
            for fact in facts.iter_mut() {
                fact.passes.reserve_exact(assertion.tests.len());
            }
        }
        for (i, program) in assertion.tests.iter().enumerate() {
            let prior = self.failures.count();
            let bits = match program {
                Ok(program) => {
                    let out = self
                        .eval(program, input, active.as_deref(), i, false)
                        .remove(0);
                    if let Some(rows) = &active {
                        let mut bits = vec![0u64; n.div_ceil(64)];
                        for (at, &r) in rows.iter().enumerate() {
                            Bits::set(&mut bits, r, out.truthy(at));
                        }
                        bits
                    } else {
                        Bits::of(n, |r| out.truthy(r))
                    }
                }
                Err(message) => {
                    for row in 0..n {
                        self.failures
                            .record(row, || Failure::new(i, Reason::Message(message.clone())));
                    }
                    vec![0u64; n.div_ceil(64)]
                }
            };
            if self.failures.count() != prior {
                active = Some(self.active(n));
            }
            for (r, f) in facts.iter_mut().enumerate() {
                f.passes.push(Bits::get(&bits, r) as u8);
            }
            tests.push(bits);
        }
        // Reduction is semantic even with no trace. Apply the linked
        // postfix expression to whole mask words, once per 64 rows.
        let mut stack = SmallVec::<[u64; 8]>::new();
        let mut values = Vec::with_capacity(n);
        for word in 0..n.div_ceil(64) {
            stack.clear();
            for op in &assertion.reduce {
                match op {
                    Reduce::Input(i) => stack.push(tests[*i][word]),
                    Reduce::All | Reduce::Any => {
                        let b = stack.pop().unwrap();
                        let a = stack.pop().unwrap();
                        stack.push(if matches!(op, Reduce::All) {
                            a & b
                        } else {
                            a | b
                        });
                    }
                }
            }
            let bits = stack.pop().unwrap_or(0);
            values.extend(
                (0..(n - values.len()).min(64)).map(|i| Variable::Bool(bits & (1 << i) != 0)),
            );
        }
        Data::one(assertion.output.clone(), Leaf::Any(values.into()))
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

// First-hit choices carry a single ordinal per row, including across
// graph edges and lazy policy writers. Only collect needs a list per row.
pub(super) enum Hits {
    First(Vec<Option<usize>>),
    Collect(Vec<Vec<usize>>),
}

impl Hits {
    fn empty(first: bool, rows: usize) -> Self {
        if first {
            Census::domain("first choice rows", rows, size_of::<Option<usize>>());
            Self::First(vec![None; rows])
        } else {
            Census::domain("collect choice rows", rows, size_of::<Vec<usize>>());
            Self::Collect(vec![Vec::new(); rows])
        }
    }

    pub fn row(&self, row: usize) -> &[usize] {
        match self {
            Self::First(arms) => arms[row].as_slice(),
            Self::Collect(arms) => &arms[row],
        }
    }

    fn push(&mut self, row: usize, arm: usize) {
        match self {
            Self::First(arms) => arms[row] = Some(arm),
            Self::Collect(arms) => arms[row].push(arm),
        }
    }

    fn pick(self, rows: &[usize]) -> Self {
        match self {
            Self::First(arms) => Self::First(rows.iter().map(|&i| arms[i]).collect()),
            Self::Collect(mut arms) => {
                Self::Collect(rows.iter().map(|&i| std::mem::take(&mut arms[i])).collect())
            }
        }
    }

    pub fn scatter(self, into: &mut Option<Self>, count: usize, rows: impl Iterator<Item = usize>) {
        let target = into.get_or_insert_with(|| Self::empty(matches!(self, Self::First(_)), count));
        match (target, self) {
            (Self::First(all), Self::First(part)) => {
                for (row, arm) in rows.zip(part) {
                    all[row] = arm;
                }
            }
            (Self::Collect(all), Self::Collect(part)) => {
                for (row, arms) in rows.zip(part) {
                    all[row] = arms;
                }
            }
            _ => unreachable!("one switch per routed slot"),
        }
    }
}

/// Tests and value publication can be separated by a conditional writer.
/// Keep the original per-item picks so neither tests nor draws are replayed.
#[derive(Default)]
pub(super) enum Picks<'a> {
    #[default]
    None,
    Table(lookup::Picks<'a>),
    Choice(Hits, Vec<Vec<u8>>),
}

impl<'a> Picks<'a> {
    pub(super) fn select(step: &LinkedStep, kernel: &mut Kernel<'_, 'a>, data: &Data<'a>) -> Self {
        match &step.action.op {
            Op::Lookup(t) => Self::Table(t.select(kernel, data, step.plan.lookup)),
            Op::Choose(c) => {
                let (hits, passes) = kernel.choose(c, data);
                Self::Choice(hits, passes)
            }
            _ => Self::None,
        }
    }

    pub(super) fn matched(&self, condition: Condition, i: usize) -> bool {
        match (self, condition) {
            (Self::Choice(hits, _), Condition::Hit(arm)) => hits.row(i).binary_search(&arm).is_ok(),
            (Self::Table(p), Condition::Hit(arm)) => p.hits[i].binary_search(&arm).is_ok(),
            (Self::Table(p), Condition::Cell(r, c)) => p.cells[i].binary_search(&(r, c)).is_ok(),
            _ => false,
        }
    }

    pub(super) fn pick(self, rows: &[usize]) -> Self {
        match self {
            Self::None => Self::None,
            Self::Table(p) => Self::Table(p.pick(rows)),
            Self::Choice(hits, mut flags) => {
                if !flags.is_empty() {
                    flags = rows
                        .iter()
                        .map(|&i| std::mem::take(&mut flags[i]))
                        .collect();
                }
                Self::Choice(hits.pick(rows), flags)
            }
        }
    }
}

impl<'a> Kernel<'_, 'a> {
    pub(super) fn apply(
        &mut self,
        step: &LinkedStep,
        data: &Data<'a>,
        observations: &mut [Facts<'a>],
        picks: Picks<'a>,
    ) -> (Data<'a>, Option<Hits>) {
        let observe = self.trace;
        let n = data.rows;
        let result;
        let mut routes = None;
        match &step.action.op {
            Op::Compute(op) => {
                let leaves = self.eval(&op.program, data, None, 0, false);
                if observe {
                    let columns = observation::Results::columns(&leaves);
                    let policy = step.observation.operands().is_some();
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
                let mut picks = match picks {
                    Picks::None => lookup.select(self, data, step.plan.lookup),
                    Picks::Table(picks) => picks,
                    _ => unreachable!("linked table"),
                };
                result = lookup.publish(self, data, &mut picks);
                if observe {
                    for (i, f) in observations.iter_mut().enumerate() {
                        f.hits = std::mem::take(&mut picks.hits[i]);
                        f.cells = std::mem::take(&mut picks.cells[i]);
                        if let Some(passes) = picks.passes.get_mut(i) {
                            f.passes = std::mem::take(passes);
                        }
                        if let Some(writes) = picks.writes.get_mut(i) {
                            f.writes = std::mem::take(writes);
                        }
                    }
                }
            }
            Op::Choose(choice) => {
                let (hits, mut flags) = match picks {
                    Picks::None => self.choose(choice, data),
                    Picks::Choice(hits, passes) => (hits, passes),
                    _ => unreachable!("linked choice"),
                };
                if let Some(key) = &choice.output {
                    result = self.values(choice, data, &hits, key);
                    #[cfg(test)]
                    super::inspect::committed();
                } else {
                    // The caller forwards its original scope for a switch,
                    // excluding selector locals and injected history.
                    result = Data::empty(n);
                }
                if observe {
                    let output = choice
                        .output
                        .as_ref()
                        .map(|key| (key, result.materialize_field(key)));
                    for (i, f) in observations.iter_mut().enumerate() {
                        f.hits.extend_from_slice(hits.row(i));
                        if let Some(flag) = flags.get_mut(i) {
                            f.passes = std::mem::take(flag);
                        }
                        if let Some((key, leaf)) = &output {
                            f.writes
                                .push(((*key).clone(), leaf.materialize(i).deep_clone()));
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
                            .push((assertion.output.clone(), result.fields[0].1.materialize(i)));
                    }
                }
            }
            _ => unreachable!("not a Lane operation"),
        }
        (result, routes)
    }
}
