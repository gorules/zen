//! Some policies observe object identity across writes. Retain those records
//! intact through the compiled schedule instead of projecting their fields into
//! independent columns. Choose storage before execution, never retry a row.
use super::{output::output, trace::Rendered};
use super::{Live, Native, PolicyPlan, Segment, Sheet};
use crate::compiled::diagnostics::Paths;
use crate::compiled::input::Input;
use crate::compiled::policy::artifact::Artifact;
use crate::compiled::policy::record::{Publisher, Record, Selection, Selector};
use crate::compiled::policy::validator::DateTexts;
use crate::compiled::policy::Storage;
use crate::compiled::shred::Shredder;
use crate::compiled::trace::{
    Execution, Outcome, PolicyDocument, PolicyTrace, TraceDocument, Tracing, Write,
};
use crate::compiled::vm::{self, Code, Edges};
use crate::compiled::ColumnarOutput;
use crate::policy::{blocks::BlockKind, evaluator::Pick};
use crate::workspace::types::{BlockExecution, BlockTrace, EvaluateRequest};
use crate::workspace::{EvaluationError, EvaluationResult};
use smallvec::SmallVec;
use std::convert::Infallible;
use std::{cell::RefCell, sync::Arc};
use zen_expression::context::EvaluationContext;
use zen_expression::{Isolate, Variable};
use zen_types::path::DotPath;

impl PolicyPlan {
    pub(super) fn needs_records(&self, artifact: &Artifact) -> bool {
        self.storage(artifact) == Storage::Retained
    }

    pub(in crate::compiled::policy) fn storage(&self, artifact: &Artifact) -> Storage {
        *self.storage.get_or_init(|| self.classify(artifact))
    }

