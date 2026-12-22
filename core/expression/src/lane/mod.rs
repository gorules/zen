//! Compile once. A Bound borrows the same code for every input layout.
mod builtins;
mod compiler;
mod kernels;
mod runtime;

pub use crate::functions::arguments::{EvaluationContext, RuntimeOptions};
pub use compiler::{Access, DecimalRange, Dependency, ExpressionStep, Program};
pub use runtime::{Bound, ExecutionPath, Projection, Records, RunStats, Runner};
pub use zen_types::view::*;
