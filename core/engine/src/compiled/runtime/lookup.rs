//! Ordered lookup over a selected domain. Each present cell is one Lane site.
//! The producer supplies column positions and fault sites and keeps source
//! rule IDs and column names in its own observation metadata.
use super::data::IndependentFields;
use super::expression::ReferenceRead;
use super::faults::{Capture, Rejections};
use super::kernel::{Active, Evaluation, PathProbe};
use super::scratch::Outs;
use super::{observation, Census, Condition, Data, Expression, Kernel, Key, Need};
use crate::compiled::leaf::{Array, Bits, ColumnBuilder, Leaf, Records};
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::intellisense::{ArmTest, IntelliSense};
use zen_expression::lane::{CellSet, Const, LaneProgram, Output};
use zen_expression::{ExpressionKind, IsolateError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// One successful record plus all hits for individually repeated fields.
    First,
    /// All successful records in rule order.
    Collect,
    /// First nonempty cell per scalar column and every repeated cell.
    /// Test faults propagate. Defer values until their inputs are available.
    Ordered,
}

#[derive(Clone)]
pub(crate) struct Cell {
    pub program: Option<Expression>,
    pub stage: usize,
}

impl Cell {
    pub fn new(program: LaneProgram, stage: usize) -> Self {
        Self {
            program: Some(program.with_cell_constant().into()),
            stage,
        }
    }

    /// Invalid cells fault only when reached. An absent cell is None in Rule.
    pub fn invalid(stage: usize) -> Self {
        Self {
            program: None,
            stage,
        }
    }

    fn diagnostic(&self) -> bool {
        self.program.as_ref().is_none_or(Expression::diagnostic)
    }

    fn observes_reference(&self) -> bool {
        self.program
            .as_ref()
            .is_some_and(|p| p.reference() != ReferenceRead::Independent)
    }

    fn indexable(&self) -> bool {
        self.program.as_ref().is_none_or(Expression::indexable)
    }

    fn constant<'a>(value: &Const, rows: usize) -> Option<Leaf<'a>> {
        // Array::single keeps native dates typed even for a singleton.
        if rows == 1 && !matches!(value, Const::Date(_)) {
            return Some(Leaf::Any(Rc::from([value.variable()])));
        }
        let mut outs = Outs::take();
        outs.resize_with(1, Output::new);
        outs[0].prefer_text();
        outs[0]
            .reset_cell_constant(value, rows)
            .then(|| Leaf::output(&mut outs[0]))
    }

    fn evaluate<'a>(
        &self,
        cx: &mut Kernel<'_, 'a>,
        input: &Data<'a>,
        rows: &[usize],
        header: Option<&Leaf<'a>>,
        capture: &Capture<'_>,
    ) -> Evaluation<'a> {
        let Some(program) = &self.program else {
            for &row in rows {
                cx.fail(row, self.stage, IsolateError::ValueCastError, capture);
            }
            return Evaluation::Columns(smallvec::smallvec![Leaf::nulls(rows.len())]);
        };
        if let Some(value) = program
            .lane()
            .cell_constant()
            .and_then(|v| Self::constant(v, rows.len()))
        {
            // Only the compact result domain is needed. Header installation,
            // row ordering and diagnostics still belong to the caller.
            Census::domain("table constant cell", rows.len(), 0);
            return Evaluation::Columns(smallvec::smallvec![value]);
        }
        // Kernel::active filters 0..n. A scan only removes rows and a
        // sparse group takes each active row at most once in that order.
        // Diagnostics filter the same rows, so full length means identity.
        let selection = (rows.len() != input.rows).then_some(rows);
        cx.predicate(program, input, selection, self.stage, header, capture)
    }

    fn eval<'a>(
        &self,
        cx: &mut Kernel<'_, 'a>,
        input: &Data<'a>,
        rows: &[usize],
        capture: &Capture<'_>,
    ) -> Leaf<'a> {
        if rows.is_empty() {
            return Leaf::nulls(0);
        }
        self.evaluate(cx, input, rows, None, capture)
            .columns()
            .into_iter()
            .next()
            .unwrap_or_else(|| Leaf::nulls(rows.len()))
    }
}

#[derive(Clone)]
pub(crate) struct Rule {
    pub tests: Vec<Option<Cell>>,
    pub values: Vec<Option<Cell>>,
}

// The live binding belongs to a row, not a test. A failed comparison
// replaces it, but an absent cell or a failed header leaves it untouched.
// Ordered value cells are in a new environment, after conditional writers.
#[derive(Clone, Copy, PartialEq, Eq)]
struct HeaderSlot(usize);

#[derive(Clone, Copy)]
enum HeaderRead {
    Expression,
    Path,
}

impl HeaderRead {
    fn link(field: &Option<Cell>) -> Self {
        match field.as_ref().and_then(|c| c.program.as_ref()) {
            Some(p) if p.reference() == ReferenceRead::Independent && p.path().is_some() => {
                Self::Path
            }
            _ => Self::Expression,
        }
    }

    fn probe<'d, 'a>(self, field: &'d Cell, input: &'d Data<'a>) -> Option<PathProbe<'d, 'a>> {
        if !matches!(self, Self::Path) {
            return None;
        }
        PathProbe::new(field.program.as_ref()?, input)
    }

    // Layout positions are guarded by the exact field order. Storage and
    // dictionary kinds may change on each invocation of that layout.
    fn borrow<'a>(probe: &PathProbe<'_, 'a>) -> Option<Leaf<'a>> {
        use zen_expression::lane::Values;
        let value = probe.field()?;
        let mut column = match value {
            Leaf::Typed(array) => array.column(),
            Leaf::Joined(join) => join.array().column(),
            Leaf::Input(input) => input.column,
            _ => return None,
        };
        while let Values::Dict { values, .. } = column.values {
            column = values.column();
        }
        matches!(
            column.values,
            Values::Bool { .. }
                | Values::Scaled { .. }
                | Values::I64(_)
                | Values::Dec(_)
                | Values::F64(_)
                | Values::Strs(_)
                | Values::Text { .. }
                | Values::Utf8 { .. }
                | Values::LargeUtf8 { .. }
                | Values::Decimal128(_)
                | Values::Float64(_)
                | Values::Temporal(_)
        )
        .then(|| value.clone())
    }
}

#[derive(Clone, Copy)]
struct Predicate {
    slot: Option<HeaderSlot>,
    remember: bool,
    previous: bool,
    diagnostic: bool,
    captured: bool,
}

// The first rule of a run issues its standard predicates in order. Its
// final captured header is reached even on a key miss. Subsequent rules
// with identical prerequisites see exactly the same header and mask.
#[derive(Clone, Copy)]
struct Prefix {
    first: usize,
    column: usize,
}

struct RulePlan {
    tests: Box<[Option<Predicate>]>,
    previous: bool,
    prefix: Option<Prefix>,
    // A classified candidate has no remaining predicate or reference
    // checkpoint. Its value cells can still reject the whole record.
    classified: bool,
}

struct Analysis {
    plans: Box<[RulePlan]>,
    indexable: bool,
    observes: bool,
}

impl Analysis {
    fn derive(mode: Mode, inputs: &[Option<Cell>], slots: &[HeaderSlot], rules: &[Rule]) -> Self {
        let mut observes = false;
        let mut indexable = rules.len() >= 8 && inputs.iter().flatten().all(Cell::indexable);
        let mut plans = Vec::with_capacity(rules.len());
        for rule in rules.iter().rev() {
            indexable &= rule
                .tests
                .iter()
                .chain(&rule.values)
                .flatten()
                .all(Cell::indexable);
            let previous =
                mode != Mode::Ordered && rule.values.iter().flatten().any(Cell::observes_reference);
            observes |= previous;
            let mut tests = vec![None; inputs.len()];
            for (col, input) in inputs.iter().enumerate().rev() {
                let Some(test) = rule.tests.get(col).and_then(Option::as_ref) else {
                    continue;
                };
                // A unary test gets its own fresh value. Only the header
                // expression itself can inspect a binding from an earlier
                // cell. Do not kill liveness across a conditional bind.
                let previous = input.as_ref().unwrap_or(test).observes_reference();
                tests[col] = Some(Predicate {
                    slot: input.as_ref().map(|_| slots[col]),
                    remember: observes,
                    previous,
                    diagnostic: test.diagnostic() && input.as_ref().is_none_or(Cell::diagnostic),
                    captured: false,
                });
                observes |= previous;
            }
            plans.push(RulePlan {
                tests: tests.into_boxed_slice(),
                previous,
                prefix: None,
                classified: false,
            });
        }
        plans.reverse();
        Self {
            plans: plans.into_boxed_slice(),
            indexable,
            observes,
        }
    }
}

#[derive(Clone, Copy)]
enum Finish {
    All,
    First,
    Scalars(usize),
}

#[derive(Clone)]
pub(crate) struct Lookup {
    pub mode: Mode,
    inputs: Vec<Option<Cell>>,
    outputs: Vec<(Key, bool)>,
    /// Ordered scalar slots stop at their first selected cell unless
    /// they share a source column ID with a repeated destination.
    once: Vec<bool>,
    pub rules: Vec<Rule>,
    repeated: bool,
    independent: Option<IndependentFields>,
    first: Vec<usize>,
    finish: Finish,
    cache_slots: Vec<HeaderSlot>,
    reads: Vec<HeaderRead>,
    plans: Arc<[RulePlan]>,
    indexes: Vec<Option<Arc<Index>>>,
    checkpoints: Arc<[u64]>,
}

struct Index {
    cells: CellSet,
    captured: Vec<bool>,
    fallback: Vec<u64>,
}

// Each indexed input rules out some rules and leaves the uncaptured
// cells to Lane. Intersect their masks once, before evaluating a rule.
// A dynamic header disables pruning only for its own input row.
#[derive(Default)]
struct Candidates {
    bits: Vec<u64>,
    unindexed: Vec<bool>,
}

impl Candidates {
    fn skip(&mut self, n: usize, row: usize) {
        if self.unindexed.is_empty() {
            self.unindexed.resize(n, false);
        }
        self.unindexed[row] = true;
    }

    fn ordinary(&self, row: usize) -> bool {
        self.unindexed.is_empty() || !self.unindexed[row]
    }
}

// Dense tables use their bitmap directly. Sparse visits store rows in
// rule order with an exclusive end offset only for occupied rules.
enum Visits {
    Scan(std::ops::Range<usize>),
    Sparse {
        groups: std::vec::IntoIter<(usize, usize)>,
        rows: Vec<usize>,
        start: usize,
    },
}

impl Visits {
    fn plan(index: &Candidates, active: &[usize], rules: usize, checkpoints: &[u64]) -> Self {
        debug_assert!(active.windows(2).all(|pair| pair[0] < pair[1]));
        let scan = || Self::Scan(0..rules);
        if index.bits.is_empty() {
            return scan();
        }
        let words = rules.div_ceil(64);
        let mut groups = Vec::new();
        let mut rows = Vec::new();
        let mut remaining = active.len().saturating_mul(8).max(index.bits.len() / 2);
        // Count and fill one bitmap word at a time. Even a very wide
        // sparse table needs only 64 temporary offsets. Both passes read
        // the same classified masks, never a header or test expression.
        for word in 0..words {
            let base = word * 64;
            let valid = u64::MAX >> (64 - (rules - base).min(64));
            let required = checkpoints.get(word).copied().unwrap_or(0);
            let candidates = |row| {
                if index.ordinary(row) {
                    (index.bits[row * words + word] | required) & valid
                } else {
                    valid
                }
            };
            let mut occupied = 0;
            let mut offsets = [0usize; 64];
            for &row in active {
                let mask = candidates(row);
                let count = mask.count_ones() as usize;
                if count > remaining {
                    Self::storage(rows.capacity(), groups.capacity());
                    Census::domain("table dense index", active.len(), 0);
                    return scan();
                }
                remaining -= count;
                occupied |= mask;
                Bits::each(mask, 0, |bit| offsets[bit] += 1);
            }
            if occupied == 0 {
                continue;
            }
            let mut end = rows.len();
            groups.reserve(occupied.count_ones() as usize);
            Bits::each(occupied, 0, |bit| {
                let count = std::mem::replace(&mut offsets[bit], end);
                end += count;
                groups.push((base + bit, end));
            });
            rows.resize(end, 0);
            for &row in active {
                Bits::each(candidates(row), 0, |bit| {
                    rows[offsets[bit]] = row;
                    offsets[bit] += 1;
                });
            }
        }
        Self::storage(rows.capacity(), groups.capacity());
        Census::domain("table sparse candidates", rows.len(), 0);
        Census::domain("table grouped rules", groups.len(), 0);
        Self::Sparse {
            groups: groups.into_iter(),
            rows,
            start: 0,
        }
    }

    // Charge actual heap capacity, including any completed words before
    // a dense fallback. Logical candidate and rule counts carry no bytes.
    fn storage(rows: usize, groups: usize) {
        if rows != 0 {
            Census::domain("table candidate row slots", rows, size_of::<usize>());
            Census::domain(
                "table candidate group slots",
                groups,
                size_of::<(usize, usize)>(),
            );
        }
    }

    fn next(&mut self) -> Option<(usize, Option<&[usize]>)> {
        match self {
            Self::Scan(rules) => rules.next().map(|rule| (rule, None)),
            Self::Sparse {
                groups,
                rows,
                start,
            } => {
                let (rule, end) = groups.next()?;
                let group = &rows[*start..end];
                *start = end;
                Some((rule, Some(group)))
            }
        }
    }
}

impl Index {
    // Lane owns the classifier. Strict lookups may bypass tests only for
    // discrete keys, where the index defines the matching candidates.
    fn build(
        mode: Mode,
        column: usize,
        rules: &[Rule],
        prefix: bool,
        inputs: &[Option<Cell>],
    ) -> Option<Self> {
        let mut analysis = IntelliSense::new();
        let sources: Vec<_> = rules
            .iter()
            .map(|rule| {
                let test = rule.tests.get(column)?.as_ref()?.program.as_ref()?;
                if !matches!(test.lane().kind(), ExpressionKind::Unary) {
                    return None;
                }
                let source = test.lane().source()?;
                if prefix {
                    // Live graph references forbid whole-rule pruning.
                    // Only a final capture preceded by stable, standard
                    // cells is eligible for a shared reachability mask.
                    for (at, cell) in rule.tests.iter().enumerate() {
                        if at == column {
                            continue;
                        }
                        let Some(cell) = cell else { continue };
                        if at > column
                            || inputs[at].is_some()
                            || cell.observes_reference()
                            || !cell
                                .program
                                .as_ref()
                                .is_some_and(|p| p.repeatable() && p.lane().single_term().is_some())
                        {
                            return None;
                        }
                    }
                }
                if mode == Mode::Ordered {
                    match analysis.cell_test(source) {
                        ArmTest::Enum { .. } | ArmTest::Bool { .. } => {}
                        ArmTest::Number { cover, .. } if cover.points().is_some() => {}
                        _ => return None,
                    }
                }
                Some(source)
            })
            .collect();
        if sources.iter().all(Option::is_none) {
            return None;
        }
        let cells = CellSet::compile(&sources, &[]);
        let captured: Vec<_> = sources
            .iter()
            .enumerate()
            .map(|(i, source)| {
                source.is_some() && cells.owner(i).is_none() && !Bits::get(cells.broken(), i)
            })
            .collect();
        captured.contains(&true).then(|| Self {
            fallback: Bits::of(captured.len(), |i| !captured[i]),
            cells,
            captured,
        })
    }
}

