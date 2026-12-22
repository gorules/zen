use super::*;
use crate::decision_graph::cleaner::VariableCleaner;
use crate::{DecisionGraphResponse, EvaluationTrace};
use std::time::Instant;

impl Program {
    pub async fn evaluate(
        &self,
        input: Variable,
        options: EvaluationOptions,
    ) -> Result<DecisionGraphResponse, Failure> {
        self.evaluate_with(input, options, self.runtime).await
    }
    /// Replace the program defaults for this evaluation only.
    pub async fn evaluate_with(
        &self,
        input: Variable,
        options: EvaluationOptions,
        settings: RuntimeOptions,
    ) -> Result<DecisionGraphResponse, Failure> {
        let start = Instant::now();
        let mut session = self.session();
        session.run_with(&input, options, settings).await;
        session.trace(0);
        let trace = session.frame.traces.pop();
        if let Some(mut error) = session.frame.errors.pop().flatten() {
            if let EvaluationError::NodeError { trace: slot, .. } = &mut *error {
                *slot = trace.as_ref().map(|t| Variable::from(&t.document(false)));
            }
            return Err(error);
        }
        let result = session.materialize(0);
        Ok(DecisionGraphResponse {
            performance: format!("{:.1?}", start.elapsed()),
            result,
            trace: trace.map(EvaluationTrace::Compiled),
        })
    }
}

impl<'a> Session<'a> {
    pub fn len(&self) -> usize {
        self.frame.data.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn trace(&self, row: usize) -> Option<&Trace> {
        self.frame
            .traces
            .get(row)
            .inspect(|t| t.resolve(&self.frame.data, row))
    }
    pub fn error(&self, row: usize) -> Option<&EvaluationError> {
        self.frame.errors.get(row)?.as_deref()
    }
    pub fn output(&self) -> &Storage<'a> {
        &self.frame.data
    }
    /// The computed output before legacy result cleaning. Check error(row)
    /// for failures. The view can feed another session directly.
    pub fn view(&self) -> View<'_> {
        self.frame.data.view(self.plan.result_slot())
    }
    pub fn column(&self, path: &str) -> Option<Column<'_>> {
        let mut slot = self.plan.result_slot();
        for key in path.split('.') {
            slot = self.plan.slots.get(slot, Step::Field(key.into()))?;
        }
        self.frame.data.column(slot)
    }
    pub fn result(&self, row: usize) -> Result<Variable, &EvaluationError> {
        assert!(row < self.len());
        if let Some(e) = self.error(row) {
            return Err(e);
        }
        Ok(self.materialize(row))
    }
    fn materialize(&self, row: usize) -> Variable {
        let slot = self.plan.result_slot();
        let graph = matches!(self.plan.body, Body::Graph(_));
        let value = if graph && !self.plan.isolate {
            self.frame.data.detached(slot, row)
        } else {
            self.frame.data.at(slot, row).materialize()
        };
        if graph {
            let result = Variable::empty_object().merge_clone(&value);
            VariableCleaner::new().clean(&result);
            result
        } else {
            value
        }
    }
    pub fn materialize_into(&self, out: &mut Output<'a>) {
        out.values()
            .extend((0..self.len()).map(|row| self.result(row).map(Into::into).unwrap_or_default()))
    }
}
