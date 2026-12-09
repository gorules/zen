use crate::compiled::call::{Call, Load};
use crate::compiled::host::custom::DynamicCustomNode;
use crate::compiled::host::extensions::Settings;
use crate::compiled::host::function::v2::error::{FunctionResult, ResultExt};
use crate::compiled::host::function::v2::listener::{RuntimeEvent, RuntimeListener};
use crate::compiled::host::function::v2::module::export_default;
use crate::compiled::host::function::v2::serde::JsValue;
use crate::compiled::host::NodeHandlerExtensions;
use crate::decision_graph::graph::DecisionGraphResponse;
use crate::loader::DynamicLoader;
use rquickjs::module::{Declarations, Exports, ModuleDef};
use rquickjs::prelude::{Async, Func, Opt};
use rquickjs::{CatchResultExt, Ctx, Function, Object};
use std::future::Future;
use std::pin::Pin;
use std::time::Instant;
use zen_expression::context::EvaluationContext;
use zen_expression::lane::{LaneProgram, LaneRunner};
use zen_expression::{ExpressionKind, IsolateError, Scope, Variable};

use crate::compiled::host::function::http_handler::DynamicHttpHandler;

pub(crate) struct ZenListener {
    pub prepared: std::sync::Arc<crate::compiled::prepared::Prepared>,
    pub loader: DynamicLoader,
    pub custom_node: DynamicCustomNode,
    pub http_handler: DynamicHttpHandler,
    pub slot: crate::compiled::pinning::JsSlot,
}

impl ZenListener {
    async fn call<'js>(
        ctx: &Ctx<'js>,
        key: &str,
        context: JsValue,
        extensions: NodeHandlerExtensions,
    ) -> rquickjs::Result<DecisionGraphResponse> {
        let start = Instant::now();
        let call = Call {
            node: "",
            key,
            extensions: &extensions,
        };
        let graph = match call.load().await.or_throw(ctx)? {
            Load::Graph(graph) => graph,
            Load::Kind(kind) => {
                return Err(rquickjs::Exception::throw_message(
                    ctx,
                    &format!("decision '{key}' is a {kind}, expected graph"),
                ))
            }
        };
        let result = call
            .run(&graph, context.0, None, &extensions.context)
            .await
            .map_err(|error| rquickjs::Exception::throw_message(ctx, &error.to_string()))?;
        Ok(DecisionGraphResponse {
            performance: format!("{:.1?}", start.elapsed()),
            result,
            trace: None,
        })
    }

    async fn walk<'js>(
        ctx: &Ctx<'js>,
        key: &str,
        context: JsValue,
        extensions: NodeHandlerExtensions,
    ) -> rquickjs::Result<DecisionGraphResponse> {
        let call = Call {
            node: "",
            key,
            extensions: &extensions,
        };
        let graph = match call.load().await.or_throw(ctx)? {
            Load::Graph(graph) => graph,
            Load::Kind(kind) => {
                return Err(rquickjs::Exception::throw_message(
                    ctx,
                    &format!("decision '{key}' is a {kind}, expected graph"),
                ))
            }
        };
        let start = Instant::now();
        let run = call
            .traced(&graph, context.0, None, &extensions.context)
            .await
            .map_err(|error| rquickjs::Exception::throw_message(ctx, &error.to_string()))?;
        let trace = Some(crate::decision_graph::graph::EvaluationTrace::Graph(
            run.recording.graph_map(),
        ));
        run.result
            .map(|result| DecisionGraphResponse {
                performance: format!("{:.1?}", start.elapsed()),
                result,
                trace,
            })
            .or_throw(ctx)
    }
}

