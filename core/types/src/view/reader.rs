use super::series::Fields;
use super::{Column, Kinds, Lists, Output, Slot, Step, Storage, ValueRef, View};
use crate::variable::Variable;
use serde_json::Value;
use std::borrow::Cow;
use std::cell::Cell;

#[derive(Clone, Default, Debug)]
pub struct Reader<'s, 'a> {
    source: Source<'s, 'a>,
    steps: Vec<(&'s Step, Cell<usize>)>,
    /// The rows from a number on are those of another reader.
    behind: Option<(usize, Box<Self>)>,
}
#[derive(Clone, Copy, Default, Debug)]
pub(super) enum Source<'s, 'a> {
    #[default]
    Missing,
    Column(View<'s, 'a>),
    Output(&'s Output<'a>),
    Slot(&'s Storage<'a>, Slot),
}
impl<'s, 'a> From<Source<'s, 'a>> for Reader<'s, 'a> {
    fn from(source: Source<'s, 'a>) -> Self {
        Self {
            source,
            steps: Vec::new(),
            behind: None,
        }
    }
}
impl<'s, 'a> From<View<'s, 'a>> for Reader<'s, 'a> {
    fn from(v: View<'s, 'a>) -> Self {
        Source::Column(v).into()
    }
}
impl<'s, 'a> From<&'s Output<'a>> for Reader<'s, 'a> {
    fn from(out: &'s Output<'a>) -> Self {
        Source::Output(out).into()
    }
}
impl<'s, 'a> Reader<'s, 'a> {
    /// Put the rows of another reader behind these.
    pub fn followed(self, own: Self) -> Self {
        match own.is_empty() {
            true => self,
            false if self.is_empty() => own,
            false => Self {
                behind: Some((self.len(), own.into())),
                ..self
            },
        }
    }
    pub fn project(mut self, step: &'s Step) -> Self {
        if let Some((first, own)) = self.behind.take() {
            let behind = Some((first, own.project(step).into()));
            return Self {
                behind,
                ..self.project(step)
            };
        }
        match (self.source, step) {
            (Source::Missing, _) => return self,
            (Source::Column(v), Step::Field(key)) if self.steps.is_empty() => {
                match (v.base().field(key), v.base()) {
                    (Some(field), _) => return Source::Column(v.over(field)).into(),
                    (_, Column::Struct(c)) if c.get(key).is_none() => return Self::default(),
                    _ => {}
                }
            }
            (Source::Slot(data, s), _) if self.steps.is_empty() => {
                if let Some(slot) = data.layout().get(s, step.clone()) {
                    return data.reader(slot);
                }
            }
            _ => {}
        }
        self.steps.push((step, Cell::default()));
        self
    }
    /// The source, if its rows are read as they are.
    fn plain(&self) -> Option<Source<'s, 'a>> {
        (self.steps.is_empty() && self.behind.is_none()).then_some(self.source)
    }
    pub fn len(&self) -> usize {
        if let Some((first, own)) = &self.behind {
            return first + own.len();
        }
        match self.source {
            Source::Missing => 0,
            Source::Column(v) => v.len(),
            Source::Output(out) => out.len(),
            Source::Slot(data, _) => data.len(),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn descend<'v>(&self, cell: ValueRef<'v>) -> ValueRef<'v> {
        self.steps
            .iter()
            .fold(cell, |cell, (step, position)| match step {
                Step::Field(key) => {
                    let mut hint = position.get();
                    let field = cell.field_at(key, &mut hint);
                    position.set(hint);
                    field
                }
                step => cell.project(step),
            })
    }
    #[inline]
    pub(super) fn at(&self, row: usize) -> ValueRef<'a> {
        if let Some((first, own)) = self.behind.as_ref().filter(|v| row >= v.0) {
            return own.at(row - first);
        }
        let cell = match self.source {
            Source::Missing => ValueRef::Missing,
            Source::Column(v) => v.at(row),
            Source::Output(out) => out.at(row),
            Source::Slot(data, s) => data.at(s, row),
        };
        if self.steps.is_empty() {
            return cell;
        }
        self.descend(cell)
    }
    pub(super) fn observe(&self, row: usize) -> ValueRef<'s>
    where
        'a: 's,
    {
        match self.source {
            Source::Slot(data, s) if self.behind.as_ref().is_none_or(|v| row < v.0) => {
                self.descend(data.observe(s, row))
            }
            _ => self.at(row),
        }
    }
    /// Decided once for the whole column where its type allows it.
    pub fn kinds(&self, rows: &[usize]) -> Kinds {
        let known = match self.plain() {
            None => None,
            Some(Source::Slot(data, s)) => data.kinds(s, rows),
            Some(Source::Missing) => Some(Kinds::MISSING),
            Some(Source::Column(v)) if v.whole().is_none() => {
                let mut places = vec![];
                v.selection().compose(rows, &mut places);
                v.base().kinds(&places)
            }
            _ => self.direct().and_then(|c| c.kinds(rows)),
        };
        known.unwrap_or_else(|| rows.iter().map(|&r| self.observe(r).kind()).collect())
    }
    pub(super) fn vacant(&self) -> bool {
        matches!(self.source, Source::Missing)
    }
    /// A record on every row, whatever its fields hold.
    pub fn scoped(&self) -> bool {
        self.plain().is_some_and(|source| match source {
            Source::Slot(data, s) => data.scoped(s),
            Source::Column(v) => matches!(v.whole(), Some(Column::Struct(_))),
            _ => false,
        })
    }
    pub fn records(&self, rows: &[usize]) -> bool {
        self.scoped() || self.kinds(rows) == Kinds::RECORD
    }
    /// The rows which hold a record without a null field.
    pub(super) fn dense<'r>(&self, mut rows: Cow<'r, [usize]>) -> Cow<'r, [usize]> {
        if let Some(Source::Column(v)) = self.plain()
            && let Column::Struct(c) = v.base()
            && self.kinds(&rows) == Kinds::RECORD
        {
            for (_, field) in &c.fields {
                let field = Self::from(v.over(*field));
                if field.kinds(&rows).has(Kinds::NULL) {
                    rows.to_mut()
                        .retain(|&r| !matches!(field.at(r), ValueRef::Null))
                }
            }
            return rows;
        }
        let dense = |r: &usize| match self.at(*r) {
            ValueRef::Object(o) => o.borrow().values().all(|v| !matches!(v, Variable::Null)),
            ValueRef::Json(Value::Object(o)) => o.values().all(|v| !v.is_null()),
            ValueRef::Record(c, i) => {
                (c.fields.iter()).all(|(_, v)| !matches!(v.at(i), ValueRef::Null))
            }
            v => matches!(v, ValueRef::EmptyRecord),
        };
        if !rows.iter().all(dense) {
            rows.to_mut().retain(dense)
        }
        rows
    }
    pub fn direct(&self) -> Option<Column<'s>>
    where
        'a: 's,
    {
        match self.plain()? {
            Source::Column(v) => v.whole(),
            Source::Output(out) => Some(out.column()),
            Source::Missing | Source::Slot(..) => None,
        }
    }
    pub(super) fn patches(&self) -> Option<(View<'s, 's>, Fields<'s>)>
    where
        'a: 's,
    {
        match self.plain()? {
            Source::Missing => Some((Column::Refs(&[]).into(), vec![])),
            Source::Slot(data, s) => data.patches(s),
            _ => Some((self.view()?, vec![])),
        }
    }
    /// The column behind all rows, if none has to be looked up on its own.
    pub fn view(&self) -> Option<View<'s, 's>>
    where
        'a: 's,
    {
        match self.plain()? {
            Source::Column(v) => Some(v),
            Source::Output(out) => Some(out.column().into()),
            Source::Missing | Source::Slot(..) => None,
        }
    }
    /// The distinct values of a column which repeats them, if known.
    pub fn entries(&self) -> Option<Column<'a>> {
        match self.plain()? {
            Source::Column(v) => match (v.base(), v.whole()) {
                (Column::Dictionary(_, entries), _) => Some(*entries),
                (column, None) => Some(column),
                _ => None,
            },
            _ => None,
        }
    }
    pub fn entry(&self, row: usize) -> Option<usize> {
        let Source::Column(v) = self.source else {
            return None;
        };
        let i = v.selection().index(row)?;
        match v.base() {
            Column::Dictionary(ids, _) => ids.get(i).copied(),
            _ => Some(i),
        }
    }
    pub fn stored(&self) -> bool {
        matches!(self.source, Source::Slot(..))
    }
    /// None if rows hold their lists as values of their own.
    pub fn lists(&self) -> Option<Lists<'s, 'a>>
    where
        'a: 's,
    {
        match self.plain()? {
            Source::Missing => None,
            Source::Column(v) => Some(v.base().lists()?.of(v.selection())),
            Source::Output(out) => out.item_lists(),
            Source::Slot(data, s) => data.lists(s),
        }
    }
    pub fn element(&self, row: usize, i: usize) -> Option<ValueRef<'a>> {
        match self.plain()? {
            Source::Slot(data, s) => data.element(s, row, i),
            _ => None,
        }
    }
}
