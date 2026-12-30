use super::{
    history, lane, Arc, Bytecode, Cell, Context, EvaluationContext, Frame, HashMap, Instant, Node,
    NodeHandlerExtensions, Note, Rc, Script, Sharing, Slot, Storage, Variable, View,
};
use crate::nodes::function::v2::{
    error::{FunctionError, FunctionResult},
    function::{Function, FunctionConfig, Handler, Kept},
    limits::Limits,
    listener::RuntimeListener,
    module::{
        console::{Console, ConsoleListener, Log},
        JS_BUNDLE,
    },
    serde::{JsValue, JsValueWithNodes, Names, NodesProxy, NODES_PROXY},
    FunctionV2Trace,
};
use crate::nodes::function::{replay::Replay, v1};
use futures_util::stream::{self, StreamExt};
use rquickjs::loader::Bundle;
use rquickjs::prelude::{Func, List};
use rquickjs::promise::PromiseState;
use rquickjs::{
    embed, Array, Atom, CatchResultExt, Ctx, Error, Function as JsFunction, IntoJs, JsLifetime,
    Module, Object, Persistent, Value,
};
use std::cell::Cell as Shelf;
use std::cell::RefCell;
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::sync::atomic::Ordering;
use std::time::Duration;
use zen_expression::lane::rows::{ByRow, Observe};
use zen_expression::lane::Reader;
use zen_expression::variable::ToVariable;

static SEAL: Bundle = embed! { "seal": "js/seal.mjs" };

/// The realms of one run, which end with it.
pub(super) struct Realms {
    /// How many more calls get by without the shared one.
    spare: usize,
    shared: Option<Shared>,
}
impl Realms {
    /// To seal a realm takes about as long as to make this many.
    const SPARE: usize = 8;

    pub fn new(rows: usize) -> Self {
        Self {
            spare: if rows == 1 { Self::SPARE } else { 0 },
            shared: None,
        }
    }

    /// Whether these calls can run in the unsealed realm of a lone request.
    fn spare(&mut self, calls: usize) -> bool {
        let spare = self.shared.is_none() && calls <= self.spare;
        self.spare -= if spare { calls } else { 0 };
        spare
    }
}

type Answer = (FunctionResult<Variable>, Vec<Log>);
/// A result, and what a trace says about it.
type Reply = (FunctionResult<Variable>, Option<Variable>);

/// The rows of a script node, read column by column.
struct Batch<'b, 'a> {
    frame: &'b Frame<'a>,
    node: &'b Node,
    script: &'b Script,
    whole: Feed<'b, 'a>,
    /// Only the fields which the handler reads.
    fields: Option<Vec<(&'b str, Feed<'b, 'a>)>>,
    depth: u8,
    max_depth: u8,
    trace: bool,
    time: Duration,
    patience: Duration,
    evaluation: &'b Rc<EvaluationContext>,
    history: Option<&'b dyn history::History>,
    /// How many histories were read as a whole.
    histories: Shelf<usize>,
}
enum Feed<'b, 'a> {
    View(View<'b, 'b>),
    Cells(Reader<'b, 'a>),
}

/// One row on its way into a handler. Without nodes it holds only the
/// fields which the handler reads.
struct Call<'c, 'b, 'a> {
    batch: &'c Batch<'b, 'a>,
    row: usize,
    nodes: Option<Variable>,
}

impl<'b, 'a> Feed<'b, 'a> {
    fn new(data: &'b Storage<'a>, slot: Slot) -> Self {
        let reader = data.reader(slot);
        match reader.view() {
            Some(view) => Self::View(view),
            None => Self::Cells(reader),
        }
    }
    fn cell(&self, row: usize) -> Cell<'b> {
        match self {
            Self::View(view) => view.at(row),
            Self::Cells(reader) => reader.observe(row),
        }
    }
}

async fn within<T>(
    function: &Function,
    run: impl for<'js> FnOnce(&Ctx<'js>) -> rquickjs::Result<T>,
) -> FunctionResult<T> {
    let run = |ctx: Ctx| run(&ctx).catch(&ctx).map_err(FunctionError::from);
    function.context().with(run).await
}

