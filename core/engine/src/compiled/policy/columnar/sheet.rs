use crate::compiled::leaf::{Bits, ColumnBuilder, Dated, Leaf};
use crate::compiled::output::OutputColumn;
use crate::compiled::policy::entity::Entity;
use crate::compiled::policy::validator::{DateTexts, InputSchema};
use crate::compiled::shred::{Normalizer, Shredder};
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::{Columns, Dictionary, Values};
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
        self.input
            || self
                .present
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
    Listed(usize),
    Under(usize),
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

pub(super) struct Sheet<'a> {
    pub(super) rows: usize,
    pub(super) entries: Vec<Entry<'a>>,
    pub(super) entities: Vec<Entity<'a>>,
    pub(super) refs: Vec<Arc<str>>,
    pub(super) links: Vec<Link>,
    order: Vec<usize>,
}

impl<'a> Sheet<'a> {
    pub(super) fn new(
        columns: &Columns<'a>,
        writes: usize,
        shelved: Option<&crate::compiled::shred::Shelved>,
    ) -> Option<Self> {
        let rows = columns.rows;
        let spare = writes.min(Self::SPARE) + 2;
        let mut entries = Vec::with_capacity(columns.columns.len() + spare);
        for (at, (path, column)) in columns.columns.iter().enumerate() {
            if path.is_empty() || path.contains('[') {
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

    pub(super) fn bind(&self, key: &str, positions: &[usize], shared: bool) -> Bind {
        if self
            .refs
            .iter()
            .any(|path| Self::related(path, key).is_some())
        {
            return Bind::Row;
        }
        let Some((index, entry)) = self
            .entries
            .iter()
            .enumerate()
            .rev()
            .find(|(_, entry)| !entry.dead && Self::related(&entry.path, key).is_some())
        else {
            return Bind::Absent;
        };
        let covered = entry.input
            || entry
                .present
                .as_ref()
                .is_none_or(|present| positions.iter().all(|&row| Bits::get(present, row)));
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
        if self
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
            if entry.input {
                if !rest.is_empty() && !raw(&entry.path) {
                    return None;
                }
                chain.push((index, Arc::from(rest)));
                return Some(chain);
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

    pub(super) fn kill(&mut self, path: &str) {
        self.entries
            .iter_mut()
            .filter(|entry| {
                Self::related(&entry.path, path)
                    .is_some_and(|order| order != std::cmp::Ordering::Less)
            })
            .for_each(|entry| entry.dead = true);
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
        let present = Bits::of(self.rows, |row| {
            Bits::get(&link.found, row) && picked.valid_at(row)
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

    fn built(&self, row: usize, owned: bool) -> Variable {
        let object = Variable::empty_object();
        let mut shared: Vec<&str> = Vec::new();
        for index in self.ordered() {
            let entry = &self.entries[index];
            if entry.dead {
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

    pub(super) fn write(&mut self, path: Arc<str>, leaf: Leaf<'a>, positions: &[usize]) {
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
        let previous = self
            .entries
            .iter()
            .rposition(|entry| !entry.dead && Self::related(&entry.path, &path).is_some())
            .filter(|&at| {
                !self.entries[at].input
                    && self.entries[at].path == path
                    && self.entries[at].present.is_some()
            });
        let (leaf, present) = match (previous, &present) {
            (Some(at), Some(bits)) => {
                self.entries[at].dead = true;
                let old = &self.entries[at];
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
        finished: &[usize],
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
        let nested = paths.iter().enumerate().any(|(at, path)| {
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
                        finished.len(),
                        0,
                    );
                }
                if rooted {
                    let mut values = vec![Variable::Null; self.rows];
                    for &row in finished {
                        values[row] = self.object(row);
                    }
                    return Self::rooted(values);
                }
                let mut shredder = Shredder::new(self.rows);
                for &row in finished {
                    shredder.kept(&self.object(row), 0, row);
                }
                shredder.exact()
            }
        }
    }
}
