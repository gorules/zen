use super::Sheet;
use crate::compiled::census::Census;
use crate::compiled::core::list::Frame;
use crate::compiled::leaf::{Array, Bits, Leaf};
use crate::compiled::policy::artifact::Artifact as EvalArtifact;
use crate::compiled::policy::entity::{Entity, Field};
use crate::compiled::policy::PolicyPlan;
use crate::compiled::shred::{Normalizer, Shred};
use crate::policy::queries::scope::ReferenceField;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::{Column, Columns, Dictionary, Values};
use zen_expression::Variable;

type Items<'a> = (Column<'a>, &'a [(&'a str, Column<'a>)]);

struct Listed<'a> {
    path: Arc<str>,
    target: Arc<str>,
    entry: usize,
    frame: Frame,
    index: Rc<[usize]>,
    pool: Pool<'a>,
}

#[derive(Clone)]
enum Pool<'a> {
    Absent,
    Listed(Column<'a>, Items<'a>),
    Entity(usize),
    Shredded(Rc<Entity<'a>>),
}

enum Finder<'p> {
    Nothing,
    Listed {
        pool: Column<'p>,
        child: Column<'p>,
        ids: Column<'p>,
    },
    Framed {
        frame: &'p Frame,
        ids: Column<'p>,
    },
}

impl<'a> Pool<'a> {
    fn entity<'p>(&'p self, sheet: &'p Sheet<'a>) -> Option<&'p Entity<'a>> {
        match self {
            Pool::Entity(at) => sheet.entities.get(*at),
            Pool::Shredded(entity) => Some(entity),
            Pool::Absent | Pool::Listed(..) => None,
        }
    }

    fn finder<'p>(&'p self, sheet: &'p Sheet<'a>) -> Finder<'p> {
        if let Pool::Listed(pool, (child, fields)) = self {
            return match fields.iter().find(|(name, _)| *name == "id") {
                Some((_, ids)) => Finder::Listed {
                    pool: *pool,
                    child: *child,
                    ids: *ids,
                },
                None => Finder::Nothing,
            };
        }
        let Some(entity) = self.entity(sheet) else {
            return Finder::Nothing;
        };
        match entity.field("id") {
            Some(at) => Finder::Framed {
                frame: &entity.frame,
                ids: entity.fields[at].leaf.column(),
            },
            None => Finder::Nothing,
        }
    }
}

impl Finder<'_> {
    fn find(&self, row: usize, text: &str) -> Option<usize> {
        let (ids, (a, b), child) = match self {
            Finder::Nothing => return None,
            Finder::Listed { pool, child, ids } => (ids, pool.range(row)?, Some(child)),
            Finder::Framed { frame, ids } => (ids, frame.range(row)?, None),
        };
        (a..b).rev().find(|&item| {
            child.is_none_or(|child| child.valid(item))
                && ids.valid(item)
                && match ids.text(item) {
                    Some(id) => id == text,
                    None => matches!(ids.variable(item), Variable::String(id) if *id == *text),
                }
        })
    }
}

fn refused<T>(why: &str) -> Option<T> {
    if Census::on() {
        Census::record(format!("policy references | {why}"), 0, 0);
    }
    None
}

impl PolicyPlan {
    fn referable(&self, artifact: &EvalArtifact) -> bool {
        if Census::on() {
            return self.referable_now(artifact);
        }
        *self.referable.get_or_init(|| self.referable_now(artifact))
    }

