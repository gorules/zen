//! The field representation of a graph frame. A stage consumes the
//! versions named by its edges. Only the external view can escape by borrow.
use super::{transform::expression_error, Graph};
use crate::compiled::{
    access::{Fields, View},
    compiler::graph::{Op, Step},
    diagnostics, trace, ColumnarOutput, OutputColumn,
};
use crate::{
    model::{DecisionNodeKind, TransformExecutionMode},
    EvaluationError,
};
use std::{rc::Rc, sync::Arc, time::Instant};
use zen_expression::lane::{Column, Columns, Values};

impl Graph<'_> {
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub(crate) fn fields<'a>(
        &self,
        input: View<'_, 'a>,
        cx: &crate::compiled::pinning::Batch,
    ) -> Option<ColumnarOutput<'a>> {
        let p = self.program;
        let order = p.flow.as_ref()?;
        if self.depth >= self.options.max_depth || (self.depth > 0 && !p.pure) {
            return None;
        }
        let trace = self.options.trace;
        if trace && p.linear.is_none() {
            return None;
        }
        let n = input.len();
        let mut out = ColumnarOutput::empty(0, trace);
        out.rows = n;
        out.paths.laned = n;
        out.graph = true;
        let mut events = trace.then(|| vec![vec![]; n]);
        let mut slots: smallvec::SmallVec<[Option<Fields<'a>>; 8]> =
            (0..p.steps.len()).map(|_| None).collect();
        for &id in order {
            let step = &p.steps[id];
            let v = &p.versions[id];
            let clock = trace.then(Instant::now);
            if matches!(step.op, Op::Input | Op::Output) {
                if let Some(log) = &mut events {
                    for (row, list) in log.iter_mut().enumerate() {
                        if out.errors.get(row).is_none_or(Option::is_none) {
                            list.push(trace::graph::header(step, clock.unwrap().elapsed()));
                        }
                    }
                }
                if matches!(step.op, Op::Output) {
                    for &source in &v.inputs {
                        let fields = slots[source].take()?;
                        if out.columns.is_empty() {
                            out.columns = fields;
                        } else {
                            out.columns.extend(fields);
                        }
                    }
                }
                continue;
            }
            let frame;
            let view = if v.inputs == [p.input] {
                input
            } else {
                frame = crate::compiled::access::join(n, &slots, &v.inputs);
                View::Intermediate(&frame)
            };
            let mut next = if step.transform.execution_mode == TransformExecutionMode::Loop {
                let View::Columns(c) = view else {
                    return None;
                };
                self.list(step, c, cx)?
            } else {
                self.operation(step, view, cx)?
            };
            let first = out.errors.is_empty();
            if !first || trace {
                for (row, err) in next.errors.iter_mut().enumerate() {
                    if !first && out.errors[row].is_some() {
                        continue;
                    }
                    if let Some(log) = &mut events {
                        let sub = next.traces.as_mut().and_then(|t| t.0[row].take());
                        let mut event = trace::graph::fields(
                            step,
                            view,
                            &next.columns,
                            row,
                            sub,
                            err.as_deref(),
                            clock.unwrap().elapsed(),
                        );
                        if matches!(view,View::Records(values) if !values[row].is_object() && !values[row].is_array())
                        {
                            event["input"] = serde_json::json!({});
                        }
                        log[row].push(event);
                    }
                    if !first && err.is_some() {
                        out.errors[row] = err.take();
                    }
                }
            }
            if first {
                out.errors = next.errors;
            }
            if id == *order.last()? {
                out.columns = next.columns;
            } else {
                slots[id] = Some(next.columns);
            }
            for &source in &v.release {
                slots[source] = None;
            }
        }
        if let (Some(events), Some(traces)) = (events, &mut out.traces) {
            for (row, list) in events.into_iter().enumerate() {
                let doc = trace::document(cx, row, "graph", list);
                if let Some(EvaluationError::NodeError { trace, .. }) =
                    out.errors[row].as_mut().and_then(Rc::get_mut)
                {
                    *trace = Some(crate::Variable::from(doc.to_value()));
                }
                traces.0.push(Some(doc));
            }
        }
        Some(out)
    }
    fn operation<'a>(
        &self,
        step: &Step,
        input: View<'_, 'a>,
        cx: &crate::compiled::pinning::Batch,
    ) -> Option<ColumnarOutput<'a>> {
        match &step.op {
            Op::Project(expr) => {
                let projection = expr.projection.as_ref().ok()?;
                let mut out = ColumnarOutput::empty(input.len(), false);
                out.columns = projection.apply(
                    input,
                    &cx.operand(projection).nested(step.label),
                    |row, stage, _| {
                        out.errors[row]
                            .get_or_insert_with(|| failure(step, expression_error(expr, stage)));
                    },
                );
                Some(out)
            }
            Op::Call => {
                let DecisionNodeKind::DecisionNode { content } = &step.node.kind else {
                    return None;
                };
                let doc = self
                    .host
                    .loader
                    .load_sync(&content.key)?
                    .ok()?
                    .into_graph_arc()?;
                let child = self.host.cache.graph(&content.key, doc);
                let mut out = Graph {
                    program: &child,
                    depth: self.depth + 1,
                    ..*self
                }
                .fields(input, cx)?;
                for e in out.errors.iter_mut().flatten() {
                    *e = failure(step, e.to_string());
                }
                Some(out)
            }
            _ => None,
        }
    }
    fn list<'a>(
        &self,
        step: &Step,
        input: &Columns<'a>,
        cx: &crate::compiled::pinning::Batch,
    ) -> Option<ColumnarOutput<'a>> {
        let column = step.selector.as_ref()?.get(input)?;
        let Values::List { offsets, .. } = column.values else {
            return None;
        };
        let Column {
            values: Values::Struct { fields, len },
            validity: None,
        } = column.items()?
        else {
            return None;
        };
        if offsets.len() != input.rows + 1
            || offsets.first() != Some(&0)
            || len != *offsets.last()? as usize
            || offsets.windows(2).any(|w| w[0] > w[1])
        {
            return None;
        }
        let mut flat = Columns::with_capacity(len, fields.len());
        for &(key, data) in fields {
            flat = flat.column(key, data);
        }
        let mut child = self.operation(step, View::Columns(&flat), cx)?;
        diagnostics::record("bound list", input.rows, 0);
        diagnostics::record("child loop items", len, 0);
        let mut out = ColumnarOutput::empty(input.rows, false);
        for (row, pair) in offsets.windows(2).enumerate() {
            out.errors[row] = if !column.valid(row) {
                Some(failure(step, "Expected an array".to_string()))
            } else {
                child.errors[pair[0] as usize..pair[1] as usize]
                    .iter_mut()
                    .find_map(Option::take)
            };
        }
        let path = step
            .transform
            .output_path
            .clone()
            .unwrap_or_else(|| Arc::from(""));
        out.columns
            .push((path, OutputColumn::grouped(offsets, child)));
        Some(out)
    }
}
fn failure(step: &Step, message: String) -> Rc<EvaluationError> {
    Rc::new(EvaluationError::NodeError {
        node_id: step.node.id.clone(),
        trace: None,
        source: message.into(),
    })
}
