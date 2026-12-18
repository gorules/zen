use super::{Chosen, Pass, Units};
use crate::compiled::leaf::{Array, Bits, ColumnBuilder, Leaf};
use crate::compiled::policy::blocks::TableSelection;
use crate::compiled::policy::schedule::Demand;
use crate::compiled::policy::site::Pick;
use crate::compiled::table::{Picked, Table};
use crate::policy::blocks::{BlockKind, DecisionTableIr};
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::{Fault, LaneProgram};
use zen_expression::vm::VMError;

struct Faulted {
    row: usize,
    member: usize,
    rule: usize,
    column: usize,
    fault: Option<Fault>,
}

impl<'s, 'a> Pass<'s, 'a> {
    pub(super) fn table_select(&mut self, block: usize, table: &Table, units: &Units) {
        let count = units.units.len();
        let words = table.words();
        let mut matching = table.matching(count, self.extras());
        for (input, tested) in table.inputs() {
            let leaf = table.field(input).map(|field| {
                if let Some(leaf) = self
                    .direct(units, field)
                    .filter(|leaf| tested.is_none() || Self::plain(leaf))
                {
                    return leaf;
                }
                let (leaf, failed) = self.attempt(units, field);
                let mut faults = std::mem::take(&mut self.faults);
                for (local, _) in failed.iter().enumerate().filter(|(_, failed)| **failed) {
                    let fault = faults
                        .iter()
                        .position(|(i, _, _)| *i == local)
                        .map(|found| faults.swap_remove(found).2)
                        .unwrap_or(Fault::Unsupported("policy field"));
                    matching.field_failure(table, local, input, fault);
                }
                leaf
            });
            match (tested, leaf) {
                (Some(_), Some(leaf)) => {
                    let context = match table.draws {
                        true => self.state.context.picked(units.owners.clone()),
                        false => self.state.context.clone(),
                    };
                    table.matched(self.runner, &context, input, &leaf, &mut matching);
                }
                (_, leaf) => {
                    if let Some(leaf) = leaf {
                        self.hold(units, input, leaf);
                    }
                    table.plain(input, &mut matching, |program, locals| {
                        let (leaf, failed) = self.attempt(&units.subset(locals), program);
                        (leaf, failed, std::mem::take(&mut self.faults))
                    });
                }
            }
        }
        // A diagnostic consumes the original source and the fault saved at
        // the failing lane. Neither diagnostics nor trace rerun predicates.
        let plan = self.plan;
        let mut columns = None;
        matching.report(table, |local, rule, input, field, fault| {
            let BlockKind::DecisionTable(ir) = &plan.blocks.rules[block].kind else {
                unreachable!("table source")
            };
            let source = if field {
                table
                    .field(input)
                    .and_then(LaneProgram::source)
                    .map(Arc::from)
            } else {
                let columns = columns.get_or_insert_with(|| {
                    Self::table_columns(ir, table.inputs().count()).unwrap_or_default()
                });
                columns.get(input).and_then(|&at| {
                    ir.rules
                        .get(table.origin(rule) as usize)?
                        .get(&ir.inputs[at].id)
                        .cloned()
                })
            };
            let row = units.owners[local];
            if let Some(source) = source {
                let fault = match fault {
                    Fault::Unsupported("Parse") => {
                        let error = if table.field(input).is_some() {
                            LaneProgram::unary(&source).err()
                        } else {
                            LaneProgram::standard(&source).err()
                        };
                        Self::unparsed(error.map(|e| e.to_string()).unwrap_or_default())
                    }
                    fault => fault,
                };
                self.blame(block, row, source, fault);
            }
            self.faulted(row, "table failed");
        });
        if let Some(passed) = matching.tested.as_deref() {
            self.inputs_tested(block, table, units, passed);
        }
        let all = matching.all;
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
        self.evaluated.clear();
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
            faulted.push(Faulted {
                row: subset.owners[at],
                member: subset.units[at],
                rule,
                column,
                fault,
            });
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

    fn cells_failed(&mut self, block: usize, table: &Table, mut faulted: Vec<Faulted>) {
        // Physical output groups are column-major. The policy publishes
        // members, then rules, then cells in declaration order.
        faulted.sort_unstable_by_key(|f| (f.row, f.member, f.rule, f.column));
        faulted.dedup_by_key(|f| f.row);
        for Faulted {
            row,
            rule,
            column,
            fault,
            ..
        } in faulted
        {
            let cell = match &self.plan.blocks.rules[block].kind {
                BlockKind::DecisionTable(ir) => table
                    .picked()
                    .get(column)
                    .and_then(|output| ir.rules.get(table.origin(rule) as usize)?.get(&output.id))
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
