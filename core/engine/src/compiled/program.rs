use super::*;
use crate::model::TransformAttributes;
use crate::nodes::{
    custom::DynamicCustomNode, function::v2::function::Function, http_handler::DynamicHttpHandler,
    validator_cache::ValidatorCache, NodeHandlerExtensions,
};
use crate::policy::{evaluator::EvalArtifact, BlockRef};
use std::rc::Rc;
use zen_expression::context::EvaluationContext;

#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub struct ExprId(pub usize);

/// Prepared snapshot. Re-prepare after replacing a document or loader.
pub struct Program {
    pub(super) code: Vec<Result<lane::Program, IsolateError>>,
    pub(super) sites: usize,
    pub(super) modules: usize,
    pub(super) slots: Slots,
    pub(super) body: Body,
    pub(super) merges: bool,
    pub(super) host: Option<Host>,
    pub(super) steps: bool,
    pub(super) links: cache::Links,
}

pub(super) struct Host {
    pub loader: DynamicLoader,
    pub custom_node: DynamicCustomNode,
    pub http_handler: DynamicHttpHandler,
    pub validators: ValidatorCache,
    pub children: Cache,
}
impl Host {
    pub fn extensions(
        &self,
        function_runtime: Arc<tokio::sync::OnceCell<Function>>,
        evaluation: &Rc<EvaluationContext>,
    ) -> NodeHandlerExtensions {
        NodeHandlerExtensions {
            function_runtime,
            evaluation: Some(evaluation.clone()),
            validator_cache: Arc::new(self.validators.clone().into()),
            loader: self.loader.clone(),
            custom_node: self.custom_node.clone(),
            http_handler: self.http_handler.clone(),
            limited: true,
            ..Default::default()
        }
    }
}

pub(super) enum Body {
    Graph(Graph),
    Policy(Policy),
}
impl Program {
    /// Distinct JS sources compiled successfully at preparation.
    pub fn compiled_modules(&self) -> usize {
        self.modules
    }
    pub fn expression_sites(&self) -> usize {
        self.sites
    }
    pub fn unique_expressions(&self) -> usize {
        self.code.len()
    }
    pub fn slots(&self) -> &Slots {
        &self.slots
    }
    pub fn result_slot(&self) -> Slot {
        match &self.body {
            Body::Graph(g) => g.result,
            Body::Policy(_) => Slot::ROOT,
        }
    }
    pub fn session(&self) -> Session<'_> {
        Session::new(self)
    }
}

pub(super) struct Expr {
    pub source: Name,
    pub uses_dollar: bool,
    pub reads_context: bool,
    pub records: Option<Box<Bindings>>,
    pub id: ExprId,
    pub predicate: Option<usize>,
    pub projection: Option<Slot>,
    pub draws: bool,
    pub linked: Result<Mapping, IsolateError>,
}
/// Only unresolved record reads need a callback. Ordinary input, local
/// and statically published node fields are addressed by the Lane mapping.
pub(super) struct Bindings {
    pub root: Option<Slot>,
    pub dollar: Option<Slot>,
    pub history: Vec<(Slot, Box<[Step]>)>,
}
impl Expr {
    pub fn projection(&self) -> Option<Slot> {
        self.projection
    }
    /// The slots which the expression reads at known addresses.
    pub fn reads<'e>(
        &'e self,
        code: &'e [Result<lane::Program, IsolateError>],
    ) -> impl Iterator<Item = Slot> + 'e {
        let linked = self.linked.as_ref().ok().zip(code[self.id.0].as_ref().ok());
        linked
            .into_iter()
            .flat_map(|(map, code)| code.reads().map(|s| map[s]))
    }
    pub fn literal<'c>(
        &self,
        code: &'c [Result<lane::Program, IsolateError>],
    ) -> Option<&'c lane::Literal> {
        code[self.id.0].as_ref().ok()?.facts.literal.as_ref()
    }
}

