//! Physical programs are closed over executable operands. Site numbers
//! are observation coordinates. Execution never resolves source definitions.
mod bindings;
mod data;
mod dates;
mod domain;
mod effects;
mod execute;
mod expression;
mod faults;
use faults::Faults;
mod flow;
mod identity;
#[cfg(test)]
pub(crate) mod inspect;
mod kernel;
mod layout;
mod link;
mod observation;
mod plan;
mod proof;
pub(crate) use observation::{Reader, Written};
mod registers;
mod scratch;
pub(crate) use flow::sequence;
pub(crate) mod lookup;
#[cfg(test)]
mod tests;

pub(crate) use data::{Data, MemberUse, Object, ObjectSlot};
pub(crate) use domain::Domain;
pub(crate) use execute::*;
pub(crate) use expression::Expression;
pub(crate) use kernel::Kernel;
pub(crate) use layout::{
    Bound as BoundLayout, ColumnSlot, Descriptor, InputSite, ItemCache, ItemLayout, NativeRecord,
    RawLayout, Site as LayoutSite,
};

use lookup::Lookup;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::LaneProgram;
use zen_expression::{IsolateError, Variable};

pub(crate) type Key = Arc<str>;

// Retain each dotted path once. A prefix can be queried by borrowed text
// in an ordinary hash map even when it came from a different descendant.
#[derive(Clone, Debug)]
pub(super) struct Prefix {
    path: Key,
    end: usize,
}

impl Prefix {
    pub fn ancestors(path: &Key) -> impl Iterator<Item = Self> + '_ {
        path.match_indices('.').map(move |(end, _)| Self {
            path: path.clone(),
            end,
        })
    }

    pub fn whole(path: Key) -> Self {
        Self {
            end: path.len(),
            path,
        }
    }
}

impl AsRef<str> for Prefix {
    fn as_ref(&self) -> &str {
        &self.path[..self.end]
    }
}

impl std::ops::Deref for Prefix {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_ref()
    }
}

impl std::borrow::Borrow<str> for Prefix {
    fn borrow(&self) -> &str {
        self.as_ref()
    }
}

impl PartialEq for Prefix {
    fn eq(&self, other: &Self) -> bool {
        self.as_ref() == other.as_ref()
    }
}

impl Eq for Prefix {}

impl std::hash::Hash for Prefix {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(self.as_ref(), state);
    }
}

// These offsets belong to different tables. Keep their identities until
// indexing the corresponding storage, including through calls and fusion.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Slot(pub(super) usize);

impl Slot {
    pub const INPUT: Self = Self(0);
}

#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Id(pub(super) usize);

impl Id {
    pub const ROOT: Self = Self(0);
}

#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Site(pub(super) usize);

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
    Path(Expression),
    Expr(Expression),
    List {
        path: Key,
        empty: bool,
        fields: Vec<(Key, Key)>,
        program: Expression,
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
    pub program: Expression,
    pub outputs: Vec<Key>,
}

#[derive(Clone)]
pub(crate) enum Test {
    Always,
    Expr(Expression),
    Invalid(Key),
}

#[derive(Clone)]
pub(crate) struct Choice {
    pub tests: Vec<Test>,
    pub first: bool,
    pub suppress: bool,
    pub values: Vec<Option<Expression>>,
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
    pub tests: Vec<Result<Expression, Key>>,
    pub reduce: Vec<Reduce>,
    pub output: Key,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Condition {
    Hit(usize),
    Cell(usize, usize),
}

// Policy lowering gathers writer indices. Only the resolved form can
// enter an action, with the ordered function IDs for that conditional.
#[derive(Clone)]
pub(crate) struct Need<T = Id> {
    pub any: Vec<Condition>,
    pub targets: Vec<T>,
}

// A graph still awaiting its loader has local call operands. The default
// and the only form accepted by Program::link names linked functions.
#[derive(Clone)]
pub(crate) enum Op<C = Id> {
    Copy,
    Compute(Compute),
    Lookup(Arc<Lookup>),
    Choose(Choice),
    Assert(Assertion),
    Call(C),
    Demand(Vec<Id>),
    Host(Site),
    Validate(Site),
    Fail(Key),
}

// Capture is independent of the operation. A projected site records facts
// and, in enhanced mode, the named operands at their publication point.
// Keep the variable-sized projection out of the instruction itself.
#[derive(Clone)]
pub(crate) enum Observation {
    Silent,
    Transition(Site),
    Project(Site, Arc<[Key]>),
}

impl Observation {
    pub fn site(&self) -> Option<Site> {
        match self {
            Self::Silent => None,
            Self::Transition(site) | Self::Project(site, _) => Some(*site),
        }
    }

