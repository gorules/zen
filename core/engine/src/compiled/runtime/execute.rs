use super::bindings::{Argument, ArgumentView, Binding, FrameInput, WriterSelection};
use super::kernel::{Hits, Picks};
use super::observation::{Probes, View};
use super::plan::{
    Commit, Forward, History, Input, Intake, Items, Memo, Partition, Predicates, Protection,
    Publication, Receiver, ResultView, Targets, Waves,
};
use super::*;
use crate::compiled::census::Census;
use std::future::Future;
use std::pin::Pin;
use std::time::Instant;
use zen_expression::context::EvaluationContext;
use zen_expression::lane::LaneRunner;

pub(crate) struct External {
    pub input: Variable,
    pub history: Variable,
    pub context: EvaluationContext,
    pub batch: EvaluationContext,
    pub depth: usize,
    pub trace: bool,
}
pub(crate) type HostResult = Result<(Variable, Option<Variable>), Reason>;
pub(crate) type PendingMany<'a> = Pin<Box<dyn Future<Output = Vec<HostResult>> + 'a>>;
pub(crate) type Pending<'a> = Pin<Box<dyn Future<Output = HostResult> + 'a>>;

// Restricted to opaque external services. The interface cannot schedule
// instructions, access registers, or interpret an ordinary operation.
pub(crate) trait Host {
    // Hosts can omit their own injected metadata from observations. Apply
    // this projection before freezing a mutable value, while identity is known.
    fn project_trace(&self, value: Variable) -> Variable {
        value
    }

    fn injected(&self, _history: &Variable) -> bool {
        false
    }

    fn invoke(&mut self, site: Site, request: External) -> Pending<'_>;
    fn invoke_many(&mut self, site: Site, requests: Vec<External>) -> PendingMany<'_> {
        Box::pin(async move {
            let mut results = Vec::with_capacity(requests.len());
            for request in requests {
                results.push(self.invoke(site, request).await);
            }
            results
        })
    }
}
pub(crate) struct Closed;
impl Host for Closed {
    fn invoke(&mut self, _: Site, _: External) -> Pending<'_> {
        Box::pin(async { Err(Reason::Message(Arc::from("no host service bound"))) })
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Options {
    pub trace: bool,
    pub enhanced: bool,
    pub depth: usize,
    pub max_depth: usize,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            trace: false,
            enhanced: false,
            depth: 0,
            max_depth: 64,
        }
    }
}

pub(crate) struct Run<'a> {
    view: View<'a>,
    writer_scope: Option<bindings::Scope>,
    pub data: Data<'a>,
    pub failures: Faults,
    pub events: Vec<Vec<Event<'a>>>,
    pub laned: usize,
    pub hosted: usize,
}

struct VM<'p, 'a> {
    program: &'p Program,
    host: &'p mut dyn Host,
    runner: LaneRunner,
    options: Options,
    watch_cache: bool,
    separate: bool,
    registers: registers::Scratch<'a>,
    frames: smallvec::SmallVec<[Storage<'a>; 1]>,
    errors: scratch::Rows<Option<Failure>>,
    traces: scratch::Rows<Vec<Event<'a>>>,
    // Writer visitation is scoped to a single request, including siblings.
    seen: ahash::HashMap<Id, Vec<bool>>,
    roots: usize,
    laned: usize,
    hosted: usize,
}

#[derive(Clone, Copy)]
enum Entry<'s> {
    Root {
        normalized: bool,
    },
    // The caller has already guarded this complete interval, if present.
    // Entry and exit copies cannot change the input layout before it runs.
    Child {
        rejected: Option<proof::RegisterCall>,
        returns: &'s [bindings::Return],
    },
    Writer,
}

// The asynchronous alternative is selected before issuing any work. In
// particular a host future that yields is resumed, never discarded or retried.
enum Started<'s, 'a> {
    Ready(Run<'a>),
    Pending(Pin<Box<dyn Future<Output = Run<'a>> + 's>>),
}

impl Program {
    pub fn tileable(&self, entry: Id) -> bool {
        // Local writes are request-private. A service can retain state
        // between calls and observe their order across an entire batch.
        !self.functions[entry.0].effects.host
    }

    pub async fn run<'a>(
        &self,
        entry: Id,
        input: Data<'a>,
        context: &EvaluationContext,
        options: Options,
        host: &mut dyn Host,
    ) -> Run<'a> {
        self.run_with_history(entry, input, context, options, host, None, false)
            .await
    }

    pub async fn run_with_history<'a>(
        &self,
        entry: Id,
        input: Data<'a>,
        context: &EvaluationContext,
        options: Options,
        host: &mut dyn Host,
        history: Option<Data<'a>>,
        normalized: bool,
    ) -> Run<'a> {
        #[cfg(test)]
        super::inspect::enter(self, entry);
        // Diagnostic probes are a subset of tracing, including in nested
        // calls and imported writers. Select their bindings consistently.
        let options = Options {
            enhanced: options.trace && options.enhanced,
            ..options
        };
        let intake = self.functions[entry.0].intake;
        let isolate = match intake {
            Intake::Read | Intake::Watch => false,
            Intake::Root => input.root().is_some(),
            Intake::Isolate => true,
        };
        let mut vm = VM {
            registers: Default::default(),
            frames: Default::default(),
            errors: scratch::Rows::new("failure storage allocated", "failure storage reused"),
            traces: scratch::Rows::new("event storage allocated", "event storage reused"),
            #[cfg(test)]
            separate: crate::compiled::controls::Controls::get().separate_blocks,
            #[cfg(not(test))]
            separate: false,
            watch_cache: isolate || matches!(intake, Intake::Watch),
            program: self,
            host,
            runner: LaneRunner::new().with_graph_inputs(true, options.trace),
            options,
            seen: ahash::HashMap::default(),
            roots: input.rows,
            laned: 0,
            hosted: 0,
        };
        let input = if isolate {
            let boundary = identity::Boundary::new(&input, history.as_ref());
            FrameInput::writable(input, boundary)
        } else {
            FrameInput::Borrowed(input)
        };
        let mut run = vm
            .enter(
                entry,
                input,
                context,
                Entry::Root { normalized },
                options.depth,
                None,
                history,
                None,
                None,
                View::default(),
                &|_, _, _| false,
            )
            .await;
        run.laned = vm.laned;
        run.hosted = vm.hosted;
        run
    }

    pub fn run_sync<'a>(
        &self,
        entry: Id,
        input: Data<'a>,
        context: &EvaluationContext,
        options: Options,
    ) -> Run<'a> {
        let mut host = Closed;
        let mut task = std::pin::pin!(self.run(entry, input, context, options, &mut host));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        match task.as_mut().poll(&mut cx) {
            std::task::Poll::Ready(output) => output,
            std::task::Poll::Pending => unreachable!("a closed program cannot suspend"),
        }
    }
}

struct Value<'a> {
    view: View<'a>,
    data: Data<'a>,
    // None denotes the complete parent selection.
    active: Option<Rc<[bool]>>,
    hits: Option<Hits>,
}

impl Value<'_> {
    fn reached(&self, row: usize, arm: Option<usize>) -> bool {
        self.active.as_ref().is_none_or(|a| a[row])
            && arm.is_none_or(|a| self.hits.as_ref().is_some_and(|h| h.row(row).contains(&a)))
    }
}

// Dense frames and waves use local ordinals. Only APIs which really
// require a row vector (routing, sparse commits, effect boundaries) expand
// it, at most once for all consumers of that selection.
#[derive(Clone)]
enum Rows {
    All(usize, Rc<std::cell::OnceCell<Rc<[usize]>>>),
    Picked(Rc<[usize]>),
}

impl Rows {
    fn all(n: usize) -> Self {
        Self::All(n, Rc::default())
    }

    fn len(&self) -> usize {
        match self {
            Self::All(n, _) => *n,
            Self::Picked(rows) => rows.len(),
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn row(&self, i: usize) -> usize {
        match self {
            Self::All(..) => i,
            Self::Picked(rows) => rows[i],
        }
    }

    fn iter(&self) -> impl ExactSizeIterator<Item = usize> + '_ {
        (0..self.len()).map(|i| self.row(i))
    }

    fn selected(&self) -> Option<&Rc<[usize]>> {
        match self {
            Self::All(..) => None,
            Self::Picked(rows) => Some(rows),
        }
    }

    fn indices(&self) -> &Rc<[usize]> {
        match self {
            Self::All(n, indices) => indices.get_or_init(|| {
                Census::domain("list wave positions", *n, size_of::<usize>());
                (0..*n).collect()
            }),
            Self::Picked(rows) => rows,
        }
    }

    fn pick<'a>(&self, data: &Data<'a>) -> Data<'a> {
        match self {
            Self::All(..) => data.clone(),
            Self::Picked(rows) => data.pick(rows),
        }
    }

    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::All(n, _), Self::All(m, _)) => n == m,
            _ => self.iter().eq(other.iter()),
        }
    }
}

impl FromIterator<usize> for Rows {
    fn from_iter<I: IntoIterator<Item = usize>>(rows: I) -> Self {
        Self::Picked(rows.into_iter().collect())
    }
}

// Only a fault makes a dense register interval sparse. Keep survivors
// in local coordinates until publication or the child's graph ending.
struct Issued<'a> {
    output: Data<'a>,
    view: View<'a>,
    survivors: Option<Rc<[usize]>>,
}

pub(super) fn joined<'a>(input: Data<'a>, view: &mut View<'a>) -> Data<'a> {
    if view.present() && (input.nulls.is_some() || input.root().is_some()) {
        *view = view.joined(false);
    }
    input.into_join()
}

struct Cached<'a> {
    view: View<'a>,
    rows: Rows,
    result: Data<'a>,
    events: Vec<Rc<[Event<'a>]>>,
    // Only effectful callers need to watch the actual argument handles.
    arguments: Option<Data<'a>>,
}

impl Cached<'_> {
    fn observes(&self, row: usize, rows: usize, ids: &identity::Handles) -> bool {
        let index = if self.rows.len() == rows {
            row
        } else if let Ok(index) = self.rows.indices().binary_search(&row) {
            index
        } else {
            return false;
        };
        let touches = |data: &Data<'_>| identity::observes(data, index, None, ids);
        self.arguments.as_ref().is_some_and(touches) || touches(&self.result)
    }
}

// A projected writer can hide a live alias. Query its caller in that
// caller's coordinates, without widening the argument or copying its slots.
type Observer<'s> = &'s dyn Fn(usize, &str, &identity::Handles) -> bool;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Isolation {
    Redirect,
    Invalidate,
}

// Only cleared storage may be lent to another activation. Root mappings,
// observation views, writer indices and alias observers stay on the stack
// of their own invocation even when a host suspends execution.
#[derive(Default)]
struct Storage<'a> {
    slots: Vec<Option<Value<'a>>>,
    cached: Vec<Option<Cached<'a>>>,
    terminal: Vec<bool>,
    mask: Vec<bool>,
    hidden: ahash::HashSet<(usize, Slot)>,
}

struct Frame<'a, 's> {
    observer: Observer<'s>,
    returns: &'s [bindings::Return],
    pc: usize,
    normalized: bool,
    boundary: Option<identity::Boundary<'a>>,
    // Field positions belong to the activation, independent of selected rows.
    writer_scope: Option<bindings::Scope>,
    watch: bool,
    all: Rows,
    terminal: Vec<bool>,
    receivers: Arc<[Key]>,
    mask: Vec<bool>,
    hidden: ahash::HashSet<(usize, Slot)>,
    slots: Vec<Option<Value<'a>>>,
    cached: Vec<Option<Cached<'a>>>,
    memo_width: usize,
    failures: Faults,
    events: Vec<Vec<Event<'a>>>,
    history: Data<'a>,
    inherited: Option<Data<'a>>,
    roots: Option<Rc<[usize]>>,
    depth: usize,
}

