use super::{compile::Plan, Policy, ResultRow};
use crate::compiled::{
    access::Input,
    diagnostics,
    trace::{self, api::PolicyTrace},
    ColumnarOutput, OutputColumn,
};
use crate::policy::{EvaluationError, EvaluationResult};
use std::{rc::Rc, time::Instant};
use zen_expression::{
    context::EvaluationContext,
    lane::{Columns, Fault},
    IsolateError, Variable,
};

impl Policy {
    fn fault(&self, plan: &Plan, stage: usize, fault: Fault) -> EvaluationError {
        let step = &self.code[plan.order[stage.min(plan.order.len() - 1)]];
        let crate::compiled::program::Instruction::Assign(a) = &step.op else {
            unreachable!()
        };
        step.error(
            &a.fields[0].value,
            IsolateError::VMError { source: fault.vm() },
        )
    }
    fn document(
        &self,
        plan: &Plan,
        cx: &EvaluationContext,
        fields: &[(std::sync::Arc<str>, OutputColumn)],
        row: usize,
    ) -> trace::api::TraceDocument {
        let events = plan
            .order
            .iter()
            .zip(fields)
            .map(|(&id, (path, col))| {
                let step = &self.code[id];
                trace::PolicyEvents::expression(self, step, path, col.value(row).to_value())
            })
            .collect();
        trace::api::TraceDocument::policy(cx, row, events)
    }
    pub(super) fn records(
        &self,
        plan: &Plan,
        values: Input,
        cx: &EvaluationContext,
        trace: bool,
    ) -> Option<Vec<ResultRow>> {
        let projection = plan.projection.as_ref()?;
        let start = Instant::now();
        let mut stores = Vec::with_capacity(values.len());
        let mut errors = Vec::with_capacity(values.len());
        let requests = values.bind(&self.code.inputs);
        for i in 0..values.len() {
            match self.prepare(requests.materialize(i), plan) {
                Ok(v) => {
                    stores.push(crate::compiled::access::Isolation::zoned(&v, cx).unwrap_or(v));
                    errors.push(None);
                }
                Err(e) => {
                    stores.push(Variable::Null);
                    errors.push(Some(e));
                }
            }
        }
        let fields = projection.records(&stores, cx, |row, stage, fault| {
            errors[row].get_or_insert_with(|| self.fault(plan, stage, fault));
        });
        Some(
            stores
                .into_iter()
                .enumerate()
                .map(|(i, store)| {
                    if let Some(error) = errors[i].take() {
                        return Err(error);
                    }
                    let trace = trace.then(|| PolicyTrace::V1(self.document(plan, cx, &fields, i)));
                    for (path, (_, col)) in plan.writes.iter().zip(&fields) {
                        path.publish(&store, col.value(i))
                    }
                    Ok(EvaluationResult {
                        output: store,
                        trace,
                        duration: start.elapsed(),
                    })
                })
                .collect(),
        )
    }
    pub(super) fn columns<'a>(
        &self,
        input: &Columns<'a>,
        rows: crate::compiled::Selection<'a>,
        cx: &EvaluationContext,
        trace: bool,
    ) -> Option<ColumnarOutput<'a>> {
        let plan = &self.default;
        let projection = plan.projection.as_ref()?;
        let layout = projection.bind(input);
        if layout.overlap {
            return None;
        }
        let mut out = ColumnarOutput::empty(rows.len(), trace);
        let mut converted = vec![];
        let sites = self.validation_sites(&layout);
        let uniform = self.checked_layout(input, &layout, sites, rows);
        if !uniform || sites.iter().any(|&i| input[i].1.validity.is_some()) {
            for (row, source) in rows.into_iter().enumerate() {
                if uniform && sites.iter().all(|&i| input[i].1.valid(source)) {
                    continue;
                }
                diagnostics::Diagnostics::record("validate row", 1, 0);
                let record = layout.schema.row(input, source, None);
                if self.source.input_schema.convert_dates(&record).is_some() {
                    converted.push((row, record));
                } else if let Err(e) = self.prepare(record, plan) {
                    out.errors[row] = Some(Rc::new(crate::EvaluationError::Policy(e)));
                }
            }
        }
        let mut destinations = Vec::with_capacity(input.len() + projection.keys.len());
        destinations.extend(
            layout
                .schema
                .0
                .iter()
                .zip(input.iter())
                .map(|((name, _), &(_, c))| (name.key.clone(), OutputColumn::borrow(c, rows))),
        );
        out.columns = projection.columns(
            input,
            &layout,
            destinations,
            cx,
            rows,
            |row, stage, fault| {
                out.errors[row].get_or_insert_with(|| {
                    Rc::new(crate::EvaluationError::Policy(
                        self.fault(plan, stage, fault),
                    ))
                });
            },
        );
        let fields = &mut out.columns[input.len()..];
        if let Some(logs) = &mut out.traces {
            logs.0.extend((0..rows.len()).map(|i| {
                out.errors[i]
                    .is_none()
                    .then(|| self.document(plan, cx, fields, i))
            }));
        }
        // A declared date may convert a string in a single row. Rebind only
        // that request. Other rows keep their native values and errors.
        let mut corrections = Vec::new();
        for (row, record) in converted {
            diagnostics::Diagnostics::record("date row", 1, 0);
            match self
                .records(plan, Input::from(&record), &cx.at(row), trace)?
                .pop()?
            {
                Ok(result) => {
                    out.errors[row] = None;
                    for (key, (_, col)) in plan.writes.iter().zip(fields.iter_mut()) {
                        col.correct(row, key.get(&result.output).unwrap_or_default());
                    }
                    if let Some(logs) = &mut out.traces {
                        logs.0[row] = result.trace.and_then(|t| t.as_v1().cloned());
                    }
                    corrections.push((row, result.output));
                }
                Err(e) => {
                    if let Some(logs) = &mut out.traces {
                        logs.0[row] = None;
                    }
                    out.errors[row] = Some(Rc::new(crate::EvaluationError::Policy(e)));
                }
            }
        }
        out.paths.laned = fields.len();
        out.output = crate::compiled::output::Output::Overlay {
            rows,
            schema: layout.schema.clone(),
            corrections,
        };
        Some(out)
    }
}