impl<'b, 'a> Batch<'b, 'a> {
    fn names<'js>(&self, ctx: &Ctx<'js>) -> rquickjs::Result<Vec<Atom<'js>>> {
        let names = self.fields.iter().flatten().map(|(name, _)| *name);
        names
            .map(|name| Atom::from_str(ctx.clone(), name))
            .collect()
    }

    fn reply(&self, (result, mut log): Answer, start: Option<Instant>) -> Reply {
        if self.script.old {
            let details = result.as_ref().ok().filter(|_| self.trace);
            let details = details.and_then(|answer| answer.dot("trace"));
            let missing = || FunctionError::Caught("the script gave no result".into());
            let output = result.and_then(|answer| answer.dot("output").ok_or_else(missing));
            return (output, details);
        }
        if let (Err(e), Some(start)) = (&result, start) {
            log.push(Log {
                lines: vec![serde_json::json!(e.to_string()).to_string()],
                ms_since_run: start.elapsed().as_millis() as usize,
            })
        }
        let logged = self.trace && !log.is_empty();
        let details = logged.then(|| FunctionV2Trace { log }.to_variable());
        (result, details)
    }

    fn call(&self, row: usize) -> Call<'_, 'b, 'a> {
        let read = |fields: &Vec<(_, Feed)>| {
            let given = |(_, feed): &(_, Feed)| !matches!(feed.cell(row), Cell::Missing);
            fields.iter().any(given) || self.whole.cell(row).is_record()
        };
        let nodes = (!self.fields.as_ref().is_some_and(read)).then(|| {
            let (data, whole) = (&self.frame.data, lane::Projection::Value);
            let history = self.history;
            let nodes = history.and_then(|h| h.read(data, row, &[], whole, &self.histories));
            nodes.unwrap_or_default()
        });
        Call {
            batch: self,
            row,
            nodes,
        }
    }

    fn related(&self, a: usize, b: usize) -> bool {
        self.frame.origin(a) == self.frame.origin(b)
    }

    /// One reply per row, in order.
    async fn run(&self, rows: &[usize], cx: &mut Context<'_>) -> Vec<Reply> {
        let spare = cx.realms.spare(rows.len());
        if spare {
            cx.enter(true);
        }
        if spare || self.script.sharing == Sharing::Nothing {
            return self.apart(rows, cx).await;
        }
        let mut replies = Vec::with_capacity(rows.len());
        while replies.len() < rows.len() {
            if let Some(mut realm) = Shared::take(self, cx).await {
                let shared = realm.run(self, rows, &mut replies).await;
                cx.realms.shared = Some(realm).filter(|realm| realm.loads > 0);
                if let Ok(true) = shared {
                    continue;
                }
            }
            let left = &rows[replies.len()..];
            let request = left.iter().take_while(|&&row| self.related(left[0], row));
            replies.extend(self.apart(&left[..request.count()], cx).await)
        }
        replies
    }

    /// Run each request in a realm of its own. While some wait, others go on.
    async fn apart(&self, rows: &[usize], cx: &mut Context<'_>) -> Vec<Reply> {
        let together = cx.together(self.script.free);
        let requests = rows.chunk_by(|&a, &b| !self.script.old && self.related(a, b));
        let requests = requests.enumerate().map(|(i, rows)| {
            let request = self.frame.origin(rows[0]);
            let extensions = match self.script.old {
                true => cx.fresh(),
                false => cx.extensions(request),
            };
            let created = !extensions.function_runtime.initialized();
            cx.observe(|d| d.runtimes += usize::from(created));
            async move {
                let mut replies = pin!(self.request(rows, extensions));
                let replies = poll_fn(|task| {
                    self.evaluation.enter(request);
                    replies.as_mut().poll(task)
                });
                (i, replies.await)
            }
        });
        let replies = stream::iter(requests).buffer_unordered(together);
        let mut replies: Vec<_> = replies.collect().await;
        replies.sort_unstable_by_key(|(i, _)| *i);
        replies.into_iter().flat_map(|(_, reply)| reply).collect()
    }

    async fn request(&self, rows: &[usize], extensions: NodeHandlerExtensions) -> Vec<Reply> {
        let created = !extensions.function_runtime.initialized();
        let realm = extensions.function_runtime().await;
        let later = rows[0] > 0 && self.related(rows[0] - 1, rows[0]);
        if let Some(realm) = realm.as_ref().ok().filter(|_| created && later) {
            realm.reserve_module(&self.node.model.id)
        }
        let mut replies = Vec::with_capacity(rows.len());
        for &row in rows {
            let start = self.trace.then(Instant::now);
            let answer = match &realm {
                Ok(realm) => self.call(row).alone(realm).await,
                Err(e) => (Err(FunctionError::Caught(e.to_string())), vec![]),
            };
            replies.push(self.reply(answer, start))
        }
        replies
    }
}