impl<'a> Frame<'a, '_> {
    fn observed(
        &self,
        parent: &Data<'a>,
        local: usize,
        row: usize,
        dst: Option<Slot>,
        path: &str,
        ids: &identity::Handles,
    ) -> bool {
        (self.observer)(row, path, ids)
            || self.boundary.as_ref().is_some_and(|b| b.pending(row, ids))
            || self
                .cached
                .iter()
                .flatten()
                .any(|c| c.observes(row, self.all.len(), ids))
            || identity::observes(parent, local, Some(path), ids)
            || self.slots.iter().enumerate().any(|(slot, value)| {
                value.as_ref().is_some_and(|v| {
                    identity::observes(&v.data, row, (Some(Slot(slot)) == dst).then_some(path), ids)
                })
            })
            || identity::observes(&self.history, row, None, ids)
            || self
                .inherited
                .as_ref()
                .is_some_and(|h| identity::observes(h, row, None, ids))
    }

    fn prepare_members(
        &self,
        parent: &mut Data<'a>,
        at: &Rows,
        step: &LinkedStep,
        proof: &proof::Member,
    ) -> Option<usize> {
        let target = proof.bind(parent)?;
        let index = target.slot;
        if let Some(records) = Domain::promote(&target, |i, ids| {
            self.observed(
                parent,
                i,
                at.row(i),
                Some(step.action.dst),
                target.path(),
                ids,
            )
        }) {
            *parent.fields.leaf_mut(index) = records;
        }
        Some(index)
    }

    fn prepare(&mut self, parent: &mut Data<'a>, at: &Rows, step: &LinkedStep) {
        use Isolation::{Invalidate, Redirect};
        let paths = &step.access.writes;
        match &step.plan.protection {
            Protection::Read => {}
            Protection::Local(targets) => self.protect(parent, at, None, paths, *targets, Redirect),
            Protection::Child { selector, callee } => {
                let (local, nested) = paths.split_at(step.access.selector);
                self.protect(parent, at, None, local, *selector, Redirect);
                self.protect(parent, at, None, nested, *callee, Invalidate);
            }
            Protection::Members(proof) => {
                if let Some(index) = self.prepare_members(parent, at, step, proof) {
                    let leaf = &parent.fields[index].1;
                    // Only exceptional parents retain writable shells.
                    if !Domain::fields_only(leaf) {
                        let positions: Vec<_> = (0..leaf.len())
                            .filter(|&i| {
                                leaf.origin(i)
                                    .is_some_and(|(base, _)| !Domain::fields_only(base))
                            })
                            .collect();
                        self.protect(
                            parent,
                            at,
                            Some(&positions),
                            &paths[..1],
                            Targets::Fields,
                            Redirect,
                        );
                    }
                } else {
                    // A projected path may be backed by an opaque ancestor.
                    self.protect(parent, at, None, paths, Targets::Fields, Redirect);
                }
            }
        }
    }

    // Isolate after routing, gating and writer visitation. Rewrite live
    // aliases before the first possible write. No instruction is replayed.
    fn protect(
        &mut self,
        parent: &mut Data<'a>,
        at: &Rows,
        positions: Option<&[usize]>,
        paths: &[effects::Target],
        targets: Targets,
        isolation: Isolation,
    ) {
        let history = targets == Targets::IncludingHistory;
        if targets == Targets::None
            || (self.boundary.is_none() || isolation == Isolation::Invalidate)
                && self.cached.is_empty()
        {
            return;
        }
        let candidates = identity::Candidates::new(parent, paths);
        if !history && candidates.empty() {
            return;
        }
        let mut changes = identity::Changes::default();
        for position in 0..positions.map_or(at.len(), <[usize]>::len) {
            let i = positions.map_or(position, |p| p[position]);
            let row = at.row(i);
            let mut ids = candidates.targets(i);
            if history {
                ids.extend(identity::handles(&self.history, row));
                if let Some(inherited) = &self.inherited {
                    ids.extend(identity::handles(inherited, row));
                }
            }
            if ids.is_empty() {
                continue;
            }
            for entry in &mut self.cached {
                let Some(cache) = entry else { continue };
                if cache.observes(row, self.all.len(), &ids) {
                    Census::domain("invalidated child", cache.rows.len(), 0);
                    *entry = None;
                }
            }
            if let Some(boundary) = self
                .boundary
                .as_ref()
                .filter(|_| isolation == Isolation::Redirect)
            {
                boundary.external(row, &mut ids);
                changes.add(i, row, ids);
            }
        }
        self.redirect(parent, None, changes);
    }

    fn redirect(
        &mut self,
        parent: &mut Data<'a>,
        domain: Option<&mut Domain<'a>>,
        mut changes: identity::Changes,
    ) {
        changes.apply(parent, true);
        if let Some(domain) = domain {
            changes.items(domain);
        }
        for value in self.slots.iter_mut().flatten() {
            changes.apply(&mut value.data, false);
        }
        changes.apply(&mut self.history, false);
        if let Some(inherited) = &mut self.inherited {
            changes.apply(inherited, false);
        }
        if let Some(boundary) = &self.boundary {
            boundary.record(changes);
        }
    }

    fn returned(
        &mut self,
        parent: &mut Data<'a>,
        mut domain: Option<&mut Domain<'a>>,
        at: &Rows,
        selected: &Rows,
        redirects: Option<identity::Redirects>,
    ) {
        let Some(redirects) = redirects else { return };
        for mut changes in redirects.borrow_mut().drain(..) {
            changes.ascend(at.indices(), selected.indices());
            self.redirect(parent, domain.as_deref_mut(), changes);
        }
    }

    fn positions(&self, count: usize) -> Rows {
        if self.all.len() == count {
            self.all.clone()
        } else {
            Rows::all(count)
        }
    }

    fn get(&self, id: Slot) -> &Value<'a> {
        self.slots[id.0].as_ref().expect("unbound operand")
    }

    // Dense operations can lend their failure slots straight to Lane.
    // Only sparse or mapped work needs a separate coordinate space.
    fn take_failures(&mut self, count: usize, pool: &mut scratch::Rows<Option<Failure>>) -> Faults {
        if count == self.all.len() {
            debug_assert!(!self.failures.any());
            std::mem::take(&mut self.failures)
        } else {
            pool.acquire(count)
        }
    }

    fn finish_failures(
        &mut self,
        at: &Rows,
        mut errors: Faults,
        step: &LinkedStep,
        stages: &[LinkedStep],
        pool: &mut scratch::Rows<Option<Failure>>,
    ) {
        if !matches!(step.action.op, Op::Demand(_)) {
            errors.visit(|error| Self::locate(error, step, stages));
        }
        self.restore_failures(at, errors, pool);
    }

    fn locate(error: &mut Failure, step: &LinkedStep, stages: &[LinkedStep]) {
        error.site = error.site.or(step.observation.site());
        if let Some(stage) = stages.get(error.stage) {
            error.site = stage.observation.site();
            error.stage = 0;
        }
    }

    fn restore_failures(
        &mut self,
        at: &Rows,
        mut errors: Faults,
        pool: &mut scratch::Rows<Option<Failure>>,
    ) {
        if self.failures.is_empty() {
            self.failures = errors;
        } else {
            errors.transfer(|i, error| self.failures.record(at.row(i), || error));
            pool.release(errors);
        }
    }

    fn terminate(&mut self, at: &Rows) {
        if self.terminal.is_empty() {
            self.terminal.resize(self.all.len(), false);
        }
        for r in at.iter() {
            self.terminal[r] = self.failures[r].is_none();
        }
    }

    fn active(&self, value: &Value<'a>, arm: Option<usize>) -> Rows {
        let n = self.all.len();
        if !self.failures.any()
            && self.terminal.is_empty()
            && self.mask.is_empty()
            && value.active.is_none()
            && arm.is_none()
        {
            self.all.clone()
        } else {
            (0..n)
                .filter(|&r| {
                    self.failures[r].is_none()
                        && (self.terminal.is_empty() || !self.terminal[r])
                        && (self.mask.is_empty() || self.mask[r])
                        && value.reached(r, arm)
                })
                .collect()
        }
    }

    fn masked<'p>(
        &mut self,
        branch: &'p registers::Branch,
        code: &'p [Instruction],
        host: Option<&dyn Host>,
        scratch: &mut registers::Scratch<'a>,
    ) -> Option<registers::Masked<'p, 'a>> {
        let (src, ownership) = code[0].step.plan.input.direct();
        let active = self.active(self.get(src), None);
        let value = self.slots[src.0].as_mut()?;
        let live = branch.bind(
            code,
            &mut value.data,
            || active.indices().clone(),
            host,
            value.view.clone(),
            scratch,
        )?;
        if ownership.transfers() {
            self.slots[src.0] = None;
        }
        Some(live)
    }

    fn gather(
        &mut self,
        step: &LinkedStep,
        fields: Option<&bindings::Projection>,
    ) -> (Rows, Data<'a>, View<'a>) {
        let n = self.all.len();
        let input = step.plan.input;
        let direct = match input {
            Input::Slot(id, access) | Input::Join(id, access) => Some((id, None, access)),
            Input::Arm(id, arm, access) => Some((id, Some(arm), access)),
            _ => None,
        };
        if let Some((id, arm, access)) = direct {
            let Some(value) = &self.slots[id.0] else {
                return (Rows::all(0), Data::empty(0), View::default());
            };
            let at = self.active(value, arm);
            let mut view = value.view.pick(at.selected());
            let mut data = if at.len() == n
                && access.transfers()
                && self.mask.is_empty()
                && (fields.is_none() || matches!(step.plan.protection, Protection::Read))
            {
                let mut taken = self.slots[id.0].take().unwrap().data;
                if arm.is_some() {
                    Census::domain("branch input transferred", n, 0);
                }
                if let Some(fields) = fields {
                    taken.retain_fields(fields);
                    Census::domain("call transferred fields", taken.fields.len(), 0);
                }
                taken
            } else if let Some(fields) = fields {
                fields.bind(&value.data, at.selected())
            } else if at.len() == n {
                value.data.clone()
            } else {
                at.pick(&value.data)
            };
            if !matches!(input, Input::Slot(..)) {
                // Both paths above projected before the single-edge join.
                // Normalizing a null or a scalar adds no named fields.
                data = joined(data, &mut view);
            }
            return (at, data, view);
        }
        let edges = match &step.action.src {
            Source::Join(e) | Source::Ending(e) => e,
            _ => unreachable!(),
        };
        let ending = matches!(input, Input::Sink(..) | Input::Endings);
        if let Input::Sink(slot, ownership) = input {
            if let Some(value) = self.slots[slot.0]
                .as_ref()
                .filter(|_| !self.failures.any() && self.hidden.is_empty())
            {
                if value.active.is_none()
                    || value.data.root().is_none() && value.data.nulls.is_none()
                {
                    let active = value.active.clone();
                    let view = value.view.joined(true);
                    let early = ownership.transfers()
                        && value.data.root().is_none()
                        && value.data.nulls.is_none()
                        && matches!(step.action.op, Op::Copy);
                    let mut data = if ownership.transfers() {
                        let mut data = self.slots[slot.0].take().unwrap().data;
                        if let Some(fields) = fields.filter(|_| early) {
                            let width = data.fields.len();
                            data.retain_fields(fields);
                            Census::domain("ending fields omitted", width - data.fields.len(), 0);
                        }
                        data.into_ending()
                    } else {
                        Data::join(std::slice::from_ref(&value.data), true)
                    };
                    if let Some(fields) = fields.filter(|_| !early) {
                        data.retain_fields(fields);
                    }
                    if let Some(active) = &active {
                        let rows: Vec<_> = (0..n).filter(|&r| active[r]).collect();
                        data.restrict(&rows);
                    }
                    return (self.all.clone(), data, view);
                }
            }
        }
        // Rows with equal predecessors share a projection. Merge them in
        // edge order then return to one selection before the next instruction.
        let mut groups = ahash::HashMap::<Vec<Slot>, (Vec<usize>, Vec<usize>)>::default();
        let mut rows = Vec::new();
        let mut key = Vec::with_capacity(edges.len());
        for r in 0..n {
            if self.failures[r].is_some() {
                continue;
            }
            if !ending
                && (!self.terminal.is_empty() && self.terminal[r]
                    || !self.mask.is_empty() && !self.mask[r])
            {
                continue;
            }
            key.clear();
            key.extend(
                edges
                    .iter()
                    .filter(|e| {
                        self.slots[e.slot.0]
                            .as_ref()
                            .is_some_and(|v| v.reached(r, e.arm))
                            && (!ending || !self.hidden.contains(&(r, e.slot)))
                    })
                    .map(|e| e.slot),
            );
            if key.is_empty() && !ending && !edges.is_empty() {
                continue;
            }
            let (at, to) = match groups.get_mut(&key) {
                Some(group) => group,
                None => groups.entry(key.clone()).or_default(),
            };
            at.push(r);
            to.push(rows.len());
            rows.push(r);
        }
        let mut projections = Vec::with_capacity(groups.len());
        let mut view = View::default();
        for (ids, (at, to)) in groups {
            if ids.is_empty() {
                continue;
            }
            let at: Rc<[_]> = at.into();
            let to: Rc<[_]> = to.into();
            if self.get(ids[0]).view.present() {
                let views = ids
                    .iter()
                    .map(|&id| (self.get(id).view.pick(Some(&at)), None))
                    .collect();
                view.scatter(&to, View::join(views, ending));
            }
            let parts: Vec<_> = ids
                .into_iter()
                .map(|id| self.get(id).data.pick(&at))
                .collect();
            projections.push((to, Data::join(&parts, ending)));
        }
        // Multi-edge inputs must merge by rank before projection.
        let mut data = Data::projections(rows.len(), projections);
        if let Some(fields) = fields {
            data.retain_fields(fields);
        }
        (Rows::Picked(rows.into()), data, view)
    }

    fn put(
        &mut self,
        dst: Slot,
        inplace: bool,
        rows: &Rows,
        data: Data<'a>,
        view: View<'a>,
        hits: Option<Hits>,
    ) {
        let n = self.all.len();
        let all = rows.len() == n;
        let mut data = data;
        for key in self.receivers.iter() {
            data.expose(key);
        }
        if !self.mask.is_empty() && !inplace {
            // Multiple cohorts may reach this destination at different
            // times. Each row publishes at most once.
            if let Some(value) = self.slots[dst.0].as_mut() {
                if rows.is_empty() {
                    return;
                }
                value.view.scatter(rows.indices(), view);
                value.data.scatter(rows.indices(), data);
                let active = Rc::make_mut(value.active.as_mut().expect("disjoint selections"));
                for r in rows.iter() {
                    active[r] = true;
                }
                if let Some(hits) = hits {
                    hits.scatter(&mut value.hits, n, rows.iter());
                }
                return;
            }
        }
        let mut presence = if inplace && !all {
            self.get(dst).active.clone()
        } else {
            None
        };
        let data = if all {
            data
        } else {
            let mut result = if inplace {
                self.get(dst).data.clone()
            } else {
                Data::empty(n)
            };
            result.scatter(rows.indices(), data);
            if !inplace {
                let mut active = vec![false; n];
                for r in rows.iter() {
                    active[r] = true;
                }
                presence = Some(active.into());
            }
            result
        };
        let hits = if all {
            hits
        } else {
            let mut full = None;
            if let Some(hits) = hits {
                hits.scatter(&mut full, n, rows.iter());
            }
            full
        };
        let view = if all || !view.present() {
            view
        } else {
            let mut base = if inplace {
                self.get(dst).view.clone()
            } else {
                View::default()
            };
            base.scatter(rows.indices(), view);
            base
        };
        self.slots[dst.0] = Some(Value {
            view,
            data,
            active: presence,
            hits,
        });
    }
}

