use super::{Column, Kinds, Omit, Output, Slot, Step, Storage, ValueRef, View};
use crate::symbol::Text;
use crate::variable::Variable;
use std::borrow::Cow;

pub(super) type Fields<'a> = Vec<(Text<'a>, View<'a, 'a>)>;

/// One value per row, read a level at a time. The fields of a record and the
/// items of a list only count on rows where this level holds one.
#[derive(Debug)]
pub struct Series<'s> {
    borrowed: Option<View<'s, 's>>,
    collected: Output<'s>,
    omit: Omit<'static>,
    merged: bool,
    nullless: bool,
}
impl<'s> Series<'s> {
    /// The keys are left out of every record. In a merged record null fields
    /// are missing too, and scalars read as empty.
    pub fn new(view: View<'s, 's>, omit: Omit<'static>, merged: bool) -> Self {
        Self {
            borrowed: Some(view),
            collected: Output::new(),
            omit,
            merged,
            nullless: false,
        }
    }
    fn part(&self, source: Option<View<'s, 's>>, mut cells: Vec<ValueRef<'s>>) -> Self {
        let mut collected = Output::new();
        collected.collect_typed(cells.len(), |i| std::mem::take(&mut cells[i]));
        Self {
            borrowed: source,
            collected,
            omit: self.omit,
            merged: false,
            nullless: false,
        }
    }
    /// The buffer of the input or the session, if no cell was collected.
    pub fn borrowed(&self) -> Option<View<'s, 's>> {
        self.borrowed
    }
    /// The typed buffer. It may hold a null where at(row) reads missing.
    pub fn view(&self) -> View<'_, '_> {
        self.borrowed.unwrap_or_else(|| (&self.collected).into())
    }
    pub fn at(&self, row: usize) -> ValueRef<'s> {
        let cell = match self.borrowed {
            Some(view) => view.at(row),
            None => self.collected.at(row),
        };
        match cell {
            ValueRef::Null if self.nullless => ValueRef::Missing,
            cell if self.merged && !cell.kind().has(Kinds::NESTED) => ValueRef::EmptyRecord,
            cell => cell,
        }
    }
    pub fn value(&self, row: usize) -> Variable {
        let value = self.at(row).build(self.omit);
        match self.merged {
            true => value.without_nulls(),
            false => value,
        }
    }
    pub fn kinds(&self) -> Kinds {
        let rows = 0..self.view().len();
        rows.map(|row| self.at(row).kind()).collect()
    }
    /// The columns of the fields, if they read alike on the rows without a
    /// record.
    fn direct(&self) -> Option<Fields<'s>> {
        let whole = |view: &View| !self.merged || !view.base().partial();
        self.borrowed.filter(whole)?.fields()
    }
    /// Every field any row has. Cells are only collected where rows hold
    /// records of their own.
    pub fn fields(&self) -> Vec<(Text<'s>, Self)> {
        let mut fields: Vec<_> = match self.direct() {
            Some(fields) => (fields.into_iter())
                .map(|(key, column)| (key, self.part(Some(column), vec![])))
                .collect(),
            None => self.collect_fields(),
        };
        fields.retain(|(key, _)| !self.omit.is_some_and(|keys| keys.contains(&key.as_str())));
        for (_, field) in &mut fields {
            field.nullless = self.merged
        }
        fields
    }
    fn collect_fields(&self) -> Vec<(Text<'s>, Self)> {
        let mut found: Vec<(Text, Vec<ValueRef>)> = vec![];
        let len = self.view().len();
        for row in 0..len {
            for (hint, (key, value)) in self.at(row).fields().into_iter().enumerate() {
                let mut known = (hint..found.len()).chain(0..hint.min(found.len()));
                let at = known.find(|&i| found[i].0 == key).unwrap_or_else(|| {
                    found.push((key, vec![ValueRef::Missing; len]));
                    found.len() - 1
                });
                found[at].1[row] = value
            }
        }
        let part = |(key, cells)| (key, self.part(None, cells));
        found.into_iter().map(part).collect()
    }
    /// One of fields(), without collecting the others.
    pub fn field(&self, key: &str) -> Option<Self> {
        if self.omit.is_some_and(|keys| keys.contains(&key)) {
            return None;
        }
        let direct = self.borrowed.and_then(|view| match view.base() {
            column @ Column::Computed(..) => Some(view.over(column.field(key)?)),
            _ => None,
        });
        let mut field = match self.direct() {
            Some(fields) => {
                let (_, column) = fields.into_iter().find(|(k, _)| k.as_str() == key)?;
                self.part(Some(column), vec![])
            }
            None => {
                let cells = |row| self.at(row).field(key);
                let cells = || (0..self.view().len()).map(cells).collect();
                let field = self.part(direct, direct.map_or_else(cells, |_| vec![]));
                Some(field).filter(|field| field.kinds() != Kinds::MISSING)?
            }
        };
        field.nullless = self.merged;
        Some(field)
    }
    /// Row i holds the items from offset i to offset i + 1.
    pub fn items(&self) -> (Cow<'s, [usize]>, Self) {
        if let Some((offsets, items)) = self.borrowed.and_then(View::elements) {
            return (offsets.into(), self.part(Some(items), vec![]));
        }
        let mut offsets = vec![0];
        let mut cells = vec![];
        for row in 0..self.view().len() {
            self.at(row).spread(&mut cells);
            offsets.push(cells.len())
        }
        (offsets.into(), self.part(None, cells))
    }
}