impl Analysis {
    fn link(
        &mut self,
        mode: Mode,
        inputs: &[Option<Cell>],
        rules: &[Rule],
    ) -> (Vec<Option<Arc<Index>>>, Vec<u64>) {
        if !self.indexable || self.observes && mode == Mode::Ordered {
            return (Vec::new(), Vec::new());
        }
        let mut indexes = Vec::new();
        let mut checkpoints = Vec::new();
        for (col, field) in inputs.iter().enumerate() {
            let Some(path) = field
                .as_ref()
                .and_then(|c| c.program.as_ref())
                .and_then(Expression::path)
            else {
                continue;
            };
            if path.starts_with('$') {
                continue;
            }
            let Some(index) = Index::build(mode, col, rules, self.observes, inputs) else {
                continue;
            };
            let mut previous: Option<usize> = None;
            for (rule, &captured) in index.captured.iter().enumerate() {
                if !captured {
                    previous = None;
                    continue;
                }
                let plan = &mut self.plans[rule];
                plan.tests[col].as_mut().expect("indexed test").captured = true;
                if self.observes {
                    let term = |r: usize, at: usize| {
                        rules[r].tests[at]
                            .as_ref()?
                            .program
                            .as_ref()?
                            .lane()
                            .single_term()
                    };
                    let first = previous
                        .filter(|&r| (0..col).all(|at| term(r, at) == term(rule, at)))
                        .unwrap_or(rule);
                    if first == rule {
                        if checkpoints.is_empty() {
                            checkpoints.resize(rules.len().div_ceil(64), 0);
                        }
                        checkpoints[rule / 64] |= 1 << (rule % 64);
                    }
                    plan.prefix = Some(Prefix { first, column: col });
                    previous = Some(first);
                }
            }
            if indexes.is_empty() {
                indexes.resize_with(inputs.len(), || None);
            }
            indexes[col] = Some(Arc::new(index));
            // A reachability mask belongs to a single terminal column.
            // Other tests are kept in their original instruction order.
            if self.observes {
                break;
            }
        }
        if !indexes.is_empty() {
            for plan in &mut self.plans {
                plan.classified =
                    plan.prefix.is_none() && plan.tests.iter().flatten().all(|test| test.captured);
            }
        }
        (indexes, checkpoints)
    }
}

// Record identifiers only for consumers that actually use them. Rule
// counts and ordered value work remain independent of this metadata.
#[derive(Clone, Copy, Default)]
pub(super) struct Demand {
    hits: bool,
    cells: bool,
}

impl Demand {
    pub fn link(needs: &[Need]) -> Self {
        let mut demand = Self::default();
        for condition in needs.iter().flat_map(|need| &need.any) {
            match condition {
                Condition::Hit(_) => demand.hits = true,
                Condition::Cell(..) => demand.cells = true,
            }
        }
        demand
    }
}

struct Work {
    rule: usize,
    col: usize,
    rows: Active,
}

/// Staged values prevent effectful outputs from being evaluated again
/// after a rule has been accepted. A subdomain must select its picks too.
pub(crate) struct Picks<'a> {
    pub hits: Vec<Vec<usize>>,
    pub cells: Vec<Vec<(usize, usize)>>,
    pub passes: Vec<Vec<u8>>,
    pub writes: Vec<Vec<(Key, observation::Written)>>,
    work: Vec<Work>,
    staged: Option<Data<'a>>,
    // Assigned only after predicate failures have narrowed the wave.
    pub(super) writable: Option<Rc<[u64]>>,
}

impl<'a> Picks<'a> {
    pub fn pick(mut self, rows: &[usize]) -> Self {
        // Only a predicate or writer failure narrows a preselection. Rebase
        // the original work instead of evaluating any predicate a second time.
        if !self.work.is_empty() {
            let mut local = vec![usize::MAX; rows.iter().copied().max().map_or(0, |r| r + 1)];
            for (i, &row) in rows.iter().enumerate() {
                local[row] = i;
            }
            let ordered = rows.is_sorted();
            self.work.retain_mut(|work| {
                work.rows.retain_mut(|row| {
                    *row = local.get(*row).copied().unwrap_or(usize::MAX);
                    *row != usize::MAX
                });
                if !ordered {
                    work.rows.sort_unstable();
                }
                !work.rows.is_empty()
            });
        }
        if !self.hits.is_empty() {
            self.hits = rows
                .iter()
                .map(|&i| std::mem::take(&mut self.hits[i]))
                .collect();
        }
        if !self.cells.is_empty() {
            self.cells = rows
                .iter()
                .map(|&i| std::mem::take(&mut self.cells[i]))
                .collect();
        }
        if !self.passes.is_empty() {
            self.passes = rows
                .iter()
                .map(|&i| std::mem::take(&mut self.passes[i]))
                .collect();
        }
        debug_assert!(self.writes.is_empty());
        self.staged = self.staged.map(|data| data.borrow_rows(&Rc::from(rows)));
        self
    }
}

#[derive(Clone, Default)]
struct Header<'a> {
    ready: Vec<bool>,
    complete: bool,
    filled: usize,
    values: Option<Leaf<'a>>,
}

// The cache grows only when new rows reach a computed header. Predicates
// borrow it directly, including sparse selections.
fn overlay<'a>(base: Option<Leaf<'a>>, rows: &[usize], values: Leaf<'a>, count: usize) -> Leaf<'a> {
    if rows.len() == count {
        return values;
    }
    let Some(base) = base else {
        return Leaf::scattered(values, rows.into(), count);
    };
    let mut positions: Vec<_> = (0..count).map(|i| (0, i)).collect();
    for (i, &row) in rows.iter().enumerate() {
        positions[row] = (1, i);
    }
    Leaf::stitched(vec![base, values], positions.into())
}

impl<'a> Header<'a> {
    // Enhanced diagnostics can inspect an unreachable, pure unary test.
    // Its header must neither populate the live cache nor replace the
    // current '$' of a later standard expression. Reuse existing header
    // values, but keep new bindings private and suppress only probe faults.
    fn diagnose(
        &self,
        cx: &mut Kernel<'_, 'a>,
        input: &Data<'a>,
        field: &Cell,
        read: HeaderRead,
        test: &Cell,
        strict: bool,
        rejected: &Rejections,
        mut rows: Active,
        mut passed: impl FnMut(usize),
    ) {
        if rows.is_empty() {
            return;
        }
        observation::movement("trace table header probes", rows.len(), size_of::<usize>());
        let mut probe = Kernel::new(cx.context, &mut *cx.runner, &mut *cx.failures, false, false);
        let capture = &Capture::Reject(rejected);
        let values = self
            .clone()
            .bind(&mut probe, input, field, read, &rows, capture);
        if rejected.any() {
            rows.retain(|&mut row| !rejected.take(row));
        }
        if rows.is_empty() {
            return;
        }
        let tests = test.evaluate(&mut probe, input, &rows, Some(&values), capture);
        let predicate = tests.predicate();
        let faulted = rejected.any();
        for (i, row) in rows.into_iter().enumerate() {
            if (!faulted || !rejected.take(row)) && predicate.get(i, strict) == Some(true) {
                passed(row);
            }
        }
    }

    fn bind(
        &mut self,
        cx: &mut Kernel<'_, 'a>,
        input: &Data<'a>,
        field: &Cell,
        read: HeaderRead,
        rows: &[usize],
        capture: &Capture<'_>,
    ) -> Leaf<'a> {
        if self.complete {
            return self.values.as_ref().expect("complete header").clone();
        }
        let probe = if self.values.is_none() {
            read.probe(field, input)
        } else {
            None
        };
        if let Some(value) = probe.as_ref().and_then(HeaderRead::borrow) {
            Census::domain("table header borrowed", input.rows, 0);
            self.complete = true;
            self.values = Some(value.clone());
            return value;
        }
        // The first reader owns exactly the missing rows. A successful
        // full-domain bind needs neither a row copy nor readiness flags.
        let pending: Option<Active> = (!self.ready.is_empty())
            .then(|| rows.iter().copied().filter(|&r| !self.ready[r]).collect());
        let missing = pending.as_deref().unwrap_or(rows);
        if !missing.is_empty() {
            let prior = capture.count(cx.failures);
            let values = match probe {
                Some(path) => path.eval(cx, missing, field.stage, capture),
                None => field.eval(cx, input, missing, capture),
            };
            let failed = capture.count(cx.failures) != prior;
            if !failed && missing.len() == input.rows {
                Census::domain("table full header rows", input.rows, 0);
                self.complete = true;
                self.ready = Vec::new();
                self.values = Some(values.clone());
                return values;
            }
            self.ready.resize(input.rows, false);
            for &row in missing {
                self.ready[row] = !failed || !capture.failed(cx.failures, row);
                self.filled += usize::from(self.ready[row]);
            }
            self.complete = self.filled == input.rows;
            if self.complete {
                self.ready = Vec::new();
            }
            self.values = Some(overlay(self.values.take(), missing, values, input.rows));
        }
        self.values
            .as_ref()
            .expect("nonempty header selection")
            .clone()
    }
}

// A comparison installs a row's reference even on false or on a
// suppressed fault. Keep only the owner while selecting. Build a mixed
// column at the first actual consumer, never on each sparse comparison.
#[derive(Default)]
struct References<'a> {
    uniform: Option<HeaderSlot>,
    owners: Vec<Option<HeaderSlot>>,
    scope: Option<Data<'a>>,
}

impl<'a> References<'a> {
    fn install(&mut self, slot: HeaderSlot, rows: &[usize], count: usize) {
        if rows.is_empty() || self.owners.is_empty() && self.uniform == Some(slot) {
            return;
        }
        if rows.len() == count {
            self.owners.clear();
            self.uniform = Some(slot);
        } else {
            if self.owners.is_empty() {
                self.owners.resize(count, self.uniform);
                Census::domain(
                    "table reference owners",
                    count,
                    size_of::<Option<HeaderSlot>>(),
                );
            }
            let mut changed = false;
            for &row in rows {
                changed |= self.owners[row] != Some(slot);
                self.owners[row] = Some(slot);
            }
            if !changed {
                return;
            }
        }
        self.scope = None;
    }

    fn read<'s>(
        &'s mut self,
        previous: bool,
        cx: &mut Kernel<'_, 'a>,
        input: &'s Data<'a>,
        headers: &[Header<'a>],
    ) -> &'s Data<'a> {
        if !previous || self.uniform.is_none() && self.owners.is_empty() {
            return input;
        }
        self.scope.get_or_insert_with(|| {
            let field = |slot: HeaderSlot| {
                headers[slot.0]
                    .values
                    .as_ref()
                    .expect("live header")
                    .clone()
            };
            let value = if self.owners.is_empty() {
                field(self.uniform.expect("uniform header"))
            } else {
                Census::domain(
                    "table reference merge",
                    input.rows,
                    size_of::<(usize, usize)>(),
                );
                let mut sources = Vec::new();
                let mut pieces = vec![None; headers.len() + 1];
                let locations = self
                    .owners
                    .iter()
                    .enumerate()
                    .map(|(row, &slot)| {
                        let key = slot.map_or(headers.len(), |slot| slot.0);
                        let piece = *pieces[key].get_or_insert_with(|| {
                            sources.push(slot.map_or_else(|| input.materialize_field("$"), field));
                            sources.len() - 1
                        });
                        (piece, row)
                    })
                    .collect();
                Leaf::stitched(sources, locations)
            };
            // Invalidate member registers only on an ownership change.
            // A scoped test clears its temporary file after the call.
            // On a cache hit any cleared slots resolve from this Data.
            cx.reference(&value);
            input.local("$".into(), value)
        })
    }
}

impl Lookup {
    /// A present input is a lazily evaluated field for unary cells. Absent
    /// inputs use standard boolean cells. Each output is (destination, repeat).
    pub fn new(
        mode: Mode,
        inputs: Vec<Option<Cell>>,
        outputs: Vec<(Key, bool)>,
        rules: Vec<Rule>,
    ) -> Self {
        let repeated = outputs
            .iter()
            .any(|(key, repeat)| *repeat && (mode != Mode::Ordered || !key.is_empty()));
        let independent = if mode == Mode::Collect || mode == Mode::First && !repeated {
            IndependentFields::link(outputs.iter().map(|(key, _)| key.as_ref()))
        } else {
            None
        };
        let first = if mode == Mode::Ordered {
            let mut positions = ahash::HashMap::default();
            outputs
                .iter()
                .enumerate()
                .map(|(i, field)| *positions.entry(field).or_insert(i))
                .collect()
        } else {
            Vec::new()
        };
        let cache_slots: Vec<_> = (0..inputs.len())
            .map(|i| {
                if mode != Mode::Ordered {
                    if let Some(term) = inputs[i]
                        .as_ref()
                        .and_then(|c| c.program.as_ref())
                        .and_then(|p| p.lane().single_term())
                    {
                        if let Some(at) = inputs[..i].iter().position(|prior| {
                            prior
                                .as_ref()
                                .and_then(|c| c.program.as_ref())
                                .and_then(|p| p.lane().single_term())
                                == Some(term)
                        }) {
                            return HeaderSlot(at);
                        }
                    }
                }
                HeaderSlot(i)
            })
            .collect();
        let reads = inputs.iter().map(HeaderRead::link).collect();
        let mut analysis = Analysis::derive(mode, &inputs, &cache_slots, &rules);
        let (indexes, checkpoints) = analysis.link(mode, &inputs, &rules);
        let scalars = outputs
            .iter()
            .filter(|(key, repeat)| !key.is_empty() && !repeat)
            .count();
        let finish = if repeated || mode == Mode::Collect {
            Finish::All
        } else if mode == Mode::Ordered && scalars != 0 {
            Finish::Scalars(scalars)
        } else {
            // A rule can match even with no declared scalar outputs.
            Finish::First
        };
        Self {
            mode,
            finish,
            inputs,
            once: if mode == Mode::Ordered {
                outputs.iter().map(|(_, repeat)| !repeat).collect()
            } else {
                Vec::new()
            },
            outputs,
            rules,
            repeated,
            independent,
            first,
            cache_slots,
            reads,
            indexes,
            checkpoints: checkpoints.into(),
            plans: analysis.plans.into(),
        }
    }

    // A header strategy and the independent destination proof belong to
    // these exact declarations. Analysis borrows them without editing.
    pub(super) fn inputs(&self) -> &[Option<Cell>] {
        &self.inputs
    }

    pub(super) fn outputs(&self) -> &[(Key, bool)] {
        &self.outputs
    }

    pub(crate) fn reassign(&mut self, column: usize) {
        self.once[column] = false;
    }

