use super::{Host, Item};
use crate::{
    compiled::runtime::Graph,
    model::FunctionNodeContent,
    nodes::{
        function::{
            v1::runtime::create_runtime,
            v2::serde::{JsValue, JsValueWithNodes},
        },
        NodeContextBase,
    },
    EvaluationOptions,
};
use chrono::Offset;
use rquickjs::{
    async_with,
    prelude::{Async, Func, Opt},
    CatchResultExt, Context, Ctx, FromJs, Function, Module, Object,
};
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use zen_expression::{
    context::{EvaluationContext, Site},
    Variable,
};

pub(super) struct JavaScript;
impl JavaScript {
    // chrono-tz's transition database has a finite horizon. Beyond it,
    // select a recent year with the same weekdays and leap-year pattern.
    fn offset(ms: f64, zone: chrono_tz::Tz) -> i32 {
        use chrono::{DateTime, Datelike, NaiveDate, Utc};
        let stamp = (ms as i64).max(-62167219200000);
        let Some(mut dt) = DateTime::<Utc>::from_timestamp_millis(stamp) else {
            return Self::offset(ms - 12622780800000., zone);
        };
        if dt.year() >= 2100 {
            let jan = dt.date_naive().with_ordinal(1).unwrap();
            if let Some(year) = (2010..=2037).find(|&y| {
                let start = NaiveDate::from_ymd_opt(y, 1, 1).unwrap();
                start.weekday() == jan.weekday() && start.leap_year() == jan.leap_year()
            }) {
                dt = dt.with_year(year).unwrap_or(dt);
            }
        }
        dt.with_timezone(&zone).offset().fix().local_minus_utc()
    }
    fn pin(ctx: &Ctx<'_>, cx: &EvaluationContext) -> rquickjs::Result<()> {
        let time = cx.clone();
        let draws = cx.clone();
        let zone = cx.clone();
        let init: Function = ctx.eval(include_str!("clock.js"))?;
        init.call((
            Func::from(move || time.now().timestamp_millis() as f64),
            Func::from(move || draws.random_f64(0, Site::SCRIPT)),
            Func::from(move |ms: f64, requested: Opt<String>| {
                let tz = requested
                    .0
                    .as_ref()
                    .and_then(|name| {
                        name.parse().ok().or_else(|| {
                            chrono_tz::TZ_VARIANTS
                                .iter()
                                .copied()
                                .find(|z| z.name().eq_ignore_ascii_case(name))
                        })
                    })
                    .unwrap_or_else(|| zone.timezone());
                Self::offset(ms, tz)
            }),
            cx.timezone_pinned(),
        ))
    }

    fn legacy(
        base: &NodeContextBase,
        source: &str,
        cx: &EvaluationContext,
    ) -> Result<(Variable, Value), String> {
        let rt = create_runtime().map_err(|e| e.to_string())?;
        let start = Instant::now();
        rt.set_interrupt_handler(Some(Box::new(move || {
            start.elapsed() > Duration::from_millis(500)
        })));
        let ctx = Context::full(&rt).map_err(|e| e.to_string())?;
        let input = if let Some(nodes) = &base.nodes {
            let v = base.input.depth_clone(1);
            v.dot_insert("$nodes", nodes.clone());
            v
        } else {
            base.input.clone()
        };
        ctx.with(|ctx| {
            Self::pin(&ctx, cx).map_err(|e| e.to_string())?;
            Module::evaluate(
                ctx.clone(),
                "main",
                "import 'internals'; globalThis.now=Date.now();",
            )
            .and_then(|p| p.finish::<()>())
            .catch(&ctx)
            .map_err(|e| e.to_string())?;
            ctx.globals()
                .set("log", Vec::<i32>::new())
                .map_err(|e| e.to_string())?;
            let args = serde_json::to_string(&input).map_err(|e| e.to_string())?;
            let response = ctx
                .eval::<String, _>(format!("{source};main({args})"))
                .map_err(|e| {
                    JsValue::from_js(&ctx, ctx.catch())
                        .map_or_else(|_| e.to_string(), |v| v.0.to_string())
                })?;
            // Deserialize directly into the ordered ZEN map. An intermediate
            // JSON object sorts keys and changes subsequent iteration order.
            #[derive(serde::Deserialize)]
            struct Reply {
                output: Variable,
                #[serde(default)]
                log: Value,
            }
            let v: Reply =
                serde_json::from_str(&response).map_err(|_| "Failed to parse function result")?;
            Ok((v.output, v.log))
        })
    }

