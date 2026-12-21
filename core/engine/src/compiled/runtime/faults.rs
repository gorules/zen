//! One set of failures per row domain. The count is maintained where a
//! failure is committed or suppressed. Successful issues need no search,
//! even when earlier stages have removed rows from the same register file.
use super::{scratch, Census, Failure};
use std::cell::{Cell, OnceCell};

// One scratch mask per lookup selection. Positions are always caller
// coordinates, even for a gathered or split Lane submission. A consumer
// clears only the rows of the just-completed trial before the next issue.
#[derive(Default)]
pub(super) struct Rejections {
    words: OnceCell<Vec<Cell<u64>>>,
    count: Cell<usize>,
}

impl Rejections {
    fn reject(&self, row: usize, rows: usize) {
        let words = self.words.get_or_init(|| {
            let words = rows.div_ceil(64);
            Census::domain("table rejection words", words, size_of::<u64>());
            vec![Cell::new(0); words]
        });
        let word = &words[row / 64];
        let bit = 1 << (row % 64);
        if word.get() & bit == 0 {
            word.set(word.get() | bit);
            self.count.set(self.count.get() + 1);
            Census::domain("table rejection", 1, 0);
        }
    }

    pub(super) fn any(&self) -> bool {
        self.count.get() != 0
    }

    fn bit(&self, row: usize) -> Option<(&Cell<u64>, u64)> {
        let word = &self.words.get()?[row / 64];
        let bit = 1 << (row % 64);
        (word.get() & bit != 0).then_some((word, bit))
    }

    pub(super) fn take(&self, row: usize) -> bool {
        let Some((word, bit)) = self.bit(row) else {
            return false;
        };
        word.set(word.get() & !bit);
        self.count.set(self.count.get() - 1);
        true
    }
}

// The policy is borrowed for the duration of one expression issue.
// Enhanced ordered tests can inspect skipped rows in the same vector as
// the reached rows. Only the latter can publish a user-visible fault.
pub(super) enum Capture<'s> {
    Commit,
    Ignore,
    // A suppressed first-hit fault continues at the next predicate.
    Resume(&'s dyn Fn(usize, usize)),
    Reject(&'s Rejections),
    Reached(&'s Rejections, &'s [bool]),
}

impl Capture<'static> {
    pub(super) fn suppression(suppress: bool) -> &'static Self {
        if suppress {
            &Self::Ignore
        } else {
            &Self::Commit
        }
    }
}