    fn operands(&self) -> Option<&[Key]> {
        match self {
            Self::Project(_, paths) => Some(paths),
            _ => None,
        }
    }

    fn full(&self) -> bool {
        matches!(self, Self::Transition(_))
    }
}

// The selector runs in parent coordinates. The operation can run over
// an entirely different item domain or be a call with its own history.
// An empty Fields set observes the presence of the injected key only.
#[derive(Clone, Default)]
pub(crate) enum HistoryRead {
    #[default]
    None,
    Fields(Vec<Key>),
    Sites(Box<HistorySites>),
    // Every reference exports the root intact. This still needs complete
    // history unless the linked return path proves it will be stripped.
    ReturnedRoot,
    Whole,
}

// A dynamic name can select any local site. The suffix it consumes is
// independent of that name. Container type and null checks need no sites.
#[derive(Clone, Default)]
pub(crate) struct HistorySites {
    pub named: Vec<Key>,
    pub members: Vec<Key>,
    pub presence: bool,
    pub keys: bool,
}

impl HistorySites {
    pub fn all(&self) -> bool {
        self.keys || self.presence || !self.members.is_empty()
    }

    pub fn names_only(&self) -> bool {
        self.keys && self.named.is_empty() && self.members.is_empty() && !self.presence
    }
}

// Keep the outermost observable value at every overlap. The compiler
// combines wildcard and named members by this same rule for both the
// producer's storage and each reader's projection.
pub(crate) fn add_member(paths: &mut Vec<Key>, field: Key) {
    use zen_types::path::DotPath;
    if paths.iter().any(|prior| DotPath::within(&field, prior)) {
        return;
    }
    paths.retain(|prior| !DotPath::under(prior, &field));
    paths.push(field);
}

impl HistoryRead {
    pub fn needed(&self) -> bool {
        !matches!(self, Self::None)
    }

    pub fn whole(&self) -> bool {
        matches!(self, Self::ReturnedRoot | Self::Whole)
    }

    pub fn injected(&self, path: &str) -> bool {
        self.needed() && (path == "$nodes" || path.starts_with("$nodes."))
    }
}

#[derive(Clone, Default)]
pub(crate) struct HistoryDemand {
    pub selector: HistoryRead,
    pub body: HistoryRead,
}

impl HistoryDemand {
    pub fn needed(&self) -> bool {
        self.selector.needed() || self.body.needed()
    }

    pub fn whole(&self) -> bool {
        self.selector.whole() || self.body.whole()
    }
}

// A local snapshot owns only the demanded output versions. A snapshot
// visible to an invoker, opaque scope or host must keep its complete value.
#[derive(Clone)]
pub(crate) enum Snapshot {
    Name(Key),
    Whole(Key),
    Fields(Key, Arc<[Key]>),
}

impl Snapshot {
    pub fn name(&self) -> &Key {
        match self {
            Self::Name(name) | Self::Whole(name) | Self::Fields(name, _) => name,
        }
    }
}

// Operands and control shared by lowering and execution. Linking moves
// this payload into the physical instruction, including its Lane programs.
#[derive(Clone)]
pub(crate) struct Action<C = Id> {
    pub src: Source,
    pub dst: Slot,
    pub op: Op<C>,
    pub select: Option<Selector>,
    pub map: Option<Map>,
    pub publish: Publish,
    pub needs: Vec<Need>,
    pub gate: Option<Key>,
    pub context: Option<u64>,
    pub remember: Option<Snapshot>,
    pub history: HistoryDemand,
    pub inherit: bool,
    pub terminal: bool,
}

// Frontend inputs. The linker consumes these identity requirements when
// deriving actual receiver access, exposure and map ordering.
#[derive(Clone)]
pub(crate) struct Step<C = Id> {
    pub action: Action<C>,
    pub observation: Observation,
    // Serialized service arguments cannot expose a live receiver.
    pub by_value: bool,
    pub shared: Vec<Key>,
    pub ordered: bool,
}

impl<C> Step<C> {
    pub fn new(src: Slot, dst: Slot, op: Op<C>) -> Self {
        Self {
            action: Action {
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
                history: HistoryDemand::default(),
                inherit: false,
                terminal: false,
            },
            observation: Observation::Silent,
            by_value: false,
            shared: Vec::new(),
            ordered: false,
        }
    }
}

#[cfg(test)]
impl Step {
    pub fn compute(src: Slot, dst: Slot, program: LaneProgram, outputs: Vec<Key>) -> Self {
        Self::new(
            src,
            dst,
            Op::Compute(Compute {
                program: program.into(),
                outputs,
            }),
        )
    }
}

pub(crate) struct Body<T = Step> {
    pub steps: Vec<T>,
    pub result: Slot,
}

impl Default for Body {
    fn default() -> Self {
        Self {
            steps: Vec::new(),
            result: Slot::INPUT,
        }
    }
}

// Only linked operations can enter a function, including the individual
// stages retained for fallback execution and source observations.
struct LinkedStep {
    action: Action,
    observation: Observation,
    probes: layout::Site<layout::Reads>,
    access: Box<effects::Access>,
    proof: proof::Operation,
    plan: plan::Execution,
    memo: plan::Memo,
    dates: dates::Argument,
    inputs: Option<Arc<registers::Layout>>,
    binding: bindings::Binding,
    remember_arms: Vec<usize>,
    fork: Option<bindings::Fork>,
    retain: Vec<effects::Retention>,
    expose: Vec<Key>,
}

impl LinkedStep {
    fn fork_records(&self) -> &[effects::Retention] {
        self.fork.as_ref().map_or(&[], |fork| fork.records.as_ref())
    }

