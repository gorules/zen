//! Ordered lookup over a selected domain. Each present cell is one Lane site.
//! The producer supplies column positions and fault sites and keeps source
//! rule IDs and column names in its own observation metadata.
use super::{observation, Census, Condition, Data, Expression, Kernel, Key, Need};
use crate::compiled::leaf::{Array, Bits, ColumnBuilder, Leaf, Records};
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::intellisense::{ArmTest, IntelliSense};
use zen_expression::lane::{CellSet, LaneProgram};
use zen_expression::{ExpressionKind, IsolateError, Variable};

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
            program: Some(program.into()),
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

    fn indexable(&self) -> bool {
        self.program.as_ref().is_none_or(Expression::indexable)
    }

    fn eval<'a>(&self, cx: &mut Kernel<'_, 'a>, input: &Data<'a>, rows: &[usize]) -> Leaf<'a> {
        if rows.is_empty() {
            return Leaf::nulls(0);
        }
        let Some(program) = &self.program else {
            for &row in rows {
                cx.fail(row, self.stage, IsolateError::ValueCastError);
            }
            return Leaf::nulls(rows.len());
        };
        let selected = (rows.len() != input.rows).then_some(rows);
        cx.eval(program, input, selected, self.stage, false)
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

#[derive(Clone)]
pub(crate) struct Lookup {
    pub mode: Mode,
    pub inputs: Vec<Option<Cell>>,
    pub outputs: Vec<(Key, bool)>,
    /// Ordered scalar slots stop at their first selected cell unless
    /// they share a source column ID with a repeated destination.
    once: Vec<bool>,
    pub rules: Vec<Rule>,
    repeated: bool,
    independent: bool,
    first: Vec<usize>,
    scalars: usize,
    cache_slots: Vec<usize>,
    indexes: Vec<Option<Arc<Index>>>,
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

impl Index {
    // Lane owns the classifier. Strict lookups may bypass tests only for
    // discrete keys, where the index defines the matching candidates.
    fn build(mode: Mode, column: usize, rules: &[Rule]) -> Option<Self> {
        let mut analysis = IntelliSense::new();
        let sources: Vec<_> = rules
            .iter()
            .map(|rule| {
                let test = rule.tests.get(column)?.as_ref()?.program.as_ref()?;
                if !matches!(test.lane().kind(), ExpressionKind::Unary) {
                    return None;
                }
                let source = test.lane().source()?;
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
    rows: Vec<usize>,
}

/// Staged values prevent effectful outputs from being evaluated again
/// after a rule has been accepted. A subdomain must select its picks too.
pub(crate) struct Picks<'a> {
    pub hits: Vec<Vec<usize>>,
    pub cells: Vec<Vec<(usize, usize)>>,
    pub passes: Vec<Vec<u8>>,
    pub writes: Vec<Vec<(Key, Variable)>>,
    work: Vec<Work>,
    staged: Option<Data<'a>>,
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
        self.staged = self.staged.map(|data| data.pick(&Rc::from(rows)));
        self
    }
}

#[derive(Clone, Default)]
struct Header<'a> {
    ready: Vec<bool>,
    values: Option<Leaf<'a>>,
}

// Overlay only rows that reached this field. A failed comparison still
// binds its reference, whereas a failed field evaluation leaves it alone.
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
        test: &Cell,
        strict: bool,
        mut rows: Vec<usize>,
        mut passed: impl FnMut(usize),
    ) {
        if rows.is_empty() {
            return;
        }
        observation::movement("trace table header probes", rows.len(), size_of::<usize>());
        let mut probe = Kernel::new(cx.context, &mut *cx.runner, &mut *cx.failures, false, false);
        let values = self.clone().bind(&mut probe, input, field, &rows);
        rows.retain(|&row| probe.failures.take(row).is_none());
        if rows.is_empty() {
            return;
        }
        let scope = input.local("$".into(), values);
        let tests = test.eval(&mut probe, &scope, &rows);
        for (i, row) in rows.into_iter().enumerate() {
            if probe.failures.take(row).is_none()
                && (!strict || tests.read().shape(i) == crate::compiled::leaf::Shape::Boolean)
                && tests.truthy(i)
            {
                passed(row);
            }
        }
    }

    fn bind(
        &mut self,
        cx: &mut Kernel<'_, 'a>,
        input: &Data<'a>,
        field: &Cell,
        rows: &[usize],
    ) -> Leaf<'a> {
        if self.ready.is_empty() {
            self.ready.resize(input.rows, false);
        }
        let missing: Vec<_> = rows.iter().copied().filter(|&r| !self.ready[r]).collect();
        if !missing.is_empty() {
            let prior = cx.failures.count();
            let values = field.eval(cx, input, &missing);
            let failed = cx.failures.count() != prior;
            for &row in &missing {
                self.ready[row] = !failed || cx.failures[row].is_none();
            }
            self.values = Some(overlay(self.values.take(), &missing, values, input.rows));
        }
        self.values
            .as_ref()
            .expect("nonempty header selection")
            .clone()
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
        let independent = (mode == Mode::Collect || mode == Mode::First && !repeated) && {
            let keys: ahash::HashSet<&str> = outputs.iter().map(|(key, _)| key.as_ref()).collect();
            keys.len() == outputs.len()
                && !keys.contains("")
                && keys.iter().all(|key| {
                    key.match_indices('.')
                        .all(|(at, _)| !keys.contains(&key[..at]))
                })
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
        let cache_slots = (0..inputs.len())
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
                            return at;
                        }
                    }
                }
                i
            })
            .collect();
        let scalars = outputs
            .iter()
            .filter(|(key, repeat)| !key.is_empty() && !repeat)
            .count();
        let mut table = Self {
            mode,
            scalars,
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
            indexes: Vec::new(),
        };
        table.indexes = table.indexes_for();
        if !table.indexes.iter().any(Option::is_some) {
            table.indexes.clear();
        }
        table
    }

    pub(crate) fn reassign(&mut self, column: usize) {
        self.once[column] = false;
    }

    fn indexes_for(&self) -> Vec<Option<Arc<Index>>> {
        // Do not move a read ahead of writes, draws or a dependent header.
        if self.rules.len() < 8
            || self.inputs.iter().flatten().any(|c| !c.indexable())
            || self.rules.iter().any(|r| {
                r.tests
                    .iter()
                    .chain(&r.values)
                    .flatten()
                    .any(|c| !c.indexable())
            })
        {
            return Vec::new();
        }
        self.inputs
            .iter()
            .enumerate()
            .map(|(at, input)| {
                let field = input.as_ref()?.program.as_ref()?;
                let path = field.path()?;
                if path.starts_with('$') {
                    return None;
                }
                Index::build(self.mode, at, &self.rules).map(Arc::new)
            })
            .collect()
    }

    fn candidates<'a>(
        &self,
        cx: &mut Kernel<'_, 'a>,
        data: &Data<'a>,
        active: &[usize],
        headers: &mut [Header<'a>],
    ) -> Candidates {
        use crate::compiled::leaf::Shape;
        use zen_expression::lane::Values;
        let mut result = Candidates::default();
        if cx.enhanced || self.indexes.is_empty() || active.is_empty() {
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
            let prior = cx.failures.count();
            let values = headers[self.cache_slots[at]].bind(cx, data, field, rows);
            if cx.failures.count() != prior {
                for &row in rows {
                    if cx.failures[row].is_some() {
                        result.skip(data.rows, row);
                        if self.mode != Mode::Ordered {
                            cx.failures.take(row);
                        }
                    }
                }
            }
            let column = values.materialize_column();
            if matches!(
                column.resolved().values,
                Values::Any(_) | Values::Date(_) | Values::Dict { .. }
            ) {
                for &row in rows {
                    if Shape::column(column, row) == Shape::Other {
                        result.skip(data.rows, row);
                        Census::domain("table dynamic header", 1, 0);
                    }
                }
            }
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
        };
        let mut headers: Vec<_> = self.inputs.iter().map(|_| Header::default()).collect();
        let mut active = cx.active(n);
        let mut known_faults = cx.failures.count();
        let indexes = self.candidates(cx, data, &active, &mut headers);
        let words = self.rules.len().div_ceil(64);
        // A scalar in an ordered table is consumed once, except when
        // sharing its ID with a collector. Other modes only need counts.
        let mut taken: Vec<_> = if strict {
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
        let mut counts = vec![0usize; n];
        let mut scope = data.clone();
        let mut current = None;
        let mut batches = Vec::new();
        let mut passed = vec![false; n];
        let can_finish = !self.repeated && self.mode != Mode::Collect;
        let mut done = if can_finish {
            vec![false; n]
        } else {
            Vec::new()
        };
        for (rule, entry) in self.rules.iter().enumerate() {
            let failed = cx.failures.count() != known_faults;
            let prune = can_finish && !cx.enhanced && rule != 0;
            if failed || prune {
                active.retain(|&r| (!failed || cx.failures[r].is_none()) && (!prune || !done[r]));
                known_faults = cx.failures.count();
            }
            if active.is_empty() {
                break;
            }
            for &row in &active {
                passed[row] = (!can_finish || !done[row])
                    && (indexes.bits.is_empty()
                        || !indexes.ordinary(row)
                        || Bits::get(&indexes.bits, row * words * 64 + rule));
            }
            for (col, input) in self.inputs.iter().enumerate() {
                let Some(test) = entry.tests.get(col).and_then(Option::as_ref) else {
                    if cx.enhanced {
                        for &row in &active {
                            result.passes[row][rule * stride + col / 8] |= 1 << (col % 8);
                        }
                    }
                    continue;
                };
                let indexed = !indexes.bits.is_empty()
                    && self.indexes[col]
                        .as_ref()
                        .is_some_and(|idx| idx.captured[rule]);
                if indexed && indexes.unindexed.is_empty() {
                    continue;
                }
                let diagnostic =
                    cx.enhanced && test.diagnostic() && input.as_ref().is_none_or(Cell::diagnostic);
                if let Some(field) = input.as_ref().filter(|_| diagnostic) {
                    let skipped = active
                        .iter()
                        .copied()
                        .filter(|&r| !passed[r] && cx.failures[r].is_none())
                        .collect();
                    headers[self.cache_slots[col]].diagnose(
                        cx,
                        &scope,
                        field,
                        test,
                        strict,
                        skipped,
                        |row| result.passes[row][rule * stride + col / 8] |= 1 << (col % 8),
                    );
                }
                // A standard diagnostic installs no reference and can
                // share the real predicate issue on the same scope.
                let extra = diagnostic && input.is_none();
                let mut testing: Vec<_> = active
                    .iter()
                    .copied()
                    .filter(|&row| {
                        (passed[row] && (!indexed || !indexes.ordinary(row)))
                            || extra && cx.failures[row].is_none()
                    })
                    .collect();
                if testing.is_empty() {
                    continue;
                }
                let failed = |cx: &mut Kernel<'_, 'a>, row: usize, reached: bool| {
                    let fault = cx.failures[row].is_some();
                    if fault && (!strict || !reached) {
                        cx.failures.take(row);
                    }
                    fault
                };
                if let Some(field) = input {
                    let header = &mut headers[self.cache_slots[col]];
                    let prior = cx.failures.count();
                    let values = header.bind(cx, &scope, field, &testing);
                    if cx.failures.count() != prior {
                        testing.retain(|&row| {
                            if failed(cx, row, passed[row]) {
                                passed[row] = false;
                                return false;
                            }
                            true
                        });
                    }
                    if testing.is_empty() {
                        continue;
                    }
                    let value = if testing.len() == n {
                        values
                    } else {
                        let part = values.pick(&Rc::from(testing.as_slice()));
                        let previous = current.take().or_else(|| {
                            let value = data.materialize_field("$");
                            (!value.presence(n).is_some_and(|bits| Bits::none(&bits)))
                                .then_some(value)
                        });
                        overlay(previous, &testing, part, n)
                    };
                    scope = data.local(Arc::from("$"), value.clone());
                    cx.reference(&value);
                    current = Some(value);
                }
                let prior = cx.failures.count();
                let values = test.eval(cx, &scope, &testing);
                let faulted = cx.failures.count() != prior;
                for (i, &row) in testing.iter().enumerate() {
                    let matches = if faulted && failed(cx, row, passed[row]) {
                        false
                    } else if strict
                        && input.is_some()
                        && values.read().shape(i) != crate::compiled::leaf::Shape::Boolean
                    {
                        if passed[row] {
                            cx.fail(row, test.stage, IsolateError::ValueCastError);
                        }
                        false
                    } else {
                        values.truthy(i)
                    };
                    if cx.enhanced && matches {
                        result.passes[row][rule * stride + col / 8] |= 1 << (col % 8);
                    }
                    passed[row] &= matches;
                }
            }
            let mut hits: Vec<_> = active.iter().copied().filter(|&r| passed[r]).collect();
            if hits.is_empty() {
                continue;
            }
            if strict {
                // Build the execution order once, while selecting. There
                // is no row-wise log to sort back into (rule, column) order.
                for (col, (path, _)) in self.outputs.iter().enumerate() {
                    if path.is_empty() || entry.values.get(col).is_none_or(Option::is_none) {
                        continue;
                    }
                    let mut rows = Vec::new();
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
            } else {
                let Some(batch) = self.trial(cx, &scope, rule, &mut hits, &counts, &mut result)
                else {
                    continue;
                };
                batches.push(batch);
            }
            for row in hits {
                if let Some(hits) = result.hits.get_mut(row) {
                    hits.push(rule);
                }
                if !strict {
                    counts[row] += 1;
                }
                if can_finish {
                    done[row] = !strict || counts[row] == self.scalars;
                }
            }
        }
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
        hits: &mut Vec<usize>,
        counts: &[usize],
        picks: &mut Picks<'a>,
    ) -> Option<Batch<'a>> {
        let mut fields = Vec::new();
        for (col, (path, repeat)) in self.outputs.iter().enumerate() {
            if path.is_empty() {
                continue;
            }
            let Some(cell) = self.rules[rule].values.get(col).and_then(Option::as_ref) else {
                continue;
            };
            let rows = if self.mode == Mode::First && self.repeated && !repeat {
                hits.iter()
                    .copied()
                    .filter(|&row| counts[row] == 0)
                    .collect()
            } else {
                hits.clone()
            };
            if rows.is_empty() {
                continue;
            }
            let prior = cx.failures.count();
            let values = cell.eval(cx, scope, &rows);
            if cx.failures.count() != prior {
                hits.retain(|&r| cx.failures.take(r).is_none());
            }
            if hits.is_empty() {
                return None;
            }
            // Record results are snapshots. Only values that can hold mutable
            // objects require a copy across a subsequent expression.
            let values = if values.scalar() {
                values
            } else {
                Data::detached(&values)
            };
            fields.push((col, rows, values));
        }
        let mut kept = Vec::with_capacity(fields.len());
        for (col, rows, values) in fields {
            if rows == *hits {
                if !picks.cells.is_empty() {
                    for &row in &rows {
                        picks.cells[row].push((rule, col));
                    }
                }
                kept.push((col, rows, values));
                continue;
            }
            let mut selected = Vec::new();
            let mut at = Vec::new();
            for (pos, row) in rows.iter().copied().enumerate() {
                if hits.binary_search(&row).is_ok() {
                    if let Some(cells) = picks.cells.get_mut(row) {
                        cells.push((rule, col));
                    }
                    selected.push(row);
                    at.push(pos);
                }
            }
            if !selected.is_empty() {
                let leaf = if at.len() == rows.len() {
                    values
                } else {
                    values.pick(&at.into())
                };
                kept.push((col, selected, leaf));
            }
        }
        Some(Batch {
            rows: hits.clone(),
            fields: kept,
        })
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
                if self.independent {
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
            let flat = if self.independent || fragments.len() <= 1 {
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
            let (fields, order) = flat.record_fields();
            let records = Records::new(n, offsets, Bits::ones(n), fields, flat.nulls);
            let list = Leaf::Records(Rc::new(records.with_order(order)));
            return Data::one(Arc::from(""), list);
        }

        // First-hit rules partition the result rows. When their layouts
        // agree, build one shared row mapping for all destinations instead
        // of scattering each additional cell over the entire result.
        if self.independent
            && !batches.is_empty()
            && batches.iter().all(|batch| {
                batch
                    .fields
                    .iter()
                    .map(|f| f.0)
                    .eq(batches[0].fields.iter().map(|f| f.0))
                    && batch.fields.iter().all(|(_, rows, _)| rows == &batch.rows)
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
                    (batch.rows.into(), part)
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
                let (key, repeat) = &self.outputs[col];
                if *repeat {
                    lists[col].push(&rows, leaf);
                } else {
                    assign(&mut patch, key, &rows, leaf);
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
        if let Some(staged) = picks.staged.take() {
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
            observation::movement("trace table writes", n, size_of::<Vec<(Key, Variable)>>());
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
                rows.retain(|&row| cx.failures[row].is_none());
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
            let values = cell.eval(cx, &result, &rows);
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
            let missing: Vec<_> = (0..n)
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
            independent: self.independent,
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
            cache_slots: self.cache_slots.clone(),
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
                self.writes[row].push((key.clone(), values.materialize(i).deep_clone()));
            }
        }
        assign(data, key, rows, values);
    }
}

fn successful<'a>(
    cx: &Kernel<'_, 'a>,
    rows: Vec<usize>,
    values: Leaf<'a>,
) -> (Vec<usize>, Leaf<'a>) {
    if !cx.failures.any() || rows.iter().all(|&row| cx.failures[row].is_none()) {
        return (rows, values);
    }
    let at: Rc<[usize]> = (0..rows.len())
        .filter(|&i| cx.failures[rows[i]].is_none())
        .collect();
    (at.iter().map(|&i| rows[i]).collect(), values.pick(&at))
}

fn assign<'a>(data: &mut Data<'a>, key: &Key, rows: &[usize], value: Leaf<'a>) {
    data.write_rows(key.clone(), rows, value);
}

struct Batch<'a> {
    rows: Vec<usize>,
    fields: Vec<(usize, Vec<usize>, Leaf<'a>)>,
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

    fn cell(source: &str, stage: usize) -> Option<Cell> {
        Some(Cell::new(LaneProgram::standard(source).unwrap(), stage))
    }

    fn test(source: &str) -> Option<Cell> {
        Some(Cell::new(LaneProgram::unary(source).unwrap(), 0))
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
        assert!(table.independent);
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
            assert!(!Lookup::new(Mode::First, vec![], outputs, vec![]).independent);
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
            let mut picks = table.select(&mut kernel, &data, Demand::default());
            let result = table.publish(&mut kernel, &data, &mut picks);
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
        let any = [
            Variable::from(json!(66)),
            Variable::from(json!(65)),
            date,
            Variable::from(json!(66)),
        ];
        let columns = Columns::new(4)
            .column("a", Column::new(Values::Any(&any)))
            .column("b", Column::new(Values::I64(&[66, 42, 2, 0])));
        let data = Data::input(&columns);
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let mut faults = Faults::empty(4);
        let mut kernel = Kernel::new(&context, &mut runner, &mut faults, true, false);
        let mut picks = table.select(&mut kernel, &data, Demand::default());
        let output = table.publish(&mut kernel, &data, &mut picks);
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
