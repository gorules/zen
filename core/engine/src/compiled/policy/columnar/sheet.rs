use crate::compiled::leaf::{Bits, ColumnBuilder, Dated, Leaf};
use crate::compiled::output::OutputColumn;
use crate::compiled::policy::entity::Entity;
use crate::compiled::policy::validator::{DateTexts, InputSchema};
use crate::compiled::shred::{Normalizer, Shredder};
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::{Column, Columns, Dictionary, Values};
use zen_expression::Variable;
use zen_types::path::DotPath;

pub(super) struct Entry<'a> {
    pub(super) path: Arc<str>,
    pub(super) leaf: Leaf<'a>,
    present: Option<Rc<[u64]>>,
    pub(super) input: bool,
    dead: bool,
}

impl Entry<'_> {
    pub(super) fn holds(&self, row: usize) -> bool {
        self.present
            .as_ref()
            .is_none_or(|present| Bits::get(present, row))
    }
}

pub(super) enum Bind {
    Column(usize),
    Absent,
    Row,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Slot {
    Entry(usize),
    Composed(usize),
    Reference(usize),
    Listed(usize),
    Under(usize),
    Evaluated(usize),
}

pub(super) struct Units {
    pub(super) member: Option<usize>,
    pub(super) units: Rc<[usize]>,
    pub(super) owners: Rc<[usize]>,
}

impl Units {
    pub(super) fn subset(&self, locals: &[usize]) -> Units {
        if locals.len() == self.units.len()
            && locals.iter().enumerate().all(|(at, &local)| at == local)
        {
            return Units {
                member: self.member,
                units: self.units.clone(),
                owners: self.owners.clone(),
            };
        }
        Units {
            member: self.member,
            units: locals.iter().map(|&local| self.units[local]).collect(),
            owners: locals.iter().map(|&local| self.owners[local]).collect(),
        }
    }
}

#[derive(Clone)]
pub(super) struct Link {
    pub(super) path: Arc<str>,
    pub(super) pool: Option<usize>,
    pub(super) picks: Rc<[usize]>,
    pub(super) found: Rc<[u64]>,
}

// Each path tracks the newest write at that exact name and the newest
// write anywhere in its subtree. Sibling writes never shadow one another.
#[derive(Default)]
struct PathUse {
    exact: Option<usize>,
    latest: usize,
}

#[derive(Default)]
struct PathIndex(ahash::HashMap<Arc<str>, PathUse>);

impl PathIndex {
    fn insert(&mut self, path: &Arc<str>, index: usize) {
        for (i, _) in path.match_indices('.') {
            let parent = &path[..i];
            match self.0.get_mut(parent) {
                Some(slot) => slot.latest = index,
                None => {
                    self.0.insert(
                        Arc::from(parent),
                        PathUse {
                            exact: None,
                            latest: index,
                        },
                    );
                }
            }
        }
        self.0.insert(
            path.clone(),
            PathUse {
                exact: Some(index),
                latest: index,
            },
        );
    }

    fn ancestor(&self, path: &str) -> Option<usize> {
        path.match_indices('.')
            .filter_map(|(i, _)| self.0.get(&path[..i])?.exact)
            .max()
    }
}

pub(super) struct Sheet<'a> {
    pub(super) rows: usize,
    pub(super) entries: Vec<Entry<'a>>,
    pub(super) entities: Vec<Entity<'a>>,
    pub(super) refs: Vec<Arc<str>>,
    pub(super) links: Vec<Link>,
    order: Vec<usize>,
    // Includes retired paths. Absence rules out a conditional write, while
    // a hit still needs the row-specific live ancestor check.
    paths: Option<PathIndex>,
}

impl<'a> Sheet<'a> {
    pub(super) fn new(
        columns: &Columns<'a>,
        writes: usize,
        shelved: Option<&crate::compiled::shred::Shelved>,
    ) -> Option<Self> {
        let rows = columns.rows;
        let spare = writes.min(Self::SPARE) + 2;
        let mut entries = Vec::with_capacity(columns.len() + spare);
        for (at, (path, column)) in columns.iter().enumerate() {
            // Shredding keeps a record whole when a literal key would be
            // ambiguous as a path. Brackets in a property name are literal.
            if path.is_empty()
                && (columns.len() != 1
                    || (0..rows).any(|r| !matches!(column.variable(r), Variable::Object(_))))
            {
                return None;
            }
            let present = Bits::validity(column.validity, rows).map(Rc::from);
            let kept = shelved
                .and_then(|shelved| shelved.field(at))
                .filter(|(name, _)| name.as_ref() == *path);
            entries.push(Entry {
                path: kept.map_or_else(|| Arc::from(*path), |(name, _)| name.clone()),
                leaf: match kept {
                    Some((_, Leaf::Any(values))) => Leaf::Any(values.clone()),
                    _ => Normalizer::lean(*column, rows),
                },
                present,
                input: true,
                dead: false,
            });
        }
        Some(Self {
            rows,
            order: Vec::new(),
            paths: None,
            entries,
            entities: Vec::new(),
            refs: Vec::new(),
            links: Vec::new(),
        })
    }