impl Capture<'_> {
    pub(super) fn record(&self, faults: &mut Faults, row: usize, fault: impl FnOnce() -> Failure) {
        match self {
            Self::Ignore => {}
            Self::Resume(resume) => resume(row, fault().stage),
            Self::Reject(mask) => mask.reject(row, faults.len()),
            Self::Reached(mask, reached) if !reached[row] => mask.reject(row, faults.len()),
            _ => faults.record(row, fault),
        }
    }

    pub(super) fn count(&self, faults: &Faults) -> usize {
        match self {
            Self::Commit => faults.count(),
            Self::Ignore | Self::Resume(_) => 0,
            Self::Reject(mask) => mask.count.get(),
            Self::Reached(mask, _) => faults.count() + mask.count.get(),
        }
    }

    pub(super) fn failed(&self, faults: &Faults, row: usize) -> bool {
        match self {
            Self::Ignore | Self::Resume(_) => false,
            Self::Reject(mask) => mask.bit(row).is_some(),
            Self::Reached(mask, reached) if !reached[row] => mask.bit(row).is_some(),
            _ => faults[row].is_some(),
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Faults {
    // A loaned domain retains its width even before its first fault.
    // A zero-width default is the placeholder left by mem::take.
    rows: usize,
    slots: Vec<Option<Failure>>,
    count: usize,
}

// The VM can recycle capacity from a completed failed issue. Clean
// domains never reserve, initialize, or resize a row buffer.
#[derive(Default)]
pub(super) struct Pool(smallvec::SmallVec<[Vec<Option<Failure>>; 1]>);

impl Pool {
    pub(super) fn acquire(&mut self, rows: usize) -> Faults {
        Census::domain("failure domain", rows, 0);
        Faults {
            rows,
            slots: self.0.pop().unwrap_or_default(),
            count: 0,
        }
    }

    pub(super) fn release(&mut self, mut faults: Faults) {
        debug_assert!(!faults.any());
        if faults.slots.capacity() != 0 {
            faults.slots.clear();
            self.0.push(faults.slots);
        }
    }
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
    pub(super) fn len(&self) -> usize {
        self.rows
    }

    pub(super) fn is_empty(&self) -> bool {
        self.rows == 0
    }

    pub(crate) fn iter(&self) -> impl ExactSizeIterator<Item = &Option<Failure>> {
        (0..self.rows).map(move |row| &self[row])
    }

    pub(super) fn any(&self) -> bool {
        self.count != 0
    }

    pub(super) fn count(&self) -> usize {
        self.count
    }

    pub(super) fn record(&mut self, row: usize, fault: impl FnOnce() -> Failure) {
        if self[row].is_some() {
            return;
        }
        if self.slots.is_empty() {
            scratch::reserve(
                &mut self.slots,
                self.rows,
                "failure storage allocated",
                "failure storage reused",
            );
            self.slots.resize_with(self.rows, || None);
        }
        self.slots[row] = Some(fault());
        self.count += 1;
        Census::domain("failure recorded", 1, 0);
    }

    // Multiple items can have the same parent. Preserve item order on a
    // tie, but a fused writer's earlier source takes precedence.
    pub(super) fn item(
        &mut self,
        row: usize,
        fault: Failure,
        fused: Option<&super::plan::ChoiceDelivery>,
    ) {
        if let Some(first) = self.get_mut(row) {
            if fused.is_some_and(|plan| plan.priority(fault.stage) < plan.priority(first.stage)) {
                *first = fault;
            }
        } else {
            self.record(row, || fault);
        }
    }

    pub(super) fn take(&mut self, row: usize) -> Option<Failure> {
        assert!(row < self.rows);
        let fault = self.slots.get_mut(row)?.take()?;
        self.count -= 1;
        Some(fault)
    }

    // Only allow mutating an existing error (location or child wrapper).
    // Clearing a slot must also retire its contribution to the count.
    pub(super) fn get_mut(&mut self, row: usize) -> Option<&mut Failure> {
        assert!(row < self.rows);
        self.slots.get_mut(row)?.as_mut()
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
        Pool::default().acquire(rows)
    }
}

impl std::ops::Index<usize> for Faults {
    type Output = Option<Failure>;

    fn index(&self, row: usize) -> &Self::Output {
        assert!(row < self.rows);
        self.slots.get(row).unwrap_or(&None)
    }
}

impl IntoIterator for Faults {
    type Item = Option<Failure>;
    type IntoIter =
        std::iter::Chain<std::vec::IntoIter<Self::Item>, std::iter::RepeatN<Self::Item>>;

    fn into_iter(self) -> Self::IntoIter {
        let missing = self.rows - self.slots.len();
        self.slots
            .into_iter()
            .chain(std::iter::repeat_n(None, missing))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiled::runtime::{inspect, inspect::ColumnEvent::Domain, Reason, Site};

    #[test]
    fn rejection_never_builds_an_error_or_activates_the_failure_pool() {
        let mut faults = Faults::empty(65);
        let rejected = Rejections::default();
        let trial = Capture::Reject(&rejected);
        assert!(rejected.words.get().is_none());
        inspect::record_columns();
        for row in [64, 0, 64] {
            trial.record(&mut faults, row, || {
                unreachable!("rejected error converted")
            });
        }
        assert!(rejected.take(0));
        assert!(!rejected.take(0));
        assert!(rejected.take(64));
        assert!(!rejected.any());
        assert!(faults.slots.is_empty());
        assert_eq!(faults.slots.capacity(), 0);
        assert_eq!(
            inspect::columns(),
            [
                Domain("table rejection words", 2),
                Domain("table rejection", 1),
                Domain("table rejection", 1),
            ]
        );
    }

    #[test]
    fn clear_domains_have_logical_coordinates_without_storage() {
        let mut pool = Pool::default();
        for rows in [0, 1, 1024] {
            inspect::record_columns();
            let mut faults = pool.acquire(rows);
            assert_eq!(faults.len(), rows);
            assert_eq!(faults.is_empty(), rows == 0);
            assert_eq!(faults.iter().len(), rows);
            assert!(faults.iter().all(Option::is_none));
            if rows > 0 {
                assert!(faults[rows - 1].is_none());
                assert!(faults.take(0).is_none());
                assert!(faults.get_mut(0).is_none());
            }
            faults.visit(|_| unreachable!());
            faults.wrap(Some(Site(2)));
            faults.transfer(|_, _| unreachable!());
            assert_eq!(faults.slots.capacity(), 0);
            let borrowed = std::mem::take(&mut faults);
            assert!(faults.is_empty());
            assert_eq!(borrowed.into_iter().filter(Option::is_none).count(), rows);
            assert_eq!(inspect::columns(), [Domain("failure domain", rows)]);
        }
    }

    #[test]
    fn fault_storage_activates_once_and_reuses_capacity_only_on_failure() {
        let mut pool = Pool::default();
        let error = |stage, index| Failure::new(stage, Reason::Host(index));
        inspect::record_columns();
        let mut first = pool.acquire(4);
        first.record(3, || error(5, 1));
        first.record(3, || unreachable!("preserve the first failure"));
        let fused = Some(&super::super::plan::ChoiceDelivery::Rows);
        first.item(3, error(2, 2), None);
        first.item(3, error(3, 3), fused);
        first.item(3, error(3, 4), fused);
        assert_eq!(first.count(), 1);
        assert!(matches!(first[3].as_ref().unwrap().reason, Reason::Host(3)));
        first.record(1, || error(0, 5));
        assert!(first.take(1).is_some());
        assert!(first.take(1).is_none());
        first.record(1, || error(0, 6));
        first.get_mut(1).unwrap().site = Some(Site(7));
        first.wrap(Some(Site(9)));
        let mut rows = Vec::new();
        first.transfer(|row, fault| {
            rows.push(row);
            assert_eq!(fault.site, Some(Site(9)));
            if row == 1 {
                let child = fault.child.unwrap();
                assert_eq!(child.site, Some(Site(7)));
                assert!(matches!(child.reason, Reason::Host(6)));
            }
        });
        assert_eq!(rows, [1, 3]);
        assert!(!first.any());
        let storage = first.slots.as_ptr();
        pool.release(first);
        let log = inspect::columns();
        let count = |event| log.iter().filter(|e| **e == event).count();
        assert_eq!(count(Domain("failure storage allocated", 4)), 1);
        assert_eq!(count(Domain("failure recorded", 1)), 3);
        assert_eq!(count(Domain("failure transfer rows", 4)), 1);

        // A larger successful issue must neither grow nor lose the spare.
        inspect::record_columns();
        let success = pool.acquire(1024);
        assert!(success.slots.is_empty());
        assert!(success[1023].is_none());
        pool.release(success);
        let mut next = pool.acquire(2);
        next.record(0, || error(0, 7));
        assert_eq!(next.slots.as_ptr(), storage);
        assert_eq!(
            next.into_iter()
                .map(|failure| failure.is_some())
                .collect::<Vec<_>>(),
            [true, false]
        );
        assert_eq!(
            inspect::columns(),
            [
                Domain("failure domain", 1024),
                Domain("failure domain", 2),
                Domain("failure storage reused", 2),
                Domain("failure recorded", 1),
            ]
        );
    }
}
