//! Physical programs are closed over executable operands. Site numbers
//! are observation coordinates. Execution never resolves source definitions.
mod bindings;
mod data;
mod domain;
mod effects;
mod execute;
mod flow;
mod identity;
#[cfg(test)]
pub(crate) mod inspect;
mod kernel;
mod link;
mod observation;
pub(crate) use observation::Reader;
mod registers;
mod scratch;
pub(crate) use flow::sequence;
pub(crate) mod lookup;
#[cfg(test)]
mod tests;

pub(crate) use data::Data;
pub(crate) use domain::Domain;
pub(crate) use effects::indexed_field;
pub(crate) use execute::*;
pub(crate) use kernel::Kernel;

use lookup::Lookup;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::LaneProgram;
use zen_expression::{IsolateError, Variable};

pub(crate) type Key = Arc<str>;
pub(crate) type Slot = usize;
pub(crate) type Id = usize;
pub(crate) type Site = usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Edge {
    pub slot: Slot,
    pub arm: Option<usize>,
    pub rank: usize,
}

impl From<Slot> for Edge {
    fn from(slot: Slot) -> Self {
        Self {
            slot,
            arm: None,
            rank: 0,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Source {
    Slot(Slot),
    Join(Vec<Edge>),
    Ending(Vec<Edge>),
}

#[derive(Clone, Debug)]
pub(crate) enum Selector {
    Path(LaneProgram),
    Expr(LaneProgram),
    List {
        path: Key,
        empty: bool,
        fields: Vec<(Key, Key)>,
        program: LaneProgram,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Map {
    pub path: Key,
    // Named items bind alongside the enclosing scope. Anonymous items
    // replace it. Both use the same offsets and child index.
    pub name: Option<Key>,
    pub owner: Option<(Key, Key)>,
    pub singleton: bool,
    // Identity-dependent commits rebind the receiver between ordinals.
    pub ordered: bool,
    // Effect barriers order evaluation even on immutable native lists.
    pub barrier: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Write {
    #[default]
    Replace,
    Patch,
    Assign,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Publish {
    pub mode: Write,
    pub path: Option<Key>,
}

#[derive(Clone)]
pub(crate) struct Compute {
    pub program: LaneProgram,
    pub outputs: Vec<Key>,
}

#[derive(Clone)]
pub(crate) enum Test {
    Always,
    Expr(LaneProgram),
    Invalid(Key),
}

#[derive(Clone)]
pub(crate) struct Choice {
    pub tests: Vec<Test>,
    pub first: bool,
    pub suppress: bool,
    pub values: Vec<Option<LaneProgram>>,
    pub invalid_values: Vec<(usize, Key)>,
    pub output: Option<Key>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Reduce {
    All,
    Any,
    Input(usize),
}

#[derive(Clone)]
pub(crate) struct Assertion {
    pub tests: Vec<Result<LaneProgram, Key>>,
    pub reduce: Vec<Reduce>,
    pub output: Key,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Condition {
    Hit(usize),
    Cell(usize, usize),
}

// Writer IDs are resolved and ordered before linking.
#[derive(Clone)]
pub(crate) struct Need {
    pub any: Vec<Condition>,
    pub targets: Vec<Id>,
}

#[derive(Clone)]
pub(crate) enum Op {
    Copy,
    Compute(Compute),
    Lookup(Arc<Lookup>),
    Choose(Choice),
    Assert(Assertion),
    Call(Id),
    Demand(Vec<Id>),
    Host(usize),
    Validate(usize),
    Fail(Key),
}

#[derive(Clone)]
pub(crate) struct Step {
    access: Arc<effects::Access>,
    member_fields: bool,
    forwarded: bool,
    // Serialized service arguments cannot expose a live receiver.
    pub by_value: bool,
    inputs: Option<Arc<registers::Layout>>,
    call: Option<Arc<bindings::Call>>,
    writer: Option<Arc<bindings::Writer>>,
    pub site: Option<Site>,
    // None captures the full transition. A projection captures only facts
    // and, in enhanced mode, the named operands at their publication point.
    pub observe: Option<Vec<Key>>,
    pub src: Source,
    pub dst: Slot,
    pub op: Op,
    pub select: Option<Selector>,
    pub map: Option<Map>,
    pub publish: Publish,
    pub needs: Vec<Need>,
    pub gate: Option<Key>,
    pub context: Option<u64>,
    pub remember: Option<Key>,
    pub remember_arms: Vec<usize>,
    pub history: bool,
    // A finite set of local snapshot fields. An empty projection still
    // installs the history key for whole-scope shape observations.
    pub history_fields: Option<Arc<[Key]>>,
    pub inherit: bool,
    pub terminal: bool,
    pub fork: bool,
    pub retain: Vec<Key>,
    pub expose: Vec<Key>,
}

impl Step {
    pub fn new(src: Slot, dst: Slot, op: Op) -> Self {
        Self {
            access: Arc::default(),
            member_fields: false,
            forwarded: false,
            by_value: false,
            inputs: None,
            call: None,
            writer: None,
            site: None,
            observe: None,
            src: Source::Slot(src),
            dst,
            op,
            select: None,
            map: None,
            publish: Publish::default(),
            needs: vec![],
            gate: None,
            context: None,
            remember: None,
            remember_arms: Vec::new(),
            history: false,
            history_fields: None,
            inherit: false,
            terminal: false,
            fork: false,
            retain: vec![],
            expose: vec![],
        }
    }
    #[cfg(test)]
    pub fn compute(src: Slot, dst: Slot, program: LaneProgram, outputs: Vec<Key>) -> Self {
        Self::new(src, dst, Op::Compute(Compute { program, outputs }))
    }
}

#[derive(Default)]
pub(crate) struct Body {
    pub steps: Vec<Step>,
    pub result: Slot,
}
pub(crate) struct Program {
    functions: Vec<Function>,
}
struct Function {
    observe_calls: bool,
    effects: effects::Effects,
    writer: Option<Arc<bindings::Writer>>,
    code: Vec<Instruction>,
    result: Slot,
    slots: usize,
    #[cfg(test)]
    repeatable: bool,
    flow: Option<flow::Flow>,
    #[cfg(test)]
    barrier: bool,
    receivers: Arc<[Key]>,
}
struct Instruction {
    branch: Option<Box<registers::Branch>>,
    block: Option<Box<registers::Block>>,
    step: Step,
    release: Vec<Slot>,
    stages: Vec<Step>,
    reuse: Option<Slot>,
    cache: bool,
}

#[derive(Clone, Debug)]
pub(crate) enum Reason {
    Evaluation(Rc<IsolateError>),
    Message(Key),
    Depth,
    InvalidList,
    Host(usize),
}

#[derive(Clone, Debug)]
pub(crate) struct Failure {
    pub site: Option<Site>,
    pub stage: usize,
    pub reason: Reason,
    pub child: Option<Rc<Failure>>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Facts<'a> {
    pub ordinal: Option<usize>,
    pub skipped: bool,
    pub hits: Vec<usize>,
    pub cells: Vec<(usize, usize)>,
    pub passes: Vec<u8>,
    pub writes: Vec<(Key, Variable)>,
    pub values: observation::Results<'a>,
    pub host: Option<Variable>,
    pub children: Rc<[Event<'a>]>,
    pub reused: bool,
    pub singleton: bool,
    pub record_item: bool,
    pub operands: Vec<(Key, Variable)>,
}

#[derive(Clone, Debug)]
pub(crate) struct Event<'a> {
    pub site: Site,
    pub input: observation::Sample<'a>,
    pub output: observation::Sample<'a>,
    pub facts: Vec<Facts<'a>>,
    pub ns: u64,
    pub failed: bool,
}

use crate::compiled::census::Census;
use crate::compiled::input::Selection;
use zen_expression::context::EvaluationContext;
use zen_expression::lane::Columns;

// Keep local masks word aligned. A tile is an entire function invocation,
// including called decisions, member domains, observations and the return.
// Only use zero-copy input windows. A nested layout without a borrowable
// view keeps the original domain. No partial execution or re-evaluation.
pub(super) const WIDTH: usize = 2048;

pub(super) fn tiles<'a>(
    columns: &Columns<'a>,
    context: &EvaluationContext,
) -> Option<impl Iterator<Item = (Columns<'a>, Selection)> + use<'a>> {
    let rows = columns.rows;
    if rows <= WIDTH {
        return None;
    }
    let parts = (0..rows)
        .step_by(WIDTH)
        .map(|start| {
            let range = start..(start + WIDTH).min(rows);
            Some((columns.window(range.clone())?, range))
        })
        .collect::<Option<Vec<_>>>()?;
    let context = context.clone();
    Some(parts.into_iter().map(move |(columns, range)| {
        Census::domain("program tile", range.len(), 0);
        (columns, Selection::new(range.collect(), &context))
    }))
}
