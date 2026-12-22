use super::*;
use crate::nodes::function::v2::serde::JsValue;
use rquickjs::{
    prelude::Func, Array, CatchResultExt, Context as JsContext, Function, Object, Promise, Runtime,
};
use std::cell::Cell as Local;
use std::rc::Rc;
use std::time::Duration;

// Only admitted, closed handlers ever enter this realm. The references
// live in the realm itself, never past the lifetime of its runtime.
pub(super) struct Realm {
    ctx: JsContext,
    _rt: Runtime,
    deadline: Rc<Local<Option<Instant>>>,
}
const WRAPPER: &str = r#"(async (fn, inputs, timer) => {
    const results = [];
    for (let i = 0; i < inputs.length; ++i) {
        timer(true);
        try { results.push([true, await fn(inputs[i], 5)]); }
        catch (e) { results.push([false, String(e)]); }
        finally { timer(false); }
    }
    return results;
})"#;

impl Realm {
    fn new() -> rquickjs::Result<Self> {
        let rt = Runtime::new()?;
        let deadline = Rc::new(Local::new(None::<Instant>));
        let clock = deadline.clone();
        rt.set_interrupt_handler(Some(Box::new(move || {
            clock.get().is_some_and(|d| Instant::now() > d)
        })));
        let ctx = JsContext::full(&rt)?;
        ctx.with(|ctx| {
            let wrapper: Function = ctx.eval(WRAPPER)?;
            ctx.globals().set("batch", wrapper)
        })?;
        Ok(Self {
            ctx,
            _rt: rt,
            deadline,
        })
    }
    fn run(
        &self,
        handler: &compiler::Handler,
        code: &Bytecode,
        inputs: &[Variable],
        count: usize,
        timeout: Duration,
        metrics: &mut Option<&mut Diagnostics>,
    ) -> Result<Vec<Result<Variable, String>>, String> {
        self.ctx.with(|ctx| {
            let mut execute = || -> rquickjs::Result<_> {
                let global = ctx.globals();
                let key = handler.name.as_str();
                if !global.contains_key(key)? {
                    let (module, ready) = code.load(ctx.clone())?.eval()?;
                    ready.finish::<()>()?;
                    let f: Function = module.namespace()?.get("handler")?;
                    global.set(key, f)?;
                    if let Some(d) = metrics {
                        d.modules += 1;
                        d.bytecode_loads += 1;
                    }
                }
                let f: Function = global.get(key)?;
                let wrapper: Function = global.get("batch")?;
                let args = Array::new(ctx.clone())?;
                for i in 0..count {
                    let arg = Object::new(ctx.clone())?;
                    for (j, field) in handler.fields.iter().enumerate() {
                        arg.set(
                            field.as_ref(),
                            JsValue(inputs[i * handler.fields.len() + j].clone()),
                        )?;
                    }
                    args.set(i, arg)?;
                }
                let deadline = self.deadline.clone();
                let timer = Func::from(move |running: bool| {
                    deadline.set(running.then(|| {
                        Instant::now()
                            .checked_add(timeout)
                            .unwrap_or_else(Instant::now)
                    }))
                });
                if let Some(d) = metrics {
                    d.handlers += count;
                    d.wrappers += 1;
                    d.hosts += count
                }
                let promise: Promise = wrapper.call((f, args, timer))?;
                let results: Array = promise.finish()?;
                let mut output = Vec::with_capacity(count);
                for i in 0..count {
                    let item: Array = results.get(i)?;
                    let value = if item.get::<bool>(0)? {
                        item.get::<JsValue>(1)
                            .catch(&ctx)
                            .map(|v| v.0)
                            .map_err(|e| e.to_string())
                    } else {
                        Err(item.get::<String>(1)?)
                    };
                    output.push(value)
                }
                Ok(output)
            };
            let result = execute().catch(&ctx).map_err(|e| e.to_string());
            self.deadline.set(None);
            result
        })
    }
}

impl Frame<'_> {
    pub(super) fn javascript(
        &mut self,
        node: &Node,
        rows: &[usize],
        mut obs: Option<&mut [Observation]>,
        cx: &mut Context,
    ) -> Option<Vec<usize>> {
        let handler = node.script.as_ref()?;
        let code = node.bytecode.as_deref()?;
        let timeout = crate::ZEN_CONFIG
            .function_timeout_millis
            .load(std::sync::atomic::Ordering::Relaxed);
        if timeout < 100 {
            return None;
        }
        let mut inputs = Vec::with_capacity(rows.len() * handler.inputs.len());
        let mut regular = std::borrow::Cow::Borrowed(rows);
        let mut exceptions = Vec::new();
        // Only scalar data can be projected. Objects need the general
        // converter and its identity map. No handler has run at this point.
        'row: for (i, &r) in rows.iter().enumerate() {
            let mark = inputs.len();
            for &slot in &handler.inputs {
                let cell = self.data.at(slot, r);
                if !matches!(
                    &cell,
                    Cell::Number(_)
                        | Cell::Bool(_)
                        | Cell::Null
                        | Cell::Text(_)
                        | Cell::String(_)
                        | Cell::Owned(Variable::String(_))
                ) {
                    if exceptions.is_empty() {
                        regular = std::borrow::Cow::Owned(rows[..i].to_vec())
                    }
                    exceptions.push(r);
                    inputs.truncate(mark);
                    continue 'row;
                }
                inputs.push(cell.materialize())
            }
            if !exceptions.is_empty() {
                regular.to_mut().push(r)
            }
        }
        let rows = regular.as_ref();
        if rows.is_empty() {
            return Some(exceptions);
        }
        let results = (|| {
            if cx.realm.is_none() {
                *cx.realm = Some(Realm::new().map_err(|e| e.to_string())?);
                if let Some(d) = &mut cx.metrics {
                    d.runtimes += 1;
                    d.contexts += 1
                }
            }
            cx.realm.as_ref().expect("initialized realm").run(
                handler,
                code,
                &inputs,
                rows.len(),
                Duration::from_millis(timeout),
                &mut cx.metrics,
            )
        })();
        let mut out = self.data.buffer();
        let dst = out.values();
        match results {
            Ok(batch) => {
                for (&r, v) in rows.iter().zip(batch) {
                    match v {
                        Ok(value) => dst.push(value.into()),
                        Err(err) => {
                            if let Some(events) = obs.as_deref_mut() {
                                events[r].details=Some(serde_json::json!({"log":[{"lines":[serde_json::json!(&err).to_string()],"msSinceRun":0}]}).into());
                            }
                            self.fail(r, node.error(err));
                            dst.push(Cell::Missing)
                        }
                    }
                }
            }
            Err(e) => {
                *cx.realm = None;
                for &r in rows {
                    self.fail(r, node.error(e.clone()));
                    dst.push(Cell::Missing)
                }
            }
        }
        self.scatter(node.value, rows, out, cx);
        Some(exceptions)
    }
}