    fn candidates<'a>(
        &self,
        cx: &mut Kernel<'_, 'a>,
        data: &Data<'a>,
        active: &[usize],
        headers: &mut [Header<'a>],
        rejected: &Rejections,
    ) -> Candidates {
        use crate::compiled::leaf::Shape;
        use zen_expression::lane::Values;
        let mut result = Candidates::default();
        if cx.enhanced || self.indexes.is_empty() || active.is_empty() {
            if self.rules.len() >= 8 && !active.is_empty() {
                let reason = if cx.enhanced {
                    "table diagnostic scan"
                } else {
                    "table index unavailable"
                };
                Census::domain(reason, active.len(), 0);
            }
            return result;
        }
        // Reading a plain name on an irregular root may fault. Leave
        // those rows in their original predicate order.
        if let Some(receivers) = cx.receivers(data) {
            for &row in active {
                if receivers.irregular(row) {
                    result.skip(data.rows, row);
                    Census::domain("table index receiver rejected", 1, 0);
                }
            }
        }
        let mut selected = Vec::new();
        let mut bits = Vec::new();
        for (at, index) in self.indexes.iter().enumerate() {
            let Some(index) = index else { continue };
            let field = self.inputs[at].as_ref().expect("indexed header");
            let rows = if result.unindexed.is_empty() {
                active
            } else {
                selected.clear();
                selected.extend(active.iter().copied().filter(|&row| result.ordinary(row)));
                if selected.is_empty() {
                    return Candidates::default();
                }
                selected.as_slice()
            };
            // A prefilter is not a reached header. Only the ordinary test
            // can own this row's failure, even in an ordered table.
            let values = headers[self.cache_slots[at].0].bind(
                cx,
                data,
                field,
                self.reads[at],
                rows,
                &Capture::Reject(rejected),
            );
            if rejected.any() {
                for &row in rows {
                    if rejected.take(row) {
                        result.skip(data.rows, row);
                    }
                }
            }
            let column = values.materialize_column();
            if matches!(
                column.values,
                Values::Any(_) | Values::Date(_) | Values::Dict { .. }
            ) {
                for &row in rows {
                    let mut source = column;
                    let mut pos = row;
                    let mut invalid = false;
                    while let Values::Dict { values, .. } = source.values {
                        if !source.valid(pos) {
                            break;
                        }
                        let Some(code) = source.code(pos).filter(|&c| c < values.len()) else {
                            invalid = true;
                            break;
                        };
                        source = values.column();
                        pos = code;
                    }
                    if invalid {
                        result.skip(data.rows, row);
                        Census::domain("table invalid dictionary code", 1, 0);
                    } else if Shape::column(source, pos) == Shape::Other {
                        result.skip(data.rows, row);
                        Census::domain("table dynamic header", 1, 0);
                    }
                }
            }
            Census::domain("table index classification", data.rows, 0);
            index
                .cells
                .indexed_column(&column, data.rows, &mut bits, cx.context);
            for words in bits.chunks_exact_mut(index.fallback.len()) {
                Bits::or(words, &index.fallback);
            }
            if result.bits.is_empty() {
                std::mem::swap(&mut result.bits, &mut bits);
            } else {
                Bits::and(&mut result.bits, &bits);
            }
        }
        result
    }

    pub(super) fn select<'a>(
        &self,
        cx: &mut Kernel<'_, 'a>,
        data: &Data<'a>,
        demand: Demand,
    ) -> Picks<'a> {
        let n = data.rows;
        let strict = self.mode == Mode::Ordered;
        let stride = self.inputs.len().div_ceil(8);
        let mut result = Picks {
            hits: if cx.trace || demand.hits {
                Census::domain("table rule ids", n, size_of::<Vec<usize>>());
                vec![Vec::new(); n]
            } else {
                Vec::new()
            },
            cells: if cx.trace || demand.cells {
                Census::domain("table cell ids", n, size_of::<Vec<(usize, usize)>>());
                vec![Vec::new(); n]
            } else {
                Vec::new()
            },
            passes: if cx.enhanced {
                let bytes = stride * self.rules.len();
                observation::movement("trace table passes", n, size_of::<Vec<u8>>() + bytes);
                vec![vec![0; bytes]; n]
            } else {
                Vec::new()
            },
            writes: Vec::new(),
            work: Vec::new(),
            staged: None,
            writable: None,
        };
        let mut headers: smallvec::SmallVec<[_; 1]> =
            self.inputs.iter().map(|_| Header::default()).collect();
        let mut active = cx.active(n);
        let mut known_faults = cx.failures.count();
        let rejected = Rejections::default();
        let capture = &if strict {
            Capture::Commit
        } else {
            Capture::Reject(&rejected)
        };
        let indexes = self.candidates(cx, data, &active, &mut headers, &rejected);
        let words = self.rules.len().div_ceil(64);
        // A scalar in an ordered table is consumed once, except when
        // sharing its ID with a collector. Other modes only need counts.
        // With one scalar, consuming that cell completes the row. Its
        // work can take the hit selection after the rule IDs are saved.
        let single = matches!(self.finish, Finish::Scalars(1));
        let mut taken: Vec<_> = if strict && !single {
            self.outputs
                .iter()
                .enumerate()
                .map(|(col, (key, _))| {
                    if key.is_empty() || !self.once[col] {
                        Vec::new()
                    } else {
                        vec![false; n]
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        let mut counts: smallvec::SmallVec<[usize; 2]> = smallvec::smallvec![0; n];
        let mut references = References::default();
        let mut visits = Visits::plan(&indexes, &active, self.rules.len(), &self.checkpoints);
        let sparse = matches!(visits, Visits::Sparse { .. });
        let mut reached = if self.checkpoints.is_empty() || indexes.bits.is_empty() {
            Vec::new()
        } else {
            vec![false; n]
        };
        let mut testing = Active::new();
        let mut batches = Vec::new();
        let mut passed = smallvec::SmallVec::<[bool; 16]>::new();
        // The accepted-record count (ordered: consumed scalar count)
        // already identifies a completed row.
        let finish = match self.finish {
            Finish::All => None,
            Finish::First => Some(1),
            Finish::Scalars(n) => Some(n),
        };
        let mut completed = false;
        while let Some((rule, candidates)) = visits.next() {
            let entry = &self.rules[rule];
            let plan = &self.plans[rule];
            let failed = if sparse {
                cx.failures.any()
            } else {
                cx.failures.count() != known_faults
            };
            // A scan reuses the surviving rows. Sparse visits supply a
            // fresh row set and must consult all previous completions.
            let prune = completed && !cx.enhanced;
            let live = |row: usize| {
                (!failed || cx.failures[row].is_none()) && (!prune || Some(counts[row]) != finish)
            };
            if let Some(rows) = candidates {
                active.clear();
                if failed || prune {
                    active.reserve(rows.len());
                    active.extend(rows.iter().copied().filter(|&row| live(row)));
                } else {
                    active.extend_from_slice(rows);
                }
            } else if failed || prune {
                active.retain(|&mut row| live(row));
                known_faults = cx.failures.count();
                completed = false;
            }
            if active.is_empty() {
                if sparse {
                    continue;
                }
                break;
            }
            let prefix = plan.prefix.filter(|_| !indexes.bits.is_empty());
            let begin = prefix.is_some_and(|p| p.first == rule);
            let reuse = prefix.is_some() && !begin;
            let candidate = |row: usize| Bits::get(&indexes.bits, row * words * 64 + rule);
            // A sparse group already intersects all classified tests.
            // Dynamic rows and prefix checkpoints also visit rules on a
            // miss, so they must preserve the ordinary predicate path.
            let classified = sparse && plan.classified && indexes.unindexed.is_empty();
            let tests: &[Option<Predicate>] = if classified {
                Census::domain("table classified hits", active.len(), 0);
                &[][..]
            } else {
                if passed.is_empty() {
                    Census::domain("table predicate flags", n, size_of::<bool>());
                    passed.resize(n, false);
                }
                for &row in &active {
                    passed[row] = (!cx.enhanced || Some(counts[row]) != finish)
                        && (indexes.bits.is_empty()
                            || !indexes.ordinary(row)
                            || begin
                            || (!reuse || reached[row]) && (sparse || candidate(row)));
                }
                plan.tests.as_ref()
            };
            if begin {
                Census::domain("table prefix selection", active.len(), 0);
            }
            for (col, predicate) in tests.iter().enumerate() {
                let Some(predicate) = predicate else {
                    if cx.enhanced {
                        for &row in &active {
                            result.passes[row][rule * stride + col / 8] |= 1 << (col % 8);
                        }
                    }
                    continue;
                };
                if begin && prefix.is_some_and(|p| p.column == col) {
                    // The prefix ran even for misses. Record its reach
                    // before testing the first key, so a later standard
                    // predicate or fallback sees the right binding.
                    testing.clear();
                    for &row in &active {
                        if indexes.ordinary(row) {
                            reached[row] = passed[row];
                            if passed[row] {
                                testing.push(row)
                            }
                            passed[row] &= candidate(row);
                        }
                    }
                    if predicate.remember {
                        references.install(predicate.slot.expect("terminal header"), &testing, n);
                    }
                }
                let indexed = (reuse || predicate.captured) && !indexes.bits.is_empty();
                if indexed && indexes.unindexed.is_empty() {
                    continue;
                }
                let test = entry.tests[col].as_ref().expect("linked test");
                let diagnostic = cx.enhanced && predicate.diagnostic;
                if let Some(slot) = predicate.slot.filter(|_| diagnostic) {
                    let skipped: Active = active
                        .iter()
                        .copied()
                        .filter(|&r| !passed[r] && cx.failures[r].is_none())
                        .collect();
                    let scope = references.read(
                        predicate.previous && !skipped.is_empty(),
                        cx,
                        data,
                        &headers,
                    );
                    headers[slot.0].diagnose(
                        cx,
                        scope,
                        self.inputs[col].as_ref().expect("linked header"),
                        self.reads[col],
                        test,
                        strict,
                        &rejected,
                        skipped,
                        |row| result.passes[row][rule * stride + col / 8] |= 1 << (col % 8),
                    );
                }
                // A standard diagnostic installs no reference and can
                // share the real predicate issue on the same scope.
                let extra = diagnostic && predicate.slot.is_none();
                testing.clear();
                testing.extend(active.iter().copied().filter(|&row| {
                    (passed[row] && (!indexed || !indexes.ordinary(row)))
                        || extra && cx.failures[row].is_none()
                }));
                if testing.is_empty() {
                    continue;
                }
                let scope = references.read(predicate.previous, cx, data, &headers);
                let prior;
                let values = if let Some(slot) = predicate.slot {
                    let field = self.inputs[col].as_ref().expect("linked header");
                    let before = capture.count(cx.failures);
                    let values =
                        headers[slot.0].bind(cx, scope, field, self.reads[col], &testing, capture);
                    if capture.count(cx.failures) != before {
                        testing.retain(|&mut row| {
                            if rejected.take(row) || cx.failures[row].is_some() {
                                passed[row] = false;
                                return false;
                            }
                            true
                        });
                    }
                    if testing.is_empty() {
                        continue;
                    }
                    if predicate.remember {
                        references.install(slot, &testing, n);
                    }
                    prior = cx.failures.count();
                    test.evaluate(cx, data, &testing, Some(&values), capture)
                } else {
                    prior = cx.failures.count();
                    Census::domain("table standard predicate", testing.len(), 0);
                    let diagnostic;
                    let capture = if strict && extra {
                        diagnostic = Capture::Reached(&rejected, &passed);
                        &diagnostic
                    } else {
                        capture
                    };
                    test.evaluate(cx, scope, &testing, None, capture)
                };
                let faulted = rejected.any() || cx.failures.count() != prior;
                let required = strict && predicate.slot.is_some();
                let tests = values.predicate();
                for (i, &row) in testing.iter().enumerate() {
                    let matches = if faulted && (rejected.take(row) || cx.failures[row].is_some()) {
                        false
                    } else {
                        match tests.get(i, required) {
                            Some(value) => value,
                            None => {
                                if required && passed[row] {
                                    cx.fail(row, test.stage, IsolateError::ValueCastError, capture);
                                }
                                false
                            }
                        }
                    };
                    if cx.enhanced && matches {
                        result.passes[row][rule * stride + col / 8] |= 1 << (col % 8);
                    }
                    passed[row] &= matches;
                }
            }
            let mut hits: Active = if sparse {
                // The next rule supplies new coordinates. Transfer the
                // current buffer directly, filtering it only if necessary.
                if !classified {
                    active.retain(|&mut row| passed[row]);
                }
                std::mem::take(&mut active)
            } else {
                active.iter().copied().filter(|&r| passed[r]).collect()
            };
            if hits.is_empty() {
                continue;
            }
            let mut whole = None;
            let fields = if strict {
                // Build the execution order once, while selecting. There
                // is no row-wise log to sort back into (rule, column) order.
                for (col, (path, _)) in self.outputs.iter().enumerate() {
                    if path.is_empty() || entry.values.get(col).is_none_or(Option::is_none) {
                        continue;
                    }
                    if single {
                        whole = Some(col);
                        break;
                    }
                    let mut rows = Active::new();
                    for &row in &hits {
                        if let Some(used) = taken[col].get_mut(row) {
                            if std::mem::replace(used, true) {
                                continue;
                            }
                            counts[row] += 1;
                        }
                        if let Some(cells) = result.cells.get_mut(row) {
                            cells.push((rule, col));
                        }
                        rows.push(row);
                    }
                    if !rows.is_empty() {
                        result.work.push(Work { rule, col, rows });
                    }
                }
                None
            } else {
                let scope = references.read(plan.previous, cx, data, &headers);
                let Some(fields) =
                    self.trial(cx, scope, rule, &mut hits, &counts, &mut result, &rejected)
                else {
                    continue;
                };
                Some(fields)
            };
            let count_hit = !strict
                || matches!(self.finish, Finish::First)
                || whole.is_some_and(|col| self.once[col]);
            for &row in &hits {
                if let Some(hits) = result.hits.get_mut(row) {
                    hits.push(rule);
                }
                if let Some(col) = whole {
                    if let Some(cells) = result.cells.get_mut(row) {
                        cells.push((rule, col));
                    }
                }
                if count_hit {
                    counts[row] += 1;
                }
                completed |= Some(counts[row]) == finish;
            }
            if let Some(fields) = fields {
                batches.push(Batch { rows: hits, fields });
            } else if let Some(col) = whole {
                Census::domain("table whole cell rows", hits.len(), 0);
                result.work.push(Work {
                    rule,
                    col,
                    rows: hits,
                });
            }
        }
        debug_assert!(!rejected.any());
        if !strict {
            result.staged = Some(self.records(&counts, batches));
        }
        result
    }

    // A record is atomic. A fault in any selected cell discards the candidate
    // and excludes the row from later cells of that same rule.
    fn trial<'a>(
        &self,
        cx: &mut Kernel<'_, 'a>,
        scope: &Data<'a>,
        rule: usize,
        hits: &mut Active,
        counts: &[usize],
        picks: &mut Picks<'a>,
        rejected: &Rejections,
    ) -> Option<BatchFields<'a>> {
        let mut fields = BatchFields::new();
        let mut aligned = 0;
        let capture = &Capture::Reject(rejected);
        for (col, (path, repeat)) in self.outputs.iter().enumerate() {
            if path.is_empty() {
                continue;
            }
            let Some(cell) = self.rules[rule].values.get(col).and_then(Option::as_ref) else {
                continue;
            };
            let mut rows: Option<Active> = if self.mode == Mode::First && self.repeated && !repeat {
                hits.iter().position(|&row| counts[row] != 0).map(|first| {
                    let mut rows = Active::from_slice(&hits[..first]);
                    rows.extend(
                        hits[first + 1..]
                            .iter()
                            .copied()
                            .filter(|&row| counts[row] == 0),
                    );
                    rows
                })
            } else {
                None
            };
            let at = rows.as_deref().unwrap_or(hits);
            if at.is_empty() {
                continue;
            }
            let values = cell.eval(cx, scope, at, capture);
            if rejected.any() {
                // Earlier fields were issued against the original rows.
                // Keep that mapping only when a fault actually narrows it.
                for (_, at, _) in &mut fields[aligned..] {
                    at.get_or_insert_with(|| hits.clone());
                }
                rows.get_or_insert_with(|| hits.clone());
                aligned = fields.len() + 1;
                hits.retain(|&mut row| !rejected.take(row));
                if hits.is_empty() {
                    return None;
                }
            }
            // Record results are snapshots. Only values that can hold mutable
            // objects require a copy across a subsequent expression.
            fields.push((col, rows, Data::detached(values)));
        }
        // Only previously narrowed fields need a second mapping.
        fields.retain(|(col, at, values)| {
            if let Some(rows) = at.as_mut().filter(|_| aligned != 0) {
                let mut positions = Vec::new();
                let mut pos = 0;
                let original = rows.len();
                rows.retain(|row| {
                    let keep = hits.binary_search(row).is_ok();
                    if keep {
                        positions.push(pos);
                    }
                    pos += 1;
                    keep
                });
                if rows.is_empty() {
                    return false;
                }
                if rows.len() != original {
                    *values = values.borrow_rows(&positions.into());
                }
            } else if at.is_none() {
                Census::domain("table aligned field rows", hits.len(), 0);
            }
            if !picks.cells.is_empty() {
                for &row in at.as_deref().unwrap_or(hits) {
                    picks.cells[row].push((rule, *col));
                }
            }
            true
        });
        Some(fields)
    }

    fn records<'a>(&self, counts: &[usize], batches: Vec<Batch<'a>>) -> Data<'a> {
        let n = counts.len();
        if self.mode == Mode::Collect {
            let mut offsets = Vec::with_capacity(n + 1);
            offsets.push(0i32);
            for &count in counts {
                offsets.push(offsets.last().copied().unwrap() + count as i32);
            }
            let count = offsets[n] as usize;
            let mut fragments = Vec::with_capacity(batches.len());
            let mut cursor = offsets.clone();
            // Missing cells do not change the layout of independent
            // destinations. Use one shared hit mapping, even for siblings
            // with a common dotted prefix.
            for batch in batches {
                let count = batch.rows.len();
                let mut part = Data::empty(count);
                if self.independent.is_some() {
                    let mut cells = batch.fields.into_iter().peekable();
                    let mut missing = None;
                    for (i, (key, _)) in self.outputs.iter().enumerate() {
                        let cell = if cells.peek().is_some_and(|(col, _, _)| *col == i) {
                            cells.next().unwrap().2
                        } else {
                            missing
                                .get_or_insert_with(|| super::data::absent(count))
                                .clone()
                        };
                        part.fields.push((key.clone(), cell));
                    }
                } else {
                    for (col, _, values) in batch.fields {
                        part.write(self.outputs[col].0.clone(), values);
                    }
                }
                let positions = batch
                    .rows
                    .iter()
                    .map(|&row| {
                        let dst = cursor[row] as usize;
                        cursor[row] += 1;
                        dst
                    })
                    .collect();
                fragments.push((positions, part));
            }
            let flat = if self.independent.is_some() || fragments.len() <= 1 {
                Data::weave(count, fragments)
            } else {
                // Overlapping declarations can change both the effective
                // paths and their order between rules. Scatter in hit
                // coordinates so only conflicting subtrees are collapsed.
                let mut flat = Data::empty(count);
                for (positions, part) in fragments {
                    flat.scatter(&positions, part);
                }
                flat
            };
            let (fields, order) = flat.collect_fields(self.independent);
            let records = Records::new(n, offsets, Bits::ones(n), fields, flat.nulls);
            let list = Leaf::Records(Rc::new(records.with_order(order)));
            return Data::one(Arc::from(""), list);
        }

        // First-hit rules partition the result rows. When their layouts
        // agree, build one shared row mapping for all destinations instead
        // of scattering each additional cell over the entire result.
        if self.independent.is_some()
            && !batches.is_empty()
            && batches.iter().all(|batch| {
                batch
                    .fields
                    .iter()
                    .map(|f| f.0)
                    .eq(batches[0].fields.iter().map(|f| f.0))
                    && batch
                        .fields
                        .iter()
                        .all(|(_, rows, _)| rows.as_ref().is_none_or(|rows| rows == &batch.rows))
            })
        {
            let parts = batches
                .into_iter()
                .map(|batch| {
                    let fields = batch
                        .fields
                        .into_iter()
                        .map(|(col, _, leaf)| (self.outputs[col].0.clone(), leaf))
                        .collect();
                    let part = Data::from_fields(batch.rows.len(), fields);
                    (Rc::from(batch.rows.as_slice()), part)
                })
                .collect();
            let mut patch = Data::weave(n, parts);
            if counts.contains(&0) {
                patch.nulls = Some(Bits::of(n, |row| counts[row] == 0).into());
            }
            return patch;
        }
        let mut patch = Data::empty(n);
        let mut lists = self.lists(n);
        for batch in batches {
            for (col, rows, leaf) in batch.fields {
                let rows = rows.as_deref().unwrap_or(&batch.rows);
                let (key, repeat) = &self.outputs[col];
                if *repeat {
                    lists[col].push(rows, leaf);
                } else {
                    assign(&mut patch, key, rows, leaf);
                }
            }
        }
        for ((key, repeat), list) in self.outputs.iter().zip(lists) {
            if *repeat && !key.is_empty() {
                patch.write(key.clone(), list.finish());
            }
        }
        if counts.contains(&0) {
            patch.nulls = Some(Bits::of(n, |row| counts[row] == 0).into());
        }
        patch
    }

    fn lists<'a>(&self, rows: usize) -> Vec<List<'a>> {
        self.outputs
            .iter()
            .map(|(_, repeat)| List {
                parts: Vec::new(),
                indexes: if *repeat {
                    vec![Vec::new(); rows]
                } else {
                    Vec::new()
                },
            })
            .collect()
    }

    /// Ordered lookups receive the updated input after conditional calls.
    /// Scalar assignments are visible immediately to subsequent cells.
    /// Missing scalar defaults and complete lists follow in declaration order.
    pub fn publish<'a>(
        &self,
        cx: &mut Kernel<'_, 'a>,
        data: &Data<'a>,
        picks: &mut Picks<'a>,
    ) -> Data<'a> {
        if let Some(mut staged) = picks.staged.take() {
            if let Some(writable) = &picks.writable {
                staged.restrict_mask(writable);
            }
            return staged;
        }
        let n = data.rows;
        let mut result = data.clone();
        // Header scratch is local to selection. Ordered cells read the
        // committed receiver, including any writers demanded in between.
        cx.refresh(&result);
        let mut lists = self.lists(n);
        let mut written: Vec<_> = self
            .outputs
            .iter()
            .enumerate()
            .map(|(col, (key, repeat))| {
                if *repeat || key.is_empty() || self.first[col] != col {
                    Vec::new()
                } else {
                    vec![false; n]
                }
            })
            .collect();
        if cx.trace {
            observation::movement(
                "trace table writes",
                n,
                size_of::<Vec<(Key, observation::Written)>>(),
            );
            picks.writes.resize_with(n, Vec::new);
        }
        let first = &self.first;
        for Work {
            rule,
            col,
            mut rows,
        } in std::mem::take(&mut picks.work)
        {
            if cx.failures.any() {
                rows.retain(|&mut row| cx.failures[row].is_none());
            }
            if rows.is_empty() {
                continue;
            }
            let (key, repeat) = &self.outputs[col];
            let cell = self.rules[rule].values[col]
                .as_ref()
                .expect("selected value");
            Census::domain("ordered table cell", rows.len(), 0);
            let prior = cx.failures.count();
            let values = cell.eval(cx, &result, &rows, &Capture::Commit);
            let (rows, values) = if prior != cx.failures.count() {
                successful(cx, rows, values)
            } else {
                (rows, values)
            };
            if *repeat {
                lists[first[col]].push(&rows, values);
            } else {
                for &row in &rows {
                    written[first[col]][row] = true;
                }
                picks.commit(cx, &mut result, key, &rows, values);
                cx.refresh(&result);
            }
        }
        for (col, (key, repeat)) in self.outputs.iter().enumerate() {
            if key.is_empty() || *repeat || first[col] != col {
                continue;
            }
            let missing: Active = (0..n)
                .filter(|&r| cx.failures[r].is_none() && !written[col][r])
                .collect();
            if !missing.is_empty() {
                picks.commit(cx, &mut result, key, &missing, Leaf::nulls(missing.len()));
            }
        }
        for (col, ((key, repeat), list)) in self.outputs.iter().zip(lists).enumerate() {
            if *repeat && !key.is_empty() && first[col] == col {
                let (rows, values) = successful(cx, (0..n).collect(), list.finish());
                picks.commit(cx, &mut result, key, &rows, values);
            }
        }
        result
    }

    #[cfg(test)]
    pub fn shape(&self) -> super::inspect::TableShape {
        use super::inspect::{lane, CellShape, Cells, TableShape};
        let describe = |cells: &[Option<Cell>]| -> Cells {
            cells
                .iter()
                .map(|cell| {
                    cell.as_ref().map(|c| CellShape {
                        stage: c.stage,
                        program: c.program.as_ref().map(|p| lane(p.lane(), &[])),
                    })
                })
                .collect()
        };
        TableShape {
            mode: self.mode,
            independent: self.independent.is_some(),
            first: self.first.clone(),
            inputs: describe(&self.inputs),
            outputs: self.outputs.clone(),
            rules: self
                .rules
                .iter()
                .map(|r| (describe(&r.tests), describe(&r.values)))
                .collect(),
            repeated: self.repeated,
            reassign: self
                .once
                .iter()
                .enumerate()
                .filter_map(|(col, once)| (!once && !self.outputs[col].1).then_some(col))
                .collect(),
            cache_slots: self.cache_slots.iter().map(|slot| slot.0).collect(),
            indexes: self
                .indexes
                .iter()
                .map(|index| {
                    index.as_ref().map(|i| {
                        (
                            i.captured.clone(),
                            i.cells.programs().map(|p| lane(p, &[])).collect(),
                        )
                    })
                })
                .collect(),
        }
    }
}

