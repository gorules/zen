use crate::compiled::bound::Bound;
use crate::compiled::content::Content;
use crate::compiled::exact::graph::{NodeRecorder, Row};
use crate::compiled::graph::data::{Col, Data, Layer};
use crate::compiled::graph::{call, schema, Body, CompiledGraph, Step};
use crate::compiled::host::custom::CustomNodeHandler;
use crate::compiled::host::function::v2::FunctionV2NodeHandler;
use crate::compiled::host::function::FunctionNodeHandler;
use crate::compiled::host::graph::graph::DecisionGraph;
use crate::compiled::host::input::InputNodeHandler;
use crate::compiled::host::output::OutputNodeHandler;
use crate::compiled::host::validator_cache::Validators;
use crate::compiled::host::variable_json::{Guards, VariableJson, VariableNode};
use crate::compiled::host::{NodeContextBase, NodeContextConfig, NodeHandlerExtensions};
use crate::compiled::host::{NodeError, NodeResponse, NodeResult};
use crate::compiled::leaf;
use crate::compiled::leaf::Mask;
use crate::compiled::leaf::{Array, Leaf};
use crate::compiled::table::TableOut;
use crate::compiled::trace::collect::Fact;
use crate::loader::DynamicLoader;
use crate::model::DecisionNodeKind;
use jsonschema::Validator;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::{LaneRunner, Programs};
use zen_expression::Variable;
use zen_types::decision::{
    DecisionNode, FunctionNodeContent, InputNodeContent, OutputNodeContent, TransformAttributes,
};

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
        let verdicts = (data.len() > 1)
            .then(|| {
                schema::ObjectSchema::cached(&schema).and_then(|columns| columns.verdicts(data))
            })
            .flatten();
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

    pub(in crate::compiled::graph) fn placed<'a>(
        runner: &mut LaneRunner,
        body: &Body,
        path: &Arc<str>,
        pass_through: bool,
        input: &Data<'a>,
        bound: &Bound,
    ) -> (Data<'a>, Vec<(usize, String)>) {
        let count = input.rows.len();
        let mut failures = Vec::new();
        let values: Vec<Variable> = match body {
            Body::Expression {
                program,
                entries,
                keys,
                ..
            } => {
                let mut values = vec![Variable::Null; count];
                bound.many(runner, program, None, |row, result| match result {
                    Ok(outputs) => {
                        let object = Variable::empty_object();
                        for (key, value) in keys.iter().zip(outputs) {
                            object.dot_insert_owned(key, value);
                        }
                        values[row] = object;
                    }
                    Err((stage, _)) => failures.push((
                        row,
                        crate::compiled::exact::Failure::expression(
                            entries
                                .get(stage)
                                .map(|(_, v)| v.as_ref())
                                .unwrap_or_default(),
                        ),
                    )),
                });
                values
            }
            Body::Table(table) => table
                .evaluate(runner, bound)
                .into_iter()
                .map(|out| table.value(out))
                .collect(),
        };
        let values: Rc<[Variable]> = values.into();
        if let Body::Expression { keys, .. } = body {
            if let Some(probe) = &bound.probe {
                probe.record_objects(keys, &values);
            }
        }
        let layer = Layer::new(Arc::from([path.clone()]), vec![Leaf::Any(values)], None);
        let data = match pass_through {
            true => input.layered(layer),
            false => Data::record(&input.rows, layer, None),
        };
        (data, failures)
    }

    pub(in crate::compiled::graph) fn layered<'a>(
        runner: &mut LaneRunner,
        body: &Body,
        pass_through: bool,
        input: &Data<'a>,
        bound: &Bound,
        prefix: Option<&Arc<str>>,
        direct: bool,
    ) -> (Data<'a>, Vec<(usize, String)>) {
        let rows = input.rows.clone();
        let count = rows.len();
        let mut failures = Vec::new();
        match body {
            Body::Expression {
                program,
                entries,
                keys,
                ..
            } => {
                let mut outs = Vec::new();
                bound.export(runner, program, None, &mut outs, |row, stage, _| {
                    failures.push((
                        row,
                        crate::compiled::exact::Failure::expression(
                            entries
                                .get(stage)
                                .map(|(_, v)| v.as_ref())
                                .unwrap_or_default(),
                        ),
                    ))
                });
                let keys = match prefix {
                    None => keys.clone(),
                    Some(prefix) => keys
                        .iter()
                        .map(|key| Arc::from(format!("{prefix}.{key}")))
                        .collect(),
                };
                for (out, (_, source)) in outs.iter_mut().zip(entries.iter()) {
                    if source.contains('$') {
                        out.detach();
                    }
                }
                let leaves: Vec<Leaf> = outs
                    .iter_mut()
                    .map(|out| Leaf::typed(Array::from_output(out)))
                    .collect();
                if let Body::Expression { keys, .. } = body {
                    if let Some(probe) = &bound.probe {
                        probe.record_results(keys, &leaves);
                    }
                }
                let kept: Vec<bool> = entries
                    .iter()
                    .map(|(key, source)| !(pass_through && direct && source.trim() == key.as_ref()))
                    .collect();
                let (keys, leaves) = match kept.iter().all(|keep| *keep) {
                    true => (keys, leaves),
                    false => {
                        let mut keep = kept.iter();
                        let keys: Arc<[Arc<str>]> = keys
                            .iter()
                            .filter(|_| keep.next().copied().unwrap_or(true))
                            .cloned()
                            .collect();
                        let mut keep = kept.iter();
                        let leaves = leaves
                            .into_iter()
                            .filter(|_| keep.next().copied().unwrap_or(true))
                            .collect();
                        (keys, leaves)
                    }
                };
                let layer = Layer::new(keys, leaves, None);
                let data = match pass_through {
                    true => input.layered(layer),
                    false => Data::record(&rows, layer, None),
                };
                (data, failures)
            }
            Body::Table(table) if table.first_hit() => {
                let (columns, present, unmatched) = table.columns(table.first(runner, bound));
                let layer = Layer::new(table.paths().clone(), columns, Some(present));
                let data = match pass_through {
                    true => input.layered(layer),
                    false => Data::record(&rows, layer, Some(unmatched.into())),
                };
                (data, failures)
            }
            Body::Table(table) if table.collects() => {
                let collected = table.first_collect(runner, bound);
                let layer = Layer::new(collected.paths, collected.columns, Some(collected.present));
                let data = match pass_through {
                    true => input.layered(layer),
                    false => Data::record(&rows, layer, Some(collected.unmatched.into())),
                };
                (data, failures)
            }
            Body::Table(table) => {
                let outs = table.evaluate(runner, bound);
                let first = outs
                    .iter()
                    .all(|o| matches!(o, TableOut::Leaves(..) | TableOut::Value(Variable::Null)));
                match (pass_through, first) {
                    (true, true) => {
                        let paths = table.paths();
                        let mut columns: Vec<Vec<Variable>> = (0..paths.len())
                            .map(|_| vec![Variable::Null; count])
                            .collect();
                        let mut present: Vec<Vec<bool>> =
                            (0..paths.len()).map(|_| vec![false; count]).collect();
                        for (row, out) in outs.into_iter().enumerate() {
                            if let TableOut::Leaves(slots, values) = out {
                                for (&slot, value) in slots.iter().zip(values) {
                                    columns[slot][row] = value;
                                    present[slot][row] = true;
                                }
                            }
                        }
                        let layer = Layer::new(
                            paths.clone(),
                            columns
                                .into_iter()
                                .map(|c| Leaf::Any(Col::from(c)))
                                .collect(),
                            Some(
                                present
                                    .into_iter()
                                    .map(|p| Mask::Bits(leaf::Bits::of(count, |row| p[row]).into()))
                                    .collect(),
                            ),
                        );
                        (input.layered(layer), failures)
                    }
                    (true, false) => {
                        let materialized = input.materialized();
                        let values: Col = outs
                            .into_iter()
                            .enumerate()
                            .map(|(row, out)| match table.value(out) {
                                output @ Variable::Object(_) => {
                                    materialized[row].clone().merge_clone(&output)
                                }
                                output @ Variable::Array(_) => output,
                                _ => materialized[row].clone(),
                            })
                            .collect();
                        (Data::plain(rows, values), failures)
                    }
                    (false, _) => (
                        Data::plain(rows, outs.into_iter().map(|o| table.value(o)).collect()),
                        failures,
                    ),
                }
            }
        }
    }

    pub(in crate::compiled::graph) async fn hosted_traced(
        step: &Step,
        inputs: &[Variable],
        nodes: &[Option<Variable>],
        extensions: &NodeHandlerExtensions,
        batched: bool,
        transforms: bool,
    ) -> (Vec<Result<Variable, NodeError>>, Vec<Fact>) {
        let (fresh, shared) = match &step.node.kind {
            DecisionNodeKind::FunctionNode {
                content: FunctionNodeContent::Version2(content),
            } => {
                let single = extensions.depth > 0 && inputs.len() == 1;
                let fresh = !single
                    && !FunctionV2NodeHandler::shared_rows(content, extensions, inputs.len());
                (fresh, !single)
            }
            DecisionNodeKind::DecisionNode { .. } => (batched, false),
            _ => (false, false),
        };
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
                    shared,
                    ..Default::default()
                },
            };
            let recorder = NodeRecorder::default();
            let result = Box::pin(Self::dispatch_with(
                step,
                base,
                Some(step.programs()),
                Some(&recorder),
                transforms,
            ))
            .await;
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

    pub(in crate::compiled::graph) async fn host(
        step: &Step,
        input: Variable,
        nodes: Option<Variable>,
        extensions: &NodeHandlerExtensions,
        batched: bool,
    ) -> Result<Variable, NodeError> {
        let node = &step.node;
        let extensions = match &node.kind {
            DecisionNodeKind::DecisionNode { .. } if batched => extensions.isolated(),
            _ => extensions.clone(),
        };
        let base = NodeContextBase {
            id: node.id.clone(),
            name: node.name.clone(),
            input,
            nodes,
            extensions,
            trace: None,
            config: NodeContextConfig {
                trace: false,
                ..Default::default()
            },
        };
        match &node.kind {
            DecisionNodeKind::FunctionNode { .. }
            | DecisionNodeKind::DecisionNode { .. }
            | DecisionNodeKind::CustomNode { .. }
            | DecisionNodeKind::ExpressionNode { .. }
            | DecisionNodeKind::DecisionTableNode { .. } => {
                Self::dispatch(step, base, Some(step.programs()), None)
                    .await
                    .map(|r| r.output)
            }
            _ => Ok(base.input),
        }
    }

    pub(in crate::compiled::graph) async fn dispatch(
        step: &Step,
        base: NodeContextBase,
        programs: Option<&Arc<Programs>>,
        recorder: Option<&NodeRecorder>,
    ) -> NodeResult {
        Self::dispatch_with(step, base, programs, recorder, true).await
    }

    async fn dispatch_with(
        step: &Step,
        base: NodeContextBase,
        programs: Option<&Arc<Programs>>,
        recorder: Option<&NodeRecorder>,
        transforms: bool,
    ) -> NodeResult {
        let node = &step.node;
        match &node.kind {
            DecisionNodeKind::FunctionNode { content } => {
                DecisionGraph::handle(base, content.clone(), FunctionNodeHandler).await
            }
            DecisionNodeKind::CustomNode { content } => {
                DecisionGraph::handle(base, content.clone(), CustomNodeHandler).await
            }
            DecisionNodeKind::DecisionNode { content } => {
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
                    recorder,
                    context: base.extensions.context.clone(),
                };
                let plain = TransformAttributes::default();
                let attributes = match transforms {
                    true => &content.transform_attributes,
                    false => &plain,
                };
                call.node(row, attributes).await
            }
            DecisionNodeKind::ExpressionNode { .. }
            | DecisionNodeKind::DecisionTableNode { .. } => {
                let index = base
                    .extensions
                    .dt_indexes
                    .as_ref()
                    .and_then(|indexes| indexes.get(&node.id));
                let row = Row {
                    id: &node.id,
                    input: base.input.clone(),
                    nodes: base.nodes.clone(),
                    programs,
                    recorder,
                    context: base.extensions.context.clone(),
                };
                row.node(node, index, transforms).await
            }
            _ => Ok(NodeResponse {
                output: base.input,
                trace_data: None,
            }),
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
