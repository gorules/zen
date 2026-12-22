use super::{Column, Slot, Slots, Step, ValueRef, View};
use crate::variable::Variable;
use rust_decimal::Decimal;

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
    Unbound,
}

struct Domain<'a> {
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
        self.children.iter_mut().for_each(Vec::clear);
        self.active.iter_mut().for_each(Vec::clear);
        self.used = 0;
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
    fn input_base(&self, s: Slot) -> Option<Column<'a>> {
        match &self.bindings[s.index()] {
            Binding::Input(v) if matches!(v.selection(), super::Selection::All) => Some(v.column()),
            Binding::Unbound => {
                let path = &self.layout[s];
                let Step::Field(k) = &path.step else {
                    return None;
                };
                let Column::Struct(cols) = self.input_base(path.parent)? else {
                    return None;
                };
                cols.get(k).filter(|c| c.len() >= cols.len())
            }
            _ => None,
        }
    }

    /// Copy only selected cells on subsequent updates. Return the number of
    /// cells initialized or written, including first-use mask initialization.
    pub fn publish_selected(&mut self, slot: Slot, rows: &[usize], out: &Output<'a>) -> usize {
        assert_eq!(rows.len(), out.len());
        if rows.is_empty() {
            return 0;
        }
        let index = slot.index();
        let mut visits = 0;
        if !matches!(self.bindings[index], Binding::Calculated(_)) {
            let mut initial = Output::new();
            initial.collect_numeric(self.rows, |r| self.base(slot, r));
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
            dst.replace(r, out.at(i));
            if !self.active[index].is_empty() {
                self.active[index][r] = true
            }
            visits += 1;
        }
        if self.patched[index] {
            for (mut s, _) in self.layout.iter().skip(index + 1) {
                let child = s.index();
                if matches!(self.bindings[child], Binding::Unbound) && !self.patched[child] {
                    continue;
                }
                while s != slot && !matches!(self.layout[s].step, Step::Scope) {
                    s = self.layout[s].parent
                }
                if s != slot {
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
    pub fn list(&self, s: Slot) -> Option<(&[usize], &Storage<'a>, Slot)> {
        if self.patched[s.index()] || !self.active[s.index()].is_empty() {
            return None;
        }
        let Binding::List(id, item) = self.bindings[s.index()] else {
            return None;
        };
        let domain = &self.domains[id];
        Some((&domain.offsets, &domain.data, item))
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
                data: Box::new(Self::new(self.layout, 0)),
            })
        }
        let domain = &mut self.domains[id];
        domain.offsets = offsets;
        std::mem::swap(&mut *domain.data, child);
        self.replace(slot, Binding::List(id, item));
    }
    /// Temporarily lend a domain to a downstream block in the same plan.
    /// Exchange again before accessing either list.
    pub fn exchange_list(&mut self, slot: Slot, child: &mut Storage<'a>) {
        assert!(std::ptr::eq(self.layout, child.layout));
        let Binding::List(id, _) = self.bindings[slot.index()] else {
            panic!("expected list")
        };
        std::mem::swap(&mut *self.domains[id].data, child);
    }
    pub fn project_list(&mut self, slot: Slot, source: Slot, item: Slot) {
        let Binding::List(id, _) = self.bindings[source.index()] else {
            panic!("expected list")
        };
        self.replace(slot, Binding::List(id, item));
    }
    /// On a newly constructed record, remove only direct null fields.
    /// This is the result of merging into an empty record. Dense numeric
    /// children have no exceptional cells and require no row walk.
    pub fn omit_null_fields(&mut self, record: Slot, rows: &[usize]) -> bool {
        if !matches!(self.bindings[record.index()], Binding::Unbound)
            || !self.patched[record.index()]
        {
            return false;
        }
        // A projection with every field omitted must still produce {}.
        // The caller's record merge handles this exceptional shape.
        if self.children[record.index()]
            .iter()
            .all(|s| match &self.bindings[s.index()] {
                Binding::Calculated(out) => !out.values.is_empty(),
                _ => true,
            })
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
    /// Publish atomically after execution, even when the destination is an operand.
    pub fn publish(&mut self, slot: Slot, out: Output<'a>) -> Output<'a> {
        assert_eq!(self.rows, out.len());
        match self.replace(slot, Binding::Calculated(out)) {
            Binding::Calculated(old) => old,
            _ => Output::new(),
        }
    }
    fn replace(&mut self, slot: Slot, next: Binding<'a>) -> Binding<'a> {
        if self.patched[slot.index()] {
            for (mut s, _) in self.layout.iter().skip(slot.index() + 1) {
                let index = s.index();
                while s != slot && !matches!(self.layout[s].step, Step::Scope) {
                    s = self.layout[s].parent;
                }
                if s == slot {
                    self.bindings[index] = Binding::Unbound;
                    self.patched[index] = false;
                    self.children[index].clear();
                    self.active[index].clear();
                }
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
            Binding::Unbound => self.input(s),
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
                Variable::from_array(
                    range
                        .map(|i| domain.data.at(*slot, i).materialize())
                        .collect(),
                )
                .into()
            }
            Binding::Input(c) => c.at(row),
            Binding::Calculated(o) => o.at(row),
            Binding::Unbound => match &self.layout[s].step {
                Step::Scope => ValueRef::Missing,
                step => self.base(self.layout[s].parent, row).project(step),
            },
        }
    }
    pub fn at(&self, s: Slot, row: usize) -> ValueRef<'a> {
        if row >= self.rows {
            return ValueRef::Missing;
        }
        let value = self.base(s, row);
        if !self.patched[s.index()] {
            return value;
        }
        if !matches!(value, ValueRef::Missing) && !value.is_record() && value.list_len().is_none() {
            return value;
        }
        let absent = matches!(value, ValueRef::Missing);
        let mut parent = value.materialize().depth_clone(1);
        for &child in &self.children[s.index()] {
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
