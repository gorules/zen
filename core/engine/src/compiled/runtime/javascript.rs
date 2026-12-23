use super::*;
use crate::nodes::function::replay::Replay;
use crate::nodes::function::v2::{
    error::{FunctionError, FunctionResult},
    function::{Function, FunctionConfig, Handler},
    limits::Limits,
    listener::RuntimeListener,
    module::{
        console::{Console, ConsoleListener, Log},
        JS_BUNDLE,
    },
    serde::{JsValue, JsValueWithNodes, NodesProxy, NODES_PROXY},
    FunctionV2Trace,
};
use rquickjs::prelude::{Func, List};
use rquickjs::promise::PromiseState;
use rquickjs::{
    Array, CatchResultExt, Ctx, Error, Function as JsFunction, IntoJs, JsLifetime, Module, Object,
    Persistent, Value,
};
use std::cell::Cell as Shelf;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::time::Duration;
use zen_expression::variable::{ToVariable, VariableMap};
use zen_types::symbol::Symbol;

thread_local! {
    static SHARED: Shelf<Option<Shared>> = const { Shelf::new(None) };
}

/// One row on its way into a handler. Without nodes it holds only the
/// fields which the handler reads.
#[derive(Clone)]
struct Call {
    input: Variable,
    nodes: Option<Variable>,
    depth: u8,
    max_depth: u8,
    trace: bool,
    time: Duration,
}
type Reply = (FunctionResult<Variable>, Vec<Log>);

async fn within<T>(
    function: &Function,
    run: impl for<'js> FnOnce(&Ctx<'js>) -> rquickjs::Result<T>,
) -> FunctionResult<T> {
    let run = |ctx: Ctx| run(&ctx).catch(&ctx).map_err(FunctionError::from);
    function.context().with(run).await
}

impl Call {
    fn install(&self, ctx: &Ctx) -> rquickjs::Result<()> {
        let config = Object::new(ctx.clone())?;
        config.prop("iteration", self.depth)?;
        config.prop("maxDepth", self.max_depth)?;
        config.prop("trace", self.trace)?;
        ctx.globals().set("config", config)?;
        let nodes = self.nodes.clone().unwrap_or_default();
        let nodes = Func::from(move || Copied(nodes.clone()));
        ctx.globals().set("__getNodesData", nodes)?;
        Console::init(ctx)
    }

    /// Run in the realm of a request, where a script may do as it likes.
    async fn alone(
        &self,
        function: &Function,
        id: &str,
        script: &Script,
        cx: &Context<'_>,
    ) -> Reply {
        let limits = function.limits().expect("limited realm");
        limits.allow(0);
        limits.start(self.time);
        let install = |ctx: &Ctx| {
            Replay::attach(ctx, &Some(cx.evaluation.clone()))?;
            self.install(ctx)
        };
        let run = async {
            within(function, install).await?;
            let (source, code) = (&script.source, script.code.as_deref());
            let name = function.suggest_module_name(id, source);
            function.register_module(&name, source, code).await?;
            let handler = function.import(limits, &name).await?;
            function.invoke(limits, &handler, self.clone()).await
        };
        let result = run.await;
        match function.logs().await {
            Ok(logs) => (result, logs),
            Err(e) => (result.and(Err(e)), vec![]),
        }
    }
}
impl<'js> IntoJs<'js> for Call {
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
        match self.nodes {
            Some(_) => JsValueWithNodes(Copied(self.input)).into_js(ctx),
            None => Copied(self.input).into_js(ctx),
        }
    }
}

/// A value of which a script gets an object of its own under each name,
/// however the rows are stored.
struct Copied(Variable);
impl<'js> IntoJs<'js> for Copied {
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
        match self.0 {
            Variable::Array(items) => {
                let array = Array::new(ctx.clone())?;
                for (i, item) in items.borrow().iter().enumerate() {
                    array.set(i, Self(item.clone()))?
                }
                Ok(array.into_value())
            }
            Variable::Object(fields) => {
                let object = Object::new(ctx.clone())?;
                for (key, field) in fields.borrow().iter() {
                    object.set(key.as_str(), Self(field.clone()))?
                }
                Ok(object.into_value())
            }
            scalar => JsValue(scalar).into_js(ctx),
        }
    }
}

