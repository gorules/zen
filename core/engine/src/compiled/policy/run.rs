//! Request adapters for the closed physical program. Validate before making
//! the runtime selection so rejected inputs cannot consume draws or publish.
use super::artifact::Artifact;
use super::requirements::Checks;
use super::validator::{DateTexts, DatesAt, SchemaChecks};
use super::{Key, PolicyPlan};
use crate::compiled::census::Census;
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
    pub(super) fn requests<'r>(
        &self,
        artifact: &Artifact,
        requests: impl IntoIterator<Item = &'r EvaluateRequest>,
        context: &EvaluationContext,
        enhanced: bool,
    ) -> Vec<Result<EvaluationResult, EvaluationError>> {
        let mut requests = requests.into_iter();
        let Some(first) = requests.next() else {
            return Vec::new();
        };
        let start = Instant::now();
        let originals: Vec<_> = std::iter::once(first)
            .chain(requests)
            .map(|r| r.input.shallow_clone())
            .collect();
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
            Input::rows(&columns, &originals, context),
            Options {
                trace: first.trace || enhanced,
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
                        _ => data.materialize_row(i),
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
        columns: &Columns<'a>,
        context: &EvaluationContext,
        traced: bool,
    ) -> (ColumnarOutput<'a>, Vec<Option<PolicyTrace>>) {
        let options = Options {
            trace: traced,
            ..Options::default()
        };
        if let Some(parts) = runtime::tiles(columns, context) {
            let mut outputs = Vec::new();
            let mut traces = Vec::new();
            for (tile, selection) in parts {
                let input = Input::native(&tile, &selection.context);
                let (output, mut rendered) = self.tile(artifact, entry, input, options);
                outputs.push(output);
                traces.append(&mut rendered);
            }
            return (ColumnarOutput::concatenate(outputs), traces);
        }
        self.tile(artifact, entry, Input::native(columns, context), options)
    }

    pub(super) fn tile<'a>(
        &self,
        artifact: &Artifact,
        entry: &Key,
        input: Input<'a, '_, '_>,
        options: Options,
    ) -> (ColumnarOutput<'a>, Vec<Option<PolicyTrace>>) {
        let ResultRows {
            data,
            errors,
            traces,
            paths,
        } = self.evaluate(artifact, entry, input, options);
        let output = ColumnarOutput {
            rows: data.rows,
            columns: data
                .fields
                .into_iter()
                .map(|(key, leaf)| OutputColumn::field(key, leaf))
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
        if let Some(goal) = &self.inputs.unknown {
            for error in &mut output.errors {
                *error = Some(EvaluationError::GoalNotFound(goal.clone()));
            }
            return output;
        }
        let validated = self.validate(artifact, input, &mut output.errors);
        if validated.live.rows.is_empty() {
            return output;
        }
        let Validated {
            data,
            live,
            hidden,
            bindings,
        } = validated;
        let runtime::Run {
            mut data,
            failures,
            events,
            laned,
            hosted,
            ..
        } = self.program.run_with_references(
            runtime::Id::ROOT,
            data,
            &live.context,
            options,
            bindings.as_ref(),
        );
        output.paths = Paths { laned, hosted };
        for (local, failure) in failures.into_iter().enumerate() {
            let row = live.rows[local];
            // Compiled policy errors identify the failed expression. Only
            // successful requests publish a compact execution document.
            if let Some(failure) = failure {
                output.errors[row] = Some(self.failure(failure));
            } else if options.trace {
                output.traces[row] = Some(self.trace(
                    artifact,
                    entry,
                    events.row(local),
                    &live.context.at(local),
                    options.enhanced,
                ));
            }
        }
        // Policy documents already own their encoded trace. Release the
        // temporary views before testing whether a result can be moved.
        drop(events);
        for (name, nulls) in hidden {
            // Restore only the explicitly null dates. Keep every other
            // position in the original field, including absent members.
            let value = data.materialize_field(&name);
            let locations = (0..value.len())
                .map(|row| {
                    if Bits::get(&nulls, row) {
                        (1, 0)
                    } else {
                        (0, row)
                    }
                })
                .collect();
            data.write(name, Leaf::stitched(vec![value, Leaf::nulls(1)], locations));
        }
        // First isolate the selected payloads. Newly created pool item
        // shells can then escape together with all their repeated picks.
        if let Some(bindings) = bindings {
            data.isolate_output(&[]);
            bindings.publish(&mut data);
            output.data.scatter(&live.rows, data);
        } else {
            output.data.scatter(&live.rows, data);
            output.data.isolate_output(&[]);
        }
        output
    }
}

