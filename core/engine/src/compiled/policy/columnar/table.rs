use super::{Chosen, Pass, Units};
use crate::compiled::leaf::{Array, Bits, ColumnBuilder, Leaf};
use crate::compiled::policy::blocks::TableSelection;
use crate::compiled::policy::schedule::Demand;
use crate::compiled::policy::site::Pick;
use crate::compiled::table::{Matching, Picked, Table};
use crate::policy::blocks::{BlockKind, DecisionTableIr};
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::{Fault, LaneProgram};
use zen_expression::vm::VMError;
use zen_expression::Variable;
use zen_expression::{IsolateError, Scope};

type Faulted = (usize, (usize, usize), Option<Fault>);

type Outcome = Option<Result<bool, Fault>>;

#[derive(Default)]
struct Suspects {
    fields: Vec<(usize, usize, Fault)>,
    hosted: Vec<(usize, usize)>,
    values: Vec<(usize, usize, Variable)>,
    plains: Vec<(usize, u64, usize, Outcome)>,
}

enum Verdict {
    Kept,
    Failed(Arc<str>, Fault),
    Unknown,
}

impl<'s, 'a> Pass<'s, 'a> {
    pub(super) fn table_select(&mut self, block: usize, table: &Table, units: &Units) {
        let count = units.units.len();
        let words = table.words();
        let mut matching = table.matching(count);
        let mut suspects = Suspects::default();
        for (input, tested) in table.inputs() {
            let (leaf, faults) = match table.field(input) {
                None => (None, Vec::new()),
                Some(field) => match self
                    .direct(units, field)
                    .filter(|leaf| tested.is_none() || Self::plain(leaf))
                {
                    Some(leaf) => (Some(leaf), Vec::new()),
                    None => {
                        let (leaf, faults) = self.field_values(units, field);
                        (Some(leaf), faults)
                    }
                },
            };
            let held = (!faults.is_empty()).then(|| matching.host.clone());
            let values = match (tested, leaf) {
                (Some(_), Some(leaf)) => {
                    let context = match table.draws {
                        true => self.state.context.rows(&units.owners),
                        false => self.state.context.clone(),
                    };
                    table.matched(self.runner, &context, input, &leaf, &mut matching);
                    Some(leaf)
                }
                (_, leaf) => {
                    if let Some(leaf) = leaf {
                        self.hold(units, input, leaf);
                    }
                    let plains = &mut suspects.plains;
                    table.plain(input, &mut matching, |program, locals| {
                        let (leaf, failed) = self.attempt(&units.subset(locals), program);
                        let mut faults = std::mem::take(&mut self.faults);
                        let source = program.program().id;
                        for (at, &local) in locals.iter().enumerate() {
                            if !failed.get(at).copied().unwrap_or(false) {
                                continue;
                            }
                            let outcome = faults
                                .iter()
                                .position(|(i, _, _)| *i == at)
                                .map(|found| faults.swap_remove(found).2)
                                .filter(|fault| {
                                    !matches!(fault, Fault::Vm(VMError::NumberConversionError))
                                })
                                .map(Err);
                            plains.push((input, source, local, outcome));
                        }
                        (leaf, failed)
                    });
                    None
                }
            };
            if let Some(held) = held {
                for (local, fault) in faults {
                    matching.host[local] = held[local];
                    suspects.fields.push((local, input, fault));
                }
            }
            Self::unhost(&mut matching, input, &mut suspects, values.as_ref());
        }
        if !suspects.fields.is_empty() || !suspects.hosted.is_empty() {
            let inputs = table.inputs();
            let prefixes: Vec<Vec<u64>> = inputs
                .map(|(input, _)| table.before(&matching, input))
                .collect();
            self.table_suspects(block, table, units, &matching, &prefixes, suspects);
        }
        let Matching { all, .. } = matching;
        let outputs = table.picked().len();
        let total = match units.member {
            Some(at) => self.sheet.entities[at].frame.children,
            None => self.sheet.rows,
        };
        let collects = table.gathers() || self.trace.is_some();
        let chosen = self.chosen.entry(block, || Chosen {
            firsts: vec![u32::MAX; total * outputs],
            matched: match collects {
                true => vec![0u64; total * words],
                false => Vec::new(),
            },
        });
        for (c, output) in table.picked().iter().enumerate() {
            if output.collect {
                continue;
            }
            for (&unit, rules) in units.units.iter().zip(all.chunks_exact(words)) {
                chosen.firsts[unit * outputs + c] = output.first(rules);
            }
        }
        if collects {
            for (&unit, rules) in units.units.iter().zip(all.chunks_exact(words)) {
                chosen.matched[unit * words..(unit + 1) * words].copy_from_slice(rules);
            }
        }
        self.inputs_tested(block, table, units);
        self.evaluated.clear();
    }

