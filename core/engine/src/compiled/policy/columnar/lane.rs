use super::{Bind, Extent, Failed, Fields, Leaves, Pass, Sheet, Slot};
use crate::compiled::bound::Outs;
use crate::compiled::leaf::Leaf;
use crate::compiled::policy::entity::Entity;
use crate::compiled::shred::Shred;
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
        let cached = nested
            || (!Self::scalar(program)
                && p.site_keys.iter().flatten().any(|key| {
                    self.sheet
                        .entities
                        .iter()
                        .position(|e| e.active && e.path.as_ref() == key.as_str())
                        .is_some_and(|at| self.escaping(at, program))
                }));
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
            let mut faults = Vec::new();
            self.runner
                .evaluate_with(program, &context, &scopes, |at, result| match result {
                    Ok(value) => values[at] = value,
                    Err(error) => {
                        failed[at] = true;
                        if let zen_expression::IsolateError::VMError { source } = error {
                            faults.push((at, 0, zen_expression::lane::Fault::Vm(source)));
                        }
                    }
                });
            self.faults = faults;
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
        let shredded: SmallVec<[(usize, usize); 2]> = p
            .site_keys
            .iter()
            .zip(p.item_sites().iter())
            .filter_map(|(key, items)| {
                let (key, items) = key.as_deref().zip(items.as_deref())?;
                if self
                    .sheet
                    .entities
                    .iter()
                    .any(|e| e.active && e.path.as_ref() == key)
                {
                    return None;
                }
                let Bind::Column(entry) = self.sheet.bind(key, positions, false) else {
                    return None;
                };
                Some((entry, self.listing(entry, items)?))
            })
            .collect();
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
                    None => match self.sheet.bind(key, positions, false) {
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
                        Bind::Column(entry) => match shredded.iter().find(|(e, _)| *e == entry) {
                            Some(&(_, at)) => Slot::Listed(at),
                            None => Slot::Entry(entry),
                        },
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
            Slot::Composed(_) | Slot::Listed(_) => None,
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
                        listed: false,
                        leaves: (0..entity.fields.len())
                            .map(|f| (entity.fields[f].name.clone(), entity.view(f)))
                            .collect(),
                    })
                }
                Slot::Listed(at) => {
                    let entity = self.listed[*at].entity.as_ref()?;
                    Some(Fields {
                        entity: *at,
                        listed: true,
                        leaves: (0..entity.fields.len())
                            .map(|f| (entity.fields[f].name.clone(), entity.view(f)))
                            .collect(),
                    })
                }
                _ => None,
            })
            .collect();
        let (listed, entities) = (&self.listed, &self.sheet.entities);
        let owner = |part: &Fields| match part.listed {
            true => listed[part.entity].entity.as_ref(),
            false => entities.get(part.entity),
        };
        let shapes: Vec<Extent<'_>> = parts
            .iter()
            .filter_map(|part| {
                let entity = owner(part)?;
                Some(Extent {
                    len: entity.frame.children,
                    offsets: entity.frame.offsets.as_ref(),
                    validity: entity.frame.validity.as_deref().map(|bits| (bits, 0)),
                    items: entity.items(),
                })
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
            .map(|(f, shape)| Column {
                values: Values::Struct {
                    fields: f,
                    len: shape.len,
                },
                validity: shape.items,
            })
            .collect();
        let lists: Vec<(&str, Column)> = structs
            .iter()
            .zip(&shapes)
            .zip(&parts)
            .filter_map(|((child, shape), part)| {
                Some((
                    owner(part)?.path.as_ref(),
                    Column {
                        values: Values::List {
                            offsets: shape.offsets,
                            child: Dictionary::Column(child),
                        },
                        validity: shape.validity,
                    },
                ))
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
                (Slot::Composed(_), false) | (Slot::Listed(_), _) => {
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

    fn listing(&mut self, entry: usize, items: &[Arc<str>]) -> Option<usize> {
        let leaf = &self.sheet.entries[entry].leaf;
        let Values::Any(values) = leaf.column().values else {
            return None;
        };
        let source = values.as_ptr();
        let at = match self.listed.iter().position(|listed| listed.entry == entry) {
            Some(at) if Self::backing(&self.listed[at].source) == Some(source) => at,
            found => {
                let listed = super::Listed {
                    entry,
                    source: leaf.clone(),
                    entity: self.shredded(entry, values),
                };
                match found {
                    Some(at) => {
                        self.listed[at] = listed;
                        at
                    }
                    None => {
                        self.listed.push(listed);
                        self.listed.len() - 1
                    }
                }
            }
        };
        let entity = self.listed[at].entity.as_ref()?;
        items
            .iter()
            .all(|name| {
                entity.field(name).is_none_or(|field| {
                    !matches!(entity.fields[field].leaf.column().values, Values::Any(_))
                })
            })
            .then_some(at)
    }

    fn backing(leaf: &Leaf) -> Option<*const Variable> {
        match leaf.column().values {
            Values::Any(values) => Some(values.as_ptr()),
            _ => None,
        }
    }

    fn shredded(&self, entry: usize, values: &[Variable]) -> Option<Entity<'a>> {
        let first = values
            .iter()
            .find(|value| !matches!(value, Variable::Null))?;
        if !matches!(first, Variable::Array(_)) {
            return None;
        }
        let shred = Shred::sparse(&self.sheet.entries[entry].leaf.column(), self.sheet.rows)?;
        if !shred.hosted.is_empty() {
            return None;
        }
        let path = self.sheet.entries[entry].path.clone();
        let entity = Entity::shredded(path.clone(), path, None, entry, shred);
        entity.flat().then_some(entity)
    }

    fn projected(&self, key: &str, positions: &[usize]) -> Option<Vec<(usize, Arc<str>)>> {
        if self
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
