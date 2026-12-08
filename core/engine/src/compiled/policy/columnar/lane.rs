use super::{Bind, Extent, Failed, Fields, Leaves, Pass, Sheet, Slot};
use crate::compiled::bound::Outs;
use crate::compiled::leaf::Leaf;
use crate::compiled::policy::PolicyPlan;
use smallvec::{smallvec, SmallVec};
use std::sync::Arc;
use zen_expression::lane::{Binding, Column, Columns, Dictionary, LaneProgram, Values};
use zen_expression::{Scope, Variable};

impl<'s, 'a> Pass<'s, 'a> {
    pub(super) fn run(&mut self, program: &LaneProgram, positions: &[usize]) -> (Leaf<'a>, Failed) {
        let (mut leaves, failed) = self.run_outs(program, positions);
        let leaf = match leaves.is_empty() {
            true => Leaf::nulls(positions.len()),
            false => leaves.swap_remove(0),
        };
        (leaf, failed)
    }

    pub(super) fn run_outs(
        &mut self,
        program: &LaneProgram,
        positions: &[usize],
    ) -> (Leaves<'a>, Failed) {
        let p = program.program();
        let nested = p.site_keys.iter().flatten().any(|key| {
            self.sheet
                .entities
                .iter()
                .any(|e| e.active && e.path.as_ref() == key.as_str() && !e.flat())
        });
        let cached = nested || !PolicyPlan::scalar(program);
        if cached {
            for key in p.site_keys.iter().flatten() {
                if let Some(entity) = self
                    .sheet
                    .entities
                    .iter_mut()
                    .find(|e| e.active && e.path.as_ref() == key.as_str())
                {
                    if !entity.cached() && crate::compiled::census::Census::on() {
                        crate::compiled::census::Census::record(
                            "policy rows | entity materialized".into(),
                            entity.frame.children,
                            0,
                        );
                    }
                    entity.materialize();
                }
            }
        }
        self.faults.clear();
        let mut failed: Failed = smallvec![false; positions.len()];
        if p.writes_env || p.chain || p.opaque() || p.rows {
            if crate::compiled::census::Census::on() {
                crate::compiled::census::Census::record(
                    "policy rows | scope per row".into(),
                    positions.len(),
                    0,
                );
            }
            let scopes: Vec<Scope> = positions.iter().map(|&row| self.scope(row)).collect();
            let mut values = vec![Variable::Null; positions.len()];
            let context = match p.draws {
                true => self.state.context.rows(positions),
                false => self.state.context.clone(),
            };
            self.runner
                .evaluate_with(program, &context, &scopes, |at, result| match result {
                    Ok(value) => values[at] = value,
                    Err(_) => failed[at] = true,
                });
            return (smallvec![Leaf::Any(values.into())], failed);
        }
        for key in p.site_keys.iter().flatten() {
            let stale: Vec<usize> = self
                .sheet
                .entities
                .iter()
                .enumerate()
                .filter(|(_, entity)| {
                    entity.active
                        && Sheet::related(key, &entity.path)
                            .is_some_and(|o| o != std::cmp::Ordering::Equal)
                })
                .map(|(at, _)| at)
                .collect();
            stale.into_iter().for_each(|at| self.retire(at));
        }
        let mut columns = Columns::new(self.sheet.rows);
        let mut used: SmallVec<[Slot; 8]> = SmallVec::new();
        let mut chains: Vec<(Arc<str>, Vec<(usize, Arc<str>)>)> = Vec::new();
        let mut rows = false;
        let mut bound: SmallVec<[Binding; 8]> = SmallVec::new();
        bound.extend(p.site_keys.iter().map(|key| {
                let slot = match key.as_deref() {
                    None => return Binding::Row,
                    Some(key) => match self
                        .sheet
                        .entities
                        .iter()
                        .position(|e| e.active && e.path.as_ref() == key)
                    {
                        Some(entity) => Slot::Composed(entity),
                        None => match self.sheet.bind(key, positions, self.shared) {
                            Bind::Absent => return Binding::Absent,
                            Bind::Row => match chains.iter().position(|(k, _)| k.as_ref() == key) {
                                Some(at) => Slot::Under(at),
                                None => match self.projected(key, positions) {
                                    Some(chain) => {
                                        chains.push((Arc::from(key), chain));
                                        Slot::Under(chains.len() - 1)
                                    }
                                    None => {
                                        rows = true;
                                        return Binding::Row;
                                    }
                                },
                            },
                            Bind::Column(entry) => Slot::Entry(entry),
                        },
                    },
                };
                match used.iter().position(|e| *e == slot) {
                    Some(at) => Binding::Column(at),
                    None => {
                        used.push(slot);
                        Binding::Column(used.len() - 1)
                    }
                }
            }));
        let scopes = match rows {
            true => {
                if crate::compiled::census::Census::on() {
                    crate::compiled::census::Census::record(
                        "policy rows | row bound per row".into(),
                        positions.len(),
                        0,
                    );
                }
                crate::compiled::bound::Scopes::Owned(self.scopes(positions))
            }
            false => crate::compiled::bound::Bound::blank(self.sheet.rows),
        };
        let mut views: SmallVec<[(Arc<str>, Leaf<'a>); 8]> = SmallVec::new();
        views.extend(used.iter().filter_map(|slot| match slot {
                Slot::Entry(entry) => Some((
                    self.sheet.entries[*entry].path.clone(),
                    self.sheet.entries[*entry].leaf.clone(),
                )),
                Slot::Composed(at) if cached => {
                    let entity = &self.sheet.entities[*at];
                    let values: Vec<Variable> = (0..self.sheet.rows)
                        .map(|row| entity.compose(row).unwrap_or(Variable::Null))
                        .collect();
                    Some((entity.path.clone(), Leaf::Any(values.into())))
                }
                Slot::Composed(_) => None,
                Slot::Under(at) => {
                    let (key, chain) = &chains[*at];
                    let mut values = vec![Variable::Null; self.sheet.rows];
                    positions
                        .iter()
                        .for_each(|&row| values[row] = self.under(chain, row));
                    Some((key.clone(), Leaf::Any(values.into())))
                }
            }));
        let parts: Vec<Fields<'a>> = used
            .iter()
            .filter_map(|slot| match slot {
                Slot::Composed(at) if !cached => {
                    let entity = &self.sheet.entities[*at];
                    Some(Fields {
                        entity: *at,
                        leaves: (0..entity.fields.len())
                            .map(|f| (entity.fields[f].name.clone(), entity.view(f)))
                            .collect(),
                    })
                }
                _ => None,
            })
            .collect();
        let shapes: Vec<Extent<'_>> = parts
            .iter()
            .map(|part| {
                let entity = &self.sheet.entities[part.entity];
                Extent {
                    len: entity.frame.children,
                    offsets: entity.frame.offsets.as_ref(),
                    validity: entity.frame.validity.as_deref().map(|bits| (bits, 0)),
                }
            })
            .collect();
        let fields: Vec<Vec<(&str, Column)>> = parts
            .iter()
            .map(|part| {
                part.leaves
                    .iter()
                    .map(|(n, l)| (n.as_ref(), l.column()))
                    .collect()
            })
            .collect();
        let structs: Vec<Column> = fields
            .iter()
            .zip(&shapes)
            .map(|(f, shape)| {
                Column::new(Values::Struct {
                    fields: f,
                    len: shape.len,
                })
            })
            .collect();
        let lists: Vec<(&str, Column)> = structs
            .iter()
            .zip(&shapes)
            .zip(&parts)
            .map(|((child, shape), part)| {
                (
                    self.sheet.entities[part.entity].path.as_ref(),
                    Column {
                        values: Values::List {
                            offsets: shape.offsets,
                            child: Dictionary::Column(child),
                        },
                        validity: shape.validity,
                    },
                )
            })
            .collect();
        let (mut next_view, mut next_list) = (views.iter(), lists.iter());
        columns.columns.reserve_exact(used.len());
        for slot in &used {
            match (slot, cached) {
                (Slot::Entry(_), _) | (Slot::Under(_), _) | (Slot::Composed(_), true) => {
                    if let Some((path, view)) = next_view.next() {
                        columns = columns.column(path.as_ref(), view.column());
                    }
                }
                (Slot::Composed(_), false) => {
                    if let Some((path, list)) = next_list.next() {
                        columns = columns.column(path, *list);
                    }
                }
            }
        }
        let mut outs = Outs::take();
        let subset = (positions.len() != self.sheet.rows).then_some(positions);
        let special = self.plan.special(program, &columns);
        let program = special.as_deref().unwrap_or(program);
        Self::prefer_codes(program, &mut outs);
        let mut faults = Vec::new();
        self.runner.evaluate_sites(
            program,
            &self.state.context,
            scopes.slice(),
            &columns,
            &bound,
            subset,
            &mut outs,
            |at, stage, fault| {
                if let Some(f) = failed.get_mut(at) {
                    *f = true;
                }
                faults.push((at, stage, fault));
            },
        );
        self.faults = faults;
        let leaves = outs.iter_mut().map(Leaf::output).collect();
        outs.iter_mut()
            .for_each(zen_expression::lane::Output::prefer_text);
        (leaves, failed)
    }

    fn projected(&self, key: &str, positions: &[usize]) -> Option<Vec<(usize, Arc<str>)>> {
        if self.shared
            || self
                .sheet
                .entities
                .iter()
                .any(|e| e.active && Sheet::related(key, &e.path).is_some())
        {
            return None;
        }
        self.chain(key, positions).filter(|chain| !chain.is_empty())
    }

    pub(super) fn prefer_codes(program: &LaneProgram, outs: &mut Outs) {
        let p = program.program();
        outs.resize_with(p.outputs.len().max(1), zen_expression::lane::Output::new);
        outs.iter_mut()
            .for_each(zen_expression::lane::Output::prefer_codes);
    }
}
