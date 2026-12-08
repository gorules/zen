use crate::compiled::content::Content;
use crate::compiled::host::NodeHandlerExtensions;
use crate::compiled::pinning::{self, Invocation};
use crate::compiled::prepared::Prepared;
use crate::compiled::{ColumnarOutput, CompiledGraph, CompiledPlan, Invalid};
use crate::decision_graph::graph::DecisionGraphResponse;
use crate::engine::EvaluationOptions;
use crate::loader::DynamicLoader;
use crate::model::GraphContent;
use crate::nodes::custom::DynamicCustomNode;
use crate::nodes::function::http_handler::DynamicHttpHandler;
use crate::EvaluationError;
use std::cell::OnceCell;
use std::sync::{Arc, OnceLock};
use zen_expression::lane::Columns;
use zen_expression::variable::Variable;

type Planned = (Arc<Content>, Arc<CompiledPlan>);

#[derive(Debug)]
pub(crate) struct CompiledDecision {
    source: Arc<GraphContent>,
    content: Arc<Content>,
    prepared: OnceLock<Planned>,
    loader: DynamicLoader,
    adapter: DynamicCustomNode,
    http_handler: DynamicHttpHandler,
    children: Arc<Prepared>,
}

impl CompiledDecision {
    pub(crate) fn new(
        source: Arc<GraphContent>,
        loader: DynamicLoader,
        adapter: DynamicCustomNode,
        http_handler: DynamicHttpHandler,
        children: Arc<Prepared>,
    ) -> Self {
        Self {
            content: Arc::new(Content::of(&source)),
            source,
            prepared: OnceLock::new(),
            loader,
            adapter,
            http_handler,
            children,
        }
    }

    pub(crate) fn holds(&self, content: &Arc<GraphContent>) -> bool {
        Arc::ptr_eq(&self.source, content)
    }

    pub(crate) async fn evaluate_pinned(
        &self,
        input: Variable,
        options: EvaluationOptions,
    ) -> Result<DecisionGraphResponse, Box<EvaluationError>> {
        let invocation = Invocation::single(&options);
        self.evaluate_with_opts(input, &invocation).await
    }

    pub(crate) async fn evaluate_batch_pinned(
        &self,
        contexts: &[Variable],
        options: EvaluationOptions,
    ) -> Vec<Result<DecisionGraphResponse, Box<EvaluationError>>> {
        let invocation = Invocation::batch(&options);
        self.evaluate_batch(contexts, &invocation).await
    }

