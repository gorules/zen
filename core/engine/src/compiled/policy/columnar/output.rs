use crate::compiled::diagnostics::Paths;
use crate::compiled::output::OutputColumn;
use crate::compiled::ColumnarOutput;
use crate::workspace::EvaluationError;
use std::rc::Rc;
use std::sync::Arc;

pub(super) fn output<'a>(
    rows: usize,
    columns: Vec<(Arc<str>, OutputColumn<'a>)>,
    errors: Vec<Option<EvaluationError>>,
    paths: Paths,
) -> ColumnarOutput<'a> {
    ColumnarOutput {
        rows,
        columns,
        errors: errors
            .into_iter()
            .map(|error| error.map(|error| Rc::new(crate::EvaluationError::Policy(error))))
            .collect(),
        paths,
        traces: None,
    }
}