impl Call<'_, '_, '_> {
    fn install(&self, ctx: &Ctx) -> rquickjs::Result<()> {
        let config = Object::new(ctx.clone())?;
        config.prop("iteration", self.batch.depth)?;
        config.prop("maxDepth", self.batch.max_depth)?;
        config.prop("trace", self.batch.trace)?;
        ctx.globals().set("config", config)?;
        let nodes = self.nodes.clone().unwrap_or_default();
        let exact = self.batch.script.old;
        let nodes = Func::from(move || Copied::new(nodes.clone().into(), exact));
        ctx.globals().set("__getNodesData", nodes)?;
        Console::init(ctx)
    }

    fn input<'js>(&self, ctx: &Ctx<'js>, names: &[Atom<'js>]) -> rquickjs::Result<Value<'js>> {
        let exact = self.batch.script.old;
        if self.nodes.is_some() {
            return JsValueWithNodes(Copied::new(self.batch.whole.cell(self.row), exact))
                .into_js(ctx);
        }
        let (input, known) = (Object::new(ctx.clone())?, Known::default());
        for (name, (_, feed)) in names.iter().zip(self.batch.fields.iter().flatten()) {
            match feed.cell(self.row) {
                Cell::Missing => {}
                cell => {
                    let known = known.clone();
                    input.set(name.clone(), Copied { cell, exact, known })?
                }
            }
        }
        Ok(input.into_value())
    }

    /// What a handler returned. One in the old format gives it as text with
    /// its log, and says whether the nodes it was given are still in there.
    fn answer(&self, value: Variable) -> FunctionResult<Variable> {
        let Some(text) = value.as_str().filter(|_| self.batch.script.old) else {
            return Ok(value);
        };
        let caught = |e: serde_json::Error| FunctionError::Caught(e.to_string());
        let answer: Variable = serde_json::from_str(text).map_err(caught)?;
        if answer.dot("kept") == Some(Variable::Bool(true)) {
            answer.dot_insert("output.$nodes", self.nodes.clone().unwrap_or_default());
        }
        Ok(answer)
    }

    /// Run in the realm of a request, where a script may do as it likes.
    async fn alone(&self, function: &Function) -> Answer {
        let limits = function.limits().expect("limited realm");
        limits.allow(0);
        limits.start(self.batch.time);
        let install = |ctx: &Ctx| {
            Replay::attach(ctx, &Some(self.batch.evaluation.clone()))?;
            self.install(ctx)
        };
        let run = async {
            within(function, install).await?;
            let script = self.batch.script;
            let (source, code) = (&script.source, script.code.as_deref());
            let name = function.suggest_module_name(&self.batch.node.model.id, source);
            function.register_module(&name, source, code).await?;
            let handler = function.import(limits, &name).await?;
            self.answer(function.invoke(limits, &handler, self).await?)
        };
        let result = limits.within(self.batch.patience, run).await;
        match function.logs().await {
            _ if self.batch.script.old => (result, vec![]),
            Ok(logs) => (result, logs),
            Err(e) => (result.and(Err(e)), vec![]),
        }
    }
}
impl<'js> IntoJs<'js> for &Call<'_, '_, '_> {
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
        self.input(ctx, &self.batch.names(ctx)?)
    }
}

/// What a script gets for a value. A record with several names is one object.
/// Its numbers can be the nearest to what their digits say, as in a program
/// text.
struct Copied<'v, 'js> {
    cell: Cell<'v>,
    exact: bool,
    known: Known<'v, 'js>,
}
type Known<'v, 'js> = Rc<RefCell<ahash::HashMap<lane::Address, (Cell<'v>, Value<'js>)>>>;