    const SPARE: usize = 32;

    pub(super) fn dates(&mut self, schema: &InputSchema, tz: zen_expression::context::Timezone) {
        if !schema.has_dates() {
            return;
        }
        let texts = Rc::new(DateTexts::remembered(tz));
        let owned: Vec<usize> = self
            .entities
            .iter()
            .filter(|entity| entity.active)
            .map(|entity| entity.entry)
            .collect();
        for (index, entry) in self.entries.iter_mut().enumerate() {
            if !entry.input || owned.contains(&index) {
                continue;
            }
            if let Some(at) = schema.dates_at(&entry.path) {
                entry.leaf = Dated::leaf(entry.leaf.clone(), self.rows, schema.dating(at, &texts));
            }
        }
        for entity in self.entities.iter_mut() {
            let children = entity.frame.children;
            for field in entity.fields.iter_mut().filter(|field| field.input) {
                if let Some(at) = schema.dates_within(&entity.path, &field.name) {
                    field.leaf =
                        Dated::leaf(field.leaf.clone(), children, schema.dating(at, &texts));
                }
            }
        }
    }

    pub(super) fn dated(&self) -> Vec<bool> {
        let mut dated = vec![false; self.rows];
        for entry in &self.entries {
            if let Leaf::Dated(leaf) = &entry.leaf {
                let marks = leaf.marks();
                dated
                    .iter_mut()
                    .enumerate()
                    .for_each(|(row, dated)| *dated |= Bits::get(marks, row));
            }
        }
        for entity in &self.entities {
            for field in &entity.fields {
                let Leaf::Dated(leaf) = &field.leaf else {
                    continue;
                };
                let marks = leaf.marks();
                for (row, dated) in dated.iter_mut().enumerate() {
                    if let Some((start, end)) = entity.frame.range(row) {
                        *dated |= (start..end).any(|child| Bits::get(marks, child));
                    }
                }
            }
        }
        dated
    }

    pub(super) fn related(a: &str, b: &str) -> Option<std::cmp::Ordering> {
        use std::cmp::Ordering;
        match a.len().cmp(&b.len()) {
            Ordering::Equal => {
                (a.as_bytes().last() == b.as_bytes().last() && a == b).then_some(Ordering::Equal)
            }
            Ordering::Greater => DotPath::under(a, b).then_some(Ordering::Greater),
            Ordering::Less => DotPath::under(b, a).then_some(Ordering::Less),
        }
    }

    // A whole reference can escape in a derived collection. Give the
    // consumer the actual cached member, so later commits are visible in
    // that collection. Field reads stay on the scalar projected columns.
    pub(super) fn reference(&self, key: &str) -> Option<usize> {
        let at = self
            .links
            .iter()
            .position(|link| link.path.as_ref() == key)?;
        let pool = self.links[at].pool?;
        (self.entities[pool].active
            && !self.entries.iter().any(|entry| {
                !entry.dead && !entry.input && Self::related(&entry.path, key).is_some()
            }))
        .then_some(at)
    }

    pub(super) fn reference_values(&mut self, at: usize) -> (Arc<str>, Leaf<'a>) {
        let link = &self.links[at];
        let entity = &mut self.entities[link.pool.expect("bound reference pool")];
        entity.materialize();
        let values = (0..self.rows)
            .map(|row| {
                if Bits::get(&link.found, row) {
                    entity.item(link.picks[row])
                } else {
                    Variable::Null
                }
            })
            .collect();
        (link.path.clone(), Leaf::Any(values))
    }

    fn last_related(&self, path: &str) -> Option<usize> {
        if let Some(paths) = &self.paths {
            let newest = paths
                .0
                .get(path)
                .map(|slot| slot.latest)
                .max(paths.ancestor(path))?;
            if !self.entries[newest].dead {
                return Some(newest);
            }
            // Retiring a subtree can expose an earlier write.
        }
        self.entries
            .iter()
            .rposition(|entry| !entry.dead && Self::related(&entry.path, path).is_some())
    }

