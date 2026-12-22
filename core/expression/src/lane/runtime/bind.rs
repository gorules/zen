use super::*;
use crate::lane::compiler::Lookup;
use crate::lane::{Mapping, Selection, Step, Storage};
use smallvec::SmallVec;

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

/// Direct columns are resolved once per binding. A missing direct route means
/// "check the parent at this row", never an inferred type or shape promise.
pub struct Bound<'p, 'a> {
    pub(super) program: &'p Program,
    pub(super) evaluation: Option<&'p EvaluationContext>,
    source: Source<'p, 'a>,
    pub(super) records: Option<&'p dyn Records>,
    pub(super) root: Slot,
    columns: SmallVec<[Option<Column<'a>>; 8]>,
}

impl Program {
    pub fn bind<'p, 'a>(&'p self, view: impl Into<View<'a>>) -> Bound<'p, 'a> {
        Bound::new(self, view.into(), Slot::ROOT, None)
    }
    pub fn link<'p, 'a>(&'p self, map: &'p Mapping, storage: &'p Storage<'a>) -> Bound<'p, 'a> {
        assert!(
            map.connects(self.slots(), storage.layout()),
            "incompatible slot mapping"
        );
        Bound {
            program: self,
            evaluation: None,
            records: None,
            source: Source::Linked(storage, map, Selection::All),
            root: Slot::ROOT,
            columns: SmallVec::new(),
        }
    }
    pub fn evaluate_with<'a>(
        &self,
        view: impl Into<View<'a>>,
        options: RuntimeOptions,
    ) -> std::result::Result<Variable, IsolateError> {
        let evaluation = options.start();
        Runner::new()
            .one(&self.bind(view).with_context(&evaluation))
            .map(|v| v.materialize())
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
    pub(super) fn new(
        program: &'p Program,
        view: View<'a>,
        root: Slot,
        evaluation: Option<&'p EvaluationContext>,
    ) -> Self {
        let mut columns: SmallVec<[Option<Column<'a>>; 8]> = SmallVec::new();
        if matches!(view.column(), Column::Struct(_) | Column::Computed(..)) || root != Slot::ROOT {
            for (s, path) in program.slots().iter() {
                let column = if s == root {
                    Some(view.column())
                } else if let Step::Field(key) = &path.step {
                    columns[path.parent.index()]
                        .and_then(|c| c.field(key))
                        .filter(|v| v.len() >= view.column().len())
                } else {
                    None
                };
                columns.push(column);
            }
        }
        Self {
            program,
            root,
            evaluation,
            records: None,
            source: Source::Input(view),
            columns,
        }
    }
    pub(super) fn items<'b>(&'b self, rows: &'b Output<'a>, root: Slot) -> Bound<'b, 'a> {
        Bound {
            program: self.program,
            evaluation: self.evaluation,
            records: None,
            source: Source::Items(rows),
            root,
            columns: SmallVec::new(),
        }
    }
    /// Bind one run's frozen time and draw stream to this expression.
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
    pub(super) fn column(&self, s: Slot) -> Option<Column<'_>> {
        if self.records.is_some() && s == self.root {
            return None;
        }
        match self.source {
            Source::Input(v) if matches!(v.selection(), Selection::All) => {
                self.columns.get(s.index()).copied().flatten()
            }
            Source::Input(_) => None,
            Source::Items(items) => (s == self.root).then(|| items.column()),
            Source::Linked(_, _, Selection::Indices(_)) => None,
            Source::Linked(storage, map, Selection::All) => {
                storage.column(map[s]).filter(|c| c.len() >= self.len())
            }
        }
    }
    pub(super) fn observe(&self, s: Slot, row: usize) -> Cell<'_> {
        match self.source {
            Source::Linked(storage, map, _) => storage.observe(map[s], self.physical(row)),
            _ => self.direct(s, row).unwrap_or_default(),
        }
    }
    pub(super) fn grouped(&self, s: Slot) -> Option<(&[usize], &std::rc::Rc<Output<'a>>)> {
        match self.source {
            Source::Linked(storage, map, Selection::All) => storage.grouped(map[s]),
            Source::Items(items) if s == self.root => items.grouped(),
            Source::Input(v) if matches!(v.selection(), Selection::All) => {
                match self.columns.get(s.index())?.as_ref()? {
                    Column::Groups(o, c)
                        if o.first() == Some(&0)
                            && o.last() == Some(&c.len())
                            && o.windows(2).all(|pair| pair[0] <= pair[1]) =>
                    {
                        Some((o, c))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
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
    pub(super) fn dense_offsets(&self, s: Slot) -> Option<&'p [usize]> {
        let (offsets, _, _, _, _, exceptions) = self.stored_rows(s)?;
        exceptions.is_empty().then_some(offsets)
    }
    pub(super) fn list(&self, s: Slot) -> Option<(&'a [usize], &'a Column<'a>)> {
        let column = match self.source {
            Source::Input(view) if matches!(view.selection(), Selection::All) => {
                self.columns.get(s.index()).copied().flatten()?
            }
            Source::Linked(storage, map, Selection::All) => storage.input(map[s])?,
            _ => return None,
        };
        let (o, c) = column.items()?;
        (o.len() == self.len() + 1).then_some((o, c))
    }
    /// Flat row leaves do not need a cached parent or an owned record.
    #[inline]
    pub(super) fn load(&self, s: Slot, mode: Lookup, row: usize) -> Option<Result<Cell<'a>>> {
        let Source::Input(view) = self.source else {
            if let Source::Linked(..) = self.source {
                if mode == Lookup::Identifier && self.in_input(s) && !self.record(row) {
                    return Some(Err(Kernel::unsupported("FetchEnv")));
                }
            }
            return self.direct(s, row).map(Ok);
        };
        if !self.columns.is_empty() {
            return self.direct(s, row).map(Ok);
        }
        let path = &self.program.slots()[s];
        if path.parent != self.root {
            return None;
        }
        let Step::Field(key) = &path.step else {
            return (s == self.root).then(|| Ok(view.at(row)));
        };
        Some(Self::field(
            view,
            row,
            key,
            mode,
            &mut s.index().saturating_sub(1),
        ))
    }
    #[inline]
    fn field(
        view: View<'a>,
        row: usize,
        key: &str,
        mode: Lookup,
        hint: &mut usize,
    ) -> Result<Cell<'a>> {
        match view.field(row, key, hint) {
            Some(v) => Ok(v),
            None if mode == Lookup::Identifier => Err(Kernel::unsupported("FetchEnv")),
            None => Ok(Cell::Missing),
        }
    }
    pub(super) fn project(
        &self,
        s: Slot,
        mode: Lookup,
        out: &mut Output<'a>,
        faults: &mut Faults,
        domain: Domain,
        prefixes: &mut Vec<Vec<Cell<'a>>>,
    ) -> bool {
        if !self.columns.is_empty() || s == self.root {
            return false;
        }
        let slots = self.program.slots();
        let path = &slots[s];
        let Step::Field(key) = &path.step else {
            return false;
        };
        let mut hint = s.index().saturating_sub(self.root.index() + 1);
        let parents = if path.parent == self.root {
            None
        } else {
            // Cache only complete projections. Masked arms must never consume
            // placeholders from a sibling that skipped some of these rows.
            if domain.mask.is_some() {
                return false;
            }
            let p = path.parent;
            if slots[p].parent != self.root {
                return false;
            }
            let Step::Field(name) = &slots[p].step else {
                return false;
            };
            if prefixes.len() <= p.index() {
                prefixes.resize_with(p.index() + 1, Vec::new)
            }
            let parents = &mut prefixes[p.index()];
            if parents.is_empty() {
                let mut pos = p.index().saturating_sub(self.root.index() + 1);
                parents.extend((0..domain.len).map(|i| match self.source {
                    Source::Input(v) => v.field(i, name, &mut pos).unwrap_or_default(),
                    Source::Items(rows) => rows.at(i).field_at(name, &mut pos),
                    Source::Linked(..) => unreachable!(),
                }));
            }
            Some(parents.as_slice())
        };
        out.collect_numeric(domain.len, |i| {
            if !domain.active(i) || faults.failed(i) {
                return Cell::Number(rust_decimal::Decimal::ZERO);
            }
            if let Some(rows) = parents {
                return rows[i].field_at(key, &mut hint);
            }
            match self.source {
                Source::Input(v) => Self::field(v, i, key, mode, &mut hint).unwrap_or_else(|e| {
                    faults.set(i, e);
                    Cell::Missing
                }),
                Source::Items(rows) => rows.at(i).field_at(key, &mut hint),
                Source::Linked(..) => unreachable!(),
            }
        });
        true
    }
    pub(super) fn dictionary(
        &self,
        s: Slot,
    ) -> Option<(&'a [usize], Column<'a>, Selection<'a>, Selection<'p>)> {
        let (column, outer, inner) = match self.source {
            Source::Input(v) => (
                self.columns.get(s.index()).copied().flatten()?,
                v.selection(),
                Selection::All,
            ),
            Source::Linked(data, map, inner) => {
                let v = data.input_view(map[s])?;
                (v.column(), v.selection(), inner)
            }
            _ => return None,
        };
        let Column::Dictionary(indices, values) = column else {
            return None;
        };
        Some((indices, *values, outer, inner))
    }
    pub(super) fn gather(&self, s: Slot, out: &mut Output<'a>) -> bool {
        if self.records.is_some() && s == self.root {
            return false;
        }
        let (indices, column, len) = match self.source {
            Source::Input(view) => {
                let Selection::Indices(rows) = view.selection() else {
                    return false;
                };
                (
                    rows,
                    self.columns.get(s.index()).copied().flatten(),
                    view.column().len(),
                )
            }
            Source::Linked(storage, map, Selection::Indices(rows)) => {
                (rows, storage.column(map[s]), storage.len())
            }
            _ => return false,
        };
        let Some(column) = column.filter(|c| c.len() >= len) else {
            return false;
        };
        macro_rules! gather {
            ($values:expr,$dst:expr) => {{
                let dst = $dst;
                dst.reserve(indices.len());
                for &i in indices {
                    if i >= len {
                        return false;
                    }
                    dst.push($values[i]);
                }
            }};
        }
        match column {
            Column::I64(v) => gather!(v, out.integers()),
            Column::Decimal(v) => gather!(v, out.decimals()),
            Column::Bool(v) => gather!(v, out.booleans()),
            _ => {
                let Some(numbers) =
                    crate::lane::kernels::Numbers::column(column).filter(|v| v.integer_base())
                else {
                    return false;
                };
                out.collect_integers(indices.len(), |row| {
                    let i = indices[row];
                    if i >= len {
                        return Err(Cell::Missing);
                    }
                    numbers
                        .checked_integer(i)
                        .ok_or_else(|| self.direct(s, row).unwrap_or_default())
                })
            }
        }
        true
    }
    pub(super) fn addressed(&self, s: Slot) -> bool {
        match self.source {
            Source::Items(_) => s == self.root,
            Source::Input(_) => self.columns.get(s.index()).is_some_and(Option::is_some),
            Source::Linked(..) => true,
        }
    }
    pub(super) fn direct(&self, s: Slot, row: usize) -> Option<Cell<'a>> {
        if self.records.is_some() {
            if let Some(v) = self.projection(s, row, Projection::Value) {
                return Some(v);
            }
        }
        match self.source {
            Source::Items(rows) => (s == self.root).then(|| rows.at(row)),
            Source::Input(v) if self.columns.is_empty() => (s == self.root).then(|| v.at(row)),
            Source::Input(v) => self.columns[s.index()]
                .map(|c| v.physical(row).map(|i| c.at(i)).unwrap_or_default()),
            Source::Linked(storage, map, selection) => Some(storage.at(
                map[s],
                match selection {
                    Selection::All => row,
                    Selection::Indices(rows) => rows[row],
                },
            )),
        }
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
    pub(super) fn check_records(&self, s: Slot, mode: Lookup, domain: Domain, faults: &mut Faults) {
        if mode != Lookup::Identifier {
            return;
        }
        let Source::Linked(storage, map, _) = self.source else {
            return;
        };
        if !self.in_input(s) || storage.record_scope(map[self.root]) {
            return;
        }
        for i in 0..domain.len {
            if domain.active(i) && !faults.failed(i) && !self.record(i) {
                faults.set(i, Kernel::unsupported("FetchEnv"));
            }
        }
    }
    pub(super) fn record(&self, row: usize) -> bool {
        match self.source {
            Source::Input(v) => v.at(row).is_record(),
            Source::Items(rows) => rows.at(row).is_record(),
            Source::Linked(storage, map, _) => {
                if storage.record_scope(map[self.root]) {
                    return true;
                }
                let root = storage.observe(map[self.root], self.physical(row));
                root.is_record() || root.is_null()
            }
        }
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
