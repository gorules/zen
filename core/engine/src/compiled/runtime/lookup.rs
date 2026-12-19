//! Ordered lookup over a selected domain. Each present cell is one Lane site.
//! The producer supplies column positions and fault sites and keeps source
//! rule IDs and column names in its own observation metadata.
use super::{Data, Kernel, Key};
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
    pub program: Option<LaneProgram>,
    pub stage: usize,
}

impl Cell {
    pub fn new(program: LaneProgram, stage: usize) -> Self {
        Self {
            program: Some(program),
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

    fn observable(&self) -> bool {
        self.program.as_ref().is_some_and(|program| {
            let p = program.program();
            p.writes_env || p.shared_writes || p.draws
        })
    }

    fn sees_prior_reference(&self) -> bool {
        self.program.as_ref().is_some_and(|program| {
            let p = program.program();
            p.needs_scope()
                || (matches!(program.kind(), ExpressionKind::Standard)
                    && p.reads().any(|key| key == "$" || key.starts_with("$.")))
        })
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
    /// Ordered scalar slots committed at every nonempty hit.
    pub reassign: Vec<usize>,
    pub rules: Vec<Rule>,
    repeated: bool,
    independent: bool,
    first: Vec<usize>,
    cache_slots: Vec<usize>,
    indexes: Vec<Option<Arc<Index>>>,
}

struct Index {
    cells: CellSet,
    captured: Vec<bool>,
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
                if !matches!(test.kind(), ExpressionKind::Unary) {
                    return None;
                }
                let source = test.source()?;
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
        captured.contains(&true).then_some(Self { cells, captured })
    }
}

/// Staged values prevent effectful outputs from being evaluated again
/// after a rule has been accepted. A subdomain must select its picks too.
#[derive(Clone)]
pub(crate) struct Picks<'a> {
    pub hits: Vec<Vec<usize>>,
    pub cells: Vec<Vec<(usize, usize)>>,
    pub passes: Vec<Vec<u8>>,
    pub writes: Vec<Vec<(Key, Variable)>>,
    staged: Option<Data<'a>>,
}

impl<'a> Picks<'a> {
    pub fn pick(&self, rows: &[usize]) -> Self {
        Self {
            hits: rows.iter().map(|&row| self.hits[row].clone()).collect(),
            cells: rows.iter().map(|&row| self.cells[row].clone()).collect(),
            passes: rows.iter().map(|&row| self.passes[row].clone()).collect(),
            writes: rows.iter().map(|&row| self.writes[row].clone()).collect(),
            staged: self.staged.as_ref().map(|data| data.pick(&Rc::from(rows))),
        }
    }
}

#[derive(Default)]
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
            let values = field.eval(cx, input, &missing);
            for &row in &missing {
                self.ready[row] = cx.failures[row].is_none();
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
                        .and_then(LaneProgram::single_term)
                    {
                        if let Some(at) = inputs[..i].iter().position(|prior| {
                            prior
                                .as_ref()
                                .and_then(|c| c.program.as_ref())
                                .and_then(LaneProgram::single_term)
                                == Some(term)
                        }) {
                            return at;
                        }
                    }
                }
                i
            })
            .collect();
        let mut table = Self {
            mode,
            inputs,
            outputs,
            reassign: Vec::new(),
            rules,
            repeated,
            independent,
            first,
            cache_slots,
            indexes: Vec::new(),
        };
        table.indexes = table.indexes_for();
        table
    }

    fn indexes_for(&self) -> Vec<Option<Arc<Index>>> {
        // Do not move a read ahead of writes, draws or a dependent header.
        if self.rules.len() < 8
            || self
                .inputs
                .iter()
                .flatten()
                .any(|c| c.observable() || c.sees_prior_reference())
            || self.rules.iter().any(|r| {
                r.tests
                    .iter()
                    .chain(&r.values)
                    .flatten()
                    .any(|c| c.observable() || c.sees_prior_reference())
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
    ) -> Vec<Option<Vec<u64>>> {
        if cx.enhanced || active.is_empty() {
            return Vec::new();
        }
        self.indexes
            .iter()
            .enumerate()
            .map(|(at, index)| {
                let index = index.as_ref()?;
                let field = self.inputs[at].as_ref()?;
                let header = &mut headers[self.cache_slots[at]];
                let values = header.bind(cx, data, field, active);
                if self.mode != Mode::Ordered && active.iter().any(|&r| cx.failures[r].is_some()) {
                    for &row in active {
                        cx.failures[row] = None;
                    }
                    return None;
                }
                let mut bits = Vec::new();
                index
                    .cells
                    .indexed_column(&values.column(), data.rows, &mut bits, cx.context);
                Some(bits)
            })
            .collect()
    }

    pub fn select<'a>(&self, cx: &mut Kernel<'_, 'a>, data: &Data<'a>) -> Picks<'a> {
        let n = data.rows;
        let strict = self.mode == Mode::Ordered;
        let stride = self.inputs.len().div_ceil(8);
        let bytes = if cx.enhanced {
            stride * self.rules.len()
        } else {
            0
        };
        let mut result = Picks {
            hits: vec![Vec::new(); n],
            cells: vec![Vec::new(); n],
            passes: vec![vec![0; bytes]; n],
            writes: vec![Vec::new(); n],
            staged: None,
        };
        let mut headers: Vec<_> = self.inputs.iter().map(|_| Header::default()).collect();
        let mut active: Vec<_> = (0..n).filter(|&r| cx.failures[r].is_none()).collect();
        let indexes = self.candidates(cx, data, &active, &mut headers);
        let words = self.rules.len().div_ceil(64);
        let mut taken = if strict {
            vec![vec![false; n]; self.outputs.len()]
        } else {
            Vec::new()
        };
        let mut scope = data.clone();
        let mut current = None;
        let mut batches = Vec::new();
        let mut passed = vec![false; n];
        let mut done = vec![false; n];
        for (rule, entry) in self.rules.iter().enumerate() {
            active.retain(|&r| cx.failures[r].is_none() && (!done[r] || cx.enhanced));
            if active.is_empty() {
                break;
            }
            for &row in &active {
                passed[row] = !done[row]
                    && indexes.iter().enumerate().all(|(col, bits)| {
                        bits.as_ref().is_none_or(|bits| {
                            !self.indexes[col].as_ref().unwrap().captured[rule]
                                || Bits::get(bits, row * words * 64 + rule)
                        })
                    });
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
                if indexes.get(col).is_some_and(Option::is_some)
                    && self.indexes[col].as_ref().unwrap().captured[rule]
                {
                    continue;
                }
                let diagnostic = cx.enhanced
                    && !test.observable()
                    && !input.as_ref().is_some_and(Cell::observable);
                let mut testing: Vec<_> = active
                    .iter()
                    .copied()
                    .filter(|&row| (passed[row] || diagnostic) && cx.failures[row].is_none())
                    .collect();
                if testing.is_empty() {
                    continue;
                }
                let failed = |cx: &mut Kernel<'_, 'a>, row: usize, reached: bool| {
                    let fault = cx.failures[row].is_some();
                    if fault && (!strict || !reached) {
                        cx.failures[row] = None;
                    }
                    fault
                };
                if let Some(field) = input {
                    let header = &mut headers[self.cache_slots[col]];
                    let values = header.bind(cx, &scope, field, &testing);
                    testing.retain(|&row| {
                        if failed(cx, row, passed[row]) {
                            passed[row] = false;
                            return false;
                        }
                        true
                    });
                    if testing.is_empty() {
                        continue;
                    }
                    let value = if testing.len() == n {
                        values
                    } else {
                        let part = values.pick(&Rc::from(testing.as_slice()));
                        let previous = current.take().or_else(|| {
                            let value = data.read("$");
                            (!value.presence(n).is_some_and(|bits| Bits::none(&bits)))
                                .then_some(value)
                        });
                        overlay(previous, &testing, part, n)
                    };
                    scope = data.local(Arc::from("$"), value.clone());
                    cx.reference(&value);
                    current = Some(value);
                }
                let values = test.eval(cx, &scope, &testing);
                for (i, &row) in testing.iter().enumerate() {
                    let matches = if failed(cx, row, passed[row]) {
                        false
                    } else if strict && input.is_some() && values.get(i).as_bool().is_none() {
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
                for &row in &hits {
                    let mut complete = !self.repeated;
                    for (col, (path, repeat)) in self.outputs.iter().enumerate() {
                        if path.is_empty() || taken[col][row] {
                            continue;
                        }
                        if entry.values.get(col).is_some_and(Option::is_some) {
                            result.cells[row].push((rule, col));
                            taken[col][row] = !*repeat && !self.reassign.contains(&col);
                        } else {
                            complete = false;
                        }
                    }
                    done[row] = complete;
                }
            } else {
                let Some(batch) = self.trial(cx, &scope, rule, &mut hits, &mut result) else {
                    continue;
                };
                batches.push(batch);
            }
            for row in hits {
                result.hits[row].push(rule);
                if self.mode == Mode::First && !self.repeated {
                    done[row] = true;
                }
            }
        }
        if !strict {
            result.staged = Some(self.records(&result.hits, batches));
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
            let rows: Vec<_> = hits
                .iter()
                .copied()
                .filter(|&row| self.mode == Mode::Collect || *repeat || picks.hits[row].is_empty())
                .collect();
            if rows.is_empty() {
                continue;
            }
            let values = cell.eval(cx, scope, &rows);
            hits.retain(|&r| cx.failures[r].take().is_none());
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
                for &row in &rows {
                    picks.cells[row].push((rule, col));
                }
                kept.push((col, rows, values));
                continue;
            }
            let mut selected = Vec::new();
            let mut at = Vec::new();
            for (pos, row) in rows.iter().copied().enumerate() {
                if hits.binary_search(&row).is_ok() {
                    picks.cells[row].push((rule, col));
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

    fn records<'a>(&self, hits: &[Vec<usize>], batches: Vec<Batch<'a>>) -> Data<'a> {
        let n = hits.len();
        if self.mode == Mode::Collect {
            let mut offsets = Vec::with_capacity(n + 1);
            offsets.push(0i32);
            for row in hits {
                offsets.push(offsets.last().copied().unwrap() + row.len() as i32);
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
            if hits.iter().any(Vec::is_empty) {
                patch.nulls = Some(Bits::of(n, |row| hits[row].is_empty()).into());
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
        if hits.iter().any(Vec::is_empty) {
            patch.nulls = Some(Bits::of(n, |row| hits[row].is_empty()).into());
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
        let mut written = vec![vec![false; n]; self.outputs.len()];
        let mut work = std::collections::BTreeMap::<(usize, usize), Vec<usize>>::new();
        for (row, cells) in picks.cells.iter().enumerate() {
            for &cell in cells {
                work.entry(cell).or_default().push(row);
            }
        }
        let first = &self.first;
        for ((rule, col), mut rows) in work {
            rows.retain(|&row| cx.failures[row].is_none());
            if rows.is_empty() {
                continue;
            }
            let (key, repeat) = &self.outputs[col];
            let cell = self.rules[rule].values[col]
                .as_ref()
                .expect("selected value");
            let values = cell.eval(cx, &result, &rows);
            let (rows, values) = successful(cx, rows, values);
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
                        program: c.program.as_ref().map(|p| lane(p, &[])),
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
            reassign: self.reassign.clone(),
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
                self.writes[row].push((key.clone(), values.get(i).deep_clone()));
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
    if rows.iter().all(|&row| cx.failures[row].is_none()) {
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
        use crate::compiled::runtime::{Body, Condition, Need, Op, Options, Program, Step, Write};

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
        let mut lookup = Step::new(0, 1, Op::Lookup(Arc::new(table)));
        lookup.site = Some(7);
        lookup.publish.mode = Write::Assign;
        lookup.needs.push(Need {
            any: vec![Condition::Cell(0, 0)],
            targets: vec![1],
        });
        let mut writer = Step::compute(
            0,
            1,
            LaneProgram::standard("10 / n").unwrap(),
            vec!["rate".into()],
        );
        writer.site = Some(9);
        writer.publish.mode = Write::Assign;
        let program = Program::link(vec![
            Body {
                steps: vec![lookup],
                result: 1,
            },
            Body {
                steps: vec![writer],
                result: 1,
            },
        ]);
        let columns = Columns::new(3).column("n", Column::new(Values::I64(&[2, 0, 5])));
        for trace in [false, true] {
            let run = program.run_sync(
                0,
                Data::input(&columns),
                &EvaluationContext::default(),
                Options {
                    trace,
                    ..Options::default()
                },
            );
            assert!(run.failures.iter().all(Option::is_none));
            assert_eq!(
                run.data.row(0).to_value(),
                json!({"n":2,"rate":5,"answer":6})
            );
            assert_eq!(run.data.row(1).to_value(), json!({"n":0,"answer":0}));
            assert_eq!(
                run.data.row(2).to_value(),
                json!({"n":5,"rate":2,"answer":3})
            );
            if trace {
                let sites = |row: usize| {
                    run.events[row]
                        .iter()
                        .map(|event| event.site)
                        .collect::<Vec<_>>()
                };
                assert_eq!(sites(0), vec![9, 7]);
                assert_eq!(sites(1), vec![7]);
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
        let mut errors = vec![None; 4];
        let mut kernel = Kernel::new(&ctx, &mut runner, &mut errors, true, true);
        let mut picks = table.select(&mut kernel, &data);
        let output = table.publish(&mut kernel, &data, &mut picks);
        assert_eq!(output.row(0).to_value(), json!({"a":{"x":2},"b":null}));
        assert_eq!(output.row(1).to_value(), json!({"a":{"x":0},"b":-1}));
        assert_eq!(output.row(2).to_value(), json!(null));
        assert_eq!(output.row(3).to_value(), json!({"a":{"x":3},"b":null}));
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
        let mut errors = vec![None; 3];
        let mut kernel = Kernel::new(&ctx, &mut runner, &mut errors, true, true);
        let picks = table.select(&mut kernel, &data);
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
        let mut errors = vec![None; 2];
        let mut kernel = Kernel::new(&ctx, &mut runner, &mut errors, true, true);
        let out = table.publish(&mut kernel, &part, &mut picked);
        assert!(errors.iter().all(Option::is_none));
        assert_eq!(
            out.row(0).to_value(),
            json!({
                "n":0,"extra":42,"base":null,"second":null,"all":[]
            })
        );
        assert_eq!(
            out.row(1).to_value(),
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
            let mut errors = vec![None; 3];
            let mut kernel = Kernel::new(&ctx, &mut runner, &mut errors, true, false);
            let mut picks = table.select(&mut kernel, &data);
            let out = table.publish(&mut kernel, &data, &mut picks);
            if mode == Mode::Ordered {
                assert_eq!(errors[1].as_ref().unwrap().stage, 2);
                assert_eq!(out.row(2).to_value(), json!({"n":-1,"x":null,"ok":null}));
            } else {
                assert!(errors.iter().all(Option::is_none));
                assert_eq!(picks.hits[1], vec![1]);
                assert_eq!(picks.cells[1], vec![(1, 0)]);
                if mode == Mode::First {
                    assert_eq!(out.row(0).to_value(), json!({"x":10,"ok":true}));
                    assert_eq!(out.row(1).to_value(), json!({"x":20}));
                    assert_eq!(out.row(2).to_value(), json!(null));
                } else {
                    assert_eq!(out.row(0).to_value(), json!([{"x":10,"ok":true},{"x":20}]));
                    assert_eq!(out.row(1).to_value(), json!([{"x":20}]));
                    assert_eq!(out.row(2).to_value(), json!([]));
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
            let mut errors = vec![None; 3];
            let mut kernel = Kernel::new(&ctx, &mut runner, &mut errors, trace, false);
            let mut picks = table.select(&mut kernel, &data);
            let out = table.publish(&mut kernel, &data, &mut picks);
            assert!(errors.iter().all(Option::is_none));
            assert_eq!(picks.hits, vec![vec![5, 9], vec![9], vec![8, 9]]);
            assert_eq!(out.row(0).to_value(), json!({"first":10,"all":[5,0]}));
            assert_eq!(out.row(1).to_value(), json!({"first":99,"all":[0]}));
            assert_eq!(out.row(2).to_value(), json!({"first":16,"all":[8,0]}));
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
        let mut errors = vec![None; 2];
        let mut kernel = Kernel::new(&ctx, &mut runner, &mut errors, true, true);
        let mut picks = table.select(&mut kernel, &data);
        let result = table.publish(&mut kernel, &data, &mut picks);
        assert!(errors.iter().all(Option::is_none));
        let records = result.read("").records().unwrap();
        assert_eq!(records.offsets(), [0, 2, 3]);
        let (opened, bad) = Domain::open(&result, "", false);
        assert!(bad.is_empty());
        let values = opened.items.read("p.x");
        assert!(values.present_at(0));
        assert_eq!(values.get(0), Variable::Null);
        assert_eq!(values.get(1).to_value(), 4);
        assert_eq!(
            serde_json::to_string(&result.row(0)).unwrap(),
            r#"[{"p":{"x":null},"z":1},{"z":2,"p":{"x":4}}]"#
        );
    }
}
