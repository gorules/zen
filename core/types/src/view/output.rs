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
    Input(Column<'a>),
    Calculated(Output<'a>),
    Unbound,
}

/// Caller-owned addresses in logical row order. A parent replacement shadows
/// older descendants. A later child write is projected into the parent only
/// when the whole parent is requested.
pub struct Storage<'a> {
    layout: &'a Slots,
    rows: usize,
    bindings: Vec<Binding<'a>>,
    patched: Vec<bool>,
}
impl<'a> Storage<'a> {
    pub fn new(layout: &'a Slots, rows: usize) -> Self {
        Self {
            layout,
            rows,
            bindings: (0..layout.len()).map(|_| Binding::Unbound).collect(),
            patched: vec![false; layout.len()],
        }
    }
    pub fn layout(&self) -> &Slots {
        self.layout
    }
    pub fn len(&self) -> usize {
        self.rows
    }
    pub fn is_empty(&self) -> bool {
        self.rows == 0
    }
    pub fn bind(&mut self, slot: Slot, column: Column<'a>) {
        self.replace(slot, Binding::Input(column));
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
                }
            }
        }
        self.patched[slot.index()] = false;
        let mut p = slot;
        while !matches!(self.layout[p].step, Step::Scope) {
            p = self.layout[p].parent;
            self.patched[p.index()] = true;
        }
        std::mem::replace(&mut self.bindings[slot.index()], next)
    }
    pub fn column(&self, s: Slot) -> Option<Column<'_>> {
        if self.patched[s.index()] {
            return None;
        }
        match &self.bindings[s.index()] {
            Binding::Input(c) => Some(*c),
            Binding::Calculated(o) => Some(o.column()),
            Binding::Unbound => None,
        }
    }
    fn base(&self, s: Slot, row: usize) -> ValueRef<'a> {
        match &self.bindings[s.index()] {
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
        let mut parent = value.materialize().depth_clone(1);
        for (child, path) in self.layout.iter() {
            if path.parent != s
                || (matches!(self.bindings[child.index()], Binding::Unbound)
                    && !self.patched[child.index()])
            {
                continue;
            }
            match &path.step {
                Step::Scope => continue,
                Step::Field(key) => {
                    if !parent.is_object() {
                        parent = Variable::empty_object()
                    }
                    let obj = parent.as_object().unwrap();
                    let v = self.at(child, row);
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
        parent.into()
    }
}