    pub(super) fn bind(&self, key: &str, positions: &[usize], shared: bool) -> Bind {
        if self.opaque_root()
            || self
                .refs
                .iter()
                .any(|path| Self::related(path, key).is_some())
        {
            return Bind::Row;
        }
        let Some(index) = self.last_related(key) else {
            return Bind::Absent;
        };
        let entry = &self.entries[index];
        let covered = entry
            .present
            .as_ref()
            .is_none_or(|present| positions.iter().all(|&row| Bits::get(present, row)))
            || (entry.input
                && !self.entries.iter().enumerate().any(|(other, e)| {
                    other != index && !e.dead && Self::related(&e.path, key).is_some()
                }));
        match (
            Self::related(&entry.path, key),
            covered,
            shared && Self::composite(&entry.leaf),
        ) {
            (Some(std::cmp::Ordering::Equal), true, false) => Bind::Column(index),
            _ => Bind::Row,
        }
    }

    pub(super) fn under(
        &self,
        key: &str,
        positions: &[usize],
        raw: impl Fn(&str) -> bool,
    ) -> Option<Vec<(usize, Arc<str>)>> {
        if self.opaque_root()
            || self
                .refs
                .iter()
                .any(|path| Self::related(path, key).is_some())
        {
            return None;
        }
        let mut chain = Vec::new();
        let mut open: Vec<usize> = positions.to_vec();
        for (index, entry) in self.entries.iter().enumerate().rev() {
            if entry.dead || Self::related(&entry.path, key).is_none() {
                continue;
            }
            let rest = match key == entry.path.as_ref() {
                true => "",
                false => DotPath::tail(key, &entry.path)?,
            };
            if entry.input && !rest.is_empty() && !raw(&entry.path) {
                return None;
            }
            chain.push((index, Arc::from(rest)));
            open.retain(|&row| !entry.holds(row));
            if open.is_empty() {
                return Some(chain);
            }
        }
        Some(chain)
    }

    fn composite(leaf: &Leaf) -> bool {
        match leaf {
            Leaf::Any(values) => values
                .iter()
                .any(|v| matches!(v, Variable::Object(_) | Variable::Array(_))),
            _ => !matches!(
                leaf.column().values,
                Values::Scaled { .. }
                    | Values::I64(_)
                    | Values::Dec(_)
                    | Values::F64(_)
                    | Values::Bool { .. }
                    | Values::Utf8 { .. }
                    | Values::Text { .. }
                    | Values::LargeUtf8 { .. }
                    | Values::Strs(_)
                    | Values::Dict {
                        values: Dictionary::Scaled { .. }
                            | Dictionary::Text { .. }
                            | Dictionary::Bool { .. },
                        ..
                    }
            ),
        }
    }

    pub(super) fn unlisted(&mut self, path: &str) -> Vec<usize> {
        let mut rows = Vec::new();
        for entry in &mut self.entries {
            if Self::related(&entry.path, path) != Some(std::cmp::Ordering::Greater) {
                continue;
            }
            entry.dead = true;
            rows.extend((0..self.rows).filter(|&row| {
                Self::present(entry, row) || !matches!(entry.leaf.get(row), Variable::Null)
            }));
        }
        rows
    }

    pub(super) fn gathered(&mut self, path: &Arc<str>) -> Option<(usize, Vec<u64>)> {
        use std::cmp::Ordering;
        let related: Vec<(usize, Ordering)> = self
            .ordered()
            .filter(|&index| !self.entries[index].dead)
            .filter_map(|index| Some((index, Self::related(&self.entries[index].path, path)?)))
            .collect();
        if related.is_empty() {
            return None;
        }
        let words = self.rows.div_ceil(64);
        let (mut single, mut present) = (vec![0u64; words], vec![0u64; words]);
        let mut values = Vec::with_capacity(self.rows);
        for row in 0..self.rows {
            let mut value: Option<Variable> = None;
            for &(index, order) in &related {
                let entry = &self.entries[index];
                let cell = entry.leaf.get(row);
                let keep = match entry.input {
                    true => !matches!(cell, Variable::Null) || Self::present(entry, row),
                    false => Self::present(entry, row),
                };
                if !keep {
                    continue;
                }
                match order {
                    Ordering::Less => {
                        value = cell
                            .dot(&path[entry.path.len() + 1..])
                            .map(|found| found.depth_clone(usize::MAX));
                    }
                    Ordering::Equal => value = Some(cell.depth_clone(usize::MAX)),
                    Ordering::Greater => {
                        if !matches!(value, Some(Variable::Object(_))) {
                            value = Some(Variable::empty_object());
                        }
                        if let Some(object) = &value {
                            object.dot_insert(
                                &entry.path[path.len() + 1..],
                                cell.depth_clone(usize::MAX),
                            );
                        }
                    }
                }
            }
            if value.is_some() {
                Bits::set(&mut present, row, true);
            }
            values.push(match value {
                Some(object @ Variable::Object(_)) => {
                    Bits::set(&mut single, row, true);
                    Variable::from_array(vec![object])
                }
                other => other.unwrap_or(Variable::Null),
            });
        }
        for &(index, order) in &related {
            if order != Ordering::Less {
                self.entries[index].dead = true;
            }
        }
        let full = Bits::full(&present, 0, self.rows);
        self.push(
            Entry {
                path: path.clone(),
                leaf: Leaf::Any(values.into()),
                present: (!full).then(|| present.into()),
                input: true,
                dead: false,
            },
            None,
        );
        Some((self.entries.len() - 1, single))
    }

