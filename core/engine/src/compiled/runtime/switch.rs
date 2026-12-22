use super::frame::{Change, Choice, Destination, Frame};
use super::transform::Item;
use crate::compiled::{
    access::Active,
    program::*,
    trace::{Facts, Hit},
};
use std::sync::Arc;
use zen_expression::{context::EvaluationContext, IsolateError, Scope, Variable};
struct References {
    cache: Vec<Vec<Option<Variable>>>,
}
impl References {
    fn new(switch: &Switch, n: usize) -> Self {
        Self {
            cache: vec![vec![None; n]; switch.fields.len()],
        }
    }
    fn candidates(
        &mut self,
        switch: &Switch,
        scopes: &[Scope],
        cx: &EvaluationContext,
        mut fault: impl FnMut(usize, &std::sync::Arc<str>, IsolateError),
    ) -> Vec<Option<fixedbitset::FixedBitSet>> {
        if switch.index.is_empty() {
            return vec![];
        }
        let mut allowed: Vec<Option<fixedbitset::FixedBitSet>> = vec![None; scopes.len()];
        let mut live = Active::new(scopes.len());
        for &(FieldId(col), ref column) in &switch.index {
            let Some(field) = &switch.fields[col] else {
                continue;
            };
            let cache = &mut self.cache[switch.slots[col].0];
            field.evaluate(scopes, live.selection(), cx, |i, v| match v {
                Ok(v) => {
                    if matches!(v, Variable::Dynamic(_)) {
                        allowed[i] = None;
                    } else {
                        let mut rows = column.fallback.clone();
                        if let Some(hit) = column.rows_for(&v) {
                            rows.union_with(hit);
                        }
                        if let Some(prev) = &mut allowed[i] {
                            prev.intersect_with(&rows);
                        } else {
                            allowed[i] = Some(rows);
                        }
                    }
                    cache[i] = Some(v);
                }
                Err(e) => fault(i, &field.source, e),
            });
            live.retain(|i| allowed[i].is_some());
        }
        allowed
    }
    fn test(
        &mut self,
        switch: &Switch,
        rule: &Rule,
        scopes: &mut [Scope],
        rows: Active,
        cx: &EvaluationContext,
        mut fault: impl FnMut(usize, &std::sync::Arc<str>, IsolateError),
    ) -> Active {
        let mut live = rows;
        for (col, test) in &rule.tests {
            if live.selection().is_empty() {
                break;
            }
            live = self.cell(switch, col.0, test, scopes, live, cx, &mut fault);
        }
        live
    }
    #[allow(clippy::too_many_arguments)]
    fn cell(
        &mut self,
        switch: &Switch,
        col: usize,
        test: &crate::compiled::compiler::Expr,
        scopes: &mut [Scope],
        rows: Active,
        cx: &EvaluationContext,
        mut fault: impl FnMut(usize, &std::sync::Arc<str>, IsolateError),
    ) -> Active {
        let mut live = rows;
        if let Some(field) = &switch.fields[col] {
            let cached = &mut self.cache[switch.slots[col].0];
            let mut missing = live.clone();
            missing.retain(|i| cached[i].is_none());
            field.evaluate(scopes, missing.selection(), cx, |i, v| match v {
                Ok(v) => cached[i] = Some(v),
                Err(e) => fault(i, &field.source, e),
            });
            live.retain(|i| {
                if let Some(v) = &cached[i] {
                    scopes[i].set_local(Variable::dollar_key(), v.clone());
                    true
                } else {
                    false
                }
            });
        }
        let mut pass = Vec::new();
        test.evaluate(scopes, live.selection(), cx, |i, v| match v {
            Ok(v) if v.as_bool() == Some(true) => pass.push(i),
            Err(e) => fault(i, &test.source, e),
            _ => {}
        });
        if pass.len() == live.selection().len() {
            live
        } else {
            Active::Sparse(pass)
        }
    }
}

impl Destination<'_> {
    fn fault(&mut self, i: usize, text: &Arc<str>, error: IsolateError) {
        if let Self::Update(changes) = self {
            changes[i].fail(text, error)
        }
    }
    fn failed(&self, i: usize) -> bool {
        matches!(self,Self::Update(c) if c[i].error.is_some())
    }
}