    fn unhost(
        matching: &mut Matching,
        input: usize,
        suspects: &mut Suspects,
        leaf: Option<&Leaf<'a>>,
    ) {
        for (local, host) in matching.host.iter_mut().enumerate() {
            if !*host {
                continue;
            }
            *host = false;
            suspects.hosted.push((local, input));
            if let Some(leaf) = leaf {
                suspects.values.push((local, input, leaf.get(local)));
            }
        }
    }

    fn field_values(
        &mut self,
        units: &Units,
        field: &LaneProgram,
    ) -> (Leaf<'a>, Vec<(usize, Fault)>) {
        let (leaf, mut failed) = self.attempt(units, field);
        let mut faults = std::mem::take(&mut self.faults);
        let mut kept = Vec::new();
        for (at, failed) in failed.iter_mut().enumerate().filter(|(_, f)| **f) {
            let fault = faults
                .iter()
                .position(|(i, _, _)| *i == at)
                .map(|found| faults.swap_remove(found).2)
                .filter(|fault| !matches!(fault, Fault::Vm(VMError::NumberConversionError)));
            if let Some(fault) = fault {
                kept.push((at, fault));
                *failed = false;
            }
        }
        match units.member {
            None => self.fail(&units.units, &failed),
            Some(_) => self.member_fail(&units.owners, &failed),
        }
        (leaf, kept)
    }

    pub(super) fn table_columns(ir: &DecisionTableIr, compiled: usize) -> Option<Vec<usize>> {
        let kept: Vec<usize> = match compiled == ir.inputs.len() {
            true => (0..ir.inputs.len()).collect(),
            false => (0..ir.inputs.len())
                .filter(|&at| {
                    ir.rules.iter().any(|rule| {
                        rule.get(&ir.inputs[at].id)
                            .is_some_and(|cell| !cell.is_empty())
                    })
                })
                .collect(),
        };
        (kept.len() == compiled).then_some(kept)
    }

    pub(super) fn cells_tested(
        &mut self,
        values: &mut [(usize, usize, Variable)],
        rules: usize,
        cell: &dyn Fn(usize, usize) -> Option<Arc<str>>,
    ) -> Vec<(usize, usize, usize, Result<bool, Fault>)> {
        let mut diagnosed = Vec::new();
        values.sort_by_key(|(local, input, _)| (*input, *local));
        for group in values.chunk_by(|a, b| a.1 == b.1) {
            let input = group[0].1;
            let scopes: Vec<Scope> = group
                .iter()
                .map(|(_, _, value)| {
                    let mut scope = Scope::new(Variable::Null);
                    scope.set_local(Variable::dollar_key(), value.clone());
                    scope
                })
                .collect();
            let mut sources: Vec<Arc<str>> =
                (0..rules).filter_map(|rule| cell(rule, input)).collect();
            sources.sort();
            sources.dedup();
            for source in sources {
                let program = match LaneProgram::unary(&source) {
                    Ok(program) => program,
                    Err(error) => {
                        let fault = Self::unparsed(error);
                        for rule in
                            (0..rules).filter(|&rule| cell(rule, input) == Some(source.clone()))
                        {
                            for &(local, _, _) in group {
                                diagnosed.push((local, input, rule, Err(fault.clone())));
                            }
                        }
                        continue;
                    }
                };
                let mut outcomes: Vec<(usize, Result<bool, Fault>)> = Vec::new();
                self.runner
                    .evaluate_with(&program, &self.state.context, &scopes, |at, result| {
                        let outcome = match result {
                            Ok(value) => Some(Ok(matches!(value, Variable::Bool(true)))),
                            Err(IsolateError::VMError { source }) => match source {
                                VMError::NumberConversionError => None,
                                source => Some(Err(Fault::Vm(source))),
                            },
                            Err(_) => None,
                        };
                        if let Some(outcome) = outcome {
                            outcomes.push((at, outcome));
                        }
                    });
                let matching: Vec<usize> = (0..rules)
                    .filter(|&rule| cell(rule, input).as_deref() == Some(&*source))
                    .collect();
                for (at, outcome) in outcomes {
                    for &rule in &matching {
                        diagnosed.push((group[at].0, input, rule, outcome.clone()));
                    }
                }
            }
        }
        diagnosed
    }

