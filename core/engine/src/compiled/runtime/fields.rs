//! The field representation of a graph frame. A stage consumes the
//! versions named by its edges. Only the external view can escape by borrow.
use super::Graph;
use crate::compiled::{
    access::{Fields, View},
    compiler::graph::Stage as Step,
    diagnostics,
    program::{Instruction, Iteration, Port},
    trace, ColumnarOutput, OutputColumn,
};
use crate::EvaluationError;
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
        out.output = crate::compiled::output::Output::Merge;
        out.paths.laned = n;

        let mut events = trace.then(|| vec![vec![]; n]);
        let mut slots: smallvec::SmallVec<[Option<Fields<'a>>; 8]> =
            (0..p.code.steps.len()).map(|_| None).collect();
        for &id in order {
            let step = &p.code[id];
            let v = &step.access;
            let clock = trace.then(Instant::now);
            if matches!(step.op, Instruction::Bind(_)) {
                if let Some(log) = &mut events {
                    for (row, list) in log.iter_mut().enumerate() {
                        if out.errors.get(row).is_none_or(Option::is_none) {
                            list.push(trace::Event::empty(step, clock.unwrap().elapsed()));
                        }
                    }
                }
                if matches!(step.op, Instruction::Bind(Port::Output)) {
                    for &source in &v.inputs {
                        let fields = slots[source.0].take()?;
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
                frame = View::join(n, &slots, &v.inputs);
                View::Intermediate(&frame)
            };
            let mut next = if step.binding.transform.iteration == Iteration::Each {
                self.list(step, view, cx)?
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
                        let event = trace::Event::fields(
                            step,
                            view,
                            &next.columns,
                            row,
                            sub,
                            err.as_deref(),
                            clock.unwrap().elapsed(),
                        );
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
                slots[id.0] = Some(next.columns);
            }
            for &source in &v.release {
                slots[source.0] = None;
            }
        }
        if let (Some(events), Some(traces)) = (events, &mut out.traces) {
            for (row, list) in events.into_iter().enumerate() {
                let doc = trace::api::TraceDocument::graph(cx, row, list);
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
            Instruction::Assign(expr) => {
                let projection = expr.projection.as_ref().ok()?;
                let mut out = ColumnarOutput::empty(input.len(), false);
                out.columns = projection.apply(
                    input,
                    &cx.operand(projection).nested(step.label),
                    |row, stage, _| {
                        out.errors[row].get_or_insert_with(|| step.failure(expr.error(stage)));
                    },
                );
                Some(out)
            }
            Instruction::Call(key) => {
                let doc = self
                    .host
                    .loader
                    .load_sync(key.as_ref())?
                    .ok()?
                    .into_graph_arc()?;
                let child = self.host.cache.graph(key.as_ref(), doc);
                let mut out = Graph {
                    program: &child,
                    depth: self.depth + 1,
                    ..*self
                }
                .fields(input, cx)?;
                for e in out.errors.iter_mut().flatten() {
                    *e = step.failure(e.to_string());
                }
                Some(out)
            }
            _ => None,
        }
    }
    fn list<'a>(
        &self,
        step: &Step,
        view: View<'_, 'a>,
        cx: &crate::compiled::pinning::Batch,
    ) -> Option<ColumnarOutput<'a>> {
        let (input, parents) = match view {
            View::Columns(c) => (c, crate::compiled::Selection::All(c.rows)),
            View::Selected { view, rows } => match *view {
                View::Columns(c) => (c, rows),
                _ => return None,
            },
            _ => return None,
        };
        let column = step.binding.selector.as_ref()?.get(input)?;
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
        let group = super::iteration::Groups::new(offsets, parents)?;
        let items = View::from(&flat);
        let selected = if let Some(indices) = &group.indices {
            items.select(indices.as_slice().into())?
        } else {
            items
        };
        let mut child = self.operation(step, selected, cx)?;
        diagnostics::Diagnostics::record("bound list", parents.len(), 0);
        diagnostics::Diagnostics::record("child loop items", child.rows, 0);
        let mut out = ColumnarOutput::empty(parents.len(), false);
        for (row, pair) in group.offsets.windows(2).enumerate() {
            out.errors[row] = if !column.valid(parents.at(row)) {
                Some(step.failure("Expected an array".into()))
            } else {
                child.errors[pair[0] as usize..pair[1] as usize]
                    .iter_mut()
                    .find_map(Option::take)
            };
        }
        let column = OutputColumn::grouped(group.offsets, child);
        out.columns.push(match &step.binding.transform.output_path {
            Some(path) => column.at(path),
            None => (Arc::from(""), column),
        });
        Some(out)
    }
}
impl Step {
    fn failure(&self, message: String) -> Rc<EvaluationError> {
        Rc::new(EvaluationError::NodeError {
            node_id: self.binding.id.clone(),
            trace: None,
            source: message.into(),
        })
    }
}
