use super::series::Fields;
use super::{Column, Kinds, Lent, Output, Selection, Slot, Step, Storage, ValueRef, View};
use crate::variable::Variable;
use serde_json::Value;
use smallvec::SmallVec;
use std::borrow::Cow;
use std::cell::Cell;

#[derive(Clone, Default, Debug)]
pub struct Reader<'s, 'a> {
    source: Source<'s, 'a>,
    steps: SmallVec<[(&'s Step, Cell<usize>); 1]>,
}
#[derive(Clone, Copy, Default, Debug)]
pub(super) enum Source<'s, 'a> {
    #[default]
    Missing,
    Column(Column<'a>, Selection<'s>),
    Output(&'s Output<'a>),
    Slot(&'s Storage<'a>, Slot),
}
impl<'s, 'a> From<Source<'s, 'a>> for Reader<'s, 'a> {
    fn from(source: Source<'s, 'a>) -> Self {
        Self {
            source,
            steps: SmallVec::new(),
        }
    }
}
impl<'a> From<View<'a>> for Reader<'_, 'a> {
    fn from(v: View<'a>) -> Self {
        Source::Column(v.column(), v.selection()).into()
    }
}
impl<'s, 'a> From<&'s Output<'a>> for Reader<'s, 'a> {
    fn from(out: &'s Output<'a>) -> Self {
        Source::Output(out).into()
    }
}
impl<'s, 'a> Reader<'s, 'a> {
    pub fn project(mut self, step: &'s Step) -> Self {
        match (self.source, step) {
            (Source::Column(c, rows), Step::Field(key)) if self.steps.is_empty() => {
                match (c.field(key), c) {
                    (Some(field), _) => self.source = Source::Column(field, rows),
                    (_, Column::Struct(c)) if c.get(key).is_none() => self.source = Source::Missing,
                    _ => self.steps.push((step, Cell::default())),
                }
            }
            (Source::Missing, _) => {}
            _ => self.steps.push((step, Cell::default())),
        }
        self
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
    pub fn at(&self, row: usize) -> ValueRef<'a> {
        let cell = match self.source {
            Source::Missing => ValueRef::Missing,
            Source::Column(c, rows) => rows.index(row).map(|i| c.at(i)).unwrap_or_default(),
            Source::Output(out) => out.at(row),
            Source::Slot(data, s) => data.at(s, row),
        };
        if self.steps.is_empty() {
            return cell;
        }
        self.descend(cell)
    }
    pub fn observe(&self, row: usize) -> ValueRef<'s>
    where
        'a: 's,
    {
        match self.source {
            Source::Slot(data, s) => self.descend(data.observe(s, row)),
            _ => self.at(row),
        }
    }
    /// Decided once for the whole column where its type allows it.
    pub fn kinds(&self, rows: &[usize]) -> Kinds {
        let known = match self.source {
            _ if !self.steps.is_empty() => None,
            Source::Slot(data, s) => data.kinds(s, rows),
            Source::Missing => Some(Kinds::MISSING),
            _ => self.direct().and_then(|c| match c {
                _ if rows.iter().any(|&r| r >= c.len()) => None,
                Column::Struct(_) => Some(Kinds::RECORD),
                Column::Refs(v) => Some(rows.iter().map(|&r| v[r].kind()).collect()),
                _ => c.primitive().then_some(Kinds::SCALAR),
            }),
        };
        known.unwrap_or_else(|| rows.iter().map(|&r| self.observe(r).kind()).collect())
    }
    pub(super) fn vacant(&self) -> bool {
        matches!(self.source, Source::Missing)
    }
    /// A record on every row, whatever its fields hold.
    pub fn scoped(&self) -> bool {
        self.steps.is_empty()
            && match self.source {
                Source::Slot(data, s) => data.scoped(s),
                source => matches!(source, Source::Column(Column::Struct(_), Selection::All)),
            }
    }
    pub fn records(&self, rows: &[usize]) -> bool {
        self.scoped() || self.kinds(rows) == Kinds::RECORD
    }
    /// The rows which hold a record without a null field.
    pub(super) fn dense<'r>(&self, mut rows: Cow<'r, [usize]>) -> Cow<'r, [usize]> {
        if let (Source::Column(Column::Struct(c), selection), []) = (self.source, &*self.steps)
            && self.kinds(&rows) == Kinds::RECORD
        {
            for (_, field) in &c.fields {
                let field = Self::from(Source::Column(*field, selection));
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
        match self.source {
            Source::Column(c, Selection::All) if self.steps.is_empty() => Some(c),
            Source::Output(out) if self.steps.is_empty() => Some(out.column()),
            _ => None,
        }
    }
    pub(super) fn patches(&self) -> Option<(Column<'s>, Fields<'s>)>
    where
        'a: 's,
    {
        match self.source {
            _ if !self.steps.is_empty() => None,
            Source::Missing => Some((Column::Refs(&[]), vec![])),
            Source::Slot(data, s) => data.patches(s),
            _ => Some((self.direct()?, vec![])),
        }
    }
    pub fn column(&self) -> Option<Column<'_>> {
        match &self.source {
            Source::Column(c, Selection::Indices(rows)) if self.steps.is_empty() => {
                Some(Column::Dictionary(rows, c))
            }
            _ => self.direct(),
        }
    }
    pub fn input(&self) -> Option<Column<'a>> {
        match self.source {
            Source::Column(c, Selection::All) if self.steps.is_empty() => Some(c),
            _ => None,
        }
    }
    pub fn entries(&self) -> Option<Column<'a>> {
        match self.source {
            Source::Column(Column::Dictionary(_, entries), _) if self.steps.is_empty() => {
                Some(*entries)
            }
            Source::Column(c, Selection::Indices(_)) if self.steps.is_empty() => Some(c),
            _ => None,
        }
    }
    pub fn entry(&self, row: usize) -> Option<usize> {
        let Source::Column(c, rows) = self.source else {
            return None;
        };
        let i = rows.index(row)?;
        match c {
            Column::Dictionary(ids, _) => ids.get(i).copied(),
            _ => Some(i),
        }
    }
    pub fn stored(&self) -> bool {
        matches!(self.source, Source::Slot(..))
    }
    /// Lists whose items lie end to end, one per row.
    pub fn lists(&self) -> Option<(&'s [usize], Lent<'s, 'a>)>
    where
        'a: 's,
    {
        match self.source {
            Source::Output(out) if self.steps.is_empty() => {
                out.grouped().map(|(o, items)| (o, Lent::Computed(items)))
            }
            _ => self.input()?.lists(),
        }
    }
}
