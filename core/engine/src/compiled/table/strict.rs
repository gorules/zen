use super::{Column, Table, TableIr};
use crate::compiled::leaf::{Bits, Leaf, Literal};
use std::sync::{Arc, OnceLock};
use zen_expression::lane::{
    Binding, CellEnv, CellSet, Columns, Fault, LaneProgram, LaneRunner, Values,
};
use zen_expression::{IsolateError, Variable};

pub(crate) struct Picked {
    pub id: Arc<str>,
    pub field: Arc<str>,
    pub collect: bool,
    pub cells: Vec<Option<LaneProgram>>,
    pub constants: Vec<Option<Literal>>,
    filled: Vec<u64>,
}

/// A strict policy tests columns in vector order but observes errors in
/// rule order. Save the first reachable fault per unit as cells execute.
/// A later input can still disqualify an earlier rule, so defer reporting
/// until all scalar outputs have resolved their first writer.
pub(crate) struct Matching {
    pub all: Vec<u64>,
    pub tested: Option<Vec<Vec<u64>>>,
    faults: Vec<Option<Failure>>,
    excluded: Vec<bool>,
    count: usize,
    words: usize,
}

struct Failure {
    rule: usize,
    input: usize,
    field: bool,
    fault: Fault,
}

impl Matching {
    fn narrow(&mut self, mut bits: Vec<u64>, blank: &[u64]) {
        if !self.excluded.is_empty() {
            for (row, excluded) in bits.chunks_exact_mut(self.words).zip(&self.excluded) {
                if *excluded {
                    row.copy_from_slice(blank);
                }
            }
            self.excluded.clear();
        }
        Bits::and(&mut self.all, &bits);
        if let Some(tested) = &mut self.tested {
            tested.push(bits);
        }
    }

    fn open(&self, row: usize) -> &[u64] {
        &self.all[row * self.words..(row + 1) * self.words]
    }

    fn active(&self, row: usize, rules: &[u64]) -> bool {
        !self.excluded.get(row).copied().unwrap_or(false)
            && (self.tested.is_some() || self.open(row).iter().zip(rules).any(|(a, r)| a & r != 0))
    }

    fn note(&mut self, row: usize, rule: usize, input: usize, field: bool, fault: Fault) {
        if !Bits::get(self.open(row), rule) {
            return;
        }
        if self.faults.is_empty() {
            self.faults.resize_with(self.count, || None);
        }
        let slot = &mut self.faults[row];
        if slot
            .as_ref()
            .is_none_or(|old| (rule, input) < (old.rule, old.input))
        {
            *slot = Some(Failure {
                rule,
                input,
                field,
                fault,
            });
        }
    }

    fn cell_failure(&mut self, row: usize, input: usize, rules: &[u64], fault: Fault) {
        if let Some(rule) = Table::next(self.open(row), Some(rules), 0) {
            self.note(row, rule, input, false, fault);
        }
    }

    pub fn field_failure(&mut self, table: &Table, row: usize, input: usize, fault: Fault) {
        if self.excluded.is_empty() {
            self.excluded.resize(self.count, false);
        }
        self.excluded[row] = true;
        let blank = table.blank(input);
        let rule = Bits::rows(self.open(row)).find(|&rule| !Bits::get(blank, rule));
        if let Some(rule) = rule {
            self.note(row, rule, input, true, fault);
        }
    }

    pub fn report(&self, table: &Table, mut raise: impl FnMut(usize, usize, usize, bool, Fault)) {
        if self.faults.is_empty() {
            return;
        }
        for (row, failure) in self.faults.iter().enumerate() {
            let Some(failure) = failure else { continue };
            let hits = self.open(row);
            // A first-hit table can stop only after a match AND all scalar
            // outputs have a value. Later failures are trace-only cells.
            if !table.gathers()
                && Table::next(hits, None, 0).is_some_and(|r| r < failure.rule)
                && table
                    .picked()
                    .iter()
                    .all(|out| out.first(hits) < failure.rule as u32)
            {
                continue;
            }
            raise(
                row,
                failure.rule,
                failure.input,
                failure.field,
                failure.fault.clone(),
            );
        }
    }
}

