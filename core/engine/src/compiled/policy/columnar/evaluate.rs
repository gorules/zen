use super::output::output;
use super::trace::{Cx, Recorder, Render, Rendered};
use super::{ByBlock, Fallback, Pass, Sheet};
use crate::compiled::census::Census;
use crate::compiled::diagnostics::Paths;
use crate::compiled::input::{self, Input, Selection};
use crate::compiled::policy::artifact::{Artifact as EvalArtifact, Iteration};
use crate::compiled::policy::entity::Entity;
use crate::compiled::policy::layout;
use crate::compiled::policy::validator::DateTexts;
use crate::compiled::policy::{Failures, PolicyPlan, Rows};
use crate::compiled::shred::Shred;
use crate::compiled::trace::{PolicyTrace, Tracing};
use crate::compiled::ColumnarOutput;
use crate::workspace::{EvaluateRequest, EvaluationError};
use std::cell::OnceCell;
use std::sync::Arc;
use zen_expression::context::EvaluationContext;
use zen_expression::lane::Columns;
use zen_expression::Variable;

impl PolicyPlan {
    pub(super) fn safe(&self, artifact: &EvalArtifact) -> &[Iteration] {
        self.safe.get_or_init(|| {
            let mut found: Vec<Iteration> = Vec::new();
            for (name, path, owner) in self.flats().filter_map(|plan| plan.iteration.as_ref()) {
                if !found.iter().any(|(_, p, _)| p == path) {
                    found.push((name.clone(), path.clone(), owner.clone()));
                }
            }
            found.retain(|(name, path, _)| {
                self.members_safe(name, path) && self.readers_safe(artifact, path)
            });
            found
        })
    }