    pub(super) fn kill(&mut self, path: &str) {
        self.entries
            .iter_mut()
            .filter(|entry| {
                Self::related(&entry.path, path)
                    .is_some_and(|order| order != std::cmp::Ordering::Less)
            })
            .for_each(|entry| entry.dead = true);
    }

    pub(super) fn split(&mut self, columns: &Columns<'a>, path: &str) {
        let found = columns.iter().enumerate().find(|(at, (name, _))| {
            Self::related(name, path) == Some(std::cmp::Ordering::Less)
                && self
                    .entries
                    .get(*at)
                    .is_some_and(|entry| entry.input && !entry.dead && *entry.path == **name)
        });
        if let Some((at, (name, column))) = found {
            self.spread(Some(at), Arc::from(*name), *column, None, path);
        }
    }

    fn spread(
        &mut self,
        replaces: Option<usize>,
        prefix: Arc<str>,
        column: Column<'a>,
        held: Option<&[u64]>,
        path: &str,
    ) {
        let Values::Struct { fields, .. } = column.values else {
            return;
        };
        let rows = self.rows;
        let mut valid = Bits::present(column.validity, rows);
        if let Some(held) = held {
            Bits::and(&mut valid, held);
        }
        if let Some(at) = replaces {
            self.entries[at].dead = true;
        }
        let shell: Rc<[Variable]> = (0..rows)
            .map(|row| match Bits::get(&valid, row) {
                true => Variable::empty_object(),
                false => Variable::Null,
            })
            .collect();
        self.push(
            Entry {
                path: prefix.clone(),
                leaf: Leaf::Any(shell),
                present: Some(valid.clone().into()),
                input: true,
                dead: false,
            },
            replaces,
        );
        for (name, child) in fields {
            let at: Arc<str> = Arc::from(format!("{prefix}.{}", DotPath::escape(name)));
            if DotPath::under(path, &at) && matches!(child.values, Values::Struct { .. }) {
                self.spread(None, at, *child, Some(&valid), path);
                continue;
            }
            let mut mask = Bits::present(child.validity, rows);
            Bits::and(&mut mask, &valid);
            let mask: Rc<[u64]> = mask.into();
            self.push(
                Entry {
                    path: at,
                    leaf: Leaf::masked(Normalizer::lean(*child, rows), &mask),
                    present: Some(mask),
                    input: true,
                    dead: false,
                },
                None,
            );
        }
    }

    pub(super) fn linked(&mut self, path: Arc<str>, leaf: Leaf<'a>, present: Vec<u64>) {
        let present: Option<Rc<[u64]>> =
            (!Bits::full(&present, 0, self.rows)).then(|| present.into());
        let leaf = match &present {
            Some(bits) => Leaf::masked(leaf, bits),
            None => leaf,
        };
        let previous = self
            .entries
            .iter()
            .rposition(|entry| !entry.dead && entry.input && entry.path == path);
        if let Some(at) = previous {
            self.entries[at].dead = true;
        }
        self.push(
            Entry {
                path,
                leaf,
                present,
                input: true,
                dead: false,
            },
            previous,
        );
    }

    pub(super) fn single(&mut self, link: &Link, name: &str, leaf: &Leaf<'a>) {
        let picked = leaf.pick(&link.picks);
        // A computed null is a committed field. Value validity alone
        // would remove it from references to the pool.
        let source = link.pool.and_then(|at| {
            let entity = &self.entities[at];
            entity.field(name).map(|field| (entity, field))
        });
        let present = Bits::of(self.rows, |row| {
            Bits::get(&link.found, row)
                && match source {
                    Some((entity, field)) => entity.holds(field, link.picks[row]),
                    None => picked.valid_at(row),
                }
        });
        let path = Arc::from([&*link.path, ".", name].concat());
        self.linked(path, picked, present);
    }

    pub(super) fn present(entry: &Entry, row: usize) -> bool {
        entry
            .present
            .as_ref()
            .is_none_or(|present| Bits::get(present, row))
    }