impl<'a> Picks<'a> {
    fn commit(
        &mut self,
        cx: &Kernel<'_, 'a>,
        data: &mut Data<'a>,
        key: &Key,
        rows: &[usize],
        values: Leaf<'a>,
    ) {
        if cx.trace {
            for (i, &row) in rows.iter().enumerate() {
                self.writes[row].push((key.clone(), observation::Written::capture(&values, i)));
            }
        }
        // Preserve the evaluated value in trace. A subsequent cell reads
        // the committed version, including the no-op on a null item.
        let values = match &self.writable {
            Some(mask) if rows.len() == data.rows => Leaf::masked(values, mask),
            Some(mask) => Leaf::masked(values, &Bits::gather(mask, rows).into()),
            None => values,
        };
        assign(data, key, rows, values);
    }
}

fn successful<'a>(cx: &Kernel<'_, 'a>, rows: Active, values: Leaf<'a>) -> (Active, Leaf<'a>) {
    if !cx.failures.any() || rows.iter().all(|&row| cx.failures[row].is_none()) {
        return (rows, values);
    }
    let at: Rc<[usize]> = (0..rows.len())
        .filter(|&i| cx.failures[rows[i]].is_none())
        .collect();
    (
        at.iter().map(|&i| rows[i]).collect(),
        values.borrow_rows(&at),
    )
}

fn assign<'a>(data: &mut Data<'a>, key: &Key, rows: &[usize], value: Leaf<'a>) {
    data.write_rows(key.clone(), rows, value);
}

// A missing selection means the entire accepted batch, in its row order.
type BatchFields<'a> = smallvec::SmallVec<[(usize, Option<Active>, Leaf<'a>); 1]>;

struct Batch<'a> {
    rows: Active,
    fields: BatchFields<'a>,
}

struct List<'a> {
    parts: Vec<Leaf<'a>>,
    indexes: Vec<Vec<(usize, usize)>>,
}

impl<'a> List<'a> {
    fn push(&mut self, rows: &[usize], values: Leaf<'a>) {
        let part = self.parts.len();
        for (i, &row) in rows.iter().enumerate() {
            self.indexes[row].push((part, i));
        }
        self.parts.push(values);
    }

    fn finish(self) -> Leaf<'a> {
        let mut offsets = Vec::with_capacity(self.indexes.len() + 1);
        offsets.push(0);
        let mut located = Vec::new();
        for rows in self.indexes {
            located.extend(rows);
            offsets.push(located.len() as i32);
        }
        let child = ColumnBuilder::woven(&self.parts, located.into_iter().map(Some));
        Leaf::typed(Array::lists(offsets, child))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{inspect, Faults};
    use super::*;
    use serde_json::json;
    use zen_expression::context::EvaluationContext;
    use zen_expression::lane::{Column, Columns, LaneRunner, Values};
    use zen_expression::Variable;

    fn cell(source: &str, stage: usize) -> Option<Cell> {
        Some(Cell::new(LaneProgram::standard(source).unwrap(), stage))
    }

    fn test(source: &str) -> Option<Cell> {
        Some(Cell::new(LaneProgram::unary(source).unwrap(), 0))
    }

    fn linked(table: Lookup) -> crate::compiled::runtime::Program {
        use crate::compiled::runtime::{Body, Observation, Op, Program, Site, Slot, Step, Write};
        let ordered = table.mode == Mode::Ordered;
        let mut step = Step::new(Slot(0), Slot(1), Op::Lookup(Arc::new(table)));
        step.observation = Observation::Transition(Site(7));
        if ordered {
            step.action.publish.mode = Write::Assign;
        }
        Program::link(vec![Body {
            steps: vec![step],
            result: Slot(1),
        }])
    }

