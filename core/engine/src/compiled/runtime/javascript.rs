use super::*;
use crate::nodes::function::v2::{module::console::Log, serde::JsValue, FunctionV2Trace};
use rquickjs::{
    prelude::Func, Array, CatchResultExt, Context as JsContext, Function, Object, Promise, Runtime,
};
use std::cell::Cell as Local;
use std::rc::Rc;
use std::time::Duration;
use zen_expression::variable::ToVariable;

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
    ) -> Option<Vec<Result<Variable, String>>> {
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
                        d.bytecode_loads += 1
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
                    d.wrappers += 1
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
            let result = execute().ok();
            self.deadline.set(None);
            result
        })
    }
}

impl Frame<'_> {
    const FEW: usize = 32;

    fn scalar(cell: &Cell) -> bool {
        matches!(
            cell,
            Cell::Number(_)
                | Cell::Bool(_)
                | Cell::Null
                | Cell::Text(_)
                | Cell::String(_)
                | Cell::Owned(Variable::String(_))
        )
    }
    pub(super) fn javascript(
        &mut self,
        node: &Node,
        script: &Script,
        rows: &[usize],
        mut obs: Option<&mut [Observation]>,
        cx: &mut Context,
    ) -> Option<Vec<usize>> {
        let handler = script.handler.as_ref()?;
        let code = script.bytecode.as_deref()?;
        let timeout = crate::ZEN_CONFIG
            .function_timeout_millis
            .load(std::sync::atomic::Ordering::Relaxed);
        if timeout < 100 {
            return None;
        }
        let few = cx.realm.is_none() && cx.request.is_none() && rows.len() <= Self::FEW;
        if few && script.sharing.ready() {
            return None;
        }
        let mut inputs = Vec::with_capacity(rows.len() * handler.inputs.len());
        let mut scalar = Vec::with_capacity(rows.len());
        let mut exceptions = Vec::new();
        // Only scalar data can be projected. Objects need the general
        // converter and its identity map. No handler has run at this point.
        for &r in rows {
            let mark = inputs.len();
            let cells = handler.inputs.iter().map(|&slot| self.data.at(slot, r));
            inputs.extend(cells.take_while(Self::scalar).map(|c| c.materialize()));
            if inputs.len() == mark + handler.inputs.len() {
                scalar.push(r)
            } else {
                inputs.truncate(mark);
                exceptions.push(r)
            }
        }
        let rows = scalar.as_slice();
        if rows.is_empty() {
            return Some(exceptions);
        }
        if cx.realm.is_none() {
            *cx.realm = Some(Realm::new().ok()?);
            cx.observe(|d| d.runtimes += 1);
        }
        let results = cx.realm.as_ref()?.run(
            handler,
            code,
            &inputs,
            rows.len(),
            Duration::from_millis(timeout),
            &mut cx.metrics,
        );
        let Some(results) = results else {
            *cx.realm = None;
            return None;
        };
        let mut out = self.data.buffer();
        let dst = out.values();
        for (&r, result) in rows.iter().zip(results) {
            let err = match result {
                Ok(value) => {
                    dst.push(value.into());
                    continue;
                }
                Err(err) => err,
            };
            if let Some(events) = obs.as_deref_mut() {
                let log = Log {
                    lines: vec![serde_json::json!(&err).to_string()],
                    ms_since_run: 0,
                };
                events[r].details = Some(FunctionV2Trace { log: vec![log] }.to_variable());
            }
            self.fail(r, node.error(err));
            dst.push(Cell::Missing)
        }
        self.scatter(node.value, rows, out);
        Some(exceptions)
    }
}
