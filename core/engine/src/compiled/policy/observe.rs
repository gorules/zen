//! Format only the selected execution, using frozen results and site metadata.
//! No expression is evaluated to explain a value or to locate its failure.
use super::artifact::Artifact;
use super::{Key, PolicyPlan};
use crate::compiled::pinning;
use crate::compiled::runtime::{Event, Failure, Reason};
use crate::compiled::trace::{
    Execution, Outcome, PolicyDocument, PolicyTrace, TraceDocument, Write,
};
use crate::policy::blocks::{BlockKind, ROW_ID_KEY};
use crate::workspace::EvaluationError;
use base64::Engine;
use std::rc::Rc;
use zen_expression::context::EvaluationContext;
use zen_expression::IsolateError;

impl PolicyPlan {
    pub(super) fn trace(
        &self,
        artifact: &Artifact,
        entry: &Key,
        events: &[Event<'_>],
        context: &EvaluationContext,
        enhanced: bool,
    ) -> PolicyTrace {
        let mut executions = Vec::new();
        for event in events {
            let site = &self.sites[event.site.0];
            let owner = &site.owner;
            let kind = &artifact.rule_by_ref[owner].kind;
            let plan = enhanced.then(|| artifact.read_plans.get(owner)).flatten();
            for (index, facts) in event.facts.iter().enumerate() {
                if facts.skipped {
                    continue;
                }
                let index = facts.ordinal.unwrap_or(index);
                let member = site.iteration.as_ref().map(|(_, path, _)| {
                    if facts.singleton {
                        path.clone()
                    } else {
                        Key::from(format!("{path}.{index}"))
                    }
                });
                let mut reads = plan.map_or_else(Vec::new, |p| p.unconditional.to_vec());
                let flags = || facts.passes.iter().map(|&v| v != 0).collect();
                let outcome = match kind {
                    BlockKind::Expression(_) => Outcome::Expression,
                    BlockKind::Assertion(_) => Outcome::Assertion(flags()),
                    BlockKind::Match(ir) => {
                        let hit = facts.hits.first().copied();
                        if let (Some(plan), Some(index)) = (plan, hit) {
                            if let Some(paths) = plan.match_arm_reads(&ir.arms[index].id) {
                                reads.extend_from_slice(paths);
                            }
                        }
                        Outcome::Match(if enhanced {
                            flags()
                        } else {
                            let tried = hit.map_or(ir.arms.len(), |index| index + 1);
                            (0..tried).map(|i| hit == Some(i)).collect()
                        })
                    }
                    BlockKind::DecisionTable(ir) => {
                        if let Some(plan) = plan {
                            for &(rule, col) in &facts.cells {
                                reads.extend(plan.cell_reads(rule as u32, &ir.outputs[col].id));
                            }
                        }
                        let rows = facts
                            .hits
                            .iter()
                            .map(|&row| {
                                let id = ir.rules[row].get(ROW_ID_KEY).filter(|id| !id.is_empty());
                                (row as u32, id.cloned())
                            })
                            .collect();
                        let passes = enhanced.then(|| {
                            base64::engine::general_purpose::STANDARD.encode(&facts.passes)
                        });
                        Outcome::Table { rows, passes }
                    }
                };
                reads.sort_unstable();
                reads.dedup();
                let writes = facts
                    .writes
                    .iter()
                    .map(|(path, value)| Write {
                        path: path.clone(),
                        value: value.shallow_clone(),
                    })
                    .collect();
                executions.push(Execution {
                    block: owner.block_id.clone(),
                    policy: (&owner.policy_path != entry).then(|| owner.policy_path.clone()),
                    member,
                    outcome,
                    writes,
                    reads,
                    operands: facts.operands.clone(),
                });
            }
        }
        let document = PolicyDocument {
            executions: &executions,
            evaluation: &pinning::evaluation(context),
        };
        PolicyTrace::V1(TraceDocument::new(document.write()))
    }

    pub(super) fn failure(&self, failure: Failure) -> EvaluationError {
        let Some(site) = failure.site.and_then(|id| self.sites.get(id.0)) else {
            return EvaluationError::Unsupported(format!("{:?}", failure.reason).into());
        };
        let expression = site
            .expressions
            .get(failure.stage)
            .cloned()
            .unwrap_or_default();
        let source =
            if let Some((_, error)) = site.invalid.iter().find(|(at, _)| *at == failure.stage) {
                copy_error(error)
            } else if let Reason::Evaluation(error) = failure.reason {
                Rc::try_unwrap(error).unwrap_or_else(|shared| copy_error(&shared))
            } else {
                IsolateError::ValueCastError
            };
        EvaluationError::ExpressionFailed {
            policy_path: site.owner.policy_path.clone(),
            block_id: site.owner.block_id.clone(),
            expression,
            source,
            partial_trace: None,
        }
    }
}

// The same site can fault in many requests. Each public error owns its source.
fn copy_error(error: &IsolateError) -> IsolateError {
    use IsolateError::*;
    match error {
        LexerError { source } => LexerError {
            source: source.clone(),
        },
        ParserError { source } => ParserError {
            source: source.clone(),
        },
        CompilerError { source } => CompilerError {
            source: source.clone(),
        },
        VMError { source } => VMError {
            source: source.clone(),
        },
        ReferenceError => ReferenceError,
        MissingContextReference => MissingContextReference,
        ValueCastError => ValueCastError,
    }
}
