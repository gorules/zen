use super::{link::Bundle, services::Services, CompiledGraph, Content};
use crate::compiled::diagnostics::Paths;
use crate::compiled::host::NodeHandlerExtensions;
use crate::compiled::leaf::Leaf;
use crate::compiled::output::OutputColumn;
use crate::compiled::runtime::{self, Data, Options};
use crate::compiled::shred::{Normalizer, Shredder};
use crate::compiled::trace::{self, GraphResult, TraceBatch};
use crate::decision_graph::cleaner::ZEN_RESERVED_PROPERTIES;
use crate::EvaluationError;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::Columns;
use zen_expression::Variable;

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
                let width = runtime::WIDTH;
                ColumnarTraces(parts.get(row / width)?.as_ref()?).json(row % width)
            }
            Traced::Columns(batch) => batch.json(row),
            Traced::Rendered(rendered) => rendered.json(row),
        }
    }

    pub fn document(&self, row: usize) -> Option<crate::compiled::trace::TraceDocument> {
        match self.0 {
            Traced::Tiles { parts, .. } => {
                let width = runtime::WIDTH;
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

struct Results<'a> {
    data: Data<'a>,
    errors: Vec<Option<Rc<EvaluationError>>>,
    traces: Option<TraceBatch<'a>>,
    paths: Paths,
}

impl<'a> Results<'a> {
    // A hidden field still establishes the existence of every enclosing
    // object. Fold just those branches before cleaning them, keeping the
    // presence masks without decoding the hidden payloads.
    fn preserve_containers(data: &mut Data<'a>) {
        let mut roots = Vec::<Arc<str>>::new();
        for (path, leaf) in &mut data.fields {
            let Some((root, tail)) = path.split_once('.') else {
                continue;
            };
            if root.is_empty()
                || ZEN_RESERVED_PROPERTIES.contains(&root)
                || !tail
                    .split('.')
                    .any(|segment| ZEN_RESERVED_PROPERTIES.contains(&segment))
            {
                continue;
            }
            let placeholder = Leaf::nulls(data.rows);
            *leaf = match leaf.presence(data.rows) {
                Some(mask) => Leaf::masked(placeholder, &mask.into()),
                None => placeholder,
            };
            if !roots.iter().any(|key| key.as_ref() == root) {
                roots.push(Arc::from(root));
            }
        }
        for root in roots {
            let fields = data.read(&root);
            data.write(root, fields);
        }
    }

    fn columns(self) -> ColumnarOutput<'a> {
        let Self {
            mut data,
            errors,
            paths,
            traces,
        } = self;
        let rows = data.rows;
        let columns = if matches!(data.fields.as_slice(), [(key, leaf)] if key.is_empty() && leaf.objects())
        {
            // Host values and heterogeneous endings can return whole objects.
            // Publish their fields once, here at the public column boundary.
            let mut output = Shredder::new(rows);
            for row in 0..rows {
                if errors[row].is_none() {
                    output.kept(&super::snapshot::snapshot(&data.row(row)), 0, row);
                }
            }
            output.exact()
        } else {
            Self::preserve_containers(&mut data);
            data.fields
                .into_iter()
                .filter(|(key, _)| {
                    !ZEN_RESERVED_PROPERTIES.contains(&key.split('.').next().unwrap_or_default())
                })
                .map(|(key, leaf)| {
                    (
                        OutputColumn::path(key),
                        OutputColumn::exact(CompiledGraph::cleaned(&leaf)),
                    )
                })
                .collect()
        };
        let output = ColumnarOutput {
            rows,
            columns,
            errors,
            paths,
            traces: None,
        };
        match traces {
            Some(batch) => output.traced(batch),
            None => output,
        }
    }
}

type RowResult = Result<Variable, Box<EvaluationError>>;

impl CompiledGraph {
    async fn invoke<'a>(
        &self,
        bundle: &Bundle<'_>,
        extensions: &NodeHandlerExtensions,
        mut input: Data<'a>,
        history: Option<Data<'a>>,
        traced: bool,
    ) -> Results<'a> {
        let mut services = Services {
            injected: Default::default(),
            bundle,
            extensions,
            errors: Vec::new(),
        };
        let options = Options {
            trace: traced,
            depth: extensions.depth as usize,
            max_depth: extensions.settings.max_depth as usize,
            ..Options::default()
        };
        // Cross the public boundary with source text for declared dates.
        // A schema can then interpret them in this invocation's own zone.
        // Preserve external absence separately from explicit null.
        for (_, leaf) in &mut input.fields {
            *leaf = match &*leaf {
                Leaf::Input(external) => {
                    let normalized = Normalizer::input(external.column, external.rows);
                    if matches!(normalized, Leaf::Input(_)) {
                        normalized
                    } else if let Some(bits) = leaf.presence(input.rows) {
                        Leaf::masked(normalized, &bits.into())
                    } else {
                        normalized
                    }
                }
                other => Normalizer::child(other.clone()),
            };
        }
        let requests = traced.then(|| input.snapshot());
        let run = bundle
            .program
            .run_with_history(
                0,
                input,
                &extensions.context,
                options,
                &mut services,
                history,
            )
            .await;
        let errors: Vec<_> = run
            .failures
            .iter()
            .map(|error| error.as_ref().map(|failure| services.error(failure)))
            .collect();
        let traces = requests.map(|requests| {
            if extensions.depth == 0 {
                trace::count_columnar(true, requests.rows);
            }
            let records = run
                .events
                .iter()
                .zip(&run.failures)
                .map(|(events, fault)| {
                    let log = fault.as_ref().and_then(|error| services.host_trace(error));
                    trace::batch::recorded(bundle, self, events, log.as_ref())
                })
                .collect();
            let messages = errors
                .iter()
                .map(|error| error.as_ref().map(ToString::to_string))
                .collect();
            TraceBatch::new(records, requests, messages, &extensions.context)
        });
        Results {
            data: run.data,
            errors,
            traces,
            paths: Paths {
                laned: run.laned,
                hosted: run.hosted,
            },
        }
    }

    fn rows(&self, inputs: &[Variable], bundle: &Bundle<'_>) -> Data<'static> {
        // Mutable receivers need original container identity across aliases.
        // The runtime privately copies these handles once per request.
        if bundle.program.mutable() {
            return Data::whole(inputs.to_vec());
        }
        let shelved = self.layouts.adapt(inputs);
        let fields = (0..)
            .map_while(|index| shelved.field(index).cloned())
            .collect();
        Data::from_fields(inputs.len(), fields)
    }

    async fn rows_with<R>(
        &self,
        content: &Arc<Content>,
        extensions: &NodeHandlerExtensions,
        inputs: &[Variable],
        parent: Option<Variable>,
        traced: bool,
        finish: impl for<'b> FnOnce(Vec<RowResult>, Option<&TraceBatch<'b>>, &str) -> R,
    ) -> R {
        if extensions.depth >= extensions.settings.max_depth {
            return finish(
                inputs
                    .iter()
                    .map(|_| Err(Box::new(EvaluationError::DepthLimitExceeded)))
                    .collect(),
                None,
                "",
            );
        }
        let start = std::time::Instant::now();
        let top = extensions.depth == 0;
        if top {
            trace::count_run();
        }
        let bundle = self.resolve(content, extensions).await;
        let history = parent
            .filter(|_| bundle.enabled)
            .map(|p| Data::whole(vec![p]));
        let input = self.rows(inputs, &bundle);
        let result = self
            .invoke(&bundle, extensions, input, history, traced)
            .await;
        let values = result
            .errors
            .into_iter()
            .enumerate()
            .map(|(row, error)| match error {
                Some(error) => Err(Self::unshared(error)),
                None => {
                    let value = result.data.row(row);
                    Ok(if top {
                        super::snapshot::snapshot(&value)
                    } else {
                        value
                    })
                }
            })
            .collect();
        let performance = trace::core::perf_text(start.elapsed().as_nanos() as u64, str::to_owned);
        finish(values, result.traces.as_ref(), &performance)
    }

    pub(super) async fn nested(
        &self,
        content: &Arc<Content>,
        extensions: &NodeHandlerExtensions,
        input: Variable,
        parent: Option<Variable>,
    ) -> RowResult {
        self.rows_with(
            content,
            extensions,
            &[input],
            parent,
            false,
            |mut rows, _, _| rows.swap_remove(0),
        )
        .await
    }

    pub(crate) async fn traced_with<R>(
        &self,
        content: &Arc<Content>,
        extensions: &NodeHandlerExtensions,
        inputs: &[Variable],
        finish: impl for<'b> FnOnce(Vec<RowResult>, Option<&TraceBatch<'b>>, &str) -> R,
    ) -> R {
        self.rows_with(content, extensions, inputs, None, true, finish)
            .await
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
    ) -> Vec<GraphResult> {
        self.rows_with(content, extensions, inputs, None, false, |rows, _, perf| {
            Self::responses(rows, perf)
        })
        .await
    }

    pub(crate) async fn evaluate_row(
        &self,
        content: &Arc<Content>,
        extensions: &NodeHandlerExtensions,
        input: Variable,
    ) -> GraphResult {
        self.evaluate_rows(content, extensions, &[input])
            .await
            .swap_remove(0)
    }

    pub(crate) async fn evaluate_columns<'a>(
        &self,
        content: &Arc<Content>,
        extensions: &NodeHandlerExtensions,
        columns: &'a Columns<'a>,
    ) -> ColumnarOutput<'a> {
        self.columns_from(content, extensions, columns, false).await
    }

    pub(crate) async fn evaluate_columns_traced<'a>(
        &self,
        content: &Arc<Content>,
        extensions: &NodeHandlerExtensions,
        columns: &'a Columns<'a>,
    ) -> ColumnarOutput<'a> {
        self.columns_from(content, extensions, columns, true).await
    }

    async fn columns_from<'a>(
        &self,
        content: &Arc<Content>,
        extensions: &NodeHandlerExtensions,
        columns: &Columns<'a>,
        traced: bool,
    ) -> ColumnarOutput<'a> {
        if extensions.depth >= extensions.settings.max_depth {
            return ColumnarOutput::from_results(
                (0..columns.rows)
                    .map(|_| Err(Box::new(EvaluationError::DepthLimitExceeded)))
                    .collect(),
            );
        }
        trace::count_run();
        let bundle = self.resolve(content, extensions).await;
        if !bundle.program.mutable() {
            if let Some(tiles) = runtime::tiles(columns, &extensions.context) {
                let mut parts = Vec::new();
                for (part, selected) in tiles {
                    let scope = extensions.scoped(selected.context);
                    parts.push(
                        self.invoke(&bundle, &scope, Data::input(&part), None, traced)
                            .await
                            .columns(),
                    );
                }
                return ColumnarOutput::concatenate(parts);
            }
        }
        self.invoke(&bundle, extensions, Data::input(columns), None, traced)
            .await
            .columns()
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
}