struct Selection<'a> {
    data: Data<'a>,
    domain: Option<Domain<'a>>,
}

impl<'a> Selection<'a> {
    fn select(
        step: &LinkedStep,
        parent: &mut Data<'a>,
        frame: &Frame<'a, '_>,
        at: &Rows,
        ctx: &EvaluationContext,
        runner: &mut LaneRunner,
        scratch: &mut registers::Scratch<'a>,
        options: Options,
        linked: Option<&bindings::Call>,
        failures: &mut Faults,
    ) -> Data<'a> {
        let trace = options.trace;
        let rows = parent.rows;
        let argument = linked.map_or(Argument::Keep, |c| c.argument);
        let source = if step.plan.selector_history {
            let history = at.pick(&frame.history);
            Some(parent.local(Arc::from("$nodes"), history.materialize_field("")))
        } else if matches!(argument, Argument::Bind | Argument::Fork) {
            linked
                .and_then(|c| c.arguments.as_ref())
                .map(|fields| fields.bind(parent, None))
        } else {
            None
        };
        let selected = match &step.action.select {
            None => source.unwrap_or_else(|| match argument {
                Argument::Move => std::mem::replace(parent, Data::empty(rows)),
                _ => parent.clone(),
            }),
            Some(Selector::Path(program)) | Some(Selector::List { program, .. }) => {
                let source = source.as_ref().unwrap_or(parent);
                let path = match &step.action.select {
                    Some(Selector::List { path, .. }) => path.as_ref(),
                    _ => program.path().expect("linked path"),
                };
                // A missing member on a record can be defaulted. An array
                // in place of that record is a Lane receiver fault. Bind
                // only the exceptional rows to scopes before any calls.
                if let Some(root) = source.root() {
                    let exceptional: Vec<_> = (0..source.rows)
                        .filter(|&r| root.read().shape(r).irregular())
                        .collect();
                    if !exceptional.is_empty() {
                        let mut kernel =
                            Kernel::new(ctx, runner, failures, trace, options.enhanced);
                        kernel.bind_eval(
                            program,
                            source,
                            Some(&exceptional),
                            usize::MAX,
                            false,
                            true,
                        );
                    }
                }
                source.select_path(path, linked.map(|call| &call.selector))
            }
            Some(Selector::Expr(program)) => {
                let mut kernel = Kernel::new(ctx, runner, failures, trace, options.enhanced);
                let source = source.as_ref().unwrap_or(parent);
                kernel.bind(step, source, scratch);
                let item = kernel
                    .eval(program, source, None, usize::MAX, false)
                    .remove(0);
                kernel.release(scratch);
                Data::one(Arc::from(""), item)
            }
        };
        match &step.action.map {
            Some(map)
                if map.path.is_empty()
                    && selected.fields.len() == 1
                    && selected.root().is_some() =>
            {
                selected
            }
            Some(map) => Data::one("".into(), selected.materialize_field(&map.path)),
            None => selected,
        }
    }

    fn open(
        step: &LinkedStep,
        parent: &Data<'a>,
        selected: Data<'a>,
        call: Option<&bindings::Call>,
        failures: &mut Faults,
        inspection: domain::Inspection<'_>,
    ) -> Self {
        let item_fields = call.and_then(|c| c.items.as_ref());
        let mut domain = if let Some(map) = &step.action.map {
            let borrow = match step.plan.items {
                Items::Collect { borrow } | Items::Patch { borrow, .. } => borrow,
                _ => false,
            };
            let input = selected.root().expect("list operand");
            let (mut d, mut invalid) = Domain::open_fields(
                input,
                map.singleton,
                inspection,
                borrow,
                step.proof
                    .member
                    .as_ref()
                    .and_then(|proof| proof.bind(parent)),
            );
            if let Some(Selector::List { empty, fields, .. }) = &step.action.select {
                if *empty {
                    invalid.retain(|&i| {
                        if input.null(i) {
                            d.allow_empty(i);
                            false
                        } else {
                            true
                        }
                    });
                }
                if !fields.is_empty() {
                    let fields = call.and_then(|c| c.list_fields.as_ref()).unwrap_or(fields);
                    d.items = Data::from_fields(
                        d.items.rows,
                        fields
                            .iter()
                            .map(|(dst, src)| {
                                (dst.clone(), d.items.materialize_field(src).explicit())
                            })
                            .collect(),
                    );
                }
                Census::movement("bound list", d.items.rows, 0);
            }
            // The patch and the original item must share object receivers.
            // Their roots are distinct, even if a child forwards its input.
            if matches!(step.plan.items, Items::Patch { .. }) {
                d.items.fork_fields(false, item_fields);
            }
            for r in invalid {
                failures.record(r, || Failure::new(0, Reason::InvalidList));
            }
            Some(d)
        } else {
            None
        };
        if let (Some(map), Some(d)) = (&step.action.map, &mut domain) {
            let data = if call.is_some_and(|c| c.take_items) {
                let count = d.items.rows;
                Census::domain("call transferred items", count, 0);
                std::mem::replace(&mut d.items, Data::empty(count))
            } else if let Some(fields) = item_fields {
                fields.bind(&d.items, None)
            } else {
                Selection::bind(map, parent, d)
            };
            Selection { data, domain }
        } else {
            Selection {
                data: selected,
                domain: None,
            }
        }
    }

    // The clock, zone and site labels are shared by the activation. Only
    // streams (including transitive calls and hosts) need row coordinates.
    // Build those for the live wave, never for skipped siblings.
    fn location(
        &self,
        ctx: &EvaluationContext,
        step: &LinkedStep,
        wave: &Rows,
    ) -> EvaluationContext {
        if let Some(domain) = &self.domain {
            match step.plan.waves {
                Waves::ParentStreams => {
                    Census::domain("list parent streams", wave.len(), size_of::<usize>());
                    return ctx.picked(wave.iter().map(|i| domain.offsets.owner(i)).collect());
                }
                Waves::ItemStreams => {}
                _ => return ctx.clone(),
            }
            let items: Vec<_> = wave
                .iter()
                .map(|i| {
                    let parent = domain.offsets.owner(i);
                    (parent, i - domain.range(parent).start)
                })
                .collect();
            Census::domain(
                "list item streams",
                items.len(),
                2 * size_of::<(usize, usize)>(),
            );
            return ctx.items(&items);
        }
        if wave.len() == self.data.rows {
            ctx.clone()
        } else {
            ctx.picked(wave.indices().clone())
        }
    }

    fn history(&self, history: &Data<'a>, at: &Rows, wave: &Rows) -> Data<'a> {
        match &self.domain {
            Some(domain) if wave.len() == self.data.rows => domain.parents(&at.pick(history)),
            None if wave.len() == self.data.rows => at.pick(history),
            _ => history.pick(&wave.iter().map(|i| at.row(self.owner(i))).collect()),
        }
    }

    // Resolve local snapshot fields before broadcasting parent rows. A
    // whole scope can observe the key and its insertion position without
    // reading any value through it. Keep that local even on empty history.
    fn local_history(
        &self,
        step: &LinkedStep,
        history: &Data<'a>,
        at: &Rows,
        wave: &Rows,
    ) -> crate::compiled::leaf::Leaf<'a> {
        use crate::compiled::leaf::Leaf;
        match &step.plan.history {
            History::KeyOnly => {
                Census::domain("history key only", wave.len(), 0);
                return Leaf::nulls(wave.len());
            }
            History::Fields(plan) if wave.len() == self.data.rows => {
                if let Some(projected) = plan.project(history, at.selected()) {
                    Census::domain("history projected parents", projected.rows, 0);
                    let bound = match &self.domain {
                        Some(domain) => domain.parents(&projected),
                        None => projected,
                    };
                    return bound.private().materialize_field("");
                }
            }
            _ => {}
        }
        // Ordered object assembly can write through an earlier alias
        // before reading history. Lane detaches at each DollarInsert.
        let history = self.history(history, at, wave);
        Census::domain("history full rows", history.rows, 0);
        match step.plan.history {
            History::Live => history.materialize_field(""),
            _ => history.private().materialize_field(""),
        }
    }

    // A sparse wave can be much smaller than the parent selection. A
    // complete wave checks parents once, skipping entire failed spans.
    fn live(&self, batch: &Rows, failures: &Faults) -> Rows {
        if !failures.any() {
            return batch.clone();
        }
        if let Rows::Picked(rows) = batch {
            let live = |i| failures[self.owner(i)].is_none();
            if rows.iter().all(|&i| live(i)) {
                return batch.clone();
            }
            return rows.iter().copied().filter(|&i| live(i)).collect();
        }
        if let Some(domain) = &self.domain {
            if failures
                .iter()
                .enumerate()
                .any(|(r, error)| error.is_some() && !domain.range(r).is_empty())
            {
                return (0..failures.len())
                    .filter(|&r| failures[r].is_none())
                    .flat_map(|r| domain.range(r))
                    .collect();
            }
        } else {
            return (0..batch.len())
                .filter(|&i| failures[i].is_none())
                .collect();
        }
        batch.clone()
    }

    fn batches(&self, frame: &Frame<'_, '_>, step: &LinkedStep) -> smallvec::SmallVec<[Rows; 1]> {
        let n = self.data.rows;
        let waves = match (&self.domain, step.plan.items) {
            (Some(d), Items::Named(Receiver::Candidate, _)) if d.independent() => Waves::Together,
            (Some(d), Items::Named(Receiver::Candidate, _)) if d.items.root().is_some() => {
                Waves::Ordered
            }
            _ => step.plan.waves,
        };
        let batches: smallvec::SmallVec<[Rows; 1]> = match (&self.domain, waves) {
            (Some(d), Waves::Ordered | Waves::ParentStreams | Waves::ItemStreams) => {
                let mut waves = Vec::<Vec<usize>>::new();
                for (i, (_, idx)) in d.offsets.pairs().enumerate() {
                    if idx >= waves.len() {
                        waves.resize_with(idx + 1, Vec::new);
                    }
                    waves[idx].push(i);
                }
                waves.into_iter().map(|w| Rows::Picked(w.into())).collect()
            }
            (Some(d), Waves::Conflicts) => {
                let batches = d.conflicts(&step.access.items);
                if batches.is_empty() {
                    smallvec::SmallVec::from_buf([frame.positions(n)])
                } else {
                    batches.into_iter().map(Rows::Picked).collect()
                }
            }
            _ => smallvec::SmallVec::from_buf([frame.positions(n)]),
        };
        #[cfg(test)]
        let batches = {
            let c = crate::compiled::controls::Controls::get();
            if (c.row_loops && self.domain.is_some())
                || (c.row_children && matches!(step.action.op, Op::Call(_)))
            {
                batches
                    .iter()
                    .flat_map(|batch| batch.iter())
                    .map(|i| Rows::Picked(Rc::from([i])))
                    .collect()
            } else {
                batches
            }
        };
        batches
    }

    fn publish(
        &mut self,
        step: &LinkedStep,
        mut parent: Data<'a>,
        values: Data<'a>,
        by_row: &mut [Vec<Facts<'a>>],
        enhanced: bool,
        linked: Option<&bindings::Call>,
        projection: Option<&bindings::Return>,
        scope: Option<&mut bindings::Scope>,
        view: &mut View<'a>,
        returned: View<'a>,
        host: &dyn Host,
    ) -> Data<'a> {
        let mut output = match step.plan.items {
            Items::Rows => values,
            Items::Named(receiver, commit) => {
                let d = self.domain.as_mut().unwrap();
                let map = step.action.map.as_ref().unwrap();
                let mut item = self.data.clone();
                if receiver != Receiver::Ordered && !d.staged() {
                    item = commit.apply(item, values);
                    if enhanced {
                        capture(step, &item, None, by_row.iter_mut().flatten().enumerate());
                    }
                }
                d.publish(&mut parent, map, item);
                return parent;
            }
            Items::Patch { .. } => {
                let d = self.domain.as_ref().unwrap();
                Data::one(Arc::from(""), d.collect(d.items.patch(&values)))
            }
            Items::Collect { .. } => {
                Data::one(Arc::from(""), self.domain.as_ref().unwrap().collect(values))
            }
        };
        if view.present() {
            // A mapped return is the collected list. A scalar call retains
            // its whole logical return before projection and any wrapper.
            let raw = match step.plan.view {
                ResultView::Return if returned.present() => returned,
                ResultView::Capture if returned.present() => {
                    returned.collected(self.domain.take().expect("frozen mapped return"))
                }
                ResultView::Parent => view.clone(),
                _ => View::capture(&output, host),
            };
            *view = raw.publish(view, &step.action.publish);
        }
        let named = projection.is_some()
            && step.plan.items == Items::Rows
            && !output.fields.is_empty()
            && output.root().is_none()
            && output.nulls.is_none();
        if let Some(path) = &step.action.publish.path {
            output = if named {
                Census::domain("projected prefix fields", output.fields.len(), 0);
                output.prefix_fields(path, linked)
            } else {
                output.into_prefix(path, linked)
            };
        }
        let visible = linked.and_then(|c| c.visible.as_ref());
        if let Some(visible) = visible.filter(|_| !named) {
            output.retain_fields(visible);
        }
        if linked.is_some() {
            Census::movement("call return fields", output.fields.len(), 0);
            #[cfg(test)]
            inspect::column(inspect::ColumnEvent::CallReturn {
                keys: output.fields.iter().map(|(key, _)| key.clone()).collect(),
                rows: output.rows,
            });
        }
        match step.plan.publication {
            Publication::Patch if view.present() => view.patch(parent, &output, visible),
            Publication::Patch => parent.into_patch(&output),
            Publication::Assign => {
                assign(&mut parent, &output, scope);
                parent
            }
            Publication::Replace | Publication::PassUnlessEnhanced | Publication::Written => output,
            Publication::Pass | Publication::PatchStages => unreachable!("separate publication"),
        }
    }

    fn bind(map: &Map, parent: &Data<'a>, domain: &Domain<'a>) -> Data<'a> {
        match map.name {
            Some(_) => domain.named(parent, map),
            None => domain.items.clone(),
        }
    }

    fn owner(&self, i: usize) -> usize {
        self.domain.as_ref().map_or(i, |d| d.offsets.owner(i))
    }
    fn update(&mut self, map: Option<&Map>, parent: &Data<'a>) {
        self.data = match (map, &self.domain) {
            (Some(m), Some(d)) => Self::bind(m, parent, d),
            _ => parent.clone(),
        }
    }
}