    pub(super) fn relink(&mut self, pool: usize, name: &str) {
        if let Some(field) = self.entities[pool].field(name) {
            let leaf = self.entities[pool].view(field);
            let links: Vec<Link> = self
                .links
                .iter()
                .filter(|link| link.pool == Some(pool))
                .cloned()
                .collect();
            links.iter().for_each(|link| self.single(link, name, &leaf));
        }
        for at in 0..self.entities.len() {
            let Some(index) = self.entities[at]
                .link
                .as_ref()
                .filter(|(source, _)| *source == pool)
                .map(|(_, index)| index.clone())
            else {
                continue;
            };
            let fields = self.entities[pool].gathered(&index);
            self.entities[at].relinked(fields);
        }
    }

    pub(super) fn tied(&self, at: usize) -> bool {
        self.entities.get(at).is_some_and(|entity| {
            entity.active
                && (entity.link.is_some()
                    || self.links.iter().any(|link| link.pool == Some(at))
                    || self.entities.iter().any(|other| {
                        other.active && other.link.as_ref().is_some_and(|(pool, _)| *pool == at)
                    }))
        })
    }

    pub(super) fn live(entry: &Entry) -> bool {
        !entry.dead
    }

    pub(super) fn solid(entry: &Entry) -> bool {
        entry.present.is_none()
    }

