//! A program owns names and site numbers, never request data. Layouts retain
//! just a signature and resolved operands. The two lifetimes let a temporary
//! descriptor (for example the fields of a list item) borrow longer-lived buffers.
mod layout;
pub(crate) use layout::{Bindings, Schema};
mod path;
mod submit;
mod versions;
pub(crate) use path::{Read, Write};

pub(crate) use versions::{Lifetime, Versions};

use super::{diagnostics, OutputColumn};
use std::sync::{Arc, OnceLock};
use zen_expression::{
    context::EvaluationContext,
    lane::{Binding, Columns, Fault, Kind, LaneProgram, Term},
    Scope, Variable,
};

pub(crate) type Fields<'a> = Vec<(Arc<str>, OutputColumn<'a>)>;
mod selection;
mod view;
pub(crate) use selection::Active;
pub use selection::Selection;
pub use view::View;
pub(crate) use view::{Input, Isolation};

pub(crate) struct Projection {
    pub keys: Vec<Write>,
    pub code: LaneProgram,
    pub independent: bool,
    aliases: Option<Vec<String>>,
    rows: Vec<Binding>,
    roots: Option<Vec<Arc<str>>>,
    layouts: Bindings<Arc<Layout>>,
}
pub(crate) struct Layout {
    pub schema: Schema,
    pub validation_sites: OnceLock<Vec<usize>>,
    pub validated: OnceLock<()>,
    pub overlap: bool,
    code: LaneProgram,
    sites: Vec<Binding>,
    aliases: Option<Vec<usize>>,
    records: Records,
}
enum Records {
    None,
    Projected(Vec<usize>),
    Whole,
}
impl Layout {
    fn compile(plan: &Projection, input: &Columns, schema: &Schema) -> Self {
        diagnostics::PLANS.set(diagnostics::plans() + 1);
        let dynamic = plan.code.program().keys.iter().any(|key| {
            input.iter().any(|(path, c)| {
                c.kind() == Kind::Dyn
                    && (key.as_str() == *path
                        || key
                            .strip_prefix(*path)
                            .is_some_and(|tail| tail.starts_with('.') || tail.starts_with("[]")))
            })
        });
        let code = if dynamic {
            plan.code.clone()
        } else {
            plan.code
                .specialize_columns(input)
                .unwrap_or_else(|_| plan.code.clone())
        };
        let p = code.program();
        let sites: Vec<_> = p
            .site_keys
            .iter()
            .map(|k| match k.as_deref() {
                Some(key) if !p.writes_env || Term::field_at(key).is_some() => input.bind(key),
                _ => Binding::Row,
            })
            .collect();
        let records = if !p.needs_rows(&sites) {
            Records::None
        } else {
            match p.row_roots(&sites) {
                None => Records::Whole,
                Some(roots) => Records::Projected(
                    schema
                        .0
                        .iter()
                        .enumerate()
                        .filter_map(|(i, (path, _))| {
                            roots.iter().any(|r| r.as_ref() == path.root()).then_some(i)
                        })
                        .collect(),
                ),
            }
        };
        let aliases = plan.aliases.as_ref().and_then(|keys| {
            keys.iter()
                .map(|key| match input.bind(key) {
                    Binding::Column(i) => Some(i),
                    _ => None,
                })
                .collect()
        });
        let overlap = input.iter().any(|(key, _)| {
            plan.keys
                .iter()
                .any(|p| p.strip_prefix(*key).is_some_and(|s| s.starts_with('.')))
        });
        Self {
            code,
            sites,
            aliases,
            records,
            overlap,
            validation_sites: OnceLock::new(),
            validated: OnceLock::new(),
            schema: schema.clone(),
        }
    }
}
impl Projection {
    pub fn new(keys: Vec<Write>, code: LaneProgram) -> Self {
        let aliases = (0..keys.len())
            .map(|i| match code.output_read(i)? {
                (path, None) => Some(path),
                _ => None,
            })
            .collect();
        let independent = (0..keys.len()).all(|i| {
            code.effects(i)
                .is_some_and(|e| !e.draws() && !e.uses_clock())
        }) && !code.program().draws;
        let rows = vec![Binding::Row; code.program().site_keys.len()];
        Self {
            roots: code.program().row_roots(&rows),
            code,
            keys,
            aliases,
            independent,
            rows,
            layouts: Bindings::default(),
        }
    }
    pub fn bind(&self, input: &Columns) -> Arc<Layout> {
        self.layouts.bind(input, |schema| {
            Arc::new(Layout::compile(self, input, schema))
        })
    }
    pub fn records<'a>(
        &self,
        values: &[Variable],
        context: &EvaluationContext,
        fail: impl FnMut(usize, usize, Fault),
    ) -> Fields<'a> {
        self.submit(
            Vec::with_capacity(self.keys.len()),
            &self.code,
            &self.rows,
            &Columns::new(values.len()),
            context,
            Selection::All(values.len()),
            |scopes| scopes.extend(values.iter().cloned().map(Scope::new)),
            fail,
        )
    }
    pub fn apply<'a>(
        &self,
        input: View<'_, 'a>,
        context: &EvaluationContext,
        fail: impl FnMut(usize, usize, Fault),
    ) -> Fields<'a> {
        let fields = Vec::with_capacity(self.keys.len());
        if let View::Columns(c) = input {
            return self.columns(
                c,
                &self.bind(c),
                fields,
                context,
                Selection::All(c.rows),
                fail,
            );
        }
        if self.independent || !matches!(input, View::Selected { .. }) {
            if let Some((c, rows)) = input.operands() {
                return self.compute(&c, &self.bind(&c), fields, context, rows, fail);
            }
        }
        self.submit(
            fields,
            &self.code,
            &self.rows,
            &Columns::new(input.len()),
            context,
            Selection::All(input.len()),
            |scopes| {
                scopes.extend(
                    (0..input.len()).map(|i| Scope::new(input.project(i, self.roots.as_deref()))),
                )
            },
            fail,
        )
    }
    pub fn columns<'a>(
        &self,
        input: &Columns<'a>,
        layout: &Layout,
        fields: Fields<'a>,
        context: &EvaluationContext,
        rows: Selection<'a>,
        fail: impl FnMut(usize, usize, Fault),
    ) -> Fields<'a> {
        if let Some(indices) = &layout.aliases {
            diagnostics::Diagnostics::record("borrowed columns", rows.len(), 0);
            let mut fields = fields;
            fields.extend(
                self.keys
                    .iter()
                    .zip(indices)
                    .map(|(write, &i)| OutputColumn::borrow(input[i].1, rows).at(write)),
            );
            return fields;
        }
        self.compute(input, layout, fields, context, rows, fail)
    }
    fn compute<'a>(
        &self,
        input: &Columns,
        layout: &Layout,
        fields: Fields<'a>,
        context: &EvaluationContext,
        selection: Selection,
        fail: impl FnMut(usize, usize, Fault),
    ) -> Fields<'a> {
        self.submit(
            fields,
            &layout.code,
            &layout.sites,
            input,
            context,
            selection,
            |scopes| {
                let (sites, label) = match &layout.records {
                    Records::None => return,
                    Records::Projected(fields) => (Some(fields.as_slice()), "projected roots"),
                    Records::Whole => (None, "input record"),
                };
                diagnostics::Diagnostics::record(label, selection.len(), 0);
                let record = |i| Scope::new(layout.schema.row(input, i, sites));
                if let Selection::All(n) = selection {
                    scopes.extend((0..n).map(record));
                } else {
                    scopes.resize_with(input.rows, || Scope::new(Variable::Null));
                    for i in selection {
                        scopes[i] = record(i)
                    }
                }
            },
            fail,
        )
    }
}

// A path used for a list receiver has the same layout lifetime as a Lane
// site. Reuse the ordinal, but never the offsets, child or validity buffers.
pub(crate) struct Selector {
    path: Arc<str>,
    layouts: Bindings<Binding>,
}
impl Selector {
    pub fn new(path: &str) -> Self {
        Self {
            path: path.into(),
            layouts: Bindings::default(),
        }
    }
    pub fn get<'a>(&self, input: &Columns<'a>) -> Option<zen_expression::lane::Column<'a>> {
        match self.layouts.bind(input, |_| input.bind(&self.path)) {
            Binding::Column(i) => Some(input[i].1),
            _ => None,
        }
    }
}
