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

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("unknown engine version {0}, expected 1 or 2")]
pub struct UnknownVersion(pub u32);

impl TryFrom<u32> for Version {
    type Error = UnknownVersion;

    fn try_from(version: u32) -> Result<Self, UnknownVersion> {
        match version {
            1 => Ok(Self::V1),
            2 => Ok(Self::V2),
            other => Err(UnknownVersion(other)),
        }
    }
}

use crate::loader::DynamicLoader;
use crate::model::{Expression, ExpressionNodeContent};
use crate::nodes::function::v2::quickjs::Bytecode;
use crate::{EvaluationError, EvaluationOptions, Variable};
use plan::{Courses, Demand, Walk};
use program::{
    Assign, Assignment, Bindings, Block, BlockId, Body, Case, Child, Code, Condition, Each, Edge,
    EntityList, Expr, Field, Graph, Handed, HandedOrigin, HandedRecord, Host, Input, Join,
    JoinField, Link, Lookup, Member, Mode, Node, NodeId, Op, Patch, Policy, Publish, Read,
    Reference, Required, Schema, Script, Sharing, Switch, Target,
};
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