struct Validated<'a> {
    data: Data<'a>,
    live: Selection,
    hidden: Vec<(Key, Vec<u64>)>,
    bindings: Option<runtime::references::Bindings>,
}

// These positions index the executable fields *after* expansion and
// layering. Requirement and schema positions always address raw columns.
#[derive(Clone, Copy)]
struct Field(usize);

struct Admission {
    references: super::references::Bound,
    schema: SchemaChecks,
    requirements: Checks,
    layers: Box<[runtime::ColumnSlot]>,
}

pub(super) struct Layout {
    whole: bool,
    admission: Option<Admission>,
    dates: Vec<(Field, DatesAt)>,
    receivers: Vec<Key>,
    derived: Vec<Field>,
}

impl PolicyPlan {
    fn bind(
        &self,
        artifact: &Artifact,
        raw: &runtime::RawLayout<'_>,
        columns: &Columns<'_>,
        data: &Data<'_>,
    ) -> Layout {
        Census::domain("policy input layout bound", columns.len(), 0);
        let schema = &artifact.input_schema;
        let whole = data.fields.first_slot("").is_some();
        let admission = if whole {
            None
        } else {
            self.references.bind(raw, data).map(|references| {
                let layers = raw.layers();
                Admission {
                    schema: schema.bind(raw, columns, &references),
                    requirements: self.inputs.bind(raw, columns, &layers),
                    layers,
                    references,
                }
            })
        };
        let mut dates = Vec::new();
        let mut receivers = Vec::new();
        let mut derived = Vec::new();
        if !whole {
            if schema.has_dates() {
                for (i, (key, _)) in data.fields.iter().enumerate() {
                    if let Some(at) = schema.dates_at(key) {
                        dates.push((Field(i), at));
                    }
                }
            }
            for field in &artifact.reference_fields {
                for key in [&field.path, &field.target] {
                    // Keep opaque receivers intact. Separate reference
                    // fields must not pull their siblings into the write.
                    let path = data
                        .fields
                        .receiver(key)
                        .map_or(key, |slot| &data.fields[slot].0);
                    if !receivers.contains(path) {
                        receivers.push(path.clone());
                    }
                }
            }
            // Hydration may collapse a subtree and shift later fields.
            if receivers.is_empty() && !self.derived_dates.is_empty() {
                derived.extend(data.fields.iter().enumerate().filter_map(|(i, (key, _))| {
                    self.derived_dates.contains(key).then_some(Field(i))
                }));
            }
        }
        Census::domain("policy date positions bound", dates.len(), 0);
        Census::domain("policy reference roots bound", receivers.len(), 0);
        Layout {
            whole,
            admission,
            dates,
            receivers,
            derived,
        }
    }

