use super::*;
use crate::decision_graph::cleaner::ZEN_RESERVED_PROPERTIES;
use crate::decision_graph::graph::handle_node;
use crate::nodes::{
    custom::CustomNodeHandler,
    function::{v2::FunctionV2NodeHandler, FunctionNodeHandler},
    input::InputNodeHandler,
    output::OutputNodeHandler,
    NodeContext, NodeContextBase, NodeContextConfig,
};
use std::cell::RefCell;

impl<'a> Frame<'a> {
    pub(super) async fn host(
        &mut self,
        node: &Node,
        rows: &[usize],
        depth: u8,
        cx: &mut Context<'_>,
    ) {
        let (schema, script) = match &node.op {
            Op::Input(schema) | Op::Output(schema) => (schema.as_ref(), None),
            Op::Function(script) => (None, Some(script)),
            _ => (None, None),
        };
        let exceptions = if let Some(plan) = schema.and_then(|s| s.validation.as_ref()) {
            let input = matches!(node.op, Op::Input(_));
            let fallback = plan.exceptions(&self.data, node.input, input, rows);
            if input && fallback.len() != rows.len() {
                if let Some(c) = self.data.input(node.input) {
                    self.data.bind(node.value, c)
                } else {
                    self.write(node.value, rows, |data, r| data.at(node.input, r))
                }
            }
            Some(fallback)
        } else {
            script.and_then(|s| self.javascript(node, s, rows, cx))
        };
        let rows = exceptions.as_deref().unwrap_or(rows);
        if rows.is_empty() {
            return;
        }

        let mut out = self.data.buffer();
        let dst = out.values();

        for &r in rows {
            cx.evaluation.enter(self.origin(r));
            let arg = node.each.map_or(node.arg, |e| e.item);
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
                    let ctx = NodeContext::from_base(ctx, content.clone());
                    let code = script.and_then(|s| s.bytecode.as_deref());
                    let shared = match script.zip(code) {
                        Some((script, code)) if cx.request.is_none() => {
                            script.sharing.attempt(&ctx, code).await
                        }
                        _ => None,
                    };
                    if let Some(response) = shared {
                        ctx.trace(|t| t.log = response.logs);
                        ctx.success(response.data)
                    } else {
                        let mut loaded = false;
                        let created = !ctx.extensions.function_runtime.initialized();
                        cx.observe(|d| d.runtimes += usize::from(created));
                        let result = FunctionV2NodeHandler.execute(ctx, code, &mut loaded).await;
                        cx.observe(|d| d.bytecode_loads += usize::from(loaded));
                        result
                    }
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
                    let mut output = Cell::from(v.output);
                    if detach {
                        output = output.capture(Some(ZEN_RESERVED_PROPERTIES))
                    }
                    dst.push(output);
                    let details = v.trace_data.filter(|_| cx.options.trace);
                    self.notes.extend(r, details.map(Note::Details))
                }
                Err(e) => {
                    dst.push(Cell::Missing);
                    let details = e.trace.filter(|_| cx.options.trace);
                    self.notes.extend(r, details.map(Note::Details));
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
