mod observe;
mod record;
pub use observe::{Diagnostics, Entry, Journal, Submission};
mod demand;
mod dynamic;
mod execution;
mod history;
mod host;
mod javascript;
mod matching;
mod paths;
mod scheduler;
use super::{
    compiler, lane, Arc, Assign, Bindings, Block, Body, Bytecode, Cache, Cell, Child, Column,
    Condition, Each, Edge, EntityList, EvaluationError, EvaluationOptions, Expr, ExprId, Failure,
    Graph, Host, Input, IsolateError, Join, JoinField, Kinds, Member, Mode, Name, Node, Op, Output,
    Patch, Policy, Program, Publish, Read, Required, Script, Sharing, Slot, Slots, Step, Storage,
    Switch, Target, Trace, Used, ValueRef, Variable, View,
};
use crate::decision_graph::cleaner::VariableCleaner;
use crate::model::DecisionNodeKind as Kind;
use crate::nodes::NodeHandlerExtensions;
use crate::policy::EvaluationError as PolicyError;
use matching::Picks;
use paths::Paths;
use record::{Executions, Items, Note, Notes};
use smallvec::SmallVec;
use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::time::Instant;
use zen_expression::context::{EvaluationContext, RuntimeOptions};
use zen_expression::lane::rows::BySlot;

pub struct Session<'a> {
    pub(super) plan: &'a Program,
    pub(super) frame: Frame<'a>,
    rows: Vec<usize>,
    pub(super) diagnostics: Option<Diagnostics>,
    journal: Option<Journal>,
}

struct Context<'s> {
    evaluation: &'s Rc<EvaluationContext>,
    history: Option<&'s dyn history::History>,
    steps: bool,
    options: EvaluationOptions,
    host: Option<&'s Host>,
    children: Option<&'s Cache>,
    /// What the requests of an ordered phase keep until it ends.
    request: &'s mut Option<HashMap<usize, NodeHandlerExtensions>>,
    realms: &'s mut javascript::Realms,
    metrics: Option<&'s mut Diagnostics>,
    journal: Option<&'s mut Journal>,
}

/// A value for each row from the first to the last of some rows in order.
#[derive(Default, Clone)]
struct PerRow<T> {
    first: usize,
    list: SmallVec<[T; 1]>,
}
impl<T: Default + Clone> PerRow<T> {
    fn over(rows: &[usize]) -> Self {
        let first = rows.first().map_or(0, |&r| r);
        let len = rows.last().map_or(0, |&r| r + 1 - first);
        let list = SmallVec::from_elem(T::default(), len);
        Self { first, list }
    }
    fn cover(&mut self, rows: &[usize]) {
        let (Some(&first), Some(&last)) = (rows.first(), rows.last()) else {
            return;
        };
        if self.list.is_empty() {
            self.first = first
        }
        let before = self.first.saturating_sub(first);
        self.list.insert_many(0, vec![T::default(); before]);
        self.first -= before;
        let len = self.list.len().max(last + 1 - self.first);
        self.list.resize_with(len, T::default)
    }
    fn get(&self, row: usize) -> Option<&T> {
        self.list.get(row.checked_sub(self.first)?)
    }
    fn get_mut(&mut self, row: usize) -> Option<&mut T> {
        self.list.get_mut(row.checked_sub(self.first)?)
    }
}
impl<T> std::ops::Index<usize> for PerRow<T> {
    type Output = T;
    fn index(&self, row: usize) -> &T {
        &self.list[row - self.first]
    }
}
impl<T> std::ops::IndexMut<usize> for PerRow<T> {
    fn index_mut(&mut self, row: usize) -> &mut T {
        &mut self.list[row - self.first]
    }
}

pub(super) struct Frame<'a> {
    pub(super) data: Storage<'a>,
    vm: lane::Runner<'a>,
    members: Vec<demand::Members<'a>>,
    pub(super) errors: Vec<Option<Failure>>,
    pub(super) traces: Vec<Trace>,
    notes: Notes,
    children: Vec<Box<Frame<'a>>>,
    origins: Vec<usize>,
    failed: usize,
}