struct Collected {
    arrays: Vec<Vec<Variable>>,
    lists: Vec<Vec<Vec<Variable>>>,
}
impl Switch {
    fn choose(
        &self,
        row: usize,
        live: &Active,
        hits: &Active,
        changes: &mut [Change],
        done: &mut [bool],
        trace: bool,
    ) {
        let rule = &self.rules[row];
        if trace && self.mode == Dispatch::First {
            for i in live.selection() {
                if let Choice::First { tests, .. } = &mut changes[i].choice {
                    tests.push(false)
                }
            }
        }
        for i in hits.selection() {
            match &mut changes[i].choice {
                Choice::First { arm, tests } => {
                    if trace {
                        *tests.last_mut().unwrap() = true
                    }
                    arm.get_or_insert(row);
                    done[i] = true;
                }
                Choice::Cells { hits, cells, .. } => {
                    if trace {
                        hits.push(row)
                    }
                    for (j, _) in &rule.writes {
                        if self.columns[j.0].list.is_some() || !cells.iter().any(|(_, k)| k == j) {
                            cells.push((row, *j));
                        }
                    }
                    done[i] =
                        !self.collect
                            && self.columns.iter().enumerate().all(|(j, c)| {
                                c.path.is_empty() || cells.iter().any(|(_, k)| k.0 == j)
                            });
                }
                _ => unreachable!(),
            }
        }
    }
    fn emit(
        &self,
        row: usize,
        hits: Active,
        frame: &Frame,
        out: &mut [Item],
        group: &mut Collected,
        done: &mut [bool],
    ) {
        let Dispatch::Object { all } = self.mode else {
            unreachable!()
        };
        let rule = &self.rules[row];
        let n = out.len();
        let mut matched = hits;
        let mut cells = vec![Vec::new(); n];
        for &(col, ref expr) in &rule.writes {
            let target = &self.columns[col.0];
            let mut selected = matched.clone();
            if !all && target.list.is_none() {
                selected.retain(|i| matches!(out[i].value, Variable::Null));
            }
            let mut failed = vec![];
            expr.evaluate(
                frame.scopes,
                selected.selection(),
                frame.cx,
                |i, v| match v {
                    Ok(v) => cells[i].push((col, v.deep_clone())),
                    Err(_) => failed.push(i),
                },
            );
            if !failed.is_empty() {
                matched.retain(|i| failed.binary_search(&i).is_err())
            }
        }
        for i in matched.selection() {
            let object = Variable::empty_object();
            for (col, value) in cells[i].drain(..) {
                let target = &self.columns[col.0];
                if target.list.is_some() && !all {
                    group.lists[col.0][i].push(value)
                } else {
                    target.path.insert(&object, value)
                }
            }
            if all {
                group.arrays[i].push(object)
            } else if matches!(out[i].value, Variable::Null) {
                out[i].value = object
            }
            if frame.trace {
                if !matches!(out[i].facts, Facts::Hits(_)) {
                    out[i].facts = Facts::Hits(vec![])
                }
                if let Facts::Hits(v) = &mut out[i].facts {
                    v.push(Hit::new(row, rule.id.clone()))
                }
            }
            done[i] = !all && !self.collect;
        }
    }

    pub fn select(&self, frame: &mut Frame, mut dest: Destination, extras: bool) {
        let n = frame.scopes.len();
        let mut cache = References::new(self, n);
        let mut live = Active::new(n);
        let mut done = vec![false; n];
        let stride = self.fields.len().div_ceil(8);
        if let Destination::Update(changes) = &mut dest {
            for c in changes.iter_mut() {
                c.choice = match self.mode {
                    Dispatch::First => Choice::First {
                        arm: None,
                        tests: vec![],
                    },
                    _ => Choice::Cells {
                        hits: vec![],
                        cells: vec![],
                        bits: if extras {
                            vec![0; self.rules.len() * stride]
                        } else {
                            vec![]
                        },
                    },
                }
            }
        }
        let candidates = if extras {
            vec![]
        } else {
            cache.candidates(self, frame.scopes, frame.cx, |i, s, e| dest.fault(i, s, e))
        };
        let arrays = if matches!(self.mode, Dispatch::Object { all: true }) {
            vec![vec![]; n]
        } else {
            vec![]
        };
        let lists = if self.collect && matches!(self.mode, Dispatch::Object { all: false }) {
            vec![vec![vec![]; n]; self.columns.len()]
        } else {
            vec![]
        };
        let mut group = Collected { arrays, lists };
        for (row, rule) in self.rules.iter().enumerate() {
            if live.selection().is_empty() {
                break;
            }
            let mut active = live.clone();
            if !candidates.is_empty() {
                active.retain(|i| candidates[i].as_ref().is_none_or(|s| s.contains(row)))
            }
            let hits = if extras && self.mode == Dispatch::PerField {
                let Destination::Update(changes) = &mut dest else {
                    unreachable!()
                };
                cache.observe(self, row, frame, active, &done, changes)
            } else {
                cache.test(self, rule, frame.scopes, active, frame.cx, |i, s, e| {
                    if !done[i] {
                        dest.fault(i, s, e)
                    }
                })
            };
            match &mut dest {
                Destination::Route(routes) => {
                    for i in hits.selection() {
                        routes[i].push(row);
                        done[i] = self.mode == Dispatch::Route { first: true };
                    }
                }
                Destination::Create(out) => {
                    if hits.selection().is_empty() {
                        continue;
                    }
                    self.emit(row, hits, frame, out, &mut group, &mut done);
                }
                Destination::Update(changes) => {
                    self.choose(row, &live, &hits, changes, &mut done, frame.trace);
                }
            }
            live.retain(|i| !dest.failed(i) && (extras || !done[i]));
        }
        if let (Dispatch::Object { all }, Destination::Create(out)) = (self.mode, dest) {
            for (i, item) in out.iter_mut().enumerate() {
                if all {
                    item.value = Variable::from_array(std::mem::take(&mut group.arrays[i]))
                } else if self.collect && item.value.is_object() {
                    for (j, col) in self
                        .columns
                        .iter()
                        .enumerate()
                        .filter(|(_, c)| c.list.is_some() && !c.path.is_empty())
                    {
                        col.path.insert(
                            &item.value,
                            Variable::from_array(std::mem::take(&mut group.lists[j][i])),
                        );
                    }
                }
            }
        }
    }

