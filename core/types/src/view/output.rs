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
}
impl<'a> Output<'a> {
    pub fn new() -> Self {
        Self::default()
    }
    /// Optimistically write numeric results. Widen the populated prefix
    /// once on the first exception, without re-reading any source.
    pub fn collect_numeric(&mut self, n: usize, mut get: impl FnMut(usize) -> ValueRef<'a>) {
        let dst = self.decimals();
        dst.reserve(n);
        for i in 0..n {
            match get(i) {
                ValueRef::Number(v) => dst.push(v),
                other => {
                    self.kind = Kind::Values;
                    self.values.reserve(n);
                    self.values
                        .extend(self.decimals.iter().copied().map(ValueRef::Number));
                    self.values.push(other);
                    self.values.extend((i + 1..n).map(get));
                    break;
                }
            }
        }
    }
    pub fn len(&self) -> usize {
        self.column().len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn column(&self) -> Column<'_> {
        match self.kind {
            Kind::I64 => Column::I64(&self.ints),
            Kind::Decimal => Column::Decimal(&self.decimals),
            Kind::Bool => Column::Bool(&self.bools),
            Kind::Values => Column::Refs(&self.values),
        }
    }
    pub fn at(&self, row: usize) -> ValueRef<'a> {
        match self.kind {
            Kind::I64 => self.ints.get(row).map(|n| ValueRef::Number((*n).into())),
            Kind::Decimal => self.decimals.get(row).copied().map(ValueRef::Number),
            Kind::Bool => self.bools.get(row).copied().map(ValueRef::Bool),
            Kind::Values => self.values.get(row).cloned(),
        }
        .unwrap_or_default()
    }
    pub fn integers(&mut self) -> &mut Vec<i64> {
        self.values.clear();
        self.kind = Kind::I64;
        self.ints.clear();
        &mut self.ints
    }
    pub fn decimals(&mut self) -> &mut Vec<Decimal> {
        self.values.clear();
        self.kind = Kind::Decimal;
        self.decimals.clear();
        &mut self.decimals
    }
    pub fn booleans(&mut self) -> &mut Vec<bool> {
        self.values.clear();
        self.kind = Kind::Bool;
        self.bools.clear();
        &mut self.bools
    }
    pub fn values(&mut self) -> &mut Vec<ValueRef<'a>> {
        self.kind = Kind::Values;
        self.values.clear();
        &mut self.values
    }
    pub fn integer_buffer(&mut self) -> Option<&mut [i64]> {
        matches!(self.kind, Kind::I64).then_some(&mut self.ints)
    }
    /// Widen the current buffer for heterogeneous updates.
    pub fn cells(&mut self) -> &mut [ValueRef<'a>] {
        if !matches!(self.kind, Kind::Values) {
            self.values.clear();
            for i in 0..self.len() {
                self.values.push(self.at(i))
            }
            self.kind = Kind::Values;
        }
        &mut self.values
    }
    /// Keep the logical row positions when a consumer rejects some results.
    pub fn mask(&mut self, valid: impl Fn(usize) -> bool) {
        for (i, v) in self.cells().iter_mut().enumerate() {
            if !valid(i) {
                *v = ValueRef::Missing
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
