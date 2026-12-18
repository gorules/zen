use super::call::Row;
use super::call::{Call, Load};
use super::plan::subgraphs::Subgraphs;
use super::{CompiledGraph, Step};
use crate::compiled::content::Content;
use crate::compiled::core::list::Spans;
use crate::compiled::exact::Attributes;
use crate::compiled::host::custom::{CustomDecisionNode, CustomNodeRequest};
use crate::compiled::host::{NodeError, NodeHandlerExtensions, NodeResult};
use crate::compiled::trace::collect::Fact;
use crate::loader::LoaderError;
use crate::EvaluationError;
use std::error::Error;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::Variable;
use zen_types::decision::{CustomNodeContent, DecisionNodeContent, TransformExecutionMode};

// A native plan owns the output merge. It may also have selected the
// argument already. Keep selection and commit ownership explicit so that
// a row adapter can never run either transformation twice.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CallBoundary {
    Node,
    SelectArgument,
    SelectedItems,
}

pub(crate) enum Failure {
    Loader(LoaderError),
    Kind(&'static str),
    Compiled(Arc<Content>),
}

impl Failure {
    fn copy(&self, key: &str) -> Box<dyn Error> {
        match self {
            Failure::Loader(LoaderError::NotFound(missing)) => {
                LoaderError::NotFound(missing.clone()).into()
            }
            Failure::Loader(LoaderError::Internal { key, source }) => LoaderError::Internal {
                key: key.clone(),
                source: anyhow::anyhow!(source.to_string()),
            }
            .into(),
            Failure::Kind(kind) => Call::kind(key, kind),
            Failure::Compiled(graph) => {
                Call::compiled(graph).err().unwrap_or_else(Call::uncompiled)
            }
        }
    }
}

impl CompiledGraph {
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
        links: Option<&Arc<Subgraphs>>,
        inputs: &[Variable],
        nodes: &[Option<Variable>],
        extensions: &NodeHandlerExtensions,
        walked: Option<&mut Vec<Fact>>,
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
        Box::pin(compiled.nested_rows(&content, &extensions, inputs, nodes, walked, links))
            .await
            .into_iter()
            .map(|result| result.map_err(|error| fault(error.to_string().into())))
            .collect()
    }

