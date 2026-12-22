use super::{
    frame::{Destination, Frame},
    host::Host,
    schedule::Cursor,
    transform::Item,
};
use crate::compiled::{
    compiler::graph::{GraphPlan as Program, Stage as Step},
    diagnostics,
    program::{HostCall, Instruction, Port},
    trace, Outcome,
};
use crate::{
    DecisionGraphResponse, EvaluationError, EvaluationOptions, EvaluationTrace, Variable,
    ZEN_CONFIG,
};
use serde_json::Value;
use std::{
    sync::{atomic::Ordering, Arc},
    time::Instant,
};
use zen_expression::context::EvaluationContext;

#[derive(Clone, Copy)]
pub(crate) struct Graph<'a> {
    pub program: &'a Program,
    pub host: &'a Host,
    pub options: EvaluationOptions,
    pub depth: u8,
    pub physical: bool,
}
struct Row {
    cursor: Cursor,
    input: Variable,
    parent: Option<Variable>,
    events: Vec<trace::Event>,
    error: Option<(Arc<str>, String)>,
}
impl Row {
    fn history(&self, p: &Program) -> Option<Variable> {
        if !p.history || !ZEN_CONFIG.nodes_in_context.load(Ordering::Relaxed) {
            return None;
        }
        let mut fields = zen_types::variable::VariableMap::with_capacity(p.code.steps.len());
        for (i, v) in self.cursor.values.iter().enumerate() {
            let Some(v) = v else { continue };
            let mut value = v.clone();
            if i == p.input.0 {
                if let Some(parent) = &self.parent {
                    value = v.deep_clone();
                    value.dot_insert("$nodes", parent.clone());
                }
            }
            fields.insert(
                zen_types::symbol::Symbol::from(p.code.steps[i].binding.name.as_ref()),
                value,
            );
        }
        Some(Variable::from_object(fields))
    }
}
impl Graph<'_> {
    pub(crate) async fn run(
        &self,
        inputs: crate::compiled::View<'_, '_>,
        cx: &EvaluationContext,
    ) -> Vec<Outcome> {
        let p = self.program;
        if p.invalid.is_some() || self.depth >= self.options.max_depth {
            return (0..inputs.len())
                .map(|_| {
                    Err(p
                        .valid()
                        .err()
                        .map_or_else(|| Box::new(EvaluationError::DepthLimitExceeded), Into::into))
                })
                .collect();
        }
        let start = Instant::now();
        let requests = inputs.bind(&p.code.inputs);
        let mut rows: Vec<_> = (0..inputs.len())
            .map(|i| {
                let (input, parent) = requests.receiver(i);
                Row {
                    cursor: Cursor::new(p),
                    input,
                    parent,
                    error: None,
                    events: vec![],
                }
            })
            .collect();
        let mut memo = super::transform::ChildMemo::default();
        while let Some(id) = rows.iter().find_map(|r| r.cursor.next) {
            let mut subset = crate::compiled::access::Active::new(rows.len());
            subset.retain(|i| rows[i].cursor.next == Some(id));
            let active = subset.selection();
            let step = &p.code[id];
            let trace = self.options.trace;
            let since = trace.then(Instant::now);
            let context = active.context(cx).nested(step.label);
            let inputs: Vec<_> = active
                .into_iter()
                .map(|i| {
                    if id == p.input {
                        rows[i].input.clone()
                    } else {
                        rows[i].cursor.read(p, id)
                    }
                })
                .collect();
            let mut snapshots = trace.then(|| {
                active
                    .into_iter()
                    .zip(&inputs)
                    .map(|(i, input)| {
                        let sources: Vec<_> = rows[i]
                            .cursor
                            .incoming(p, id)
                            .map(|j| p.code[j].binding.id.clone())
                            .collect();
                        // Input aliases may have been mutated by an earlier sibling.
                        // The trace refers to the request at the input node.
                        let value = match (
                            sources.as_slice(),
                            rows[i].events.first().and_then(trace::Event::request),
                        ) {
                            ([id], Some((name, request)))
                                if id.as_ref() == name && request.is_object() =>
                            {
                                request.clone()
                            }
                            _ => input.to_value(),
                        };
                        let mut value = value;
                        if rows[i].cursor.incoming(p, id).any(|src| {
                            matches!(p.code[src].op, Instruction::Host(HostCall::Custom(_)))
                        }) {
                            if let Some(obj) = value.as_object_mut() {
                                if obj.get("$nodes").is_some_and(Value::is_object) {
                                    obj.remove("$nodes");
                                }
                            }
                        }
                        (value, sources)
                    })
                    .collect::<Vec<_>>()
                    .into_iter()
            });
            let history: Vec<_> = active.into_iter().map(|i| rows[i].history(p)).collect();
            let results = match &step.op {
                Instruction::Bind(_) | Instruction::Host(_) => {
                    self.boundary(step, &inputs, &history, &context).await
                }
                Instruction::Switch(switch) if step.routes() => {
                    let mut scopes: Vec<_> = inputs
                        .iter()
                        .zip(&history)
                        .map(|(v, h)| Item::scope(v.clone(), h.as_ref()))
                        .collect();
                    let mut routes = vec![crate::compiled::program::Routes::new(); inputs.len()];
                    step.op.execute(
                        &mut Frame {
                            scopes: &mut scopes,
                            cx: &context,
                            trace,
                        },
                        Destination::Route(&mut routes),
                    );
                    active
                        .into_iter()
                        .zip(routes)
                        .zip(inputs)
                        .map(|((row, selected), value)| {
                            rows[row].cursor.branch(p, id, &selected);
                            let mut item = Item::new(value);
                            if trace {
                                item.facts = trace::Facts::Branches(
                                    selected
                                        .iter()
                                        .filter_map(|&i| switch.rules[i].id.clone())
                                        .collect(),
                                );
                            }
                            item
                        })
                        .collect()
                }
                _ => Box::pin(self.transform(step, &mut memo, &inputs, &history, &context)).await,
            };
            for (i, mut item) in active.into_iter().zip(results) {
                let r = &mut rows[i];
                if let Some(since) = since {
                    let (before, sources) = snapshots.as_mut().unwrap().next().unwrap();
                    let mut after = item.value.to_value();
                    if matches!(step.op, Instruction::Host(HostCall::Custom(_)))
                        && before.get("$nodes").is_none()
                    {
                        if let Some(obj) = after.as_object_mut() {
                            if obj.get("$nodes").is_some_and(Value::is_object) {
                                obj.remove("$nodes");
                            }
                        }
                    }
                    let batch_input = cx.is_batch()
                        && r.events.len() == 1
                        && step.binding.transform.output_path.as_ref().map(|p| &p.key)
                            != step.binding.transform.input_field.as_ref();
                    let compact = self.depth > 0 || !r.input.is_object();
                    r.events.push(trace::Event::record(
                        step,
                        since.elapsed(),
                        std::mem::take(&mut item.facts),
                        item.error.clone(),
                        before,
                        after,
                        sources,
                        compact,
                        batch_input,
                    ));
                }
                if let Some(msg) = item.error {
                    r.error = Some((step.binding.id.clone(), msg));
                    r.cursor.next = None;
                    continue;
                }
                r.cursor.values[id.0] = Some(item.value);
                r.cursor.advance(p, id);
                for &source in &p.code[id].access.release {
                    if p.code[source].access.lifetime == crate::compiled::access::Lifetime::LastRead
                    {
                        r.cursor.values[source.0] = None;
                    }
                }
            }
        }
        let performance = format!("{:.1?}", start.elapsed());
        rows.into_iter()
            .enumerate()
            .map(|(i, r)| {
                let trace = self
                    .options
                    .trace
                    .then(|| trace::api::TraceDocument::graph(cx, i, r.events));
                if let Some((node_id, error)) = r.error {
                    return Err(Box::new(EvaluationError::NodeError {
                        node_id,
                        source: error.into(),
                        trace: trace.map(|d| Variable::from(d.to_value())),
                    }));
                }
                let result = r.cursor.finish(p);
                if self.depth == 0 {
                    crate::decision_graph::cleaner::VariableCleaner::new().clean(&result);
                }
                Ok(DecisionGraphResponse {
                    performance: performance.clone(),
                    result,
                    trace: trace.map(EvaluationTrace::V1),
                })
            })
            .collect()
    }
    async fn boundary(
        &self,
        step: &Step,
        inputs: &[Variable],
        history: &[Option<Variable>],
        cx: &EvaluationContext,
    ) -> Vec<Item> {
        let schema = step.binding.schema.as_ref();
        if schema.is_none() && !matches!(step.op, Instruction::Host(_)) {
            return inputs
                .iter()
                .map(|v| {
                    let prepared = if matches!(step.op, Instruction::Bind(Port::Input)) {
                        crate::nodes::input::dates::DeclaredDates::prepare(v, None)
                    } else {
                        None
                    };
                    Item::new(prepared.unwrap_or_else(|| v.clone()))
                })
                .collect();
        }
        let resolved = match self
            .host
            .schema(self.program, step, schema, self.physical)
            .await
        {
            Ok(pair) => pair,
            Err(e) => return inputs.iter().map(|_| Item::fail(&e)).collect(),
        };
        let mut out = Vec::with_capacity(inputs.len());
        for (i, v) in inputs.iter().enumerate() {
            diagnostics::Diagnostics::record("node boundary", 1, 0);
            out.push(
                self.host
                    .invoke(
                        self.program,
                        step,
                        v.clone(),
                        history[i].clone(),
                        &cx.at(i),
                        self.options,
                        self.depth,
                        resolved.as_ref(),
                    )
                    .await,
            );
        }
        out
    }
}
