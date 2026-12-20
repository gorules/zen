//! Format only the selected execution, using frozen results and site metadata.
//! No expression is evaluated to explain a value or to locate its failure.
use super::artifact::Artifact;
use super::{Key, PolicyPlan};
use crate::compiled::pinning;
use crate::compiled::runtime::{EventRow, Facts, Failure, Reason};
use crate::compiled::trace::{
    Execution, Outcome, PolicyDocument, PolicySite, PolicyTrace, TraceDocument,
};
use crate::policy::blocks::{BlockKind, BlockReadPlan, ConditionalReads, ROW_ID_KEY};
use crate::workspace::EvaluationError;
use ahash::HashMap;
use base64::Engine;
use std::borrow::Cow;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::context::EvaluationContext;
use zen_expression::IsolateError;

// Bind rule identifiers and conditional reads once per physical site. They
// belong to the same immutable artifact as the linked writer. Successful
// events already identify the selected arm and cell ordinals.
pub(super) struct Projection {
    site: PolicySite,
    reads: Arc<[Key]>,
    form: Form,
}

enum Form {
    Expression,
    Assertion,
    Match(Vec<Arc<[Key]>>),
    Table {
        ids: Vec<Option<Key>>,
        cells: HashMap<(usize, usize), Vec<Key>>,
    },
}

impl Projection {
    fn bind(site: &super::BlockSite, artifact: &Artifact) -> Self {
        let owner = &site.owner;
        let plan = artifact.read_plans.get(owner);
        let reads = plan.map(|p| p.unconditional.clone()).unwrap_or_default();
        let (form, kind, write) = match &artifact.rule_by_ref[owner].kind {
            BlockKind::Expression(ir) => (Form::Expression, "expression", Some(&ir.key)),
            BlockKind::Assertion(ir) => (Form::Assertion, "assertion", Some(&ir.output)),
            BlockKind::Match(ir) => {
                let mut selected = HashMap::<&str, &[Key]>::default();
                if let Some(ConditionalReads::Match(source)) = plan.map(|p| &p.conditional) {
                    for arm in source.iter() {
                        selected
                            .entry(arm.arm_id.as_ref())
                            .or_insert(&arm.value_reads);
                    }
                }
                let arms = ir
                    .arms
                    .iter()
                    .map(|arm| {
                        let extra = selected.get(arm.id.as_ref()).copied().unwrap_or_default();
                        if extra.is_empty() {
                            return reads.clone();
                        }
                        let mut paths = reads.to_vec();
                        paths.extend_from_slice(extra);
                        BlockReadPlan::dedup(paths)
                    })
                    .collect();
                (Form::Match(arms), "match", Some(&ir.key))
            }
            BlockKind::DecisionTable(ir) => {
                let ids = ir
                    .rules
                    .iter()
                    .map(|rule| rule.get(ROW_ID_KEY).filter(|id| !id.is_empty()).cloned())
                    .collect();
                let mut cells = HashMap::<(usize, usize), Vec<Key>>::default();
                if let Some(ConditionalReads::DecisionTable(source)) = plan.map(|p| &p.conditional)
                {
                    let mut columns = HashMap::<&str, Vec<usize>>::default();
                    for (i, col) in ir.outputs.iter().enumerate() {
                        columns.entry(col.id.as_ref()).or_default().push(i);
                    }
                    for cell in source.iter() {
                        if let Some(indices) = columns.get(cell.col_id.as_ref()) {
                            for &i in indices {
                                cells
                                    .entry((cell.row_idx as usize, i))
                                    .or_default()
                                    .extend_from_slice(&cell.cell_reads);
                            }
                        }
                    }
                }
                let write = match ir.outputs.as_slice() {
                    [only] => Some(&only.field),
                    _ => None,
                };
                (Form::Table { ids, cells }, "decisionTable", write)
            }
        };
        let site = PolicySite::bind(&owner.block_id, &owner.policy_path, kind, write);
        Self { site, reads, form }
    }
}

impl PolicyPlan {
    pub(super) fn trace(
        &self,
        artifact: &Artifact,
        entry: &Key,
        events: EventRow<'_, '_>,
        context: &EvaluationContext,
        enhanced: bool,
    ) -> PolicyTrace {
        let empty = Facts::default();
        let mut executions = Vec::new();
        for event in events.iter() {
            let site = &self.sites[event.site.0];
            let owner = &site.owner;
            let plan = site
                .projection
                .get_or_init(|| Box::new(Projection::bind(site, artifact)));
            let policy = (&owner.policy_path != entry).then_some(owner.policy_path.as_ref());
            for (index, shown) in event.facts.iter().enumerate() {
                if shown.skipped {
                    continue;
                }
                let facts = shown.detail.unwrap_or(&empty);
                let index = shown.ordinal.unwrap_or(index);
                let member = site
                    .iteration
                    .as_ref()
                    .map(|(_, path, _)| (path.as_ref(), (!facts.singleton).then_some(index)));
                let mut reads: Cow<'_, [Key]> =
                    Cow::Borrowed(if enhanced { plan.reads.as_ref() } else { &[] });
                let outcome = match &plan.form {
                    Form::Expression => Outcome::Expression,
                    Form::Assertion => Outcome::Assertion(&facts.passes),
                    Form::Match(arms) => {
                        let hit = facts.hits.first().copied();
                        if enhanced {
                            if let Some(index) = hit {
                                reads = Cow::Borrowed(&arms[index]);
                            }
                            Outcome::Match(&facts.passes)
                        } else {
                            Outcome::First {
                                hit,
                                len: arms.len(),
                            }
                        }
                    }
                    Form::Table { ids, cells } => {
                        if enhanced {
                            for cell in &facts.cells {
                                if let Some(extra) = cells.get(cell) {
                                    reads.to_mut().extend_from_slice(extra);
                                }
                            }
                            if let Cow::Owned(paths) = &mut reads {
                                paths.sort_unstable();
                                paths.dedup();
                            }
                        }
                        let passes = enhanced.then(|| {
                            base64::engine::general_purpose::STANDARD.encode(&facts.passes)
                        });
                        Outcome::Table {
                            rows: &facts.hits,
                            ids,
                            passes,
                        }
                    }
                };
                executions.push(Execution {
                    site: &plan.site,
                    policy,
                    member,
                    outcome,
                    writes: &facts.writes,
                    reads,
                    operands: &facts.operands,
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
