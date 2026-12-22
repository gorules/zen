use super::{Policy, ResultRow};
use crate::{
    columns::Columns,
    compiled::{diagnostics::Paths, runtime::Input},
    policy::{EvaluateRequest, EvaluationError, EvaluationResult},
    workspace::db::Db,
    ColumnarOutput, DecisionGraphResponse,
};
use ahash::{HashMap, HashSet};
use std::{cell::RefCell, sync::Arc};
use zen_expression::{context::EvaluationContext, Variable};
#[derive(Default)]
pub(crate) struct Artifacts(RefCell<HashMap<Arc<str>, Arc<Policy>>>);
pub(crate) struct Runtime;
impl Runtime {
    pub fn check_evaluable(db: &Db, req: &EvaluateRequest) -> Result<(), EvaluationError> {
        let key = &req.policy_path;
        if db.is_graph(key) {
            return Err(EvaluationError::GraphNotEvaluable(key.clone()));
        }
        let mut queue = vec![key.clone()];
        let mut seen = HashSet::default();
        while let Some(path) = queue.pop() {
            if !seen.insert(path.clone()) {
                continue;
            }
            let Some(doc) = db.raw_policy(&path) else {
                return Err(EvaluationError::PolicyNotFound(path));
            };
            for import in &doc.imports {
                if db.raw_policy(import).is_none() {
                    return Err(EvaluationError::ImportNotFound {
                        policy_path: path,
                        import: import.clone(),
                    });
                }
                queue.push(import.clone())
            }
        }
        Ok(())
    }
    fn get(
        db: &Db,
        cache: &Artifacts,
        req: &EvaluateRequest,
    ) -> Result<Arc<Policy>, EvaluationError> {
        let key = &req.policy_path;
        // The workspace invalidates its snapshot when any member or
        // import changes. Only a validated artifact can be a cache hit.
        if let Some(hit) = cache.0.borrow().get(key) {
            if db
                .snapshot()
                .eval_artifacts
                .borrow()
                .get(key)
                .is_some_and(|source| Arc::ptr_eq(&hit.source, source))
            {
                return Ok(hit.clone());
            }
        }
        Self::check_evaluable(db, req)?;
        let source = db.eval_artifact(key);
        let p = Arc::new(Policy::compile(key.clone(), source));
        cache.0.borrow_mut().insert(key.clone(), p.clone());
        Ok(p)
    }
    fn single(
        db: &Db,
        cache: &Artifacts,
        req: &EvaluateRequest,
        cx: &EvaluationContext,
        extras: bool,
    ) -> ResultRow {
        Self::get(db, cache, req)?
            .run(
                Input::Records(std::slice::from_ref(&req.input)),
                &req.goals,
                cx,
                req.trace || extras,
                extras,
            )
            .remove(0)
    }
    pub fn evaluate(
        db: &Db,
        cache: &Artifacts,
        req: &EvaluateRequest,
        cx: &EvaluationContext,
    ) -> Result<EvaluationResult, EvaluationError> {
        Self::single(db, cache, req, cx, false)
    }
    pub fn enhance_trace(
        db: &Db,
        cache: &Artifacts,
        req: &EvaluateRequest,
        cx: &EvaluationContext,
    ) -> ResultRow {
        Self::single(db, cache, req, cx, true)
    }
    pub fn evaluate_batch(
        db: &Db,
        cache: &Artifacts,
        requests: &[EvaluateRequest],
        cx: &EvaluationContext,
    ) -> Vec<ResultRow> {
        let mut results = Vec::with_capacity(requests.len());
        while let Some(req) = requests.get(results.len()) {
            let start = results.len();
            let group = requests[start..]
                .iter()
                .take_while(|r| {
                    r.policy_path == req.policy_path && r.goals == req.goals && r.trace == req.trace
                })
                .count();
            let p = match Self::get(db, cache, req) {
                Ok(p) => p,
                Err(e) => {
                    results.push(Err(e));
                    continue;
                }
            };
            let values: Vec<_> = requests[start..start + group]
                .iter()
                .map(|r| r.input.clone())
                .collect();
            let context = if start == 0 {
                cx.clone()
            } else {
                cx.rows(&(start..start + group).collect::<Vec<_>>())
            };
            results.extend(p.run(
                Input::Records(&values),
                &req.goals,
                &context,
                req.trace,
                false,
            ));
        }
        results
    }
    pub fn evaluate_columns<'a>(
        db: &Db,
        cache: &Artifacts,
        path: &Arc<str>,
        goals: &[Arc<str>],
        input: &'a Columns<'a>,
        cx: &crate::compiled::pinning::Batch,
        trace: bool,
    ) -> Result<ColumnarOutput<'a>, EvaluationError> {
        let req = EvaluateRequest {
            policy_path: path.clone(),
            goals: goals.to_vec(),
            input: Variable::Null,
            trace,
        };
        let p = Self::get(db, cache, &req)?;
        if let Some(projection) = p.default.projection.as_ref().filter(|_| goals.is_empty()) {
            if let Some(out) = p.columns(input, &cx.operand(projection), trace) {
                return Ok(out);
            }
        }
        Ok(Self::materialized(&p, input, goals, cx, trace))
    }
    fn materialized<'a>(
        p: &Policy,
        input: &'a Columns<'a>,
        goals: &[Arc<str>],
        cx: &EvaluationContext,
        trace: bool,
    ) -> ColumnarOutput<'a> {
        let results = p
            .run(Input::Columns(input), goals, cx, trace, false)
            .into_iter()
            .map(|r| r.map(DecisionGraphResponse::from).map_err(Into::into))
            .collect();
        let mut out = ColumnarOutput::from_results(
            results,
            trace,
            Paths {
                laned: p.instructions.len(),
                hosted: 0,
            },
        );
        let mut fields = Vec::new();
        for &id in &p.default.order {
            let step = &p.instructions[id];
            use super::compile::Action::*;
            match &step.op {
                Write { path, .. } | Assert { path, .. } | Match { path, .. } => {
                    fields.push(path.clone())
                }
                Table(table) => fields.extend(table.columns.iter().map(|c| c.path.clone())),
            }
        }
        out.expose_fields(input, fields);
        out
    }
}
