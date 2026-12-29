//! Compile once. A Bound borrows the same code for every input layout.
mod builtins;
mod compiler;
mod kernels;
mod runtime;

pub use crate::context::{EvaluationContext, RuntimeOptions};
pub use compiler::{DecimalRange, ExpressionStep, Facts, Leak, Literal, Names, Program, Test};
pub use runtime::{Bound, Projection, Records, RunStats, Runner};
pub use zen_types::view::{
    rows, Address, Buffer, Column, Columns, Key, Kinds, Lent, Lists, Native, Output, Patched, Path,
    Reader, Scan, Selection, Series, Slot, Slots, Step, Storage, TimeUnit, ValueRef, View, Zone,
};
