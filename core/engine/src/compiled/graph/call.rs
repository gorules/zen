use super::CompiledGraph;
use crate::compiled::content::Content;
use crate::compiled::host::{NodeError, NodeHandlerExtensions, NodeResponse, NodeResult};
use crate::compiled::pinning::Located;
use crate::compiled::trace::collect::{Fact, Level};
use crate::compiled::trace::record::NodeRecorder;

use crate::loader::LoaderError;
use crate::EvaluationError;
use std::cell::{OnceCell, RefCell};
use std::error::Error;
use std::future::Future;
use std::ops::Deref;
use std::sync::Arc;
use zen_expression::context::EvaluationContext;
use zen_expression::lane::{Programs, Session};
use zen_expression::Variable;
use zen_types::decision::{TransformAttributes, TransformExecutionMode};

#[derive(Clone)]
pub(crate) struct Row<'a> {
    pub(crate) id: &'a Arc<str>,
    pub(crate) input: Variable,
    pub(crate) nodes: Option<Variable>,
    pub(crate) programs: Option<&'a Arc<Programs>>,
    pub(crate) recorder: Option<&'a NodeRecorder>,
    pub(crate) context: EvaluationContext,
}

impl Row<'_> {
    pub(crate) fn session(&self) -> Session {
        let mut session = Session::with_environment(self.input.clone())
            .with_programs(self.programs.cloned())
            .with_context(self.context.clone());
        if let Some(nodes) = &self.nodes {
            session.set_local(Variable::nodes_key(), nodes.clone());
        }
        session
    }

    pub(crate) fn traced(&self) -> bool {
        self.recorder.is_some()
    }

    pub(crate) fn record(&self, record: impl FnOnce(&NodeRecorder)) {
        if let Some(recorder) = self.recorder {
            record(recorder);
        }
    }

    pub(crate) fn error(&self, source: impl Into<Box<dyn Error>>) -> NodeError {
        NodeError::new(self.id.clone(), source)
    }

    pub(crate) fn source(&self, attributes: &TransformAttributes) -> Result<Variable, NodeError> {
        match &attributes.input_field {
            None => Ok(self.input.clone()),
            Some(input_field) => {
                let mut session = self.session();
                session.locate(Located::input(self.id));
                session
                    .run_standard(input_field.deref())
                    .map_err(|err| self.error(crate::compiled::exact::Failure::input(err)))
            }
        }
    }

    pub(crate) async fn transform<F, Fut>(
        &self,
        attributes: &TransformAttributes,
        evaluate: F,
    ) -> NodeResult
    where
        F: Fn(Variable, EvaluationContext) -> Fut,
        Fut: Future<Output = NodeResult>,
    {
        let input = self.source(attributes)?;
        let output = match attributes.execution_mode {
            TransformExecutionMode::Single => {
                let response = evaluate(input, self.context.clone()).await?;
                if let Some(td) = response.trace_data {
                    self.record(|recorder| recorder.data(td));
                }
                response.output
            }
            TransformExecutionMode::Loop => {
                let input_array_ref = input
                    .as_array()
                    .ok_or_else(|| self.error("Expected an array".to_string()))?;
                let input_array = input_array_ref.borrow().clone();
                let mut items: Option<Vec<Fact>> =
                    self.traced().then(|| Vec::with_capacity(input_array.len()));
                let mut output_array = Vec::with_capacity(input_array.len());
                for (index, input) in input_array.iter().enumerate() {
                    let response =
                        Box::pin(evaluate(input.clone(), self.context.item(index))).await?;
                    if let (Some(items), Some(recorder)) = (items.as_mut(), self.recorder) {
                        items.push(recorder.item(response.trace_data));
                    }
                    output_array.push(crate::compiled::exact::Attributes::item(
                        attributes.pass_through,
                        input,
                        response.output,
                    ));
                }
                if let Some(items) = items {
                    self.record(|recorder| recorder.items(items));
                }
                Variable::from_array(output_array)
            }
        };
        let output = crate::compiled::exact::Attributes::finish(
            attributes.output_path.as_deref(),
            attributes.pass_through,
            &self.input,
            output,
        );
        Ok(NodeResponse {
            output,
            trace_data: None,
        })
    }
}

pub(crate) struct Call<'a> {
    pub(crate) node: &'a str,
    pub(crate) key: &'a str,
    pub(crate) extensions: &'a NodeHandlerExtensions,
}

pub(crate) struct Run {
    pub(crate) result: Result<Variable, Box<EvaluationError>>,
    pub(crate) recording: Level,
}

pub(crate) enum Load {
    Graph(Arc<Content>),
    Kind(&'static str),
}

impl Call<'_> {
    pub(crate) async fn load(&self) -> Result<Load, LoaderError> {
        let loader = self.extensions.loader();
        let content = loader.load(self.key).await?;
        let kind = content.kind();
        match content.into_graph_arc() {
            Some(graph) => Ok(Load::Graph(
                self.extensions
                    .prepared
                    .graph(self.key, graph, loader)
                    .await,
            )),
            None => Ok(Load::Kind(kind)),
        }
    }

