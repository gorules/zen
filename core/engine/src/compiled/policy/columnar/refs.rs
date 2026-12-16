use super::sheet::Link;
use super::Sheet;
use crate::compiled::census::Census;
use crate::compiled::core::list::Frame;
use crate::compiled::leaf::{Bits, Dated, Leaf};
use crate::compiled::policy::artifact::{Artifact as EvalArtifact, Probe};
use crate::compiled::policy::entity::{Entity, Field};
use crate::compiled::policy::validator::{DateTexts, InputSchema};
use crate::compiled::policy::PolicyPlan;
use crate::compiled::shred::Shred;
use crate::policy::queries::scope::ReferenceField;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::context::Timezone;
use zen_expression::lane::{Column, Columns, Dictionary, Values};
use zen_expression::Variable;
use zen_types::path::DotPath;

struct Listed {
    path: Arc<str>,
    target: Arc<str>,
    entry: usize,
    frame: Frame,
    index: Rc<[usize]>,
    items: Option<Rc<[u64]>>,
}

#[derive(Clone)]
enum Pool<'a> {
    Absent,
    Entity(usize),
    Shredded(Rc<Entity<'a>>),
}

struct Finder<'p> {
    frame: &'p Frame,
    ids: Column<'p>,
    items: Option<&'p [u64]>,
}

#[derive(Default)]
struct Slots {
    index: Vec<usize>,
    voids: Vec<usize>,
}

impl Slots {
    fn push(&mut self, finder: Option<&Finder>, row: usize, item: Option<Option<&str>>) -> bool {
        let found = match item {
            None => {
                self.voids.push(self.index.len());
                Some(0)
            }
            Some(text) => text.and_then(|text| Finder::find(finder, row, text)),
        };
        self.index.push(found.unwrap_or(0));
        found.is_some()
    }
}

impl<'a> Pool<'a> {
    fn entity<'p>(&'p self, sheet: &'p Sheet<'a>) -> Option<&'p Entity<'a>> {
        match self {
            Pool::Entity(at) => sheet.entities.get(*at),
            Pool::Shredded(entity) => Some(entity),
            Pool::Absent => None,
        }
    }

    fn finder<'p>(&'p self, sheet: &'p Sheet<'a>) -> Option<Finder<'p>> {
        let entity = self.entity(sheet)?;
        Some(Finder {
            frame: &entity.frame,
            ids: entity.fields[entity.field("id")?].leaf.column(),
            items: entity.items.as_deref(),
        })
    }
}

impl Finder<'_> {
    fn find(finder: Option<&Self>, row: usize, text: &str) -> Option<usize> {
        let Finder { frame, ids, items } = finder?;
        let (a, b) = frame.range(row)?;
        (a..b).rev().find(|&item| {
            items.is_none_or(|items| Bits::get(items, item))
                && ids.valid(item)
                && match ids.text(item) {
                    Some(id) => id == text,
                    None => matches!(ids.variable(item), Variable::String(id) if *id == *text),
                }
        })
    }
}

struct Dater<'s> {
    schema: &'s InputSchema,
    tz: Timezone,
    texts: Option<Rc<DateTexts>>,
}

impl Dater<'_> {
    fn leaf<'a>(&mut self, target: &str, name: &str, leaf: Leaf<'a>, len: usize) -> Leaf<'a> {
        let Some(at) = self.schema.dates_within(target, name) else {
            return leaf;
        };
        let texts = self
            .texts
            .get_or_insert_with(|| Rc::new(DateTexts::remembered(self.tz)));
        Dated::leaf(leaf, len, self.schema.dating(at, texts))
    }

    fn fields<'a>(&mut self, target: &str, fields: Vec<Field<'a>>, len: usize) -> Vec<Field<'a>> {
        fields
            .into_iter()
            .map(|field| match field.input {
                false => field,
                true => Field {
                    leaf: self.leaf(target, &field.name, field.leaf.clone(), len),
                    ..field
                },
            })
            .collect()
    }
}

