use std::ops::Deref;
use std::time::{Duration, Instant};

use crate::nodes::definition::NodeHandler;
use crate::nodes::function::replay::Replay;
use crate::nodes::function::v2::error::{FunctionError, FunctionResult};
use crate::nodes::function::v2::function::Function;
use crate::nodes::function::v2::module::console::Log;
use crate::nodes::function::v2::serde::{JsValue, JsValueWithNodes};
use crate::nodes::result::NodeResult;
use crate::nodes::{NodeContext, NodeError};
use rquickjs::prelude::Func;
use rquickjs::{async_with, CatchResultExt, Object};
use serde_json::json;
use zen_expression::variable::ToVariable;
use zen_types::decision::FunctionContent;

pub(crate) mod error;
pub(crate) mod function;
pub(crate) mod limits;
pub(crate) mod listener;
pub(crate) mod module;
pub(crate) mod serde;
pub(crate) mod shared;
pub(crate) mod strip;

#[derive(Debug, Clone)]
pub struct FunctionV2NodeHandler;

impl NodeHandler for FunctionV2NodeHandler {
    type NodeData = FunctionContent;
    type TraceData = FunctionV2Trace;

    async fn handle(&self, ctx: NodeContext<Self::NodeData, Self::TraceData>) -> NodeResult {
        self.execute(ctx, None, &mut false).await
    }
}

impl FunctionV2NodeHandler {
    pub(crate) async fn execute(
        &self,
        ctx: NodeContext<FunctionContent, FunctionV2Trace>,
        code: Option<&function::Bytecode>,
        loaded: &mut bool,
    ) -> NodeResult {
        let start = Instant::now();

        let function = ctx.function_runtime().await?;
        let source = ctx
            .extensions
            .stripped_functions
            .as_ref()
            .and_then(|stripped| stripped.get(ctx.node.source.as_ref()).cloned())
            .unwrap_or_else(|| strip::TypeStripper::strip(ctx.node.source.deref()));
        let module_name = function.suggest_module_name(ctx.id.deref(), source.as_ref());

        let max_duration = Duration::from_millis(ctx.config.function_timeout_millis);
        if let Some(limits) = function.limits() {
            limits.start(max_duration);
        } else {
            let interrupt_handler = Box::new(move || start.elapsed() > max_duration);
            function
                .runtime()
                .set_interrupt_handler(Some(interrupt_handler))
                .await;
        }

        let function_context = FunctionContext {
            start,
            context: &ctx,
            function: &function,
        };

        self.attach_globals(function, &ctx)
            .await
            .function_context(&function_context)
            .await?;

        *loaded = function
            .register_module(&module_name, source.as_ref(), code)
            .await
            .function_context(&function_context)
            .await?;

        let response_result = function
            .call_handler(&module_name, JsValueWithNodes(JsValue(ctx.input.clone())))
            .await;

        if function.limits().is_none() {
            function.runtime().set_interrupt_handler(None).await;
        }

        let response = response_result.function_context(&function_context).await?;
        ctx.trace(|t| {
            t.log = response.logs.clone();
        });

        ctx.success(response.data)
    }
}

impl FunctionV2NodeHandler {
    async fn attach_globals(
        &self,
        function: &Function,
        node_ctx: &NodeContext<FunctionContent, FunctionV2Trace>,
    ) -> FunctionResult {
        async_with!(function.context() => |ctx| {
            Replay::attach(&ctx, &node_ctx.extensions.evaluation).catch(&ctx)?;
            let config = Object::new(ctx.clone()).catch(&ctx)?;

            config.prop("iteration", node_ctx.iteration).catch(&ctx)?;
            config.prop("maxDepth", node_ctx.config.max_depth).catch(&ctx)?;
            config.prop("trace", node_ctx.config.trace).catch(&ctx)?;

            ctx.globals().set("config", config).catch(&ctx)?;

            let nodes_data = node_ctx.nodes.clone().unwrap_or_default();

            ctx.globals()
                .set(
                    "__getNodesData",
                    Func::from(move || JsValue(nodes_data.clone())),
                )
                .catch(&ctx)?;

            Ok(())
        })
        .await
    }
}

#[derive(Debug, Clone, Default, ToVariable)]
#[serde(rename_all = "camelCase")]
pub struct FunctionV2Trace {
    pub log: Vec<Log>,
}

struct FunctionContext<'a> {
    context: &'a NodeContext<FunctionContent, FunctionV2Trace>,
    function: &'a Function,
    start: Instant,
}

trait FunctionErrorExt<T> {
    async fn function_context(self, ctx: &FunctionContext) -> Result<T, NodeError>;
}

impl<T> FunctionErrorExt<T> for Result<T, FunctionError> {
    async fn function_context(self, c: &FunctionContext<'_>) -> Result<T, NodeError> {
        match self {
            Ok(ok) => Ok(ok),
            Err(err) => {
                let log = c.function.extract_logs().await;
                c.context.trace(|t| {
                    t.log = log;
                    t.log.push(Log {
                        lines: vec![json!(err.to_string()).to_string()],
                        ms_since_run: c.start.elapsed().as_millis() as usize,
                    });
                });

                Err(c.context.make_error(err))
            }
        }
    }
}
