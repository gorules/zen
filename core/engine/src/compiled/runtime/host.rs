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
        let schema = match &node.op {
            Op::Schema(schema) => Some(schema),
            _ => None,
        };
        let exceptions = if let Some(plan) = schema.and_then(|s| s.validation.as_ref()) {
            let input = matches!(node.model.kind, Kind::InputNode { .. });
            let fallback = plan.exceptions(&self.data, node.input, input, rows);
            if input && fallback.len() != rows.len() {
                if let Some(c) = self.data.input(node.input) {
                    self.data.bind(node.value, c)
                } else {
                    self.write(node.value, rows, |data, r| data.at(node.input, r))
                }
            }
            Some(fallback)
        } else if let Op::Function(script) = &node.op {
            self.javascript(node, script, rows, obs.as_deref_mut(), cx)
        } else {
            None
        };
        let rows = exceptions.as_deref().unwrap_or(rows);
        if rows.is_empty() {
            return;
        }

        let mut out = self.data.buffer();
        let dst = out.values();

        for &r in rows {
            let arg = node.each.unwrap_or(node.arg);
            let detach = matches!(node.op, Op::Custom);
            let input = if detach {
                self.data.detached(arg, r)
            } else {
                self.data.at(arg, r).materialize()
            };
            let nodes = if let Some(history) = cx
                .history
                .filter(|_| node.needs_history && schema.is_none())
            {
                let whole = Default::default();
                let value = history.read(&self.data, r, &[], lane::Projection::Value, &whole);
                cx.observe(|d| d.histories += whole.get());
                value.map(|v| if detach { v.deep_clone() } else { v })
            } else {
                None
            };
            let extensions = cx.request.clone().unwrap_or_else(|| cx.fresh());
            cx.observe(|d| {
                if schema.is_some() {
                    d.validation_fallbacks += 1;
                    d.records += 1
                }
                d.runtimes += usize::from(
                    matches!(
                        &node.model.kind,
                        Kind::FunctionNode {
                            content: crate::model::FunctionNodeContent::Version2(_)
                        }
                    ) && !extensions.function_runtime.initialized(),
                )
            });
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
                    validation_salt: schema.map_or(0, |s| s.salt),
                    ..Default::default()
                },
                trace: cx.options.trace.then(|| RefCell::new(Variable::Null)),
            };
            let error = schema.and_then(|s| s.error.clone());
            let response = match &node.model.kind {
                _ if error.is_some() => ctx.error(error.unwrap_or_default()),
                Kind::FunctionNode {
                    content: crate::model::FunctionNodeContent::Version2(content),
                } => {
                    let mut loaded = false;
                    let result = crate::nodes::function::v2::FunctionV2NodeHandler
                        .execute(
                            crate::nodes::NodeContext::from_base(ctx, content.clone()),
                            match &node.op {
                                Op::Function(script) => script.bytecode.as_deref(),
                                _ => None,
                            },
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
            self.scatter(node.value, rows, out)
        }
    }
}
