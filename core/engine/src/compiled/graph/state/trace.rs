use crate::compiled::graph::{Body, CompiledGraph, Kind, Step};
use crate::compiled::trace::record::LoopBody;
use crate::model::DecisionNodeKind;
use std::sync::Arc;

impl CompiledGraph {
    fn original(step: &Step) -> Option<(Vec<&Arc<str>>, &[Arc<str>])> {
        let (Kind::Node { body, .. }, DecisionNodeKind::ExpressionNode { content }) =
            (&step.kind, &step.node.kind)
        else {
            return None;
        };
        let Body::Expression { keys, .. } = body else {
            return None;
        };
        let original = content
            .expressions
            .iter()
            .filter(|e| !e.key.is_empty() && !e.value.is_empty())
            .map(|e| &e.key)
            .collect();
        Some((original, keys))
    }

    pub(in crate::compiled::graph) fn entry_results(step: &Step) -> bool {
        Self::original(step).is_some_and(|(original, keys)| {
            original.len() == keys.len() && original.iter().zip(keys.iter()).all(|(a, b)| *a == b)
        })
    }

    pub(in crate::compiled::graph) fn named_results(step: &Step) -> Option<Arc<[Arc<str>]>> {
        let (original, _) = Self::original(step)?;
        let names: Vec<&str> = original.iter().map(|key| key.as_ref()).collect();
        (!Self::overlapping(&names)).then(|| original.into_iter().cloned().collect())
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

    pub(in crate::compiled::graph) fn loop_body(step: &Step) -> LoopBody {
        match &step.kind {
            Kind::Node {
                body: Body::Expression { .. },
                ..
            } if Self::entry_results(step) => LoopBody::Results,
            Kind::Node {
                body: Body::Table(table),
                ..
            } => match table.first_hit() && Self::derived_refs(step) {
                true => LoopBody::FirstDerived,
                false => LoopBody::Table {
                    first: table.first_hit(),
                },
            },
            _ => LoopBody::Other,
        }
    }

    pub(in crate::compiled::graph) fn wants_fields(step: &Step) -> bool {
        matches!(
            &step.kind,
            Kind::Node { body: Body::Table(table), .. }
                if !(table.first_hit() && Self::derived_refs(step))
        )
    }
}
