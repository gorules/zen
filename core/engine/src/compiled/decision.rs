use super::{
    compiler::graph::{Op, Program},
    diagnostics::Paths,
    engine::Caches,
    pinning,
    runtime::{self, host::Host, Graph, Input},
    trace::api::testing,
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
            .field("steps", &self.program.steps.len())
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
        for step in &self.program.steps {
            if let crate::model::DecisionNodeKind::DecisionNode { content } = &step.node.kind {
                if let Some(Ok(doc)) = self.host.loader.load_sync(&content.key) {
                    if let Some(graph) = doc.into_graph_arc() {
                        self.host.cache.graph(&content.key, graph);
                    }
                }
            }
        }
    }
    pub async fn evaluate_pinned(&self, input: Variable, options: EvaluationOptions) -> Outcome {
        self.evaluate(
            Input::Records(&[input]),
            options,
            &pinning::single(&options),
        )
        .await
        .remove(0)
    }
    pub async fn evaluate_batch_pinned(
        &self,
        inputs: &[Variable],
        options: EvaluationOptions,
    ) -> Vec<Outcome> {
        self.evaluate(Input::Records(inputs), options, &pinning::batch(&options))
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
        for range in runtime::windows(input.len()) {
            let context = runtime::window_context(cx, &range);
            if let Input::Records(rows) = input {
                let start = std::time::Instant::now();
                if let Some(mut out) = graph.fields(
                    Input::Records(&rows[range.clone()]),
                    &pinning::Batch::ready(&context),
                ) {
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
            let values = range.map(|i| input.private(i)).collect();
            results.append(&mut Box::pin(graph.run(values, Vec::new(), &context)).await);
        }
        results
    }
    pub async fn evaluate_columns_pinned<'a>(
        &self,
        input: &'a Columns<'a>,
        options: EvaluationOptions,
    ) -> ColumnarOutput<'a> {
        let cx = pinning::batch(&options);
        if options.trace {
            testing::PLANNED.set(testing::PLANNED.get() + input.rows);
        }
        let graph = Graph {
            program: &self.program,
            host: &self.host,
            options,
            depth: 0,
            physical: true,
        };
        if let Some(out) = graph.fields(Input::Columns(input), &cx) {
            testing::GRAPHS.set(testing::GRAPHS.get() + 1);
            return out;
        }
        let results = self.evaluate(Input::Columns(input), options, &cx).await;
        let host = self.program.steps.iter().any(|s| matches!(s.op, Op::Host));
        let paths = Paths {
            laned: input.rows,
            hosted: if host { input.rows } else { 0 },
        };
        ColumnarOutput::from_results(results, options.trace, paths)
    }
}
