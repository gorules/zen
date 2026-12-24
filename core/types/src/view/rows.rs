//! Reading values one row at a time. This builds a value for every cell, so
//! code over whole columns has to ask for it by name.
use super::{Column, Output, Reader, Slot, Storage, ValueRef, View};

pub trait ByRow<'a> {
    fn at(&self, row: usize) -> ValueRef<'a>;
}
impl<'a> ByRow<'a> for Column<'a> {
    #[inline]
    fn at(&self, row: usize) -> ValueRef<'a> {
        Self::at(*self, row)
    }
}
impl<'a> ByRow<'a> for View<'_, 'a> {
    #[inline]
    fn at(&self, row: usize) -> ValueRef<'a> {
        Self::at(*self, row)
    }
}
impl<'a> ByRow<'a> for Reader<'_, 'a> {
    #[inline]
    fn at(&self, row: usize) -> ValueRef<'a> {
        Self::at(self, row)
    }
}
impl<'a> ByRow<'a> for Output<'a> {
    #[inline]
    fn at(&self, row: usize) -> ValueRef<'a> {
        Self::at(self, row)
    }
}

/// Borrows what a storage computed.
pub trait Observe<'s> {
    fn observe(&self, row: usize) -> ValueRef<'s>;
}
impl<'s, 'a: 's> Observe<'s> for Reader<'s, 'a> {
    #[inline]
    fn observe(&self, row: usize) -> ValueRef<'s> {
        Self::observe(self, row)
    }
}

pub trait BySlot<'a> {
    fn at(&self, slot: Slot, row: usize) -> ValueRef<'a>;
    /// Borrows what the storage computed.
    fn observe(&self, slot: Slot, row: usize) -> ValueRef<'_>;
}
impl<'a> BySlot<'a> for Storage<'a> {
    #[inline]
    fn at(&self, slot: Slot, row: usize) -> ValueRef<'a> {
        Self::at(self, slot, row)
    }
    #[inline]
    fn observe(&self, slot: Slot, row: usize) -> ValueRef<'_> {
        Self::observe(self, slot, row)
    }
}
