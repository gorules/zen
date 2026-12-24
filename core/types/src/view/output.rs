use super::cycles::Cycles;
use super::reader::{Reader, Source};
use super::{
    Column, Entries, Kinds, Lent, Lists, Omit, Selection, Slot, Slots, Step, ValueRef, View,
};
use crate::symbol::Text;
use crate::variable::{Variable, VariableMap};
use rust_decimal::Decimal;
use smallvec::SmallVec;
use std::borrow::Cow;
use std::cell::{LazyCell, OnceCell};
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
struct Nested<'a> {
    offsets: Vec<usize>,
    items: Rc<Output<'a>>,
}

/// Buffers retain capacity across type changes. A borrowed cell only points
/// into the input, never another register.
#[derive(Default, Debug)]
pub struct Output<'a> {
    kind: Kind,
    lists: Option<Box<Nested<'a>>>,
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
    /// Put the items of nested lists in place of those lists.
    pub fn flatten(&mut self) {
        let Nested { offsets, items } = self.lists.as_deref_mut().expect("lists");
        if let Some((ends, inner)) = items.grouped() {
            offsets.iter_mut().for_each(|end| *end = ends[*end]);
            *items = inner.clone();
            return;
        }
        let mut cells = Vec::with_capacity(items.len());
        let mut start = offsets[0];
        for end in offsets {
            for list in (start..*end).map(|i| items.at(i)) {
                match list.list_len() {
                    Some(n) => cells.extend((0..n).map(|i| list.element(i))),
                    None => cells.push(list),
                }
            }
            start = std::mem::replace(end, cells.len())
        }
        let mut flat = Self::new();
        flat.collect_typed(cells.len(), |i| std::mem::take(&mut cells[i]));
        flat.resolve_missing();
        *items = Rc::new(flat)
    }
    pub fn grouped(&self) -> Option<(&[usize], &Rc<Self>)> {
        if !matches!(self.kind, Kind::Lists) || !self.exceptions.is_empty() {
            return None;
        }
        let Nested { offsets, items } = self.lists.as_deref()?;
        Column::contiguous(offsets, items.len()).then_some((offsets, items))
    }
    pub(super) fn item_lists(&self) -> Option<Lists<'_, 'a>> {
        let Kind::Lists = self.kind else { return None };
        let Nested { offsets, items } = self.lists.as_deref()?;
        let absent = |row| Some((row, self.exception(row)?.clone()));
        let absent = self.exception_rows().filter_map(absent).collect();
        Some(Lists::new(offsets, Lent::Computed(items)).without(Cow::Owned(absent)))
    }
    /// The integer a number stands for, unless that would change how it prints.
    #[inline]
    pub fn exact(n: Decimal) -> Option<i64> {
        if n.scale() != 0 || n.is_zero() && n.is_sign_negative() {
            return None;
        }
        n.mantissa().try_into().ok()
    }
    /// Keep a numeric buffer as long as any numbers are present: integers up
    /// to the first other number. In a completely nonnumeric projection the
    /// values vector is already dense.
    pub fn collect_numeric(&mut self, n: usize, mut get: impl FnMut(usize) -> ValueRef<'a>) {
        self.values();
        for i in 0..n {
            match get(i) {
                ValueRef::Number(value) => {
                    self.exceptions.extend(1..=i);
                    return self.collect_numbers(i, value, n, get);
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
    fn collect_numbers(
        &mut self,
        start: usize,
        first: Decimal,
        n: usize,
        mut get: impl FnMut(usize) -> ValueRef<'a>,
    ) {
        let (mut i, mut wide) = (start, Some(first));
        self.kind = Kind::I64;
        self.ints.resize(n, 0);
        self.ints[..start].fill(0);
        while let Some(v) = wide.and_then(Self::exact) {
            self.ints[i] = v;
            i += 1;
            wide = loop {
                if i == n {
                    return;
                }
                match get(i) {
                    ValueRef::Number(v) => break Some(v),
                    other => {
                        Self::override_cell(&mut self.values, &mut self.exceptions, i, other);
                        self.ints[i] = 0;
                        i += 1
                    }
                }
            }
        }
        self.kind = Kind::Decimal;
        self.decimals.clear();
        self.decimals
            .extend(self.ints[..i].iter().map(|&v| Decimal::from(v)));
        self.decimals.extend(wide);
        self.decimals.resize(n, Decimal::ZERO);
        let (dst, values, exceptions) =
            (&mut self.decimals, &mut self.values, &mut self.exceptions);
        Self::fill(
            &mut dst[i + 1..],
            values,
            exceptions,
            i + 1,
            |j| match get(j) {
                ValueRef::Number(x) => Ok(x),
                other => Err(other),
            },
        )
    }

    /// Copy rows of a typed column as they are. False if this has to read its
    /// values one at a time.
    pub fn copy(&mut self, column: Column<'_>, rows: impl Iterator<Item = usize>) -> bool {
        match column {
            Column::I64(v) => self.integers().extend(rows.map(|i| v[i])),
            Column::Decimal(v) => self.decimals().extend(rows.map(|i| v[i])),
            Column::Bool(v) => self.booleans().extend(rows.map(|i| v[i])),
            _ => return false,
        }
        true
    }
    /// Copy rows of any source, typed where all of them are.
    pub fn gather(&mut self, source: &Reader<'_, 'a>, rows: &[usize]) {
        if let Some(view) = source.view().filter(|v| v.base().primitive()) {
            let known = rows.iter().filter_map(|&r| view.physical(r));
            if known.clone().count() == rows.len() && self.copy(view.base(), known) {
                return;
            }
        }
        let mut last: Option<(usize, ValueRef<'a>)> = None;
        self.collect_typed(rows.len(), |i| match &last {
            Some((r, v)) if *r == rows[i] => v.clone(),
            _ => last.insert((rows[i], source.at(rows[i]))).1.clone(),
        })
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
    #[inline]
    pub fn collect_booleans(
        &mut self,
        n: usize,
        get: impl FnMut(usize) -> Result<bool, ValueRef<'a>>,
    ) {
        self.booleans().resize(n, false);
        Self::fill(
            &mut self.bools,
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
        if let (Kind::I64, Some(n)) = (&self.kind, v.number().and_then(Self::exact)) {
            return self.ints[row] = n;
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
    /// Does this row hold the condition `true`?
    pub fn holds(&self, row: usize) -> bool {
        let holds = |v: &ValueRef| matches!(v, ValueRef::Bool(true));
        let flag = matches!(self.kind, Kind::Bool) && self.bools[row];
        match self.exception(row) {
            Some(v) => holds(v),
            None => flag || matches!(self.kind, Kind::Values) && holds(&self.values[row]),
        }
    }
    pub fn vacant(&self, row: usize) -> bool {
        let missing = |v: &ValueRef| matches!(v, ValueRef::Missing);
        match self.kind {
            Kind::Values => missing(&self.values[row]),
            _ => self.exception(row).is_some_and(missing),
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
    pub(super) fn at(&self, row: usize) -> ValueRef<'a> {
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
    pub fn clear(&mut self) {
        self.values();
    }
}
impl<'a> From<&'a Output<'a>> for View<'_, 'a> {
    fn from(v: &'a Output<'a>) -> Self {
        v.column().into()
    }
}

enum Binding<'a> {
    Input(View<'a, 'a>),
    Parent(Column<'a>, std::rc::Rc<[usize]>),
    Calculated(Output<'a>),
    Shared(Rc<Output<'a>>),
    List(usize, Slot),
    /// The version below, and the first one of the chain when it holds for
    /// all rows.
    Forward(Slot, Option<Slot>),
    Unbound,
}

impl<'a> Binding<'a> {
    /// Some rows of an input.
    fn rows(view: View<'_, 'a>, rows: &Rc<[usize]>) -> Self {
        let rows = match view.selection() {
            Selection::All => rows.clone(),
            selected => {
                let mut indices = vec![];
                selected.compose(rows, &mut indices);
                indices.into()
            }
        };
        Self::Parent(view.base(), rows)
    }
}

/// Where the items of some lists are, to be read by the rows of a child frame.
#[derive(Default)]
pub struct Spread<'a> {
    /// One more than there are rows.
    pub offsets: Vec<usize>,
    /// The rows without a list, and what they hold instead.
    pub absent: Vec<(usize, ValueRef<'a>)>,
    /// The items which count, if these are not all of them in order.
    picks: Option<Vec<usize>>,
    own: Vec<ValueRef<'a>>,
}

struct Domain<'a> {
    exceptions: Vec<(usize, ValueRef<'a>)>,
    offsets: Vec<usize>,
    data: Box<Storage<'a>>,
    /// A loop has the rows, `data` is not the list until they are back.
    lent: bool,
}

impl<'v> Domain<'v> {
    fn owned(&self, item: Slot, row: usize, omit: Omit) -> ValueRef<'v> {
        if let Some(v) = self.absence(row) {
            return v.capture(omit);
        }
        Variable::from_array(
            self.range(row)
                .map(|i| self.data().read(item, i, omit).into())
                .collect(),
        )
        .into()
    }
    fn data(&self) -> &Storage<'v> {
        debug_assert!(!self.lent, "a list is read while it is lent");
        &self.data
    }
    fn range(&self, row: usize) -> std::ops::Range<usize> {
        self.offsets[row]..self.offsets[row + 1]
    }
    fn absence(&self, row: usize) -> Option<ValueRef<'v>> {
        let k = self.exceptions.binary_search_by_key(&row, |v| v.0).ok()?;
        Some(self.exceptions[k].1.clone())
    }
}

enum Found<'s, 'a> {
    Cell(ValueRef<'a>),
    Node(&'s Storage<'a>, Slot, usize),
}
impl<'s, 'a> Found<'s, 'a> {
    fn borrow(self) -> ValueRef<'s> {
        match self {
            Self::Cell(v) => v,
            Self::Node(data, s, row) => ValueRef::Computed(data, s, row),
        }
    }
    fn own(self) -> ValueRef<'a> {
        match self {
            Self::Cell(v) => v,
            Self::Node(data, s, row) => data.at(s, row),
        }
    }
}

/// Caller-owned addresses in logical row order. A parent replacement shadows
/// older descendants. A later child write is projected into the parent only
/// when the whole parent is requested.
pub struct Storage<'a> {
    pub(super) layout: &'a Slots,
    rows: usize,
    bindings: Vec<Binding<'a>>,
    patched: Vec<bool>,
    pub(super) children: Vec<Vec<Slot>>,
    published: Vec<bool>,
    dirty: Vec<bool>,
    written: Vec<Slot>,
    buffers: Vec<Output<'a>>,
    /// A record whose readers all get one object, which shows later writes.
    /// The cells are there once somebody has read it whole.
    shared: Option<(Slot, OnceCell<Vec<OnceCell<Variable>>>)>,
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
            published: vec![false; layout.len()],
            dirty: vec![false; layout.len()],
            written: Vec::new(),
            buffers: Vec::new(),
            shared: None,
            active: vec![Vec::new(); layout.len()],
            domains: Vec::new(),
            used: 0,
        }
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
            self.dirty[i] = false;
            self.published[i] = false;
        }
        self.shared = None;
        for domain in &mut self.domains[..self.used] {
            debug_assert!(!domain.lent);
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
    ) {
        let mut out = self.buffer();
        out.collect_typed(rows.len(), |i| get(self, rows[i]));
        self.commit(slot, rows, out)
    }
    /// Write what another slot holds on these rows.
    pub fn copy(&mut self, slot: Slot, source: Slot, rows: &[usize]) {
        let mut out = self.buffer();
        out.gather(&self.reader(source), rows);
        self.commit(slot, rows, out)
    }
    /// Change written cells. Each is taken out for it: a record nobody else
    /// holds need not be copied.
    pub fn update(
        &mut self,
        slot: Slot,
        rows: &[usize],
        mut change: impl FnMut(usize, ValueRef<'a>) -> ValueRef<'a>,
    ) {
        let Binding::Calculated(out) = &mut self.bindings[slot.index()] else {
            unreachable!("only a written slot is changed")
        };
        for (i, &r) in rows.iter().enumerate() {
            let old = out.at(r);
            out.replace(r, ValueRef::Missing);
            out.replace(r, change(i, old))
        }
        self.reflect(slot, Some(rows))
    }
    pub fn commit(&mut self, slot: Slot, rows: &[usize], out: Output<'a>) {
        if rows.len() == self.rows && rows.iter().copied().eq(0..self.rows) {
            self.set(slot, out)
        } else {
            self.publish_selected(slot, rows, &out);
            self.recycle(out)
        }
    }
    /// Publish atomically after execution, even when the destination is an operand.
    pub fn set(&mut self, slot: Slot, out: Output<'a>) {
        assert_eq!(self.rows, out.len());
        if let Binding::Calculated(old) = self.replace(slot, Binding::Calculated(out)) {
            self.recycle(old)
        }
        self.reflect(slot, None)
    }
    pub fn share(&mut self, record: Slot) {
        self.shared = Some((record, OnceCell::new()))
    }
    pub fn unshare(&mut self) {
        self.shared.take_if(|(_, cells)| cells.get().is_none());
    }
    pub fn escaped(&self) -> bool {
        self.shared.as_ref().is_some_and(|s| s.1.get().is_some())
    }
    fn shares(&self, slot: Slot) -> bool {
        self.shared.as_ref().is_some_and(|s| s.0 == slot)
    }
    fn reflect(&mut self, slot: Slot, rows: Option<&[usize]>) {
        let shared = self.shared.as_ref();
        let Some((&record, cells)) = shared.and_then(|(s, cells)| Some((s, cells.get()?))) else {
            return;
        };
        let Some(field) = std::iter::once(slot)
            .chain(self.layout.ancestors(slot))
            .find(|&s| self.layout[s].parent == record)
        else {
            return;
        };
        let Step::Field(key) = &self.layout[field].step else {
            return;
        };
        let mut links = vec![];
        let mut update = |r: usize| {
            if let Some(record @ Variable::Object(object)) = cells[r].get() {
                match self.read(field, r, None) {
                    ValueRef::Missing => {
                        object.borrow_mut().remove_str(key);
                    }
                    v if v.kind().has(Kinds::NESTED) => {
                        let v = v.materialize();
                        let old = object.borrow_mut().insert_str(key, v.clone());
                        links.push((r, record.clone(), v, old))
                    }
                    v => {
                        object.borrow_mut().insert_str(key, v.materialize());
                    }
                }
            }
        };
        match rows {
            Some(rows) => rows.iter().copied().for_each(&mut update),
            None => (0..self.rows).for_each(&mut update),
        }
        let mut cycles = Cycles::default();
        links.retain(|(_, record, v, _)| cycles.close(record, v));
        if links.is_empty() {
            return;
        }
        let set = |record: &Variable, v: Option<Variable>| {
            let object = record.as_object().expect("record");
            match v {
                Some(v) => object.borrow_mut().insert_str(key, v),
                None => object.borrow_mut().remove_str(key),
            };
        };
        for (_, record, _, old) in &mut links {
            set(record, old.take())
        }
        for (_, _, v, _) in &mut links {
            *v = cycles.copy(v)
        }
        let (mut plain, mut rows) = (Output::new(), vec![]);
        let values = plain.values();
        for (r, record, v, _) in links {
            set(&record, Some(v.clone()));
            values.push(v.into());
            rows.push(r)
        }
        self.publish_selected(field, &rows, &plain)
    }
    pub fn bind_view(&mut self, slot: Slot, view: View<'a, 'a>) {
        assert_eq!(view.len(), self.rows);
        self.replace(slot, Binding::Input(view));
    }

    pub fn bind_items(&mut self, id: usize, slot: Slot, source: Slot, parents: &Rc<[usize]>) {
        assert_eq!(parents.len(), self.domains[id].data.rows);
        let binding = if let Some(v) = self.input_view(source) {
            Binding::rows(v, parents)
        } else {
            let mut out = self.buffer();
            out.gather(&self.reader(source), parents);
            Binding::Calculated(out)
        };
        self.domains[id].data.replace(slot, binding);
    }

    /// The rows that hold a date or another dynamic value.
    pub fn dynamic(&self, s: Slot, rows: &[usize]) -> Vec<usize> {
        if rows.len() == self.rows && self.view(s).plain() {
            return vec![];
        }
        let rows = rows.iter().copied();
        rows.filter(|&r| !self.observe(s, r).plain()).collect()
    }
    /// Only borrowed inputs may outlive the current borrow of storage.
    pub fn record_scope(&self, s: Slot) -> bool {
        self.reader(s).scoped()
    }
    pub(super) fn scoped(&self, s: Slot) -> bool {
        self.base(s).is_some_and(|base| {
            let patched = self.patched[s.index()] || self.patched[base.index()];
            let below = self.resolve(base, true);
            below.is_some_and(|v| v.scoped() || patched && v.vacant())
        })
    }
    pub fn input(&self, s: Slot) -> Option<Column<'a>> {
        self.input_view(s)?.whole()
    }
    /// Project a borrowed input without discarding its logical selection.
    pub fn input_view(&self, s: Slot) -> Option<View<'a, 'a>> {
        let (s, steps) = self.place(s, false)?;
        let Binding::Input(view) = self.bindings[s.index()] else {
            return None;
        };
        if steps.is_empty() && self.patched[s.index()] {
            return None;
        }
        steps.into_iter().try_fold(view, |view, step| {
            let Step::Field(name) = step else { return None };
            view.field(name)
        })
    }
    fn stored(&self, s: Slot) -> bool {
        self.assembled(s) || !matches!(self.bindings[s.index()], Binding::Unbound)
    }
    fn assembled(&self, s: Slot) -> bool {
        self.patched[s.index()] || self.shares(s)
    }
    fn place(&self, start: Slot, below: bool) -> Option<(Slot, SmallVec<[&'a Step; 4]>)> {
        let mut s = start;
        let mut steps = SmallVec::<[&'a Step; 4]>::new();
        loop {
            if !self.active[s.index()].is_empty() {
                return None;
            }
            if steps.is_empty() && self.assembled(s) && !(below && s == start) {
                break;
            }
            match &self.bindings[s.index()] {
                Binding::Forward(source, _) => {
                    s = *source;
                    while let Some(&step) = steps.last()
                        && let Some(field) = self.layout.get(s, step.clone())
                        && self.stored(field)
                    {
                        steps.pop();
                        s = field;
                    }
                }
                Binding::Unbound if !matches!(self.layout[s].step, Step::Scope) => {
                    let path = &self.layout[s];
                    steps.push(&path.step);
                    s = path.parent;
                }
                _ => break,
            }
        }
        steps.reverse();
        Some((s, steps))
    }
    pub fn reader(&self, slot: Slot) -> Reader<'_, 'a> {
        self.resolve(slot, false)
            .unwrap_or_else(|| Source::Slot(self, slot).into())
    }
    /// The value of a slot, or the version below its own patches.
    #[inline]
    pub(super) fn resolve(&self, slot: Slot, below: bool) -> Option<Reader<'_, 'a>> {
        let (s, steps) = self.place(slot, below)?;
        if steps.is_empty() && self.assembled(s) && !(below && s == slot) {
            return Some(Source::Slot(self, s).into());
        }
        self.buffered(s, steps)
    }
    #[inline]
    fn buffered(&self, s: Slot, steps: SmallVec<[&'a Step; 4]>) -> Option<Reader<'_, 'a>> {
        let mut reader = Reader::from(match &self.bindings[s.index()] {
            Binding::Input(view) => Source::Column(*view),
            Binding::Parent(column, rows) => Source::Column(View::from(*column).select(rows)),
            Binding::Calculated(out) => Source::Output(out),
            Binding::Shared(out) => Source::Output(out),
            Binding::Unbound => Source::Missing,
            Binding::List(..) | Binding::Forward(..) => return None,
        });
        for step in steps {
            reader = reader.project(step)
        }
        Some(reader)
    }
    fn whole(&self, s: Slot) -> Option<Reader<'_, 'a>> {
        let (s, steps) = self.place(s, false)?;
        if steps.is_empty() && self.patched[s.index()] {
            return None;
        }
        self.buffered(s, steps)
    }

    pub fn publish_selected(&mut self, slot: Slot, rows: &[usize], out: &Output<'a>) {
        assert_eq!(rows.len(), out.len());
        if rows.is_empty() {
            return;
        }
        let index = slot.index();
        let mut initialized = 0;
        if !matches!(self.bindings[index], Binding::Calculated(_)) {
            // Seed the typed buffer from the increasing prefix of the
            // selection. Repeated/unsorted writes still commit in order.
            self.touch(slot);
            let mut initial = self.buffer();
            let below = self.resolve(slot, true);
            initial.collect_typed(self.rows, |r| {
                if rows.get(initialized) == Some(&r) {
                    initialized += 1;
                    out.at(initialized - 1)
                } else {
                    match &below {
                        Some(below) => below.at(r),
                        None => self.beneath::<true>(slot, r).own(),
                    }
                }
            });
            drop(below);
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
        }
        if self.patched[index] {
            for s in self.layout.descendants(slot) {
                let child = s.index();
                if matches!(self.bindings[child], Binding::Unbound) && !self.patched[child] {
                    continue;
                }
                let mask = &mut self.active[child];
                if mask.is_empty() {
                    mask.resize(self.rows, true)
                }
                for &r in rows {
                    if r < self.rows {
                        mask[r] = false
                    }
                }
            }
        }
        self.reflect(slot, Some(rows))
    }

    /// Store a nested domain once. More than one version may project its
    /// offsets, each with a different item result slot.
    fn list_binding(&self, s: Slot) -> Option<(usize, Slot)> {
        let (s, steps) = self.place(s, false)?;
        match self.bindings[s.index()] {
            Binding::List(id, item) if steps.is_empty() && !self.patched[s.index()] => {
                Some((id, item))
            }
            _ => None,
        }
    }
    /// The lists of a slot, published or in a column. Rows without one are
    /// known apart from those with an empty list.
    pub fn lists(&self, s: Slot) -> Option<Lists<'_, 'a>> {
        let Some((id, item)) = self.list_binding(s) else {
            return self.whole(s)?.lists();
        };
        let domain = &self.domains[id];
        let items = Lent::Stored(domain.data(), item);
        let absent = Cow::Borrowed(&domain.exceptions[..]);
        Some(Lists::new(&domain.offsets, items).without(absent))
    }
    /// A list which every row has.
    pub fn list(&self, s: Slot) -> Option<(&[usize], &Storage<'a>, Slot)> {
        let (id, item) = self.list_binding(s)?;
        let domain = &self.domains[id];
        (domain.exceptions.is_empty()).then(|| (&domain.offsets[..], domain.data(), item))
    }
    pub fn element(&self, s: Slot, row: usize, i: usize) -> Option<ValueRef<'a>> {
        let (data, item, range) = self.items_of(self.root(s, row), row)?;
        Some(if i < range.len() {
            data.at(item, range.start + i)
        } else {
            ValueRef::Missing
        })
    }
    /// Sparse null and missing parents have no children. Keep them distinct
    /// from real empty arrays and exclude them from dense list borrowing.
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
    fn domain(&mut self, layout: &'a Slots) -> usize {
        let id = self.used;
        self.used += 1;
        if id == self.domains.len() {
            self.domains.push(Domain {
                offsets: vec![],
                exceptions: vec![],
                data: Box::new(Self::new(layout, 0)),
                lent: false,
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
            self.reflect(slot, None);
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
            self.reflect(slot, None);
        } else {
            // A partial replacement can coexist with an earlier list version.
            // Freeze only the selected arrays before releasing the scratch domain.
            self.write(slot, active, |data, r| {
                data.domains[id].owned(Slot::ROOT, r, None)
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
        assert!(self.active[slot.index()].is_empty() && !self.patched[slot.index()]);
        let mut full = Vec::with_capacity(self.rows + 1);
        let mut absent = Vec::with_capacity(self.rows - rows.len());
        full.push(0);
        let mut k = 0;
        for r in 0..self.rows {
            if rows.get(k) == Some(&r) {
                k += 1
            } else {
                absent.push((r, ValueRef::Missing))
            }
            full.push(offsets[k])
        }
        self.publish_list(slot, full, child, item);
        self.list_exceptions(slot, absent);
    }
    pub fn publish_list(
        &mut self,
        slot: Slot,
        offsets: Vec<usize>,
        child: &mut Storage<'a>,
        item: Slot,
    ) -> usize {
        assert!(std::ptr::eq(self.layout, child.layout));
        assert!(offsets.len() == self.rows + 1 && offsets[self.rows] <= child.len());
        assert!(Column::contiguous(&offsets, offsets[self.rows]));
        let id = self.domain(self.layout);
        let domain = &mut self.domains[id];
        domain.offsets = offsets;
        domain.exceptions.clear();
        std::mem::swap(&mut *domain.data, child);
        self.replace(slot, Binding::List(id, item));
        id
    }
    /// Lend the rows of a list to a loop, or take them back.
    pub fn exchange_list(&mut self, slot: Slot, child: &mut Storage<'a>) {
        let (id, _) = self.list_binding(slot).expect("expected list");
        self.lend(id, child)
    }
    pub fn lend(&mut self, id: usize, child: &mut Storage<'a>) {
        assert!(std::ptr::eq(self.layout, child.layout));
        let domain = &mut self.domains[id];
        std::mem::swap(&mut *domain.data, child);
        domain.lent = !domain.lent;
    }
    pub fn items(&mut self, id: usize) -> &mut Storage<'a> {
        let domain = &mut self.domains[id];
        debug_assert!(!domain.lent);
        &mut domain.data
    }
    pub fn project_list(&mut self, slot: Slot, source: Slot, item: Slot) {
        let (id, _) = self.list_binding(source).expect("expected list");
        self.replace(slot, Binding::List(id, item));
    }
    /// None when the answer differs per row.
    pub(super) fn kinds(&self, s: Slot, rows: &[usize]) -> Option<Kinds> {
        let base = self.base(s)?;
        let base = match self.bindings[base.index()] {
            Binding::List(id, _) => {
                let dense = self.domains[id].exceptions.is_empty();
                return dense.then_some(Kinds::LIST);
            }
            _ => self.resolve(base, true)?.kinds(rows),
        };
        if base != Kinds::MISSING {
            return (!base.has(Kinds::MISSING)).then_some(base);
        }
        let mut present = Kinds::MISSING;
        for &child in self.layers(s).flat_map(|s| &self.children[s.index()]) {
            let child = self.reader(child).kinds(rows);
            if !child.has(Kinds::MISSING) {
                return Some(Kinds::RECORD);
            }
            present = [present, child].into_iter().collect()
        }
        (present == Kinds::MISSING).then_some(present)
    }
    /// Does any of these rows hold null or nothing?
    pub fn absent(&self, s: Slot, rows: &[usize]) -> bool {
        self.reader(s).kinds(rows).has(Kinds::ABSENT)
    }
    fn layers(&self, s: Slot) -> impl Iterator<Item = Slot> + '_ {
        std::iter::successors(Some(s), |s| match self.bindings[s.index()] {
            Binding::Forward(source, _) => Some(source),
            _ => None,
        })
    }
    /// The last layer of a version, unless one of them differs per row.
    fn base(&self, s: Slot) -> Option<Slot> {
        match self.bindings[s.index()] {
            _ if !self.active[s.index()].is_empty() => None,
            Binding::Forward(_, base) => base,
            _ => Some(s),
        }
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
        let origin = self.origin(source);
        let base = self.base(origin);
        // Other rows may have been written since the target was forwarded.
        if self.follows(target, source)
            && let Binding::Forward(_, known) = &mut self.bindings[target.index()]
        {
            return *known = base;
        }
        assert!(
            source.index() < target.index() && !self.layout.ancestors(target).any(|p| p == source)
        );
        self.replace(target, Binding::Forward(origin, base));
    }
    fn follows(&self, target: Slot, source: Slot) -> bool {
        matches!(self.bindings[target.index()], Binding::Forward(s, _)
            if s == source || s == self.origin(source))
    }
    pub fn forwards(&self, target: Slot, source: Slot, rows: &[usize]) -> bool {
        rows.len() == self.rows || self.vacant(target) || self.follows(target, source)
    }
    pub(super) fn origin(&self, s: Slot) -> Slot {
        match self.place(s, false) {
            Some((s, steps)) if steps.is_empty() => s,
            _ => s,
        }
    }
    /// The rows on which a record equals the one it is merged into, given all
    /// of its fields and the ones they replace, if any nulls could tell.
    pub fn equal(
        &self,
        record: Slot,
        fields: impl Iterator<Item = (Slot, Slot)> + Clone,
        rows: &[usize],
    ) -> Vec<usize> {
        let null = |s| self.reader(s).kinds(rows).has(Kinds::NULL);
        if !fields.clone().any(|(v, w)| null(w) && null(v)) {
            return vec![];
        }
        let fields: Vec<_> = fields
            .map(|(v, w)| (self.reader(v), self.reader(w)))
            .collect();
        let same = |&r: &usize| {
            let mut known = 0;
            let mut fields = fields.iter().map(|(v, w)| (v.observe(r), w.observe(r)));
            fields.all(|(v, w)| {
                known += usize::from(!matches!(v, ValueRef::Missing));
                v.kind() == w.kind() && v.equals(&w)
            }) && self.observe(record, r).fields().len() == known
        };
        rows.iter().copied().filter(same).collect()
    }
    /// Null removes an existing field in a merge, but for the rows where whole
    /// records are equal. Missing leaves it alone.
    /// Reuse a complete immutable version when no recursive merge is needed.
    pub fn merge_field(
        &mut self,
        target: Slot,
        prior: Option<Slot>,
        value: Slot,
        rows: &[usize],
        equal: &[usize],
    ) {
        let whole = rows.len() == self.rows && rows.iter().copied().eq(0..self.rows);
        let stays = |r: usize| equal.binary_search(&r).is_ok();
        if (whole || !self.stored(target)) && value.index() < target.index() {
            let next = self.reader(value);
            let prior = LazyCell::new(|| prior.map(|p| self.reader(p)).unwrap_or_default());
            let clash = |&r: &usize| match next.observe(r) {
                ValueRef::Null => !stays(r),
                v if v.is_record() => {
                    let prior = prior.observe(r);
                    prior.is_record() && !prior.same_source(&v)
                }
                v => v.is_null(),
            };
            let settled = || {
                let kinds = next.kinds(rows);
                let nested = || kinds.has(Kinds::RECORD) && prior.kinds(rows).has(Kinds::RECORD);
                !kinds.has(Kinds::ABSENT) && !nested() || !rows.iter().any(clash)
            };
            if !rows.first().is_some_and(clash) && (rows.len() == 1 || settled()) {
                drop((prior, next));
                return self.forward(target, value);
            }
        }
        let mut out = self.buffer();
        let next = self.reader(value);
        let prior = prior.map(|p| self.reader(p)).unwrap_or_default();
        out.collect_typed(rows.len(), |i| match next.at(rows[i]) {
            ValueRef::Null if stays(rows[i]) => ValueRef::Null,
            v if !v.is_null() && !v.is_record() => v,
            v => prior.at(rows[i]).merge(v),
        });
        drop((next, prior));
        self.commit(target, rows, out)
    }
    /// Rows where merging a record into an empty result, or into the
    /// version it was derived from, is known to return that same record.
    pub fn flat<'r>(&self, s: Slot, rows: &'r [usize], ancestor: Option<Slot>) -> Cow<'r, [usize]> {
        let mut flat = Cow::Borrowed(rows);
        let ancestor = ancestor.map(|a| self.origin(a));
        let (mut last, mut changed) = (s, false);
        for layer in self.layers(s) {
            if !self.active[layer.index()].is_empty() {
                return Cow::Borrowed(&[]);
            }
            last = layer;
            changed |= Some(layer) != ancestor && !self.children[layer.index()].is_empty();
            for &child in &self.children[layer.index()] {
                let next = self.reader(child);
                let kinds = next.kinds(&flat);
                let base = ancestor.filter(|&a| a != layer);
                let prior = base
                    .filter(|_| kinds.has(Kinds::RECORD) || kinds.has(Kinds::MISSING))
                    .map(|base| self.project_reader(base, &self.layout[child].step))
                    .unwrap_or_default();
                let clash = |next: Kinds, prior: Kinds| {
                    next.has(Kinds::NULL)
                        || next.has(Kinds::MISSING) && prior != Kinds::MISSING
                        || next.has(Kinds::RECORD) && prior.has(Kinds::RECORD)
                };
                if clash(kinds, prior.kinds(&flat)) {
                    let kind = |r: &Reader, row| r.observe(row).kind();
                    flat.to_mut()
                        .retain(|&r| !clash(kind(&next, r), kind(&prior, r)))
                }
            }
            if Some(layer) == ancestor {
                break;
            }
        }
        match ancestor {
            Some(a) if a != last => return Cow::Borrowed(&[]),
            Some(_) if !changed => return Cow::Borrowed(rows),
            _ => {}
        }
        let Some(base) = self.resolve(last, true) else {
            return Cow::Borrowed(&[]);
        };
        if base.kinds(&flat) != Kinds::MISSING {
            return base.dense(flat);
        }
        let record = self.reader(s);
        if record.kinds(&flat) != Kinds::RECORD {
            flat.to_mut().retain(|&r| record.observe(r).is_record())
        }
        flat
    }
    fn replace(&mut self, slot: Slot, next: Binding<'a>) -> Binding<'a> {
        self.touch(slot);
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
    /// Give a field its place among the keys of its record before a write.
    pub fn declare(&mut self, slot: Slot) {
        self.touch(slot);
        self.patch(slot)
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
    /// The items of one list per row. Those of lists in a column stay where they
    /// are, those which rows hold as values of their own come behind them. If
    /// asked for, a record in place of a list is an item behind all others.
    pub fn spread(&self, s: Slot, rows: &[usize], single: bool) -> Spread<'a> {
        let lists = self.lists(s);
        let first = lists.as_ref().map_or(0, |v| v.items().len());
        let whole = lists.as_ref().filter(|_| rows.len() == self.rows);
        let whole = whole.and_then(|v| Some((v.whole(self.rows)?, v.missing())));
        let mut spread = Spread::default();
        if let Some((offsets, missing)) = whole {
            spread.offsets.extend_from_slice(offsets);
            spread.absent.extend(missing.map(|r| (r, self.at(s, r))))
        } else {
            let mut picks = vec![];
            spread.offsets.push(0);
            for &r in rows {
                if !lists.as_ref().is_some_and(|v| v.append(r, &mut picks)) {
                    let (v, at) = (self.at(s, r), spread.own.len());
                    if !v.spread(&mut spread.own) {
                        spread.absent.push((r, v))
                    }
                    picks.extend(first + at..first + spread.own.len())
                }
                spread.offsets.push(picks.len())
            }
            spread.picks = Some(picks)
        }
        for (_, v) in spread.absent.iter().filter(|_| single) {
            if v.is_record() {
                let picks = spread.picks.get_or_insert_with(|| (0..first).collect());
                picks.push(first + spread.own.len());
                spread.own.push(v.clone())
            }
        }
        spread
    }
    /// Take the items of a list as rows. A list which was computed under the
    /// same slot brings all its columns.
    pub fn adopt(&mut self, item: Slot, source: &Self, list: Slot, spread: Spread<'a>) {
        let Spread { picks, own, .. } = spread;
        let all = |len| (0..len).collect::<Vec<_>>();
        if let Some((id, from)) = source.list_binding(list)
            && let data = source.domains[id].data()
            && from == item
            && own.is_empty()
            && data.shared.is_none()
            && std::ptr::eq(data.layout, self.layout)
        {
            return self.select(data, &picks.unwrap_or_else(|| all(data.rows)));
        }
        let mut out = self.buffer();
        let binding = if let Some(lists) = source.lists(list) {
            let items = lists.items();
            let input = match (items, source.input_view(list)) {
                (Lent::Input(items), _) => Some(View::from(*items)),
                (_, view) => view.and_then(|v| Some(Reader::from(v).lists()?.items().view())),
            };
            match (input.filter(|_| own.is_empty()), items, picks) {
                (Some(items), _, None) => Binding::Input(items),
                (Some(items), _, Some(picks)) => Binding::rows(items, &picks.into()),
                (None, Lent::Computed(items), None) => Binding::Shared(items.clone()),
                (None, _, picks) => {
                    let mut behind = Output::new();
                    *behind.values() = own;
                    let picks = picks.unwrap_or_else(|| all(items.len()));
                    out.gather(&items.reader().followed((&behind).into()), &picks);
                    Binding::Calculated(out)
                }
            }
        } else {
            *out.values() = own;
            Binding::Calculated(out)
        };
        self.replace(item, binding);
    }
    /// Take over some rows of a storage with the same layout.
    fn select(&mut self, source: &Self, rows: &[usize]) {
        for domain in &source.domains[..source.used] {
            let id = self.domain(domain.data.layout);
            let own = &mut self.domains[id];
            let items: Vec<_> = rows.iter().flat_map(|&r| domain.range(r)).collect();
            own.offsets = vec![0];
            own.offsets.extend(rows.iter().scan(0, |end, &r| {
                *end += domain.range(r).len();
                Some(*end)
            }));
            let absent = |(k, &r): (usize, &usize)| Some((k, domain.absence(r)?));
            own.exceptions = rows.iter().enumerate().filter_map(absent).collect();
            own.data.clear(items.len());
            own.data.select(domain.data(), &items)
        }
        let all = rows.into();
        for &s in &source.written {
            let i = s.index();
            self.touch(s);
            self.bindings[i] = match &source.bindings[i] {
                Binding::Input(view) => Binding::rows(*view, &all),
                Binding::Parent(column, parents) => {
                    Binding::rows(View::from(*column).select(parents), &all)
                }
                Binding::Calculated(_) | Binding::Shared(_) => {
                    let mut out = self.buffer();
                    let column = source.buffered(s, SmallVec::new()).expect("a buffer");
                    out.gather(&column, rows);
                    Binding::Calculated(out)
                }
                Binding::List(id, item) => Binding::List(*id, *item),
                Binding::Forward(below, base) => Binding::Forward(*below, *base),
                Binding::Unbound => Binding::Unbound,
            };
            self.patched[i] = source.patched[i];
            self.published[i] = source.published[i];
            self.children[i].clone_from(&source.children[i]);
            if !source.active[i].is_empty() {
                self.active[i].extend(rows.iter().map(|&r| source.active[i][r]))
            }
        }
    }
    fn active(&self, s: Slot, row: usize) -> bool {
        self.active[s.index()].get(row) != Some(&false)
    }
    fn forward_of(&self, s: Slot, row: usize) -> Option<Slot> {
        match self.bindings[s.index()] {
            Binding::Forward(source, _) if self.active(s, row) => Some(source),
            _ => None,
        }
    }
    fn root(&self, mut s: Slot, row: usize) -> Slot {
        if let Some(base) = self.base(s) {
            return base;
        }
        while let Some(source) = self.forward_of(s, row) {
            s = source
        }
        s
    }
    fn items_of(
        &self,
        s: Slot,
        row: usize,
    ) -> Option<(&Storage<'a>, Slot, std::ops::Range<usize>)> {
        let Binding::List(id, item) = self.bindings[s.index()] else {
            return None;
        };
        let domain = &self.domains[id];
        (self.active(s, row) && domain.absence(row).is_none())
            .then(|| (domain.data(), item, domain.range(row)))
    }
    fn find<const OWNED: bool>(&self, s: Slot, row: usize) -> Found<'_, 'a> {
        if OWNED {
            return Found::Node(self, s, row);
        }
        let s = self.origin(s);
        if !self.patched[s.index()] {
            return self.beneath::<false>(s, row);
        }
        match self.beneath::<false>(self.root(s, row), row) {
            Found::Cell(v)
                if match &v {
                    ValueRef::Missing => !self.present(s, row),
                    v => !v.is_record() && v.list_len().is_none(),
                } =>
            {
                Found::Cell(v)
            }
            _ => Found::Node(self, s, row),
        }
    }
    fn beneath<const OWNED: bool>(&self, s: Slot, row: usize) -> Found<'_, 'a> {
        let binding = &self.bindings[s.index()];
        if matches!(binding, Binding::Unbound) || !self.active(s, row) {
            let path = &self.layout[s];
            if matches!(path.step, Step::Scope) {
                return Found::Cell(ValueRef::Missing);
            }
            return self.inherit::<OWNED>(path.parent, row, &path.step);
        }
        Found::Cell(match binding {
            Binding::Input(view) => view.at(row),
            Binding::Parent(column, parents) => column.at(parents[row]),
            Binding::Calculated(out) => out.at(row),
            Binding::Shared(out) => out.at(row),
            Binding::Forward(source, _) => return self.find::<OWNED>(*source, row),
            Binding::List(id, item) => match self.domains[*id].absence(row) {
                Some(v) => v,
                None if OWNED => self.domains[*id].owned(*item, row, None),
                None => return Found::Node(self, s, row),
            },
            Binding::Unbound => unreachable!(),
        })
    }
    fn inherit<const OWNED: bool>(&self, mut s: Slot, row: usize, step: &Step) -> Found<'_, 'a> {
        while let Some(source) = self.forward_of(s, row) {
            if let Some(field) = self.layout.get(source, step.clone())
                && (self.patched[field.index()]
                    || !matches!(self.bindings[field.index()], Binding::Unbound))
            {
                return self.find::<OWNED>(field, row);
            }
            s = source;
        }
        if let Some((items, item, range)) = self.items_of(s, row) {
            return match step {
                Step::Index(i) if *i < range.len() => items.find::<OWNED>(item, range.start + i),
                _ => Found::Cell(ValueRef::Missing),
            };
        }
        match self.beneath::<OWNED>(s, row) {
            Found::Node(data, s, row) if !OWNED => data.project(s, row, step),
            found => Found::Cell(found.own().project(step)),
        }
    }
    /// Borrow a version without converting records or lists to owned objects.
    /// The borrow keeps all projections valid until the next write or reset.
    pub fn view(&self, s: Slot) -> View<'_, '_> {
        let view = self.whole(s).and_then(|v| v.view());
        view.unwrap_or_else(|| Column::Computed(self, s).into())
    }
    pub(super) fn observe(&self, s: Slot, row: usize) -> ValueRef<'_> {
        if row >= self.rows {
            return ValueRef::Missing;
        }
        self.find::<false>(s, row).borrow()
    }
    fn present(&self, mut s: Slot, row: usize) -> bool {
        loop {
            if self.children[s.index()].iter().any(|&child| {
                if matches!(self.bindings[child.index()], Binding::Unbound) {
                    self.present(child, row)
                } else {
                    !matches!(
                        self.find::<false>(child, row),
                        Found::Cell(ValueRef::Missing)
                    )
                }
            }) {
                return true;
            }
            let Some(source) = self.forward_of(s, row) else {
                return false;
            };
            s = source
        }
    }
    pub(super) fn length(&self, s: Slot, row: usize) -> Option<usize> {
        let root = self.root(s, row);
        match self.items_of(root, row) {
            Some((_, _, range)) => Some(range.len()),
            None => self.beneath::<false>(root, row).borrow().list_len(),
        }
    }
    fn project(&self, s: Slot, row: usize, step: &Step) -> Found<'_, 'a> {
        match self.layout.get(s, step.clone()) {
            Some(field) => self.find::<false>(field, row),
            None => self.inherit::<false>(s, row, step),
        }
    }
    pub(super) fn field(&self, s: Slot, row: usize, step: &Step) -> ValueRef<'_> {
        self.project(s, row, step).borrow()
    }
    pub(super) fn fields(&self, s: Slot, row: usize) -> Entries<'_> {
        if self.layout.ancestors(s).nth(8).is_some() {
            return ValueRef::from(self.read(s, row, None).materialize()).fields();
        }
        let mut layers = SmallVec::<[Slot; 8]>::new();
        let mut root = s;
        layers.push(root);
        while let Some(source) = self.forward_of(root, row) {
            root = source;
            layers.push(root)
        }
        if self.items_of(root, row).is_some() {
            return Entries::new();
        }
        let mut out = self.beneath::<false>(root, row).borrow().fields();
        let mut index = ahash::HashMap::<Text, usize>::default();
        for layer in layers.into_iter().rev() {
            for &field in &self.children[layer.index()] {
                if let Step::Field(key) = &self.layout[field].step {
                    let v = self.find::<false>(field, row).borrow();
                    let key = Text::borrowed(key.as_str());
                    let known = if out.len() < 32 {
                        out.iter().position(|(k, _)| *k == key)
                    } else {
                        for (i, (k, _)) in out.iter().enumerate().skip(index.len()) {
                            index.insert(k.clone(), i);
                        }
                        index.get(&key).copied()
                    };
                    match known {
                        Some(i) => out[i].1 = v,
                        None => out.push((key, v)),
                    }
                }
            }
        }
        out
    }
    pub(super) fn any_field(
        &self,
        s: Slot,
        row: usize,
        test: &mut dyn FnMut(&str, &ValueRef) -> bool,
    ) -> bool {
        let mut seen = ahash::HashSet::default();
        let mut layer = Some(s);
        let mut root = s;
        while let Some(s) = layer {
            for &field in &self.children[s.index()] {
                if let Step::Field(key) = &self.layout[field].step
                    && seen.insert(key.as_str())
                {
                    let v = self.find::<false>(field, row).borrow();
                    if !matches!(v, ValueRef::Missing) && test(key.as_str(), &v) {
                        return true;
                    }
                }
            }
            root = s;
            layer = self.forward_of(s, row)
        }
        let base = self.beneath::<false>(root, row).borrow().fields();
        let mut rest = base.iter().filter(|(k, _)| !seen.contains(k.as_str()));
        rest.any(|(k, v)| test(k.as_str(), v))
    }
    pub fn project_reader<'s>(&'s self, record: Slot, step: &'s Step) -> Reader<'s, 'a> {
        match self.layout.get(record, step.clone()) {
            Some(field) => self.reader(field),
            None => self.reader(record).project(step),
        }
    }
    pub fn detached(&self, s: Slot, row: usize) -> Variable {
        self.read(s, row, Some(&[])).materialize()
    }
    pub fn merged(&self, s: Slot, row: usize, omit: Omit) -> Variable {
        let v = self.read(s, row, omit);
        ValueRef::EmptyRecord.overlay(v).into()
    }
    pub(super) fn at(&self, s: Slot, row: usize) -> ValueRef<'a> {
        self.read(s, row, None)
    }
    pub fn read(&self, s: Slot, row: usize, omit: Omit) -> ValueRef<'a> {
        if row >= self.rows {
            return ValueRef::Missing;
        }
        if omit.is_none()
            && let Some((_, cells)) = self.shared.as_ref().filter(|shared| shared.0 == s)
        {
            let cells = cells.get_or_init(|| (0..self.rows).map(|_| OnceCell::new()).collect());
            if let Some(v) = cells[row].get() {
                return v.clone().into();
            }
            let mut v: Variable = match self.owned(s, row, None) {
                ValueRef::Missing => return ValueRef::Missing,
                v => v.into(),
            };
            if let Variable::Object(record) = &mut v {
                Rc::make_mut(record);
            }
            return cells[row].get_or_init(|| v).clone().into();
        }
        self.owned(s, row, omit)
    }
    // Compatibility boundary for consumers that keep a value beyond the
    // current storage borrow (including mutable object identity).
    fn owned(&self, s: Slot, row: usize, omit: Omit) -> ValueRef<'a> {
        let omitted = |key: &str| omit.is_some_and(|keys| keys.contains(&key));
        if !self.patched[s.index()] {
            if let Binding::List(id, item) = self.bindings[s.index()]
                && self.active(s, row)
            {
                return self.domains[id].owned(item, row, omit);
            }
            return match self.beneath::<true>(s, row) {
                Found::Node(data, s, row) => data.read(s, row, omit),
                Found::Cell(v) => v.capture(omit),
            };
        }
        // Apply a chain of immutable overlays in publication order to a
        // single shallow copy. Stop at an already observed parent version.
        let mut prior = s;
        let mut layers = SmallVec::<[Slot; 8]>::new();
        while let Binding::Forward(source, _) = self.bindings[prior.index()] {
            if !self.active[prior.index()].is_empty() {
                break;
            }
            layers.push(prior);
            prior = source;
            if omit.is_none() && self.shares(prior) {
                break;
            }
        }
        let value = if layers.is_empty() {
            layers.push(s);
            self.beneath::<true>(s, row).own()
        } else {
            self.read(prior, row, omit)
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
                if !matches!(&self.layout[*child].step, Step::Field(k) if !omitted(k))
                    || !self.active[child.index()].is_empty()
                {
                    break;
                }
                leaf = *child;
                if !matches!(self.bindings[leaf.index()], Binding::Unbound) || self.shares(leaf) {
                    break;
                }
            }
            if leaf != s {
                let mut result = self.read(leaf, row, omit);
                if matches!(result, ValueRef::Missing) {
                    return result;
                }
                while leaf != s {
                    let Step::Field(key) = &self.layout[leaf].step else {
                        unreachable!()
                    };
                    let mut fields = VariableMap::with_capacity(1);
                    fields.insert_str(key, result.into());
                    result = Variable::from_object(fields).into();
                    leaf = self.layout[leaf].parent;
                }
                return result;
            }
        }
        let base = match value {
            ValueRef::Missing | ValueRef::EmptyRecord => Variable::Null,
            v if omit.is_some() && prior == s => v.build(omit),
            v => v.into(),
        };
        let children = layers
            .iter()
            .rev()
            .flat_map(|layer| &self.children[layer.index()])
            .filter(|c| self.active(**c, row) || self.patched[c.index()])
            .map(|&child| (child, &self.layout[child].step));
        let mut fields = match base {
            Variable::Array(mut items) => {
                let cells = Rc::make_mut(&mut items).get_mut();
                for (child, step) in children {
                    if let Step::Index(i) = step
                        && let Some(cell) = cells.get_mut(*i)
                    {
                        *cell = self.read(child, row, omit).into();
                    }
                }
                return Variable::Array(items).into();
            }
            Variable::Object(fields) => Rc::unwrap_or_clone(fields).into_inner(),
            _ => VariableMap::with_capacity(self.children[s.index()].len()),
        };
        let mut present = !absent;
        let distinct = fields.is_empty() && layers.len() == 1;
        for (child, step) in children {
            let Step::Field(key) = step else { continue };
            let hidden = omitted(key);
            if hidden && present {
                continue;
            }
            match self.read(child, row, omit) {
                ValueRef::Missing => {
                    fields.remove_str(key);
                }
                v => {
                    present = true;
                    if hidden {
                        continue;
                    }
                    if distinct {
                        fields.append(key, v.into());
                    } else {
                        fields.insert_str(key, v.into());
                    }
                }
            }
        }
        if !present {
            return ValueRef::Missing;
        }
        Variable::from_object(fields).into()
    }
}
