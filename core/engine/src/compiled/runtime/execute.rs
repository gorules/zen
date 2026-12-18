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
        self.run_with_history(entry, input, context, options, host, None)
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
    ) -> Run<'a> {
        #[cfg(test)]
        super::inspect::enter(self, entry);
        let effects = &self.functions[entry].effects;
        let mut vm = VM {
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
        let rows = (0..input.rows).collect();
        let mut run = vm
            .enter(
                entry,
                input,
                context,
                options.depth,
                rows,
                history,
                None,
                boundary,
                None,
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

struct Cached<'a> {
    rows: Rc<[usize]>,
    result: Data<'a>,
    events: Vec<Rc<[Event<'a>]>>,
    // Only effectful callers need to watch the actual argument handles.
    arguments: Option<Data<'a>>,
}

struct Frame<'a> {
    boundary: Option<identity::Boundary<'a>>,
    // This activation already owns the projection of its writer closure.
    writer_scope: Option<bindings::Scope>,
    watch: bool,
    all: Rc<[usize]>,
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
    roots: Rc<[usize]>,
    depth: usize,
}

impl<'a> Frame<'a> {
    // Isolate after routing, gating and writer visitation. Rewrite live
    // aliases before the first possible write. No instruction is replayed.
    fn protect(
        &mut self,
        parent: &mut Data<'a>,
        at: &[usize],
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
            let row = at[i];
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
                let index = if cache.rows.len() == self.all.len() {
                    row
                } else if let Ok(index) = cache.rows.binary_search(&row) {
                    index
                } else {
                    continue;
                };
                let touches =
                    |values: &Data<'_>| !ids.is_disjoint(&identity::handles(values, index));
                if cache.arguments.as_ref().is_some_and(touches) || touches(&cache.result) {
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
        at: &[usize],
        selected: &[usize],
        redirects: Option<identity::Redirects>,
    ) {
        let Some(redirects) = redirects else { return };
        for mut changes in redirects.borrow_mut().drain(..) {
            changes.ascend(at, selected);
            self.redirect(parent, domain.as_deref_mut(), changes);
        }
    }

    fn positions(&self, count: usize) -> Rc<[usize]> {
        if self.all.len() == count {
            self.all.clone()
        } else {
            Census::domain("list wave positions", count, size_of::<usize>());
            (0..count).collect()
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
        at: &[usize],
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

    fn restore_failures(&mut self, at: &[usize], errors: Vec<Option<Failure>>) {
        if self.failures.is_empty() {
            self.failures = errors;
        } else {
            for (&r, err) in at.iter().zip(errors) {
                self.failures[r] = err;
            }
        }
    }

    fn terminate(&mut self, at: &[usize]) {
        if self.terminal.is_empty() {
            self.terminal.resize(self.all.len(), false);
        }
        for &r in at {
            self.terminal[r] = self.failures[r].is_none();
        }
    }

    fn active(&self, value: &Value<'a>, arm: Option<usize>) -> Rc<[usize]> {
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
    ) -> (Rc<[usize]>, Data<'a>) {
        let n = self.all.len();
        let direct = match src {
            Source::Join(edges) if edges.len() == 1 => Some((edges[0].slot, edges[0].arm)),
            _ => src.direct().map(|slot| (slot, None)),
        };
        if let Some((id, arm)) = direct {
            let Some(value) = &self.slots[id] else {
                return (Rc::from([]), Data::empty(0));
            };
            let at = self.active(value, arm);
            let mut data = if let Some(fields) = fields {
                fields.bind(&value.data, Some(&at))
            } else if at.len() == n && transfer && self.mask.is_empty() {
                self.slots[id].take().unwrap().data
            } else if at.len() == n {
                value.data.clone()
            } else {
                value.data.pick(&at)
            };
            if matches!(src, Source::Join(_)) {
                data = data.into_join();
            }
            return (at, data);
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
                    let mut data = if transfer {
                        self.slots[edges[0].slot].take().unwrap().data.into_ending()
                    } else {
                        Data::join(std::slice::from_ref(&value.data), true)
                    };
                    if let Some(active) = &active {
                        let rows: Vec<_> = (0..n).filter(|&r| active[r]).collect();
                        data.restrict(&rows);
                    }
                    return (self.all.clone(), data);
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
        let mut data = Data::empty(rows.len());
        for (ids, (at, to)) in groups {
            if ids.is_empty() {
                continue;
            }
            let at: Rc<[_]> = at.into();
            let parts: Vec<_> = ids
                .into_iter()
                .map(|id| self.get(id).data.pick(&at))
                .collect();
            data.scatter(&to.into(), Data::join(&parts, ending));
        }
        (rows.into(), data)
    }

    fn put(
        &mut self,
        dst: usize,
        src: &Source,
        rows: &Rc<[usize]>,
        data: Data<'a>,
        hits: Option<Vec<Vec<usize>>>,
    ) {
        let n = self.roots.len();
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
                value.data.scatter(rows, data);
                let active = Rc::make_mut(value.active.as_mut().expect("disjoint selections"));
                for &r in rows.iter() {
                    active[r] = true;
                }
                if let Some(hits) = hits {
                    let full =
                        Rc::make_mut(value.hits.get_or_insert_with(|| vec![vec![]; n].into()));
                    for (&r, choice) in rows.iter().zip(hits) {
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
            result.scatter(rows, data);
            if !inplace {
                let mut active = vec![false; n];
                for &r in rows.iter() {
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
            for (&r, value) in rows.iter().zip(h) {
                full[r] = value;
            }
            Rc::from(full)
        });
        self.slots[dst] = Some(Value {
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
        frame: &Frame<'a>,
        at: &Rc<[usize]>,
        ctx: &EvaluationContext,
        runner: &mut LaneRunner,
        options: Options,
        failures: &mut [Option<Failure>],
    ) -> Data<'a> {
        let trace = options.trace;
        let call = step.call.as_deref().map(|call| call.binding(trace));
        let rows = parent.rows;
        // A patch keeps its caller view. A replacement can transfer the
        // already projected fields directly to the child.
        let source = if step.history && step.select.is_some() {
            let history = frame.history.pick(at);
            Some(parent.local(Arc::from("$nodes"), history.read("")))
        } else if step.publish.mode == Write::Patch
            || trace && step.site.is_some() && step.observe.is_none()
        {
            call.and_then(|c| c.arguments.as_ref())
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
        step: &Step,
        wave: &Rc<[usize]>,
    ) -> EvaluationContext {
        if let (Some(domain), Some(map)) = (&self.domain, &step.map) {
            if !map.barrier {
                return ctx.clone();
            }
            if map.name.is_some() {
                Census::domain("list parent streams", wave.len(), size_of::<usize>());
                return ctx.picked(wave.iter().map(|&i| domain.offsets.owner(i)).collect());
            }
            let items: Vec<_> = wave
                .iter()
                .map(|&i| {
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
            ctx.picked(wave.clone())
        }
    }

    fn history(&self, history: &Data<'a>, at: &Rc<[usize]>, wave: &Rc<[usize]>) -> Data<'a> {
        match &self.domain {
            Some(domain) if wave.len() == self.data.rows => domain.parents(&history.pick(at)),
            None if wave.len() == self.data.rows => history.pick(at),
            _ => history.pick(&wave.iter().map(|&i| at[self.owner(i)]).collect()),
        }
    }

    fn batches(&self, frame: &Frame<'_>, step: &Step, ordered: bool) -> Vec<Rc<[usize]>> {
        let n = self.data.rows;
        let batches: Vec<Rc<[usize]>> = match &self.domain {
            Some(d) if ordered => {
                let mut waves = Vec::<Vec<usize>>::new();
                for (i, (_, idx)) in d.offsets.pairs().enumerate() {
                    if idx >= waves.len() {
                        waves.resize_with(idx + 1, Vec::new);
                    }
                    waves[idx].push(i);
                }
                waves.into_iter().map(Rc::from).collect()
            }
            Some(d) if !step.access.items.is_empty() => {
                let batches = d.conflicts(&step.access.items);
                if batches.is_empty() {
                    vec![frame.positions(n)]
                } else {
                    batches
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
                    .map(|&i| Rc::from([i]))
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
                    capture(step, &item, by_row.iter_mut().flatten().enumerate());
                }
                let list = d.finish(name, map.owner.as_ref(), item);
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
            if let Some(path) = &step.publish.path {
                output = output.into_prefix(path, step.call.as_ref().map(|c| &c.returns));
            }
            if let Some(visible) = linked.and_then(|c| c.visible.as_ref()) {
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

    fn bind(map: &Map, parent: &Data<'a>, domain: &Domain<'a>) -> Data<'a> {
        let Some(name) = &map.name else {
            return domain.items.clone();
        };
        domain.scope(parent, name, map.owner.as_ref())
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

impl Instruction {
    fn can_forward(&self, frame: &Frame<'_>) -> bool {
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
                // Only independent item receivers may use a single mapped
                // region. Prove this before evaluating any of its stages.
                let Some(name) = map.name.as_deref() else {
                    return false;
                };
                return source.root().is_none()
                    && (Domain::exclusive_records(source, &map.path)
                        || source.read(&map.path).items().is_some())
                    && c.outputs
                        .iter()
                        .all(|key| DotPath::tail(key, name).is_some_and(|p| !p.contains('.')));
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
        roots: Rc<[usize]>,
        history: Option<Data<'a>>,
        failures: Option<Vec<Option<Failure>>>,
        boundary: Option<identity::Boundary<'a>>,
        writer_scope: Option<bindings::Scope>,
    ) -> Run<'a> {
        let program = self.program;
        let fun = &program.functions[id];
        let n = input.rows;
        Census::movement("vm frame", n, 0);
        let trace = self.options.trace;
        let mut frame = Frame {
            boundary,
            writer_scope,
            watch: fun.effects.watch,
            all: if super::data::identity(n, &roots) {
                roots.clone()
            } else {
                (0..n).collect()
            },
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
        frame.slots[0] = Some(Value {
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
            // Ownership is part of the mapped fusion guard. Resolve the
            // active receivers before asking whether the list is exclusive.
            if !op.stages.is_empty()
                && op.step.map.is_some()
                && op.step.gate.is_none()
                && frame.boundary.is_some()
                && !frame.failed
                && frame.mask.is_empty()
            {
                let src = op.step.src.direct().unwrap();
                if frame.get(src).active.is_none() && frame.terminal.is_empty() {
                    let mut input = frame.slots[src].take().unwrap();
                    let rows = frame.all.clone();
                    frame.protect(
                        &mut input.data,
                        &rows,
                        None,
                        &op.step.access.writes,
                        false,
                        false,
                    );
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
                        let data = if op.release.contains(&src) {
                            frame.slots[src].take().unwrap().data
                        } else {
                            input.data.clone()
                        };
                        masked = Some(branch.open(data, rows, trace.then_some((src, &*self.host))));
                    } else {
                        Census::movement("branch shape boundary", n, 0);
                    }
                }
            }
            let block = op.block.as_deref().filter(|block| {
                masked.is_none()
                    && !separate
                    && frame.slots[op.step.src.direct().unwrap()]
                        .as_ref()
                        .is_some_and(|value| block.accepts(&value.data))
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
                    let (mut data, at) = masked.take().unwrap().publish();
                    if op.step.terminal {
                        frame.terminate(&at);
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
                        let mut reached = vec![false; n];
                        for &row in at.iter() {
                            reached[row] = true;
                        }
                        Rc::from(reached)
                    });
                    frame.slots[op.step.dst] = Some(Value {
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
        let data = frame.slots[fun.result]
            .take()
            .expect("function result")
            .data;
        Census::movement("vm return", n, 0);
        Run {
            writer_scope: frame.writer_scope,
            data,
            failures: frame.failures,
            events: frame.events,
            laned: 0,
            hosted: 0,
        }
    }

    fn columns<'a>(
        &mut self,
        frame: &mut Frame<'a>,
        block: &registers::Block,
        code: &[Instruction],
        context: &EvaluationContext,
    ) {
        let first = &code[0];
        let last = &code.last().unwrap().step;
        let src = first.step.src.direct().unwrap();
        let at = frame.active(frame.get(src), None);
        let dense = at.len() == frame.all.len();
        // A dead input slot must not pin the imported fields until the
        // whole block exits. An in-place sparse update still needs its
        // inactive rows for scatter at the escape point.
        let input = if !dense {
            frame.get(src).data.pick(&at)
        } else if first.release.contains(&src) || first.step.dst == src {
            frame.slots[src].take().unwrap().data
        } else {
            frame.get(src).data.clone()
        };
        if at.is_empty() {
            frame.put(last.dst, &first.step.src, &at, input, None);
            return;
        }
        let input = if matches!(&first.step.src, Source::Join(_)) {
            input.into_join()
        } else {
            input
        };
        let ctx = if dense {
            context.clone()
        } else {
            context.picked(at.clone())
        };
        let mut errors = frame.take_failures(at.len());
        let mut active: Option<Rc<[usize]>> = None;
        let mut probes = self.options.trace.then(|| {
            Probes::open(
                code.iter()
                    .flat_map(|op| std::iter::once(&op.step).chain(&op.stages)),
                &input,
                &input,
                self.host,
                self.options.enhanced,
            )
        });
        let mut live = block.open(input);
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
                        &at,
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
                        frame.put(last.dst, &first.step.src, &at, Data::empty(at.len()), None);
                        return;
                    }
                    active = Some(rows);
                }
            }
        }
        frame.restore_failures(&at, errors);
        let mut output = block.publish(live, code);
        if last.fork {
            output.fork(true);
        }
        frame.put(last.dst, &first.step.src, &at, output, None);
    }

    async fn demand<'a>(
        &mut self,
        id: Id,
        parent: &mut Data<'a>,
        ctx: &EvaluationContext,
        frame: &mut Frame<'a>,
        at: &[usize],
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
            let row = frame.roots[at[i]];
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
            .map(|b| b.child(at, &positions))
            .unzip();
        let dense = domain.is_none()
            && at.len() == frame.all.len()
            && data::identity(parent.rows, &positions);
        let indexed = frame.writer_scope.as_mut().is_some_and(|scope| {
            if !dense {
                scope.invalidate();
            }
            scope.indexed(parent)
        });
        let writer = program.functions[id]
            .writer
            .as_deref()
            .filter(|writer| indexed || writer.accepts(parent, self.options.trace));
        // A full-domain demand within a projected writer can transfer
        // its environment. Only a change of domain or an independently
        // bound projection needs a second publication on the way back.
        let transfer = dense
            && frame.writer_scope.is_some()
            && writer.is_some_and(|scope| scope.shares(parent));
        let argument = if transfer {
            Census::domain("writer transfer", parent.rows, 0);
            std::mem::replace(parent, Data::empty(positions.len()))
        } else if let Some(writer) = writer {
            writer.bind(parent, &positions)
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
            keys.into(),
            None,
            None,
            boundary,
            scope,
        ))
        .await;
        frame.returned(parent, domain, at, &positions, redirects);
        if transfer {
            *parent = result.data;
            frame.writer_scope = result.writer_scope;
        } else if let Some(writer) = writer {
            writer.publish(parent, &positions, result.data);
        } else {
            parent.scatter(&positions, result.data);
        }
        for (i, err) in result.failures.into_iter().enumerate() {
            let row = positions[i];
            failures[row] = err;
        }
        for (i, events) in result.events.into_iter().enumerate() {
            let target = &mut frame.events[at[positions[i]]];
            if target.is_empty() {
                *target = events;
            } else {
                target.extend(events);
            }
        }
    }

    async fn step<'a>(
        &mut self,
        frame: &mut Frame<'a>,
        step: &Step,
        context: &EvaluationContext,
        reuse: Option<Slot>,
        cache: bool,
        stages: &[Step],
        last_read: bool,
    ) {
        let trace = self.options.trace;
        let observe = trace && stages.is_empty() && step.site.is_some();
        let linked = step.call.as_deref().map(|call| call.binding(trace));
        let fields = linked.and_then(|call| call.arguments.as_ref());
        if frame.failed {
            if let Some(scope) = &mut frame.writer_scope {
                scope.invalidate();
            }
        }
        let writer = step.writer.as_deref().filter(|writer| {
            // Dense kernels can read a local projection directly. Narrow
            // the *activation* at demand(), or here for partial receivers.
            (!step.needs.is_empty() && !writer.has_local() || frame.failed || step.gate.is_some())
                && writer.accepts(&frame.get(step.dst).data, trace)
        });
        let (mut at, mut parent) = if let Some(writer) = writer {
            let value = frame.get(step.dst);
            let at = frame.active(value, None);
            let data = writer.bind(&value.data, &at);
            (at, data)
        } else {
            let transfer = if step.src.direct() == Some(step.dst) {
                step.gate.is_none()
            } else {
                last_read
            };
            let projection = match step.publish.mode {
                // Keep the source transition intact until it is recorded.
                // Selection still applies the linked child argument.
                Write::Replace if observe && step.observe.is_none() => None,
                Write::Replace => fields,
                Write::Patch => linked.and_then(|call| call.patch.as_ref()),
                Write::Assign => None,
            };
            let (at, mut data) = frame.gather(&step.src, transfer, projection);
            // A multi-edge source must merge by rank before projection.
            if let Some(fields) = projection.filter(|_| {
                matches!(&step.src,
                Source::Ending(_) | Source::Join(_) if step.src.direct().is_none())
            }) {
                data.retain_fields(fields);
            }
            (at, data)
        };
        if let Some(key) = &step.gate {
            let gate = parent.read(key);
            let kept: Rc<[usize]> = (0..parent.rows).filter(|&i| !gate.null(i)).collect();
            parent = parent.pick(&kept);
            at = kept.iter().map(|&i| at[i]).collect();
        }
        if at.is_empty() {
            if writer.is_none() {
                frame.put(step.dst, &step.src, &at, parent, None);
            }
            return;
        }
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
        let ctx = if at.len() == frame.roots.len() {
            context.clone()
        } else {
            context.picked(at.clone())
        };

        if matches!(step.op, Op::Call(_)) && step.map.is_none() {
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
                let view = if step.observe.is_none() {
                    View::capture(&parent, self.host)
                } else {
                    View::default()
                };
                let ns = start.unwrap().elapsed().as_nanos() as u64;
                for (i, &row) in at.iter().enumerate() {
                    observation::push(
                        &mut frame.events[row],
                        site,
                        &view,
                        &view,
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
            frame.put(step.dst, &step.src, &at, parent, None);
            return;
        }
        let mut failures = frame.take_failures(parent.rows);
        let before = (observe && step.observe.is_none()).then(|| View::capture(&parent, self.host));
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
                writer.publish(
                    &mut frame.slots[step.dst].as_mut().unwrap().data,
                    &at,
                    parent,
                );
            } else {
                frame.put(step.dst, &step.src, &at, parent, None);
            }
            return;
        }

        // A direct member writer can borrow an independent private list.
        // Prove ownership before selection creates additional references.
        let borrow = step.map.as_ref().is_some_and(|map| {
            if map.name.is_none() {
                return step.access.items.is_empty();
            }
            !stages.is_empty()
                || (step.select.is_none()
                    && step.needs.is_empty()
                    && step.expose.is_empty()
                    && !map.ordered
                    && !map.barrier
                    && map.owner.is_none()
                    && matches!(&step.op, Op::Compute(c)
                    if c.outputs.iter().all(|key| zen_types::path::DotPath::tail(
                        key, map.name.as_deref().unwrap()
                    ).is_some_and(|tail| !tail.contains('.'))))
                    && (Domain::exclusive_slot(&parent, &map.path).is_some()
                        || Domain::exclusive_records(&parent, &map.path)))
        });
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
                &mut failures,
            ),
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
            for group in groups {
                Census::domain("list parent partition", group.len(), size_of::<usize>());
                let positions = group.iter().map(|&i| at[i]).collect();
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
                let (data, mut facts, hits) = self
                    .execute(
                        frame,
                        step,
                        &positions,
                        &ctx.picked(group.clone()),
                        part,
                        selection,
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
                fragments.push((group, data));
            }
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
                    keep.iter().map(|&i| at[i]).collect::<Rc<[usize]>>(),
                    output.pick(&keep),
                )
            } else {
                (at.clone(), output.clone())
            };
            let mut sub = frame.history.pick(&at);
            let snapshot = if step.inherit {
                if let Some(inherited) = &frame.inherited {
                    let inherited = inherited.pick(&at);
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
            frame.history.scatter(&at, sub);
        }
        let elapsed = start.map_or(0, |s| s.elapsed().as_nanos() as u64);
        frame.finish_failures(&at, failures, step, stages);
        if step.terminal {
            frame.terminate(&at);
        }
        if let Some(site) = step.site.filter(|_| observe) {
            let after = before
                .as_ref()
                .map(|_| View::capture(&output, self.host))
                .unwrap_or_default();
            let before = before.unwrap_or_default();
            for (i, &row) in at.iter().enumerate() {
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
            writer.publish(
                &mut frame.slots[step.dst].as_mut().unwrap().data,
                &at,
                output,
            );
        } else {
            frame.put(step.dst, &step.src, &at, output, branches);
        }
    }

    async fn execute<'a>(
        &mut self,
        frame: &mut Frame<'a>,
        step: &Step,
        at: &Rc<[usize]>,
        ctx: &EvaluationContext,
        mut parent: Data<'a>,
        mut selection: Selection<'a>,
        local: Option<&bindings::Writer>,
        failures: &mut Vec<Option<Failure>>,
        reuse: Option<Slot>,
        cache: bool,
        stages: &[Step],
    ) -> (Data<'a>, Vec<Vec<Facts<'a>>>, Option<Vec<Vec<usize>>>) {
        let trace = self.options.trace;
        let observe = trace && stages.is_empty() && step.site.is_some();
        let linked = step.call.as_deref().map(|call| call.binding(trace));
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
                    self.host,
                    self.options.enhanced,
                ),
            )
        });
        let mut item_faults = Vec::new();
        let mut observations = Vec::new();
        let mut branches = None;
        let mut fragments = Vec::new();
        if n != 0 {
            let ordered = step.map.as_ref().is_some_and(|m| m.ordered);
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
                    if batch
                        .iter()
                        .any(|&i| failures[selection.owner(i)].is_some())
                    {
                        *batch = batch
                            .iter()
                            .copied()
                            .filter(|&i| failures[selection.owner(i)].is_none())
                            .collect();
                    }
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
                        let data = selection.data.pick(&wave);
                        kernel.bind(step, &data);
                        Picks::select(&step.op, &mut kernel, &data)
                    };
                    drop(kernel);
                    for (&i, error) in batch.iter().zip(errors) {
                        if let Some(e) = error {
                            failures[selection.owner(i)].get_or_insert(e);
                        }
                    }
                    picks.push(selected);
                }
                for need in &step.needs {
                    let mut needed = vec![false; parent.rows];
                    for (batch, chosen) in batches.iter().zip(&picks) {
                        for (i, &item) in batch.iter().enumerate() {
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
                let alive = |i: usize| failures[selection.owner(i)].is_none();
                let wave: Rc<[_]> =
                    if (step.select.is_none() && step.map.is_none() && step.needs.is_empty())
                        || batch.iter().all(|&i| alive(i))
                    {
                        batch.clone()
                    } else {
                        batch.iter().copied().filter(|&i| alive(i)).collect()
                    };
                if wave.is_empty() {
                    continue;
                }
                let selected = match chosen {
                    Some(p) if wave.len() != batch.len() => {
                        let kept: Vec<_> = (0..batch.len()).filter(|&i| alive(batch[i])).collect();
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
                    ) if ordered => d.scope_at(&parent, name, owner.as_ref(), &wave),
                    _ if wave.len() == n
                        && step.map.as_ref().is_none_or(|map| map.name.is_none()) =>
                    {
                        std::mem::replace(&mut selection.data, Data::empty(n))
                    }
                    _ => selection.data.pick(&wave),
                };
                if step.history
                    && !matches!(
                        &step.op,
                        Op::Call(_) | Op::Copy | Op::Host(_) | Op::Validate(_)
                    )
                {
                    // Ordered object assembly can write through an earlier
                    // alias before reading history. Lane detaches the value
                    // at each DollarInsert, so keep these receivers live.
                    let history = selection.history(&frame.history, at, &wave);
                    let history = match &step.op {
                        Op::Compute(c) if c.outputs.is_empty() => history,
                        _ => history.snapshot(),
                    };
                    compact = compact.local("$nodes".into(), history.read(""));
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
                                for (&row, hit) in wave.iter().zip(hits) {
                                    all[selection.owner(row)] = hit;
                                }
                                result = parent.pick(&wave);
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
                                    let idx = selection.owner(wave[i]);
                                    External {
                                        input: data.row(i),
                                        history: frame.history.row(at[idx]),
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
                                cached.filter(|c| &c.rows == at && c.result.rows == n)
                            {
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
                                let hist = step
                                    .history
                                    .then(|| selection.history(&frame.history, at, &wave));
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
                                for (_, field) in &mut argument.fields {
                                    *field =
                                        crate::compiled::shred::Normalizer::child(field.clone());
                                }
                                // The child has exactly the wave's live lanes. Lend
                                // it their error buffer and reuse dense coordinates.
                                let roots = if n == selection.data.rows {
                                    wave.clone()
                                } else {
                                    frame.positions(n)
                                };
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
                                    .map(|b| b.child(at, &wave))
                                    .unzip();
                                let nested = Box::pin(self.enter(
                                    *target,
                                    argument,
                                    &nested_loc,
                                    frame.depth + 1,
                                    roots,
                                    hist,
                                    Some(std::mem::take(item_errors)),
                                    boundary,
                                    None,
                                ))
                                .await;
                                frame.returned(&mut parent, None, at, &wave, redirects);
                                self.seen = outer_seen;
                                self.roots = outer_roots;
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
                if let (Some(map), Some(d)) = (&step.map, &selection.domain) {
                    if let Some(name) = map.name.as_ref().filter(|_| ordered) {
                        let mut item = compact;
                        if matches!(&step.op, Op::Lookup(_)) {
                            item = result;
                        } else {
                            assign(&mut item, &result, None);
                        }
                        if self.options.enhanced {
                            capture(step, &item, facts.iter_mut().enumerate());
                        }
                        d.stage(name, map.owner.as_ref(), &wave, &item);
                    } else {
                        fragments.push((wave.clone(), result));
                    }
                } else {
                    fragments.push((wave.clone(), result));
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
                            let row = wave[local];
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
                        for (&row, fact) in wave.iter().zip(facts) {
                            observations[row] = fact;
                        }
                    }
                }
            }
        }
        let values = Data::weave(n, fragments);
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
                at,
                None,
                selection.domain.as_ref(),
                &writes,
                failures,
                &item_faults,
                start.elapsed().as_nanos() as u64,
            );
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
            writer.publish(&mut parent, &frame.positions(n), values);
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
            )
        };
        if observe && self.options.enhanced && step.map.is_none() {
            capture(
                step,
                &output,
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
    facts: impl Iterator<Item = (usize, &'f mut Facts<'a>)>,
) {
    let Some(paths) = &step.observe else { return };
    if paths.is_empty() {
        return;
    }
    let columns: Vec<_> = paths.iter().map(|path| (path, data.read(path))).collect();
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

fn assign<'a>(output: &mut Data<'a>, patch: &Data<'a>, mut scope: Option<&mut bindings::Scope>) {
    for (key, leaf) in &patch.fields {
        if !key.is_empty()
            && !scope
                .as_deref_mut()
                .is_some_and(|s| s.append(output, key, leaf))
        {
            output.write(key.clone(), leaf.clone());
        }
    }
}
