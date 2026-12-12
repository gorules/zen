use super::value::{self};
pub use super::{PolicyTrace, TraceBatch, TraceDocument};
use zen_types::variable::Variable;

#[derive(Debug, thiserror::Error)]
pub enum TraceError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Json(String),
}

pub(crate) type R<T> = Result<T, TraceError>;

pub(crate) fn bad(msg: impl Into<String>) -> TraceError {
    TraceError::Invalid(msg.into())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Evaluation {
    pub evaluated_at: Option<std::sync::Arc<str>>,
    pub timezone: Option<std::sync::Arc<str>>,
    pub seed: Option<u64>,
}

impl Evaluation {
    pub fn write(&self, out: &mut String) {
        if let Some(at) = &self.evaluated_at {
            out.push_str(",\"evaluatedAt\":");
            value::write_str(at, out);
        }
        if let Some(zone) = &self.timezone {
            out.push_str(",\"timezone\":");
            value::write_str(zone, out);
        }
        if let Some(seed) = self.seed {
            out.push_str(",\"seed\":");
            out.push_str(itoa::Buffer::new().format(seed));
        }
    }
}

pub(crate) fn parse_document(json: &str) -> Result<Variable, TraceError> {
    value::read(json).map_err(|e| TraceError::Json(e.to_string()))
}

#[doc(hidden)]
pub mod testing {
    pub use crate::compiled::trace::{columnar_traced, graph_runs};
}
