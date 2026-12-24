use super::*;
use crate::lane::builtins::Rows;
use crate::lane::compiler::Lookup;
use crate::lane::kernels::Numbers;
use crate::lane::{Kinds, Lists, Mapping, Reader, Selection, Step, Storage};
use std::borrow::Cow;
use std::cell::OnceCell;
use zen_types::view::rows::{ByRow, Observe};

enum Backing<'p, 'a> {
    /// The record or item at the root, from which fields are projected.
    Root(Reader<'p, 'a>),
    Linked(&'p Storage<'a>, &'p Mapping),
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

/// What items ask of the rows around them.
pub(super) trait Enclosing<'a> {
    fn direct(&self, slot: Slot, row: usize) -> Cell<'a>;
    fn check(&self, slot: Slot, mode: Lookup, row: usize) -> Result<()>;
    fn record(&self, row: usize) -> bool;
    fn origin(&self, row: usize) -> usize;
}
struct Outer<'p, 'a> {
    rows: &'p dyn Enclosing<'a>,
    offsets: &'p [usize],
    parents: OnceCell<Vec<usize>>,
}
impl Outer<'_, '_> {
    fn parent(&self, item: usize) -> usize {
        (self.parents).get_or_init(|| Column::parents(self.offsets, 0..))[item]
    }
}

/// Direct columns are resolved once per binding. A missing direct route means
/// "check the parent at this row", never an inferred type or shape promise.
pub struct Bound<'p, 'a> {
    pub(super) program: &'p Program,
    pub(super) evaluation: Option<&'p EvaluationContext>,
    origins: &'p [usize],
    source: Backing<'p, 'a>,
    /// The rows of the source which are evaluated, in order.
    rows: Selection<'p>,
    pub(super) records: Option<&'p dyn Records>,
    pub(super) root: Slot,
    readers: Vec<OnceCell<Reader<'p, 'a>>>,
    outer: Option<Outer<'p, 'a>>,
}

impl Program {
    pub fn bind<'p, 'a>(&'p self, view: impl Into<View<'p, 'a>>) -> Bound<'p, 'a> {
        Bound::over(self, Backing::Root(view.into().into()), Slot::ROOT, None)
    }
    pub fn link<'p, 'a>(&'p self, map: &'p Mapping, storage: &'p Storage<'a>) -> Bound<'p, 'a> {
        assert!(
            map.connects(self.slots(), storage.layout()),
            "incompatible slot mapping"
        );
        Bound::over(self, Backing::Linked(storage, map), Slot::ROOT, None)
    }
    pub fn evaluate_with<'s, 'a>(
        &self,
        view: impl Into<View<'s, 'a>>,
        options: RuntimeOptions,
    ) -> std::result::Result<Variable, IsolateError> {
        let evaluation = options.start();
        let view: View = view.into();
        let binding = self.bind(view).with_context(&evaluation);
        Runner::new().one(&binding).map(|v| v.materialize())
    }
    pub fn evaluate<'s, 'a>(
        &self,
        view: impl Into<View<'s, 'a>>,
    ) -> std::result::Result<Variable, IsolateError> {
        self.evaluate_with(view, RuntimeOptions::default())
    }
}

impl<'p, 'a> Bound<'p, 'a> {
    fn over(
        program: &'p Program,
        source: Backing<'p, 'a>,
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
            rows: Selection::All,
            readers: vec![OnceCell::new(); program.slots().len()],
        }
    }
    /// The items of lists as rows of their own.
    pub(super) fn items<'b>(
        &'b self,
        items: Reader<'b, 'a>,
        rows: Selection<'b>,
        root: Slot,
    ) -> Bound<'b, 'a> {
        let source = Backing::Root(items);
        Bound {
            rows,
            ..Bound::over(self.program, source, root, self.evaluation)
        }
    }
    /// Some of the same items.
    pub(super) fn picked<'b>(&'b self, rows: &'b [usize]) -> Bound<'b, 'a> {
        self.items(
            self.reader(self.root).clone(),
            Selection::Indices(rows),
            self.root,
        )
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
            match &self.source {
                Backing::Linked(storage, map) => storage.reader(map[s]),
                Backing::Root(root) if s == self.root => root.clone(),
                _ if matches!(path.step, Step::Scope) => Reader::default(),
                _ => self.reader(path.parent).clone().project(&path.step),
            }
        })
    }
    pub fn with_origins(mut self, origins: &'p [usize]) -> Self {
        self.origins = origins;
        self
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
        self.rows.index(row).unwrap_or(usize::MAX)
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
        self.rows = Selection::Indices(indices);
        self
    }
    pub fn program(&self) -> &Program {
        self.program
    }
    pub fn len(&self) -> usize {
        match (self.rows, &self.source) {
            (Selection::Indices(rows), _) => rows.len(),
            (Selection::All, Backing::Root(root)) => root.len(),
            (Selection::All, Backing::Linked(data, _)) => data.len(),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// The rows of a column behind a slot, unless some have to be looked up.
    pub(super) fn view(&self, s: Slot) -> Option<View<'_, '_>> {
        if self.records.is_some() && s == self.root || self.outer(s).is_some() {
            return None;
        }
        let view = self.reader(s).view()?;
        match (self.rows, view.selection()) {
            (Selection::All, _) => Some(view),
            (Selection::Indices(rows), Selection::All) => Some(view.select(rows)),
            (Selection::Indices(_), Selection::Indices(_)) => None,
        }
    }
    pub(super) fn column(&self, s: Slot) -> Option<Column<'_>> {
        self.view(s)?.whole().filter(|c| c.len() >= self.len())
    }
    pub(super) fn observe(&self, s: Slot, row: usize) -> Cell<'_> {
        match self.outer(s) {
            Some(_) => self.direct(s, row),
            None => self.reader(s).observe(self.physical(row)),
        }
    }
    pub(super) fn lists(&self, s: Slot) -> Option<Lists<'_, 'a>> {
        if self.outer(s).is_some() || self.records.is_some() && s == self.root {
            return None;
        }
        Some(self.reader(s).lists()?.among(self.rows))
    }
    pub(super) fn element(&self, s: Slot, row: usize, i: usize) -> Option<Cell<'a>> {
        if self.records.is_some() || self.outer(s).is_some() {
            return None;
        }
        self.reader(s).element(self.physical(row), i)
    }
    pub(super) fn gather(&self, s: Slot, domain: Domain, out: &mut Output<'a>) -> bool {
        if let Some(outer) = self.outer(s) {
            // Items in a row share the value of their parent.
            let mut last = (usize::MAX, Cell::Missing);
            out.collect_typed(domain.len, |i| {
                if !domain.active(i) {
                    return Cell::Missing;
                }
                let parent = outer.parent(i);
                if last.0 != parent {
                    last = (parent, outer.rows.direct(s, parent))
                }
                last.1.clone()
            });
            return true;
        }
        let reader = self.reader(s);
        if self.records.is_some() || reader.stored() {
            return false;
        }
        let Some(view) = reader.view() else {
            let mut rows = (0..domain.len).filter(|&i| domain.active(i));
            let first = rows.next().map(|i| self.observe(s, i));
            if !matches!(first, Some(Cell::Number(_) | Cell::Bool(_))) {
                return false;
            }
            out.collect_typed(domain.len, |i| match domain.active(i) {
                true => self.direct(s, i),
                false => Cell::Missing,
            });
            return true;
        };
        let rows = match (self.rows, view.selection()) {
            (Selection::All, Selection::All) => return false,
            (Selection::Indices(rows), Selection::All) => Cow::Borrowed(rows),
            (Selection::All, Selection::Indices(rows)) => Cow::Borrowed(rows),
            (Selection::Indices(rows), below) => {
                let mut all = vec![];
                below.compose(rows, &mut all);
                Cow::Owned(all)
            }
        };
        let column = view.base();
        let len = column.len();
        if rows.iter().any(|&i| i >= len) {
            return false;
        }
        if !out.copy(column, rows.iter().copied()) {
            let Some(numbers) = Numbers::column(column).filter(|v| v.integer_base()) else {
                return false;
            };
            out.collect_integers(rows.len(), |i| {
                let number = numbers.checked_integer(rows[i]);
                number.ok_or_else(|| self.direct(s, i))
            })
        }
        true
    }
    pub(super) fn in_input(&self, s: Slot) -> bool {
        match &self.source {
            Backing::Linked(data, map) => {
                let path = &self.program.slots()[s];
                let stored = !matches!(data.layout()[map[s]].step, Step::Scope);
                path.parent == self.root && stored
                    || matches!(&path.step, Step::Field(k) if k == "$")
            }
            Backing::Root(_) => true,
        }
    }
    pub(super) fn check_records(&self, s: Slot, mode: Lookup, domain: Domain, faults: &mut Faults) {
        if mode != Lookup::Identifier {
            return;
        }
        let settled = |root: &Reader| {
            let rows = (0..domain.len).filter(|&i| domain.active(i));
            let rows = || rows.map(|i| self.physical(i)).collect::<Vec<_>>();
            root.scoped() || !self.in_input(s) || !root.kinds(&rows()).has(Kinds::FIELDLESS)
        };
        let known = match &self.source {
            _ if self.outer(s).is_some() => false,
            Backing::Linked(data, map) => map.record.is_none_or(|root| settled(&data.reader(root))),
            Backing::Root(root) => settled(root),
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
    #[inline]
    fn direct(&self, s: Slot, row: usize) -> Cell<'a> {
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
    fn check(&self, s: Slot, mode: Lookup, row: usize) -> Result<()> {
        if let Some(outer) = self.outer(s) {
            return outer.rows.check(s, mode, outer.parent(row));
        }
        if mode == Lookup::Identifier && self.in_input(s) {
            let root = self.observe_root(row);
            let given = || !matches!(self.observe(s, row), Cell::Missing);
            if !root.is_record() && !root.is_null() && !given() {
                return Err(Kernel::unsupported("FetchEnv"));
            }
        }
        Ok(())
    }
    fn record(&self, row: usize) -> bool {
        let outer = self.outer.as_ref();
        outer.map_or_else(
            || self.observe_root(row).is_record(),
            |outer| outer.rows.record(outer.parent(row)),
        )
    }
    fn origin(&self, row: usize) -> usize {
        if let Some(outer) = &self.outer {
            return outer.rows.origin(outer.parent(row));
        }
        let row = self.physical(row);
        self.origins.get(row).copied().unwrap_or(row)
    }
}