impl<'a> Session<'a> {
    pub(super) fn new(plan: &'a Program) -> Self {
        Self {
            plan,
            frame: Frame::new(&plan.slots),
            rows: Vec::new(),
            diagnostics: None,
            journal: None,
        }
    }
    pub fn enable_diagnostics(&mut self, enabled: bool) {
        self.diagnostics = enabled.then(Diagnostics::default)
    }
    pub fn diagnostics(&self) -> Option<&Diagnostics> {
        self.diagnostics.as_ref()
    }
    /// Note the nodes each row reached and the rules it matched. The full
    /// trace of a row comes from running it again with the same options.
    pub fn enable_journal(&mut self, enabled: bool) {
        self.journal = enabled.then(Journal::default)
    }
    pub fn journal(&self) -> Option<&Journal> {
        self.journal.as_ref()
    }
    pub async fn run(&mut self, input: impl Into<View<'a, 'a>>, options: EvaluationOptions) {
        let evaluation = RuntimeOptions {
            now: options.now,
            timezone: options.timezone,
            seed: options.seed,
        };
        let evaluation = if options.trace {
            evaluation.seeded()
        } else {
            evaluation
        };
        let evaluation = Rc::new(evaluation.start());
        let input = input.into();
        let n = input.len();
        self.journal = self.journal.take().map(|_| Journal::default());
        let mut cx = Context {
            evaluation: &evaluation,
            history: None,
            steps: self.plan.steps,
            options,
            host: self.plan.host.as_ref(),
            children: self.plan.host.as_ref().map(|h| &h.children),
            request: &mut None,
            realms: &mut javascript::Realms::new(n),
            metrics: self.diagnostics.as_mut(),
            journal: self.journal.as_mut(),
        };
        if let Some(d) = &mut cx.metrics {
            **d = Diagnostics {
                references: self.plan.slots.references,
                ..Default::default()
            }
        }
        self.rows.clear();
        self.rows.extend(0..n);
        let f = &mut self.frame;
        f.reset(n, options.trace);
        f.instrument(&mut cx);
        f.data.bind_view(Slot::ROOT, input);
        if self.plan.slots.references {
            f.write(Slot::ROOT, &self.rows, |data, r| {
                data.observe(Slot::ROOT, r).copied().into()
            })
        }
        if let Body::Policy(p) = &self.plan.body {
            f.admit(p, &mut cx);
            self.rows.retain(|&i| f.live(i));
        }
        match &self.plan.body {
            _ if self.rows.is_empty() => {}
            Body::Graph(g) => f.graph(g, &self.rows, 0, &mut cx).await,
            Body::Policy(p) => f.policy(p, &self.rows, &mut cx),
        }
        if self.plan.slots.references {
            self.rows.retain(|&r| f.live(r));
            f.build(self.plan.result_slot(), &self.rows, |data, r| {
                let result = data.observe(self.plan.result_slot(), r).materialize();
                if matches!(self.plan.body, Body::Graph(_)) {
                    VariableCleaner::new().clean(&result)
                }
                (!result.endless()).then_some(result)
            })
        }
        let policy = matches!(self.plan.body, Body::Policy(_));
        let mut spare = Default::default();
        if f.traces.is_empty() {
            return;
        }
        let head = Trace::head(policy, &evaluation);
        let first = evaluation.options.seed.expect("seeded if traced");
        for (row, trace) in f.traces.iter_mut().enumerate() {
            let seed = first.wrapping_add(row as u64);
            trace.finish(policy, &head, seed, &mut spare)
        }
    }
}

impl Context<'_> {
    fn fresh(&self) -> NodeHandlerExtensions {
        self.host
            .expect("graph extensions")
            .extensions(Default::default(), self.evaluation)
    }
    fn extensions(&mut self, request: usize) -> NodeHandlerExtensions {
        let fresh = self.fresh();
        match self.request {
            Some(known) => known.entry(request).or_insert(fresh).clone(),
            None => fresh,
        }
    }
    /// How many requests take their turns at once.
    fn together(&self, free: bool) -> usize {
        if free {
            self.options.network_concurrency.get()
        } else {
            1
        }
    }
    // An enclosing ordered phase already owns the extension state in
    // nested calls.
    fn enter(&mut self, serial: bool) -> bool {
        if !serial || self.request.is_some() {
            return false;
        }
        *self.request = Some(HashMap::new());
        true
    }
    fn leave(&mut self, opened: bool) {
        if opened {
            *self.request = None
        }
    }
}

