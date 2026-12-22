use super::{Column, Slot, Slots, Step, ValueRef, View};
use crate::variable::Variable;
use rust_decimal::Decimal;
use std::cell::OnceCell;
use std::rc::Rc;

#[derive(Default, Debug)]
enum Kind {
    I64,
    Decimal,
    Bool,
    Lists,
    #[default]
    Values,
}

#[derive(Default, Debug)]
struct Lists<'a> {
    offsets: Vec<usize>,
    items: Rc<Output<'a>>,
}

/// Buffers retain capacity across type changes. A borrowed cell only points
/// into the input, never another register.
#[derive(Default, Debug)]
pub struct Output<'a> {
    kind: Kind,
    lists: Option<Box<Lists<'a>>>,
    ints: Vec<i64>,
    decimals: Vec<Decimal>,
    bools: Vec<bool>,
    values: Vec<ValueRef<'a>>,
    // Empty for a dense buffer. A nonzero entry indexes an exceptional
    // value (including null, missing or an integer widened to Decimal).
    exceptions: Vec<usize>,
}
impl<'a> Output<'a> {
    pub fn new() -> Self {
        Self::default()
    }
    /// Populate one child buffer for the entire domain. Reuse it only
    /// when no selected row or earlier output still holds the old version.
    pub fn lists(&mut self, offsets: &[usize]) -> &mut Self {
        self.reset(Kind::Lists);
        let lists = self.lists.get_or_insert_with(Default::default);
        lists.offsets.clear();
        lists.offsets.extend_from_slice(offsets);
        Rc::get_mut(&mut lists.items).unwrap()
    }
    pub fn grouped(&self) -> Option<(&[usize], &Rc<Self>)> {
        if !matches!(self.kind, Kind::Lists) || !self.exceptions.is_empty() {
            return None;
        }
        let lists = self.lists.as_ref()?;
        Some((&lists.offsets, &lists.items))
    }
    /// Keep a numeric buffer as long as any numbers are present. In a
    /// completely nonnumeric projection the values vector is already dense.
    pub fn collect_numeric(&mut self, n: usize, mut get: impl FnMut(usize) -> ValueRef<'a>) {
        self.values();
        for i in 0..n {
            match get(i) {
                ValueRef::Number(value) => {
                    self.kind = Kind::Decimal;
                    self.exceptions.extend(1..=i);
                    self.decimals.resize(n, Decimal::ZERO);
                    self.decimals[..i].fill(Decimal::ZERO);
                    self.decimals[i] = value;
                    Self::fill(
                        &mut self.decimals[i + 1..],
                        &mut self.values,
                        &mut self.exceptions,
                        i + 1,
                        |j| match get(j) {
                            ValueRef::Number(x) => Ok(x),
                            other => Err(other),
                        },
                    );
                    return;
                }
                other => {
                    if i == 0 {
                        self.values.reserve(n)
                    }
                    self.values.push(other)
                }
            }
        }
    }