    pub(super) async fn nested(
        step: &Step,
        content: &DecisionNodeContent,
        inputs: &[Variable],
        nodes: &[Option<Variable>],
        extensions: &NodeHandlerExtensions,
        walked: Option<&mut Vec<Fact>>,
        boundary: CallBoundary,
        linked: Result<&Arc<Content>, &Arc<Failure>>,
        links: Option<&Arc<Subgraphs>>,
    ) -> Vec<Result<Variable, NodeError>> {
        let attributes = &content.transform_attributes;
        let looped = matches!(attributes.execution_mode, TransformExecutionMode::Loop);
        let mut results: Vec<Result<Variable, NodeError>> = Vec::with_capacity(inputs.len());
        let mut calls: Vec<Variable> = Vec::with_capacity(inputs.len());
        let mut parents: Vec<Option<Variable>> = Vec::with_capacity(inputs.len());
        let mut spans = Spans::new(inputs.len());
        for (row, input) in inputs.iter().enumerate() {
            let parent = nodes.get(row).cloned().flatten();
            let source = match attributes
                .input_field
                .as_ref()
                .filter(|_| boundary != CallBoundary::SelectedItems)
            {
                None => input.clone(),
                Some(_) => {
                    let caller = Row {
                        id: &step.node.id,
                        input: input.clone(),
                        nodes: parent.clone(),
                        programs: Some(step.programs()),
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
            match (looped, source.as_array()) {
                (false, _) => {
                    calls.push(source);
                    parents.push(parent);
                }
                (true, Some(array)) => {
                    for item in array.borrow().iter() {
                        calls.push(item.clone());
                        parents.push(parent.clone());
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
            spans.finish_row(row, calls.len());
            results.push(Ok(Variable::Null));
        }
        // Dynamic arguments and row-owned receivers change the call
        // convention, not the target. Use the same linked definition
        // chosen when binding the enclosing program.
        let graph = (!calls.is_empty()).then(|| {
            if linked.is_ok() {
                crate::compiled::census::Census::movement("linked row call", calls.len(), 0);
            }
            linked.cloned()
        });
        let mut child_facts = walked.as_ref().map(|_| Vec::with_capacity(calls.len()));
        let outputs = match graph {
            None => Vec::new(),
            Some(Ok(graph)) => {
                let context = match looped {
                    true => extensions.context.items(&spans.items()),
                    false => {
                        let rows: Vec<usize> =
                            spans.ranges().iter().map(|(row, _, _)| *row).collect();
                        extensions.context.rows(&rows)
                    }
                };
                let writes = looped
                    && Call::compiled(&graph).is_ok_and(|child| {
                        child.plan().shared_writes
                            || super::plan::subgraphs::Subgraphs::wanted(child)
                    });
                let mut outputs = Vec::new();
                for batch in spans.batches(&calls, writes) {
                    let local = if batch.start == 0 {
                        context.clone()
                    } else {
                        context.rows(&batch.clone().collect::<Vec<_>>())
                    };
                    let scoped = extensions.scoped(local);
                    let values = Box::pin(Self::nested_results(
                        step,
                        content,
                        &graph,
                        links,
                        &calls[batch.clone()],
                        &parents[batch],
                        &scoped,
                        child_facts.as_mut(),
                    ))
                    .await;
                    if outputs.is_empty() {
                        outputs = values;
                    } else {
                        outputs.extend(values);
                    }
                }
                outputs
            }
            Some(Err(failure)) => calls
                .iter()
                .map(|_| {
                    Err(NodeError::new(
                        step.node.id.clone(),
                        failure.copy(&content.key),
                    ))
                })
                .collect(),
        };
        // A failed selector owns no span. An empty list owns an empty
        // span. Use precisely the offsets that will assemble the outputs.
        if let (Some(walked), Some(facts)) = (walked, child_facts) {
            walked.resize(inputs.len(), Fact::None);
            for &(row, start, end) in spans.ranges() {
                let Some(slice) = facts.get(start..end) else {
                    continue;
                };
                // A failed loop reports the first failing call as the
                // cause. Later siblings may have run in the same kernel,
                // but their recordings do not belong to the failed result.
                walked[row] = match outputs[start..end].iter().position(Result::is_err) {
                    Some(failed) => slice[failed].clone(),
                    None if looped => Fact::Items(Rc::from(slice)),
                    None => slice.first().cloned().unwrap_or_default(),
                };
            }
        }
        let mut outputs = outputs.into_iter();
        for &(row, start, end) in spans.ranges() {
            // Drain the entire range on failure so a sibling never receives
            // an unconsumed result belonging to the failed parent.
            let mut produced = outputs.by_ref().take(end - start);
            let value = match looped {
                false => produced.next().unwrap_or(Ok(Variable::Null)),
                true => produced
                    .by_ref()
                    .zip(&calls[start..end])
                    .map(|(result, item)| {
                        result.map(|output| Attributes::item(attributes.pass_through, item, output))
                    })
                    .collect::<Result<Vec<Variable>, NodeError>>()
                    .map(Variable::from_array),
            };
            produced.for_each(drop);
            results[row] = value.map(|value| {
                if boundary != CallBoundary::Node {
                    return value;
                }
                Attributes::finish(
                    attributes.output_path.as_deref(),
                    attributes.pass_through,
                    &inputs[row],
                    value,
                )
            });
        }
        results
    }

    pub(super) async fn custom(
        step: &Step,
        content: &CustomNodeContent,
        inputs: Vec<Variable>,
        nodes: Vec<Option<Variable>>,
        extensions: &NodeHandlerExtensions,
    ) -> Vec<NodeResult> {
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
            results.push(adapter.handle(request).await);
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