/// The realm all rows on a thread share. Whatever two rows could both reach
/// is frozen, and a row which needs to change it is refused.
struct Shared {
    handlers: HashMap<usize, (Arc<Bytecode>, Handler)>,
    seal: Handler,
    /// How many more modules it can load, none once a row left work behind.
    loads: usize,
    watch: Rc<Watch>,
    function: Function,
}
#[derive(Default)]
struct Watch {
    running: Shelf<bool>,
    refused: Shelf<bool>,
}

impl Shared {
    const LOADS: usize = 1024;
    const LEFTOVERS: usize = 1024;

    async fn take(call: &Call, evaluation: &Rc<EvaluationContext>) -> Option<Self> {
        let shared = match SHARED.take() {
            Some(shared) => shared,
            None => Self::create(call).await.ok()?,
        };
        let attach = |ctx: Ctx| Replay::store(&ctx, evaluation);
        shared.function.context().with(attach).await;
        Some(shared)
    }

    async fn create(call: &Call) -> FunctionResult<Self> {
        let listeners: Vec<Box<dyn RuntimeListener>> = vec![Box::new(ConsoleListener)];
        let function = Function::create(FunctionConfig {
            listeners: Some(listeners),
            limited: true,
        })
        .await?;
        function.runtime().set_loader(JS_BUNDLE, JS_BUNDLE).await;
        let watch = Rc::<Watch>::default();
        let seal = |ctx: &Ctx| {
            call.install(ctx)?;
            Replay::install(ctx)?;
            let proxy = format!("((Object, Proxy) => {NODES_PROXY})({{ keys: Object.keys, getOwnPropertyDescriptor: Object.getOwnPropertyDescriptor }}, Proxy)");
            NodesProxy::set(ctx, ctx.eval(proxy)?)?;
            let refuse = {
                let watch = watch.clone();
                Func::from(move || watch.refuse())
            };
            let guard = {
                let watch = watch.clone();
                Func::from(move |ctx, error, sites| watch.guard(ctx, error, sites))
            };
            let seal: JsFunction = ctx.eval(include_str!("../../../js/seal.js"))?;
            let List((share, judge)): List<(JsFunction, _)> = seal.call((refuse, guard))?;
            let _ = ctx.store_userdata(Judge(judge));
            Ok(Persistent::save(ctx, share))
        };
        Ok(Self {
            handlers: HashMap::new(),
            seal: within(&function, seal).await?,
            loads: Self::LOADS,
            watch,
            function,
        })
    }

    /// Run a row, unless it needs a realm of its own.
    async fn call(&mut self, script: &Script, call: &Call) -> Option<Reply> {
        let limits = self.function.limits().expect("limited realm").clone();
        limits.allow(limits.held());
        limits.start(call.time);
        self.watch.refused.set(false);
        let result = self.run(script, call, &limits).await;
        let logs = match call.trace && script.console {
            true => self.function.logs().await.unwrap_or_default(),
            false => vec![],
        };
        let refused = self.watch.refused.get();
        let runtime = self.function.runtime();
        let mut left = Self::LEFTOVERS;
        while left > 0 && limits.exceeded().is_none() && runtime.is_job_pending().await {
            let _ = runtime.execute_pending_job().await;
            left -= 1
        }
        if left == 0 || limits.exceeded().is_some() {
            self.loads = 0
        }
        self.watch.running.set(false);
        (!refused).then_some((result, logs))
    }

    async fn run(
        &mut self,
        script: &Script,
        call: &Call,
        limits: &Limits,
    ) -> FunctionResult<Variable> {
        if script.console || call.nodes.is_some() {
            within(&self.function, |ctx| call.install(ctx)).await?
        }
        let code = script.code.as_ref().expect("compiled script");
        let handler = match self.handlers.get(&(Arc::as_ptr(code) as usize)) {
            Some((_, handler)) => handler.clone(),
            None => self.load(script, code, limits).await?,
        };
        self.watch.running.set(true);
        self.function.invoke(limits, &handler, call.clone()).await
    }