    fn table_suspects(
        &mut self,
        block: usize,
        table: &Table,
        units: &Units,
        matching: &Matching,
        prefixes: &[Vec<u64>],
        mut suspects: Suspects,
    ) {
        let BlockKind::DecisionTable(ir) = &self.plan.blocks.rules[block].kind else {
            return;
        };
        let ir = ir.clone();
        let words = table.words();
        let tested: Vec<bool> = table.inputs().map(|(_, field)| field.is_some()).collect();
        let mut locals: Vec<usize> = suspects
            .fields
            .iter()
            .map(|&(local, _, _)| local)
            .chain(suspects.hosted.iter().map(|&(local, _)| local))
            .collect();
        locals.sort_unstable();
        locals.dedup();
        let Some(columns) = Self::table_columns(&ir, tested.len()) else {
            let mut rows: Vec<usize> = locals.iter().map(|&local| units.owners[local]).collect();
            rows.dedup();
            Pass::dropped("table cell hosted", rows.len());
            rows.into_iter()
                .for_each(|row| self.faulted(row, "table cell needs per-row evaluation"));
            return;
        };
        let rules = table
            .picked()
            .first()
            .map_or(words * 64, |output| output.cells.len());
        let cell = |rule: usize, column: usize| -> Option<Arc<str>> {
            let rule = ir.rules.get(table.origin(rule) as usize)?;
            rule.get(&ir.inputs[columns[column]].id)
                .filter(|cell| !cell.is_empty())
                .cloned()
        };
        let diagnosed = self.cells_tested(&mut suspects.values, rules, &cell);
        let outputs = table.picked();
        let collects = outputs.iter().any(|output| output.collect);
        let mut errors: Vec<(usize, Arc<str>, Fault)> = Vec::new();
        let mut unknown: Vec<usize> = Vec::new();
        for local in locals {
            let span = local * words..(local + 1) * words;
            let field = |input: usize| {
                suspects
                    .fields
                    .iter()
                    .find(|&&(l, i, _)| l == local && i == input)
                    .map(|(_, _, fault)| fault.clone())
            };
            let outcome = |input: usize, rule: usize| -> Outcome {
                if tested[input] {
                    return diagnosed
                        .iter()
                        .find(|(l, i, r, _)| *l == local && *i == input && *r == rule)
                        .map(|(_, _, _, outcome)| outcome.clone());
                }
                let source = cell(rule, input)?;
                if table.unparsed(input, rule) {
                    let error = LaneProgram::standard(&source).err();
                    return Some(Err(Self::unparsed(
                        error.map(|e| e.to_string()).unwrap_or_default(),
                    )));
                }
                let compiled = table.program(input, rule).map(|p| p.program().id);
                if let Some((_, _, _, outcome)) = suspects
                    .plains
                    .iter()
                    .find(|(i, s, l, _)| *i == input && *l == local && Some(*s) == compiled)
                {
                    return outcome.clone();
                }
                let next = prefixes.get(input + 1).unwrap_or(&matching.all);
                Some(Ok(Bits::get(&next[span.clone()], rule)))
            };
            let verdict = {
                let finals = &matching.all[span.clone()];
                let mut pending = outputs.iter().filter(|output| !output.collect).count();
                let mut taken = vec![false; outputs.len()];
                let mut any = false;
                let mut verdict = Verdict::Kept;
                'rules: for rule in 0..rules {
                    if !collects && pending == 0 && any {
                        break;
                    }
                    for input in 0..tested.len() {
                        if !Bits::get(&prefixes[input][span.clone()], rule) {
                            continue 'rules;
                        }
                        if Bits::get(table.blank(input), rule) {
                            continue;
                        }
                        if let Some(fault) = field(input) {
                            let source = table.field(input).and_then(LaneProgram::source);
                            verdict = Verdict::Failed(Arc::from(source.unwrap_or_default()), fault);
                            break 'rules;
                        }
                        if !suspects.hosted.contains(&(local, input)) {
                            continue;
                        }
                        match outcome(input, rule) {
                            Some(Ok(_)) => {}
                            Some(Err(fault)) => {
                                verdict =
                                    Verdict::Failed(cell(rule, input).unwrap_or_default(), fault);
                                break 'rules;
                            }
                            None => {
                                verdict = Verdict::Unknown;
                                break 'rules;
                            }
                        }
                    }
                    if !Bits::get(finals, rule) {
                        continue;
                    }
                    any = true;
                    for (at, output) in outputs.iter().enumerate() {
                        if output.fills(rule) && !output.collect && !taken[at] {
                            taken[at] = true;
                            pending -= 1;
                        }
                    }
                }
                verdict
            };
            match verdict {
                Verdict::Kept => {}
                Verdict::Failed(source, fault) => errors.push((units.owners[local], source, fault)),
                Verdict::Unknown => unknown.push(units.owners[local]),
            }
        }
        for (row, source, fault) in errors {
            self.blame(block, row, source, fault);
            self.faulted(row, "table failed");
        }
        if !unknown.is_empty() {
            Pass::dropped("table cell hosted", unknown.len());
        }
        for row in unknown {
            self.faulted(row, "table cell needs per-row evaluation");
        }
    }

    fn unparsed(error: impl std::fmt::Display) -> Fault {
        Fault::Vm(VMError::OpcodeErr {
            opcode: "Parse".to_string(),
            message: error.to_string(),
        })
    }

    fn put(&mut self, units: &Units, field: &Arc<str>, leaf: Leaf<'a>) {
        match units.member {
            Some(at) => self.member_write(at, field, leaf, &units.units),
            None => self.write(field, leaf, &units.units),
        }
    }

    fn cell_leaf(
        &mut self,
        units: &Units,
        (rule, column): (usize, usize),
        output: &Picked,
        locals: &[usize],
        faulted: &mut Vec<Faulted>,
    ) -> Leaf<'a> {
        let Some(Some(program)) = output.cells.get(rule) else {
            return Leaf::nulls(locals.len());
        };
        let subset = units.subset(locals);
        let (leaf, failed) = self.attempt(&subset, program);
        let mut faults = std::mem::take(&mut self.faults);
        for (at, _) in failed.iter().enumerate().filter(|(_, &f)| f) {
            let fault = faults
                .iter()
                .position(|(i, _, _)| *i == at)
                .map(|found| faults.swap_remove(found).2);
            faulted.push((subset.owners[at], (rule, column), fault));
        }
        leaf
    }

    fn woven(
        &mut self,
        units: &Units,
        picked: &[Picked],
        wanted: &[(usize, u32, usize)],
        faulted: &mut Vec<Faulted>,
    ) -> Array {
        let rules = picked.first().map_or(0, |output| output.cells.len());
        let mut slots = vec![usize::MAX; rules * picked.len()];
        let mut cells: Vec<(usize, usize, Vec<usize>)> = Vec::new();
        let located: Vec<Option<(usize, usize)>> = wanted
            .iter()
            .map(|&(local, rule, column)| {
                let rule = rule as usize;
                let slot = slots.get_mut(rule * picked.len() + column)?;
                if *slot == usize::MAX {
                    *slot = cells.len();
                    cells.push((rule, column, Vec::new()));
                }
                let locals = &mut cells[*slot].2;
                if picked[column].constants[rule].is_none() {
                    locals.push(local);
                }
                Some((*slot, locals.len().saturating_sub(1)))
            })
            .collect();
        let sources: Vec<Leaf> = cells
            .into_iter()
            .map(
                |(rule, column, locals)| match &picked[column].constants[rule] {
                    Some(value) => Self::coded(&[value.variable()], vec![0]),
                    None => {
                        self.cell_leaf(units, (rule, column), &picked[column], &locals, faulted)
                    }
                },
            )
            .collect();
        ColumnBuilder::woven(&sources, located.into_iter())
    }

    fn cells_failed(&mut self, block: usize, table: &Table, faulted: Vec<Faulted>) {
        for (row, (rule, column), fault) in faulted {
            let cell = match &self.plan.blocks.rules[block].kind {
                BlockKind::DecisionTable(ir) => table
                    .picked()
                    .get(column)
                    .and_then(|output| ir.rules.get(rule)?.get(&output.id))
                    .cloned(),
                _ => None,
            };
            if let (Some(cell), Some(fault)) = (cell, fault) {
                self.blame(block, row, cell, fault);
            }
            self.faulted(row, "table cell failed");
        }
    }

    pub(super) fn table_commit(&mut self, block: usize, table: &Table, units: &Units) {
        let mut faulted: Vec<Faulted> = Vec::new();
        let outputs = table.picked().len();
        let words = table.words();
        let (chosen, matched) = self
            .chosen
            .get_mut(block)
            .map(|chosen| {
                (
                    std::mem::take(&mut chosen.firsts),
                    std::mem::take(&mut chosen.matched),
                )
            })
            .unwrap_or_default();
        let rule_of =
            |unit: usize, c: usize| chosen.get(unit * outputs + c).copied().unwrap_or(u32::MAX);
        let resolved: Units;
        let units = match table.fills() {
            true => units,
            false => {
                let locals: Vec<usize> = (0..units.units.len())
                    .filter(|&local| {
                        (0..outputs).any(|c| rule_of(units.units[local], c) != u32::MAX)
                    })
                    .collect();
                resolved = units.subset(&locals);
                &resolved
            }
        };
        let picked = table.picked();
        for (first, output) in picked.iter().enumerate().filter(|(_, o)| !o.collect) {
            let scalar = |c: &usize| !picked[*c].collect && picked[*c].field == output.field;
            if (0..first).any(|c| scalar(&c)) {
                continue;
            }
            let same: smallvec::SmallVec<[usize; 2]> = (first..outputs).filter(scalar).collect();
            let pick = |unit: usize| -> (u32, usize) {
                match same[..] {
                    [c] => (rule_of(unit, c), c),
                    _ => same
                        .iter()
                        .map(|&c| (rule_of(unit, c), c))
                        .filter(|&(rule, _)| rule != u32::MAX)
                        .max()
                        .unwrap_or((u32::MAX, first)),
                }
            };
            if let [unit] = units.units[..] {
                let (rule, c) = pick(unit);
                if let Some(Some(value)) = picked[c].constants.get(rule as usize) {
                    self.put(
                        units,
                        &output.field,
                        Leaf::Any(Rc::from([value.variable()])),
                    );
                    continue;
                }
            }
            if let ([c], Some((values, remap))) = (&same[..], output.constants()) {
                let codes = units
                    .units
                    .iter()
                    .map(|&unit| remap.get(rule_of(unit, *c) as usize).copied().unwrap_or(-1))
                    .collect();
                self.put(units, &output.field, Self::coded(&values, codes));
                continue;
            }
            let wanted: Vec<(usize, u32, usize)> = units
                .units
                .iter()
                .enumerate()
                .map(|(local, &unit)| {
                    let (rule, c) = pick(unit);
                    (local, rule, c)
                })
                .collect();
            let array = self.woven(units, picked, &wanted, &mut faulted);
            self.put(units, &output.field, Leaf::typed(array));
        }
        let mut fields: Vec<&Arc<str>> = Vec::new();
        for output in table.picked().iter().filter(|o| o.collect) {
            if !fields.contains(&&output.field) {
                fields.push(&output.field);
            }
        }
        for field in fields {
            let columns: Vec<(usize, &Picked)> = table
                .picked()
                .iter()
                .enumerate()
                .filter(|(_, o)| o.collect && o.field == *field)
                .collect();
            let rows = |unit: usize| {
                matched
                    .get(unit * words..(unit + 1) * words)
                    .unwrap_or_default()
            };
            let mut offsets = Vec::with_capacity(units.units.len() + 1);
            offsets.push(0i32);
            let fixed: Option<Vec<_>> = columns.iter().map(|(_, o)| o.constants()).collect();
            let child = match fixed {
                Some(fixed) => {
                    let mut cells = ColumnBuilder::default();
                    let mut codes = Vec::new();
                    let mut base = 0;
                    let remaps: smallvec::SmallVec<[(usize, Vec<i32>); 1]> = fixed
                        .into_iter()
                        .map(|(values, remap)| {
                            let start = base;
                            base += values.len();
                            values.into_iter().for_each(|v| cells.push_variable(v));
                            (start, remap)
                        })
                        .collect();
                    for &unit in units.units.iter() {
                        for rule in Bits::rows(rows(unit)) {
                            let filled = remaps.iter().filter(|(_, remap)| remap[rule] >= 0);
                            codes.extend(filled.map(|(start, remap)| start + remap[rule] as usize));
                        }
                        offsets.push(codes.len() as i32);
                    }
                    cells.finish().pick(&codes)
                }
                None => {
                    let mut wanted = Vec::new();
                    for (local, &unit) in units.units.iter().enumerate() {
                        for rule in Bits::rows(rows(unit)) {
                            let filled = columns.iter().filter(|(_, output)| output.fills(rule));
                            wanted.extend(filled.map(|&(c, _)| (local, rule as u32, c)));
                        }
                        offsets.push(wanted.len() as i32);
                    }
                    self.woven(units, picked, &wanted, &mut faulted)
                }
            };
            let lists = Leaf::typed(Array::lists(offsets, child));
            let lists = match units.units.len() {
                1 => Leaf::Any(Rc::from([lists.get(0)])),
                _ => lists,
            };
            self.put(units, field, lists);
        }
        if let Some(slot) = self.chosen.get_mut(block) {
            slot.firsts = chosen;
            slot.matched = matched;
        }
        self.cells_failed(block, table, faulted);
    }

    pub(super) fn table_demand(&self, block: usize, row: usize) -> Option<Demand> {
        let table = self.plan.flat(block).table.as_ref()?;
        let Chosen {
            firsts: chosen,
            matched,
        } = self.chosen.get(block)?;
        let plan = self
            .artifact
            .read_plans
            .get(&self.plan.blocks.refs[block])?;
        let matched = (!matched.is_empty()).then_some(matched.as_slice());
        let mut demanded = Vec::new();
        match self.entity_of(block) {
            None => {
                Pick::Table(TableSelection::used(table.used(chosen, matched, row)))
                    .collect_reads(plan, &mut demanded);
                if self.plan.gate(block).is_some() {
                    demanded.sort();
                    demanded.dedup();
                }
            }
            Some(at) => {
                let (a, b) = self.sheet.entities[at].frame.range(row).unwrap_or((0, 0));
                for child in a..b {
                    Pick::Table(TableSelection::used(table.used(chosen, matched, child)))
                        .collect_reads(plan, &mut demanded);
                }
                demanded.sort();
                demanded.dedup();
            }
        }
        Some(demanded.into())
    }
}
