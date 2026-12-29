use super::{
    Body, Column, EvaluationError, EvaluationOptions, Failure, Program, Series, Session, Slot,
    Storage, Trace, Variable, View,
};
use crate::decision_graph::cleaner::ZEN_RESERVED_PROPERTIES;
use crate::{DecisionGraphResponse, EvaluationTrace};
use std::time::Instant;
use zen_expression::lane::rows::BySlot;

impl Program {
    pub async fn evaluate(
        &self,
        input: Variable,
        options: EvaluationOptions,
    ) -> Result<DecisionGraphResponse, Failure> {
        let start = Instant::now();
        let mut session = self.session();
        session.run(&input, options).await;
        let trace = session.frame.traces.pop();
        if let Some(mut error) = session.frame.errors.pop().flatten() {
            if let EvaluationError::NodeError { trace: slot, .. } = &mut *error {
                *slot = trace.as_ref().map(Trace::parse);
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
        self.frame.traces.get(row)
    }
    pub fn error(&self, row: usize) -> Option<&EvaluationError> {
        self.frame.errors.get(row)?.as_deref()
    }
    pub fn output(&self) -> &Storage<'a> {
        &self.frame.data
    }
    /// The computed output before legacy result cleaning. Check error(row)
    /// for failures. The view can feed another session directly.
    pub fn view(&self) -> View<'_, '_> {
        self.frame.data.view(self.plan.result_slot())
    }
    /// The results as columns, a level at a time. Rows with an error(row)
    /// have no result, whatever their cells hold.
    pub fn columns(&self) -> Series<'_> {
        let (omit, merged) = match &self.plan.body {
            Body::Policy(_) => (None, false),
            Body::Graph(g) => (Some(ZEN_RESERVED_PROPERTIES), !g.merged()),
        };
        Series::new(self.view(), omit, merged)
    }
    /// One field of columns(), if its cells did not have to be collected.
    pub fn column(&self, path: &str) -> Option<Column<'_>> {
        let mut keys = path.split('.');
        keys.try_fold(self.columns(), |series, key| series.field(key))?
            .borrowed()?
            .whole()
    }
    pub fn result(&self, row: usize) -> Result<Variable, &EvaluationError> {
        assert!(row < self.len());
        if let Some(e) = self.error(row) {
            return Err(e);
        }
        Ok(self.materialize(row))
    }
    /// A copy, which the caller may change.
    fn materialize(&self, row: usize) -> Variable {
        let data = &self.frame.data;
        if data.layout().references {
            return data.observe(self.plan.result_slot(), row).copied();
        }
        match &self.plan.body {
            Body::Graph(g) => g.output(data, row, ZEN_RESERVED_PROPERTIES),
            Body::Policy(_) => data.detached(Slot::ROOT, row),
        }
    }
}
