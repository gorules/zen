use super::{Bind, Failed, Leaves, Origin, Pass, Sheet, Units};
use crate::compiled::bound::Outs;
use crate::compiled::core::list::Kin;
use crate::compiled::leaf::{Array, Bits, ColumnBuilder, Dict, Leaf, Literal};
use crate::compiled::policy::blocks::MatchSelection;
use crate::compiled::policy::schedule::{Demand, Event};
use crate::compiled::policy::site::Pick;
use crate::compiled::policy::{Native, PolicyPlan};
use crate::compiled::table::Table;
use smallvec::SmallVec;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::Fault;
use zen_expression::lane::{Binding, Column, Columns, Dictionary, Kind, LaneProgram, Values};
use zen_expression::vm::VMError;
use zen_expression::{Scope, Variable};
use zen_types::path::DotPath;
use zen_types::symbol::Symbol;

pub(super) enum Programs<'p> {
    Native(SmallVec<[&'p LaneProgram; 4]>),
    Table(&'p Table),
}

struct Every<F> {
    test: F,
    held: bool,
}

impl<'p, F: FnMut(&'p LaneProgram) -> bool> Extend<&'p LaneProgram> for Every<F> {
    fn extend<I: IntoIterator<Item = &'p LaneProgram>>(&mut self, programs: I) {
        for program in programs {
            if !self.held {
                return;
            }
            self.held = (self.test)(program);
        }
    }
}

