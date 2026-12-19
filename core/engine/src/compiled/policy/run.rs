//! Request adapters for the closed physical program. Validate before making
//! the runtime selection so rejected inputs cannot consume draws or publish.
use super::artifact::Artifact;
use super::validator::DateTexts;
use super::{Key, PolicyPlan};
use crate::compiled::diagnostics::Paths;
use crate::compiled::input::{self, Input, Selection};
use crate::compiled::leaf::{Bits, Dated, Leaf};
use crate::compiled::runtime::{self, Data, Options};
use crate::compiled::trace::PolicyTrace;
use crate::compiled::{ColumnarOutput, OutputColumn};
use crate::workspace::{EvaluateRequest, EvaluationError, EvaluationResult};
use std::rc::Rc;
use std::time::Instant;
use zen_expression::context::EvaluationContext;
use zen_expression::lane::Columns;
use zen_expression::Variable;

struct ResultRows<'a> {
    data: Data<'a>,
    errors: Vec<Option<EvaluationError>>,
    traces: Vec<Option<PolicyTrace>>,
    paths: Paths,
}

impl PolicyPlan {
    pub(super) fn requests(
        &self,
        artifact: &Artifact,
        requests: &[EvaluateRequest],
        context: &EvaluationContext,
        enhanced: bool,
    ) -> Vec<Result<EvaluationResult, EvaluationError>> {
        let Some(first) = requests.first() else {
            return Vec::new();
        };
        let start = Instant::now();
        let originals: Vec<_> = requests.iter().map(|r| r.input.shallow_clone()).collect();
        let fields = input::policy(&originals);
        let columns = fields.columns();
        let ResultRows {
            data,
            errors,
            mut traces,
            ..
        } = self.evaluate(
            artifact,
            &first.policy_path,
            &first.goals,
            Input::rows(&columns, &originals, context),
            Options {
                trace: first.trace,
                enhanced,
                ..Options::default()
            },
        );
        let duration = start.elapsed();
        errors
            .into_iter()
            .enumerate()
            .map(|(i, error)| {
                if let Some(error) = error {
                    return Err(error);
                }
                Ok(EvaluationResult {
                    output: match originals[i] {
                        Variable::Null => Variable::Null,
                        _ => data.row(i),
                    },
                    trace: traces.get_mut(i).and_then(Option::take),
                    duration,
                })
            })
            .collect()
    }

    pub(super) fn evaluate_columns<'a>(
        &self,
        artifact: &Artifact,
        entry: &Key,
        goals: &[Key],
        columns: &Columns<'a>,
        context: &EvaluationContext,
        traced: bool,
    ) -> (ColumnarOutput<'a>, Vec<Option<PolicyTrace>>) {
        let resolved = columns.resolved();
        let columns = resolved.as_ref().unwrap_or(columns);
        let options = Options {
            trace: traced,
            ..Options::default()
        };
        if let Some(parts) = runtime::tiles(columns, context) {
            let mut outputs = Vec::new();
            let mut traces = Vec::new();
            for (tile, selection) in parts {
                let input = Input::native(&tile, &selection.context);
                let (output, mut rendered) = self.tile(artifact, entry, goals, input, options);
                outputs.push(output);
                traces.append(&mut rendered);
            }
            return (ColumnarOutput::concatenate(outputs), traces);
        }
        self.tile(
            artifact,
            entry,
            goals,
            Input::native(columns, context),
            options,
        )
    }

    pub(super) fn tile<'a>(
        &self,
        artifact: &Artifact,
        entry: &Key,
        goals: &[Key],
        input: Input<'a, '_, '_>,
        options: Options,
    ) -> (ColumnarOutput<'a>, Vec<Option<PolicyTrace>>) {
        let ResultRows {
            data,
            errors,
            traces,
            paths,
        } = self.evaluate(artifact, entry, goals, input, options);
        let output = ColumnarOutput {
            rows: data.rows,
            columns: data
                .fields
                .into_iter()
                .map(|(key, leaf)| (OutputColumn::path(key), OutputColumn::exact(leaf)))
                .collect(),
            errors: errors
                .into_iter()
                .map(|e| e.map(|e| Rc::new(crate::EvaluationError::Policy(e))))
                .collect(),
            paths,
            traces: None,
        };
        (output, traces)
    }

    fn evaluate<'a>(
        &self,
        artifact: &Artifact,
        entry: &Key,
        goals: &[Key],
        input: Input<'a, '_, '_>,
        options: Options,
    ) -> ResultRows<'a> {
        let rows = input.columns.rows;
        let mut output = ResultRows {
            data: Data::empty(rows),
            errors: (0..rows).map(|_| None).collect(),
            traces: if options.trace {
                vec![None; rows]
            } else {
                Vec::new()
            },
            paths: Paths::default(),
        };
        let validated = Validated::new(
            artifact,
            entry,
            goals,
            input,
            &self.derived_dates,
            &mut output.errors,
        );
        if validated.live.rows.is_empty() {
            return output;
        }
        let Validated { data, live, hidden } = validated;
        let mut run = self.program.run_sync(0, data, &live.context, options);
        output.paths = Paths {
            laned: run.laned,
            hosted: run.hosted,
        };
        for (local, failure) in run.failures.into_iter().enumerate() {
            let row = live.rows[local];
            // Compiled policy errors identify the failed expression. Only
            // successful requests publish a compact execution document.
            if let Some(failure) = failure {
                output.errors[row] = Some(self.failure(failure));
            } else if options.trace {
                output.traces[row] = Some(self.trace(
                    artifact,
                    entry,
                    &run.events[local],
                    &live.context.at(local),
                    options.enhanced,
                ));
            }
        }
        for (name, nulls) in hidden {
            let value = run.data.read(&name);
            let mut present = Vec::with_capacity(value.len());
            let values = (0..value.len())
                .map(|row| {
                    let hidden = Bits::get(&nulls, row);
                    present.push(hidden || value.present_at(row));
                    if hidden {
                        Variable::Null
                    } else {
                        value.get(row)
                    }
                })
                .collect();
            let mask = Bits::of(value.len(), |row| present[row]).into();
            run.data.write(name, Leaf::masked(Leaf::Any(values), &mask));
        }
        output.data.scatter(&live.rows, run.data);
        output
    }
}

