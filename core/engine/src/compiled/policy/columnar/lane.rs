use super::{Bind, Failed, Fields, Leaves, Origin, Pass, Sheet, Slot};
use crate::compiled::bound::Outs;
use crate::compiled::leaf::{Dated, Leaf};
use crate::compiled::policy::entity::Entity;
use crate::compiled::shred::Shred;
use crate::compiled::vm::Vector;
use smallvec::{smallvec, SmallVec};
use std::sync::Arc;
use zen_expression::lane::{Binding, Columns, Dictionary, LaneProgram, Values};
use zen_expression::{Scope, Variable};

// Resolve repeated read sites once in the compiled region. Column
// numbers are local to Inputs, never indices into a particular Sheet.
pub(super) struct Inputs {
    keys: Vec<Arc<str>>,
    segmented: Vec<bool>,
    sites: Vec<Binding>,
}

impl Inputs {
    pub(super) fn compile(program: &LaneProgram) -> Option<Self> {
        let p = program.program();
        let mut keys: Vec<Arc<str>> = Vec::new();
        let mut sites = Vec::new();
        for key in p.read_sites() {
            let key = key?;
            let i = keys
                .iter()
                .position(|k| k.as_ref() == key)
                .unwrap_or_else(|| {
                    keys.push(Arc::from(key));
                    keys.len() - 1
                });
            sites.push(Binding::Column(i));
        }
        let segmented = keys.iter().map(|k| p.itemized(k)).collect();
        Some(Self {
            keys,
            sites,
            segmented,
        })
    }
}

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
        let scalar = Self::scalar(program);
        let cached = p.reads().any(|key| {
            self.sheet
                .entities
                .iter()
                .position(|e| e.active && e.path.as_ref() == key)
                .is_some_and(|at| {
                    // A scalar result can still enumerate a complete record, e.g.
                    // keys(refs[0]). A typed struct has only value validity and
                    // cannot distinguish a committed null from an absent field.
                    let entity = &self.sheet.entities[at];
                    (!scalar || !entity.flat() || entity.fields.iter().any(|f| !f.input))
                        && self.escaping(at, program)
                })
        });
        if cached {
            for key in p.reads() {
                if let Some(entity) = self
                    .sheet
                    .entities
                    .iter_mut()
                    .find(|e| e.active && e.path.as_ref() == key)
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
        if p.needs_scope() {
            if crate::compiled::census::Census::on() {
                crate::compiled::census::Census::record(
                    "policy rows | scope per row".into(),
                    positions.len(),
                    0,
                );
            }
            let mut scopes: Vec<Scope> = positions.iter().map(|&row| self.scope(row)).collect();
            self.localize(program, &mut scopes, positions);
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
        let shredded: SmallVec<[(usize, usize); 2]> = p
            .read_sites()
            .filter_map(|key| {
                let key = key.filter(|key| p.itemized(key))?;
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
                let path = self.sheet.entries[entry].path.clone();
                Some((entry, self.listing(Origin::Entry(entry), &path)?))
            })
            .collect();
        let mut used: SmallVec<[Slot; 8]> = SmallVec::new();
        let mut chains: Vec<(Arc<str>, Vec<(usize, Arc<str>)>)> = Vec::new();
        let mut rows = false;
        let mut bound: SmallVec<[Binding; 8]> = SmallVec::new();
        bound.extend(p.read_sites().map(|key| {
            let slot = match key {
                None => return Binding::Row,
                Some(key) if let Some(at) = self.field_column(key) => Slot::Evaluated(at),
                Some(key)
                    if let Some(at) = (!scalar).then(|| self.sheet.reference(key)).flatten() =>
                {
                    Slot::Reference(at)
                }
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
            Slot::Entry(entry) => {
                let entry = &self.sheet.entries[*entry];
                let leaf = entry
                    .leaf
                    .instants(Some(positions), || p.dated(&entry.path));
                Some((entry.path.clone(), leaf))
            }
            Slot::Reference(at) => Some(self.sheet.reference_values(*at)),
            Slot::Composed(at) if cached => {
                let entity = &self.sheet.entities[*at];
                let values: Vec<Variable> = (0..self.sheet.rows)
                    .map(|row| entity.compose(row).unwrap_or(Variable::Null))
                    .collect();
                Some((entity.path.clone(), Leaf::Any(values.into())))
            }
            Slot::Composed(_) | Slot::Listed(_) => None,
            Slot::Evaluated(at) => {
                let (key, leaf) = &self.evaluated[*at];
                Some((key.clone(), leaf.clone()))
            }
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
                        leaves: entity.read(p),
                    })
                }
                Slot::Listed(at) => {
                    let entity = self.listed[*at].entity.as_ref()?;
                    Some(Fields {
                        entity: *at,
                        listed: true,
                        leaves: entity.read(p),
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
        let domains: Vec<_> = parts
            .iter()
            .map(|part| {
                let entity = owner(part).expect("bound entity");
                (entity.path.as_ref(), entity.domain(&part.leaves))
            })
            .collect();
        let items: Vec<_> = domains.iter().map(|(_, d)| d.item()).collect();
        let lists: Vec<_> = domains
            .iter()
            .zip(&items)
            .map(|((key, d), item)| (*key, d.list(item)))
            .collect();
        let (mut next_view, mut next_list) = (views.iter(), lists.iter());
        let mut columns = Columns::with_capacity(self.sheet.rows, used.len());
        for slot in &used {
            match (slot, cached) {
                (Slot::Entry(_) | Slot::Under(_) | Slot::Evaluated(_) | Slot::Reference(_), _)
                | (Slot::Composed(_), true) => {
                    if let Some((path, view)) = next_view.next() {
                        columns = columns.column(path.as_ref(), view.lane_column());
                    }
                }
                (Slot::Composed(_), false) | (Slot::Listed(_), _) => {
                    if let Some((path, list)) = next_list.next() {
                        columns = columns.column(path, *list);
                    }
                }
            }
        }
        let special = self.plan.special(program, &columns);
        Self::execute_columns(
            self.runner,
            &mut self.faults,
            &self.state.context,
            special.as_deref().unwrap_or(program),
            positions,
            &columns,
            &bound,
            scopes.slice(),
        )
    }

    pub(super) fn run_direct(
        &mut self,
        program: &LaneProgram,
        inputs: &Inputs,
        positions: &[usize],
    ) -> Option<(Leaves<'a>, Failed)> {
        if !self.evaluated.is_empty() {
            return None;
        }
        // A segmented read borrows the current member registers. Never
        // substitute the original input list after a member commit.
        let mut views: SmallVec<[(usize, Leaf<'a>); 8]> = SmallVec::new();
        let mut segments: SmallVec<[_; 1]> = SmallVec::new();
        for (site, key) in inputs.keys.iter().enumerate() {
            if inputs.segmented[site] {
                let entity = self
                    .sheet
                    .entities
                    .iter()
                    .find(|e| e.active && e.path == *key)?;
                if entity.cached() || !entity.flat() {
                    return None;
                }
                segments.push((site, entity, entity.read(program.program())));
                continue;
            }
            if self
                .sheet
                .entities
                .iter()
                .any(|e| e.active && Sheet::related(&e.path, key).is_some())
            {
                return None;
            }
            let Bind::Column(index) = self.sheet.bind(key, positions, false) else {
                return None;
            };
            let entry = &self.sheet.entries[index];
            views.push((
                site,
                entry
                    .leaf
                    .instants(Some(positions), || program.program().dated(key)),
            ));
        }
        let domains: SmallVec<[_; 1]> = segments
            .iter()
            .map(|(_, entity, fields)| entity.domain(fields))
            .collect();
        let items: SmallVec<[_; 1]> = domains.iter().map(|d| d.item()).collect();
        let mut scalar = views.iter().peekable();
        let mut segmented = domains.iter().zip(&items);
        let mut columns = Columns::with_capacity(self.sheet.rows, inputs.keys.len());
        for (site, key) in inputs.keys.iter().enumerate() {
            let column = match scalar.next_if(|(at, _)| *at == site) {
                Some((_, leaf)) => leaf.lane_column(),
                None => {
                    let (domain, item) = segmented.next()?;
                    domain.list(item)
                }
            };
            columns = columns.column(key, column);
        }
        let scopes = crate::compiled::bound::Bound::blank(self.sheet.rows);
        crate::compiled::census::Census::movement("linked policy inputs", positions.len(), 0);
        let special = self.plan.special(program, &columns);
        Some(Self::execute_columns(
            self.runner,
            &mut self.faults,
            &self.state.context,
            special.as_deref().unwrap_or(program),
            positions,
            &columns,
            &inputs.sites,
            scopes.slice(),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_columns(
        runner: &mut zen_expression::lane::LaneRunner,
        faults: &mut Vec<(usize, usize, zen_expression::lane::Fault)>,
        context: &zen_expression::context::EvaluationContext,
        program: &LaneProgram,
        positions: &[usize],
        columns: &Columns,
        bound: &[Binding],
        scopes: &[Scope],
    ) -> (Leaves<'a>, Failed) {
        let mut outs = Outs::take();
        let subset = (positions.len() != scopes.len()).then_some(positions);
        let mut failed: Failed = smallvec![false; positions.len()];
        Self::prefer_codes(program, &mut outs);
        faults.clear();
        Vector {
            program,
            columns,
            sites: bound,
            context,
            scopes,
            selection: subset,
        }
        .run(runner, &mut outs, |at, stage, fault| {
            if let Some(f) = failed.get_mut(at) {
                *f = true;
            }
            faults.push((at, stage, fault));
        });
        let leaves = outs.iter_mut().map(Leaf::output).collect();
        outs.iter_mut()
            .for_each(zen_expression::lane::Output::prefer_text);
        (leaves, failed)
    }

    pub(super) fn listing(&mut self, origin: Origin, path: &Arc<str>) -> Option<usize> {
        let (source, rows) = match origin {
            Origin::Entry(entry) => (&self.sheet.entries[entry].leaf, self.sheet.rows),
            Origin::Field(at, field) => {
                let entity = &self.sheet.entities[at];
                (&entity.fields[field].leaf, entity.frame.children)
            }
        };
        let at = match self
            .listed
            .iter()
            .position(|listed| listed.origin == origin)
        {
            Some(at) if self.listed[at].source.same(source) => at,
            found => {
                let listed = super::Listed {
                    origin,
                    source: source.clone(),
                    entity: Self::shredded(source, path.clone(), rows),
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
        self.listed[at].entity.is_some().then_some(at)
    }

    fn shredded(leaf: &Leaf<'a>, path: Arc<str>, rows: usize) -> Option<Entity<'a>> {
        let dated = match leaf {
            Leaf::Dated(dated) if matches!(dated.raw().column().values, Values::Any(_)) => {
                Some(dated)
            }
            _ => None,
        };
        if let Some(records) = dated.is_none().then(|| leaf.records()).flatten() {
            let entity = Entity::listed(path, 0, &records);
            return entity.flat().then_some(entity);
        }
        let column = dated.map_or(leaf, |dated| dated.raw()).column();
        // A dictionary-backed member already has indexed field reads. Keep
        // it intact instead of building a column for every unrelated key.
        let compact = |item: &Variable| match item {
            Variable::Object(map) => map.borrow().shape().is_some(),
            _ => false,
        };
        let objects = match column.values {
            Values::Any(values) => values
                .iter()
                .find_map(|value| match value {
                    Variable::Array(items) => items.borrow().first().map(compact),
                    Variable::Null => None,
                    _ => Some(false),
                })
                .unwrap_or(false),
            Values::List {
                child: Dictionary::Any(items),
                ..
            } => items.first().is_some_and(compact),
            _ => false,
        };
        if !objects {
            return None;
        }
        let shred = Shred::sparse(&column, rows)?;
        if !shred.hosted.is_empty() {
            return None;
        }
        let mut entity = Entity::shredded(path.clone(), path, None, 0, shred);
        for field in entity.fields.iter_mut() {
            if let Some(dating) = dated.and_then(|dated| dated.within(&field.name)) {
                field.leaf = Dated::leaf(field.leaf.clone(), entity.frame.children, dating);
            }
        }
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
        outs.resize_with(p.output_count(), zen_expression::lane::Output::new);
        outs.iter_mut()
            .for_each(zen_expression::lane::Output::prefer_codes);
    }
}
