use super::*;
use crate::lane::builtins::Rows;
use crate::lane::compiler::Lookup;
use crate::lane::{Kinds, Mapping, Reader, Selection, Step, Storage};
use std::cell::OnceCell;

#[derive(Clone, Copy)]
enum Source<'p, 'a> {
    Input(View<'a>),
    Items(&'p Output<'a>),
    Linked(&'p Storage<'a>, &'p Mapping, Selection<'p>),
}

/// Optional projections on a record supplied by the caller. A provider can
/// answer a field or keys request without constructing the complete record.
/// Returning None defers to normal slot access and the ordinary kernel.
#[derive(Clone, Copy)]
pub enum Projection<'k> {
    Value,
    Field(&'k str),
    Keys,
}

pub trait Records {
    /// True only when the provider can guarantee a non-null record.
    fn is_record(&self, slot: Slot, row: usize) -> bool;
    fn project(&self, slot: Slot, row: usize, request: Projection<'_>) -> Option<Variable>;
}

pub(super) trait Enclosing<'a> {
    fn direct(&self, slot: Slot, row: usize) -> Cell<'a>;
    fn check(&self, slot: Slot, mode: Lookup, row: usize) -> Result<()>;
}
struct Outer<'p, 'a> {
    rows: &'p dyn Enclosing<'a>,
    offsets: &'p [usize],
    parents: OnceCell<Vec<usize>>,
}
impl Outer<'_, '_> {
    fn parent(&self, item: usize) -> usize {
        self.parents.get_or_init(|| {
            let mut parents = Vec::new();
            for (row, &end) in self.offsets[1..].iter().enumerate() {
                parents.resize(end, row)
            }
            parents
        })[item]
    }
}

/// Direct columns are resolved once per binding. A missing direct route means
/// "check the parent at this row", never an inferred type or shape promise.
pub struct Bound<'p, 'a> {
    pub(super) program: &'p Program,
    pub(super) evaluation: Option<&'p EvaluationContext>,
    origins: &'p [usize],
    source: Source<'p, 'a>,
    pub(super) records: Option<&'p dyn Records>,
    pub(super) root: Slot,
    readers: Vec<OnceCell<Reader<'p, 'a>>>,
    outer: Option<Outer<'p, 'a>>,
}

impl Program {
    pub fn bind<'p, 'a>(&'p self, view: impl Into<View<'a>>) -> Bound<'p, 'a> {
        Bound::over(self, Source::Input(view.into()), Slot::ROOT, None)
    }
    pub fn link<'p, 'a>(&'p self, map: &'p Mapping, storage: &'p Storage<'a>) -> Bound<'p, 'a> {
        assert!(
            map.connects(self.slots(), storage.layout()),
            "incompatible slot mapping"
        );
        let source = Source::Linked(storage, map, Selection::All);
        Bound::over(self, source, Slot::ROOT, None)
    }
    pub fn evaluate_with<'a>(
        &self,
        view: impl Into<View<'a>>,
        options: RuntimeOptions,
    ) -> std::result::Result<Variable, IsolateError> {
        let evaluation = options.start();
        let binding = self.bind(view).with_context(&evaluation);
        Runner::new().one(&binding).map(|v| v.materialize())
    }
    pub fn evaluate<'a>(
        &self,
        view: impl Into<View<'a>>,
    ) -> std::result::Result<Variable, IsolateError> {
        let binding = self.bind(view);
        assert_eq!(binding.len(), 1, "evaluate expects one row");
        Runner::new().one(&binding).map(|v| v.materialize())
    }
}

