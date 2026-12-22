use super::{
    host::Host,
    schedule::Cursor,
    transform::{scope, Item},
};
use crate::compiled::{
    compiler::{
        graph::{Op, Program, Step},
        Expr,
    },
    diagnostics, trace, Outcome,
};
use crate::{
    model::{DecisionNodeKind as Node, SwitchStatementHitPolicy},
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
    events: Vec<Value>,
    pending: trace::frontier::Frontier,
    error: Option<(Arc<str>, String)>,
}
impl Row {
    fn history(&self, p: &Program) -> Option<Variable> {
        if !p.history || !ZEN_CONFIG.nodes_in_context.load(Ordering::Relaxed) {
            return None;
        }
        let mut fields = zen_types::variable::VariableMap::with_capacity(p.steps.len());
        for (i, v) in self.cursor.values.iter().enumerate() {
            let Some(v) = v else { continue };
            let mut value = v.clone();
            if i == p.input {
                if let Some(parent) = &self.parent {
                    value = v.deep_clone();
                    value.dot_insert("$nodes", parent.clone());
                }
            }
            fields.insert(
                zen_types::symbol::Symbol::from(p.steps[i].node.name.as_ref()),
                value,
            );
        }
        Some(Variable::from_object(fields))
    }
}
impl Graph<'_> {
    pub(crate) async fn run(
        &self,
        inputs: Vec<Variable>,
        parents: Vec<Option<Variable>>,
        cx: &EvaluationContext,
    ) -> Vec<Outcome> {
        let p = self.program;
        if p.invalid.is_some() || self.depth >= self.options.max_depth {
            return inputs
                .iter()
                .map(|_| {
                    Err(p
                        .valid()
                        .err()
                        .map_or_else(|| Box::new(EvaluationError::DepthLimitExceeded), Into::into))
                })
                .collect();
        }
        let start = Instant::now();
        let mut rows: Vec<_> = inputs
            .into_iter()
            .enumerate()
            .map(|(i, input)| Row {
                cursor: Cursor::new(p),
                input,
                parent: parents.get(i).cloned().flatten(),
                error: None,
                events: vec![],
                pending: Default::default(),
            })
            .collect();
        let mut active = Vec::with_capacity(rows.len());
        let mut memo = super::transform::ChildMemo::default();
        while let Some(id) = rows.iter().find_map(|r| r.cursor.next) {
            active.clear();
            active.extend(
                rows.iter()
                    .enumerate()
                    .filter_map(|(i, r)| (r.cursor.next == Some(id)).then_some(i)),
            );
            let step = &p.steps[id];
            let trace = self.options.trace;
            let since = trace.then(Instant::now);
            let context = if active.len() == rows.len() {
                cx.clone()
            } else {
                cx.rows(&active)
            }
            .nested(step.label);
            let inputs: Vec<_> = active
                .iter()
                .map(|&i| {
                    if id == p.input {
                        rows[i].input.clone()
                    } else {
                        rows[i].cursor.read(p, id)
                    }
                })
                .collect();
            let mut snapshots =
                trace.then(|| {
                    active
                        .iter()
                        .zip(&inputs)
                        .map(|(&i, input)| {
                            let sources: Vec<_> = rows[i]
                                .cursor
                                .incoming(p, id)
                                .map(|j| p.steps[j].node.id.clone())
                                .collect();
                            // Input aliases may have been mutated by an earlier sibling.
                            // The trace refers to the request at the input node.
                            let value = match (sources.as_slice(), rows[i].pending.request()) {
                                ([id], Some((name, request)))
                                    if id.as_ref() == name && request.is_object() =>
                                {
                                    request.clone()
                                }
                                _ => input.to_value(),
                            };
                            let mut value = value;
                            if rows[i].cursor.incoming(p, id).any(|src| {
                                matches!(p.steps[src].node.kind, Node::CustomNode { .. })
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
            let history: Vec<_> = active.iter().map(|&i| rows[i].history(p)).collect();
            let results = match &step.op {
                Op::Input | Op::Output | Op::Host => {
                    self.boundary(step, &inputs, &history, &context).await
                }
                Op::Switch(tests) => {
                    let (items, choices) = switch(step, tests, &inputs, &history, &context, trace);
                    for (&row, choices) in active.iter().zip(&choices) {
                        rows[row].cursor.branch(p, id, choices);
                    }
                    items
                }
                _ => Box::pin(self.transform(step, &mut memo, &inputs, &history, &context)).await,
            };
            for (&i, item) in active.iter().zip(results) {
                let r = &mut rows[i];
                if let Some(since) = since {
                    let (before, sources) = snapshots.as_mut().unwrap().next().unwrap();
                    let mut after = item.value.to_value();
                    if matches!(&step.node.kind, Node::CustomNode { .. })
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
                        && step.transform.output_path != step.transform.input_field;
                    let compact = self.depth > 0
                        || !r.input.is_object()
                        || r.pending.rebuilt(&sources, &before);
                    let explicit = r.pending.input(&before, sources);
                    let mut event = trace::graph::event(
                        step,
                        &before,
                        &after,
                        &item,
                        since.elapsed(),
                        compact,
                        batch_input,
                    );
                    if let Some(value) = explicit {
                        event["input"] = value;
                    }
                    if let Some(request) = r.pending.request().map(|(_, value)| value) {
                        trace::graph::results(&mut event, request);
                    }
                    r.pending.push(step.node.id.clone(), after);
                    r.events.push(event);
                }
                if let Some(msg) = item.error {
                    r.error = Some((step.node.id.clone(), msg));
                    r.cursor.next = None;
                    continue;
                }
                r.cursor.values[id] = Some(item.value);
                r.cursor.advance(p, id);
                for &source in &p.versions[id].release {
                    if p.versions[source].lifetime == crate::compiled::access::Lifetime::LastRead {
                        r.cursor.values[source] = None;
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
                    .then(|| trace::document(cx, i, "graph", r.events));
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
        let schema = match &step.node.kind {
            Node::InputNode { content } => content.schema.as_ref(),
            Node::OutputNode { content } => content.schema.as_ref(),
            _ => None,
        };
        if schema.is_none() && !matches!(step.op, Op::Host) {
            return inputs
                .iter()
                .map(|v| {
                    let prepared = if matches!(step.op, Op::Input) {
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
            diagnostics::record("node boundary", 1, 0);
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
fn switch(
    step: &Step,
    tests: &[Option<Expr>],
    inputs: &[Variable],
    history: &[Option<Variable>],
    cx: &EvaluationContext,
    trace: bool,
) -> (Vec<Item>, Vec<Vec<Arc<str>>>) {
    let Node::SwitchNode { content } = &step.node.kind else {
        unreachable!()
    };
    let mut choices = vec![Vec::new(); inputs.len()];
    let scopes: Vec<_> = inputs
        .iter()
        .zip(history)
        .map(|(v, h)| scope(v.clone(), h.as_ref()))
        .collect();
    let mut live = super::indices(inputs.len());
    for (test, statement) in tests.iter().zip(content.statements.iter()) {
        if live.is_empty() {
            break;
        }
        if let Some(test) = test {
            super::evaluate(test, &scopes, &live, cx, |i, v| {
                if v.ok().and_then(|v| v.as_bool()) == Some(true) {
                    choices[i].push(statement.id.clone());
                }
            });
        } else {
            for &i in &live {
                choices[i].push(statement.id.clone());
            }
        }
        if content.hit_policy == SwitchStatementHitPolicy::First {
            live.retain(|&i| choices[i].is_empty());
        }
    }
    let items = inputs
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let mut item = Item::new(v.clone());
            if trace {
                item.facts["branches"] = serde_json::json!(choices[i]);
            }
            item
        })
        .collect();
    (items, choices)
}
