use super::kernel::Picks;
use super::observation::{Probes, View};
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

    fn invoke(&mut self, id: usize, request: External) -> Pending<'_>;
    fn invoke_many(&mut self, id: usize, requests: Vec<External>) -> PendingMany<'_> {
        Box::pin(async move {
            let mut results = Vec::with_capacity(requests.len());
            for request in requests {
                results.push(self.invoke(id, request).await);
            }
            results
        })
    }
}
pub(crate) struct Closed;
impl Host for Closed {
    fn invoke(&mut self, _: usize, _: External) -> Pending<'_> {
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
    pub failures: Vec<Option<Failure>>,
    pub events: Vec<Vec<Event<'a>>>,
    pub laned: usize,
    pub hosted: usize,
}

struct VM<'p> {
    program: &'p Program,
    host: &'p mut dyn Host,
    runner: LaneRunner,
    options: Options,
    watch_cache: bool,
    normalized: bool,
    // Writer visitation is scoped to a single request, including siblings.
    seen: ahash::HashMap<Id, Vec<bool>>,
    roots: usize,
    laned: usize,
    hosted: usize,
}

impl Program {
    pub fn tileable(&self, entry: Id) -> bool {
        // Local writes are request-private. A service can retain state
        // between calls and observe their order across an entire batch.
        !self.functions[entry].effects.host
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
        let effects = &self.functions[entry].effects;
        let mut vm = VM {
            normalized,
            watch_cache: effects.watch || input.root().is_some() && !effects.writes.is_empty(),
            program: self,
            host,
            runner: LaneRunner::new().with_graph_inputs(true, options.trace),
            options,
            seen: ahash::HashMap::default(),
            roots: input.rows,
            laned: 0,
            hosted: 0,
        };
        let boundary = if effects.history
            || !effects.writes.is_empty() && (effects.watch || input.root().is_some())
        {
            identity::Boundary::new(&input, history.as_ref())
        } else {
            None
        };
        let mut run = vm
            .enter(
                entry,
                input,
                context,
                options.depth,
                None,
                history,
                None,
                boundary,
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

#[derive(Clone)]
struct Value<'a> {
    view: View<'a>,
    data: Data<'a>,
    // None denotes the complete parent selection.
    active: Option<Rc<[bool]>>,
    hits: Option<Rc<[Vec<usize>]>>,
}

impl Value<'_> {
    fn reached(&self, row: usize, arm: Option<usize>) -> bool {
        self.active.as_ref().is_none_or(|a| a[row])
            && arm.is_none_or(|a| self.hits.as_ref().is_some_and(|h| h[row].contains(&a)))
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

struct Frame<'a, 's> {
    observer: Observer<'s>,
    boundary: Option<identity::Boundary<'a>>,
    // Field positions belong to the activation, independent of selected rows.
    writer_scope: Option<bindings::Scope>,
    watch: bool,
    all: Rows,
    failed: bool,
    terminal: Vec<bool>,
    receivers: Arc<[Key]>,
    mask: Vec<bool>,
    hidden: ahash::HashSet<(usize, Slot)>,
    slots: Vec<Option<Value<'a>>>,
    cached: Vec<Option<Cached<'a>>>,
    failures: Vec<Option<Failure>>,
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
                    identity::observes(&v.data, row, (Some(slot) == dst).then_some(path), ids)
                })
            })
            || identity::observes(&self.history, row, None, ids)
            || self
                .inherited
                .as_ref()
                .is_some_and(|h| identity::observes(h, row, None, ids))
    }

    fn prepare_members(&self, parent: &mut Data<'a>, at: &Rows, step: &Step) {
        if !step.member_fields {
            return;
        }
        let path = &step.map.as_ref().unwrap().path;
        let Some(index) = parent.fields.iter().position(|(key, _)| key == path) else {
            return;
        };
        if let Some(records) = Domain::promote(&parent.fields[index].1, |i, ids| {
            self.observed(parent, i, at.row(i), Some(step.dst), path, ids)
        }) {
            parent.fields[index].1 = records;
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
        history: bool,
        deferred: bool,
    ) {
        if paths.is_empty() && !history
            || (self.boundary.is_none() || deferred) && self.cached.is_empty()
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
            if let Some(boundary) = self.boundary.as_ref().filter(|_| !deferred) {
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
        self.slots[id].as_ref().expect("unbound operand")
    }

    // Dense operations can lend their failure slots straight to Lane.
    // Only sparse or mapped work needs a separate coordinate space.
    fn take_failures(&mut self, count: usize) -> Vec<Option<Failure>> {
        if count == self.all.len() {
            debug_assert!(!self.failed);
            std::mem::take(&mut self.failures)
        } else {
            vec![None; count]
        }
    }

    fn finish_failures(
        &mut self,
        at: &Rows,
        mut errors: Vec<Option<Failure>>,
        step: &Step,
        stages: &[Step],
    ) {
        for error in errors.iter_mut().flatten() {
            self.failed = true;
            Self::locate(error, step, stages);
        }
        self.restore_failures(at, errors);
    }

    fn locate(error: &mut Failure, step: &Step, stages: &[Step]) {
        if !matches!(step.op, Op::Demand(_)) {
            error.site = error.site.or(step.site);
            if let Some(stage) = stages.get(error.stage) {
                error.site = stage.site;
                error.stage = 0;
            }
        }
    }

    fn restore_failures(&mut self, at: &Rows, errors: Vec<Option<Failure>>) {
        if self.failures.is_empty() {
            self.failures = errors;
        } else {
            for (r, err) in at.iter().zip(errors) {
                self.failures[r] = err;
            }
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
        if !self.failed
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

    fn gather(
        &mut self,
        src: &Source,
        transfer: bool,
        fields: Option<&bindings::Projection>,
    ) -> (Rows, Data<'a>, View<'a>) {
        let n = self.all.len();
        let direct = match src {
            Source::Join(edges) if edges.len() == 1 => Some((edges[0].slot, edges[0].arm)),
            _ => src.direct().map(|slot| (slot, None)),
        };
        if let Some((id, arm)) = direct {
            let Some(value) = &self.slots[id] else {
                return (Rows::all(0), Data::empty(0), View::default());
            };
            let at = self.active(value, arm);
            let mut view = value.view.pick(at.selected());
            let mut data = if let Some(fields) = fields {
                fields.bind(&value.data, at.selected())
            } else if at.len() == n && transfer && self.mask.is_empty() {
                self.slots[id].take().unwrap().data
            } else if at.len() == n {
                value.data.clone()
            } else {
                at.pick(&value.data)
            };
            if matches!(src, Source::Join(_)) {
                if view.present() && (data.nulls.is_some() || data.root().is_some()) {
                    view = view.joined(false);
                }
                data = data.into_join();
            }
            return (at, data, view);
        }
        let edges = match src {
            Source::Join(e) | Source::Ending(e) => e,
            _ => unreachable!(),
        };
        let ending = matches!(src, Source::Ending(_));
        if ending
            && edges.len() == 1
            && !self.failed
            && self.hidden.is_empty()
            && edges[0].arm.is_none()
        {
            if let Some(value) = self.slots[edges[0].slot].as_ref() {
                if value.active.is_none()
                    || value.data.root().is_none() && value.data.nulls.is_none()
                {
                    let active = value.active.clone();
                    let view = value.view.joined(true);
                    let mut data = if transfer {
                        self.slots[edges[0].slot].take().unwrap().data.into_ending()
                    } else {
                        Data::join(std::slice::from_ref(&value.data), true)
                    };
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
        let mut groups = ahash::HashMap::<Vec<usize>, (Vec<usize>, Vec<usize>)>::default();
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
                        self.slots[e.slot]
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
        let data = Data::projections(rows.len(), projections);
        (Rows::Picked(rows.into()), data, view)
    }

    fn put(
        &mut self,
        dst: usize,
        src: &Source,
        rows: &Rows,
        data: Data<'a>,
        view: View<'a>,
        hits: Option<Vec<Vec<usize>>>,
    ) {
        let n = self.all.len();
        let all = rows.len() == n;
        let mut data = data;
        for key in self.receivers.iter() {
            data.expose(key);
        }
        let inplace = src.direct() == Some(dst);
        if !self.mask.is_empty() && !inplace {
            // Multiple cohorts may reach this destination at different
            // times. Each row publishes at most once.
            if let Some(value) = self.slots[dst].as_mut() {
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
                    let full =
                        Rc::make_mut(value.hits.get_or_insert_with(|| vec![vec![]; n].into()));
                    for (r, choice) in rows.iter().zip(hits) {
                        full[r] = choice;
                    }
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
        let hits = hits.map(|h| {
            if all {
                return Rc::from(h);
            }
            let mut full = vec![vec![]; n];
            for (r, value) in rows.iter().zip(h) {
                full[r] = value;
            }
            Rc::from(full)
        });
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
        self.slots[dst] = Some(Value {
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
        step: &Step,
        parent: &mut Data<'a>,
        frame: &Frame<'a, '_>,
        at: &Rows,
        ctx: &EvaluationContext,
        runner: &mut LaneRunner,
        options: Options,
        linked: Option<&bindings::Call>,
        live: bool,
        failures: &mut [Option<Failure>],
    ) -> Data<'a> {
        let trace = options.trace;
        let rows = parent.rows;
        // A patch keeps its caller view. A replacement can transfer the
        // already projected fields directly to the child.
        let source = if step.history && step.select.is_some() && step.history_fields.is_none() {
            let history = at.pick(&frame.history);
            Some(parent.local(Arc::from("$nodes"), history.read("")))
        } else if step.publish.mode == Write::Patch || live {
            linked
                .and_then(|c| c.arguments.as_ref())
                .map(|fields| fields.bind(parent, None))
        } else {
            None
        };
        let selected = match &step.select {
            None => source.unwrap_or_else(|| {
                if matches!(step.op, Op::Call(_))
                    && step.publish.mode == Write::Replace
                    && step.map.as_ref().is_none_or(|map| map.name.is_none())
                    && step.needs.is_empty()
                {
                    std::mem::replace(parent, Data::empty(rows))
                } else {
                    parent.clone()
                }
            }),
            Some(Selector::Path(program)) | Some(Selector::List { program, .. }) => {
                let source = source.as_ref().unwrap_or(parent);
                let path = match &step.select {
                    Some(Selector::List { path, .. }) => path.as_ref(),
                    _ => program.path().expect("linked path"),
                };
                // A missing member on a record can be defaulted. An array
                // in place of that record is a Lane receiver fault. Bind
                // only the exceptional rows to scopes before any calls.
                if let Some(root) = source.root() {
                    let exceptional: Vec<_> = (0..source.rows)
                        .filter(|&r| !matches!(root.get(r), Variable::Null | Variable::Object(_)))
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
                source.project(path)
            }
            Some(Selector::Expr(program)) => {
                let mut kernel = Kernel::new(ctx, runner, failures, trace, options.enhanced);
                let source = source.as_ref().unwrap_or(parent);
                kernel.bind(step, source);
                let item = kernel
                    .eval(program, source, None, usize::MAX, false)
                    .remove(0);
                Data::one(Arc::from(""), item)
            }
        };
        match &step.map {
            Some(map) => Data::one("".into(), selected.read(&map.path)),
            None => selected,
        }
    }

    fn open(
        step: &Step,
        parent: &Data<'a>,
        selected: Data<'a>,
        call: Option<&bindings::Call>,
        borrow: bool,
        failures: &mut [Option<Failure>],
    ) -> Self {
        let item_fields = call.and_then(|c| c.items.as_ref());
        let domain = if let Some(map) = &step.map {
            let projected = call
                .and_then(|c| c.source_items.as_ref())
                .or(item_fields)
                .filter(|_| step.publish.mode == Write::Replace && step.access.items.is_empty());
            let input = selected.root().expect("list operand");
            let (mut d, mut invalid) = Domain::open_fields(input, map.singleton, projected, borrow);
            if let Some(Selector::List { empty, fields, .. }) = &step.select {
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
                    d.items = Data::from_fields(
                        d.items.rows,
                        fields
                            .iter()
                            .filter(|(dst, _)| {
                                step.publish.mode == Write::Patch
                                    || item_fields.is_none_or(|p| p.includes(dst))
                            })
                            .map(|(dst, src)| (dst.clone(), d.items.read(src).explicit()))
                            .collect(),
                    );
                }
                Census::movement("bound list", d.items.rows, 0);
            }
            // The patch and the original item must share object receivers.
            // Their roots are distinct, even if a child forwards its input.
            if map.name.is_none() && step.publish.mode == Write::Patch {
                d.items.fork_fields(false, item_fields);
            }
            for r in invalid {
                failures[r].get_or_insert_with(|| Failure::new(0, Reason::InvalidList));
            }
            Some(d)
        } else {
            None
        };
        if let (Some(map), Some(d)) = (&step.map, &domain) {
            let data = if let Some(fields) = item_fields {
                fields.bind(&d.items, None)
            } else {
                Selection::bind(map, parent, d, step.member_fields)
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
    fn location(&self, ctx: &EvaluationContext, step: &Step, wave: &Rows) -> EvaluationContext {
        if let (Some(domain), Some(map)) = (&self.domain, &step.map) {
            if !map.barrier {
                return ctx.clone();
            }
            if map.name.is_some() {
                Census::domain("list parent streams", wave.len(), size_of::<usize>());
                return ctx.picked(wave.iter().map(|i| domain.offsets.owner(i)).collect());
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
        step: &Step,
        history: &Data<'a>,
        at: &Rows,
        wave: &Rows,
    ) -> crate::compiled::leaf::Leaf<'a> {
        use crate::compiled::leaf::Leaf;
        if let Some(paths) = &step.history_fields {
            if paths.is_empty() {
                Census::domain("history key only", wave.len(), 0);
                return Leaf::nulls(wave.len());
            }
            // A non-object snapshot may have its own Lane access or
            // fault semantics. Keep it intact, including missing sites.
            if wave.len() == self.data.rows {
                let local = at.pick(history);
                if paths.iter().all(|path| {
                    let name = path.split_once('.').unwrap().0;
                    let site = local.read(name);
                    (0..local.rows).all(|i| site.get(i).is_object())
                }) {
                    let projected = Data::from_fields(
                        local.rows,
                        paths.iter().map(|p| (p.clone(), local.read(p))).collect(),
                    );
                    Census::domain("history projected parents", projected.rows, 0);
                    let bound = match &self.domain {
                        Some(domain) => domain.parents(&projected),
                        None => projected,
                    };
                    return bound.snapshot().read("");
                }
            }
        }
        // Ordered object assembly can write through an earlier alias
        // before reading history. Lane detaches at each DollarInsert.
        let history = self.history(history, at, wave);
        Census::domain("history full rows", history.rows, 0);
        match &step.op {
            Op::Compute(c) if c.outputs.is_empty() => history.read(""),
            _ => history.snapshot().read(""),
        }
    }

    // A sparse wave can be much smaller than the parent selection. A
    // complete wave checks parents once, skipping entire failed spans.
    fn live(&self, batch: &Rows, failures: &[Option<Failure>]) -> Rows {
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
        } else if failures.iter().any(Option::is_some) {
            return (0..batch.len())
                .filter(|&i| failures[i].is_none())
                .collect();
        }
        batch.clone()
    }

    fn batches(&self, frame: &Frame<'_, '_>, step: &Step, ordered: bool) -> Vec<Rows> {
        let n = self.data.rows;
        let batches: Vec<Rows> = match &self.domain {
            Some(d) if ordered => {
                let mut waves = Vec::<Vec<usize>>::new();
                for (i, (_, idx)) in d.offsets.pairs().enumerate() {
                    if idx >= waves.len() {
                        waves.resize_with(idx + 1, Vec::new);
                    }
                    waves[idx].push(i);
                }
                waves.into_iter().map(|w| Rows::Picked(w.into())).collect()
            }
            Some(d) if !step.access.items.is_empty() => {
                let batches = d.conflicts(&step.access.items);
                if batches.is_empty() {
                    vec![frame.positions(n)]
                } else {
                    batches.into_iter().map(Rows::Picked).collect()
                }
            }
            _ => vec![frame.positions(n)],
        };
        #[cfg(test)]
        let batches = {
            let c = crate::compiled::controls::Controls::get();
            if (c.row_loops && self.domain.is_some())
                || (c.row_children && matches!(step.op, Op::Call(_)))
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
        &self,
        step: &Step,
        mut parent: Data<'a>,
        values: Data<'a>,
        by_row: &mut [Vec<Facts<'a>>],
        enhanced: bool,
        linked: Option<&bindings::Call>,
        scope: Option<&mut bindings::Scope>,
        view: &mut View<'a>,
        returned: View<'a>,
        host: &dyn Host,
    ) -> Data<'a> {
        let mut output = if let (Some(map), Some(d)) = (&step.map, &self.domain) {
            if let Some(name) = &map.name {
                let mut item = self.data.clone();
                if !map.ordered && !d.staged() {
                    if matches!(&step.op, Op::Lookup(_)) {
                        item = values;
                    } else {
                        assign(&mut item, &values, None);
                    }
                }
                if enhanced && !map.ordered && !d.staged() {
                    capture(step, &item, None, by_row.iter_mut().flatten().enumerate());
                }
                let owner = map
                    .owner
                    .as_ref()
                    .filter(|_| !step.member_fields || d.items.root().is_some());
                let list = d.finish(name, owner, item);
                parent.write(map.path.clone(), list);
                return parent;
            } else {
                let items = if step.publish.mode == Write::Patch {
                    d.items.patch(&values)
                } else {
                    values
                };
                Data::one(Arc::from(""), d.collect(items))
            }
        } else {
            values
        };
        if step.map.as_ref().is_none_or(|m| m.name.is_none()) {
            if view.present() {
                // A mapped return is the collected list, never just its last
                // child wave. A scalar call retains its whole logical return
                // before the destination projection and any wrapper.
                let raw = if self.domain.is_none() && returned.present() {
                    returned
                } else if step.map.is_none()
                    && step.select.is_none()
                    && (matches!(step.op, Op::Copy)
                        || matches!(&step.op, Op::Choose(c) if c.output.is_none()))
                {
                    view.clone()
                } else {
                    View::capture(&output, host)
                };
                *view = raw.publish(view, &step.publish);
            }
            if let Some(path) = &step.publish.path {
                output = output.into_prefix(path, step.call.as_ref().map(|c| &c.returns));
            }
            let visible = linked.and_then(|c| c.visible.as_ref());
            if let Some(visible) = visible {
                output.retain_fields(visible);
            }
            if step.call.is_some() {
                Census::movement("call return fields", output.fields.len(), 0);
                #[cfg(test)]
                inspect::column(inspect::ColumnEvent::CallReturn {
                    keys: output.fields.iter().map(|(key, _)| key.clone()).collect(),
                    rows: output.rows,
                });
            }
            output = match step.publish.mode {
                Write::Replace => output,
                Write::Patch if view.present() => view.patch(parent, &output, visible),
                Write::Patch => parent.into_patch(&output),
                Write::Assign => {
                    if matches!(&step.op, Op::Lookup(_)) {
                        output
                    } else {
                        assign(&mut parent, &output, scope);
                        parent
                    }
                }
            };
        }
        output
    }

    fn bind(map: &Map, parent: &Data<'a>, domain: &Domain<'a>, fields: bool) -> Data<'a> {
        let Some(name) = &map.name else {
            return domain.items.clone();
        };
        // Keep the V1 wrapper around actual receivers. A table can read an
        // alias between cells, before the wrapper is committed.
        let owner = map
            .owner
            .as_ref()
            .filter(|_| !fields || domain.items.root().is_some());
        domain.scope(parent, name, owner)
    }

    fn owner(&self, i: usize) -> usize {
        self.domain.as_ref().map_or(i, |d| d.offsets.owner(i))
    }
    fn update(&mut self, map: Option<&Map>, parent: &Data<'a>) {
        self.data = match (map, &self.domain) {
            (Some(m), Some(d)) => Self::bind(m, parent, d, false),
            _ => parent.clone(),
        }
    }
}

impl Instruction {
    fn can_forward(&self, frame: &Frame<'_, '_>) -> bool {
        use zen_types::path::DotPath;
        let Some(src) = self.step.src.direct() else {
            return false;
        };
        let Op::Compute(c) = &self.step.op else {
            return false;
        };
        let source = &frame.get(src).data;
        if self.step.publish.mode == Write::Assign {
            if let Some(map) = &self.step.map {
                return self.step.member_fields
                    && source
                        .fields
                        .iter()
                        .any(|(path, leaf)| path == &map.path && Domain::can_forward(leaf));
            }
            // Dotted destinations are independent only if no receiver lies
            // above the destination. A flattened x.a column is safe, while
            // x itself may be null, scalar, or a shared handle.
            return c.outputs.iter().all(|key| {
                !key.contains('.')
                    || !source
                        .fields
                        .iter()
                        .any(|(k, _)| k.is_empty() || DotPath::under(key, k))
            });
        }
        // Any existing receiver may keep its original representation,
        // recursively merge or remove a value. Select the schedule before
        // evaluating either expression, including for heterogeneous roots.
        !source.fields.iter().any(|(path, _)| {
            path.is_empty() || c.outputs.iter().any(|key| DotPath::overlaps(path, key))
        })
    }
}

impl VM<'_> {
    async fn enter<'a>(
        &mut self,
        id: Id,
        input: Data<'a>,
        context: &EvaluationContext,
        depth: usize,
        roots: Option<Rc<[usize]>>,
        history: Option<Data<'a>>,
        failures: Option<Vec<Option<Failure>>>,
        boundary: Option<identity::Boundary<'a>>,
        writer_scope: Option<bindings::Scope>,
        view: View<'a>,
        observer: Observer<'_>,
    ) -> Run<'a> {
        let program = self.program;
        let fun = &program.functions[id];
        let n = input.rows;
        Census::movement("vm frame", n, 0);
        let trace = self.options.trace;
        let mut frame = Frame {
            observer,
            boundary,
            writer_scope,
            watch: fun.effects.watch,
            all: Rows::all(n),
            failed: false,
            receivers: fun.receivers.clone(),
            terminal: Vec::new(),
            mask: vec![],
            hidden: Default::default(),
            slots: vec![None; fun.slots],
            cached: Vec::new(),
            failures: failures.unwrap_or_else(|| vec![None; n]),
            events: if trace {
                vec![Vec::new(); n]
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
            frame.writer_scope = fun.writer.as_ref().and_then(|w| w.entry(&input, trace));
        }
        let view = if trace && fun.observe_calls && !view.present() {
            View::capture(&input, self.host)
        } else {
            view
        };
        frame.slots[0] = Some(Value {
            view,
            data: input,
            active: None,
            hits: None,
        });
        let separate = false;
        #[cfg(test)]
        let separate = separate || crate::compiled::controls::Controls::get().separate_blocks;
        // Competing paths keep their route scheduler unless the entire
        // ordered interval, through its sole sink, is ready before entry.
        let ordered = !separate
            && fun.flow.is_some()
            && fun.code[0].branch.as_ref().is_some_and(|b| {
                b.len + 1 == fun.code.len() && b.accepts(&frame.get(0).data, trace)
            });
        if fun.flow.is_some() && !ordered {
            Census::movement("branch route boundary", n, 0);
        }
        let mut masked = None;
        let mut routes = fun.flow.as_ref().filter(|_| !ordered).map(|flow| {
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
            let op = &fun.code[pc];
            // Prove a mapped region on its live input before issuing it.
            // Exceptional rows force separate stages, still sharing packed
            // storage for all other parents.
            if !op.stages.is_empty()
                && op.step.member_fields
                && op.step.gate.is_none()
                && !frame.failed
                && frame.mask.is_empty()
            {
                let src = op.step.src.direct().unwrap();
                if (src == op.step.dst || op.release.contains(&src))
                    && frame.get(src).active.is_none()
                    && frame.terminal.is_empty()
                {
                    let mut input = frame.slots[src].take().unwrap();
                    frame.prepare_members(&mut input.data, &frame.all, &op.step);
                    frame.slots[src] = Some(input);
                }
            }
            let mut end = pc + 1;
            if !separate && routes.is_none() && masked.is_none() {
                if let Some(branch) = &op.branch {
                    let src = op.step.src.direct().unwrap();
                    let input = frame.get(src);
                    if ordered || branch.accepts(&input.data, trace) {
                        let rows = frame.active(input, None);
                        let view = input.view.clone();
                        let data = if op.release.contains(&src) {
                            frame.slots[src].take().unwrap().data
                        } else {
                            input.data.clone()
                        };
                        masked = Some(branch.open(
                            data,
                            rows.indices().clone(),
                            trace.then_some((src, &*self.host)),
                            view,
                        ));
                    } else {
                        Census::movement("branch shape boundary", n, 0);
                    }
                }
            }
            let block =
                op.block.as_deref().filter(|block| {
                    masked.is_none()
                        && !separate
                        && frame.slots[op.step.src.direct().unwrap()]
                            .as_ref()
                            .is_some_and(|value| {
                                // A checked writer layout proves exact independent
                                // assignments for every instruction in the block.
                                frame.writer_scope.as_mut().is_some_and(|scope| {
                                    !frame.failed && scope.indexed(&value.data)
                                }) || block.accepts(&value.data)
                            })
                });
            if let Some(live) = &mut masked {
                let mut kernel = Kernel::new(
                    context,
                    &mut self.runner,
                    &mut frame.failures,
                    trace,
                    trace && self.options.enhanced,
                );
                let done = live.issue(
                    op,
                    &mut kernel,
                    &mut self.laned,
                    &mut frame.events,
                    |err, step, stages| {
                        Frame::locate(err, step, stages);
                        frame.failed = true;
                    },
                );
                if done {
                    let mut view = live.result_view(op.step.dst);
                    let (mut data, at) = masked.take().unwrap().publish();
                    if op.step.terminal {
                        frame.terminate(&Rows::Picked(at.clone()));
                    }
                    if op.step.fork {
                        data.fork(true);
                    }
                    if op.step.dst == fun.result && at.len() != n {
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
                    frame.slots[op.step.dst] = Some(Value {
                        view,
                        data,
                        active,
                        hits: None,
                    });
                }
            } else if let Some(block) = block {
                end = pc + block.issues.len();
                self.columns(&mut frame, block, &fun.code[pc..end], context);
            } else if !op.stages.is_empty() && (separate || !op.can_forward(&frame)) {
                // Select the schedule before issuing any of its effects.
                for step in &op.stages {
                    self.step(&mut frame, step, context, None, false, &[], false)
                        .await;
                }
            } else {
                self.step(
                    &mut frame,
                    &op.step,
                    context,
                    op.reuse,
                    op.cache,
                    &op.stages,
                    match &op.step.src {
                        Source::Ending(edges) if edges.len() == 1 => {
                            op.release.contains(&edges[0].slot)
                        }
                        src => src.direct().is_some_and(|slot| op.release.contains(&slot)),
                    },
                )
                .await;
            }
            if let Some(routes) = routes.as_mut().filter(|_| !frame.mask.is_empty()) {
                let slots = &frame.slots;
                let slot = |p: usize| fun.code[p].step.dst;
                routes.advance(
                    pc,
                    |p| fun.code[p].step.terminal,
                    |r| frame.failures[r].is_some(),
                    |p, r| slots[slot(p)].as_ref().is_some_and(|v| v.reached(r, None)),
                    |p, r| {
                        slots[slot(p)]
                            .as_ref()
                            .filter(|v| v.reached(r, None))?
                            .hits
                            .as_ref()
                            .map(|h| h[r].as_slice())
                    },
                    |r, order| {
                        if let Source::Ending(edges) = &fun.code.last().unwrap().step.src {
                            for edge in edges {
                                let key = (r, edge.slot);
                                if order.iter().any(|&p| slot(p) == edge.slot) {
                                    frame.hidden.remove(&key);
                                } else {
                                    frame.hidden.insert(key);
                                }
                            }
                        }
                    },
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
                    frame.slots[slot] = None;
                    if let Some(item) = frame.cached.get_mut(slot) {
                        *item = None;
                    }
                }
            }
            next = end;
        }
        let result = frame.slots[fun.result].take().expect("function result");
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

    fn columns<'a>(
        &mut self,
        frame: &mut Frame<'a, '_>,
        block: &registers::Block,
        code: &[Instruction],
        context: &EvaluationContext,
    ) {
        let first = &code[0];
        let last = &code.last().unwrap().step;
        let src = first.step.src.direct().unwrap();
        let at = frame.active(frame.get(src), None);
        let mut view = frame.get(src).view.pick(at.selected());
        let dense = at.len() == frame.all.len();
        // A dead input slot must not pin the imported fields until the
        // whole block exits. An in-place sparse update still needs its
        // inactive rows for scatter at the escape point.
        let input = if !dense {
            at.pick(&frame.get(src).data)
        } else if first.release.contains(&src) || first.step.dst == src {
            frame.slots[src].take().unwrap().data
        } else {
            frame.get(src).data.clone()
        };
        if at.is_empty() {
            frame.put(last.dst, &first.step.src, &at, input, view, None);
            return;
        }
        let input = if matches!(&first.step.src, Source::Join(_)) {
            if view.present() && (input.nulls.is_some() || input.root().is_some()) {
                view = view.joined(false);
            }
            input.into_join()
        } else {
            input
        };
        let ctx = if dense {
            context.clone()
        } else {
            context.picked(at.indices().clone())
        };
        let mut errors = frame.take_failures(at.len());
        let mut active: Option<Rc<[usize]>> = None;
        let mut probes = self.options.trace.then(|| {
            Probes::open(
                code.iter()
                    .flat_map(|op| std::iter::once(&op.step).chain(&op.stages)),
                &input,
                &input,
                &view,
                frame.writer_scope.as_mut().filter(|_| dense),
                self.host,
                self.options.enhanced,
            )
        });
        let index = frame
            .writer_scope
            .as_mut()
            .filter(|_| dense)
            .and_then(|scope| scope.refresh(&input));
        let mut live = block.open(input, index.as_deref());
        for (i, op) in code.iter().enumerate() {
            let parts = block.parts(i, &live);
            for n in 0..parts {
                let part = (parts > 1).then_some(n);
                let (step, stages) = match part {
                    Some(n) => (&op.stages[n], &[][..]),
                    None => (&op.step, op.stages.as_slice()),
                };
                self.laned += stages.len().max(1);
                if Census::on() {
                    let name = if stages.is_empty() {
                        "vm Compute"
                    } else {
                        "vm Fused"
                    };
                    Census::movement(name, active.as_ref().map_or(at.len(), |rows| rows.len()), 0);
                }
                let start = probes.is_some().then(Instant::now);
                let mut kernel = Kernel::new(
                    &ctx,
                    &mut self.runner,
                    &mut errors,
                    probes.is_some(),
                    self.options.enhanced,
                );
                let writes = block.issue(i, part, &mut live, step, &mut kernel, active.as_ref());
                drop(kernel);
                if let Some(probes) = &mut probes {
                    probes.compute(
                        &mut frame.events,
                        step,
                        stages,
                        at.indices(),
                        active.as_deref(),
                        None,
                        &writes,
                        &errors,
                        &[],
                        start.unwrap().elapsed().as_nanos() as u64,
                    );
                }
                let mut failed = false;
                for local in 0..active.as_ref().map_or(at.len(), |rows| rows.len()) {
                    let row = active.as_ref().map_or(local, |rows| rows[local]);
                    if let Some(err) = &mut errors[row] {
                        Frame::locate(err, step, stages);
                        failed = true;
                    }
                }
                if failed {
                    frame.failed = true;
                    let rows: Rc<[usize]> =
                        (0..at.len()).filter(|&r| errors[r].is_none()).collect();
                    if rows.is_empty() {
                        frame.restore_failures(&at, errors);
                        frame.put(
                            last.dst,
                            &first.step.src,
                            &at,
                            Data::empty(at.len()),
                            View::default(),
                            None,
                        );
                        return;
                    }
                    active = Some(rows);
                }
            }
        }
        let mut output = block.publish(live, code, index);
        frame.restore_failures(&at, errors);
        if last.fork {
            output.fork(true);
        }
        let view = if view.present() {
            probes.unwrap().current()
        } else {
            View::default()
        };
        frame.put(last.dst, &first.step.src, &at, output, view, None);
    }

    async fn demand<'a>(
        &mut self,
        id: Id,
        parent: &mut Data<'a>,
        ctx: &EvaluationContext,
        frame: &mut Frame<'a, '_>,
        at: &Rows,
        selected: &[usize],
        domain: Option<&mut Domain<'a>>,
        failures: &mut [Option<Failure>],
    ) {
        let seen = self.seen.entry(id).or_default();
        if seen.is_empty() {
            seen.resize(self.roots, false);
        }
        let mut positions = Vec::new();
        let mut keys = Vec::new();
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
        let effects = &program.functions[id].effects;
        // The writer performs its own copy after its internal gates.
        frame.protect(
            parent,
            at,
            Some(&positions),
            &effects.writes,
            effects.history,
            true,
        );
        let (boundary, redirects) = frame
            .boundary
            .as_ref()
            .map(|b| b.child(at.indices(), &positions))
            .unzip();
        let dense = domain.is_none()
            && at.len() == frame.all.len()
            && data::identity(parent.rows, &positions);
        let indexed = frame
            .writer_scope
            .as_mut()
            .is_some_and(|scope| scope.indexed(parent));
        let writer = program.functions[id]
            .writer
            .as_deref()
            .filter(|writer| indexed || writer.accepts(parent, self.options.trace));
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
        let result = Box::pin(self.enter(
            id,
            argument,
            &subset,
            frame.depth,
            Some(keys.into()),
            None,
            None,
            boundary,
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
        ))
        .await;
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
        for (i, err) in result.failures.into_iter().enumerate() {
            let row = positions[i];
            failures[row] = err;
        }
        for (i, events) in result.events.into_iter().enumerate() {
            let target = &mut frame.events[at.row(positions[i])];
            if target.is_empty() {
                *target = events;
            } else {
                target.extend(events);
            }
        }
    }

    async fn step<'a>(
        &mut self,
        frame: &mut Frame<'a, '_>,
        step: &Step,
        context: &EvaluationContext,
        reuse: Option<Slot>,
        cache: bool,
        stages: &[Step],
        last_read: bool,
    ) {
        let trace = self.options.trace;
        let observe = trace && stages.is_empty() && step.site.is_some();
        let (linked, live) = step.call.as_deref().map_or((None, false), |call| {
            let (binding, live) = call.binding(trace);
            (Some(binding), live && observe && step.observe.is_none())
        });
        let fields = linked.and_then(|call| call.arguments.as_ref());
        if frame.failed {
            if let Some(scope) = &mut frame.writer_scope {
                scope.invalidate();
            }
        }
        let writer = step.writer.as_deref().filter(|writer| {
            // Dense kernels can read a local projection directly. Narrow
            // the *activation* at demand(), or here for partial receivers.
            if (step.needs.is_empty() || writer.has_local()) && !frame.failed && step.gate.is_none()
            {
                return false;
            }
            let data = &frame.slots[step.dst].as_ref().unwrap().data;
            frame.writer_scope.as_mut().is_some_and(|s| s.indexed(data))
                || writer.accepts(data, trace)
        });
        let (mut at, mut parent, mut view) = if let Some(writer) = writer {
            let value = frame.slots[step.dst].as_ref().unwrap();
            let mut at = frame.active(value, None);
            if let Some(key) = &step.gate {
                let gate = frame
                    .writer_scope
                    .as_mut()
                    .and_then(|s| s.refresh(&value.data))
                    .map_or_else(
                        || value.data.read(key),
                        |index| index.read(&value.data, key),
                    );
                at = at.iter().filter(|&r| !gate.null(r)).collect();
            }
            let data = writer.bind(&value.data, at.indices(), frame.writer_scope.as_mut());
            (at, data, View::default())
        } else {
            let transfer = if step.src.direct() == Some(step.dst) {
                step.gate.is_none()
            } else {
                last_read
            };
            let projection = match step.publish.mode {
                Write::Replace if live => None,
                Write::Replace => fields,
                Write::Patch => linked.and_then(|call| call.patch.as_ref()),
                Write::Assign => None,
            };
            let (at, mut data, view) = frame.gather(&step.src, transfer, projection);
            // A multi-edge source must merge by rank before projection.
            if let Some(fields) = projection.filter(|_| {
                matches!(&step.src,
                Source::Ending(_) | Source::Join(_) if step.src.direct().is_none())
            }) {
                data.retain_fields(fields);
            }
            (at, data, view)
        };
        if let Some(key) = step.gate.as_ref().filter(|_| writer.is_none()) {
            let gate = parent.read(key);
            let kept: Rc<[usize]> = (0..parent.rows).filter(|&i| !gate.null(i)).collect();
            view = view.pick(Some(&kept));
            parent = parent.pick(&kept);
            at = kept.iter().map(|&i| at.row(i)).collect();
        }
        if at.is_empty() {
            if writer.is_none() {
                frame.put(step.dst, &step.src, &at, parent, view, None);
            }
            return;
        }
        // The selected activation has its own field vector. Suspend the
        // owner's positions until the writes are committed back into it.
        let owner = writer.and_then(|w| frame.writer_scope.replace(w.scope(&parent)));
        if Census::on() {
            let operation = match &step.op {
                Op::Compute(_) if !stages.is_empty() => "vm Fused",
                Op::Compute(_) => "vm Compute",
                Op::Lookup(_) => "vm Lookup",
                Op::Choose(_) => "vm Choose",
                Op::Assert(_) => "vm Assert",
                Op::Copy => "vm Copy",
                Op::Demand(_) => "vm Demand",
                Op::Call(_) if step.map.is_some() => "vm MapCall",
                Op::Call(_) => "vm Invoke",
                Op::Host(_) => "vm Host",
                Op::Validate(_) => "vm Validate",
                Op::Fail(_) => "vm Fail",
            };
            Census::movement(operation, at.len(), 0);
        }
        #[cfg(test)]
        super::inspect::issue(step);
        let start = observe.then(Instant::now);
        let ctx = if at.len() == frame.all.len() {
            context.clone()
        } else {
            context.picked(at.indices().clone())
        };

        frame.prepare_members(&mut parent, &at, step);
        let members = step
            .member_fields
            .then(|| &step.map.as_ref().unwrap().path)
            .and_then(|path| parent.fields.iter().find(|(key, _)| key == path));
        if let Some((_, leaf)) = members {
            // Only exceptional parents still have writable shells. Do not
            // locate or redirect nested handles in a read-only sibling.
            if !Domain::fields_only(leaf) {
                let positions: Vec<_> = (0..leaf.len())
                    .filter(|&i| {
                        leaf.origin(i)
                            .is_some_and(|(base, _)| !Domain::fields_only(base))
                    })
                    .collect();
                frame.protect(
                    &mut parent,
                    &at,
                    Some(&positions),
                    // Sibling stores share one direct receiver.
                    &step.access.writes[..1],
                    false,
                    false,
                );
            }
        } else if matches!(step.op, Op::Call(_)) && step.map.is_none() {
            let (selector, callee) = step.access.writes.split_at(step.access.selector);
            frame.protect(
                &mut parent,
                &at,
                None,
                selector,
                step.history && !selector.is_empty(),
                false,
            );
            // A pending cache can observe a write even when its receiver
            // was isolated by an earlier operation.
            frame.protect(&mut parent, &at, None, callee, step.access.history, true);
        } else {
            frame.protect(
                &mut parent,
                &at,
                None,
                &step.access.writes,
                step.access.history,
                false,
            );
        }
        if step.publish.mode == Write::Patch && step.map.is_none() && matches!(step.op, Op::Call(_))
        {
            parent.fork_fields(false, fields);
        }
        for path in &step.retain {
            parent.retain_object(path);
        }
        for path in &step.expose {
            parent.expose(path);
        }
        if let Some(map) = step.map.as_ref().filter(|m| m.ordered && m.name.is_some()) {
            parent.expose(&map.path);
        }
        let before = if !observe || step.observe.is_some() {
            View::default()
        } else if view.present() {
            view.clone()
        } else {
            View::capture(&parent, self.host)
        };
        // Input, output and return slots often only transfer ownership.
        // Their masks, terminal behavior and receiver identity still apply.
        if matches!(step.op, Op::Copy)
            && !(observe && self.options.enhanced && step.observe.is_some())
            && step.remember.is_none()
            && step.select.is_none()
            && step.map.is_none()
            && step.publish == Publish::default()
            && step.needs.is_empty()
        {
            if let Some(site) = step.site.filter(|_| observe) {
                let ns = start.unwrap().elapsed().as_nanos() as u64;
                for (i, row) in at.iter().enumerate() {
                    observation::push(
                        &mut frame.events[row],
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
            if step.terminal {
                frame.terminate(&at);
            }
            if step.fork {
                parent.fork(true);
            }
            frame.put(step.dst, &step.src, &at, parent, view, None);
            return;
        }
        let mut failures = frame.take_failures(parent.rows);
        if let Op::Demand(ids) = &step.op {
            let positions: Vec<_> = (0..parent.rows).collect();
            for &id in ids {
                self.demand(
                    id,
                    &mut parent,
                    &ctx,
                    frame,
                    &at,
                    &positions,
                    None,
                    &mut failures,
                )
                .await;
            }
            frame.finish_failures(&at, failures, step, stages);
            if let Some(writer) = writer {
                frame.writer_scope = owner;
                writer.publish(
                    &mut frame.slots[step.dst].as_mut().unwrap().data,
                    at.indices(),
                    parent,
                    frame.writer_scope.as_mut(),
                );
            } else {
                frame.put(step.dst, &step.src, &at, parent, view, None);
            }
            return;
        }

        // Named writers were packed before protection. Every remaining
        // dynamic receiver has observable identity or irregular shape.
        let borrow = step
            .map
            .as_ref()
            .is_some_and(|map| map.name.is_none() && step.access.items.is_empty());
        let indexed = frame
            .writer_scope
            .as_mut()
            .is_some_and(|scope| scope.indexed(&parent));
        let local = step
            .writer
            .as_deref()
            .filter(|w| w.has_local() && (indexed || w.accepts(&parent, trace)));
        let selected = match local.map(|w| w.local(&parent, frame.writer_scope.as_mut())) {
            Some(fields) => fields,
            None => Selection::select(
                step,
                &mut parent,
                frame,
                &at,
                &ctx,
                &mut self.runner,
                self.options,
                linked,
                live,
                &mut failures,
            ),
        };
        let argument = if !view.present() || linked.is_none() {
            View::default()
        } else if matches!(step.select, Some(Selector::Expr(_)))
            || step.history && step.select.is_some()
        {
            // Keep the result of the actual selector (including its $nodes
            // scope), before opening a possibly projected list domain.
            View::capture(&selected, self.host)
        } else {
            let source = match &step.select {
                Some(Selector::Path(program)) => view.path(program.path().unwrap()),
                Some(Selector::List { path, .. }) => view.path(path),
                _ => view.clone(),
            };
            match &step.map {
                Some(map) => source.path(&map.path),
                None => source,
            }
        };
        // Different physical sources and exceptional receivers use the
        // same instructions on disjoint parents. An ordered activation or
        // a conditional writer must retain its single selection schedule.
        let groups = match &step.map {
            Some(map) if !map.barrier && !map.ordered && step.needs.is_empty() => {
                Domain::groups(selected.root().unwrap(), map.name.is_some())
            }
            _ => Vec::new(),
        };
        let mut issued = false;
        let (output, mut by_row, branches) = if groups.is_empty() {
            let selection = Selection::open(step, &parent, selected, linked, borrow, &mut failures);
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
                reuse,
                cache,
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
                let mut errors: Vec<_> = group.iter().map(|&i| failures[i].take()).collect();
                let part = parent.pick(&group);
                let selection = Selection::open(
                    step,
                    &part,
                    selected.pick(&group),
                    linked,
                    borrow,
                    &mut errors,
                );
                issued |= selection.data.rows != 0;
                let mut part_view = view.pick(Some(&group));
                let (data, mut facts, hits) = self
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
                        reuse,
                        cache,
                        stages,
                    )
                    .await;
                for (index, (&row, error)) in group.iter().zip(errors).enumerate() {
                    failures[row] = error;
                    if observe {
                        by_row[row] = std::mem::take(&mut facts[index]);
                    }
                }
                if let Some(hits) = hits {
                    let all = branches.get_or_insert_with(|| vec![Vec::new(); at.len()]);
                    for (&row, hit) in group.iter().zip(hits) {
                        all[row] = hit;
                    }
                }
                joined.scatter(&group, part_view);
                fragments.push((group, data));
            }
            view = joined;
            // Redirects are installed before selection. Partitioned steps
            // have no conditional demands, so named groups all publish
            // through the same destination in that prepared parent.
            let output = match &step.map {
                Some(map) if map.name.is_some() => parent.weave_member(&map.path, fragments),
                _ => Data::weave(at.len(), fragments),
            };
            (output, by_row, branches)
        };
        // Physical partitions issue the same logical instructions.
        if issued
            && matches!(
                step.op,
                Op::Compute(_) | Op::Choose(_) | Op::Lookup(_) | Op::Assert(_)
            )
        {
            self.laned += stages.len().max(1);
        }
        let mut output = output;
        if let Some(key) = &step.remember {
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
                let keep: Rc<[usize]> = choices
                    .iter()
                    .enumerate()
                    .filter_map(|(i, hits)| {
                        hits.iter()
                            .any(|arm| step.remember_arms.contains(arm))
                            .then_some(i)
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
            let snapshot = if step.inherit {
                if let Some(inherited) = &frame.inherited {
                    let inherited = at.pick(inherited);
                    if output.root().is_some() {
                        Data::whole(
                            (0..output.rows)
                                .map(|r| {
                                    let value = output.row(r);
                                    if !value.is_object() {
                                        return value;
                                    }
                                    let obj = value.depth_clone(1);
                                    obj.dot_insert("$nodes", inherited.row(r));
                                    obj
                                })
                                .collect(),
                        )
                    } else {
                        output.local("$nodes".into(), inherited.read(""))
                    }
                } else {
                    output.clone()
                }
            } else {
                output.clone()
            };
            sub.write(key.clone(), snapshot.read(""));
            if at.len() == frame.all.len() {
                frame.history = sub;
            } else {
                frame.history.scatter(at.indices(), sub);
            }
        }
        let elapsed = start.map_or(0, |s| s.elapsed().as_nanos() as u64);
        frame.finish_failures(&at, failures, step, stages);
        if step.terminal {
            frame.terminate(&at);
        }
        if let Some(site) = step.site.filter(|_| observe) {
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
                &mut frame.slots[step.dst].as_mut().unwrap().data,
                at.indices(),
                output,
                frame.writer_scope.as_mut(),
            );
        } else {
            frame.put(step.dst, &step.src, &at, output, view, branches);
        }
    }

    async fn execute<'a>(
        &mut self,
        frame: &mut Frame<'a, '_>,
        step: &Step,
        at: &Rows,
        ctx: &EvaluationContext,
        mut parent: Data<'a>,
        mut selection: Selection<'a>,
        linked: Option<&bindings::Call>,
        view: &mut View<'a>,
        argument: View<'a>,
        local: Option<&bindings::Writer>,
        failures: &mut Vec<Option<Failure>>,
        reuse: Option<Slot>,
        cache: bool,
        stages: &[Step],
    ) -> (Data<'a>, Vec<Vec<Facts<'a>>>, Option<Vec<Vec<usize>>>) {
        let trace = self.options.trace;
        let observe = trace && stages.is_empty() && step.site.is_some();
        let fields = linked.and_then(|call| call.arguments.as_ref());
        let n = selection.data.rows;
        if matches!(&step.op, Op::Call(_))
            && selection.domain.is_some()
            && selection.data.fields.iter().any(|(k, _)| k.is_empty())
        {
            Census::movement("whole child items", n, 0);
        }
        let region = (trace && !stages.is_empty()).then(|| {
            let scope = if selection.domain.is_some() {
                &selection.data
            } else {
                &parent
            };
            (
                Instant::now(),
                Probes::open(
                    stages.iter(),
                    &parent,
                    scope,
                    view,
                    frame.writer_scope.as_mut(),
                    self.host,
                    self.options.enhanced,
                ),
            )
        });
        let argument_view = match &selection.domain {
            Some(d) if argument.present() => argument.items(d, step.select.as_ref()),
            _ => argument,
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
            let ordered = step.map.as_ref().is_some_and(|m| m.ordered)
                || step.member_fields
                    && selection
                        .domain
                        .as_ref()
                        .is_some_and(|d| d.items.root().is_some());
            let barriers = step.map.as_ref().is_some_and(|m| m.barrier);
            let mut batches = selection.batches(frame, step, ordered || barriers);
            let ordered = ordered
                || batches.len() > 1
                    && selection
                        .domain
                        .as_ref()
                        .is_some_and(|d| d.items.root().is_some())
                    && step.map.as_ref().is_some_and(|m| m.name.is_some());
            let mut picks = Vec::new();
            if !step.needs.is_empty()
                || step.map.as_ref().is_some_and(|m| m.name.is_some())
                    && matches!(step.op, Op::Lookup(_) | Op::Choose(_))
            {
                // Select every item before demanding any writer. Across
                // ordinals a fault suppresses further predicates for its
                // owner only. Preserve picks in wave coordinates for commit.
                for batch in &mut batches {
                    *batch = selection.live(batch, failures);
                    let wave = batch.clone();
                    let mut errors = vec![None; wave.len()];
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
                        kernel.bind(step, &data);
                        Picks::select(&step.op, &mut kernel, &data)
                    };
                    drop(kernel);
                    for (i, error) in batch.iter().zip(errors) {
                        if let Some(e) = error {
                            failures[selection.owner(i)].get_or_insert(e);
                        }
                    }
                    picks.push(selected);
                }
                for need in &step.needs {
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
                if !step.needs.is_empty() {
                    if let Some(writer) = local {
                        selection.data = writer.local(&parent, frame.writer_scope.as_mut());
                    } else {
                        selection.update(step.map.as_ref(), &parent);
                    }
                }
            }

            let mut picks = picks.into_iter();
            for batch in batches {
                let chosen = picks.next();
                let wave = if step.select.is_none() && step.map.is_none() && step.needs.is_empty() {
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
                let mut compact = match (&step.map, &selection.domain) {
                    (
                        Some(Map {
                            name: Some(name),
                            owner,
                            ..
                        }),
                        Some(d),
                    ) if ordered => d.scope_at(&parent, name, owner.as_ref(), wave.indices()),
                    _ if wave.len() == n
                        && step.map.as_ref().is_none_or(|map| map.name.is_none()) =>
                    {
                        std::mem::replace(&mut selection.data, Data::empty(n))
                    }
                    _ => wave.pick(&selection.data),
                };
                if step.history
                    && !matches!(
                        &step.op,
                        Op::Call(_) | Op::Copy | Op::Host(_) | Op::Validate(_)
                    )
                {
                    let history = selection.local_history(step, &frame.history, at, &wave);
                    compact = compact.local("$nodes".into(), history);
                }
                if let Some(map) = &step.map {
                    let receiver = map.name.as_deref().unwrap_or("");
                    let issue = if compact
                        .fields
                        .iter()
                        .any(|(key, _)| key.as_ref() == receiver)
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
                    vec![Facts::default(); wave.len()]
                } else {
                    Vec::new()
                };
                let direct = selection.domain.is_none() && wave.len() == n;
                let mut errors = if direct {
                    std::mem::take(failures)
                } else {
                    vec![None; wave.len()]
                };
                let mut result = Data::empty(wave.len());
                {
                    let data = &compact;
                    let observations = &mut facts;
                    let item_errors = &mut errors;
                    let n = wave.len();
                    match &step.op {
                        Op::Copy => result = data.clone(),
                        Op::Compute(_) | Op::Lookup(_) | Op::Choose(_) | Op::Assert(_) => {
                            let mut kernel = Kernel::new(
                                &loc,
                                &mut self.runner,
                                item_errors,
                                observe,
                                self.options.enhanced,
                            );
                            kernel.bind(step, data);
                            let (answer, routes) = kernel.apply(
                                &step.op,
                                data,
                                observations,
                                selected,
                                step.observe.is_some(),
                            );
                            if let Some(hits) = routes {
                                let all =
                                    branches.get_or_insert_with(|| vec![Vec::new(); parent.rows]);
                                for (row, hit) in wave.iter().zip(hits) {
                                    all[selection.owner(row)] = hit;
                                }
                                result = wave.pick(&parent);
                            } else {
                                result = answer;
                            }
                        }
                        Op::Fail(msg) => {
                            for error in item_errors.iter_mut() {
                                error.get_or_insert_with(|| {
                                    Failure::new(0, Reason::Message(msg.clone()))
                                });
                            }
                        }
                        Op::Host(id) | Op::Validate(id) => {
                            if matches!(&step.op, Op::Host(_)) {
                                self.hosted += n;
                            }
                            Census::movement("external input rows", n, 0);
                            let requests = (0..n)
                                .map(|i| {
                                    let idx = selection.owner(wave.row(i));
                                    External {
                                        input: data.row(i),
                                        history: frame.history.row(at.row(idx)),
                                        context: loc.at(i),
                                        batch: loc.clone(),
                                        depth: frame.depth,
                                        trace,
                                    }
                                })
                                .collect();
                            let answers = self.host.invoke_many(*id, requests).await;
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
                                        item_errors[i] = Some(Failure::new(0, err));
                                    }
                                }
                            }
                            result = Data::whole(returned);
                        }
                        Op::Call(target) => {
                            let cached = reuse
                                .filter(|_| direct)
                                .and_then(|slot| frame.cached.get(slot)?.as_ref());
                            if let Some(cached) =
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
                            } else if frame.depth + 1 >= self.options.max_depth {
                                for e in item_errors.iter_mut() {
                                    e.get_or_insert_with(|| Failure::new(0, Reason::Depth));
                                }
                            } else {
                                if selection.domain.is_some() {
                                    Census::movement("child loop items", n, 0);
                                } else {
                                    Census::movement("bound child", n, 0);
                                }
                                let hist = step.history.then(|| {
                                    Census::domain("history inherited rows", wave.len(), 0);
                                    selection.history(&frame.history, at, &wave)
                                });
                                // A call opens an independent writer environment, including one
                                // activation per mapped item. Demand alone shares its caller's
                                // environment across repeated conditional/imported reads.
                                let outer_seen = std::mem::take(&mut self.seen);
                                let outer_roots = std::mem::replace(&mut self.roots, n);
                                let nested_loc = step
                                    .context
                                    .map_or_else(|| loc.clone(), |label| loc.nested(label));
                                let mut argument = if ordered
                                    && step.map.as_ref().is_some_and(|m| m.name.is_some())
                                {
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
                                let normalized = self.normalized && step.forwarded;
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
                                    for (_, field) in &mut argument.fields {
                                        *field = crate::compiled::shred::Normalizer::child(
                                            field.clone(),
                                        );
                                    }
                                }
                                // Calls start a new writer environment in local
                                // coordinates. Only demands inherit root positions.
                                let arguments =
                                    (self.watch_cache && cache && direct).then(|| argument.clone());
                                let child = &self.program.functions[*target].effects;
                                let (boundary, redirects) = frame
                                    .boundary
                                    .as_ref()
                                    .filter(|_| {
                                        selection.domain.is_none()
                                            && (child.history || !child.writes.is_empty())
                                    })
                                    .map(|b| b.child(at.indices(), wave.indices()))
                                    .unzip();
                                let nested = Box::pin(self.enter(
                                    *target,
                                    argument,
                                    &nested_loc,
                                    frame.depth + 1,
                                    None,
                                    hist,
                                    Some(std::mem::take(item_errors)),
                                    boundary,
                                    None,
                                    argument_view.pick(wave.selected()).child(!normalized),
                                    // Only a transferred argument has no
                                    // separate caller-side receiver.
                                    &|row, path, ids| {
                                        !direct
                                            || cache
                                            || step.select.is_some()
                                            || !step.needs.is_empty()
                                            || step.publish.mode != Write::Replace
                                            || frame.observed(
                                                &parent,
                                                row,
                                                at.row(row),
                                                None,
                                                path,
                                                ids,
                                            )
                                    },
                                ))
                                .await;
                                frame.returned(&mut parent, None, at, &wave, redirects);
                                self.seen = outer_seen;
                                self.roots = outer_roots;
                                if direct {
                                    returned = nested.view;
                                } else if selection.domain.is_none() && nested.view.present() {
                                    // A selector fault or a barrier can compact a
                                    // call into multiple waves of the same slot.
                                    returned.scatter(wave.indices(), nested.view);
                                }
                                result = nested.data;
                                *item_errors = nested.failures;
                                for failure in item_errors.iter_mut() {
                                    if let Some(child) = failure.take() {
                                        *failure = Some(Failure {
                                            site: step.site,
                                            stage: 0,
                                            reason: child.reason.clone(),
                                            child: Some(Rc::new(child)),
                                        });
                                    }
                                }
                                // Child observations belong to the call result. The
                                // producer itself can be anonymous while a user has a site.
                                let children: Vec<Rc<[Event<'a>]>> =
                                    nested.events.into_iter().map(Rc::from).collect();
                                if observe {
                                    for (f, events) in observations.iter_mut().zip(&children) {
                                        f.children = events.clone();
                                    }
                                }
                                if cache
                                    && direct
                                    && item_errors.iter().all(Option::is_none)
                                    && arguments
                                        .as_ref()
                                        .is_none_or(|input| identity::reusable(input, &result))
                                {
                                    if frame.cached.is_empty() {
                                        frame.cached.resize_with(frame.slots.len(), || None);
                                    }
                                    frame.cached[step.dst] = Some(Cached {
                                        view: returned.clone(),
                                        rows: at.clone(),
                                        result: result.clone(),
                                        events: children,
                                        arguments,
                                    });
                                }
                            }
                        }
                        Op::Demand(_) => unreachable!(),
                    }
                }
                if let (Some(map), Some(d), Some(name)) = (
                    &step.map,
                    &selection.domain,
                    step.map
                        .as_ref()
                        .and_then(|m| m.name.as_ref())
                        .filter(|_| ordered),
                ) {
                    let mut item = compact;
                    if matches!(&step.op, Op::Lookup(_)) {
                        item = result;
                    } else {
                        assign(&mut item, &result, None);
                    }
                    if self.options.enhanced {
                        capture(step, &item, None, facts.iter_mut().enumerate());
                    }
                    d.stage(name, map.owner.as_ref(), wave.indices(), &item);
                } else if wave.len() == n {
                    complete = Some(result);
                } else {
                    fragments.push((wave.indices().clone(), result));
                }
                if direct {
                    *failures = errors;
                    if observe {
                        for (fact, error) in facts.iter_mut().zip(failures.iter()) {
                            fact.skipped |= error.is_some();
                        }
                    }
                } else {
                    for (local, err) in errors.into_iter().enumerate() {
                        if let Some(error) = err {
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
                            let first = &mut failures[selection.owner(row)];
                            // Named writers run stage by stage over the entire
                            // list. An earlier writer wins even when its first
                            // fault is on a later item. Equal stages keep order.
                            if first
                                .as_ref()
                                .is_none_or(|prior| !stages.is_empty() && error.stage < prior.stage)
                            {
                                *first = Some(error);
                            }
                        }
                    }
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
                at.indices(),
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
        let classify = observe
            && matches!(step.op, Op::Compute(_))
            && step.publish.mode == Write::Patch
            && step.map.is_some();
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
                        && receiver.is_none_or(|root| !root.scalar() && root.get(i).is_object());
                }
            }
            by_row[owner].push(f);
        }
        if observe && step.map.as_ref().is_some_and(|m| m.name.is_some()) {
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
        let output = if !stages.is_empty() && step.publish.mode == Write::Patch {
            debug_assert!(step.map.is_none() && step.publish.path.is_none());
            parent.apply_fields(values)
        } else if let Some(writer) = local.filter(|_| matches!(step.op, Op::Lookup(_))) {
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
                frame.writer_scope.as_mut(),
                view,
                returned,
                self.host,
            )
        };
        if observe && self.options.enhanced && step.map.is_none() {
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
    step: &Step,
    data: &Data<'_>,
    scope: Option<&mut bindings::Scope>,
    facts: impl Iterator<Item = (usize, &'f mut Facts<'a>)>,
) {
    let Some(paths) = &step.observe else { return };
    if paths.is_empty() {
        return;
    }
    let index = scope.and_then(|s| s.refresh(data));
    let columns: Vec<_> = paths
        .iter()
        .map(|path| {
            let leaf = match &index {
                Some(index) => index.read(data, path),
                None => data.read(path),
            };
            (path, leaf)
        })
        .collect();
    for (row, fact) in facts {
        if fact.skipped {
            continue;
        }
        for &(path, ref column) in &columns {
            if column.present_at(row) {
                fact.operands
                    .push((path.clone(), column.get(row).deep_clone()));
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