    #[test]
    fn linked_scalar_cells_publish_only_reached_values_without_lane_submissions() {
        use inspect::ColumnEvent::Domain;
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        for mode in [Mode::First, Mode::Collect, Mode::Ordered] {
            let next = if mode == Mode::Ordered {
                cell("n + 1", 6)
            } else {
                None
            };
            let table = Lookup::new(
                mode,
                vec![None],
                ["tag", "n", "blank", "next"]
                    .map(|name| (name.into(), false))
                    .to_vec(),
                vec![
                    Rule {
                        tests: vec![cell("false", 0)],
                        values: vec![Some(Cell::invalid(1))],
                    },
                    Rule {
                        tests: vec![cell("true", 2)],
                        values: vec![cell("'é'", 3), cell("2 + 3", 4), cell("null", 5), next],
                    },
                ],
            );
            for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
                for n in [1, 65, 1] {
                    {
                        let mut outs = Outs::take();
                        outs.resize_with(1, Output::new);
                        outs[0].prefer_codes();
                    }
                    let data = Data::empty(n);
                    let mut faults = Faults::empty(n);
                    let mut kernel =
                        Kernel::new(&context, &mut runner, &mut faults, trace, enhanced);
                    inspect::record_columns();
                    inspect::take_vectors();
                    let mut picks = table.select(&mut kernel, &data, Demand::default());
                    let result = table.publish(&mut kernel, &data, &mut picks);
                    let log = inspect::columns();
                    let vectors = if mode == Mode::Ordered {
                        (1, n)
                    } else {
                        (0, 0)
                    };
                    assert_eq!(inspect::take_vectors(), vectors, "{log:?}");
                    assert_eq!(faults.count(), 0);
                    assert_eq!(
                        log.iter()
                            .filter(|e| **e == Domain("predicate boolean bits", n))
                            .count(),
                        if n == 1 { 0 } else { 2 },
                        "{log:?}"
                    );
                    assert_eq!(
                        log.iter()
                            .filter(|e| **e == Domain("table constant cell", n))
                            .count(),
                        5,
                        "{log:?}"
                    );
                    let record = json!({"tag":"é","n":5,"blank":null});
                    let expected = match mode {
                        Mode::First => record,
                        Mode::Collect => json!([record]),
                        Mode::Ordered => json!({"tag":"é","n":5,"blank":null,"next":6}),
                    };
                    for row in 0..n {
                        assert_eq!(result.materialize_row(row).to_value(), expected);
                        if trace {
                            assert_eq!(picks.hits[row], [1]);
                            let count = if mode == Mode::Ordered { 4 } else { 3 };
                            assert_eq!(picks.cells[row].len(), count);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn constant_header_preserves_sparse_unary_comparison_and_live_reference() {
        use crate::compiled::runtime::{Id, Options};
        use inspect::ColumnEvent::Domain;
        let table = linked(Lookup::new(
            Mode::First,
            vec![None, cell("7", 0)],
            vec![("answer".into(), false)],
            vec![
                Rule {
                    tests: vec![cell("v > 0", 1), test("7")],
                    values: vec![cell("$ + v", 2)],
                },
                Rule {
                    tests: vec![None, None],
                    values: vec![cell("'fallback'", 3)],
                },
            ],
        ));
        let columns = Columns::new(3)
            .column("v", Column::new(Values::I64(&[3, -1, 5])))
            .column("$", Column::new(Values::I64(&[30, 40, 50])));
        for trace in [false, true] {
            inspect::record_columns();
            inspect::take_vectors();
            let result = table.run_sync(
                Id::ROOT,
                Data::input(&columns),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Default::default()
                },
            );
            let log = inspect::columns();
            assert_eq!(result.failures.count(), 0);
            // v > 0 over three rows, then the unary comparison and $ + v over two.
            assert_eq!(inspect::take_vectors(), (3, 7), "{log:?}");
            for rows in [1, 2] {
                assert!(
                    log.contains(&Domain("table constant cell", rows)),
                    "{log:?}"
                );
            }
            let answers = [json!(10), json!("fallback"), json!(12)];
            for (row, expected) in answers.into_iter().enumerate() {
                assert_eq!(
                    result.data.materialize_row(row).to_value()["answer"],
                    expected
                );
            }
        }
    }

    #[test]
    fn cell_broadcast_preserves_scalar_storage_and_keeps_array_receivers_fresh() {
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let mut faults = Faults::empty(2);
        let mut kernel = Kernel::new(&context, &mut runner, &mut faults, false, false);
        let input = Data::empty(2);
        inspect::take_vectors();
        for source in ["-1.250", "9223372036854775808.00"] {
            let number = cell(source, 0).unwrap();
            for rows in [&[1][..], &[0, 1][..]] {
                let result = number.eval(&mut kernel, &input, rows, &Capture::Commit);
                for row in 0..rows.len() {
                    let value = result.materialize(row);
                    assert_eq!(value.as_number().unwrap().to_string(), source);
                }
            }
        }
        for rows in [1, 2] {
            let date = Cell::constant(&Const::Date(None), rows).unwrap();
            assert!(matches!(date, Leaf::Typed(_)));
            assert!(matches!(date.materialize(0), Variable::Dynamic(_)));
        }
        assert_eq!(inspect::take_vectors(), (0, 0));
        let array = cell("[1, 2]", 1).unwrap();
        let result = array.eval(&mut kernel, &input, &[0, 1], &Capture::Commit);
        assert_eq!(inspect::take_vectors(), (1, 2));
        let first = result.materialize(0);
        let second = result.materialize(1);
        first.as_array().unwrap().borrow_mut().clear();
        assert_eq!(second.to_value(), json!([1, 2]));
        assert_eq!(faults.count(), 0);
    }

    #[test]
    fn visit_groups_keep_live_row_order_and_trim_checkpoints_in_the_last_word() {
        use inspect::ColumnEvent::Domain;
        // Every inactive row has all bits set. Row 1 overlaps checkpoints,
        // and both the classifier and checkpoint mask carry padding bits.
        let mut bits = vec![u64::MAX; 9 * 3];
        bits[3..6].copy_from_slice(&[1 | 1 << 63, 1, u64::MAX]);
        bits[9..12].copy_from_slice(&[0, 0, 1]);
        bits[15..18].copy_from_slice(&[1 << 63, 1, 0]);
        bits[24..27].copy_from_slice(&[0, 2, 1 << 63]);
        let index = Candidates {
            bits,
            ..Default::default()
        };
        let checkpoints = [1, 1 << 63, 2 | 1 << 63];
        let all = [1, 3, 5, 8];
        let mut active = Active::from_slice(&all);
        inspect::record_columns();
        let mut visits = Visits::plan(&index, &active, 130, &checkpoints);
        let work = inspect::columns();
        assert!(
            work.contains(&Domain("table sparse candidates", 19)),
            "{work:?}"
        );
        assert!(work.contains(&Domain("table grouped rules", 7)), "{work:?}");
        for (rule, rows) in [
            (0, &all[..]),
            (63, &[1, 5]),
            (64, &[1, 5]),
            (65, &[8]),
            (127, &all),
            (128, &[1, 3]),
            (129, &all),
        ] {
            assert_eq!(visits.next(), Some((rule, Some(rows))));
            // A later group still owns rows removed after this one.
            active.truncate(1);
        }
        assert_eq!(visits.next(), None);
    }

    #[test]
    fn visit_storage_tracks_occupied_rules_even_across_long_empty_spans() {
        use inspect::ColumnEvent::Domain;
        let words = 4097;
        let mut index = Candidates {
            bits: vec![0; words],
            ..Default::default()
        };
        for count in [0, 1] {
            index.bits[words - 1] = count << 63;
            let active = Active::from_slice(&[0]);
            inspect::record_columns();
            let mut visits = Visits::plan(&index, &active, words * 64, &[]);
            let work = inspect::columns();
            let slots: Vec<_> = work
                .iter()
                .filter_map(|event| match event {
                    Domain("table candidate row slots" | "table candidate group slots", n) => {
                        Some(*n)
                    }
                    _ => None,
                })
                .collect();
            if count == 0 {
                assert!(slots.is_empty(), "{work:?}");
            } else {
                assert_eq!(slots.len(), 2);
                assert!(slots.iter().all(|&n| (1..=8).contains(&n)), "{work:?}");
                assert_eq!(visits.next(), Some((words * 64 - 1, Some(&[0][..]))));
            }
            assert_eq!(visits.next(), None);
        }
    }

    #[test]
    fn visits_allow_the_exact_limit_and_restart_dense_scans_at_rule_zero() {
        use inspect::ColumnEvent::Domain;
        let mut index = Candidates {
            bits: vec![0xff, 0, 0, 0, 0xff, 0],
            ..Default::default()
        };
        let active = Active::from_slice(&[0, 1]);
        inspect::record_columns();
        let sparse = Visits::plan(&index, &active, 129, &[]);
        assert!(matches!(sparse, Visits::Sparse { .. }));
        assert!(inspect::columns().contains(&Domain("table sparse candidates", 16)));
        // Exceed the limit in a later word. The earlier groups are
        // discarded without consuming any of the original active rows.
        index.bits[2] = 1;
        inspect::record_columns();
        let mut scan = Visits::plan(&index, &active, 129, &[]);
        let work = inspect::columns();
        assert!(work.contains(&Domain("table dense index", 2)), "{work:?}");
        assert!(work
            .iter()
            .any(|e| matches!(e, Domain("table candidate row slots", _))));
        assert!(!work
            .iter()
            .any(|e| matches!(e, Domain("table grouped rules", _))));
        for rule in 0..129 {
            assert_eq!(scan.next(), Some((rule, None)));
            assert_eq!(active.as_slice(), &[0, 1]);
        }
        assert_eq!(scan.next(), None);
    }

    #[test]
    fn table_root_fields_borrow_columns_while_a_whole_root_sees_the_live_header() {
        use crate::compiled::runtime::{Id, Options};
        use inspect::ColumnEvent::Domain;
        let input = Columns::new(3)
            .column("v", Column::new(Values::I64(&[10, 4, 8])))
            .column("limit", Column::new(Values::I64(&[7, 7, 7])))
            .column("nested.amount", Column::new(Values::I64(&[2, 3, 4])))
            .column("$", Column::new(Values::I64(&[40, 50, 60])));
        let plan = linked(Lookup::new(
            Mode::First,
            vec![cell("$root.v", 0)],
            vec![("v".into(), false)],
            vec![
                Rule {
                    tests: vec![test("$ > $root.limit")],
                    values: vec![cell("$root.nested.amount", 2)],
                },
                Rule {
                    tests: vec![None],
                    values: vec![cell("$root['$']", 3)],
                },
            ],
        ));
        for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
            inspect::record_columns();
            let run = plan.run_sync(
                Id::ROOT,
                Data::input(&input),
                &EvaluationContext::default(),
                Options {
                    trace,
                    enhanced,
                    ..Default::default()
                },
            );
            let log = inspect::columns();
            assert_eq!(run.failures.count(), 0);
            assert!(log.contains(&Domain("root column rows", 3)), "{log:?}");
            assert!(
                log.contains(&Domain("table predicate register", 3)),
                "{log:?}"
            );
            assert!(log.contains(&Domain("scope slots", 1)), "{log:?}");
            for (row, expected) in [2, 4, 4].into_iter().enumerate() {
                assert_eq!(
                    run.data.materialize_row(row).to_value(),
                    json!({"v":expected})
                );
            }
        }
    }

    #[test]
    fn path_header_reuses_the_probe_even_without_a_register_file() {
        use crate::compiled::runtime::layout;
        use inspect::ColumnEvent::Domain;
        let field = cell("obj.n", 0);
        let read = HeaderRead::link(&field);
        let field = field.unwrap();
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let any = |v: serde_json::Value| Leaf::Any(Rc::from([Variable::from(v)]));
        for trace in [false, true] {
            for (name, leaf, expected, borrowed) in [
                ("obj.n", any(json!(3)), json!(3), false),
                ("obj", any(json!({"n":4})), json!(4), false),
                ("other", any(json!(5)), json!(null), false),
                (
                    "obj.n",
                    Leaf::input(Column::new(Values::I64(&[6])), 1),
                    json!(6),
                    true,
                ),
                ("obj.n", any(json!(7)), json!(7), false),
            ] {
                let data = Data::one(name.into(), leaf);
                let mut faults = Faults::empty(1);
                let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, trace);
                let mut header = Header::default();
                inspect::record_columns();
                layout::record();
                let result = header.bind(&mut kernel, &data, &field, read, &[0], &Capture::Commit);
                let work = layout::counts();
                let log = inspect::columns();
                assert_eq!(faults.count(), 0);
                assert_eq!(result.materialize(0).to_value(), expected);
                assert_eq!(log.contains(&Domain("table header borrowed", 1)), borrowed);
                assert_eq!(
                    log.contains(&Domain("table full header rows", 1)),
                    !borrowed
                );
                assert!(header.complete && header.ready.capacity() == 0);
                assert_eq!(
                    work.iter()
                        .filter(|e| **e == ("Lane positions bound", 1))
                        .count(),
                    1,
                    "{work:?}"
                );
                assert!(!work.iter().any(|(op, _)| *op == "layout names hashed"));
            }
        }
    }

    #[test]
    fn borrowed_foreign_headers_recheck_direct_and_dictionary_slots() {
        use crate::compiled::runtime::{Id, Options};
        use inspect::ColumnEvent::Domain;
        use zen_expression::lane::{Decimal128, Float64, Temporal};
        let days = Temporal::date32(&[1, i32::MAX, 0]);
        let prices = Decimal128::new(&[1, i128::MAX, 0], 0);
        let ratios = Float64::new(&[1e16, f64::NAN, 0.0]);
        let program = linked(Lookup::new(
            Mode::First,
            vec![cell("value", 0)],
            vec![("hit".into(), false)],
            vec![
                Rule {
                    tests: vec![test("$ == null")],
                    values: vec![cell("0", 1)],
                },
                Rule {
                    tests: vec![None],
                    values: vec![cell("1", 2)],
                },
            ],
        ));
        for values in [
            Values::Decimal128(&prices),
            Values::Float64(&ratios),
            Values::Temporal(&days),
        ] {
            for direct in [Column::with_validity(values, &[12], 1), Column::new(values)] {
                let dict = Column::new(Values::Dict {
                    keys: &[2, 1, 0],
                    values: (&direct).into(),
                });
                for (field, reverse) in [(direct, false), (dict, true)] {
                    let columns = Columns::new(3).deferred("value", field);
                    for trace in [false, true] {
                        inspect::record_columns();
                        let run = program.run_sync(
                            Id::ROOT,
                            Data::input(&columns),
                            &EvaluationContext::default(),
                            Options {
                                trace,
                                ..Default::default()
                            },
                        );
                        let log = inspect::columns();
                        assert!(log.contains(&Domain("table header borrowed", 3)), "{log:?}");
                        assert_eq!(run.failures.count(), 0);
                        for row in 0..3 {
                            let at = if reverse { 2 - row } else { row };
                            let hit = at == 2 || (at == 0 && direct.validity.is_none());
                            assert_eq!(
                                run.data.materialize_row(row).to_value()["hit"],
                                u8::from(hit)
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn sparse_unary_cells_borrow_the_same_typed_header_with_named_reads() {
        use crate::compiled::runtime::{Id, Options};
        use inspect::ColumnEvent::Domain;
        let n = [3i64; 1024];
        let limits = [0i64; 1024];
        let mut gate = [0i64; 1024];
        for i in [3, 65, 133, 512, 1023] {
            gate[i] = 1;
        }
        let input = Columns::new(1024)
            .column("gate", Column::new(Values::I64(&gate)))
            .column("n", Column::new(Values::I64(&n)))
            .column("limit", Column::new(Values::I64(&limits)));
        for mode in [Mode::First, Mode::Collect, Mode::Ordered] {
            let mut rules: Vec<_> = (0..17)
                .map(|i| Rule {
                    tests: vec![cell("gate == 1", i), test("$ > 0 and $ < limit + n")],
                    values: vec![cell("99", 20)],
                })
                .collect();
            rules.push(Rule {
                tests: vec![None, None],
                values: vec![cell("n", 21)],
            });
            let table = Lookup::new(
                mode,
                vec![None, cell("n", 22)],
                vec![("v".into(), false)],
                rules,
            );
            assert!(table.indexes.is_empty());
            let program = linked(table);
            for trace in [false, true] {
                inspect::record_columns();
                let run = program.run_sync(
                    Id::ROOT,
                    Data::input(&input),
                    &EvaluationContext::default(),
                    Options {
                        trace,
                        ..Default::default()
                    },
                );
                let log = inspect::columns();
                assert_eq!(run.failures.count(), 0);
                assert_eq!(
                    log.iter()
                        .filter(|e| **e == Domain("table header borrowed", 1024))
                        .count(),
                    1
                );
                assert_eq!(
                    log.iter()
                        .filter(|e| **e == Domain("table predicate register", 5))
                        .count(),
                    17
                );
                assert_eq!(
                    log.iter()
                        .filter(|e| **e == Domain("table standard predicate", 1024))
                        .count(),
                    17
                );
                assert!(!log.iter().any(|e| matches!(
                    e,
                    Domain(
                        "table reference merge"
                            | "table reference owners"
                            | "table scoped predicate",
                        _
                    )
                )));
                for row in [0, 3, 1023] {
                    let output = run.data.materialize_row(row).to_value();
                    if mode == Mode::Collect {
                        assert_eq!(output, json!([{"v":3}]));
                    } else {
                        assert_eq!(output["v"], 3);
                    }
                }
            }
        }
    }

    #[test]
    fn indexed_prefix_keeps_the_last_reached_reference_even_on_a_miss() {
        use inspect::ColumnEvent::Domain;
        let input = Columns::new(4)
            .column("x", Column::new(Values::I64(&[1, 0, 1, 1])))
            .column(
                "key",
                Column::new(Values::Strs(&["outside", "v1", "v0", "v69"])),
            )
            .column("$", Column::new(Values::Strs(&["a", "b", "c", "d"])));
        let data = Data::input(&input);
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        for mode in [Mode::First, Mode::Collect] {
            let mut rules: Vec<_> = (0..70)
                .map(|i| Rule {
                    tests: vec![
                        cell("x > 0", i),
                        test(&format!("'v{}'", if i == 2 { 0 } else { i })),
                    ],
                    values: vec![cell("$", 70)],
                })
                .collect();
            rules.push(Rule {
                tests: vec![cell("$ != null", 71), None],
                values: vec![cell("$", 72)],
            });
            let table = Lookup::new(
                mode,
                vec![None, cell("key", 73)],
                vec![("v".into(), false)],
                rules,
            );
            assert!(table.indexes[1].is_some());
            for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
                let mut faults = Faults::empty(4);
                let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, enhanced);
                inspect::record_columns();
                let mut picks = table.select(&mut kernel, &data, Demand::default());
                let output = table.publish(&mut kernel, &data, &mut picks);
                let log = inspect::columns();
                assert_eq!(faults.count(), 0);
                assert_eq!(
                    log.contains(&Domain("table prefix selection", 4)),
                    !enhanced
                );
                if !enhanced {
                    assert_eq!(
                        log.iter()
                            .filter(|e| matches!(e, Domain("table standard predicate", _)))
                            .count(),
                        2
                    );
                    assert!(log
                        .iter()
                        .any(|e| matches!(e, Domain("table sparse candidates", _))));
                }
                for (row, key) in ["outside", "b", "v0", "v69"].into_iter().enumerate() {
                    let value = json!({"v":key});
                    let expected = if mode == Mode::Collect {
                        let count = [1, 1, 3, 2][row];
                        json!(vec![value; count])
                    } else {
                        value
                    };
                    assert_eq!(output.materialize_row(row).to_value(), expected);
                }
                if trace && mode == Mode::First {
                    // Rule 2 has only an already-consumed row. Rule 69
                    // must still issue for the remaining candidate.
                    assert_eq!(picks.hits, [vec![70], vec![70], vec![0], vec![69]]);
                }
            }
        }
    }

    #[test]
    fn failed_headers_leave_previous_rows_live_for_later_header_expressions() {
        use crate::compiled::runtime::{Id, Options};
        let table = linked(Lookup::new(
            Mode::First,
            vec![
                cell("n", 0),
                cell("m == 0 ? 1 + {} : m", 1),
                cell("$ + 1", 2),
            ],
            vec![("v".into(), false)],
            vec![
                Rule {
                    tests: vec![test("> 0"), test("> 50"), None],
                    values: vec![cell("99", 3)],
                },
                Rule {
                    tests: vec![None, None, test(">= 0")],
                    values: vec![cell("$", 4)],
                },
            ],
        ));
        let columns = Columns::new(4)
            .column("n", Column::new(Values::I64(&[1, 0, 2, 4])))
            .column("m", Column::new(Values::I64(&[0, 55, 3, 60])));
        let rows: Rc<[usize]> = Rc::from([3, 1, 0, 2]);
        let data = Data::input(&columns).pick(&rows);
        for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
            let run = table.run_sync(
                Id::ROOT,
                data.clone(),
                &EvaluationContext::default(),
                Options {
                    trace,
                    enhanced,
                    ..Default::default()
                },
            );
            assert_eq!(run.failures.count(), 0);
            for (row, expected) in [99, 1, 2, 4].into_iter().enumerate() {
                assert_eq!(run.data.materialize_row(row).to_value()["v"], expected);
            }
        }
    }

    #[test]
    fn same_header_after_a_scoped_test_restores_previous_member_reads() {
        use crate::compiled::runtime::{Id, Options};
        let table = linked(Lookup::new(
            Mode::First,
            vec![cell("obj", 0), None],
            vec![("v".into(), false)],
            vec![
                Rule {
                    tests: vec![test("$.n > 0"), cell("$.n == 0", 1)],
                    values: vec![cell("1", 2)],
                },
                Rule {
                    tests: vec![test("value = $; value.n > 8"), None],
                    values: vec![cell("2", 3)],
                },
                Rule {
                    tests: vec![None, cell("$.n > 0", 4)],
                    values: vec![cell("$.n", 5)],
                },
            ],
        ));
        let objects: [Variable; 2] = [json!({"n":3}).into(), json!({"n":5}).into()];
        let columns = Columns::new(2).column("obj", Column::new(Values::Any(&objects)));
        for trace in [false, true] {
            let run = table.run_sync(
                Id::ROOT,
                Data::input(&columns),
                &EvaluationContext::default(),
                Options {
                    trace,
                    enhanced: true,
                    ..Default::default()
                },
            );
            assert_eq!(run.failures.count(), 0);
            assert_eq!(run.data.materialize_row(0).to_value(), json!({"v":3}));
            assert_eq!(run.data.materialize_row(1).to_value(), json!({"v":5}));
        }
    }

    #[test]
    fn a_draw_before_an_indexable_key_runs_once_per_reached_rule() {
        use zen_expression::context::Pinned;
        let draw = cell("rand(100) >= 0", 1);
        let site = draw
            .as_ref()
            .unwrap()
            .program
            .as_ref()
            .unwrap()
            .lane()
            .program()
            .steps
            .iter()
            .find_map(|step| match &step.op {
                zen_expression::lane::Op::Call { draw, .. } => Some(*draw),
                _ => None,
            })
            .unwrap();
        let table = Lookup::new(
            Mode::First,
            vec![None, None, cell("n", 2)],
            vec![("v".into(), false)],
            (0..10)
                .map(|i| Rule {
                    tests: vec![cell("x > 0", 0), draw.clone(), test(&i.to_string())],
                    values: vec![cell("$", 3)],
                })
                .collect(),
        );
        assert!(table.indexes.is_empty());
        let fresh = || {
            EvaluationContext::new(Pinned {
                seed: Some(91),
                ..Default::default()
            })
        };
        let mut runner = LaneRunner::new();
        for x in [0, 1] {
            let xs = [x];
            let columns = Columns::new(1)
                .column("x", Column::new(Values::I64(&xs)))
                .column("n", Column::new(Values::I64(&[4])));
            let data = Data::input(&columns);
            for trace in [false, true] {
                let context = fresh();
                let expected = fresh();
                let mut faults = Faults::empty(1);
                let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, true);
                let mut picks = table.select(&mut kernel, &data, Demand::default());
                let result = table.publish(&mut kernel, &data, &mut picks);
                if x == 1 {
                    for _ in 0..5 {
                        expected.next_u64(0, site);
                    }
                    assert_eq!(result.materialize_row(0).to_value(), json!({"v":4}));
                } else {
                    assert_eq!(result.materialize_row(0).to_value(), json!(null));
                }
                assert_eq!(context.next_u64(0, site), expected.next_u64(0, site));
                assert_eq!(faults.count(), 0);
            }
        }
    }

    #[test]
    fn invalid_codes_require_ordered_evaluation_only_on_affected_rows() {
        use inspect::ColumnEvent::Domain;
        use zen_expression::lane::Dictionary;
        let rules = (0..10)
            .map(|i| Rule {
                tests: vec![(i == 0).then(|| Cell::invalid(41)), test(&i.to_string())],
                values: vec![cell("1", 42)],
            })
            .collect();
        let table = Lookup::new(
            Mode::Ordered,
            vec![None, cell("n", 0)],
            vec![("v".into(), false)],
            rules,
        );
        let dictionary = Column::new(Values::I64(&[9]));
        let columns = Columns::new(4).column(
            "n",
            Column::new(Values::Dict {
                keys: &[0, -1, 11, 0],
                values: Dictionary::Column(&dictionary),
            }),
        );
        let data = Data::input(&columns);
        let mut runner = LaneRunner::new();
        let context = EvaluationContext::default();
        let mut faults = Faults::empty(4);
        let mut kernel = Kernel::new(&context, &mut runner, &mut faults, true, false);
        inspect::record_columns();
        let mut picks = table.select(&mut kernel, &data, Demand::default());
        let output = table.publish(&mut kernel, &data, &mut picks);
        let log = inspect::columns();
        assert_eq!(
            log.iter()
                .filter(|e| **e == Domain("table invalid dictionary code", 1))
                .count(),
            2
        );
        assert_eq!(faults.count(), 2);
        for row in [1, 2] {
            assert_eq!(faults[row].as_ref().unwrap().stage, 41);
        }
        for row in [0, 3] {
            assert_eq!(output.materialize_row(row).to_value()["v"], 1);
        }
    }

    #[test]
    fn linked_lookup_demands_a_writer_only_for_consumed_cells() {
        use crate::compiled::runtime::{
            Body, Condition, Id, Need, Observation, Op, Options, Program, Site, Slot, Step, Write,
        };

        let table = Lookup::new(
            Mode::Ordered,
            vec![None],
            vec![("answer".into(), false)],
            vec![
                Rule {
                    tests: vec![cell("n > 0", 0)],
                    values: vec![cell("rate + 1", 1)],
                },
                Rule {
                    tests: vec![None],
                    values: vec![cell("0", 2)],
                },
            ],
        );
        let mut lookup = Step::new(Slot(0), Slot(1), Op::Lookup(Arc::new(table)));
        lookup.observation = Observation::Transition(Site(7));
        lookup.action.publish.mode = Write::Assign;
        lookup.action.needs.push(Need {
            any: vec![Condition::Cell(0, 0)],
            targets: vec![Id(1)],
        });
        let mut writer = Step::compute(
            Slot(0),
            Slot(1),
            LaneProgram::standard("10 / n").unwrap(),
            vec!["rate".into()],
        );
        writer.observation = Observation::Transition(Site(9));
        writer.action.publish.mode = Write::Assign;
        let program = Program::link(vec![
            Body {
                steps: vec![lookup],
                result: Slot(1),
            },
            Body {
                steps: vec![writer],
                result: Slot(1),
            },
        ]);
        let columns = Columns::new(3).column("n", Column::new(Values::I64(&[2, 0, 5])));
        for trace in [false, true] {
            use inspect::ColumnEvent::{Domain, Trace};
            inspect::record_columns();
            let run = program.run_sync(
                Id::ROOT,
                Data::input(&columns),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Options::default()
                },
            );
            let log = inspect::columns();
            assert!(log.contains(&Domain("table cell ids", 3)));
            assert_eq!(log.contains(&Domain("table rule ids", 3)), trace);
            assert_eq!(log.contains(&Trace("trace table writes", 3)), trace);
            assert!(!log
                .iter()
                .any(|event| matches!(event, Trace("trace table passes", _))));
            assert!(run.failures.iter().all(Option::is_none));
            assert_eq!(
                run.data.materialize_row(0).to_value(),
                json!({"n":2,"rate":5,"answer":6})
            );
            assert_eq!(
                run.data.materialize_row(1).to_value(),
                json!({"n":0,"answer":0})
            );
            assert_eq!(
                run.data.materialize_row(2).to_value(),
                json!({"n":5,"rate":2,"answer":3})
            );
            if trace {
                let sites = |row: usize| {
                    run.events[row]
                        .iter()
                        .map(|event| event.site)
                        .collect::<Vec<_>>()
                };
                assert_eq!(sites(0), vec![Site(9), Site(7)]);
                assert_eq!(sites(1), vec![Site(7)]);
                assert_eq!(run.events[2][1].facts[0].cells, vec![(0, 0)]);
            }
        }
    }

    #[test]
    fn classified_hits_wait_for_each_record_and_keep_original_cell_positions() {
        use inspect::ColumnEvent::Domain;
        let mut rules = vec![Rule {
            tests: vec![test("7")],
            values: vec![
                cell("n", 1),
                cell("n == 1 ? 1 + {} : n + 100", 2),
                cell("n == 2 ? 1 + {} : n + 200", 3),
            ],
        }];
        for key in ["7", "8", "9", "10", "11", "12", "13", ""] {
            rules.push(Rule {
                tests: vec![if key.is_empty() { None } else { test(key) }],
                values: vec![cell("n + 10", 4), cell("null", 5), cell("9", 6)],
            });
        }
        let table = Lookup::new(
            Mode::First,
            vec![cell("k", 0)],
            ["a", "b", "c"].map(|key| (key.into(), false)).to_vec(),
            rules,
        );
        assert!(table.plans.iter().all(|p| p.classified));
        let columns = Columns::new(6)
            .column("k", Column::new(Values::I64(&[7, 7, 7, 7, 99, 8])))
            .column("n", Column::new(Values::I64(&[0, 1, 2, 3, 4, 5])));
        let data = Data::input(&columns);
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
            let mut faults = Faults::empty(6);
            let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, enhanced);
            inspect::record_columns();
            let mut picks = table.select(&mut kernel, &data, Demand::default());
            let output = table.publish(&mut kernel, &data, &mut picks);
            let log = inspect::columns();
            let work = |label| {
                log.iter()
                    .filter_map(|e| match e {
                        Domain(name, rows) if *name == label => Some(*rows),
                        _ => None,
                    })
                    .sum::<usize>()
            };
            assert_eq!(work("table classified hits"), if enhanced { 0 } else { 8 });
            assert_eq!(work("table predicate flags"), if enhanced { 6 } else { 0 });
            assert_eq!(work("table aligned field rows"), 12);
            assert_eq!(work("table rejection"), 2);
            assert!(!faults.any());
            for (row, rule) in [0, 1, 1, 0, 8, 2].into_iter().enumerate() {
                let expected = if rule == 0 {
                    json!({"a":row,"b":100+row,"c":200+row})
                } else {
                    json!({"a":10+row,"b":null,"c":9})
                };
                assert_eq!(output.materialize_row(row).to_value(), expected);
                if trace {
                    assert_eq!(picks.hits[row], [rule]);
                    assert_eq!(picks.cells[row], [(rule, 0), (rule, 1), (rule, 2)]);
                }
            }
        }
    }

    #[test]
    fn classified_keys_follow_lane_for_missing_null_and_mixed_types() {
        use inspect::ColumnEvent::Domain;
        let mut rules: Vec<_> = ["'abc'", "1", "true", "null", "'1'", "0", "2", "3"]
            .iter()
            .enumerate()
            .map(|(i, key)| Rule {
                tests: vec![test(key)],
                values: vec![cell(&i.to_string(), i + 1)],
            })
            .collect();
        rules.push(Rule {
            tests: vec![None],
            values: vec![cell("99", 9)],
        });
        let table = Lookup::new(
            Mode::First,
            vec![cell("k", 0)],
            vec![("v".into(), false)],
            rules,
        );
        let mut scan = table.clone();
        scan.indexes.clear();
        let keys = [
            json!("abc").into(),
            json!(1).into(),
            json!(true).into(),
            Variable::Null,
            json!("1").into(),
            json!("hidden").into(),
        ];
        let mut runner = LaneRunner::new();
        let context = EvaluationContext::default();
        for columns in [
            Columns::new(6).column(
                "k",
                Column::with_validity(Values::Any(&keys), &[0b11111], 0),
            ),
            Columns::new(6).column("n", Column::new(Values::I64(&[1; 6]))),
            Columns::new(6).column(
                "k",
                Column::new(Values::Strs(&["abc", "1", "z", "", "abc", "1"])),
            ),
        ] {
            let data = Data::input(&columns);
            let mut run = |table: &Lookup| {
                let mut faults = Faults::empty(6);
                let mut kernel = Kernel::new(&context, &mut runner, &mut faults, true, false);
                inspect::record_columns();
                let mut picks = table.select(&mut kernel, &data, Demand::default());
                let output = table.publish(&mut kernel, &data, &mut picks);
                assert!(!faults.any());
                let rows: Vec<_> = (0..6)
                    .map(|i| output.materialize_row(i).to_value())
                    .collect();
                ((rows, picks.hits, picks.cells), inspect::columns())
            };
            let (actual, log) = run(&table);
            assert_eq!(actual, run(&scan).0);
            assert!(log
                .iter()
                .any(|e| matches!(e, Domain("table classified hits", _))));
            assert!(!log
                .iter()
                .any(|e| matches!(e, Domain("table predicate flags", _))));
        }
    }

    #[test]
    fn ordered_single_cell_takes_only_consumed_rows_after_a_blank_hit() {
        use inspect::ColumnEvent::Domain;
        let mut rules = vec![Rule {
            tests: vec![test("1")],
            values: vec![None],
        }];
        rules.extend((1..=8).map(|i| Rule {
            tests: vec![test(&i.to_string())],
            values: vec![cell(&i.to_string(), i)],
        }));
        let table = Lookup::new(
            Mode::Ordered,
            vec![cell("n", 0)],
            vec![("v".into(), false)],
            rules,
        );
        let columns = Columns::new(4).column("n", Column::new(Values::I64(&[1, 2, 1, 9])));
        let data = Data::input(&columns);
        let mut runner = LaneRunner::new();
        let context = EvaluationContext::default();
        for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
            let mut faults = Faults::empty(4);
            let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, enhanced);
            inspect::record_columns();
            let demand = Demand {
                hits: true,
                cells: true,
            };
            let mut picks = table.select(&mut kernel, &data, demand);
            let log = inspect::columns();
            assert_eq!(picks.hits, [vec![0, 1], vec![2], vec![0, 1], vec![]]);
            assert_eq!(
                picks.cells,
                [vec![(1, 0)], vec![(2, 0)], vec![(1, 0)], vec![]]
            );
            assert!(log.contains(&Domain("table whole cell rows", 2)));
            assert!(log.contains(&Domain("table whole cell rows", 1)));
            assert_eq!(log.contains(&Domain("table predicate flags", 4)), enhanced);
            let output = table.publish(&mut kernel, &data, &mut picks);
            assert!(!faults.any());
            assert_eq!(
                output.materialize_row(3).to_value(),
                json!({"n":9,"v":null})
            );
        }
    }