fn refused<T>(why: &str) -> Option<T> {
    if Census::on() {
        Census::record(format!("policy references | {why}"), 0, 0);
    }
    None
}

impl Sheet<'_> {
    pub(super) fn reached(&self, probe: &Probe, sure: &mut [bool]) {
        let found = self.links.iter().find_map(|link| {
            let at = probe.prefixes.iter().position(|p| **p == *link.path)?;
            Some((link, at + 1, probe.prefixes.get(at + 1)?))
        });
        let Some((link, depth, path)) = found else {
            return;
        };
        let nested = depth + 1 < probe.segments.len();
        let absent = probe.absent(depth);
        if !nested && !absent {
            return;
        }
        let rest = probe.after(depth + 1);
        let column = self
            .entries
            .iter()
            .rfind(|entry| Self::live(entry) && *entry.path == **path)
            .map(|entry| entry.leaf.column());
        for (row, sure) in sure.iter_mut().enumerate() {
            if *sure && Bits::get(&link.found, row) {
                *sure = !match column.filter(|column| Probe::held(column, row)) {
                    None => absent,
                    Some(column) => nested && rest.missing(&column.variable(row)),
                };
            }
        }
    }
}

impl PolicyPlan {
    fn referable(&self, artifact: &EvalArtifact) -> bool {
        if Census::on() {
            return self.referable_now(artifact);
        }
        *self.referable.get_or_init(|| self.referable_now(artifact))
    }

    fn hydrated(artifact: &EvalArtifact, field: &ReferenceField) -> bool {
        field
            .path
            .split_once('.')
            .is_none_or(|(root, _)| artifact.input_schema.root(root))
    }

    pub(super) fn unhydrated(artifact: &EvalArtifact) -> bool {
        artifact
            .reference_fields
            .iter()
            .any(|field| !Self::hydrated(artifact, field))
    }

    fn referable_now(&self, artifact: &EvalArtifact) -> bool {
        let schema = &artifact.input_schema;
        let fields: Vec<&ReferenceField> = artifact
            .reference_fields
            .iter()
            .filter(|field| Self::hydrated(artifact, field))
            .collect();
        let flat = fields.iter().all(|field| match field.path.split_once('.') {
            Some((_, rest)) => !rest.contains('.'),
            None => !schema.root(&field.path),
        });
        let related = |a: &str, b: &str| Sheet::related(a, b).is_some();
        let free = |field: &ReferenceField| {
            (0..self.blocks.rules.len()).all(|block| {
                let alias = self.flat(block).iteration.as_ref();
                let iteration = alias.map(|(_, path, _)| path);
                let pooled = iteration.is_some_and(|path| *path == field.target);
                let iterated = iteration.is_some_and(|path| {
                    related(path, &field.path) || (!pooled && related(path, &field.target))
                });
                let written = self.rule(block).kind.write_sites().iter().any(|site| {
                    let path: Arc<str> = match alias {
                        Some((name, path, _)) => match DotPath::tail(&site.path, name) {
                            Some(rest) => Arc::from(format!("{path}.{rest}")),
                            None if *site.path == **name => path.clone(),
                            None => site.path.clone(),
                        },
                        None => site.path.clone(),
                    };
                    related(&path, &field.path) || (!pooled && related(&path, &field.target))
                });
                !iterated && !written
            })
        };
        if Census::on() {
            let why = match (flat, fields.iter().all(|field| free(field))) {
                (false, _) => "nested",
                (_, false) => "blocks on the pool or the reference",
                _ => "",
            };
            if !why.is_empty() {
                Census::record(format!("policy references | {why}"), 0, 0);
            }
        }
        flat && fields.iter().all(|field| free(field))
    }

