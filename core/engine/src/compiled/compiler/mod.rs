pub(crate) mod graph;
pub(crate) mod table;
pub(crate) use super::access::Projection;
use std::sync::Arc;
use zen_expression::{context::location, lane::LaneProgram, ExpressionKind, IsolateError};

/// An expression keeps its source for precise diagnostics at a reached fault.
/// Invalid code in a branch must not invalidate unrelated branches.
pub(crate) struct Expr {
    pub source: Arc<str>,
    pub code: Result<LaneProgram, String>,
    kind: ExpressionKind,
}
impl Expr {
    pub fn new(source: &Arc<str>, parts: &[&str]) -> Self {
        Self::compile(source, parts, ExpressionKind::Standard)
    }
    pub fn compile(source: &Arc<str>, parts: &[&str], kind: ExpressionKind) -> Self {
        let code =
            LaneProgram::located(source, kind.clone(), location(parts)).map_err(|e| e.to_string());
        Self {
            source: source.clone(),
            code,
            kind,
        }
    }
    pub fn error(&self) -> IsolateError {
        let e = LaneProgram::compile(&self.source, self.kind.clone())
            .err()
            .unwrap_or(IsolateError::ValueCastError);
        if matches!(self.kind, ExpressionKind::Unary) {
            IsolateError::VMError {
                source: zen_expression::vm::VMError::OpcodeErr {
                    opcode: "Parse".into(),
                    message: e.to_string(),
                },
            }
        } else {
            e
        }
    }
}