    #[test]
    fn first_hits_share_one_row_mapping_for_disjoint_outputs() {
        let table = Lookup::new(
            Mode::First,
            vec![cell("n", 0)],
            vec![("a.x".into(), false), ("b".into(), false)],
            vec![
                Rule {
                    tests: vec![test("> 0")],
                    values: vec![cell("n", 1), cell("null", 2)],
                },
                Rule {
                    tests: vec![test("< 0")],
                    values: vec![cell("0", 3), cell("n", 4)],
                },
            ],
        );
        assert!(table.independent.is_some());
        let columns = Columns::new(4).column("n", Column::new(Values::I64(&[2, -1, 0, 3])));
        let data = Data::input(&columns);
        let ctx = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let mut errors = Faults::empty(4);
        let mut kernel = Kernel::new(&ctx, &mut runner, &mut errors, true, true);
        let mut picks = table.select(&mut kernel, &data, Demand::default());
        let output = table.publish(&mut kernel, &data, &mut picks);
        assert_eq!(
            output.materialize_row(0).to_value(),
            json!({"a":{"x":2},"b":null})
        );
        assert_eq!(
            output.materialize_row(1).to_value(),
            json!({"a":{"x":0},"b":-1})
        );
        assert_eq!(output.materialize_row(2).to_value(), json!(null));
        assert_eq!(
            output.materialize_row(3).to_value(),
            json!({"a":{"x":3},"b":null})
        );
        assert_eq!(picks.cells[1], vec![(1, 0), (1, 1)]);
        for keys in [["a", "a.x"], ["a.x", "a"], ["b", "b"]] {
            let outputs = keys.map(|k| (k.into(), false)).to_vec();
            assert!(Lookup::new(Mode::First, vec![], outputs, vec![])
                .independent
                .is_none());
        }
    }

