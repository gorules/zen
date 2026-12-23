use super::*;
use crate::lane::compiler::Lookup;
use crate::lane::{Slots, Step};
use smallvec::SmallVec;
use std::rc::Rc;

/// A value and the fields written over it, in the order of their first write.
/// With such fields it is a record, whatever it was before.
/// Without a base it is the input at the same slot. Values are never changed
/// in place, so another holder of the base cannot see a write.
#[derive(Default)]
struct Layer<'a> {
    base: Option<Cell<'a>>,
    fields: Vec<(Slot, Self)>,
}
impl<'a> Layer<'a> {
    fn new(value: Cell<'a>) -> Self {
        Self {
            base: Some(value),
            fields: Vec::new(),
        }
    }
    fn child(&mut self, slots: &Slots, s: Slot) -> &mut Self {
        let known = self.fields.iter().position(|(k, _)| *k == s);
        let at = known.unwrap_or_else(|| {
            let base = self.base.as_ref().map(|v| v.project(&slots[s].step));
            let fields = Vec::new();
            self.fields.push((s, Self { base, fields }));
            self.fields.len() - 1
        });
        &mut self.fields[at].1
    }
    /// The layer of a written slot, or the value around it projected. With
    /// neither, the slot still reads the input.
    fn find(&mut self, slots: &Slots, s: Slot) -> std::result::Result<&mut Self, Option<Cell<'a>>> {
        let path = &slots[s];
        if matches!(path.step, Step::Scope) {
            return Ok(self);
        }
        let around = self.find(slots, path.parent);
        let around = around.map_err(|v| v.map(|v| v.project(&path.step)))?;
        match around.fields.iter().position(|(k, _)| *k == s) {
            Some(at) => Ok(&mut around.fields[at].1),
            None if !around.fields.is_empty() && matches!(path.step, Step::Index(_)) => {
                Err(Some(Cell::Missing))
            }
            None => Err(around.base.as_ref().map(|v| v.project(&path.step))),
        }
    }
    fn whole(&mut self, b: &Bound<'_, 'a>, row: usize, slot: Slot) -> Cell<'a> {
        let base = self.base.clone().unwrap_or_else(|| b.direct(slot, row));
        if self.fields.is_empty() {
            return base;
        }
        let mut record = base.materialize().as_object().unwrap_or_default();
        let map = Rc::make_mut(&mut record).get_mut();
        for (s, mut field) in self.fields.drain(..) {
            if let Step::Field(k) = &b.program.slots()[s].step {
                map.insert(k.as_str().into(), field.whole(b, row, s).materialize());
            }
        }
        let value = Cell::Owned(Variable::Object(record));
        self.base = Some(value.clone());
        value
    }
    /// The layer of a slot that gets a field. A scalar gives way to a record,
    /// unless it is `fixed`.
    fn open(&mut self, slots: &Slots, s: Slot, fixed: bool) -> Option<&mut Self> {
        if matches!(slots[s].step, Step::Scope) {
            return Some(self);
        }
        let around = self.open(slots, slots[s].parent, fixed)?;
        let layer = around.child(slots, s);
        let scalar = |v: &Cell| !v.is_record() && !matches!(v, Cell::Missing);
        let stays = fixed && layer.fields.is_empty() && layer.base.as_ref().is_some_and(scalar);
        (!stays).then_some(layer)
    }
    fn write(&mut self, slots: &Slots, s: Slot, value: Cell<'a>, fixed: bool) {
        if let Some(around) = self.open(slots, slots[s].parent, fixed) {
            *around.child(slots, s) = Self::new(value)
        }
    }
}

