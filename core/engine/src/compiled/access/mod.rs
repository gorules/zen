//! A program owns names and site numbers, never request data. Layouts retain
//! just a signature and resolved operands. The two lifetimes let a temporary
//! descriptor (for example the fields of a list item) borrow longer-lived buffers.
mod submit;
mod versions;
pub(crate) use submit::{evaluate, project};
pub(crate) use versions::{Lifetime, Versions};

use super::{diagnostics, OutputColumn};
use std::sync::{Arc, Mutex, OnceLock};
use zen_expression::{
    context::EvaluationContext,
    lane::{Binding, Columns, Fault, Kind, LaneProgram, Term},
    Scope, Variable,
};

pub(crate) type Fields<'a> = Vec<(Arc<str>, OutputColumn<'a>)>;
#[derive(Clone, Copy)]
pub(crate) enum View<'s, 'a> {
    Records(&'s [Variable]),
    Columns(&'s Columns<'a>),
    Intermediate(&'s Columns<'s>),
}
pub(crate) type Input<'a> = View<'a, 'a>;
impl View<'_, '_> {
    pub fn len(self) -> usize {
        match self {
            Self::Records(v) => v.len(),
            Self::Columns(c) => c.rows,
            Self::Intermediate(c) => c.rows,
        }
    }
    pub fn private(self, i: usize) -> Variable {
        match self {
            Self::Records(rows) => {
                diagnostics::record("isolate request", 1, 0);
                super::runtime::isolate(&rows[i], &mut ahash::HashMap::default())
            }
            Self::Intermediate(c) | Self::Columns(c) => {
                diagnostics::record("input record", 1, 0);
                c.row(i)
            }
        }
    }
}

pub(crate) struct Projection {
    pub keys: Vec<Arc<str>>,
    pub code: LaneProgram,
    pub independent: bool,
    aliases: Option<Vec<String>>,
    rows: Vec<Binding>,
    first: OnceLock<Arc<Layout>>,
    others: Mutex<Vec<Arc<Layout>>>,
}
pub(crate) struct Layout {
    pub fields: Vec<(Arc<str>, Kind)>,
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
    Roots(Vec<Arc<str>>),
    Whole,
}
impl Layout {
    fn matches(&self, input: &Columns) -> bool {
        self.fields.len() == input.len()
            && self
                .fields
                .iter()
                .zip(input.iter())
                .all(|((name, kind), (path, c))| name.as_ref() == *path && *kind == c.kind())
    }
    fn compile(plan: &Projection, input: &Columns) -> Self {
        diagnostics::PLANS.set(diagnostics::plans() + 1);
        let code = if input.iter().any(|(_, c)| c.kind() == Kind::Dyn) {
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
            p.row_roots(&sites).map_or(Records::Whole, Records::Roots)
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
            fields: input
                .iter()
                .map(|&(k, c)| (Arc::from(k), c.kind()))
                .collect(),
        }
    }
}
impl Projection {
    pub fn new(keys: Vec<Arc<str>>, code: LaneProgram) -> Self {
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
            code,
            keys,
            aliases,
            independent,
            rows,
            first: OnceLock::new(),
            others: Mutex::default(),
        }
    }
    pub fn bind(&self, input: &Columns) -> Arc<Layout> {
        let compile = || Arc::new(Layout::compile(self, input));
        let first = self.first.get_or_init(compile);
        if first.matches(input) {
            return first.clone();
        }
        let mut cache = self.others.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(layout) = cache.iter().find(|l| l.matches(input)) {
            return layout.clone();
        }
        let layout = compile();
        if cache.len() == 7 {
            cache.remove(0);
        }
        cache.push(layout.clone());
        layout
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
        match input {
            View::Records(rows) => self.submit(
                Vec::with_capacity(self.keys.len()),
                &self.code,
                &self.rows,
                &Columns::new(rows.len()),
                context,
                |scopes| {
                    scopes.extend(rows.iter().map(|v| {
                        Scope::new(if v.is_object() || v.is_array() {
                            crate::nodes::input::dates::DeclaredDates::prepare(v, None)
                                .unwrap_or_else(|| v.clone())
                        } else {
                            Variable::empty_object()
                        })
                    }))
                },
                fail,
            ),
            View::Columns(c) => self.columns(
                c,
                &self.bind(c),
                Vec::with_capacity(self.keys.len()),
                context,
                fail,
            ),
            View::Intermediate(c) => self.compute(
                c,
                &self.bind(c),
                Vec::with_capacity(self.keys.len()),
                context,
                fail,
            ),
        }
    }
    pub fn columns<'a>(
        &self,
        input: &Columns<'a>,
        layout: &Layout,
        fields: Fields<'a>,
        context: &EvaluationContext,
        fail: impl FnMut(usize, usize, Fault),
    ) -> Fields<'a> {
        if let Some(indices) = &layout.aliases {
            diagnostics::record("borrowed columns", input.rows, 0);
            let mut fields = fields;
            fields.extend(
                self.keys
                    .iter()
                    .cloned()
                    .zip(indices.iter().map(|&i| OutputColumn::borrow(input[i].1))),
            );
            return fields;
        }
        self.compute(input, layout, fields, context, fail)
    }
    fn compute<'a>(
        &self,
        input: &Columns,
        layout: &Layout,
        fields: Fields<'a>,
        context: &EvaluationContext,
        fail: impl FnMut(usize, usize, Fault),
    ) -> Fields<'a> {
        self.submit(
            fields,
            &layout.code,
            &layout.sites,
            input,
            context,
            |scopes| match &layout.records {
                Records::None => {}
                Records::Roots(roots) => {
                    diagnostics::record("projected roots", input.rows, 0);
                    scopes.extend((0..input.rows).map(|i| Scope::new(input.row_of(roots, i))))
                }
                Records::Whole => {
                    diagnostics::record("input record", input.rows, 0);
                    scopes.extend((0..input.rows).map(|i| Scope::new(input.row(i))))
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
    first: OnceLock<(Vec<Arc<str>>, Binding)>,
}
impl Selector {
    pub fn new(path: &str) -> Self {
        Self {
            path: path.into(),
            first: OnceLock::new(),
        }
    }
    pub fn get<'a>(&self, input: &Columns<'a>) -> Option<zen_expression::lane::Column<'a>> {
        let (names, binding) = self.first.get_or_init(|| {
            (
                input.iter().map(|&(k, _)| Arc::from(k)).collect(),
                input.bind(&self.path),
            )
        });
        let site = if names
            .iter()
            .map(AsRef::as_ref)
            .eq(input.iter().map(|&(k, _)| k))
        {
            *binding
        } else {
            input.bind(&self.path)
        };
        match site {
            Binding::Column(i) => Some(input[i].1),
            _ => None,
        }
    }
}
pub(crate) fn join<'s>(
    rows: usize,
    slots: &'s [Option<Fields<'_>>],
    sources: &[usize],
) -> Columns<'s> {
    let mut columns = Columns::with_capacity(
        rows,
        sources
            .iter()
            .map(|&j| slots[j].as_ref().map_or(0, Vec::len))
            .sum(),
    );
    for &source in sources {
        for (name, field) in slots[source].as_deref().expect("compiled source version") {
            columns = columns.column(name, field.column());
        }
    }
    columns
}
