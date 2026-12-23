use super::{Column, Entries, Kinds, Slot, Storage, ValueRef};
use crate::symbol::{Symbol, Text};
use std::cell::RefCell;
use typed_arena::Arena;

/// A record on every row, with fields written over another record.
#[derive(Debug)]
pub struct Patched<'a> {
    pub(super) len: usize,
    pub(super) base: Column<'a>,
    pub(super) own: Vec<(Symbol, Column<'a>)>,
}
impl<'a> Patched<'a> {
    pub(super) fn find(&self, key: &str) -> Option<Column<'a>> {
        let i = self.own.binary_search_by(|(k, _)| k.as_str().cmp(key));
        i.ok().map(|i| self.own[i].1)
    }
    pub(super) fn field(&self, key: &str, row: usize) -> ValueRef<'a> {
        match self.find(key) {
            Some(own) => own.at(row),
            None => self.base.at(row).field(key),
        }
    }
    pub(super) fn fields(&'a self, row: usize) -> Entries<'a> {
        let mut fields = self.base.at(row).fields();
        fields.retain(|(k, _)| self.find(k).is_none());
        let own = self.own.iter();
        fields.extend(own.map(|(k, c)| (Text::borrowed(k.as_str()), c.at(row))));
        fields
    }
}

/// A slot, looked up on the rows of the scan or on every item of a list.
type Source = (*const (), Slot, bool);
/// The columns behind computed values on some rows, looked up once for many
/// reads. Later writes need a new one.
pub struct Scan<'s> {
    rows: &'s [usize],
    lists: Arena<Column<'s>>,
    records: Arena<Patched<'s>>,
    known: RefCell<Vec<(Source, Column<'s>)>>,
}
impl<'s> Scan<'s> {
    pub fn new(rows: &'s [usize]) -> Self {
        Self {
            rows,
            lists: Default::default(),
            records: Default::default(),
            known: Default::default(),
        }
    }
    /// Reads the same on the rows. What has no columns stays computed.
    pub fn column(&'s self, column: Column<'s>) -> Column<'s> {
        self.find(column, None)
    }
    fn find(&'s self, column: Column<'s>, items: Option<&[usize]>) -> Column<'s> {
        let Column::Computed(data, slot) = column else {
            return column;
        };
        let source = std::ptr::from_ref(data).cast();
        let key = (source, data.origin(slot), items.is_some());
        let known = self.known.borrow().iter().find(|k| k.0 == key).map(|k| k.1);
        known.unwrap_or_else(|| {
            let found = self.resolve(data, slot, items).unwrap_or(column);
            self.known.borrow_mut().push((key, found));
            found
        })
    }
    fn resolve(
        &'s self,
        data: &'s Storage<'s>,
        slot: Slot,
        items: Option<&[usize]>,
    ) -> Option<Column<'s>> {
        if let Some((offsets, items, item)) = data.list(slot) {
            let all: Vec<usize> = (0..items.len()).collect();
            let items = self.find(items.view(item).column(), Some(&all));
            return Some(Column::List(offsets, self.lists.alloc(items)));
        }
        match data.kinds(slot, items.unwrap_or(self.rows))? {
            Kinds::RECORD => {}
            Kinds::MISSING => return Some(Column::Refs(&[])),
            _ => return None,
        }
        let (base, fields) = data.patches(slot)?;
        let own = |(k, c): (Text, _)| (k.as_str().into(), self.find(c, items));
        let mut own: Vec<(Symbol, _)> = fields.into_iter().map(own).collect();
        own.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
        let len = data.len();
        let record = self.records.alloc(Patched { len, base, own });
        Some(Column::Patched(record))
    }
}
