use super::transform::Item;
use super::{evaluate, indices};
use crate::compiled::compiler::table::{Rule, Table};
use serde_json::Value;
use zen_expression::{context::EvaluationContext, IsolateError, Scope, Variable};
pub(crate) struct References {
    cache: Vec<Vec<Option<Variable>>>,
}
impl References {
    pub fn new(table: &Table, n: usize) -> Self {
        Self {
            cache: vec![vec![None; n]; table.fields.len()],
        }
    }
    pub(crate) fn candidates(
        &mut self,
        table: &Table,
        scopes: &[Scope],
        cx: &EvaluationContext,
        mut fault: impl FnMut(usize, &std::sync::Arc<str>, IsolateError),
    ) -> Vec<Option<fixedbitset::FixedBitSet>> {
        let Some(index) = &table.index else {
            return Vec::new();
        };
        let mut allowed: Vec<Option<fixedbitset::FixedBitSet>> = vec![None; scopes.len()];
        let mut live = indices(scopes.len());
        for (col, idx) in index.columns.iter().enumerate() {
            let (Some(column), Some(field)) = (idx, &table.fields[col]) else {
                continue;
            };
            let cache = &mut self.cache[table.slots[col]];
            evaluate(field, scopes, &live, cx, |i, v| match v {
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
            live.retain(|&i| allowed[i].is_some());
        }
        allowed
    }
    pub fn test(
        &mut self,
        table: &Table,
        rule: &Rule,
        scopes: &mut [Scope],
        rows: &[usize],
        cx: &EvaluationContext,
        mut fault: impl FnMut(usize, &std::sync::Arc<str>, IsolateError),
    ) -> Vec<usize> {
        let mut live = rows.to_vec();
        for (col, test) in &rule.tests {
            if live.is_empty() {
                break;
            }
            live = self.cell(table, *col, test, scopes, &live, cx, &mut fault);
        }
        live
    }
    #[allow(clippy::too_many_arguments)]
    pub fn cell(
        &mut self,
        table: &Table,
        col: usize,
        test: &crate::compiled::compiler::Expr,
        scopes: &mut [Scope],
        rows: &[usize],
        cx: &EvaluationContext,
        mut fault: impl FnMut(usize, &std::sync::Arc<str>, IsolateError),
    ) -> Vec<usize> {
        let mut live = rows.to_vec();
        if let Some(field) = &table.fields[col] {
            let cached = &mut self.cache[table.slots[col]];
            let missing: Vec<_> = live
                .iter()
                .copied()
                .filter(|&i| cached[i].is_none())
                .collect();
            evaluate(field, scopes, &missing, cx, |i, v| match v {
                Ok(v) => cached[i] = Some(v),
                Err(e) => fault(i, &field.source, e),
            });
            live.retain(|&i| {
                if let Some(v) = &cached[i] {
                    scopes[i].set_local(Variable::dollar_key(), v.clone());
                    true
                } else {
                    false
                }
            });
        }
        let mut pass = Vec::with_capacity(live.len());
        evaluate(test, scopes, &live, cx, |i, v| match v {
            Ok(v) if v.as_bool() == Some(true) => pass.push(i),
            Err(e) => fault(i, &test.source, e),
            _ => {}
        });
        pass
    }
}
pub(super) fn run(
    table: &Table,
    all: bool,
    scopes: &mut [Scope],
    cx: &EvaluationContext,
    trace: bool,
) -> Vec<Item> {
    let n = scopes.len();
    let mut live = indices(n);
    let mut refs = References::new(table, n);
    let mut results: Vec<_> = (0..n).map(|_| Item::new(Variable::Null)).collect();
    let mut arrays = vec![Vec::new(); n];
    let mut lists = if table.collect && !all {
        vec![vec![Vec::new(); n]; table.columns.len()]
    } else {
        vec![]
    };
    for (index, rule) in table.rules.iter().enumerate() {
        if live.is_empty() {
            break;
        }
        let mut matched = refs.test(table, rule, scopes, &live, cx, |_, _, _| {});
        if matched.is_empty() {
            continue;
        }
        let mut cells = vec![Vec::new(); n];
        for (col, expr) in &rule.writes {
            let target = &table.columns[*col];
            let selected: Vec<_> = matched
                .iter()
                .copied()
                .filter(|&i| all || target.collect || matches!(results[i].value, Variable::Null))
                .collect();
            let mut failed = Vec::new();
            evaluate(expr, scopes, &selected, cx, |i, v| match v {
                Ok(v) => cells[i].push((*col, v.deep_clone())),
                Err(_) => failed.push(i),
            });
            if !failed.is_empty() {
                matched.retain(|i| failed.binary_search(i).is_err());
            }
        }
        for i in matched {
            let out = Variable::empty_object();
            for (col, value) in cells[i].drain(..) {
                let target = &table.columns[col];
                if target.collect && !all {
                    lists[col][i].push(value)
                } else {
                    out.dot_insert(&target.path, value);
                }
            }
            if all {
                arrays[i].push(out)
            } else if matches!(results[i].value, Variable::Null) {
                results[i].value = out;
            }
            if trace {
                results[i]
                    .rows
                    .push(crate::compiled::trace::hit(index, rule.id.as_deref()));
            }
        }
        if !all && !table.collect {
            live.retain(|&i| matches!(results[i].value, Variable::Null));
        }
    }
    for (i, item) in results.iter_mut().enumerate() {
        if all {
            item.value = Variable::from_array(std::mem::take(&mut arrays[i]));
        } else if table.collect && item.value.is_object() {
            for (j, col) in table
                .columns
                .iter()
                .enumerate()
                .filter(|(_, c)| c.collect && !c.path.is_empty())
            {
                item.value.dot_insert(
                    &col.path,
                    Variable::from_array(std::mem::take(&mut lists[j][i])),
                );
            }
        }
        if trace && !item.rows.is_empty() {
            item.facts["rows"] = Value::Array(std::mem::take(&mut item.rows));
        }
    }
    results
}
