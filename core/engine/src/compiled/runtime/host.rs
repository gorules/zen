use super::{
    compiler, lane, Cell, Context, EvaluationError, Frame, Kind, Node, Note, Op, Variable,
};
use crate::decision_graph::cleaner::ZEN_RESERVED_PROPERTIES;
use crate::decision_graph::graph::handle_node;
use crate::nodes::{
    custom::CustomNodeHandler, input::InputNodeHandler, output::OutputNodeHandler, NodeContextBase,
    NodeContextConfig,
};
use compiler::Validation;
use std::cell::RefCell;
use zen_expression::lane::rows::BySlot;
use zen_expression::DateValue;

impl<'a> Frame<'a> {
    pub(super) async fn host(
        &mut self,
        node: &Node,
        rows: &[usize],
        depth: u8,
        cx: &mut Context<'_>,
    ) {
        let schema = match &node.op {
            Op::Input(schema) | Op::Output(schema) => schema.as_ref(),
            _ => None,
        };
        let mut rows = std::borrow::Cow::Borrowed(rows);
        if let Some(plan) = schema.and_then(|s| s.validation.as_ref()) {
            let mut odd = plan.exceptions(&self.data, node.input, &rows);
            if self.data.layout().references {
                odd = rows.to_vec()
            } else if matches!(node.op, Op::Input(_)) {
                odd.extend(self.data.dynamic(node.input, &rows));
                odd.sort_unstable();
                odd.dedup();
                rows.to_mut().retain(|r| odd.binary_search(r).is_err());
                self.date(node, plan, &rows, cx)
            }
            rows = odd.into()
        }
        if rows.is_empty() {
            return;
        }

        // Only an adapter can keep or change what it is given or answers.
        let references = self.data.layout().references;
        let foreign = matches!(node.op, Op::Custom) && !references;
        let own = |v: Variable| if foreign { v.deep_clone() } else { v };
        let trace = cx.options.trace;
        let details = |v: Option<Variable>| v.filter(|_| trace).map(|v| Note::Details(own(v)));
        let mut out = self.data.buffer();
        let dst = out.values();

        for &r in &*rows {
            cx.evaluation.enter(self.origin(r));
            let arg = node.each.map_or(node.arg, |e| e.item);
            let input = if foreign {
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
                value.map(own)
            } else {
                None
            };
            let extensions = cx.extensions(self.origin(r));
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
            let endless = references && ctx.input.endless();
            let endless = endless.then(|| EvaluationError::DepthLimitExceeded.to_string());
            let error = schema.and_then(|s| s.error.clone()).or(endless);
            let response = match &node.model.kind {
                _ if error.is_some() => ctx.error(error.unwrap_or_default()),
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
                    if foreign {
                        output = output.capture(Some(ZEN_RESERVED_PROPERTIES))
                    }
                    dst.push(output);
                    self.notes.extend(r, details(v.trace_data))
                }
                Err(e) => {
                    dst.push(Cell::Missing);
                    self.notes.extend(r, details(e.trace));
                    self.fail(r, node.error(e.source))
                }
            }
        }
        if node.input == node.value {
            self.data.recycle(out)
        } else {
            self.scatter(node.value, &rows, out)
        }
    }
    /// Hand on a valid input, with dates where its schema declares them.
    fn date(&mut self, node: &Node, plan: &Validation, rows: &[usize], cx: &Context) {
        if rows.is_empty() {
            return;
        }
        self.hand(node.value, node.input, rows);
        for &(from, to) in &plan.dates {
            let text = |&r: &usize| self.data.observe(from, r).text().is_some();
            let rows: Vec<_> = rows.iter().copied().filter(text).collect();
            self.write(to, &rows, |data, r| {
                let v = data.at(from, r);
                let date = v.text();
                let date = date.and_then(|v| DateValue::from_text(v, cx.evaluation.timezone));
                date.map_or(v, Cell::from)
            })
        }
    }
}