    fn whole_history(&self) -> bool {
        self.action.history.whole() || matches!(self.plan.save, Some(plan::Save::Whole { .. }))
    }
}

pub(crate) struct Program {
    functions: Vec<Function>,
}
struct Function {
    carry_trace: bool,
    demand_targets: plan::Targets,
    intake: plan::Intake,
    effects: effects::Effects,
    writer: Option<Arc<bindings::Writer>>,
    code: Vec<Instruction>,
    result: Slot,
    scratch: scratch::Plan,
    flow: Option<flow::Flow>,
    receivers: Arc<[Key]>,
}
struct Instruction {
    schedule: proof::Schedule,
    branch: Option<Box<registers::Branch>>,
    block: Option<Box<registers::Block>>,
    step: LinkedStep,
    release: Vec<Slot>,
    fusion: Option<Fusion>,
}

struct Fusion {
    stages: Vec<LinkedStep>,
    guard: plan::Forward,
    forwarding: layout::Site<plan::Forwarding>,
    probes: observation::ProbePlan,
}

impl Instruction {
    // A fused operation has one physical issue and one source per stage.
    // Only the latter contribute observations.
    fn sources(&self) -> &[LinkedStep] {
        match &self.fusion {
            Some(fusion) => &fusion.stages,
            None => std::slice::from_ref(&self.step),
        }
    }

    fn stages(&self) -> &[LinkedStep] {
        self.fusion.as_ref().map_or(&[], |f| f.stages.as_slice())
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Reason {
    Evaluation(Rc<IsolateError>),
    Message(Key),
    Depth,
    InvalidList,
    // Offset in this invocation's service error buffer.
    Host(usize),
}

#[derive(Clone, Debug)]
pub(crate) struct Failure {
    pub site: Option<Site>,
    pub stage: usize,
    pub reason: Reason,
    pub child: Option<Rc<Failure>>,
}

// Ordinary calls transfer their event vector. Only a memoized result
// is shared between logical invocations. Empty facts own no allocation.
#[derive(Clone, Debug)]
pub(crate) enum Children<'a> {
    Owned(Vec<Event<'a>>),
    Shared(Rc<[Event<'a>]>),
}

impl Default for Children<'_> {
    fn default() -> Self {
        Self::Owned(Vec::new())
    }
}

impl<'a> std::ops::Deref for Children<'a> {
    type Target = [Event<'a>];

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Owned(events) => events,
            Self::Shared(events) => events,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Facts<'a> {
    pub ordinal: Option<usize>,
    pub skipped: bool,
    pub hits: Vec<usize>,
    pub cells: Vec<(usize, usize)>,
    pub passes: Vec<u8>,
    pub writes: Vec<(Key, Written)>,
    pub values: observation::Results<'a>,
    pub host: Option<Variable>,
    pub children: Children<'a>,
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
    // A nested layout cannot be windowed. Keep its deferred siblings
    // unopened. Otherwise bind foreign masks once before slicing tiles.
    if columns.iter().any(|(_, column)| {
        matches!(
            column.values,
            zen_expression::lane::Values::List { .. } | zen_expression::lane::Values::Struct { .. }
        )
    }) {
        return None;
    }
    let resolved = columns.resolved();
    let columns = resolved.as_ref().unwrap_or(columns);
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