    /// Recover a typed lane after selecting among heterogeneous sources.
    pub fn collect_typed(&mut self, n: usize, mut get: impl FnMut(usize) -> ValueRef<'a>) {
        self.collect_numeric(n, &mut get);
        if !matches!(self.kind, Kind::Values)
            || !self.values.iter().any(|c| matches!(c, ValueRef::Bool(_)))
        {
            return;
        }
        self.kind = Kind::Bool;
        self.bools.clear();
        self.bools.resize(n, false);
        let mut used = 0;
        for i in 0..n {
            if let ValueRef::Bool(flag) = self.values[i] {
                self.bools[i] = flag
            } else {
                self.values.swap(i, used);
                used += 1;
                self.exceptions.resize(i + 1, 0);
                self.exceptions[i] = used
            }
        }
        self.values.truncate(used)
    }
    /// Collect exact integers with sparse wider or nonnumeric results.
    #[inline]
    pub fn collect_integers(
        &mut self,
        n: usize,
        get: impl FnMut(usize) -> Result<i64, ValueRef<'a>>,
    ) {
        self.integer_slice(n);
        Self::fill(
            &mut self.ints,
            &mut self.values,
            &mut self.exceptions,
            0,
            get,
        );
    }
    /// Keep checked arithmetic on the typed buffer. Only a failed check
    /// needs to construct a cell or record a diagnostic.
    #[inline]
    pub fn collect_checked_decimals(
        &mut self,
        n: usize,
        mut get: impl FnMut(usize) -> Option<Decimal>,
        mut exception: impl FnMut(usize) -> ValueRef<'a>,
    ) {
        self.reset(Kind::Decimal);
        self.decimals.clear();
        self.decimals.extend((0..n).map(|i| {
            get(i).unwrap_or_else(|| {
                Self::override_cell(&mut self.values, &mut self.exceptions, i, exception(i));
                Decimal::ZERO
            })
        }));
    }
    /// Fill a known decimal destination. Only exceptional rows need cells.
    #[inline]
    pub fn collect_decimals(
        &mut self,
        n: usize,
        get: impl FnMut(usize) -> Result<Decimal, ValueRef<'a>>,
    ) {
        self.reset(Kind::Decimal);
        self.decimals.resize(n, Decimal::ZERO);
        Self::fill(
            &mut self.decimals,
            &mut self.values,
            &mut self.exceptions,
            0,
            get,
        );
    }
    #[inline(always)]
    fn fill<T: Default>(
        dst: &mut [T],
        values: &mut Vec<ValueRef<'a>>,
        exceptions: &mut Vec<usize>,
        start: usize,
        mut get: impl FnMut(usize) -> Result<T, ValueRef<'a>>,
    ) {
        for (i, d) in (start..).zip(dst) {
            *d = match get(i) {
                Ok(v) => v,
                Err(other) => {
                    Self::override_cell(values, exceptions, i, other);
                    T::default()
                }
            }
        }
    }
    /// Override an existing cell without expanding all other rows.
    pub fn replace(&mut self, row: usize, v: ValueRef<'a>) {
        assert!(row < self.len());
        if self.exception(row).is_some() {
            Self::override_cell(&mut self.values, &mut self.exceptions, row, v);
            return;
        }
        match (&self.kind, v) {
            (Kind::Values, v) => self.values[row] = v,
            (Kind::Decimal, ValueRef::Number(n)) => self.decimals[row] = n,
            (Kind::Bool, ValueRef::Bool(b)) => self.bools[row] = b,
            (_, v) => Self::override_cell(&mut self.values, &mut self.exceptions, row, v),
        }
    }
    #[inline(never)]
    fn override_cell(
        values: &mut Vec<ValueRef<'a>>,
        exceptions: &mut Vec<usize>,
        row: usize,
        v: ValueRef<'a>,
    ) {
        if exceptions.len() <= row {
            exceptions.resize(row + 1, 0)
        }
        let id = &mut exceptions[row];
        if *id == 0 {
            values.push(v);
            *id = values.len()
        } else {
            values[*id - 1] = v
        }
    }
    #[inline]
    /// A language result is present even if it came from a missing input.
    /// Numeric buffers have no work here except for their exceptional cells.
    pub fn resolve_missing(&mut self) {
        for value in &mut self.values {
            if matches!(value, ValueRef::Missing) {
                *value = ValueRef::Null
            }
        }
    }
    pub fn exception(&self, row: usize) -> Option<&ValueRef<'a>> {
        let id = *self.exceptions.get(row)?;
        if id == 0 {
            None
        } else {
            Some(&self.values[id - 1])
        }
    }
    pub fn exception_rows(&self) -> impl Iterator<Item = usize> + '_ {
        self.exceptions
            .iter()
            .enumerate()
            .filter_map(|(i, &id)| (id != 0).then_some(i))
    }
    pub fn len(&self) -> usize {
        self.base().len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn column(&self) -> Column<'_> {
        if self.exceptions.is_empty() {
            self.base()
        } else {
            Column::Overlay(self)
        }
    }
    /// Physical buffer. Consumers must honor exception(row) when reading it.
    pub fn base(&self) -> Column<'_> {
        match self.kind {
            Kind::I64 => Column::I64(&self.ints),
            Kind::Decimal => Column::Decimal(&self.decimals),
            Kind::Bool => Column::Bool(&self.bools),
            Kind::Values => Column::Refs(&self.values),
            Kind::Lists => {
                let lists = self.lists.as_ref().unwrap();
                Column::Groups(&lists.offsets, &lists.items)
            }
        }
    }
    pub fn at(&self, row: usize) -> ValueRef<'a> {
        if let Some(cell) = self.exception(row) {
            return cell.clone();
        }
        match self.kind {
            Kind::I64 => self.ints.get(row).map(|n| ValueRef::Number((*n).into())),
            Kind::Decimal => self.decimals.get(row).copied().map(ValueRef::Number),
            Kind::Bool => self.bools.get(row).copied().map(ValueRef::Bool),
            Kind::Values => self.values.get(row).cloned(),
            Kind::Lists => {
                let lists = self.lists.as_ref().unwrap();
                let Some(&end) = lists.offsets.get(row.saturating_add(1)) else {
                    return ValueRef::Missing;
                };
                let start = lists.offsets[row];
                (start <= end && end <= lists.items.len())
                    .then(|| ValueRef::Items(lists.items.clone(), start..end))
            }
        }
        .unwrap_or_default()
    }
    fn reset(&mut self, kind: Kind) {
        if matches!(self.kind, Kind::Lists) {
            let lists = self.lists.as_mut().unwrap();
            if let Some(items) = Rc::get_mut(&mut lists.items) {
                items.clear()
            } else {
                self.lists = None
            }
        }
        self.kind = kind;
        self.exceptions.clear();
        self.values.clear();
    }
    /// Entries retain their previous contents until overwritten by the caller.
    pub fn integer_slice(&mut self, n: usize) -> &mut [i64] {
        self.reset(Kind::I64);
        self.ints.resize(n, 0);
        &mut self.ints
    }
    pub fn integers(&mut self) -> &mut Vec<i64> {
        self.reset(Kind::I64);
        self.ints.clear();
        &mut self.ints
    }
    pub fn decimals(&mut self) -> &mut Vec<Decimal> {
        self.reset(Kind::Decimal);
        self.decimals.clear();
        &mut self.decimals
    }
    pub fn booleans(&mut self) -> &mut Vec<bool> {
        self.reset(Kind::Bool);
        self.bools.clear();
        &mut self.bools
    }
    pub fn values(&mut self) -> &mut Vec<ValueRef<'a>> {
        self.reset(Kind::Values);
        &mut self.values
    }
    pub fn integer_buffer(&mut self) -> Option<&mut [i64]> {
        (self.exceptions.is_empty() && matches!(self.kind, Kind::I64)).then_some(&mut self.ints)
    }
    /// Widen the current buffer for heterogeneous updates.
    pub fn cells(&mut self) -> &mut [ValueRef<'a>] {
        if !matches!(self.kind, Kind::Values) {
            if self.exceptions.is_empty() {
                for i in 0..self.len() {
                    self.values.push(self.at(i))
                }
            } else {
                self.values = (0..self.len()).map(|i| self.at(i)).collect();
                self.exceptions.clear();
            }
            self.kind = Kind::Values;
            self.lists = None;
        }
        &mut self.values
    }
    /// Keep the logical row positions when a consumer rejects some results.
    pub fn mask(&mut self, valid: impl Fn(usize) -> bool) {
        for i in 0..self.len() {
            if !valid(i) {
                self.replace(i, ValueRef::Missing)
            }
        }
    }
    pub fn clear(&mut self) {
        self.values();
    }
}
impl<'a> From<&'a Output<'a>> for View<'a> {
    fn from(v: &'a Output<'a>) -> Self {
        v.column().into()
    }
}