impl<'a> Frame<'a> {
    fn new(layout: &'a Slots) -> Self {
        Self {
            data: Storage::new(layout, 0),
            vm: lane::Runner::new(),
            members: vec![],
            errors: vec![],
            traces: vec![],
            notes: Notes::default(),
            children: vec![],
            origins: vec![],
            failed: 0,
        }
    }
    fn reset(&mut self, n: usize, trace: bool) {
        self.children
            .extend(self.members.drain(..).rev().map(|m| m.frame));
        self.data.clear(n);
        self.failed = 0;
        self.errors.clear();
        self.errors.resize_with(n, || None);

        self.origins.clear();
        self.notes.take();
        self.traces.truncate(if trace { n } else { 0 });
        if trace {
            self.traces.iter_mut().for_each(Trace::clear);
            self.traces.resize_with(n, Trace::default);
        }
    }
    fn instrument(&mut self, cx: &mut Context) {
        self.vm.enable_diagnostics(cx.metrics.is_some());
    }
    fn changed(&mut self, slot: Slot) {
        for members in &mut self.members {
            members.release(self.data.layout(), slot);
        }
    }
    fn take_child(&mut self) -> Box<Self> {
        self.children
            .pop()
            .unwrap_or_else(|| Box::new(Self::new(self.data.layout())))
    }
    /// The items of a list as rows, with the offsets and the row of each, and
    /// the rows without a list. A record can stand for the only item.
    fn open(
        &mut self,
        list: Slot,
        item: Slot,
        rows: &[usize],
        single: bool,
        cx: &mut Context,
    ) -> (Box<Self>, Vec<usize>, Vec<usize>, Vec<(usize, Cell<'a>)>) {
        let mut child = self.take_child();
        let mut items = self.data.spread(list, rows, single);
        let (offsets, absent) = (std::mem::take(&mut items.offsets), items.absent.clone());
        let mut parents = Column::parents(&offsets, rows.iter().copied());
        let singles = absent.iter().filter(|(_, v)| single && v.is_record());
        parents.extend(singles.map(|(r, _)| *r));
        child.start_child(self, &parents, cx);
        child.data.adopt(item, &self.data, list, items);
        (child, offsets, parents, absent)
    }
    /// Take one row for each of these rows of the parent.
    fn start_child(&mut self, parent: &Frame<'_>, rows: &[usize], cx: &mut Context) {
        self.reset(rows.len(), cx.options.trace);
        self.instrument(cx);
        self.origins.extend(rows.iter().map(|&r| parent.origin(r)))
    }
    fn origin(&self, row: usize) -> usize {
        self.origins.get(row).copied().unwrap_or(row)
    }
    fn live(&self, row: usize) -> bool {
        self.errors[row].is_none()
    }
    fn lively<'r>(&self, mut rows: Cow<'r, [usize]>) -> Cow<'r, [usize]> {
        if self.failed > 0 {
            rows.to_mut().retain(|&r| self.live(r))
        }
        rows
    }
    fn fail(&mut self, row: usize, error: EvaluationError) {
        if self.live(row) {
            self.errors[row] = Some(Box::new(error));
            self.failed += 1
        }
    }
    /// Give each row the first error among its items.
    fn raise(&mut self, items: &mut Self, spans: impl Iterator<Item = (usize, Range<usize>)>) {
        if items.failed == 0 {
            return;
        }
        for (r, span) in spans {
            if let Some(error) = items.errors[span].iter_mut().find_map(Option::take) {
                self.fail(r, *error)
            }
        }
    }
    fn publish(&mut self, target: Slot, out: Box<Output<'a>>) {
        self.changed(target);
        self.data.set(target, out)
    }
    fn scatter(&mut self, slot: Slot, rows: &[usize], out: Box<Output<'a>>) {
        self.changed(slot);
        self.data.commit(slot, rows, out)
    }
    fn write(
        &mut self,
        target: Slot,
        rows: &[usize],
        get: impl FnMut(&Storage<'a>, usize) -> Cell<'a>,
    ) {
        self.changed(target);
        self.data.write(target, rows, get)
    }
    /// Write what is put together from records. A row fails if a record in it
    /// contains itself so that there is no end to that.
    fn build(
        &mut self,
        target: Slot,
        rows: &[usize],
        mut get: impl FnMut(&Storage<'a>, usize) -> Option<Variable>,
    ) {
        let mut endless = vec![];
        self.write(target, rows, |data, r| match get(data, r) {
            Some(v) => v.into(),
            None => {
                endless.push(r);
                Cell::Missing
            }
        });
        for r in endless {
            self.fail(r, EvaluationError::DepthLimitExceeded)
        }
    }
    fn copy(&mut self, target: Slot, source: Slot, rows: &[usize]) {
        self.changed(target);
        self.data.copy(target, source, rows)
    }
}

#[derive(Clone, Copy)]
enum Site<'b> {
    Node(&'b Node),
    Policy(&'b Block),
    Quiet,
}
impl Site<'_> {
    fn error(&self, e: &Expr, source: IsolateError) -> Option<EvaluationError> {
        Some(match self {
            Site::Quiet => return None,
            Site::Node(n) => n.error(if n.select.as_ref().is_some_and(|v| std::ptr::eq(v, e)) {
                format!("Failed to evaluate expression: {source}")
            } else {
                format!("Failed to evaluate expression: \"{}\"", e.source)
            }),
            Site::Policy(b) => EvaluationError::Policy(PolicyError::ExpressionFailed {
                policy_path: b.owner.policy_path.clone(),
                block_id: b.owner.block_id.clone(),
                expression: e.source.clone(),
                source,
                partial_trace: None,
            }),
        })
    }
}
impl Node {
    fn error(&self, message: impl Into<Box<dyn std::error::Error>>) -> EvaluationError {
        EvaluationError::NodeError {
            node_id: self.model.id.clone(),
            trace: None,
            source: message.into(),
        }
    }
}
