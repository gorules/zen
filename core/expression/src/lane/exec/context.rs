use super::frame::Frame;
use crate::compiler::FetchFastTarget;
use crate::context::EvaluationContext;
use crate::lane::builtins::RowContext;
use crate::lane::columns::{Column, Columns, Dictionary, MemberInput, Receiver, Values};
use crate::lane::mask::LaneSet;
use crate::lane::ops::Ops;
use crate::lane::program::{Binding, Program, Reg};
use crate::lane::RecordBinding;
use crate::scope::Scope;
use crate::variable::Variable;
use std::borrow::Cow;
use std::cell::{OnceCell, RefCell, RefMut};
use std::rc::Rc;
use std::sync::Arc;

// One copy directory for the base, its locals and the authoritative
// operands of a request. The same object may occur behind several names
// or dictionary keys. Temporary native containers are already private.
#[derive(Default)]
struct Request {
    private: bool,
    copies: ahash::HashMap<*const (), Variable>,
    slots: ahash::HashMap<usize, Variable>,
}

impl Request {
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn detach(&mut self, value: Variable) -> Variable {
        let (key, fresh) = match &value {
            Variable::Object(o) => (Rc::as_ptr(o).cast::<()>(), Rc::strong_count(o) == 1),
            Variable::Array(a) => (Rc::as_ptr(a).cast::<()>(), Rc::strong_count(a) == 1),
            _ => return value,
        };
        if let Some(copy) = self.copies.get(&key) {
            return copy.clone();
        }
        if fresh {
            let visit = |v: &mut Variable| {
                *v = self.detach(std::mem::replace(v, Variable::Null));
            };
            match &value {
                Variable::Object(o) => o.borrow_mut().values_mut().for_each(visit),
                Variable::Array(a) => a.borrow_mut().iter_mut().for_each(visit),
                _ => unreachable!(),
            }
            return value;
        }
        let copy = match &value {
            Variable::Object(_) => Variable::empty_object(),
            Variable::Array(_) => Variable::empty_array(),
            _ => unreachable!(),
        };
        self.copies.insert(key, copy.clone());
        match (&value, &copy) {
            (Variable::Object(o), Variable::Object(to)) => {
                *to.borrow_mut() = o.borrow().map_values(|v| self.detach(v.clone()));
            }
            (Variable::Array(a), Variable::Array(to)) => {
                to.borrow_mut()
                    .extend(a.borrow().iter().map(|v| self.detach(v.clone())));
            }
            _ => unreachable!(),
        }
        copy
    }

    fn scope(&mut self, scope: &Scope) -> Scope {
        self.private = true;
        let mut private = Scope::new(self.detach(scope.base().clone()));
        for (key, value) in scope.locals() {
            private.set_local(key.clone(), self.detach(value.clone()));
        }
        private
    }
}

pub(in crate::lane) type LiveSite = Option<(usize, Option<Arc<[FetchFastTarget]>>)>;

#[derive(Default)]
struct Live<'a> {
    requests: RefCell<Vec<Request>>,
    sites: Cow<'a, [LiveSite]>,
}

// A filter retains source item coordinates. A nested record view adds
// its exact labels, never dictionary codes or positions in the filter.
#[derive(Clone)]
pub(super) struct Origin {
    site: u32,
    fields: Vec<FetchFastTarget>,
}

impl Origin {
    pub(super) fn field(mut self, key: &std::sync::Arc<str>) -> Self {
        self.fields.push(FetchFastTarget::String(key.clone()));
        self
    }

