use crate::compiled::content::Content;
use crate::compiled::diagnostics::Paths;
use crate::compiled::graph::data::{Data, Layer};
use crate::compiled::graph::plan::PlanOutcome;
use crate::compiled::graph::CompiledGraph;
use crate::compiled::host::input::dates::DeclaredDates;
use crate::compiled::host::{NodeError, NodeHandlerExtensions};
use crate::compiled::input::Input;
use crate::compiled::leaf::Bits;
use crate::compiled::leaf::Leaf;
use crate::compiled::leaf::Mask;
use crate::compiled::output::OutputColumn;
use crate::compiled::shred::{Normalizer, Shredder};
use crate::decision_graph::cleaner::ZEN_RESERVED_PROPERTIES;
use crate::EvaluationError;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::Columns;
use zen_expression::Variable;

#[derive(Default)]
pub(crate) struct Admitted<'a> {
    pub failures: Vec<(usize, Rc<EvaluationError>)>,
    pub dated: Vec<(usize, Leaf<'a>)>,
}

pub struct ColumnarOutput<'a> {
    pub rows: usize,
    pub columns: Vec<(Arc<str>, OutputColumn<'a>)>,
    pub errors: Vec<Option<Rc<EvaluationError>>>,
    pub(crate) paths: Paths,
    pub(crate) traces: Option<Traced<'a>>,
}