    fn classify(&self, artifact: &Artifact) -> Storage {
        use crate::compiled::policy::rooted::Rooted;

        // A nonempty entity schema with no anchor has no unique owner
        // domain for relationships. A schema-free policy has no such
        // receivers and remains eligible for native execution.
        if Self::unhydrated(artifact) || artifact.input_schema.rootless() {
            return Storage::Retained;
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
        // A local temporary is private only when every read of its name
        // is dominated by an assignment in that same expression. This
        // includes closures, imported policies and table cells.
        let mut temporaries = std::collections::HashSet::new();
        let mut writes = Vec::new();
        for (block, plan) in self.plans.iter().enumerate() {
            let rule = &self.blocks.rules[block].kind;
            if plan.native.is_err() && plan.table.is_none() {
                return Storage::Retained;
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
                    return Storage::Retained;
                }
            }
            writes.extend(sites.iter().map(|s| s.path.clone()));

            // Policy selection and publication have separate environments.
            // An output reading $ must see the commit scope, not a graph
            // table field from the earlier selection phase. Unary input
            // cells still bind their own $ and remain eligible for lanes.
            let phase_scope = |source: &str| {
                use zen_expression::lane::SourceInfo;
                source.contains('$')
                    && (SourceInfo::reads_dollar(source) || SourceInfo::whole_root(source, false))
            };
            // A second output can overwrite the first only *after* the
            // first has executed, including its faults and trace. Collect
            // columns append every selected cell in rule order, so sharing
            // their destination does not suppress any evaluations.
            match rule {
                BlockKind::DecisionTable(ir)
                    if ir
                        .inputs
                        .iter()
                        .enumerate()
                        .any(|(at, i)| ir.inputs[..at].iter().any(|o| o.id == i.id))
                        || ir.outputs.iter().enumerate().any(|(at, i)| {
                            ir.outputs[..at].iter().any(|o| {
                                o.id == i.id
                                    || ((!o.collect || !i.collect)
                                        && !i.field.is_empty()
                                        && o.field == i.field)
                            })
                        })
                        || ir
                            .inputs
                            .iter()
                            .any(|i| i.field.as_deref().is_some_and(phase_scope))
                        || ir.outputs.iter().any(|output| {
                            ir.rules
                                .iter()
                                .filter_map(|rule| rule.get(&output.id))
                                .any(|source| phase_scope(source))
                        })
                        || ir
                            .inputs
                            .iter()
                            .any(|i| i.field.as_deref().is_none_or(str::is_empty))
                            && ir.rules.iter().any(|r| r.values().any(|v| v.contains('$')))
                        || ir
                            .inputs
                            .iter()
                            .any(|i| ir.outputs.iter().any(|o| o.id == i.id))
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
                    return Storage::Retained
                }
                BlockKind::Match(ir)
                    if ir
                        .arms
                        .iter()
                        .enumerate()
                        .any(|(i, a)| ir.arms[..i].iter().any(|b| a.id == b.id)) =>
                {
                    return Storage::Retained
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
                return Storage::Retained;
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
                for program in &programs {
                    let Some(names) = program.local_assignments() else {
                        return Storage::Retained;
                    };
                    temporaries.extend(names);
                }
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
                    return Storage::Retained;
                }
            }
            if escapes
                && reads.is_some_and(|rs| {
                    rs.iter()
                        .any(|r| !artifact.input_schema.date_property(&r.path) && aliases(&r.path))
                })
            {
                return Storage::Retained;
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
                    return Storage::Retained;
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
                        return Storage::Retained;
                    }
                }
            }
        }
        if temporaries.is_empty() {
            return Storage::Columns;
        }
        if temporaries.into_iter().any(|name| {
            artifact.input_schema.anchor(name)
                || writes.iter().any(|path| DotPath::overlaps(path, name))
                || self.plans.iter().any(|plan| {
                    Rooted::programs(plan)
                        .is_none_or(|programs| programs.iter().any(|p| p.observes_local(name)))
                })
        }) {
            Storage::Retained
        } else if self.plans.iter().any(|plan| plan.iteration.is_some()) {
            // A single parent can still supply an entire vector of members.
            Storage::Columns
        } else {
            Storage::RowLocals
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
        let mut errors = Vec::with_capacity(rows);
        let mut values = Vec::with_capacity(rows);
        let texts = DateTexts::remembered(input.context.timezone());
        // Typed column rows own the objects reconstructed by row(). Native
        // Any columns and row adapters may still refer to caller-owned data.
        let borrowed = input.originals.is_some()
            || input
                .columns
                .iter()
                .any(|(_, column)| borrows_objects(column.values));
        if borrowed {
            crate::compiled::census::Census::movement("policy detached records", rows, 0);
        }
        for row in 0..rows {
            let mut req = request(row);
            if borrowed {
                req.input = req.input.deep_clone();
            }
            match artifact.stored(&req, &texts, false, validated) {
                Ok((store, _)) => {
                    values.push(store);
                    errors.push(None);
                }
                Err(error) => {
                    errors.push(Some(error));
                    values.push(Variable::Null);
                }
            }
        }
        let rendered = self.run_receivers(
            artifact,
            entry,
            input.context,
            tracing,
            &values,
            &mut errors,
        );
        for (value, error) in values.iter_mut().zip(&errors) {
            if error.is_some() {
                *value = Variable::Null;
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

    /// A single object with private expression locals already has row
    /// storage. A transpose would still require a scope for the only lane.
    /// Use the same bytecode and receiver kernels as retained batches.
    pub(in crate::compiled::policy) fn receiver(
        &self,
        artifact: &Artifact,
        request: &EvaluateRequest,
        context: &EvaluationContext,
        extras: bool,
    ) -> Result<EvaluationResult, EvaluationError> {
        let start = std::time::Instant::now();
        let texts = DateTexts::remembered(context.timezone());
        let request = EvaluateRequest {
            input: request.input.deep_clone(),
            ..request.clone()
        };
        crate::compiled::census::Census::movement("policy detached records", 1, 0);
        let (output, _) = artifact.stored(&request, &texts, false, true)?;
        let mut errors = [None];
        let mut rendered = self.run_receivers(
            artifact,
            &request.policy_path,
            context,
            request.trace.then_some(&Tracing {
                extras,
                traced: &|_| true,
            }),
            std::slice::from_ref(&output),
            &mut errors,
        );
        if let [Some(error)] = errors {
            return Err(error);
        }
        Ok(EvaluationResult {
            output,
            duration: start.elapsed(),
            trace: rendered.traces.pop().flatten(),
        })
    }

    fn run_receivers(
        &self,
        artifact: &Artifact,
        entry: &Arc<str>,
        context: &EvaluationContext,
        tracing: Option<&Tracing>,
        values: &[Variable],
        errors: &mut [Option<EvaluationError>],
    ) -> Rendered {
        // Record execution has its own expression sites and draw order.
        // Share only programs, never the isolate or the row context.
        let programs = self.record_programs.get_or_init(|| {
            use crate::workspace::types::ExpressionKind;

            let mut programs = zen_expression::lane::Programs::new();
            for (rule, plan) in self.blocks.rules.iter().zip(&self.plans) {
                match (&rule.kind, plan.native()) {
                    (BlockKind::Expression(ir), Some(Native::Expression { program, .. })) => {
                        programs.insert_compiled(ir.value.clone(), program);
                    }
                    (_, Some(Native::Assertion { ir, conditions })) => {
                        for (condition, program) in ir.conditions.iter().zip(conditions) {
                            programs.insert_compiled(condition.expression.clone(), program);
                        }
                    }
                    (
                        _,
                        Some(Native::Match {
                            ir,
                            conditions,
                            values,
                            ..
                        }),
                    ) => {
                        for ((arm, test), value) in ir.arms.iter().zip(conditions).zip(values) {
                            if let Some(program) = test {
                                programs.insert_compiled(arm.condition.clone(), program);
                            }
                            if let Some(program) = value {
                                programs.insert_compiled(arm.value.clone(), program);
                            }
                        }
                    }
                    _ => {
                        // Table profiles can rewrite both selectors and cells.
                        // A row session needs the original expressions.
                        for loc in rule.kind.expressions(&rule.id) {
                            let kind = match loc.kind {
                                ExpressionKind::Standard => {
                                    zen_expression::ExpressionKind::Standard
                                }
                                ExpressionKind::Unary => zen_expression::ExpressionKind::Unary,
                            };
                            programs.insert(&loc.source, kind);
                        }
                        if let BlockKind::DecisionTable(table) = &rule.kind {
                            for input in &table.inputs {
                                if let Some(field) =
                                    input.field.as_ref().filter(|field| !field.is_empty())
                                {
                                    programs
                                        .insert(field, zen_expression::ExpressionKind::Standard);
                                }
                            }
                        }
                    }
                }
            }
            Arc::new(programs)
        });
        let isolate = RefCell::new(
            Isolate::new()
                .with_owned_lane()
                .with_lane_programs(programs.clone()),
        );
        let mut rendered = Rendered::default();
        let mut live = Live::new();
        let receivers = values
            .iter()
            .enumerate()
            .map(|(row, store)| {
                if errors[row].is_none() {
                    live.push(row);
                }
                let trace = tracing.filter(|t| (t.traced)(row));
                Receiver {
                    context: context.at(row),
                    pending: Vec::new(),
                    record: Record {
                        artifact,
                        store,
                        env: store.depth_clone(1),
                        entry,
                        trace: trace.is_some(),
                        extras: trace.is_some_and(|t| t.extras),
                        isolate: &isolate,
                        executions: Vec::new(),
                    },
                }
            })
            .collect();
        let mut batch = Batch {
            artifact,
            plan: self,
            receivers,
            errors,
        };
        vm::execute_sync(&mut batch, self.root.clone(), live)
            .expect("record instructions report errors per lane");
        if tracing.is_some() {
            for (row, receiver) in batch.receivers.into_iter().enumerate() {
                let record = receiver.record;
                let traced = record.trace && batch.errors[row].is_none();
                rendered
                    .stores
                    .push(traced.then(|| (*record.store).clone()));
                rendered.traces.push(traced.then(|| {
                    let executions: Vec<Execution> =
                        record.executions.into_iter().map(execution).collect();
                    let data = PolicyDocument {
                        executions: &executions,
                        evaluation: &crate::compiled::pinning::evaluation(&receiver.context),
                    };
                    PolicyTrace::V1(TraceDocument::new(data.write()))
                }));
            }
        }
        rendered
    }
}

fn borrows_objects(values: zen_expression::lane::Values<'_>) -> bool {
    use zen_expression::lane::Values;
    match values {
        Values::Any(_) => true,
        Values::List { child, .. } | Values::Dict { values: child, .. } => {
            borrows_objects(child.column().values)
        }
        Values::Struct { fields, .. } => fields
            .iter()
            .any(|(_, field)| borrows_objects(field.values)),
        _ => false,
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

/// Indexed receivers share one instruction pointer. A pending pick outlives
/// its selecting frame if the selected expression demands another writer.
struct Receiver<'a> {
    record: Record<'a>,
    context: zen_expression::context::EvaluationContext,
    pending: Vec<(u32, Selection)>,
}

struct Batch<'a> {
    artifact: &'a Artifact,
    plan: &'a PolicyPlan,
    receivers: SmallVec<[Receiver<'a>; 1]>,
    errors: &'a mut [Option<EvaluationError>],
}

struct Frame {
    segment: Arc<Segment>,
    rows: Live,
    member: Option<u32>,
}

impl Batch<'_> {
    fn select_block(&mut self, frame: &mut Frame, id: u32, select: &Selector<'_>) {
        let b = id as usize;
        let plan = self.plan;
        let owner = &plan.blocks.refs[b];
        let rule = &plan.blocks.rules[b];
        let member = frame
            .member
            .and_then(|i| plan.plans[i as usize].iteration.as_ref());
        frame.rows.retain(|row| {
            let row = *row;
            let receiver = &mut self.receivers[row];
            let record = &receiver.record;
            record
                .isolate
                .borrow_mut()
                .set_lane_context(receiver.context.clone());
            match record.select(owner, rule, member, Some(select)) {
                Ok(selection) => {
                    receiver.pending.push((id, selection));
                    true
                }
                Err(error) => {
                    self.errors[row] = Some(error.into());
                    false
                }
            }
        });
    }

    fn publish(&mut self, frame: &mut Frame, id: u32, selected: bool, publish: &Publisher<'_>) {
        let b = id as usize;
        let plan = self.plan;
        let owner = &plan.blocks.refs[b];
        let rule = &plan.blocks.rules[b];
        let member = frame
            .member
            .and_then(|i| plan.plans[i as usize].iteration.as_ref());
        frame.rows.retain(|row| {
            let row = *row;
            let receiver = &mut self.receivers[row];
            let record = &mut receiver.record;
            record
                .isolate
                .borrow_mut()
                .set_lane_context(receiver.context.clone());
            let selected = if selected {
                let (source, picked) = receiver.pending.pop().expect("commit without selection");
                debug_assert_eq!(source, id);
                Ok(picked)
            } else {
                record.select(owner, rule, member, None)
            };
            match selected.and_then(|selection| record.commit(owner, rule, selection, publish)) {
                Ok(()) => true,
                Err(error) => {
                    self.errors[row] = Some(error.into());
                    false
                }
            }
        });
    }
}

impl vm::Machine for Batch<'_> {
    type Target = Arc<Segment>;
    type Rows = Live;
    type Mark = ();
    type Frame = Frame;
    type Error = Infallible;

    fn activate(&mut self, segment: Self::Target, rows: Live) -> Result<Frame, Infallible> {
        crate::compiled::census::Census::movement("policy retained frame", rows.len(), 0);
        Ok(Frame {
            segment,
            rows,
            member: None,
        })
    }

    fn mark(&self, _: &Frame) {}

    fn live(&mut self, frame: &mut Frame, _: usize) -> bool {
        !frame.rows.is_empty()
    }

    fn code<'f>(&self, frame: &'f Frame) -> &'f Code {
        &frame.segment.code
    }

    fn finish(&mut self, _: Frame) -> Result<(), Infallible> {
        Ok(())
    }

    fn branch(&mut self, frame: Frame, edges: &mut Edges<Self>) -> Result<(), Infallible> {
        let segment = frame.segment;
        let block = segment.branch();
        let reads = self.artifact.read_plans.get(&self.plan.blocks.refs[block]);
        super::bytecode::route(
            &segment,
            self.plan,
            frame.rows,
            edges,
            |_| None,
            |row| {
                let (at, selection) = self.receivers[row].pending.last().expect("selected branch");
                debug_assert_eq!(*at as usize, block);
                segment.targets(&self.plan.blocks, &selection.reads(reads))
            },
        );
        Ok(())
    }

    fn enter(&mut self, frame: &mut Frame, id: u32) -> Result<(), Infallible> {
        debug_assert!(frame.member.is_none());
        frame.member = Some(id);
        Ok(())
    }

    fn leave(&mut self, frame: &mut Frame, id: u32) -> Result<(), Infallible> {
        debug_assert_eq!(frame.member, Some(id));
        frame.member = None;
        Ok(())
    }

    fn compute(&mut self, frame: &mut Frame, id: u32) -> Result<(), Infallible> {
        let rule = &self.plan.blocks.rules[id as usize];
        self.publish(frame, id, false, &|cx, _| rule.execute(cx));
        Ok(())
    }

    fn assert(&mut self, frame: &mut Frame, id: u32) -> Result<(), Infallible> {
        let rule = &self.plan.blocks.rules[id as usize];
        self.publish(frame, id, false, &|cx, _| rule.execute(cx));
        Ok(())
    }

    fn lookup(&mut self, frame: &mut Frame, id: u32) -> Result<(), Infallible> {
        let BlockKind::DecisionTable(table) = &self.plan.blocks.rules[id as usize].kind else {
            unreachable!("non-table lookup")
        };
        self.select_block(frame, id, &|cx| table.select(cx).map(Pick::Table));
        Ok(())
    }

    fn match_arm(&mut self, frame: &mut Frame, id: u32) -> Result<(), Infallible> {
        let BlockKind::Match(arms) = &self.plan.blocks.rules[id as usize].kind else {
            unreachable!("non-match selection")
        };
        self.select_block(frame, id, &|cx| arms.select(cx).map(Pick::Match));
        Ok(())
    }

    fn write(&mut self, frame: &mut Frame, id: u32) -> Result<(), Infallible> {
        let BlockKind::DecisionTable(table) = &self.plan.blocks.rules[id as usize].kind else {
            unreachable!("non-table cell write")
        };
        self.publish(frame, id, true, &|cx, choice| match choice {
            Pick::Table(picked) => table.commit(cx, picked),
            _ => unreachable!("missing table selection"),
        });
        Ok(())
    }

    fn commit(&mut self, frame: &mut Frame, id: u32) -> Result<(), Infallible> {
        let BlockKind::Match(arms) = &self.plan.blocks.rules[id as usize].kind else {
            unreachable!("non-match arm commit")
        };
        self.publish(frame, id, true, &|cx, choice| match choice {
            Pick::Match(selected) => arms.commit(cx, selected),
            _ => unreachable!("missing selected arm"),
        });
        Ok(())
    }
}
