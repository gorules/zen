use crate::compiled::content::Content;
use crate::compiled::graph::call::Row;
use crate::compiled::graph::data::Data;
use crate::compiled::graph::{call, schema, CompiledGraph, External, Step};
use crate::compiled::host::custom::CustomNodeHandler;
use crate::compiled::host::graph::graph::DecisionGraph;
use crate::compiled::host::input::InputNodeHandler;
use crate::compiled::host::output::OutputNodeHandler;
use crate::compiled::host::validator_cache::Validators;
use crate::compiled::host::variable_json::{Guards, VariableJson, VariableNode};
use crate::compiled::host::{NodeContextBase, NodeContextConfig, NodeHandlerExtensions};
use crate::compiled::host::{NodeError, NodeResult};
use crate::compiled::trace::collect::Fact;
use crate::compiled::trace::record::NodeRecorder;
use crate::loader::DynamicLoader;
use crate::model::DecisionNodeKind;
use jsonschema::Validator;
use std::cell::RefCell;
use std::sync::Arc;
use zen_expression::Variable;
use zen_types::decision::{DecisionNode, InputNodeContent, OutputNodeContent, TransformAttributes};

impl CompiledGraph {
    pub(in crate::compiled::graph) async fn validate_input(
        &self,
        step: &Step,
        data: &Data<'_>,
        nodes: &[Option<Variable>],
        content: &Arc<Content>,
        extensions: &NodeHandlerExtensions,
    ) -> Vec<(usize, String)> {
        if let Some(message) = Self::failure(content, &step.node) {
            return (0..data.len()).map(|i| (i, message.to_string())).collect();
        }
        let mut failures = Vec::new();
        let Some((validator, schema)) = Self::validator(step, content, extensions) else {
            if data.len() == 0 || !Self::schematic(step, content) {
                return failures;
            }
            let nodes = nodes.first().cloned().flatten();
            let Err(message) = self
                .boundary(step, data.materialize_row(0), nodes, content, extensions)
                .await
            else {
                return failures;
            };
            return (0..data.len()).map(|i| (i, message.clone())).collect();
        };
        let verdicts =
            schema::ObjectSchema::cached(&schema).and_then(|columns| columns.verdicts(data));
        let doubtful: Vec<(usize, Option<Variable>, Option<u64>)> = match &verdicts {
            Some(verdicts) => (0..data.len())
                .filter(|&i| !verdicts.sure[i])
                .map(|i| match verdicts.missing.get(i).copied().flatten() {
                    Some(key) => (i, None, Some(key)),
                    None => (i, Some(data.materialize_row(i)), None),
                })
                .collect(),
            None => data
                .materialized()
                .iter()
                .cloned()
                .enumerate()
                .map(|(i, value)| (i, Some(value), None))
                .collect(),
        };
        let mut memo: Vec<(u64, Option<String>)> = Vec::new();
        for (i, value, key) in doubtful {
            if let Some((_, known)) = key.and_then(|key| memo.iter().find(|(k, _)| *k == key)) {
                if let Some(e) = known {
                    failures.push((i, e.clone()));
                }
                continue;
            }
            let value = match value {
                Some(value)
                    if validator.is_valid(VariableNode::new(&value, &Guards::default())) =>
                {
                    continue
                }
                Some(value) => value,
                None => data.materialize_row(i),
            };
            let nodes = nodes.get(i).cloned().flatten();
            let failure = self
                .boundary(step, value, nodes, content, extensions)
                .await
                .err();
            if let Some(key) = key.filter(|_| memo.len() < 64) {
                memo.push((key, failure.clone()));
            }
            if let Some(e) = failure {
                failures.push((i, e));
            }
        }
        failures
    }

    pub(in crate::compiled::graph) async fn hosted_traced(
        step: &Step,
        external: &External,
        inputs: &[Variable],
        nodes: &[Option<Variable>],
        extensions: &NodeHandlerExtensions,
        transforms: bool,
    ) -> (Vec<Result<Variable, NodeError>>, Vec<Fact>) {
        if let External::Function(content) = external {
            let config = NodeContextConfig {
                trace: true,
                ..Default::default()
            };
            return Self::functions(step, content, inputs, nodes, extensions, &config)
                .await
                .into_iter()
                .map(|result| match result {
                    Ok(response) => {
                        let fact = NodeRecorder::default().finish(response.trace_data.as_ref());
                        (Ok(response.output), fact)
                    }
                    Err(error) => {
                        let fact = NodeRecorder::default().finish(error.trace.as_ref());
                        (Err(error), fact)
                    }
                })
                .unzip();
        }
        let fresh = matches!(external, External::Decision(_));
        let mut results = Vec::with_capacity(inputs.len());
        let mut facts = Vec::with_capacity(inputs.len());
        for (i, value) in inputs.iter().enumerate() {
            let node = &step.node;
            let base = NodeContextBase {
                id: node.id.clone(),
                name: node.name.clone(),
                input: value.clone(),
                nodes: nodes.get(i).cloned().flatten(),
                extensions: match fresh {
                    true => extensions.row(i),
                    false => extensions.scoped(extensions.context.at(i)),
                },
                trace: Some(RefCell::new(Variable::Null)),
                config: NodeContextConfig {
                    trace: true,
                    ..Default::default()
                },
            };
            let recorder = NodeRecorder::default();
            let result =
                Box::pin(Self::dispatch(step, external, base, &recorder, transforms)).await;
            let (result, fact) = match result {
                Ok(response) => {
                    let fact = recorder.finish(response.trace_data.as_ref());
                    (Ok(response.output), fact)
                }
                Err(error) => {
                    let fact = recorder.finish(error.trace.as_ref());
                    (Err(error), fact)
                }
            };
            results.push(result);
            facts.push(fact);
        }
        (results, facts)
    }

