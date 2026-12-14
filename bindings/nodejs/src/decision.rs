use crate::convert::NodeEvalResponse;
use crate::engine::ZenEvaluateOptions;
use crate::mt::spawn_worker;
use crate::safe_result::SafeResult;
use napi::anyhow::anyhow;
use napi_derive::napi;
use serde_json::Value;
use std::sync::Arc;
use zen_engine::Decision;

#[napi]
pub struct ZenDecision(pub(crate) Arc<Decision>);

impl From<Decision> for ZenDecision {
    fn from(value: Decision) -> Self {
        Self(value.into())
    }
}

#[napi]
impl ZenDecision {
    #[napi(constructor)]
    pub fn new() -> napi::Result<Self> {
        Err(anyhow!("Private constructor").into())
    }

    #[napi(ts_return_type = "Promise<ZenEngineResponse>")]
    pub async fn evaluate(
        &self,
        context: Value,
        opts: Option<ZenEvaluateOptions>,
    ) -> napi::Result<NodeEvalResponse> {
        let decision = self.0.clone();
        let kind = crate::engine::JsEvaluationTraceKind::kind(&opts);
        let options: zen_engine::EvaluationOptions = opts.unwrap_or_default().try_into()?;
        let result = spawn_worker(move || async move {
            let context = zen_engine::Variable::try_from_value(context).map_err(
                |e| serde_json::json!({ "type": "ContextError", "source": e.to_string() }),
            )?;
            decision
                .evaluate_with_opts(context, options)
                .await
                .map(|response| NodeEvalResponse::build(response, kind))
                .map_err(|e| crate::engine::JsEvaluationTraceKind::failure(&e, kind))
        })
        .await
        .map_err(|_| anyhow!("Hook timed out"))?
        .map_err(|e| anyhow!(e))?;

        Ok(result)
    }

    #[napi(
        ts_return_type = "Promise<{ success: true, data: ZenEngineResponse } | { success: false; error: any; }>"
    )]
    pub async fn safe_evaluate(
        &self,
        context: Value,
        opts: Option<ZenEvaluateOptions>,
    ) -> SafeResult<NodeEvalResponse> {
        self.evaluate(context, opts).await.into()
    }

    #[napi]
    pub fn validate(&self) -> napi::Result<()> {
        let decision = self.0.clone();
        let result = decision
            .validate()
            .map_err(|e| anyhow!(serde_json::to_string(&e).unwrap_or_else(|_| e.to_string())))?;

        Ok(result)
    }
}
