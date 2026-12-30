use crate::nodes::function::sleep::sleep;
use crate::nodes::function::v2::error::{FunctionError, FunctionResult};
use crate::nodes::function::v2::quickjs::{Heap, Usage};
use crate::ZEN_CONFIG;
use rquickjs::promise::PromiseState;
use rquickjs::runtime::InterruptHandler;
use rquickjs::{Array, Context, Ctx, Exception, FromJs, JsLifetime, Promise, Runtime};
use std::cell::Cell;
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::task::Poll;
use std::time::{Duration, Instant};

pub(crate) struct Limits {
    time: Cell<Duration>,
    running: Cell<Option<Instant>>,
    heap: Rc<Usage>,
    imports: Cell<usize>,
    converted: Cell<usize>,
    exceeded: Cell<Option<&'static str>>,
    interrupts: Cell<usize>,
}

#[derive(JsLifetime)]
struct Attached(Rc<Limits>);

thread_local! {
    static DEPTH: Cell<usize> = const { Cell::new(0) };
}

struct Level;

impl Level {
    const MAX: usize = match cfg!(target_family = "wasm") {
        true => 128,
        false => 10_000,
    };

    fn enter() -> Option<Self> {
        let depth = DEPTH.get();
        (depth < Self::MAX).then(|| {
            DEPTH.set(depth + 1);
            Self
        })
    }
}

impl Drop for Level {
    fn drop(&mut self) {
        DEPTH.set(DEPTH.get() - 1);
    }
}

impl Limits {
    const CONTAINER: usize = 64;

    pub fn new() -> Rc<Self> {
        let limits = Rc::new(Self {
            time: Cell::default(),
            running: Cell::default(),
            heap: Rc::default(),
            imports: Cell::default(),
            converted: Cell::default(),
            exceeded: Cell::default(),
            interrupts: Cell::default(),
        });
        limits.allow(0);
        limits
    }

    /// Let the heap grow by the configured limit beyond what it holds.
    pub fn allow(&self, held: usize) {
        let memory = ZEN_CONFIG.function_memory_bytes.load(Ordering::Relaxed);
        self.heap.limit.set(memory.saturating_add(held))
    }

    pub fn held(&self) -> usize {
        self.heap.bytes.get()
    }

    pub fn runtime(self: &Rc<Self>) -> rquickjs::Result<Runtime> {
        let runtime = Runtime::new_with_alloc(self.heap())?;
        runtime.set_interrupt_handler(Some(self.interrupt()));
        Context::base(&runtime)?.with(|ctx| self.attach(&ctx));
        Ok(runtime)
    }

    pub fn heap(&self) -> Heap {
        Heap::new(self.heap.clone())
    }

    pub fn import_started(&self) {
        self.imports.set(self.imports.get() + 1);
    }

    pub fn import_settled(&self) {
        self.imports.set(self.imports.get() - 1);
    }

    pub fn close(&self) {
        self.heap.keep_freed.set(self.imports.get() > 0);
    }

    pub fn interrupt(self: &Rc<Self>) -> InterruptHandler {
        let limits = self.clone();
        Box::new(move || {
            let stop = limits.exceeded().is_some();
            limits
                .interrupts
                .set(limits.interrupts.get() + usize::from(stop));
            stop
        })
    }

    /// How many times a script was told to stop.
    pub fn interrupts(&self) -> usize {
        self.interrupts.get()
    }

    pub fn attach(self: &Rc<Self>, ctx: &Ctx) {
        let _ = ctx.store_userdata(Attached(self.clone()));
    }

    pub fn start(&self, time: Duration) {
        self.time.set(time);
        self.converted.set(0);
        self.exceeded.set(None);
        self.interrupts.set(0);
        self.resume();
    }

    pub fn pause(&self) {
        let spent = self.running.take().map(|since| since.elapsed());
        let left = self.time.get().saturating_sub(spent.unwrap_or_default());
        self.time.set(left);
    }

    pub fn resume(&self) {
        self.running.set(Some(Instant::now()));
    }

    pub fn exceeded(&self) -> Option<&'static str> {
        let since = self.running.get();
        if since.is_some_and(|since| since.elapsed() > self.time.get()) {
            self.exceeded.set(Some("interrupted: time limit exceeded"));
        }
        self.spend(0)
    }

    fn spend(&self, size: usize) -> Option<&'static str> {
        let converted = self.converted.get().saturating_add(size);
        self.converted.set(converted);
        if self.heap.bytes.get().saturating_add(converted) > self.heap.limit.get() {
            let reason = "interrupted: memory limit exceeded";
            self.exceeded.set(self.exceeded.get().or(Some(reason)));
        }
        self.exceeded.get()
    }

    pub fn check(&self) -> FunctionResult {
        let caught = |reason: &str| Err(FunctionError::Caught(reason.into()));
        self.exceeded().map_or(Ok(()), caught)
    }

    /// Give up on work which is not done so long after it first had to wait.
    pub async fn within<T>(
        &self,
        time: Duration,
        work: impl Future<Output = FunctionResult<T>>,
    ) -> FunctionResult<T> {
        let (mut work, mut timer) = (pin!(work), None);
        poll_fn(|task| {
            if let Poll::Ready(result) = work.as_mut().poll(task) {
                return Poll::Ready(result);
            }
            let timer = timer.get_or_insert_with(|| Box::pin(sleep(time)));
            timer.as_mut().poll(task).map(|()| {
                let reason = "interrupted: waited too long";
                self.exceeded.set(Some(reason));
                Err(FunctionError::Caught(reason.into()))
            })
        })
        .await
    }

    fn attached(ctx: &Ctx) -> Option<Rc<Self>> {
        ctx.userdata::<Attached>().map(|limits| limits.0.clone())
    }

    fn refuse(ctx: &Ctx, reason: Option<&str>) -> rquickjs::Result<()> {
        reason.map_or(Ok(()), |reason| Err(Exception::throw_message(ctx, reason)))
    }

    pub fn charge(ctx: &Ctx, size: usize) -> rquickjs::Result<()> {
        Self::refuse(ctx, Self::attached(ctx).and_then(|l| l.spend(size)))
    }

    pub fn charge_array(ctx: &Ctx, array: &Array, size: usize) -> rquickjs::Result<()> {
        let length: f64 = array.as_object().get("length")?;
        Self::charge(ctx, (length as usize).saturating_mul(size))
    }

    pub fn finish<'js, T: FromJs<'js>>(
        ctx: &Ctx<'js>,
        promise: &Promise<'js>,
    ) -> rquickjs::Result<T> {
        while promise.state() == PromiseState::Pending && ctx.execute_pending_job() {
            Self::refuse(ctx, Self::attached(ctx).and_then(|l| l.exceeded()))?;
        }
        promise.result().unwrap_or(Err(rquickjs::Error::WouldBlock))
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub fn nested<T>(
        ctx: &Ctx,
        convert: impl FnOnce() -> rquickjs::Result<T>,
    ) -> rquickjs::Result<T> {
        let Some(_level) = Level::enter() else {
            let message = "value is nested too deeply or contains itself";
            return Err(Exception::throw_message(ctx, message));
        };
        Self::charge(ctx, Self::CONTAINER)?;
        convert()
    }
}