impl<'v, 'js> Copied<'v, 'js> {
    fn new(cell: Cell<'v>, exact: bool) -> Self {
        let known = Known::default();
        Self { cell, exact, known }
    }
    fn part(&self, cell: Cell<'v>) -> Self {
        let (exact, known) = (self.exact, self.known.clone());
        Self { cell, exact, known }
    }
    fn know(&self, value: &Value<'js>) {
        if let Some(place) = self.cell.address() {
            let mut known = self.known.borrow_mut();
            known.insert(place, (self.cell.clone(), value.clone()));
        }
    }
}
impl<'js> IntoJs<'js> for Copied<'_, 'js> {
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
        let place = self.cell.address();
        let known = place.and_then(|place| Some(self.known.borrow().get(&place)?.1.clone()));
        if let Some(value) = known {
            return Ok(value);
        }
        match &self.cell {
            Cell::Text(text) => text.into_js(ctx),
            cell if cell.is_record() => {
                let object = Object::new(ctx.clone())?;
                self.know(&object);
                for (key, field) in cell.fields() {
                    object.set(key.as_str(), self.part(field))?
                }
                Ok(object.into_value())
            }
            cell => match cell.list_len() {
                Some(len) => {
                    let array = Array::new(ctx.clone())?;
                    self.know(&array);
                    for i in 0..len {
                        array.set(i, self.part(cell.element(i)))?
                    }
                    Ok(array.into_value())
                }
                None => {
                    let value = cell.materialize();
                    let nearest = |v| serde_json::to_string(v).ok()?.parse::<f64>().ok();
                    match &value {
                        Variable::Number(_) if self.exact => nearest(&value).into_js(ctx),
                        _ => JsValue(value).into_js(ctx),
                    }
                }
            },
        }
    }
}

/// The realm all rows of a run share. Whatever two rows could both reach
/// is frozen, and a row which needs to change it is refused.
struct Shared {
    handlers: HashMap<usize, (Arc<Bytecode>, Handler)>,
    seal: Handler,
    /// How many more modules it can load, none once a row left work behind.
    loads: usize,
    watch: Rc<Watch>,
    function: Function,
}
enum Step {
    Done,
    Refused,
    /// The next row waits for more than the script itself.
    Waits(Kept),
}
/// What the rows of a batch have in common.
struct Reuse<'js> {
    fields: Vec<Atom<'js>>,
    handler: Option<JsFunction<'js>>,
    names: Names<'js>,
}
#[derive(Default)]
struct Watch {
    running: Shelf<bool>,
    refused: Shelf<bool>,
    /// The interrupts for which the count was moved.
    moved: Shelf<usize>,
}

impl Shared {
    const LOADS: usize = 1024;
    const LEFTOVERS: usize = 1024;

    async fn take(batch: &Batch<'_, '_>, cx: &mut Context<'_>) -> Option<Self> {
        if let Some(shared) = cx.realms.shared.take() {
            return Some(shared);
        }
        cx.observe(|d| d.shared += 1);
        Self::create(batch).await.ok()
    }

    async fn create(batch: &Batch<'_, '_>) -> FunctionResult<Self> {
        let listeners: Vec<Box<dyn RuntimeListener>> = vec![Box::new(ConsoleListener)];
        let function = Function::create(FunctionConfig {
            listeners: Some(listeners),
            limited: true,
        })
        .await?;
        function.runtime().set_loader(SEAL, SEAL).await;
        let watch = Rc::<Watch>::default();
        let limits = function.limits().expect("limited realm").clone();
        let seal = |ctx: &Ctx| {
            let (row, nodes) = (0, None);
            Call { batch, row, nodes }.install(ctx)?;
            Replay::attach(ctx, &Some(batch.evaluation.clone()))?;
            let proxy = format!("((Object, Proxy) => {NODES_PROXY})({{ keys: Object.keys, getOwnPropertyDescriptor: Object.getOwnPropertyDescriptor }}, Proxy)");
            NodesProxy::set(ctx, ctx.eval(proxy)?)?;
            let refuse = {
                let watch = watch.clone();
                Func::from(move || watch.refuse())
            };
            let guard = {
                let watch = watch.clone();
                Func::from(move |ctx, error, sites| watch.guard(ctx, error, sites, &limits))
            };
            let seal: Object = Module::import(ctx, "seal")?.finish()?;
            let seal: JsFunction = seal.get("default")?;
            let List((share, judge)): List<(JsFunction, _)> = seal.call((refuse, guard))?;
            let _ = ctx.store_userdata(Judge(judge));
            Ok(Persistent::save(ctx, share))
        };
        let seal = within(&function, seal).await?;
        function.runtime().set_loader(JS_BUNDLE, JS_BUNDLE).await;
        Ok(Self {
            handlers: HashMap::new(),
            seal,
            loads: Self::LOADS,
            watch,
            function,
        })
    }

