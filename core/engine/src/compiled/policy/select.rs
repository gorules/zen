use super::compile::{Action, Condition, Instruction};
use crate::{
    compiled::{
        compiler::{table::Table, Expr},
        runtime::{evaluate, indices, References},
    },
    policy::{blocks::ConditionOperator, EvaluationError},
};
use serde_json::Value;
use std::sync::Arc;
use zen_expression::{context::EvaluationContext, IsolateError, Scope, Variable};

#[derive(Default)]
pub(crate) struct Selection {
    pub skip: bool,
    pub temporary: Option<String>,
    pub member: Option<Variable>,
    pub deferred: Vec<(String, Option<Variable>)>,
    pub arm: Option<usize>,
    pub tests: Vec<bool>,
    pub rows: Vec<usize>,
    pub cells: Vec<(usize, usize)>,
    pub bits: Vec<u8>,
    pub reads: Vec<Arc<str>>,
    pub error: Option<EvaluationError>,
    pub writes: Vec<(Arc<str>, Value)>,
}
impl Selection {
    fn failed(&mut self, step: &Instruction, source: &Arc<str>, e: IsolateError) {
        self.error.get_or_insert_with(|| step.error(source, e));
    }
    fn write(&mut self, scope: &Scope, path: &Arc<str>, value: Variable, trace: bool) {
        if path.is_empty() {
            return;
        }
        if trace {
            self.writes.push((path.clone(), value.to_value()));
        }
        let store = scope.base();
        // Computed dates can feed subsequent expressions even when the
        // optional receiver was explicitly null. Restore it on export.
        if zen_expression::DateValue::is(&value) {
            if let Some((root, _)) = path.split_once('.') {
                if matches!(store.dot(root), Some(Variable::Null)) {
                    self.temporary = Some(root.to_string());
                    store.dot_insert(root, Variable::empty_object());
                }
            }
        }
        if let (Some(member), Some((_, key))) = (&self.member, path.split_once('.')) {
            if member.dot_insert_cycles(key, &value) || store.dot_insert_cycles(path, &value) {
                let old = store.dot(path);
                self.deferred.push((path.to_string(), old));
                store.dot_insert(path, value.deep_clone());
                return;
            }
        }
        if store.dot_insert_cycles(path, &value) {
            store.dot_insert(path, value.deep_clone());
        } else {
            store.dot_insert(path, value);
        }
    }
}
impl Instruction {
    pub(crate) fn error(&self, text: &Arc<str>, source: IsolateError) -> EvaluationError {
        EvaluationError::ExpressionFailed {
            policy_path: self.owner.policy_path.clone(),
            block_id: self.owner.block_id.clone(),
            expression: text.clone(),
            source,
            partial_trace: None,
        }
    }
    pub(crate) fn select(
        &self,
        scopes: &mut [Scope],
        cx: &EvaluationContext,
        extras: bool,
    ) -> Vec<Selection> {
        let n = scopes.len();
        let mut picks: Vec<_> = (0..n).map(|_| Selection::default()).collect();
        match &self.op {
            Action::Match { arms, .. } => {
                let mut live = indices(n);
                for (index, arm) in arms.iter().enumerate() {
                    if live.is_empty() {
                        break;
                    }
                    let mut record = |i: usize, result: Result<Variable, IsolateError>| {
                        let pick = &mut picks[i];
                        let pass = match result {
                            Ok(v) => v.as_bool().unwrap_or(false),
                            Err(e) => {
                                if pick.arm.is_none() {
                                    if let Some(cond) = &arm.condition {
                                        pick.failed(self, &cond.source, e)
                                    }
                                }
                                false
                            }
                        };
                        pick.tests.push(pass);
                        if pass && pick.arm.is_none() {
                            pick.arm = Some(index);
                            pick.reads.extend_from_slice(&self.branches[index]);
                        }
                    };
                    if let Some(test) = &arm.condition {
                        evaluate(test, scopes, &live, cx, record)
                    } else {
                        for &i in &live {
                            record(i, Ok(Variable::Bool(true)))
                        }
                    }
                    live.retain(|&i| {
                        picks[i].error.is_none() && (extras || picks[i].arm.is_none())
                    });
                }
            }
            Action::Table(t) => self.select_table(t, scopes, cx, extras, &mut picks),
            _ => {}
        }
        picks
    }
    fn select_table(
        &self,
        t: &Table,
        scopes: &mut [Scope],
        cx: &EvaluationContext,
        extras: bool,
        picks: &mut [Selection],
    ) {
        let mut refs = References::new(t, scopes.len());
        let mut live = indices(scopes.len());
        let stride = t.fields.len().div_ceil(8);
        if extras {
            for pick in &mut *picks {
                pick.bits.resize(t.rules.len() * stride, 0)
            }
        }
        let candidates = if extras {
            vec![]
        } else {
            refs.candidates(t, scopes, cx, |i, s, e| picks[i].failed(self, s, e))
        };
        let mut done = vec![false; scopes.len()];
        for (index, rule) in t.rules.iter().enumerate() {
            if live.is_empty() {
                break;
            }
            let mut fault = |i: usize, text: &Arc<str>, e| {
                if !done[i] {
                    picks[i].failed(self, text, e)
                }
            };
            let hits = if !extras {
                let mut selected;
                let rows = if candidates.is_empty() {
                    &live
                } else {
                    selected = live.clone();
                    selected
                        .retain(|&i| candidates[i].as_ref().is_none_or(|set| set.contains(index)));
                    &selected
                };
                refs.test(t, rule, scopes, rows, cx, &mut fault)
            } else {
                let mut matching = vec![true; scopes.len()];
                for col in 0..t.fields.len() {
                    let tested: Vec<_> = live
                        .iter()
                        .copied()
                        .filter(|&i| !done[i] && matching[i])
                        .collect();
                    let mut errors = vec![];
                    let test = rule.tests.iter().find(|(j, _)| *j == col);
                    let mut pass = vec![true; scopes.len()];
                    if let Some((j, test)) = test {
                        pass.fill(false);
                        let hits = refs.cell(t, *j, test, scopes, &tested, cx, |i, s, e| {
                            errors.push((i, s.clone(), e))
                        });
                        for i in hits {
                            pass[i] = true
                        }
                        let skipped: Vec<_> = live
                            .iter()
                            .copied()
                            .filter(|&i| done[i] || !matching[i])
                            .collect();
                        if !skipped.is_empty() {
                            let mut shadow: Vec<_> = scopes
                                .iter()
                                .map(|s| Scope::new(s.base().deep_clone()))
                                .collect();
                            for i in References::new(t, scopes.len()).cell(
                                t,
                                *j,
                                test,
                                &mut shadow,
                                &skipped,
                                &cx.replay(),
                                |_, _, _| {},
                            ) {
                                pass[i] = true
                            }
                        }
                    }
                    for (i, s, e) in errors {
                        picks[i].failed(self, &s, e)
                    }
                    for &i in &live {
                        if pass[i] {
                            picks[i].bits[index * stride + col / 8] |= 1 << (col % 8);
                        } else {
                            matching[i] = false
                        }
                    }
                }
                live.iter()
                    .copied()
                    .filter(|&i| !done[i] && matching[i])
                    .collect()
            };
            for i in hits {
                let pick = &mut picks[i];
                pick.rows.push(index);
                for (j, _) in &rule.writes {
                    let target = &t.columns[*j];
                    if !target.collect && pick.cells.iter().any(|(_, k)| k == j) {
                        continue;
                    }
                    pick.cells.push((index, *j));
                    pick.reads
                        .extend_from_slice(&self.branches[index * t.columns.len() + *j]);
                }
                done[i] = !t.collect
                    && t.columns
                        .iter()
                        .enumerate()
                        .all(|(j, c)| c.path.is_empty() || pick.cells.iter().any(|(_, k)| *k == j));
            }
            live.retain(|&i| picks[i].error.is_none() && (extras || !done[i]));
        }
    }
    pub(crate) fn commit(
        &self,
        scopes: &[Scope],
        cx: &EvaluationContext,
        picks: &mut [Selection],
        trace: bool,
    ) {
        let mut live: Vec<_> = (0..picks.len())
            .filter(|&i| !picks[i].skip && picks[i].error.is_none())
            .collect();
        match &self.op {
            Action::Write { path, value } => {
                if let Some(e) = value.as_ref().filter(|_| !path.is_empty()) {
                    self.assign(e, path, scopes, &live, cx, picks, trace)
                }
            }
            Action::Match { arms, path } => {
                for (index, arm) in arms.iter().enumerate() {
                    let Some(expr) = &arm.value else { continue };
                    let selected: Vec<_> = live
                        .iter()
                        .copied()
                        .filter(|&i| picks[i].arm == Some(index))
                        .collect();
                    self.assign(expr, path, scopes, &selected, cx, picks, trace);
                }
                for i in live {
                    if picks[i].arm.is_none_or(|j| arms[j].value.is_none()) {
                        picks[i].write(&scopes[i], path, Variable::Null, trace)
                    }
                }
            }
            Action::Assert { path, conditions } => {
                for c in conditions {
                    evaluate(&c.test, scopes, &live, cx, |i, r| match r {
                        Ok(v) => picks[i].tests.push(v.as_bool().unwrap_or(false)),
                        Err(e) => picks[i].failed(self, &c.test.source, e),
                    });
                    live.retain(|&i| picks[i].error.is_none());
                }
                for i in live {
                    let value = fold(conditions, &picks[i].tests);
                    picks[i].write(&scopes[i], path, Variable::Bool(value), trace);
                }
            }
            Action::Table(t) => {
                let mut lists: Vec<_> = t
                    .columns
                    .iter()
                    .map(|c| {
                        if c.collect {
                            vec![Vec::new(); scopes.len()]
                        } else {
                            vec![]
                        }
                    })
                    .collect();
                for (row, rule) in t.rules.iter().enumerate() {
                    for (col, e) in &rule.writes {
                        let selected: Vec<_> = live
                            .iter()
                            .copied()
                            .filter(|&i| {
                                picks[i].error.is_none() && picks[i].cells.contains(&(row, *col))
                            })
                            .collect();
                        let target = &t.columns[*col];
                        if target.collect {
                            evaluate(e, scopes, &selected, cx, |i, r| match r {
                                Ok(v) => {
                                    let slot = t.columns[..*col]
                                        .iter()
                                        .position(|c| c.collect && c.path == target.path)
                                        .unwrap_or(*col);
                                    lists[slot][i].push(v)
                                }
                                Err(err) => picks[i].failed(self, &e.source, err),
                            })
                        } else {
                            self.assign(e, &target.path, scopes, &selected, cx, picks, trace)
                        }
                    }
                }
                for i in live {
                    for col in &t.columns {
                        if !col.collect
                            && !picks[i]
                                .cells
                                .iter()
                                .any(|(_, k)| t.columns[*k].path == col.path)
                        {
                            picks[i].write(&scopes[i], &col.path, Variable::Null, trace)
                        }
                    }
                    for (j, col) in t.columns.iter().enumerate().filter(|(j, c)| {
                        c.collect
                            && !t.columns[..*j]
                                .iter()
                                .any(|p| p.collect && p.path == c.path)
                    }) {
                        picks[i].write(
                            &scopes[i],
                            &col.path,
                            Variable::from_array(std::mem::take(&mut lists[j][i])),
                            trace,
                        );
                    }
                }
            }
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn assign(
        &self,
        e: &Expr,
        path: &Arc<str>,
        scopes: &[Scope],
        live: &[usize],
        cx: &EvaluationContext,
        picks: &mut [Selection],
        trace: bool,
    ) {
        evaluate(e, scopes, live, cx, |i, r| match r {
            Ok(v) => picks[i].write(&scopes[i], path, v, trace),
            Err(err) => picks[i].failed(self, &e.source, err),
        });
    }
}
fn fold(conditions: &[Condition], results: &[bool]) -> bool {
    use ConditionOperator::{And, Or};
    let mut stack = smallvec::SmallVec::<[(Option<bool>, ConditionOperator); 8]>::new();
    let mut state = (None, And);
    let combine = |(v, op), b| match (v, op) {
        (None, _) => b,
        (Some(a), And) => a && b,
        (Some(a), Or) => a || b,
    };
    for (c, &pass) in conditions.iter().zip(results) {
        while stack.len() < c.depth as usize {
            stack.push(state);
            state = (None, And)
        }
        while stack.len() > c.depth as usize {
            if let Some(parent) = stack.pop() {
                state.0 = Some(combine(parent, state.0.unwrap_or(false)));
            }
        }
        state = (Some(combine(state, pass)), c.op);
    }
    stack
        .into_iter()
        .rev()
        .fold(state.0.unwrap_or(false), |v, parent| combine(parent, v))
}