impl<'a> View<'a, 'a> {
    pub fn fields(self) -> Option<Fields<'a>> {
        let mut fields = self.base().fields()?;
        if self.whole().is_none() {
            for (_, field) in &mut fields {
                *field = self.over(field.whole()?)
            }
        }
        Some(fields)
    }
    fn patched(self, own: Fields<'a>) -> Option<Fields<'a>> {
        let whole = own.is_empty() || !self.base().partial();
        let mut fields = whole.then(|| self.fields())??;
        for (key, column) in own {
            match fields.iter_mut().find(|(k, _)| *k == key) {
                Some((_, prior)) => *prior = column,
                None => fields.push((key, column)),
            }
        }
        Some(fields)
    }
    fn elements(self) -> Option<(&'a [usize], Self)> {
        let lists = self.whole()?.lists()?;
        let offsets = lists.whole(self.len())?;
        Some((offsets, lists.items().view()))
    }
}
impl<'a> Column<'a> {
    fn fields(self) -> Option<Fields<'a>> {
        match self {
            Self::Struct(c) => {
                let whole = c.fields.iter().all(|(_, v)| v.len() == c.len);
                let fields = c
                    .fields
                    .iter()
                    .map(|(k, v)| (Text::borrowed(k), (*v).into()));
                whole.then(|| fields.collect())
            }
            Self::Patched(p) => {
                let own = p.own.iter();
                let own = own.map(|(k, v)| (Text::borrowed(k.as_str()), *v));
                p.base.patched(own.collect())
            }
            Self::Nullable(v, _) | Self::Present(v, _) => v.fields(),
            Self::Computed(data, slot) => data.columns(slot),
            Self::Refs(cells) => {
                let bare = |v: &ValueRef| matches!(v, ValueRef::EmptyRecord) || !v.is_record();
                cells.iter().all(bare).then(Vec::new)
            }
            _ => None,
        }
    }
    /// Do its fields hold values on rows where it is null or missing?
    fn partial(self) -> bool {
        match self {
            Self::Nullable(v, set) | Self::Present(v, set) => set.contains(&false) || v.partial(),
            Self::Computed(data, slot) => {
                let base = |(base, own): (View, Fields)| own.is_empty() && base.base().partial();
                data.patches(slot).is_some_and(base)
            }
            _ => false,
        }
    }
}
impl Storage<'_> {
    /// The fields of the version below a record, then its own.
    pub(super) fn columns(&self, record: Slot) -> Option<Fields<'_>> {
        let (base, own) = self.patches(record)?;
        base.patched(own)
    }
    /// The version the fields of a record were written over, and the fields.
    pub(super) fn patches(&self, record: Slot) -> Option<(View<'_, '_>, Fields<'_>)> {
        let (base, mut fields) = self.resolve(record, true)?.patches()?;
        for &child in &self.children[record.index()] {
            let Step::Field(key) = &self.layout[child].step else {
                return None;
            };
            let column = self.view(child);
            match fields.iter_mut().find(|(k, _)| k.as_str() == key.as_str()) {
                Some((_, prior)) => *prior = column,
                None => fields.push((Text::borrowed(key), column)),
            }
        }
        Some((base, fields))
    }
}