#[derive(Clone)]
pub(crate) enum Traced<'a> {
    Columns(Rc<crate::compiled::trace::TraceBatch<'a>>),
    Rendered(Rc<Rendered>),
    Tiles {
        rows: usize,
        parts: Rc<[Option<Traced<'a>>]>,
    },
}

pub(crate) struct Rendered {
    documents: Vec<Option<crate::compiled::trace::TraceDocument>>,
}

impl Rendered {
    fn of(batch: &crate::compiled::trace::TraceBatch<'_>) -> Self {
        Self {
            documents: (0..batch.len()).map(|row| batch.document(row)).collect(),
        }
    }

    fn json(&self, row: usize) -> Option<String> {
        self.documents
            .get(row)?
            .as_ref()
            .map(|doc| doc.json().to_string())
    }
}

pub struct ColumnarTraces<'o, 'a>(&'o Traced<'a>);

impl ColumnarTraces<'_, '_> {
    pub fn len(&self) -> usize {
        match self.0 {
            Traced::Tiles { rows, .. } => *rows,
            Traced::Columns(batch) => batch.len(),
            Traced::Rendered(rendered) => rendered.documents.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn json(&self, row: usize) -> Option<String> {
        match self.0 {
            Traced::Tiles { parts, .. } => {
                let width = crate::compiled::vm::WIDTH;
                ColumnarTraces(parts.get(row / width)?.as_ref()?).json(row % width)
            }
            Traced::Columns(batch) => batch.json(row),
            Traced::Rendered(rendered) => rendered.json(row),
        }
    }

    pub fn document(&self, row: usize) -> Option<crate::compiled::trace::TraceDocument> {
        match self.0 {
            Traced::Tiles { parts, .. } => {
                let width = crate::compiled::vm::WIDTH;
                ColumnarTraces(parts.get(row / width)?.as_ref()?).document(row % width)
            }
            Traced::Columns(batch) => batch.document(row),
            Traced::Rendered(rendered) => rendered.documents.get(row).cloned().flatten(),
        }
    }

    pub fn write_all(&self, out: &mut String) -> Vec<usize> {
        if let Traced::Columns(batch) = self.0 {
            return batch.write_all(out);
        }
        let rows = self.len();
        let mut ends = Vec::with_capacity(rows);
        for row in 0..rows {
            match self.json(row) {
                Some(text) => out.push_str(&text),
                None => out.push_str("null"),
            }
            ends.push(out.len());
            out.push('\n');
        }
        ends
    }
}

impl<'a> ColumnarOutput<'a> {
    pub(in crate::compiled) fn concatenate(mut parts: Vec<Self>) -> Self {
        let rows = parts.iter().map(|p| p.rows).sum();
        let mut errors = Vec::with_capacity(rows);
        let mut paths = Paths::default();
        let traces = parts
            .iter()
            .any(|p| p.traces.is_some())
            .then(|| Traced::Tiles {
                rows,
                parts: parts.iter_mut().map(|p| p.traces.take()).collect(),
            });
        let columns = if let Some(columns) = OutputColumn::stitch(&parts, rows) {
            columns
        } else {
            // Different branch schemas cannot be zipped by ordinal.
            let mut shredder = Shredder::new(rows);
            let mut start = 0;
            for part in &parts {
                let end = start + part.rows;
                shredder.scatter(part, &(start..end).collect::<Vec<_>>());
                start = end;
            }
            shredder.exact()
        };
        for mut part in parts {
            paths.hosted += part.paths.hosted;
            paths.laned += part.paths.laned;
            part.errors.resize_with(part.rows, || None);
            errors.append(&mut part.errors);
        }
        Self {
            rows,
            columns,
            errors,
            paths,
            traces,
        }
    }

    pub fn traces(&self) -> Option<ColumnarTraces<'_, 'a>> {
        self.traces.as_ref().map(ColumnarTraces)
    }

    pub(crate) fn traced(mut self, traces: crate::compiled::trace::TraceBatch<'a>) -> Self {
        self.traces = Some(Traced::Columns(Rc::new(traces)));
        self
    }
}

impl ColumnarOutput<'_> {
    pub(crate) fn interpreted(
        results: Vec<Result<crate::DecisionGraphResponse, Box<EvaluationError>>>,
        traced: bool,
    ) -> Self {
        if !traced {
            return Self::from_results(results);
        }
        let documents = results
            .iter()
            .map(|result| {
                let trace = result.as_ref().ok()?.trace.as_ref()?;
                serde_json::to_string(trace)
                    .ok()
                    .map(crate::trace::TraceDocument::new)
            })
            .collect();
        Self::from_results(results).rendered(Rendered { documents })
    }

    pub(crate) fn from_results(
        results: Vec<Result<crate::DecisionGraphResponse, Box<EvaluationError>>>,
    ) -> Self {
        let rows = results.len();
        let (columns, errors) =
            Shredder::results(results, |response: &crate::DecisionGraphResponse| {
                &response.result
            });
        ColumnarOutput {
            rows,
            columns,
            errors: errors
                .into_iter()
                .map(|error| error.map(Rc::from))
                .collect(),
            paths: Paths {
                hosted: rows,
                ..Paths::default()
            },
            traces: None,
        }
    }

    pub fn row(&self, row: usize) -> Variable {
        OutputColumn::row(&self.columns, row)
    }

    pub fn write_rows(&self, out: &mut String) -> Vec<usize> {
        let layout = crate::compiled::output::Layout::new(&self.columns);
        let cells = crate::compiled::output::Layout::cells(&self.columns);
        let present = crate::compiled::output::Layout::presence(&self.columns, self.rows);
        let mut bytes = std::mem::take(out).into_bytes();
        let mut ends = Vec::with_capacity(self.rows);
        let mut held = zen_expression::Variable::Null;
        let start = bytes.len();
        for row in 0..self.rows {
            match self.errors.get(row).is_some_and(Option::is_some) {
                true => bytes.extend_from_slice(b"null"),
                false => layout.write(&self.columns, &cells, &present, row, &mut bytes, &mut held),
            }
            if row == 0 {
                let first = bytes.len() - start;
                bytes.reserve((first + first / 16 + 16).saturating_mul(self.rows - 1));
            }
            ends.push(bytes.len());
            bytes.push(b'\n');
        }
        *out = String::from_utf8(bytes).unwrap_or_default();
        ends
    }

    pub fn trace_json(&self, row: usize) -> Option<String> {
        self.traces().and_then(|traces| traces.json(row))
    }

    fn rendered(mut self, rendered: Rendered) -> Self {
        self.traces = Some(Traced::Rendered(Rc::new(rendered)));
        self
    }

    pub(crate) fn rendered_policy(
        self,
        traces: Vec<Option<crate::compiled::trace::PolicyTrace>>,
    ) -> Self {
        let documents = traces
            .into_iter()
            .map(|trace| trace.and_then(|trace| trace.as_v1().cloned()))
            .collect();
        self.rendered(Rendered { documents })
    }

    #[doc(hidden)]
    pub fn paths(&self) -> Paths {
        self.paths
    }
}

impl CompiledGraph {
    pub(in crate::compiled::graph) fn input_data<'a>(columns: &Columns<'a>) -> Data<'a> {
        let rows = columns.rows;
        let mut paths: Vec<Arc<str>> = Vec::with_capacity(columns.len());
        let mut leaves: Vec<Leaf<'a>> = Vec::with_capacity(columns.len());
        for (path, column) in columns.iter() {
            paths.push(Arc::from(*path));
            leaves.push(Normalizer::input(*column, rows));
        }
        let masked = columns.iter().any(|(_, column)| column.validity.is_some());
        let present = masked.then(|| {
            columns
                .iter()
                .zip(&leaves)
                .map(|((_, column), leaf)| match (leaf, column.validity) {
                    (Leaf::Input(..), _) => Mask::Valid(leaf.clone()),
                    (_, Some((bits, offset))) => {
                        Mask::Bits(Bits::window(bits, offset, rows).into())
                    }
                    (_, None) => Mask::Bits(Bits::ones(rows).into()),
                })
                .collect()
        });
        let layer = Layer::new(paths.into(), leaves, present);
        Data::record(&(0..rows).collect::<Rc<[usize]>>(), layer, None)
    }

    async fn planned_input<'a>(
        &self,
        content: &Arc<Content>,
        extensions: &NodeHandlerExtensions,
        input: Input<'_, '_, '_>,
    ) -> Admitted<'a> {
        let Input {
            columns,
            originals: given,
            context,
            ..
        } = input;
        let Some(step) = self.input_step() else {
            return Admitted::default();
        };
        let validator = Self::validator(step, content, extensions);
        if validator.is_none() && !Self::schematic(step, content) {
            return Admitted::default();
        }
        let data = match given {
            Some([given]) => {
                let values: Rc<[Variable]> = Rc::from([given.clone()]);
                Data::plain(Rc::from([0usize]), values)
            }
            _ => {
                let data = Self::input_data(columns);
                if let Some(given) = given {
                    data.seed(given.iter().cloned().collect());
                }
                data
            }
        };
        let failures = Box::pin(self.validate_input(step, &data, &[], content, extensions)).await;
        Admitted {
            failures: failures
                .into_iter()
                .map(|(row, message)| {
                    (
                        row,
                        Rc::new(NodeError::new(step.node.id.clone(), message).failure()),
                    )
                })
                .collect(),
            dated: validator
                .map(|(_, schema)| Self::dated(&schema, columns, context.timezone()))
                .unwrap_or_default(),
        }
    }

    fn dated<'a>(
        schema: &serde_json::Value,
        columns: &Columns<'_>,
        tz: zen_expression::context::Timezone,
    ) -> Vec<(usize, Leaf<'a>)> {
        if !DeclaredDates::mentions(schema) {
            return Vec::new();
        }
        columns
            .iter()
            .enumerate()
            .filter_map(|(index, (path, column))| {
                let schema =
                    DeclaredDates::at(schema, path).filter(|s| DeclaredDates::mentions(s))?;
                let values: Rc<[Variable]> = (0..columns.rows)
                    .map(|row| {
                        let value = column.variable(row);
                        DeclaredDates::prepare(&value, Some(schema), tz).unwrap_or(value)
                    })
                    .collect();
                Some((index, Leaf::Any(values)))
            })
            .collect()
    }

    pub(crate) fn cleaned<'a>(leaf: &Leaf<'a>) -> Leaf<'a> {
        let reserved = !leaf.scalar() && leaf.holds_key(ZEN_RESERVED_PROPERTIES);
        if !reserved {
            return leaf.clone();
        }
        let values: Vec<Variable> = (0..leaf.len())
            .map(|row| crate::compiled::graph::snapshot::snapshot(&leaf.get(row)))
            .collect();
        match leaf.presence(leaf.len()) {
            Some(present) => Leaf::masked(Leaf::Any(values.into()), &present.into()),
            None => Leaf::Any(values.into()),
        }
    }

    pub(crate) async fn evaluate_columns_traced<'a>(
        &self,
        content: &Arc<Content>,
        extensions: &NodeHandlerExtensions,
        columns: &'a Columns<'a>,
    ) -> ColumnarOutput<'a> {
        self.columns_from(
            content,
            extensions,
            Input::native(columns, &extensions.context),
            None,
            true,
        )
        .await
    }

    fn refused<T>(reason: &str, rows: usize) -> Vec<Result<T, Box<EvaluationError>>> {
        (0..rows)
            .map(|_| {
                Err(Box::new(EvaluationError::NodeError {
                    node_id: Arc::from(""),
                    trace: None,
                    source: reason.to_string().into(),
                }))
            })
            .collect()
    }

    fn responses(
        results: Vec<Result<Variable, Box<EvaluationError>>>,
        performance: &str,
    ) -> Vec<crate::compiled::trace::GraphResult> {
        results
            .into_iter()
            .map(|result| {
                result.map(|result| crate::DecisionGraphResponse {
                    performance: performance.to_string(),
                    result,
                    trace: None,
                })
            })
            .collect()
    }

    pub(crate) async fn traced_with<R>(
        &self,
        content: &Arc<Content>,
        extensions: &NodeHandlerExtensions,
        inputs: &[Variable],
        finish: impl for<'b> FnOnce(
            Vec<Result<Variable, Box<EvaluationError>>>,
            Option<&crate::compiled::trace::TraceBatch<'b>>,
            &str,
        ) -> R,
    ) -> R {
        if extensions.depth >= extensions.settings.max_depth {
            let results = inputs
                .iter()
                .map(|_| Err(Box::new(EvaluationError::DepthLimitExceeded)))
                .collect();
            return finish(results, None, "");
        }
        let start = std::time::Instant::now();
        let shelved = self.layouts.adapt(inputs);
        let columns = shelved.columns();
        let input = Input::rows(&columns, inputs, &shelved, &extensions.context);
        let mut output = self
            .columns_from(content, extensions, input, None, true)
            .await;
        // This boundary consumes every row and sends the traces to the
        // same writer. Share one materialization with that writer and any
        // earlier row consumer. Public column reads still get fresh lists.
        for (_, column) in &mut output.columns {
            if let Leaf::Records(records) = &column.0 {
                column.0 = Leaf::Any(records.dense().clone());
            }
        }
        let traces = output.traces.take();
        let results = (0..inputs.len())
            .map(|row| match output.errors.get(row).cloned().flatten() {
                Some(error) => Err(Self::unshared(error)),
                None => Ok(output.row(row)),
            })
            .collect();
        drop(output);
        let performance =
            crate::compiled::trace::core::perf_text(start.elapsed().as_nanos() as u64, |text| {
                text.to_string()
            });
        let batch = match &traces {
            Some(Traced::Columns(batch)) => Some(&**batch),
            _ => None,
        };
        finish(results, batch, &performance)
    }

    pub(crate) async fn traced_inputs(
        &self,
        content: &Arc<Content>,
        extensions: &NodeHandlerExtensions,
        inputs: &[Variable],
    ) -> Vec<crate::compiled::trace::GraphResult> {
        Box::pin(self.traced_with(
            content,
            extensions,
            inputs,
            |results, batch, performance| match batch {
                Some(batch) => batch.responses(results, performance),
                None => Self::responses(results, performance),
            },
        ))
        .await
    }

    pub(crate) async fn evaluate_rows(
        &self,
        content: &Arc<Content>,
        extensions: &NodeHandlerExtensions,
        inputs: &[Variable],
    ) -> Vec<Result<crate::DecisionGraphResponse, Box<EvaluationError>>> {
        let start = std::time::Instant::now();
        let shelved = self.layouts.adapt(inputs);
        self.shelved(content, extensions, shelved, inputs, start)
            .await
    }

    pub(in crate::compiled::graph) async fn nested_rows(
        &self,
        content: &Arc<Content>,
        extensions: &NodeHandlerExtensions,
        inputs: &[Variable],
        parents: &[Option<Variable>],
        walked: Option<&mut Vec<crate::compiled::trace::collect::Fact>>,
        links: Option<&Arc<super::plan::subgraphs::Subgraphs>>,
    ) -> Vec<Result<Variable, Rc<EvaluationError>>> {
        // Shredding a child into fresh fields would sever the references
        // a nested write must share with its parent's pass-through data.
        let shelved =
            if self.plan().shared_writes || super::plan::subgraphs::Subgraphs::wanted(self)
                || inputs.iter().any(|input| matches!(input, Variable::Object(o) if o.borrow().iter().any(|(_,v)| matches!(v,Variable::Object(_) | Variable::Array(_))))) {
                crate::compiled::shred::Shelved::whole(inputs)
            } else {
                crate::compiled::input::nested(inputs)
            };
        let columns = shelved.columns();
        let parents = |row: usize| parents.get(row).cloned().flatten();
        let mut output = Box::pin(self.columns_from(
            content,
            extensions,
            Input::rows(&columns, inputs, &shelved, &extensions.context),
            Some(super::plan::Receiver {
                parents: &parents,
                links,
            }),
            walked.is_some(),
        ))
        .await;
        if let (Some(walked), Some(Traced::Columns(batch))) = (walked, output.traces.take()) {
            walked.extend(
                (0..inputs.len())
                    .map(|row| crate::compiled::trace::collect::Fact::sub(batch.recorded(row))),
            );
        }
        let errors = std::mem::take(&mut output.errors);
        (0..inputs.len())
            .map(|row| match errors.get(row).cloned().flatten() {
                Some(error) => Err(error),
                None => Ok(output.row(row)),
            })
            .collect()
    }

    async fn shelved(
        &self,
        content: &Arc<Content>,
        extensions: &NodeHandlerExtensions,
        shelved: crate::compiled::shred::Shelved,
        inputs: &[Variable],
        start: std::time::Instant,
    ) -> Vec<Result<crate::DecisionGraphResponse, Box<EvaluationError>>> {
        let columns = shelved.columns();
        let mut output = self
            .columns_from(
                content,
                extensions,
                Input::rows(&columns, inputs, &shelved, &extensions.context),
                None,
                false,
            )
            .await;
        let values: Vec<Option<Variable>> = (0..inputs.len())
            .map(|row| {
                output
                    .errors
                    .get(row)
                    .is_none_or(Option::is_none)
                    .then(|| output.row(row))
            })
            .collect();
        let mut errors = std::mem::take(&mut output.errors).into_iter();
        drop(output);
        let performance =
            crate::compiled::trace::core::perf_text(start.elapsed().as_nanos() as u64, |text| {
                text.to_string()
            });
        values
            .into_iter()
            .map(|value| {
                let error = errors.next().flatten();
                match (value, error) {
                    (_, Some(error)) => Err(Self::unshared(error)),
                    (Some(result), None) => Ok(crate::DecisionGraphResponse {
                        performance: performance.clone(),
                        result,
                        trace: None,
                    }),
                    (None, None) => Ok(crate::DecisionGraphResponse {
                        performance: performance.clone(),
                        result: Variable::Null,
                        trace: None,
                    }),
                }
            })
            .collect()
    }

    pub(crate) async fn evaluate_row(
        &self,
        content: &Arc<Content>,
        extensions: &NodeHandlerExtensions,
        input: Variable,
    ) -> Result<crate::DecisionGraphResponse, Box<EvaluationError>> {
        let start = std::time::Instant::now();
        let shelved = self.layouts.adapt(std::slice::from_ref(&input));
        self.shelved(
            content,
            extensions,
            shelved,
            std::slice::from_ref(&input),
            start,
        )
        .await
        .swap_remove(0)
    }

    fn unshared(error: Rc<EvaluationError>) -> Box<EvaluationError> {
        match Rc::try_unwrap(error) {
            Ok(error) => Box::new(error),
            Err(shared) => Box::new(match &*shared {
                EvaluationError::NodeError {
                    node_id,
                    trace,
                    source,
                } => EvaluationError::NodeError {
                    node_id: node_id.clone(),
                    trace: trace.clone(),
                    source: source.to_string().into(),
                },
                EvaluationError::DepthLimitExceeded => EvaluationError::DepthLimitExceeded,
                EvaluationError::Validation(value) => EvaluationError::Validation(value.clone()),
                EvaluationError::ContentKindMismatch { expected, got, key } => {
                    EvaluationError::ContentKindMismatch {
                        expected,
                        got,
                        key: key.clone(),
                    }
                }
                other => EvaluationError::NodeError {
                    node_id: Arc::from(""),
                    trace: None,
                    source: other.to_string().into(),
                },
            }),
        }
    }

    pub(crate) async fn evaluate_columns<'a>(
        &self,
        content: &Arc<Content>,
        extensions: &NodeHandlerExtensions,
        columns: &'a Columns<'a>,
    ) -> ColumnarOutput<'a> {
        self.columns_from(
            content,
            extensions,
            Input::native(columns, &extensions.context),
            None,
            false,
        )
        .await
    }

    async fn columns_from<'a>(
        &self,
        content: &Arc<Content>,
        extensions: &NodeHandlerExtensions,
        input: Input<'a, '_, '_>,
        receiver: Option<super::plan::Receiver<'_>>,
        traced: bool,
    ) -> ColumnarOutput<'a> {
        let columns = input.columns;
        if extensions.depth >= extensions.settings.max_depth {
            return ColumnarOutput::from_results(
                (0..columns.rows)
                    .map(|_| Err(Box::new(EvaluationError::DepthLimitExceeded)))
                    .collect(),
            );
        }
        if input.originals.is_none() && crate::compiled::input::clashing(columns) {
            let inputs = Self::input_data(columns).materialized();
            if traced {
                return Box::pin(self.traced_with(
                    content,
                    extensions,
                    &inputs,
                    |results, batch, _| {
                        let output = ColumnarOutput::from_results(Self::responses(results, ""));
                        match batch {
                            Some(batch) => output.rendered(Rendered::of(batch)),
                            None => output,
                        }
                    },
                ))
                .await;
            }
            return ColumnarOutput::from_results(
                Box::pin(self.evaluate_rows(content, extensions, &inputs)).await,
            );
        }
        let admitted = self.planned_input(content, extensions, input).await;
        match Box::pin(
            self.plan()
                .evaluate(self, content, extensions, input, admitted, traced, receiver),
        )
        .await
        {
            PlanOutcome::Done(output) => output,
            PlanOutcome::Refused(reason) => {
                ColumnarOutput::from_results(Self::refused(&reason, columns.rows))
            }
        }
    }
}
