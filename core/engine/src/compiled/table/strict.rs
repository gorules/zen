use super::{Column, Table, TableIr};
use crate::compiled::leaf::{Bits, Leaf, Literal};
use std::sync::Arc;
use zen_expression::lane::{Binding, CellEnv, CellSet, Columns, LaneProgram, LaneRunner, Values};
use zen_expression::Variable;

pub(crate) struct Picked {
    pub id: Arc<str>,
    pub field: Arc<str>,
    pub collect: bool,
    pub cells: Vec<Option<LaneProgram>>,
    pub constants: Vec<Option<Literal>>,
    filled: Vec<u64>,
}

pub(crate) struct Matching {
    pub all: Vec<u64>,
    pub host: Vec<bool>,
    tested: Vec<(usize, Vec<u64>)>,
    count: usize,
}

impl Matching {
    fn narrow(&mut self, input: usize, bits: Vec<u64>) {
        Bits::and(&mut self.all, &bits);
        self.tested.push((input, bits));
    }
}

pub(super) struct Strict {
    ordered: Vec<bool>,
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
        Ok(Strict { ordered, outputs })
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

    pub fn program(&self, input: usize, rule: usize) -> Option<&LaneProgram> {
        match self.columns.get(input) {
            Some(Column::Plain { cells, owners, .. }) => {
                cells.get((*owners.get(rule)?)?)?.0.as_ref()
            }
            _ => None,
        }
    }

    pub fn unparsed(&self, input: usize, rule: usize) -> bool {
        match self.columns.get(input) {
            Some(Column::Plain { owners, empty, .. }) => {
                !Bits::get(empty, rule) && owners.get(rule).is_some_and(Option::is_none)
            }
            _ => false,
        }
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
        mut run: impl FnMut(&LaneProgram, &[usize]) -> (Leaf<'l>, F),
    ) {
        let Some(Column::Plain { cells, empty, .. }) = self.columns.get(input) else {
            return;
        };
        let words = self.words;
        let Matching {
            all, host, count, ..
        } = &mut *matching;
        let count = *count;
        let mut bits = vec![0u64; count * words];
        bits.chunks_exact_mut(words)
            .for_each(|row| Bits::or(row, empty));
        for (program, rules) in cells {
            let locals: Vec<usize> = (0..count)
                .filter(|&local| {
                    !host[local]
                        && all[local * words..(local + 1) * words]
                            .iter()
                            .zip(rules)
                            .any(|(a, r)| a & r != 0)
                })
                .collect();
            if locals.is_empty() {
                continue;
            }
            let Some(program) = program else {
                locals.iter().for_each(|&local| host[local] = true);
                continue;
            };
            let (leaf, failed) = run(program, &locals);
            for (i, &local) in locals.iter().enumerate() {
                if failed.get(i).copied().unwrap_or(false) {
                    host[local] = true;
                } else if matches!(leaf.get(i), Variable::Bool(true)) {
                    Bits::or(&mut bits[local * words..(local + 1) * words], rules);
                }
            }
        }
        matching.narrow(input, bits);
    }

    pub fn picked(&self) -> &[Picked] {
        self.strict.as_ref().map_or(&[], |strict| &strict.outputs)
    }

    pub fn matching(&self, count: usize) -> Matching {
        Matching {
            all: self.open(count),
            host: vec![false; count],
            tested: Vec::new(),
            count,
        }
    }

    pub fn before(&self, matching: &Matching, input: usize) -> Vec<u64> {
        let mut all = self.open(matching.count);
        for (_, bits) in matching.tested.iter().filter(|(at, _)| *at < input) {
            Bits::and(&mut all, bits);
        }
        all
    }

    pub fn matched(
        &self,
        runner: &mut LaneRunner,
        context: &zen_expression::context::EvaluationContext,
        input: usize,
        leaf: &Leaf,
        matching: &mut Matching,
    ) {
        let Matching {
            all, host, count, ..
        } = &mut *matching;
        let count = *count;
        let (Some(Column::Field { cells, .. }), Some(strict)) =
            (self.columns.get(input), &self.strict)
        else {
            return;
        };
        let words = self.words;
        let column = leaf.column();
        let numeric = matches!(
            column.values,
            Values::Scaled { .. } | Values::I64(_) | Values::Dec(_)
        ) && column.validity.is_none();
        if strict.ordered.get(input).copied().unwrap_or(false) && !numeric {
            for (local, hosted) in host.iter_mut().enumerate() {
                if !column.valid(local) || column.number(local).is_none() {
                    *hosted = true;
                }
            }
        }
        if cells.broken().iter().any(|&word| word != 0) {
            for (local, hosted) in host.iter_mut().enumerate() {
                if all[local * words..(local + 1) * words]
                    .iter()
                    .zip(cells.broken())
                    .any(|(a, b)| a & b != 0)
                {
                    *hosted = true;
                }
            }
        }
        let mut bits = Vec::new();
        cells.indexed_column(&column, count, &mut bits, context);
        let columns = Columns::new(count);
        let env = CellEnv {
            context,
            scopes: &[],
            columns: &columns,
            bind: &|_| Binding::Row,
        };
        let mut scopes = None;
        for other in 0..cells.others() {
            let Some((_, rules)) = cells.other(other) else {
                continue;
            };
            let locals: Vec<usize> = (0..count)
                .filter(|&local| {
                    all[local * words..(local + 1) * words]
                        .iter()
                        .zip(rules)
                        .any(|(a, r)| a & r != 0)
                })
                .collect();
            if locals.is_empty() {
                continue;
            }
            let scopes = scopes.get_or_insert_with(|| {
                CellSet::scopes(
                    &(0..count).map(|local| leaf.get(local)).collect::<Vec<_>>(),
                    &env,
                )
            });
            cells.test(
                runner,
                other,
                scopes,
                &env,
                &locals,
                |local, pass| match pass {
                    None => host[local] = true,
                    Some(true) => Bits::or(&mut bits[local * words..(local + 1) * words], rules),
                    Some(false) => {}
                },
            );
        }
        matching.narrow(input, bits);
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