enum Binding<'a> {
    Input(View<'a>),
    Parent(Column<'a>, std::rc::Rc<[usize]>),
    Calculated(Output<'a>),
    Shared(Rc<Output<'a>>),
    List(usize, Slot),
    Forward(Slot),
    Unbound,
}

struct Domain<'a> {
    exceptions: Vec<(usize, ValueRef<'a>)>,
    offsets: Vec<usize>,
    data: Box<Storage<'a>>,
}

impl<'v> Domain<'v> {
    fn owned(&self, item: Slot, row: usize, detach: bool) -> ValueRef<'v> {
        if let Some(v) = self.absence(row) {
            return v;
        }
        let range = self.offsets[row]..self.offsets[row + 1];
        Variable::from_array(
            range
                .map(|i| self.data.read(item, i, detach).materialize())
                .collect(),
        )
        .into()
    }
    fn absence(&self, row: usize) -> Option<ValueRef<'v>> {
        let k = self.exceptions.binary_search_by_key(&row, |v| v.0).ok()?;
        Some(self.exceptions[k].1.clone())
    }
}

/// Caller-owned addresses in logical row order. A parent replacement shadows
/// older descendants. A later child write is projected into the parent only
/// when the whole parent is requested.
pub struct Storage<'a> {
    layout: &'a Slots,
    rows: usize,
    bindings: Vec<Binding<'a>>,
    patched: Vec<bool>,
    children: Vec<Vec<Slot>>,
    // Opt-in identity for stable versions. Allocate cell storage on the
    // first whole-value read, never on a projected field read.
    retained: Vec<Option<OnceCell<Vec<OnceCell<Option<Variable>>>>>>,
    inherited: Vec<Option<Slot>>,
    published: Vec<bool>,
    dirty: Vec<bool>,
    written: Vec<Slot>,
    buffers: Vec<Output<'a>>,
    retaining: bool,
    // Empty masks mean all rows. Sparse parent stores can invalidate an
    // older descendant for just one row without rewriting the others.
    active: Vec<Vec<bool>>,
    domains: Vec<Domain<'a>>,
    used: usize,
}
impl std::fmt::Debug for Storage<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Storage")
            .field("rows", &self.rows)
            .field("written", &self.written.len())
            .finish()
    }
}
impl<'a> Storage<'a> {
    pub fn new(layout: &'a Slots, rows: usize) -> Self {
        Self {
            layout,
            rows,
            bindings: (0..layout.len()).map(|_| Binding::Unbound).collect(),
            patched: vec![false; layout.len()],
            children: vec![vec![]; layout.len()],
            retained: vec![None; layout.len()],
            inherited: vec![None; layout.len()],
            published: vec![false; layout.len()],
            dirty: vec![false; layout.len()],
            written: Vec::new(),
            buffers: Vec::new(),
            retaining: false,
            active: vec![Vec::new(); layout.len()],
            domains: Vec::new(),
            used: 0,
        }
    }
    /// Reset a reusable frame and return calculated buffers to its scratch pool.
    pub fn reset(&mut self, rows: usize, pool: &mut Vec<Output<'a>>) {
        self.clear(rows);
        pool.append(&mut self.buffers);
    }