    fn referable_now(&self, artifact: &EvalArtifact) -> bool {
        let fields = &artifact.reference_fields;
        let schema = &artifact.input_schema;
        let flat = fields.iter().all(|field| {
            !schema.has_dated(&field.target)
                && field
                    .path
                    .split_once('.')
                    .is_some_and(|(root, rest)| schema.root(root) && !rest.contains('.'))
        });
        let related = |a: &str, b: &str| Sheet::related(a, b).is_some();
        let free = |field: &ReferenceField| {
            (0..self.blocks.rules.len()).all(|block| {
                let iteration = self.flat(block).iteration.as_ref().map(|(_, path, _)| path);
                let pooled = field.array && iteration.is_some_and(|path| *path == field.target);
                let iterated = iteration.is_some_and(|path| {
                    related(path, &field.path) || (!pooled && related(path, &field.target))
                });
                let written = self.rule(block).kind.write_sites().iter().any(|site| {
                    related(&site.path, &field.path)
                        || (!pooled && related(&site.path, &field.target))
                });
                !iterated && !written
            })
        };
        let safe =
            |field: &ReferenceField| !field.array || self.readers_safe(artifact, &field.path);
        if Census::on() {
            let why = match (flat, fields.iter().all(free), fields.iter().all(safe)) {
                (false, _, _) => "nested or dated",
                (_, false, _) => "blocks on the pool or the reference",
                (_, _, false) => "readers not safe",
                _ => "",
            };
            if !why.is_empty() {
                Census::record(format!("policy references | {why}"), 0, 0);
            }
        }
        flat && fields.iter().all(|field| free(field) && safe(field))
    }

    fn nested(columns: &Columns, path: &str) -> bool {
        columns.columns.iter().any(|(at, _)| {
            Sheet::related(at, path).is_some_and(|order| order != std::cmp::Ordering::Equal)
        })
    }

    fn pool<'a>(sheet: &Sheet<'a>, columns: &Columns<'a>, target: &str) -> Option<Pool<'a>> {
        let Some(pool) = columns.find(target).map(|at| columns.columns[at].1) else {
            return Some(Pool::Absent);
        };
        match pool.values {
            Values::List {
                child: Dictionary::Column(child),
                ..
            } => match child.values {
                Values::Struct { fields, .. } => Some(Pool::Listed(pool, (*child, fields))),
                _ => refused("pool items are not records"),
            },
            Values::Any(_)
            | Values::List {
                child: Dictionary::Any(_),
                ..
            } => {
                if let Some(at) = sheet
                    .entities
                    .iter()
                    .position(|entity| entity.active && entity.path.as_ref() == target)
                {
                    return Some(Pool::Entity(at));
                }
                let Some(entry) = sheet
                    .entries
                    .iter()
                    .position(|e| e.input && e.path.as_ref() == target)
                else {
                    return refused("opaque pool without an input entry");
                };
                let column = &columns.columns[entry].1;
                let plain = (sheet.rows == 1).then(|| Shred::plain(column)).flatten();
                let Some(shred) = plain.or_else(|| Shred::of(column, sheet.rows)) else {
                    return refused("opaque pool not shreddable");
                };
                Some(Pool::Shredded(Rc::new(Entity::shredded(
                    Arc::from(""),
                    Arc::from(target),
                    None,
                    entry,
                    shred,
                ))))
            }
            _ => refused("pool is not a list"),
        }
    }

    fn loose(
        key: Column,
        values: &[Variable],
        rows: usize,
        finder: &Finder,
        unresolved: &mut [bool],
    ) -> Option<(Frame, Vec<usize>)> {
        let mut offsets: Vec<i32> = Vec::with_capacity(rows + 1);
        offsets.push(0);
        let mut validity = Bits::ones(rows);
        let mut index = Vec::new();
        for (row, missing) in unresolved.iter_mut().enumerate().take(rows) {
            match values.get(row) {
                _ if !key.valid(row) => Bits::set(&mut validity, row, false),
                Some(Variable::Array(items)) => {
                    for item in items.borrow().iter() {
                        let found = match item {
                            Variable::String(text) => finder.find(row, text),
                            _ => None,
                        };
                        *missing |= found.is_none();
                        index.push(found.unwrap_or(0));
                    }
                }
                _ => {
                    *missing = true;
                    Bits::set(&mut validity, row, false);
                }
            }
            offsets.push(i32::try_from(index.len()).ok()?);
        }
        let validity = (validity != Bits::ones(rows)).then(|| Rc::from(validity));
        let frame = Frame {
            offsets: offsets.into(),
            validity,
            children: index.len(),
        };
        Some((frame, index))
    }

