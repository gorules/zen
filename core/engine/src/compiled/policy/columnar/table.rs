use super::{Chosen, Pass, Units};
use crate::compiled::leaf::{Bits, ColumnBuilder, Leaf, Literal};
use crate::compiled::policy::blocks::TableSelection;
use crate::compiled::policy::schedule::{Demand, Event};
use crate::compiled::policy::site::Pick;
use crate::compiled::table::{Matching, Picked, Table};
use crate::policy::blocks::BlockKind;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::Fault;
use zen_expression::Variable;

type Faulted = (usize, (usize, usize), Option<Fault>);

impl<'s, 'a> Pass<'s, 'a> {
    pub(super) fn table_select(&mut self, block: usize, table: &Table, units: &Units) {
        let count = units.units.len();
        let words = table.words();
        let mut matching = table.matching(count);
        for (input, field) in table.inputs() {
            let Some(field) = field else {
                table.plain(input, &mut matching, |program, locals| {
                    self.attempt(&units.subset(locals), program)
                });
                continue;
            };
            let leaf = match self.direct(units, field) {
                Some(leaf) => leaf,
                None => self.evaluate(units, field),
            };
            table.matched(
                self.runner,
                &self.state.context,
                input,
                &leaf,
                &mut matching,
            );
        }
        let Matching { all, host, .. } = matching;
        let outputs = table.picked().len();
        let total = match units.member {
            Some(at) => self.sheet.entities[at].frame.children,
            None => self.sheet.rows,
        };
        let collects = table.gathers();
        let chosen = self.chosen.entry(block, || Chosen {
            firsts: vec![u32::MAX; total * outputs],
            matched: match collects {
                true => vec![0u64; total * words],
                false => Vec::new(),
            },
        });
        for (local, &unit) in units.units.iter().enumerate() {
            let rules = &all[local * words..(local + 1) * words];
            for (c, first) in table.firsts(rules).enumerate() {
                chosen.firsts[unit * outputs + c] = first;
            }
            if collects {
                chosen.matched[unit * words..(unit + 1) * words].copy_from_slice(rules);
            }
        }
        let hosted: Vec<usize> = (0..count)
            .filter(|&local| host[local])
            .map(|local| units.owners[local])
            .collect();
        if hosted.is_empty() {
            return;
        }
        if units.member.is_some() {
            Pass::dropped("member table cell hosted", hosted.len());
            hosted.into_iter().for_each(|row| self.fall(row));
            return;
        }
        let rows = self.sheet.rows;
        let hosting = self.hosting.entry(block, || vec![false; rows]);
        hosted.iter().for_each(|&row| hosting[row] = true);
        self.delegate(Event::Select(block), &hosted);
    }

    fn put(&mut self, units: &Units, field: &Arc<str>, leaf: Leaf<'a>) {
        match units.member {
            Some(at) => self.member_write(at, field, leaf, &units.units),
            None => self.write(field, leaf, &units.units),
        }
    }

    fn cell_values(
        &mut self,
        units: &Units,
        cell: (usize, usize),
        output: &Picked,
        locals: &[usize],
        faulted: &mut Vec<Faulted>,
        mut sink: impl FnMut(usize, Variable),
    ) {
        let (rule, column) = cell;
        if let Some(Some(value)) = output.constants.get(rule) {
            let value = value.variable();
            return locals.iter().for_each(|&local| sink(local, value.clone()));
        }
        let Some(Some(program)) = output.cells.get(rule) else {
            return locals.iter().for_each(|&local| sink(local, Variable::Null));
        };
        let subset = units.subset(locals);
        let leaf = match (units.member, self.ordered) {
            (None, true) => {
                let (leaf, failed) = self.run(program, &subset.units);
                let mut faults = std::mem::take(&mut self.faults);
                for (at, _) in failed.iter().enumerate().filter(|(_, &f)| f) {
                    let fault = faults
                        .iter()
                        .position(|(i, _, _)| *i == at)
                        .map(|found| faults.swap_remove(found).2);
                    faulted.push((subset.units[at], (rule, column), fault));
                }
                leaf
            }
            _ => self.evaluate(&subset, program),
        };
        locals
            .iter()
            .enumerate()
            .for_each(|(at, &local)| sink(local, leaf.get(at)));
    }

