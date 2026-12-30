mod aliases;
mod dispatch;
mod graph;
mod javascript;
mod link;
mod names;
mod policy;
mod schema;
pub(super) use schema::Validation;

use super::{
    cache, lane, Arc, Assign, Assignment, Bindings, Block, BlockId, Body, Bytecode, Cache, Case,
    Cell, Child, Code, Column, Condition, DynamicLoader, Each, Edge, EntityList, EvaluationError,
    Expr, ExprId, ExpressionKind, Failure, Field, Graph, Handed, HandedOrigin, HandedRecord, Host,
    Input, Join, JoinField, Link, Lookup, Member, Mode, Name, Node, NodeId, Op, Output, Patch,
    Policy, Program, Publish, Read, Reference, Required, Schema, Script, Sharing, Slot, Slots,
    Step, Storage, Switch, Target, Used, View,
};
use crate::model::{
    DecisionContent, DecisionEdge, DecisionNode, DecisionNodeKind, DecisionTableHitPolicy,
    DecisionTableInputField, FunctionNodeContent, GraphContent, SwitchStatement,
    SwitchStatementHitPolicy, TransformExecutionMode,
};
use ahash::HashMap;
pub(super) use dispatch::{Address, Classes, Dispatch, Hits, Subject};

/// What the names of an expression mean: the input, the local `$`, and the
/// graph with the number of nodes before it.
type Place = (Slot, Option<Slot>, Option<(Slot, usize)>);

#[derive(Default)]
struct Compiler {
    validators: crate::nodes::validator_cache::ValidatorCache,
    code: Vec<Arc<Code>>,
    ids: HashMap<(Name, ExpressionKind, Place), ExprId>,
    sites: usize,
    steps: bool,
    effects: usize,
    slots: Slots,
    scripts: HashMap<(Name, Name, bool), Script>,
    js_compiler: Option<rquickjs::Context>,
    shared_state: bool,
    nodes: usize,
    /// A record is written which has another name as well.
    aliased: bool,
    /// Code which is not known here, a custom node or a decision that is only
    /// found at run time, gets the records.
    lent: bool,
    /// Several ends are written into the records of the first one.
    ends: bool,
}
impl Compiler {
    fn new(references: bool) -> Self {
        let mut compiler = Self::default();
        compiler.slots.references = references;
        compiler
    }
    /// Whether the slots have to hold their records by reference.
    fn aliased(&self) -> bool {
        let handed = || self.code.iter().any(|e| !e.leaks().is_empty());
        let edits = || self.scripts.values().any(|s| s.edits);
        self.aliased
            || self.lent
            || (self.ends || edits()) && handed()
            || self.code.iter().any(|e| e.stores())
    }
}

#[derive(Clone, Copy)]
struct Scope<'g> {
    input: Slot,
    record: Option<Slot>,
    dollar: Option<Slot>,
    nodes: Option<Published<'g>>,
}

#[derive(Clone, Copy)]
struct Published<'g> {
    slot: Slot,
    nodes: &'g [Node],
    edges: &'g [Edge],
    occurrences: &'g HashMap<Name, usize>,
    nested_input: Option<Slot>,
    items: bool,
    /// Read each field where it was written, not through later versions.
    fields: bool,
}

impl Scope<'_> {
    fn new(input: Slot) -> Self {
        Self {
            input,
            record: Some(input),
            dollar: None,
            nodes: None,
        }
    }
}
