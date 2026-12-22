pub(crate) mod graph;
mod switch;
pub(crate) use super::access::Projection;
use std::sync::Arc;
use zen_expression::{context::location, lane::LaneProgram, ExpressionKind, IsolateError};

pub(crate) struct Expr {
    pub source: Arc<str>,
    pub code: Result<LaneProgram, Fault>,
    pub history: bool,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct Fault(pub IsolateError);
impl From<&Fault> for IsolateError {
    fn from(e: &Fault) -> Self {
        use IsolateError::*;
        match &e.0 {
            LexerError { source } => LexerError {
                source: source.clone(),
            },
            ParserError { source } => ParserError {
                source: source.clone(),
            },
            CompilerError { source } => CompilerError {
                source: source.clone(),
            },
            VMError { source } => VMError {
                source: source.clone(),
            },
            ReferenceError => ReferenceError,
            MissingContextReference => MissingContextReference,
            ValueCastError => ValueCastError,
        }
    }
}
impl Expr {
    pub fn new(source: &Arc<str>, parts: &[&str]) -> Self {
        Self::compile(source, parts, ExpressionKind::Standard)
    }
    pub fn compile(source: &Arc<str>, parts: &[&str], kind: ExpressionKind) -> Self {
        let unary = matches!(kind, ExpressionKind::Unary);
        let history = zen_expression::lane::SourceInfo::reads(source, unary).nodes;
        let code = LaneProgram::located(source, kind, location(parts)).map_err(|err| {
            Fault(if unary {
                IsolateError::VMError {
                    source: zen_expression::vm::VMError::OpcodeErr {
                        opcode: "Parse".into(),
                        message: err.to_string(),
                    },
                }
            } else {
                err
            })
        });
        Self {
            source: source.clone(),
            code,
            history,
        }
    }
}
