use super::{
    compile::{Block, Entity, Plan},
    Policy, ResultRow,
};
use crate::compiled::trace::{api::TraceDocument, policy::Execution, PolicyEvents};
use crate::{
    compiled::{
        program::{Id, Instruction, Iteration},
        runtime::{
            frame::{Change, Destination, Frame},
            iteration::{Instance, Instances},
            Input,
        },
        trace::api::PolicyTrace,
        Selection,
    },
    policy::{
        evaluator::{InstanceSlot, PhaseScope},
        EvaluationError, EvaluationResult,
    },
};
use std::{rc::Rc, sync::Arc, time::Instant};
use zen_expression::{context::EvaluationContext, Scope, Variable};
struct Row {
    null_roots: Vec<Arc<str>>,
    store: Variable,
    seen: Vec<bool>,
    error: Option<EvaluationError>,
    events: Vec<PolicyEvents>,
}
struct Batch<'a> {
    policy: &'a Policy,
    rows: Vec<Row>,
    cx: &'a EvaluationContext,
    trace: bool,
    extras: bool,
}
impl Policy {
    pub(crate) fn run(
        &self,
        input: Input<'_>,
        goals: &[Arc<str>],
        cx: &EvaluationContext,
        trace: bool,
        extras: bool,
    ) -> Vec<ResultRow> {
        let custom;
        let plan = if goals.is_empty() {
            &self.default
        } else {
            match self.requested(goals) {
                Ok(p) => {
                    custom = p;
                    custom.as_ref()
                }
                Err(EvaluationError::GoalNotFound(g)) => {
                    return (0..input.len())
                        .map(|_| Err(EvaluationError::GoalNotFound(g.clone())))
                        .collect()
                }
                _ => unreachable!(),
            }
        };
        let start = Instant::now();
        let mut output = Vec::with_capacity(input.len());
        let requests = input.bind(&self.code.inputs);
        for range in input.windows() {
            let context = crate::compiled::Selection::from(range.clone()).context(cx);
            let cx = &context;
            if !extras && !matches!(input, Input::Columns(_) | Input::Intermediate(_)) {
                if let Some(results) = self.records(plan, input.slice(range.clone()), cx, trace) {
                    output.extend(results);
                    continue;
                }
            }
            let active = Selection::All(range.len());
            let rows = range
                .map(|i| self.row(requests.materialize(i), plan, cx))
                .collect();
            let mut batch = Batch {
                policy: self,
                rows,
                cx,
                trace,
                extras,
            };

            for &root in &plan.roots {
                batch.demand(root, active)
            }
            output.extend(batch.rows.into_iter().enumerate().map(|(i, row)| {
                for key in row.null_roots {
                    if let Variable::Object(obj) = &row.store {
                        obj.borrow_mut().insert_str(&key, Variable::Null);
                    }
                }
                let document =
                    trace.then(|| PolicyTrace::V1(TraceDocument::policy(cx, i, row.events)));
                match row.error {
                    Some(e) => Err(e),
                    None => Ok(EvaluationResult {
                        output: row.store,
                        trace: document,
                        duration: start.elapsed(),
                    }),
                }
            }));
        }
        output
    }
    fn row(&self, input: Variable, plan: &Plan, cx: &EvaluationContext) -> Row {
        let (store, error) = match self.prepare(input, plan) {
            Ok(v) => (
                crate::compiled::access::Isolation::zoned(&v, cx).unwrap_or(v),
                None,
            ),
            Err(e) => (Variable::Null, Some(e)),
        };
        Row {
            null_roots: vec![],
            store,
            error,
            events: vec![],
            seen: vec![false; self.code.steps.len()],
        }
    }
}
impl Batch<'_> {
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn demand(&mut self, id: Id, requested: Selection) {
        let step = &self.policy.code[id];
        let mut live = crate::compiled::access::Active::from(requested);
        live.retain(|i| {
            let row = &mut self.rows[i];
            row.error.is_none() && !std::mem::replace(&mut row.seen[id.0], true)
        });
        if live.selection().is_empty() {
            return;
        }
        for &dep in &step.access.inputs {
            self.demand(dep, live.selection())
        }
        live.retain(|i| self.rows[i].error.is_none());
        let live = live.selection();
        let binding = &step.binding;
        let mut items = Instances::new(live.len(), binding.iteration);
        for i in live {
            let v = match &binding.entity {
                Some(e) => e.path.get(&self.rows[i].store).unwrap_or_default(),
                None => Variable::Null,
            };
            items.push(i, &v, true);
        }
        if items.items.is_empty() {
            return;
        }
        let cx = items.context(&self.cx.nested(step.label), self.rows.len());
        let instances = items.items;
        let (mut scopes, mut slots) = self.bind(binding.entity.as_ref(), &instances);
        let mut picks: Vec<_> = (0..scopes.len()).map(|_| Change::default()).collect();
        if let Instruction::Switch(s) = &step.op {
            s.select(
                &mut Frame {
                    scopes: &mut scopes,
                    cx: &cx,
                    trace: self.trace,
                },
                Destination::Update(&mut picks),
                self.extras,
            );
            self.dependencies(step, &instances, &mut picks, s.columns.len());
            (scopes, slots) = self.bind(binding.entity.as_ref(), &instances);
        }
        for (at, item) in instances.iter().enumerate() {
            if self.rows[item.row].error.is_some() {
                picks[at].skip = true;
            }
        }
        let ordered = binding.iteration == Iteration::Ordered;
        if !ordered {
            step.op.execute(
                &mut Frame {
                    scopes: &mut scopes,
                    cx: &cx,
                    trace: self.trace,
                },
                Destination::Update(&mut picks),
            );
        }
        let mut delayed = vec![];
        let mut events = vec![];
        for (at, item) in instances.iter().enumerate() {
            let row = &mut self.rows[item.row];
            if row.error.is_none() {
                if ordered {
                    picks[at].member = Some(item.value.clone());
                    step.op.execute(
                        &mut Frame {
                            scopes: &mut scopes[at..=at],
                            cx: &cx.at(at),
                            trace: self.trace,
                        },
                        Destination::Update(&mut picks[at..=at]),
                    );
                    for (key, old) in picks[at].deferred.drain(..).rev() {
                        let store = scopes[at].base();
                        if let Some(value) = key.remove(store) {
                            delayed.push((item.value.clone(), key.clone(), value));
                        }
                        if let Some(v) = old {
                            key.insert(store, v);
                        }
                    }
                }
                // The member scope now contains its own writes. Its wrapper
                // has not yet copied those writes into the owning collection.
                let snapshot = self
                    .extras
                    .then(|| Execution::snapshot(step, scopes[at].base()))
                    .unwrap_or_default();
                if let Some(slot) = &slots[at] {
                    slot.write_back(&item.value);
                }
                let pick = &mut picks[at];
                if let Some(key) = pick.temporary.take() {
                    row.null_roots.push(key);
                }
                if let Some((text, e)) = pick.error.take() {
                    row.error = Some(step.error(&text, e))
                } else if self.trace {
                    let member = binding.entity.as_ref().map(|e| {
                        if item.single {
                            e.path.key.to_string()
                        } else {
                            format!("{}.{}", e.path.key, item.index)
                        }
                    });
                    events.push(Execution::record(
                        self.policy,
                        step,
                        pick,
                        snapshot,
                        member,
                        self.extras,
                    ));
                }
            }
            if self.trace
                && instances.get(at + 1).is_none_or(|x| x.row != item.row)
                && !events.is_empty()
            {
                row.events.push(PolicyEvents::group(
                    std::mem::take(&mut events),
                    binding.entity.as_ref().map(|e| &e.path.key),
                ));
            }
        }
        for (member, path, value) in delayed {
            path.insert_member(&member, value);
        }
    }
    fn dependencies(
        &mut self,
        step: &Block,
        instances: &[Instance],
        picks: &mut [Change],
        width: usize,
    ) {
        let binding = &step.binding;
        let mut demands = Vec::new();
        let mut start = 0;
        while start < instances.len() {
            let i = instances[start].row;
            let mut end = start + 1;
            while end < instances.len() && instances[end].row == i {
                end += 1
            }
            let mut keys = Vec::new();
            for pick in &mut picks[start..end] {
                if let Some((text, error)) = pick.error.take() {
                    self.rows[i].error = Some(step.error(&text, error));
                    break;
                }
                pick.choice
                    .dependencies(width, |j| keys.extend(binding.branches[j].iter()));
            }
            if binding.entity.is_some() {
                keys.sort_by(|a, b| a.path.cmp(&b.path));
                keys.dedup_by(|a, b| a.path == b.path);
            }
            let mut ids = Vec::new();
            for key in keys {
                for &id in &key.writers {
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
            if !ids.is_empty() {
                demands.push((i, ids))
            }
            start = end;
        }
        // Preserve each request's demand order. Only requests with the same next
        // dependency enter a call together.
        let mut positions = vec![0; demands.len()];
        while let Some(next) = demands
            .iter()
            .zip(&positions)
            .find_map(|((_, ids), &pos)| ids.get(pos).copied())
        {
            let mut group = vec![];
            for ((i, ids), pos) in demands.iter().zip(&mut positions) {
                if ids.get(*pos) == Some(&next) {
                    group.push(*i);
                    *pos += 1;
                }
            }
            self.demand(next, group.as_slice().into());
        }
    }
    fn bind(
        &self,
        entity: Option<&Entity>,
        items: &[Instance],
    ) -> (Vec<Scope>, Vec<Option<InstanceSlot>>) {
        items
            .iter()
            .map(|item| {
                let store = &self.rows[item.row].store;
                let Some(entity) = entity else {
                    return (Scope::new(store.clone()), None);
                };
                let phase = PhaseScope::new(store, Rc::from(entity.name.as_ref()));
                let owner = entity
                    .owner
                    .as_ref()
                    .and_then(|(name, path)| Some((name.to_string(), path.get(store)?)));
                let slot = phase.bind(&item.value, &owner);
                (Scope::new(phase.scoped), slot)
            })
            .unzip()
    }
}

impl Block {
    pub(crate) fn error(
        &self,
        text: &Arc<str>,
        source: zen_expression::IsolateError,
    ) -> EvaluationError {
        EvaluationError::ExpressionFailed {
            policy_path: self.binding.owner.policy_path.clone(),
            block_id: self.binding.owner.block_id.clone(),
            expression: text.clone(),
            source,
            partial_trace: None,
        }
    }
}
