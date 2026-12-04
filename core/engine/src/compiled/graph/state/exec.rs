use crate::compiled::content::Content;
use crate::compiled::exact::graph::NodeRecorder;
use crate::compiled::graph::data::{Col, Data};
use crate::compiled::graph::state::Lane;
use crate::compiled::graph::{data, Body, CompiledGraph, Kind, NodeColumn, Step};
use crate::compiled::host::function::v1::{Batch, FunctionV1NodeHandler};
use crate::compiled::host::function::v2::FunctionV2NodeHandler;
use crate::compiled::host::input::dates::DeclaredDates;
use crate::compiled::host::variable_json::{Guards, VariableNode};
use crate::compiled::host::NodeError;
use crate::compiled::host::{NodeContextConfig, NodeHandlerExtensions};
use crate::model::DecisionNodeKind;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::LaneRunner;
use zen_expression::Variable;
use zen_types::decision::FunctionNodeContent;

impl CompiledGraph {
    pub(in crate::compiled::graph) async fn hosted(
        step: &Step,
        inputs: &[Variable],
        nodes: &[Option<Variable>],
        extensions: &NodeHandlerExtensions,
        batched: bool,
    ) -> Vec<Result<Variable, NodeError>> {
        if let DecisionNodeKind::DecisionNode { content } = &step.node.kind {
            if let Some(results) = Self::nested(step, content, inputs, nodes, extensions).await {
                return results;
            }
        }
        let single = extensions.depth > 0 && inputs.len() == 1;
        if let (
            DecisionNodeKind::FunctionNode {
                content: FunctionNodeContent::Version2(content),
            },
            false,
        ) = (&step.node.kind, single)
        {
            let config = NodeContextConfig {
                trace: false,
                ..Default::default()
            };
            let inputs = inputs
                .iter()
                .enumerate()
                .map(|(i, value)| (value.clone(), nodes.get(i).cloned().flatten()))
                .collect();
            return FunctionV2NodeHandler::batch(
                &step.node.id,
                content,
                extensions,
                &config,
                inputs,
            )
            .await;
        }
        if let DecisionNodeKind::FunctionNode {
            content: FunctionNodeContent::Version1(source),
        } = &step.node.kind
        {
            if let Some(batch) = FunctionV1NodeHandler::batch(&step.node.id, source, inputs.len()) {
                return Self::scripted(step, batch, inputs, nodes, extensions, batched).await;
            }
        }
        let mut results = Vec::with_capacity(inputs.len());
        for (i, value) in inputs.iter().enumerate() {
            let nodes = nodes.get(i).cloned().flatten();
            results.push(
                Box::pin(Self::host(
                    step,
                    value.clone(),
                    nodes,
                    &extensions.scoped(extensions.context.at(i)),
                    batched,
                ))
                .await,
            );
        }
        results
    }

    async fn scripted(
        step: &Step,
        mut batch: Batch,
        inputs: &[Variable],
        nodes: &[Option<Variable>],
        extensions: &NodeHandlerExtensions,
        batched: bool,
    ) -> Vec<Result<Variable, NodeError>> {
        let mut results = Vec::with_capacity(inputs.len());
        for (i, value) in inputs.iter().enumerate() {
            let nodes = nodes.get(i).cloned().flatten();
            let context = extensions.context.at(i);
            match batch.call(value, nodes.as_ref(), &context) {
                Some(result) => results.push(result),
                None => results.push(
                    Box::pin(Self::host(
                        step,
                        value.clone(),
                        nodes,
                        &extensions.scoped(context),
                        batched,
                    ))
                    .await,
                ),
            }
        }
        results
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

    pub(in crate::compiled::graph) fn rowwise<'a>(
        &self,
        runner: &mut LaneRunner,
        lane: Lane<'_>,
        step: &Step,
        data: Data<'a>,
        nodes: &[Option<Variable>],
        mut facts: Option<&mut Vec<crate::compiled::trace::collect::Fact>>,
    ) -> (Data<'a>, Vec<(usize, String)>) {
        let context = lane.context;
        let rows: Rc<[usize]> = (0..data.len()).collect();
        if Self::foreign_input(step, &data) {
            crate::compiled::census::Census::mark("walked");
            let mut failures = Vec::new();
            let values: Col = data
                .materialized()
                .iter()
                .enumerate()
                .map(|(i, value)| {
                    let node = nodes.get(i).cloned().flatten();
                    let at = context.at(i);
                    let recorder = facts.is_some().then(NodeRecorder::default);
                    let result =
                        Self::walked(step, value.clone(), node, true, &at, recorder.as_ref());
                    if let (Some(facts), Some(recorder)) = (facts.as_deref_mut(), recorder) {
                        facts.push(recorder.finish(None));
                    }
                    match result {
                        Ok(output) => output,
                        Err(message) => {
                            failures.push((i, message));
                            Variable::Null
                        }
                    }
                })
                .collect();
            return (Data::plain(rows, values), failures);
        }
        self.node_with(runner, lane, step, &rows, &data, nodes, &[])
    }

