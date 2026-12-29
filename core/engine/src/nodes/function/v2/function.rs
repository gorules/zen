use std::fmt::{Debug, Formatter};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use crate::nodes::function::v2::error::{FunctionError, FunctionResult, ResultExt};
use crate::nodes::function::v2::limits::Limits;
use crate::nodes::function::v2::listener::{RuntimeEvent, RuntimeListener};
use crate::nodes::function::v2::module::console::{Console, Log};
use crate::nodes::function::v2::module::ModuleLoader;
use crate::nodes::function::v2::quickjs::Bytecode;
use crate::nodes::function::v2::serde::{JsValue, JsValueWithNodes, Names};
use rquickjs::prelude::This;
use rquickjs::promise::{MaybePromise, PromiseState};
use rquickjs::{
    async_with, AsyncContext, AsyncRuntime, CatchResultExt, Ctx, IntoJs, Module, Object,
    Persistent, Promise, Value,
};
use serde::{Deserialize, Serialize};
use std::future::poll_fn;
use std::rc::Rc;
use std::task::Poll;
use zen_expression::variable::{ToVariable, Variable};

pub struct FunctionConfig {
    pub(crate) listeners: Option<Vec<Box<dyn RuntimeListener>>>,
    pub(crate) limited: bool,
}

pub struct Function {
    rt: Arc<AsyncRuntime>,
    ctx: AsyncContext,
    listeners: Vec<Box<dyn RuntimeListener>>,
    module_loader: ModuleLoader,
    limits: Option<Rc<Limits>>,
}

pub(crate) type Kept = Persistent<Value<'static>>;
pub(crate) type Handler = Persistent<rquickjs::Function<'static>>;

impl Debug for Function {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "Function")
    }
}

impl Drop for Function {
    fn drop(&mut self) {
        self.limits.iter().for_each(|limits| limits.close());
    }
}

impl Function {
    pub async fn create<'js>(config: FunctionConfig) -> FunctionResult<Self> {
        let module_loader = ModuleLoader::new();
        let limits = config.limited.then(Limits::new);
        let rt = Arc::new(match &limits {
            Some(limits) => AsyncRuntime::new_with_alloc(limits.heap())?,
            None => AsyncRuntime::new()?,
        });

        rt.set_loader(module_loader.clone(), module_loader.clone())
            .await;

        let ctx = AsyncContext::full(&rt).await?;
        if let Some(limits) = &limits {
            rt.set_interrupt_handler(Some(limits.interrupt())).await;
            ctx.with(|ctx| limits.attach(&ctx)).await;
        }
        let this = Self {
            rt,
            ctx,
            module_loader,
            limits,
            listeners: config.listeners.unwrap_or_default(),
        };

