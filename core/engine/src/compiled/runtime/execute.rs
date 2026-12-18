use super::kernel::Picks;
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
    pub data: Data<'a>,
    pub failures: Vec<Option<Failure>>,
    pub events: Vec<Vec<Event>>,
    pub laned: usize,
    pub hosted: usize,
}

struct VM<'p> {
    program: &'p Program,
    host: &'p mut dyn Host,
    runner: LaneRunner,
    options: Options,
    // Writer visitation is scoped to a single request, including siblings.
    seen: ahash::HashMap<Id, Vec<bool>>,
    roots: usize,
    laned: usize,
    hosted: usize,
}

impl Program {
    pub fn mutable(&self) -> bool {
        self.mutable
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
        let mut vm = VM {
            program: self,
            host,
            runner: LaneRunner::new().with_graph_inputs(self.mutable, options.trace),
            options,
            seen: ahash::HashMap::default(),
            roots: input.rows,
            laned: 0,
            hosted: 0,
        };
        let input = if self.mutable { input.private() } else { input };
        let rows = (0..input.rows).collect();
        let mut run = vm
            .enter(entry, input, context, options.depth, rows, history)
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

struct Frame<'a> {
    all: Rc<[usize]>,
    failed: bool,
    terminal: Vec<bool>,
    receivers: Arc<[Key]>,
    mask: Vec<bool>,
    hidden: ahash::HashSet<(usize, Slot)>,
    slots: Vec<Option<Value<'a>>>,
    cached: Vec<Option<(Rc<[usize]>, Data<'a>, Vec<Rc<[Event]>>)>>,
    failures: Vec<Option<Failure>>,
    events: Vec<Vec<Event>>,
    history: Data<'a>,
    inherited: Option<Data<'a>>,
    roots: Rc<[usize]>,
    depth: usize,
}

impl<'a> Frame<'a> {
    fn positions(&self, count: usize) -> Rc<[usize]> {
        if self.all.len() == count {
            self.all.clone()
        } else {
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
            if !matches!(step.op, Op::Demand(_)) {
                error.site = error.site.or(step.site);
                if let Some(stage) = stages.get(error.stage) {
                    error.site = stage.site;
                    error.stage = 0;
                }
            }
        }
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

    fn gather(&self, src: &Source) -> (Rc<[usize]>, Data<'a>) {
        let n = self.all.len();
        let direct = match src {
            Source::Join(edges) if edges.len() == 1 => Some((edges[0].slot, edges[0].arm)),
            _ => src.direct().map(|slot| (slot, None)),
        };
        if let Some((id, arm)) = direct {
            let Some(value) = &self.slots[id] else {
                return (Rc::from([]), Data::empty(0));
            };
            let at = if !self.failed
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
            };
            let mut data = if at.len() == n {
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
            if let Some(value) = self.slots[edges[0].slot]
                .as_ref()
                .filter(|v| v.active.is_none())
            {
                let data = Data::join(std::slice::from_ref(&value.data), true);
                return (self.all.clone(), data);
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
        let mut presence = if inplace {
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
    context: EvaluationContext,
}

impl<'a> Selection<'a> {
    fn open(
        step: &Step,
        parent: &Data<'a>,
        frame: &Frame<'a>,
        at: &Rc<[usize]>,
        ctx: &EvaluationContext,
        runner: &mut LaneRunner,
        options: Options,
        mutable: bool,
        forwarded: bool,
        failures: &mut [Option<Failure>],
    ) -> Self {
        let trace = options.trace;
        let mut source = parent.clone();
        if step.history && step.select.is_some() {
            let history = frame.history.pick(at);
            source = source.local(Arc::from("$nodes"), history.read(""));
        }
        let selected = match &step.select {
            None => source,
            Some(Selector::Path(program)) | Some(Selector::List { program, .. }) => {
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
                            &source,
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
                let item = kernel
                    .eval(program, &source, None, usize::MAX, false)
                    .remove(0);
                Data::one(Arc::from(""), item)
            }
        };
        let domain = if let Some(map) = &step.map {
            let (mut d, mut invalid) = Domain::open(&selected, &map.path, map.singleton);
            if (map.name.is_none() && !mutable) || (map.name.is_some() && forwarded) {
                d.borrow_records();
            }
            if let Some(Selector::List { empty, fields, .. }) = &step.select {
                if *empty {
                    let input = selected.read(&map.path);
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
                            .map(|(dst, src)| (dst.clone(), d.items.read(src).explicit()))
                            .collect(),
                    );
                }
                Census::movement("bound list", d.items.rows, 0);
            }
            // The patch and the original item must share object receivers.
            // Their roots are distinct, even if a child forwards its input.
            if map.name.is_none() && step.publish.mode == Write::Patch {
                d.items.fork(false);
            }
            for r in invalid {
                failures[r].get_or_insert_with(|| Failure::new(0, Reason::InvalidList));
            }
            Some(d)
        } else {
            None
        };
        if let (Some(map), Some(d)) = (&step.map, &domain) {
            let data = Selection::bind(map, parent, d);
            let context = if map.name.is_some() {
                ctx.picked(d.owners.clone())
            } else {
                ctx.items(&d.ordinals)
            };
            Selection {
                data,
                context,
                domain,
            }
        } else {
            Selection {
                data: selected,
                context: ctx.clone(),
                domain: None,
            }
        }
    }

    fn batches(
        &self,
        frame: &Frame<'_>,
        step: &Step,
        mutable: bool,
        ordered: bool,
    ) -> Vec<Rc<[usize]>> {
        let n = self.data.rows;
        let batches: Vec<Rc<[usize]>> = match &self.domain {
            Some(d) if ordered => {
                let mut waves = Vec::<Vec<usize>>::new();
                for (i, &(_, idx)) in d.ordinals.iter().enumerate() {
                    if idx >= waves.len() {
                        waves.resize_with(idx + 1, Vec::new);
                    }
                    waves[idx].push(i);
                }
                waves.into_iter().map(Rc::from).collect()
            }
            Some(d) if mutable && step.map.as_ref().is_some_and(|m| m.name.is_none()) => {
                d.batches(true).into_iter().map(Iterator::collect).collect()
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
        by_row: &mut [Vec<Facts>],
        enhanced: bool,
    ) -> Data<'a> {
        let mut output = if let (Some(map), Some(d)) = (&step.map, &self.domain) {
            if let Some(name) = &map.name {
                let mut item = self.data.clone();
                if !map.ordered {
                    if matches!(&step.op, Op::Lookup(_)) {
                        item = values;
                    } else {
                        assign(&mut item, &values);
                    }
                }
                if enhanced && !map.ordered {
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
                output = output.prefix(path);
            }
            output = match step.publish.mode {
                Write::Replace => output,
                Write::Patch => parent.patch(&output),
                Write::Assign => {
                    if matches!(&step.op, Op::Lookup(_)) {
                        output
                    } else {
                        assign(&mut parent, &output);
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
        self.domain.as_ref().map_or(i, |d| d.owners[i])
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
    ) -> Run<'a> {
        let program = self.program;
        let fun = &program.functions[id];
        let n = input.rows;
        Census::movement("vm frame", n, 0);
        let trace = self.options.trace;
        let mut frame = Frame {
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
            failures: vec![None; n],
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
        let separate = trace;
        #[cfg(test)]
        let separate = separate || crate::compiled::controls::Controls::get().separate_blocks;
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
            let op = &fun.code[pc];
            if !op.stages.is_empty() && (separate || !op.can_forward(&frame)) {
                // Stage observations need their individual publishing points.
                // Select the schedule before issuing any of its effects.
                for step in &op.stages {
                    self.step(&mut frame, step, context, None, false, &[]).await;
                }
            } else {
                self.step(
                    &mut frame, &op.step, context, op.reuse, op.cache, &op.stages,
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
            for &slot in &op.release {
                frame.slots[slot] = None;
                if let Some(item) = frame.cached.get_mut(slot) {
                    *item = None;
                }
            }
            next = pc + 1;
        }
        let data = frame.slots[fun.result]
            .take()
            .expect("function result")
            .data;
        Census::movement("vm return", n, 0);
        Run {
            data,
            failures: frame.failures,
            events: frame.events,
            laned: 0,
            hosted: 0,
        }
    }

    async fn demand<'a>(
        &mut self,
        id: Id,
        parent: &mut Data<'a>,
        ctx: &EvaluationContext,
        frame: &mut Frame<'a>,
        at: &[usize],
        selected: &[usize],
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
        let subset = ctx.picked(positions.clone());
        let result = Box::pin(self.enter(
            id,
            parent.pick(&positions),
            &subset,
            frame.depth,
            keys.into(),
            None,
        ))
        .await;
        parent.scatter(&positions, result.data);
        for (i, err) in result.failures.into_iter().enumerate() {
            let row = positions[i];
            failures[row] = err;
        }
        for (i, events) in result.events.into_iter().enumerate() {
            frame.events[at[positions[i]]].extend(events);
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
    ) {
        let trace = self.options.trace;
        let observe = trace && step.site.is_some();
        let (mut at, mut parent) = frame.gather(&step.src);
        if let Some(key) = &step.gate {
            let gate = parent.read(key);
            let kept: Rc<[usize]> = (0..parent.rows).filter(|&i| !gate.null(i)).collect();
            parent = parent.pick(&kept);
            at = kept.iter().map(|&i| at[i]).collect();
        }
        if at.is_empty() {
            frame.put(step.dst, &step.src, &at, parent, None);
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

        if step.publish.mode == Write::Patch && step.map.is_none() && matches!(step.op, Op::Call(_))
        {
            parent.fork(false);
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
            && !observe
            && step.remember.is_none()
            && step.select.is_none()
            && step.map.is_none()
            && step.publish == Publish::default()
            && step.needs.is_empty()
        {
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
        let before = (observe && step.observe.is_none()).then(|| {
            if self.program.mutable {
                Data::whole(
                    (0..parent.rows)
                        .map(|i| self.host.project_trace(parent.row(i)).deep_clone())
                        .collect(),
                )
            } else {
                parent.clone()
            }
        });
        if let Op::Demand(ids) = &step.op {
            let positions: Vec<_> = (0..parent.rows).collect();
            for &id in ids {
                self.demand(id, &mut parent, &ctx, frame, &at, &positions, &mut failures)
                    .await;
            }
            frame.finish_failures(&at, failures, step, stages);
            frame.put(step.dst, &step.src, &at, parent, None);
            return;
        }

        let mut selection = Selection::open(
            step,
            &parent,
            frame,
            &at,
            &ctx,
            &mut self.runner,
            self.options,
            self.program.mutable,
            !stages.is_empty(),
            &mut failures,
        );
        let n = selection.data.rows;
        if matches!(&step.op, Op::Call(_))
            && selection.domain.is_some()
            && selection.data.fields.iter().any(|(k, _)| k.is_empty())
        {
            Census::movement("whole child items", n, 0);
        }
        let mut observations = Vec::new();
        let mut branches = None;
        let mut fragments = Vec::new();
        if n != 0 {
            if matches!(
                step.op,
                Op::Compute(_) | Op::Choose(_) | Op::Lookup(_) | Op::Assert(_)
            ) {
                self.laned += stages.len().max(1);
            }
            let ordered = step.map.as_ref().is_some_and(|m| m.ordered);
            let barriers = step.map.as_ref().is_some_and(|m| m.barrier);
            let mut batches =
                selection.batches(frame, step, self.program.mutable, ordered || barriers);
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
                    let location = if wave.len() == n {
                        selection.context.clone()
                    } else {
                        selection.context.picked(wave.clone())
                    };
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
                        Picks::select(&step.op, &mut kernel, &selection.data.pick(&wave))
                    };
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
                        self.demand(id, &mut parent, &ctx, frame, &at, &targets, &mut failures)
                            .await;
                    }
                }
                if !step.needs.is_empty() {
                    selection.update(step.map.as_ref(), &parent);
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
                            ordered: true,
                            name: Some(name),
                            owner,
                            ..
                        }),
                        Some(d),
                    ) => d.scope_at(&parent, name, owner.as_ref(), &wave),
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
                    let rows = wave.iter().map(|&i| at[selection.owner(i)]).collect();
                    // Ordered object assembly can write through an earlier
                    // alias before reading history. Lane detaches the value
                    // at each DollarInsert, so keep these receivers live.
                    let history = frame.history.pick(&rows);
                    let history = match &step.op {
                        Op::Compute(c) if c.outputs.is_empty() => history,
                        _ => history.snapshot(),
                    };
                    compact = compact.local("$nodes".into(), history.read(""));
                }
                let loc = if wave.len() == n {
                    selection.context.clone()
                } else {
                    selection.context.picked(wave.clone())
                };
                let mut facts = if observe {
                    vec![Facts::default(); wave.len()]
                } else {
                    Vec::new()
                };
                let direct = selection.domain.is_none() && wave.len() == n;
                let mut errors = if direct {
                    std::mem::take(&mut failures)
                } else {
                    vec![None; wave.len()]
                };
                let mut result = Data::empty(wave.len());
                {
                    let data = &compact;
                    let observations = &mut facts;
                    let item_errors = &mut errors;
                    let n = wave.len();
                    let mut kernel = Kernel::new(
                        &loc,
                        &mut self.runner,
                        item_errors,
                        observe,
                        self.options.enhanced,
                    );
                    match &step.op {
                        Op::Copy => result = data.clone(),
                        Op::Compute(_) | Op::Lookup(_) | Op::Choose(_) | Op::Assert(_) => {
                            let (answer, routes) = kernel.apply(
                                &step.op,
                                data,
                                observations,
                                selected,
                                self.program.mutable,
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
                                            observations[i].host = fact;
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
                            let cached = reuse.and_then(|slot| frame.cached.get(slot)?.as_ref());
                            if let Some((_, out, events)) =
                                cached.filter(|(rows, out, _)| rows == &at && out.rows == n)
                            {
                                result = out.clone();
                                if observe {
                                    for (i, f) in observations.iter_mut().enumerate() {
                                        f.children = events[i].clone();
                                        f.reused = true;
                                    }
                                }
                                Census::movement("reused child", n, 0);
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
                                let hist = step.history.then(|| frame.history.pick(&at));
                                let hist = hist.map(|h| {
                                    selection
                                        .domain
                                        .as_ref()
                                        .map_or_else(|| h.clone(), |d| h.pick(&d.owners))
                                        .pick(&wave)
                                });
                                // A call opens an independent writer environment, including one
                                // activation per mapped item. Demand alone shares its caller's
                                // environment across repeated conditional/imported reads.
                                let outer_seen = std::mem::take(&mut self.seen);
                                let outer_roots = std::mem::replace(&mut self.roots, n);
                                let nested_loc = step
                                    .context
                                    .map_or_else(|| loc.clone(), |label| loc.nested(label));
                                let mut argument = data.clone();
                                for (_, field) in &mut argument.fields {
                                    *field =
                                        crate::compiled::shred::Normalizer::child(field.clone());
                                }
                                let nested = Box::pin(self.enter(
                                    *target,
                                    argument,
                                    &nested_loc,
                                    frame.depth + 1,
                                    frame.positions(n),
                                    hist,
                                ))
                                .await;
                                self.seen = outer_seen;
                                self.roots = outer_roots;
                                result = nested.data;
                                for (i, failure) in nested.failures.into_iter().enumerate() {
                                    if let Some(child) = failure {
                                        item_errors[i] = Some(Failure {
                                            site: step.site,
                                            stage: 0,
                                            reason: child.reason.clone(),
                                            child: Some(Rc::new(child)),
                                        });
                                    }
                                }
                                // Child observations belong to the call result. The
                                // producer itself can be anonymous while a user has a site.
                                let children: Vec<Rc<[Event]>> =
                                    nested.events.into_iter().map(Rc::from).collect();
                                if observe {
                                    for (f, events) in observations.iter_mut().zip(&children) {
                                        f.children = events.clone();
                                    }
                                }
                                if cache && item_errors.iter().all(Option::is_none) {
                                    if frame.cached.is_empty() {
                                        frame.cached.resize_with(frame.slots.len(), || None);
                                    }
                                    frame.cached[step.dst] =
                                        Some((at.clone(), result.clone(), children));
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
                            assign(&mut item, &result);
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
                    failures = errors;
                    if observe {
                        for (fact, error) in facts.iter_mut().zip(&failures) {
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
        let mut by_row = if observe {
            vec![Vec::new(); parent.rows]
        } else {
            Vec::new()
        };

        for (i, mut f) in observations.into_iter().enumerate() {
            f.ordinal = selection.domain.as_ref().map(|d| d.ordinals[i].1);
            f.singleton = selection
                .domain
                .as_ref()
                .is_some_and(|d| d.singleton(selection.owner(i)));
            by_row[selection.owner(i)].push(f);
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
        } else {
            selection.publish(
                step,
                parent,
                values,
                &mut by_row,
                self.options.enhanced && observe,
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
        let mut output = output;
        if let Some(key) = &step.remember {
            // A subsequent join can retain either the parent or one of
            // its children. History must reference those same receivers.
            if self.program.mutable {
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
            for (i, &row) in at.iter().enumerate() {
                frame.events[row].push(Event {
                    site,
                    input: before.as_ref().map_or(Variable::Null, |data| data.row(i)),
                    output: if before.is_none() {
                        Variable::Null
                    } else if self.program.mutable {
                        self.host.project_trace(output.row(i)).deep_clone()
                    } else {
                        output.row(i)
                    },
                    facts: std::mem::take(&mut by_row[i]),
                    ns: elapsed,
                    failed: frame.failures[row].is_some(),
                });
            }
        }
        if step.fork {
            output.fork(true);
        }
        frame.put(step.dst, &step.src, &at, output, branches);
    }
}

// Read each observed column once per selection. A later write through
// a shared receiver must never change an already recorded operand.
fn capture<'f>(step: &Step, data: &Data<'_>, facts: impl Iterator<Item = (usize, &'f mut Facts)>) {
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

fn assign<'a>(output: &mut Data<'a>, patch: &Data<'a>) {
    for (key, leaf) in &patch.fields {
        if !key.is_empty() {
            output.write(key.clone(), leaf.clone());
        }
    }
}