impl<'p> Programs<'p> {
    pub(super) fn all(&self, test: impl FnMut(&'p LaneProgram) -> bool) -> bool {
        let mut every = Every { test, held: true };
        match self {
            Programs::Native(programs) => every.extend(programs.iter().copied()),
            Programs::Table(table) => table.programs_into(&mut every),
        }
        every.held
    }

    pub(super) fn any(&self, mut test: impl FnMut(&'p LaneProgram) -> bool) -> bool {
        !self.all(|program| !test(program))
    }

    pub(super) fn list(&self) -> SmallVec<[&'p LaneProgram; 4]> {
        match self {
            Programs::Native(programs) => programs.clone(),
            Programs::Table(table) => {
                let mut programs = SmallVec::new();
                table.programs_into(&mut programs);
                programs
            }
        }
    }
}

type Hoist = (Rc<[usize]>, Rc<[usize]>, Vec<usize>);

enum Outer<'a> {
    Entry(Leaf<'a>),
    Entity(usize, Vec<(Arc<str>, Leaf<'a>)>),
    Listed(usize, Vec<(Arc<str>, Leaf<'a>)>),
}

pub(super) enum Member {
    Field(usize),
    Nested(usize, Arc<str>),
    Root(usize),
    Under(Rc<[(usize, Arc<str>)]>),
    Owned(Option<usize>, Arc<str>, Box<Member>),
    List(usize),
    Closure,
    Absent,
    Scoped,
    Evaluated(usize),
}

impl<'s, 'a> Pass<'s, 'a> {
    pub(super) fn entity_of(&self, block: usize) -> Option<usize> {
        let path = self.owners.get(block)?.as_ref()?;
        self.sheet
            .entities
            .iter()
            .position(|e| e.active && e.path == *path)
    }

    pub(super) fn kids(&mut self, at: usize, positions: &[usize]) -> (Rc<[usize]>, Rc<[usize]>) {
        let full = positions.len() == self.sheet.rows;
        if let Some(kin) = self.kin.iter().find(|kin| full && kin.at == at) {
            return (kin.kids.clone(), kin.parents.clone());
        }
        if let Some((kids, parents)) = full
            .then(|| Kin::spans(&self.sheet.entities[at].frame, self.sheet.rows))
            .flatten()
        {
            self.kin
                .push(Kin::new(at, kids.clone(), parents.clone(), true));
            return (kids, parents);
        }
        let (kids, parents) = self.gather(at, positions);
        if full {
            let identity = self.sheet.entities[at].frame.identity(&kids);
            self.kin
                .push(Kin::new(at, kids.clone(), parents.clone(), identity));
        }
        (kids, parents)
    }

    fn identity(&self, at: usize, kids: &Rc<[usize]>) -> bool {
        match self
            .kin
            .iter()
            .find(|kin| kin.at == at && Rc::ptr_eq(&kin.kids, kids))
        {
            Some(kin) => kin.identity,
            None => self.sheet.entities[at].frame.identity(kids),
        }
    }

    fn broadcast(&self, entry: usize, parents: &Rc<[usize]>) -> Option<Leaf<'a>> {
        let column = self.sheet.entries[entry].leaf.column();
        let (Values::Scaled { mant, scale }, None) = (column.values, column.validity) else {
            return None;
        };
        let codes = self
            .kin
            .iter()
            .find(|kin| Rc::ptr_eq(&kin.parents, parents))?
            .codes()?;
        let dict = Dict::Scaled {
            mant: mant.to_vec(),
            scale: scale.to_vec(),
        };
        Some(Leaf::typed(Array::coded(codes, Rc::new(dict))))
    }

    pub(super) fn gather(&self, at: usize, positions: &[usize]) -> (Rc<[usize]>, Rc<[usize]>) {
        let frame = &self.sheet.entities[at].frame;
        let (kids, parents) =
            Kin::gather(positions, frame.children, |row| frame.range(row), |_, _| {});
        (kids.into(), parents.into())
    }

    pub(super) fn site(&self, at: usize, key: Option<&str>, rows: &[usize]) -> Member {
        let Some(key) = key else {
            return Member::Closure;
        };
        if let Some(at) = self.field_column(key) {
            return Member::Evaluated(at);
        }
        let entity = &self.sheet.entities[at];
        let owner = |field: &str| {
            entity
                .owner
                .as_deref()
                .filter(|owner| DotPath::within(field, owner))
        };
        match DotPath::tail(key, &entity.name) {
            Some(field) if let Some(owner) = owner(field) => {
                let rooted = DotPath::tail(field, owner)
                    .zip(entity.path.rsplit_once('.'))
                    .map(|(rest, (parent, _))| {
                        (rest, self.rooted(&format!("{parent}.{rest}"), rows))
                    });
                let mut shadows = entity
                    .fields
                    .iter()
                    .enumerate()
                    .filter(|(_, f)| DotPath::overlaps(&f.name, owner));
                let plain = |rooted: &Member| {
                    entity.items.is_none() || !matches!(rooted, Member::Root(_) | Member::Under(_))
                };
                match (rooted, shadows.next(), shadows.next()) {
                    (Some((_, rooted)), None, _) if plain(&rooted) => rooted,
                    (
                        Some((
                            rest,
                            rooted @ (Member::Root(_) | Member::Under(_) | Member::Absent),
                        )),
                        shadow,
                        None,
                    ) if shadow.is_none_or(|(_, f)| *f.name == *owner) => Member::Owned(
                        shadow.map(|(field, _)| field),
                        Arc::from(rest),
                        Box::new(rooted),
                    ),
                    _ => Member::Scoped,
                }
            }
            Some(field) if entity.overlaps(field) => {
                let mut over = entity
                    .fields
                    .iter()
                    .enumerate()
                    .filter(|(_, f)| DotPath::overlaps(&f.name, field));
                match (over.next(), over.next()) {
                    (Some((index, f)), None) => DotPath::tail(field, &f.name)
                        .map_or(Member::Scoped, |rest| {
                            Member::Nested(index, Arc::from(rest))
                        }),
                    _ => Member::Scoped,
                }
            }
            Some(field) => entity.field(field).map_or(Member::Absent, Member::Field),
            None if key == entity.name.as_ref() || key.starts_with('$') => Member::Scoped,
            None if key == entity.path.as_ref() => Member::List(at),
            None => self.rooted(key, rows),
        }
    }

    fn rooted(&self, key: &str, rows: &[usize]) -> Member {
        let mut related = self
            .sheet
            .entities
            .iter()
            .enumerate()
            .filter(|(_, e)| e.active && Sheet::related(key, &e.path).is_some());
        if let Some((list, entity)) = related.next() {
            return match *entity.path == *key && related.next().is_none() {
                true => Member::List(list),
                false => Member::Scoped,
            };
        }
        match self.sheet.bind(key, rows, false) {
            Bind::Column(entry) => Member::Root(entry),
            Bind::Absent => Member::Absent,
            Bind::Row => match self.chain(key, rows) {
                Some(chain) if !chain.is_empty() => Member::Under(chain.into()),
                Some(_) => Member::Absent,
                None => Member::Scoped,
            },
        }
    }

    pub(super) fn chain(&self, key: &str, rows: &[usize]) -> Option<Vec<(usize, Arc<str>)>> {
        let raw = |entry: &str| {
            let mut path = entry.to_string();
            DotPath::tail(key, entry).is_some_and(|rest| {
                rest.split('.').all(|segment| {
                    path.push('.');
                    path.push_str(segment);
                    !self.artifact.data_model_paths.declares(&path)
                })
            })
        };
        self.sheet.under(key, rows, raw)
    }

    fn owned(&self, member: &Member, parents: &Rc<[usize]>) -> Leaf<'a> {
        match member {
            Member::Root(entry) => self
                .broadcast(*entry, parents)
                .unwrap_or_else(|| self.sheet.entries[*entry].leaf.pick(parents)),
            Member::Under(chain) => {
                Leaf::Any(parents.iter().map(|&row| self.under(chain, row)).collect())
            }
            _ => Leaf::nulls(parents.len()),
        }
    }

    pub(super) fn under(&self, chain: &[(usize, Arc<str>)], row: usize) -> Variable {
        let entries = &self.sheet.entries;
        chain
            .iter()
            .find(|(entry, _)| entries[*entry].holds(row))
            .map_or(Variable::Null, |(entry, rest)| {
                let value = entries[*entry].leaf.get(row);
                match rest.is_empty() {
                    true => value,
                    false => value.dot(rest).unwrap_or(Variable::Null),
                }
            })
    }

    fn fielded(&self, at: usize, key: &str) -> bool {
        if key.is_empty() {
            return true;
        }
        let entity = &self.sheet.entities[at];
        DotPath::tail(key, &entity.name).is_some_and(|field| !field.is_empty())
    }

    fn field_of(&self, at: usize, key: &Arc<str>) -> Option<Option<Arc<str>>> {
        if key.is_empty() {
            return Some(None);
        }
        let entity = &self.sheet.entities[at];
        let field = DotPath::tail(key, &entity.name)?;
        (!field.is_empty()).then(|| Some(Arc::from(field)))
    }

    pub(super) fn native(plan: &PolicyPlan, block: usize) -> Option<&Native> {
        plan.flat(block).native()
    }

    pub(super) fn block(
        plan: &PolicyPlan,
        block: usize,
    ) -> Option<(Programs<'_>, SmallVec<[&Arc<str>; 2]>)> {
        match (Self::native(plan, block), &plan.flat(block).table) {
            (Some(native), _) => {
                let key = match native {
                    Native::Expression { key, .. } => key,
                    Native::Assertion { ir, .. } => &ir.output,
                    Native::Match { ir, .. } => &ir.key,
                };
                Some((
                    Programs::Native(Self::programs(native)),
                    smallvec::smallvec![key],
                ))
            }
            (None, Some(table)) => Some((
                Programs::Table(table),
                table.picked().iter().map(|o| &o.field).collect(),
            )),
            (None, None) => None,
        }
    }

    pub(super) fn programs(native: &Native) -> SmallVec<[&LaneProgram; 4]> {
        match native {
            Native::Expression { program, .. } => smallvec::smallvec![program.as_ref()],
            Native::Assertion { conditions, .. } => conditions.iter().collect(),
            Native::Match {
                conditions, values, ..
            } => conditions.iter().chain(values.iter()).flatten().collect(),
        }
    }

    pub(super) fn supported(&self, at: usize, block: usize) -> bool {
        Self::block(self.plan, block)
            .is_some_and(|(_, keys)| keys.iter().all(|key| self.fielded(at, key)))
    }

    fn scoped(program: &LaneProgram) -> bool {
        let p = program.program();
        p.writes_env || p.chain || p.opaque() || p.rows
    }

    fn visible(&self, at: usize, program: &LaneProgram) -> bool {
        let entity = &self.sheet.entities[at];
        let owner = entity.owner.as_deref();
        let parent = entity
            .path
            .rsplit_once('.')
            .map_or("", |(parent, _)| parent);
        let seen =
            |path: &str| path != &*entity.path && Sheet::related(path, &entity.path).is_some();
        Self::scoped(program)
            || program.program().site_keys.iter().flatten().any(|key| {
                match DotPath::tail(key, &entity.name) {
                    Some(field) => owner.is_some_and(|owner| {
                        DotPath::within(field, owner)
                            && match DotPath::tail(field, owner).filter(|rest| !rest.is_empty()) {
                                Some(rest) if parent.is_empty() => seen(rest),
                                Some(rest) => seen(&format!("{parent}.{rest}")),
                                None => true,
                            }
                    }),
                    None if **key == *entity.name => owner.is_some(),
                    None => key.starts_with('$') || seen(key),
                }
            })
    }

    pub(super) fn phases(&self, at: usize, kids: &[usize], parents: &[usize]) -> Vec<Scope> {
        let entity = &self.sheet.entities[at];
        let parent = entity.path.rsplit_once('.').map(|(parent, _)| parent);
        let alias = Symbol::from(entity.name.as_ref());
        let owner = entity.owner.as_deref().map(Symbol::from);
        let mut last: Option<(usize, Variable)> = None;
        kids.iter()
            .zip(parents)
            .map(|(&kid, &row)| {
                let base = match &last {
                    Some((seen, base)) if *seen == row => base.shallow_clone(),
                    _ => {
                        let base = self.sheet.view(row);
                        last = Some((row, base.shallow_clone()));
                        base
                    }
                };
                let scope = base.depth_clone(1);
                let mut item = entity.item(kid);
                if let (Some(owner), Variable::Object(fields)) = (&owner, &item) {
                    if !fields.borrow().contains_key(owner) {
                        let held = parent
                            .and_then(|parent| base.dot(parent))
                            .unwrap_or(Variable::Null);
                        item = item.depth_clone(1);
                        if let Variable::Object(fields) = &item {
                            fields.borrow_mut().insert(owner.clone(), held);
                        }
                    }
                }
                if let Variable::Object(fields) = &scope {
                    let mut fields = fields.borrow_mut();
                    fields.remove(&Variable::dollar_key());
                    fields.insert(alias.clone(), item);
                }
                Scope::new(scope)
            })
            .collect()
    }

    pub(super) fn sequential(&self, at: usize, block: usize) -> bool {
        let entity = &self.sheet.entities[at];
        Self::block(self.plan, block).is_some_and(|(programs, keys)| {
            programs.any(|program| {
                self.visible(at, program)
                    || program
                        .program()
                        .site_keys
                        .iter()
                        .flatten()
                        .any(|key| **key == *entity.path)
                        && !Self::siblings(program, &entity.path, &entity.name, &keys)
            })
        })
    }

    fn waves(
        &self,
        at: usize,
        kids: &[usize],
        parents: &[usize],
    ) -> Vec<(Rc<[usize]>, Rc<[usize]>)> {
        let frame = &self.sheet.entities[at].frame;
        let mut waves: Vec<(Vec<usize>, Vec<usize>)> = Vec::new();
        for (&kid, &row) in kids.iter().zip(parents) {
            let position = kid - frame.range(row).map_or(kid, |(start, _)| start);
            if waves.len() <= position {
                waves.resize_with(position + 1, Default::default);
            }
            waves[position].0.push(kid);
            waves[position].1.push(row);
        }
        waves
            .into_iter()
            .map(|(kids, parents)| (kids.into(), parents.into()))
            .collect()
    }

    pub(super) fn siblings(
        program: &LaneProgram,
        path: &str,
        name: &str,
        keys: &[&Arc<str>],
    ) -> bool {
        let written: SmallVec<[&str; 4]> = keys
            .iter()
            .filter_map(|key| DotPath::tail(key, name))
            .collect();
        program.program().source_paths(path).is_some_and(|fields| {
            fields
                .iter()
                .all(|field| written.iter().all(|w| Sheet::related(field, w).is_none()))
        })
    }

    fn composed(&self, at: usize, parents: &[usize]) -> Leaf<'a> {
        let entity = &self.sheet.entities[at];
        let mut last: Option<(usize, Variable)> = None;
        let values: Vec<Variable> = parents
            .iter()
            .map(|&row| match &last {
                Some((seen, value)) if *seen == row => value.clone(),
                _ => {
                    let value = entity.compose(row).unwrap_or(Variable::Null);
                    last = Some((row, value.clone()));
                    value
                }
            })
            .collect();
        Leaf::Any(values.into())
    }

    fn member_run(
        &mut self,
        at: usize,
        program: &LaneProgram,
        kids: &Rc<[usize]>,
        parents: &Rc<[usize]>,
    ) -> (Leaf<'a>, Failed) {
        let (mut leaves, failed) = self.member_outs(at, program, kids, parents);
        let leaf = match leaves.is_empty() {
            true => Leaf::nulls(kids.len()),
            false => leaves.swap_remove(0),
        };
        (leaf, failed)
    }

    pub(super) fn scalar(program: &LaneProgram) -> bool {
        let p = program.program();
        let regs = match p.outputs.is_empty() {
            true => std::slice::from_ref(&p.out),
            false => p.outputs.as_slice(),
        };
        regs.iter().all(|r| {
            matches!(
                p.kinds.get(*r as usize),
                Some(Kind::Num | Kind::Bool | Kind::Str)
            )
        })
    }

    fn liftable(&self, at: usize, program: &LaneProgram, parents: &Rc<[usize]>) -> bool {
        let p = program.program();
        !p.draws
            && Self::scalar(program)
            && p.site_keys.iter().all(|key| {
                matches!(
                    self.site(at, key.as_deref(), parents),
                    Member::Root(_)
                        | Member::Under(_)
                        | Member::List(_)
                        | Member::Absent
                        | Member::Closure
                )
            })
    }

    fn split(
        &self,
        at: usize,
        pick: &LaneProgram,
        conditions: &[Option<LaneProgram>],
        parents: &Rc<[usize]>,
    ) -> bool {
        parents.windows(2).any(|pair| pair[0] == pair[1])
            && !self.liftable(at, pick, parents)
            && conditions
                .iter()
                .flatten()
                .any(|condition| self.liftable(at, condition, parents))
    }

    fn hoisted(&self, at: usize, program: &LaneProgram, parents: &Rc<[usize]>) -> Option<Hoist> {
        let p = program.program();
        if p.draws || !Self::scalar(program) {
            return None;
        }
        let mut owners: Vec<usize> = Vec::new();
        let mut codes: Vec<usize> = Vec::with_capacity(parents.len());
        let mut first: Vec<usize> = Vec::new();
        for (local, &row) in parents.iter().enumerate() {
            if owners.last() != Some(&row) {
                owners.push(row);
                first.push(local);
            }
            codes.push(owners.len() - 1);
        }
        if owners.len() == parents.len() {
            return None;
        }
        self.liftable(at, program, parents)
            .then(|| (owners.into(), codes.into(), first))
    }

    pub(super) fn escaping(&self, at: usize, program: &LaneProgram) -> bool {
        let entity = &self.sheet.entities[at];
        program
            .program()
            .source_items(&entity.path)
            .is_none_or(|items| {
                items.escapes || items.fields.iter().any(|field| entity.overlaps(field))
            })
    }

    pub(super) fn member_outs(
        &mut self,
        at: usize,
        program: &LaneProgram,
        kids: &Rc<[usize]>,
        parents: &Rc<[usize]>,
    ) -> (Leaves<'a>, Failed) {
        let p = program.program();
        let count = kids.len();
        let mut failed: Failed = smallvec::smallvec![false; count];
        if count == 0 {
            return (Leaves::new(), failed);
        }
        if let Some((owners, codes, first)) = self.hoisted(at, program, parents) {
            let (leaves, narrow) = self.member_outs(at, program, &owners, &owners);
            let faults = std::mem::take(&mut self.faults);
            self.faults = faults
                .into_iter()
                .map(|(owner, stage, fault)| (first[owner], stage, fault))
                .collect();
            codes
                .iter()
                .zip(failed.iter_mut())
                .for_each(|(&owner, f)| *f = narrow[owner]);
            let leaves = leaves.iter().map(|leaf| leaf.pick(&codes)).collect();
            return (leaves, failed);
        }
        if Self::scoped(program) {
            let mut scopes = self.phases(at, kids, parents);
            self.localize(program, &mut scopes, kids);
            let mut values = vec![Variable::Null; count];
            let context = match p.draws {
                true => self.state.context.rows(parents),
                false => self.state.context.clone(),
            };
            let mut faults = Vec::new();
            self.runner
                .evaluate_with(program, &context, &scopes, |at, result| match result {
                    Ok(value) => values[at] = value,
                    Err(error) => {
                        failed[at] = true;
                        if let zen_expression::IsolateError::VMError { source } = error {
                            faults.push((at, 0, Fault::Vm(source)));
                        }
                    }
                });
            self.faults = faults;
            return (smallvec::smallvec![Leaf::Any(values.into())], failed);
        }
        let nested: SmallVec<[(usize, usize); 1]> = p
            .site_keys
            .iter()
            .filter_map(|key| {
                let key = key.as_deref().filter(|key| p.itemized(key))?;
                let Member::Field(field) = self.site(at, Some(key), parents) else {
                    return None;
                };
                let given = self.sheet.entities[at].fields[field].present.is_none();
                let origin = given.then_some(Origin::Field(at, field))?;
                Some((field, self.listing(origin, &Arc::from(key))?))
            })
            .collect();
        let mut views: smallvec::SmallVec<[(&str, Leaf<'a>); 8]> = smallvec::SmallVec::new();
        let mut outer: smallvec::SmallVec<[(usize, Outer<'a>); 1]> = smallvec::SmallVec::new();
        let identity = self.identity(at, kids);
        let mut scoped = false;
        let mut bound: smallvec::SmallVec<[Binding; 8]> = smallvec::SmallVec::new();
        bound.extend(p.site_keys.iter().map(|key| {
            let name: &str = key.as_deref().unwrap_or("");
            if let Some(position) = views.iter().position(|(k, _)| *k == name) {
                return Binding::Column(position);
            }
            let leaf = match self.site(at, key.as_deref(), parents) {
                Member::Field(field) => match nested.iter().find(|(f, _)| *f == field) {
                    Some(&(_, listed)) => {
                        let entity = self.listed[listed].entity.as_ref();
                        let fields = entity.map(|entity| entity.read(p)).unwrap_or_default();
                        outer.push((views.len(), Outer::Listed(listed, fields)));
                        Leaf::nulls(0)
                    }
                    None => {
                        let view = self.sheet.entities[at].view(field);
                        let view = view.instants(Some(kids), || p.dated(name));
                        match identity {
                            true => view,
                            false => view.pick(kids),
                        }
                    }
                },
                Member::Evaluated(field) if identity => self.evaluated[field].1.clone(),
                Member::Evaluated(field) => self.evaluated[field].1.pick(kids),
                Member::Nested(field, rest) => {
                    let view = self.sheet.entities[at].view(field);
                    let view = match identity {
                        true => view,
                        false => view.pick(kids),
                    };
                    Leaf::Any(
                        (0..count)
                            .map(|i| view.get(i).dot(&rest).unwrap_or(Variable::Null))
                            .collect(),
                    )
                }
                Member::Root(entry)
                    if self.sheet.entries[entry].leaf.column().items().is_some() =>
                {
                    let list = self.sheet.entries[entry].leaf.clone();
                    outer.push((views.len(), Outer::Entry(list)));
                    Leaf::nulls(0)
                }
                member @ (Member::Root(_) | Member::Under(_)) => self.owned(&member, parents),
                Member::Owned(shadow, rest, owner) => {
                    let theirs = self.owned(&owner, parents);
                    let entity = &self.sheet.entities[at];
                    let own = shadow.map(|field| (field, entity.view(field)));
                    Leaf::Any(
                        kids.iter()
                            .enumerate()
                            .map(|(i, &kid)| match &own {
                                _ if entity.void(kid) => Variable::Null,
                                Some((field, view)) if entity.holds(*field, kid) => {
                                    view.get(kid).dot(&rest).unwrap_or(Variable::Null)
                                }
                                _ => theirs.get(i),
                            })
                            .collect(),
                    )
                }
                Member::List(list) if !self.escaping(list, program) => {
                    outer.push((
                        views.len(),
                        Outer::Entity(list, self.sheet.entities[list].read(p)),
                    ));
                    Leaf::nulls(0)
                }
                Member::List(list) => self.composed(list, parents),
                Member::Closure => return Binding::Row,
                Member::Absent => return Binding::Absent,
                Member::Scoped => {
                    scoped = true;
                    return Binding::Row;
                }
            };
            views.push((name, leaf));
            Binding::Column(views.len() - 1)
        }));
        let parts: smallvec::SmallVec<[Vec<(&str, Column)>; 1]> = outer
            .iter()
            .map(|(_, outer)| match outer {
                Outer::Entry(_) => Vec::new(),
                Outer::Entity(_, fields) | Outer::Listed(_, fields) => fields
                    .iter()
                    .map(|(name, leaf)| (name.as_ref(), leaf.column()))
                    .collect(),
            })
            .collect();
        let owner = |outer: &Outer<'a>| match outer {
            Outer::Entry(_) => None,
            Outer::Entity(list, _) => self.sheet.entities.get(*list),
            Outer::Listed(list, _) => self.listed[*list].entity.as_ref(),
        };
        let items: smallvec::SmallVec<[Column; 1]> = outer
            .iter()
            .zip(&parts)
            .map(|((_, outer), fields)| match (outer, owner(outer)) {
                (Outer::Entry(leaf), _) => leaf.column(),
                (_, entity) => Column {
                    values: Values::Struct {
                        fields,
                        len: entity.map_or(0, |entity| entity.frame.children),
                    },
                    validity: entity.and_then(|entity| entity.items()),
                },
            })
            .collect();
        let lists: smallvec::SmallVec<[Column; 1]> = outer
            .iter()
            .zip(&items)
            .map(|((_, outer), item)| match owner(outer) {
                None => *item,
                Some(entity) => Column {
                    values: Values::List {
                        offsets: &entity.frame.offsets,
                        child: Dictionary::Column(item),
                    },
                    validity: entity.frame.validity.as_deref().map(|bits| (bits, 0)),
                },
            })
            .collect();
        let rows = |outer: &Outer<'a>| match outer {
            Outer::Listed(..) => kids,
            Outer::Entry(_) | Outer::Entity(..) => parents,
        };
        let valid: smallvec::SmallVec<[Option<Vec<u64>>; 1]> = lists
            .iter()
            .zip(&outer)
            .map(|(list, (_, outer))| {
                list.validity?;
                let mut bits = vec![0u64; count.div_ceil(64)];
                for (at, &row) in rows(outer).iter().enumerate() {
                    Bits::set(&mut bits, at, list.valid(row));
                }
                Some(bits)
            })
            .collect();
        let keys: smallvec::SmallVec<[Vec<i32>; 1]> = outer
            .iter()
            .map(|(_, outer)| rows(outer).iter().map(|&row| row as i32).collect())
            .collect();
        let mut columns = Columns::with_capacity(count, views.len());
        for (position, (name, view)) in views.iter().enumerate() {
            let column = match outer.iter().position(|(at, _)| *at == position) {
                Some(at) => Column {
                    values: Values::Dict {
                        keys: &keys[at],
                        values: Dictionary::Column(&lists[at]),
                    },
                    validity: valid[at].as_deref().map(|bits| (bits, 0)),
                },
                None => view.column(),
            };
            columns = columns.column(name, column);
        }
        let scopes = match scoped {
            true => crate::compiled::bound::Scopes::Owned(self.phases(at, kids, parents)),
            false => crate::compiled::bound::Bound::blank(count),
        };
        let mut outs = Outs::take();
        let special = self.plan.special(program, &columns);
        let program = special.as_deref().unwrap_or(program);
        Self::prefer_codes(program, &mut outs);
        let context = match program.program().draws {
            true => self.state.context.rows(parents),
            false => self.state.context.clone(),
        };
        let mut faults = Vec::new();
        self.runner.evaluate_sites(
            program,
            &context,
            scopes.slice(),
            &columns,
            &bound,
            None,
            &mut outs,
            |child, stage, fault| {
                if let Some(f) = failed.get_mut(child) {
                    *f = true;
                }
                faults.push((child, stage, fault));
            },
        );
        self.faults = faults;
        let leaves = outs.iter_mut().map(Leaf::output).collect();
        outs.iter_mut()
            .for_each(zen_expression::lane::Output::prefer_text);
        (leaves, failed)
    }

    pub(super) fn member_raise(&mut self, blocks: &[usize], parents: &[usize], failed: &[bool]) {
        self.member_staged(blocks, parents);
        self.member_fail(parents, failed);
    }

    pub(super) fn member_diagnosed(
        &mut self,
        at: usize,
        mut pending: Vec<(usize, usize, Fault)>,
        kids: &Rc<[usize]>,
        parents: &Rc<[usize]>,
    ) {
        pending.sort_by_key(|&(block, local, _)| (block, local));
        let plan = self.plan;
        let total = self.sheet.entities[at].frame.children;
        for group in pending.chunk_by(|a, b| a.0 == b.0) {
            let block = group[0].0;
            if let Some(Native::Match { conditions, .. }) = Self::native(plan, block) {
                let mut open: Vec<usize> = group.iter().map(|&(_, local, _)| local).collect();
                let valued = group
                    .iter()
                    .map(|(_, local, fault)| (*local, fault.clone()))
                    .collect();
                let mut scratch: Vec<Option<usize>> = vec![None; total];
                self.member_chose(
                    at,
                    block,
                    conditions,
                    kids,
                    parents,
                    &mut open,
                    &mut scratch,
                    valued,
                );
            }
        }
    }

    pub(super) fn member_staged(
        &mut self,
        blocks: &[usize],
        parents: &[usize],
    ) -> Vec<(usize, usize, Fault)> {
        let mut pending = Vec::new();
        let mut faults = std::mem::take(&mut self.faults);
        if let Some(stages) = (!faults.is_empty()).then(|| self.stages(blocks)).flatten() {
            faults.retain(|(_, _, fault)| {
                !matches!(fault, Fault::Vm(VMError::NumberConversionError))
            });
            for (at, stage, fault) in faults {
                let Some(&row) = parents.get(at) else {
                    continue;
                };
                match stages.get(stage) {
                    Some(&super::Stage::Expression(block)) => self.expressed(block, row, fault),
                    Some(&super::Stage::Condition(block, at)) => {
                        self.asserted(block, at, row, fault)
                    }
                    Some(&super::Stage::Match(block)) => pending.push((block, at, fault)),
                    None => {}
                }
            }
        }
        pending
    }

    fn members_raised(
        &mut self,
        block: usize,
        parents: &[usize],
        faults: Vec<(usize, usize, Fault)>,
        raise: fn(&mut Self, usize, usize, usize, Fault),
    ) {
        for (at, part, fault) in faults {
            if let Some(&row) = parents.get(at) {
                raise(self, block, part, row, fault);
            }
        }
    }

    pub(super) fn member_fail(&mut self, parents: &[usize], failed: &[bool]) {
        if !failed.contains(&true) {
            return;
        }
        for (&row, &f) in parents.iter().zip(failed) {
            if f {
                self.faulted(row, "member lane failed");
            }
        }
    }

    pub(super) fn member_write(
        &mut self,
        at: usize,
        key: &Arc<str>,
        leaf: Leaf<'a>,
        kids: &Rc<[usize]>,
    ) {
        self.wrote(key, &leaf, kids);
        if let Some(Some(field)) = self.field_of(at, key) {
            self.sheet.entities[at].write(field.clone(), Self::settled(leaf), kids);
            self.sheet.relink(at, &field);
        }
    }

    pub(super) fn settled(leaf: Leaf<'a>) -> Leaf<'a> {
        let typed = match leaf.column().values {
            Values::Any(values) => crate::compiled::shred::Shred::scalars(values),
            _ => None,
        };
        typed.map_or(leaf, Leaf::typed)
    }

    pub(super) fn member(&mut self, at: usize, block: usize, event: Event, positions: &[usize]) {
        let (kids, parents) = self.kids(at, positions);
        match event {
            Event::Commit(_) if self.sequential(at, block) => {
                for (kids, parents) in self.waves(at, &kids, &parents) {
                    self.member_on(at, block, event, kids, parents);
                }
            }
            _ => self.member_on(at, block, event, kids, parents),
        }
    }

    fn member_on(
        &mut self,
        at: usize,
        block: usize,
        event: Event,
        kids: Rc<[usize]>,
        parents: Rc<[usize]>,
    ) {
        let plan = self.plan;
        if let (None, Some(table)) = (Self::native(plan, block), &plan.flat(block).table) {
            let units = Units {
                member: Some(at),
                units: kids,
                owners: parents,
            };
            return match event {
                Event::Select(block) => self.table_select(block, table, &units),
                Event::Commit(block) => self.table_commit(block, table, &units),
            };
        }
        match (event, Self::native(plan, block)) {
            (Event::Commit(_), Some(Native::Expression { key, program })) => {
                let (leaf, failed) = self.member_run(at, program, &kids, &parents);
                self.member_raise(&[block], &parents, &failed);
                self.member_write(at, key, leaf, &kids);
            }
            (Event::Commit(_), Some(Native::Assertion { ir, conditions })) => {
                let mut truths: Vec<Vec<u64>> = Vec::with_capacity(conditions.len());
                let mut faults: Vec<(usize, usize, Fault)> = Vec::new();
                let mut failing = vec![false; parents.len()];
                for (condition, program) in conditions.iter().enumerate() {
                    let (leaf, failed) = self.member_run(at, program, &kids, &parents);
                    if failed.contains(&true) {
                        let raised = std::mem::take(&mut self.faults);
                        faults.extend(raised.into_iter().map(|(kid, _, f)| (kid, condition, f)));
                        failing.iter_mut().zip(&failed).for_each(|(f, &x)| *f |= x);
                    }
                    truths.push(leaf.truths(kids.len()));
                }
                self.members_raised(block, &parents, faults, Self::asserted);
                self.member_fail(&parents, &failing);
                self.tested(&truths, &kids);
                let bits = Self::folded(ir, &truths, kids.len());
                let leaf = Leaf::typed(Array::parts(
                    crate::compiled::leaf::Store::Bool(bits),
                    None,
                    kids.len(),
                ));
                self.member_write(at, &ir.output, leaf, &kids);
            }
            (
                Event::Select(_),
                Some(Native::Match {
                    pick: Some(pick),
                    conditions,
                    ..
                }),
            ) if !self.split(at, pick, conditions, &parents) => {
                let total = self.sheet.entities[at].frame.children;
                let (leaf, failed) = self.member_run(at, pick, &kids, &parents);
                if failed.contains(&true) {
                    let faulted: Vec<usize> = (0..kids.len()).filter(|&i| failed[i]).collect();
                    let mut scratch: Vec<Option<usize>> = vec![None; total];
                    self.member_select(
                        at,
                        block,
                        conditions,
                        &kids,
                        &parents,
                        faulted,
                        &mut scratch,
                    );
                }
                self.member_fail(&parents, &failed);
                let mut picked = Self::arms_of(&leaf, kids.len());
                picked
                    .iter_mut()
                    .zip(&failed)
                    .filter(|(_, failed)| **failed)
                    .for_each(|(arm, _)| *arm = None);
                match self.members.get_mut(block) {
                    Some(arms) => {
                        kids.iter()
                            .zip(picked)
                            .for_each(|(&child, arm)| arms[child] = arm);
                    }
                    None => {
                        let chosen = match self.identity(at, &kids) {
                            true => picked,
                            false => {
                                let mut chosen: Vec<Option<usize>> = vec![None; total];
                                kids.iter()
                                    .zip(picked)
                                    .for_each(|(&child, arm)| chosen[child] = arm);
                                chosen
                            }
                        };
                        self.members.insert(block, chosen);
                    }
                }
            }
            (Event::Select(_), Some(Native::Match { conditions, .. })) => {
                let total = self.sheet.entities[at].frame.children;
                let mut chosen: Vec<Option<usize>> = vec![None; total];
                let open: Vec<usize> = (0..kids.len()).collect();
                self.member_select(at, block, conditions, &kids, &parents, open, &mut chosen);
                match self.members.get_mut(block) {
                    Some(arms) => kids.iter().for_each(|&child| arms[child] = chosen[child]),
                    None => self.members.insert(block, chosen),
                }
            }
            (
                Event::Commit(_),
                Some(Native::Match {
                    ir,
                    values,
                    constants,
                    ..
                }),
            ) if Self::constant(values, constants) => {
                let codes: Vec<i32> = match self.members.get(block) {
                    Some(arms) => kids
                        .iter()
                        .map(|&child| Self::code(arms.get(child).copied().flatten(), values))
                        .collect(),
                    None => vec![-1; kids.len()],
                };
                self.member_write(
                    at,
                    &ir.key,
                    Self::coded(&Self::fixed(constants), codes),
                    &kids,
                );
            }
            (
                Event::Commit(_),
                Some(Native::Match {
                    ir,
                    values,
                    constants,
                    ..
                }),
            ) => {
                let arms = self.members.get(block).cloned().unwrap_or_default();
                let mut out: Vec<Option<(usize, usize)>> = vec![None; kids.len()];
                let mut leaves: Vec<Leaf<'a>> = Vec::new();
                let mut groups: Vec<Vec<usize>> = vec![Vec::new(); ir.arms.len()];
                for (local, &child) in kids.iter().enumerate() {
                    if let Some(arm) = arms
                        .get(child)
                        .copied()
                        .flatten()
                        .filter(|&arm| values[arm].is_some())
                    {
                        groups[arm].push(local);
                    }
                }
                if groups.iter().enumerate().all(|(arm, locals)| {
                    locals.is_empty() || constants.get(arm).is_some_and(Option::is_some)
                }) {
                    let values: Vec<Variable> = constants
                        .iter()
                        .map(|c| c.as_ref().map_or(Variable::Null, Literal::variable))
                        .collect();
                    let mut codes = vec![-1i32; kids.len()];
                    for (arm, locals) in groups.iter().enumerate() {
                        locals.iter().for_each(|&local| codes[local] = arm as i32);
                    }
                    self.member_write(at, &ir.key, Self::coded(&values, codes), &kids);
                    return;
                }
                let fixed: Vec<(usize, Variable)> = constants
                    .iter()
                    .enumerate()
                    .filter_map(|(arm, c)| Some((arm, c.as_ref()?.variable())))
                    .collect();
                if !fixed.is_empty() {
                    let mut builder = ColumnBuilder::with_capacity(fixed.len());
                    fixed
                        .iter()
                        .for_each(|(_, value)| builder.push_variable(value.clone()));
                    let table = Leaf::typed(builder.finish());
                    for (slot, (arm, _)) in fixed.iter().enumerate() {
                        groups[*arm]
                            .drain(..)
                            .for_each(|local| out[local] = Some((leaves.len(), slot)));
                    }
                    leaves.push(table);
                }
                let mut faults: Vec<(usize, usize, Fault)> = Vec::new();
                let mut failing = vec![false; kids.len()];
                for (arm, locals) in groups.into_iter().enumerate() {
                    let Some(program) = values[arm].as_ref().filter(|_| !locals.is_empty()) else {
                        continue;
                    };
                    let subset: Rc<[usize]> = locals.iter().map(|&local| kids[local]).collect();
                    let owners: Rc<[usize]> = locals.iter().map(|&local| parents[local]).collect();
                    let (leaf, failed) = self.member_run(at, program, &subset, &owners);
                    if failed.contains(&true) {
                        let raised = std::mem::take(&mut self.faults);
                        faults.extend(raised.into_iter().map(|(i, _, f)| (locals[i], arm, f)));
                        failed
                            .iter()
                            .zip(&locals)
                            .for_each(|(&f, &local)| failing[local] |= f);
                    }
                    for (i, &local) in locals.iter().enumerate() {
                        out[local] = Some((leaves.len(), i));
                    }
                    leaves.push(leaf);
                }
                self.members_raised(block, &parents, faults, Self::evaluated);
                self.member_fail(&parents, &failing);
                let columns: Vec<Column> = leaves.iter().map(Leaf::column).collect();
                let mut builder = ColumnBuilder::with_capacity(out.len());
                for cell in &out {
                    match cell {
                        Some((leaf, i)) => builder.push_cell(&columns[*leaf], *i),
                        None => builder.push_null(),
                    }
                }
                self.member_write(at, &ir.key, Leaf::typed(builder.finish()), &kids);
            }
            _ => {}
        }
        if let Event::Select(_) = event {
            self.members_tested(at, block, kids, parents);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn member_select(
        &mut self,
        at: usize,
        block: usize,
        conditions: &[Option<LaneProgram>],
        kids: &Rc<[usize]>,
        parents: &Rc<[usize]>,
        mut open: Vec<usize>,
        chosen: &mut [Option<usize>],
    ) {
        self.member_chose(
            at,
            block,
            conditions,
            kids,
            parents,
            &mut open,
            chosen,
            Vec::new(),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn member_chose(
        &mut self,
        at: usize,
        block: usize,
        conditions: &[Option<LaneProgram>],
        kids: &Rc<[usize]>,
        parents: &Rc<[usize]>,
        open: &mut Vec<usize>,
        chosen: &mut [Option<usize>],
        valued: Vec<(usize, Fault)>,
    ) {
        let mut faults: Vec<(usize, usize, Fault)> = Vec::new();
        let mut failing: Failed = smallvec::smallvec![false; kids.len()];
        for (arm, condition) in conditions.iter().enumerate() {
            if open.is_empty() {
                break;
            }
            let Some(program) = condition else {
                open.drain(..)
                    .for_each(|local| chosen[kids[local]] = Some(arm));
                break;
            };
            let subset: Rc<[usize]> = open.iter().map(|&local| kids[local]).collect();
            let owners: Rc<[usize]> = open.iter().map(|&local| parents[local]).collect();
            let (leaf, failed) = self.member_run(at, program, &subset, &owners);
            if failed.contains(&true) {
                let raised = std::mem::take(&mut self.faults);
                faults.extend(raised.into_iter().map(|(i, _, f)| (open[i], arm, f)));
                failed
                    .iter()
                    .zip(open.iter())
                    .for_each(|(&f, &local)| failing[local] |= f);
            }
            let mut next = Vec::with_capacity(open.len());
            for (i, &local) in open.iter().enumerate() {
                match leaf.truthy(i) {
                    true => chosen[kids[local]] = Some(arm),
                    false => next.push(local),
                }
            }
            *open = next;
        }
        self.members_raised(block, parents, faults, Self::matched);
        for (local, fault) in valued {
            if let (Some(arm), Some(&row)) = (chosen[kids[local]], parents.get(local)) {
                self.evaluated(block, arm, row, fault);
            }
        }
        self.member_fail(parents, &failing);
    }

    pub(super) fn member_demand(&self, block: usize, row: usize) -> Option<Demand> {
        let at = self.entity_of(block)?;
        let arms = self.members.get(block)?;
        let Some(Native::Match { ir, .. }) = Self::native(self.plan, block) else {
            return None;
        };
        let plan = self
            .artifact
            .read_plans
            .get(&self.plan.blocks.refs[block])?;
        let (a, b) = self.sheet.entities[at].frame.range(row).unwrap_or((0, 0));
        let mut demanded: Vec<Arc<str>> = Vec::new();
        for child in a..b {
            let pick = Pick::Match(MatchSelection {
                matched_arm: arms
                    .get(child)
                    .copied()
                    .flatten()
                    .and_then(|arm| ir.arms.get(arm))
                    .map(|arm| arm.id.clone()),
            });
            pick.collect_reads(plan, &mut demanded);
        }
        demanded.sort();
        demanded.dedup();
        Some(demanded.into())
    }

    pub(super) fn plain(leaf: &Leaf) -> bool {
        match leaf.column().values {
            Values::Any(values) => values.len() == 1,
            values => matches!(
                values,
                Values::Scaled { .. }
                    | Values::Dec(_)
                    | Values::I64(_)
                    | Values::Bool { .. }
                    | Values::Utf8 { .. }
                    | Values::Text { .. }
                    | Values::Dict {
                        values: Dictionary::Scaled { .. }
                            | Dictionary::Text { .. }
                            | Dictionary::Bool { .. },
                        ..
                    }
            ),
        }
    }

    pub(super) fn direct(&self, units: &Units, program: &LaneProgram) -> Option<Leaf<'a>> {
        let key = program.path()?;
        let leaf = match units.member {
            None => {
                if self
                    .sheet
                    .entities
                    .iter()
                    .any(|e| e.active && Sheet::related(key, &e.path).is_some())
                {
                    return None;
                }
                let Bind::Column(entry) = self.sheet.bind(key, &units.units, false) else {
                    return None;
                };
                let leaf = &self.sheet.entries[entry].leaf;
                match units.units.len() == self.sheet.rows {
                    true => leaf.clone(),
                    false => leaf.pick(&units.units),
                }
            }
            Some(at) => match self.site(at, Some(key), &units.owners) {
                Member::Field(field) if self.identity(at, &units.units) => {
                    self.sheet.entities[at].view(field)
                }
                Member::Field(field) => self.sheet.entities[at].view(field).pick(&units.units),
                Member::Root(entry) => self.sheet.entries[entry].leaf.pick(&units.owners),
                _ => return None,
            },
        };
        Some(leaf)
    }

    pub(super) fn attempt(&mut self, units: &Units, program: &LaneProgram) -> (Leaf<'a>, Failed) {
        match units.member {
            None => self.run(program, &units.units),
            Some(at) => self.member_run(at, program, &units.units, &units.owners),
        }
    }
}
