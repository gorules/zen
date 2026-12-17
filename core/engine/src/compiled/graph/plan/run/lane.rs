use super::dedup::Dedup;
use super::store::Entries;
use super::Run;
use crate::compiled::bound::{Bound, Outs, Scopes};
use crate::compiled::graph::plan::{LaneOp, Program, Scoped, SegPlan};
use crate::compiled::graph::{Body, CompiledGraph, Condition, Kind};
use crate::compiled::leaf::{Array, Leaf, Records};
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::{Column, Columns, LaneProgram};
use zen_expression::Scope;

impl<'a> Run<'_, 'a> {
    const SPECIALIZE_ROWS: usize = 2;

    fn program<'g>(
        graph: &'g CompiledGraph,
        op: &'g LaneOp,
    ) -> Option<(&'g LaneProgram, Entries<'g>)> {
        if let Some(own) = &op.own {
            return Some((&own.program, Some(&own.entries)));
        }
        let step = graph.step_at(op.node)?;
        match (&step.kind, op.program) {
            (
                Kind::Node {
                    body:
                        Body::Expression {
                            program, entries, ..
                        },
                    ..
                },
                Program::Expression,
            ) => Some((program, Some(entries))),
            (Kind::Node { transform, .. }, Program::Field) => transform
                .input_field
                .as_ref()
                .map(|(program, _)| (program, None)),
            (Kind::Switch { conditions, .. }, Program::Condition(index)) => {
                match conditions.get(index) {
                    Some((_, Condition::Program(program))) => Some((program, None)),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    pub(super) fn lane(
        &mut self,
        seg: &SegPlan,
        op: &LaneOp,
        positions: Option<&Rc<[usize]>>,
        report: bool,
    ) {
        let Some((program, entries)) = Self::program(self.graph, op) else {
            return;
        };
        let rows = self.store.rows;
        let mut leaves: Vec<Leaf<'a>> = op
            .reads
            .iter()
            .map(|(_, r)| self.store.value(seg, *r))
            .collect();
        // Stable, column-only reads have no row-local scope or random stream
        // to remap. Keep the original positions for errors, tracing and writes.
        let branch = match (positions, leaves.as_slice()) {
            (Some(active), [leaf]) if op.stable && !matches!(op.program, Program::Field) => leaf
                .branch(active)
                .map(|(inner, picks)| (inner.clone(), picks)),
            _ => None,
        };
        let compact = branch.is_some();
        let mut input_rows = rows;
        let selected;
        let input_positions = match branch {
            Some((inner, picks)) => {
                input_rows = inner.len();
                leaves[0] = inner;
                selected = picks;
                crate::compiled::census::Census::movement("compact branch", input_rows, 0);
                selected.as_deref()
            }
            None => positions.map(|p| p.as_ref()),
        };
        let held: Vec<Option<Rc<Records<'a>>>> = match Records::LANE_VIEW {
            true => leaves
                .iter()
                .map(|leaf| leaf.records().filter(|r| r.viewable()))
                .collect(),
            false => Vec::new(),
        };
        let parts: Vec<Option<Vec<(&str, Column)>>> = match held.iter().any(Option::is_some) {
            true => held.iter().map(|r| r.as_ref().map(|r| r.parts())).collect(),
            false => Vec::new(),
        };
        let items: Vec<Option<Column>> = held
            .iter()
            .zip(&parts)
            .map(|(r, p)| Some(r.as_ref()?.item(p.as_ref()?)))
            .collect();
        let mut columns = Columns::with_capacity(input_rows, op.reads.len());
        for (at, ((key, _), leaf)) in op.reads.iter().zip(&leaves).enumerate() {
            let view = match (
                held.get(at).and_then(Option::as_ref),
                items.get(at).and_then(Option::as_ref),
            ) {
                (Some(record), Some(item)) => record.list(item),
                _ => leaf.lane_column(),
            };
            columns = columns.column(key.as_ref(), view);
        }
        let program = match op.specialized.get() {
            Some(special) => special.as_ref().unwrap_or(program),
            None if rows >= Self::SPECIALIZE_ROWS => op
                .specialized
                .get_or_init(|| program.specialize_columns(&columns).ok())
                .as_ref()
                .unwrap_or(program),
            None => program,
        };
        let scopes = match &op.scope {
            None => Bound::blank(input_rows),
            Some(scope) => {
                let mut scopes: Vec<Scope> = vec![Scope::default(); rows];
                for (row, scope) in self.scoped(seg, scope, positions) {
                    scopes[row] = scope;
                }
                Scopes::Owned(scopes)
            }
        };
        let mut outs = Outs::take();
        let mut failures = std::mem::take(&mut self.failures);
        failures.clear();
        let local = positions.map_or(rows, |p| p.len());
        let single = [positions.and_then(|p| p.first().copied()).unwrap_or(0)];
        let uniform = op.uniform && local > 1;
        let keyed = match op.stable && !compact && !uniform && local > 1 {
            true => {
                let hints: Vec<Option<(Rc<[i32]>, usize)>> = op
                    .reads
                    .iter()
                    .map(|(_, r)| {
                        self.store
                            .hints
                            .iter()
                            .find(|(slot, _, _)| *slot == r.slot)
                            .map(|(_, codes, size)| (codes.clone(), *size))
                    })
                    .collect();
                Dedup::distinct(&leaves, &hints, positions, rows)
            }
            false => None,
        };
        let subset = match (uniform, &keyed) {
            (true, _) => Some(&single[..]),
            (false, Some((reps, _))) => Some(&reps[..]),
            (false, None) => input_positions,
        };
        self.runner.evaluate_sites(
            program,
            &self.host.extensions.context,
            scopes.slice(),
            &columns,
            &op.bound,
            subset,
            &mut outs,
            |row, stage, _| failures.push((row, stage)),
        );
        if uniform {
            let stages: Vec<usize> = failures.iter().map(|(_, stage)| *stage).collect();
            failures = stages
                .into_iter()
                .flat_map(|stage| (0..local).map(move |at| (at, stage)))
                .collect();
        }
        if let (Some((reps, ids)), false) = (&keyed, failures.is_empty()) {
            let mut stages: Vec<Vec<usize>> = vec![Vec::new(); reps.len()];
            failures
                .iter()
                .for_each(|&(rep, stage)| stages[rep].push(stage));
            failures = ids
                .iter()
                .enumerate()
                .flat_map(|(at, id)| stages[*id as usize].iter().map(move |&stage| (at, stage)))
                .collect();
        }
        // Dynamic chains already detach at DollarInsert.
        if !self.share_snapshots && !program.program().chain {
            for (out, (_, source)) in outs.iter_mut().zip(entries.into_iter().flatten()) {
                if source.contains('$') {
                    out.detach();
                }
            }
        }
        let traced = matches!(op.program, Program::Expression) && self.probe().is_some();
        let mut ran = Vec::new();
        for (slot, out) in op.outs.iter().zip(outs.iter_mut()) {
            let array = Array::from_output(out);
            let leaf = match (uniform, &keyed) {
                (true, _) => match (!seg.nested.shared_writes)
                    .then(|| Self::templated(&array, local))
                    .flatten()
                {
                    Some(leaf) => leaf,
                    None => array
                        .broadcast(local)
                        .map_or_else(|| Leaf::nulls(local), Leaf::typed),
                },
                (false, Some((_, ids))) => Leaf::typed(array.expand(ids)),
                (false, None) => Leaf::typed(array),
            };
            if traced {
                ran.push(leaf.clone());
            }
            let leaf = self.store.place(leaf, positions);
            self.store.slots[*slot as usize] = Some(leaf);
        }
        if traced {
            self.entries_ran(op, ran);
        }
        let graph = self.graph;
        match (report, op.program, graph.step_at(op.node), entries) {
            (true, Program::Field, Some(step), _) => {
                if let Some((source, _)) = Self::program(graph, op) {
                    let scoped = op.scope.is_some().then(|| scopes.slice());
                    self.fielded(step, source, &columns, scoped, positions, &failures);
                }
            }
            (true, _, Some(step), Some(entries)) => {
                self.report(entries, step, positions, &failures)
            }
            _ => {}
        }
        self.failures = failures;
    }

    fn fielded(
        &mut self,
        step: &crate::compiled::graph::Step,
        source: &LaneProgram,
        columns: &Columns,
        scoped: Option<&[Scope]>,
        positions: Option<&Rc<[usize]>>,
        failures: &[(usize, usize)],
    ) {
        for &(at, _) in failures {
            let row = positions.map_or(at, |p| p.get(at).copied().unwrap_or(at));
            if !self.store.errors.ok(row) {
                continue;
            }
            let scope = match scoped.and_then(|scopes| scopes.get(row)) {
                Some(scope) => scope.clone(),
                None => Scope::new(columns.row(row)),
            };
            let message = match self
                .runner
                .evaluate(
                    source,
                    &self.host.extensions.context.at(row),
                    std::slice::from_ref(&scope),
                )
                .into_iter()
                .next()
            {
                Some(Err(e)) => crate::compiled::exact::Failure::input(e),
                _ => crate::compiled::exact::Failure::EXPRESSION.to_string(),
            };
            self.store.errors.fail(row, &step.node, Rc::from(message));
        }
    }

    pub(super) fn scoped(
        &mut self,
        seg: &SegPlan,
        scope: &Scoped,
        positions: Option<&Rc<[usize]>>,
    ) -> Vec<(usize, Scope)> {
        let value = self.store.value(seg, scope.input);
        let (at, _, nodes) = self.inputs(seg, None, &scope.nodes, positions);
        at.iter()
            .enumerate()
            .map(|(i, &row)| {
                let nodes = nodes.get(i).and_then(Option::as_ref);
                (row, CompiledGraph::scope(&value.get(row), nodes))
            })
            .collect()
    }

    fn report(
        &mut self,
        entries: &[(Arc<str>, Arc<str>)],
        step: &crate::compiled::graph::Step,
        positions: Option<&Rc<[usize]>>,
        failures: &[(usize, usize)],
    ) {
        let mut messages: Vec<Option<Rc<str>>> = vec![None; entries.len().max(1)];
        for &(at, stage) in failures {
            let row = positions.map_or(at, |p| p.get(at).copied().unwrap_or(at));
            if !self.store.errors.ok(row) {
                continue;
            }
            let message = messages.get_mut(stage).map(|m| {
                m.get_or_insert_with(|| {
                    let source = entries
                        .get(stage)
                        .map(|(_, v)| v.as_ref())
                        .unwrap_or_default();
                    Rc::from(crate::compiled::exact::Failure::expression(source))
                })
                .clone()
            });
            self.store
                .errors
                .fail(row, &step.node, message.unwrap_or_else(|| Rc::from("")));
        }
    }
}
