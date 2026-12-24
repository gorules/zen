use super::{Column, Output, Reader, Selection, Slot, Storage, ValueRef, View};
use std::borrow::Cow;
use std::ops::Range;
use std::rc::Rc;

/// The items of all lists of a column, one run in the input, in a computed
/// list or in the storage of a published one.
#[derive(Clone, Copy, Debug)]
pub enum Lent<'s, 'a> {
    Input(&'a Column<'a>),
    Computed(&'s Rc<Output<'a>>),
    Stored(&'s Storage<'a>, Slot),
}
impl<'s, 'a: 's> Lent<'s, 'a> {
    pub fn len(self) -> usize {
        match self {
            Self::Input(items) => items.len(),
            Self::Computed(items) => items.len(),
            Self::Stored(data, _) => data.len(),
        }
    }
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }
    pub fn view(self) -> View<'s, 's> {
        match self {
            Self::Input(items) => (*items).into(),
            Self::Computed(items) => items.column().into(),
            Self::Stored(data, item) => data.view(item),
        }
    }
    pub fn reader(self) -> Reader<'s, 'a> {
        match self {
            Self::Input(items) => View::from(*items).into(),
            Self::Computed(items) => Reader::from(&**items),
            Self::Stored(data, item) => data.reader(item),
        }
    }
}

type Absent<'a> = (usize, ValueRef<'a>);

/// One list per row, never read a row at a time: rows and items are narrowed
/// by their positions, while the items stay where they are.
#[derive(Clone, Debug)]
pub struct Lists<'s, 'a> {
    offsets: &'s [usize],
    items: Lent<'s, 'a>,
    /// The items which count, among all items.
    picks: Selection<'s>,
    /// From the rows of the reader to those of the column.
    rows: [Selection<'s>; 2],
    /// What the other rows of the column hold, in order.
    absent: Cow<'s, [Absent<'a>]>,
}
impl<'s, 'a: 's> Lists<'s, 'a> {
    pub fn new(offsets: &'s [usize], items: Lent<'s, 'a>) -> Self {
        Self {
            offsets,
            items,
            picks: Selection::All,
            rows: [Selection::All; 2],
            absent: Cow::Borrowed(&[]),
        }
    }
    pub(super) fn without(self, absent: Cow<'s, [Absent<'a>]>) -> Self {
        Self { absent, ..self }
    }
    /// Rows outside of a mask hold a value in place of their list.
    pub(super) fn masked(mut self, given: &[bool], value: ValueRef<'a>) -> Self {
        if given.contains(&false) || given.len() + 1 < self.offsets.len() {
            let given = |row: usize| given.get(row) == Some(&true);
            let known = |row: usize| Some((row, self.instead(row)?.clone()));
            let rows = 0..self.offsets.len().saturating_sub(1);
            let absent = rows.filter_map(|row| match given(row) {
                true => known(row),
                false => Some((row, value.clone())),
            });
            self.absent = Cow::Owned(absent.collect())
        }
        self
    }
    pub fn picked(self, picks: &'s [usize]) -> Self {
        let picks = Selection::Indices(picks);
        Self { picks, ..self }
    }
    pub(super) fn of(self, rows: Selection<'s>) -> Self {
        let rows = [self.rows[0], rows];
        Self { rows, ..self }
    }
    pub fn among(self, rows: Selection<'s>) -> Self {
        let rows = [rows, self.rows[1]];
        Self { rows, ..self }
    }
    pub fn items(&self) -> Lent<'s, 'a> {
        self.items
    }
    pub fn picks(&self) -> Selection<'s> {
        self.picks
    }
    /// Append where the items of a row are. False if it has no list here.
    pub fn append(&self, row: usize, out: &mut Vec<usize>) -> bool {
        match (self.range(row), self.picks) {
            (Some(range), Selection::All) => out.extend(range),
            (Some(range), Selection::Indices(picks)) => out.extend_from_slice(&picks[range]),
            (None, _) => return false,
        }
        true
    }
    fn instead(&self, row: usize) -> Option<&ValueRef<'a>> {
        let k = self.absent.binary_search_by_key(&row, |v| v.0).ok()?;
        Some(&self.absent[k].1)
    }
    fn total(&self) -> usize {
        match self.picks {
            Selection::All => self.items.len(),
            Selection::Indices(picks) => picks.len(),
        }
    }
    /// The positions of a row among the picked items. A row without any can
    /// still hold a list as a value of its own.
    pub fn range(&self, row: usize) -> Option<Range<usize>> {
        let row = self.rows[1].index(self.rows[0].index(row)?)?;
        if !self.absent.is_empty() && self.instead(row).is_some() {
            return None;
        }
        let range = *self.offsets.get(row)?..*self.offsets.get(row + 1)?;
        (range.start <= range.end && range.end <= self.total()).then_some(range)
    }
    /// The rows without a list, where the offsets are those of the column.
    pub fn missing(&self) -> impl Iterator<Item = usize> + '_ {
        self.absent.iter().map(|(row, _)| *row)
    }
    /// The offsets of so many rows, if these are all there are, their items
    /// lie end to end and no row holds a list of its own.
    pub fn whole(&self, rows: usize) -> Option<&'s [usize]> {
        let all = self.rows.iter().all(|v| matches!(v, Selection::All));
        let bare = |(row, v): &Absent| {
            v.list_len().is_none() && self.offsets.get(*row) == self.offsets.get(row + 1)
        };
        (all && self.offsets.len() == rows + 1
            && Column::contiguous(self.offsets, self.total())
            && self.absent.iter().all(bare))
        .then_some(self.offsets)
    }
}

impl<'a> Column<'a> {
    pub fn contiguous(offsets: &[usize], len: usize) -> bool {
        offsets.first() == Some(&0)
            && offsets.last() == Some(&len)
            && offsets.windows(2).all(|w| w[0] <= w[1])
    }
    /// None only where rows hold values of their own, never because some of
    /// them have no list.
    pub fn lists(self) -> Option<Lists<'a, 'a>> {
        match self {
            Self::List(offsets, items) => Some(Lists::new(offsets, Lent::Input(items))),
            Self::Groups(offsets, items) => Some(Lists::new(offsets, Lent::Computed(items))),
            Self::Computed(data, slot) => data.lists(slot),
            Self::Nullable(v, valid) => Some(v.lists()?.masked(valid, ValueRef::Null)),
            Self::Present(v, given) => Some(v.lists()?.masked(given, ValueRef::Missing)),
            Self::Overlay(out) => out.item_lists(),
            Self::Any(_) | Self::Json(_) | Self::Refs(_) | Self::Dictionary(..) => None,
            Self::I64(_) | Self::Decimal(_) | Self::Bool(_) | Self::Native(_) => None,
            Self::Text(_) | Self::Utf8(..) | Self::Struct(_) | Self::Patched(_) => None,
        }
    }
}
