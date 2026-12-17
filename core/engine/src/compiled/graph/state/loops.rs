use crate::compiled::bound::Bound;
use crate::compiled::core::list::Spans;
use crate::compiled::exact::Failure;
use crate::compiled::graph::data::{Data, Layer};
use crate::compiled::graph::state::Lane;
use crate::compiled::graph::{Body, CompiledGraph, Kind, Step};
use crate::compiled::leaf;
use crate::compiled::leaf::Mask;
use crate::compiled::leaf::{Array, ColumnBuilder, Leaf};
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::{LaneProgram, LaneRunner};
use zen_expression::{Scope, Variable};
use zen_types::path::DotPath;

impl CompiledGraph {
    pub(in crate::compiled::graph) fn items(
        runner: &mut LaneRunner,
        lane: Lane<'_>,
        step: &Step,
        body: &Body,
        inputs: &[Variable],
        nodes: &[Option<Variable>],
        spans: &Spans,
        read_only: bool,
    ) -> Vec<Result<Variable, String>> {
        let foreign = inputs.iter().any(Self::foreign);
        match Self::item_data(step, body, inputs).filter(|_| nodes.is_empty() && !foreign) {
            Some(data) => {
                let (output, failures) = Self::item_run(runner, lane, step, body, &data);
                let values = output.materialized();
                let mut results: Vec<Result<Variable, String>> =
                    values.iter().cloned().map(Ok).collect();
                for (item, message) in failures.into_iter().rev() {
                    if let Some(result) = results.get_mut(item) {
                        *result = Err(message);
                    }
                }
                results
            }
            None => Self::body(runner, lane, body, inputs, nodes, spans, read_only),
        }
    }

    pub(in crate::compiled::graph) fn draws(body: &Body) -> bool {
        match body {
            Body::Invalid(_) => false,
            Body::Expression { program, .. } => program.program().draws,
            Body::Table(table) => table.programs().iter().any(|p| p.program().draws),
        }
    }

    fn foreign(value: &Variable) -> bool {
        !matches!(value, Variable::Null | Variable::Object(_))
    }

    pub(in crate::compiled::graph) fn item_keys(
        step: &Step,
        body: &Body,
    ) -> Option<Arc<[Arc<str>]>> {
        match &step.kind {
            Kind::Node { body: own, .. } if std::ptr::eq(own, body) => step
                .item_keys
                .get_or_init(|| Self::scanned_keys(step, body))
                .clone(),
            _ => Self::scanned_keys(step, body),
        }
    }

    fn scanned_keys(step: &Step, body: &Body) -> Option<Arc<[Arc<str>]>> {
        if step.shared_writes
            || step.root
            || step.dynamic
            || matches!(&step.kind, Kind::Node { transform, .. } if transform.base.is_some())
        {
            return None;
        }
        let programs: Vec<&LaneProgram> = match body {
            Body::Expression { entries, .. }
                if entries
                    .iter()
                    .any(|(_, source)| zen_expression::lane::SourceInfo::reads_dollar(source)) =>
            {
                return None
            }
            Body::Expression { program, .. } => vec![program],
            Body::Table(table) if table.ordered() => return None,
            Body::Table(table) => table.programs(),
            Body::Invalid(_) => return None,
        };
        let mut keys: Vec<Arc<str>> = Vec::new();
        for program in &programs {
            let unary = matches!(program.kind(), zen_expression::ExpressionKind::Unary);
            for key in program.program().read_sites() {
                let key = key?;
                match key.starts_with('$') {
                    true if unary && (key == "$" || key.starts_with("$.")) => {}
                    true => return None,
                    false
                        if matches!(body, Body::Table(_))
                            && zen_expression::lane::Term::field_at(key).is_some() => {}
                    false if !keys.iter().any(|k| k.as_ref() == key) => keys.push(Arc::from(key)),
                    false => {}
                }
            }
        }
        let overlapping = keys
            .iter()
            .any(|a| keys.iter().any(|b| DotPath::under(b, a)));
        (!overlapping).then(|| keys.into())
    }

