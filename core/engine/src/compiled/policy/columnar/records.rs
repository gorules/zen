//! Some policies observe object identity across writes. Retain those records
//! intact through the compiled schedule instead of projecting their fields into
//! independent columns. Choose storage before execution, never retry a row.
use super::{output::output, trace::Rendered};
use super::{End, Event, PolicyPlan, Sheet};
use crate::compiled::diagnostics::Paths;
use crate::compiled::input::Input;
use crate::compiled::policy::artifact::Artifact;
use crate::compiled::policy::record::{Record, Selection};
use crate::compiled::policy::validator::DateTexts;
use crate::compiled::shred::Shredder;
use crate::compiled::trace::{
    Execution, Outcome, PolicyDocument, PolicyTrace, TraceDocument, Tracing, Write,
};
use crate::compiled::ColumnarOutput;
use crate::workspace::types::{BlockExecution, BlockTrace, EvaluateRequest, EvaluationError};
use std::{cell::RefCell, sync::Arc};
use zen_expression::{Isolate, Variable};
use zen_types::path::DotPath;

impl PolicyPlan {
    pub(super) fn needs_records(&self, artifact: &Artifact) -> bool {
        *self
            .records
            .get_or_init(|| self.retains_receivers(artifact))
    }

    fn retains_receivers(&self, artifact: &Artifact) -> bool {
        use crate::compiled::policy::rooted::Rooted;
        use crate::policy::blocks::BlockKind;

        if Self::unhydrated(artifact) || artifact.input_schema.rootless() {
            return true;
        }
        // A map projection aliases its member only if a write descends into it.
        let mut receivers = std::collections::HashSet::new();
        for rule in &self.blocks.rules {
            for site in rule.kind.write_sites() {
                if let Some((path, _)) = site.path.rsplit_once('.') {
                    receivers.extend(path.split('.').map(str::to_owned));
                }
            }
        }
        let mut writes = Vec::new();
        for (block, plan) in self.plans.iter().enumerate() {
            let rule = &self.blocks.rules[block].kind;
            if plan.native.is_err() && plan.table.is_none() {
                return true;
            }
            let sites = rule.write_sites();
            for (at, site) in sites.iter().enumerate() {
                if writes
                    .iter()
                    .any(|p: &Arc<str>| DotPath::overlaps(p, &site.path))
                    || sites[..at]
                        .iter()
                        .any(|p| p.path != site.path && DotPath::overlaps(&p.path, &site.path))
                {
                    return true;
                }
            }
            writes.extend(sites.iter().map(|s| s.path.clone()));

            // Duplicate arms select by id. Partial indexes may rule out a
            // failing cell before the strict predicate would be evaluated.
            match rule {
                BlockKind::Expression(ir) if ir.value.contains(';') => return true,
                BlockKind::DecisionTable(ir)
                    if ir
                        .inputs
                        .iter()
                        .enumerate()
                        .any(|(at, i)| ir.inputs[..at].iter().any(|o| o.id == i.id))
                        || ir
                            .outputs
                            .iter()
                            .enumerate()
                            .any(|(at, i)| ir.outputs[..at].iter().any(|o| o.id == i.id))
                        || ir
                            .inputs
                            .iter()
                            .any(|i| i.field.as_deref().is_none_or(str::is_empty))
                            && ir.rules.iter().any(|r| r.values().any(|v| v.contains('$')))
                        || ir
                            .inputs
                            .iter()
                            .any(|i| ir.outputs.iter().any(|o| o.id == i.id))
                        || ir.rules.iter().any(|r| r.values().any(|v| v.contains(';')))
                        || (ir.table_index().is_some()
                            && (ir
                                .inputs
                                .iter()
                                .any(|i| i.field.as_deref().is_none_or(str::is_empty))
                                || ir.rules.iter().any(|r| {
                                    ir.inputs.iter().any(|i| {
                                        r.get(&i.id).is_some_and(|v| {
                                            v.contains("..")
                                                || v.contains('(')
                                                || v.contains(" and ")
                                                || v.contains("in [")
                                        })
                                    })
                                }))) =>
                {
                    return true
                }
                BlockKind::Match(ir)
                    if ir
                        .arms
                        .iter()
                        .enumerate()
                        .any(|(i, a)| ir.arms[..i].iter().any(|b| a.id == b.id)) =>
                {
                    return true
                }
                _ => {}
            }
            let reads = artifact.reads.get(&self.blocks.refs[block]);
            let needs_scope = |source: &str| {
                source.contains("['']")
                    || source.contains("[\"\"]")
                    || plan.iteration.as_ref().is_some_and(|(_, _, owner)| {
                        owner.as_ref().is_some_and(|name| {
                            source.split(" as ").skip(1).any(|tail| {
                                tail.split(|c: char| !c.is_alphanumeric() && c != '_')
                                    .next()
                                    == Some(name.as_ref())
                            })
                        })
                    })
            };
            if match rule {
                BlockKind::DecisionTable(t) => {
                    t.rules.iter().any(|r| r.values().any(|s| needs_scope(s)))
                }
                BlockKind::Expression(e) => needs_scope(&e.value),
                BlockKind::Match(m) => m
                    .arms
                    .iter()
                    .any(|a| needs_scope(&a.condition) || needs_scope(&a.value)),
                BlockKind::Assertion(a) => a.conditions.iter().any(|c| needs_scope(&c.expression)),
            } {
                return true;
            }

            let retains = |source: &str| {
                !artifact.input_schema.date_property(source.trim())
                    && zen_expression::lane::SourceInfo::retains_input(source, |k| {
                        receivers.contains(k)
                            || self.plans.iter().any(|other| {
                                other
                                    .iteration
                                    .as_ref()
                                    .is_some_and(|(_, path, _)| path.rsplit('.').next() == Some(k))
                            })
                            || artifact
                                .reference_fields
                                .iter()
                                .any(|f| f.path.rsplit('.').next() == Some(k))
                    })
            };
            let escapes = match rule {
                BlockKind::DecisionTable(table) => table.outputs.iter().any(|out| {
                    table
                        .rules
                        .iter()
                        .filter_map(|r| r.get(&out.id))
                        .any(|v| !v.is_empty() && retains(v))
                }),
                BlockKind::Expression(e) => retains(&e.value),
                BlockKind::Match(m) => m.arms.iter().any(|a| retains(&a.value)),
                BlockKind::Assertion(_) => false,
            };
            // Enumerating a referenced object also observes its original key order.
            let enumerates = matches!(rule, BlockKind::Expression(e) if e.value.contains("keys(") || e.value.contains("values("));
            let aliases = |key: &str| {
                self.plans.iter().any(|other| {
                    other.iteration.as_ref().is_some_and(|(_, path, _)| {
                        (key == path.as_ref() || DotPath::under(path, key))
                            && plan.iteration != other.iteration
                    })
                }) || artifact.reference_fields.iter().any(|f| {
                    DotPath::under(&f.path, key)
                        || ((DotPath::within(key, &f.path) || key == f.target.as_ref())
                            && (enumerates || receivers.contains(f.target.as_ref())))
                })
            };
            if let Some(programs) = Rooted::programs(plan) {
                if programs.iter().any(|p| {
                    p.program().shared_writes
                        || p.program().reads().any(|key| {
                            (plan.table.is_some()
                                && sites.iter().any(|s| DotPath::overlaps(&s.path, key)))
                                || (escapes
                                    && !artifact.input_schema.date_property(key)
                                    && aliases(key))
                                || plan.iteration.as_ref().is_some_and(|(_, path, _)| {
                                    artifact.input_schema.single(path) && DotPath::under(path, key)
                                })
                                || plan.iteration.as_ref().is_some_and(|(name, _, owner)| {
                                    // A whole owner contains this member. Retain its
                                    // identity for snapshotting, just like a whole member.
                                    name.as_ref() == key
                                        || owner.as_deref().is_some_and(|owner| {
                                            key == owner || DotPath::tail(key, name) == Some(owner)
                                        })
                                })
                        })
                }) {
                    return true;
                }
            }
            if escapes
                && reads.is_some_and(|rs| {
                    rs.iter()
                        .any(|r| !artifact.input_schema.date_property(&r.path) && aliases(&r.path))
                })
            {
                return true;
            }
            if let Some((name, path, owner)) = &plan.iteration {
                let root = path.split('.').next().unwrap_or_default();
                if DotPath::under(path, name)
                    || (!artifact.input_schema.anchor(root)
                        && !self.plans.iter().any(|p| {
                            p.iteration
                                .as_ref()
                                .is_some_and(|(n, _, _)| n.as_ref() == root)
                        }))
                    || !path
                        .split('.')
                        .all(|s| s.chars().all(|c| c == '_' || c.is_alphanumeric()))
                    || (self.rooted[block].is_none()
                        && !self.safe(artifact).iter().any(|(_, p, _)| p == path))
                {
                    return true;
                }
                if let Some(owner) = owner {
                    let observed = reads.is_some_and(|rs| {
                        rs.iter().any(|r| {
                            let Some(tail) = DotPath::tail(&r.path, name) else {
                                return false;
                            };
                            let Some(sibling) = DotPath::tail(tail, owner) else {
                                return false;
                            };
                            DotPath::tail(path, root)
                                .is_some_and(|rel| DotPath::overlaps(rel, sibling))
                                || aliases(tail)
                                || artifact
                                    .reference_fields
                                    .iter()
                                    .any(|f| DotPath::overlaps(tail, &f.path))
                        })
                    });
                    if observed
                        || sites.iter().any(|s| {
                            DotPath::tail(&s.path, name)
                                .is_some_and(|p| DotPath::overlaps(p, owner))
                        })
                    {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn execute_record(
        &self,
        artifact: &Artifact,
        record: &mut Record<'_>,
    ) -> Result<(), EvaluationError> {
        let mut pending: Vec<(usize, Selection)> = Vec::new();
        let mut segment = self.root.clone();
        loop {
            for &event in &segment.events {
                let block = match event {
                    Event::Select(b) | Event::Commit(b) => b,
                };
                let owner = &self.blocks.refs[block];
                let rule = &self.blocks.rules[block];
                let select =
                    |r: &Record<'_>| r.select(owner, rule, self.plans[block].iteration.as_ref());
                match event {
                    Event::Select(_) => pending.push((block, select(record)?)),
                    Event::Commit(_) => {
                        let picked = match pending.last() {
                            Some((at, _)) if *at == block => pending.pop().unwrap().1,
                            _ => select(record)?,
                        };
                        record.commit(owner, rule, picked)?;
                    }
                }
            }
            let End::Branch { block, .. } = &segment.end else {
                return Ok(());
            };
            let (at, selection) = pending.last().expect("branch follows select");
            debug_assert_eq!(at, block);
            let plan = artifact.read_plans.get(&self.blocks.refs[*block]);
            segment = self.child(artifact, &segment, selection.reads(plan).into());
        }
    }

    pub(super) fn records<'a>(
        &self,
        artifact: &Artifact,
        entry: &Arc<str>,
        request: &dyn Fn(usize) -> EvaluateRequest,
        input: &Input<'a, '_, '_>,
        validated: bool,
        tracing: Option<&Tracing>,
    ) -> (ColumnarOutput<'a>, Rendered) {
        let rows = input.columns.rows;
        let mut rendered = Rendered::default();
        let mut errors = Vec::with_capacity(rows);
        let mut values = Vec::with_capacity(rows);
        // Record execution has its own expression sites and draw order.
        // Share only programs, never the isolate or the row context.
        let programs = self.record_programs.get_or_init(|| {
            use crate::policy::blocks::BlockKind;
            use crate::workspace::types::ExpressionKind;

            let mut sources = Vec::new();
            for rule in &self.blocks.rules {
                sources.extend(
                    rule.kind
                        .expressions(&rule.id)
                        .into_iter()
                        .map(|loc| (loc.source, loc.kind)),
                );
                // A table's input selectors execute in addition to its cells.
                if let BlockKind::DecisionTable(table) = &rule.kind {
                    for input in &table.inputs {
                        if let Some(field) = input.field.as_ref().filter(|field| !field.is_empty())
                        {
                            sources.push((field.clone(), ExpressionKind::Standard));
                        }
                    }
                }
            }
            Arc::new(zen_expression::lane::Programs::compile(sources.iter().map(
                |(source, kind)| {
                    let kind = match kind {
                        ExpressionKind::Standard => zen_expression::ExpressionKind::Standard,
                        ExpressionKind::Unary => zen_expression::ExpressionKind::Unary,
                    };
                    (source.as_ref(), kind)
                },
            )))
        });
        let mut isolate = RefCell::new(
            Isolate::new()
                .with_owned_lane()
                .with_lane_programs(programs.clone()),
        );
        let texts = DateTexts::remembered(input.context.timezone());
        for row in 0..rows {
            let mut req = request(row);
            req.input = req.input.deep_clone();
            let trace = tracing.filter(|t| (t.traced)(row));
            let context = input.context.at(row);
            isolate.get_mut().set_lane_context(context.clone());
            let mut document = None;
            let result = artifact
                .stored(&req, &texts, false, validated)
                .and_then(|(store, _)| {
                    let mut record = Record {
                        artifact,
                        store: &store,
                        env: store.depth_clone(1),
                        entry,
                        trace: trace.is_some(),
                        extras: trace.is_some_and(|t| t.extras),
                        isolate: &isolate,
                        executions: Vec::new(),
                    };
                    self.execute_record(artifact, &mut record)?;
                    if trace.is_some() {
                        let executions: Vec<Execution> =
                            record.executions.into_iter().map(execution).collect();
                        let data = PolicyDocument {
                            executions: &executions,
                            evaluation: &crate::compiled::pinning::evaluation(&context),
                        };
                        document = Some(PolicyTrace::V1(TraceDocument::new(data.write())));
                    }
                    Ok(store)
                });
            if tracing.is_some() {
                rendered
                    .stores
                    .push(result.as_ref().ok().filter(|_| trace.is_some()).cloned());
                rendered.traces.push(document);
            }
            match result {
                Ok(value) => {
                    values.push(value);
                    errors.push(None)
                }
                Err(error) => {
                    values.push(Variable::Null);
                    errors.push(Some(error))
                }
            }
        }
        let columns = if input.originals.is_some() {
            Sheet::rooted(values)
        } else {
            let mut shredder = Shredder::new(rows);
            for (row, value) in values.iter().enumerate() {
                if errors[row].is_none() {
                    shredder.kept(value, 0, row);
                }
            }
            shredder.exact()
        };
        (
            output(
                rows,
                columns,
                errors,
                Paths {
                    hosted: rows,
                    laned: 0,
                },
            ),
            rendered,
        )
    }
}

fn execution(e: BlockExecution) -> Execution {
    let outcome = match e.trace {
        BlockTrace::Expression { .. } => Outcome::Expression,
        BlockTrace::Assertion { conditions, .. } => {
            Outcome::Assertion(conditions.iter().map(|a| a.result).collect())
        }
        BlockTrace::Match { arms, .. } => Outcome::Match(arms.iter().map(|a| a.result).collect()),
        BlockTrace::DecisionTable {
            matched_rows,
            matched_ids,
            extras,
            ..
        } => Outcome::Table {
            rows: matched_rows.into_iter().zip(matched_ids).collect(),
            passes: extras.map(|e| e.input_pass),
        },
    };
    let mut operands: Vec<_> = e.operand_values.into_iter().collect();
    operands.sort_by(|a, b| a.0.cmp(&b.0));
    Execution {
        block: e.block_id,
        policy: e.policy_path,
        member: e.instance_path,
        outcome,
        writes: e
            .writes
            .into_iter()
            .map(|w| Write {
                path: w.path,
                value: w.value,
            })
            .collect(),
        reads: e.reads,
        operands,
    }
}