impl RuntimeListener for ZenListener {
    fn on_event<'js>(
        &self,
        ctx: Ctx<'js>,
        event: RuntimeEvent,
    ) -> Pin<Box<dyn Future<Output = FunctionResult> + 'js>> {
        let prepared = self.prepared.clone();
        let loader = self.loader.clone();
        let custom_node = self.custom_node.clone();
        let http_handler = self.http_handler.clone();
        let slot = self.slot.clone();

        Box::pin(async move {
            if event != RuntimeEvent::Startup {
                return Ok(());
            };

            let _ = ctx.store_userdata(Pinned { slot: slot.clone() });

            ctx.globals()
                .set(
                    "__evaluate",
                    Func::from(Async(
                        move |ctx: Ctx<'js>,
                              key: String,
                              input: JsValue,
                              opts: Opt<Object<'js>>| {
                            let prepared = prepared.clone();
                            let loader = loader.clone();
                            let custom_node = custom_node.clone();
                            let http_handler = http_handler.clone();
                            let context = slot.current().unwrap_or_default();

                            async move {
                                let _waiting =
                                    crate::compiled::host::function::v2::function::Waiting::enter();
                                let config: Object = ctx.globals().get("config").or_throw(&ctx)?;

                                let iteration: u8 = config.get("iteration").or_throw(&ctx)?;
                                let max_depth: u8 = config.get("maxDepth").or_throw(&ctx)?;
                                let trace = opts
                                    .0
                                    .map(|opt| opt.get::<_, bool>("trace").unwrap_or_default())
                                    .unwrap_or_default();

                                let extensions = NodeHandlerExtensions {
                                    loader: loader.clone(),
                                    custom_node: custom_node.clone(),
                                    http_handler: http_handler.clone(),
                                    prepared: prepared.clone(),
                                    context,
                                    settings: Settings {
                                        max_depth,
                                        ..Default::default()
                                    },
                                    depth: iteration,
                                    ..Default::default()
                                };
                                let response = match trace {
                                    true => Self::walk(&ctx, &key, input, extensions).await?,
                                    false => Self::call(&ctx, &key, input, extensions).await?,
                                };
                                let k = serde_json::to_value(response).or_throw(&ctx)?.into();

                                return rquickjs::Result::Ok(JsValue(k));
                            }
                        },
                    )),
                )
                .catch(&ctx)?;

            Ok(())
        })
    }
}

thread_local! {
    static RUNNER: std::cell::RefCell<LaneRunner> = std::cell::RefCell::new(LaneRunner::new());
}

fn laned(
    source: &str,
    kind: ExpressionKind,
    context: Variable,
    evaluation: &EvaluationContext,
) -> Result<Variable, IsolateError> {
    let program = LaneProgram::compile(source, kind)?;
    let scope = Scope::new(context);
    RUNNER.with_borrow_mut(|runner| runner.evaluate_one(&program, evaluation, &scope))
}

fn unary(
    source: &str,
    context: Variable,
    evaluation: &EvaluationContext,
) -> Result<bool, IsolateError> {
    let referenced = context
        .as_object()
        .is_some_and(|object| object.borrow().contains_key(&Variable::dollar_key()));
    if !referenced {
        return Err(IsolateError::MissingContextReference);
    }
    laned(source, ExpressionKind::Unary, context, evaluation)?
        .as_bool()
        .ok_or(IsolateError::ValueCastError)
}

#[derive(rquickjs::JsLifetime)]
struct Pinned {
    slot: crate::compiled::pinning::JsSlot,
}

fn pinned(ctx: &Ctx<'_>) -> EvaluationContext {
    ctx.userdata::<Pinned>()
        .and_then(|pinned| pinned.slot.current())
        .unwrap_or_default()
}

fn evaluate_expression<'js>(
    ctx: Ctx<'js>,
    expression: String,
    context: JsValue,
) -> rquickjs::Result<JsValue> {
    let evaluation = pinned(&ctx);
    laned(
        &expression,
        ExpressionKind::Standard,
        context.0,
        &evaluation,
    )
    .map(JsValue)
    .or_throw(&ctx)
}

fn evaluate_unary_expression<'js>(
    ctx: Ctx<'js>,
    expression: String,
    context: JsValue,
) -> rquickjs::Result<bool> {
    let evaluation = pinned(&ctx);
    unary(&expression, context.0, &evaluation).or_throw(&ctx)
}

fn evaluate<'js>(
    ctx: Ctx<'js>,
    key: String,
    context: JsValue,
    opts: Opt<Object<'js>>,
) -> rquickjs::Result<rquickjs::Value<'js>> {
    let s: Function = ctx.globals().get("__evaluate").or_throw(&ctx)?;
    let result: rquickjs::Value = s.call((key, context, opts)).or_throw(&ctx)?;
    Ok(result)
}

pub struct ZenModule;

impl ModuleDef for ZenModule {
    fn declare<'js>(decl: &Declarations<'js>) -> rquickjs::Result<()> {
        decl.declare("evaluateExpression")?;
        decl.declare("evaluateUnaryExpression")?;
        decl.declare("evaluate")?;

        decl.declare("default")?;

        Ok(())
    }

    fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> rquickjs::Result<()> {
        export_default(ctx, exports, |default| {
            default.set("evaluateExpression", Func::from(evaluate_expression))?;
            default.set(
                "evaluateUnaryExpression",
                Func::from(evaluate_unary_expression),
            )?;
            default.set("evaluate", Func::from(evaluate))?;

            Ok(())
        })
    }
}
