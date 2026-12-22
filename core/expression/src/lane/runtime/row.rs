use super::*;
use crate::lane::compiler::Lookup;
use crate::lane::{Slots, Step};
use smallvec::SmallVec;

#[derive(Default)]
struct Entry<'a> {
    cached: Option<Cell<'a>>,
    local: Option<Cell<'a>>,
    patched: bool,
}
#[derive(Default)]
pub(super) struct Row<'a> {
    pub index: usize,
    entries: Vec<Entry<'a>>,
    objects: SmallVec<[Option<Variable>; 1]>,
    items: SmallVec<[(Slot, Cell<'a>, usize); 2]>,
    original: Option<Cell<'a>>,
    captured: SmallVec<[(Cell<'a>, Variable); 2]>,
}

impl<'a> Row<'a> {
    #[inline]
    pub fn reset(&mut self, b: &Bound<'_, 'a>, i: usize) {
        self.index = i;
        self.entries.clear();
        if b.program.ordered || b.program.locals {
            self.entries
                .resize_with(b.program.slots().len(), Entry::default);
        }
        self.objects.clear();
        self.items.clear();
        self.captured.clear();
        self.original = if b.program.mutable_aliases {
            Some(b.direct(b.root, i).unwrap_or_default().materialize().into())
        } else {
            None
        };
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
        if !b.program.ordered && !b.program.locals && self.items.is_empty() {
            if let Some(v) = b.load(slot, mode, self.index) {
                return v;
            }
        } else if let Some((scope, item, _)) = self.items.last() {
            let path = &b.program.slots()[slot];
            if slot == *scope {
                return Ok(item.clone());
            }
            if path.parent == *scope {
                return Ok(item.project(&path.step));
            }
        }
        if mode == Lookup::Identifier && b.in_input(slot) && !b.record(self.index) {
            let root = b.direct(b.root, self.index).unwrap_or_default();
            if !root.is_null() {
                return Err(Kernel::unsupported("FetchEnv"));
            }
        }
        let mut p = slot;
        let slots = b.program.slots();
        if !self.items.is_empty() {
            while !matches!(slots[p].step, Step::Scope) {
                p = slots[p].parent
            }
            if let Some((_, item, _)) = self.items.iter().rev().find(|(s, _, _)| *s == p) {
                return Ok(Self::descend(slots, p, slot, item.clone()));
            }
        }
        if self.entries.is_empty() {
            self.entries.resize_with(slots.len(), Entry::default)
        }
        Ok(self.resolve(b, slot, mode == Lookup::Original, true))
    }
    fn descend(slots: &Slots, ancestor: Slot, s: Slot, item: Cell<'a>) -> Cell<'a> {
        if s == ancestor {
            return item;
        }
        let path = &slots[s];
        Self::descend(slots, ancestor, path.parent, item).project(&path.step)
    }
    // Descending through a patched parent must use its unpatched base.
    // Only an explicit request for the complete parent constructs the overlay.
    fn resolve(&mut self, b: &Bound<'_, 'a>, s: Slot, original: bool, whole: bool) -> Cell<'a> {
        let slots = b.program.slots();
        let entry = &self.entries[s.index()];
        let path = &slots[s];
        let local = if original { None } else { entry.local.clone() };
        let mut v = if let Some(v) = local {
            v
        } else if s == b.root && self.original.is_some() {
            self.original.clone().unwrap()
        } else if !original && entry.cached.is_some() {
            entry.cached.clone().unwrap()
        } else {
            let direct =
                if self.original.is_none() && (original || !self.entries[b.root.index()].patched) {
                    b.direct(s, self.index)
                } else {
                    None
                };
            let v = if let Some(v) = direct {
                v
            } else if s == b.root {
                b.direct(s, self.index).unwrap_or_default()
            } else if matches!(path.step, Step::Scope) {
                Cell::Missing
            } else {
                self.resolve(b, path.parent, original, false)
                    .project(&path.step)
            };
            if !original && !b.program.mutable_aliases {
                self.entries[s.index()].cached = Some(v.clone())
            }
            v
        };
        if !original && whole && self.entries[s.index()].patched {
            let obj = if v.is_record() {
                v.materialize().depth_clone(1)
            } else {
                Variable::empty_object()
            };
            for &child in slots.children(s) {
                let path = &slots[child];
                let e = &self.entries[child.index()];
                if e.local.is_none() && !e.patched {
                    continue;
                }
                if let Step::Field(k) = &path.step {
                    obj.as_object().unwrap().borrow_mut().insert(
                        k.as_str().into(),
                        self.resolve(b, child, false, true).materialize(),
                    );
                }
            }
            v = obj.into();
        }
        v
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
        self.objects.push(materialize.then(Variable::empty_object))
    }
    pub fn end(&mut self) -> Cell<'a> {
        self.objects
            .pop()
            .flatten()
            .map(Cell::from)
            .unwrap_or_default()
    }

    pub fn store(&mut self, b: &Bound<'_, 'a>, s: Slot, value: Cell<'a>) -> Result<()> {
        if !b.record(self.index) {
            return Err(Kernel::error(
                "AssignedObjectStep",
                "Failed to mutate existing env",
            ));
        }
        let slots = b.program.slots();
        let mut p = s;
        let mut keys = SmallVec::<[&super::super::Key; 4]>::new();
        if matches!(self.objects.last(), Some(Some(_))) {
            while let Step::Field(key) = &slots[p].step {
                keys.push(key);
                if slots[p].parent == Slot::ROOT {
                    break;
                }
                p = slots[p].parent;
            }
        }
        let mut target = s;
        let mut local = value.clone();
        // V1 detaches the environment first. An overlapping write into the
        // assigned result can then mutate an object reachable by another alias.
        if b.program.mutable_aliases && s != p {
            let prior = self.resolve(b, p, false, true);
            let copy = if prior.is_record() {
                prior.materialize().depth_clone(1)
            } else {
                Variable::empty_object()
            };
            Self::insert(
                &copy,
                &keys[..keys.len() - 1],
                value.materialize(),
                true,
                true,
            );
            local = copy.into();
            target = p;
        }
        if let Some(Some(obj)) = self.objects.last().cloned() {
            let assigned = |s: Slot| self.entries[s.index()].local.is_some();
            let detach = !b.program.mutable_aliases && slots.ancestors(s).any(assigned);
            Self::insert(&obj, &keys, self.capture(&value), detach, false);
        }
        for slot in slots.descendants(target) {
            self.entries[slot.index()] = Entry::default()
        }
        self.entries[target.index()] = Entry {
            local: Some(local),
            ..Entry::default()
        };
        for parent in slots.ancestors(target) {
            let entry = &mut self.entries[parent.index()];
            entry.patched = true;
            entry.cached = None;
        }
        Ok(())
    }
    fn insert(
        obj: &Variable,
        keys: &[&super::super::Key],
        value: Variable,
        detach: bool,
        replace: bool,
    ) {
        let mut head = obj.clone();
        for &k in keys[1..].iter().rev() {
            let Some(map) = head.as_object() else { return };
            let mut map = map.borrow_mut();
            let next = match map.get_str(k) {
                Some(v) if detach && v.is_object() => v.depth_clone(1),
                Some(v) if !replace => v.clone(),
                _ => Variable::empty_object(),
            };
            map.insert_str(k, next.clone());
            head = next;
        }
        if let Some(map) = head.as_object() {
            map.borrow_mut().insert_str(keys[0], value);
        }
    }
}
