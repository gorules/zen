pub(crate) mod artifact;
pub(crate) mod compile;
mod execute;
mod fields;
pub(crate) mod select;
use crate::policy::{EvaluationError, EvaluationResult};
pub(crate) use compile::Policy;
type ResultRow = Result<EvaluationResult, EvaluationError>;
