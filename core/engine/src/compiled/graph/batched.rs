use super::call::{Call, Load};
use super::{CompiledGraph, Step};
use crate::compiled::content::Content;
use crate::compiled::exact::graph::Row;
use crate::compiled::exact::Attributes;
use crate::compiled::host::custom::{CustomDecisionNode, CustomNodeRequest};
use crate::compiled::host::{NodeError, NodeHandlerExtensions};
use crate::loader::LoaderError;
use crate::EvaluationError;
use std::error::Error;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::Variable;
use zen_types::decision::{
    CustomNodeContent, DecisionNodeContent, DecisionNodeKind, TransformAttributes,
    TransformExecutionMode,
};

pub(crate) enum Failure {
    Loader(LoaderError),
    Kind(&'static str),
    Compiled(Arc<Content>),
}

impl Failure {
    fn copy(&self, key: &str) -> Option<Box<dyn Error>> {
        match self {
            Failure::Loader(LoaderError::NotFound(missing)) => {
                Some(LoaderError::NotFound(missing.clone()).into())
            }
            Failure::Loader(LoaderError::Internal { .. }) => None,
            Failure::Kind(kind) => Some(Call::kind(key, kind)),
            Failure::Compiled(graph) => Call::compiled(graph).err(),
        }
    }
}

impl CompiledGraph {
    pub(super) fn batchable(attributes: &TransformAttributes, count: usize) -> bool {
        match attributes.execution_mode {
            TransformExecutionMode::Loop => count >= 1,
            TransformExecutionMode::Single => count >= 2,
        }
    }

    pub(super) async fn resolve(
        content: &DecisionNodeContent,
        extensions: &NodeHandlerExtensions,
    ) -> Result<Arc<Content>, Failure> {
        Self::resolve_key(&content.key, extensions).await
    }

    pub(super) async fn resolve_key(
        key: &str,
        extensions: &NodeHandlerExtensions,
    ) -> Result<Arc<Content>, Failure> {
        let call = Call {
            node: "",
            key,
            extensions,
        };
        match call.load().await {
            Err(error) => Err(Failure::Loader(error)),
            Ok(Load::Kind(kind)) => Err(Failure::Kind(kind)),
            Ok(Load::Graph(graph)) => match Call::compiled(&graph) {
                Ok(_) => Ok(graph),
                Err(_) => Err(Failure::Compiled(graph)),
            },
        }
    }

    pub(super) async fn nested_results(
        step: &Step,
        content: &DecisionNodeContent,
        graph: &Arc<Content>,
        inputs: &[Variable],
        nodes: &[Option<Variable>],
        extensions: &NodeHandlerExtensions,
    ) -> Vec<Result<Variable, NodeError>> {
        let fault = |source: Box<dyn Error>| NodeError::new(step.node.id.clone(), source);
        let compiled = match Call::compiled(graph) {
            Ok(compiled) => compiled,
            Err(_) => {
                return inputs
                    .iter()
                    .map(|_| {
                        Err(fault(
                            Call::compiled(graph).err().unwrap_or_else(Call::uncompiled),
                        ))
                    })
                    .collect()
            }
        };
        if extensions.depth.saturating_add(1) >= extensions.settings.max_depth {
            return inputs
                .iter()
                .map(|_| {
                    Err(fault(
                        EvaluationError::DepthLimitExceeded.to_string().into(),
                    ))
                })
                .collect();
        }
        let call = Call {
            node: &step.node.id,
            key: &content.key,
            extensions,
        };
        let content = compiled.schemas(graph, extensions.loader()).await;
        let extensions = NodeHandlerExtensions {
            function_runtime: Default::default(),
            ..call.sub_extensions(&content, &extensions.context)
        };
        let parents: Vec<Option<Variable>> = (0..inputs.len())
            .map(|row| nodes.get(row).cloned().flatten())
            .collect();
        Box::pin(compiled.nested_rows(&content, &extensions, inputs, &parents))
            .await
            .into_iter()
            .map(|result| result.map_err(|error| fault(error.to_string().into())))
            .collect()
    }

    fn scripts(&self, pending: &mut Vec<Arc<str>>) -> bool {
        self.steps
            .iter()
            .flatten()
            .any(|step| match &step.node.kind {
                DecisionNodeKind::FunctionNode { .. } | DecisionNodeKind::CustomNode { .. } => true,
                DecisionNodeKind::DecisionNode { content } => {
                    pending.push(content.key.clone());
                    false
                }
                _ => false,
            })
    }

    async fn scriptless(graph: &Arc<Content>, extensions: &NodeHandlerExtensions) -> bool {
        let mut pending: Vec<Arc<str>> = Vec::new();
        let mut seen: Vec<Arc<str>> = Vec::new();
        let mut current = graph.clone();
        loop {
            match Call::compiled(&current) {
                Ok(compiled) if !compiled.scripts(&mut pending) => {}
                _ => return false,
            }
            let next = loop {
                match pending.pop() {
                    None => return true,
                    Some(key) if seen.contains(&key) => continue,
                    Some(key) => break key,
                }
            };
            seen.push(next.clone());
            match Self::resolve_key(&next, extensions).await {
                Ok(child) => current = child,
                Err(_) => return false,
            }
        }
    }