impl Commit {
    fn apply<'a>(self, mut item: Data<'a>, values: Data<'a>) -> Data<'a> {
        match self {
            Self::Written => values,
            Self::Assign => {
                assign(&mut item, &values, None);
                item
            }
        }
    }
}

impl Instruction {
    fn accepts(&self, fusion: &Fusion, frame: &Frame<'_, '_>) -> bool {
        use plan::Forwarding;
        if fusion.guard == Forward::Direct {
            return true;
        }
        let source = &frame.get(self.step.plan.input.direct().0).data;
        let plan = fusion.forwarding.bind(&source.fields, || {
            let Op::Compute(c) = &self.step.action.op else {
                unreachable!("fused computation")
            };
            match fusion.guard {
                Forward::Direct => Forwarding::Direct,
                Forward::Members | Forward::Promote => self
                    .step
                    .proof
                    .member
                    .as_ref()
                    .and_then(|member| member.slot(source))
                    .map_or(Forwarding::Separate, Forwarding::Members),
                Forward::Dotted | Forward::Patch => {
                    // An existing ancestor can be scalar, null or shared.
                    // A patch must also account for any visible subtree.
                    if source.root().is_some()
                        || c.outputs.iter().any(|key| {
                            source.fields.ancestor(key, false).is_some()
                                || fusion.guard == Forward::Patch
                                    && source.fields.within(key).is_some()
                        })
                    {
                        Forwarding::Separate
                    } else {
                        Forwarding::Direct
                    }
                }
            }
        });
        let accepted = match &*plan {
            Forwarding::Direct => true,
            Forwarding::Separate => false,
            Forwarding::Members(slot) => Domain::can_forward(&source.fields[*slot].1),
        };
        if !accepted {
            layout::count("forwarding rejected", 1);
        }
        accepted
    }
}

#[derive(Clone, Copy)]
enum Trace<'p> {
    Off,
    Site(Site),
    Region(&'p observation::ProbePlan),
}