/// Ranges are indexed for numbers. Only an irregular input needs an exact
/// unary test for the indexed cells. Other expressions keep their original
/// compiled programs and run exactly once, including on mixed columns.
struct Exact {
    rule: usize,
    source: Arc<str>,
    program: OnceLock<Option<Box<LaneProgram>>>,
}

pub(super) struct Strict {
    exact: Vec<Vec<Exact>>,
    outputs: Vec<Picked>,
}

impl Strict {
    pub(super) fn cells(&self) -> impl Iterator<Item = &LaneProgram> {
        self.outputs
            .iter()
            .flat_map(|output| output.cells.iter().flatten())
    }
}

impl Picked {
    pub fn fills(&self, rule: usize) -> bool {
        Bits::get(&self.filled, rule)
    }

    pub fn first(&self, matched: &[u64]) -> u32 {
        match (matched, self.filled.as_slice()) {
            ([matched], [filled]) => match matched & filled {
                0 => u32::MAX,
                hits => hits.trailing_zeros(),
            },
            (matched, filled) => {
                Table::next(matched, Some(filled), 0).map_or(u32::MAX, |rule| rule as u32)
            }
        }
    }

    pub fn constants(&self) -> Option<(Vec<Variable>, Vec<i32>)> {
        let mut values = Vec::new();
        let mut remap = vec![-1i32; self.constants.len()];
        for (rule, constant) in self.constants.iter().enumerate() {
            if !Bits::get(&self.filled, rule) {
                continue;
            }
            remap[rule] = values.len() as i32;
            values.push(constant.as_ref()?.variable());
        }
        Some((values, remap))
    }
}

impl Strict {
    pub(super) fn compile(ir: &TableIr, ordered: Vec<bool>) -> Result<Strict, String> {
        let words = ir.rules.len().div_ceil(64).max(1);
        let mut runner = LaneRunner::new();
        let mut outputs = Vec::new();
        for column in ir.written() {
            let mut filled = vec![0u64; words];
            let mut cells = Vec::with_capacity(ir.rules.len());
            for (index, rule) in ir.rules.iter().enumerate() {
                match ir.cell(rule, column.id) {
                    Some(source) => {
                        Bits::set(&mut filled, index, true);
                        cells.push(Some(
                            LaneProgram::compile_term(source, ir.label(index, column.id))
                                .map_err(|e| e.to_string())?,
                        ));
                    }
                    None => cells.push(None),
                }
            }
            let constants = cells
                .iter()
                .map(|cell| Literal::constant(&mut runner, cell.as_ref()?))
                .collect();
            outputs.push(Picked {
                id: column.id.clone(),
                field: Arc::from(column.path),
                collect: column.collect,
                cells,
                constants,
                filled,
            });
        }
        let exact = ir
            .inputs
            .iter()
            .zip(ordered)
            .map(|(input, ranged)| {
                if !ranged {
                    return Vec::new();
                }
                ir.cells(input.id)
                    .into_iter()
                    .enumerate()
                    .filter_map(|(rule, cell)| {
                        let source = cell?.source()?;
                        Some(Exact {
                            rule,
                            source: Arc::from(source),
                            program: OnceLock::new(),
                        })
                    })
                    .collect()
            })
            .collect();
        Ok(Strict { exact, outputs })
    }
}

impl Table {
    pub fn words(&self) -> usize {
        self.words
    }

    pub fn field(&self, input: usize) -> Option<&LaneProgram> {
        self.columns.get(input)?.field()
    }

