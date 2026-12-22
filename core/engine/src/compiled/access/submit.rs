use super::{Fields, Projection, Selection};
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
impl Workspace {
    fn with_workspace<T>(owned: bool, trace: bool, f: impl FnOnce(&mut Workspace) -> T) -> T {
        let mut vm = VM.take();
        vm.runner = vm.runner.with_graph_inputs(owned, trace);
        let result = f(&mut vm);
        vm.scopes.clear();
        VM.set(vm);
        result
    }
}
impl Projection {
    pub(super) fn submit<'a>(
        &self,
        mut fields: Fields<'a>,
        program: &LaneProgram,
        sites: &[Binding],
        input: &Columns,
        context: &EvaluationContext,
        selection: Selection,
        roots: impl FnOnce(&mut Vec<Scope>),
        fail: impl FnMut(usize, usize, Fault),
    ) -> Fields<'a> {
        Workspace::with_workspace(false, false, |vm| {
            roots(&mut vm.scopes);
            let subset = match selection {
                Selection::All(_) if !vm.scopes.is_empty() => None,
                Selection::Indices(rows) => Some(rows),
                Selection::One(ref i) => Some(std::slice::from_ref(i)),
                other => {
                    let start = other.at(0);
                    let end = start + other.len();
                    vm.identity.extend(vm.identity.len()..end);
                    Some(&vm.identity[start..end])
                }
            };
            diagnostics::Diagnostics::timed("bound sites", selection.len(), || {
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
                    .zip(vm.outputs.drain(..))
                    .map(|(path, v)| OutputColumn::from(v).at(path)),
            );
            fields
        })
    }
}
/// Row numbers in a selection address the current frame. The context maps
/// them to caller rows (or loop items) even when the selection is sparse.
impl Expr {
    pub(crate) fn evaluate(
        &self,
        scopes: &[Scope],
        rows: Selection,
        cx: &EvaluationContext,
        mut write: impl FnMut(usize, Result<Variable, IsolateError>),
    ) {
        if rows.is_empty() {
            return;
        }
        let program = match &self.code {
            Ok(p) => p,
            Err(e) => {
                for i in rows {
                    write(i, Err(e.into()))
                }
                return;
            }
        };
        diagnostics::Diagnostics::timed("expression", rows.len(), || {
            Workspace::with_workspace(true, false, |vm| {
                let runner = &mut vm.runner;
                if matches!(rows,Selection::All(n) if n==scopes.len()) {
                    runner.evaluate_with(program, cx, scopes, &mut write)
                } else if let Selection::One(i) = rows {
                    write(i, runner.evaluate_one(program, &cx.at(i), &scopes[i]))
                } else {
                    let subset = match rows {
                        Selection::Indices(s) => s,
                        _ => {
                            let start = rows.at(0);
                            let end = start + rows.len();
                            vm.identity.extend(vm.identity.len()..end);
                            &vm.identity[start..end]
                        }
                    };
                    runner.evaluate_bound(
                        program,
                        cx,
                        scopes,
                        &Columns::new(scopes.len()),
                        &|_| Binding::Row,
                        Some(subset),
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
}
impl Projection {
    pub(crate) fn project(
        &self,
        scopes: &[Scope],
        cx: &EvaluationContext,
        trace: bool,
        mask: Option<&[bool]>,
        mut write: impl FnMut(usize, Result<Vec<Variable>, (usize, IsolateError)>),
    ) {
        diagnostics::Diagnostics::timed("projection", scopes.len(), || {
            Workspace::with_workspace(true, trace, |vm| {
                let runner = &mut vm.runner;
                runner.evaluate_many(&self.code, cx, scopes, mask, |row, v| {
                    if let Some(v) = v {
                        write(row, v)
                    }
                });
            })
        });
    }
}
