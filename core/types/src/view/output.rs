use super::{Column, Slot, Slots, Step, ValueRef, View};
use crate::variable::Variable;
use rust_decimal::Decimal;
use std::cell::OnceCell;

#[derive(Default, Debug)]
enum Kind {
    I64,
    Decimal,
    Bool,
    #[default]
    Values,
}

/// Buffers retain capacity across type changes. A borrowed cell only points
/// into the input, never another register.
#[derive(Default, Debug)]
pub struct Output<'a> {
    kind: Kind,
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
        }
        .unwrap_or_default()
    }
    fn reset(&mut self, kind: Kind) {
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
    Calculated(Output<'a>),
    List(usize, Slot),
    Forward(Slot),
    Unbound,
}

struct Domain<'a> {
    absent: Vec<(usize, bool)>,
    offsets: Vec<usize>,
    data: Box<Storage<'a>>,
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
    retained: Vec<Option<OnceCell<Vec<OnceCell<ValueRef<'a>>>>>>,
    retaining: bool,
    // Empty masks mean all rows. Sparse parent stores can invalidate an
    // older descendant for just one row without rewriting the others.
    active: Vec<Vec<bool>>,
    domains: Vec<Domain<'a>>,
    used: usize,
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
            retaining: false,
            active: vec![Vec::new(); layout.len()],
            domains: Vec::new(),
            used: 0,
        }
    }
    /// Reset a reusable frame and return calculated buffers to its scratch pool.
    pub fn reset(&mut self, rows: usize, pool: &mut Vec<Output<'a>>) {
        self.rows = rows;
        for binding in &mut self.bindings {
            if let Binding::Calculated(mut old) = std::mem::replace(binding, Binding::Unbound) {
                old.clear();
                pool.push(old);
            }
        }
        self.patched.fill(false);
        if self.retaining {
            self.retained.fill(None);
            self.retaining = false
        }
        self.children.iter_mut().for_each(Vec::clear);
        self.active.iter_mut().for_each(Vec::clear);
        self.used = 0;
    }
    /// Retain the identity of a version for repeated whole-record and
    /// list reads. Use only for stable data with no external mutable aliases.
    pub fn retain(&mut self, slot: Slot) {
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
                let Column::Struct(c) = parent.column else {
                    return None;
                };
                let column = c.get(name).filter(|v| v.len() >= c.len())?;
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
            let mut initial = Output::new();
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
        let (id, item) = self.list_binding(s)?;
        let domain = &self.domains[id];
        domain
            .absent
            .is_empty()
            .then_some((&domain.offsets, &domain.data, item))
    }
    pub fn list_offsets(&self, s: Slot) -> Option<&[usize]> {
        let (id, _) = self.list_binding(s)?;
        Some(&self.domains[id].offsets)
    }
    /// Sparse null and missing parents have no children. Keep them distinct
    /// from real empty arrays and exclude them from dense list borrowing.
    pub fn list_absences(&mut self, s: Slot, absent: Vec<(usize, bool)>) {
        let (id, _) = self.list_binding(s).expect("expected list");
        let domain = &mut self.domains[id];
        assert!(
            absent.windows(2).all(|p| p[0].0 < p[1].0)
                && absent
                    .iter()
                    .all(|&(i, _)| i < self.rows && domain.offsets[i] == domain.offsets[i + 1])
        );
        domain.absent = absent;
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
        let id = self.used;
        self.used += 1;
        if id == self.domains.len() {
            self.domains.push(Domain {
                offsets: vec![],
                absent: vec![],
                data: Box::new(Self::new(self.layout, 0)),
            })
        }
        let domain = &mut self.domains[id];
        domain.offsets = offsets;
        domain.absent.clear();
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
                Binding::List(id, _) => self.domains[*id].absent.is_empty(),
                _ => false,
            }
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
                .all(|&field| self.dense_field(field))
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
            .any(|&field| self.dense_field(field))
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
        self.replace(target, Binding::Forward(source));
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
                let v = self.at(child, row);
                if v.is_record()
                    || matches!(v, ValueRef::Null)
                    || (matches!(v, ValueRef::Missing)
                        && ancestor.is_some_and(|base| {
                            !matches!(
                                self.at(base, row).project(&self.layout[child].step),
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
                self.layout
                    .get(self.forwarded(path.parent)?, path.step.clone())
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
        self.invalidate(slot, None);
        if self.patched[slot.index()] {
            for s in self.layout.descendants(slot) {
                let index = s.index();
                self.bindings[index] = Binding::Unbound;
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
            let keys = &mut self.children[parent.index()];
            if !keys.contains(&child) {
                keys.push(child)
            }
            if self.patched[parent.index()] {
                break;
            }
            self.patched[parent.index()] = true;
            child = parent;
        }
    }
    pub fn column(&self, s: Slot) -> Option<Column<'_>> {
        if self.patched[s.index()] || !self.active[s.index()].is_empty() {
            return None;
        }
        match &self.bindings[s.index()] {
            Binding::Input(c) => matches!(c.selection(), super::Selection::All).then(|| c.column()),
            Binding::Calculated(o) => Some(o.column()),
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
            Binding::List(id, slot) => {
                let domain = &self.domains[*id];
                let range = domain.offsets[row]..domain.offsets[row + 1];
                if range.is_empty() && !domain.absent.is_empty() {
                    if let Ok(k) = domain.absent.binary_search_by_key(&row, |v| v.0) {
                        return if domain.absent[k].1 {
                            ValueRef::Null
                        } else {
                            ValueRef::Missing
                        };
                    }
                }
                Variable::from_array(
                    range
                        .map(|i| domain.data.at(*slot, i).materialize())
                        .collect(),
                )
                .into()
            }
            Binding::Input(c) => c.at(row),
            Binding::Forward(source) => self.at(*source, row),
            Binding::Calculated(o) => o.at(row),
            Binding::Unbound => {
                let path = &self.layout[s];
                if matches!(path.step, Step::Scope) {
                    return ValueRef::Missing;
                }
                // An unmentioned key is inherited from the same base.
                // Project through intervening overlays without assembling
                // every older record just to read a single leaf.
                let mut parent = path.parent;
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
                self.base(parent, row).project(&path.step)
            }
        }
    }
    pub fn at(&self, s: Slot, row: usize) -> ValueRef<'a> {
        if row >= self.rows {
            return ValueRef::Missing;
        }
        if let Some(cache) = &self.retained[s.index()] {
            let cells = cache.get_or_init(|| (0..self.rows).map(|_| OnceCell::new()).collect());
            return cells[row]
                .get_or_init(|| match self.assembled(s, row) {
                    v @ (ValueRef::Json(_) | ValueRef::Record(..) | ValueRef::List(..)) => {
                        v.materialize().into()
                    }
                    v => v,
                })
                .clone();
        }
        self.assembled(s, row)
    }
    fn assembled(&self, s: Slot, row: usize) -> ValueRef<'a> {
        if !self.patched[s.index()] {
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
            if self.retained[prior.index()]
                .as_ref()
                .and_then(OnceCell::get)
                .is_some()
            {
                break;
            }
        }
        let value = if layers.is_empty() {
            layers.push(s);
            self.base(s, row)
        } else {
            self.at(prior, row)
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
                let mut result = self.at(leaf, row);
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
        let mut parent = value.materialize().depth_clone(1);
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
                    let v = self.at(child, row);
                    if parent.is_array() {
                        continue;
                    }
                    if !parent.is_object() {
                        if matches!(v, ValueRef::Missing) {
                            continue;
                        }
                        parent = Variable::empty_object()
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
                        *cell = self.at(child, row).materialize();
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
