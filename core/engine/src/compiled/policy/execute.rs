use super::{
    compile::{Action, Entity, Instruction, Plan},
    Policy, ResultRow,
};
use crate::{
    compiled::{
        runtime::{indices, Input},
        trace::{self, api::PolicyTrace},
    },
    policy::{
        evaluator::{InstanceSlot, PhaseScope},
        EvaluationError, EvaluationResult,
    },
};
use serde_json::Value;
use std::{rc::Rc, sync::Arc, time::Instant};
use zen_expression::{context::EvaluationContext, Scope, Variable};
struct Row {
    null_roots: Vec<String>,
    store: Variable,
    seen: Vec<bool>,
    error: Option<EvaluationError>,
    events: Vec<Value>,
}
struct Instance {
    row: usize,
    index: usize,
    value: Variable,
    single: bool,
}
struct Batch<'a> {
    code: &'a Policy,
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
            match self.plan(goals) {
                Ok(p) => {
                    custom = p;
                    &custom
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
        for range in crate::compiled::runtime::windows(input.len()) {
            let context = crate::compiled::runtime::window_context(cx, &range);
            let cx = &context;
            if let Input::Records(values) = input {
                if !extras {
                    if let Some(results) = self.records(plan, &values[range.clone()], cx, trace) {
                        output.extend(results);
                        continue;
                    }
                }
            }
            let active = indices(range.len());
            let rows = range
                .map(|i| self.row(input.private(i), plan, cx))
                .collect();
            let mut batch = Batch {
                code: self,
                rows,
                cx,
                trace,
                extras,
            };

            for &root in &plan.roots {
                batch.demand(root, &active)
            }
            output.extend(batch.rows.into_iter().enumerate().map(|(i, row)| {
                for key in row.null_roots {
                    row.store.dot_insert(&key, Variable::Null);
                }
                let document =
                    trace.then(|| PolicyTrace::V1(trace::document(cx, i, "policy", row.events)));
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
            Ok(v) => (crate::compiled::runtime::zoned(&v, cx).unwrap_or(v), None),
            Err(e) => (Variable::Null, Some(e)),
        };
        Row {
            null_roots: vec![],
            store,
            error,
            events: vec![],
            seen: vec![false; self.instructions.len()],
        }
    }
}
impl Batch<'_> {
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn demand(&mut self, id: usize, requested: &[usize]) {
        let step = &self.code.instructions[id];
        let mut live: Vec<_> = requested
            .iter()
            .copied()
            .filter(|&i| {
                let row = &mut self.rows[i];
                row.error.is_none() && !std::mem::replace(&mut row.seen[id], true)
            })
            .collect();
        if live.is_empty() {
            return;
        }
        for &dep in &step.access.inputs {
            self.demand(dep, &live)
        }
        live.retain(|&i| self.rows[i].error.is_none());
        let instances = self.instances(step, &live);
        if instances.is_empty() {
            return;
        }
        let cx = self.cx.nested(step.label);
        let cx = if step.entity.is_some() {
            cx.items(
                &instances
                    .iter()
                    .map(|v| (v.row, v.index))
                    .collect::<Vec<_>>(),
            )
        } else {
            cx.rows(&live)
        };
        let (mut scopes, mut slots) = self.bind(step.entity.as_ref(), &instances);
        let mut picks = step.select(&mut scopes, &cx, self.extras);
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
                if let Some(error) = pick.error.take() {
                    self.rows[i].error = Some(error);
                    break;
                }
                keys.extend_from_slice(&pick.reads);
            }
            if step.entity.is_some() {
                keys.sort();
                keys.dedup();
            }
            let mut ids = Vec::new();
            for key in keys {
                for &id in &self.code.conditional[&key] {
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
            demands.push((i, ids));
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
            self.demand(next, &group);
        }
        if matches!(step.op, Action::Match { .. } | Action::Table(_)) {
            (scopes, slots) = self.bind(step.entity.as_ref(), &instances);
        }
        for (at, item) in instances.iter().enumerate() {
            if self.rows[item.row].error.is_some() {
                picks[at].skip = true;
            }
        }
        let ordered = step.ordered;
        if !ordered {
            step.commit(&scopes, &cx, &mut picks, self.trace);
        }
        let mut delayed = vec![];
        let mut events = vec![];
        for (at, item) in instances.iter().enumerate() {
            let row = &mut self.rows[item.row];
            if row.error.is_none() {
                if ordered {
                    picks[at].member = Some(item.value.clone());
                    step.commit(
                        &scopes[at..=at],
                        &cx.at(at),
                        &mut picks[at..=at],
                        self.trace,
                    );
                    for (key, old) in picks[at].deferred.drain(..).rev() {
                        let store = scopes[at].base();
                        if let Some(value) = store.dot_remove(&key) {
                            delayed.push((
                                item.value.clone(),
                                key.split_once('.').unwrap().1.to_string(),
                                value,
                            ));
                        }
                        if let Some(v) = old {
                            store.dot_insert(&key, v);
                        }
                    }
                }
                // The member scope now contains its own writes. Its wrapper
                // has not yet copied those writes into the owning collection.
                let snapshot = self
                    .extras
                    .then(|| trace::policy::snapshot(self.code, step, scopes[at].base()))
                    .flatten();
                if let Some(slot) = &slots[at] {
                    slot.write_back(&item.value);
                }
                let pick = &mut picks[at];
                if let Some(key) = pick.temporary.take() {
                    row.null_roots.push(key);
                }
                if let Some(e) = pick.error.take() {
                    row.error = Some(e)
                } else if self.trace {
                    let member = step.entity.as_ref().map(|e| {
                        if item.single {
                            e.path.to_string()
                        } else {
                            format!("{}.{}", e.path, item.index)
                        }
                    });
                    events.push(trace::policy::event(
                        self.code,
                        step,
                        pick,
                        snapshot,
                        member.as_deref(),
                        self.extras,
                    ));
                }
            }
            if self.trace
                && instances.get(at + 1).is_none_or(|x| x.row != item.row)
                && !events.is_empty()
            {
                row.events.push(trace::policy::group(
                    std::mem::take(&mut events),
                    step.entity.as_ref().map(|e| e.path.as_ref()),
                ));
            }
        }
        for (member, path, value) in delayed {
            member.dot_insert(&path, value);
        }
    }
    fn instances(&self, step: &Instruction, rows: &[usize]) -> Vec<Instance> {
        let mut out = Vec::with_capacity(rows.len());
        for &row in rows {
            let Some(entity) = &step.entity else {
                out.push(Instance {
                    row,
                    index: 0,
                    value: Variable::Null,
                    single: true,
                });
                continue;
            };
            match self.rows[row].store.dot(&entity.path) {
                Some(Variable::Array(items)) => out.extend(items.borrow().iter().enumerate().map(
                    |(index, v)| Instance {
                        row,
                        index,
                        value: v.clone(),
                        single: false,
                    },
                )),
                Some(value @ Variable::Object(_)) => out.push(Instance {
                    row,
                    index: 0,
                    value,
                    single: true,
                }),
                _ => {}
            }
        }
        out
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
                let owner = entity.owner.as_ref().and_then(|name| {
                    let (path, _) = entity.path.rsplit_once('.')?;
                    Some((name.to_string(), store.dot(path)?))
                });
                let slot = phase.bind(&item.value, &owner);
                (Scope::new(phase.scoped), slot)
            })
            .unzip()
    }
}