    async fn dispatch(
        step: &Step,
        external: &External,
        base: NodeContextBase,
        recorder: &NodeRecorder,
        transforms: bool,
    ) -> NodeResult {
        let node = &step.node;
        match external {
            External::Function(_) => unreachable!("function nodes run in batches"),
            External::Custom(content) => {
                DecisionGraph::handle(base, content.clone(), CustomNodeHandler).await
            }
            External::Decision(content) => {
                let call = call::Call {
                    node: &node.id,
                    key: &content.key,
                    extensions: &base.extensions,
                };
                let row = Row {
                    id: &node.id,
                    input: base.input.clone(),
                    nodes: base.nodes.clone(),
                    programs: Some(step.programs()),
                    recorder: Some(recorder),
                    context: base.extensions.context.clone(),
                };
                let plain = TransformAttributes::default();
                let attributes = match transforms {
                    true => &content.transform_attributes,
                    false => &plain,
                };
                call.node(row, attributes).await
            }
        }
    }

    pub(in crate::compiled::graph) fn validator(
        step: &Step,
        content: &Content,
        extensions: &NodeHandlerExtensions,
    ) -> Option<(Arc<Validator<VariableJson>>, Arc<serde_json::Value>)> {
        let node = &step.node;
        if Self::failure(content, node).is_some() {
            return None;
        }
        let (schema, salt) = match content
            .resolved_schemas
            .as_ref()
            .and_then(|r| r.get(&node.id))
        {
            Some((schema, salt)) => (schema.clone(), *salt),
            None => match &node.kind {
                DecisionNodeKind::InputNode { content } => (content.schema.clone()?, 0),
                DecisionNodeKind::OutputNode { content } => (content.schema.clone()?, 0),
                _ => return None,
            },
        };
        let key = Validators::key(&node.id, &node.name, salt);
        let validator = extensions
            .validator_cache()
            .get_or_insert(key, &schema)
            .ok()?;
        Some((validator, schema))
    }

    fn failure<'c>(content: &'c Content, node: &DecisionNode) -> Option<&'c Arc<str>> {
        content.schema_failures.as_ref()?.get(&node.id)
    }

    pub(crate) async fn schemas(
        &self,
        content: &Arc<Content>,
        loader: &DynamicLoader,
    ) -> Arc<Content> {
        if !self.dictionaries || content.resolved_schemas.is_some() {
            return content.clone();
        }
        let mut owned = (**content).clone();
        let _ = Box::pin(owned.resolve_schemas(loader)).await;
        Arc::new(owned)
    }

    pub(in crate::compiled::graph) fn schematic(step: &Step, content: &Content) -> bool {
        step.schema || !Self::unresolved(content, &step.node)
    }

    pub(in crate::compiled::graph) fn unresolved(content: &Content, node: &DecisionNode) -> bool {
        content
            .resolved_schemas
            .as_ref()
            .is_none_or(|resolved| !resolved.contains_key(&node.id))
    }

    pub(in crate::compiled::graph) async fn boundary(
        &self,
        step: &Step,
        input: Variable,
        nodes: Option<Variable>,
        content: &Arc<Content>,
        extensions: &NodeHandlerExtensions,
    ) -> Result<Variable, String> {
        let node = &step.node;
        let base = NodeContextBase {
            id: node.id.clone(),
            name: node.name.clone(),
            input,
            nodes,
            extensions: extensions.clone(),
            trace: None,
            config: NodeContextConfig::default(),
        };
        self.edge(step, base, content)
            .await
            .map(|r| r.output)
            .map_err(|e| e.source.to_string())
    }

    pub(in crate::compiled::graph) async fn edge(
        &self,
        step: &Step,
        mut base: NodeContextBase,
        content: &Arc<Content>,
    ) -> NodeResult {
        let node = &step.node;
        if let Some(message) = Self::failure(content, node) {
            return base.error(message.to_string());
        }
        let resolved = content
            .resolved_schemas
            .as_ref()
            .and_then(|r| r.get(&node.id).cloned());
        if let Some((_, salt)) = &resolved {
            base.config.validation_salt = *salt;
        }
        match &node.kind {
            DecisionNodeKind::InputNode { content } => {
                let content = match resolved {
                    Some((schema, _)) => InputNodeContent {
                        schema: Some(schema),
                    },
                    None => content.clone(),
                };
                DecisionGraph::handle(base, content, InputNodeHandler).await
            }
            DecisionNodeKind::OutputNode { content } => {
                let content = match resolved {
                    Some((schema, _)) => OutputNodeContent {
                        schema: Some(schema),
                    },
                    None => content.clone(),
                };
                DecisionGraph::handle(base, content, OutputNodeHandler).await
            }
            _ => base.success(base.input.clone()),
        }
    }
}
