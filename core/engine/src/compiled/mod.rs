//! Compiled graph and goal-directed policy execution. Plans own code and
//! addresses. A session owns the scratch and borrows the program and inputs.
mod cache;
mod compiler;
mod intake;
mod output;
mod plan;
mod program;
mod runtime;
mod trace;
mod wire;

pub(crate) use cache::Cache;
pub use program::{ExprId, Program};
pub use runtime::{Diagnostics, Entry, Journal, Session, Submission};
pub use trace::Trace;
pub use zen_expression::lane::{
    Buffer, Column, Columns, Kinds, Native, Series, TimeUnit, ValueRef, View, Zone,
};

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    #[default]
    V1,
    V2,
}

use crate::loader::DynamicLoader;
use crate::model::{Expression, ExpressionNodeContent};
use crate::nodes::function::v2::function::Bytecode;
use crate::{EvaluationError, EvaluationOptions, Variable};
use plan::{Courses, Demand, Walk};
use program::*;
use std::sync::Arc;
use zen_expression::{
    lane::{self, Output, Slot, Slots, Step, Storage},
    ExpressionKind, IsolateError,
};
/// The expressions which have both a key and a value.
trait Used {
    fn used(&self) -> impl Iterator<Item = &Expression>;
}
impl Used for ExpressionNodeContent {
    fn used(&self) -> impl Iterator<Item = &Expression> {
        let filled = |e: &&Expression| !e.key.is_empty() && !e.value.is_empty();
        self.expressions.iter().filter(filled)
    }
}
type Name = Arc<str>;
type Failure = Box<EvaluationError>;
type Cell<'a> = ValueRef<'a>;