    /// Run the rows without a reply until one needs a realm of its own.
    /// False if it is the next.
    async fn run(
        &mut self,
        batch: &Batch<'_, '_>,
        rows: &[usize],
        replies: &mut Vec<Reply>,
    ) -> rquickjs::Result<bool> {
        let context = self.function.context().clone();
        let limits = self.function.limits().expect("limited realm").clone();
        let evaluation = batch.evaluation;
        let (mut start, mut dice, mut waited) = (None, None, None);
        loop {
            let run = |ctx: Ctx| {
                let mut reuse = Reuse {
                    fields: batch.names(&ctx)?,
                    handler: None,
                    names: Names::default(),
                };
                while let Some(&row) = rows.get(replies.len()) {
                    let result = match waited.take() {
                        Some(result) => result,
                        None => {
                            start = batch.trace.then(Instant::now);
                            evaluation.enter(batch.frame.origin(row));
                            dice = evaluation.draw(|dice| dice.clone());
                            let call = batch.call(row);
                            limits.allow(limits.held());
                            limits.start(batch.time);
                            self.watch.refused.set(false);
                            match self.call(&ctx, &call, &limits, &mut reuse) {
                                Ok(Ok(value)) => call.answer(value),
                                Ok(Err(promise)) => return Ok(Step::Waits(promise)),
                                Err(e) => Err(e),
                            }
                        }
                    };
                    let logs = (batch.trace && batch.script.console)
                        .then(|| Console::from_context(&ctx).ok())
                        .flatten()
                        .map(|console| console.logs.into_inner());
                    let mut left = Self::LEFTOVERS;
                    let mut spent = result.is_err() && limits.exceeded().is_some();
                    while !spent && ctx.execute_pending_job() {
                        left -= 1;
                        spent = left == 0 || limits.exceeded().is_some()
                    }
                    if spent {
                        self.loads = 0
                    }
                    self.watch.running.set(false);
                    if self.watch.refused.get() {
                        if let Some(dice) = dice.take() {
                            evaluation.draw(|used| *used = dice);
                        }
                        return Ok(Step::Refused);
                    }
                    replies.push(batch.reply((result, logs.unwrap_or_default()), start));
                    if self.loads == 0 || batch.script.console {
                        break;
                    }
                }
                rquickjs::Result::Ok(Step::Done)
            };
            let step = context.with(run).await?;
            if let Step::Waits(promise) = step {
                let work = self.function.wait(&limits, promise);
                waited = Some(limits.within(batch.patience, work).await);
                continue;
            }
            if self.function.runtime().is_job_pending().await {
                self.loads = 0
            }
            match step {
                Step::Refused => return Ok(false),
                _ if self.loads == 0 || replies.len() == rows.len() => return Ok(true),
                _ => {}
            }
        }
    }

    fn call<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        call: &Call,
        limits: &Limits,
        reuse: &mut Reuse<'js>,
    ) -> FunctionResult<Result<Variable, Kept>> {
        let script = call.batch.script;
        if script.console || call.nodes.is_some() {
            call.install(ctx).catch(ctx)?
        }
        let handler = match reuse.handler.take() {
            Some(handler) => handler,
            None => self.handler(ctx, script, limits).catch(ctx)?,
        };
        self.watch.running.set(true);
        let input = call.input(ctx, &reuse.fields).catch(ctx)?;
        let result = Function::call(ctx, limits, &handler, input, &mut reuse.names);
        reuse.handler = Some(handler).filter(|_| script.sharing == Sharing::Module);
        result
    }

    fn handler<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        script: &Script,
        limits: &Limits,
    ) -> rquickjs::Result<JsFunction<'js>> {
        let code = script.code.as_ref().expect("compiled script");
        let key = Arc::as_ptr(code) as usize;
        if let Some((_, handler)) = self.handlers.get(&key) {
            return handler.clone().restore(ctx);
        }
        self.loads = self.loads.saturating_sub(1);
        let seal = self.seal.clone().restore(ctx)?;
        for name in &script.libraries {
            let library: Object = Module::import(ctx, *name)?.finish()?;
            let library: Object = library.get("default")?;
            seal.call::<_, ()>((library.clone(), library))?
        }
        self.watch.running.set(true);
        limits.import_started();
        let (module, ready) = code.load(ctx.clone())?.eval()?;
        if ready.state() == PromiseState::Pending || ctx.execute_pending_job() {
            self.watch.refuse();
        }
        limits.import_settled();
        ready.finish::<()>()?;
        let module = module.namespace()?;
        if script.sharing == Sharing::Module {
            let parts: JsFunction = module.get("$parts")?;
            seal.call::<_, ()>((parts.call::<_, Value>(())?,))?
        }
        let handler: JsFunction = module.get("handler")?;
        if script.sharing == Sharing::Module {
            let kept = (code.clone(), Persistent::save(ctx, handler.clone()));
            self.handlers.insert(key, kept);
        }
        Ok(handler)
    }
}

