use super::{Fields, Projection};
use crate::compiled::{compiler::Expr, diagnostics, OutputColumn};
use std::cell::Cell;
use zen_expression::{
    context::EvaluationContext,
    lane::{Binding, Columns, Fault, LaneProgram, LaneRunner, Output},
    IsolateError, Scope, Variable,
};

#[derive(Default)]
struct Workspace {
    runner: LaneRunner,
    identity: Vec<usize>,
    scopes: Vec<Scope>,
    outputs: Vec<Output>,
}
thread_local! {static VM:Cell<Workspace>=Cell::default();}
fn with_workspace<T>(owned: bool, trace: bool, f: impl FnOnce(&mut Workspace) -> T) -> T {
    let mut vm = VM.take();
    vm.runner = vm.runner.with_graph_inputs(owned, trace);
    let result = f(&mut vm);
    vm.scopes.clear();
    VM.set(vm);
    result
}
impl Projection {
    pub(super) fn submit<'a>(
        &self,
        mut fields: Fields<'a>,
        program: &LaneProgram,
        sites: &[Binding],
        input: &Columns,
        context: &EvaluationContext,
        roots: impl FnOnce(&mut Vec<Scope>),
        fail: impl FnMut(usize, usize, Fault),
    ) -> Fields<'a> {
        with_workspace(false, false, |vm| {
            roots(&mut vm.scopes);
            let subset = if vm.scopes.is_empty() {
                vm.identity.extend(vm.identity.len()..input.rows);
                Some(&vm.identity[..input.rows])
            } else {
                None
            };
            diagnostics::timed("bound sites", input.rows, || {
                vm.runner.evaluate_sites(
                    program,
                    context,
                    &vm.scopes,
                    input,
                    sites,
                    subset,
                    &mut vm.outputs,
                    fail,
                )
            });
            fields.extend(
                self.keys
                    .iter()
                    .cloned()
                    .zip(vm.outputs.drain(..).map(OutputColumn::output)),
            );
            fields
        })
    }
}
/// Row numbers in a selection address the current frame. The context maps
/// them to caller rows (or loop items) even when the selection is sparse.
pub(crate) fn evaluate(
    expr: &Expr,
    scopes: &[Scope],
    rows: &[usize],
    cx: &EvaluationContext,
    mut write: impl FnMut(usize, Result<Variable, IsolateError>),
) {
    if rows.is_empty() {
        return;
    }
    let Ok(program) = &expr.code else {
        for &i in rows {
            write(i, Err(expr.error()))
        }
        return;
    };
    diagnostics::timed("expression", rows.len(), || {
        with_workspace(true, false, |vm| {
            let runner = &mut vm.runner;
            if rows.len() == scopes.len() {
                runner.evaluate_with(program, cx, scopes, &mut write)
            } else if let [i] = rows {
                write(*i, runner.evaluate_one(program, &cx.at(*i), &scopes[*i]))
            } else {
                runner.evaluate_bound(
                    program,
                    cx,
                    scopes,
                    &Columns::new(scopes.len()),
                    &|_| Binding::Row,
                    Some(rows),
                    |i, r| {
                        write(
                            i,
                            r.map(|mut v| v.pop().unwrap_or_default())
                                .map_err(|(_, e)| e),
                        )
                    },
                );
            }
        })
    });
}
pub(crate) fn project(
    projection: &Projection,
    scopes: &[Scope],
    cx: &EvaluationContext,
    trace: bool,
    mut write: impl FnMut(usize, Result<Vec<Variable>, (usize, IsolateError)>),
) {
    diagnostics::timed("projection", scopes.len(), || {
        with_workspace(true, trace, |vm| {
            let runner = &mut vm.runner;
            runner.evaluate_many(&projection.code, cx, scopes, None, |row, v| {
                if let Some(v) = v {
                    write(row, v)
                }
            });
        })
    });
}
