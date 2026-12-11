use crate::case::Case;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio::runtime::Runtime;
use zen_engine::loader::{DynamicLoader, FilesystemLoader, FilesystemLoaderOptions, MemoryLoader};
use zen_engine::model::DecisionContent;
use zen_engine::nodes::custom::{CustomNodeAdapter, CustomNodeRequest};
use zen_engine::nodes::{NodeError, NodeResponse, NodeResult};
use zen_engine::trace::TraceFormat;
use zen_engine::EvaluationOptions;
use zen_expression::Variable;

#[derive(Debug)]
pub struct Nodes;

impl Nodes {
    fn respond(request: &CustomNodeRequest) -> Result<Variable, String> {
        let config = &request.node.config;
        match request.node.kind.as_ref() {
            "echo" => Ok(request.input.clone()),
            "config" => Ok(Variable::from(config.as_ref().clone())),
            "render" => {
                let out = Variable::empty_object();
                let keys: Vec<String> = config
                    .as_object()
                    .map(|o| o.keys().cloned().collect())
                    .unwrap_or_default();
                for key in keys {
                    let value = request
                        .get_field(&key)
                        .map_err(|e| e.to_string())?
                        .unwrap_or(Variable::Null);
                    out.dot_insert(&key, value);
                }
                Ok(out)
            }
            "fail" => Err(config
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("custom node failed")
                .to_string()),
            other => Err(format!("unknown custom node kind {other:?}")),
        }
    }
}

impl CustomNodeAdapter for Nodes {
    fn handle(&self, request: CustomNodeRequest) -> Pin<Box<dyn Future<Output = NodeResult> + '_>> {
        Box::pin(async move {
            Self::respond(&request)
                .map(|output| NodeResponse {
                    output,
                    trace_data: None,
                })
                .map_err(|message| NodeError {
                    trace: None,
                    node_id: request.node.id.clone(),
                    source: message.into(),
                })
        })
    }
}

pub struct Host {
    runtime: Runtime,
    pub options: EvaluationOptions,
    pub census: bool,
    pub ungated: bool,
    pub max: usize,
}

impl Host {
    pub const MAIN: &'static str = "main";

    pub fn new(
        options: EvaluationOptions,
        census: bool,
        ungated: bool,
        max: usize,
    ) -> anyhow::Result<Host> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        zen_engine::diagnostics::set_census(census);
        Ok(Host {
            runtime,
            options,
            census,
            ungated,
            max,
        })
    }

    pub fn block<F: Future>(&self, future: F) -> F::Output {
        self.runtime.block_on(future)
    }

    pub fn traced(&self, trace: TraceFormat) -> EvaluationOptions {
        EvaluationOptions {
            trace,
            ..self.options
        }
    }

    pub fn content(value: &serde_json::Value) -> Result<DecisionContent, String> {
        serde_json::from_value(value.clone()).map_err(|e| format!("invalid content: {e}"))
    }

    pub fn loader(case: &Case) -> Result<(DynamicLoader, String, bool), String> {
        if let Some(root) = &case.root {
            let loader = FilesystemLoader::new(FilesystemLoaderOptions {
                root: root.to_string_lossy().to_string(),
            });
            let key = case.file.clone().unwrap_or_else(|| Self::MAIN.to_string());
            return Ok((Arc::new(loader), key, false));
        }
        let memory = MemoryLoader::default();
        for (key, document) in &case.documents {
            memory.add(key.as_str(), Self::content(document)?);
        }
        memory.add(Self::MAIN, Self::content(&case.content)?);
        Ok((Arc::new(memory), Self::MAIN.to_string(), true))
    }
}
