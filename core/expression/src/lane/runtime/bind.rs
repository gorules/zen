use super::{
    Cell, Column, Domain, EvaluationContext, Faults, IsolateError, Kernel, Output, Program, Result,
    Runner, RuntimeOptions, Variable, View,
};
use crate::lane::builtins::Rows;
use crate::lane::compiler::{Lookup, Read, Source};
use crate::lane::kernels::Numbers;
use crate::lane::{Kinds, Lists, Reader, Selection, Slot, Storage};
use std::borrow::Cow;
use std::cell::OnceCell;
use zen_types::view::rows::{ByRow, Observe};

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
    /// True only when the provider can guarantee a non-null record. Without a
    /// slot it is asked for the input.
    fn is_record(&self, slot: Option<Slot>, row: usize) -> bool;
    fn project(&self, slot: Option<Slot>, row: usize, request: Projection<'_>) -> Option<Variable>;
}

/// What items ask of the rows around them.
pub(super) trait Enclosing<'a> {
    fn direct(&self, s: Read, row: usize) -> Cell<'a>;
    fn check(&self, s: Read, mode: Lookup, row: usize) -> Result<()>;
    fn record(&self, row: usize) -> bool;
    fn origin(&self, row: usize) -> usize;
}
struct Outer<'p, 'a> {
    rows: &'p dyn Enclosing<'a>,
    offsets: &'p [usize],
    parents: OnceCell<Cow<'p, [usize]>>,
}
impl Outer<'_, '_> {
    fn parents(&self) -> &[usize] {
        let parents = || Column::parents(self.offsets, 0..).into();
        self.parents.get_or_init(parents)
    }
    fn parent(&self, item: usize) -> usize {
        self.parents()[item]
    }
}

/// Few sources need no buffer of their own.
struct Readers<'p, 'a>([OnceCell<Reader<'p, 'a>>; 2], Vec<OnceCell<Reader<'p, 'a>>>);
impl<'p, 'a> Readers<'p, 'a> {
    fn new(sources: usize) -> Self {
        let rest = sources.saturating_sub(2);
        Self(Default::default(), vec![OnceCell::new(); rest])
    }
    fn at(&self, s: Read) -> &OnceCell<Reader<'p, 'a>> {
        let i = s.index();
        self.0.get(i).unwrap_or_else(|| &self.1[i - 2])
    }
}

/// Direct columns are resolved once per binding. A missing direct route means
/// "check the parent at this row", never an inferred type or shape promise.
pub struct Bound<'p, 'a> {
    pub(super) program: &'p Program,
    pub(super) evaluation: Option<&'p EvaluationContext>,
    origins: &'p [usize],
    storage: Option<&'p Storage<'a>>,
    /// The input, or the item of a loop. A path starts there.
    base: OnceCell<Reader<'p, 'a>>,
    /// The number of loops around.
    depth: usize,
    /// The rows of the source which are evaluated, in order.
    rows: Selection<'p>,
    pub(super) records: Option<&'p dyn Records>,
    readers: Readers<'p, 'a>,
    outer: Option<Outer<'p, 'a>>,
}

