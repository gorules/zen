use crate::compiled::exact::graph::NodeRecorder;
use crate::compiled::graph::data::Data;
use crate::compiled::graph::{Body, CompiledGraph, Kind, Step, Transform};
use crate::compiled::trace::collect::Fact;
use crate::compiled::trace::record::{LoopBody, NodeShape};
use crate::model::DecisionNodeKind;
use std::rc::Rc;
use zen_expression::context::EvaluationContext;
use zen_expression::Variable;

impl CompiledGraph {
    pub(in crate::compiled::graph) fn keyed_results(step: &Step) -> bool {
        let (Kind::Node { body, .. }, DecisionNodeKind::ExpressionNode { content }) =
            (&step.kind, &step.node.kind)
        else {
            return false;
        };
        let Body::Expression {
            keys, overlapping, ..
        } = body
        else {
            return false;
        };
        let original: Vec<&std::sync::Arc<str>> = content
            .expressions
            .iter()
            .filter(|e| !e.key.is_empty() && !e.value.is_empty())
            .map(|e| &e.key)
            .collect();
        !overlapping
            && original.len() == keys.len()
            && original.iter().zip(keys.iter()).all(|(a, b)| a == &b)
    }

    pub(in crate::compiled::graph) fn derived_refs(step: &Step) -> bool {
        let DecisionNodeKind::DecisionTableNode { content } = &step.node.kind else {
            return false;
        };
        let scoped = content
            .transform_attributes
            .input_field
            .as_deref()
            .is_none_or(crate::compiled::trace::plain_path);
        scoped
            && content
                .rules
                .iter()
                .all(|rule| !rule.contains_key("_description"))
            && content.inputs.iter().all(|input| match &input.field {
                None => true,
                Some(field) if field.is_empty() => true,
                Some(field) => {
                    crate::compiled::trace::plain_path(field)
                        && zen_expression::lane::LaneProgram::standard(field)
                            .is_ok_and(|program| program.path() == Some(field.as_ref()))
                }
            })
    }

    pub(in crate::compiled::graph) fn node_shape(
        step: &Step,
        data: Option<&Data<'_>>,
    ) -> NodeShape {
        let Kind::Node { body, transform } = &step.kind else {
            return NodeShape::Hosted;
        };
        if transform.looped {
            let spans = data.and_then(|data| Self::loop_spans(transform, data));
            let inner = match body {
                Body::Expression { .. } if Self::keyed_results(step) => LoopBody::Results,
                Body::Table(table) if table.first_hit() && Self::derived_refs(step) => {
                    LoopBody::FirstDerived
                }
                _ => LoopBody::Other,
            };
            return NodeShape::Loop { spans, inner };
        }
        match body {
            Body::Expression { .. } => NodeShape::Expression {
                keyed: Self::keyed_results(step),
            },
            Body::Table(table) => NodeShape::Table {
                first: table.first_hit(),
                derived: Self::derived_refs(step),
            },
        }
    }

    pub(in crate::compiled::graph) fn wants_fields(step: &Step) -> bool {
        matches!(
            &step.kind,
            Kind::Node { body: Body::Table(table), transform }
                if !transform.looped && !(table.first_hit() && Self::derived_refs(step))
        )
    }

    fn loop_spans(transform: &Transform, data: &Data<'_>) -> Option<Rc<[(u32, u32)]>> {
        let source = transform
            .input_field
            .as_ref()
            .and_then(|(program, _)| program.path())?;
        let mut spans: Vec<(u32, u32)> = Vec::with_capacity(data.len());
        let mut total = 0u32;
        if let Some(counts) = data.counts(source) {
            for count in counts {
                let count = count?;
                spans.push((total, count));
                total += count;
            }
            return Some(spans.into());
        }
        for list in data.subtree(source).iter() {
            let count = list.as_array()?.borrow().len() as u32;
            spans.push((total, count));
            total += count;
        }
        Some(spans.into())
    }

    pub(in crate::compiled::graph) fn facts_of(
        step: &Step,
        inputs: &[Variable],
        nodes: &[Variable],
        context: &EvaluationContext,
    ) -> Vec<Fact> {
        Self::evaluated(step, inputs, nodes, context).0
    }

    pub(in crate::compiled::graph) fn evaluated(
        step: &Step,
        inputs: &[Variable],
        nodes: &[Variable],
        context: &EvaluationContext,
    ) -> (Vec<Fact>, Vec<Variable>) {
        let mut outputs = Vec::with_capacity(inputs.len());
        let facts = inputs
            .iter()
            .enumerate()
            .map(|(position, input)| {
                let recorder = NodeRecorder::default();
                outputs.push(
                    Self::walked(
                        step,
                        input.clone(),
                        nodes.get(position).cloned(),
                        true,
                        &context.at(position),
                        Some(&recorder),
                    )
                    .unwrap_or(Variable::Null),
                );
                recorder.finish(None)
            })
            .collect();
        (facts, outputs)
    }
}