    fn entities<'a>(
        &self,
        artifact: &EvalArtifact,
        sheet: &mut Sheet<'a>,
        columns: &Columns<'a>,
    ) -> Vec<Entity<'a>> {
        self.safe(artifact)
            .iter()
            .filter_map(|(name, path, owner)| {
                // A conflicting imported model may declare the same path as a
                // scalar date. Follow the schema used for input validation.
                if artifact.input_schema.date_property(path) {
                    return None;
                }
                let (name, path, owner) = (name.clone(), path.clone(), owner.clone());
                let listed = sheet
                    .entries
                    .iter()
                    .position(|e| e.input && e.path == path)
                    .and_then(|entry| {
                        let column = columns.get(entry)?.1;
                        Entity::new(name.clone(), path.clone(), owner.clone(), entry, column)
                            .or_else(|| {
                                Shred::entity(&column, sheet.rows).map(|shred| {
                                    Entity::shredded(
                                        name.clone(),
                                        path.clone(),
                                        owner.clone(),
                                        entry,
                                        shred,
                                    )
                                })
                            })
                    });
                let entity = match listed {
                    Some(mut entity) => {
                        let objects = sheet.unlisted(&path);
                        if !objects.is_empty() {
                            let mut hosted = entity.hosted.as_deref().unwrap_or_default().to_vec();
                            hosted.extend(objects);
                            hosted.sort_unstable();
                            hosted.dedup();
                            entity.hosted = Some(hosted.into());
                        }
                        entity
                    }
                    None => {
                        let (entry, single) = sheet.gathered(&path)?;
                        let column = sheet.entries[entry].leaf.column();
                        let shred = Shred::entity(&column, sheet.rows)?;
                        let mut entity = Entity::shredded(name, path.clone(), owner, entry, shred);
                        entity.single = Some(single.into());
                        entity
                    }
                };
                Some(entity)
            })
            .collect()
    }

    fn absent(&self, artifact: &EvalArtifact, sheet: &Sheet) -> Vec<Arc<str>> {
        let missing = |path: &str| {
            !sheet
                .entries
                .iter()
                .any(|e| match Sheet::related(&e.path, path) {
                    Some(std::cmp::Ordering::Less) => {
                        let rest = &path[e.path.len() + 1..];
                        (0..sheet.rows).any(|row| {
                            e.leaf
                                .get(row)
                                .dot(rest)
                                .is_some_and(|value| !matches!(value, Variable::Null))
                        })
                    }
                    related => related.is_some(),
                })
                && !sheet.refs.iter().any(|r| Sheet::related(r, path).is_some())
                && self.flats().enumerate().all(|(block, plan)| {
                    plan.iteration.is_some()
                        || !self
                            .rule(block)
                            .kind
                            .write_sites()
                            .iter()
                            .any(|site| Sheet::related(&site.path, path).is_some())
                })
        };
        let mut absent: Vec<Arc<str>> = Vec::new();
        for (_, path, _) in self.flats().filter_map(|plan| plan.iteration.as_ref()) {
            if !absent.contains(path)
                && (missing(path) || artifact.input_schema.date_property(path))
            {
                absent.push(path.clone());
            }
        }
        absent
    }

    #[cold]
    fn unentitied(&self, artifact: &EvalArtifact, sheet: &Sheet) {
        let safe = self.safe(artifact);
        let mut seen: Vec<&Arc<str>> = Vec::new();
        for (name, path, _) in self.flats().filter_map(|plan| plan.iteration.as_ref()) {
            if seen.contains(&path) || sheet.entities.iter().any(|e| e.path == *path) {
                continue;
            }
            seen.push(path);
            let why = if !safe.iter().any(|(_, p, _)| p == path) {
                match (
                    self.members_safe(name, path),
                    self.readers_safe(artifact, path),
                ) {
                    (false, _) => "members not safe",
                    (_, false) => "readers not safe",
                    _ => "?",
                }
            } else {
                match sheet
                    .entries
                    .iter()
                    .position(|e| e.input && e.path == *path)
                {
                    None if sheet.entries.iter().any(|e| {
                        Sheet::related(&e.path, path) == Some(std::cmp::Ordering::Greater)
                    }) =>
                    {
                        "path is an object of columns"
                    }
                    None => "no input column",
                    Some(_) => "nested columns or unshreddable list",
                }
            };
            Census::record(format!("policy no entity | {why}"), 0, 0);
        }
    }

    #[cold]
    fn refusals(&self) {
        for (block, plan) in self.flats().enumerate() {
            if let (Some(why), None) = (plan.refused(), &plan.table) {
                let table = match &self.rule(block).kind {
                    crate::policy::blocks::BlockKind::DecisionTable(ir) => {
                        crate::compiled::table::Table::compile(
                            crate::compiled::table::TableIr::policy(ir),
                        )
                        .err()
                    }
                    _ => None,
                };
                Census::record(
                    format!(
                        "policy block refused | {} | {why} | {}",
                        self.rule(block).id,
                        table.unwrap_or_default()
                    ),
                    0,
                    0,
                );
            }
        }
    }

    fn members_safe(&self, name: &str, path: &str) -> bool {
        let prefix = format!("{name}.");
        self.flats().enumerate().all(|(block, plan)| {
            let Some((_, own, _)) = &plan.iteration else {
                return true;
            };
            if Sheet::related(own, path) == Some(std::cmp::Ordering::Greater) {
                return false;
            }
            if own.as_ref() != path {
                return true;
            }
            if plan.native().is_none() && plan.table.is_none() {
                return self.rule(block).kind.write_sites().iter().all(|site| {
                    site.path
                        .strip_prefix(prefix.as_str())
                        .is_some_and(|f| !f.is_empty())
                });
            }
            let Some((_, keys)) = Pass::block(self, block) else {
                return false;
            };
            keys.iter().all(|key| {
                key.is_empty()
                    || key
                        .strip_prefix(prefix.as_str())
                        .is_some_and(|f| !f.is_empty())
            })
        })
    }

    pub(super) fn readers_safe(&self, artifact: &EvalArtifact, path: &str) -> bool {
        (0..self.blocks.rules.len()).all(|block| {
            let rule = self.rule(block);
            if self
                .flat(block)
                .iteration
                .as_ref()
                .is_some_and(|(_, own, _)| own.as_ref() == path)
            {
                return true;
            }
            let writes = rule
                .kind
                .write_sites()
                .iter()
                .any(|site| Sheet::related(&site.path, path).is_some());
            let reads = artifact
                .reads
                .get(&self.blocks.refs[block])
                .map_or(Vec::new(), |reads| {
                    reads
                        .iter()
                        .filter_map(|read| Sheet::related(&read.path, path))
                        .collect::<Vec<_>>()
                });
            if writes {
                return false;
            }
            reads.is_empty()
                || matches!(
                    (
                        self.flat(block).native(),
                        &self.flat(block).table,
                        &self.flat(block).iteration
                    ),
                    (Some(_), _, None) | (None, Some(_), None)
                )
                || (self.flat(block).iteration.is_some()
                    && (self.flat(block).native().is_some() || self.flat(block).table.is_some()))
        })
    }

    pub(crate) fn evaluate_columns<'a>(
        &self,
        artifact: &EvalArtifact,
        policy_path: &Arc<str>,
        goals: &[Arc<str>],
        columns: &'a Columns<'a>,
        context: &EvaluationContext,
        traced: bool,
    ) -> (ColumnarOutput<'a>, Vec<Option<PolicyTrace>>) {
        let resolved = columns.resolved();
        let columns = resolved.as_ref().unwrap_or(columns);
        // Retained records already have independent row layouts. Partitioning
        // and projecting them would just rebuild each record before execution.
        if columns.rows != 0 && !self.needs_records(artifact) && layout::irregular(self, columns) {
            return self.evaluate_layouts(artifact, policy_path, goals, columns, context, traced);
        }
        if let Some(tiles) = crate::compiled::vm::tiles(columns, context) {
            let mut parts = Vec::new();
            let mut observations = Vec::new();
            for (tile, selection) in tiles {
                let (output, mut traces) = self.execute_tile(
                    artifact,
                    policy_path,
                    goals,
                    &tile,
                    &selection.context,
                    traced,
                );
                if traced {
                    traces.resize_with(tile.rows, || None);
                    observations.append(&mut traces);
                }
                parts.push(output);
            }
            return (ColumnarOutput::concatenate(parts), observations);
        }
        self.execute_tile(artifact, policy_path, goals, columns, context, traced)
    }

    fn execute_tile<'a>(
        &self,
        artifact: &EvalArtifact,
        policy_path: &Arc<str>,
        goals: &[Arc<str>],
        columns: &Columns<'a>,
        context: &EvaluationContext,
        traced: bool,
    ) -> (ColumnarOutput<'a>, Vec<Option<PolicyTrace>>) {
        let uniform = |_| traced;
        let tracing = traced.then_some(Tracing {
            extras: false,
            traced: &uniform,
        });
        let (mut output, rendered) = self.evaluate_shredded(
            artifact,
            policy_path,
            goals,
            Input::native(columns, context),
            false,
            tracing,
        );
        output.errors.resize_with(output.rows, || None);
        (output, rendered.traces.into_vec())
    }

    fn evaluate_layouts<'a>(
        &self,
        artifact: &EvalArtifact,
        policy_path: &Arc<str>,
        goals: &[Arc<str>],
        columns: &Columns,
        context: &EvaluationContext,
        traced: bool,
    ) -> (ColumnarOutput<'a>, Vec<Option<PolicyTrace>>) {
        use crate::compiled::shred::Shredder;
        let rows = columns.rows;
        let fallback = (!layout::projectable(columns)).then(|| {
            Census::movement(
                "policy layout rows",
                rows,
                rows * std::mem::size_of::<Variable>(),
            );
            (0..rows).map(|row| columns.row(row)).collect::<Vec<_>>()
        });
        let groups = match &fallback {
            Some(inputs) => layout::groups(inputs.iter()),
            None => layout::selections(columns),
        };
        let mut shredder = Shredder::new(rows);
        let mut errors = vec![None; rows];
        let mut traces: Vec<_> = (0..if traced { rows } else { 0 }).map(|_| None).collect();
        let mut paths = Paths::default();
        for members in groups {
            let selection = Selection::new(members, context);
            let rows = &selection.rows;
            let (picked, shelved, projected);
            let group_columns;
            let input = match &fallback {
                Some(inputs) => {
                    picked = rows
                        .iter()
                        .map(|&row| inputs[row].clone())
                        .collect::<Vec<_>>();
                    shelved = input::policy(&picked);
                    group_columns = shelved.columns();
                    Input::rows(&group_columns, &picked, &shelved, &selection.context)
                }
                None => {
                    projected = layout::Projection::new(columns, rows);
                    group_columns = projected.columns();
                    Input::native(&group_columns, &selection.context)
                }
            };
            let (mut out, rendered) = self.evaluate_shredded(
                artifact,
                policy_path,
                goals,
                input,
                false,
                traced.then_some(Tracing {
                    extras: false,
                    traced: &|_| true,
                }),
            );
            shredder.scatter(&out, rows);
            paths.laned += out.paths.laned;
            paths.hosted += out.paths.hosted;
            let mut rendered = rendered.traces.into_iter();
            for (at, &row) in rows.iter().enumerate() {
                errors[row] = out.errors.get_mut(at).and_then(Option::take);
                if traced {
                    traces[row] = rendered.next().flatten();
                }
            }
        }
        (
            ColumnarOutput {
                rows,
                columns: shredder.exact(),
                errors,
                paths,
                traces: None,
            },
            traces,
        )
    }

    pub(in crate::compiled::policy) fn evaluate_shredded<'a>(
        &self,
        artifact: &EvalArtifact,
        policy_path: &Arc<str>,
        goals: &[Arc<str>],
        input: Input<'a, '_, '_>,
        validated: bool,
        tracing: Option<Tracing>,
    ) -> (ColumnarOutput<'a>, Rendered) {
        let Input {
            columns,
            shelved,
            context,
            ..
        } = input;
        let rows = columns.rows;
        let rooted = input.originals.is_some();
        let request = |row: usize| EvaluateRequest {
            policy_path: policy_path.clone(),
            input: input.row(row),
            goals: goals.to_vec(),
            trace: false,
        };
        let records = || {
            self.records(
                artifact,
                policy_path,
                &request,
                &input,
                validated,
                tracing.as_ref(),
            )
        };
        if self.needs_records(artifact) || columns.iter().any(|(path, _)| path.is_empty()) {
            return records();
        }
        let unsupported = |why: &str| -> ColumnarOutput<'a> {
            let reason: Arc<str> = Arc::from(why);
            output(
                rows,
                Vec::new(),
                (0..rows)
                    .map(|_| Some(EvaluationError::Unsupported(reason.clone())))
                    .collect(),
                Paths::default(),
            )
        };
        let Some(mut sheet) = Sheet::new(columns, self.blocks.refs.len(), shelved) else {
            return match columns.iter().any(|(path, _)| path.is_empty()) {
                true => (unsupported("input is not an object"), Rendered::default()),
                false => (
                    unsupported("input has nested list columns"),
                    Rendered::default(),
                ),
            };
        };
        let mut errors = Failures::new(rows);
        self.spread(artifact, &mut sheet, columns);
        sheet.entities = self.entities(artifact, &mut sheet, columns);
        if columns.iter().any(|(key, column)| {
            use zen_expression::lane::Values;
            let member = self
                .plans
                .iter()
                .filter_map(|p| p.iteration.as_ref())
                .any(|(_, path, _)| *key == path.as_ref());
            if !matches!(column.values, Values::Any(_)) {
                return member
                    && !matches!(
                        column.values,
                        Values::Struct { .. }
                            | Values::List {
                                child: zen_expression::lane::Dictionary::Column(_),
                                ..
                            }
                    )
                    && !artifact
                        .reference_fields
                        .iter()
                        .any(|f| f.path.as_ref() == *key);
            }
            let parent = artifact
                .reference_fields
                .iter()
                .any(|f| zen_types::path::DotPath::under(&f.path, key));
            (member || parent)
                && (0..rows).any(|row| {
                    let invalid = |v: &Variable| {
                        v.as_object().is_some_and(|o| {
                            o.borrow()
                                .keys()
                                .any(|k| !zen_types::path::DotPath::plain(k.as_ref()))
                        })
                    };
                    let value = column.variable(row);
                    match &value {
                        Variable::Array(items) => items.borrow().iter().any(|v| {
                            invalid(v) || !matches!(v, Variable::Object(_) | Variable::Null)
                        }),
                        Variable::Object(_) => invalid(&value),
                        Variable::Null => false,
                        _ => member,
                    }
                })
        }) {
            return records();
        }
        let unresolved = self.references(artifact, &mut sheet, columns, context.timezone());
        if !artifact.reference_fields.is_empty() && unresolved.is_none() {
            return records();
        }
        if Census::on() {
            self.unentitied(artifact, &sheet);
            self.refusals();
        }
        let absent = self.absent(artifact, &sheet);
        sheet.dates(&artifact.input_schema, context.timezone());
        let mut dated: Option<Vec<bool>> = None;
        let sure = match PolicyPlan::unhydrated(artifact) {
            true => None,
            false => Entity::sure(
                artifact,
                columns,
                &sheet.entities,
                goals,
                true,
                unresolved.is_some(),
                validated,
            ),
        }
        .map(|mut sure| {
            if let Some(unresolved) = &unresolved {
                sure.iter_mut()
                    .zip(unresolved)
                    .for_each(|(sure, missing)| *sure &= !missing);
            }
            if !sheet.links.is_empty() {
                artifact.probes(goals, |probe| sheet.reached(probe, &mut sure));
            }
            for entity in &sheet.entities {
                for &row in entity.hosted.as_deref().unwrap_or_default() {
                    sure[row] = false;
                }
            }
            sure
        });
        let texts = DateTexts::remembered(context.timezone());
        let suspects = (0..rows).filter(|&row| !sure.as_ref().is_some_and(|sure| sure[row]));
        for row in suspects {
            let req = request(row);
            let missing = unresolved.as_ref().is_some_and(|missing| missing[row]);
            let why = match artifact.stored(&req, &texts, false, validated) {
                Err(error) => {
                    errors.set(row, error);
                    None
                }
                Ok(_) if missing => Some("unresolved reference"),
                Ok((_, converted)) => (converted
                    && !dated.get_or_insert_with(|| sheet.dated())[row])
                    .then_some("date input not laid out in columns"),
            };
            if let Some(why) = why {
                errors.set(row, EvaluationError::Unsupported(Arc::from(why)));
            }
        }
        let base = sheet.entries.len();
        if rows > 0 && errors.all() {
            let output = output(
                rows,
                sheet.output(|_| false, rooted),
                errors.into_vec(),
                Paths::default(),
            );
            return (output, Rendered::default());
        }
        let live: super::Live = match errors.is_empty() {
            true => (0..rows).collect(),
            false => (0..rows).filter(|&row| errors.is_none(row)).collect(),
        };
        let mut runner = Self::RUNNER.with_borrow_mut(std::mem::take);
        let (sheet, errors, counts, facts) = {
            let runner = &mut runner;
            let mut pass = Pass {
                plan: self,
                step: self.root.clone(),
                artifact,
                sheet,
                runner,
                fallback: Fallback::new(smallvec::smallvec![false; rows]),
                arms: ByBlock::default(),
                state: Rows {
                    context: context.clone(),
                    failures: errors,
                },
                base,
                chosen: ByBlock::default(),
                members: ByBlock::default(),
                kin: Vec::new(),
                faults: Vec::new(),
                counts: Paths::default(),
                present: self.gates.iter().map(|_| OnceCell::new()).collect(),
                absent,
                listed: Vec::new(),
                evaluated: Vec::new(),
                trace: tracing
                    .as_ref()
                    .map(|tracing| {
                        Recorder::new(
                            tracing.extras,
                            self.blocks.rules.len(),
                            rows,
                            tracing.traced,
                        )
                    })
                    .map(Box::new),
                owners: self.owners.get_or_init(|| {
                    self.flats()
                        .map(|plan| plan.iteration.as_ref().map(|(_, path, _)| path.clone()))
                        .collect()
                }),
            };
            crate::compiled::vm::execute_sync(&mut pass, self.root.clone(), live)
                .expect("policy kernels report row errors in the frame");
            for &(row, why) in pass.fallback.reasons() {
                if pass.state.failures.is_none(row) {
                    pass.state
                        .failures
                        .set(row, EvaluationError::Unsupported(Arc::from(why)));
                }
            }
            let facts = pass.facts();
            (pass.sheet, pass.state.failures, pass.counts, facts)
        };
        Self::RUNNER.with_borrow_mut(|slot| *slot = runner);
        let columns = sheet.output(|row| errors.is_none(row), rooted);
        let output = output(rows, columns, errors.into_vec(), counts);
        let rendered = facts
            .zip(tracing)
            .map_or_else(Rendered::default, |(facts, tracing)| {
                let starts = facts.extras().then(|| {
                    (0..rows)
                        .map(|row| {
                            if !(tracing.traced)(row) {
                                return None;
                            }
                            artifact
                                .stored(&request(row), &texts, true, true)
                                .ok()
                                .map(|(store, _)| store)
                        })
                        .collect()
                });
                let cx = Cx {
                    plan: self,
                    artifact,
                    entry: policy_path,
                };
                let evaluation =
                    |row: usize| crate::compiled::pinning::evaluation(&context.at(row));
                let render = Render {
                    traced: tracing.traced,
                    evaluation: &evaluation,
                };
                facts.traces(&cx, &output, starts, &render)
            });
        (output, rendered)
    }
}