impl<'a> VM<'_, 'a> {
    // This function (and the immediate poll) is synchronous, so the child
    // future is never part of its parent's future. Keep unbounded recursion,
    // host suspension and large builds on the indirect path. The stack limit
    // accounts for the whole remaining closure, including demands, rather
    // than assuming that call depth also bounds the writer graph.
    #[inline(never)]
    fn activate<'s>(
        &'s mut self,
        id: Id,
        input: FrameInput<'a>,
        context: &'s EvaluationContext,
        entry: Entry<'s>,
        depth: usize,
        roots: Option<Rc<[usize]>>,
        history: Option<Data<'a>>,
        failures: Option<Faults>,
        writer_scope: Option<bindings::Scope>,
        view: View<'a>,
        observer: Observer<'s>,
    ) -> Started<'s, 'a> {
        use super::effects::Activation;
        let activation = self.program.functions[id.0].effects.activation;
        let task = self.enter(
            id,
            input,
            context,
            entry,
            depth,
            roots,
            history,
            failures,
            writer_scope,
            view,
            observer,
        );
        let bytes = std::mem::size_of_val(&task);
        Census::movement("activation future", 1, bytes);
        let reason = match activation {
            Activation::Ready(levels) if bytes.saturating_mul(levels as usize) <= 64 * 1024 => {
                let label = if matches!(entry, Entry::Writer) {
                    "synchronous writer"
                } else {
                    "synchronous child"
                };
                Census::domain(label, 1, 0);
                let mut task = std::pin::pin!(task);
                let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                return match task.as_mut().poll(&mut cx) {
                    std::task::Poll::Ready(output) => Started::Ready(output),
                    std::task::Poll::Pending => {
                        unreachable!("external operation in a closed activation")
                    }
                };
            }
            Activation::Ready(_) if matches!(entry, Entry::Writer) => "boxed large writer",
            Activation::Ready(_) => "boxed large child",
            Activation::Deep => "boxed deep activation",
            Activation::External => "boxed external activation",
            Activation::Recursive => "boxed recursive activation",
        };
        Census::domain(reason, 1, bytes);
        Started::Pending(Box::pin(task))
    }

    async fn enter(
        &mut self,
        id: Id,
        input: FrameInput<'a>,
        context: &EvaluationContext,
        entry: Entry<'_>,
        depth: usize,
        roots: Option<Rc<[usize]>>,
        history: Option<Data<'a>>,
        failures: Option<Faults>,
        writer_scope: Option<bindings::Scope>,
        view: View<'a>,
        observer: Observer<'_>,
    ) -> Run<'a> {
        let program = self.program;
        let fun = &program.functions[id.0];
        let (input, boundary) = match input {
            FrameInput::Borrowed(data) => {
                Census::domain("borrowed frame arguments", data.rows, 0);
                (data, None)
            }
            FrameInput::Private(data) => (data, None),
            FrameInput::Protected(data, boundary) => {
                Census::domain("protected frame arguments", data.rows, 0);
                (data, Some(boundary))
            }
        };
        let n = input.rows;
        self.registers.plan(fun.scratch.registers);
        Census::movement("vm frame", n, 0);
        let trace = self.options.trace;
        let Storage {
            mut slots,
            cached,
            terminal,
            mask,
            hidden,
        } = self.frames.pop().unwrap_or_default();
        scratch::reserve(
            &mut slots,
            fun.scratch.slots,
            "frame storage allocated",
            "frame storage reused",
        );
        slots.resize_with(fun.scratch.slots, || None);
        let mut frame = Frame {
            observer,
            pc: 0,
            returns: match entry {
                Entry::Child { returns, .. } => returns,
                _ => &[],
            },
            normalized: match entry {
                Entry::Root { normalized } => normalized,
                Entry::Child { .. } => true,
                // A writer can receive fields produced after normalization.
                Entry::Writer => false,
            },
            boundary,
            writer_scope,
            watch: fun.effects.watch,
            all: Rows::all(n),
            receivers: fun.receivers.clone(),
            terminal,
            mask,
            hidden,
            slots,
            cached,
            memo_width: fun.scratch.cached,
            failures: failures.unwrap_or_else(|| self.errors.acquire(n)),
            events: if trace {
                self.traces.take(n)
            } else {
                Vec::new()
            },
            history: Data::empty(n),
            inherited: history,
            roots,
            depth,
        };
        let mut input = input;
        for key in fun.receivers.iter() {
            input.expose(key);
        }
        if frame.writer_scope.is_none() {
            frame.writer_scope = fun
                .writer
                .as_ref()
                .and_then(|w| w.entry(&input, trace, self.options.enhanced));
        }
        let view = if trace && fun.observe_calls && !view.present() {
            View::capture(&input, self.host)
        } else {
            view
        };
        frame.slots[Slot::INPUT.0] = Some(Value {
            view,
            data: input,
            active: None,
            hits: None,
        });
        let separate = self.separate;
        let mut masked = None;
        let mut routes = fun.flow.as_ref().map(|flow| {
            frame.mask.resize(n, false);
            super::flow::Routes::new(flow, n)
        });
        let mut next = 0;
        while next < fun.code.len() {
            let pc = match &mut routes {
                Some(routes) => routes.take(&mut frame.mask).unwrap_or_else(|| {
                    frame.mask.clear();
                    fun.code.len() - 1
                }),
                None => next,
            };
            frame.pc = pc;
            let op = &fun.code[pc];
            // Prove a mapped region on its live input before issuing it.
            // Exceptional rows force separate stages, still sharing packed
            // storage for all other parents.
            if op
                .fusion
                .as_ref()
                .is_some_and(|f| f.guard == Forward::Promote)
                && !frame.failures.any()
                && frame.mask.is_empty()
                && frame.terminal.is_empty()
            {
                let src = op.step.plan.input.direct().0;
                if frame.get(src).active.is_none() {
                    let mut input = frame.slots[src.0].take().unwrap();
                    let Protection::Members(proof) = &op.step.plan.protection else {
                        unreachable!("member region")
                    };
                    let _ = frame.prepare_members(&mut input.data, &frame.all, &op.step, proof);
                    frame.slots[src.0] = Some(input);
                }
            }
            let mut end = pc + 1;
            if !separate && masked.is_none() {
                if let Some(branch) = &op.branch {
                    masked = frame.masked(
                        branch,
                        &fun.code[pc..],
                        trace.then_some(&*self.host),
                        &mut self.registers,
                    );
                    if masked.is_none() {
                        Census::domain("branch shape boundary", n, 0);
                    }
                }
            }
            if let Some(live) = &mut masked {
                let mut kernel = Kernel::new(
                    context,
                    &mut self.runner,
                    &mut frame.failures,
                    trace,
                    self.options.enhanced,
                );
                let done = live.issue(
                    &mut kernel,
                    &mut self.laned,
                    &mut frame.events,
                    Frame::locate,
                );
                if done {
                    let mut view = live.result_view(op.step.action.dst);
                    let (mut data, at) = masked.take().unwrap().publish(&mut self.registers);
                    if op.step.action.terminal {
                        frame.terminate(&Rows::Picked(at.clone()));
                    }
                    if op.step.fork {
                        data.fork(true);
                    }
                    if op.step.action.dst == fun.result && at.len() != n {
                        // A direct return has no downstream consumer to apply
                        // the reach mask. Restrict it here, once at escape.
                        data.restrict(&at);
                    }
                    let active = (at.len() != n).then(|| {
                        if view.present() {
                            let part = view.pick(Some(&at));
                            view = View::default();
                            view.scatter(&at, part);
                        }
                        let mut reached = vec![false; n];
                        for &row in at.iter() {
                            reached[row] = true;
                        }
                        Rc::from(reached)
                    });
                    frame.slots[op.step.action.dst.0] = Some(Value {
                        view,
                        data,
                        active,
                        hits: None,
                    });
                }
            } else if !separate
                && op.block.is_some()
                && !matches!(entry, Entry::Child { rejected: Some(plan), .. } if plan.start() == pc)
                && self.columns(&mut frame, &fun.code[pc..], context)
            {
                end = pc + op.block.as_ref().unwrap().issues.len();
            } else if op
                .fusion
                .as_ref()
                .is_some_and(|f| separate || !op.accepts(f, &frame))
            {
                // Select the schedule before issuing any of its effects.
                for step in op.stages() {
                    self.step(&mut frame, step, context, None).await;
                }
            } else {
                self.step(&mut frame, &op.step, context, op.fusion.as_ref())
                    .await;
            }
            if let Some(routes) = routes.as_mut().filter(|_| !frame.mask.is_empty()) {
                let slots = &frame.slots;
                routes.advance(
                    pc,
                    &frame.failures,
                    |slot, r| slots[slot.0].as_ref().is_some_and(|v| v.reached(r, None)),
                    |slot, r| {
                        slots[slot.0]
                            .as_ref()
                            .filter(|v| v.reached(r, None))?
                            .hits
                            .as_ref()
                            .map(|h| h.row(r))
                    },
                    &mut frame.hidden,
                );
                // Measure retained slot headers separately from payloads.
                // Slots share columns, so counting their buffers here would
                // double-count aliases and borrowed storage.
                if Census::on() {
                    let live = frame.slots.iter().filter(|s| s.is_some()).count();
                    Census::movement("route live slots", live, 0);
                    Census::movement(
                        "route active rows",
                        frame.mask.iter().filter(|&&yes| yes).count(),
                        0,
                    );
                }
                // A different cohort can still read these operands.
                continue;
            }
            for issued in &fun.code[pc..end] {
                for &slot in &issued.release {
                    frame.slots[slot.0] = None;
                    if let Some(item) = frame.cached.get_mut(slot.0) {
                        *item = None;
                    }
                }
            }
            next = end;
        }
        let mut result = frame.slots[fun.result.0].take().expect("function result");
        if let Some(demand) = frame.returns.first().filter(|d| d.ending.is_none()) {
            demand.retain(&mut result.data);
        }
        if !matches!(entry, Entry::Root { .. }) {
            frame.slots.clear();
            frame.cached.clear();
            frame.terminal.clear();
            frame.mask.clear();
            frame.hidden.clear();
            self.frames.push(Storage {
                slots: frame.slots,
                cached: frame.cached,
                terminal: frame.terminal,
                mask: frame.mask,
                hidden: frame.hidden,
            });
        }
        Census::movement("vm return", n, 0);
        Run {
            writer_scope: frame.writer_scope,
            view: result.view,
            data: result.data,
            failures: frame.failures,
            events: frame.events,
            laned: 0,
            hosted: 0,
        }
    }

    fn columns(
        &mut self,
        frame: &mut Frame<'a, '_>,
        code: &[Instruction],
        context: &EvaluationContext,
    ) -> bool {
        let first = &code[0];
        let block = first.block.as_deref().expect("linked block");
        let (src, ownership) = first.step.plan.input.direct();
        let Some(value) = frame.slots[src.0].as_ref() else {
            return false;
        };
        let at = frame.active(value, None);
        let dense = at.len() == frame.all.len();
        let mut scope = frame.writer_scope.take();
        let value = frame.slots[src.0].as_mut().unwrap();
        let Some(bound) = registers::BoundBlock::bind(
            code,
            &mut value.data,
            if dense { None } else { at.selected() },
            ownership,
            scope.as_mut().filter(|_| !frame.failures.any()),
        ) else {
            frame.writer_scope = scope;
            return false;
        };
        let view = value.view.pick(at.selected());
        if dense && ownership.transfers() {
            frame.slots[src.0] = None;
        }
        let last = &bound.code().last().unwrap().step;
        if at.is_empty() {
            let input = bound.into_input();
            frame.writer_scope = scope;
            frame.put(last.action.dst, block.inplace, &at, input, view, None);
            return true;
        }
        let picked = (!dense).then(|| context.picked(at.indices().clone()));
        let mut errors = frame.take_failures(at.len(), &mut self.errors);
        let issued = self.issue_columns(
            bound,
            view,
            picked.as_ref().unwrap_or(context),
            at.selected().map(AsRef::as_ref),
            &mut errors,
            &mut frame.events,
            None,
        );
        frame.writer_scope = scope;
        frame.restore_failures(&at, errors, &mut self.errors);
        frame.put(
            last.action.dst,
            block.inplace,
            &at,
            issued.output,
            issued.view,
            None,
        );
        true
    }

    // Only a bound interval can reach this issuer. Admission and issue
    // cannot disagree about the layout, index, selection or function.
    fn issue_columns(
        &mut self,
        bound: registers::BoundBlock<'_, 'a, '_>,
        mut view: View<'a>,
        context: &EvaluationContext,
        outer: Option<&[usize]>,
        errors: &mut Faults,
        events: &mut [Vec<Event<'a>>],
        demand: Option<&bindings::Return>,
    ) -> Issued<'a> {
        let count = bound.input().rows;
        let code = bound.code();
        debug_assert_eq!(count, errors.len());
        debug_assert!(!errors.any());
        let mut active: Option<Rc<[usize]>> = None;
        let (mut live, mut probes) = bound.open(
            &mut view,
            self.host,
            self.options.trace,
            self.options.enhanced,
            &mut self.registers,
        );
        for (i, op) in code.iter().enumerate() {
            let parts = live.parts(i);
            for n in 0..parts {
                let part = (parts > 1).then_some(n);
                let (step, stages) = match part {
                    Some(n) => (&op.stages()[n], &[][..]),
                    None => (&op.step, op.stages()),
                };
                self.laned += stages.len().max(1);
                if Census::on() {
                    let name = if stages.is_empty() {
                        "vm Compute"
                    } else {
                        "vm Fused"
                    };
                    Census::movement(name, active.as_ref().map_or(count, |rows| rows.len()), 0);
                }
                let start = probes.is_some().then(Instant::now);
                let prior = errors.count();
                let mut kernel = Kernel::new(
                    context,
                    &mut self.runner,
                    errors,
                    probes.is_some(),
                    self.options.enhanced,
                );
                let writes = live.issue(i, part, &mut kernel, active.as_ref());
                drop(kernel);
                if let Some(probes) = &mut probes {
                    probes.compute(
                        events,
                        step,
                        stages,
                        outer,
                        active.as_deref(),
                        None,
                        &writes,
                        errors,
                        &[],
                        start.unwrap().elapsed().as_nanos() as u64,
                    );
                }
                if errors.count() != prior {
                    // Observe the physical stage before rebasing its fault.
                    // A successful issue never walks the error slots. After
                    // a fault, compact only the current live selection.
                    let len = active.as_ref().map_or(count, |rows| rows.len());
                    Census::domain("register failure rows", len, 0);
                    let rows: Rc<[usize]> = (0..len)
                        .filter_map(|i| {
                            let row = active.as_ref().map_or(i, |rows| rows[i]);
                            if let Some(error) = errors.get_mut(row) {
                                Frame::locate(error, step, stages);
                                None
                            } else {
                                Some(row)
                            }
                        })
                        .collect();
                    if rows.is_empty() {
                        live.discard(&mut self.registers);
                        return Issued {
                            output: Data::empty(count),
                            view: View::default(),
                            survivors: Some(rows),
                        };
                    }
                    active = Some(rows);
                }
            }
        }
        let mut output = live.publish(&mut self.registers, demand);
        if code.last().unwrap().step.fork {
            output.fork(true);
        }
        let view = if view.present() {
            probes.unwrap().current()
        } else {
            View::default()
        };
        Issued {
            output,
            view,
            survivors: active,
        }
    }

    // A linked child has one live input and no routing or writer state.
    // Use its caller's failure buffer and the ordinary column issuer. The
    // two graph copies are still distinct observations. Null deletion is
    // later than the visible terminal and belongs to the silent ending.
    fn register_call(
        &mut self,
        issue: proof::RegisterIssue<'_, 'a>,
        demand: Option<&bindings::Return>,
        view: View<'a>,
        context: &EvaluationContext,
        mut failures: Faults,
    ) -> Run<'a> {
        let input = issue.block.input();
        let rows = input.rows;
        Census::domain("register child", rows, 0);
        let mut events = if self.options.trace {
            self.traces.take(rows)
        } else {
            Vec::new()
        };
        if let Some(entry) = issue.entry {
            Self::mark(entry, rows, false);
            self.pass(entry, input, &view, 0..rows, &mut events, None);
        }
        let Issued {
            mut output,
            mut view,
            survivors,
        } = self.issue_columns(
            issue.block,
            view,
            context,
            None,
            &mut failures,
            &mut events,
            demand,
        );
        if let Some((terminal, ending)) = issue.ending {
            let count = survivors.as_ref().map_or(rows, |at| at.len());
            if count != 0 {
                if let Some(at) = &survivors {
                    output = output.pick(at);
                    view = view.pick(Some(at));
                }
                output = joined(output, &mut view);
                Self::mark(terminal, count, false);
                self.pass(
                    terminal,
                    &output,
                    &view,
                    (0..count).map(|i| survivors.as_ref().map_or(i, |at| at[i])),
                    &mut events,
                    None,
                );
                Self::mark(ending, count, false);
                output = output.into_ending();
                view = view.joined(true);
                if let Some(at) = &survivors {
                    let mut all = Data::empty(rows);
                    all.scatter(at, output);
                    output = all;
                    let mut full = View::default();
                    full.scatter(at, view);
                    view = full;
                }
            }
        }
        Run {
            data: output,
            view,
            failures,
            events,
            writer_scope: None,
            laned: 0,
            hosted: 0,
        }
    }

    fn mark(step: &LinkedStep, rows: usize, fused: bool) {
        if Census::on() {
            let operation = match &step.action.op {
                Op::Compute(_) if fused => "vm Fused",
                Op::Compute(_) => "vm Compute",
                Op::Lookup(_) => "vm Lookup",
                Op::Choose(_) => "vm Choose",
                Op::Assert(_) => "vm Assert",
                Op::Copy => "vm Copy",
                Op::Demand(_) => "vm Demand",
                Op::Call(_) if step.action.map.is_some() => "vm MapCall",
                Op::Call(_) => "vm Invoke",
                Op::Host(_) => "vm Host",
                Op::Validate(_) => "vm Validate",
                Op::Fail(_) => "vm Fail",
            };
            Census::movement(operation, rows, 0);
        }
        #[cfg(test)]
        super::inspect::issue(step);
    }

    fn pass(
        &self,
        step: &LinkedStep,
        input: &Data<'a>,
        view: &View<'a>,
        rows: impl Iterator<Item = usize>,
        events: &mut [Vec<Event<'a>>],
        start: Option<Instant>,
    ) {
        if !self.options.trace {
            return;
        }
        let Some(site) = step.observation.site() else {
            return;
        };
        let start = start.unwrap_or_else(Instant::now);
        let before = if !step.observation.full() {
            View::default()
        } else if view.present() {
            view.clone()
        } else {
            View::capture(input, self.host)
        };
        let ns = start.elapsed().as_nanos() as u64;
        for (i, row) in rows.enumerate() {
            observation::push(
                &mut events[row],
                site,
                &before,
                &before,
                i,
                vec![Facts::default()],
                ns,
                false,
            );
        }
    }

    async fn demand(
        &mut self,
        id: Id,
        parent: &mut Data<'a>,
        ctx: &EvaluationContext,
        frame: &mut Frame<'a, '_>,
        at: &Rows,
        selected: &[usize],
        domain: Option<&mut Domain<'a>>,
        failures: &mut Faults,
    ) {
        let seen = self.seen.entry(id).or_default();
        if seen.is_empty() {
            seen.resize(self.roots, false);
        }
        let mut positions = Vec::new();
        let mut keys = Vec::new();
        // Preserve the activation's first fault. Lazy writer traversal is
        // driven by live predicates and prior visits, never by the caller's
        // requested output fields. A demand does not consume call depth.
        for &i in selected {
            let local = at.row(i);
            let row = frame.roots.as_ref().map_or(local, |rows| rows[local]);
            if failures[i].is_none() && !std::mem::replace(&mut seen[row], true) {
                positions.push(i);
                keys.push(row);
            }
        }
        if positions.is_empty() {
            return;
        }
        let positions: Rc<[_]> = positions.into();
        Census::movement("writer visit", positions.len(), 0);
        #[cfg(test)]
        inspect::column(inspect::ColumnEvent::Visit {
            target: id,
            rows: keys.clone(),
        });
        let subset = if positions.len() == parent.rows {
            ctx.clone()
        } else {
            ctx.picked(positions.clone())
        };
        let program = self.program;
        let function = &program.functions[id.0];
        // The writer performs its own copy after its internal gates.
        frame.protect(
            parent,
            at,
            Some(&positions),
            &function.effects.writes,
            function.demand_targets,
            Isolation::Invalidate,
        );
        let (boundary, redirects) = frame
            .boundary
            .as_ref()
            .map(|b| b.child(at.indices(), &positions))
            .unzip();
        let dense = domain.is_none()
            && at.len() == frame.all.len()
            && data::identity(parent.rows, &positions);
        let writer = function.writer.as_deref().and_then(|writer| {
            writer.admit(
                parent,
                self.options.trace,
                self.options.enhanced,
                frame.writer_scope.as_mut(),
            )
        });
        // A full-domain demand within a projected writer can transfer
        // its environment. Only a change of domain or an independently
        // bound projection needs a second publication on the way back.
        let transfer = dense
            && frame.writer_scope.as_ref().is_some_and(|s| !s.entry)
            && writer.is_some_and(|scope| scope.shares(parent));
        let argument = if transfer {
            Census::domain("writer transfer", parent.rows, 0);
            std::mem::replace(parent, Data::empty(positions.len()))
        } else if let Some(writer) = writer {
            writer.bind(parent, &positions, frame.writer_scope.as_mut())
        } else {
            Census::movement("writer full view", parent.fields.len(), 0);
            parent.pick(&positions)
        };
        let scope = if transfer {
            frame.writer_scope.take()
        } else {
            writer.map(|w| w.scope(&argument))
        };
        let mut result = match self.activate(
            id,
            FrameInput::writable(argument, boundary),
            &subset,
            Entry::Writer,
            frame.depth,
            Some(keys.into()),
            None,
            None,
            scope,
            View::default(),
            &|row, path, ids| {
                let local = positions[row];
                // The predicates have already opened these items. A writer
                // that replaces their shells would leave the arm values
                // reading stale receivers after the parent is published.
                domain.as_deref().is_some_and(|d| {
                    d.range(local)
                        .any(|item| identity::observes(&d.items, item, None, ids))
                }) || frame.observed(parent, local, at.row(local), None, path, ids)
            },
        ) {
            Started::Ready(result) => result,
            Started::Pending(task) => task.await,
        };
        frame.returned(
            parent,
            domain,
            at,
            &Rows::Picked(positions.clone()),
            redirects,
        );
        if transfer {
            *parent = result.data;
            frame.writer_scope = result.writer_scope;
        } else if let Some(writer) = writer {
            writer.publish(parent, &positions, result.data, frame.writer_scope.as_mut());
        } else {
            parent.scatter(&positions, result.data);
        }
        result
            .failures
            .transfer(|i, err| failures.record(positions[i], || err));
        self.errors.release(result.failures);
        for (i, events) in result.events.drain(..).enumerate() {
            let target = &mut frame.events[at.row(positions[i])];
            if target.is_empty() {
                *target = events;
            } else {
                target.extend(events);
            }
        }
        self.traces.recycle(result.events);
    }

    async fn step(
        &mut self,
        frame: &mut Frame<'a, '_>,
        step: &LinkedStep,
        context: &EvaluationContext,
        fusion: Option<&Fusion>,
    ) {
        let stages: &[LinkedStep] = fusion.map_or(&[], |f| f.stages.as_slice());
        let trace = self.options.trace;
        let mut capture = match (trace, fusion) {
            (false, _) => Trace::Off,
            (true, Some(region)) => Trace::Region(&region.probes),
            (true, None) => step.observation.site().map_or(Trace::Off, Trace::Site),
        };
        let observe = matches!(capture, Trace::Site(_));
        let (linked, candidate) = match &step.binding {
            Binding::Call(call) => (Some(call.binding(trace, self.options.enhanced)), None),
            Binding::Writer(activation, writer) => (None, Some((*activation, writer.as_ref()))),
            Binding::None => (None, None),
        };
        if frame.failures.any() {
            if let Some(scope) = &mut frame.writer_scope {
                scope.invalidate();
            }
        }
        let writer = candidate.and_then(|(activation, writer)| {
            if activation == WriterSelection::Sparse && !frame.failures.any() {
                return None;
            }
            let data = &frame.slots[step.action.dst.0].as_ref().unwrap().data;
            writer.admit(
                data,
                trace,
                self.options.enhanced,
                frame.writer_scope.as_mut(),
            )
        });
        let (mut at, mut parent, mut view) = if let Some(writer) = writer {
            let value = frame.slots[step.action.dst.0].as_ref().unwrap();
            let mut at = frame.active(value, None);
            if let Some(key) = &step.action.gate {
                let gate = frame
                    .writer_scope
                    .as_mut()
                    .and_then(|s| s.refresh(&value.data))
                    .map_or_else(
                        || value.data.read(key),
                        |index| value.data.indexed_probe(index.slot(key)),
                    );
                at = at.iter().filter(|&r| !gate.null(r)).collect();
            }
            let data = writer.bind(&value.data, at.indices(), frame.writer_scope.as_mut());
            (at, data, View::default())
        } else {
            let inherited = frame.returns;
            let fields = inherited
                .first()
                .filter(|d| d.ending == Some(frame.pc))
                .map(|d| d.fields.as_ref())
                .or_else(|| linked.and_then(bindings::Call::gather));
            frame.gather(step, fields)
        };
        if let Some(key) = step.action.gate.as_ref().filter(|_| writer.is_none()) {
            let gate = parent.read(key);
            let kept: Rc<[usize]> = (0..parent.rows).filter(|&i| !gate.null(i)).collect();
            view = view.pick(Some(&kept));
            parent = parent.pick(&kept);
            at = kept.iter().map(|&i| at.row(i)).collect();
        }
        if at.is_empty() {
            if writer.is_none() {
                frame.put(
                    step.action.dst,
                    step.plan.input.inplace(),
                    &at,
                    parent,
                    view,
                    None,
                );
            }
            return;
        }
        // The selected activation has its own field vector. Suspend the
        // owner's positions until the writes are committed back into it.
        let owner = writer.and_then(|w| frame.writer_scope.replace(w.scope(&parent)));
        Self::mark(step, at.len(), !stages.is_empty());
        let start = observe.then(Instant::now);
        let ctx = if at.len() == frame.all.len() {
            context.clone()
        } else {
            context.picked(at.indices().clone())
        };

        frame.prepare(&mut parent, &at, step);
        if let Some(call) = linked.filter(|c| c.argument == Argument::Fork) {
            parent.fork_fields(false, call.arguments.as_ref());
        }
        for path in &step.retain {
            parent.retain_object(path);
        }
        for path in &step.expose {
            parent.expose(path);
        }
        if matches!(step.plan.items, Items::Named(Receiver::Ordered, _)) {
            parent.expose(&step.action.map.as_ref().unwrap().path);
        }
        // Input, output and return slots often only transfer ownership.
        // Their masks, terminal behavior and receiver identity still apply.
        if step.plan.publication == Publication::Pass
            || step.plan.publication == Publication::PassUnlessEnhanced
                && !(observe && self.options.enhanced)
        {
            self.pass(step, &parent, &view, at.iter(), &mut frame.events, start);
            if step.action.terminal {
                frame.terminate(&at);
            }
            if step.fork {
                parent.fork(true);
            }
            frame.put(
                step.action.dst,
                step.plan.input.inplace(),
                &at,
                parent,
                view,
                None,
            );
            return;
        }
        let before = if !observe || !step.observation.full() {
            View::default()
        } else if view.present() {
            view.clone()
        } else {
            View::capture(&parent, self.host)
        };
        if matches!(capture, Trace::Region(plan) if !plan.needed(&view)) {
            capture = Trace::Off;
        }
        let mut failures = frame.take_failures(parent.rows, &mut self.errors);
        if let Op::Demand(ids) = &step.action.op {
            let positions = frame.positions(parent.rows);
            for &id in ids {
                self.demand(
                    id,
                    &mut parent,
                    &ctx,
                    frame,
                    &at,
                    positions.indices(),
                    None,
                    &mut failures,
                )
                .await;
            }
            frame.finish_failures(&at, failures, step, stages, &mut self.errors);
            if let Some(writer) = writer {
                frame.writer_scope = owner;
                writer.publish(
                    &mut frame.slots[step.action.dst.0].as_mut().unwrap().data,
                    at.indices(),
                    parent,
                    frame.writer_scope.as_mut(),
                );
            } else {
                frame.put(
                    step.action.dst,
                    step.plan.input.inplace(),
                    &at,
                    parent,
                    view,
                    None,
                );
            }
            return;
        }

        let local = candidate
            .map(|(_, writer)| writer)
            .filter(|writer| writer.has_local())
            .and_then(|writer| {
                writer.admit(
                    &parent,
                    trace,
                    self.options.enhanced,
                    frame.writer_scope.as_mut(),
                )
            });
        let selected = match local.map(|w| w.local(&parent, frame.writer_scope.as_mut())) {
            Some(fields) => fields,
            None => Selection::select(
                step,
                &mut parent,
                frame,
                &at,
                &ctx,
                &mut self.runner,
                &mut self.registers,
                self.options,
                linked,
                &mut failures,
            ),
        };
        let argument = match linked.map(|call| call.view).filter(|_| view.present()) {
            None => View::default(),
            // Freeze the evaluated selector before opening projected items.
            Some(ArgumentView::Selected) => View::capture(&selected, self.host),
            Some(ArgumentView::Path) => {
                let source = match &step.action.select {
                    Some(Selector::Path(program)) => view.path(program.path().unwrap()),
                    Some(Selector::List { path, .. }) => view.path(path),
                    _ => view.clone(),
                };
                match &step.action.map {
                    Some(map) => source.path(&map.path),
                    None => source,
                }
            }
        };
        let projection = linked.and_then(bindings::Call::opening);
        let (groups, inspection) = match step.plan.partition {
            Partition::Whole => (Vec::new(), domain::Inspection::new(projection)),
            Partition::Lists => Domain::groups(selected.root().unwrap(), false, projection),
            Partition::Members => Domain::groups(selected.root().unwrap(), true, projection),
        };
        let mut issued = false;
        let (output, mut by_row, branches) = if groups.is_empty() {
            let selection =
                Selection::open(step, &parent, selected, linked, &mut failures, inspection);
            issued = selection.data.rows != 0;
            self.execute(
                frame,
                step,
                &at,
                &ctx,
                parent,
                selection,
                linked,
                &mut view,
                argument,
                local,
                &mut failures,
                capture,
                stages,
            )
            .await
        } else {
            let mut fragments = Vec::with_capacity(groups.len());
            let mut by_row = if observe {
                vec![Vec::new(); at.len()]
            } else {
                Vec::new()
            };
            let mut branches = None;
            let mut joined = View::default();
            for group in groups {
                Census::domain("list parent partition", group.len(), size_of::<usize>());
                let positions = group.iter().map(|&i| at.row(i)).collect();
                let mut errors = self.errors.acquire(group.len());
                if failures.any() {
                    for (local, &row) in group.iter().enumerate() {
                        if let Some(error) = failures.take(row) {
                            errors.record(local, || error);
                        }
                    }
                }
                let part = parent.pick(&group);
                let selection = Selection::open(
                    step,
                    &part,
                    selected.pick(&group),
                    linked,
                    &mut errors,
                    domain::Inspection::new(projection),
                );
                issued |= selection.data.rows != 0;
                let mut part_view = view.pick(Some(&group));
                let (data, facts, hits) = self
                    .execute(
                        frame,
                        step,
                        &positions,
                        &ctx.picked(group.clone()),
                        part,
                        selection,
                        linked,
                        &mut part_view,
                        argument.pick(Some(&group)),
                        None,
                        &mut errors,
                        capture,
                        stages,
                    )
                    .await;
                errors.transfer(|i, error| failures.record(group[i], || error));
                self.errors.release(errors);
                if observe {
                    for (&row, facts) in group.iter().zip(facts) {
                        by_row[row] = facts;
                    }
                }
                if let Some(hits) = hits {
                    hits.scatter(&mut branches, at.len(), group.iter().copied());
                }
                joined.scatter(&group, part_view);
                fragments.push((group, data));
            }
            view = joined;
            // Redirects are installed before selection. Partitioned steps
            // have no conditional demands, so named groups all publish
            // through the same destination in that prepared parent.
            let output = match step.plan.partition {
                Partition::Members => {
                    parent.weave_member(&step.action.map.as_ref().unwrap().path, fragments)
                }
                _ => Data::weave(at.len(), fragments),
            };
            (output, by_row, branches)
        };
        // Physical partitions issue the same logical instructions.
        if issued
            && matches!(
                step.action.op,
                Op::Compute(_) | Op::Choose(_) | Op::Lookup(_) | Op::Assert(_)
            )
        {
            self.laned += stages.len().max(1);
        }
        let mut output = output;
        if let Some(key) = &step.action.remember {
            // A subsequent join can retain either the parent or one of
            // its children. History must reference those same receivers.
            if frame.watch {
                let paths: Vec<_> = output
                    .fields
                    .iter()
                    .filter_map(|(key, field)| {
                        key.split_once('.')
                            .map(|(root, _)| Key::from(root))
                            .or_else(|| field.reconstructs_object().then(|| key.clone()))
                    })
                    .collect();
                for path in paths {
                    output.retain_object(&path);
                }
            }
            let (at, output) = if let Some(choices) =
                branches.as_ref().filter(|_| !step.remember_arms.is_empty())
            {
                let keep: Rc<[usize]> = (0..at.len())
                    .filter(|&i| {
                        choices
                            .row(i)
                            .iter()
                            .any(|arm| step.remember_arms.contains(arm))
                    })
                    .collect();
                (
                    keep.iter().map(|&i| at.row(i)).collect::<Rows>(),
                    output.pick(&keep),
                )
            } else {
                (at.clone(), output.clone())
            };
            let mut sub = at.pick(&frame.history);
            let snapshot = if step.action.inherit {
                if let Some(inherited) = &frame.inherited {
                    let inherited = at.pick(inherited);
                    if output.root().is_some() {
                        Data::whole(
                            (0..output.rows)
                                .map(|r| {
                                    let value = output.materialize_row(r);
                                    if !value.is_object() {
                                        return value;
                                    }
                                    let obj = value.depth_clone(1);
                                    obj.dot_insert("$nodes", inherited.materialize_row(r));
                                    obj
                                })
                                .collect(),
                        )
                    } else {
                        output.local("$nodes".into(), inherited.materialize_field(""))
                    }
                } else {
                    output.clone()
                }
            } else {
                output.clone()
            };
            sub.write(key.clone(), snapshot.materialize_field(""));
            if at.len() == frame.all.len() {
                frame.history = sub;
            } else {
                frame.history.scatter(at.indices(), sub);
            }
        }
        let elapsed = start.map_or(0, |s| s.elapsed().as_nanos() as u64);
        frame.finish_failures(&at, failures, step, stages, &mut self.errors);
        if step.action.terminal {
            frame.terminate(&at);
        }
        if let Trace::Site(site) = capture {
            let after = if !before.present() {
                View::default()
            } else if view.present() {
                view.clone()
            } else {
                View::capture(&output, self.host)
            };
            for (i, row) in at.iter().enumerate() {
                observation::push(
                    &mut frame.events[row],
                    site,
                    &before,
                    &after,
                    i,
                    std::mem::take(&mut by_row[i]),
                    elapsed,
                    frame.failures[row].is_some(),
                );
            }
        }
        if step.fork {
            output.fork(true);
        }
        if let Some(writer) = writer {
            frame.writer_scope = owner;
            writer.publish(
                &mut frame.slots[step.action.dst.0].as_mut().unwrap().data,
                at.indices(),
                output,
                frame.writer_scope.as_mut(),
            );
        } else {
            frame.put(
                step.action.dst,
                step.plan.input.inplace(),
                &at,
                output,
                view,
                branches,
            );
        }
    }

    async fn execute(
        &mut self,
        frame: &mut Frame<'a, '_>,
        step: &LinkedStep,
        at: &Rows,
        ctx: &EvaluationContext,
        mut parent: Data<'a>,
        mut selection: Selection<'a>,
        linked: Option<&bindings::Call>,
        view: &mut View<'a>,
        argument: View<'a>,
        local: Option<bindings::Admitted<'_>>,
        failures: &mut Faults,
        tracing: Trace<'_>,
        stages: &[LinkedStep],
    ) -> (Data<'a>, Vec<Vec<Facts<'a>>>, Option<Hits>) {
        let trace = self.options.trace;
        let observe = matches!(tracing, Trace::Site(_));
        let fields = linked.and_then(|call| call.arguments.as_ref());
        let n = selection.data.rows;
        if matches!(&step.action.op, Op::Call(_))
            && selection.domain.is_some()
            && selection.data.root().is_some()
        {
            Census::movement("whole child items", n, 0);
        }
        let region = if let Trace::Region(plan) = tracing {
            let scope = if selection.domain.is_some() {
                &selection.data
            } else {
                &parent
            };
            Some((
                Instant::now(),
                Probes::open(
                    plan,
                    &parent,
                    scope,
                    view,
                    frame
                        .writer_scope
                        .as_mut()
                        .and_then(|s| s.refresh(scope))
                        .as_deref(),
                    self.host,
                    self.options.enhanced,
                ),
            ))
        } else {
            None
        };
        let argument_view = match &selection.domain {
            Some(d) if argument.present() => argument.items(d, step.action.select.as_ref()),
            _ => argument,
        };
        let inherited = frame.returns;
        let returns = match linked {
            Some(_) if inherited.len() > 1 && inherited[0].relay == Some(frame.pc) => {
                Census::domain("relayed return", n, 0);
                &inherited[1..]
            }
            Some(call) if trace && (call.observed || argument_view.present()) => {
                if !call.demand.is_empty() {
                    Census::domain("observed full return", n, 0);
                }
                &[][..]
            }
            Some(call) => call.demand.as_ref(),
            None => &[],
        };
        let mut returned = View::default();
        let mut item_faults = Vec::new();
        let mut observations = Vec::new();
        let mut branches = None;
        let mut fragments = Vec::new();
        let mut complete = None;
        if n != 0 {
            // Dynamic named receivers may also be read through a sibling
            // of the list. Rebind those aliases after every commit.
            let mut batches = selection.batches(frame, step);
            let stage = match step.plan.items {
                Items::Named(receiver, commit) => {
                    let handles = selection.domain.as_ref().unwrap().items.root().is_some();
                    let ordered = match receiver {
                        Receiver::Ordered => true,
                        Receiver::Candidate => {
                            !selection.domain.as_ref().unwrap().independent() && handles
                        }
                        Receiver::Scoped => handles && batches.len() > 1,
                    };
                    ordered.then(|| (commit, step.action.map.as_ref().unwrap()))
                }
                _ => None,
            };
            let mut picks = Vec::new();
            if matches!(
                step.plan.predicates,
                Predicates::Demand | Predicates::Preselect
            ) {
                // Select every item before demanding any writer. Across
                // ordinals a fault suppresses further predicates for its
                // owner only. Preserve picks in wave coordinates for commit.
                for batch in &mut batches {
                    *batch = selection.live(batch, failures);
                    let wave = batch.clone();
                    let mut errors = self.errors.acquire(wave.len());
                    let location = selection.location(ctx, step, &wave);
                    let mut kernel = Kernel::new(
                        &location,
                        &mut self.runner,
                        &mut errors,
                        observe,
                        self.options.enhanced,
                    );
                    let selected = if wave.is_empty() {
                        Picks::default()
                    } else {
                        let data = wave.pick(&selection.data);
                        kernel.bind(step, &data, &mut self.registers);
                        Picks::select(step, &mut kernel, &data)
                    };
                    kernel.release(&mut self.registers);
                    errors.transfer(|i, error| {
                        failures.record(selection.owner(batch.row(i)), || error);
                    });
                    self.errors.release(errors);
                    picks.push(selected);
                }
                for need in &step.action.needs {
                    let mut needed = vec![false; parent.rows];
                    for (batch, chosen) in batches.iter().zip(&picks) {
                        for (i, item) in batch.iter().enumerate() {
                            if need.any.iter().any(|&c| chosen.matched(c, i)) {
                                needed[selection.owner(item)] = true;
                            }
                        }
                    }
                    let targets: Vec<_> = (0..parent.rows).filter(|&r| needed[r]).collect();
                    for &id in &need.targets {
                        self.demand(
                            id,
                            &mut parent,
                            ctx,
                            frame,
                            at,
                            &targets,
                            selection.domain.as_mut(),
                            failures,
                        )
                        .await;
                    }
                }
                if step.plan.predicates == Predicates::Demand {
                    if let Some(writer) = local {
                        selection.data = writer.local(&parent, frame.writer_scope.as_mut());
                    } else {
                        selection.update(step.action.map.as_ref(), &parent);
                    }
                }
            }

            let mut picks = picks.into_iter();
            for batch in batches {
                let chosen = picks.next();
                let wave = if step.plan.predicates == Predicates::Dense {
                    batch.clone()
                } else {
                    selection.live(&batch, failures)
                };
                if wave.is_empty() {
                    continue;
                }
                let selected = match chosen {
                    Some(p) if wave.len() != batch.len() => {
                        let kept: Vec<_> = (0..batch.len())
                            .filter(|&i| failures[selection.owner(batch.row(i))].is_none())
                            .collect();
                        p.pick(&kept)
                    }
                    Some(p) => p,
                    None => Picks::default(),
                };
                let mut compact = match stage {
                    Some((_, map)) => selection.domain.as_ref().unwrap().scope_at(
                        &parent,
                        map.name.as_ref().unwrap(),
                        map.owner.as_ref(),
                        wave.indices(),
                    ),
                    None if wave.len() == n && !matches!(step.plan.items, Items::Named(..)) => {
                        std::mem::replace(&mut selection.data, Data::empty(n))
                    }
                    None => wave.pick(&selection.data),
                };
                if matches!(
                    step.plan.history,
                    History::Snapshot | History::Live | History::KeyOnly | History::Fields(_)
                ) {
                    let history = selection.local_history(step, &frame.history, at, &wave);
                    compact = compact.local("$nodes".into(), history);
                }
                if let Some(map) = step
                    .action
                    .map
                    .as_ref()
                    .filter(|_| cfg!(test) || Census::on())
                {
                    let receiver = map.name.as_deref().unwrap_or("");
                    let issue = if compact.fields.first_slot(receiver).is_some()
                        || compact.root().is_some()
                    {
                        "list receiver issue"
                    } else {
                        "list field issue"
                    };
                    Census::domain(issue, wave.len(), 0);
                }
                let loc = selection.location(ctx, step, &wave);
                let mut facts = if observe {
                    observation::movement("trace wave facts", wave.len(), size_of::<Facts>());
                    vec![Facts::default(); wave.len()]
                } else {
                    Vec::new()
                };
                let direct = selection.domain.is_none() && wave.len() == n;
                let mut errors = if direct {
                    std::mem::take(failures)
                } else {
                    self.errors.acquire(wave.len())
                };
                let mut result = Data::empty(wave.len());
                {
                    let data = &compact;
                    let observations = &mut facts;
                    let item_errors = &mut errors;
                    let n = wave.len();
                    match &step.action.op {
                        Op::Copy => result = data.clone(),
                        Op::Compute(_) | Op::Lookup(_) | Op::Choose(_) | Op::Assert(_) => {
                            let mut kernel = Kernel::new(
                                &loc,
                                &mut self.runner,
                                item_errors,
                                observe,
                                self.options.enhanced,
                            );
                            kernel.bind(step, data, &mut self.registers);
                            let (answer, routes) = kernel.apply(step, data, observations, selected);
                            kernel.release(&mut self.registers);
                            if let Some(hits) = routes {
                                if direct {
                                    branches = Some(hits);
                                } else {
                                    hits.scatter(
                                        &mut branches,
                                        parent.rows,
                                        wave.iter().map(|row| selection.owner(row)),
                                    );
                                }
                                result = wave.pick(&parent);
                            } else {
                                result = answer;
                            }
                        }
                        Op::Fail(msg) => {
                            for row in 0..n {
                                item_errors
                                    .record(row, || Failure::new(0, Reason::Message(msg.clone())));
                            }
                        }
                        Op::Host(site) | Op::Validate(site) => {
                            if matches!(&step.action.op, Op::Host(_)) {
                                self.hosted += n;
                            }
                            Census::movement("external input rows", n, 0);
                            let requests = (0..n)
                                .map(|i| {
                                    let idx = selection.owner(wave.row(i));
                                    External {
                                        input: data.materialize_row(i),
                                        history: frame.history.materialize_row(at.row(idx)),
                                        context: loc.at(i),
                                        batch: loc.clone(),
                                        depth: frame.depth,
                                        trace,
                                    }
                                })
                                .collect();
                            let answers = self.host.invoke_many(*site, requests).await;
                            assert_eq!(answers.len(), n, "external result count");
                            let mut returned = Vec::with_capacity(n);
                            for (i, answer) in answers.into_iter().enumerate() {
                                match answer {
                                    Ok((value, fact)) => {
                                        returned.push(value);
                                        if observe {
                                            observations[i].host = fact.map(|v| v.deep_clone());
                                        }
                                    }
                                    Err(err) => {
                                        returned.push(Variable::Null);
                                        item_errors.record(i, || Failure::new(0, err));
                                    }
                                }
                            }
                            result = Data::whole(returned);
                        }
                        Op::Call(target) => {
                            let call = linked.expect("linked call");
                            // Frame selection excludes prior faults. A
                            // selector or demand compacts the wave again.
                            debug_assert!(!item_errors.any());
                            let cache = step.memo == Memo::Save;
                            let cached = step
                                .memo
                                .source()
                                .filter(|_| direct)
                                .and_then(|slot| frame.cached.get(slot.0)?.as_ref());
                            // A depth fault belongs to this call site, before
                            // any child issue or reuse, on the live wave only.
                            let depth = frame.depth.saturating_add(1);
                            if depth >= self.options.max_depth {
                                for row in 0..n {
                                    item_errors.record(row, || Failure::new(0, Reason::Depth));
                                }
                            } else if let Some(cached) =
                                cached.filter(|c| c.rows.same(at) && c.result.rows == n)
                            {
                                returned = cached.view.clone();
                                result = cached.result.clone();
                                if observe {
                                    for (i, f) in observations.iter_mut().enumerate() {
                                        f.children = cached.events[i].clone();
                                        f.reused = true;
                                    }
                                }
                                Census::movement("reused child", n, 0);
                                #[cfg(test)]
                                inspect::column(inspect::ColumnEvent::Reuse(n));
                            } else {
                                if selection.domain.is_some() {
                                    Census::movement("child loop items", n, 0);
                                } else {
                                    Census::movement("bound child", n, 0);
                                }
                                let mut argument = if stage.is_some() {
                                    compact.clone()
                                } else {
                                    std::mem::replace(&mut compact, Data::empty(n))
                                };
                                Census::movement("call argument fields", argument.fields.len(), 0);
                                if Census::on() {
                                    let projected = if selection.domain.is_some() {
                                        linked.and_then(|c| c.items.as_ref())
                                    } else {
                                        fields
                                    };
                                    if projected.is_none() || argument.root().is_some() {
                                        Census::movement(
                                            "call full view",
                                            argument.fields.len(),
                                            0,
                                        );
                                    }
                                }
                                #[cfg(test)]
                                inspect::column(inspect::ColumnEvent::CallInput {
                                    keys: argument
                                        .fields
                                        .iter()
                                        .map(|(key, _)| key.clone())
                                        .collect(),
                                    rows: n,
                                });
                                let normalized = frame.normalized && step.forwarded;
                                if normalized {
                                    Census::domain(
                                        "call normalized view",
                                        argument.fields.len(),
                                        0,
                                    );
                                } else {
                                    Census::domain(
                                        "call normalize fields",
                                        argument.fields.len(),
                                        0,
                                    );
                                    for (_, field) in argument.fields.values_mut() {
                                        crate::compiled::shred::Normalizer::normalize(field);
                                    }
                                }
                                let arguments =
                                    (self.watch_cache && cache && direct).then(|| argument.clone());
                                let child_view =
                                    argument_view.pick(wave.selected()).child(!normalized);
                                let child_loc = step.action.context.map(|label| loc.nested(label));
                                let nested_loc = child_loc.as_ref().unwrap_or(&loc);
                                if !returns.is_empty() {
                                    Census::domain("projected child return", n, 0);
                                }
                                let program = self.program;
                                let issue =
                                    call.registers.filter(|_| !self.separate).and_then(|plan| {
                                        plan.bind(&program.functions[target.0], &mut argument)
                                    });
                                let mut nested = if let Some(issue) = issue {
                                    self.register_call(
                                        issue,
                                        returns.first(),
                                        child_view,
                                        nested_loc,
                                        std::mem::take(item_errors),
                                    )
                                } else {
                                    let reason = match call.registers {
                                        None => "general child",
                                        Some(_) if self.separate => "separate child",
                                        Some(_) => "register child shape rejected",
                                    };
                                    Census::domain(reason, n, 0);
                                    let hist =
                                        matches!(step.plan.history, History::Inherit).then(|| {
                                            Census::domain("history inherited rows", wave.len(), 0);
                                            selection.history(&frame.history, at, &wave)
                                        });
                                    // Calls start a fresh writer environment in local
                                    // coordinates. Only demands inherit root positions.
                                    let outer_seen = std::mem::take(&mut self.seen);
                                    let outer_roots = std::mem::replace(&mut self.roots, n);
                                    let (argument, redirects) =
                                        call.frame(argument, frame.boundary.as_ref(), |b| {
                                            b.child(at.indices(), wave.indices())
                                        });
                                    let run = match self.activate(
                                        *target,
                                        argument,
                                        nested_loc,
                                        Entry::Child {
                                            rejected: call.registers,
                                            returns,
                                        },
                                        depth,
                                        None,
                                        hist,
                                        Some(std::mem::take(item_errors)),
                                        None,
                                        child_view,
                                        // Only a transferred argument has no
                                        // separate caller-side receiver.
                                        &|row, path, ids| {
                                            !direct
                                                || call.retained
                                                || frame.observed(
                                                    &parent,
                                                    row,
                                                    at.row(row),
                                                    None,
                                                    path,
                                                    ids,
                                                )
                                        },
                                    ) {
                                        Started::Ready(result) => result,
                                        Started::Pending(task) => task.await,
                                    };
                                    frame.returned(&mut parent, None, at, &wave, redirects);
                                    self.seen = outer_seen;
                                    self.roots = outer_roots;
                                    run
                                };
                                if direct {
                                    returned = nested.view;
                                } else if nested.view.present()
                                    && (selection.domain.is_none()
                                        || call.collect_view && view.present())
                                {
                                    // A selector fault or a barrier can compact a
                                    // call into multiple waves of the same slot.
                                    if wave.len() == selection.data.rows {
                                        returned = nested.view;
                                    } else {
                                        returned.scatter(wave.indices(), nested.view);
                                    }
                                }
                                result = nested.data;
                                *item_errors = nested.failures;
                                item_errors.wrap(step.observation.site());
                                // Child observations belong to the call result. The
                                // producer itself can be anonymous while a user has a site.
                                if cache
                                    && direct
                                    && !item_errors.any()
                                    && arguments
                                        .as_ref()
                                        .is_none_or(|input| identity::reusable(input, &result))
                                {
                                    let children: Vec<Rc<[Event<'a>]>> =
                                        nested.events.drain(..).map(Rc::from).collect();
                                    for (f, events) in observations.iter_mut().zip(&children) {
                                        f.children = events.clone();
                                    }
                                    if frame.cached.is_empty() {
                                        scratch::reserve(
                                            &mut frame.cached,
                                            frame.memo_width,
                                            "memo storage allocated",
                                            "memo storage reused",
                                        );
                                        frame.cached.resize_with(frame.memo_width, || None);
                                    }
                                    frame.cached[step.action.dst.0] = Some(Cached {
                                        view: returned.clone(),
                                        rows: at.clone(),
                                        result: result.clone(),
                                        events: children,
                                        arguments,
                                    });
                                } else {
                                    for (f, events) in
                                        observations.iter_mut().zip(nested.events.drain(..))
                                    {
                                        f.children = Rc::from(events);
                                    }
                                }
                                self.traces.recycle(nested.events);
                            }
                        }
                        Op::Demand(_) => unreachable!(),
                    }
                }
                if let Some((commit, map)) = stage {
                    let item = commit.apply(compact, result);
                    if observe && self.options.enhanced {
                        capture(step, &item, None, facts.iter_mut().enumerate());
                    }
                    selection.domain.as_mut().unwrap().stage(
                        map.name.as_ref().unwrap(),
                        map.owner.as_ref(),
                        wave.indices(),
                        &item,
                    );
                } else if wave.len() == n {
                    complete = Some(result);
                } else {
                    fragments.push((wave.indices().clone(), result));
                }
                if direct {
                    *failures = errors;
                    if observe && failures.any() {
                        for (fact, error) in facts.iter_mut().zip(failures.iter()) {
                            fact.skipped |= error.is_some();
                        }
                    }
                } else {
                    errors.transfer(|local, error| {
                        if observe {
                            facts[local].skipped = true;
                        }
                        let row = wave.row(local);
                        if region.is_some() && selection.domain.is_some() {
                            if item_faults.is_empty() {
                                item_faults.resize(n, None);
                            }
                            item_faults[row] = Some(error.stage);
                        }
                        failures.item(selection.owner(row), error, !stages.is_empty());
                    });
                    self.errors.release(errors);
                }
                if observe {
                    if wave.len() == n {
                        observations = facts;
                    } else {
                        if observations.is_empty() {
                            observations.resize_with(n, || Facts {
                                skipped: true,
                                ..Default::default()
                            });
                        }
                        for (row, fact) in wave.iter().zip(facts) {
                            observations[row] = fact;
                        }
                    }
                }
            }
        }
        let values = complete.unwrap_or_else(|| Data::weave(n, fragments));
        if let Some((start, mut probes)) = region {
            // Empty lists still have a visible transition at every stage.
            let raw: Vec<_> = if values.fields.is_empty() {
                vec![crate::compiled::leaf::Leaf::nulls(n); stages.len()]
            } else {
                values
                    .fields
                    .iter()
                    .map(|(_, field)| field.clone())
                    .collect()
            };
            let writes = observation::Writes {
                raw,
                merged: Vec::new(),
            };
            probes.compute(
                &mut frame.events,
                step,
                stages,
                at.selected().map(AsRef::as_ref),
                None,
                selection.domain.as_ref(),
                &writes,
                failures,
                &item_faults,
                start.elapsed().as_nanos() as u64,
            );
            if view.present() {
                *view = probes.current();
            }
        }
        let mut by_row = if observe {
            vec![Vec::new(); parent.rows]
        } else {
            Vec::new()
        };

        // V1 needs to distinguish object-only loops from mixed loops.
        // Keep this one bit from the opened item layout instead of loading
        // every list in the tile when the first trace is requested.
        let classify = observe && matches!(step.plan.items, Items::Patch { classify: true, .. });
        let receiver = selection
            .domain
            .as_ref()
            .filter(|_| classify)
            .and_then(|d| d.items.root());
        for (i, mut f) in observations.into_iter().enumerate() {
            let owner = selection.owner(i);
            if let Some(domain) = &selection.domain {
                f.ordinal = Some(i - domain.range(owner).start);
                f.singleton = domain.singleton(owner);
                if classify {
                    f.record_item = !domain
                        .items
                        .nulls
                        .as_ref()
                        .is_some_and(|bits| crate::compiled::leaf::Bits::get(bits, i))
                        && receiver.is_none_or(|root| {
                            !root.scalar()
                                && root.read().shape(i) == crate::compiled::leaf::Shape::Object
                        });
                }
            }
            by_row[owner].push(f);
        }
        if observe && matches!(step.plan.items, Items::Named(..)) {
            for group in &mut by_row {
                let mut blocked = false;
                for f in group {
                    blocked |= f.skipped;
                    f.skipped = blocked;
                }
            }
        }
        // A fused region computes each field once. Its source patches
        // still commit in order: creating a missing object and merging a
        // later null sibling have different semantics from one object literal.
        let output = if step.plan.publication == Publication::PatchStages {
            parent.apply_fields(values)
        } else if let Some(writer) = local.filter(|_| step.plan.publication == Publication::Written)
        {
            // Ordered cells have already applied their writes to the local
            // view. Commit only those fields, once, to the owning scope.
            writer.publish(
                &mut parent,
                frame.positions(n).indices(),
                values,
                frame.writer_scope.as_mut(),
            );
            parent
        } else {
            selection.publish(
                step,
                parent,
                values,
                &mut by_row,
                self.options.enhanced && observe,
                linked,
                returns.first(),
                frame.writer_scope.as_mut(),
                view,
                returned,
                self.host,
            )
        };
        if observe && self.options.enhanced && step.plan.items == Items::Rows {
            capture(
                step,
                &output,
                frame.writer_scope.as_mut(),
                by_row
                    .iter_mut()
                    .enumerate()
                    .flat_map(|(row, facts)| facts.iter_mut().map(move |fact| (row, fact))),
            );
        }
        (output, by_row, branches)
    }
}

// Read each observed column once per selection. A later write through
// a shared receiver must never change an already recorded operand.
fn capture<'a: 'f, 'f>(
    step: &LinkedStep,
    data: &Data<'_>,
    scope: Option<&mut bindings::Scope>,
    facts: impl Iterator<Item = (usize, &'f mut Facts<'a>)>,
) {
    if step.observation.operands().is_none_or(|p| p.is_empty()) {
        return;
    }
    let index = scope.and_then(|s| s.refresh(data));
    let columns = step.observed(data, index.as_deref());
    for (row, fact) in facts {
        if fact.skipped {
            continue;
        }
        for &(path, ref column) in &columns {
            if column.present_at(row) {
                fact.operands
                    .push((path.clone(), column.materialize(row).deep_clone()));
            }
        }
    }
}

fn assign<'a>(output: &mut Data<'a>, patch: &Data<'a>, scope: Option<&mut bindings::Scope>) {
    let mut index = scope.and_then(|s| s.refresh(output));
    for (key, leaf) in &patch.fields {
        if key.is_empty() {
            continue;
        }
        if let Some(index) = index.as_deref_mut() {
            index.store(output, key.clone(), leaf.clone());
        } else {
            output.write(key.clone(), leaf.clone());
        }
    }
}