    pub(super) fn item(
        &self,
        ctx: &Context,
        request: u32,
        row: u32,
        column: &Column,
        at: usize,
    ) -> Variable {
        self.projected(ctx, request, row, at, column, at, &self.fields)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn projected(
        &self,
        ctx: &Context,
        request: u32,
        row: u32,
        item: usize,
        column: &Column,
        at: usize,
        fields: &[FetchFastTarget],
    ) -> Variable {
        let range = ctx
            .column(self.site)
            .flatten()
            .and_then(|source| source.list_range(ctx.base + row as usize));
        let Some((start, end)) = range else {
            return Variable::Null;
        };
        if item < start || item >= end {
            return Variable::Null;
        }
        ctx.receiver(self.site, request)
            .item(item - start, fields, column, at)
    }
}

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
    pub(in crate::lane) members: std::borrow::Cow<'a, [(u32, MemberInput<'a>)]>,
    pub(in crate::lane) shared: std::borrow::Cow<'a, [u32]>,
    // Physical slot and top-level request, never source row or dictionary code.
    receivers: OnceCell<RefCell<ahash::HashMap<(usize, u32), Receiver>>>,
    live: Option<Box<Live<'a>>>,
    initial: &'a [Scope],
    pub(in crate::lane) selected_scopes: bool,
    pub(crate) element_receivers: bool,
    pub base: usize,
    pub first: usize,
    pub(super) snapshot_entries: bool,
    views: Vec<(u64, Reg, Column<'a>, Option<Origin>)>,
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
        let incoming = |scope: &Scope| matches!(scope.local_str("$"), Some(Variable::Object(_)));
        if !graph.owned && (program.shared_writes || program.chain && roots.iter().any(incoming)) {
            let mut live = Box::<Live>::default();
            let requests = live.requests.get_mut();
            let private: Vec<_> = roots
                .iter()
                .map(|scope| {
                    let mut row = Request::default();
                    let scope = if program.shared_writes || incoming(scope) {
                        row.scope(scope)
                    } else {
                        scope.clone()
                    };
                    requests.push(row);
                    scope
                })
                .collect();
            let mut ctx =
                Self::from_envs(Envs::Owned(private.clone()), Envs::Owned(private), context);
            ctx.live = Some(live);
            ctx.initial = roots;
            ctx.snapshot_entries = graph.traced && program.assembled;
            return ctx;
        }
        let envs = match program.writes_env {
            true => Envs::Owned(roots.to_vec()),
            false => Envs::Shared(roots),
        };
        let initial = roots;
        let roots = match program.chain {
            true => Envs::Owned(roots.to_vec()),
            false => Envs::Shared(roots),
        };
        let mut ctx = Self::from_envs(roots, envs, context);
        if program.chain && graph.owned {
            ctx.initial = initial;
        }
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
            members: std::borrow::Cow::Borrowed(&[]),
            shared: std::borrow::Cow::Borrowed(&[]),
            receivers: Default::default(),
            live: None,
            initial: &[],
            selected_scopes: false,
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
        let mut ctx = Self::bound(
            program,
            roots,
            columns,
            bound,
            base,
            context,
            Default::default(),
            Cow::Owned(Self::writable(program, columns, bound, &[])),
        );
        let mut members = program.bound_members(columns, bound);
        ctx.shared = std::borrow::Cow::Owned(program.shared_sites(columns, bound, &[], &members));
        program.bind_items(columns, bound, &[], &mut members);
        ctx.members = std::borrow::Cow::Owned(members);
        ctx
    }

    // Resolve this route once per layout. Packed views and lengths
    // use the provider registered for their slot, not its backing column.
    pub(in crate::lane) fn writable(
        program: &Program,
        columns: &Columns,
        bound: &[Binding],
        records: &[(usize, RecordBinding<'_>)],
    ) -> Vec<LiveSite> {
        let mut sites = Vec::new();
        if !(program.shared_writes || program.chain) {
            return sites;
        }
        for (site, binding) in bound.iter().enumerate() {
            let Binding::Column(slot) = binding else {
                continue;
            };
            if program.length_site(site)
                || records
                    .binary_search_by_key(slot, |(index, _)| *index)
                    .is_ok()
            {
                continue;
            }
            let Some((_, column)) = columns.get(*slot) else {
                continue;
            };
            let mut values = column.values;
            while let Values::Dict {
                values: Dictionary::Column(inner),
                ..
            } = values
            {
                values = inner.values;
            }
            if matches!(
                values,
                Values::Struct { .. }
                    | Values::List { .. }
                    | Values::Any(_)
                    | Values::Dict {
                        values: Dictionary::Any(_),
                        ..
                    }
            ) {
                if sites.is_empty() {
                    sites.resize(bound.len(), None);
                }
                sites[site] = Some((*slot, program.suffix(site).cloned()));
            }
        }
        sites
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::lane) fn bound(
        program: &Program,
        roots: &'a [Scope],
        columns: &'a Columns<'a>,
        bound: &'a [Binding],
        base: usize,
        context: &'a EvaluationContext,
        graph: crate::lane::GraphRun,
        sites: Cow<'a, [LiveSite]>,
    ) -> Self {
        let mut ctx = Self::for_rows(program, roots, context, graph);
        ctx.columns = Some(columns);
        ctx.bound = bound;
        ctx.base = base;
        ctx.first = base;
        if !sites.is_empty() && (program.shared_writes || ctx.live.is_some()) {
            let live = ctx.live.get_or_insert_with(Box::default);
            if graph.owned {
                live.requests
                    .get_mut()
                    .resize_with(roots.len(), Request::default);
            }
            live.sites = sites;
        }
        ctx
    }

    #[inline]
    pub(super) fn scope_row<M: LaneSet>(&self, f: &Frame<M>, lane: usize) -> u32 {
        if self.selected_scopes {
            f.request(lane)
        } else {
            f.rows[lane]
        }
    }

    // A supplied dollar can also be reached via a non-dollar expression.
    // Detaching a dotted destination cannot break a cycle through its root.
    pub(super) fn feeds_dollar(&self, row: u32, value: &Variable) -> bool {
        if !matches!(value, Variable::Object(_) | Variable::Array(_))
            || !matches!(
                self.initial
                    .get(row as usize)
                    .and_then(|s| s.local_str("$")),
                Some(Variable::Object(_))
            )
        {
            return false;
        }
        match self.roots.get(row).local_str("$") {
            Some(Variable::Object(dollar)) => value.reaches_any(&[Rc::as_ptr(dollar).cast()]),
            _ => false,
        }
    }

    fn live_site(&self, site: u32) -> Option<&(usize, Option<Arc<[FetchFastTarget]>>)> {
        self.live.as_ref()?.sites.get(site as usize)?.as_ref()
    }

    // All reads of a writable slot go through the same live handle,
    // including scalar projections, folds and fields absent before a write.
    pub(super) fn live_value<M: LaneSet>(
        &self,
        site: u32,
        f: &Frame<M>,
        lane: usize,
    ) -> Option<Variable> {
        let (slot, suffix) = self.live_site(site)?;
        let live = self.live.as_ref()?;
        let mut requests = live.requests.borrow_mut();
        let request = &mut requests[self.scope_row(f, lane) as usize];
        let value = if let Some(value) = request.slots.get(slot) {
            value.clone()
        } else {
            let column = &self.columns?.get(*slot)?.1;
            let value = column.variable(self.base + f.rows[lane] as usize);
            let value = if request.private {
                request.detach(value)
            } else {
                value
            };
            request.slots.insert(*slot, value.clone());
            value
        };
        Some(
            suffix
                .as_deref()
                .unwrap_or_default()
                .iter()
                .fold(value, Ops::member),
        )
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
            .find(|(p, r, ..)| *p == program && *r == reg)
            .map(|(_, _, c, _)| *c)
    }

    pub(super) fn origin(&self, program: u64, reg: Reg) -> Option<Origin> {
        if self.shared.is_empty() {
            return None;
        }
        self.views
            .iter()
            .rev()
            .find(|(p, r, ..)| *p == program && *r == reg)?
            .3
            .clone()
    }

    pub(super) fn items(&self, site: u32) -> Option<Origin> {
        (self.sharing(site) && self.live_site(site).is_none()).then(|| Origin {
            site,
            fields: Vec::new(),
        })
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

    pub(super) fn register(
        &mut self,
        program: u64,
        reg: Reg,
        column: Column<'a>,
        origin: Option<Origin>,
    ) {
        match self
            .views
            .iter_mut()
            .find(|(p, r, ..)| *p == program && *r == reg)
        {
            Some(slot) => *slot = (program, reg, column, origin),
            None => self.views.push((program, reg, column, origin)),
        }
    }

    #[inline]
    fn input(&self, site: u32) -> Option<&MemberInput<'a>> {
        if self.live_site(site).is_some() {
            return None;
        }
        let at = self
            .members
            .binary_search_by_key(&site, |(index, _)| *index)
            .ok()?;
        Some(&self.members[at].1)
    }

    #[inline]
    pub(super) fn member(&self, site: u32) -> Option<&MemberInput<'a>> {
        self.input(site)
            .filter(|input| !matches!(input, MemberInput::Field(_)))
    }

    // A projected path must run through its row-dependent writer. Only
    // unbound views (including packed providers) supply their own layout.
    #[inline]
    pub(super) fn field(&self, site: u32, parent: &Column<'a>, key: &str) -> Option<Column<'a>> {
        match self.input(site) {
            Some(MemberInput::Field(field)) => field.copied(),
            Some(_) => None,
            None => parent.field(key).copied(),
        }
    }

    pub(super) fn reset_receivers(&mut self) {
        if let Some(cache) = self.receivers.get_mut() {
            cache.get_mut().clear();
        }
    }

    #[inline]
    pub(super) fn sharing(&self, site: u32) -> bool {
        !self.shared.is_empty() && self.shared.binary_search(&site).is_ok()
    }

    pub(super) fn receiver(&self, site: u32, request: u32) -> RefMut<'_, Receiver> {
        let Binding::Column(slot) = self.bound[site as usize] else {
            unreachable!()
        };
        let cache = self.receivers.get_or_init(Default::default);
        RefMut::map(cache.borrow_mut(), |cache| {
            cache.entry((slot, request)).or_default()
        })
    }

    pub(super) fn shared_value(
        &self,
        site: u32,
        request: u32,
        column: &Column,
        row: usize,
    ) -> Variable {
        self.receiver(site, request).read(&[], column, row)
    }

    #[inline]
    pub(super) fn item_keys(&self, site: u32) -> Option<&'a dyn crate::lane::ItemKeys> {
        match self.record(site)? {
            RecordBinding::Packed(view) => view.item_keys(),
            _ => None,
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
    pub(super) fn layered(&self, site: u32) -> bool {
        match (self.columns, self.bound.get(site as usize)) {
            (Some(columns), Some(Binding::Column(index))) if *index < columns.len() => {
                columns.layered_at(*index)
            }
            _ => false,
        }
    }

    #[inline]
    pub(super) fn column(&self, site: u32) -> Option<Option<&'a Column<'a>>> {
        let columns = self.columns?;
        if self.live_site(site).is_some() {
            return None;
        }
        match self.bound.get(site as usize)? {
            Binding::Column(index) => Some(columns.get(*index).map(|(_, c)| c)),
            Binding::Absent => Some(None),
            Binding::Row => None,
        }
    }
}