        this.dispatch_event(RuntimeEvent::Startup).await?;
        Ok(this)
    }

    async fn dispatch_event_inner(&self, ctx: &Ctx<'_>, event: RuntimeEvent) -> FunctionResult {
        for listener in &self.listeners {
            if let Err(err) = listener.on_event(ctx.clone(), event.clone()).await {
                return Err(err.into());
            };
        }

        Ok(())
    }

    async fn dispatch_event(&self, event: RuntimeEvent) -> FunctionResult {
        async_with!(&self.ctx => |ctx| {
            self.dispatch_event_inner(&ctx, event).await
        })
        .await
    }

    pub fn context(&self) -> &AsyncContext {
        &self.ctx
    }

    pub fn runtime(&self) -> &AsyncRuntime {
        &self.rt
    }

    pub(crate) fn limits(&self) -> Option<&Rc<Limits>> {
        self.limits.as_ref()
    }

    pub fn suggest_module_name<'a>(&self, name: &str, source: &str) -> String {
        let declarative_name = format!("node:{name}");

        if self.module_loader.has_module(&declarative_name) {
            let content_hash = create_content_hash(source);
            format!("node:{name}.{content_hash:x}")
        } else {
            declarative_name
        }
    }

    /// Leave the plain name of a node to an earlier item of its request.
    pub(crate) fn reserve_module(&self, name: &str) {
        self.module_loader.add_module(format!("node:{name}"))
    }

    pub(crate) async fn register_module(
        &self,
        name: &str,
        source: &str,
        code: Option<&Bytecode>,
    ) -> FunctionResult {
        // The bytecode embeds its original module name. QuickJS may assign
        // a different one for later registrations in the same request.
        let code = code.filter(|m| m.name() == name);
        let maybe_error: Option<FunctionError> = async_with!(&self.ctx => |ctx| {
            let module=match code {
                Some(bytes)=>bytes.load(ctx.clone()),
                None=>Module::declare(ctx.clone(),name.as_bytes(),source.as_bytes())
            };
            if let Err(err) = module.catch(&ctx) {
                return Some(err.into())
            }

            return None;
        })
        .await;
        if let Some(err) = maybe_error {
            return Err(err);
        }

        self.module_loader.add_module(name.to_string());
        Ok(())
    }

    async fn reset(&self) -> FunctionResult {
        self.dispatch_event(RuntimeEvent::SoftReset).await
    }

    async fn settle(&self, limits: &Limits, value: &Kept) -> FunctionResult {
        let step = |ctx: Ctx| {
            let promise = MaybePromise::from_value(value.clone().restore(&ctx)?);
            if promise.state() == PromiseState::Pending {
                while limits.exceeded().is_none() && ctx.execute_pending_job() {}
            }
            rquickjs::Result::Ok(promise.state() != PromiseState::Pending)
        };
        loop {
            let settled = self.ctx.with(step).await?;
            limits.check()?;
            if settled {
                return Ok(());
            }
            if let Ok(true) = self.rt.execute_pending_job().await {
                continue;
            }
            if !self.rt.is_job_pending().await {
                return Err(FunctionError::Caught("promise never settles".into()));
            }
            limits.pause();
            let mut woken = false;
            poll_fn(|_| match std::mem::replace(&mut woken, true) {
                true => Poll::Ready(()),
                false => Poll::Pending,
            })
            .await;
            limits.resume();
        }
    }

    pub(crate) async fn import(&self, limits: &Limits, name: &str) -> FunctionResult<Handler> {
        self.reset().await?;
        let import = |ctx: Ctx| -> FunctionResult<Kept> {
            let module = Module::import(&ctx, name).catch(&ctx)?;
            Ok(Persistent::save(&ctx, module.into_value()))
        };
        limits.import_started();
        let module = self.ctx.with(import).await?;
        self.settle(limits, &module).await?;
        limits.import_settled();
        let export = |ctx: Ctx| -> FunctionResult<Handler> {
            let module = MaybePromise::from_value(module.restore(&ctx)?);
            let module: Object = module.finish().catch(&ctx)?;
            let handler: rquickjs::Function = module.get("handler").catch(&ctx)?;
            Ok(Persistent::save(&ctx, handler))
        };
        self.ctx.with(export).await
    }

    pub(crate) async fn invoke(
        &self,
        limits: &Limits,
        handler: &Handler,
        data: impl for<'js> IntoJs<'js>,
    ) -> FunctionResult<Variable> {
        let call = |ctx: Ctx| {
            let handler = handler.clone().restore(&ctx)?;
            Self::call(&ctx, limits, &handler, data, &mut Names::default())
        };
        match self.ctx.with(call).await? {
            Ok(value) => Ok(value),
            Err(promise) => self.wait(limits, promise).await,
        }
    }

    /// Call a handler. Gives its promise if that needs more than the jobs
    /// which are ready. All of them run, as they can still change the result.
    pub(crate) fn call<'js>(
        ctx: &Ctx<'js>,
        limits: &Limits,
        handler: &rquickjs::Function<'js>,
        data: impl IntoJs<'js>,
        names: &mut Names<'js>,
    ) -> FunctionResult<Result<Variable, Kept>> {
        let value: Value = handler.call((data, 5)).catch(ctx)?;
        let pending = |p: &Promise| p.state() == PromiseState::Pending;
        if let Some(promise) = value.as_promise().filter(|p| pending(p)) {
            let settled = rquickjs::Function::new(ctx.clone(), || {}).catch(ctx)?;
            let then = promise.then().catch(ctx)?;
            then.call::<_, ()>((This(promise.clone()), settled.clone(), settled))
                .catch(ctx)?;
            while limits.exceeded().is_none() && ctx.execute_pending_job() {}
            if pending(promise) {
                limits.check()?;
                return Ok(Err(Persistent::save(ctx, value)));
            }
        }
        limits.check()?;
        let value = match value.as_promise() {
            Some(promise) => promise.finish().catch(ctx)?,
            None => value,
        };
        Ok(Ok(names.read(ctx, value).catch(ctx)?))
    }

    pub(crate) async fn wait(&self, limits: &Limits, promise: Kept) -> FunctionResult<Variable> {
        self.settle(limits, &promise).await?;
        let finish = |ctx: Ctx| -> FunctionResult<Variable> {
            let value = MaybePromise::from_value(promise.restore(&ctx)?);
            let value: JsValue = value.finish().catch(&ctx)?;
            Ok(value.0)
        };
        self.ctx.with(finish).await
    }

    pub(crate) async fn logs(&self) -> FunctionResult<Vec<Log>> {
        let logs = |ctx: Ctx| -> FunctionResult<Vec<Log>> {
            let console = Console::from_context(&ctx).or_throw(&ctx)?;
            Ok(console.logs.into_inner())
        };
        self.ctx.with(logs).await
    }

    pub(crate) async fn call_handler(
        &self,
        name: &str,
        data: JsValueWithNodes,
    ) -> FunctionResult<HandlerResponse> {
        if let Some(limits) = &self.limits {
            let handler = self.import(limits, name).await?;
            let data = self.invoke(limits, &handler, data).await?;
            let logs = self.logs().await?;
            return Ok(HandlerResponse { data, logs });
        }

        let k: FunctionResult<HandlerResponse> = async_with!(&self.ctx => |ctx| {
            self.dispatch_event_inner(&ctx, RuntimeEvent::SoftReset).await?;

            let m: Object = Module::import(&ctx, name).catch(&ctx)?.into_future().await.catch(&ctx)?;
            let handler: rquickjs::Function = m.get("handler").catch(&ctx)?;
            let handler_promise: MaybePromise = handler.call((data, 5)).catch(&ctx)?;
            let handler_result = handler_promise.into_future::<JsValue>().await.catch(&ctx)?;

            let console = Console::from_context(&ctx).or_throw(&ctx)?;
            let logs = console.logs.into_inner();

            Ok(HandlerResponse {
                data: handler_result.0,
                logs,
            })
        })
        .await;

        Ok(k?)
    }

    pub(crate) async fn extract_logs(&self) -> Vec<Log> {
        let logs: Option<Vec<Log>> = async_with!(&self.ctx => |ctx| {
            let console = Console::from_context(&ctx).ok()?;
            Some(console.logs.into_inner())
        })
        .await;

        logs.unwrap_or_default()
    }
}

#[derive(Serialize, Deserialize, ToVariable)]
pub struct HandlerResponse {
    pub logs: Vec<Log>,
    pub data: Variable,
}

fn create_content_hash(content: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    content.hash(&mut hasher);
    hasher.finish()
}
