use super::{
    cache, compiler, lane, trace, Arc, Bytecode, Cache, Cell, Courses, Demand, DynamicLoader,
    IsolateError, Kinds, Name, Session, Slot, Slots, Step, Storage, Variable, Walk,
};
use crate::model::TransformAttributes;
use crate::nodes::decision_table::index::TableIndex;
use crate::nodes::{
    custom::DynamicCustomNode, function::v2::function::Function, http_handler::DynamicHttpHandler,
    validator_cache::ValidatorCache, NodeHandlerExtensions,
};
use crate::policy::{evaluator::EvalArtifact, BlockRef};
use fixedbitset::FixedBitSet;
use std::rc::Rc;
use zen_expression::context::EvaluationContext;
use zen_expression::lane::rows::BySlot;

#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub struct ExprId(pub usize);

/// Prepared snapshot. Re-prepare after replacing a document or loader.
pub struct Program {
    pub(super) expressions: usize,
    pub(super) sites: usize,
    pub(super) modules: usize,
    pub(super) slots: Slots,
    pub(super) body: Body,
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
        self.expressions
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

/// An expression compiled for the slots which its names lead to.
pub(super) struct Code {
    pub id: ExprId,
    pub source: Name,
    pub program: Result<lane::Program, IsolateError>,
    pub uses_dollar: bool,
    pub reads_context: bool,
    pub records: Option<Box<Bindings>>,
}
pub(super) type Expr = Arc<Code>;
/// Only unresolved record reads need a callback. Ordinary input, local
/// and statically published node fields are addressed by the Lane mapping.
pub(super) struct Bindings {
    pub root: Option<Slot>,
    pub dollar: Option<Slot>,
    pub history: Vec<(Slot, Box<[Step]>)>,
}
impl Code {
    /// The slot it only passes on.
    pub fn projection(&self) -> Option<Slot> {
        let program = self.program.as_ref().ok()?;
        program.facts.projection.filter(|_| self.records.is_none())
    }
    /// The slots which the expression reads at known addresses.
    pub fn reads(&self) -> impl Iterator<Item = Slot> + '_ {
        self.program.iter().flat_map(lane::Program::reads)
    }
    pub fn literal(&self) -> Option<&lane::Literal> {
        self.program.as_ref().ok()?.facts.literal.as_ref()
    }
    pub fn draws(&self) -> bool {
        self.program.as_ref().is_ok_and(lane::Program::draws)
    }
    pub fn stores(&self) -> bool {
        self.program.as_ref().is_ok_and(lane::Program::stores)
    }
    pub fn leaks(&self) -> &[lane::Leak] {
        let program = self.program.as_ref();
        program.map_or(&[], |program| &program.facts.leaks)
    }
    /// Whether it never gives a record or a list.
    pub fn plain(&self) -> bool {
        self.program.as_ref().is_ok_and(|v| v.facts.plain)
    }
    pub fn looked(&self) -> &[Vec<lane::Key>] {
        let program = self.program.as_ref();
        program.map_or(&[], |program| &program.facts.looked)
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
    Custom,
}
#[derive(Default)]
pub(super) struct Assign {
    pub list: Vec<Assignment>,
    pub clash: bool,
    /// A record is written whole and then a field of it.
    pub reopens: bool,
}
impl Assignment {
    /// The records it passes on. A node copies what a text with a `$` gives.
    pub fn leaks(&self) -> &[lane::Leak] {
        match self.source.source.contains('$') {
            true => &[],
            false => self.source.leaks(),
        }
    }
}
impl Assign {
    /// Whether a later path writes into a record which an earlier value only
    /// passed on.
    pub fn aliased(&self) -> bool {
        self.list.iter().enumerate().any(|(i, a)| {
            let within = |b: &Assignment| {
                let rest = b.target.path.strip_prefix(&*a.target.path);
                let rest = rest.and_then(|rest| rest.strip_prefix('.'));
                let path: Vec<_> = rest.into_iter().flat_map(|p| p.split('.')).collect();
                let path: Vec<_> = path.into_iter().map(lane::Key::from).collect();
                a.leaks().iter().any(|leak| leak.takes(&path))
            };
            self.list[i + 1..].iter().any(within)
        })
    }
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
    /// It writes into a record or a list, which its input can hold twice.
    pub edits: bool,
    /// It reaches no other decision and no custom node, so that nothing
    /// outside of its request can tell when it runs.
    pub free: bool,
    /// Written in the old format, where each call has a realm of its own.
    pub old: bool,
}
impl Script {
    /// Whether what it leaves in its realm is there for the rest of a request.
    pub fn lingers(&self) -> bool {
        self.sharing == Sharing::Nothing && !self.old
    }
}
impl Op {
    /// The items of a request share its draws and its host. Whether each one
    /// has to finish before the next one starts.
    pub fn in_turn(&self) -> bool {
        match self {
            Self::Switch(s) if s.inputs.iter().flat_map(|f| &f.source).any(|e| e.draws()) => true,
            _ if self.stores() => true,
            Self::Switch(_) | Self::Assert(..) | Self::Assign(_) => {
                self.expressions().filter(|e| e.draws()).nth(1).is_some()
            }
            Self::Call(Child::Linked(g)) => g.nodes.iter().any(Node::in_turn),
            Self::Call(Child::Dynamic(_)) | Self::Custom => true,
            Self::Function(script) => script.lingers() || script.draws,
            _ => false,
        }
    }
    /// Whether one item can write into what another one reads.
    pub fn stores(&self) -> bool {
        match self {
            Self::Call(Child::Linked(g)) => g.nodes.iter().any(|n| n.op.stores()),
            Self::Assign(list) if list.reopens && list.aliased() => true,
            _ => self.expressions().any(|e| e.stores()),
        }
    }
    /// Whether requests can take their turns together.
    pub fn free(&self) -> bool {
        match self {
            Self::Call(Child::Linked(g)) => g.free(),
            Self::Call(Child::Dynamic(_)) | Self::Custom => false,
            Self::Function(script) => script.free || !script.lingers(),
            _ => true,
        }
    }
    /// The blocks which one of its arms or cells needs.
    pub fn asks(&self) -> impl Iterator<Item = usize> + '_ {
        let cases = match self {
            Self::Switch(s) => &s.cases[..],
            _ => &[],
        };
        let reads = cases.iter().flat_map(|c| c.needs.iter().flatten());
        reads.flat_map(Read::blocks)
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
/// The cells of a table which V1 looks up instead of running them, for each
/// column that has some. They leave `$` as it is, which these columns set
/// beforehand, and cannot fail.
pub(super) struct Lookup(pub Vec<Option<FixedBitSet>>);
impl Lookup {
    pub fn new(index: &TableIndex, cases: usize) -> Self {
        let cells = |j| (0..cases).filter(|&i| index.decides(j, i)).collect();
        let columns = index.columns.iter().enumerate();
        Self(columns.map(|(j, c)| c.as_ref().map(|_| cells(j))).collect())
    }
    pub fn decides(&self, column: usize, case: usize) -> bool {
        self.0[column].as_ref().is_some_and(|cells| cells[case])
    }
}
#[derive(Default)]
pub(super) struct Switch {
    pub mode: Mode,
    /// The local `$`, and the one of the input which counts until it is set.
    pub reference: Option<(Slot, Slot)>,
    pub lookup: Option<Lookup>,
    pub inputs: Vec<Input>,
    pub outputs: Vec<Field>,
    /// Outputs lie inside each other, or their keys depend on the row.
    pub clash: bool,
    /// A cell can read what another cell of its row writes.
    pub chained: bool,
    pub cases: Vec<Case>,
    pub dispatch: Option<Box<compiler::Dispatch>>,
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
    /// Whether a row takes the cells of all its hits in one column.
    pub fn gathers(&self, j: usize) -> bool {
        self.mode == Mode::Collect || self.outputs[j].collect
    }
    /// Whether a row that hit these cases is done with the others.
    pub fn satisfied(&self, hits: &[usize]) -> bool {
        let filled = |j| !self.gathers(j) && self.winners(hits, j).next().is_some();
        !hits.is_empty()
            && match self.mode {
                Mode::Route | Mode::Match => true,
                Mode::Routes | Mode::Collect => false,
                Mode::First => !self.outputs.iter().any(|o| o.collect),
                Mode::Fields => (0..self.outputs.len()).all(filled),
            }
    }
    /// The cells which count for a row that hit these cases.
    pub fn cells<'s>(&'s self, hits: &'s [usize]) -> impl Iterator<Item = (usize, usize)> + 's {
        let all = hits
            .iter()
            .flat_map(|&i| (0..self.outputs.len()).map(move |j| (i, j)));
        all.filter(|&(i, j)| {
            self.cases[i].values[j].is_some()
                && (self.gathers(j) || self.winners(hits, j).next() == Some(i))
        })
    }
    /// What the values of these cases need to be computed first.
    pub fn needs<'s>(&'s self, hits: &'s [usize]) -> impl Iterator<Item = &'s Read> {
        self.cells(hits).flat_map(|(i, j)| &self.cases[i].needs[j])
    }
    /// The cases whose cell in one column counts for a row that hit these.
    pub fn winners<'s>(&'s self, hits: &'s [usize], j: usize) -> impl Iterator<Item = usize> + 's {
        let all = self.gathers(j);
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
    /// The first column with the same field: it is evaluated once for all.
    pub first: usize,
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
pub(super) struct Edge {
    pub from: NodeId,
    /// The links it stands for, of which one is enough.
    pub links: Vec<usize>,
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
    /// For every edge the nodes, last one first, whose outputs can live on in
    /// what it brings and in what an earlier one does, as the trace tells them.
    pub origins: Vec<Vec<NodeId>>,
    /// For every edge the records in what it brings which an earlier one may
    /// have brought as well, under names of their own.
    pub handed: Vec<Handed>,
    pub base: Option<Slot>,
    pub fields: Vec<JoinField>,
    /// The fields every edge writes, in its own order.
    pub orders: Vec<Vec<usize>>,
    /// Whether the fields are in order for rows which came by one edge, and
    /// for those which came by several, if all of them hold every field.
    pub aligned: [bool; 2],
}
impl Join {
    /// Fields which an edge writes in order, up to its last one, stay in order
    /// behind an earlier edge that wrote them too or ended before them.
    pub fn align(&mut self) {
        let mut ends = vec![];
        let mut edges = vec![vec![]; self.fields.len()];
        let mut alone = true;
        for (edge, own) in self.orders.iter().enumerate() {
            let mut end = None;
            for &i in own {
                if edges[i].last() != Some(&edge) {
                    alone &= end < Some(i);
                    edges[i].push(edge);
                    end = Some(i)
                }
            }
            ends.push(end)
        }
        let apart = |(i, edges): (usize, &Vec<usize>)| {
            let before = &ends[..edges.last().map_or(0, |last| last + 1)];
            before.iter().filter(|&&end| end >= Some(i)).count() == edges.len()
        };
        self.aligned = [alone, alone && edges.iter().enumerate().all(apart)]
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
    /// Another list which the result replaces, unless they are equal.
    pub older: Option<Slot>,
}
/// The parts of a result which can be the very records that it is merged over,
/// each before those inside of it.
#[derive(Default)]
pub(super) struct Handed(pub Vec<HandedRecord>);
pub(super) struct HandedRecord {
    /// Its place in the result, and the slot there.
    pub path: Box<str>,
    pub own: Slot,
    /// Where it was first, unless it is another record in any case. The row
    /// tells which it is.
    pub origins: Option<Vec<HandedOrigin>>,
}
/// Where a record was, whether only the records inside of it are the same, and
/// the places where a record makes that so too.
pub(super) struct HandedOrigin {
    pub slot: Slot,
    pub inner: bool,
    pub over: Vec<(Slot, Vec<Box<str>>)>,
}
impl HandedRecord {
    fn key(&self) -> &str {
        self.path.split('.').next().unwrap_or_default()
    }
    fn within(&self, place: &str) -> bool {
        let rest = self.path.strip_prefix(place);
        rest.is_some_and(|rest| rest.starts_with('.'))
    }
    /// The records it may have been, and whether only those inside are the same.
    fn origins<'s, 'a>(
        &'s self,
        data: &'s Storage<'a>,
        row: usize,
    ) -> impl Iterator<Item = (Cell<'a>, bool)> + 's {
        let origins = self.origins.iter().flatten();
        let record = move |(s, path): &(Slot, Vec<Box<str>>)| {
            let place = path.iter().fold(data.at(*s, row), |v, key| v.field(key));
            place.is_record()
        };
        let origins = origins.map(move |v| {
            let inner = v.inner || v.over.iter().any(record);
            (data.at(v.slot, row), inner)
        });
        origins.filter(|(v, _)| v.is_record())
    }
    /// What it still holds of where it was, if a null makes that count, and
    /// whether that is all of it.
    fn origin<'a>(&self, data: &Storage<'a>, row: usize) -> (Option<Cell<'a>>, bool) {
        let own = data.at(self.own, row);
        if !own.keeps_null() {
            return (None, own.is_record());
        }
        let origins: Vec<_> = self.origins(data, row).collect();
        if origins.iter().any(|(v, inner)| !inner && v.equals(&own)) {
            return (Some(own), true);
        }
        if self.path.is_empty() {
            let mut inner = own.fields();
            inner.retain(|(_, v)| !origins.is_empty() && v.keeps_null());
            if inner.is_empty() {
                return (None, false);
            }
            let inner = inner.into_iter();
            let inner = inner.map(|(k, v)| (k.as_str().into(), v.into()));
            return (Some(Variable::from_object(inner.collect()).into()), false);
        }
        let origins: Vec<_> = origins.into_iter().map(|(v, _)| v).collect();
        (Some(Self::kept(&own, &origins).into()), false)
    }
    /// The records inside of a new one which are the same in an origin. Only a
    /// null can tell, so all others are looked into.
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn kept(own: &Cell, origins: &[Cell]) -> Variable {
        let kept = own.fields().into_iter().filter_map(|(key, v)| {
            let v = Some(v).filter(Cell::is_record)?;
            let below = origins.iter().map(|origin| origin.field(&key));
            let below: Vec<_> = below.filter(Cell::is_record).collect();
            let nulls = v.any_field(|_, v| v.is_null());
            let kept = match nulls && below.iter().any(|origin| origin.equals(&v)) {
                true => v.into(),
                false => Self::kept(&v, &below),
            };
            Some((key.as_str().into(), kept))
        });
        Variable::from_object(kept.collect())
    }
}
impl Handed {
    /// What the result, or one of its fields, holds as it was. The first record
    /// can be the whole of it, in which all that is not listed is the same.
    pub fn at<'a>(&self, data: &Storage<'a>, row: usize, field: Option<&Step>) -> Option<Cell<'a>> {
        let (whole, records) = match self.0.split_first() {
            Some((whole, records)) if whole.path.is_empty() => (Some(whole), records),
            _ => (None, &self.0[..]),
        };
        let whole = whole.filter(|v| v.origins.is_some());
        let (records, mut record) = match field {
            Some(step @ Step::Field(key)) => {
                let key = key.as_str();
                let start = records.partition_point(|v| v.key() < key);
                let len = records[start..].partition_point(|v| v.key() == key);
                let own = whole.map(|v| data.at(v.own, row).project(step));
                (&records[start..][..len], own.filter(Cell::is_record))
            }
            _ => {
                let (own, same) = whole.map_or((None, false), |v| v.origin(data, row));
                if same {
                    return own;
                }
                (records, own)
            }
        };
        let place = field.map_or(0, |_| records.first().map_or(0, |v| v.key().len()));
        let mut known: Option<&str> = None;
        for v in records {
            if known.is_some_and(|known| v.within(known)) {
                continue;
            }
            let (origin, same) = v.origin(data, row);
            known = same.then_some(&*v.path).or(known);
            let Some(origin) = origin else {
                continue;
            };
            record = match (&v.path[place..], record) {
                ("", _) => Some(origin),
                (path, all) => {
                    let all = all.map_or_else(Variable::empty_object, Variable::from);
                    let path = path.trim_start_matches('.');
                    let next = all.dot_insert_detached(path, origin.into());
                    Some(next.unwrap_or(all).into())
                }
            }
        }
        record
    }
    /// Whether a merge keeps a null in one of its records, which it would drop
    /// without knowing where that comes from.
    pub fn nulls(&self, data: &Storage, row: usize) -> bool {
        let mut without: Option<&str> = None;
        self.0.iter().filter(|v| !v.path.is_empty()).any(|v| {
            if without.is_some_and(|place| v.within(place)) {
                return false;
            }
            let own = data.observe(v.own, row);
            let mut origins = v.origins.iter().flatten();
            let held = own.is_record();
            if held && !origins.any(|v| data.observe(v.slot, row).is_record()) {
                return false;
            }
            without = Some(&v.path);
            held && own.keeps_null()
        })
    }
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
    /// The arms of a switch which lead here, as several may have the same id.
    pub arms: Option<Vec<bool>>,
}
impl Link {
    pub fn admits(&self, hits: &[usize]) -> bool {
        let arms = self.arms.as_ref();
        arms.is_none_or(|arms| hits.iter().any(|&i| arms[i]))
    }
}
pub(super) struct Graph {
    /// The first of several nodes with effects which others can see.
    pub serial: Option<usize>,
    pub nodes: Vec<Node>,
    pub entry: usize,
    pub links: Vec<Link>,
    /// The links into each node, and out of it.
    pub into: Vec<Vec<usize>>,
    pub out: Vec<Vec<usize>>,
    pub courses: Courses<Walk>,
    pub result: Slot,
    pub value: Slot,
    pub exports: Vec<Patch>,
    /// How the rows of the last nodes come together, unless all of them end
    /// at the same one.
    pub end: Option<(Vec<Edge>, Join)>,
    pub history: bool,
}
impl Graph {
    pub fn free(&self) -> bool {
        let mut effects = self.nodes.iter().filter(|n| n.effects > 0);
        effects.all(|n| n.op.free())
    }
    /// Whether its result can hold parts of its input as they were.
    pub fn hands_on(&self) -> bool {
        let mut trail = vec![false; self.nodes.len()];
        for (i, node) in self.nodes.iter().enumerate().rev() {
            let mut next = self.out[i].iter().map(|&l| trail[self.links[l].to]);
            let on = i == self.entry || node.hands_on();
            trail[i] = on && (self.out[i].is_empty() || next.any(|on| on))
        }
        trail[self.entry]
    }
    /// Whether the result is a finished record, without null fields.
    pub fn merged(&self) -> bool {
        self.end.as_ref().is_some_and(|(_, join)| join.fresh)
    }
    pub fn output(&self, data: &Storage, row: usize, omit: &[&str]) -> Variable {
        match self.merged() {
            true => data.read(self.result, row, Some(omit)).materialize(),
            false => data.merged(self.result, row, Some(omit)),
        }
    }
}
impl Node {
    pub fn in_turn(&self) -> bool {
        let select = self.select.as_ref().is_some_and(|e| e.draws());
        self.effects > 0 && self.op.in_turn() || self.effects > 1 && select || self.op.stores()
    }
    pub fn patched(&self) -> bool {
        matches!(self.publish, Publish::Fields(_))
    }
    pub fn carries(&self) -> bool {
        self.attrs.pass_through || matches!(&self.op, Op::Output(None)) || self.routes()
    }
    /// Whether its output can hold parts of its input as they were. Functions,
    /// tables and most expressions make all they return.
    pub fn hands_on(&self) -> bool {
        let back = self.each.is_some() || self.attrs.input_field == self.attrs.output_path;
        let same = |a: &Assignment| {
            let place = || a.target.path.split('.');
            let mut leaks = a.leaks().iter().filter(|v| v.at.is_empty());
            leaks.any(|v| !v.listed && !v.merged && v.from.iter().map(|k| k.as_str()).eq(place()))
        };
        let returns = match &self.op {
            Op::Call(Child::Linked(g)) => g.hands_on(),
            Op::Assign(list) => back && list.iter().any(same),
            op => matches!(op, Op::Call(_) | Op::Custom | Op::Output(_)),
        };
        self.carries() || returns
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
    pub handed: Handed,
    pub changes: Option<Vec<Step>>,
    /// The quoted path of the part of its input it works on, if it selects
    /// nothing but plain fields.
    pub scope: Option<Box<str>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct BlockId(pub usize);
pub(super) struct Policy {
    pub entry: Name,
    pub schema: Arc<EvalArtifact>,
    pub goals: Vec<Name>,
    pub required: Vec<Required>,
    /// Every step of the required paths once, by record.
    pub asked: Vec<(Slot, Vec<Slot>)>,
    pub roots: Vec<BlockId>,
    pub blocks: Vec<Block>,
    pub ranks: Vec<usize>,
    pub courses: Courses<Demand>,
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
    pub entity_name: Name,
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
    /// Fields of the parent which the items write, in the same form.
    pub lifts: Vec<(Slot, Slot, Slot)>,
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
impl Read {
    pub fn blocks(&self) -> impl DoubleEndedIterator<Item = usize> + '_ {
        self.writers.iter().map(|id| id.0)
    }
}
