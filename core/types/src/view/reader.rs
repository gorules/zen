use super::series::Fields;
use super::{Column, Kinds, Lists, Output, Slot, Step, Storage, ValueRef, View};
use crate::variable::{Variable, VariableMap};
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
    pub fn project(&mut self, step: &'s Step) {
        if let Some((_, own)) = &mut self.behind {
            own.project(step)
        }
        if self.steps.is_empty() {
            match (self.source, step) {
                (Source::Missing, _) => return,
                (Source::Column(v), Step::Field(key)) => match (v.base().field(key), v.base()) {
                    (Some(field), _) => return self.source = Source::Column(v.over(field)),
                    (_, Column::Struct(c)) if c.get(key).is_none() => {
                        return self.source = Source::Missing;
                    }
                    _ => {}
                },
                (Source::Slot(data, s), _) => {
                    if let Some(slot) = data.layout().get(s, step.clone()) {
                        let field = data.reader(slot);
                        (self.source, self.steps) = (field.source, field.steps);
                        return;
                    }
                }
                _ => {}
            }
        }
        self.steps.push((step, Cell::default()))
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
        match self.steps.is_empty() {
            true => cell,
            false => self.look(&cell, 0),
        }
    }
    /// Go down from a step on without holding on to the records on the way.
    fn look<'v>(&self, cell: &ValueRef<'v>, from: usize) -> ValueRef<'v> {
        match (cell, self.steps.get(from)) {
            (cell, None) => cell.clone(),
            (ValueRef::Object(fields), Some(_)) => self.enter(&fields.borrow(), from),
            (cell, Some((step, _))) => self.look(&cell.project(step), from + 1),
        }
    }
    fn within<'v>(&self, v: &Variable, from: usize) -> ValueRef<'v> {
        match v {
            _ if from == self.steps.len() => v.clone().into(),
            Variable::Object(fields) => self.enter(&fields.borrow(), from),
            _ => self.look(&v.clone().into(), from),
        }
    }
    /// The place of a key is a hint, as the next record can have it elsewhere.
    #[inline]
    fn enter<'v>(&self, fields: &VariableMap, from: usize) -> ValueRef<'v> {
        let (Step::Field(key), place) = &self.steps[from] else {
            return ValueRef::Missing;
        };
        let mut hint = place.get();
        let field = fields.get_positioned(key, &mut hint);
        place.set(hint);
        field.map_or(ValueRef::Missing, |v| self.within(v, from + 1))
    }
    #[inline]
    pub(super) fn at(&self, row: usize) -> ValueRef<'a> {
        if let Some((first, own)) = self.behind.as_ref().filter(|v| row >= v.0) {
            return own.at(row - first);
        }
        match self.source {
            Source::Missing => ValueRef::Missing,
            Source::Column(v) => match v.base() {
                Column::Any(values) => {
                    let value = v.selection().index(row).and_then(|i| values.get(i));
                    value.map_or(ValueRef::Missing, |v| self.within(v, 0))
                }
                _ => self.descend(v.at(row)),
            },
            Source::Output(out) => match out.cell(row) {
                Some(cell) => self.look(cell, 0),
                None => self.descend(out.at(row)),
            },
            Source::Slot(data, s) => self.descend(data.at(s, row)),
        }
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
        self.view()?.whole()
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