    #[test]
    fn ordered_cells_wait_for_inputs_and_preserve_partial_hits() {
        let table = Lookup::new(
            Mode::Ordered,
            vec![cell("n", 0)],
            vec![
                ("base".into(), false),
                ("second".into(), false),
                ("all".into(), true),
            ],
            vec![
                Rule {
                    tests: vec![test("> 1")],
                    values: vec![cell("extra + n", 1), None, cell("base + 1", 2)],
                },
                Rule {
                    tests: vec![test("> 0")],
                    values: vec![cell("100 / (n - 2) > 0", 3), cell("base", 4), cell("n", 5)],
                },
            ],
        );
        let columns = Columns::new(3).column("n", Column::new(Values::I64(&[2, 0, 1])));
        let data = Data::input(&columns);
        let ctx = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let mut errors = Faults::empty(3);
        let mut kernel = Kernel::new(&ctx, &mut runner, &mut errors, true, true);
        let picks = table.select(&mut kernel, &data, Demand::default());
        assert_eq!(picks.hits, vec![vec![0, 1], vec![], vec![1]]);
        assert_eq!(picks.cells[0], vec![(0, 0), (0, 2), (1, 1), (1, 2)]);
        assert_eq!(picks.passes, vec![vec![1, 1], vec![0, 0], vec![0, 1]]);
        let at: Rc<[usize]> = Rc::from([1, 0]);
        let mut part = data.pick(&at);
        part.write(
            "extra".into(),
            Leaf::Any(vec![json!(42).into(), json!(10).into()].into()),
        );
        let mut picked = picks.pick(&at);
        let mut errors = Faults::empty(2);
        let mut kernel = Kernel::new(&ctx, &mut runner, &mut errors, true, true);
        let out = table.publish(&mut kernel, &part, &mut picked);
        assert!(errors.iter().all(Option::is_none));
        assert_eq!(
            out.materialize_row(0).to_value(),
            json!({
                "n":0,"extra":42,"base":null,"second":null,"all":[]
            })
        );
        assert_eq!(
            out.materialize_row(1).to_value(),
            json!({
                "n":2,"extra":10,"base":12,"second":12,"all":[13,2]
            })
        );
        assert_eq!(
            picked.writes[1]
                .iter()
                .map(|(k, _)| k.as_ref())
                .collect::<Vec<_>>(),
            ["base", "second", "all"]
        );
    }