    fn cells_failed(&mut self, block: usize, table: &Table, mut faulted: Vec<Faulted>) {
        if faulted.is_empty() {
            return;
        }
        faulted.sort_by_key(|(row, cell, _)| (*row, *cell));
        Pass::dropped("lane failed", faulted.len());
        let mut previous = None;
        for (row, (rule, column), fault) in faulted {
            if previous == Some(row) {
                continue;
            }
            previous = Some(row);
            let cell = match &self.plan.blocks.rules[block].kind {
                BlockKind::DecisionTable(ir) => table
                    .picked()
                    .get(column)
                    .and_then(|output| ir.rules.get(rule)?.get(&output.id))
                    .cloned(),
                _ => None,
            };
            if let (Some(cell), Some(fault)) = (cell, fault) {
                self.raised(block, row, cell, fault);
            }
            self.fall(row);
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
        for (c, output) in table
            .picked()
            .iter()
            .enumerate()
            .filter(|(_, o)| !o.collect)
        {
            if let [unit] = units.units[..] {
                let rule = rule_of(unit, c) as usize;
                if let Some(Some(value)) = output.constants.get(rule) {
                    self.put(units, &output.field, Leaf::Any(Rc::from([value.variable()])));
                    continue;
                }
            }
            if let Some((values, remap)) = output.constants() {
                let codes = units
                    .units
                    .iter()
                    .map(|&unit| remap.get(rule_of(unit, c) as usize).copied().unwrap_or(-1))
                    .collect();
                self.put(units, &output.field, Self::coded(&values, codes));
                continue;
            }
            let mut groups: smallvec::SmallVec<[(u32, smallvec::SmallVec<[usize; 2]>); 2]> =
                smallvec::SmallVec::new();
            for (local, &unit) in units.units.iter().enumerate() {
                let rule = rule_of(unit, c);
                if rule == u32::MAX {
                    continue;
                }
                match groups.iter_mut().find(|(r, _)| *r == rule) {
                    Some((_, locals)) => locals.push(local),
                    None => groups.push((rule, smallvec::smallvec![local])),
                }
            }
            let coded = groups
                .iter()
                .all(|(rule, _)| {
                    output
                        .constants
                        .get(*rule as usize)
                        .is_some_and(Option::is_some)
                })
                .then(|| {
                    let mut codes = vec![-1i32; units.units.len()];
                    let values = groups
                        .iter()
                        .enumerate()
                        .map(|(code, (rule, locals))| {
                            locals.iter().for_each(|&local| codes[local] = code as i32);
                            output.constants[*rule as usize]
                                .as_ref()
                                .map_or(Variable::Null, Literal::variable)
                        })
                        .collect::<Vec<_>>();
                    (values, codes)
                });
            if let Some((values, codes)) = coded {
                self.put(units, &output.field, Self::coded(&values, codes));
                continue;
            }
            let mut values: Vec<Variable> = vec![Variable::Null; units.units.len()];
            for (rule, locals) in groups {
                self.cell_values(
                    units,
                    (rule as usize, c),
                    output,
                    &locals,
                    &mut faulted,
                    |local, value| values[local] = value,
                );
            }
            let mut builder = ColumnBuilder::with_capacity(values.len());
            values
                .into_iter()
                .for_each(|value| builder.push_variable(value));
            self.put(units, &output.field, Leaf::typed(builder.finish()));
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
            let mut any = vec![0u64; words];
            units
                .units
                .iter()
                .for_each(|&unit| Bits::or(&mut any, rows(unit)));
            let mut lists: Vec<Vec<Variable>> = vec![Vec::new(); units.units.len()];
            let mut locals: smallvec::SmallVec<[usize; 4]> = smallvec::SmallVec::new();
            for rule in Bits::rows(&any) {
                for &(c, output) in &columns {
                    if !output.fills(rule) {
                        continue;
                    }
                    locals.clear();
                    locals.extend(
                        (0..units.units.len())
                            .filter(|&local| Bits::get(rows(units.units[local]), rule)),
                    );
                    if locals.is_empty() {
                        continue;
                    }
                    self.cell_values(
                        units,
                        (rule, c),
                        output,
                        &locals,
                        &mut faulted,
                        |local, value| lists[local].push(value),
                    );
                }
            }
            let mut builder = ColumnBuilder::with_capacity(lists.len());
            lists
                .into_iter()
                .for_each(|items| builder.push_variable(Variable::from_array(items)));
            self.put(units, field, Leaf::typed(builder.finish()));
        }
        if let Some(slot) = self.chosen.get_mut(block) {
            slot.firsts = chosen;
            slot.matched = matched;
        }
        self.cells_failed(block, table, faulted);
    }

    pub(super) fn table_demand(&self, block: usize, row: usize) -> Option<Demand> {
        if self.hosted(block, row) {
            return None;
        }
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
            None => Pick::Table(TableSelection::used(table.used(chosen, matched, row)))
                .collect_reads(plan, &mut demanded),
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