impl Program {
    pub fn bind<'p, 'a>(&'p self, view: impl Into<View<'p, 'a>>) -> Bound<'p, 'a> {
        Bound::over(self, None, Reader::from(view.into()).into(), 0)
    }
    /// Read the slots of a storage. Its layout is the one that the program was
    /// compiled for.
    pub fn link<'p, 'a>(&'p self, storage: &'p Storage<'a>) -> Bound<'p, 'a> {
        Bound::over(self, Some(storage), OnceCell::new(), 0)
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
        storage: Option<&'p Storage<'a>>,
        base: OnceCell<Reader<'p, 'a>>,
        depth: usize,
    ) -> Self {
        Self {
            program,
            storage,
            base,
            depth,
            evaluation: None,
            origins: &[],
            records: None,
            outer: None,
            rows: Selection::All,
            readers: Readers::new(program.sources.len()),
        }
    }
    fn frame<'b>(
        &'b self,
        items: Reader<'b, 'a>,
        rows: Selection<'b>,
        depth: usize,
    ) -> Bound<'b, 'a> {
        Bound {
            rows,
            evaluation: self.evaluation,
            ..Bound::over(self.program, None, items.into(), depth)
        }
    }
    /// The items of lists as rows of their own.
    pub(super) fn items<'b>(&'b self, items: Reader<'b, 'a>, rows: Selection<'b>) -> Bound<'b, 'a> {
        self.frame(items, rows, self.depth + 1)
    }
    /// Some of the same items.
    pub(super) fn picked<'b>(&'b self, rows: &'b [usize]) -> Bound<'b, 'a> {
        self.frame(self.base().clone(), Selection::Indices(rows), self.depth)
    }
    /// The item of a row.
    pub(super) fn item(&self, row: usize) -> Cell<'a> {
        self.base().at(self.physical(row))
    }
    pub(super) fn within(self, rows: &'p dyn Enclosing<'a>, offsets: &'p [usize]) -> Self {
        let parents = OnceCell::new();
        let outer = Some(Outer {
            rows,
            offsets,
            parents,
        });
        Self { outer, ..self }
    }
    /// As above, for items which are given with their rows.
    pub(super) fn below(self, rows: &'p dyn Enclosing<'a>, parents: &'p [usize]) -> Self {
        let parents = Cow::Borrowed(parents).into();
        let outer = Some(Outer {
            rows,
            offsets: &[],
            parents,
        });
        Self { outer, ..self }
    }
    pub(super) fn parents(&self) -> &[usize] {
        self.outer.as_ref().map_or(&[], Outer::parents)
    }
    fn outer(&self, s: Read) -> Option<&Outer<'p, 'a>> {
        let outer = self.outer.as_ref()?;
        (self.program.sources[s.index()].depth() < self.depth).then_some(outer)
    }
    fn base(&self) -> &Reader<'p, 'a> {
        let storage = || self.storage.expect("a storage or a view");
        (self.base).get_or_init(|| storage().reader(self.program.root))
    }
    pub(super) fn reader(&self, s: Read) -> &Reader<'p, 'a> {
        self.readers
            .at(s)
            .get_or_init(|| match &self.program.sources[s.index()] {
                Source::Slot(slot) => self.storage.expect("a linked program").reader(*slot),
                Source::Path(_, path) => {
                    let mut reader = self.base().clone();
                    path.iter().for_each(|step| reader.project(step));
                    reader
                }
            })
    }
    fn slot(&self, s: Read) -> Option<Slot> {
        match self.program.sources[s.index()] {
            Source::Slot(slot) => Some(slot),
            Source::Path(..) => None,
        }
    }
    /// Whether the rows have to ask a provider for the whole input.
    fn assembled(&self, s: Read) -> bool {
        self.records.is_some() && self.slot(s).is_none()
    }
    pub fn with_origins(mut self, origins: &'p [usize]) -> Self {
        self.origins = origins;
        self
    }
    pub fn with_context(mut self, evaluation: &'p EvaluationContext) -> Self {
        self.evaluation = Some(evaluation);
        self
    }
    /// The provider receives slots and rows of the storage.
    pub fn with_records(mut self, records: &'p dyn Records) -> Self {
        self.records = Some(records);
        self
    }
    pub(super) fn physical(&self, row: usize) -> usize {
        self.rows.index(row).unwrap_or(usize::MAX)
    }
    pub(super) fn known_record(&self, s: Read, row: usize) -> bool {
        self.records
            .is_some_and(|p| p.is_record(self.slot(s), self.physical(row)))
    }
    pub(super) fn projection(
        &self,
        s: Read,
        row: usize,
        request: Projection<'_>,
    ) -> Option<Cell<'a>> {
        self.records?
            .project(self.slot(s), self.physical(row), request)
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
        match self.rows {
            Selection::Indices(rows) => rows.len(),
            Selection::All => (self.storage).map_or_else(|| self.base().len(), Storage::len),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// The rows of a column behind a slot, unless some have to be looked up.
    pub(super) fn view(&self, s: Read) -> Option<View<'_, '_>> {
        if self.assembled(s) || self.outer(s).is_some() {
            return None;
        }
        let view = self.reader(s).view()?;
        match (self.rows, view.selection()) {
            (Selection::All, _) => Some(view),
            (Selection::Indices(rows), Selection::All) => Some(view.select(rows)),
            (Selection::Indices(_), Selection::Indices(_)) => None,
        }
    }
    pub(super) fn column(&self, s: Read) -> Option<Column<'_>> {
        self.view(s)?.whole().filter(|c| c.len() >= self.len())
    }
    pub(super) fn observe(&self, s: Read, row: usize) -> Cell<'_> {
        match self.outer(s) {
            Some(_) => self.direct(s, row),
            None => self.reader(s).observe(self.physical(row)),
        }
    }
    pub(super) fn lists(&self, s: Read) -> Option<Lists<'_, 'a>> {
        if self.outer(s).is_some() || self.assembled(s) {
            return None;
        }
        Some(self.reader(s).lists()?.among(self.rows))
    }
    pub(super) fn element(&self, s: Read, row: usize, i: usize) -> Option<Cell<'a>> {
        if self.records.is_some() || self.outer(s).is_some() {
            return None;
        }
        self.reader(s).element(self.physical(row), i)
    }
    pub(super) fn gather(&self, s: Read, domain: Domain, out: &mut Output<'a>) -> bool {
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
            out.collect_typed(domain.len, |i| match domain.active(i) {
                true => reader.at(self.physical(i)),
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
    pub(super) fn check_records(&self, s: Read, mode: Lookup, domain: Domain, faults: &mut Faults) {
        if mode != Lookup::Identifier {
            return;
        }
        let settled = |root: &Reader| {
            let rows = (0..domain.len).filter(|&i| domain.active(i));
            let rows = || rows.map(|i| self.physical(i)).collect::<Vec<_>>();
            root.scoped() || !root.kinds(&rows()).has(Kinds::FIELDLESS)
        };
        let known = match self.storage {
            _ if self.outer(s).is_some() => false,
            Some(data) => (self.program.record).is_none_or(|root| settled(&data.reader(root))),
            None => settled(self.base()),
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
        self.base().observe(self.physical(row))
    }
}
impl Rows for Bound<'_, '_> {
    fn cell(&self, s: Read, row: usize) -> Cell<'_> {
        match self.records {
            Some(_) => self.direct(s, row),
            None => self.observe(s, row),
        }
    }
}
impl<'a> Enclosing<'a> for Bound<'_, 'a> {
    #[inline]
    fn direct(&self, s: Read, row: usize) -> Cell<'a> {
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
    fn check(&self, s: Read, mode: Lookup, row: usize) -> Result<()> {
        if let Some(outer) = self.outer(s) {
            return outer.rows.check(s, mode, outer.parent(row));
        }
        if mode == Lookup::Identifier && !self.known_record(s, row) {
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
