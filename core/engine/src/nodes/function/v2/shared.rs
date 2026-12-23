use crate::nodes::function::replay::Replay;
use crate::nodes::function::v2::error::FunctionResult;
use crate::nodes::function::v2::function::{Bytecode, Function, FunctionConfig, HandlerResponse};
use crate::nodes::function::v2::module::console::ConsoleListener;
use crate::nodes::function::v2::serde::{JsValue, JsValueWithNodes, NodesProxy, NODES_PROXY};
use crate::nodes::function::v2::{FunctionV2NodeHandler, FunctionV2Trace};
use crate::nodes::NodeContext;
use rquickjs::loader::{BuiltinLoader, BuiltinResolver};
use rquickjs::prelude::Func;
use rquickjs::promise::PromiseState;
use rquickjs::{
    async_with, CatchResultExt, Ctx, Error, Function as JsFunction, JsLifetime, Object,
};
use std::cell::Cell;
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;
use std::time::Duration;
use zen_types::decision::FunctionContent;

type Context = NodeContext<FunctionContent, FunctionV2Trace>;

thread_local! {
    static REALM: Cell<SharedRealm> = Cell::default();
}

#[derive(Default)]
pub(crate) struct Sharing {
    stateless: Option<u32>,
    doubt: AtomicUsize,
}

impl Sharing {
    const DOUBT: usize = 16;
    const REST: usize = 1024;

    pub fn new(stateless: Option<u32>) -> Self {
        Self {
            stateless,
            ..Default::default()
        }
    }

    pub fn ready(&self) -> bool {
        let realm = REALM.take();
        let due = realm.due();
        REALM.set(realm);
        due && self.doubt.load(Ordering::Relaxed) < Self::DOUBT
    }

    pub async fn attempt(&self, ctx: &Context, code: &Bytecode) -> Option<HandlerResponse> {
        let doubt = self.doubt.load(Ordering::Relaxed);
        if doubt >= Self::DOUBT {
            let rested = doubt >= Self::REST;
            let next = if rested { Self::DOUBT - 1 } else { doubt + 1 };
            self.doubt.store(next, Ordering::Relaxed);
            return None;
        }
        let realm = SharedRealm::take(ctx).await?;
        let response = realm.run(ctx, code, self.stateless).await;
        let next = match response {
            Some(_) => doubt.saturating_sub(1),
            None => doubt + 2,
        };
        self.doubt.store(next, Ordering::Relaxed);
        response
    }
}

#[derive(Default)]
struct SharedRealm {
    function: Option<Function>,
    http: bool,
    pinned: bool,
    used: Cell<usize>,
    watch: Rc<Watch>,
}

#[derive(Default)]
struct Watch {
    running: Cell<bool>,
    refused: Cell<bool>,
}

#[derive(JsLifetime)]
struct Handlers<'js>(JsFunction<'js>);

impl SharedRealm {
    const PATIENCE: usize = 16;
    const MODULES: usize = 1024;
    const BUDGET: Duration = Duration::from_millis(2);

    async fn take(ctx: &Context) -> Option<Self> {
        let http = ctx.extensions.http_handler.is_some();
        let pinned = Replay::pinned(&ctx.extensions.evaluation);
        let mut realm = REALM.take();
        if realm.used.get() >= Self::MODULES || (realm.http, realm.pinned) != (http, pinned) {
            realm = Self {
                http,
                pinned,
                ..Default::default()
            };
        }
        if !realm.due() {
            REALM.set(realm);
            return None;
        }
        if realm.function.is_none() {
            realm.function = Some(realm.seal(ctx).await.ok()?);
        }
        Some(realm)
    }

    fn due(&self) -> bool {
        if self.function.is_none() {
            self.used.set(self.used.get() + 1);
        }
        self.function.is_some() || self.used.get() >= Self::PATIENCE
    }

    async fn seal(&self, ctx: &Context) -> FunctionResult<Function> {
        let function = Function::create(FunctionConfig {
            listeners: Some(vec![Box::new(ConsoleListener)]),
            limited: true,
        })
        .await?;
        function
            .runtime()
            .set_loader(BuiltinResolver::default(), BuiltinLoader::default())
            .await;
        let (http, watch) = (self.http, self.watch.clone());
        async_with!(function.context() => |ctx| {
            if http {
                ctx.globals().set("__executeHttp", true)?;
            }
            ctx.globals().set("__evaluate", true)
        })
        .await?;
        FunctionV2NodeHandler.attach_globals(&function, ctx).await?;
        let sealed: FunctionResult = async_with!(function.context() => |ctx| {
            let refuse = Func::from(move || {
                watch.refused.set(watch.running.get());
                watch.running.get()
            });
            let nodes = format!("((Object, Proxy) => {NODES_PROXY})({{ keys: Object.keys, getOwnPropertyDescriptor: Object.getOwnPropertyDescriptor }}, Proxy)");
            NodesProxy::set(&ctx, ctx.eval(nodes).catch(&ctx)?)?;
            let seal: JsFunction = ctx.eval(include_str!("../../../../js/seal.js")).catch(&ctx)?;
            let _ = ctx.store_userdata(Handlers(seal.call((refuse,)).catch(&ctx)?));
            Ok(())
        })
        .await;
        sealed.map(|_| function)
    }

    async fn run(
        self,
        ctx: &Context,
        code: &Bytecode,
        stateless: Option<u32>,
    ) -> Option<HandlerResponse> {
        let function = self.function.as_ref()?;
        let limits = function.limits()?;
        limits.start(Self::BUDGET.min(Duration::from_millis(ctx.config.function_timeout_millis)));
        FunctionV2NodeHandler
            .attach_globals(function, ctx)
            .await
            .ok()?;
        let this = &self;
        let response: Poll<FunctionResult<_>> = {
            let mut call = pin!(async {
                function.reset().await?;
                this.watch.running.set(true);
                let data = JsValueWithNodes(JsValue(ctx.input.clone()));
                function
                    .invoke(limits, data, |js| this.handler(js, code, stateless))
                    .await
            });
            poll_fn(|cx| Poll::Ready(call.as_mut().poll(cx))).await
        };
        let Poll::Ready(response) = response else {
            return None;
        };
        self.watch.running.set(false);
        let refused = self.watch.refused.take() || limits.exceeded().is_some();
        if function.runtime().is_job_pending().await {
            return None;
        }
        REALM.set(self);
        response.ok().filter(|_| !refused)
    }

    fn handler<'js>(
        &self,
        js: &Ctx<'js>,
        code: &Bytecode,
        stateless: Option<u32>,
    ) -> rquickjs::Result<JsFunction<'js>> {
        let handlers = js.userdata::<Handlers>().ok_or(Error::Unknown)?.0.clone();
        if let Some(id) = stateless {
            if let Some(handler) = handlers.call((id,))? {
                return Ok(handler);
            }
        }
        self.used.set(self.used.get() + 1);
        let module = code.load(js.clone())?;
        let freeze: JsFunction = js.globals().get::<_, Object>("Object")?.get("freeze")?;
        freeze.call::<_, ()>((module.meta()?,))?;
        let function = self.function.as_ref();
        let limits = function.and_then(Function::limits).ok_or(Error::Unknown)?;
        limits.import_started();
        let (module, ready) = module.eval()?;
        if ready.state() != PromiseState::Resolved || js.execute_pending_job() {
            return Err(Error::WouldBlock);
        }
        limits.import_settled();
        let handler = module.namespace()?.get("handler")?;
        match stateless {
            Some(id) => handlers.call((id, handler)),
            None => Ok(handler),
        }
    }
}