    fn active(&self, index: usize) -> Option<&Entity<'a>> {
        self.entities
            .iter()
            .find(|entity| entity.active && entity.entry == index)
    }

    fn nulled(&self, entity: &Entity, row: usize) -> bool {
        let Some(entry) = self.entries.get(entity.entry) else {
            return false;
        };
        entity.frame.range(row).is_none()
            && entry.input
            && matches!(entry.leaf.get(row), Variable::Null)
            && Self::present(entry, row)
    }

    fn records(&self, entity: &Entity<'a>) -> Leaf<'a> {
        if entity.single.is_some() {
            let mut present = vec![0u64; self.rows.div_ceil(64)];
            let values: Rc<[Variable]> = (0..self.rows)
                .map(|row| match entity.compose(row) {
                    Some(value) => {
                        Bits::set(&mut present, row, true);
                        value
                    }
                    None => {
                        Bits::set(&mut present, row, self.nulled(entity, row));
                        Variable::Null
                    }
                })
                .collect();
            return Leaf::masked(Leaf::Any(values), &present.into());
        }
        let records = entity.records(self.rows);
        if entity.frame.validity.is_none() {
            return records;
        }
        let located: Vec<(usize, usize)> = (0..self.rows)
            .map(|row| match self.nulled(entity, row) {
                true => (1, 0),
                false => (0, row),
            })
            .collect();
        match located.iter().any(|&(piece, _)| piece == 1) {
            true => Leaf::stitched(
                vec![records, Leaf::Any(Rc::from([Variable::Null]))],
                located.into(),
            ),
            false => records,
        }
    }

    pub(super) fn retire(&mut self, at: usize) {
        let Some(entity) = self.entities.get(at).filter(|entity| entity.active) else {
            return;
        };
        let mut values = vec![Variable::Null; self.rows];
        let mut present = vec![0u64; self.rows.div_ceil(64)];
        for (row, value) in values.iter_mut().enumerate() {
            if let Some(composed) = entity.compose(row) {
                *value = composed;
                Bits::set(&mut present, row, true);
            } else if self.nulled(entity, row) {
                Bits::set(&mut present, row, true);
            }
        }
        let path = entity.path.clone();
        if crate::compiled::census::Census::on() {
            crate::compiled::census::Census::record(
                "policy rows | entity composed per row".into(),
                self.rows,
                0,
            );
        }
        self.entities[at].active = false;
        self.hosted(path, values, present);
    }

    pub(super) fn rooted(values: Vec<Variable>) -> Vec<(Arc<str>, OutputColumn<'a>)> {
        vec![(Arc::from(""), OutputColumn::exact(Leaf::Any(values.into())))]
    }

    pub(super) fn object(&self, row: usize) -> Variable {
        self.built(row, true)
    }

    pub(super) fn view(&self, row: usize) -> Variable {
        self.built(row, false)
    }

    fn opaque_root(&self) -> bool {
        self.entries
            .first()
            .is_some_and(|e| e.input && e.path.is_empty())
    }

    fn built(&self, row: usize, owned: bool) -> Variable {
        let object = if self.opaque_root() {
            self.entries[0].leaf.get(row).depth_clone(usize::MAX)
        } else {
            Variable::empty_object()
        };
        let mut shared: Vec<&str> = Vec::new();
        for index in self.ordered() {
            let entry = &self.entries[index];
            if entry.dead || entry.path.is_empty() {
                continue;
            }
            if let Some(at) = shared
                .iter()
                .position(|path| DotPath::under(&entry.path, path))
            {
                let path = shared.swap_remove(at);
                if let Some(value) = object.dot(path) {
                    object.dot_insert(path, value.depth_clone(usize::MAX));
                }
            }
            if let Some(entity) = self.active(index) {
                if let Some(composed) = entity.compose(row) {
                    object.dot_insert(&entry.path, composed);
                } else if self.nulled(entity, row) {
                    object.dot_insert(&entry.path, Variable::Null);
                }
                continue;
            }
            let value = entry.leaf.get(row);
            let keep = match entry.input {
                true => !matches!(value, Variable::Null) || Self::present(entry, row),
                false => Self::present(entry, row),
            };
            if keep {
                let value = match owned {
                    true => value.depth_clone(usize::MAX),
                    false => {
                        if matches!(value, Variable::Object(_) | Variable::Array(_)) {
                            shared.retain(|path| !DotPath::within(path, &entry.path));
                            shared.push(&entry.path);
                        }
                        value
                    }
                };
                object.dot_insert(&entry.path, value);
            }
        }
        object
    }

    // Merge two selections directly in their compact buffers. Keep the
    // selection lazy for the next consumer. A present null replaces an old
    // value, while a missing row preserves it. The second write wins ties.
    fn sparse_union(
        &self,
        old: &Entry<'a>,
        fresh: &Leaf<'a>,
    ) -> Option<(Leaf<'a>, Option<Rc<[u64]>>)> {
        #[cfg(test)]
        if crate::compiled::controls::Controls::get().dense_writes {
            return None;
        }
        let (left, a) = old.leaf.scatter_parts()?;
        let (right, b) = fresh.scatter_parts()?;
        if a.len() + b.len() > self.rows / 2
            || ![a, b]
                .iter()
                .all(|rows| rows.windows(2).all(|p| p[0] < p[1]))
        {
            return None;
        }
        let capacity = a.len() + b.len();
        let mut positions = Vec::with_capacity(capacity);
        let mut builder = ColumnBuilder::with_capacity(capacity);
        let (left, right) = (left.column(), right.column());
        let (mut i, mut j) = (0, 0);
        while i < a.len() || j < b.len() {
            let row = a
                .get(i)
                .copied()
                .unwrap_or(usize::MAX)
                .min(b.get(j).copied().unwrap_or(usize::MAX));
            if b.get(j) == Some(&row) {
                builder.push_cell(&right, j);
                j += 1;
            } else {
                builder.push_cell(&left, i);
            }
            i += usize::from(a.get(i) == Some(&row));
            positions.push(row);
        }
        crate::compiled::census::Census::movement(
            "sparse write union",
            positions.len(),
            std::mem::size_of_val(positions.as_slice()),
        );
        let mut mask = vec![0; self.rows.div_ceil(64)];
        for &row in &positions {
            Bits::set(&mut mask, row, true);
        }
        let values = Leaf::typed(builder.finish());
        Some((
            Leaf::scattered(values, positions.into(), self.rows),
            Some(mask.into()),
        ))
    }

    // dot_insert creates absent parents, but cannot descend into a present
    // null, scalar or array. A blocked write must not become a readable column.
    // Ordinary flattened records have no ancestor column to check.
    pub(super) fn conditional(&self, path: &str) -> bool {
        if !path.contains('.') {
            return false;
        }
        if self.opaque_root() {
            return true;
        }
        if let Some(paths) = &self.paths {
            if paths.ancestor(path).is_none() {
                return false;
            }
        }
        self.entries
            .iter()
            .any(|entry| !entry.dead && DotPath::under(path, &entry.path))
    }

    fn writable(&self, path: &str, row: usize) -> bool {
        let mut candidates =
            self.entries.iter().rev().filter(|entry| {
                !entry.dead && entry.holds(row) && DotPath::under(path, &entry.path)
            });
        if !self.opaque_root() {
            let Some(entry) = candidates.next() else {
                return true;
            };
            if path
                .rsplit_once('.')
                .is_some_and(|(parent, _)| parent == entry.path.as_ref())
            {
                return matches!(entry.leaf.get(row), Variable::Object(_));
            }
        }
        let mut current = self.view(row);
        let Some((parent, _)) = path.rsplit_once('.') else {
            return true;
        };
        for part in parent.split('.') {
            match current.dot(part) {
                Some(node @ Variable::Object(_)) => current = node,
                None => return true,
                _ => return false,
            }
        }
        true
    }

    pub(super) fn write(&mut self, path: Arc<str>, leaf: Leaf<'a>, positions: &[usize]) {
        if self.conditional(&path) {
            if let Some(first) = positions.iter().position(|&row| !self.writable(&path, row)) {
                let mut rows = positions[..first].to_vec();
                let mut values: Vec<_> = (0..first).map(|i| leaf.get(i)).collect();
                for (i, &row) in positions.iter().enumerate().skip(first + 1) {
                    if self.writable(&path, row) {
                        rows.push(row);
                        values.push(leaf.get(i));
                    }
                }
                if !rows.is_empty() {
                    self.commit(path, Leaf::Any(values.into()), &rows);
                }
                return;
            }
        }
        self.commit(path, leaf, positions)
    }

    pub(super) fn commit(&mut self, path: Arc<str>, leaf: Leaf<'a>, positions: &[usize]) {
        let present: Option<Rc<[u64]>> = match positions.len() == self.rows {
            true => None,
            false => {
                let mut bits = vec![0u64; self.rows.div_ceil(64)];
                positions
                    .iter()
                    .for_each(|&row| Bits::set(&mut bits, row, true));
                Some(bits.into())
            }
        };
        let leaf = match present {
            None => leaf,
            Some(_) => Leaf::scattered(leaf, positions.iter().copied().collect(), self.rows),
        };
        // Only a partial write needs to union its rows with an earlier write.
        let previous = present
            .as_ref()
            .and_then(|_| self.last_related(&path))
            .filter(|&at| {
                !self.entries[at].input
                    && self.entries[at].path == path
                    && self.entries[at].present.is_some()
            });
        let (leaf, present) = match (previous, &present) {
            (Some(at), Some(bits)) => {
                self.entries[at].dead = true;
                let old = &self.entries[at];
                self.sparse_union(old, &leaf).unwrap_or_else(|| {
                    crate::compiled::census::Census::movement("dense write union", self.rows, 0);
                    let (fresh, stale) = (leaf.column(), old.leaf.column());
                    let mut builder = ColumnBuilder::with_capacity(self.rows);
                    let mut union = vec![0u64; self.rows.div_ceil(64)];
                    for row in 0..self.rows {
                        match (Bits::get(bits, row), Self::present(old, row)) {
                            (true, _) => {
                                builder.push_cell(&fresh, row);
                                Bits::set(&mut union, row, true);
                            }
                            (false, true) => {
                                builder.push_cell(&stale, row);
                                Bits::set(&mut union, row, true);
                            }
                            (false, false) => builder.push_null(),
                        }
                    }
                    let full =
                        union.iter().map(|w| w.count_ones() as usize).sum::<usize>() == self.rows;
                    let union: Rc<[u64]> = union.into();
                    (Leaf::typed(builder.finish()), (!full).then_some(union))
                })
            }
            _ => (leaf, present),
        };
        self.push(
            Entry {
                path,
                leaf,
                present,
                input: false,
                dead: false,
            },
            previous.filter(|&at| self.entries[at].dead),
        );
    }

    fn push(&mut self, entry: Entry<'a>, replaces: Option<usize>) {
        let index = self.entries.len();
        if index >= Self::SPARE {
            let paths = self.paths.get_or_insert_with(|| {
                let mut paths = PathIndex::default();
                paths.0.reserve(index + 1);
                for (at, entry) in self.entries.iter().enumerate() {
                    paths.insert(&entry.path, at);
                }
                paths
            });
            paths.insert(&entry.path, index);
        }
        self.entries.push(entry);
        let slot = replaces.and_then(|at| match self.order.is_empty() {
            true => (at < index).then_some(at),
            false => self.order.iter().position(|&slot| slot == at),
        });
        match slot {
            Some(slot) => {
                if self.order.is_empty() {
                    self.order.extend(0..index);
                }
                self.order[slot] = index;
            }
            None if self.order.is_empty() => {}
            None => self.order.push(index),
        }
    }

    fn ordered(&self) -> impl Iterator<Item = usize> + '_ {
        let identity = match self.order.is_empty() {
            true => self.entries.len(),
            false => 0,
        };
        (0..identity).chain(self.order.iter().copied())
    }

    pub(super) fn hosted(&mut self, path: Arc<str>, values: Vec<Variable>, present: Vec<u64>) {
        let full = present
            .iter()
            .map(|w| w.count_ones() as usize)
            .sum::<usize>()
            == self.rows;
        self.push(
            Entry {
                path,
                leaf: Leaf::Any(values.into()),
                present: (!full).then(|| present.into()),
                input: false,
                dead: false,
            },
            None,
        );
    }

    pub(super) fn output(
        &self,
        finished: impl Fn(usize) -> bool,
        rooted: bool,
    ) -> Vec<(Arc<str>, OutputColumn<'a>)> {
        let mut paths: smallvec::SmallVec<[&str; 32]> = smallvec::SmallVec::new();
        paths.extend(
            self.entries
                .iter()
                .filter(|entry| !entry.dead)
                .map(|entry| entry.path.as_ref()),
        );
        paths.sort_unstable();
        let nested = self.opaque_root()
            || paths.iter().enumerate().any(|(at, path)| {
                paths[at + 1..]
                    .iter()
                    .take_while(|other| other.starts_with(path))
                    .any(|other| other.len() == path.len() || other.as_bytes()[path.len()] == b'.')
            });
        match nested {
            false => {
                let mut columns = Vec::with_capacity(paths.len());
                columns.extend(
                    self.ordered()
                        .map(|index| (index, &self.entries[index]))
                        .filter(|(_, entry)| !entry.dead)
                        .map(|(index, entry)| {
                            if let Some(entity) = self.active(index) {
                                return (
                                    entry.path.clone(),
                                    OutputColumn::exact(self.records(entity)),
                                );
                            }
                            let leaf = match &entry.present {
                                Some(present) => Leaf::masked(entry.leaf.clone(), present),
                                None => entry.leaf.clone(),
                            };
                            (entry.path.clone(), OutputColumn::exact(leaf))
                        }),
                );
                columns
            }
            true => {
                if crate::compiled::census::Census::on() {
                    crate::compiled::census::Census::record(
                        "policy rows | output assembled per row".into(),
                        self.rows,
                        0,
                    );
                }
                if rooted {
                    let mut values = vec![Variable::Null; self.rows];
                    for row in (0..self.rows).filter(|row| finished(*row)) {
                        values[row] = self.object(row);
                    }
                    return Self::rooted(values);
                }
                let mut shredder = Shredder::new(self.rows);
                for row in (0..self.rows).filter(|row| finished(*row)) {
                    shredder.kept(&self.object(row), 0, row);
                }
                shredder.exact()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiled::controls::Controls;

    #[test]
    fn wide_sheet_resolves_the_latest_live_relative() {
        let inputs = Columns::with_capacity(2, 0);
        let mut sheet = Sheet::new(&inputs, 40, None).unwrap();
        for i in 0..Sheet::SPARE {
            sheet.commit(
                format!("p{i}").into(),
                Leaf::Any(vec![Variable::Null; 2].into()),
                &[0, 1],
            );
        }
        for path in ["a.b", "a.c.d", "a", "a-b", "a.bc", "a.b", "a.b", "é.x"] {
            sheet.commit(
                Arc::from(path),
                Leaf::Any(vec![Variable::Null].into()),
                &[0],
            );
            for key in ["p0", "a", "a.b", "a.b.c", "a.c", "a.c.d", "é", "absent"] {
                let expected = sheet
                    .entries
                    .iter()
                    .rposition(|e| !e.dead && Sheet::related(&e.path, key).is_some());
                assert_eq!(sheet.last_related(key), expected, "{key} after {path}");
            }
        }
        sheet.kill("a.b");
        assert_eq!(
            &*sheet.entries[sheet.last_related("a.b").unwrap()].path,
            "a"
        );
    }

    #[test]
    fn sparse_repeated_writes_follow_a_row_model() {
        for rows in [63, 64, 65, 1024] {
            for dense_writes in [false, true] {
                Controls {
                    dense_writes,
                    ..Controls::default()
                }
                .run(|| {
                    let inputs = Columns::with_capacity(rows, 0);
                    let mut sheet = Sheet::new(&inputs, 4, None).unwrap();
                    let mut expected = vec![None; rows];
                    for (positions, values) in [
                        (vec![0, 4, rows - 1], vec![1, 2, 3]),
                        (vec![4, 7], vec![0, 5]),
                        (vec![7, rows - 1], vec![6, 0]),
                    ] {
                        let cells: Rc<[Variable]> = values
                            .into_iter()
                            .map(|v| {
                                if v == 0 {
                                    Variable::Null
                                } else {
                                    Variable::from(serde_json::json!(v))
                                }
                            })
                            .collect();
                        for (&i, v) in positions.iter().zip(cells.iter()) {
                            expected[i] = Some(v.clone());
                        }
                        sheet.write(Arc::from("score"), Leaf::Any(cells), &positions);
                    }
                    let last = sheet.entries.last().unwrap();
                    assert_eq!(last.leaf.scatter_parts().is_some(), !dense_writes);
                    for (i, want) in expected.iter().enumerate() {
                        assert_eq!(last.holds(i), want.is_some());
                        if let Some(value) = want {
                            assert_eq!(&last.leaf.get(i), value);
                        }
                    }
                });
            }
        }
    }
}