impl<'p, 'a> Bound<'p, 'a> {
    fn over(
        program: &'p Program,
        source: Source<'p, 'a>,
        root: Slot,
        evaluation: Option<&'p EvaluationContext>,
    ) -> Self {
        Self {
            program,
            root,
            evaluation,
            origins: &[],
            records: None,
            outer: None,
            source,
            readers: vec![OnceCell::new(); program.slots().len()],
        }
    }
    pub(super) fn view<'b>(&'b self, column: Column<'a>, root: Slot) -> Bound<'b, 'a> {
        let source = Source::Input(column.into());
        Bound::over(self.program, source, root, self.evaluation)
    }
    pub(super) fn items<'b>(&'b self, rows: &'b Output<'a>, root: Slot) -> Bound<'b, 'a> {
        Bound::over(self.program, Source::Items(rows), root, self.evaluation)
    }
    pub(super) fn within(mut self, rows: &'p dyn Enclosing<'a>, offsets: &'p [usize]) -> Self {
        let parents = OnceCell::new();
        self.outer = Some(Outer {
            rows,
            offsets,
            parents,
        });
        self
    }
    fn outer(&self, mut s: Slot) -> Option<&Outer<'p, 'a>> {
        let outer = self.outer.as_ref()?;
        let slots = self.program.slots();
        while !matches!(slots[s].step, Step::Scope) {
            s = slots[s].parent
        }
        (s.index() < self.root.index()).then_some(outer)
    }
    pub(super) fn reader(&self, s: Slot) -> &Reader<'p, 'a> {
        self.readers[s.index()].get_or_init(|| {
            let path = &self.program.slots()[s];
            match self.source {
                Source::Linked(storage, map, _) => storage.reader(map[s]),
                Source::Input(view) if s == self.root => view.into(),
                Source::Items(rows) if s == self.root => rows.into(),
                _ if matches!(path.step, Step::Scope) => Reader::default(),
                _ => self.reader(path.parent).clone().project(&path.step),
            }
        })
    }
    pub fn with_origins(mut self, origins: &'p [usize]) -> Self {
        self.origins = origins;
        self
    }
    pub(super) fn origin(&self, row: usize) -> usize {
        let row = self.physical(row);
        self.origins.get(row).copied().unwrap_or(row)
    }
    pub fn with_context(mut self, evaluation: &'p EvaluationContext) -> Self {
        self.evaluation = Some(evaluation);
        self
    }
    /// The provider receives expression-local slots and physical storage rows.
    pub fn with_records(mut self, records: &'p dyn Records) -> Self {
        self.records = Some(records);
        self
    }
    pub(super) fn physical(&self, row: usize) -> usize {
        match self.source {
            Source::Linked(_, _, Selection::Indices(rows)) => rows[row],
            _ => row,
        }
    }
    pub(super) fn known_record(&self, s: Slot, row: usize) -> bool {
        self.records
            .is_some_and(|p| p.is_record(s, self.physical(row)))
    }
    pub(super) fn projection(
        &self,
        s: Slot,
        row: usize,
        request: Projection<'_>,
    ) -> Option<Cell<'a>> {
        self.records?
            .project(s, self.physical(row), request)
            .map(Into::into)
    }
    /// Selection is in caller slot order, independent of input view layout.
    pub fn select(mut self, indices: &'p [usize]) -> Self {
        let Source::Linked(storage, map, _) = self.source else {
            panic!("select input views before binding")
        };
        self.source = Source::Linked(storage, map, Selection::Indices(indices));
        self
    }
    pub fn program(&self) -> &Program {
        self.program
    }
    pub fn len(&self) -> usize {
        match self.source {
            Source::Input(v) => v.len(),
            Source::Items(rows) => rows.len(),
            Source::Linked(s, _, Selection::All) => s.len(),
            Source::Linked(_, _, Selection::Indices(rows)) => rows.len(),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub(super) fn aligned(&self) -> bool {
        !matches!(self.source, Source::Linked(_, _, Selection::Indices(_)))
    }
    pub(super) fn column(&self, s: Slot) -> Option<Column<'_>> {
        if self.records.is_some() && s == self.root || !self.aligned() {
            return None;
        }
        self.reader(s).column().filter(|c| c.len() >= self.len())
    }
    pub(super) fn observe(&self, s: Slot, row: usize) -> Cell<'_> {
        match self.source {
            Source::Linked(..) => self.reader(s).observe(self.physical(row)),
            _ => self.direct(s, row),
        }
    }
    pub(super) fn grouped(&self, s: Slot) -> Option<(&'p [usize], &'p std::rc::Rc<Output<'a>>)> {
        self.reader(s).grouped().filter(|_| self.aligned())
    }
    pub(super) fn stored_rows(
        &self,
        s: Slot,
    ) -> Option<(
        &'p [usize],
        &'p Storage<'a>,
        Slot,
        &'p Mapping,
        Selection<'p>,
        &'p [(usize, Cell<'a>)],
    )> {
        let Source::Linked(storage, map, selection) = self.source else {
            return None;
        };
        let (offsets, child, item, exceptions) = storage.list_rows(map[s])?;
        Some((offsets, child, item, map, selection, exceptions))
    }
    pub(super) fn element(&self, s: Slot, row: usize, i: usize) -> Option<Cell<'a>> {
        match self.source {
            Source::Linked(storage, map, _) if self.records.is_none() => {
                storage.element(map[s], self.physical(row), i)
            }
            _ => None,
        }
    }
    pub(super) fn dense_offsets(&self, s: Slot) -> Option<&'p [usize]> {
        let (offsets, _, _, _, _, exceptions) = self.stored_rows(s)?;
        exceptions.is_empty().then_some(offsets)
    }
    pub(super) fn list(&self, s: Slot) -> Option<(&'a [usize], &'a Column<'a>)> {
        let column = self.reader(s).input().filter(|_| self.aligned())?;
        let (o, c) = column.items()?;
        (o.len() == self.len() + 1).then_some((o, c))
    }
    pub(super) fn gather(&self, s: Slot, domain: Domain, out: &mut Output<'a>) -> bool {
        if let Some(outer) = self.outer(s) {
            out.collect_typed(domain.len, |i| {
                if domain.active(i) {
                    outer.rows.direct(s, outer.parent(i))
                } else {
                    Cell::Missing
                }
            });
            return true;
        }
        let reader = self.reader(s);
        if self.records.is_some() || reader.stored() {
            return false;
        }
        let Some(column) = reader.column() else {
            out.collect_typed(domain.len, |i| {
                if domain.active(i) {
                    self.direct(s, i)
                } else {
                    Cell::Missing
                }
            });
            return true;
        };
        let Source::Linked(storage, _, Selection::Indices(indices)) = self.source else {
            return false;
        };
        let len = storage.len();
        if column.len() < len || indices.iter().any(|&i| i >= len) {
            return false;
        }
        match column {
            Column::I64(v) => out.integers().extend(indices.iter().map(|&i| v[i])),
            Column::Decimal(v) => out.decimals().extend(indices.iter().map(|&i| v[i])),
            Column::Bool(v) => out.booleans().extend(indices.iter().map(|&i| v[i])),
            _ => {
                let Some(numbers) =
                    crate::lane::kernels::Numbers::column(column).filter(|v| v.integer_base())
                else {
                    return false;
                };
                out.collect_integers(indices.len(), |row| {
                    numbers
                        .checked_integer(indices[row])
                        .ok_or_else(|| self.direct(s, row))
                })
            }
        }
        true
    }
    #[inline]
    pub(super) fn direct(&self, s: Slot, row: usize) -> Cell<'a> {
        if let Some(outer) = self.outer(s) {
            return outer.rows.direct(s, outer.parent(row));
        }
        if self.records.is_some() {
            if let Some(v) = self.projection(s, row, Projection::Value) {
                return v;
            }
        }
        self.reader(s).at(self.physical(row))
    }
    pub(super) fn in_input(&self, s: Slot) -> bool {
        match self.source {
            Source::Linked(data, map, _) => {
                let path = &data.layout()[map[s]];
                path.parent == map[self.root] && !matches!(path.step, Step::Scope)
            }
            _ => true,
        }
    }
    pub(super) fn check(&self, s: Slot, mode: Lookup, row: usize) -> Result<()> {
        if let Some(outer) = self.outer(s) {
            return outer.rows.check(s, mode, outer.parent(row));
        }
        if mode == Lookup::Identifier && self.in_input(s) {
            let root = self.observe_root(row);
            if !root.is_record() && !root.is_null() {
                return Err(Kernel::unsupported("FetchEnv"));
            }
        }
        Ok(())
    }
    pub(super) fn check_records(&self, s: Slot, mode: Lookup, domain: Domain, faults: &mut Faults) {
        if mode != Lookup::Identifier {
            return;
        }
        let known = match self.source {
            _ if self.outer(s).is_some() => false,
            Source::Linked(_, _, selection) => {
                let rows = (0..domain.len).filter(|&i| domain.active(i));
                let rows = || rows.filter_map(|i| selection.index(i)).collect::<Vec<_>>();
                let root = self.reader(self.root);
                root.scoped() || !self.in_input(s) || !root.kinds(&rows()).has(Kinds::PLAIN)
            }
            Source::Input(v) => matches!(v.column(), Column::Struct(_)),
            Source::Items(_) => false,
        };
        if known {
            return;
        }
        for i in 0..domain.len {
            if domain.active(i) && !faults.failed(i) {
                if let Err(e) = self.check(s, mode, i) {
                    faults.set(i, e)
                }
            }
        }
    }
    fn observe_root(&self, row: usize) -> Cell<'_> {
        self.reader(self.root).observe(self.physical(row))
    }
    pub(super) fn record(&self, row: usize) -> bool {
        let root = self.observe_root(row);
        root.is_record() || root.is_null() && matches!(self.source, Source::Linked(..))
    }
    pub(super) fn columnar(&self) -> bool {
        match self.source {
            Source::Input(v) => {
                matches!(v.column(), Column::Struct(_) | Column::Computed(..))
                    || v.len() > 1 && matches!(v.column(), Column::Any(_) | Column::Json(_))
            }
            Source::Linked(..) | Source::Items(_) => true,
        }
    }
}
impl Rows for Bound<'_, '_> {
    fn cell(&self, s: Slot, row: usize) -> Cell<'_> {
        match self.records {
            Some(_) => self.direct(s, row),
            None => self.observe(s, row),
        }
    }
}
impl<'a> Enclosing<'a> for Bound<'_, 'a> {
    fn direct(&self, s: Slot, row: usize) -> Cell<'a> {
        Bound::direct(self, s, row)
    }
    fn check(&self, s: Slot, mode: Lookup, row: usize) -> Result<()> {
        Bound::check(self, s, mode, row)
    }
}