    pub fn clear(&mut self, rows: usize) {
        self.rows = rows;
        for slot in self.written.drain(..) {
            let i = slot.index();
            if let Binding::Calculated(mut old) =
                std::mem::replace(&mut self.bindings[i], Binding::Unbound)
            {
                old.clear();
                self.buffers.push(old);
            }
            self.patched[i] = false;
            self.children[i].clear();
            self.active[i].clear();
            self.retained[i] = None;
            self.dirty[i] = false;
            self.published[i] = false;
        }
        self.retaining = false;
        for domain in &mut self.domains[..self.used] {
            domain.data.clear(0)
        }
        self.used = 0;
    }
    fn touch(&mut self, s: Slot) {
        if !std::mem::replace(&mut self.dirty[s.index()], true) {
            self.written.push(s)
        }
    }
    pub fn buffer(&mut self) -> Output<'a> {
        self.buffers.pop().unwrap_or_default()
    }
    pub fn recycle(&mut self, mut out: Output<'a>) {
        out.clear();
        self.buffers.push(out)
    }
    /// Consume the old versions before committing any writes. Logical
    /// selections may repeat or permute every row, even at full width.
    pub fn write(
        &mut self,
        slot: Slot,
        rows: &[usize],
        mut get: impl FnMut(&Self, usize) -> ValueRef<'a>,
    ) -> usize {
        let mut out = self.buffer();
        out.collect_typed(rows.len(), |i| get(self, rows[i]));
        self.commit(slot, rows, out)
    }
    pub fn commit(&mut self, slot: Slot, rows: &[usize], out: Output<'a>) -> usize {
        if rows.len() == self.rows && rows.iter().copied().eq(0..self.rows) {
            self.set(slot, out);
            0
        } else {
            let visits = self.publish_selected(slot, rows, &out);
            self.recycle(out);
            visits
        }
    }
    pub fn set(&mut self, slot: Slot, out: Output<'a>) {
        let old = self.publish(slot, out);
        if !old.is_empty() {
            self.recycle(old)
        }
    }
    /// Retain the identity of a version for repeated whole-record and
    /// list reads. Use only for stable data with no external mutable aliases.
    pub fn retain(&mut self, slot: Slot) {
        self.touch(slot);
        self.retaining = true;
        self.retained[slot.index()].get_or_insert_with(OnceCell::new);
    }
    fn invalidate(&mut self, slot: Slot, rows: Option<&[usize]>) {
        if !self.retaining {
            return;
        }
        for s in std::iter::once(slot)
            .chain(self.layout.ancestors(slot))
            .chain(self.layout.descendants(slot))
        {
            let Some(cache) = self.retained[s.index()].as_mut() else {
                continue;
            };
            if let Some(rows) = rows {
                if let Some(cells) = cache.get_mut() {
                    for &r in rows {
                        if let Some(cell) = cells.get_mut(r) {
                            cell.take();
                        }
                    }
                }
            } else {
                cache.take();
            }
        }
    }
    pub fn bind_view(&mut self, slot: Slot, view: View<'a>) {
        assert_eq!(view.len(), self.rows);
        self.replace(slot, Binding::Input(view));
    }

    /// Parent indices are shared by every ancestor read in the domain.
    /// Borrow an input view or copy just the projected computed column.
    pub fn bind_parent(&mut self, slot: Slot, parent: &Storage<'a>, rows: &std::rc::Rc<[usize]>) {
        assert_eq!(rows.len(), self.rows);
        if let Some(v) = parent.input_view(slot) {
            let parents = match v.selection() {
                super::Selection::All => rows.clone(),
                selected => {
                    let mut indices = Vec::new();
                    selected.compose(rows, &mut indices);
                    indices.into()
                }
            };
            self.replace(slot, Binding::Parent(v.column(), parents));
        } else {
            let mut out = self.buffer();
            out.collect_typed(self.rows, |i| parent.at(slot, rows[i]));
            self.set(slot, out)
        }
    }

    /// Only borrowed inputs may outlive the current borrow of storage.
    pub fn record_scope(&self, s: Slot) -> bool {
        self.patched[s.index()] || matches!(self.input(s), Some(Column::Struct(_)))
    }
    pub fn input(&self, s: Slot) -> Option<Column<'a>> {
        if self.patched[s.index()] || !self.active[s.index()].is_empty() {
            return None;
        }
        self.input_base(s)
    }
    /// Project a borrowed input without discarding its logical selection.
    pub fn input_view(&self, s: Slot) -> Option<View<'a>> {
        if self.patched[s.index()] || !self.active[s.index()].is_empty() {
            return None;
        }
        self.base_view(s)
    }
    fn base_view(&self, s: Slot) -> Option<View<'a>> {
        if !self.active[s.index()].is_empty() {
            return None;
        }
        match self.bindings[s.index()] {
            Binding::Input(view) => Some(view),
            Binding::Forward(source) => self.input_view(source),
            Binding::Unbound => {
                let path = &self.layout[s];
                let Step::Field(name) = &path.step else {
                    return None;
                };
                let parent = self.base_view(path.parent)?;
                let column = parent.column.field(name)?;
                Some(View { column, ..parent })
            }
            _ => None,
        }
    }
    fn input_base(&self, s: Slot) -> Option<Column<'a>> {
        self.base_view(s)
            .filter(|v| matches!(v.selection(), super::Selection::All))
            .map(View::column)
    }

    /// Copy only selected cells on subsequent updates. Return the number of
    /// cells initialized or written, including first-use mask initialization.
    pub fn publish_selected(&mut self, slot: Slot, rows: &[usize], out: &Output<'a>) -> usize {
        assert_eq!(rows.len(), out.len());
        if rows.is_empty() {
            return 0;
        }
        self.invalidate(slot, Some(rows));
        let index = slot.index();
        let mut visits = 0;
        let mut initialized = 0;
        if !matches!(self.bindings[index], Binding::Calculated(_)) {
            // Seed the typed buffer from the increasing prefix of the
            // selection. Repeated/unsorted writes still commit in order.
            self.touch(slot);
            let mut initial = self.buffer();
            initial.collect_typed(self.rows, |r| {
                if rows.get(initialized) == Some(&r) {
                    initialized += 1;
                    out.at(initialized - 1)
                } else {
                    self.base(slot, r)
                }
            });
            visits += self.rows;
            self.bindings[index] = Binding::Calculated(initial);
            self.patch(slot);
        }
        let Binding::Calculated(dst) = &mut self.bindings[index] else {
            unreachable!()
        };
        for (i, &r) in rows.iter().enumerate() {
            if r >= self.rows {
                continue;
            }
            if i >= initialized {
                dst.replace(r, out.at(i));
            }
            if !self.active[index].is_empty() {
                self.active[index][r] = true
            }
            visits += 1;
        }
        if self.patched[index] {
            for s in self.layout.descendants(slot) {
                let child = s.index();
                if matches!(self.bindings[child], Binding::Unbound) && !self.patched[child] {
                    continue;
                }
                let mask = &mut self.active[child];
                if mask.is_empty() {
                    mask.resize(self.rows, true);
                    visits += self.rows
                }
                for &r in rows {
                    if r < self.rows {
                        mask[r] = false;
                        visits += 1
                    }
                }
            }
        }
        visits
    }

    /// Store a nested domain once. More than one version may project its
    /// offsets, each with a different item result slot.
    fn list_binding(&self, s: Slot) -> Option<(usize, Slot)> {
        if self.patched[s.index()] || !self.active[s.index()].is_empty() {
            return None;
        }
        match self.bindings[s.index()] {
            Binding::List(id, item) => Some((id, item)),
            _ => self.list_binding(self.forwarded(s)?),
        }
    }
    pub fn list(&self, s: Slot) -> Option<(&[usize], &Storage<'a>, Slot)> {
        let (o, d, item, exceptions) = self.list_rows(s)?;
        exceptions.is_empty().then_some((o, d, item))
    }
    /// Exceptional parents own no item range. Consumers which can distinguish
    /// them from empty lists may still borrow the regular rows directly.
    pub fn list_rows(
        &self,
        s: Slot,
    ) -> Option<(&[usize], &Storage<'a>, Slot, &[(usize, ValueRef<'a>)])> {
        let (id, item) = self.list_binding(s)?;
        let domain = &self.domains[id];
        Some((&domain.offsets, &domain.data, item, &domain.exceptions))
    }
    pub fn list_offsets(&self, s: Slot) -> Option<&[usize]> {
        let (id, _) = self.list_binding(s)?;
        Some(&self.domains[id].offsets)
    }
    /// Sparse null and missing parents have no children. Keep them distinct
    /// from real empty arrays and exclude them from dense list borrowing.
    pub fn list_absences(&mut self, s: Slot, absent: Vec<(usize, bool)>) {
        self.list_exceptions(
            s,
            absent
                .into_iter()
                .map(|(r, null)| {
                    (
                        r,
                        if null {
                            ValueRef::Null
                        } else {
                            ValueRef::Missing
                        },
                    )
                })
                .collect(),
        )
    }
    pub fn list_exceptions(&mut self, s: Slot, absent: Vec<(usize, ValueRef<'a>)>) {
        let (id, _) = self.list_binding(s).expect("expected list");
        let domain = &mut self.domains[id];
        assert!(
            absent.windows(2).all(|p| p[0].0 < p[1].0)
                && absent
                    .iter()
                    .all(|&(i, _)| i < self.rows && domain.offsets[i] == domain.offsets[i + 1])
        );
        domain.exceptions = absent;
    }
    pub fn replace_list_exceptions(&mut self, s: Slot, rows: &[usize], out: &Output<'a>) {
        self.invalidate(s, Some(rows));
        let (id, _) = self.list_binding(s).expect("expected list");
        let cells = &mut self.domains[id].exceptions;
        for (i, &r) in rows.iter().enumerate() {
            let k = cells
                .binary_search_by_key(&r, |v| v.0)
                .expect("expected exceptional parent");
            cells[k].1 = out.at(i)
        }
    }
    fn domain(&mut self, layout: &'a Slots) -> usize {
        let id = self.used;
        self.used += 1;
        if id == self.domains.len() {
            self.domains.push(Domain {
                offsets: vec![],
                exceptions: vec![],
                data: Box::new(Self::new(layout, 0)),
            })
        } else if !std::ptr::eq(layout, self.domains[id].data.layout) {
            *self.domains[id].data = Self::new(layout, 0);
        }
        id
    }
    /// Stable grouping from arrival order to item order. The callback fills
    /// the ordinary slot buffers in the reusable child domain.
    pub fn group(
        &mut self,
        slot: Slot,
        active: &[usize],
        parents: &[usize],
        build: impl FnOnce(&mut Self, &[usize], &[Slot]),
    ) {
        let vacant = self.vacant(slot);
        let (items, fields) = self.layout.items(slot);
        let id = self.domain(items);
        let d = &mut self.domains[id];
        d.offsets.clear();
        d.offsets.resize(self.rows + 1, 0);
        for &r in parents {
            d.offsets[r + 1] += 1
        }
        for i in 0..self.rows {
            d.offsets[i + 1] += d.offsets[i]
        }
        let mut cursor = d.offsets[..self.rows].to_vec();
        let mut order = vec![0; parents.len()];
        for (i, &r) in parents.iter().enumerate() {
            order[cursor[r]] = i;
            cursor[r] += 1
        }
        d.data.clear(parents.len());
        build(&mut d.data, &order, fields);
        d.exceptions.clear();
        if active.len() == self.rows {
            self.replace(slot, Binding::List(id, Slot::ROOT));
        } else if vacant {
            cursor.fill(0);
            for &r in active {
                cursor[r] = 1
            }
            d.exceptions.extend(
                (0..self.rows)
                    .filter(|&r| cursor[r] == 0)
                    .map(|r| (r, ValueRef::Missing)),
            );
            self.replace(slot, Binding::List(id, Slot::ROOT));
        } else {
            // A partial replacement can coexist with an earlier list version.
            // Freeze only the selected arrays before releasing the scratch domain.
            self.write(slot, active, |data, r| {
                data.domains[id].owned(Slot::ROOT, r, false)
            });
            self.used -= 1;
        }
    }
    /// Only a fresh scope can omit inactive parents. A later partial
    /// publication has to preserve the rows from its earlier version.
    pub fn vacant(&self, s: Slot) -> bool {
        std::iter::once(s)
            .chain(self.layout.ancestors(s))
            .all(|p| matches!(self.bindings[p.index()], Binding::Unbound))
            && !self.patched[s.index()]
    }
    pub fn publish_items(
        &mut self,
        slot: Slot,
        rows: &[usize],
        offsets: Vec<usize>,
        child: &mut Self,
        item: Slot,
    ) {
        if rows.len() == self.rows {
            self.publish_list(slot, offsets, child, item);
            return;
        }
        assert!(self.vacant(slot));
        let mut full = Vec::with_capacity(self.rows + 1);
        let mut absent = Vec::with_capacity(self.rows - rows.len());
        full.push(0);
        let mut k = 0;
        for r in 0..self.rows {
            if rows.get(k) == Some(&r) {
                k += 1
            } else {
                absent.push((r, false))
            }
            full.push(offsets[k])
        }
        self.publish_list(slot, full, child, item);
        self.list_absences(slot, absent);
    }
    pub fn publish_list(
        &mut self,
        slot: Slot,
        offsets: Vec<usize>,
        child: &mut Storage<'a>,
        item: Slot,
    ) {
        assert!(std::ptr::eq(self.layout, child.layout));
        assert!(
            offsets.len() == self.rows + 1
                && offsets.first() == Some(&0)
                && offsets.last() == Some(&child.len())
                && offsets.windows(2).all(|w| w[0] <= w[1])
        );
        let id = self.domain(self.layout);
        let domain = &mut self.domains[id];
        domain.offsets = offsets;
        domain.exceptions.clear();
        std::mem::swap(&mut *domain.data, child);
        self.replace(slot, Binding::List(id, item));
    }
    /// Temporarily lend a domain to a downstream block in the same plan.
    /// Exchange again before accessing either list.
    pub fn exchange_list(&mut self, slot: Slot, child: &mut Storage<'a>) {
        assert!(std::ptr::eq(self.layout, child.layout));
        let (id, _) = self.list_binding(slot).expect("expected list");
        std::mem::swap(&mut *self.domains[id].data, child);
    }
    pub fn project_list(&mut self, slot: Slot, source: Slot, item: Slot) {
        let (id, _) = self.list_binding(source).expect("expected list");
        self.replace(slot, Binding::List(id, item));
    }
    // A published dense list, including an empty array, is a present
    // field. Its children need not be assembled to prove that fact.
    fn dense_field(&self, field: Slot) -> bool {
        self.active[field.index()].is_empty()
            && match &self.bindings[field.index()] {
                Binding::Calculated(output) => output.values.is_empty(),
                Binding::List(id, _) => self.domains[*id].exceptions.is_empty(),
                _ => false,
            }
    }
    /// An immutable forwarded field can itself be a complete record.
    /// This proves presence, not whether merging two records is a shallow copy.
    pub fn present_field(&self, s: Slot) -> bool {
        let origin = self.origin(s);
        self.dense_field(origin)
            || self.patched[origin.index()]
                && matches!(self.bindings[origin.index()], Binding::Unbound)
                && self.children[origin.index()]
                    .iter()
                    .all(|&c| self.present_field(c))
    }
    /// Does merging this value into an empty result preserve it?
    pub fn normalized(&self, s: Slot) -> bool {
        if matches!(self.bindings[s.index()], Binding::Forward(_)) {
            return (0..self.rows).all(|r| self.flat_row(s, r, None));
        }
        if self.list(s).is_some() {
            return true;
        }
        if let Some(Column::Struct(c)) = self.input(s) {
            return c.fields.iter().all(|(_, v)| {
                matches!(
                    v,
                    Column::I64(_)
                        | Column::Bool(_)
                        | Column::Decimal(_)
                        | Column::Text(_)
                        | Column::Struct(_)
                )
            });
        }
        matches!(self.bindings[s.index()], Binding::Unbound)
            && self.patched[s.index()]
            && self.children[s.index()]
                .iter()
                .all(|&field| self.present_field(field))
    }

    pub fn omit_null_fields(&mut self, record: Slot, rows: &[usize]) -> bool {
        if !matches!(self.bindings[record.index()], Binding::Unbound)
            || !self.patched[record.index()]
        {
            return false;
        }
        self.invalidate(record, Some(rows));
        // A projection with every field omitted must still produce {}.
        // The caller's record merge handles this exceptional shape.
        if !self.children[record.index()]
            .iter()
            .any(|&field| self.present_field(field))
            && rows.iter().any(|&r| {
                self.children[record.index()]
                    .iter()
                    .all(|&s| self.at(s, r).is_null())
            })
        {
            return false;
        }
        for child in &self.children[record.index()] {
            if let Binding::Calculated(out) = &mut self.bindings[child.index()] {
                if out.values.is_empty() {
                    continue;
                }
                if rows.len() == self.rows {
                    for v in &mut out.values {
                        if matches!(v, ValueRef::Null) {
                            *v = ValueRef::Missing
                        }
                    }
                } else {
                    for &r in rows {
                        if matches!(out.at(r), ValueRef::Null) {
                            out.replace(r, ValueRef::Missing)
                        }
                    }
                }
            }
        }
        true
    }
    pub fn layout(&self) -> &'a Slots {
        self.layout
    }
    pub fn len(&self) -> usize {
        self.rows
    }
    pub fn is_empty(&self) -> bool {
        self.rows == 0
    }
    pub fn bind(&mut self, slot: Slot, column: Column<'a>) {
        self.replace(slot, Binding::Input(column.into()));
    }
    /// Project an earlier, immutable scope through a new address. The
    /// caller keeps the source alive and unchanged until reset.
    pub fn forward(&mut self, target: Slot, source: Slot) {
        if matches!(self.bindings[target.index()],Binding::Forward(s) if s==source) {
            return;
        }
        assert!(
            source.index() < target.index() && !self.layout.ancestors(target).any(|p| p == source)
        );
        let source = self.origin(source);
        self.replace(target, Binding::Forward(source));
        // Link inherited projections once. Only consult these links while
        // the parent is a Forward. Rebinding the parent invalidates them.
        for &child in self.layout.children(target) {
            self.inherited[child.index()] = self
                .layout
                .get(source, self.layout[child].step.clone())
                .map(|s| self.origin(s));
        }
    }
    fn origin(&self, mut s: Slot) -> Slot {
        while !self.patched[s.index()] && self.retained[s.index()].is_none() {
            let Some(next) = self.forwarded(s) else { break };
            s = next;
        }
        s
    }
    /// Null removes an existing field in a merge. Missing leaves it alone.
    /// Reuse a complete immutable version when no recursive merge is needed.
    pub fn merge_field(&mut self, target: Slot, prior: Slot, value: Slot, rows: &[usize]) -> usize {
        if rows.len() == self.rows
            && rows.iter().copied().eq(0..self.rows)
            && value.index() < target.index()
            && (self.dense_field(value)
                || rows.iter().all(|&r| {
                    let v = self.observe(value, r);
                    !v.is_null() && (!v.is_record() || !self.observe(prior, r).is_record())
                }))
        {
            self.forward(target, value);
            return 0;
        }
        self.write(target, rows, |data, r| match data.at(value, r) {
            ValueRef::Missing => data.at(prior, r),
            ValueRef::Null => ValueRef::Missing,
            v if v.is_record() && data.observe(prior, r).is_record() => data
                .at(prior, r)
                .materialize()
                .merge_clone(&v.materialize())
                .into(),
            v => v,
        })
    }
    /// Merging two records with a common base can skip that base only
    /// when doing so cannot erase nulls or recursively merge objects.
    /// With a required ancestor, also rule out any field deletion.
    pub fn flat_row(&self, mut s: Slot, row: usize, ancestor: Option<Slot>) -> bool {
        loop {
            if !self.active[s.index()].is_empty() {
                return false;
            }
            for &child in &self.children[s.index()] {
                let v = self.observe(child, row);
                if v.is_record()
                    || matches!(v, ValueRef::Null)
                    || (matches!(v, ValueRef::Missing)
                        && ancestor.is_some_and(|base| {
                            !matches!(
                                self.observe(base, row).project(&self.layout[child].step),
                                ValueRef::Missing
                            )
                        }))
                {
                    return false;
                }
            }
            if let Binding::Forward(prior) = self.bindings[s.index()] {
                if Some(s) != ancestor {
                    s = prior;
                    continue;
                }
            }
            if ancestor.is_some_and(|a| a != s) {
                return false;
            }
            return match self.base(s, row) {
                ValueRef::Owned(Variable::Object(o)) => o
                    .borrow()
                    .values()
                    .all(|v| !matches!(v, Variable::Null | Variable::Object(_))),
                ValueRef::Json(serde_json::Value::Object(o)) => {
                    o.values().all(|v| !v.is_null() && !v.is_object())
                }
                ValueRef::Record(c, i) => c
                    .fields
                    .iter()
                    .all(|(_, v)| !matches!(v.at(i), ValueRef::Null) && !v.at(i).is_record()),
                _ => false,
            };
        }
    }
    fn forwarded(&self, s: Slot) -> Option<Slot> {
        if !self.active[s.index()].is_empty() {
            return None;
        }
        match self.bindings[s.index()] {
            Binding::Forward(source) => Some(source),
            Binding::Unbound if !matches!(self.layout[s].step, Step::Scope) => {
                let path = &self.layout[s];
                if matches!(self.bindings[path.parent.index()], Binding::Forward(_)) {
                    self.inherited[s.index()]
                } else {
                    self.layout
                        .get(self.forwarded(path.parent)?, path.step.clone())
                }
            }
            _ => None,
        }
    }
    /// Publish atomically after execution, even when the destination is an operand.
    pub fn publish(&mut self, slot: Slot, out: Output<'a>) -> Output<'a> {
        assert_eq!(self.rows, out.len());
        match self.replace(slot, Binding::Calculated(out)) {
            Binding::Calculated(old) => old,
            _ => Output::new(),
        }
    }
    fn replace(&mut self, slot: Slot, next: Binding<'a>) -> Binding<'a> {
        self.touch(slot);
        self.invalidate(slot, None);
        if self.patched[slot.index()] {
            for s in self.layout.descendants(slot) {
                let index = s.index();
                if let Binding::Calculated(old) =
                    std::mem::replace(&mut self.bindings[index], Binding::Unbound)
                {
                    self.recycle(old);
                }
                self.published[index] = false;
                self.patched[index] = false;
                self.children[index].clear();
                self.active[index].clear();
            }
        }
        self.active[slot.index()].clear();
        self.patched[slot.index()] = false;
        self.children[slot.index()].clear();
        self.patch(slot);
        std::mem::replace(&mut self.bindings[slot.index()], next)
    }
    // Retain insertion order independently of when the linker first read a key.
    fn patch(&mut self, mut child: Slot) {
        while !matches!(self.layout[child].step, Step::Scope) {
            let parent = self.layout[child].parent;
            self.touch(parent);
            if !std::mem::replace(&mut self.published[child.index()], true) {
                self.children[parent.index()].push(child)
            }
            if self.patched[parent.index()] {
                break;
            }
            self.patched[parent.index()] = true;
            child = parent;
        }
    }
    /// Borrow a computed list across frame and expression boundaries.
    pub fn grouped(&self, s: Slot) -> Option<(&[usize], &Rc<Output<'a>>)> {
        let s = self.origin(s);
        if self.patched[s.index()] || !self.active[s.index()].is_empty() {
            return None;
        }
        match &self.bindings[s.index()] {
            Binding::Calculated(o) => o.grouped(),
            Binding::Shared(o) => o.grouped(),
            _ => match self.input(s)? {
                Column::Groups(o, c)
                    if o.first() == Some(&0)
                        && o.last() == Some(&c.len())
                        && o.windows(2).all(|r| r[0] <= r[1]) =>
                {
                    Some((o, c))
                }
                _ => None,
            },
        }
    }
    pub fn bind_shared(&mut self, s: Slot, items: Rc<Output<'a>>) {
        assert_eq!(self.rows, items.len());
        self.replace(s, Binding::Shared(items));
    }
    pub fn column(&self, s: Slot) -> Option<Column<'_>> {
        if self.patched[s.index()] || !self.active[s.index()].is_empty() {
            return None;
        }
        match &self.bindings[s.index()] {
            Binding::Input(c) => matches!(c.selection(), super::Selection::All).then(|| c.column()),
            Binding::Calculated(o) => Some(o.column()),
            Binding::Shared(o) => Some(o.column()),
            Binding::Parent(column, parents) => Some(Column::Dictionary(parents, column)),
            Binding::List(..) => None,
            Binding::Forward(source) => self.column(*source),
            Binding::Unbound => self
                .forwarded(s)
                .map_or_else(|| self.input(s), |source| self.column(source)),
        }
    }
    fn base(&self, s: Slot, row: usize) -> ValueRef<'a> {
        if self.active[s.index()].get(row) == Some(&false) {
            return match &self.layout[s].step {
                Step::Scope => ValueRef::Missing,
                step => self.base(self.layout[s].parent, row).project(step),
            };
        }
        match &self.bindings[s.index()] {
            Binding::List(id, slot) => self.domains[*id].owned(*slot, row, false),
            Binding::Parent(column, parents) => column.at(parents[row]),
            Binding::Input(c) => c.at(row),
            Binding::Forward(source) => self.at(*source, row),
            Binding::Calculated(o) => o.at(row),
            Binding::Shared(o) => o.at(row),
            Binding::Unbound => {
                let path = &self.layout[s];
                if matches!(path.step, Step::Scope) {
                    return ValueRef::Missing;
                }
                // An unmentioned key is inherited from the same base.
                // Project through intervening overlays without assembling
                // every older record just to read a single leaf.
                let mut parent = path.parent;
                if matches!(self.bindings[parent.index()], Binding::Forward(_))
                    && let Some(src) = self.inherited[s.index()]
                {
                    return self.at(src, row);
                }
                while let Binding::Forward(source) = self.bindings[parent.index()] {
                    if !self.active[parent.index()].is_empty() {
                        break;
                    }
                    if let Some(field) = self.layout.get(source, path.step.clone()) {
                        if self.patched[field.index()]
                            || !matches!(self.bindings[field.index()], Binding::Unbound)
                        {
                            return self.at(field, row);
                        }
                    }
                    parent = source;
                }
                if let Step::Index(i) = path.step
                    && let Some((id, item)) = self.list_binding(parent)
                {
                    let d = &self.domains[id];
                    if let Some(v) = d.absence(row) {
                        return v.element(i);
                    }
                    return if i < d.offsets[row + 1] - d.offsets[row] {
                        d.data.at(item, d.offsets[row] + i)
                    } else {
                        ValueRef::Missing
                    };
                }
                self.base(parent, row).project(&path.step)
            }
        }
    }
    /// Borrow a version without converting records or lists to owned objects.
    /// The borrow keeps all projections valid until the next write or reset.
    pub fn view(&self, s: Slot) -> View<'_> {
        self.column(s).unwrap_or(Column::Computed(self, s)).into()
    }
    pub fn observe(&self, s: Slot, row: usize) -> ValueRef<'_> {
        if row >= self.rows {
            return ValueRef::Missing;
        }
        let s = self.origin(s);
        if !self.patched[s.index()] {
            if let Some((id, _)) = self.list_binding(s) {
                return self.domains[id]
                    .absence(row)
                    .unwrap_or(ValueRef::Computed(self, s, row));
            }
            if matches!(self.bindings[s.index()], Binding::Unbound)
                && !matches!(self.layout[s].step, Step::Scope)
            {
                return self.inherit(s, row);
            }
            if let Binding::Forward(src) = self.bindings[s.index()]
                && self.active[s.index()].is_empty()
            {
                return self.observe(src, row);
            }
            return self.base(s, row);
        }
        let mut root = s;
        while let Binding::Forward(source) = self.bindings[root.index()] {
            root = source
        }
        let base = match self.bindings[root.index()] {
            Binding::List(..) => return ValueRef::Computed(self, s, row),
            Binding::Unbound => self.inherit(root, row),
            _ => self.base(root, row),
        };
        match base {
            ValueRef::Missing if !self.present(s, row) => ValueRef::Missing,
            ValueRef::Missing => ValueRef::Computed(self, s, row),
            v if v.is_record() || v.list_len().is_some() => ValueRef::Computed(self, s, row),
            other => other,
        }
    }
    fn present(&self, mut s: Slot, row: usize) -> bool {
        loop {
            if self.children[s.index()].iter().any(|&child| {
                if self.active[child.index()].get(row) == Some(&false)
                    && !self.patched[child.index()]
                {
                    return false;
                }
                match &self.bindings[child.index()] {
                    Binding::Unbound => self.present(child, row),
                    Binding::Calculated(out) => {
                        !matches!(out.at(row), ValueRef::Missing) || self.present(child, row)
                    }
                    _ => !matches!(self.observe(child, row), ValueRef::Missing),
                }
            }) {
                return true;
            }
            let Binding::Forward(src) = self.bindings[s.index()] else {
                return false;
            };
            s = src
        }
    }
    fn inherit(&self, s: Slot, row: usize) -> ValueRef<'_> {
        let p = &self.layout[s];
        if matches!(p.step, Step::Scope) {
            return ValueRef::Missing;
        }
        match self.bindings[p.parent.index()] {
            Binding::Forward(src) => self.project(src, row, p.step.clone()),
            Binding::List(..) => self.project_base(p.parent, row, &p.step),
            Binding::Unbound => self.inherit(p.parent, row).project(&p.step),
            _ => self.base(p.parent, row).project(&p.step),
        }
    }
    pub(super) fn length(&self, mut s: Slot, row: usize) -> Option<usize> {
        while let Binding::Forward(source) = self.bindings[s.index()] {
            s = source
        }
        match self.bindings[s.index()] {
            Binding::List(id, _) => {
                let d = &self.domains[id];
                if let Some(v) = d.absence(row) {
                    return v.list_len();
                }
                Some(d.offsets[row + 1] - d.offsets[row])
            }
            Binding::Unbound => self.inherit(s, row).list_len(),
            _ => self.base(s, row).list_len(),
        }
    }
    pub(super) fn project(&self, mut s: Slot, row: usize, step: Step) -> ValueRef<'_> {
        loop {
            if let Some(field) = self.layout.get(s, step.clone()) {
                return self.observe(field, row);
            }
            let Binding::Forward(src) = self.bindings[s.index()] else {
                break;
            };
            s = src
        }
        self.project_base(s, row, &step)
    }
    fn project_base(&self, s: Slot, row: usize, step: &Step) -> ValueRef<'_> {
        match self.bindings[s.index()] {
            Binding::List(id, item) => {
                let d = &self.domains[id];
                if let Some(v) = d.absence(row) {
                    return v.project(step);
                }
                if let Step::Index(i) = *step
                    && i < d.offsets[row + 1] - d.offsets[row]
                {
                    d.data.observe(item, d.offsets[row] + i)
                } else {
                    ValueRef::Missing
                }
            }
            Binding::Unbound => self.inherit(s, row).project(step),
            _ => self.base(s, row).project(step),
        }
    }
    pub(super) fn keys(&self, s: Slot, row: usize, visit: &mut dyn FnMut(&str)) {
        let mut layers = smallvec::SmallVec::<[Slot; 8]>::new();
        let mut root = s;
        while let Binding::Forward(src) = self.bindings[root.index()] {
            layers.push(root);
            root = src
        }
        if matches!(self.bindings[root.index()], Binding::List(..)) {
            return;
        }
        layers.push(root);
        let mut seen = ahash::HashSet::default();
        let base = if matches!(self.bindings[root.index()], Binding::Unbound) {
            self.inherit(root, row)
        } else {
            self.base(root, row)
        };
        base.visit_keys(&mut |k| {
            let key = crate::symbol::Symbol::from(k);
            if !matches!(
                self.project(s, row, Step::Field(key.clone())),
                ValueRef::Missing
            ) {
                visit(k)
            }
            seen.insert(key);
        });
        for layer in layers.into_iter().rev() {
            for &field in &self.children[layer.index()] {
                if let Step::Field(k) = &self.layout[field].step
                    && seen.insert(k.clone())
                    && !matches!(
                        self.project(s, row, Step::Field(k.clone())),
                        ValueRef::Missing
                    )
                {
                    visit(k)
                }
            }
        }
    }
    /// Export into a consumer that will mutate or clean its result. Copy
    /// borrowed mutable leaves, never the fresh containers assembled here.
    pub fn detached(&self, s: Slot, row: usize) -> Variable {
        self.read(s, row, true).materialize()
    }
    pub fn at(&self, s: Slot, row: usize) -> ValueRef<'a> {
        self.read(s, row, false)
    }
    fn read(&self, s: Slot, row: usize, detach: bool) -> ValueRef<'a> {
        if row >= self.rows {
            return ValueRef::Missing;
        }
        if !detach && let Some(cache) = &self.retained[s.index()] {
            let cells = cache.get_or_init(|| (0..self.rows).map(|_| OnceCell::new()).collect());
            return cells[row]
                .get_or_init(|| {
                    let v = self.owned(s, row, false);
                    (!matches!(v, ValueRef::Missing)).then(|| v.materialize())
                })
                .clone()
                .map(ValueRef::from)
                .unwrap_or_default();
        }
        self.owned(s, row, detach)
    }
    // Compatibility boundary for consumers that keep a value beyond the
    // current storage borrow (including mutable object identity).
    fn owned(&self, s: Slot, row: usize, detach: bool) -> ValueRef<'a> {
        if !self.patched[s.index()] {
            if detach {
                if let Some((id, item)) = self.list_binding(s) {
                    return self.domains[id].owned(item, row, true);
                }
                if let Binding::Forward(src) = self.bindings[s.index()] {
                    return self.read(src, row, true);
                }
                let v = self.base(s, row);
                return match v {
                    ValueRef::Owned(_)
                    | ValueRef::Record(..)
                    | ValueRef::List(..)
                    | ValueRef::Items(..)
                    | ValueRef::Computed(..) => v.materialize().deep_clone().into(),
                    other => other,
                };
            }
            return self.base(s, row);
        }
        // Apply a chain of immutable overlays in publication order to a
        // single shallow copy. Stop at an already observed parent version.
        let mut prior = s;
        let mut layers = smallvec::SmallVec::<[Slot; 8]>::new();
        while let Binding::Forward(source) = self.bindings[prior.index()] {
            if !self.active[prior.index()].is_empty() {
                break;
            }
            layers.push(prior);
            prior = source;
            if !detach && self.retained[prior.index()].is_some() {
                break;
            }
        }
        let value = if layers.is_empty() {
            layers.push(s);
            self.base(s, row)
        } else {
            self.read(prior, row, detach)
        };
        if !matches!(value, ValueRef::Missing) && !value.is_record() && value.list_len().is_none() {
            return value;
        }
        let absent = matches!(value, ValueRef::Missing);
        // A dotted output often introduces one long chain of missing
        // parents. Build it from the leaf without recursing or projecting
        // the same unbound prefix for every segment.
        if absent && prior == s {
            let mut leaf = s;
            while let [child] = self.children[leaf.index()].as_slice() {
                if !matches!(self.layout[*child].step, Step::Field(_))
                    || !self.active[child.index()].is_empty()
                {
                    break;
                }
                leaf = *child;
                if !matches!(self.bindings[leaf.index()], Binding::Unbound)
                    || self.retained[leaf.index()].is_some()
                {
                    break;
                }
            }
            if leaf != s {
                let mut result = self.read(leaf, row, detach);
                if matches!(result, ValueRef::Missing) {
                    return result;
                }
                while leaf != s {
                    let Step::Field(key) = &self.layout[leaf].step else {
                        unreachable!()
                    };
                    let mut fields = crate::variable::VariableMap::with_capacity(1);
                    fields.insert(key.clone(), result.materialize());
                    result = Variable::from_object(fields).into();
                    leaf = self.layout[leaf].parent;
                }
                return result;
            }
        }
        let mut parent = match &value {
            ValueRef::Missing => Variable::Null,
            ValueRef::EmptyRecord => Variable::from_object(
                crate::variable::VariableMap::with_capacity(self.children[s.index()].len()),
            ),
            _ if detach && prior != s => value.materialize(),
            _ if detach => value.materialize().deep_clone(),
            _ => value.materialize().depth_clone(1),
        };
        for &child in layers
            .iter()
            .rev()
            .flat_map(|layer| &self.children[layer.index()])
        {
            let path = &self.layout[child];
            if self.active[child.index()].get(row) == Some(&false) && !self.patched[child.index()] {
                continue;
            }
            match &path.step {
                Step::Scope => continue,
                Step::Field(key) => {
                    let v = self.read(child, row, detach);
                    if parent.is_array() {
                        continue;
                    }
                    if !parent.is_object() {
                        if matches!(v, ValueRef::Missing) {
                            continue;
                        }
                        parent = Variable::from_object(crate::variable::VariableMap::with_capacity(
                            self.children[s.index()].len(),
                        ))
                    }
                    let obj = parent.as_object().unwrap();
                    if matches!(v, ValueRef::Missing) {
                        obj.borrow_mut().remove_str(key);
                    } else {
                        obj.borrow_mut().insert(key.clone(), v.materialize());
                    }
                }
                Step::Index(i) => {
                    if let Some(array) = parent.as_array()
                        && let Some(cell) = array.borrow_mut().get_mut(*i)
                    {
                        *cell = self.read(child, row, detach).materialize();
                    }
                }
            }
        }
        if absent && matches!(parent, Variable::Null) {
            ValueRef::Missing
        } else {
            parent.into()
        }
    }
}