    #[inline(never)]
    pub(super) fn spread<'a>(
        &self,
        artifact: &EvalArtifact,
        sheet: &mut Sheet<'a>,
        columns: &Columns<'a>,
    ) {
        if artifact.reference_fields.is_empty() || !self.referable(artifact) {
            return;
        }
        for field in &artifact.reference_fields {
            if Self::hydrated(artifact, field) {
                sheet.split(columns, &field.path);
            }
        }
    }

    fn pool<'a>(sheet: &Sheet<'a>, columns: &Columns<'a>, target: &str) -> Option<Pool<'a>> {
        if let Some(at) = sheet
            .entities
            .iter()
            .position(|entity| entity.active && entity.path.as_ref() == target)
        {
            return Some(Pool::Entity(at));
        }
        let Some(entry) = columns.find(target) else {
            return Some(Pool::Absent);
        };
        let column = columns[entry].1;
        let (name, path) = (Arc::from(""), Arc::from(target));
        let entity = match Entity::new(name, path, None, entry, column) {
            Some(entity) => entity,
            None => {
                let plain = (sheet.rows == 1).then(|| Shred::plain(&column)).flatten();
                let Some(shred) = plain.or_else(|| Shred::entity(&column, sheet.rows)) else {
                    return refused("pool is not a list");
                };
                Entity::shredded(Arc::from(""), Arc::from(target), None, entry, shred)
            }
        };
        Some(Pool::Shredded(Rc::new(entity)))
    }

    fn listed(
        field: &ReferenceField,
        entry: usize,
        key: Column,
        finder: Option<&Finder>,
        unresolved: &mut [bool],
    ) -> Option<Listed> {
        let rows = unresolved.len();
        let child = match key.values {
            Values::List { child, .. } => Some(match child {
                Dictionary::Column(child) => *child,
                other => other.column(),
            }),
            Values::Any(_) => None,
            _ => return refused("references are not a list"),
        };
        let mut offsets: Vec<i32> = Vec::with_capacity(rows + 1);
        offsets.push(0);
        let mut validity = Bits::ones(rows);
        let mut slots = Slots::default();
        for (row, missing) in unresolved.iter_mut().enumerate().take(rows) {
            match (child, key.values) {
                (Some(child), _) => match key.range(row) {
                    Some((a, b)) => (a..b.min(child.len())).for_each(|element| {
                        let value;
                        let item = match (child.valid(element), child.text(element)) {
                            (false, _) => None,
                            (true, Some(text)) => Some(Some(text)),
                            (true, None) => {
                                value = child.variable(element);
                                Some(value.as_str())
                            }
                        };
                        *missing |= !slots.push(finder, row, item);
                    }),
                    None => Bits::set(&mut validity, row, false),
                },
                (None, Values::Any(values)) => match values.get(row) {
                    Some(Variable::Array(items)) if key.valid(row) => {
                        items.borrow().iter().for_each(|item| {
                            let item = match item {
                                Variable::Null => None,
                                other => Some(other.as_str()),
                            };
                            *missing |= !slots.push(finder, row, item);
                        })
                    }
                    Some(value) if key.valid(row) && !matches!(value, Variable::Null) => {
                        *missing = true;
                        Bits::set(&mut validity, row, false);
                    }
                    _ => Bits::set(&mut validity, row, false),
                },
                _ => {}
            }
            offsets.push(i32::try_from(slots.index.len()).ok()?);
        }
        let children = slots.index.len();
        let items = (!slots.voids.is_empty()).then(|| {
            let mut bits = Bits::ones(children);
            slots
                .voids
                .iter()
                .for_each(|&void| Bits::set(&mut bits, void, false));
            Rc::from(bits)
        });
        Some(Listed {
            path: field.path.clone(),
            target: field.target.clone(),
            entry,
            frame: Frame {
                offsets: offsets.into(),
                validity: (validity != Bits::ones(rows)).then(|| Rc::from(validity)),
                children,
            },
            index: slots.index.into(),
            items,
        })
    }

    fn view<'a>(
        sheet: &Sheet<'a>,
        listed: Listed,
        pool: &Pool<'a>,
        dater: &mut Dater,
    ) -> Entity<'a> {
        let Listed {
            path,
            target,
            entry,
            frame,
            index,
            items,
        } = listed;
        let fields = pool.entity(sheet).map_or_else(Vec::new, |entity| {
            dater.fields(&target, entity.gathered(&index), frame.children)
        });
        let link = match pool {
            Pool::Entity(at) => Some((*at, index)),
            _ => None,
        };
        Entity::linked(path, entry, frame, fields, link, items)
    }

    pub(super) fn references<'a>(
        &self,
        artifact: &EvalArtifact,
        sheet: &mut Sheet<'a>,
        columns: &Columns<'a>,
        tz: Timezone,
    ) -> Option<Vec<bool>> {
        if artifact.reference_fields.is_empty() || !self.referable(artifact) {
            return None;
        }
        let fields = artifact
            .reference_fields
            .iter()
            .filter(|field| Self::hydrated(artifact, field));
        let mut dater = Dater {
            schema: &artifact.input_schema,
            tz,
            texts: None,
        };
        let rows = columns.rows;
        let mut unresolved = vec![false; rows];
        let mut views: Vec<Entity<'a>> = Vec::new();
        let mut pools: Vec<(Arc<str>, Pool<'a>)> = Vec::new();
        for field in fields {
            let Some(entry) = sheet
                .entries
                .iter()
                .position(|entry| Sheet::live(entry) && entry.input && entry.path == field.path)
            else {
                continue;
            };
            let leaf = sheet.entries[entry].leaf.clone();
            let key = match columns.get(entry) {
                Some((name, column)) if **name == *field.path => *column,
                _ => leaf.column(),
            };
            let pool = match pools.iter().find(|(target, _)| *target == field.target) {
                Some((_, pool)) => pool.clone(),
                None => {
                    let pool = Self::pool(sheet, columns, &field.target)?;
                    if pool.entity(sheet).is_some_and(|entity| {
                        entity.fields.iter().any(|field| field.name.contains('\\'))
                    }) {
                        return None;
                    }
                    pools.push((field.target.clone(), pool.clone()));
                    pool
                }
            };
            let finder = pool.finder(sheet);
            if field.array {
                let listed = Self::listed(field, entry, key, finder.as_ref(), &mut unresolved)?;
                views.push(Self::view(sheet, listed, &pool, &mut dater));
                continue;
            }
            let mut found = vec![0u64; rows.div_ceil(64)];
            let mut nulls: Option<Vec<u64>> = None;
            let mut picks = vec![0usize; rows];
            for (row, pick) in picks.iter_mut().enumerate() {
                let text = match (key.valid(row), key.variable(row)) {
                    (false, _) => continue,
                    (true, Variable::Null) => {
                        let bits = nulls.get_or_insert_with(|| vec![0u64; rows.div_ceil(64)]);
                        Bits::set(bits, row, true);
                        continue;
                    }
                    (true, Variable::String(text)) => text,
                    (true, _) => {
                        unresolved[row] = true;
                        continue;
                    }
                };
                match Finder::find(finder.as_ref(), row, &text) {
                    Some(item) => {
                        *pick = item;
                        Bits::set(&mut found, row, true);
                    }
                    None => unresolved[row] = true,
                }
            }
            sheet.kill(&field.path);
            if let Some(nulls) = nulls {
                let values: Rc<[Variable]> = (0..rows).map(|_| Variable::Null).collect();
                sheet.linked(field.path.clone(), Leaf::Any(values), nulls);
            }
            if Bits::none(&found) {
                continue;
            }
            let Some(entity) = pool.entity(sheet) else {
                continue;
            };
            let link = Link {
                path: field.path.clone(),
                pool: match pool {
                    Pool::Entity(at) => Some(at),
                    _ => None,
                },
                picks: picks.into(),
                found: found.into(),
            };
            let leaves: Vec<(Arc<str>, Leaf<'a>)> = (0..entity.fields.len())
                .map(|at| {
                    let name = &entity.fields[at].name;
                    let leaf = match entity.fields[at].input {
                        true => {
                            dater.leaf(&field.target, name, entity.view(at), entity.frame.children)
                        }
                        false => entity.view(at),
                    };
                    (name.clone(), leaf)
                })
                .collect();
            for (name, leaf) in leaves {
                sheet.single(&link, &name, &leaf);
            }
            sheet.links.push(link);
        }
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
