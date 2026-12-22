use super::{Column, Output, Selection, Slot, Step, Storage, ValueRef, View};
use smallvec::SmallVec;
use std::cell::Cell;

#[derive(Clone, Default, Debug)]
pub struct Reader<'s, 'a> {
    source: Source<'s, 'a>,
    steps: SmallVec<[(&'s Step, Cell<usize>); 2]>,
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
                match c.field(key) {
                    Some(field) => self.source = Source::Column(field, rows),
                    None => self.steps.push((step, Cell::default())),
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
    pub fn record(&self, row: usize) -> bool {
        match self.source {
            Source::Slot(data, s) if self.steps.is_empty() && data.record_scope(s) => true,
            _ => self.observe(row).is_record(),
        }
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
    pub fn grouped(&self) -> Option<(&'s [usize], &'s std::rc::Rc<Output<'a>>)>
    where
        'a: 's,
    {
        match self.source {
            Source::Output(out) if self.steps.is_empty() => out.grouped(),
            _ => self.input()?.groups(),
        }
    }
}
