use super::{
    access::Write,
    diagnostics::{self, Paths},
    trace::api::{TraceDocument, Traces},
    Outcome, Selection,
};
use crate::{EvaluationError, EvaluationTrace};
use std::{borrow::Cow, cell::OnceCell, rc::Rc, sync::Arc};
use zen_expression::{
    lane::{Column, Columns, Kind, Output as LaneOutput, Shape, Values},
    Variable,
};

#[derive(Debug)]
enum Storage<'a> {
    Borrowed(Column<'a>),
    Selected(Column<'a>, Selection<'a>),
    Grouped(Cow<'a, [i32]>, Box<ColumnarOutput<'a>>),
    Lane(LaneOutput),
    Values(Rc<[Variable]>),
}
#[derive(Debug)]
enum Target {
    Root,
    Field(Write),
}
#[derive(Debug)]
pub struct OutputColumn<'a> {
    data: Storage<'a>,
    target: Target,
    converted: OnceCell<Vec<Variable>>,
    corrections: Vec<(usize, Variable)>,
}
impl<'a> OutputColumn<'a> {
    fn new(data: Storage<'a>) -> Self {
        Self {
            data,
            target: Target::Root,
            converted: OnceCell::new(),
            corrections: vec![],
        }
    }
    pub(super) fn borrow(c: Column<'a>, rows: Selection<'a>) -> Self {
        if matches!(rows, Selection::All(_)) {
            Self::from(c)
        } else {
            Self::new(Storage::Selected(c, rows))
        }
    }
    pub(super) fn at(mut self, write: &Write) -> (Arc<str>, Self) {
        self.target = Target::Field(write.clone());
        (write.key.clone(), self)
    }
    pub(super) fn values(values: Vec<Variable>) -> Self {
        Self::new(Storage::Values(values.into()))
    }

    pub(super) fn grouped(offsets: Cow<'a, [i32]>, child: ColumnarOutput<'a>) -> Self {
        Self::new(Storage::Grouped(offsets, Box::new(child)))
    }
    pub fn items(&self) -> Option<(&[i32], &ColumnarOutput<'a>)> {
        if let Storage::Grouped(offsets, child) = &self.data {
            Some((offsets, child))
        } else {
            None
        }
    }