    pub(in crate::compiled::graph) fn item_run<'a>(
        runner: &mut LaneRunner,
        lane: Lane<'_>,
        step: &Step,
        body: &Body,
        data: &Data<'a>,
    ) -> (Data<'a>, Vec<(usize, String)>) {
        Self::bound(lane, step, data, |bound| {
            Self::layered(runner, body, data.rows.clone(), bound)
        })
    }

    pub(in crate::compiled::graph) fn layered<'a>(
        runner: &mut LaneRunner,
        body: &Body,
        rows: Rc<[usize]>,
        bound: &Bound,
    ) -> (Data<'a>, Vec<(usize, String)>) {
        let mut failures = Vec::new();
        match body {
            Body::Expression {
                program,
                entries,
                keys,
                ..
            } => {
                let mut outs = Vec::new();
                bound.export(runner, program, None, &mut outs, |row, stage, _| {
                    failures.push((
                        row,
                        Failure::expression(
                            entries
                                .get(stage)
                                .map(|(_, v)| v.as_ref())
                                .unwrap_or_default(),
                        ),
                    ))
                });
                for (out, (_, source)) in outs.iter_mut().zip(entries.iter()) {
                    if source.contains('$') {
                        out.detach();
                    }
                }
                let leaves: Vec<Leaf> = outs
                    .iter_mut()
                    .map(|out| Leaf::typed(Array::from_output(out)))
                    .collect();
                if let Some(probe) = &bound.probe {
                    probe.record_results(keys, &leaves);
                }
                let layer = Layer::new(keys.clone(), leaves, None);
                (Data::record(&rows, layer, None), failures)
            }
            Body::Invalid(_) => unreachable!("invalid loops have no item projection"),
            Body::Table(table) if table.first_hit() => {
                let (columns, present, unmatched) = table.columns(table.first(runner, bound));
                let layer = Layer::new(table.paths().clone(), columns, Some(present));
                (Data::record(&rows, layer, Some(unmatched.into())), failures)
            }
            Body::Table(table) if table.collects() => {
                let collected = table.first_collect(runner, bound);
                let layer = Layer::new(collected.paths, collected.columns, Some(collected.present));
                (
                    Data::record(&rows, layer, Some(collected.unmatched.into())),
                    failures,
                )
            }
            Body::Table(table) => {
                let outs = table.evaluate(runner, bound);
                (
                    Data::plain(rows, outs.into_iter().map(|o| table.value(o)).collect()),
                    failures,
                )
            }
        }
    }

    fn item_data<'a>(step: &Step, body: &Body, inputs: &[Variable]) -> Option<Data<'a>> {
        let keys = Self::item_keys(step, body)?;
        let mut leaves = Vec::with_capacity(keys.len());
        let mut present = Vec::with_capacity(keys.len());
        for key in keys.iter() {
            let mut builder = ColumnBuilder::with_capacity(inputs.len());
            let mut mask = Vec::with_capacity(inputs.len());
            for item in inputs {
                let value = Data::lookup(item, key);
                mask.push(value.is_some());
                builder.push_variable(value.unwrap_or(Variable::Null));
            }
            leaves.push(Leaf::typed(builder.finish()));
            present.push(Mask::Bits(
                leaf::Bits::of(mask.len(), |row| mask[row]).into(),
            ));
        }
        let rows: Rc<[usize]> = (0..inputs.len()).collect();
        Some(Data::record(
            &rows,
            Layer::new(keys, leaves, Some(present)),
            None,
        ))
    }

    // The VM snapshots a whole root before inserting it into $. In a
    // read-only graph the injected history is immutable, so keep one binding
    // per parent instead of retaining a copy of the entire list per item.
    // Never substitute a user-built object that happens to have a $nodes key.
    fn item_snapshot(value: Variable, source: &str, history: Option<&Variable>) -> Variable {
        if source.trim() == "$root" {
            if let (Variable::Object(map), Some(nodes)) = (&value, history) {
                let mut copy = map.borrow().clone();
                for (key, child) in copy.iter_mut() {
                    *child = if key.as_str() == "$nodes" {
                        nodes.clone()
                    } else {
                        child.deep_clone()
                    };
                }
                return Variable::from_object(copy);
            }
        }
        value.deep_clone()
    }

    fn body(
        runner: &mut LaneRunner,
        lane: Lane<'_>,
        body: &Body,
        inputs: &[Variable],
        nodes: &[Option<Variable>],
        spans: &Spans,
        read_only: bool,
    ) -> Vec<Result<Variable, String>> {
        let Lane { context, probe } = lane;
        let scopes: Vec<Scope> = inputs
            .iter()
            .enumerate()
            .map(|(i, input)| Self::scope(input, nodes.get(i).and_then(Option::as_ref)))
            .collect();
        match body {
            Body::Expression {
                program,
                entries,
                keys,
                overlapping,
                ..
            } => {
                let mut out: Vec<Result<Variable, String>> = vec![Ok(Variable::Null); scopes.len()];
                let mut results: Option<Vec<Vec<Variable>>> = probe
                    .filter(|_| entries.len() == keys.len())
                    .map(|_| vec![Vec::new(); scopes.len()]);
                for batch in spans.batches(inputs, program.program().shared_writes) {
                    let offset = batch.start;
                    let local = (offset > 0 && program.program().draws)
                        .then(|| context.rows(&batch.clone().collect::<Vec<_>>()));
                    runner.evaluate_many(
                        program,
                        local.as_ref().unwrap_or(context),
                        &scopes[batch],
                        None,
                        |at, result| {
                            let row = offset + at;
                            out[row] = match result {
                                Some(Ok(mut values)) if *overlapping => {
                                    let object = values.pop().expect("assembled graph output");
                                    if let Some(results) = &mut results {
                                        results[row] = values;
                                    }
                                    Ok(object)
                                }
                                Some(Ok(values)) => {
                                    let object = Variable::empty_object();
                                    for ((key, source), value) in entries.iter().zip(values) {
                                        let value = match source.contains('$') {
                                            true if read_only => Self::item_snapshot(
                                                value,
                                                source,
                                                nodes.get(row).and_then(Option::as_ref),
                                            ),
                                            true => value.deep_clone(),
                                            false => value,
                                        };
                                        if let Some(values) = results
                                            .as_mut()
                                            .and_then(|results| results.get_mut(row))
                                        {
                                            values.push(value.clone());
                                        }
                                        object.dot_insert_owned(key, value);
                                    }
                                    Ok(object)
                                }
                                Some(Err((stage, _))) => Err(Failure::expression(
                                    entries
                                        .get(stage)
                                        .map(|(_, v)| v.as_ref())
                                        .unwrap_or_default(),
                                )),
                                None => {
                                    results = None;
                                    Ok(Variable::Null)
                                }
                            };
                        },
                    );
                }
                if let (Some(probe), Some(results)) = (probe, results) {
                    probe.record_row_results(keys, results);
                }
                out
            }
            Body::Invalid(why) => vec![Err(why.to_string()); inputs.len()],
            Body::Table(table) => table
                .evaluate(runner, &Bound::plain(scopes, context.clone()).probed(probe))
                .into_iter()
                .map(|o| Ok(table.value(o)))
                .collect(),
        }
    }
}