#[derive(Default)]
pub(super) struct Row<'a> {
    pub index: usize,
    environment: Layer<'a>,
    results: SmallVec<[Option<Layer<'a>>; 1]>,
    items: SmallVec<[(Slot, Cell<'a>, usize); 2]>,
    /// What closures read from the input, which never changes.
    outer: SmallVec<[(Slot, Cell<'a>); 2]>,
    captured: SmallVec<[(Cell<'a>, Variable); 2]>,
}

impl<'a> Row<'a> {
    #[inline]
    pub fn reset(&mut self, i: usize) {
        self.index = i;
        self.environment.base = None;
        self.environment.fields.clear();
        self.results.clear();
        self.items.clear();
        self.outer.clear();
        self.captured.clear();
    }
    pub fn push_item(&mut self, s: Slot, item: Cell<'a>) {
        self.items.push((s, item, self.captured.len()))
    }
    pub fn pop_item(&mut self) {
        if let Some((_, _, mark)) = self.items.pop() {
            self.captured.truncate(mark)
        }
    }

    #[inline]
    pub fn read(&mut self, b: &Bound<'_, 'a>, slot: Slot, mode: Lookup) -> Result<Cell<'a>> {
        if let Some((scope, item, _)) = self.items.last() {
            let path = &b.program.slots()[slot];
            if slot == *scope {
                return Ok(item.clone());
            }
            if path.parent == *scope {
                return Ok(item.project(&path.step));
            }
        }
        b.check(slot, mode, self.index)?;
        if !self.items.is_empty() {
            let slots = b.program.slots();
            let mut p = slot;
            while !matches!(slots[p].step, Step::Scope) {
                p = slots[p].parent
            }
            if let Some((_, item, _)) = self.items.iter().rev().find(|(s, _, _)| *s == p) {
                return Ok(Self::descend(slots, p, slot, item.clone()));
            }
        }
        if b.program.writes() && mode != Lookup::Original {
            match self.environment.find(b.program.slots(), slot) {
                Ok(layer) => return Ok(layer.whole(b, self.index, slot)),
                Err(Some(value)) => return Ok(value),
                Err(None) => {}
            }
        }
        if self.items.is_empty() {
            return Ok(b.direct(slot, self.index));
        }
        let known = self.outer.iter().find(|(s, _)| *s == slot);
        Ok(known.map(|(_, v)| v.clone()).unwrap_or_else(|| {
            let value = b.direct(slot, self.index);
            self.outer.push((slot, value.clone()));
            value
        }))
    }
    fn descend(slots: &Slots, ancestor: Slot, s: Slot, item: Cell<'a>) -> Cell<'a> {
        if s == ancestor {
            return item;
        }
        let path = &slots[s];
        Self::descend(slots, ancestor, path.parent, item).project(&path.step)
    }

    /// Repeated references in an escaping container must refer to one
    /// object, even when the input came from immutable JSON or columns.
    pub fn capture(&mut self, value: &Cell<'a>) -> Variable {
        if !matches!(
            value,
            Cell::Record(..) | Cell::Json(_) | Cell::List(..) | Cell::Items(..)
        ) {
            return value.materialize();
        }
        if let Some((_, v)) = self.captured.iter().find(|(key, _)| key.same_source(value)) {
            return v.clone();
        }
        let v = value.materialize();
        self.captured.push((value.clone(), v.clone()));
        v
    }

    pub fn begin(&mut self, materialize: bool) {
        let result = materialize.then(|| Layer::new(Cell::EmptyRecord));
        self.results.push(result)
    }
    pub fn end(&mut self, b: &Bound<'_, 'a>) -> Cell<'a> {
        let result = self.results.pop().flatten();
        result.map_or(Cell::Missing, |mut v| v.whole(b, self.index, Slot::ROOT))
    }

    pub fn store(&mut self, b: &Bound<'_, 'a>, s: Slot, mut value: Cell<'a>) -> Result<()> {
        if !b.record(self.index) {
            return Err(Kernel::error(
                "AssignedObjectStep",
                "Failed to mutate existing env",
            ));
        }
        let slots = b.program.slots();
        if matches!(self.results.last(), Some(Some(_))) {
            value = self.capture(&value).into()
        }
        if let Some(Some(result)) = self.results.last_mut() {
            result.write(slots, s, value.clone(), true)
        }
        self.environment.write(slots, s, value, false);
        Ok(())
    }
}