    pub(super) fn publish(&self, frame: &Frame, changes: &mut [Change]) {
        let mut live = Active::new(changes.len());
        live.retain(|i| !changes[i].skip && changes[i].error.is_none());
        let mut lists: Vec<_> = self
            .columns
            .iter()
            .enumerate()
            .map(|(j, c)| {
                if c.list == Some(Slot(j)) {
                    vec![Vec::new(); changes.len()]
                } else {
                    vec![]
                }
            })
            .collect();
        for (row, rule) in self.rules.iter().enumerate() {
            for (col, expr) in &rule.writes {
                let mut selected = live.clone();
                selected.retain(|i| {
                    changes[i].error.is_none()
                        && match &changes[i].choice {
                            Choice::First { arm, .. } => *arm == Some(row),
                            Choice::Cells { cells, .. } => cells.contains(&(row, *col)),
                            _ => false,
                        }
                });
                let target = &self.columns[col.0];
                if let Some(slot) = target.list {
                    expr.evaluate(
                        frame.scopes,
                        selected.selection(),
                        frame.cx,
                        |i, v| match v {
                            Ok(v) => lists[slot.0][i].push(v),
                            Err(e) => changes[i].fail(&expr.source, e),
                        },
                    );
                } else {
                    frame.assign(expr, &target.path, selected.selection(), changes)
                }
            }
        }
        for i in live.selection() {
            let store = frame.scopes[i].base();
            for col in &self.columns {
                let assigned = match &changes[i].choice {
                    Choice::First { arm, .. } => {
                        arm.is_some_and(|j| !self.rules[j].writes.is_empty())
                    }
                    Choice::Cells { cells, .. } => cells
                        .iter()
                        .any(|(_, k)| self.columns[k.0].path.key == col.path.key),
                    _ => false,
                };
                if col.list.is_none() && !assigned {
                    changes[i].write(store, &col.path, Variable::Null, frame.trace)
                }
            }
            for (j, c) in self
                .columns
                .iter()
                .enumerate()
                .filter(|(j, c)| c.list == Some(Slot(*j)))
            {
                changes[i].write(
                    store,
                    &c.path,
                    Variable::from_array(std::mem::take(&mut lists[j][i])),
                    frame.trace,
                )
            }
        }
    }
}

impl References {
    // Enhanced observation evaluates skipped cells on isolated receivers and a replay clock.
    fn observe(
        &mut self,
        s: &Switch,
        row: usize,
        frame: &mut Frame,
        live: Active,
        done: &[bool],
        changes: &mut [Change],
    ) -> Active {
        let mut matching = live.clone();
        matching.retain(|i| !done[i]);
        for col in 0..s.fields.len() {
            let mut pass = live.clone();
            if let Some((_, expr)) = s.rules[row].tests.iter().find(|(k, _)| k.0 == col) {
                let mut marks = vec![false; frame.scopes.len()];
                let mut skipped = live.clone();
                for i in matching.selection() {
                    marks[i] = true
                }
                skipped.retain(|i| !marks[i]);
                marks.fill(false);
                for i in self
                    .cell(
                        s,
                        col,
                        expr,
                        frame.scopes,
                        matching.clone(),
                        frame.cx,
                        |i, k, e| changes[i].fail(k, e),
                    )
                    .selection()
                {
                    marks[i] = true
                }
                if !skipped.selection().is_empty() {
                    let mut shadow: Vec<_> = frame
                        .scopes
                        .iter()
                        .map(|_| Scope::new(Variable::Null))
                        .collect();
                    for i in skipped.selection() {
                        shadow[i] = Scope::new(frame.scopes[i].base().deep_clone())
                    }
                    for i in Self::new(s, frame.scopes.len())
                        .cell(
                            s,
                            col,
                            expr,
                            &mut shadow,
                            skipped,
                            &frame.cx.replay(),
                            |_, _, _| {},
                        )
                        .selection()
                    {
                        marks[i] = true
                    }
                }
                matching.retain(|i| marks[i]);
                pass.retain(|i| marks[i]);
            }
            for i in pass.selection() {
                if let Choice::Cells { bits, .. } = &mut changes[i].choice {
                    bits[row * s.fields.len().div_ceil(8) + col / 8] |= 1 << (col % 8)
                }
            }
        }
        matching
    }
}
