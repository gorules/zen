use crate::compiled::diagnostics::Paths;
use crate::compiled::output::OutputColumn;
use crate::compiled::shred::Shredder;
use crate::compiled::ColumnarOutput;
use crate::workspace::{EvaluationError, EvaluationResult};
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

pub(super) fn from_results<'a>(
    rows: usize,
    results: Vec<Result<EvaluationResult, EvaluationError>>,
    rooted: bool,
) -> ColumnarOutput<'a> {
    let (columns, errors) = match rooted {
        true => {
            let mut values = Vec::with_capacity(rows);
            let errors = results
                .into_iter()
                .map(|result| match result {
                    Ok(result) => {
                        values.push(result.output);
                        None
                    }
                    Err(error) => {
                        values.push(zen_expression::Variable::Null);
                        Some(error)
                    }
                })
                .collect();
            (super::sheet::Sheet::rooted(values), errors)
        }
        false => Shredder::results(results, |result: &EvaluationResult| &result.output),
    };
    output(
        rows,
        columns,
        errors,
        Paths {
            hosted: rows,
            ..Paths::default()
        },
    )
}