    async fn load(
        &mut self,
        script: &Script,
        code: &Arc<Bytecode>,
        limits: &Limits,
    ) -> FunctionResult<Handler> {
        self.loads = self.loads.saturating_sub(1);
        let load = |ctx: &Ctx| {
            let seal = self.seal.clone().restore(ctx)?;
            for name in &script.libraries {
                let library: Object = Module::import(ctx, *name)?.finish()?;
                let library: JsFunction = library.get("default")?;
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
            Ok(Persistent::save(ctx, handler))
        };
        let handler = within(&self.function, load).await?;
        if script.sharing == Sharing::Module {
            let kept = (code.clone(), handler.clone());
            self.handlers.insert(Arc::as_ptr(code) as usize, kept);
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

    /// Refuse the row before asking whether an error is an ordinary one, as
    /// the question itself can fail when the stack is full.
    fn guard<'js>(
        &self,
        ctx: Ctx<'js>,
        error: Value<'js>,
        sites: Value<'js>,
    ) -> rquickjs::Result<Value<'js>> {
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
        let named = |(name, slot): &(Name, Slot)| (Symbol::from(&**name), *slot);
        let fields = (script.fields.as_ref()).map(|f| f.iter().map(named).collect::<Vec<_>>());
        let mut origin = None;
        let mut apart: Option<NodeHandlerExtensions> = None;
        let mut out = self.data.buffer();
        let dst = out.values();
        for &r in rows {
            let again = origin.replace(self.origin(r)) == Some(self.origin(r));
            apart = apart.filter(|_| again);
            let start = cx.options.trace.then(Instant::now);
            cx.evaluation.enter(self.origin(r));
            let (input, nodes) = self.input(node, fields.as_deref(), r, cx);
            let call = Call {
                input,
                nodes,
                depth,
                max_depth: cx.options.max_depth,
                trace: cx.options.trace,
                time,
            };
            let mut reply = None;
            if script.sharing != Sharing::Nothing && apart.is_none() {
                if let Some(mut realm) = Shared::take(&call, cx.evaluation).await {
                    let dice = cx.evaluation.draw(|dice| dice.clone());
                    reply = realm.call(script, &call).await;
                    if let (None, Some(dice)) = (&reply, dice) {
                        cx.evaluation.draw(|used| *used = dice);
                    }
                    SHARED.set(Some(realm).filter(|realm| realm.loads > 0))
                }
            }
            let (result, mut log) = match reply {
                Some(reply) => reply,
                None => {
                    let known = cx.request.clone().or(apart.take());
                    let extensions = known.unwrap_or_else(|| cx.fresh());
                    let created = !extensions.function_runtime.initialized();
                    cx.observe(|d| d.runtimes += usize::from(created));
                    let reply = match extensions.function_runtime().await {
                        Ok(realm) => {
                            if created && again {
                                realm.reserve_module(&node.model.id)
                            }
                            call.alone(realm, &node.model.id, script, cx).await
                        }
                        Err(e) => (Err(FunctionError::Caught(e.to_string())), vec![]),
                    };
                    apart = Some(extensions);
                    reply
                }
            };
            dst.push(match result {
                Ok(value) => value.into(),
                Err(e) => {
                    log.extend(start.map(|start| Log {
                        lines: vec![serde_json::json!(e.to_string()).to_string()],
                        ms_since_run: start.elapsed().as_millis() as usize,
                    }));
                    self.fail(r, node.error(e));
                    Cell::Missing
                }
            });
            if cx.options.trace && !log.is_empty() {
                let details = FunctionV2Trace { log }.to_variable();
                self.notes.push(r, Note::Details(details))
            }
        }
        self.scatter(node.value, rows, out)
    }

    fn input(
        &self,
        node: &Node,
        fields: Option<&[(Symbol, Slot)]>,
        r: usize,
        cx: &mut Context,
    ) -> (Variable, Option<Variable>) {
        let arg = self.data.at(node.each.map_or(node.arg, |e| e.item), r);
        if let Some(fields) = fields {
            let mut input = VariableMap::with_capacity(fields.len());
            for (name, slot) in fields {
                let cell = self.data.at(*slot, r);
                if !matches!(cell, Cell::Missing) {
                    input.insert(name.clone(), cell.materialize());
                }
            }
            if !input.is_empty() || arg.is_record() {
                return (Variable::from_object(input), None);
            }
        }
        let whole = Default::default();
        let history = cx.history.filter(|_| node.needs_history);
        let nodes =
            history.and_then(|h| h.read(&self.data, r, &[], lane::Projection::Value, &whole));
        cx.observe(|d| d.histories += whole.get());
        (arg.materialize(), Some(nodes.unwrap_or_default()))
    }
}