#[derive(Clone)]
pub(super) struct Target {
    pub path: Name,
    pub slot: Slot,
}
impl Target {
    /// Whether two of these write to the same place.
    pub fn clash<'t>(targets: impl Iterator<Item = &'t Self> + Clone) -> bool {
        Self::pair(targets, Self::overlap)
    }
    /// Whether a later one writes inside what an earlier one wrote.
    pub fn reopen<'t>(targets: impl Iterator<Item = &'t Self> + Clone) -> bool {
        Self::pair(targets, |a, b| a != b && Self::within(b, a))
    }
    fn pair<'t>(
        targets: impl Iterator<Item = &'t Self> + Clone,
        test: impl Fn(&str, &str) -> bool,
    ) -> bool {
        let earlier = targets.clone().enumerate();
        let mut pairs = earlier.flat_map(|(i, a)| targets.clone().skip(i + 1).map(move |b| (a, b)));
        pairs.any(|(a, b)| test(&a.path, &b.path))
    }
    /// The record with one more field. Every record on the way is copied, and
    /// a value which is no record keeps the field out.
    pub fn insert(record: Variable, path: &str, value: Variable) -> Variable {
        let Variable::Object(fields) = record else {
            return record;
        };
        let mut fields = Rc::unwrap_or_clone(fields).into_inner();
        let (key, value) = match path.split_once('.') {
            Some((key, rest)) => {
                let inner = fields.get_str(key).cloned();
                let inner = inner.unwrap_or_else(Variable::empty_object);
                (key, Self::insert(inner, rest, value))
            }
            None => (path, value),
        };
        fields.insert_str(key, value);
        Variable::from_object(fields)
    }
    /// Whether writing one path changes what is at the other.
    pub fn overlap(a: &str, b: &str) -> bool {
        Self::within(a, b) || Self::within(b, a)
    }
    fn within(a: &str, b: &str) -> bool {
        let rest = a.strip_prefix(b);
        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    }
}
pub(super) struct Assignment {
    pub target: Target,
    pub source: Expr,
}
pub(super) enum Op {
    Input(Option<Box<Schema>>),
    Output(Option<Box<Schema>>),
    Assign(Assign),
    Switch(Switch),
    Assert(Target, Vec<Condition>),
    Call(Child),
    Function(Script),
    Legacy,
    Custom,
}
#[derive(Default)]
pub(super) struct Assign {
    pub list: Vec<Assignment>,
    pub span: Span,
    pub clash: bool,
    /// A record is written whole and then a field of it.
    pub reopens: bool,
}
impl std::ops::Deref for Assign {
    type Target = [Assignment];
    fn deref(&self) -> &[Assignment] {
        &self.list
    }
}
pub(super) struct Schema {
    pub validation: Option<compiler::Validation>,
    pub salt: u64,
    pub error: Option<String>,
}
/// How much of a realm the rows of a script share.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Sharing {
    /// Each request has a realm of its own.
    #[default]
    Nothing,
    /// Each row evaluates the module again in one sealed realm.
    Realm,
    /// Rows call the same handler, as the module keeps no state.
    Module,
}
#[derive(Clone, Default)]
pub(super) struct Script {
    pub source: Name,
    pub code: Option<Arc<Bytecode>>,
    pub sharing: Sharing,
    pub libraries: Vec<&'static str>,
    /// The top-level values of a module which can be shared once frozen.
    pub parts: Vec<String>,
    /// The input fields it reads, unless it uses the input whole.
    pub fields: Option<Vec<(Name, Slot)>>,
    pub console: bool,
    pub draws: bool,
}
impl Op {
    pub fn assignments(&self) -> Option<&Assign> {
        match self {
            Self::Assign(list) => Some(list),
            _ => None,
        }
    }
    /// The items of a request share its draws and its host. Whether each one
    /// has to finish before the next one starts.
    pub fn in_turn(&self) -> bool {
        match self {
            Self::Switch(s) if s.inputs.iter().flat_map(|f| &f.source).any(|e| e.draws) => true,
            Self::Switch(_) | Self::Assert(..) => {
                self.expressions().filter(|e| e.draws).nth(1).is_some()
            }
            Self::Call(Child::Linked(g)) => g.nodes.iter().any(Node::in_turn),
            Self::Call(Child::Dynamic(_)) | Self::Custom | Self::Legacy => true,
            Self::Function(script) => script.sharing == Sharing::Nothing || script.draws,
            _ => false,
        }
    }
    pub fn expressions(&self) -> impl Iterator<Item = &Expr> {
        let (list, conditions, switch) = match self {
            Self::Assign(a) => (&a.list[..], &[][..], None),
            Self::Assert(_, conditions) => (&[][..], &conditions[..], None),
            Self::Switch(s) => (&[][..], &[][..], Some(s)),
            _ => (&[][..], &[][..], None),
        };
        (list.iter().map(|a| &a.source))
            .chain(conditions.iter().map(|c| &c.expr))
            .chain(switch.into_iter().flat_map(Switch::expressions))
    }
}
pub(super) enum Child {
    Linked(Box<Graph>),
    Dynamic(Name),
    Invalid(String),
}
pub(super) struct Condition {
    pub depth: u32,
    pub and: bool,
    pub expr: Expr,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Mode {
    #[default]
    First,
    Collect,
    Fields,
    Match,
    Route,
    Routes,
}
#[derive(Default)]
pub(super) struct Switch {
    pub mode: Mode,
    pub predicates: usize,
    /// The local `$`, and the one of the input which counts until it is set.
    pub reference: Option<(Slot, Slot)>,
    pub inputs: Vec<Input>,
    pub outputs: Vec<Field>,
    /// Outputs lie inside each other, or their keys depend on the row.
    pub clash: bool,
    /// A cell can read what another cell of its row writes.
    pub chained: bool,
    pub cases: Vec<Case>,
    pub dispatch: Option<Box<compiler::Dispatch>>,
    pub connected: Vec<bool>,
}
impl Switch {
    pub fn expressions(&self) -> impl Iterator<Item = &Expr> {
        let cells = self
            .cases
            .iter()
            .flat_map(|c| c.tests.iter().chain(&c.values));
        (self.inputs.iter().flat_map(|f| &f.source)).chain(cells.flatten())
    }
    pub fn values(&self) -> impl Iterator<Item = &Expr> {
        self.cases.iter().flat_map(|c| c.values.iter().flatten())
    }
    /// The order in which outputs are written: lists come last.
    pub fn columns(&self) -> impl Iterator<Item = usize> + '_ {
        let written =
            |last| (0..self.outputs.len()).filter(move |&j| self.outputs[j].collect == last);
        written(false).chain(written(true))
    }
    /// The cases whose cell in one column counts for a row that hit these.
    pub fn winners<'s>(&'s self, hits: &'s [usize], j: usize) -> impl Iterator<Item = usize> + 's {
        let all = self.mode == Mode::Collect || self.outputs[j].collect;
        let hits = match self.mode {
            Mode::First if !all => &hits[..hits.len().min(1)],
            _ => hits,
        };
        let filled = move |&i: &usize| self.cases[i].values[j].is_some();
        let count = if all { usize::MAX } else { 1 };
        hits.iter().copied().filter(filled).take(count)
    }
    /// The case which stands for all those with the same cell.
    pub fn first(&self, i: usize, j: usize) -> usize {
        self.cases[i].shares.get(j).copied().unwrap_or(i)
    }
    /// Whether a blank cell can move a key: with `r.p`, `s` and `r.q` the
    /// record `r` comes before or after `s`.
    pub fn scattered(&self) -> bool {
        let paths: Vec<_> = self
            .columns()
            .map(|j| &*self.outputs[j].target.path)
            .collect();
        let shared = |a: &str, b: &str| {
            let steps = a.split('.').zip(b.split('.'));
            steps.take_while(|(a, b)| a == b).count()
        };
        let apart = |(i, a): (usize, &&str)| {
            let mut least = usize::MAX;
            paths[i + 1..].iter().any(|b| {
                let next = shared(a, b);
                let apart = next > least;
                least = least.min(next);
                apart
            })
        };
        let blank = self
            .cases
            .iter()
            .any(|c| c.values.iter().any(Option::is_none));
        blank && paths.iter().enumerate().any(apart)
    }
}
pub(super) struct Input {
    pub id: Name,
    pub source: Option<Expr>,
    pub slot: Slot,
}
impl Input {
    pub fn traced(&self) -> Option<&Expr> {
        (self.source.as_ref()).filter(|e| trace::Model::computed(&e.source))
    }
}
pub(super) struct Field {
    pub id: Name,
    pub target: Target,
    pub collect: bool,
}
#[derive(Default)]
pub(super) struct Case {
    /// For each output the first case with the same cell.
    pub shares: Vec<usize>,
    pub tests: Vec<Option<Expr>>,
    pub values: Vec<Option<Expr>>,
    pub needs: Vec<Vec<Read>>,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct NodeId(pub usize);
/// What the source of an edge must have picked for a row to follow it.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Gate {
    Open,
    /// The edge leaves an arm which does not exist.
    Closed,
    /// The arms which lead here, as several may have the same id.
    Arms(Vec<bool>),
}
impl Gate {
    pub fn admits(&self, hits: &[usize]) -> bool {
        match self {
            Self::Open => true,
            Self::Closed => false,
            Self::Arms(arms) => hits.iter().any(|&i| arms[i]),
        }
    }
}
pub(super) struct Edge {
    pub from: NodeId,
    pub gate: Gate,
}
impl Edge {
    /// The nodes that ran one after the other up to these edges, last first.
    pub fn line<'n>(edges: &'n [Edge], nodes: &'n [Node]) -> impl Iterator<Item = &'n Node> {
        let before = |edges: &'n [Edge]| match edges {
            [edge] => Some(&nodes[edge.from.0]),
            _ => None,
        };
        std::iter::successors(before(edges), move |n| before(&n.edges))
    }
}
pub(super) struct Join {
    /// Whether the versions are written over an empty record, as in a result
    /// put together from several nodes. Otherwise the first one stays as it is.
    pub fresh: bool,
    pub base: Option<Slot>,
    pub fields: Vec<JoinField>,
    /// The fields every edge writes, in its own order.
    pub orders: Vec<Vec<usize>>,
    /// Whether the fields are in order for rows which came by one edge, and
    /// for those which came by several, if all of them hold every field.
    pub aligned: [bool; 2],
}
impl Join {
    pub fn aligned(&self, many: usize) -> bool {
        let prior = |s| self.fields.iter().any(|f| f.prior == Some(s));
        let kind = |s| [Kinds::SCALAR, Kinds::MISSING][usize::from(prior(s))];
        let edges = 0..self.orders.len();
        let mut pairs =
            (edges.clone()).flat_map(|a| edges.clone().skip(a).take(many).map(move |b| [a, b]));
        pairs.all(|pair| self.ordered(pair.into_iter(), kind))
    }
    /// Whether a row lists its keys in the order of the fields. A key keeps
    /// its place until a null drops it, and other keys go last.
    pub fn ordered(&self, live: impl Iterator<Item = usize>, kind: impl Fn(Slot) -> Kinds) -> bool {
        let known = |f: &JoinField| f.prior.is_some_and(|p| kind(p) != Kinds::MISSING);
        let mut held: smallvec::SmallVec<[bool; 16]> = self.fields.iter().map(known).collect();
        let mut last = 0;
        for (n, edge) in live.enumerate() {
            let own = &self.orders[edge];
            let rest = (0..held.len()).filter(|i| !own.contains(i));
            for i in own.iter().copied().chain(rest) {
                let f = &self.fields[i];
                let source = f.sources.iter().find(|s| s.0 == edge);
                match source
                    .map(|s| s.1)
                    .or(f.prior)
                    .map_or(Kinds::MISSING, &kind)
                {
                    Kinds::MISSING => held[i] &= n > 0,
                    Kinds::NULL if n > 0 || self.fresh => held[i] = false,
                    _ if held[i] => {}
                    _ if i < last || known(f) => return false,
                    _ => (held[i], last) = (true, i),
                }
            }
        }
        true
    }
}
pub(super) struct JoinField {
    pub prior: Option<Slot>,
    pub target: Slot,
    pub sources: Vec<(usize, Slot)>,
}
#[derive(Clone, Copy)]
pub(super) struct Each {
    pub item: Slot,
    pub list: Option<Slot>,
}
#[derive(PartialEq)]
pub(super) struct Patch {
    pub target: Slot,
    pub prior: Option<Slot>,
    pub value: Slot,
}
pub(super) enum Publish {
    Value,
    Wrap(Slot),
    Fields(Vec<Patch>),
}
pub(super) struct Link {
    pub from: usize,
    pub to: usize,
    pub gate: Gate,
}
pub(super) struct Walk {
    pub links: Vec<Link>,
    pub gated: Vec<bool>,
}
pub(super) struct Graph {
    pub span: Span,
    pub visits: Vec<NodeId>,
    pub links: Vec<Link>,
    pub walk: Option<Walk>,
    pub nodes: Vec<Node>,
    pub result: Slot,
    pub value: Slot,
    pub exports: Vec<Patch>,
    /// How the rows of the last nodes come together, unless all of them end
    /// at the same one.
    pub end: Option<(Vec<Edge>, Join)>,
    pub history: bool,
}
impl Graph {
    /// Whether the result is a finished record, without null fields.
    pub fn merged(&self) -> bool {
        self.end.as_ref().is_some_and(|(_, join)| join.fresh)
    }
    pub fn output(&self, data: &Storage, row: usize, omit: Option<&[&str]>) -> Variable {
        match self.merged() {
            true => data.read(self.result, row, omit).materialize(),
            false => data.merged(self.result, row, omit),
        }
    }
}
impl Node {
    pub fn in_turn(&self) -> bool {
        self.effects > 0 && self.op.in_turn()
    }
    pub fn patched(&self) -> bool {
        matches!(self.publish, Publish::Fields(_))
    }
    pub fn carries(&self) -> bool {
        self.attrs.pass_through || matches!(&self.op, Op::Output(None)) || self.routes()
    }
    /// The slot whose records make the output one, if it is not always one.
    pub fn record(&self) -> Option<Slot> {
        let path = self.attrs.output_path.as_deref();
        match &self.op {
            _ if path.is_some_and(|p| !p.is_empty()) => None,
            _ if path.is_some() || self.each.is_some() => Some(self.output),
            Op::Assign(_) => None,
            Op::Call(Child::Linked(g)) if !g.exports.is_empty() => None,
            Op::Switch(s) if s.mode == Mode::Collect => Some(self.output),
            Op::Switch(_) | Op::Output(None) if self.carries() => self.given,
            _ => Some(self.output),
        }
    }
    pub fn routes(&self) -> bool {
        matches!(&self.op, Op::Switch(s) if matches!(s.mode, Mode::Route | Mode::Routes))
    }
    pub fn item_result(&self) -> Slot {
        if self.each.is_some() && self.patched() {
            self.output
        } else {
            self.value
        }
    }
}
pub(super) struct Node {
    pub effects: usize,
    pub model: Arc<trace::Model>,
    pub edges: Vec<Edge>,
    pub incoming: Option<Slot>,
    pub input: Slot,
    pub given: Option<Slot>,
    pub select: Option<Expr>,
    pub arg: Slot,
    pub each: Option<Each>,
    pub attrs: TransformAttributes,
    pub op: Op,
    pub value: Slot,
    pub output: Slot,
    pub needs_history: bool,
    pub join: Option<Join>,
    pub publish: Publish,
    pub retain: bool,
    pub merges: bool,
    pub changes: Option<Vec<Step>>,
    /// The quoted path of the part of its input it works on, if it selects
    /// nothing but plain fields.
    pub scope: Option<Box<str>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct BlockId(pub usize);
pub(super) struct Policy {
    pub span: Span,
    pub entry: Name,
    pub schema: Arc<EvalArtifact>,
    pub goals: Vec<Name>,
    pub required: Vec<Required>,
    /// Every step of the required paths once, by record.
    pub asked: Vec<(Slot, Vec<Slot>)>,
    pub roots: Vec<BlockId>,
    pub blocks: Vec<Block>,
    pub lists: Vec<EntityList>,
    pub written: Vec<usize>,
    pub pools: Vec<Name>,
    pub references: Vec<Reference>,
}
pub(super) struct Reference {
    pub slot: Slot,
    pub target: Name,
    pub pool: Slot,
    pub array: bool,
}
pub(super) struct EntityList {
    pub path: Name,
    pub source: Slot,
    pub entity: Slot,
    pub item: Slot,
    pub owner: Option<Name>,
}
pub(super) struct Required {
    pub path: Name,
    pub steps: Vec<Slot>,
    pub fallback: Vec<Slot>,
}
pub(super) struct Member {
    pub list: usize,
    pub parents: Vec<Slot>,
    pub owners: Vec<(Slot, Slot, Slot)>,
}
pub(super) struct Block {
    pub effects: usize,
    pub owner: BlockRef,
    pub needs: Vec<Read>,
    pub operands: Vec<(Name, Slot)>,
    pub member: Option<Member>,
    pub writes: Vec<Slot>,
    pub op: Op,
}
pub(super) struct Read {
    pub path: Name,
    pub writers: Vec<BlockId>,
}

/// Only the interval between observable sites needs request-major order.
/// A nested operation can schedule its own interval when it is the sole site.
#[derive(Clone, Copy, Default)]
pub(super) struct Span {
    pub start: usize,
    pub end: usize,
}
impl Span {
    pub fn plan(effects: impl Iterator<Item = (usize, bool)>) -> Self {
        let mut first = None;
        let mut last = 0;
        let mut split = false;
        for (i, (count, atomic)) in effects.enumerate() {
            if count == 0 {
                continue;
            }
            first.get_or_insert(i);
            last = i;
            split |= atomic;
        }
        match first {
            Some(start) if split || start != last => Self {
                start,
                end: last + 1,
            },
            _ => Self::default(),
        }
    }
    pub fn batches<'s, T>(
        self,
        steps: &'s [T],
        rows: &'s [usize],
    ) -> impl Iterator<Item = (&'s [T], &'s [usize], bool)> {
        [
            (&steps[..self.start], false),
            (&steps[self.start..self.end], true),
            (&steps[self.end..], false),
        ]
        .into_iter()
        .filter(|(part, _)| !part.is_empty())
        .flat_map(move |(part, serial)| {
            rows.chunks(if serial { 1 } else { rows.len().max(1) })
                .map(move |batch| (part, batch, serial))
        })
    }
}