    #[test]
    fn trial_faults_reuse_one_mask_without_publishing_failures() {
        use inspect::ColumnEvent::Domain;
        let mut numbers = [1; 67];
        for row in [0, 64, 66] {
            numbers[row] = 0;
        }
        let columns = Columns::new(numbers.len()).column("n", Column::new(Values::I64(&numbers)));
        let data = Data::input(&columns);
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        for mode in [Mode::First, Mode::Collect] {
            let table = Lookup::new(
                mode,
                vec![None, cell("n == 0 ? 1 + {} : n", 0)],
                vec![("v".into(), false), ("ok".into(), false)],
                vec![
                    Rule {
                        tests: vec![cell("n == 0 ? 1 + {} : false", 1), None],
                        values: vec![],
                    },
                    Rule {
                        tests: vec![None, test("> 1")],
                        values: vec![],
                    },
                    Rule {
                        tests: vec![None, None],
                        values: vec![cell("17", 2), cell("10 / n > 0", 3)],
                    },
                    Rule {
                        tests: vec![cell("n == 0", 4), None],
                        values: vec![Some(Cell::invalid(5))],
                    },
                    Rule {
                        tests: vec![cell("n == 0", 6), None],
                        values: vec![cell("42", 7)],
                    },
                ],
            );
            for (trace, enhanced, prior) in [
                (false, false, false),
                (true, false, true),
                (true, true, false),
            ] {
                let mut faults = Faults::empty(data.rows);
                let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, enhanced);
                if prior {
                    kernel.fail(64, 23, IsolateError::ValueCastError, &Capture::Commit);
                }
                inspect::record_columns();
                let mut picks = table.select(&mut kernel, &data, Demand::default());
                let out = table.publish(&mut kernel, &data, &mut picks);
                let log = inspect::columns();
                let count = |event| log.iter().filter(|e| **e == event).count();
                assert_eq!(count(Domain("table rejection words", 2)), 1, "{log:?}");
                // Predicate, computed header, late atomic value, invalid value.
                assert_eq!(
                    count(Domain("table rejection", 1)),
                    if prior { 8 } else { 12 }
                );
                assert!(!log.iter().any(|event| matches!(
                    event,
                    Domain(
                        "failure storage allocated" | "failure storage reused" | "failure recorded",
                        _
                    )
                )));
                assert_eq!(faults.count(), usize::from(prior));
                for (row, number) in numbers.iter().enumerate() {
                    if prior && row == 64 {
                        assert_eq!(faults[row].as_ref().unwrap().stage, 23);
                        assert!(picks.hits[row].is_empty());
                        continue;
                    }
                    let (rule, value) = if *number == 0 {
                        (4, json!({"v":42}))
                    } else {
                        (2, json!({"v":17,"ok":true}))
                    };
                    let expected = if mode == Mode::Collect {
                        json!([value])
                    } else {
                        value
                    };
                    assert_eq!(out.materialize_row(row).to_value(), expected);
                    if trace {
                        assert_eq!(picks.hits[row], [rule]);
                    }
                }
            }
        }
    }

    #[test]
    fn unary_cast_faults_require_a_reached_ordered_cell() {
        let flags = [
            Variable::Bool(true),
            Variable::Bool(false),
            Variable::Null,
            Variable::Number(1.into()),
            Variable::Null,
        ];
        let input = Columns::new(5)
            .column("gate", Column::new(Values::I64(&[1, 1, 1, 1, 0])))
            .column("flag", Column::new(Values::Any(&flags)));
        let data = Data::input(&input);
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        for mode in [Mode::First, Mode::Collect, Mode::Ordered] {
            let table = Lookup::new(
                mode,
                vec![None, cell("flag", 2)],
                vec![("ok".into(), false)],
                vec![Rule {
                    tests: vec![cell("gate > 0", 1), cell("$", 3)],
                    values: vec![cell("true", 4)],
                }],
            );
            for enhanced in [false, true] {
                let mut faults = Faults::empty(5);
                let mut kernel = Kernel::new(&context, &mut runner, &mut faults, true, enhanced);
                let picks = table.select(&mut kernel, &data, Demand::default());
                assert_eq!(picks.hits[0], [0]);
                assert!(picks.hits[1..].iter().all(Vec::is_empty));
                for row in 0..5 {
                    let cast = mode == Mode::Ordered && matches!(row, 2 | 3);
                    assert_eq!(faults[row].as_ref().map(|f| f.stage), cast.then_some(3));
                }
                if enhanced {
                    assert_eq!(picks.passes, [vec![3], vec![1], vec![1], vec![1], vec![0]]);
                }
            }
        }
    }

    #[test]
    fn enhanced_ordered_probes_reject_only_unreached_faults_in_a_shared_issue() {
        use inspect::ColumnEvent::Domain;
        let table = Lookup::new(
            Mode::Ordered,
            vec![None, None, cell("m == 0 ? 1 + {} : m", 5)],
            vec![("v".into(), false)],
            vec![
                Rule {
                    tests: vec![
                        cell("gate > 0", 1),
                        cell("n == 0 ? 1 + {} : true", 3),
                        test("> 0"),
                    ],
                    values: vec![cell("7", 6)],
                },
                Rule {
                    tests: vec![None, None, None],
                    values: vec![cell("8", 7)],
                },
            ],
        );
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        for live_fault in [false, true] {
            let n = [0, if live_fault { 0 } else { 1 }, 1, 1];
            let input = Columns::new(4)
                .column("gate", Column::new(Values::I64(&[0, 1, 0, 1])))
                .column("n", Column::new(Values::I64(&n)))
                .column("m", Column::new(Values::I64(&n)));
            let data = Data::input(&input);
            for enhanced in [false, true] {
                let mut faults = Faults::empty(4);
                let mut kernel = Kernel::new(&context, &mut runner, &mut faults, true, enhanced);
                inspect::record_columns();
                let mut picks = table.select(&mut kernel, &data, Demand::default());
                let out = table.publish(&mut kernel, &data, &mut picks);
                let log = inspect::columns();
                let count = |event| log.iter().filter(|e| **e == event).count();
                // The enhanced standard diagnostic shares its single issue
                // with reached rows, including when both groups fault.
                assert_eq!(
                    count(Domain("table standard predicate", 4)),
                    1 + usize::from(enhanced)
                );
                assert_eq!(
                    count(Domain("table rejection", 1)),
                    if enhanced { 2 } else { 0 }
                );
                assert_eq!(
                    count(Domain("table rejection words", 1)),
                    usize::from(enhanced)
                );
                assert_eq!(
                    count(Domain("failure storage allocated", 4)),
                    usize::from(live_fault)
                );
                assert_eq!(faults.count(), usize::from(live_fault));
                if live_fault {
                    assert_eq!(faults[1].as_ref().unwrap().stage, 3);
                } else {
                    assert_eq!(out.materialize_row(1).to_value()["v"], 7);
                }
                if enhanced {
                    assert_eq!(picks.passes[0][0], 0);
                    assert_eq!(picks.passes[2][0], 6);
                    assert_eq!(picks.passes[3][0], 7);
                }
                for (row, value) in [(0, 8), (2, 8), (3, 7)] {
                    assert_eq!(out.materialize_row(row).to_value()["v"], value);
                }
            }
        }
    }

    #[test]
    fn failed_candidate_cannot_win_or_leak_a_value() {
        let columns = Columns::new(3).column("n", Column::new(Values::I64(&[2, 0, -1])));
        let data = Data::input(&columns);
        let ctx = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        for mode in [Mode::First, Mode::Collect, Mode::Ordered] {
            let table = Lookup::new(
                mode,
                vec![cell("n", 0)],
                vec![("x".into(), false), ("ok".into(), false)],
                vec![
                    Rule {
                        tests: vec![test(">= 0")],
                        values: vec![cell("10", 1), cell("10 / n > 0", 2)],
                    },
                    Rule {
                        tests: vec![test(">= 0")],
                        values: vec![cell("20", 3), None],
                    },
                ],
            );
            let mut errors = Faults::empty(3);
            let mut kernel = Kernel::new(&ctx, &mut runner, &mut errors, true, false);
            let mut picks = table.select(&mut kernel, &data, Demand::default());
            let out = table.publish(&mut kernel, &data, &mut picks);
            if mode == Mode::Ordered {
                assert_eq!(errors[1].as_ref().unwrap().stage, 2);
                assert_eq!(
                    out.materialize_row(2).to_value(),
                    json!({"n":-1,"x":null,"ok":null})
                );
            } else {
                assert!(errors.iter().all(Option::is_none));
                assert_eq!(picks.hits[1], vec![1]);
                assert_eq!(picks.cells[1], vec![(1, 0)]);
                if mode == Mode::First {
                    assert_eq!(out.materialize_row(0).to_value(), json!({"x":10,"ok":true}));
                    assert_eq!(out.materialize_row(1).to_value(), json!({"x":20}));
                    assert_eq!(out.materialize_row(2).to_value(), json!(null));
                } else {
                    assert_eq!(
                        out.materialize_row(0).to_value(),
                        json!([{"x":10,"ok":true},{"x":20}])
                    );
                    assert_eq!(out.materialize_row(1).to_value(), json!([{"x":20}]));
                    assert_eq!(out.materialize_row(2).to_value(), json!([]));
                }
            }
        }
    }

    #[test]
    fn indexed_mixed_columns_keep_the_first_record_and_all_repeated_cells() {
        let mut rules: Vec<_> = (0..9)
            .map(|i| Rule {
                tests: vec![test(&i.to_string())],
                values: vec![cell("n * 2", 1), cell("n", 2)],
            })
            .collect();
        rules.push(Rule {
            tests: vec![None],
            values: vec![cell("99", 3), cell("0", 4)],
        });
        let table = Lookup::new(
            Mode::First,
            vec![cell("n", 0)],
            vec![("first".into(), false), ("all".into(), true)],
            rules,
        );
        assert!(table.indexes[0].is_some());
        let columns = Columns::new(3).column("n", Column::new(Values::I64(&[5, 10, 8])));
        let data = Data::input(&columns);
        let ctx = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        for trace in [false, true] {
            let mut errors = Faults::empty(3);
            let mut kernel = Kernel::new(&ctx, &mut runner, &mut errors, trace, false);
            let mut picks = table.select(&mut kernel, &data, Demand::default());
            let out = table.publish(&mut kernel, &data, &mut picks);
            assert!(errors.iter().all(Option::is_none));
            if trace {
                assert_eq!(picks.hits, vec![vec![5, 9], vec![9], vec![8, 9]]);
            } else {
                assert!(picks.hits.is_empty() && picks.cells.is_empty());
            }
            assert!(picks.passes.is_empty() && picks.writes.is_empty());
            assert_eq!(
                out.materialize_row(0).to_value(),
                json!({"first":10,"all":[5,0]})
            );
            assert_eq!(
                out.materialize_row(1).to_value(),
                json!({"first":99,"all":[0]})
            );
            assert_eq!(
                out.materialize_row(2).to_value(),
                json!({"first":16,"all":[8,0]})
            );
        }
    }

    #[test]
    fn repeated_collect_destinations_keep_the_first_live_insertion_slot() {
        use crate::compiled::runtime::Domain;
        let value = |text| cell(text, 0);
        let table = Lookup::new(
            Mode::Collect,
            vec![None],
            vec![
                ("p.x".into(), false),
                ("z".into(), false),
                ("p.x".into(), false),
            ],
            vec![
                Rule {
                    tests: vec![None],
                    values: vec![value("n"), value("1"), value("null")],
                },
                Rule {
                    tests: vec![value("n > 1")],
                    values: vec![None, value("2"), value("n + 1")],
                },
            ],
        );
        let cols = Columns::new(2).column("n", Column::new(Values::I64(&[3, 1])));
        let data = Data::input(&cols);
        let ctx = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let mut errors = Faults::empty(2);
        let mut kernel = Kernel::new(&ctx, &mut runner, &mut errors, true, true);
        let mut picks = table.select(&mut kernel, &data, Demand::default());
        let result = table.publish(&mut kernel, &data, &mut picks);
        assert!(errors.iter().all(Option::is_none));
        let records = result.materialize_field("").records().unwrap();
        assert_eq!(records.offsets(), [0, 2, 3]);
        let (opened, bad) = Domain::open(&result, "", false);
        assert!(bad.is_empty());
        let values = opened.items.materialize_field("p.x");
        assert!(values.present_at(0));
        assert_eq!(values.materialize(0), Variable::Null);
        assert_eq!(values.materialize(1).to_value(), 4);
        assert_eq!(
            serde_json::to_string(&result.materialize_row(0)).unwrap(),
            r#"[{"p":{"x":null},"z":1},{"z":2,"p":{"x":4}}]"#
        );
    }

    #[test]
    fn unreachable_header_probe_preserves_the_live_reference_and_the_next_match() {
        use inspect::ColumnEvent::Trace;
        let table = Lookup::new(
            Mode::Ordered,
            vec![cell("n", 0), cell("m", 1), None],
            vec![("answer".into(), false)],
            vec![
                Rule {
                    tests: vec![test("> 5"), test("> 0"), None],
                    values: vec![cell("1", 2)],
                },
                Rule {
                    tests: vec![None, None, cell("$ == n", 3)],
                    values: vec![cell("2", 4)],
                },
            ],
        );
        let input = Columns::new(2)
            .column("n", Column::new(Values::I64(&[1, 8])))
            .column("m", Column::new(Values::I64(&[9, 9])));
        let data = Data::input(&input);
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        for (trace, enhanced) in [(false, true), (true, true), (true, false), (false, false)] {
            let mut faults = Faults::empty(2);
            inspect::record_columns();
            let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, enhanced);
            let mut picks = table.select(&mut kernel, &data, Demand::default());
            assert!(picks.writes.is_empty());
            let result = table.publish(&mut kernel, &data, &mut picks);
            let log = inspect::columns();
            assert_eq!(
                log.contains(&Trace("trace table passes", 2)),
                trace && enhanced
            );
            assert_eq!(
                log.contains(&Trace("trace table header probes", 1)),
                trace && enhanced
            );
            assert_eq!(log.contains(&Trace("trace table writes", 2)), trace);
            assert_eq!(result.materialize_row(0).to_value()["answer"], 2);
            assert_eq!(result.materialize_row(1).to_value()["answer"], 1);
            assert_eq!(faults.count(), 0);
            if trace && enhanced {
                assert_eq!(picks.passes, [vec![6, 7], vec![7, 3]]);
            } else {
                assert!(picks.passes.is_empty());
            }
            if !trace {
                assert!(picks.cells.is_empty() && picks.hits.is_empty() && picks.writes.is_empty());
            }
        }
    }

    #[test]
    fn failed_lazy_writer_rebases_ordered_work_without_reselecting() {
        use crate::compiled::runtime::{
            Body, Id, Observation, Op, Options, Program, Site, Slot, Step, Write,
        };
        use inspect::ColumnEvent::{Domain, Trace, Visit};
        let table = Lookup::new(
            Mode::Ordered,
            vec![None],
            vec![("answer".into(), false), ("extra".into(), true)],
            vec![
                Rule {
                    tests: vec![cell("n > 0", 0)],
                    values: vec![cell("rate + 1", 1), cell("answer * 2", 2)],
                },
                Rule {
                    tests: vec![None],
                    values: vec![cell("0", 3), cell("answer + 3", 4)],
                },
            ],
        );
        let mut lookup = Step::new(Slot(0), Slot(1), Op::Lookup(Arc::new(table)));
        lookup.action.publish.mode = Write::Assign;
        lookup.observation = Observation::Transition(Site(5));
        for condition in [Condition::Hit(0), Condition::Cell(0, 0)] {
            lookup.action.needs.push(Need {
                any: vec![condition],
                targets: vec![Id(1)],
            });
        }
        let mut writer = Step::compute(
            Slot(0),
            Slot(1),
            LaneProgram::standard("n == 2 ? 1 + {} : n").unwrap(),
            vec!["rate".into()],
        );
        writer.action.publish.mode = Write::Assign;
        writer.observation = Observation::Transition(Site(7));
        let program = Program::link(vec![
            Body {
                steps: vec![lookup],
                result: Slot(1),
            },
            Body {
                steps: vec![writer],
                result: Slot(1),
            },
        ]);
        let columns = Columns::new(4).column("n", Column::new(Values::I64(&[2, 3, 0, 4])));
        for (trace, enhanced) in [(false, false), (true, true), (true, false), (false, true)] {
            inspect::record_columns();
            let result = program.run_sync(
                Id::ROOT,
                Data::input(&columns),
                &EvaluationContext::default(),
                Options {
                    trace,
                    enhanced,
                    ..Default::default()
                },
            );
            let log = inspect::columns();
            assert_eq!(log.iter().filter(|e| matches!(e, Visit { .. })).count(), 1);
            assert!(log.contains(&Visit {
                target: Id(1),
                rows: vec![0, 1, 3]
            }));
            assert!(log.contains(&Domain("table rule ids", 4)));
            assert!(log.contains(&Domain("table cell ids", 4)));
            assert_eq!(
                log.contains(&Trace("trace table passes", 4)),
                trace && enhanced
            );
            assert_eq!(log.contains(&Trace("trace table writes", 3)), trace);
            assert_eq!(result.failures.count(), 1);
            assert_eq!(result.failures[0].as_ref().unwrap().site, Some(Site(7)));
            for (row, answer, extra) in [
                (1, 4, json!([8, 7])),
                (2, 0, json!([3])),
                (3, 5, json!([10, 8])),
            ] {
                let data = result.data.materialize_row(row).to_value();
                assert_eq!(data["answer"], answer);
                assert_eq!(data["extra"], extra);
                if trace {
                    let fact = &result.events[row].last().unwrap().facts[0];
                    assert_eq!(fact.hits, if row == 2 { vec![1] } else { vec![0, 1] });
                    assert_eq!(fact.writes[0].1.to_value(), answer);
                }
            }
        }
    }

    #[test]
    fn rejected_record_keeps_one_draw_and_no_committed_fault() {
        use inspect::ColumnEvent::Domain;
        use zen_expression::context::Pinned;
        let draw = cell("rand(100)", 0);
        let site = draw
            .as_ref()
            .unwrap()
            .program
            .as_ref()
            .unwrap()
            .lane()
            .program()
            .steps
            .iter()
            .find_map(|s| match &s.op {
                zen_expression::lane::Op::Call { draw, .. } => Some(*draw),
                _ => None,
            })
            .unwrap();
        let table = Lookup::new(
            Mode::First,
            vec![],
            vec![("value".into(), false), ("bad".into(), false)],
            vec![
                Rule {
                    tests: vec![],
                    values: vec![draw, cell("n == 0 ? 1 + {} : n", 1)],
                },
                Rule {
                    tests: vec![],
                    values: vec![cell("42", 2), None],
                },
            ],
        );
        let input = Columns::new(1).column("n", Column::new(Values::I64(&[0])));
        let data = Data::input(&input);
        let mut runner = LaneRunner::new();
        for trace in [false, true] {
            let fresh = || {
                EvaluationContext::new(Pinned {
                    seed: Some(52),
                    ..Default::default()
                })
            };
            let ctx = fresh();
            let expected = fresh();
            let mut faults = Faults::empty(1);
            let mut kernel = Kernel::new(&ctx, &mut runner, &mut faults, trace, true);
            inspect::record_columns();
            let mut picks = table.select(&mut kernel, &data, Demand::default());
            let result = table.publish(&mut kernel, &data, &mut picks);
            let log = inspect::columns();
            assert!(log.contains(&Domain("table rejection", 1)));
            assert!(!log.contains(&Domain("failure recorded", 1)));
            assert_eq!(result.materialize_row(0).to_value(), json!({"value":42}));
            assert_eq!(faults.count(), 0);
            assert!(faults[0].is_none());
            expected.next_u64(0, site);
            assert_eq!(ctx.next_u64(0, site), expected.next_u64(0, site));
            if trace {
                assert_eq!(picks.hits[0], [1]);
                assert_eq!(picks.cells[0], [(1, 0)]);
            }
        }
    }

    #[test]
    fn intersecting_indexes_keep_fallbacks_and_only_bypass_dynamic_rows() {
        use inspect::ColumnEvent::Domain;
        // Cross the second word of the rule bitmap. Row 0 has no candidate
        // in the first 64 rules. Row 1 sees the fallback in the second
        // indexed column. A dynamic value must run the ordinary first test.
        let rules = (0..67)
            .map(|i| Rule {
                tests: vec![
                    (i == 0).then(|| Cell::invalid(9)),
                    test(&i.to_string()),
                    if i == 65 { None } else { test(&i.to_string()) },
                ],
                values: vec![cell(&i.to_string(), 3)],
            })
            .collect();
        let table = Lookup::new(
            Mode::Ordered,
            vec![None, cell("a", 1), cell("b", 2)],
            vec![("v".into(), false)],
            rules,
        );
        assert!(table.indexes[1].is_some() && table.indexes[2].is_some());
        let date = Column::new(Values::Date(&[None])).variable(0);
        let mut any = vec![
            Variable::from(json!(66)),
            Variable::from(json!(65)),
            date,
            Variable::from(json!(66)),
        ];
        let mut b = vec![66, 42, 2, 0];
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        // The dynamic row contributes all 67 rules. Adding ordinary rows
        // moves that same case inside the sparse visit budget.
        for n in [4, 12] {
            any.resize(n, Variable::from(json!(66)));
            b.resize(n, 66);
            let columns = Columns::new(n)
                .column("a", Column::new(Values::Any(&any)))
                .column("b", Column::new(Values::I64(&b)));
            let data = Data::input(&columns);
            let mut faults = Faults::empty(n);
            let mut kernel = Kernel::new(&context, &mut runner, &mut faults, true, false);
            inspect::record_columns();
            let mut picks = table.select(&mut kernel, &data, Demand::default());
            let output = table.publish(&mut kernel, &data, &mut picks);
            let log = inspect::columns();
            assert_eq!(
                log.contains(&Domain("table dense index", n)),
                n == 4,
                "{log:?}"
            );
            assert_eq!(
                log.contains(&Domain("table grouped rules", 67)),
                n == 12,
                "{log:?}"
            );
            assert!(log.contains(&Domain("table predicate flags", n)), "{log:?}");
            assert!(!log
                .iter()
                .any(|e| matches!(e, Domain("table classified hits", _))));
            assert_eq!(faults.count(), 1);
            assert_eq!(faults[2].as_ref().unwrap().stage, 9);
            assert_eq!(
                output.materialize_row(0).to_value(),
                json!({"a":66,"b":66,"v":66})
            );
            assert_eq!(
                output.materialize_row(1).to_value(),
                json!({"a":65,"b":42,"v":65})
            );
            assert!(picks.hits[3].is_empty());
            for row in 4..n {
                assert_eq!(picks.hits[row], [66]);
                assert_eq!(output.materialize_row(row).to_value()["v"], 66);
            }
        }
    }

    #[test]
    fn ordered_index_prunes_unreachable_rules_before_their_first_test() {
        let rules = (0..9)
            .map(|i| Rule {
                tests: vec![(i == 0).then(|| Cell::invalid(17)), test(&i.to_string())],
                values: vec![cell("1", 2)],
            })
            .collect();
        let table = Lookup::new(
            Mode::Ordered,
            vec![None, cell("n", 1)],
            vec![("answer".into(), false)],
            rules,
        );
        assert!(table.indexes[1].is_some());
        let columns = Columns::new(2).column("n", Column::new(Values::I64(&[0, 8])));
        let data = Data::input(&columns);
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        for (trace, enhanced) in [(false, false), (true, false), (true, true)] {
            let mut faults = Faults::empty(2);
            let mut kernel = Kernel::new(&context, &mut runner, &mut faults, trace, enhanced);
            let mut picks = table.select(&mut kernel, &data, Demand::default());
            let output = table.publish(&mut kernel, &data, &mut picks);
            // V1's ordinary policy selector intersects indexed candidate
            // sets first. Its enhanced observer inspects every column.
            assert_eq!(faults[0].as_ref().unwrap().stage, 17);
            if enhanced {
                assert_eq!(faults[1].as_ref().unwrap().stage, 17);
            } else {
                assert!(faults[1].is_none());
                assert_eq!(
                    output.materialize_row(1).to_value(),
                    json!({"n":8,"answer":1})
                );
            }
        }
    }
}