    #[allow(clippy::too_many_arguments)]
    fn node_with<'a>(
        &self,
        runner: &mut LaneRunner,
        lane: Lane<'_>,
        step: &Step,
        rows: &Rc<[usize]>,
        data: &Data<'a>,
        nodes: &[Option<Variable>],
        extra: &[NodeColumn<'a>],
    ) -> (Data<'a>, Vec<(usize, String)>) {
        let Lane { context, probe } = lane;
        let Kind::Node { body, transform } = &step.kind else {
            return (Data::plain(rows.clone(), Rc::from(Vec::new())), Vec::new());
        };
        {
            let wide = rows.len() > 1;
            let rebase = match (&transform.input_field, &transform.base, transform.looped) {
                (None, _, false) => Some(None),
                (Some(_), Some(base), false) => Some(Some(base.as_ref())),
                _ => None,
            };
            let keyed = !matches!(body, Body::Expression { keys, .. } if keys.is_empty());
            let expression = matches!(body, Body::Expression { .. });
            let overlapping = matches!(
                body,
                Body::Expression {
                    overlapping: true,
                    ..
                }
            );
            match (rebase, &transform.output_path, wide) {
                (Some(rebase), None, true) if !overlapping => {
                    crate::compiled::census::Census::mark("layered");
                    Self::bound(lane, step, data, nodes, extra, rebase, |bound| {
                        Self::layered(
                            runner,
                            body,
                            transform.pass_through,
                            data,
                            bound,
                            None,
                            rebase.is_none(),
                        )
                    })
                }
                (Some(rebase), Some(path), true) if keyed && expression && !overlapping => {
                    crate::compiled::census::Census::mark("layered-path");
                    Self::bound(lane, step, data, nodes, extra, rebase, |bound| {
                        Self::layered(
                            runner,
                            body,
                            transform.pass_through,
                            data,
                            bound,
                            Some(path),
                            false,
                        )
                    })
                }
                (Some(None), Some(path), true) if keyed => {
                    crate::compiled::census::Census::mark("placed");
                    Self::bound(lane, step, data, nodes, extra, None, |bound| {
                        Self::placed(runner, body, path, transform.pass_through, data, bound)
                    })
                }
                (None, Some(path), true)
                    if transform.looped
                        && !step.nodes
                        && transform
                            .input_field
                            .as_ref()
                            .is_some_and(|(program, _)| program.path().is_some()) =>
                {
                    crate::compiled::census::Census::mark("looped");
                    Self::looped(
                        runner,
                        Lane::new(&context.picked(rows.clone()), probe),
                        step,
                        body,
                        transform,
                        path,
                        data,
                    )
                }
                _ => {
                    crate::compiled::census::Census::mark("transformed");
                    let materialized = data.materialized();
                    let results = Self::transformed(
                        runner,
                        Lane::new(&context.picked(rows.clone()), probe),
                        step,
                        body,
                        transform,
                        &materialized,
                        nodes,
                    );
                    let mut failures = Vec::new();
                    let values: Col = results
                        .into_iter()
                        .enumerate()
                        .map(|(i, r)| match r {
                            Ok(v) => v,
                            Err(e) => {
                                failures.push((i, e));
                                Variable::Null
                            }
                        })
                        .collect();
                    (Data::plain(rows.clone(), values), failures)
                }
            }
        }
    }

    fn foreign_input(step: &Step, data: &Data) -> bool {
        let based = match &step.kind {
            Kind::Node { transform, .. } if !transform.looped => transform.base.as_deref(),
            _ => None,
        };
        matches!(
            &step.kind,
            Kind::Node {
                body: Body::Expression { walked: true, .. },
                ..
            }
        ) || matches!(&data.shape, data::Shape::Plain(values) if values.iter().any(Self::foreign))
            || Self::foreign_base(data, based)
    }

    fn foreign_base(data: &Data, rebase: Option<&str>) -> bool {
        let Some(base) = rebase else {
            return false;
        };
        let column = data.column_at(base);
        (0..data.len()).any(|row| Self::foreign(&column.get(row)))
    }
}