/// Tells an ordinary error from one which the seal caused.
#[derive(JsLifetime)]
struct Judge<'js>(JsFunction<'js>);

impl Watch {
    fn refuse(&self) -> bool {
        self.refused.set(self.refused.get() || self.running.get());
        self.running.get()
    }

    /// QuickJS drops an interrupt which arrives while it builds a stack, and asks
    /// again after a fixed number of steps. A loop which makes errors could be
    /// at the same place each time, so every time it takes some more steps.
    fn give_way<'js>(&self, ctx: Ctx<'js>, limits: &Limits) -> rquickjs::Result<Value<'js>> {
        let interrupts = limits.interrupts();
        if self.moved.replace(interrupts) != interrupts {
            let step = JsFunction::new(ctx.clone(), || {})?;
            for _ in 0..interrupts {
                step.call::<_, ()>(())?
            }
        }
        Ok(Value::new_null(ctx))
    }

    /// Refuse the row before asking whether an error is an ordinary one, as
    /// the question itself can fail when the stack is full.
    fn guard<'js>(
        &self,
        ctx: Ctx<'js>,
        error: Value<'js>,
        sites: Value<'js>,
        limits: &Limits,
    ) -> rquickjs::Result<Value<'js>> {
        if limits.exceeded().is_some() {
            return self.give_way(ctx, limits);
        }
        let refused = self.refused.replace(self.running.get());
        let judge = ctx.userdata::<Judge>().ok_or(Error::Unknown)?.0.clone();
        let stack: Value = judge.call((error, sites))?;
        if stack.is_string() {
            self.refused.set(refused)
        }
        Ok(stack)
    }
}

impl Frame<'_> {
    /// Run a script on all its rows. They share as much of a realm as the
    /// script allows, one after another, and fail one by one.
    pub(super) async fn javascript(
        &mut self,
        node: &Node,
        script: &Script,
        rows: &[usize],
        depth: u8,
        cx: &mut Context<'_>,
    ) {
        let time = &crate::ZEN_CONFIG.function_timeout_millis;
        let time = Duration::from_millis(time.load(Ordering::Relaxed));
        let feed = |slot: Slot| Feed::new(&self.data, slot);
        let fields = script.fields.as_ref();
        let batch = Batch {
            frame: self,
            node,
            script,
            whole: feed(node.each.map_or(node.arg, |e| e.item)),
            fields: fields.map(|f| f.iter().map(|(name, s)| (&**name, feed(*s))).collect()),
            depth,
            max_depth: cx.options.max_depth,
            trace: cx.options.trace,
            time: if script.old { v1::MAX_DURATION } else { time },
            patience: cx.options.network_timeout,
            evaluation: cx.evaluation,
            history: cx.history.filter(|_| node.needs_history),
            histories: Shelf::default(),
        };
        let replies = batch.run(rows, cx).await;
        cx.observe(|d| d.histories += batch.histories.get());
        let mut out = self.data.buffer();
        let values = out.values();
        for (&row, (result, details)) in rows.iter().zip(replies) {
            values.push(match result {
                Ok(value) => value.into(),
                Err(e) => {
                    self.fail(row, node.error(e));
                    Cell::Missing
                }
            });
            self.notes.extend(row, details.map(Note::Details))
        }
        self.scatter(node.value, rows, out)
    }
}
