use std::ops::Deref;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::compiled::host::definition::NodeHandler;
use crate::compiled::host::function::purity::Purity;
use crate::compiled::host::function::v1::runtime::{acquire_runtime, release_runtime};
use crate::compiled::host::function::v1::script::{Script, Session};
use crate::compiled::host::result::NodeResult;
use crate::compiled::host::{
    NodeContext, NodeContextBase, NodeContextConfig, NodeContextExt, NodeError,
    NodeHandlerExtensions, NodeResponse,
};
use crate::compiled::pinning::Located;
use serde_json::Value;
use zen_expression::variable::ToVariable;
use zen_expression::Variable;

pub(crate) mod runtime;
pub(super) mod script;

#[derive(Debug, Clone)]
pub struct FunctionV1NodeHandler;

const MAX_DURATION: Duration = Duration::from_millis(500);

impl NodeHandler for FunctionV1NodeHandler {
    type NodeData = Arc<str>;
    type TraceData = FunctionV1Trace;

    async fn handle(&self, ctx: NodeContext<Self::NodeData, Self::TraceData>) -> NodeResult {
        let start = Instant::now();
        let runtime =
            acquire_runtime().node_context_message(&ctx, "Failed to create JS Runtime")?;
        let interrupt_handler = Box::new(move || start.elapsed() > MAX_DURATION);

        runtime.set_interrupt_handler(Some(interrupt_handler));

        let mut script = Script::new(runtime.clone());
        let result_response = script
            .call(
                ctx.node.deref(),
                &ctx.input_with_nodes(),
                &ctx.extensions.context.nested(Located::function(&ctx.id)),
            )
            .await;
        drop(script);

        runtime.set_interrupt_handler(None);
        if result_response.is_ok() {
            release_runtime(runtime);
        }

        let response = result_response.node_context(&ctx)?;
        ctx.trace(|t| {
            t.log = response.log;
        });

        ctx.success(response.output)
    }
}

impl FunctionV1NodeHandler {
    pub(crate) async fn batch(
        id: &Arc<str>,
        name: &Arc<str>,
        source: &Arc<str>,
        extensions: &NodeHandlerExtensions,
        config: &NodeContextConfig,
        rows: Vec<(Variable, Option<Variable>)>,
    ) -> Vec<NodeResult> {
        let mut batch = Purity::layout(source).map(|layout| Batch {
            id: id.clone(),
            source: source.clone(),
            layout,
            session: None,
            failed: false,
            trace: config.trace,
        });
        let mut results = Vec::with_capacity(rows.len());
        for (at, (input, nodes)) in rows.into_iter().enumerate() {
            let context = extensions.context.at(at);
            let shared = batch
                .as_mut()
                .and_then(|batch| batch.call(&input, nodes.as_ref(), &context));
            let result = match shared {
                Some(result) => result,
                None => {
                    Self.handle(NodeContext {
                        id: id.clone(),
                        name: name.clone(),
                        node: source.clone(),
                        input,
                        nodes,
                        trace: config.trace.then(Default::default),
                        extensions: extensions.scoped(context),
                        config: config.clone(),
                    })
                    .await
                }
            };
            results.push(result);
        }
        results
    }
}

struct Batch {
    id: Arc<str>,
    source: Arc<str>,
    layout: Rc<str>,
    session: Option<Session>,
    failed: bool,
    trace: bool,
}

impl Batch {
    fn call(
        &mut self,
        input: &Variable,
        nodes: Option<&Variable>,
        context: &zen_expression::context::EvaluationContext,
    ) -> Option<NodeResult> {
        if self.session.is_none() && !self.failed {
            self.session = Session::open(&self.source, MAX_DURATION);
            self.failed = self.session.is_none();
        }
        let session = self.session.as_ref()?;
        let result = session.call(
            &self.layout,
            &NodeContextBase::joined(input, nodes),
            &context.nested(Located::function(&self.id)),
        );
        if result.is_err() || !session.settled() {
            self.session = None;
        }
        let trace = |log: Vec<Value>| self.trace.then(|| FunctionV1Trace { log }.to_variable());
        Some(match result {
            Ok(response) => Ok(NodeResponse {
                output: response.output,
                trace_data: trace(response.log),
            }),
            Err(error) => Err(NodeError::traced(self.id.clone(), trace(Vec::new()), error)),
        })
    }
}

#[derive(Debug, Clone, Default, ToVariable)]
pub struct FunctionV1Trace {
    log: Vec<Value>,
}
