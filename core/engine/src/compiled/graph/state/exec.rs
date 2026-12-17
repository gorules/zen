use crate::compiled::content::Content;
use crate::compiled::graph::{CompiledGraph, External, Kind, Step};
use crate::compiled::host::function::v1::FunctionV1NodeHandler;
use crate::compiled::host::function::v2::FunctionV2NodeHandler;
use crate::compiled::host::input::dates::DeclaredDates;
use crate::compiled::host::variable_json::{Guards, VariableNode};
use crate::compiled::host::{NodeContextConfig, NodeError, NodeHandlerExtensions, NodeResult};
use crate::compiled::trace::{collect::Fact, record};
use std::sync::Arc;
use zen_expression::Variable;
use zen_types::decision::FunctionNodeContent;

impl CompiledGraph {
    pub(in crate::compiled::graph) async fn hosted(
        step: &Step,
        external: &External,
        inputs: &[Variable],
        nodes: &[Option<Variable>],
        extensions: &NodeHandlerExtensions,
        mut walked: Option<&mut Vec<Fact>>,
    ) -> Vec<Result<Variable, NodeError>> {
        let responses = match external {
            External::Decision(content) => {
                return Self::nested(step, content, inputs, nodes, extensions, walked, false).await;
            }
            External::Function(content) => {
                let config = NodeContextConfig {
                    trace: walked.is_some(),
                    ..Default::default()
                };
                Self::functions(step, content, inputs, nodes, extensions, &config).await
            }
            External::Custom(content) => {
                Self::custom(step, content, inputs.to_vec(), nodes.to_vec(), extensions).await
            }
        };
        responses
            .into_iter()
            .map(|response| {
                if let Some(facts) = walked.as_mut() {
                    facts.push(record::host(&response));
                }
                response.map(|node| node.output)
            })
            .collect()
    }

    pub(in crate::compiled::graph) async fn functions(
        step: &Step,
        content: &FunctionNodeContent,
        inputs: &[Variable],
        nodes: &[Option<Variable>],
        extensions: &NodeHandlerExtensions,
        config: &NodeContextConfig,
    ) -> Vec<NodeResult> {
        let rows = inputs
            .iter()
            .enumerate()
            .map(|(i, value)| (value.clone(), nodes.get(i).cloned().flatten()))
            .collect();
        match content {
            FunctionNodeContent::Version2(content) => {
                FunctionV2NodeHandler::batch(&step.node.id, content, extensions, config, rows).await
            }
            FunctionNodeContent::Version1(source) => {
                FunctionV1NodeHandler::batch(
                    &step.node.id,
                    &step.node.name,
                    source,
                    extensions,
                    config,
                    rows,
                )
                .await
            }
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