    pub(super) fn compiled(graph: &Content) -> Result<&CompiledGraph, Box<dyn Error>> {
        let plan = graph
            .compiled_plan
            .as_deref()
            .ok_or_else(Self::uncompiled)?;
        plan.graph().map_err(|invalid| invalid.source())
    }

    pub(super) fn uncompiled() -> Box<dyn Error> {
        "sub-decision is not compiled".into()
    }

    pub(super) fn kind(key: &str, kind: &str) -> Box<dyn Error> {
        format!("sub-decision '{key}' is a {kind}, expected graph").into()
    }

    #[allow(clippy::arc_with_non_send_sync)]
    pub(super) fn sub_extensions(
        &self,
        content: &Content,
        context: &EvaluationContext,
    ) -> NodeHandlerExtensions {
        NodeHandlerExtensions {
            context: context.nested(Located::decision(self.node, self.key)),
            depth: self.extensions.depth + 1,
            stripped_functions: content.stripped_functions.clone(),
            validator_cache: Arc::new(OnceCell::from(content.validator_cache.clone())),
            ..self.extensions.clone()
        }
    }

    pub(crate) async fn run(
        &self,
        graph: &Arc<Content>,
        input: Variable,
        parent: Option<Variable>,
        context: &EvaluationContext,
    ) -> Result<Variable, Box<dyn Error>> {
        let compiled = Self::compiled(graph)?;
        let content = compiled.schemas(graph, self.extensions.loader()).await;
        let extensions = self.sub_extensions(&content, context);
        let results = Box::pin(compiled.nested_rows(
            &content,
            &extensions,
            std::slice::from_ref(&input),
            &[parent],
            None,
        ))
        .await;
        match results.into_iter().next() {
            Some(Ok(result)) => Ok(result),
            Some(Err(error)) => Err(error.to_string().into()),
            None => Ok(Variable::empty_object()),
        }
    }

    pub(crate) async fn documented(
        &self,
        graph: &Arc<Content>,
        input: Variable,
        context: &EvaluationContext,
    ) -> Result<crate::compiled::trace::GraphResult, Box<dyn Error>> {
        let compiled = Self::compiled(graph)?;
        let content = compiled.schemas(graph, self.extensions.loader()).await;
        let extensions = self.sub_extensions(&content, context);
        let inputs = std::slice::from_ref(&input);
        let mut results = Box::pin(compiled.traced_inputs(&content, &extensions, inputs)).await;
        Ok(match results.is_empty() {
            true => Err(Box::new(EvaluationError::DepthLimitExceeded)),
            false => results.swap_remove(0),
        })
    }

    pub(crate) async fn traced(
        &self,
        graph: &Arc<Content>,
        input: Variable,
        parent: Option<Variable>,
        context: &EvaluationContext,
    ) -> Result<Run, Box<dyn Error>> {
        let compiled = Self::compiled(graph)?;
        let content = compiled.schemas(graph, self.extensions.loader()).await;
        let extensions = self.sub_extensions(&content, context);
        Ok(Box::pin(compiled.traced_child(&content, &extensions, input, parent)).await)
    }

    pub(crate) async fn node(&self, row: Row<'_>, attributes: &TransformAttributes) -> NodeResult {
        let loaded: RefCell<Option<Arc<Content>>> = RefCell::new(None);
        let loaded = &loaded;
        let id = row.id;
        let nodes = &row.nodes;
        let traced = row.traced();
        let sink = &row;
        row.transform(attributes, |input, context| async move {
            let fault = |source: Box<dyn Error>| NodeError::new(id.clone(), source);
            let cached = loaded.borrow().clone();
            let graph = match cached {
                Some(graph) => graph,
                None => match self.load().await {
                    Err(error) => return Err(fault(error.into())),
                    Ok(Load::Kind(kind)) => return Err(fault(Self::kind(self.key, kind))),
                    Ok(Load::Graph(graph)) => {
                        *loaded.borrow_mut() = Some(graph.clone());
                        graph
                    }
                },
            };
            if !traced {
                let output = self
                    .run(&graph, input, nodes.clone(), &context)
                    .await
                    .map_err(fault)?;
                return Ok(NodeResponse {
                    output,
                    trace_data: None,
                });
            }
            match self.traced(&graph, input, nodes.clone(), &context).await {
                Err(source) => Err(fault(source)),
                Ok(run) => {
                    let failed = matches!(&run.result, Err(e) if !matches!(**e, EvaluationError::NodeError { .. }));
                    if !failed {
                        sink.record(|recorder| recorder.sub_decision(run.recording));
                    }
                    match run.result {
                        Ok(output) => Ok(NodeResponse {
                            output,
                            trace_data: None,
                        }),
                        Err(error) => Err(fault(error.to_string().into())),
                    }
                }
            }
        })
        .await
    }
}