    pub(super) async fn nested(
        step: &Step,
        content: &DecisionNodeContent,
        inputs: &[Variable],
        nodes: &[Option<Variable>],
        extensions: &NodeHandlerExtensions,
    ) -> Option<Vec<Result<Variable, NodeError>>> {
        let attributes = &content.transform_attributes;
        if !Self::batchable(attributes, inputs.len()) {
            return None;
        }
        let looped = matches!(attributes.execution_mode, TransformExecutionMode::Loop);
        let mut resolved = None;
        if looped {
            let graph = Self::resolve(content, extensions).await;
            if let Ok(graph) = &graph {
                if !Self::scriptless(graph, extensions).await {
                    return None;
                }
            }
            resolved = Some(graph);
        }
        let mut results: Vec<Result<Variable, NodeError>> = Vec::with_capacity(inputs.len());
        let mut calls: Vec<Variable> = Vec::with_capacity(inputs.len());
        let mut parents: Vec<Option<Variable>> = Vec::with_capacity(inputs.len());
        let mut owners: Vec<(usize, usize)> = Vec::with_capacity(inputs.len());
        let mut spans: Vec<(usize, usize, usize)> = Vec::with_capacity(inputs.len());
        for (row, input) in inputs.iter().enumerate() {
            let parent = nodes.get(row).cloned().flatten();
            let source = match &attributes.input_field {
                None => input.clone(),
                Some(_) => {
                    let caller = Row {
                        id: &step.node.id,
                        input: input.clone(),
                        nodes: parent.clone(),
                        programs: Some(step.programs()),
                        recorder: None,
                        context: extensions.context.at(row),
                    };
                    match caller.source(attributes) {
                        Ok(source) => source,
                        Err(error) => {
                            results.push(Err(error));
                            continue;
                        }
                    }
                }
            };
            let start = calls.len();
            match (looped, source.as_array()) {
                (false, _) => {
                    calls.push(source);
                    parents.push(parent);
                    owners.push((row, 0));
                }
                (true, Some(array)) => {
                    for (index, item) in array.borrow().iter().enumerate() {
                        calls.push(item.clone());
                        parents.push(parent.clone());
                        owners.push((row, index));
                    }
                }
                (true, None) => {
                    results.push(Err(NodeError::new(
                        step.node.id.clone(),
                        "Expected an array".to_string(),
                    )));
                    continue;
                }
            }
            spans.push((row, start, calls.len()));
            results.push(Ok(Variable::Null));
        }
        let graph = match (calls.is_empty(), resolved) {
            (true, _) => None,
            (false, Some(graph)) => Some(graph),
            (false, None) => Some(Self::resolve(content, extensions).await),
        };
        let outputs = match graph {
            None => Vec::new(),
            Some(Ok(graph)) => {
                let context = match looped {
                    true => extensions.context.items(&owners),
                    false => {
                        let rows: Vec<usize> = owners.iter().map(|(row, _)| *row).collect();
                        extensions.context.rows(&rows)
                    }
                };
                let scoped = extensions.scoped(context);
                Box::pin(Self::nested_results(
                    step, content, &graph, &calls, &parents, &scoped,
                ))
                .await
            }
            Some(Err(failure)) => calls
                .iter()
                .map(|_| {
                    failure
                        .copy(&content.key)
                        .map(|source| Err(NodeError::new(step.node.id.clone(), source)))
                })
                .collect::<Option<Vec<_>>>()?,
        };
        let mut outputs = outputs.into_iter();
        for (row, start, end) in spans {
            let produced: Vec<Result<Variable, NodeError>> =
                outputs.by_ref().take(end - start).collect();
            let value = match looped {
                false => produced.into_iter().next().unwrap_or(Ok(Variable::Null)),
                true => produced
                    .into_iter()
                    .zip(&calls[start..end])
                    .map(|(result, item)| {
                        result.map(|output| Attributes::item(attributes.pass_through, item, output))
                    })
                    .collect::<Result<Vec<Variable>, NodeError>>()
                    .map(Variable::from_array),
            };
            results[row] = value.map(|value| {
                Attributes::finish(
                    attributes.output_path.as_deref(),
                    attributes.pass_through,
                    &inputs[row],
                    value,
                )
            });
        }
        Some(results)
    }

    pub(super) async fn custom(
        step: &Step,
        content: &CustomNodeContent,
        inputs: Vec<Variable>,
        nodes: Vec<Option<Variable>>,
        extensions: &NodeHandlerExtensions,
    ) -> Vec<Result<Variable, NodeError>> {
        let adapter = extensions.custom_node();
        let node = CustomDecisionNode {
            id: step.node.id.clone(),
            name: step.node.name.clone(),
            kind: content.kind.clone(),
            config: content.config.clone(),
        };
        let mut nodes = nodes.into_iter();
        let mut results = Vec::with_capacity(inputs.len());
        let mut previous = None;
        for input in inputs {
            let input = Self::with_nodes(input, nodes.next().flatten());
            let request = CustomNodeRequest {
                input: input.clone(),
                node: node.clone(),
            };
            results.push(
                adapter
                    .handle(request)
                    .await
                    .map(|response| response.output),
            );
            previous = Some(input);
        }
        drop(previous);
        results
    }

    fn with_nodes(input: Variable, nodes: Option<Variable>) -> Variable {
        let (Some(nodes), Variable::Object(object)) = (nodes, &input) else {
            return input;
        };
        if Rc::strong_count(object) == 1 && Rc::weak_count(object) == 0 {
            object.borrow_mut().insert(Variable::nodes_key(), nodes);
            return input;
        }
        let mut map = object.borrow().clone();
        map.insert(Variable::nodes_key(), nodes);
        Variable::from_object(map)
    }
}