    pub(super) fn correct(&mut self, row: usize, value: Variable) {
        self.corrections.push((row, value));
    }
    pub fn column(&self) -> Column<'_> {
        if !self.corrections.is_empty() {
            let len = match &self.data {
                Storage::Lane(o) => o.len(),
                Storage::Borrowed(c) => c.len(),
                Storage::Selected(_, rows) => rows.len(),
                _ => unreachable!(),
            };
            return Column::new(Values::Any(
                self.converted
                    .get_or_init(|| (0..len).map(|i| self.value(i)).collect()),
            ));
        }
        let o = match &self.data {
            Storage::Borrowed(c) => return *c,
            Storage::Selected(_, rows) => {
                return Column::new(Values::Any(self.converted.get_or_init(|| {
                    diagnostics::Diagnostics::record(
                        "export values",
                        rows.len(),
                        rows.len() * size_of::<Variable>(),
                    );
                    (0..rows.len()).map(|i| self.value(i)).collect()
                })))
            }
            Storage::Grouped(offsets, _) => {
                return Column::new(Values::Any(
                    self.converted
                        .get_or_init(|| (0..offsets.len() - 1).map(|i| self.value(i)).collect()),
                ))
            }
            Storage::Values(v) => return Column::new(Values::Any(v)),
            Storage::Lane(o) => o,
        };
        if o.boxed_values().is_empty()
            && o.failed().iter().all(|&w| w == 0)
            && matches!(o.shape(), Shape::Scalar)
        {
            match o.kind() {
                Kind::Num => {
                    return Column::new(Values::Scaled {
                        mant: o.mantissas(),
                        scale: o.scales(),
                    })
                }
                Kind::Bool => {
                    return Column::new(Values::Bool {
                        bits: o.bools(),
                        offset: 0,
                    })
                }
                Kind::Date => return Column::new(Values::Date(o.dates())),
                Kind::Str => {
                    if let Some((keys, offsets, data)) = o.codes() {
                        return Column::new(Values::Dict {
                            keys,
                            values: zen_expression::lane::Dictionary::Text {
                                offsets,
                                data,
                                valid: None,
                            },
                        });
                    }
                }
                _ => {}
            }
        }
        let values = self.converted.get_or_init(|| {
            diagnostics::Diagnostics::record(
                "export values",
                o.len(),
                o.len() * size_of::<Variable>(),
            );
            (0..o.len()).map(|i| self.value(i)).collect()
        });
        Column::new(Values::Any(values))
    }
    pub(crate) fn value(&self, row: usize) -> Variable {
        if let Ok(i) = self.corrections.binary_search_by_key(&row, |p| p.0) {
            return self.corrections[i].1.clone();
        }
        match &self.data {
            Storage::Borrowed(c) => c.variable(row).deep_clone(),
            Storage::Selected(c, rows) => c.variable(rows.at(row)).deep_clone(),
            Storage::Grouped(offsets, child) => Variable::from_array(
                (offsets[row] as usize..offsets[row + 1] as usize)
                    .map(|i| child.row(i))
                    .collect(),
            ),
            Storage::Lane(o) => {
                let v = o.variable(row).and_then(Result::ok).unwrap_or_default();
                if v.is_object() || v.is_array() {
                    diagnostics::Diagnostics::record("isolate output", 1, 0);
                    super::access::Isolation::default().copy(&v)
                } else {
                    v
                }
            }
            Storage::Values(v) => v.get(row).cloned().unwrap_or_default(),
        }
    }
}
impl From<LaneOutput> for OutputColumn<'_> {
    fn from(o: LaneOutput) -> Self {
        Self::new(Storage::Lane(o))
    }
}
impl<'a> From<Column<'a>> for OutputColumn<'a> {
    fn from(c: Column<'a>) -> Self {
        Self::new(Storage::Borrowed(c))
    }
}
#[derive(Debug, Default)]
pub(super) enum Output<'a> {
    #[default]
    Columns,
    // Top-level merging removes nulls. A loop's literal item retains them.
    Merge,
    Records(Rc<[Variable]>),
    Overlay {
        rows: Selection<'a>,
        schema: super::access::Schema,
        corrections: Vec<(usize, Variable)>,
    },
}
#[derive(Debug)]
pub struct ColumnarOutput<'a> {
    pub rows: usize,
    pub columns: Vec<(Arc<str>, OutputColumn<'a>)>,
    pub errors: Vec<Option<Rc<EvaluationError>>>,
    pub(super) traces: Option<Traces>,
    pub(super) paths: Paths,
    pub(super) output: Output<'a>,
}
pub struct RecordsView<'a>(&'a ColumnarOutput<'a>);
impl RecordsView<'_> {
    pub fn row(&self, i: usize) -> Variable {
        self.0.row(i)
    }
    pub fn len(&self) -> usize {
        self.0.rows
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
impl<'a> ColumnarOutput<'a> {
    pub(super) fn empty(rows: usize, trace: bool) -> Self {
        Self {
            rows,
            columns: Vec::new(),
            errors: vec![None; rows],
            traces: trace.then(Traces::default),
            paths: Paths::default(),
            output: Output::Columns,
        }
    }
    pub fn paths(&self) -> Paths {
        self.paths
    }
    pub fn records(&self) -> RecordsView<'_> {
        RecordsView(self)
    }
    pub fn traces(&self) -> Option<&Traces> {
        self.traces.as_ref()
    }
    pub fn trace_json(&self, row: usize) -> Option<String> {
        Some(self.traces()?.document(row)?.json().into())
    }
    pub fn row(&self, row: usize) -> Variable {
        if row >= self.rows || self.errors[row].is_some() {
            return Variable::Null;
        }

        let (record, skip) = match &self.output {
            Output::Records(rows) => return rows[row].clone(),
            Output::Columns | Output::Merge => (Variable::empty_object(), 0),
            Output::Overlay {
                rows,
                schema,
                corrections,
            } => {
                if let Ok(i) = corrections.binary_search_by_key(&row, |p| p.0) {
                    return corrections[i].1.clone();
                }
                (
                    schema.assemble(rows.at(row), None, |j| match self.columns[j].1.data {
                        Storage::Borrowed(c) | Storage::Selected(c, _) => c,
                        _ => unreachable!("bound input column"),
                    }),
                    schema.0.len(),
                )
            }
        };
        diagnostics::Diagnostics::record("result record", 1, 0);
        for (_, col) in self.columns.iter().skip(skip) {
            let value = col.value(row);
            match &col.target {
                Target::Root => return value,
                Target::Field(path) => path.insert(&record, value),
            }
        }
        if matches!(self.output, Output::Merge) {
            let result = Variable::empty_object().merge(&record);
            crate::decision_graph::cleaner::VariableCleaner::new().clean(&result);
            result
        } else {
            record
        }
    }
    pub(super) fn can_borrow(&self) -> bool {
        (matches!(self.output, Output::Columns | Output::Merge)
            || matches!(&self.output,Output::Overlay{corrections,..} if corrections.is_empty()))
            && self.errors.iter().all(Option::is_none)
            && self
                .columns
                .iter()
                .all(|(k, c)| !k.is_empty() && c.items().is_none())
    }
    pub(super) fn as_columns(&self) -> Columns<'_> {
        self.columns.iter().fold(
            Columns::with_capacity(self.rows, self.columns.len()),
            |c, (k, v)| c.column(k, v.column()),
        )
    }
    pub fn write_rows(&self, out: &mut String) -> Vec<usize> {
        (0..self.rows)
            .map(|i| {
                out.push_str(
                    &serde_json::to_string(&self.row(i)).unwrap_or_else(|_| "null".into()),
                );
                let end = out.len();
                out.push('\n');
                end
            })
            .collect()
    }
    pub(super) fn expose_fields(&mut self, input: &super::access::Schema, writes: &[Write]) {
        let Output::Records(records) = &self.output else {
            return;
        };
        self.columns.clear();
        for path in input.0.iter().map(|(path, _)| path).chain(writes) {
            if self.columns.iter().any(|(key, _)| key == &path.key) {
                continue;
            }
            let column = OutputColumn::values(
                records
                    .iter()
                    .map(|row| path.get(row).unwrap_or_default())
                    .collect(),
            );
            self.columns.push((path.key.clone(), column));
        }
    }
    pub(crate) fn interpreted(results: Vec<Outcome>, trace: bool) -> Self {
        let paths = Paths {
            hosted: results.len(),
            laned: 0,
        };
        Self::from_results(results, trace, paths)
    }
    pub(super) fn from_results(results: Vec<Outcome>, trace: bool, paths: Paths) -> Self {
        let mut out = Self::empty(results.len(), trace);
        out.paths = paths;
        let mut records = Vec::with_capacity(results.len());
        for (i, r) in results.into_iter().enumerate() {
            let doc = match r {
                Ok(r) => {
                    records.push(r.result);
                    r.trace.map(|t| match t {
                        EvaluationTrace::V1(doc) => doc,
                        legacy => {
                            TraceDocument::new(serde_json::to_value(legacy).unwrap_or_default())
                        }
                    })
                }
                Err(e) => {
                    records.push(Variable::Null);
                    let doc = match e.as_ref() {
                        EvaluationError::NodeError { trace: Some(t), .. } => {
                            Some(TraceDocument::new(t.to_value()))
                        }
                        EvaluationError::Policy(
                            crate::policy::EvaluationError::ExpressionFailed {
                                partial_trace: Some(t),
                                ..
                            },
                        ) => t.as_v1().cloned(),
                        _ => None,
                    };
                    out.errors[i] = Some(e.into());
                    doc
                }
            };
            if let Some(traces) = &mut out.traces {
                traces.0.push(doc);
            }
        }
        let records: Rc<[Variable]> = records.into();
        out.output = Output::Records(records.clone());
        out.columns
            .push((Arc::from(""), OutputColumn::new(Storage::Values(records))));
        out
    }
}

impl serde::Serialize for ColumnarOutput<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.records())
    }
}
impl<'a> IntoIterator for RecordsView<'a> {
    type Item = Variable;
    type IntoIter = Records<'a>;
    fn into_iter(self) -> Self::IntoIter {
        Records {
            range: 0..self.len(),
            view: self,
        }
    }
}
pub struct Records<'a> {
    range: std::ops::Range<usize>,
    view: RecordsView<'a>,
}
impl Iterator for Records<'_> {
    type Item = Variable;
    fn next(&mut self) -> Option<Variable> {
        self.range.next().map(|i| self.view.row(i))
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.range.size_hint()
    }
}
impl ExactSizeIterator for Records<'_> {}
