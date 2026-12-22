use super::*;
use crate::decision_graph::graph::handle_node;
use crate::nodes::{
    custom::CustomNodeHandler, function::FunctionNodeHandler, input::InputNodeHandler,
    output::OutputNodeHandler, NodeContextBase, NodeContextConfig,
};
use std::cell::RefCell;

impl<'a> Frame<'a> {
    pub(super) async fn host(
        &mut self,
        node: &Node,
        rows: &[usize],
        depth: u8,
        mut obs: Option<&mut [Observation]>,
        cx: &mut Context<'_>,
    ) {
        let schema = matches!(
            node.model.kind,
            Kind::InputNode { .. } | Kind::OutputNode { .. }
        );
        let exceptions = if let Some(plan) = &node.validation {
            let input = matches!(node.model.kind, Kind::InputNode { .. });
            let fallback = plan.exceptions(&self.data, node.input, input, rows);
            cx.observe(|d| d.validated += rows.len() - fallback.len());
            if input && fallback.len() != rows.len() {
                if let Some(c) = self.data.input(node.input) {
                    self.data.bind(node.value, c)
                } else {
                    self.write(node.value, rows, cx, |data, r| data.at(node.input, r))
                }
            }
            Some(fallback)
        } else {
            self.javascript(node, rows, obs.as_deref_mut(), cx)
        };
        let rows = exceptions.as_deref().unwrap_or(rows);
        if rows.is_empty() {
            return;
        }

        let mut out = self.data.buffer();
        let dst = out.values();

        for &r in rows {
            let arg = node.each.unwrap_or(node.arg);
            let input = self.data.at(arg, r).materialize();
            let nodes = if let Some(history) = cx.history.filter(|_| node.needs_history && !schema)
            {
                let counts = history::Counts::default();
                let value = history.read(&self.data, r, &[], lane::Projection::Value, &counts);
                counts.report(cx);
                value
            } else {
                None
            };
            let extensions = cx.request.clone().unwrap_or_else(|| cx.fresh());
            if let Some(d) = &mut cx.metrics {
                d.hosts += 1;
                if schema {
                    d.validation_fallbacks += 1;
                    d.records += 1
                }
                if matches!(
                    &node.model.kind,
                    Kind::FunctionNode {
                        content: crate::model::FunctionNodeContent::Version2(_)
                    }
                ) {
                    if !extensions.function_runtime.initialized() {
                        d.runtimes += 1;
                        d.contexts += 1
                    }
                    d.modules += 1;
                    d.isolated_rows += 1;
                    d.handlers += 1;
                }
            }
            let ctx = NodeContextBase {
                id: node.model.id.clone(),
                name: node.model.name.clone(),
                input,
                nodes,
                extensions,
                iteration: depth,
                config: NodeContextConfig {
                    max_depth: cx.options.max_depth,
                    trace: cx.options.trace,
                    validation_salt: node.schema_salt,
                    ..Default::default()
                },
                trace: cx.options.trace.then(|| RefCell::new(Variable::Null)),
            };
            let response = match &node.model.kind {
                Kind::InputNode { .. } | Kind::OutputNode { .. } if node.schema_error.is_some() => {
                    ctx.error(node.schema_error.clone().unwrap_or_default())
                }
                Kind::FunctionNode {
                    content: crate::model::FunctionNodeContent::Version2(content),
                } => {
                    let mut loaded = false;
                    let result = crate::nodes::function::v2::FunctionV2NodeHandler
                        .execute(
                            crate::nodes::NodeContext::from_base(ctx, content.clone()),
                            node.bytecode.as_deref(),
                            &mut loaded,
                        )
                        .await;
                    cx.observe(|d| d.bytecode_loads += usize::from(loaded));
                    result
                }
                Kind::FunctionNode { content } => {
                    handle_node(ctx, content.clone(), FunctionNodeHandler).await
                }
                Kind::CustomNode { content } => {
                    handle_node(ctx, content.clone(), CustomNodeHandler).await
                }
                Kind::InputNode { content } => {
                    handle_node(ctx, content.clone(), InputNodeHandler).await
                }
                Kind::OutputNode { content } => {
                    handle_node(ctx, content.clone(), OutputNodeHandler).await
                }
                _ => unreachable!(),
            };
            match response {
                Ok(v) => {
                    dst.push(v.output.into());
                    if let Some(events) = obs.as_deref_mut() {
                        events[r].details = v.trace_data
                    }
                }
                Err(e) => {
                    dst.push(Cell::Missing);
                    if let Some(events) = obs.as_deref_mut() {
                        events[r].details = e.trace
                    }
                    self.fail(r, node.error(e.source))
                }
            }
        }
        if node.input == node.value {
            self.data.recycle(out)
        } else {
            self.scatter(node.value, rows, out, cx)
        }
    }
}
