use super::{
    compiler::graph::GraphPlan as Program,
    diagnostics::Paths,
    engine::Caches,
    pinning,
    program::Instruction,
    runtime::{host::Host, Graph, Input},
    trace::api::counters as testing,
    ColumnarOutput, Outcome,
};
use crate::{
    columns::Columns,
    loader::DynamicLoader,
    model::GraphContent,
    nodes::{custom::DynamicCustomNode, function::http_handler::DynamicHttpHandler},
    EvaluationOptions, Variable,
};
use std::sync::Arc;
use zen_expression::context::EvaluationContext;
pub(crate) struct CompiledDecision {
    pub(super) program: Arc<Program>,
    pub(super) host: Host,
}
impl std::fmt::Debug for CompiledDecision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledDecision")
            .field("steps", &self.program.code.steps.len())
            .finish()
    }
}
impl CompiledDecision {
    pub fn new(
        content: Arc<GraphContent>,
        loader: DynamicLoader,
        adapter: DynamicCustomNode,
        http: DynamicHttpHandler,
        cache: Arc<Caches>,
    ) -> Self {
        Self {
            program: Arc::new(Program::compile(content)),
            host: Host {
                loader,
                adapter,
                http,
                cache,
            },
        }
    }
    pub fn compile(&self) {
        // Construction lowers the graph eagerly. Preload synchronous children
        // without retaining an evaluation snapshot of a mutable loader.
        for step in &self.program.code.steps {
            if let Instruction::Call(key) = &step.op {
                if let Some(Ok(doc)) = self.host.loader.load_sync(key.as_ref()) {
                    if let Some(graph) = doc.into_graph_arc() {
                        self.host.cache.graph(key.as_ref(), graph);
                    }
                }
            }
        }
    }
    pub async fn evaluate_pinned(&self, input: Variable, options: EvaluationOptions) -> Outcome {
        self.evaluate(Input::from(&input), options, &options.single())
            .await
            .remove(0)
    }
    pub async fn evaluate_batch_pinned(
        &self,
        inputs: &[Variable],
        options: EvaluationOptions,
    ) -> Vec<Outcome> {
        self.evaluate(
            Input::from(inputs),
            options,
            &pinning::Batch::from(&options),
        )
        .await
    }
    async fn evaluate(
        &self,
        input: Input<'_>,
        options: EvaluationOptions,
        cx: &EvaluationContext,
    ) -> Vec<Outcome> {
        testing::GRAPHS.set(testing::GRAPHS.get() + 1);
        let graph = Graph {
            program: &self.program,
            host: &self.host,
            options,
            depth: 0,
            physical: matches!(input, Input::Columns(_)),
        };
        let mut results = Vec::with_capacity(input.len());
        for range in input.windows() {
            let context = crate::compiled::Selection::from(range.clone()).context(cx);
            if !matches!(input, Input::Columns(_) | Input::Intermediate(_)) {
                let start = std::time::Instant::now();
                if let Some(mut out) =
                    graph.fields(input.slice(range.clone()), &pinning::Batch::ready(&context))
                {
                    let performance = format!("{:.1?}", start.elapsed());
                    for i in 0..out.rows {
                        results.push(match out.errors[i].take() {
                            Some(error) => Err(Box::new(
                                std::rc::Rc::try_unwrap(error).expect("owned row fault"),
                            )),
                            None => Ok(crate::DecisionGraphResponse {
                                performance: performance.clone(),
                                result: out.row(i),
                                trace: out
                                    .traces
                                    .as_mut()
                                    .and_then(|t| t.0[i].take())
                                    .map(crate::EvaluationTrace::V1),
                            }),
                        });
                    }
                    continue;
                }
            }
            results.append(&mut Box::pin(graph.run(input.slice(range), &context)).await);
        }
        results
    }
    pub async fn evaluate_columns_pinned<'a>(
        &self,
        input: &'a Columns<'a>,
        options: EvaluationOptions,
    ) -> ColumnarOutput<'a> {
        self.execute(Input::from(input), options).await
    }
    async fn execute<'a>(
        &self,
        input: Input<'a>,
        options: EvaluationOptions,
    ) -> ColumnarOutput<'a> {
        let cx = pinning::Batch::from(&options);
        if options.trace {
            testing::PLANNED.set(testing::PLANNED.get() + input.len());
        }
        let graph = Graph {
            program: &self.program,
            host: &self.host,
            options,
            depth: 0,
            physical: matches!(input, Input::Columns(_)),
        };
        if let Some(out) = graph.fields(input, &cx) {
            testing::GRAPHS.set(testing::GRAPHS.get() + 1);
            return out;
        }
        let results = self.evaluate(input, options, &cx).await;
        let host = self.program.hosted;
        let paths = Paths {
            laned: input.len(),
            hosted: if host { input.len() } else { 0 },
        };
        ColumnarOutput::from_results(results, options.trace, paths)
    }
}

impl crate::Decision {
    /// Evaluate a borrowed batch. The returned columns can borrow its buffers.
    pub async fn evaluate_view<'a>(
        &self,
        input: super::View<'a, 'a>,
        options: EvaluationOptions,
    ) -> ColumnarOutput<'a> {
        if self.version() == super::EngineVersion::V2 {
            return self.compiled().execute(input, options).await;
        }
        let mut results = Vec::with_capacity(input.len());
        for i in 0..input.len() {
            results.push(self.evaluate_with_opts(input.materialize(i), options).await)
        }
        ColumnarOutput::interpreted(results, options.trace)
    }
}