    fn listed<'a>(
        field: &ReferenceField,
        entry: usize,
        columns: &Columns<'a>,
        pool: &Pool<'a>,
        finder: &Finder,
        unresolved: &mut [bool],
    ) -> Option<Listed<'a>> {
        let key = columns.columns[entry].1;
        let rows = columns.rows;
        let (frame, index) = match key.values {
            Values::List { offsets, child } => {
                let child = match child {
                    Dictionary::Column(child) => *child,
                    other => other.column(),
                };
                let children = child.len();
                let mut index = vec![0usize; children];
                for (row, missing) in unresolved.iter_mut().enumerate() {
                    let Some((a, b)) = key.range(row) else {
                        continue;
                    };
                    for element in a..b.min(children) {
                        let found = match child.valid(element) {
                            false => None,
                            true => match child.text(element) {
                                Some(text) => finder.find(row, text),
                                None => match child.variable(element) {
                                    Variable::String(text) => finder.find(row, &text),
                                    _ => None,
                                },
                            },
                        };
                        match found {
                            Some(item) => index[element] = item,
                            None => *missing = true,
                        }
                    }
                }
                let validity = Bits::partial(key.validity, rows)
                    .map(|(bits, offset)| Rc::from(Bits::window(bits, offset, rows)));
                let frame = Frame {
                    offsets: Rc::from(offsets),
                    validity,
                    children,
                };
                (frame, index)
            }
            Values::Any(values) => Self::loose(key, values, rows, finder, unresolved)?,
            _ => return refused("references are not a list"),
        };
        if frame.span(rows).is_none() {
            return refused("reference offsets");
        }
        Some(Listed {
            path: field.path.clone(),
            target: field.target.clone(),
            entry,
            frame,
            index: index.into(),
            pool: pool.clone(),
        })
    }

    fn view<'a>(&self, sheet: &Sheet<'a>, listed: Listed<'a>) -> Option<Entity<'a>> {
        let Listed {
            path,
            target,
            entry,
            frame,
            index,
            pool: source,
        } = listed;
        let pool = sheet
            .entities
            .iter()
            .position(|entity| entity.active && entity.path == target);
        if let Some(pool) = pool {
            if frame.children > 0 && sheet.entities[pool].frame.children == 0 {
                return refused("empty pool");
            }
            let fields = sheet.entities[pool].gathered(&index);
            return Some(Entity::linked(
                path,
                entry,
                frame,
                fields,
                Some((pool, index)),
            ));
        }
        if self.flats().any(|plan| {
            plan.iteration
                .as_ref()
                .is_some_and(|(_, own, _)| *own == target)
        }) {
            return refused("pool without entity");
        }
        let (child, fields) = match source {
            Pool::Listed(_, items) => items,
            Pool::Shredded(entity) => {
                if frame.children > 0 && entity.frame.children == 0 {
                    return refused("empty pool");
                }
                let fields = entity.gathered(&index);
                return Some(Entity::linked(path, entry, frame, fields, None));
            }
            Pool::Entity(_) => return refused("pool entity inactive"),
            Pool::Absent => {
                return (frame.children == 0)
                    .then(|| Entity::linked(path, entry, frame, Vec::new(), None));
            }
        };
        if Bits::partial(child.validity, child.len()).is_some()
            || (frame.children > 0 && child.len() == 0)
        {
            return refused("pool items missing");
        }
        let fields = fields
            .iter()
            .map(|(name, column)| {
                Normalizer::scalar(&column.values).then(|| Field {
                    name: Arc::from(*name),
                    leaf: Normalizer::lean(*column, child.len()).pick(&index),
                    present: None,
                    input: true,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Entity::linked(path, entry, frame, fields, None))
    }

    pub(super) fn references<'a>(
        &self,
        artifact: &EvalArtifact,
        sheet: &mut Sheet<'a>,
        columns: &Columns<'a>,
    ) -> Option<Vec<bool>> {
        let fields = &artifact.reference_fields;
        if fields.is_empty() || !self.referable(artifact) {
            return None;
        }
        let rows = columns.rows;
        let mut unresolved = vec![false; rows];
        let mut keys: Vec<Arc<str>> = Vec::new();
        let mut leaves: Vec<(Arc<str>, Leaf<'a>, Option<Rc<[u64]>>)> = Vec::new();
        let mut lists: Vec<Listed<'a>> = Vec::new();
        let mut pools: Vec<(Arc<str>, Pool<'a>)> = Vec::new();
        for field in fields {
            if Self::nested(columns, &field.path) {
                return refused("reference beside a composite column");
            }
            let Some(entry) = columns.find(&field.path) else {
                continue;
            };
            let key = columns.columns[entry].1;
            let pool = match pools.iter().find(|(target, _)| *target == field.target) {
                Some((_, pool)) => pool.clone(),
                None => {
                    let pool = Self::pool(sheet, columns, &field.target)?;
                    pools.push((field.target.clone(), pool.clone()));
                    pool
                }
            };
            let finder = pool.finder(sheet);
            if field.array {
                lists.push(Self::listed(
                    field,
                    entry,
                    columns,
                    &pool,
                    &finder,
                    &mut unresolved,
                )?);
                continue;
            }
            let mut found: Vec<Option<usize>> = vec![None; rows];
            let mut nulls: Option<Vec<u64>> = None;
            for (row, slot) in found.iter_mut().enumerate() {
                if !key.valid(row) {
                    continue;
                }
                let text = match key.variable(row) {
                    Variable::Null => {
                        let bits = nulls.get_or_insert_with(|| vec![0u64; rows.div_ceil(64)]);
                        Bits::set(bits, row, true);
                        continue;
                    }
                    Variable::String(text) => text,
                    _ => {
                        unresolved[row] = true;
                        continue;
                    }
                };
                match finder.find(row, &text) {
                    Some(item) => *slot = Some(item),
                    None => unresolved[row] = true,
                }
            }
            keys.push(field.path.clone());
            if let Some(nulls) = nulls {
                let nulls: Rc<[u64]> = Rc::from(nulls);
                let values: Rc<[Variable]> = (0..rows).map(|_| Variable::Null).collect();
                leaves.push((
                    field.path.clone(),
                    Leaf::masked(Leaf::Any(values), &nulls),
                    Some(nulls),
                ));
            }
            if found.iter().all(Option::is_none) {
                continue;
            }
            let picks: Vec<usize> = found.iter().map(|item| item.unwrap_or(0)).collect();
            let mut masked = |name: &str, gathered: Leaf<'a>, valid: Vec<u64>| {
                let full = valid.iter().map(|w| w.count_ones() as usize).sum::<usize>() == rows;
                let (leaf, present) = match full {
                    true => (gathered, None),
                    false => {
                        let valid: Rc<[u64]> = Rc::from(valid);
                        (Leaf::masked(gathered, &valid), Some(valid))
                    }
                };
                let mut path = String::with_capacity(field.path.len() + 1 + name.len());
                path.push_str(&field.path);
                path.push('.');
                path.push_str(name);
                leaves.push((Arc::from(path), leaf, present));
            };
            if let Pool::Listed(_, (child, struct_fields)) = &pool {
                for (name, column) in *struct_fields {
                    if !Normalizer::scalar(&column.values) {
                        return None;
                    }
                    let mut valid = vec![0u64; rows.div_ceil(64)];
                    for (row, item) in found.iter().enumerate() {
                        if item.is_some_and(|item| child.valid(item) && column.valid(item)) {
                            Bits::set(&mut valid, row, true);
                        }
                    }
                    masked(name, Leaf::typed(Array::gather(column, &picks)), valid);
                }
                continue;
            }
            let Some(entity) = pool.entity(sheet) else {
                continue;
            };
            let picks: Rc<[usize]> = picks.into();
            for item in &entity.fields {
                let mut valid = vec![0u64; rows.div_ceil(64)];
                for (row, at) in found.iter().enumerate() {
                    if at.is_some_and(|at| item.leaf.valid_at(at)) {
                        Bits::set(&mut valid, row, true);
                    }
                }
                masked(&item.name, item.leaf.pick(&picks), valid);
            }
        }
        let views: Vec<Entity<'a>> = lists
            .into_iter()
            .map(|listed| self.view(sheet, listed))
            .collect::<Option<_>>()?;
        sheet.resolve(&keys, leaves);
        sheet.entities.extend(views);
        if Census::on() {
            let missing = unresolved.iter().filter(|&&missing| missing).count();
            if missing > 0 {
                Census::record("policy references | unresolved rows".into(), missing, 0);
            }
        }
        Some(unresolved)
    }
}