    pub(crate) async fn evaluate_columns_pinned<'a>(
        &self,
        columns: &'a Columns<'a>,
        options: EvaluationOptions,
    ) -> ColumnarOutput<'a> {
        let invocation = Invocation::batch(&options);
        self.evaluate_columns(columns, &invocation).await
    }

    pub(crate) async fn trace_pair_pinned(
        &self,
        input: Variable,
    ) -> Option<(
        crate::compiled::trace::TraceDocument,
        crate::compiled::trace::TraceDocument,
    )> {
        let options = EvaluationOptions {
            trace: crate::compiled::trace::TraceFormat::V1,
            max_depth: 10,
            ..Default::default()
        };
        let invocation = Invocation::single(&options);
        self.trace_pair(input, &invocation).await
    }

    pub(crate) async fn evaluate_with_opts(
        &self,
        input: Variable,
        invocation: &Invocation,
    ) -> Result<DecisionGraphResponse, Box<EvaluationError>> {
        if invocation.trace.is_on() {
            let mut responses =
                Box::pin(self.traced(std::slice::from_ref(&input), invocation)).await;
            return responses.swap_remove(0);
        }

        let (compiled, content) = Self::compiled(self.prepared()).map_err(Invalid::evaluation)?;
        let content = compiled.schemas(content, &self.loader).await;
        let extensions = self.extensions(&content, invocation);
        compiled.evaluate_row(&content, &extensions, input).await
    }

    pub(crate) async fn evaluate_batch(
        &self,
        contexts: &[Variable],
        invocation: &Invocation,
    ) -> Vec<Result<DecisionGraphResponse, Box<EvaluationError>>> {
        self.evaluate_batched(contexts, invocation).await
    }

    async fn evaluate_batched(
        &self,
        contexts: &[Variable],
        invocation: &Invocation,
    ) -> Vec<Result<DecisionGraphResponse, Box<EvaluationError>>> {
        if invocation.trace.is_on() {
            return Box::pin(self.traced(contexts, invocation)).await;
        }

        match Self::compiled(self.prepared()) {
            Ok((compiled, content)) => {
                let content = compiled.schemas(content, &self.loader).await;
                let extensions = self.extensions(&content, invocation);
                compiled
                    .evaluate_rows(&content, &extensions, contexts)
                    .await
            }
            Err(invalid) => contexts.iter().map(|_| Err(invalid.evaluation())).collect(),
        }
    }

    pub(crate) async fn evaluate_columns<'a>(
        &self,
        columns: &'a Columns<'a>,
        invocation: &Invocation,
    ) -> ColumnarOutput<'a> {
        self.evaluate_columned(columns, invocation).await
    }

    async fn evaluate_columned<'a>(
        &self,
        columns: &'a Columns<'a>,
        invocation: &Invocation,
    ) -> ColumnarOutput<'a> {
        if invocation.trace.is_on() {
            return match Self::compiled(self.prepared()) {
                Ok((compiled, content)) => {
                    let content = compiled.schemas(content, &self.loader).await;
                    compiled
                        .evaluate_columns_traced(
                            &content,
                            &self.extensions(&content, invocation),
                            columns,
                            invocation.trace,
                        )
                        .await
                }
                Err(invalid) => ColumnarOutput::from_results(
                    (0..columns.rows)
                        .map(|_| Err(invalid.evaluation()))
                        .collect(),
                ),
            };
        }
        match Self::compiled(self.prepared()) {
            Ok((compiled, content)) => {
                let content = compiled.schemas(content, &self.loader).await;
                compiled
                    .evaluate_columns(&content, &self.extensions(&content, invocation), columns)
                    .await
            }
            Err(_) => {
                let contexts: Vec<Variable> =
                    (0..columns.rows).map(|row| columns.row(row)).collect();
                let results =
                    Box::pin(self.evaluate_batched(&contexts, &invocation.untraced())).await;
                ColumnarOutput::from_results(results)
            }
        }
    }

    async fn traced(
        &self,
        inputs: &[Variable],
        invocation: &Invocation,
    ) -> Vec<Result<DecisionGraphResponse, Box<EvaluationError>>> {
        match Self::compiled(self.prepared()) {
            Ok((compiled, content)) => {
                let content = compiled.schemas(content, &self.loader).await;
                let extensions = self.extensions(&content, invocation);
                Box::pin(compiled.traced_inputs(&content, &extensions, inputs, invocation.trace))
                    .await
            }
            Err(invalid) => inputs.iter().map(|_| Err(invalid.evaluation())).collect(),
        }
    }

    pub(crate) async fn trace_pair(
        &self,
        input: Variable,
        invocation: &Invocation,
    ) -> Option<(
        crate::compiled::trace::TraceDocument,
        crate::compiled::trace::TraceDocument,
    )> {
        let (compiled, content) = Self::compiled(self.prepared()).ok()?;
        let content = compiled.schemas(content, &self.loader).await;
        let extensions = self.extensions(&content, invocation);
        let request = input.deep_clone();
        let evaluation = pinning::evaluation(&invocation.context);
        Box::pin(compiled.traced_with(
            &content,
            &extensions,
            std::slice::from_ref(&input),
            invocation.trace,
            |results, batch, _| {
                crate::compiled::trace::pair(&request, results.first()?, batch?, Some(&evaluation))
            },
        ))
        .await
    }

    fn prepared(&self) -> (&Arc<Content>, &CompiledPlan) {
        let (content, plan) = self.prepared.get_or_init(|| {
            let mut owned = (*self.content).clone();
            let plan = owned.prepare();
            (Arc::new(owned), plan)
        });
        (content, plan)
    }

    fn compiled<'c>(
        (content, plan): (&'c Arc<Content>, &'c CompiledPlan),
    ) -> Result<(&'c CompiledGraph, &'c Arc<Content>), &'c Invalid> {
        plan.graph().map(|compiled| (compiled, content))
    }

    #[allow(clippy::arc_with_non_send_sync)]
    fn extensions(&self, content: &Content, invocation: &Invocation) -> NodeHandlerExtensions {
        NodeHandlerExtensions {
            function_runtime: Default::default(),
            loader: self.loader.clone(),
            custom_node: self.adapter.clone(),
            http_handler: self.http_handler.clone(),
            dt_indexes: content.indexes.clone(),
            stripped_functions: content.stripped_functions.clone(),
            validator_cache: Arc::new(OnceCell::from(content.validator_cache.clone())),
            prepared: self.children.clone(),
            context: invocation.context.clone(),
            settings: invocation.settings,
            depth: 0,
        }
    }

    pub(crate) fn compile(&self) {
        if let Ok((compiled, _)) = Self::compiled(self.prepared()) {
            compiled.warm();
        }
    }

    pub(crate) fn plan_verdict(&self, columns: &Columns) -> Option<Result<(), String>> {
        let (compiled, _) = Self::compiled(self.prepared()).ok()?;
        Some(compiled.plan_verdict(columns))
    }

    pub(crate) fn degraded(&self) -> Option<Vec<(Arc<str>, Arc<str>)>> {
        let (compiled, _) = Self::compiled(self.prepared()).ok()?;
        Some(compiled.degraded())
    }

    pub(crate) fn compiled_verdict(&self) -> Option<Result<(), String>> {
        self.prepared().0.compiled_verdict()
    }
}