    fn validate<'a>(
        &self,
        artifact: &Artifact,
        input: Input<'a, '_, '_>,
        errors: &mut [Option<EvaluationError>],
    ) -> Validated<'a> {
        let columns = input.columns;
        let schema = &artifact.input_schema;
        let timezone = input.context.timezone();
        let (mut data, layout) = self.layout.bind(input, self.inputs.nested, |raw, data| {
            self.bind(artifact, raw, columns, data)
        });
        Census::domain("policy input layout used", columns.rows, 0);
        let mut sure = smallvec::SmallVec::<[bool; 16]>::new();
        let selected = layout.admission.as_ref().and_then(|admission| {
            sure.resize(columns.rows, true);
            for slot in &admission.layers {
                let column = slot.read(columns);
                for (row, keep) in sure.iter_mut().enumerate() {
                    *keep &= !column.valid(row);
                }
            }
            let pools = schema.admit(&admission.schema, columns, timezone, &mut sure);
            self.inputs
                .admit(&admission.requirements, columns, &mut sure);
            let selected = admission
                .references
                .select(&self.references, &data, &mut sure, pools);
            if selected.is_none() {
                Census::domain("reference layout guard rejected", columns.rows, 0);
                sure.fill(false);
            }
            selected
        });
        let texts = DateTexts::remembered(timezone);
        let mut valid = Vec::with_capacity(columns.rows);
        let mut stores = Vec::new();
        let mut inspected = 0;
        let mut fallback = Vec::new();
        let mut aliases = Vec::new();
        for (row, error) in errors.iter_mut().enumerate() {
            if !sure.get(row).copied().unwrap_or(false) {
                inspected += 1;
                // Reuse the effective native masks, insertion ranks and
                // stored handles. Columns::row copies each Any separately,
                // severing aliases to paths outside the declared schema.
                let source = match input.originals {
                    Some(rows) => rows[row].clone(),
                    None if !layout.receivers.is_empty() => data.materialize_row(row),
                    None => input.row(row),
                };
                match self.inputs.validated(artifact, &source, &texts) {
                    Ok((store, edits)) => {
                        if layout.whole || !layout.receivers.is_empty() {
                            if !layout.whole {
                                fallback.push(valid.len());
                                aliases.push((valid.len(), edits));
                            }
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
        if inspected != 0 {
            Census::domain("policy rows inspected", inspected, 0);
        }
        let live = Selection::new(valid, input.context);
        let mut bindings = None;
        if layout.whole {
            data = Data::whole(stores);
        } else {
            if live.rows.len() != data.rows {
                data = data.pick(&live.rows);
            }
            runtime::InputEdits::install(&mut data, aliases);
            if !layout.dates.is_empty() {
                let texts = Rc::new(texts);
                for (Field(i), at) in &layout.dates {
                    let leaf = data.fields.leaf_mut(*i);
                    *leaf = Dated::leaf(leaf.clone(), data.rows, schema.dating(at.clone(), &texts));
                }
            }
            if let Some(selected) = selected {
                let partial = (inspected != 0).then_some(sure.as_slice());
                bindings = selected.bind(&self.references, &live.rows, partial, &mut data);
            }
            // Row diagnostics may also succeed. Install those hydrated
            // handles only at their compact coordinates. An absent root
            // on such a row cannot borrow an unrelated winner.
            if !stores.is_empty() {
                for root in &layout.receivers {
                    let mut mask = vec![0; stores.len().div_ceil(64)];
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
                    if Bits::none(&mask) {
                        continue;
                    }
                    let mut leaf = Leaf::masked(Leaf::Any(values), &mask.into());
                    if stores.len() != data.rows {
                        let mut locations: Vec<_> = (0..data.rows).map(|i| (0, i)).collect();
                        for (i, &row) in fallback.iter().enumerate() {
                            locations[row] = (1, i);
                        }
                        leaf = Leaf::stitched(
                            vec![data.materialize_field(root), leaf],
                            locations.into(),
                        );
                    }
                    data.write(root.clone(), leaf);
                }
            }
        }

        // Declared date entities can derive fallback fields from an explicit
        // null. Restore that public null only on the rows where it was present.
        let mut hidden = Vec::new();
        let mut hide = |data: &mut Data<'a>, Field(i): Field| {
            let key = data.fields[i].0.clone();
            let leaf = data.fields.leaf_mut(i);
            let nulls = Bits::of(data.rows, |i| leaf.present_at(i) && leaf.null(i));
            if !Bits::none(&nulls) {
                let keep = Bits::of(data.rows, |i| leaf.present_at(i) && !Bits::get(&nulls, i));
                *leaf = Leaf::masked(leaf.clone(), &keep.into());
                hidden.push((key, nulls));
            }
        };
        for &field in &layout.derived {
            hide(&mut data, field);
        }
        if !layout.receivers.is_empty() {
            for key in &self.derived_dates {
                if let Some(i) = data.fields.first_slot(key) {
                    hide(&mut data, Field(i));
                }
            }
        }
        Validated {
            data,
            live,
            hidden,
            bindings,
        }
    }
}