    fn globals<'js>(
        ctx: Ctx<'js>,
        host: &Host,
        base: &NodeContextBase,
        cx: &EvaluationContext,
    ) -> rquickjs::Result<()> {
        Self::pin(&ctx, cx)?;
        let config = Object::new(ctx.clone())?;
        let depth = base.iteration;
        let max_depth = base.config.max_depth;
        config.prop("iteration", depth)?;
        config.prop("maxDepth", max_depth)?;
        config.prop("trace", base.config.trace)?;
        ctx.globals().set("config", config)?;
        for (key, kind) in [
            ("__expression", zen_expression::ExpressionKind::Standard),
            ("__unary", zen_expression::ExpressionKind::Unary),
        ] {
            let pinned = cx.clone();
            ctx.globals().set(
                key,
                Func::from(move |ctx: Ctx<'js>, source: String, input: JsValue| {
                    use zen_expression::{
                        lane::{LaneProgram, LaneRunner},
                        Scope,
                    };
                    let error = |e: zen_expression::IsolateError| {
                        rquickjs::Exception::throw_message(&ctx, &e.to_string())
                    };
                    let program = LaneProgram::located(
                        &source,
                        kind.clone(),
                        zen_expression::context::location(&[&source]),
                    )
                    .map_err(error)?;
                    LaneRunner::default()
                        .evaluate_one(&program, &pinned, &Scope::new(input.0))
                        .map(JsValue)
                        .map_err(error)
                }),
            )?;
        }
        let nodes = base.nodes.clone().unwrap_or_default();
        ctx.globals()
            .set("__getNodesData", Func::from(move || JsValue(nodes.clone())))?;
        let host = host.clone();
        let parent = cx.clone();
        ctx.globals().set(
            "__evaluate",
            Func::from(Async(
                move |ctx: Ctx<'js>, key: String, input: JsValue, opts: Opt<Object<'js>>| {
                    let host = host.clone();
                    let child = parent.nested(zen_expression::context::location(&[&key]));
                    async move {
                        let fail = |e: String| rquickjs::Exception::throw_message(&ctx, &e);
                        let content = host
                            .loader
                            .load(&key)
                            .await
                            .map_err(|e| fail(e.to_string()))?
                            .into_graph_arc()
                            .ok_or_else(|| {
                                fail(format!("decision '{key}' is a policy, expected graph"))
                            })?;
                        let p = host.cache.graph(&key, content);
                        let trace = opts
                            .0
                            .is_some_and(|o| o.get::<_, bool>("trace").unwrap_or_default());
                        let options = EvaluationOptions {
                            trace,
                            max_depth,
                            ..Default::default()
                        };
                        let g = Graph {
                            program: &p,
                            host: &host,
                            options,
                            depth: depth + 1,
                            physical: false,
                        };
                        let r = Box::pin(g.run(crate::compiled::View::from(&input.0), &child))
                            .await
                            .remove(0)
                            .map_err(|e| fail(e.to_string()))?;
                        Ok::<_, rquickjs::Error>(JsValue(
                            serde_json::to_value(r)
                                .map_err(|e| fail(e.to_string()))?
                                .into(),
                        ))
                    }
                },
            )),
        )
    }
    const CHECK: &str = r#"
import zen from 'zen';
zen.evaluateExpression=globalThis.__expression;
zen.evaluateUnaryExpression=globalThis.__unary;
const log = console.log.bind(console);
function printable(value,seen) {
    if(typeof value==='bigint')return String(value);
    if(!value || typeof value!=='object')return value;
    if(seen.has(value))return '[Circular]';
    seen.add(value);
    const result=Array.isArray(value)?[]:Object.create(null);
    for(const key of Object.keys(value)) {
        const desc=Object.getOwnPropertyDescriptor(value,key);
        if(desc && 'value' in desc && typeof desc.value!=='function')result[key]=printable(desc.value,seen);
    }
    seen.delete(value);return result;
}
console.log=(...args)=>{if(config.trace){try{log(...args.map(v=>printable(v,new Set())))}catch{}}};
const sleep=console.sleep.bind(console), wait=globalThis.__wait;
delete globalThis.__wait;
delete globalThis.__expression;
delete globalThis.__unary;
console.sleep=async duration=>{wait(true);try{return await sleep(duration)}finally{wait(false)}};

