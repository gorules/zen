//! Compiled decision graphs and policies. Immutable code is shared across
//! requests. Only the executing thread owns VM frames and mutable values.
mod access;
pub use access::{Selection, View};
mod compiler;
pub(crate) mod decision;
pub mod diagnostics;
pub(crate) mod engine;
mod output;
pub(crate) mod policy;
mod program;
mod runtime;
pub mod trace;

use crate::workspace::types;
use crate::{DecisionGraphResponse, EvaluationError, EvaluationTrace};
pub use output::{ColumnarOutput, OutputColumn, RecordsView};
use serde_json::Value;
type Outcome = Result<DecisionGraphResponse, Box<EvaluationError>>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u32)]
pub enum EngineVersion {
    #[default]
    V1 = 1,
    V2 = 2,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("Unknown engine version {0}")]
pub struct UnknownEngineVersion(pub u32);
impl TryFrom<u32> for EngineVersion {
    type Error = UnknownEngineVersion;
    fn try_from(value: u32) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::V1),
            2 => Ok(Self::V2),
            x => Err(UnknownEngineVersion(x)),
        }
    }
}
#[derive(Clone, Copy, Debug, Default)]
pub(crate) enum Engine {
    #[default]
    Interpreted,
    Compiled,
}
impl From<EngineVersion> for Engine {
    fn from(v: EngineVersion) -> Self {
        match v {
            EngineVersion::V1 => Self::Interpreted,
            EngineVersion::V2 => Self::Compiled,
        }
    }
}
impl Engine {
    pub fn compiled(self) -> bool {
        matches!(self, Self::Compiled)
    }
    pub fn version(self) -> EngineVersion {
        if self.compiled() {
            EngineVersion::V2
        } else {
            EngineVersion::V1
        }
    }
}
pub(crate) mod pinning {
    use crate::EvaluationOptions;
    use zen_expression::context::EvaluationContext;
    impl EvaluationOptions {
        pub(crate) fn single(&self) -> EvaluationContext {
            EvaluationContext::new(self.pinned())
        }
    }
    // A batch can cross several loaders before its first observable
    // clock or draw. All such reads must share one request context.
    pub(crate) struct Batch {
        options: EvaluationOptions,
        active: std::cell::OnceCell<EvaluationContext>,
    }
    impl From<&EvaluationOptions> for Batch {
        fn from(options: &EvaluationOptions) -> Self {
            Self {
                options: *options,
                active: Default::default(),
            }
        }
    }
    impl std::ops::Deref for Batch {
        type Target = EvaluationContext;
        fn deref(&self) -> &Self::Target {
            self.active
                .get_or_init(|| EvaluationContext::batch(self.options.pinned()))
        }
    }
    impl Batch {
        pub fn ready(cx: &EvaluationContext) -> Self {
            Self {
                options: Default::default(),
                active: cx.clone().into(),
            }
        }
        pub fn operand(&self, projection: &super::access::Projection) -> EvaluationContext {
            if let Some(cx) = self.active.get() {
                return cx.clone();
            }
            let o = &self.options;
            if projection.independent
                && !o.trace
                && o.timezone.is_none()
                && o.seed.is_none()
                && o.now.is_none()
            {
                thread_local! { static INERT: EvaluationContext=EvaluationContext::batch(Default::default()); }
                INERT.with(Clone::clone)
            } else {
                (**self).clone()
            }
        }
    }
}
impl DecisionGraphResponse {
    pub fn serialize_with_mode<S: serde::Serializer>(
        &self,
        serializer: S,
        mode: crate::EvaluationTraceKind,
    ) -> Result<S::Ok, S::Error> {
        use crate::EvaluationTraceKind as Mode;
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("performance", &self.performance)?;
        map.serialize_entry("result", &self.result)?;
        if let Some(trace) = self.trace.as_ref().filter(|_| !matches!(mode, Mode::None)) {
            let value = serde_json::to_value(trace).map_err(serde::ser::Error::custom)?;
            match trace {
                EvaluationTrace::V1(_) => {
                    if matches!(mode, Mode::String | Mode::ReferenceString) {
                        map.serialize_entry("trace", &value.to_string())?
                    } else {
                        map.serialize_entry("trace", &value)?
                    }
                }
                _ => map.serialize_entry(
                    "trace",
                    &mode.serialize_trace(&crate::Variable::from(value)),
                )?,
            }
        }
        map.end()
    }
    pub(crate) fn serialized(result: Outcome) -> Result<Value, Value> {
        match result {
            Ok(v) => serde_json::to_value(v).map_err(|e| Value::String(e.to_string())),
            Err(e) => Err(serde_json::to_value(e).unwrap_or_default()),
        }
    }
}
impl<T: Into<EvaluationTrace>> From<types::EvaluationResult<T>> for DecisionGraphResponse {
    fn from(r: types::EvaluationResult<T>) -> Self {
        Self {
            performance: format!("{:.1?}", r.duration),
            result: r.output,
            trace: r.trace.map(Into::into),
        }
    }
}
impl From<types::EvaluationResult> for crate::policy::EvaluationResult {
    fn from(r: types::EvaluationResult) -> Self {
        Self {
            output: r.output,
            duration: r.duration,
            trace: r.trace.map(Into::into),
        }
    }
}
impl From<types::EvaluationError> for crate::policy::EvaluationError {
    fn from(e: types::EvaluationError) -> Self {
        use types::EvaluationError::*;
        match e {
            PolicyNotFound(x) => PolicyNotFound(x),
            GraphNotEvaluable(x) => GraphNotEvaluable(x),
            ImportNotFound {
                policy_path,
                import,
            } => ImportNotFound {
                policy_path,
                import,
            },
            CompilationErrors { policy_path } => CompilationErrors { policy_path },
            GoalNotFound(x) => GoalNotFound(x),
            Unsupported(x) => Unsupported(x),
            MissingRequiredInputs { goals, missing } => MissingRequiredInputs { goals, missing },
            InputValidationFailed { errors } => InputValidationFailed { errors },
            ExpressionFailed {
                policy_path,
                block_id,
                expression,
                source,
                partial_trace,
            } => ExpressionFailed {
                policy_path,
                block_id,
                expression,
                source,
                partial_trace: partial_trace.map(|t| Box::new((*t).into())),
            },
        }
    }
}
