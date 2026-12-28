use crate::error::ZenError;
use serde_json::Value;
use std::collections::HashMap;
use zen_engine::nodes::custom::CustomDecisionNode;
use zen_engine::{DecisionGraphResponse, DecisionGraphTrace, EvaluationTrace};
use zen_expression::Variable;

pub struct JsonBuffer(pub Vec<u8>);
uniffi::custom_newtype!(JsonBuffer, Vec<u8>);

impl TryFrom<JsonBuffer> for Value {
    type Error = ZenError;

    fn try_from(value: JsonBuffer) -> Result<Self, Self::Error> {
        serde_json::from_slice(&value.0).map_err(|_| ZenError::JsonDeserializationFailed)
    }
}

impl TryFrom<JsonBuffer> for Variable {
    type Error = ZenError;

    fn try_from(value: JsonBuffer) -> Result<Self, Self::Error> {
        serde_json::from_slice(&value.0).map_err(|_| ZenError::JsonDeserializationFailed)
    }
}

impl TryFrom<Value> for JsonBuffer {
    type Error = ZenError;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        serde_json::to_vec(&value)
            .map(|v| JsonBuffer(v))
            .map_err(|_| ZenError::JsonSerializationFailed)
    }
}

impl TryFrom<Variable> for JsonBuffer {
    type Error = ZenError;

    fn try_from(var: Variable) -> Result<Self, Self::Error> {
        serde_json::to_vec(&var)
            .map(|v| JsonBuffer(v))
            .map_err(|_| ZenError::JsonSerializationFailed)
    }
}

#[derive(uniffi::Record)]
pub struct ZenEngineTrace {
    pub id: String,
    pub name: String,
    pub input: JsonBuffer,
    pub output: JsonBuffer,
    pub performance: Option<String>,
    pub trace_data: Option<JsonBuffer>,
    pub order: u32,
}

impl TryFrom<DecisionGraphTrace> for ZenEngineTrace {
    type Error = ZenError;

    fn try_from(value: DecisionGraphTrace) -> Result<Self, Self::Error> {
        Ok(Self {
            id: value.id.to_string(),
            name: value.name.to_string(),
            input: JsonBuffer::try_from(value.input)?,
            output: JsonBuffer::try_from(value.output)?,
            performance: value.performance.map(|p| p.to_string()),
            trace_data: value.trace_data.map(JsonBuffer::try_from).transpose()?,
            order: value.order,
        })
    }
}

#[derive(uniffi::Record)]
pub struct ZenEngineResponse {
    pub performance: String,
    pub result: JsonBuffer,
    pub trace: Option<HashMap<String, ZenEngineTrace>>,
    /// The trace of a policy, and on engine version 2 of every decision, as one JSON document.
    #[uniffi(default = None)]
    pub trace_document: Option<JsonBuffer>,
}

impl TryFrom<DecisionGraphResponse> for ZenEngineResponse {
    type Error = ZenError;

    fn try_from(value: DecisionGraphResponse) -> Result<Self, Self::Error> {
        let (trace, trace_document) = match value.trace {
            None => (None, None),
            Some(EvaluationTrace::Graph(nodes)) => {
                let nodes = nodes.into_iter();
                let nodes =
                    nodes.map(|(id, node)| Ok((id.to_string(), ZenEngineTrace::try_from(node)?)));
                (Some(nodes.collect::<Result<_, ZenError>>()?), None)
            }
            Some(document @ (EvaluationTrace::Policy(_) | EvaluationTrace::Compiled(_))) => {
                let text = serde_json::to_vec(&document);
                let text = text.map_err(|_| ZenError::JsonSerializationFailed)?;
                (None, Some(JsonBuffer(text)))
            }
        };
        Ok(Self {
            performance: value.performance,
            result: JsonBuffer::try_from(value.result)?,
            trace,
            trace_document,
        })
    }
}

#[derive(uniffi::Record)]
pub struct ZenBatchRequest {
    pub key: String,
    pub context: JsonBuffer,
}

#[derive(uniffi::Record)]
pub struct ZenBatchResult {
    pub success: bool,
    pub data: Option<ZenEngineResponse>,
    pub error: Option<String>,
}

#[derive(uniffi::Record)]
pub struct ZenEngineHandlerResponse {
    pub output: JsonBuffer,
    pub trace_data: Option<JsonBuffer>,
}

#[derive(uniffi::Record)]
pub struct DecisionNode {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub config: JsonBuffer,
}

impl From<CustomDecisionNode> for DecisionNode {
    fn from(value: CustomDecisionNode) -> Self {
        Self {
            id: value.id.to_string(),
            name: value.name.to_string(),
            kind: value.kind.to_string(),
            config: JsonBuffer(serde_json::to_vec(&value.config).unwrap()),
        }
    }
}

#[derive(uniffi::Record)]
pub struct ZenEngineHandlerRequest {
    pub input: JsonBuffer,
    pub node: DecisionNode,
}
