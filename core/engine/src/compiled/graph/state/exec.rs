use crate::compiled::content::Content;
use crate::compiled::graph::{CompiledGraph, Kind, Step};
use crate::compiled::host::function::v1::FunctionV1NodeHandler;
use crate::compiled::host::function::v2::FunctionV2NodeHandler;
use crate::compiled::host::input::dates::DeclaredDates;
use crate::compiled::host::variable_json::{Guards, VariableNode};
use crate::compiled::host::NodeError;
use crate::compiled::host::{NodeContextConfig, NodeHandlerExtensions};
use crate::model::DecisionNodeKind;
use std::sync::Arc;
use zen_expression::Variable;
use zen_types::decision::FunctionNodeContent;

impl CompiledGraph {
    pub(in crate::compiled::graph) fn external(step: &Step) -> bool {
        matches!(
            step.node.kind,
            DecisionNodeKind::FunctionNode { .. }
                | DecisionNodeKind::DecisionNode { .. }
                | DecisionNodeKind::CustomNode { .. }
        )
    }

    pub(in crate::compiled::graph) async fn hosted(
        step: &Step,
        inputs: &[Variable],
        nodes: &[Option<Variable>],
        extensions: &NodeHandlerExtensions,
    ) -> Vec<Result<Variable, NodeError>> {
        let rows = || {
            inputs
                .iter()
                .enumerate()
                .map(|(i, value)| (value.clone(), nodes.get(i).cloned().flatten()))
                .collect()
        };
        match &step.node.kind {
            DecisionNodeKind::DecisionNode { content } => {
                Self::nested(step, content, inputs, nodes, extensions).await
            }
            DecisionNodeKind::FunctionNode {
                content: FunctionNodeContent::Version2(content),
            } => {
                let config = NodeContextConfig {
                    trace: false,
                    ..Default::default()
                };
                FunctionV2NodeHandler::batch(&step.node.id, content, extensions, &config, rows())
                    .await
            }
            DecisionNodeKind::FunctionNode {
                content: FunctionNodeContent::Version1(source),
            } => {
                FunctionV1NodeHandler::batch(
                    &step.node.id,
                    &step.node.name,
                    source,
                    extensions,
                    rows(),
                )
                .await
            }
            DecisionNodeKind::CustomNode { content } => {
                Self::custom(step, content, inputs.to_vec(), nodes.to_vec(), extensions).await
            }
            _ => inputs
                .iter()
                .map(|_| {
                    Err(NodeError::new(
                        step.node.id.clone(),
                        format!("V2 plan cannot run node: {}", step.label()),
                    ))
                })
                .collect(),
        }
    }

    pub(in crate::compiled::graph) async fn bounded(
        &self,
        step: &Step,
        inputs: &[Variable],
        nodes: &[Option<Variable>],
        content: &Arc<Content>,
        extensions: &NodeHandlerExtensions,
    ) -> (Vec<Variable>, Vec<(usize, String)>) {
        let validator = Self::validator(step, content, extensions);
        let mut values = Vec::with_capacity(inputs.len());
        let mut failures = Vec::new();
        for (i, value) in inputs.iter().enumerate() {
            let nodes = nodes.get(i).cloned().flatten();
            if let Some((validator, schema)) = &validator {
                if validator.is_valid(VariableNode::new(value, &Guards::default())) {
                    values.push(match step.kind {
                        Kind::Input => DeclaredDates::prepare(
                            value,
                            Some(schema),
                            extensions.context.timezone(),
                        )
                        .unwrap_or_else(|| value.clone()),
                        _ => value.clone(),
                    });
                    continue;
                }
            }
            match self
                .boundary(step, value.clone(), nodes, content, extensions)
                .await
            {
                Ok(v) => values.push(v),
                Err(e) => {
                    failures.push((i, e));
                    values.push(Variable::Null);
                }
            }
        }
        (values, failures)
    }
}