async function checked(value,stack) {
    if (value instanceof Promise) value=await value;
    if (value===null || typeof value!=='object') return value;
    if (stack.has(value)) throw new TypeError('cyclic value');
    stack.add(value);
    const result=Array.isArray(value)?[]:Object.create(null);
    for(const key of Object.keys(value)) if(key!=='$nodes') result[key]=await checked(value[key],stack);
    stack.delete(value);
    return result;
}
const run=rule.handler;
export const handler=typeof run==='function'?async function handler(...args){
    try { return await checked(await run(...args),new Set()); }
    catch(e){if (e && typeof e==='object' && !(e instanceof Error)) throw new Error('quickjs: '+JSON.stringify(e));throw e;}
}:run;
"#;
    async fn modern(
        host: &Host,
        base: &NodeContextBase,
        source: &str,
        cx: &EvaluationContext,
    ) -> Result<(Variable, Value), String> {
        let function = base
            .extensions
            .function_runtime()
            .await
            .map_err(|e| e.to_string())?;
        let budget = std::rc::Rc::new(std::cell::Cell::new((Instant::now(), 0usize)));
        let clock = budget.clone();
        let result = async_with!(function.context()=>|ctx|{
            ctx.globals().set("__wait",Func::from(move |busy:bool|{
                let (start,n)=clock.get();
                clock.set(if busy{(start,n+1)}else{(Instant::now(),n.saturating_sub(1))});
            })).map_err(|e|e.to_string())?;
            Self::globals(ctx.clone(),host,base,cx).catch(&ctx).map_err(|e|e.to_string())
        })
        .await;
        result?;
        let name = format!("node:{}", base.id);
        function
            .register_module(&name, source)
            .await
            .map_err(|e| e.to_string())?;
        let checked = format!("import * as rule from {};\n{}", json!(name), Self::CHECK);
        function
            .register_module("zen:result", &checked)
            .await
            .map_err(|e| e.to_string())?;
        let current = budget.clone();
        let limit = Duration::from_millis(base.config.function_timeout_millis);
        function
            .runtime()
            .set_interrupt_handler(Some(Box::new(move || current.get().0.elapsed() > limit)))
            .await;
        let call =
            function.call_handler("zen:result", JsValueWithNodes(JsValue(base.input.clone())));
        let response = if tokio::runtime::Handle::try_current().is_ok() {
            tokio::pin!(call);
            loop {
                let (since, count) = budget.get();
                let remaining = if count > 0 {
                    limit
                } else {
                    limit.saturating_sub(since.elapsed())
                };
                if let Ok(r) = tokio::time::timeout(remaining, &mut call).await {
                    break r;
                }
                if budget.get().1 == 0 && budget.get().0.elapsed() >= limit {
                    return Err(format!("interrupted at {name}"));
                }
            }
        } else {
            call.await
        };
        function.runtime().set_interrupt_handler(None).await;
        let value = response.map_err(|e| {
            if budget.get().0.elapsed() >= limit {
                format!("interrupted at {name}")
            } else {
                e.to_string()
            }
        })?;
        Ok((
            value.data,
            if base.config.trace {
                json!(value.logs)
            } else {
                Value::Null
            },
        ))
    }
    pub(super) async fn invoke(
        host: &Host,
        base: NodeContextBase,
        content: &FunctionNodeContent,
        cx: &EvaluationContext,
    ) -> Item {
        let result = match content {
            FunctionNodeContent::Version1(source) => Self::legacy(&base, source, cx),
            FunctionNodeContent::Version2(f) => Self::modern(host, &base, &f.source, cx).await,
        };
        match result {
            Ok((v, logs)) => {
                let mut item = Item::new(v);
                if base.config.trace && logs.as_array().is_some_and(|a| !a.is_empty()) {
                    item.facts = crate::compiled::trace::Facts::Log(logs);
                }
                item
            }
            Err(msg) => {
                let msg = msg
                    .split_inclusive('\n')
                    .filter(|line| !line.contains("(zen:result:"))
                    .collect::<String>();
                let msg = if let Some(text) = msg.strip_prefix("Error: quickjs: ") {
                    format!("Exception generated by quickjs: {}", text.trim_end())
                } else {
                    msg
                };
                let mut item = Item::fail(&msg);
                if base.config.trace && matches!(content, FunctionNodeContent::Version2(_)) {
                    item.facts = crate::compiled::trace::Facts::Log(
                        json!([{"lines":[json!(msg).to_string()],"msSinceRun":0}]),
                    );
                }
                item
            }
        }
    }
}
