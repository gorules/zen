//! One set of failures per row domain. The count is maintained where a
//! failure is committed or suppressed. Successful issues need no search,
//! even when earlier stages have removed rows from the same register file.
use super::{scratch, Census, Failure};

#[derive(Debug, Default)]
pub(crate) struct Faults {
    slots: Vec<Option<Failure>>,
    count: usize,
}

impl Failure {
    pub(super) fn wrapped(self, site: Option<super::Site>) -> Self {
        Self {
            site,
            stage: 0,
            reason: self.reason.clone(),
            child: Some(std::rc::Rc::new(self)),
        }
    }
}

impl Faults {
    pub(super) fn any(&self) -> bool {
        self.count != 0
    }

    pub(super) fn count(&self) -> usize {
        self.count
    }

    pub(super) fn record(&mut self, row: usize, fault: impl FnOnce() -> Failure) {
        if self.slots[row].is_none() {
            self.slots[row] = Some(fault());
            self.count += 1;
        }
    }

    // Multiple items can have the same parent. Preserve item order on a
    // tie, but a fused writer's earlier source takes precedence.
    pub(super) fn item(&mut self, row: usize, fault: Failure, fused: bool) {
        if let Some(first) = &mut self.slots[row] {
            if fused && fault.stage < first.stage {
                *first = fault;
            }
        } else {
            self.record(row, || fault);
        }
    }

    pub(super) fn take(&mut self, row: usize) -> Option<Failure> {
        let fault = self.slots[row].take()?;
        self.count -= 1;
        Some(fault)
    }

    // Only allow mutating an existing error (location or child wrapper).
    // Clearing a slot must also retire its contribution to the count.
    pub(super) fn get_mut(&mut self, row: usize) -> Option<&mut Failure> {
        self.slots[row].as_mut()
    }

    pub(super) fn visit(&mut self, mut visit: impl FnMut(&mut Failure)) {
        if self.any() {
            Census::domain("failure location rows", self.len(), 0);
            for fault in self.slots.iter_mut().flatten() {
                visit(fault);
            }
        }
    }

    pub(super) fn wrap(&mut self, site: Option<super::Site>) {
        if self.any() {
            Census::domain("child failure rows", self.len(), 0);
            for slot in &mut self.slots {
                if let Some(child) = slot.take() {
                    *slot = Some(child.wrapped(site));
                }
            }
        }
    }

    pub(super) fn transfer(&mut self, mut put: impl FnMut(usize, Failure)) {
        if self.any() {
            Census::domain("failure transfer rows", self.len(), 0);
            for (row, slot) in self.slots.iter_mut().enumerate() {
                if let Some(fault) = slot.take() {
                    put(row, fault);
                }
            }
            self.count = 0;
        }
    }

    #[cfg(test)]
    pub(super) fn empty(rows: usize) -> Self {
        Self {
            slots: vec![None; rows],
            count: 0,
        }
    }
}

impl std::ops::Deref for Faults {
    type Target = [Option<Failure>];

    fn deref(&self) -> &Self::Target {
        &self.slots
    }
}

impl IntoIterator for Faults {
    type Item = Option<Failure>;
    type IntoIter = std::vec::IntoIter<Self::Item>;

    fn into_iter(self) -> Self::IntoIter {
        self.slots.into_iter()
    }
}

impl scratch::Rows<Option<Failure>> {
    pub(super) fn acquire(&mut self, rows: usize) -> Faults {
        Faults {
            slots: self.take(rows),
            count: 0,
        }
    }

    pub(super) fn release(&mut self, faults: Faults) {
        debug_assert!(!faults.any());
        self.keep_clean(faults.slots);
    }
}
