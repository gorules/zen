use crate::context::EvaluationContext;
use crate::lane::builtins::RowContext;
use crate::lane::columns::{Column, Columns, Values};
use crate::lane::program::{Binding, Program, Reg};
use crate::lane::RecordBinding;
use crate::scope::Scope;

pub enum Envs<'a> {
    Shared(&'a [Scope]),
    Owned(Vec<Scope>),
}

impl Envs<'_> {
    #[inline]
    pub(super) fn get(&self, row: u32) -> &Scope {
        match self {
            Envs::Shared(s) => &s[row as usize],
            Envs::Owned(s) => &s[row as usize],
        }
    }

    pub(super) fn get_mut(&mut self, row: u32) -> Option<&mut Scope> {
        match self {
            Envs::Shared(_) => None,
            Envs::Owned(s) => s.get_mut(row as usize),
        }
    }
}

pub struct Context<'a> {
    pub context: &'a EvaluationContext,
    pub roots: Envs<'a>,
    pub envs: Envs<'a>,
    pub columns: Option<&'a Columns<'a>>,
    pub bound: &'a [Binding],
    pub(crate) records: &'a [(usize, RecordBinding<'a>)],
    pub(crate) element_receivers: bool,
    pub base: usize,
    pub first: usize,
    pub(super) snapshot_entries: bool,
    pub(super) views: Vec<(u64, Reg, Column<'a>)>,
    pub(super) texts: Vec<(*const u8, Option<&'a str>)>,
}

impl<'a> Context<'a> {
    pub fn new(program: &Program, roots: &'a [Scope], context: &'a EvaluationContext) -> Self {
        Self::for_rows(program, roots, context, Default::default())
    }

    pub(crate) fn for_rows(
        program: &Program,
        roots: &'a [Scope],
        context: &'a EvaluationContext,
        graph: crate::lane::GraphRun,
    ) -> Self {
        if program.shared_writes && !graph.owned {
            // A standalone evaluation borrows scopes, sometimes the very
            // same scope for multiple lanes. Share roots only within a row.
            let private: Vec<_> = roots
                .iter()
                .map(|scope| {
                    let mut owned = Scope::new(scope.base().deep_clone());
                    for (key, value) in scope.locals() {
                        owned.set_local(key.clone(), value.deep_clone());
                    }
                    owned
                })
                .collect();
            return Self::from_envs(Envs::Owned(private.clone()), Envs::Owned(private), context);
        }
        let envs = match program.writes_env {
            true => Envs::Owned(roots.to_vec()),
            false => Envs::Shared(roots),
        };
        let roots = match program.chain {
            true => Envs::Owned(roots.to_vec()),
            false => Envs::Shared(roots),
        };
        let mut ctx = Self::from_envs(roots, envs, context);
        ctx.snapshot_entries = graph.traced && program.assembled;
        ctx
    }

    fn from_envs(roots: Envs<'a>, envs: Envs<'a>, context: &'a EvaluationContext) -> Self {
        Self {
            context,
            roots,
            envs,
            columns: None,
            bound: &[],
            records: &[],
            element_receivers: false,
            base: 0,
            first: 0,
            snapshot_entries: false,
            views: Vec::new(),
            texts: Vec::new(),
        }
    }

    pub fn columnar(
        program: &Program,
        roots: &'a [Scope],
        columns: &'a Columns<'a>,
        bound: &'a [Binding],
        base: usize,
        context: &'a EvaluationContext,
    ) -> Self {
        Self::bound(
            program,
            roots,
            columns,
            bound,
            base,
            context,
            Default::default(),
        )
    }

    pub(crate) fn bound(
        program: &Program,
        roots: &'a [Scope],
        columns: &'a Columns<'a>,
        bound: &'a [Binding],
        base: usize,
        context: &'a EvaluationContext,
        graph: crate::lane::GraphRun,
    ) -> Self {
        let mut ctx = Self::for_rows(program, roots, context, graph);
        ctx.columns = Some(columns);
        ctx.bound = bound;
        ctx.base = base;
        ctx.first = base;
        ctx
    }

    #[inline]
    pub(super) fn drawn_row(&self, row: u32) -> usize {
        self.first + row as usize
    }

    #[inline]
    pub(crate) fn at(&self, row: u32) -> RowContext<'a> {
        RowContext::new(self.context, self.drawn_row(row))
    }

    #[inline]
    pub(crate) fn here(&self) -> RowContext<'a> {
        RowContext::new(self.context, self.first)
    }

    pub(super) fn view(&self, program: u64, reg: Reg) -> Option<Column<'a>> {
        self.views
            .iter()
            .rev()
            .find(|(p, r, _)| *p == program && *r == reg)
            .map(|(_, _, c)| *c)
    }

    pub(super) fn text(&mut self, column: Column<'a>) -> Column<'a> {
        let Values::Utf8 { offsets, data } = column.values else {
            return column;
        };
        let key = data.as_ptr();
        let text = match self.texts.iter().find(|(k, _)| *k == key) {
            Some((_, text)) => *text,
            None => {
                let text = std::str::from_utf8(data).ok();
                self.texts.push((key, text));
                text
            }
        };
        match text {
            Some(data) => Column {
                values: Values::Text { offsets, data },
                validity: column.validity,
            },
            None => column,
        }
    }

    pub(super) fn register(&mut self, program: u64, reg: Reg, column: Column<'a>) {
        match self
            .views
            .iter_mut()
            .find(|(p, r, _)| *p == program && *r == reg)
        {
            Some(slot) => slot.2 = column,
            None => self.views.push((program, reg, column)),
        }
    }

    #[inline]
    pub(super) fn record(&self, site: u32) -> Option<RecordBinding<'a>> {
        if self.records.is_empty() {
            return None;
        }
        let Binding::Column(slot) = self.bound.get(site as usize)? else {
            return None;
        };
        let at = self
            .records
            .binary_search_by_key(slot, |(index, _)| *index)
            .ok()?;
        Some(self.records[at].1)
    }

    #[inline]
    pub(super) fn column(&self, site: u32) -> Option<Option<&'a Column<'a>>> {
        let columns = self.columns?;
        match self.bound.get(site as usize)? {
            Binding::Column(index) => Some(columns.get(*index).map(|(_, c)| c)),
            Binding::Absent => Some(None),
            Binding::Row => None,
        }
    }
}