    pub fn inputs(&self) -> impl Iterator<Item = (usize, Option<&LaneProgram>)> {
        self.columns
            .iter()
            .enumerate()
            .map(|(at, column)| match column {
                Column::Field { field, .. } => (at, Some(field.as_ref())),
                Column::Plain { .. } => (at, None),
            })
    }

    pub fn blank(&self, input: usize) -> &[u64] {
        match self.columns.get(input) {
            Some(Column::Field { empty, .. } | Column::Plain { empty, .. }) => empty,
            None => &[],
        }
    }

    pub fn plain<'l, F: std::ops::Deref<Target = [bool]>>(
        &self,
        input: usize,
        matching: &mut Matching,
        mut run: impl FnMut(&LaneProgram, &[usize]) -> (Leaf<'l>, F, Vec<(usize, usize, Fault)>),
    ) {
        let Some(Column::Plain { cells, empty, .. }) = self.columns.get(input) else {
            return;
        };
        let words = self.words;
        let count = matching.count;
        let mut bits = vec![0u64; count * words];
        bits.chunks_exact_mut(words)
            .for_each(|row| Bits::or(row, empty));
        for (program, rules) in cells {
            let locals: Vec<usize> = (0..count)
                .filter(|&local| matching.active(local, rules))
                .collect();
            if locals.is_empty() {
                continue;
            }
            let Some(program) = program else {
                for local in locals {
                    matching.cell_failure(local, input, rules, Fault::Unsupported("Parse"));
                }
                continue;
            };
            let (leaf, failed, mut faults) = run(program, &locals);
            for (i, &local) in locals.iter().enumerate() {
                if failed.get(i).copied().unwrap_or(false) {
                    let fault = faults
                        .iter()
                        .position(|(at, _, _)| *at == i)
                        .map(|at| faults.swap_remove(at).2)
                        .unwrap_or(Fault::Unsupported("policy input"));
                    matching.cell_failure(local, input, rules, fault);
                } else if matches!(leaf.get(i), Variable::Bool(true)) {
                    Bits::or(&mut bits[local * words..(local + 1) * words], rules);
                }
            }
        }
        matching.narrow(bits, empty);
    }

    pub fn picked(&self) -> &[Picked] {
        self.strict.as_ref().map_or(&[], |strict| &strict.outputs)
    }

    pub fn matching(&self, count: usize, extras: bool) -> Matching {
        Matching {
            all: self.open(count),
            tested: extras.then(|| Vec::with_capacity(self.columns.len())),
            faults: Vec::new(),
            excluded: Vec::new(),
            words: self.words,
            count,
        }
    }

