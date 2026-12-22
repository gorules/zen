use super::{
    diagnostics::{self, Paths},
    trace::api::{TraceDocument, Traces},
    Outcome,
};
use crate::{EvaluationError, EvaluationTrace};
use std::{cell::OnceCell, rc::Rc, sync::Arc};
use zen_expression::{
    lane::{Column, Columns, Kind, Output, Shape, Values},
    Variable,
};

#[derive(Debug)]
enum Storage<'a> {
    Borrowed(Column<'a>),
    Grouped(&'a [i32], Box<ColumnarOutput<'a>>),
    Lane(Output),
    Values(Vec<Variable>),
}
#[derive(Debug)]
pub struct OutputColumn<'a> {
    data: Storage<'a>,
    converted: OnceCell<Vec<Variable>>,
    corrections: Vec<(usize, Variable)>,
}
impl<'a> OutputColumn<'a> {
    fn new(data: Storage<'a>) -> Self {
        Self {
            data,
            converted: OnceCell::new(),
            corrections: vec![],
        }
    }
    pub(super) fn values(values: Vec<Variable>) -> Self {
        Self::new(Storage::Values(values))
    }
    pub(super) fn output(o: Output) -> Self {
        Self::new(Storage::Lane(o))
    }
    pub(super) fn grouped(offsets: &'a [i32], child: ColumnarOutput<'a>) -> Self {
        Self::new(Storage::Grouped(offsets, Box::new(child)))
    }
    pub fn items(&self) -> Option<(&[i32], &ColumnarOutput<'a>)> {
        if let Storage::Grouped(offsets, child) = &self.data {
            Some((offsets, child))
        } else {
            None
        }
    }
    pub(super) fn borrow(c: Column<'a>) -> Self {
        Self::new(Storage::Borrowed(c))
    }
    pub(super) fn correct(&mut self, row: usize, value: Variable) {
        self.corrections.push((row, value));
    }
    pub fn column(&self) -> Column<'_> {
        if !self.corrections.is_empty() {
            let len = match &self.data {
                Storage::Lane(o) => o.len(),
                Storage::Borrowed(c) => c.len(),
                _ => unreachable!(),
            };
            return Column::new(Values::Any(
                self.converted
                    .get_or_init(|| (0..len).map(|i| self.value(i)).collect()),
            ));
        }
        let o = match &self.data {
            Storage::Borrowed(c) => return *c,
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
            diagnostics::record("export values", o.len(), o.len() * size_of::<Variable>());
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
            Storage::Grouped(offsets, child) => Variable::from_array(
                (offsets[row] as usize..offsets[row + 1] as usize)
                    .map(|i| child.row(i))
                    .collect(),
            ),
            Storage::Lane(o) => {
                let v = o.variable(row).and_then(Result::ok).unwrap_or_default();
                if v.is_object() || v.is_array() {
                    diagnostics::record("isolate output", 1, 0);
                    super::runtime::isolate(&v, &mut ahash::HashMap::default())
                } else {
                    v
                }
            }
            Storage::Values(v) => v.get(row).cloned().unwrap_or_default(),
        }
    }
}
#[derive(Debug)]
pub struct ColumnarOutput<'a> {
    pub rows: usize,
    pub columns: Vec<(Arc<str>, OutputColumn<'a>)>,
    pub errors: Vec<Option<Rc<EvaluationError>>>,
    pub(super) traces: Option<Traces>,
    pub(super) paths: Paths,
    pub(super) graph: bool,
    pub(super) records: Option<Vec<Variable>>,
    pub(super) inherited: usize,
    pub(super) corrections: Vec<(usize, Variable)>,
    pub(super) base: Option<&'a Columns<'a>>,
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
            graph: false,
            records: None,
            base: None,
            inherited: 0,
            corrections: vec![],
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

        if let Ok(i) = self.corrections.binary_search_by_key(&row, |p| p.0) {
            return self.corrections[i].1.clone();
        }
        if let Some(records) = &self.records {
            return records[row].clone();
        }
        diagnostics::record("result record", 1, 0);
        let record = self
            .base
            .map_or_else(Variable::empty_object, |base| base.row(row));
        for (path, col) in self.columns.iter().skip(self.inherited) {
            let value = col.value(row);
            if path.is_empty() {
                return value;
            }
            record.dot_insert(path, value);
        }
        if self.graph {
            let result = Variable::empty_object().merge(&record);
            crate::decision_graph::cleaner::VariableCleaner::new().clean(&result);
            result
        } else {
            record
        }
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
    pub(super) fn expose_fields(&mut self, input: &Columns, writes: Vec<Arc<str>>) {
        let Some((
            _,
            OutputColumn {
                data: Storage::Values(records),
                ..
            },
        )) = self.columns.pop()
        else {
            return;
        };
        for path in input.iter().map(|(p, _)| Arc::from(*p)).chain(writes) {
            if self.columns.iter().any(|(key, _)| key == &path) {
                continue;
            }
            let column = OutputColumn::values(
                records
                    .iter()
                    .map(|row| row.dot(&path).unwrap_or_default())
                    .collect(),
            );
            self.columns.push((path, column));
        }
        self.records = Some(records)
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
        out.columns
            .push((Arc::from(""), OutputColumn::new(Storage::Values(records))));
        out
    }
}
