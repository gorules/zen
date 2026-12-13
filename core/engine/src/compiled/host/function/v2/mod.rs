use std::ops::Deref;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::compiled::host::function::purity::Purity;
use crate::compiled::host::function::v2::error::FunctionError;
use crate::compiled::host::function::v2::module::console::Log;
use crate::compiled::host::result::NodeResult;
use crate::compiled::host::{NodeContextConfig, NodeError, NodeHandlerExtensions, NodeResponse};
use crate::compiled::pinning::Located;
use serde_json::json;
use zen_expression::variable::ToVariable;
use zen_types::decision::FunctionContent;
use zen_types::variable::Variable;

pub(crate) mod error;
pub(crate) mod function;
pub(crate) mod listener;
pub(crate) mod module;
pub(crate) mod serde;
pub(crate) mod strip;

#[derive(Debug, Clone)]
pub struct FunctionV2NodeHandler;

impl FunctionV2NodeHandler {
    fn source(content: &FunctionContent, extensions: &NodeHandlerExtensions) -> Arc<str> {
        extensions
            .stripped_functions
            .as_ref()
            .and_then(|stripped| stripped.get(content.source.as_ref()).cloned())
            .unwrap_or_else(|| strip::TypeStripper::strip(content.source.deref()))
    }

    pub(crate) async fn batch(
        id: &Arc<str>,
        content: &FunctionContent,
        extensions: &NodeHandlerExtensions,
        config: &NodeContextConfig,
        rows: Vec<(Variable, Option<Variable>)>,
    ) -> Vec<NodeResult> {
        let source = Self::source(content, extensions);
        if Purity::module(source.as_ref()) {
            return Self::run(id, &source, extensions, config, rows).await;
        }
        let mut results = Vec::with_capacity(rows.len());
        for (at, row) in rows.into_iter().enumerate() {
            let fresh = extensions.row(at);
            results.extend(Self::run(id, &source, &fresh, config, vec![row]).await);
        }
        results
    }

    async fn run(
        id: &Arc<str>,
        source: &Arc<str>,
        extensions: &NodeHandlerExtensions,
        config: &NodeContextConfig,
        rows: Vec<(Variable, Option<Variable>)>,
    ) -> Vec<NodeResult> {
        let started = Instant::now();
        let trace = |log: Vec<Log>| config.trace.then(|| FunctionV2Trace { log }.to_variable());
        let failed = |error: FunctionError| {
            let log = vec![Log {
                lines: vec![json!(error.to_string()).to_string()],
                ms_since_run: started.elapsed().as_millis() as usize,
            }];
            NodeError::traced(id.clone(), trace(log), error)
        };
        let count = rows.len();
        let function = match extensions.function_runtime().await {
            Ok(function) => function,
            Err(error) => {
                let message = error.to_string();
                return (0..count)
                    .map(|_| Err(NodeError::new(id.clone(), message.clone())))
                    .collect();
            }
        };
        let module_name = match function.shared_module(id.deref(), source.as_ref()).await {
            Ok(name) => name,
            Err(error) => {
                let message = error.to_string();
                return (0..count)
                    .map(|_| Err(failed(FunctionError::Caught(message.clone()))))
                    .collect();
            }
        };
        let base = Instant::now();
        let started = Arc::new(AtomicU64::new(0));
        let limit = Duration::from_millis(extensions.settings.function_timeout_millis);
        let watched = started.clone();
        function
            .runtime()
            .set_interrupt_handler(Some(Box::new(move || {
                base.elapsed()
                    .saturating_sub(Duration::from_nanos(watched.load(Ordering::Relaxed)))
                    > limit
            })))
            .await;
        let tick = || started.store(base.elapsed().as_nanos() as u64, Ordering::Relaxed);
        let results = function
            .call_rows(
                &module_name,
                (
                    extensions.depth,
                    extensions.settings.max_depth,
                    config.trace,
                ),
                rows,
                limit,
                &tick,
                &extensions.context.nested(Located::function(id)),
            )
            .await;
        function.runtime().set_interrupt_handler(None).await;
        results
            .into_iter()
            .map(|(result, log)| match result {
                Ok(output) => Ok(NodeResponse {
                    output,
                    trace_data: trace(log),
                }),
                Err(error) => Err(NodeError::traced(id.clone(), trace(log), error)),
            })
            .collect()
    }
}

#[derive(Debug, Clone, Default, ToVariable)]
#[serde(rename_all = "camelCase")]
pub struct FunctionV2Trace {
    pub log: Vec<Log>,
}
