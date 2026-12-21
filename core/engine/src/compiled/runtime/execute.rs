use super::bindings::{Argument, ArgumentView, Binding, FrameInput, WriterEntry, WriterSelection};
use super::events::Payload;
use super::identity::Observer;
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
    // Only public graph adapters recursively remove reserved properties.
    pub clean_graph: bool,
    pub depth: usize,
    pub max_depth: usize,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            trace: false,
            enhanced: false,
            clean_graph: false,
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
    pub events: Events<'a>,
    pub laned: usize,
    pub hosted: usize,
}

struct VM<'p, 'a> {
    program: &'p Program,
    host: &'p mut dyn Host,
    runner: LaneRunner,
    options: Options,
    separate: bool,
    registers: registers::Scratch<'a>,
    frames: smallvec::SmallVec<[Storage<'a>; 1]>,
    errors: faults::Pool,
    // Writer visitation is scoped to a single request, including siblings.
    seen: ahash::HashMap<Id, Visits>,
    roots: usize,
    laned: usize,
    hosted: usize,
}

// Dense first visits require no row vector. A sparse visit is always
// indexed by root request, even inside a projected or gated writer.
enum Visits {
    All,
    Partial(Vec<bool>),
}

#[derive(Clone, Copy)]
enum Demand<'s> {
    Direct,
    Selected(&'s [usize]),
}

// The predicate has run. Keep only its decisions across a nested demand,
// never a projection of the environment or a live Lane register file.
struct Suspended<'p> {
    step: &'p LinkedStep,
    hits: Hits,
    passes: Vec<Vec<u8>>,
    start: Option<Instant>,
}

#[derive(Clone, Copy)]
enum Entry<'s> {
    Root {
        normalized: bool,
        bindings: Option<&'s references::Bindings>,
    },
    // The caller has already guarded this complete interval, if present.
    // Entry and exit copies cannot change the input layout before it runs.
    Child {
        rejected: Option<proof::RegisterCall>,
        returns: &'s [bindings::Return],
        clean: bool,
    },
    Writer,
}

// The asynchronous alternative is selected before issuing any work. In
// particular a host future that yields is resumed, never discarded or retried.
enum Started<'s, 'a> {
    Ready(Run<'a>),
    Pending(Pin<Box<dyn Future<Output = Run<'a>> + 's>>),
}

enum MappedEntry<'s> {
    Root { normalized: bool },
    Child { returns: &'s [bindings::Return] },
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
        self.run_bound(
            entry,
            input,
            context,
            options,
            host,
            history,
            normalized,
            None,
            View::default(),
        )
        .await
    }

    pub(crate) async fn run_graph<'a>(
        &self,
        input: Data<'a>,
        context: &EvaluationContext,
        options: Options,
        host: &mut dyn Host,
        history: Option<Data<'a>>,
    ) -> (Run<'a>, Option<Requests<'a>>) {
        let requests = options.trace.then(|| {
            let sharing = match &self.request_sharing {
                observation::RequestSharing::MappedOutput(_) if history.is_some() => {
                    &observation::RequestSharing::PackedOnly
                }
                proof => proof,
            };
            Requests::capture(&input, sharing)
        });
        let view = requests.as_ref().map(Requests::view).unwrap_or_default();
        if view.present() && self.functions[Id::ROOT.0].effects.calls {
            Census::domain("trace graph argument rows", input.rows, 0);
        }
        let run = self
            .run_bound(
                Id::ROOT,
                input,
                context,
                options,
                host,
                history,
                true,
                None,
                view,
            )
            .await;
        (run, requests)
    }

    async fn run_bound<'a>(
        &self,
        entry: Id,
        input: Data<'a>,
        context: &EvaluationContext,
        options: Options,
        host: &mut dyn Host,
        history: Option<Data<'a>>,
        normalized: bool,
        bindings: Option<&references::Bindings>,
        view: View<'a>,
    ) -> Run<'a> {
        #[cfg(test)]
        super::inspect::enter(self, entry);
        // Diagnostic probes are a subset of tracing, including in nested
        // calls and imported writers. Select their bindings consistently.
        let options = Options {
            enhanced: options.trace && options.enhanced,
            ..options
        };
        let fun = &self.functions[entry.0];
        let mut vm = VM {
            registers: Default::default(),
            frames: Default::default(),
            errors: Default::default(),
            #[cfg(test)]
            separate: crate::compiled::controls::Controls::get().separate_blocks,
            #[cfg(not(test))]
            separate: false,
            program: self,
            host,
            runner: LaneRunner::new()
                .with_graph_inputs(true, options.trace)
                .with_workspace(),
            options,
            seen: ahash::HashMap::default(),
            roots: input.rows,
            laned: 0,
            hosted: 0,
        };
        // The root is already in the caller's future. Only nested issues
        // need a separate activation and its synchronous stack budget.
        let mut run = if let Some(body) = fun
            .mapped_root
            .filter(|_| !vm.separate && history.is_none() && bindings.is_none() && input.rows != 0)
        {
            let failures = vm.errors.acquire(input.rows);
            vm.mapped(
                body,
                fun,
                input,
                view,
                context,
                options.depth,
                MappedEntry::Root { normalized },
                failures,
            )
            .await
        } else {
            let isolate = match fun.intake {
                Intake::Read => false,
                Intake::Root => input.root().is_some(),
                Intake::Isolate => true,
            };
            let input = if isolate {
                let boundary = identity::Boundary::new(&input, history.as_ref());
                FrameInput::writable(input, boundary)
            } else {
                FrameInput::Borrowed(input)
            };
            vm.enter(
                entry,
                input,
                context,
                Entry::Root {
                    normalized,
                    bindings,
                },
                options.depth,
                None,
                history,
                None,
                None,
                view,
                &|_, _, _| false,
            )
            .await
        };
        run.laned = vm.laned;
        run.hosted = vm.hosted;
        if let Some(owner) = vm.runner.active_packed_owner() {
            run.data.bind_escaped_lists(owner);
        }
        if !run.failures.any() {
            let (retained, discarded) = vm.runner.recycle_workspace();
            if retained != 0 {
                Census::movement("Lane workspace retained bytes", retained, retained);
                #[cfg(test)]
                inspect::RETAINED_BYTES.set(retained);
            }
            if discarded != 0 {
                Census::movement("Lane workspace discarded bytes", discarded, discarded);
            }
        }
        run
    }

    pub fn run_sync<'a>(
        &self,
        entry: Id,
        input: Data<'a>,
        context: &EvaluationContext,
        options: Options,
    ) -> Run<'a> {
        self.run_with_references(entry, input, context, options, None)
    }

    pub fn run_with_references<'a>(
        &self,
        entry: Id,
        input: Data<'a>,
        context: &EvaluationContext,
        options: Options,
        bindings: Option<&references::Bindings>,
    ) -> Run<'a> {
        let mut host = Closed;
        let mut task = std::pin::pin!(self.run_bound(
            entry,
            input,
            context,
            options,
            &mut host,
            None,
            false,
            bindings,
            View::default(),
        ));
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
            Self::Picked(rows) => data.borrow_rows(rows),
        }
    }

    fn positions(&self, count: usize) -> Rows {
        // A wave indexes its own local item domain. A picked parent group
        // can have exactly as many rows while referring to different indices.
        if matches!(self, Self::All(n, _) if *n == count) {
            self.clone()
        } else {
            Rows::all(count)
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

// Lane faults are indexed by item. A rule is visible in parent
// coordinates and a failed predicate cancels *all* of that parent's
// values. Keep both coordinates until the issue has been observed.
struct MemberRows<'m, 'a> {
    domain: &'m Domain<'a>,
    errors: &'m mut Faults,
    live: Option<Vec<usize>>,
}

pub(super) fn joined<'a>(input: Data<'a>, view: &mut View<'a>) -> Data<'a> {
    if view.present() && (input.nulls.is_some() || input.root().is_some()) {
        *view = view.joined(false);
    }
    input.into_join()
}

impl proof::Ending {
    fn apply<'a>(self, data: Data<'a>) -> Data<'a> {
        if self == Self::Forward
            && data.root().is_none()
            && data.nulls.is_none()
            && data.tracking.is_none()
        {
            Census::domain("ended record forwarded", data.rows, 0);
            data
        } else {
            data.into_ending()
        }
    }
}

// Both a retiring slot and a slot-free argument transfer their fields
// before the graph-edge join. A root value still needs the selector guard.
fn transfer_fields(taken: &mut Data<'_>, fields: Option<&bindings::Projection>, selector: bool) {
    if let Some(fields) = fields {
        if selector
            && taken.rows != 0
            && taken.root().is_none()
            && taken.nulls.is_none()
            && taken.tracking.is_none()
        {
            // The linked selector already resolves all ancestors
            // and descendants. A transferred record needs no
            // intermediate projection before that same read.
            Census::domain("transferred list selector", taken.rows, 0);
        } else {
            taken.retain_fields(fields);
            Census::domain("call transferred fields", taken.fields.len(), 0);
        }
    }
}

// Only general operations can inspect slots, writers, caches or history.
// A linked mapped child borrows its own coordinates and return projection
// without allocating or borrowing the caller's function storage.
struct Invocation<'s, 'a, 'f> {
    scheduled: Option<&'s mut Frame<'a, 'f>>,
    pc: usize,
    returns: &'f [bindings::Return],
    depth: usize,
    normalized: bool,
}

impl<'a, 'f> Invocation<'_, 'a, 'f> {
    fn frame(&mut self) -> &mut Frame<'a, 'f> {
        self.scheduled.as_deref_mut().expect("scheduled operation")
    }

    fn scope(&mut self) -> Option<&mut bindings::Scope> {
        self.scheduled.as_deref_mut()?.writer_scope.as_mut()
    }
}

// A suspended direct relay needs its logical event and return, never
// a second argument, selection, row map or operation future.
struct MappedSite<'p, 'a> {
    step: &'p LinkedStep,
    ending: Option<(&'p LinkedStep, &'p LinkedStep)>,
    demand: Option<&'p bindings::Return>,
    start: Option<Instant>,
    before: View<'a>,
    events: Events<'a>,
}

struct Relay<'p, 'a> {
    site: MappedSite<'p, 'a>,
    call: &'p bindings::Call,
    carry: bool,
    projected: bool,
}

struct Applied<'a> {
    output: Data<'a>,
    view: View<'a>,
    branches: Option<Hits>,
    wave: events::Wave<'a>,
    partitions: Vec<(Rc<[usize]>, events::Wave<'a>)>,
}

struct Cached<'a> {
    view: View<'a>,
    rows: Rows,
    value: identity::Reusable<'a>,
    events: Option<Rc<Events<'a>>>,
}

impl<'a> Cached<'a> {
    fn dependency(&self, row: usize, rows: usize, ids: &identity::Handles) -> Option<usize> {
        let index = if self.rows.len() == rows {
            row
        } else {
            self.rows.indices().binary_search(&row).ok()?
        };
        self.value.observes(index, ids).then_some(index)
    }

    // The producer's frozen trace and result have the same parent ordinals.
    // The ordinary sparse call below replaces all three (data, view, facts)
    // for excluded rows before any publication.
    fn forward(
        &self,
        observe: bool,
        demand: Option<&bindings::Return>,
        returned: &mut View<'a>,
        observations: &mut Vec<Facts<'a>>,
        compact: Option<&mut Payload<'a>>,
        base: &mut Option<Data<'a>>,
    ) -> Option<Rc<data::Scatter>> {
        let (data, residual) = self.value.replay();
        let reused = data.rows - residual.map_or(0, |plan| plan.at.len());
        // The cached columns cover all siblings. Select this reader's
        // fields before scattering a freshly computed subset so both
        // sides have the same return contract in child coordinates.
        *base = Some(match demand {
            Some(demand) => demand.fields.bind(data, None),
            None => data.clone(),
        });
        *returned = self.view.clone();
        if observe {
            observation::movement("trace wave facts", data.rows, 0);
            let source = self.events.as_ref().expect("traced producer");
            if let Some(payload) = compact.filter(|_| residual.is_none()) {
                *payload = Payload::Reused(source.clone());
            } else {
                *observations = events::blanks(data.rows);
                for (row, fact) in observations.iter_mut().enumerate() {
                    if !self.value.excluded(row) {
                        fact.children = Children::new(source, row);
                        fact.reused = true;
                    }
                }
            }
        }
        Census::movement("reused child", reused, 0);
        #[cfg(test)]
        inspect::column(inspect::ColumnEvent::Reuse(reused));
        residual.cloned()
    }
}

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
    observer: Option<Observer<'s>>,
    returns: &'s [bindings::Return],
    root_return: Option<&'s proof::RootReturn>,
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
    events: Events<'a>,
    history: Data<'a>,
    inherited: Option<Data<'a>>,
    roots: Option<Rc<[usize]>>,
    depth: usize,
}

