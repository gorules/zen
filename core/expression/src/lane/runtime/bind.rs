use super::*;
use crate::lane::compiler::Lookup;
use crate::lane::{Mapping, Selection, Step, Storage};
use smallvec::SmallVec;

#[derive(Clone, Copy)]
enum Source<'p, 'a> {
    Input(View<'a>),
    Items(&'p [Cell<'a>]),
    Linked(&'p Storage<'a>, &'p Mapping),
}

/// Direct columns are resolved once per binding. A missing direct route means
/// "check the parent at this row", never an inferred type or shape promise.
pub struct Bound<'p, 'a> {
    pub(super) program: &'p Program,
    source: Source<'p, 'a>,
    pub(super) root: Slot,
    columns: SmallVec<[Option<Column<'a>>; 8]>,
}

impl Program {
    pub fn bind<'p, 'a>(&'p self, view: impl Into<View<'a>>) -> Bound<'p, 'a> {
        Bound::new(self, view.into(), Slot::ROOT)
    }
    pub fn link<'p, 'a>(&'p self, map: &'p Mapping, storage: &'p Storage<'a>) -> Bound<'p, 'a> {
        assert!(
            map.connects(self.slots(), storage.layout()),
            "incompatible slot mapping"
        );
        Bound {
            program: self,
            source: Source::Linked(storage, map),
            root: Slot::ROOT,
            columns: SmallVec::new(),
        }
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
    pub(super) fn new(program: &'p Program, view: View<'a>, root: Slot) -> Self {
        let mut columns: SmallVec<[Option<Column<'a>>; 8]> = SmallVec::new();
        if matches!(view.column(), Column::Struct(_)) || root != Slot::ROOT {
            for (s, path) in program.slots().iter() {
                let column = if s == root {
                    Some(view.column())
                } else if let Step::Field(key) = &path.step {
                    match columns[path.parent.index()] {
                        Some(Column::Struct(c)) => {
                            c.get(key).filter(|v| v.len() >= view.column().len())
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                columns.push(column);
            }
        }
        Self {
            program,
            root,
            source: Source::Input(view),
            columns,
        }
    }
    pub(super) fn items(program: &'p Program, rows: &'p [Cell<'a>], root: Slot) -> Self {
        Self {
            program,
            source: Source::Items(rows),
            root,
            columns: SmallVec::new(),
        }
    }
    pub fn program(&self) -> &Program {
        self.program
    }
    pub fn len(&self) -> usize {
        match self.source {
            Source::Input(v) => v.len(),
            Source::Items(rows) => rows.len(),
            Source::Linked(s, _) => s.len(),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub(super) fn column(&self, s: Slot) -> Option<Column<'_>> {
        match self.source {
            Source::Input(v) if matches!(v.selection(), Selection::All) => self.columns[s.index()],
            Source::Input(_) | Source::Items(_) => None,
            Source::Linked(storage, map) => {
                storage.column(map[s]).filter(|c| c.len() >= self.len())
            }
        }
    }
    pub(super) fn list(&self, s: Slot) -> Option<(&'a [usize], &'a Column<'a>)> {
        let Source::Input(view) = self.source else {
            return None;
        };
        if !matches!(view.selection(), Selection::All) {
            return None;
        }
        match self.columns[s.index()]? {
            Column::List(o, c)
                if o.len() == view.len() + 1
                    && o.first() == Some(&0)
                    && o.last() == Some(&c.len())
                    && o.windows(2).all(|w| w[0] <= w[1]) =>
            {
                Some((o, c))
            }
            _ => None,
        }
    }
    /// Flat row leaves do not need a cached parent or an owned record.
    #[inline]
    pub(super) fn load(&self, s: Slot, mode: Lookup, row: usize) -> Option<Result<Cell<'a>>> {
        let Source::Input(view) = self.source else {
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
                    Source::Items(rows) => rows[i].field_at(name, &mut pos),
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
                Source::Items(rows) => rows[i].field_at(key, &mut hint),
                Source::Linked(..) => unreachable!(),
            }
        });
        true
    }
    pub(super) fn gather(&self, s: Slot, out: &mut Output<'a>) -> bool {
        let Source::Input(view) = self.source else {
            return false;
        };
        let Selection::Indices(indices) = view.selection() else {
            return false;
        };
        let Some(column) = self.columns[s.index()] else {
            return false;
        };
        macro_rules! gather {
            ($values:expr,$dst:expr) => {{
                let dst = $dst;
                dst.reserve(indices.len());
                for &i in indices {
                    if i >= view.column().len() {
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
                    if i >= view.column().len() {
                        return Err(Cell::Missing);
                    }
                    numbers.checked_integer(i).ok_or_else(|| column.at(i))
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
        match self.source {
            Source::Items(rows) => (s == self.root).then(|| rows[row].clone()),
            Source::Input(v) if self.columns.is_empty() => (s == self.root).then(|| v.at(row)),
            Source::Input(v) => self.columns[s.index()]
                .map(|c| v.physical(row).map(|i| c.at(i)).unwrap_or_default()),
            Source::Linked(storage, map) => Some(storage.at(map[s], row)),
        }
    }
    pub(super) fn record(&self, row: usize) -> bool {
        match self.source {
            Source::Input(v) => v.at(row).is_record(),
            Source::Items(rows) => rows[row].is_record(),
            Source::Linked(..) => true,
        }
    }
    pub(super) fn columnar(&self) -> bool {
        match self.source {
            Source::Input(v) => {
                matches!(v.column(), Column::Struct(_))
                    || v.len() > 1 && matches!(v.column(), Column::Any(_) | Column::Json(_))
            }
            Source::Linked(..) | Source::Items(_) => true,
        }
    }
}