    pub fn matched(
        &self,
        runner: &mut LaneRunner,
        context: &zen_expression::context::EvaluationContext,
        input: usize,
        leaf: &Leaf,
        matching: &mut Matching,
    ) {
        let (Some(Column::Field { cells, empty, .. }), Some(strict)) =
            (self.columns.get(input), &self.strict)
        else {
            return;
        };
        let count = matching.count;
        let words = self.words;
        let column = leaf.column();
        let mut bits = Vec::new();
        cells.indexed_column(&column, count, &mut bits, context);
        let numeric = matches!(
            column.values,
            Values::Scaled { .. } | Values::I64(_) | Values::Dec(_)
        ) && column.validity.is_none();
        let exact = &strict.exact[input];
        let mut irregular = Vec::new();
        if !numeric && !exact.is_empty() {
            for local in 0..count {
                if !matching.excluded.get(local).copied().unwrap_or(false)
                    && (!column.valid(local) || column.number(local).is_none())
                {
                    irregular.push(local);
                    bits[local * words..(local + 1) * words].copy_from_slice(empty);
                }
            }
        }
        if cells.broken().iter().any(|&word| word != 0) {
            for local in 0..count {
                if matching.active(local, cells.broken()) {
                    matching.cell_failure(
                        local,
                        input,
                        cells.broken(),
                        Fault::Unsupported("Parse"),
                    );
                }
            }
        }
        let columns = Columns::new(count);
        let env = CellEnv {
            context,
            scopes: &[],
            columns: &columns,
            bind: &|_| Binding::Row,
        };
        let mut scopes = None;
        let mut test = |program: &LaneProgram,
                        locals: &[usize],
                        sink: &mut dyn FnMut(usize, Result<bool, Fault>)| {
            let scopes = scopes.get_or_insert_with(|| {
                CellSet::scopes(
                    &(0..count).map(|local| leaf.get(local)).collect::<Vec<_>>(),
                    &env,
                )
            });
            runner.evaluate_bound(
                program,
                context,
                scopes,
                &columns,
                env.bind,
                Some(locals),
                |local, result| {
                    let outcome = match result {
                        Ok(values) => Ok(matches!(values.as_slice(), [Variable::Bool(true)])),
                        Err((_, IsolateError::VMError { source })) => Err(Fault::Vm(source)),
                        Err(_) => Err(Fault::Unsupported("policy unary input")),
                    };
                    sink(local, outcome);
                },
            );
        };
        if !irregular.is_empty() {
            for check in exact {
                let rule = check.rule;
                if cells.owner(rule).is_some() || Bits::get(cells.broken(), rule) {
                    continue;
                }
                let locals: Vec<usize> = irregular
                    .iter()
                    .copied()
                    .filter(|&local| {
                        matching.tested.is_some() || Bits::get(matching.open(local), rule)
                    })
                    .collect();
                if locals.is_empty() {
                    continue;
                }
                let program = check
                    .program
                    .get_or_init(|| LaneProgram::unary(&check.source).ok().map(Box::new));
                let Some(program) = program else {
                    for local in locals {
                        matching.note(local, rule, input, false, Fault::Unsupported("Parse"));
                    }
                    continue;
                };
                test(program, &locals, &mut |local, outcome| match outcome {
                    Ok(true) => {
                        Bits::set(&mut bits[local * words..(local + 1) * words], rule, true)
                    }
                    Ok(false) => {}
                    Err(fault) => matching.note(local, rule, input, false, fault),
                });
            }
        }
        for other in 0..cells.others() {
            let Some((program, rules)) = cells.other(other) else {
                continue;
            };
            let locals: Vec<usize> = (0..count)
                .filter(|&local| matching.active(local, rules))
                .collect();
            if locals.is_empty() {
                continue;
            }
            test(program, &locals, &mut |local, outcome| match outcome {
                Ok(true) => Bits::or(&mut bits[local * words..(local + 1) * words], rules),
                Ok(false) => {}
                Err(fault) => matching.cell_failure(local, input, rules, fault),
            });
        }
        matching.narrow(bits, empty);
    }

    pub fn gathers(&self) -> bool {
        self.picked().iter().any(|output| output.collect)
    }

    pub fn used(
        &self,
        chosen: &[u32],
        matched: Option<&[u64]>,
        unit: usize,
    ) -> Vec<(u32, Arc<str>)> {
        let outputs = self.picked();
        let words = self.words;
        let mut used: Vec<(u32, usize)> = Vec::new();
        for (c, output) in outputs.iter().enumerate() {
            match (
                output.collect,
                matched.and_then(|m| m.get(unit * words..(unit + 1) * words)),
            ) {
                (true, Some(rules)) => used.extend(
                    Bits::rows(rules)
                        .filter(|&rule| Bits::get(&output.filled, rule))
                        .map(|rule| (rule as u32, c)),
                ),
                (true, None) => {}
                (false, _) => used.extend(
                    chosen
                        .get(unit * outputs.len() + c)
                        .copied()
                        .filter(|&rule| rule != u32::MAX)
                        .map(|rule| (rule, c)),
                ),
            }
        }
        used.sort();
        used.into_iter()
            .map(|(rule, c)| (rule, outputs[c].id.clone()))
            .collect()
    }
}