impl<'a> Frame<'a, '_> {
    fn publish_version(&mut self, key: &Key, at: &Rows, value: crate::compiled::leaf::Leaf<'a>) {
        if at.len() == self.all.len() {
            self.history.write(key.clone(), value);
        } else {
            self.history.write_rows(key.clone(), at.indices(), value);
        }
    }

    fn remember(
        &mut self,
        save: &plan::Save,
        arms: &[usize],
        branches: Option<&Hits>,
        issued: &Rows,
        output: &mut Data<'a>,
    ) {
        let selected: Option<Rc<[usize]>> = branches.filter(|_| !arms.is_empty()).map(|choices| {
            (0..issued.len())
                .filter(|&i| choices.row(i).iter().any(|arm| arms.contains(arm)))
                .collect()
        });
        let at = match &selected {
            Some(keep) if keep.is_empty() => return,
            Some(keep) => keep.iter().map(|&i| issued.row(i)).collect::<Rows>(),
            None => issued.clone(),
        };
        let (key, inherit) = match save {
            plan::Save::Name(key) => {
                Census::domain("history name rows", at.len(), 0);
                self.publish_version(key, &at, crate::compiled::leaf::Leaf::nulls(at.len()));
                return;
            }
            plan::Save::Versions { key, fields } => {
                let snapshot = fields.capture(output, selected.as_ref());
                // Replace the whole named version for just these rows.
                // No unrelated snapshot is gathered or scattered.
                self.publish_version(key, &at, snapshot);
                return;
            }
            plan::Save::Whole {
                key,
                inherit,
                storage,
            } => {
                if *storage == plan::Storage::Versions && output.root().is_none() {
                    let mut version = selected
                        .as_ref()
                        .map_or_else(|| output.clone(), |keep| output.borrow_rows(keep));
                    if let Some(inherited) = self.inherited.as_ref().filter(|_| *inherit) {
                        let parents = at.pick(inherited).history_object();
                        version = version.local("$nodes".into(), parents);
                    }
                    Census::domain("history complete versions", version.rows, 0);
                    self.publish_version(key, &at, version.history_object());
                    return;
                }
                Census::domain("history receiver captures", at.len(), 0);
                (key, *inherit)
            }
        };
        // A subsequent join can retain either the parent or one of
        // its children. History must reference those same receivers.
        if self.watch {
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
        let picked = selected.as_ref().map(|keep| output.borrow_rows(keep));
        let output = picked.as_ref().unwrap_or(output);
        let snapshot = if let Some(inherited) = self.inherited.as_ref().filter(|_| inherit) {
            let inherited = at.pick(inherited);
            if output.root().is_some() {
                Data::whole(
                    (0..output.rows)
                        .map(|row| {
                            let value = output.materialize_row(row);
                            if !value.is_object() {
                                return value;
                            }
                            let obj = value.depth_clone(1);
                            obj.dot_insert("$nodes", inherited.materialize_row(row));
                            obj
                        })
                        .collect(),
                )
                .materialize_field("")
            } else {
                output
                    .local("$nodes".into(), inherited.materialize_field(""))
                    .materialize_field("")
            }
        } else {
            output.materialize_field("")
        };
        if at.len() == self.all.len() {
            self.history.write(key.clone(), snapshot);
        } else {
            let mut sub = at.pick(&self.history);
            sub.write(key.clone(), snapshot);
            self.history.scatter(at.indices(), sub);
        }
    }

    fn observed(
        &self,
        parent: &Data<'a>,
        local: usize,
        row: usize,
        dst: Option<Slot>,
        path: &str,
        ids: &identity::Handles,
    ) -> bool {
        self.observer.is_some_and(|observe| observe(row, path, ids))
            || self.boundary.as_ref().is_some_and(|b| b.pending(row, ids))
            || self
                .cached
                .iter()
                .flatten()
                .any(|c| c.dependency(row, self.all.len(), ids).is_some())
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

    fn prepare(
        &mut self,
        parent: &mut Data<'a>,
        at: &Rows,
        step: &LinkedStep,
        enhanced: bool,
    ) -> plan::Mapping {
        use Isolation::{Invalidate, Redirect};
        let paths = &step.access.writes;
        let mapping = step.plan.mapping();
        match &step.plan.protection {
            Protection::Read => {}
            Protection::Local(targets) => self.protect(parent, at, None, paths, *targets, Redirect),
            Protection::Child { selector, callee } => {
                let (local, nested) = paths.split_at(step.access.selector);
                self.protect(parent, at, None, local, *selector, Redirect);
                self.protect(parent, at, None, nested, *callee, Invalidate);
            }
            Protection::Members(proof) => {
                let slot = if proof.ordered(enhanced) {
                    None
                } else {
                    self.prepare_members(parent, at, step, proof)
                };
                if proof.peers() {
                    use domain::PeerAccess;
                    let access =
                        slot.map_or(PeerAccess::Ordered, |i| Domain::peers(&parent.fields[i].1));
                    return match access {
                        PeerAccess::Fields => plan::Mapping {
                            // A single regular item source cannot split.
                            partition: Partition::Whole,
                            ..mapping
                        },
                        PeerAccess::Groups(rejected) => {
                            if !rejected.is_empty() {
                                self.protect(
                                    parent,
                                    at,
                                    Some(&rejected),
                                    paths,
                                    Targets::Fields,
                                    Redirect,
                                );
                            }
                            plan::Mapping {
                                partition: Partition::Peers,
                                ..mapping
                            }
                        }
                        PeerAccess::Ordered => {
                            self.protect(parent, at, None, paths, Targets::Fields, Redirect);
                            Census::domain("ordered peer parents", parent.rows, 0);
                            mapping.ordered()
                        }
                    };
                }
                if let Some(index) = slot {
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
        mapping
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
                if let Some(index) = cache.dependency(row, self.all.len(), &ids) {
                    if cache.value.invalidate(index) {
                        *entry = None;
                    }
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

    fn get(&self, id: Slot) -> &Value<'a> {
        self.slots[id.0].as_ref().expect("unbound operand")
    }

    // Dense operations can lend their failure domain straight to Lane.
    // Only sparse or mapped work needs a separate coordinate space.
    fn take_failures(&mut self, count: usize, pool: &mut faults::Pool) -> Faults {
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
        pool: &mut faults::Pool,
    ) {
        if !matches!(step.action.op, Op::Demand(_)) {
            errors.visit(|error| Self::locate(error, step, stages));
        }
        self.restore_failures(at, errors, pool);
    }

    fn locate(error: &mut Failure, step: &LinkedStep, stages: &[LinkedStep]) {
        error.site = error.site.or(step.observation.site());
        let (source, cell) = step.plan.choice.locate(error.stage, stages);
        if let Some(stage) = stages.get(source) {
            error.site = stage.observation.site();
            error.stage = cell;
        }
    }

    fn restore_failures(&mut self, at: &Rows, mut errors: Faults, pool: &mut faults::Pool) {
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
        functions: &'p [Function],
        host: Option<&dyn Host>,
        runner: &LaneRunner,
        scratch: &mut registers::Scratch<'a>,
    ) -> Option<registers::Masked<'p, 'a>> {
        let (src, ownership) = code[0].step.plan.input.direct();
        let active = self.active(self.get(src), None);
        let value = self.slots[src.0].as_mut()?;
        let live = branch.bind(
            code,
            functions,
            self.normalized,
            &mut value.data,
            || active.indices().clone(),
            host,
            value.view.clone(),
            runner,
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
        selector: bool,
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
                transfer_fields(&mut taken, fields, selector);
                taken
            } else if let Some(fields) = fields {
                fields.bind(&value.data, at.selected())
            } else if at.len() == n {
                value.data.clone()
            } else {
                at.pick(&value.data)
            };
            if !matches!(input, Input::Slot(..)) {
                // A null or scalar receiver still needs the single-edge
                // join. The transfer shortcut admits plain records only.
                data = joined(data, &mut view);
            }
            return (at, data, view);
        }
        let edges = match &step.action.src {
            Source::Join(e) | Source::Ending(e) => e,
            _ => unreachable!(),
        };
        let ending = matches!(input, Input::Sink(..) | Input::Endings);
        if let Input::Sink(slot, ownership, action) = input {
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
                        action.apply(data)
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
                .map(|id| self.get(id).data.borrow_rows(&at))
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
        let mut saved = None;
        let data = if all {
            data
        } else {
            let mut result = if inplace {
                let prior = self.slots[dst.0].take().unwrap();
                saved = Some(prior.view);
                prior.data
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
                saved.unwrap()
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
    mapping: plan::Mapping,
    data: Data<'a>,
    domain: Option<Domain<'a>>,
    // Field packing separates the computation from the original receivers.
    // Keep their source in the same parent coordinates until publication.
    shells: Option<crate::compiled::leaf::Leaf<'a>>,
}

impl<'a> Selection<'a> {
    fn select(
        step: &LinkedStep,
        parent: &mut Data<'a>,
        history: Option<&Data<'a>>,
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
        let source = if let Some(history) = history.and_then(|history| {
            Self::history_operand(&step.plan.selector_history, history, at, None, parent)
        }) {
            Some(parent.local(Arc::from("$nodes"), history))
        } else if matches!(argument, Argument::Bind | Argument::Fork) {
            linked
                .and_then(|c| c.arguments.as_ref())
                .map(|fields| fields.bind(parent, None))
        } else {
            None
        };
        if step.action.select.is_none() && source.is_none() {
            if let plan::Operands::Assignment(fields) = &step.plan.operands {
                let selected = fields.bind(parent, None);
                Census::domain("assignment fallback fields", selected.fields.len(), 0);
                return selected;
            }
            if let Some(map) = step.action.map.as_ref().filter(|m| m.name.is_some()) {
                return Data::one("".into(), parent.materialize_field(&map.path));
            }
        }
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
                            &faults::Capture::Commit,
                            true,
                        );
                    }
                }
                if let Some(call) = linked.filter(|_| argument == Argument::Select) {
                    std::mem::replace(parent, Data::empty(rows)).take_path(path, &call.selector)
                } else {
                    source.select_path(path, linked.map(|call| &call.selector))
                }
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
        mut mapping: plan::Mapping,
        enhanced: bool,
        parent: &mut Data<'a>,
        mut selected: Data<'a>,
        call: Option<&bindings::Call>,
        failures: &mut Faults,
        inspection: domain::Inspection<'_>,
        owner: Option<&Rc<()>>,
    ) -> Self {
        let mut shells = None;
        if mapping.partition == Partition::Peers {
            let proof = step.proof.member.as_ref().expect("peer binding");
            let slot = proof.slot(parent).expect("partition retains the receiver");
            if let Some(list) = Domain::peer_group(&parent.fields[slot].1) {
                *parent.fields.leaf_mut(slot) = list;
            } else {
                Census::domain("ordered peer parents", parent.rows, 0);
                mapping = mapping.ordered();
                parent.expose(proof.path());
                selected = Data::one("".into(), parent.fields[slot].1.clone());
            }
        }
        let member = match (&step.plan.operands, mapping.items) {
            (plan::Operands::Members(inputs), Items::Named(Receiver::Candidate, commit)) => {
                Some((inputs.fields(enhanced), commit))
            }
            _ => None,
        };
        let mut domain = if let Some(map) = &step.action.map {
            let operands = step.plan.operands.items(call);
            let borrow = match mapping.items {
                Items::Collect(input) => input != plan::ItemInput::Writable,
                Items::Patch { borrow, .. } => borrow,
                _ => false,
            };
            let input = selected.root().expect("list operand");
            let (mut d, mut invalid) = Domain::open_fields(
                input,
                map.singleton,
                inspection,
                borrow,
                member
                    .and(step.proof.member.as_ref())
                    .and_then(|proof| proof.bind(parent)),
            );
            d.owner_store = step.access.owner_store;
            // A staged store must update the same receiver on every
            // wave. A mixed list can supply both stored and synthesized
            // objects in the selected child domain.
            if !borrow
                && d.items
                    .root()
                    .is_some_and(|leaf| leaf.reconstructs_object())
            {
                d.items.expose("");
            }
            if let Some(Selector::List { empty, .. }) = &step.action.select {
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
                if let Some(operands) = operands {
                    operands.rename(&mut d.items, owner);
                }
                Census::movement("bound list", d.items.rows, 0);
            }
            for path in &step.access.selected_records {
                d.items.retain(path, owner);
            }
            // The patch and the original item must share object receivers.
            // Their roots are distinct, even if a child forwards its input.
            if matches!(mapping.items, Items::Patch { .. }) {
                if !matches!(step.access.shells, effects::ItemShells::Fresh)
                    && d.items.root().is_none()
                    && !Domain::fields_only(input)
                {
                    shells = Some(input.clone());
                }
                d.items
                    .fork_fields(false, operands.and_then(|op| op.fields.as_ref()));
            }
            for r in invalid {
                failures.record(r, || Failure::new(0, Reason::InvalidList));
            }
            Some(d)
        } else {
            for path in &step.access.selected_records {
                selected.retain(path, owner);
            }
            None
        };
        if let (Some(map), Some(d)) = (&step.action.map, &mut domain) {
            let data = if mapping.items == Items::Collect(plan::ItemInput::Transfer) {
                let count = d.items.rows;
                let op = if call.is_some() {
                    "call transferred items"
                } else {
                    "inline transferred items"
                };
                Census::domain(op, count, 0);
                std::mem::replace(&mut d.items, Data::empty(count))
            } else if let Some(fields) = call.and_then(|c| c.items.fields.as_ref()) {
                fields.bind(&d.items, None)
            } else if let Some((imports, commit)) = member.filter(|_| {
                d.independent()
                    && step
                        .proof
                        .member
                        .as_ref()
                        .is_some_and(|m| m.peers() || m.projectable(parent))
            }) {
                d.member_scope(&imports.bind(parent, None), Some(commit))
            } else {
                Selection::bind(map, parent, d)
            };
            Selection {
                mapping,
                data,
                domain,
                shells,
            }
        } else {
            Selection {
                mapping,
                data: selected,
                domain: None,
                shells: None,
            }
        }
    }

    // The clock, zone and site labels are shared by the activation. Only
    // streams (including transitive calls and hosts) need row coordinates.
    // Build those for the live wave, never for skipped siblings.
    fn location(&self, ctx: &EvaluationContext, wave: &Rows) -> EvaluationContext {
        if let Some(domain) = &self.domain {
            match self.mapping.waves {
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
            _ => history.borrow_rows(&wave.iter().map(|i| at.row(self.owner(i))).collect()),
        }
    }

    // Select versions in parent coordinates before a complete list wave
    // broadcasts them. A sparse wave already carries its exact parent rows.
    // Only access to live receivers requires an eager object per scope.
    fn history_operand(
        plan: &History,
        history: &Data<'a>,
        at: &Rows,
        domain: Option<&Domain<'a>>,
        input: &Data<'a>,
    ) -> Option<crate::compiled::leaf::Leaf<'a>> {
        use crate::compiled::leaf::Leaf;
        let rows = input.rows;
        let expand = |data: Data<'a>| match domain {
            Some(domain) => domain.parents(&data),
            None => data,
        };
        let (projection, access) = match plan {
            History::None | History::Inherit => return None,
            History::KeyOnly => {
                Census::domain("history key only", rows, 0);
                return Some(Leaf::nulls(rows));
            }
            History::Kind => {
                // The binding is an object even when no site is live.
                // Keep it structural for Lane's type and null queries.
                Census::domain("history type only", rows, 0);
                return Some(Data::empty(rows).history_object());
            }
            History::Names => {
                // Keys inspect the insertion masks of this exact selection.
                // The linker already discarded all unobserved payloads.
                Census::domain("history names selected", rows, 0);
                return Some(expand(at.pick(history)).history_object());
            }
            History::Fields(fields, access) => (fields.project(history, at.selected()), access),
            History::Whole(access) => (None, access),
        };
        if let Some(projected) = projection {
            Census::domain("history projected parents", projected.rows, 0);
            return Some(access.bind(expand(projected), Some(input)));
        }
        Census::domain("history full rows", rows, 0);
        Some(access.bind(expand(at.pick(history)), None))
    }

    fn local_history(
        &self,
        plan: &History,
        history: &Data<'a>,
        at: &Rows,
        wave: &Rows,
        input: &Data<'a>,
    ) -> Option<crate::compiled::leaf::Leaf<'a>> {
        if wave.len() == self.data.rows {
            return Self::history_operand(plan, history, at, self.domain.as_ref(), input);
        }
        if matches!(
            plan,
            History::None | History::Inherit | History::KeyOnly | History::Kind
        ) {
            return Self::history_operand(plan, history, at, None, input);
        }
        let parents = wave.iter().map(|i| at.row(self.owner(i))).collect();
        Self::history_operand(plan, history, &parents, None, input)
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

    fn mark(&self, step: &LinkedStep, compact: &Data<'_>) {
        if let Some(map) = step
            .action
            .map
            .as_ref()
            .filter(|_| cfg!(test) || Census::on())
        {
            let receiver = map.name.as_deref().unwrap_or("");
            let issue = if compact.fields.first_slot(receiver).is_some() || compact.root().is_some()
            {
                "list receiver issue"
            } else {
                "list field issue"
            };
            Census::domain(issue, compact.rows, 0);
        }
    }

    fn batches(&self, all: &Rows, step: &LinkedStep) -> smallvec::SmallVec<[Rows; 1]> {
        let n = self.data.rows;
        let waves = match (&self.domain, self.mapping.items) {
            (Some(d), Items::Named(Receiver::Candidate, _)) if d.independent() => Waves::Together,
            (Some(d), Items::Named(Receiver::Candidate, _)) if d.items.root().is_some() => {
                Waves::Ordered
            }
            _ => self.mapping.waves,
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
                    smallvec::SmallVec::from_buf([all.positions(n)])
                } else {
                    batches.into_iter().map(Rows::Picked).collect()
                }
            }
            _ => smallvec::SmallVec::from_buf([all.positions(n)]),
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

    fn project_return(
        step: &LinkedStep,
        mut output: Data<'a>,
        linked: Option<&bindings::Call>,
        projected: bool,
    ) -> Data<'a> {
        let named = projected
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
        // A producer may have exported additional fields for siblings.
        // Only its own readers observe this particular publication.
        if let Some(visible) = visible.filter(|_| !named || step.memo == Memo::Save) {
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
        output
    }

    fn publish(
        &mut self,
        step: &LinkedStep,
        mut parent: Data<'a>,
        values: Data<'a>,
        observations: &mut [Facts<'a>],
        enhanced: bool,
        linked: Option<&bindings::Call>,
        projection: Option<&bindings::Return>,
        caller: Option<Observer<'_>>,
        scope: Option<&mut bindings::Scope>,
        view: &mut View<'a>,
        returned: View<'a>,
        collected: Option<(observation::Collected, &Payload<'a>)>,
        host: &dyn Host,
        packed_owner: Option<&Rc<()>>,
        opened: &[data::Opened<'a>],
    ) -> Data<'a> {
        // Preserve a list and any captured item in the same coordinates
        // before a map seals its item fields behind new parent offsets.
        // Direct returns keep borrowing unmodified physical versions.
        let seal = |mut items: Data<'a>| {
            if let Some(owner) = packed_owner {
                items.bind_escaped_lists(owner);
            }
            items
        };
        let mut changes = None;
        let mut output = match self.mapping.items {
            Items::Rows => values,
            Items::Named(receiver, commit) => {
                let d = self.domain.as_mut().unwrap();
                let map = step.action.map.as_ref().unwrap();
                let mut item = self.data.clone();
                if receiver != Receiver::Ordered && !d.staged() {
                    let mut values = values;
                    if commit == Commit::Assign {
                        d.prepare_stores(&mut item, &mut values);
                    }
                    item = commit.apply(item, values);
                    if d.owner_store && item.tracking.is_none() {
                        // A sparse written table rejoins through Data::weave.
                        // Its wrappers still belong to the original domain.
                        item.tracking = self.data.tracking.clone();
                    }
                    if enhanced {
                        capture(step, &item, None, observations.iter_mut().enumerate());
                    }
                }
                d.publish(&mut parent, map, seal(item));
                return parent;
            }
            Items::Patch { .. } => {
                let d = self.domain.as_ref().unwrap();
                let items = if self.shells.is_some()
                    && step.plan.item_return.as_ref().is_some_and(|plan| {
                        matches!(plan.source, proof::Recollect::Sibling { flat: true, .. })
                    }) {
                    let (items, mask) = d.items.clone().patch_sibling(&values, opened);
                    changes = mask;
                    items
                } else {
                    d.items.clone().patch_opened(&values, opened)
                };
                Data::one(Arc::from(""), d.collect(seal(items)))
            }
            Items::Collect(_) => Data::one(
                Arc::from(""),
                self.domain.as_ref().unwrap().collect(seal(values)),
            ),
        };
        if view.present() {
            // A mapped return is the collected list. A scalar call retains
            // its whole logical return before projection and any wrapper.
            let raw = match step.plan.view {
                ResultView::Return | ResultView::Results if returned.present() => returned,
                ResultView::Collected => collected
                    .and_then(|(field, payload)| field.view(step, &output, payload))
                    .unwrap_or_else(|| View::capture(&output, host)),
                ResultView::Capture if returned.present() => {
                    returned.collected(self.domain.take().expect("frozen mapped return"))
                }
                ResultView::Parent => view.clone(),
                _ => View::capture(&output, host),
            };
            *view = raw.publish(view, &step.action.publish);
        }
        let visible = linked.and_then(|c| c.visible.as_ref());
        output = Self::project_return(
            step,
            output,
            linked,
            projection.is_some() && self.mapping.items == Items::Rows,
        );
        // Capture the same logical transition above on both paths. Only
        // complete mapped returns can install the already-merged list.
        let mut sibling = None;
        if let Some(plan) = &step.plan.item_return {
            if let Some((domain, binding)) = self.domain.as_ref().and_then(|domain| {
                domain
                    .bind_return(plan, &mut parent, &output, self.shells.as_ref())
                    .map(|binding| (domain, binding))
            }) {
                if matches!(plan.source, proof::Recollect::Sibling { .. }) {
                    sibling = Some(binding.sibling(domain, changes));
                } else {
                    binding.install();
                    return parent;
                }
            } else {
                Census::domain("packed list return rejected", parent.rows, 0);
            }
        }
        if let Some(source) = self.shells.take() {
            Domain::restore_shells(
                &mut parent,
                sibling,
                source,
                &step.access.shells,
                caller,
                &mut output,
            );
        }
        match step.plan.publication {
            Publication::Patch if view.present() => view.patch(parent, &output, visible, opened),
            Publication::Patch => parent.patch_opened(&output, opened),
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
                Forward::Checked | Forward::Patch => {
                    // An existing ancestor can be scalar, null or shared.
                    // Duplicate fields write the first slot and read the last.
                    // A patch must also account for any visible subtree.
                    if source.root().is_some()
                        || c.outputs.iter().any(|key| {
                            source.fields.ancestor(key, false).is_some()
                                || source.fields.first_slot(key) != source.fields.last_slot(key)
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
        Self::schedule(task, activation, matches!(entry, Entry::Writer))
    }

    #[inline(always)]
    fn schedule<'s>(
        task: impl Future<Output = Run<'a>> + 's,
        activation: effects::Activation,
        writer: bool,
    ) -> Started<'s, 'a> {
        use super::effects::Activation;
        let bytes = std::mem::size_of_val(&task);
        Census::movement("activation future", 1, bytes);
        let reason = match activation {
            Activation::Ready(levels) if bytes.saturating_mul(levels as usize) <= 64 * 1024 => {
                let label = if writer {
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
            Activation::Ready(_) if writer => "boxed large writer",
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
        Census::domain("vm frame", n, 0);
        let trace = self.options.trace;
        let clean = match entry {
            Entry::Root { .. } => self.options.clean_graph && !trace,
            Entry::Child { clean, .. } => clean,
            Entry::Writer => false,
        };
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
            observer: (!matches!(entry, Entry::Root { .. })).then_some(observer),
            root_return: fun.effects.root_return.as_deref().filter(|_| clean),
            pc: 0,
            returns: match entry {
                Entry::Child { returns, .. } => returns,
                _ => &[],
            },
            normalized: match entry {
                Entry::Root { normalized, .. } => normalized,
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
                Events::new(n, fun.scratch.events)
            } else {
                Events::default()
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
        let view = if trace && fun.carry_trace && !view.present() {
            if fun.effects.calls {
                Census::domain("trace graph argument rows", input.rows, 0);
            }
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
        let bindings = match entry {
            Entry::Root { bindings, .. } => bindings,
            _ => None,
        };
        let mut intervals = references::Intervals::new(bindings, fun.code.len());
        let mut next = 0;
        let mut residual: Option<(usize, &bindings::Writer)> = None;
        while intervals.advance(next, |binding| {
            Census::domain("reference version bound", n, 0);
            binding.project(&mut frame.slots[Slot::INPUT.0].as_mut().unwrap().data);
        }) {
            let pc = match &mut routes {
                Some(routes) => routes.take(&mut frame.mask).unwrap_or_else(|| {
                    frame.mask.clear();
                    fun.code.len() - 1
                }),
                None => next,
            };
            frame.pc = pc;
            let op = &fun.code[pc];
            if residual.is_some_and(|(end, _)| end == pc) {
                frame.mask.clear();
                residual = None;
            }
            if !separate && masked.is_none() && frame.mask.is_empty() {
                if let Some(block) = op.block.as_deref().filter(|b| b.members.is_some()) {
                    let end = pc + block.issues.len();
                    if self.member_columns(&mut frame, &fun.code[pc..end], context) {
                        // Every store updates the same slot. A mixed
                        // collection leaves the exceptional parents on
                        // the ordinary stream for exactly this interval.
                        debug_assert!(fun.code[pc..end].iter().all(|op| op.release.is_empty()));
                        if frame.mask.is_empty() {
                            next = end;
                            continue;
                        }
                    }
                    // Even if every group rejected promotion, the exact
                    // collection and the external reads still suffice.
                    let members = block.members.as_ref().unwrap();
                    if !frame.mask.is_empty()
                        || frame.slots[op.step.action.dst.0].as_ref().is_some_and(|v| {
                            !v.view.present() && members.proof.slot(&v.data).is_some()
                        })
                    {
                        residual = Some((end, &members.residual));
                    }
                }
            }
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
            let calls = frame.depth.saturating_add(1) < self.options.max_depth;
            #[cfg(test)]
            let calls = calls && !crate::compiled::controls::Controls::get().row_children;
            if !separate && masked.is_none() {
                if let Some(branch) = op
                    .branch
                    .as_deref()
                    .filter(|b| b.accepts(calls, trace && self.options.enhanced))
                {
                    masked = frame.masked(
                        branch,
                        &fun.code[pc..],
                        &self.program.functions,
                        trace.then_some(&*self.host),
                        &self.runner,
                        &mut self.registers,
                    );
                    if masked.is_none() {
                        Census::domain("branch shape boundary", n, 0);
                    }
                }
            }
            // Both observed and ordinary calls use the linked schedule.
            // A relayed projection owns the output coordinates of a deeper
            // activation. Depth failures also stay at their original site.
            let inline = match &op.step.binding {
                Binding::Call(call) if frame.returns.is_empty() && calls => call.inline.as_deref(),
                _ => None,
            };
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
                    if let Some(fork) = &op.step.fork {
                        data.fork(fork, self.runner.active_packed_owner());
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
                && (op.block.as_ref().is_some_and(|b| b.members.is_none()) || inline.is_some())
                && !matches!(entry, Entry::Child { rejected: Some(plan), .. } if plan.start() == pc)
                && self.columns(&mut frame, &fun.code[pc..], context, inline)
            {
                end =
                    pc + inline.map_or_else(|| op.block.as_ref().unwrap().issues.len(), |p| p.span);
            } else if op.fusion.as_ref().is_some_and(|f| {
                separate || op.step.plan.choice.separate(trace) || !op.accepts(f, &frame)
            }) {
                // Select the schedule before issuing any of its effects.
                for step in op.stages() {
                    self.step(&mut frame, step, context, None, residual.map(|(_, w)| w))
                        .await;
                }
            } else {
                self.step(
                    &mut frame,
                    &op.step,
                    context,
                    op.fusion.as_ref(),
                    residual.map(|(_, w)| w),
                )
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

    fn member_columns(
        &mut self,
        frame: &mut Frame<'a, '_>,
        code: &[Instruction],
        context: &EvaluationContext,
    ) -> bool {
        #[cfg(test)]
        if crate::compiled::controls::Controls::get().row_loops {
            return false;
        }
        let first = &code[0];
        let plan = first.block.as_ref().unwrap().members.as_deref().unwrap();
        let dst = first.step.action.dst;
        let Some(value) = frame.slots[dst.0].as_ref() else {
            return false;
        };
        if value.view.present() || plan.proof.slot(&value.data).is_none() {
            return false;
        }
        let (at, mut parent, view) = frame.gather(&first.step, None, false);
        if at.is_empty() {
            frame.put(dst, true, &at, parent, view, None);
            return true;
        }
        let slot = frame
            .prepare_members(&mut parent, &at, &first.step, &plan.proof)
            .expect("selected member keeps its slot");
        let groups = Domain::field_groups(&parent.fields[slot].1);
        let mut admitted = false;
        let mut residual = Vec::new();
        // Every group borrows the same prepared receiver. Install the
        // collection once, after all eligible groups finish reading it.
        let path = plan.proof.path();
        let mut fragments = Vec::with_capacity(groups.len());
        let groups = groups
            .iter()
            .map(Some)
            .chain(groups.is_empty().then_some(None));
        for group in groups {
            let positions = match group {
                Some(rows) => rows.iter().map(|&i| at.row(i)).collect(),
                None => at.clone(),
            };
            let Some(registers::BoundMembers { block, domain }) =
                registers::BoundMembers::bind(code, &parent, group, self.options.enhanced)
            else {
                Census::domain("member interval rejected", positions.len(), 0);
                if let Some(rows) = group {
                    residual.extend(positions.iter());
                    let previous = parent.fields[slot].1.borrow_rows(rows);
                    fragments.push((rows.clone(), Data::one(path.clone(), previous)));
                }
                continue;
            };
            admitted = true;
            Census::domain("member interval parents", positions.len(), 0);
            Census::domain("member interval items", domain.items.rows, 0);
            let mut owners = self.errors.acquire(positions.len());
            let mut errors = self.errors.acquire(domain.items.rows);
            let issued = self.issue_columns(
                block,
                View::default(),
                context,
                positions.selected().map(AsRef::as_ref),
                &mut errors,
                &mut frame.events,
                None,
                Some(MemberRows {
                    domain: &domain,
                    errors: &mut owners,
                    live: None,
                }),
            );
            self.errors.release(errors);
            frame.restore_failures(&positions, owners, &mut self.errors);
            let list = (!issued.output.fields.is_empty()).then(|| {
                let mut items = domain.member_output(&issued.output);
                if let Some(owner) = self.runner.active_packed_owner() {
                    items.bind_escaped_lists(owner);
                }
                domain.collect(items)
            });
            if let Some(rows) = group {
                let list = list.unwrap_or_else(|| parent.fields[slot].1.borrow_rows(rows));
                fragments.push((rows.clone(), Data::one(path.clone(), list)));
            } else if let Some(list) = list {
                parent.write(path.clone(), list);
            }
        }
        if admitted && !fragments.is_empty() {
            parent = parent.weave_member(path, fragments);
        }
        frame.put(dst, true, &at, parent, view, None);
        if admitted && !residual.is_empty() {
            frame.mask.resize(frame.all.len(), false);
            for row in residual {
                frame.mask[row] = true;
            }
        }
        admitted
    }

    fn columns(
        &mut self,
        frame: &mut Frame<'a, '_>,
        code: &[Instruction],
        context: &EvaluationContext,
        inline: Option<&registers::Inline>,
    ) -> bool {
        let first = &code[0];
        let (src, arm, ownership) = match first.step.plan.input {
            Input::Arm(src, arm, ownership) => (src, Some(arm), ownership),
            input => {
                let (src, ownership) = input.direct();
                (src, None, ownership)
            }
        };
        let Some(value) = frame.slots[src.0].as_ref() else {
            return false;
        };
        let at = frame.active(value, arm);
        let dense = at.len() == frame.all.len();
        let selected = if dense { None } else { at.selected() };
        let mut scope = frame.writer_scope.take();
        let value = frame.slots[src.0].as_mut().unwrap();
        let program = self.program;
        let admitted = match inline {
            Some(plan) => plan.bind(
                &program.functions,
                code,
                &mut value.data,
                selected,
                ownership,
                frame.normalized,
            ),
            None => registers::BoundBlock::bind(
                code,
                &mut value.data,
                selected,
                ownership,
                scope.as_mut().filter(|_| !frame.failures.any()),
            ),
        };
        let Some(bound) = admitted else {
            frame.writer_scope = scope;
            return false;
        };
        let view = value.view.pick(at.selected());
        if dense && ownership.transfers() {
            frame.slots[src.0] = None;
        }
        let last = &bound.code().outer().last().unwrap().step;
        let inplace = inline.map_or_else(|| first.block.as_ref().unwrap().inplace, |p| p.inplace);
        if at.is_empty() {
            let input = bound.into_input();
            frame.writer_scope = scope;
            frame.put(last.action.dst, inplace, &at, input, view, None);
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
            inline.and_then(|plan| plan.exports(self.options.enhanced)),
            None,
        );
        frame.writer_scope = scope;
        frame.restore_failures(&at, errors, &mut self.errors);
        let output = match inline {
            Some(plan) => plan.publish(last, issued.output, self.options.enhanced),
            None => issued.output,
        };
        frame.put(last.action.dst, inplace, &at, output, issued.view, None);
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
        events: &mut Events<'a>,
        demand: Option<&bindings::Return>,
        mut members: Option<MemberRows<'_, 'a>>,
    ) -> Issued<'a> {
        let count = bound.input().rows;
        let code = bound.code();
        let join_entry = code.replacing() && bound.input().nulls.is_some();
        debug_assert_eq!(count, errors.len());
        debug_assert!(!errors.any());
        let mut active: Option<Rc<[usize]>> = None;
        let (mut live, mut probes) = bound.open(
            &mut view,
            self.host,
            self.options.trace,
            self.options.enhanced,
            demand.is_some(),
            data::RowAccess::Lane(&self.runner),
            &mut self.registers,
        );
        let mut child = None;
        for (i, op) in code.iter().enumerate() {
            let parts = live.parts(
                i,
                op.step.plan.choice.separate(self.options.trace)
                    || members
                        .as_ref()
                        .is_some_and(|m| m.domain.writable().is_some()),
            );
            for n in 0..parts.max(1) {
                let count_live = active.as_ref().map_or(count, |rows| rows.len());
                if count_live == 0 {
                    // Empty owners still visit the remaining sources. There
                    // are no values or item traces for Lane to produce.
                    if let Some(m) = &members {
                        let owners = m.live.as_ref().map_or(m.errors.len(), Vec::len);
                        if owners != 0 {
                            for source in code.iter().skip(i).flat_map(Instruction::sources).skip(n)
                            {
                                Census::domain("empty member source", owners, 0);
                                let Some(site) =
                                    source.observation.site().filter(|_| probes.is_some())
                                else {
                                    continue;
                                };
                                events.push(
                                    site,
                                    &view,
                                    &view,
                                    0,
                                    Payload::None,
                                    None,
                                    owners,
                                    outer.is_none() && m.live.is_none(),
                                    |j| {
                                        let row = m.live.as_ref().map_or(j, |live| live[j]);
                                        Some((outer.map_or(row, |rows| rows[row]), row, j, false))
                                    },
                                );
                            }
                        }
                    }
                    live.discard(&mut self.registers);
                    return Issued {
                        output: Data::empty(count),
                        view,
                        survivors: active,
                    };
                }
                let part = (parts != 0).then_some(n);
                let (step, stages) = match part {
                    Some(n) => (&op.stages()[n], &[][..]),
                    None => (&op.step, op.stages()),
                };
                self.laned += stages.len().max(1);
                Self::mark(step, count_live, !stages.is_empty());
                if members.is_some() {
                    Census::domain("list field issue", count_live, 0);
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
                let domain = members.as_ref().map(|m| m.domain);
                let writes = live.issue(i, part, &mut kernel, active.as_ref(), domain);
                drop(kernel);
                let failed = errors.count() != prior;
                let mut item_faults = Vec::new();
                if let Some(m) = members.as_mut().filter(|_| failed) {
                    if probes.is_some() {
                        item_faults.resize(count, None);
                    }
                    errors.transfer(|item, error| {
                        if let Some(stage) = item_faults.get_mut(item) {
                            *stage = Some(error.stage);
                        }
                        m.errors.item(
                            m.domain.offsets.owner(item),
                            error,
                            (!stages.is_empty()).then_some(&step.plan.choice),
                        );
                    });
                }
                if let Some(probes) = &mut probes {
                    let (rows, faults) = match &members {
                        Some(m) => (m.live.as_deref(), &*m.errors),
                        None => (active.as_deref(), &*errors),
                    };
                    let elapsed = start.unwrap().elapsed().as_nanos() as u64;
                    if let Some((stage, caller)) = code.child(i) {
                        let output = observation::ChildTrace::issue(
                            &mut child,
                            &self.program.functions,
                            stage,
                            caller,
                            || probes.current(),
                            code.normalized(),
                            self.options.enhanced,
                            observation::CallRows {
                                join_entry: i == 0 && join_entry,
                                selected: active.as_ref(),
                                outer,
                                failures: errors,
                                failed,
                            },
                            &writes,
                            events,
                            elapsed,
                        );
                        if let Some(output) = output {
                            probes.replace(output);
                        }
                    } else {
                        probes.compute(
                            events,
                            step,
                            stages,
                            outer,
                            rows,
                            domain,
                            &writes,
                            observation::FaultRows::dense(faults),
                            &item_faults,
                            elapsed,
                        );
                    }
                }
                if failed {
                    // Observe the physical stage before rebasing its fault.
                    // A successful issue never walks the error slots. After
                    // a fault, compact only the current live selection.
                    let len = active.as_ref().map_or(count, |rows| rows.len());
                    Census::domain("register failure rows", len, 0);
                    if let Some(m) = &mut members {
                        let rows = m.live.get_or_insert_with(|| (0..m.errors.len()).collect());
                        let mut reached = 0;
                        rows.retain(|&row| {
                            if let Some(error) = m.errors.get_mut(row) {
                                if !stages.is_empty() {
                                    reached =
                                        reached.max(step.plan.choice.priority(error.stage).0 + 1);
                                }
                                Frame::locate(error, step, stages);
                                false
                            } else {
                                true
                            }
                        });
                        let items: Rc<[usize]> =
                            rows.iter().flat_map(|&r| m.domain.range(r)).collect();
                        // A fused issue can lose its last nonempty owner before
                        // its final stage. The suffix is visible only to the
                        // empty owners. Probes already visited those sources.
                        if items.is_empty() && reached < stages.len() {
                            self.laned -= stages.len() - reached;
                            if !rows.is_empty() {
                                for _ in &stages[reached..] {
                                    Census::domain("empty member source", rows.len(), 0);
                                }
                            }
                        }
                        active = Some(items);
                        continue;
                    }
                    let caller = code.child(i).map(|(_, caller)| caller);
                    let rows: Rc<[usize]> = (0..len)
                        .filter_map(|i| {
                            let row = active.as_ref().map_or(i, |rows| rows[i]);
                            if let Some(error) = errors.get_mut(row) {
                                Frame::locate(error, step, stages);
                                if let Some(caller) = caller {
                                    let child = errors.take(row).unwrap();
                                    errors.record(row, || child.wrapped(caller.observation.site()));
                                }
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
        let last = &code.outer().last().unwrap().step;
        if let Some(fork) = &last.fork {
            output.fork(fork, self.runner.active_packed_owner());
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

    fn call_returns<'p>(
        linked: Option<&'p bindings::Call>,
        inherited: &'p [bindings::Return],
        pc: usize,
        trace: bool,
        observed: bool,
        n: usize,
    ) -> &'p [bindings::Return] {
        match linked {
            Some(_) if inherited.len() > 1 && inherited[0].relay == Some(pc) => {
                Census::domain("relayed return", n, 0);
                &inherited[1..]
            }
            Some(call) if trace && (call.observed || observed) => {
                if !call.demand.is_empty() {
                    Census::domain("observed full return", n, 0);
                }
                &[][..]
            }
            Some(call) => call.demand.as_ref(),
            None => &[],
        }
    }

    fn fold_relays() -> bool {
        #[cfg(test)]
        if crate::compiled::controls::Controls::get().row_children {
            return false;
        }
        true
    }

    #[inline(never)]
    fn mapped_call<'s>(
        &'s mut self,
        body: proof::MappedCall,
        fun: &'s Function,
        input: Data<'a>,
        view: View<'a>,
        context: &'s EvaluationContext,
        depth: usize,
        returns: &'s [bindings::Return],
        failures: Faults,
    ) -> Started<'s, 'a> {
        let activation = if Self::fold_relays() {
            body.activation()
        } else {
            fun.effects.activation
        };
        let task = self.mapped(
            body,
            fun,
            input,
            view,
            context,
            depth,
            MappedEntry::Child { returns },
            failures,
        );
        Self::schedule(task, activation, false)
    }

    // Direct relays share one activation with the first actual operation.
    // Entry provenance is independent of graph depth. Only a real child
    // crossing establishes that the argument has been normalized.
    async fn mapped<'s>(
        &'s mut self,
        mut body: proof::MappedCall,
        mut fun: &'s Function,
        mut input: Data<'a>,
        mut view: View<'a>,
        context: &'s EvaluationContext,
        mut depth: usize,
        entry: MappedEntry<'s>,
        mut failures: Faults,
    ) -> Run<'a> {
        let (mut kind, mut normalized, mut returns) = match entry {
            MappedEntry::Root { normalized } => ("mapped root", normalized, &[][..]),
            MappedEntry::Child { returns } => ("mapped child", true, returns),
        };
        let program = self.program;
        let rows = input.rows;
        let at = Rows::all(rows);
        let trace = self.options.trace;
        Census::domain("mapped activation", rows, 0);
        let mut relays = smallvec::SmallVec::<[Relay<'_, 'a>; 1]>::new();
        let mut location: Option<EvaluationContext> = None;
        let (mut site, mut applied) = loop {
            Census::domain(kind, rows, 0);
            kind = "mapped child";
            self.registers.plan(fun.scratch.registers);
            let mut events = if trace {
                Events::new(rows, fun.scratch.events)
            } else {
                Events::default()
            };
            if trace && fun.carry_trace && !view.present() {
                if fun.effects.calls {
                    Census::domain("trace graph argument rows", rows, 0);
                }
                view = View::capture(&input, self.host);
            }
            let pc = body.pc();
            if trace && pc != 0 {
                self.pass(&fun.code[0].step, &input, &view, None, &mut events, None);
            }
            let step = &fun.code[pc].step;
            let linked = match &step.binding {
                Binding::Call(call) => Some(call.binding(trace, self.options.enhanced)),
                _ => None,
            };
            transfer_fields(
                &mut input,
                linked.and_then(bindings::Call::gather),
                linked.is_some_and(|call| call.argument == Argument::Select),
            );
            if body.joins() {
                input = joined(input, &mut view);
            }
            let observed = step.observation.site().filter(|_| trace);
            let site = MappedSite {
                step,
                ending: body.ending(fun),
                demand: returns.first(),
                start: observed.map(|_| Instant::now()),
                before: if observed.is_none() || !step.observation.full() {
                    View::default()
                } else if view.present() {
                    view.clone()
                } else {
                    View::capture(&input, self.host)
                },
                events,
            };
            let ctx = location.as_ref().unwrap_or(context);
            // A depth fault is issued at the original site. In particular
            // it has skipped facts and no child, even inside a relay chain.
            if Self::fold_relays()
                && body.relay()
                && rows != 0
                && depth.saturating_add(1) < self.options.max_depth
            {
                let Op::Call(target) = &step.action.op else {
                    unreachable!()
                };
                let call = linked.expect("linked relay");
                let carry = view.present();
                returns = Self::call_returns(linked, returns, pc, trace, carry, rows);
                let dates = step.dates.bind(normalized);
                call.prepare(&mut input, false, dates);
                view = view.child(!dates.ready());
                if let Some(label) = step.action.context {
                    location = Some(ctx.nested(label));
                }
                if !returns.is_empty() {
                    Census::domain("projected child return", rows, 0);
                }
                Census::domain("folded mapped relay", rows, 0);
                relays.push(Relay {
                    site,
                    call,
                    carry,
                    projected: !returns.is_empty(),
                });
                depth += 1;
                normalized = true;
                body = call.mapped.expect("mapped relay target");
                fun = &program.functions[target.0];
                continue;
            }
            Self::mark(step, rows, false);
            let applied = self
                .operate(
                    &mut Invocation {
                        scheduled: None,
                        pc,
                        depth,
                        returns,
                        normalized,
                    },
                    step,
                    &at,
                    ctx,
                    input,
                    view,
                    linked,
                    None,
                    step.plan.mapping(),
                    &mut failures,
                    observed.map_or(Trace::Off, Trace::Site),
                    &[],
                )
                .await;
            break (site, applied);
        };
        loop {
            let Applied {
                output,
                view,
                branches,
                wave,
                partitions,
            } = applied;
            debug_assert!(branches.is_none());
            let elapsed = site.start.map_or(0, |s| s.elapsed().as_nanos() as u64);
            failures.visit(|error| Frame::locate(error, site.step, &[]));
            if let Some(id) = site.step.observation.site().filter(|_| trace) {
                self.observe(
                    Trace::Site(id),
                    &site.before,
                    &output,
                    &view,
                    elapsed,
                    wave,
                    partitions,
                    &at,
                    &failures,
                    &mut site.events,
                );
            }
            let survivors = (site.ending.is_some() && failures.any())
                .then(|| (0..rows).filter(|&r| failures[r].is_none()).collect());
            let done = self.finish_call(
                Issued {
                    output,
                    view,
                    survivors,
                },
                site.ending,
                site.demand,
                failures,
                site.events,
            );
            let Some(relay) = relays.pop() else {
                return done;
            };
            site = relay.site;
            failures = done.failures;
            failures.wrap(site.step.observation.site());
            let payload = if site.start.is_some() {
                Payload::Call(done.events.freeze())
            } else {
                Payload::None
            };
            let output = done.data;
            let view = if !relay.carry {
                View::default()
            } else if done.view.present() {
                done.view
            } else {
                View::capture(&output, self.host)
            };
            let output =
                Selection::project_return(site.step, output, Some(relay.call), relay.projected);
            applied = Applied {
                output,
                view,
                branches: None,
                wave: (payload, None),
                partitions: Vec::new(),
            };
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
        mut view: View<'a>,
        context: &EvaluationContext,
        mut failures: Faults,
    ) -> Run<'a> {
        let input = issue.block.input();
        let rows = input.rows;
        Census::domain("register child", rows, 0);
        let mut events = if self.options.trace {
            Events::new(rows, issue.events)
        } else {
            Events::default()
        };
        if let Some(entry) = issue.entry.filter(|_| self.options.trace) {
            Self::mark(entry, rows, false);
            // This synchronous child bypasses the ordinary frame entry.
            // A projected caller may have supplied its frozen argument.
            if entry.observation.full() && !view.present() {
                view = View::capture(input, self.host);
            }
            self.pass(entry, input, &view, None, &mut events, None);
        }
        let issued = self.issue_columns(
            issue.block,
            view,
            context,
            None,
            &mut failures,
            &mut events,
            demand,
            None,
        );
        if let Some((terminal, sink)) = issue.ending.filter(|_| self.options.trace) {
            let live = issued.survivors.as_ref().map_or(rows, |at| at.len());
            if live != 0 {
                Self::mark(terminal, live, false);
                Self::mark(sink, live, false);
            }
        }
        self.finish_call(issued, issue.ending, None, failures, events)
    }

    fn finish_call(
        &self,
        issued: Issued<'a>,
        ending: Option<(&LinkedStep, &LinkedStep)>,
        demand: Option<&bindings::Return>,
        failures: Faults,
        mut events: Events<'a>,
    ) -> Run<'a> {
        let Issued {
            mut output,
            mut view,
            survivors,
        } = issued;
        let rows = failures.len();
        if let Some((terminal, sink)) = ending {
            let count = survivors.as_ref().map_or(rows, |at| at.len());
            if count != 0 {
                if let Some(at) = &survivors {
                    output = output.borrow_rows(at);
                    view = view.pick(Some(at));
                }
                if self.options.trace {
                    output = joined(output, &mut view);
                    self.pass(
                        terminal,
                        &output,
                        &view,
                        survivors.as_deref(),
                        &mut events,
                        None,
                    );
                } else {
                    output = output.into_join();
                }
                let early = demand.is_some() && output.root().is_none() && output.nulls.is_none();
                if let Some(fields) = demand.filter(|_| early) {
                    fields.retain(&mut output);
                }
                let Input::Sink(_, _, action) = sink.plan.input else {
                    unreachable!("linear child ending")
                };
                output = action.apply(output);
                if let Some(fields) = demand.filter(|_| !early) {
                    fields.retain(&mut output);
                }
                view = view.joined(true);
                if let Some(at) = &survivors {
                    let mut all = Data::empty(rows);
                    all.scatter(at, output);
                    output = all;
                    let mut full = View::default();
                    full.scatter(at, view);
                    view = full;
                }
            } else {
                output = Data::empty(rows);
                view = View::default();
            }
        } else if let Some(fields) = demand {
            fields.retain(&mut output);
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
        if cfg!(test) || Census::on() {
            if let plan::ChoiceDelivery::Fused(sites) = &step.plan.choice {
                Census::domain("fused choice sites", rows * sites.len(), 0);
            }
        }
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
        rows: Option<&[usize]>,
        events: &mut Events<'a>,
        start: Option<Instant>,
    ) {
        if !self.options.trace {
            return;
        }
        if step.observation.site().is_none() {
            return;
        }
        let start = start.unwrap_or_else(Instant::now);
        let before = if !step.observation.full() {
            View::default()
        } else if view.present() {
            view.clone()
        } else {
            View::capture(input, self.host)
        };
        let ns = start.elapsed().as_nanos() as u64;
        let dense = input.rows == events.len();
        observation::pass(step, events, &before, ns, input.rows, dense, |i| {
            Some(rows.map_or(i, |rows| rows[i]))
        });
    }

    fn register_writer(
        &mut self,
        function: &Function,
        input: &mut Data<'a>,
        scope: &mut Option<bindings::Scope>,
        context: &EvaluationContext,
    ) -> Option<Run<'a>> {
        let n = input.rows;
        let block = registers::BoundBlock::bind(
            &function.code,
            input,
            None,
            plan::Ownership::Update,
            scope.as_mut(),
        )?;
        Census::domain("writer register entry", n, 0);
        let mut failures = self.errors.acquire(n);
        let mut events = if self.options.trace {
            Events::new(n, function.scratch.events)
        } else {
            Events::default()
        };
        let issued = self.issue_columns(
            block,
            View::default(),
            context,
            None,
            &mut failures,
            &mut events,
            None,
            None,
        );
        Some(Run {
            data: issued.output,
            view: issued.view,
            writer_scope: scope.take(),
            failures,
            events,
            laned: 0,
            hosted: 0,
        })
    }

    // A visit covering a whole activation can borrow its root map.
    // Only a subset of the request needs per-root visitation bits.
    fn first_visit(&mut self, id: Id, frame: &Frame<'a, '_>) -> bool {
        let std::collections::hash_map::Entry::Vacant(entry) = self.seen.entry(id) else {
            return false;
        };
        let n = frame.all.len();
        entry.insert(if n == self.roots {
            Visits::All
        } else {
            let mut seen = vec![false; self.roots];
            for &row in frame.roots.as_deref().expect("projected writer roots") {
                seen[row] = true;
            }
            Visits::Partial(seen)
        });
        Census::movement("writer visit", n, 0);
        #[cfg(test)]
        inspect::column(inspect::ColumnEvent::Visit {
            target: id,
            rows: frame
                .roots
                .as_ref()
                .map_or_else(|| (0..n).collect(), |r| r.to_vec()),
        });
        true
    }

    async fn demand(
        &mut self,
        id: Id,
        parent: &mut Data<'a>,
        ctx: &EvaluationContext,
        frame: &mut Frame<'a, '_>,
        at: &Rows,
        demand: Demand<'_>,
        domain: Option<&mut Domain<'a>>,
        failures: &mut Faults,
    ) {
        let selected = match demand {
            Demand::Direct => None,
            Demand::Selected([]) => return,
            Demand::Selected(rows) => Some(rows),
        };
        let count = selected.map_or(parent.rows, <[usize]>::len);
        let (positions, keys): (Rc<[usize]>, Rc<[usize]>) = if !failures.any()
            && count == frame.all.len()
            && matches!(at, Rows::All(..))
            && self.first_visit(id, frame)
        {
            let rows = at.indices().clone();
            let keys = frame.roots.as_ref().unwrap_or(&rows).clone();
            (rows, keys)
        } else {
            let Visits::Partial(seen) = self
                .seen
                .entry(id)
                .or_insert_with(|| Visits::Partial(vec![false; self.roots]))
            else {
                return;
            };
            let mut positions = Vec::new();
            let mut keys = Vec::new();
            // Preserve the activation's first fault. A demand visits only
            // live predicates and unseen root requests, in selection order.
            for position in 0..count {
                let i = selected.map_or(position, |rows| rows[position]);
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
            Census::movement("writer visit", positions.len(), 0);
            #[cfg(test)]
            inspect::column(inspect::ColumnEvent::Visit {
                target: id,
                rows: keys.clone(),
            });
            (positions.into(), keys.into())
        };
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
        let mut argument = if transfer {
            Census::domain("writer transfer", parent.rows, 0);
            std::mem::replace(parent, Data::empty(positions.len()))
        } else if let Some(writer) = writer {
            writer.bind(parent, &positions, frame.writer_scope.as_mut())
        } else {
            Census::movement("writer full view", parent.fields.len(), 0);
            parent.borrow_rows(&positions)
        };
        let mut scope = if transfer {
            frame.writer_scope.take()
        } else {
            writer.map(|w| w.scope(&argument))
        };
        // A conditional leaf already has a compact argument. The ordinary
        // block guard still checks for a structural or retained receiver
        // before any work, including on a fresh sparse projection.
        let direct = if !self.separate
            && selected.is_some()
            && writer.is_some()
            && function
                .writer
                .as_ref()
                .is_some_and(|w| w.entry_plan == WriterEntry::Registers)
        {
            self.register_writer(function, &mut argument, &mut scope, &subset)
        } else {
            None
        };
        let mut result = if let Some(run) = direct {
            run
        } else {
            let (boundary, redirects) = frame
                .boundary
                .as_ref()
                .map(|b| b.child(at.indices(), &positions))
                .unzip();
            let run = match self.activate(
                id,
                FrameInput::writable(argument, boundary),
                &subset,
                Entry::Writer,
                frame.depth,
                Some(keys),
                None,
                None,
                scope,
                View::default(),
                &|row, path, ids| {
                    let local = positions[row];
                    // Already opened items may still observe these handles.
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
            run
        };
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
        if self.options.trace {
            frame
                .events
                .extend(result.events, dense, |i| at.row(positions[i]));
        }
    }

    // A resumed choice still uses Kernel's selection and value issues.
    // The one live environment owns all versions. Never keep a reference
    // to one of its leaves across the writer that can replace it.
    async fn choices(
        &mut self,
        frame: &mut Frame<'a, '_>,
        at: &Rows,
        ctx: &EvaluationContext,
        parent: &mut Data<'a>,
        step: &LinkedStep,
        plan: &proof::Continuation,
        start: Option<Instant>,
    ) {
        let program = self.program;
        let n = parent.rows;
        let mut failures = frame.take_failures(n, &mut self.errors);
        let mut pending = smallvec::SmallVec::<[Suspended; 1]>::new();
        let mut current = (step, plan, start);
        loop {
            let (step, plan, start) = current;
            let observe = self.options.trace && step.observation.site().is_some();
            // Descent only runs read-only predicates and binds existing
            // leaf handles. A demand that can change the prefix ends
            // descent. Revalidate the positions separately on return.
            let index = frame
                .writer_scope
                .as_mut()
                .and_then(|scope| scope.refresh(parent))
                .expect("guarded predicate prefix");
            index.retain(parent, step, self.runner.active_packed_owner());
            let mut kernel = Kernel::new(
                ctx,
                &mut self.runner,
                &mut failures,
                observe,
                self.options.enhanced,
            );
            kernel.bind_indexed(step, parent, index, &mut self.registers);
            let Picks::Choice(hits, passes) = Picks::select(step, &mut kernel, parent) else {
                unreachable!("linked choice")
            };
            kernel.release(&mut self.registers);
            let target = match plan {
                proof::Continuation::Common(id) => Some(*id),
                proof::Continuation::ByArm(arms) => {
                    let group = |i| hits.row(i).first().and_then(|&arm| arms[arm]);
                    let first = group(0);
                    let needs = &step.action.needs;
                    if let Some(split) = (1..n).find(|&i| group(i) != first) {
                        // Preserve the linked visit order, independently
                        // of the first row to choose each dependency.
                        let mut groups = vec![Vec::new(); needs.len()];
                        if let Some(slot) = first {
                            groups[slot].extend(0..split);
                        }
                        for i in split..n {
                            if let Some(slot) = group(i) {
                                groups[slot].push(i);
                            }
                        }
                        for (rows, need) in groups.iter().zip(needs) {
                            self.demand(
                                need.targets[0],
                                parent,
                                ctx,
                                frame,
                                at,
                                Demand::Selected(rows),
                                None,
                                &mut failures,
                            )
                            .await;
                        }
                        None
                    } else {
                        first.map(|i| needs[i].targets[0])
                    }
                }
            };
            pending.push(Suspended {
                step,
                hits,
                passes,
                start,
            });
            let Some(id) = target.filter(|_| failures.count() != n) else {
                break;
            };
            // A domain change, including a previous sparse visit, needs
            // normal root mapping and publication. Only an untouched,
            // complete selection can transfer the current environment.
            let fun = &program.functions[id.0];
            let next = fun
                .writer
                .as_ref()
                .filter(|w| w.entry_plan == WriterEntry::Resume && !failures.any())
                .and_then(|_| {
                    let step = &fun.code[0].step;
                    let Binding::Writer(_, writer) = &step.binding else {
                        unreachable!("linked continuation")
                    };
                    Some((step, writer.continuation()?))
                });
            if let Some((next, dispatch)) = next.filter(|_| self.first_visit(id, frame)) {
                Census::domain("writer transfer", n, 0);
                Self::mark(next, n, false);
                let start =
                    (self.options.trace && next.observation.site().is_some()).then(Instant::now);
                if next.access.mutates_receivers {
                    if let Some(owner) = self.runner.active_packed_owner() {
                        parent.bind_escaped_lists(owner);
                    }
                }
                current = (next, dispatch, start);
                continue;
            }
            self.demand(
                id,
                parent,
                ctx,
                frame,
                at,
                Demand::Selected(at.indices()),
                None,
                &mut failures,
            )
            .await;
            break;
        }
        while let Some(saved) = pending.pop() {
            self.resume(frame, parent, ctx, saved, &mut failures);
        }
        frame.restore_failures(at, failures, &mut self.errors);
    }

    fn resume(
        &mut self,
        frame: &mut Frame<'a, '_>,
        parent: &mut Data<'a>,
        ctx: &EvaluationContext,
        saved: Suspended<'_>,
        failures: &mut Faults,
    ) {
        let Suspended {
            step,
            hits,
            passes,
            start,
        } = saved;
        let n = parent.rows;
        self.laned += 1;
        let mut facts = Vec::new();
        let issued = n - failures.count();
        if issued != 0 {
            // Kernel::groups already excludes failed rows from each arm.
            // Match sparse publication by masking those positions, while
            // retaining the ordinary result and diagnostics of value faults.
            let live = failures.any().then(|| {
                let mut bits = vec![0; n.div_ceil(64)];
                for (i, error) in failures.iter().enumerate() {
                    if error.is_none() {
                        crate::compiled::leaf::Bits::on(&mut bits, i);
                    }
                }
                Rc::<[u64]>::from(bits)
            });
            if start.is_some() {
                observation::movement("trace wave facts", n, 0);
                facts = events::blanks(n);
            }
            // A rejected register leaf can enter the general writer and
            // return a different layout. Only the *value* needs rebinding.
            let index = frame
                .writer_scope
                .as_mut()
                .and_then(|scope| scope.refresh(parent));
            let mut kernel = Kernel::new(
                ctx,
                &mut self.runner,
                failures,
                start.is_some(),
                self.options.enhanced,
            );
            let projected = if let Some(index) = index.as_deref() {
                kernel.bind_indexed(step, parent, index, &mut self.registers);
                Census::domain("writer register resume", issued, 0);
                None
            } else {
                let Binding::Writer(_, writer) = &step.binding else {
                    unreachable!("linked continuation")
                };
                let fields = writer
                    .admit(parent, self.options.trace, self.options.enhanced, None)
                    .map(|binding| binding.local(parent, None));
                kernel.bind(step, fields.as_ref().unwrap_or(parent), &mut self.registers);
                Census::domain("writer rebound resume", issued, 0);
                fields
            };
            let Op::Choose(choice) = &step.action.op else {
                unreachable!("linked choice")
            };
            let (key, value) = kernel
                .finish_choice(
                    choice,
                    projected.as_ref().unwrap_or(parent),
                    &hits,
                    passes,
                    &mut facts,
                    live.as_ref(),
                )
                .expect("linked assignment");
            kernel.release(&mut self.registers);
            if let Some(index) = index {
                index.store(parent, key, value);
            } else {
                parent.write(key, value);
            }
            for (i, fact) in facts.iter_mut().enumerate() {
                fact.skipped = failures[i].is_some();
            }
            if start.is_some() && self.options.enhanced {
                capture(
                    step,
                    parent,
                    frame.writer_scope.as_mut(),
                    facts.iter_mut().enumerate(),
                );
            }
        }
        failures.visit(|err| Frame::locate(err, step, &[]));
        if let Some(start) = start {
            let site = step.observation.site().unwrap();
            let ns = start.elapsed().as_nanos() as u64;
            let view = View::default();
            frame.events.push(
                site,
                &view,
                &view,
                ns,
                Payload::full(facts),
                None,
                n,
                !failures.any(),
                |i| Some((i, i, i, failures[i].is_some())),
            );
        }
    }

    async fn step(
        &mut self,
        frame: &mut Frame<'a, '_>,
        step: &LinkedStep,
        context: &EvaluationContext,
        fusion: Option<&Fusion>,
        residual: Option<&bindings::Writer>,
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
            Binding::None => (None, residual.map(|w| (WriterSelection::Selected, w))),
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
            let selector = linked.is_some_and(|call| call.argument == Argument::Select);
            frame.gather(step, fields, selector)
        };
        if let Some(key) = step.action.gate.as_ref().filter(|_| writer.is_none()) {
            let gate = parent.read(key);
            let kept: Rc<[usize]> = (0..parent.rows).filter(|&i| !gate.null(i)).collect();
            view = view.pick(Some(&kept));
            parent = parent.borrow_rows(&kept);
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

        // A pass-through map can return a live item or its descendants
        // without writing to them. Bind those handles before opening spans.
        if step.access.mutates_receivers || matches!(step.plan.items, Items::Patch { .. }) {
            if let Some(owner) = self.runner.active_packed_owner() {
                parent.bind_escaped_lists(owner);
            }
        }
        // With only exact assignments, no cache observers, and no
        // ancestor receiver in the admitted index, prepare/protect has
        // no external handle to redirect. Existing aliased values still
        // require the same storage binding before the predicate runs.
        if !self.separate
            && writer.is_none()
            && !view.present()
            && frame.cached.is_empty()
            && frame.receivers.is_empty()
            && at.len() == frame.all.len()
        {
            if let Some(plan) = candidate.and_then(|(_, writer)| writer.continuation()) {
                if frame
                    .writer_scope
                    .as_mut()
                    .is_some_and(|scope| scope.indexed(&parent))
                {
                    self.choices(frame, &at, &ctx, &mut parent, step, plan, start)
                        .await;
                    frame.put(step.action.dst, true, &at, parent, view, None);
                    return;
                }
            }
        }
        let enhanced = trace && self.options.enhanced;
        let mapping = frame.prepare(&mut parent, &at, step, enhanced);
        let borrowed = linked.is_some_and(|call| call.borrow_record(&parent));
        if let Some(call) = linked.filter(|c| !borrowed && c.argument == Argument::Fork) {
            parent.fork_fields(false, call.arguments.as_ref());
        }
        if let effects::ItemShells::Siblings(source) = &step.access.shells {
            parent.retain(source, self.runner.active_packed_owner());
        }
        if !borrowed && !step.retain.is_empty() {
            let packed = self.runner.active_packed_owner();
            let index = frame
                .writer_scope
                .as_mut()
                .filter(|_| candidate.is_some_and(|(_, writer)| writer.has_local()))
                .and_then(|s| s.refresh(&parent));
            if let Some(index) = index {
                index.retain(&mut parent, step, packed);
            } else {
                for path in &step.retain {
                    parent.retain(path, packed);
                }
            }
        }
        for path in &step.expose {
            parent.expose(path);
        }
        if matches!(mapping.items, Items::Named(Receiver::Ordered, _)) {
            parent.expose(&step.action.map.as_ref().unwrap().path);
        }
        // Input, output and return slots often only transfer ownership.
        // Their masks, terminal behavior and receiver identity still apply.
        if step.plan.publication == Publication::Pass
            || step.plan.publication == Publication::PassUnlessEnhanced
                && !(observe && self.options.enhanced)
        {
            self.pass(
                step,
                &parent,
                &view,
                at.selected().map(AsRef::as_ref),
                &mut frame.events,
                start,
            );
            if step.action.terminal {
                frame.terminate(&at);
            }
            if let Some(fork) = &step.fork {
                parent.fork(fork, self.runner.active_packed_owner());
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
            for &id in ids {
                self.demand(
                    id,
                    &mut parent,
                    &ctx,
                    frame,
                    &at,
                    Demand::Direct,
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
        let Applied {
            mut output,
            view,
            branches,
            wave,
            partitions,
        } = self
            .operate(
                &mut Invocation {
                    pc: frame.pc,
                    depth: frame.depth,
                    normalized: frame.normalized,
                    returns: frame.returns,
                    scheduled: Some(frame),
                },
                step,
                &at,
                &ctx,
                parent,
                view,
                linked,
                local,
                mapping,
                &mut failures,
                capture,
                stages,
            )
            .await;
        if let Some(save) = step
            .plan
            .save
            .as_ref()
            .filter(|_| frame.root_return.is_none_or(proof::RootReturn::retain))
        {
            frame.remember(
                save,
                &step.remember_arms,
                branches.as_ref(),
                &at,
                &mut output,
            );
        }
        let elapsed = start.map_or(0, |s| s.elapsed().as_nanos() as u64);
        frame.finish_failures(&at, failures, step, stages, &mut self.errors);
        if step.action.terminal {
            frame.terminate(&at);
        }
        self.observe(
            capture,
            &before,
            &output,
            &view,
            elapsed,
            wave,
            partitions,
            &at,
            &frame.failures,
            &mut frame.events,
        );
        if let Some(fork) = &step.fork {
            output.fork(fork, self.runner.active_packed_owner());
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

    fn observe(
        &self,
        capture: Trace<'_>,
        before: &View<'a>,
        output: &Data<'a>,
        view: &View<'a>,
        elapsed: u64,
        wave: events::Wave<'a>,
        partitions: Vec<(Rc<[usize]>, events::Wave<'a>)>,
        at: &Rows,
        failures: &Faults,
        events: &mut Events<'a>,
    ) {
        if let Trace::Site(site) = capture {
            let after = if !before.present() {
                View::default()
            } else if view.present() {
                view.clone()
            } else {
                View::capture(output, self.host)
            };
            if partitions.is_empty() {
                events.push(
                    site,
                    before,
                    &after,
                    elapsed,
                    wave.0,
                    wave.1,
                    at.len(),
                    at.len() == events.len() && !failures.any(),
                    |i| {
                        let row = at.row(i);
                        Some((row, i, i, failures[row].is_some()))
                    },
                );
            } else {
                for (group, wave) in partitions {
                    events.push(
                        site,
                        before,
                        &after,
                        elapsed,
                        wave.0,
                        wave.1,
                        group.len(),
                        false,
                        |i| {
                            let row = at.row(group[i]);
                            Some((row, group[i], i, failures[row].is_some()))
                        },
                    );
                }
            }
        }
    }

    async fn operate(
        &mut self,
        frame: &mut Invocation<'_, 'a, '_>,
        step: &LinkedStep,
        at: &Rows,
        ctx: &EvaluationContext,
        mut parent: Data<'a>,
        mut view: View<'a>,
        linked: Option<&bindings::Call>,
        local: Option<bindings::Admitted<'_>>,
        mapping: plan::Mapping,
        failures: &mut Faults,
        capture: Trace<'_>,
        stages: &[LinkedStep],
    ) -> Applied<'a> {
        let observe = matches!(capture, Trace::Site(_));
        let enhanced = self.options.enhanced;
        let selected = match local.map(|w| w.local(&parent, frame.scope())) {
            Some(fields) => fields,
            None => Selection::select(
                step,
                &mut parent,
                frame.scheduled.as_deref().map(|f| &f.history),
                at,
                ctx,
                &mut self.runner,
                &mut self.registers,
                self.options,
                linked,
                failures,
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
        let projection = step
            .plan
            .operands
            .items(linked)
            .and_then(bindings::ItemOperands::opening);
        let (groups, inspection) = match mapping.partition {
            Partition::Whole => (Vec::new(), domain::Inspection::new(projection)),
            Partition::Lists => Domain::groups(selected.root().unwrap(), false, projection),
            Partition::Members => Domain::groups(selected.root().unwrap(), true, projection),
            Partition::Peers => (
                Domain::field_groups(selected.root().unwrap()),
                domain::Inspection::new(projection),
            ),
        };
        let mut issued = false;
        let mut partitions = Vec::new();
        let (output, wave, branches) = if groups.is_empty() {
            let selection = Selection::open(
                step,
                mapping,
                enhanced,
                &mut parent,
                selected,
                linked,
                failures,
                inspection,
                self.runner.active_packed_owner(),
            );
            issued = selection.data.rows != 0;
            self.execute(
                frame, step, at, ctx, parent, selection, linked, &mut view, argument, local,
                failures, capture, stages,
            )
            .await
        } else {
            let mut fragments = Vec::with_capacity(groups.len());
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
                let mut part = parent.borrow_rows(&group);
                let selection = Selection::open(
                    step,
                    mapping,
                    enhanced,
                    &mut part,
                    selected.pick(&group),
                    linked,
                    &mut errors,
                    domain::Inspection::new(projection),
                    self.runner.active_packed_owner(),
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
                    partitions.push((group.clone(), facts));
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
            let output = match mapping.partition {
                Partition::Members | Partition::Peers => {
                    parent.weave_member(&step.action.map.as_ref().unwrap().path, fragments)
                }
                _ => Data::weave(at.len(), fragments),
            };
            (output, Default::default(), branches)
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
        Applied {
            output,
            view,
            branches,
            wave,
            partitions,
        }
    }

    async fn execute(
        &mut self,
        frame: &mut Invocation<'_, 'a, '_>,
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
    ) -> (Data<'a>, events::Wave<'a>, Option<Hits>) {
        let trace = self.options.trace;
        let observe = matches!(tracing, Trace::Site(_));
        let n = selection.data.rows;
        let public = frame
            .scheduled
            .as_deref()
            .and_then(|f| f.root_return)
            .and_then(|plan| plan.bind(step.action.dst, &parent, selection.domain.as_ref()));
        if public.is_some() {
            Census::domain("history public return", n, 0);
        }
        let history_plan = public.unwrap_or(&step.plan.history);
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
                    frame.scope().and_then(|s| s.refresh(scope)).as_deref(),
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
        let returns = Self::call_returns(
            linked,
            frame.returns,
            frame.pc,
            trace,
            argument_view.present(),
            n,
        );
        let mut returned = View::default();
        let mut collected = None;
        let mut item_faults = Vec::new();
        let mut observations = Vec::new();
        let mut compact_payload = Payload::None;
        let transition = observe && step.observation.full();
        if transition && view.present() && selection.domain.is_some() {
            observation::movement("trace mapped inputs reused", parent.rows, 0);
        }
        let simple_call =
            transition && selection.domain.is_none() && matches!(step.action.op, Op::Call(_));
        // An intact anonymous list already supplies all item ordinals.
        // Preserve the general payload for singleton and member
        // observations and for any fault inside the item wave.
        let simple_items = transition
            && matches!(
                selection.mapping.items,
                Items::Collect(_) | Items::Patch { .. }
            )
            && step.action.map.as_ref().is_some_and(|map| !map.singleton);
        let mut branches = None;
        let mut fragments = Vec::new();
        let mut complete = None;
        let mut opened = Vec::new();
        // This selection already owns the entire live domain. Preserve its
        // item offsets and let the ordinary publication perform collection,
        // naming and projection once. A selector fault can change which
        // parents execute, so only an intact wave bypasses the scheduler.
        let program = self.program;
        let mut rejected = false;
        let selected = linked.and_then(|call| {
            let body = call.selected?;
            if n == 0
                || self.separate
                || failures.any()
                || frame.depth.saturating_add(1) >= self.options.max_depth
            {
                return None;
            }
            #[cfg(test)]
            {
                let controls = crate::compiled::controls::Controls::get();
                if controls.row_children || controls.row_loops && selection.domain.is_some() {
                    return None;
                }
            }
            let issue = body
                .range
                .bind(&program.functions[body.target.0], &mut selection.data);
            // The proof established a single intact wave. If admission
            // failed, its shape cannot change on the ordinary scheduler.
            rejected = issue.is_none();
            Some((call, issue?))
        });
        if let Some((call, mut issue)) = selected {
            let mapped = selection.domain.is_some();
            let dates = step.dates.bind(frame.normalized);
            selection.mark(step, issue.block.input());
            issue.block.prepare_argument(call, mapped, dates);
            Census::domain("selected register child", n, 0);
            if !returns.is_empty() {
                Census::domain("projected child return", n, 0);
            }
            // Frozen, repeatable expressions use neither stream coordinates
            // nor the caller's mutable history. Tracing still enters and
            // exits the original linked child with its own logical view.
            // Admission proved the parent fault domain is clean. Equal
            // cardinality lets the child borrow that domain, even when
            // empty and multi-item spans give it different coordinates.
            let lend = !mapped || n == failures.len();
            let errors = if lend {
                if mapped {
                    Census::domain("item failure storage borrowed", n, 0);
                }
                std::mem::take(failures)
            } else {
                self.errors.acquire(n)
            };
            let mut run = self.register_call(
                issue,
                returns.first(),
                argument_view.child(!dates.ready()),
                ctx,
                errors,
            );
            run.failures.wrap(step.observation.site());
            if observe {
                observation::movement("trace wave facts", n, 0);
                let source = run.events.freeze();
                if simple_call || simple_items && !run.failures.any() {
                    compact_payload = Payload::Call(source);
                } else {
                    observations = events::blanks(n);
                    for (row, fact) in observations.iter_mut().enumerate() {
                        fact.children = Children::new(&source, row);
                        fact.skipped = run.failures[row].is_some();
                    }
                }
            }
            if mapped && (!lend || run.failures.any()) {
                if lend {
                    // Equal widths do not imply identical row ownership.
                    // Map actual faults through the original offsets.
                    *failures = self.errors.acquire(n);
                }
                run.failures
                    .transfer(|row, fault| failures.item(selection.owner(row), fault, None));
                self.errors.release(run.failures);
            } else {
                *failures = run.failures;
            }
            if !mapped || call.collect_view && view.present() {
                returned = run.view;
            }
            complete = Some(run.data);
        } else if n != 0 {
            // Dynamic named receivers may also be read through a sibling
            // of the list. Rebind those aliases after every commit.
            let all = frame.scheduled.as_deref().map_or(at, |f| &f.all);
            let mut batches = selection.batches(all, step);
            // Linked sibling calls are unmapped, with no demands or writes.
            // Check depth and live coordinates once before a child issue.
            let mut residual = None;
            if let Some(cache) = step
                .memo
                .source()
                .filter(|_| {
                    batches.len() == 1
                        && !failures.any()
                        && frame.depth.saturating_add(1) < self.options.max_depth
                })
                .and_then(|slot| frame.scheduled.as_deref()?.cached.get(slot.0)?.as_ref())
                .filter(|c| c.value.rows() == n && c.rows.same(at))
            {
                debug_assert!(selection.domain.is_none() && batches[0].len() == n);
                residual = cache.forward(
                    observe,
                    returns.first(),
                    &mut returned,
                    &mut observations,
                    simple_call.then_some(&mut compact_payload),
                    &mut complete,
                );
                match &residual {
                    None => batches.clear(),
                    Some(plan) => batches[0] = Rows::Picked(plan.at.clone()),
                }
            }
            let stage = match selection.mapping.items {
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
                    let location = selection.location(ctx, &wave);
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
                            frame.frame(),
                            at,
                            Demand::Selected(&targets),
                            selection.domain.as_mut(),
                            failures,
                        )
                        .await;
                    }
                }
                if step.plan.predicates == Predicates::Demand {
                    if let Some(writer) = local {
                        selection.data = writer.local(&parent, frame.scope());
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
                let mut selected = match chosen {
                    Some(p) if wave.len() != batch.len() => {
                        let kept: Vec<_> = (0..batch.len())
                            .filter(|&i| failures[selection.owner(batch.row(i))].is_none())
                            .collect();
                        p.pick(&kept)
                    }
                    Some(p) => p,
                    None => Picks::default(),
                };
                if let Picks::Table(picks) = &mut selected {
                    if let Some(mask) = selection.domain.as_ref().and_then(Domain::writable) {
                        picks.writable = Some(match wave.selected() {
                            Some(rows) => crate::compiled::leaf::Bits::gather(mask, rows).into(),
                            None => mask.clone(),
                        });
                    }
                }
                let mut compact = match stage {
                    Some((_, map)) => selection.domain.as_ref().unwrap().scope_at(
                        &parent,
                        map.name.as_ref().unwrap(),
                        map.owner.as_ref(),
                        wave.indices(),
                    ),
                    None if wave.len() == n
                        && !matches!(selection.mapping.items, Items::Named(..)) =>
                    {
                        std::mem::replace(&mut selection.data, Data::empty(n))
                    }
                    None => wave.pick(&selection.data),
                };
                if let Some(history) = frame.scheduled.as_deref().and_then(|f| {
                    selection.local_history(history_plan, &f.history, at, &wave, &compact)
                }) {
                    compact = compact.local("$nodes".into(), history);
                }
                selection.mark(step, &compact);
                let loc = selection.location(ctx, &wave);
                let direct = selection.domain.is_none() && wave.len() == n;
                let intact =
                    transition && (direct || simple_items && wave.len() == n && !failures.any());
                let compact_trace = intact
                    && matches!(step.action.op, Op::Call(_))
                    && frame.depth.saturating_add(1) < self.options.max_depth;
                let compact_results = intact
                    && match &step.action.op {
                        Op::Compute(_) => true,
                        // Conditional writers and named receivers consume
                        // detailed picks. A graph observes just the winner.
                        Op::Lookup(table) => {
                            table.single_hit()
                                && !self.options.enhanced
                                && matches!(selected, Picks::None)
                                && !failures.any()
                        }
                        _ => false,
                    };
                let mut facts = if observe {
                    observation::movement("trace wave facts", wave.len(), 0);
                    if compact_trace || compact_results {
                        Vec::new()
                    } else {
                        events::blanks(wave.len())
                    }
                } else {
                    Vec::new()
                };
                let mut errors = if direct {
                    std::mem::take(failures)
                } else {
                    self.errors.acquire(wave.len())
                };
                let mut result = Data::empty(wave.len());
                // The compact input is private to this issue. Only an
                // intact, non-staged wave can share its member columns
                // with publication in these same coordinates.
                if wave.len() == n && stage.is_none() {
                    if let (Op::Compute(op), Some(layout)) = (&step.action.op, &step.inputs) {
                        layout.prepare(&op.program, &mut compact, &mut opened);
                    }
                }
                {
                    let issue = if stage.is_some() {
                        data::WaveInput::Staged(&compact)
                    } else {
                        data::WaveInput::Last(&mut compact)
                    };
                    let data = issue.read();
                    let observations = &mut facts;
                    let item_errors = &mut errors;
                    let n = wave.len();
                    match &step.action.op {
                        Op::Copy => result = issue.into_data(),
                        Op::Compute(_) | Op::Lookup(_) | Op::Choose(_) | Op::Assert(_) => {
                            let mut kernel = Kernel::new(
                                &loc,
                                &mut self.runner,
                                item_errors,
                                observe,
                                self.options.enhanced,
                            );
                            kernel.bind(step, data, &mut self.registers);
                            let mapped = if compact_results
                                && view.present()
                                && matches!(step.plan.view, ResultView::Collected)
                            {
                                selection
                                    .domain
                                    .as_ref()
                                    .map(|d| (d.offsets.as_ref(), &mut collected))
                            } else {
                                None
                            };
                            let (answer, routes) = kernel.apply(
                                step,
                                issue,
                                observations,
                                selected,
                                &mut compact_payload,
                                mapped,
                            );
                            kernel.release(&mut self.registers);
                            if compact_results && !direct && item_errors.any() {
                                // Preserve the skipped flag of the actual item.
                                // A parent failure alone cannot identify it.
                                *observations = events::blanks(n);
                                match (std::mem::take(&mut compact_payload), &step.action.op) {
                                    (Payload::Results(columns), _) => {
                                        for (row, fact) in observations.iter_mut().enumerate() {
                                            fact.values = observation::Results::at(&columns, row);
                                        }
                                    }
                                    (Payload::Table { hits, .. }, Op::Lookup(table)) => {
                                        for (fact, hit) in observations.iter_mut().zip(hits) {
                                            table.restore_hit(fact, hit);
                                        }
                                    }
                                    _ => unreachable!("observed item results"),
                                }
                            }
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
                                        history: frame.frame().history.materialize_row(at.row(idx)),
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
                            // A depth fault belongs to this call site, before
                            // any child issue or reuse, on the live wave only.
                            let depth = frame.depth.saturating_add(1);
                            if depth >= self.options.max_depth {
                                for row in 0..n {
                                    item_errors.record(row, || Failure::new(0, Reason::Depth));
                                }
                            } else {
                                let mut argument = issue.into_data();
                                let dates = step.dates.bind(frame.normalized);
                                // A conversion can allocate a new receiver. Only
                                // handles already in the selected argument are
                                // candidates for sharing between these calls.
                                let candidate = (direct && step.memo == Memo::Save)
                                    .then(|| identity::MemoInput::bind(&argument));
                                call.prepare(&mut argument, selection.domain.is_some(), dates);
                                let child_view =
                                    argument_view.pick(wave.selected()).child(!dates.ready());
                                let child_loc = step.action.context.map(|label| loc.nested(label));
                                let nested_loc = child_loc.as_ref().unwrap_or(&loc);
                                if !returns.is_empty() {
                                    Census::domain("projected child return", n, 0);
                                }
                                let program = self.program;
                                let issue = call
                                    .registers
                                    .filter(|_| !self.separate && !rejected)
                                    .and_then(|plan| {
                                        plan.bind(&program.functions[target.0], &mut argument)
                                    });
                                let nested = if let Some(issue) = issue {
                                    self.register_call(
                                        issue,
                                        returns.first(),
                                        child_view,
                                        nested_loc,
                                        std::mem::take(item_errors),
                                    )
                                } else if let Some(body) = call.mapped.filter(|_| !self.separate) {
                                    match self.mapped_call(
                                        body,
                                        &program.functions[target.0],
                                        argument,
                                        child_view,
                                        nested_loc,
                                        depth,
                                        returns,
                                        std::mem::take(item_errors),
                                    ) {
                                        Started::Ready(run) => run,
                                        Started::Pending(task) => task.await,
                                    }
                                } else {
                                    let reason = match call.registers {
                                        None => "general child",
                                        Some(_) if self.separate => "separate child",
                                        Some(_) => "register child shape rejected",
                                    };
                                    Census::domain(reason, n, 0);
                                    let hist =
                                        matches!(history_plan, History::Inherit).then(|| {
                                            Census::domain("history inherited rows", wave.len(), 0);
                                            selection.history(&frame.frame().history, at, &wave)
                                        });
                                    // Calls start a fresh writer environment in local
                                    // coordinates. Only demands inherit root positions.
                                    let outer_seen = std::mem::take(&mut self.seen);
                                    let outer_roots = std::mem::replace(&mut self.roots, n);
                                    let (argument, redirects) = call.frame(
                                        argument,
                                        frame
                                            .scheduled
                                            .as_deref()
                                            .and_then(|f| f.boundary.as_ref()),
                                        |b| b.child(at.indices(), wave.indices()),
                                    );
                                    let run = match self.activate(
                                        *target,
                                        argument,
                                        nested_loc,
                                        Entry::Child {
                                            rejected: call.registers,
                                            returns,
                                            clean: public.is_some(),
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
                                                || frame.scheduled.as_deref().is_none_or(|f| {
                                                    f.observed(
                                                        &parent,
                                                        row,
                                                        at.row(row),
                                                        None,
                                                        path,
                                                        ids,
                                                    )
                                                })
                                        },
                                    ) {
                                        Started::Ready(result) => result,
                                        Started::Pending(task) => task.await,
                                    };
                                    if let Some(caller) = frame.scheduled.as_deref_mut() {
                                        caller.returned(&mut parent, None, at, &wave, redirects);
                                    } else {
                                        debug_assert!(redirects.is_none());
                                    }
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
                                let memo = candidate
                                    .filter(|_| !item_errors.any())
                                    .and_then(|input| input.admit(&result));
                                let children = (trace && (observe || memo.is_some()))
                                    .then(|| nested.events.freeze());
                                if let Some(source) = &children {
                                    if compact_trace && (direct || !item_errors.any()) {
                                        compact_payload = Payload::Call(source.clone());
                                    } else {
                                        if compact_trace {
                                            *observations = events::blanks(n);
                                        }
                                        for (row, fact) in observations.iter_mut().enumerate() {
                                            fact.children = Children::new(source, row);
                                        }
                                    }
                                }
                                if let Some(value) = memo {
                                    let frame = frame.frame();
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
                                        value,
                                        events: children,
                                    });
                                }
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
                } else if let Some(plan) = &residual {
                    plan.apply(complete.as_mut().expect("memo base"), result);
                } else if wave.len() == n {
                    // Only this intact issue can supply the raw view. A
                    // mapped, residual or failed wave keeps its own capture.
                    if direct && view.present() && !errors.any() {
                        if let (ResultView::Results, Payload::Results(columns)) =
                            (step.plan.view, &compact_payload)
                        {
                            returned = view.results(step, &result, columns);
                        }
                    }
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
                        failures.item(
                            selection.owner(row),
                            error,
                            (!stages.is_empty()).then_some(&step.plan.choice),
                        );
                    });
                    self.errors.release(errors);
                }
                if observe {
                    if wave.len() == n {
                        observations = facts;
                    } else {
                        if observations.is_empty() {
                            observations = events::facts(n);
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
            let raw = if values.fields.is_empty() {
                smallvec::smallvec![crate::compiled::leaf::Leaf::nulls(n); stages.len()]
            } else {
                values
                    .fields
                    .iter()
                    .map(|(_, field)| field.clone())
                    .collect()
            };
            let writes = observation::Writes {
                raw,
                ..Default::default()
            };
            probes.compute(
                &mut frame.frame().events,
                step,
                stages,
                at.selected().map(AsRef::as_ref),
                None,
                selection.domain.as_ref(),
                &writes,
                observation::FaultRows::dense(failures),
                &item_faults,
                start.elapsed().as_nanos() as u64,
            );
            if view.present() {
                *view = probes.current();
            }
        }
        let offsets = if observe {
            selection.domain.as_ref().map(|d| d.offsets.clone())
        } else {
            None
        };

        // V1 distinguishes object-only lists from lists with any scalar
        // or null. Classify the opened domain before applying the patch.
        let classify =
            observe && matches!(selection.mapping.items, Items::Patch { classify: true, .. });
        if let Some(domain) = selection
            .domain
            .as_ref()
            .filter(|_| classify || !observations.is_empty())
        {
            let receiver = classify.then(|| domain.items.root()).flatten();
            let record = |i| {
                !domain
                    .items
                    .nulls
                    .as_ref()
                    .is_some_and(|bits| crate::compiled::leaf::Bits::get(bits, i))
                    && receiver.is_none_or(|root| {
                        root.read().shape(i) == crate::compiled::leaf::Shape::Object
                    })
            };
            if classify && observations.is_empty() {
                let inspect = receiver.is_some() || domain.items.nulls.is_some();
                compact_payload =
                    compact_payload.classify(&domain.offsets, inspect.then_some(record));
            } else {
                let named = matches!(selection.mapping.items, Items::Named(..));
                let mut blocked = false;
                for (i, ((owner, ordinal), f)) in
                    domain.offsets.pairs().zip(&mut observations).enumerate()
                {
                    f.ordinal = Some(ordinal);
                    f.singleton = domain.singleton(owner);
                    if classify {
                        f.record_item = record(i);
                    }
                    if named {
                        blocked = f.skipped || ordinal != 0 && blocked;
                        f.skipped = blocked;
                    }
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
                frame.frame().all.positions(n).indices(),
                values,
                frame.scope(),
            );
            parent
        } else {
            let caller = frame.scheduled.as_deref().and_then(|f| f.observer);
            let outside = |row, path: &str, ids: &identity::Handles| {
                caller.is_some_and(|observe| observe(at.row(row), path, ids))
            };
            selection.publish(
                step,
                parent,
                values,
                &mut observations,
                self.options.enhanced && observe,
                linked,
                returns.first(),
                caller.map(|_| &outside as Observer<'_>),
                frame.scope(),
                view,
                returned,
                collected.map(|field| (field, &compact_payload)),
                self.host,
                self.runner.active_packed_owner(),
                &opened,
            )
        };
        if observe && self.options.enhanced && selection.mapping.items == Items::Rows {
            capture(
                step,
                &output,
                frame.scope(),
                observations.iter_mut().enumerate(),
            );
        }
        let payload = if observations.is_empty() {
            compact_payload
        } else {
            Payload::Full(observations)
        };
        (output, (payload, offsets), branches)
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