struct Validated<'a> {
    data: Data<'a>,
    live: Selection,
    hidden: Vec<(Key, Vec<u64>)>,
}

impl<'a> Validated<'a> {
    fn new(
        artifact: &Artifact,
        entry: &Key,
        goals: &[Key],
        input: Input<'a, '_, '_>,
        derived_dates: &[Key],
        errors: &mut [Option<EvaluationError>],
    ) -> Self {
        let columns = input.columns;
        let schema = &artifact.input_schema;
        let texts = Rc::new(DateTexts::remembered(input.context.timezone()));
        let mut data = Data::input(columns);
        let whole = data.fields.iter().any(|(name, _)| name.is_empty());
        let references = !artifact.reference_fields.is_empty();
        let sure = if whole || references {
            None
        } else {
            artifact.sure(columns, goals, true, false, false)
        };
        let mut valid = Vec::with_capacity(columns.rows);
        let mut stores = Vec::new();
        for (row, error) in errors.iter_mut().enumerate() {
            if !sure.as_ref().is_some_and(|sure| sure[row]) {
                let request = EvaluateRequest {
                    policy_path: entry.clone(),
                    goals: goals.to_vec(),
                    input: input.row(row),
                    trace: false,
                };
                match artifact.validated(&request, &texts) {
                    Ok(store) => {
                        if references || whole {
                            stores.push(store);
                        }
                    }
                    Err(failure) => {
                        *error = Some(failure);
                        continue;
                    }
                }
            }
            valid.push(row);
        }
        let live = Selection::new(valid, input.context);
        data = data.pick(&live.rows);
        if whole {
            data = Data::whole(stores);
        } else {
            if schema.has_dates() {
                for (name, leaf) in &mut data.fields {
                    if let Some(at) = schema.dates_at(name) {
                        *leaf = Dated::leaf(leaf.clone(), data.rows, schema.dating(at, &texts));
                    }
                }
            }
            if references {
                // Reference columns and their pools must use exactly the same
                // handles. Leave unrelated columns in their original layout.
                let mut paths = Vec::<Key>::new();
                for field in &artifact.reference_fields {
                    for key in [&field.path, &field.target] {
                        // Preserve an opaque receiver intact. When the field
                        // is already separate, hydration must not collapse
                        // its siblings into the same mutable object.
                        let path = data
                            .fields
                            .iter()
                            .find(|(name, _)| zen_types::path::DotPath::within(key, name))
                            .map_or(key, |(name, _)| name);
                        if !paths.contains(path) {
                            paths.push(path.clone());
                        }
                    }
                }
                for root in paths {
                    let mut mask = vec![0; data.rows.div_ceil(64)];
                    let values = stores
                        .iter()
                        .enumerate()
                        .map(|(row, store)| {
                            let Some(value) = store.dot(root.as_ref()) else {
                                return Variable::Null;
                            };
                            Bits::on(&mut mask, row);
                            value
                        })
                        .collect();
                    if !Bits::none(&mask) {
                        data.write(root, Leaf::masked(Leaf::Any(values), &mask.into()));
                    }
                }
            }
        }
        // Declared date entities support derived fallback fields even for
        // explicit null inputs. Their public value remains the original null.
        let mut hidden = Vec::new();
        if !derived_dates.is_empty() {
            for (name, leaf) in &mut data.fields {
                if !derived_dates.contains(name) {
                    continue;
                }
                let nulls = Bits::of(data.rows, |i| leaf.present_at(i) && leaf.null(i));
                if !Bits::none(&nulls) {
                    let keep = Bits::of(data.rows, |i| leaf.present_at(i) && !Bits::get(&nulls, i));
                    *leaf = Leaf::masked(leaf.clone(), &keep.into());
                    hidden.push((name.clone(), nulls));
                }
            }
        }
        Self { data, live, hidden }
    }
}
