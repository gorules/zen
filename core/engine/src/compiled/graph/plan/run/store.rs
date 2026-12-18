use crate::compiled::graph::errors::SharedErrors;
use crate::compiled::graph::plan::view::{Expr, Level, MaskId, Node, Ref, SlotId, M};
use crate::compiled::graph::plan::{SegPlan, Source};
use crate::compiled::leaf::{Bits, Dict, Field, Leaf, Records};
use crate::compiled::shred::Normalizer;
use ahash::HashMap;
use std::cell::OnceCell;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::{Column, Columns, Dictionary, Values};
use zen_expression::Variable;
use zen_types::symbol::Symbol;
use zen_types::variable::VariableMap;

pub(super) type Shredded<'a> = Option<(Rc<Records<'a>>, Rc<[u64]>, bool)>;

pub(super) struct Restated<'r> {
    rows: &'r [u64],
    found: OnceCell<Option<Vec<u64>>>,
}

impl<'r> Restated<'r> {
    pub(super) fn new(rows: &'r [u64]) -> Self {
        Self {
            rows,
            found: OnceCell::new(),
        }
    }

    fn holds<'a>(&self, a: &Shaped<'a>, b: &Shaped<'a>, row: usize) -> bool {
        self.found
            .get_or_init(|| Store::restated(a, b, self.rows))
            .as_ref()
            .is_some_and(|rows| Bits::get(rows, row))
    }
}

pub(super) struct Shaped<'a> {
    leaf: Option<(Leaf<'a>, Rc<[u64]>)>,
    obj: Option<Rc<[u64]>>,
    fields: Vec<(Symbol, Shaped<'a>)>,
    same: Vec<Option<usize>>,
    order: Vec<(usize, Rc<[u64]>)>,
}

pub(super) struct Equality {
    valued: (Option<Vec<u64>>, Option<Vec<u64>>),
    pairs: Vec<(usize, usize, Equality)>,
    only: (Vec<usize>, Vec<usize>),
}

#[derive(Clone)]
struct Shared<'a> {
    column: Column<'a>,
    coded: Option<Vec<Variable>>,
}

impl<'a> Shared<'a> {
    fn new(column: Column<'a>, rows: usize) -> Self {
        let coded = match column.values {
            Values::Dict { values, .. } if Self::textual(values) && values.len() <= rows => Some(
                (0..values.len())
                    .map(|code| values.variable(code))
                    .collect(),
            ),
            _ => None,
        };
        Self { column, coded }
    }

    fn textual(values: Dictionary) -> bool {
        match values {
            Dictionary::Text { .. } => true,
            Dictionary::Column(column) => matches!(
                column.values,
                Values::Text { .. } | Values::Utf8 { .. } | Values::LargeUtf8 { .. }
            ),
            _ => false,
        }
    }

    #[inline]
    fn variable(&self, row: usize) -> Variable {
        match &self.coded {
            None => self.column.variable(row),
            Some(coded) => self.coded(coded, row),
        }
    }

    #[inline(never)]
    fn coded(&self, coded: &[Variable], row: usize) -> Variable {
        if !self.column.valid(row) {
            return Variable::Null;
        }
        self.column
            .code(row)
            .and_then(|code| coded.get(code))
            .cloned()
            .unwrap_or(Variable::Null)
    }
}

pub(super) type Entries<'g> = Option<&'g [(Arc<str>, Arc<str>)]>;
pub(super) type Spread = (Rc<[u64]>, Rc<[u64]>);
pub(super) struct View<'v> {
    pub column: Column<'v>,
    pub local: bool,
    pub presence: Option<&'v Rc<[u64]>>,
    pub dict: Option<&'v Rc<Dict>>,
}
pub(super) type Origin<'s, 'a> = Option<(&'s Leaf<'a>, &'s Option<Rc<[u64]>>)>;

pub(super) struct Group<'a> {
    pub materialized: bool,
    pub positions: Option<Rc<[usize]>>,
    pub leaves: Vec<Flat<'a>>,
}
#[derive(Clone, Copy)]
pub(super) struct Mark {
    pub slots: usize,
    pub masks: usize,
}

pub(super) type Flat<'a> = (Arc<str>, Leaf<'a>, Option<Rc<[u64]>>);
pub(super) type Layered<'a> = (Arc<str>, Leaf<'a>, Rc<[u64]>);

// Top-level validity comes from the external buffers. A nested call inherits
// structural presence from its caller, including present nulls.
enum Presence {
    External,
    Bound(Vec<Rc<[u64]>>, InputDates),
}

// Normalization of an item list checks the complete subtree for dates
// carrying a source spelling. Splitting it into fields preserves the proof.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum InputDates {
    Normalized,
    Unchecked,
}

// Project simple members before materializing a whole child object.
struct Record<'a> {
    slot: SlotId,
    fields: Vec<Field<'a>>,
    dense: OnceCell<Leaf<'a>>,
}

pub(crate) struct Store<'a> {
    records: Vec<Record<'a>>,
    pub(super) rows: usize,
    pub(super) words: usize,
    presence: Presence,
    pub(super) slots: Vec<Option<Leaf<'a>>>,
    inputs: Vec<Option<(Column<'a>, std::cell::OnceCell<Leaf<'a>>)>>,
    arena: Vec<u64>,
    offsets: Vec<u32>,
    masked: HashMap<Ref, Leaf<'a>>,
    // Arena regions have a fixed stride and are never recycled on branch rewind.
    shared: Vec<Option<Rc<[u64]>>>,
    pub(super) ones: Rc<[u64]>,
    none: Option<Rc<[u64]>>,
    pub(super) errors: SharedErrors,
    pub(super) groups: Vec<Group<'a>>,
    pub(super) hints: Vec<(SlotId, Rc<[i32]>, usize)>,
    pub(super) laned: usize,
    pub(super) vacant: Vec<SlotId>,
}

impl Drop for Store<'_> {
    fn drop(&mut self) {
        let (arena, offsets) = (
            std::mem::take(&mut self.arena),
            std::mem::take(&mut self.offsets),
        );
        Store::POOL.with_borrow_mut(|pool| *pool = (arena, offsets));
    }
}

impl<'a> Store<'a> {
    const NONE: u32 = u32::MAX;
    const ONES: usize = 0;

    thread_local! {
        static POOL: std::cell::RefCell<(Vec<u64>, Vec<u32>)> = const { std::cell::RefCell::new((Vec::new(), Vec::new())) };
    }

    pub(super) fn new(seg: &SegPlan, input: &Columns<'a>, dated: Vec<(usize, Leaf<'a>)>) -> Self {
        let rows = input.rows;
        let mut store = Self::empty(seg, rows, Presence::External);
        store.inputs = seg
            .slots
            .iter()
            .map(|info| match info.source {
                Source::Input(index) => input.get(index).map(|(_, column)| {
                    let leaf = std::cell::OnceCell::new();
                    if let Some((_, dated)) = dated.iter().find(|(at, _)| *at == index) {
                        let _ = leaf.set(dated.clone());
                    }
                    (*column, leaf)
                }),
                Source::Op | Source::Patched(_) => None,
            })
            .collect();
        store
    }

    // The bound leaves already live as long as the outer run. Bind their
    // handles directly so pass-through results retain the original buffers.
    pub(super) fn bound(
        seg: &SegPlan,
        rows: usize,
        values: &[Leaf<'a>],
        present: Vec<Rc<[u64]>>,
        dates: InputDates,
    ) -> Self {
        debug_assert_eq!(values.len(), present.len());
        let mut store = Self::empty(seg, rows, Presence::Bound(present, dates));
        for (slot, info) in store.slots.iter_mut().zip(&seg.slots) {
            if let Source::Input(index) = info.source {
                *slot = Some(values[index].clone());
            }
        }
        store
    }

    pub(super) fn child_argument(&self, leaf: Leaf<'a>, inherited: bool) -> (Leaf<'a>, InputDates) {
        if inherited && matches!(self.presence, Presence::Bound(_, InputDates::Normalized)) {
            return (leaf, InputDates::Normalized);
        }
        let checked = Normalizer::child(leaf);
        let dates = match &checked {
            // Normalizer::child inspects these buffers recursively. An
            // external input has already passed through Normalizer::input.
            Leaf::Typed(_) | Leaf::Any(_) => InputDates::Normalized,
            Leaf::Input(_) if inherited && matches!(self.presence, Presence::External) => {
                InputDates::Normalized
            }
            _ => InputDates::Unchecked,
        };
        (checked, dates)
    }

    fn empty(seg: &SegPlan, rows: usize, presence: Presence) -> Self {
        let words = rows.div_ceil(64);
        let (mut arena, mut offsets) = Self::POOL.with_borrow_mut(std::mem::take);
        let ones: Rc<[u64]> = Bits::ones(rows).into();
        arena.clear();
        arena.extend_from_slice(&ones);
        arena.resize(words * 2, 0);
        offsets.clear();
        offsets.resize(seg.masks.exprs.len(), Self::NONE);
        Self {
            rows,
            words,
            presence,
            slots: vec![None; seg.slots.len()],
            inputs: Vec::new(),
            arena,
            offsets,
            masked: HashMap::default(),
            shared: Vec::new(),
            ones,
            none: None,
            errors: SharedErrors::new(rows),
            records: Vec::new(),
            groups: Vec::new(),
            hints: Vec::new(),
            laned: 0,
            vacant: Vec::new(),
        }
    }

    pub(super) fn enter(&mut self, seg: &SegPlan) {
        self.slots.resize(seg.slots.len(), None);
        self.offsets.resize(seg.masks.exprs.len(), Self::NONE);
    }

    pub(super) fn release(&mut self, slot: SlotId) {
        self.slots[slot as usize] = None;
        if !self.masked.is_empty() {
            self.masked.retain(|r, _| r.slot != slot);
        }
        self.hints.retain(|(s, ..)| *s != slot);
        self.records.retain(|r| r.slot != slot);
    }

    pub(super) fn rewind(&mut self, Mark { slots, masks }: Mark) {
        self.slots.truncate(slots);
        self.records.retain(|r| (r.slot as usize) < slots);
        self.offsets.truncate(masks);
        let kept = |slot: SlotId, m: M| {
            (slot as usize) < slots
                && match m {
                    M::Id(id) => (id as usize) < masks,
                    _ => true,
                }
        };
        self.masked.retain(|r, _| kept(r.slot, r.present));
        self.hints.retain(|(slot, ..)| kept(*slot, M::All));
    }

    pub(super) fn record(&mut self, slot: SlotId, fields: Vec<Field<'a>>) {
        self.records.push(Record {
            slot,
            fields,
            dense: OnceCell::new(),
        });
    }

    pub(super) fn member(&mut self, seg: &SegPlan, from: Ref, name: &str) -> Option<Leaf<'a>> {
        let record = self.records.iter().find(|r| r.slot == from.slot)?;
        let Some((_, field, present)) = record.fields.iter().find(|(k, _, _)| k.as_str() == name)
        else {
            return Some(Leaf::nulls(self.rows));
        };
        let value = Leaf::masked(field.clone(), present);
        Some(Leaf::masked(value, &self.mask(seg, from.present)))
    }

    pub(super) fn leaf(&self, slot: SlotId) -> Leaf<'a> {
        if let Some(Some(leaf)) = self.slots.get(slot as usize) {
            return leaf.clone();
        }
        match self.inputs.get(slot as usize) {
            Some(Some((column, leaf))) => leaf
                .get_or_init(|| Normalizer::input(*column, self.rows))
                .clone(),
            _ => match self.records.iter().find(|r| r.slot == slot) {
                Some(record) => record
                    .dense
                    .get_or_init(|| {
                        crate::compiled::census::Census::movement(
                            "child result rows",
                            self.rows,
                            0,
                        );
                        Leaf::Any(
                            (0..self.rows)
                                .map(|i| Records::object(&record.fields, i))
                                .collect(),
                        )
                    })
                    .clone(),
                None => Leaf::nulls(self.rows),
            },
        }
    }

    fn bits(&self, at: usize) -> &[u64] {
        &self.arena[at..at + self.words]
    }

    pub(super) fn mask(&mut self, seg: &SegPlan, m: M) -> Rc<[u64]> {
        match m {
            M::All => self.ones.clone(),
            m => {
                let at = self.region(seg, m);
                if at == Self::ONES {
                    return self.ones.clone();
                }
                let region = at / self.words;
                if let Some(Some(shared)) = self.shared.get(region) {
                    return shared.clone();
                }
                let bits = self.bits(at);
                let bits: Rc<[u64]> = match bits {
                    _ if bits == &*self.ones => self.ones.clone(),
                    _ if bits.iter().all(|word| *word == 0) => self
                        .none
                        .get_or_insert_with(|| vec![0u64; self.words].into())
                        .clone(),
                    _ => bits.into(),
                };
                if self.shared.len() <= region {
                    self.shared.resize(region + 1, None);
                }
                self.shared[region] = Some(bits.clone());
                bits
            }
        }
    }

    pub(super) fn missing(&self, seg: &SegPlan, path: &str, r: Ref) -> bool {
        (!path.contains('.') || Self::bounded(seg, r.present, r.slot)) && self.absent(seg, r.slot)
    }

    fn bounded(seg: &SegPlan, m: M, slot: SlotId) -> bool {
        let M::Id(id) = m else {
            return false;
        };
        match seg.masks.exprs.get(id as usize) {
            Some(Expr::Validity(s) | Expr::Valued(s)) => *s == slot,
            Some(Expr::And(a, b)) => Self::bounded(seg, *a, slot) || Self::bounded(seg, *b, slot),
            _ => false,
        }
    }

    pub(super) fn absent(&self, seg: &SegPlan, slot: SlotId) -> bool {
        let Some(Source::Input(index)) = seg.slots.get(slot as usize).map(|info| &info.source)
        else {
            return false;
        };
        self.input_mask(slot, *index)
            .is_some_and(|(bits, offset)| Bits::range(bits, offset, offset + self.rows, false))
    }

    fn input_mask(&self, slot: SlotId, index: usize) -> Option<(&[u64], usize)> {
        match &self.presence {
            Presence::Bound(bits, _) => Some((&bits[index], 0)),
            // Read through the bound input slot. Resolving the validity of an
            // unused decimal or temporal column could convert its whole buffer.
            Presence::External => self
                .inputs
                .get(slot as usize)?
                .as_ref()?
                .0
                .resolved_validity(),
        }
    }

    fn region(&mut self, seg: &SegPlan, m: M) -> usize {
        match m {
            M::All => Self::ONES,
            M::None => self.words,
            M::Id(id) => self.expr(seg, id),
        }
    }

    fn push(&mut self, bits: &[u64]) -> usize {
        let at = self.arena.len();
        self.arena
            .extend_from_slice(&bits[..self.words.min(bits.len())]);
        self.arena.resize(at + self.words, 0);
        at
    }

    fn expr(&mut self, seg: &SegPlan, id: MaskId) -> usize {
        if let Some(&at) = self
            .offsets
            .get(id as usize)
            .filter(|at| **at != Self::NONE)
        {
            return at as usize;
        }
        let words = self.words;
        let at = match seg.masks.exprs[id as usize] {
            Expr::Validity(slot) => match seg.slots[slot as usize].source {
                Source::Input(index) => match self.input_mask(slot, index) {
                    Some((bits, offset)) => self.push(&Bits::window(bits, offset, self.rows)),
                    None => Self::ONES,
                },
                Source::Op | Source::Patched(_) => {
                    let bits = self.leaf(slot).validity(self.rows);
                    self.push(&bits)
                }
            },
            Expr::Valued(slot) => {
                let bits = self.leaf(slot).valued(self.rows);
                self.push(&bits)
            }
            Expr::And(a, b) | Expr::Or(a, b) => {
                let (a, b) = (self.region(seg, a), self.region(seg, b));
                let at = self.arena.len();
                self.arena.resize(at + words, 0);
                let and = matches!(seg.masks.exprs[id as usize], Expr::And(..));
                for w in 0..words {
                    self.arena[at + w] = match and {
                        true => self.arena[a + w] & self.arena[b + w],
                        false => self.arena[a + w] | self.arena[b + w],
                    };
                }
                at
            }
            Expr::Not(a) => {
                let a = self.region(seg, a);
                let at = self.arena.len();
                self.arena.resize(at + words, 0);
                for w in 0..words {
                    self.arena[at + w] = !self.arena[a + w] & self.arena[Self::ONES + w];
                }
                at
            }
            Expr::Produced(_) => self.words,
        };
        if let Some(slot) = self.offsets.get_mut(id as usize) {
            *slot = at as u32;
        }
        at
    }

    pub(super) fn produce(&mut self, m: M, bits: Rc<[u64]>) {
        if let M::Id(id) = m {
            let at = if Rc::ptr_eq(&bits, &self.ones) {
                Self::ONES
            } else {
                self.push(&bits)
            };
            if let Some(slot) = self.offsets.get_mut(id as usize) {
                *slot = at as u32;
            }
        }
    }

    pub(super) fn implied(seg: &SegPlan, r: Ref) -> bool {
        match r.present {
            M::All => true,
            M::None => false,
            M::Id(id) => {
                matches!(seg.masks.exprs[id as usize], Expr::Validity(s) | Expr::Valued(s) if s == r.slot)
            }
        }
    }

    pub(super) fn value(&mut self, seg: &SegPlan, r: Ref) -> Leaf<'a> {
        if Self::implied(seg, r) {
            return self.leaf(r.slot);
        }
        if let Some(cached) = self.masked.get(&r) {
            return cached.clone();
        }
        let mask = self.mask(seg, r.present);
        let masked = Leaf::masked(self.leaf(r.slot), &mask);
        self.masked.insert(r, masked.clone());
        masked
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub(super) fn shape(&mut self, seg: &SegPlan, node: &Node) -> Shaped<'a> {
        let leaf = node
            .leaf
            .map(|r| (self.value(seg, r), self.mask(seg, r.present)));
        let obj = node.obj.map(|m| self.mask(seg, m));
        let fields = node
            .fields
            .iter()
            .map(|(key, child)| (Symbol::from(key.as_ref()), self.shape(seg, child)))
            .collect();
        // Only materialized object aliases need shared rows. Most shapes
        // contain scalar leaves or distinct children and need no alias map.
        let mut same = Vec::new();
        for (at, (_, child)) in node.fields.iter().enumerate() {
            if child.fields.is_empty() {
                continue;
            }
            if let Some(earlier) = node.fields[..at]
                .iter()
                .position(|(_, other)| other == child)
            {
                same.resize(at + 1, None);
                same[at] = Some(earlier);
            }
        }
        let order = node
            .order
            .iter()
            .flat_map(|entries| entries.iter())
            .map(|&(at, m)| (at, self.mask(seg, m)))
            .collect();
        Shaped {
            order,
            leaf,
            obj,
            fields,
            same,
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub(super) fn objects(
        shape: &Shaped<'a>,
        rows: usize,
        positions: Option<&[usize]>,
    ) -> Vec<Variable> {
        // A leaf already has a column. Read it at the owning row instead
        // of allocating and then draining an intermediate vector per leaf.
        #[derive(Clone)]
        enum Field<'c> {
            Leaf(Shared<'c>),
            Selected(&'c [Variable]),
            Objects(Vec<Variable>),
        }

        impl Field<'_> {
            fn take(&mut self, local: usize, row: usize) -> Variable {
                match self {
                    Field::Leaf(leaf) => leaf.variable(row),
                    Field::Selected(values) => values.get(local).cloned().unwrap_or(Variable::Null),
                    Field::Objects(values) => std::mem::replace(&mut values[local], Variable::Null),
                }
            }
        }

        let mut columns: Vec<Field> = Vec::with_capacity(shape.fields.len());
        for (at, (_, child)) in shape.fields.iter().enumerate() {
            let column = match shape
                .same
                .get(at)
                .copied()
                .flatten()
                .and_then(|earlier| columns.get(earlier))
            {
                Some(earlier) => earlier.clone(),
                None => match (&child.leaf, &child.obj) {
                    (Some((leaf, present)), None) => {
                        match positions.and_then(|at| leaf.selected_values(at, present)) {
                            Some(values) => Field::Selected(values),
                            None => Field::Leaf(Shared::new(leaf.column(), rows)),
                        }
                    }
                    _ => Field::Objects(Self::objects(child, rows, positions)),
                },
            };
            columns.push(column);
        }
        let full = match rows > 1 && shape.order.is_empty() {
            true => {
                let mut map = VariableMap::with_capacity(shape.fields.len());
                shape.fields.iter().for_each(|(key, _)| {
                    map.insert(key.clone(), Variable::Null);
                });
                map.shape().cloned()
            }
            false => None,
        };
        let leaf = shape
            .leaf
            .as_ref()
            .map(|(leaf, present)| (Shared::new(leaf.column(), rows), present));
        // Child object buffers are compact. Source columns and masks
        // remain indexed by the original row, including on nested forks.
        (0..rows)
            .map(|local| {
                let row = positions.map_or(local, |at| at[local]);
                if let Some((column, present)) = &leaf {
                    if Bits::get(present, row) {
                        return column.variable(row);
                    }
                }
                if !shape.obj.as_ref().is_some_and(|obj| Bits::get(obj, row)) {
                    return Variable::Null;
                }
                let complete = shape
                    .fields
                    .iter()
                    .all(|(_, child)| Self::exists(child, row));
                match (complete, &full) {
                    (true, Some(full)) => Variable::from_object(VariableMap::from_shape(
                        full.clone(),
                        columns.iter_mut().map(|column| column.take(local, row)),
                    )),
                    _ => {
                        let mut map = VariableMap::with_capacity(shape.fields.len());
                        Self::for_fields(shape, row, |at, key, _| {
                            map.insert(key.clone(), columns[at].take(local, row));
                        });
                        Variable::from_object(map)
                    }
                }
            })
            .collect()
    }

    fn for_fields(
        shape: &Shaped<'a>,
        row: usize,
        mut visit: impl FnMut(usize, &Symbol, &Shaped<'a>),
    ) {
        let mut field = |at: usize| {
            let (key, child) = &shape.fields[at];
            if Self::exists(child, row) {
                visit(at, key, child);
            }
        };
        if shape.order.is_empty() {
            (0..shape.fields.len()).for_each(field);
        } else {
            for (at, rows) in &shape.order {
                if Bits::get(rows, row) {
                    field(*at);
                }
            }
        }
    }

    fn exists(shape: &Shaped<'a>, row: usize) -> bool {
        shape.leaf.as_ref().is_some_and(|(_, p)| Bits::get(p, row))
            || shape.obj.as_ref().is_some_and(|o| Bits::get(o, row))
    }

    fn restated(a: &Shaped<'a>, b: &Shaped<'a>, rows: &[u64]) -> Option<Vec<u64>> {
        let ((x, p), (y, q)) = (a.leaf.as_ref()?, b.leaf.as_ref()?);
        let mut both = rows.to_vec();
        Bits::and(&mut both, p);
        Bits::and(&mut both, q);
        super::Run::restatements(x, y, &both)
    }

    pub(super) fn merged(
        a: &Shaped<'a>,
        b: &Shaped<'a>,
        restated: &Restated,
        rr: bool,
        rb: bool,
        ra: bool,
        level: Level,
        read_only: bool,
        row: usize,
    ) -> Option<Variable> {
        if ra {
            return Self::exists(a, row).then(|| Self::object(a, row));
        }
        if rb {
            return Self::exists(b, row).then(|| Self::object(b, row));
        }
        if !rr {
            return None;
        }
        if !Self::exists(b, row) {
            return Self::exists(a, row).then(|| Self::object(a, row));
        }
        let patch = Self::object(b, row);
        match (&patch, Self::exists(a, row)) {
            (Variable::Null, _) => None,
            (Variable::Object(_), true) => {
                let doc = Self::object(a, row);
                Some(match doc {
                    Variable::Object(_) => level.apply(&doc, &patch, read_only),
                    _ => patch,
                })
            }
            (Variable::Number(_), true) => Some(match (&a.leaf, restated.holds(a, b, row)) {
                (Some((leaf, _)), true) => leaf.get(row),
                _ => patch,
            }),
            (Variable::Array(_), true) => Some(
                a.leaf
                    .as_ref()
                    .filter(|(leaf, present)| {
                        Bits::get(present, row)
                            && !b.leaf.as_ref().is_some_and(|(other, _)| leaf.same(other))
                    })
                    .and_then(|(leaf, _)| leaf.kept(row, &patch))
                    .unwrap_or(patch),
            ),
            _ => Some(patch),
        }
    }

    fn held(&mut self, seg: &SegPlan, m: M, row: usize) -> bool {
        let at = self.region(seg, m);
        Bits::get(self.bits(at), row)
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub(super) fn built(&mut self, seg: &SegPlan, node: &Node, row: usize) -> Option<Variable> {
        if let Some(r) = node.leaf {
            if self.held(seg, r.present, row) {
                return Some(self.leaf(r.slot).get(row));
            }
        }
        if !self.held(seg, node.obj?, row) {
            return None;
        }
        if node.order.is_some() {
            return Some(Self::object(&self.shape(seg, node), row));
        }
        let mut map = VariableMap::with_capacity(node.fields.len());
        for (key, child) in &node.fields {
            if let Some(value) = self.built(seg, child, row) {
                map.insert(Symbol::from(key.as_ref()), value);
            }
        }
        Some(Variable::from_object(map))
    }

    pub(super) fn equality(a: &Shaped<'a>, b: &Shaped<'a>, rows: usize) -> Equality {
        let valued = |shape: &Shaped<'a>| shape.leaf.as_ref().map(|(leaf, _)| leaf.valued(rows));
        let mut pairs = Vec::new();
        let mut only = (Vec::new(), Vec::new());
        if a.fields.len() == b.fields.len()
            && a.fields.iter().zip(&b.fields).all(|(x, y)| x.0 == y.0)
        {
            pairs = a
                .fields
                .iter()
                .zip(&b.fields)
                .enumerate()
                .map(|(i, (x, y))| (i, i, Self::equality(&x.1, &y.1, rows)))
                .collect();
            return Equality {
                valued: (valued(a), valued(b)),
                pairs,
                only,
            };
        }
        for (at, (key, x)) in a.fields.iter().enumerate() {
            match b.fields.iter().position(|(other, _)| other == key) {
                Some(to) => pairs.push((at, to, Self::equality(x, &b.fields[to].1, rows))),
                None => only.0.push(at),
            }
        }
        for (at, (key, _)) in b.fields.iter().enumerate() {
            if !a.fields.iter().any(|(other, _)| other == key) {
                only.1.push(at);
            }
        }
        Equality {
            valued: (valued(a), valued(b)),
            pairs,
            only,
        }
    }

    fn slot<'s>(
        shape: &'s Shaped<'a>,
        valued: Option<&Vec<u64>>,
        row: usize,
    ) -> Option<(&'s Leaf<'a>, bool)> {
        shape
            .leaf
            .as_ref()
            .filter(|(_, present)| Bits::get(present, row))
            .map(|(leaf, _)| (leaf, valued.is_some_and(|bits| Bits::get(bits, row))))
    }

    pub(super) fn equal(a: &Shaped<'a>, b: &Shaped<'a>, eq: &Equality, row: usize) -> bool {
        let obj = |shape: &Shaped<'a>| shape.obj.as_ref().is_some_and(|obj| Bits::get(obj, row));
        match (
            Self::slot(a, eq.valued.0.as_ref(), row),
            Self::slot(b, eq.valued.1.as_ref(), row),
        ) {
            (Some((_, false)), Some((_, false))) => true,
            (Some((_, false)), Some(_)) | (Some(_), Some((_, false))) => false,
            (Some((x, true)), Some((y, true))) => x.get(row) == y.get(row),
            (Some((_, false)), None) | (None, Some((_, false))) => false,
            (Some((x, true)), None) => obj(b) && x.get(row) == Self::object(b, row),
            (None, Some((y, true))) => obj(a) && Self::object(a, row) == y.get(row),
            (None, None) => match (obj(a), obj(b)) {
                (false, false) => true,
                (true, true) => {
                    eq.only
                        .0
                        .iter()
                        .all(|&at| !Self::exists(&a.fields[at].1, row))
                        && eq
                            .only
                            .1
                            .iter()
                            .all(|&at| !Self::exists(&b.fields[at].1, row))
                        && eq.pairs.iter().all(|(x, y, eq)| {
                            let (x, y) = (&a.fields[*x].1, &b.fields[*y].1);
                            match (Self::exists(x, row), Self::exists(y, row)) {
                                (false, false) => true,
                                (true, true) => Self::equal(x, y, eq, row),
                                _ => false,
                            }
                        })
                }
                _ => false,
            },
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub(super) fn object(shape: &Shaped<'a>, row: usize) -> Variable {
        if let Some((leaf, present)) = &shape.leaf {
            if Bits::get(present, row) {
                return leaf.shared(row);
            }
        }
        if !shape.obj.as_ref().is_some_and(|obj| Bits::get(obj, row)) {
            return Variable::Null;
        }
        let mut map = VariableMap::with_capacity(shape.fields.len());
        Self::for_fields(shape, row, |_, key, child| {
            map.insert(key.clone(), Self::object(child, row));
        });
        Variable::from_object(map)
    }

    pub(super) fn spread(&self, local: &Rc<[u64]>, positions: Option<&Rc<[usize]>>) -> Rc<[u64]> {
        match positions {
            None => local.clone(),
            Some(positions) => {
                let mut bits = vec![0u64; self.rows.div_ceil(64)];
                for (w, &word) in local.iter().enumerate() {
                    Bits::each(word, w * 64, |i| {
                        if let Some(&row) = positions.get(i) {
                            Bits::set(&mut bits, row, true);
                        }
                    });
                }
                bits.into()
            }
        }
    }

    pub(super) fn place(&self, leaf: Leaf<'a>, positions: Option<&Rc<[usize]>>) -> Leaf<'a> {
        match positions {
            None => leaf,
            Some(positions) => Leaf::scattered(leaf, positions.clone(), self.rows),
        }
    }
}

pub(super) struct Columned<'a> {
    pub paths: Vec<Arc<str>>,
    pub leaves: Vec<Leaf<'a>>,
    pub present: Vec<Vec<u64>>,
    pub wanted: Vec<u64>,
}

impl<'a> Columned<'a> {
    pub fn full(&self) -> bool {
        self.present.iter().all(|present| *present == self.wanted)
    }

    pub fn at(&self, path: &str) -> Option<usize> {
        self.paths.iter().position(|own| own.as_ref() == path)
    }

    pub fn leaf(&self, index: usize) -> (Leaf<'a>, Option<Rc<[u64]>>) {
        let present = &self.present[index];
        (
            self.leaves[index].clone(),
            (*present != self.wanted).then(|| Rc::from(present.clone())),
        )
    }

    pub fn layer(
        &self,
        rows: &Rc<[usize]>,
        total: usize,
    ) -> crate::compiled::graph::data::Layer<'a> {
        use crate::compiled::leaf::Mask;
        let whole = rows.len() == total;
        let columns = self
            .leaves
            .iter()
            .map(|leaf| match whole {
                true => leaf.clone(),
                false => leaf.pick(rows),
            })
            .collect();
        let present = (!self.full()).then(|| {
            self.present
                .iter()
                .map(|present| match whole {
                    true => Mask::Bits(Rc::from(present.clone())),
                    false => Mask::Picked(Rc::from(present.clone()), rows.clone()),
                })
                .collect()
        });
        crate::compiled::graph::data::Layer::new(self.paths.clone().into(), columns, present)
    }
}

impl<'a> Store<'a> {
    pub(super) fn columned(
        shape: &Shaped<'a>,
        rows: &[usize],
        total: usize,
        absent: impl Fn(usize) -> bool,
    ) -> Option<Columned<'a>> {
        let words = total.div_ceil(64);
        let wanted = match rows.len() == total {
            true => Bits::ones(total),
            false => {
                let mut bits = vec![0u64; words];
                rows.iter().for_each(|&row| Bits::set(&mut bits, row, true));
                bits
            }
        };
        let word = |bits: &Rc<[u64]>, at: usize| bits.get(at).copied().unwrap_or(0);
        if let Some((_, present)) = &shape.leaf {
            if (0..words).any(|at| word(present, at) & wanted[at] != 0) {
                return None;
            }
        }
        let active: Vec<u64> = match &shape.obj {
            Some(obj) => (0..words).map(|at| wanted[at] & word(obj, at)).collect(),
            None => vec![0; words],
        };
        if active != wanted
            && !rows
                .iter()
                .enumerate()
                .all(|(position, &row)| Bits::get(&active, row) || absent(position))
        {
            return None;
        }
        let mut out = Columned {
            paths: Vec::new(),
            leaves: Vec::new(),
            present: Vec::new(),
            wanted,
        };
        Self::flatten(shape, &mut String::new(), &active, true, &mut out)?;
        Some(out)
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn flatten(
        shape: &Shaped<'a>,
        path: &mut String,
        active: &[u64],
        root: bool,
        out: &mut Columned<'a>,
    ) -> Option<()> {
        let words = active.len();
        let word = |bits: &Rc<[u64]>, at: usize| bits.get(at).copied().unwrap_or(0);
        let mut exists = vec![0u64; words];
        for (key, child) in &shape.fields {
            if key.contains('.') {
                return None;
            }
            let mark = path.len();
            if !root {
                path.push('.');
            }
            path.push_str(key.as_ref());
            let leaf: Vec<u64> = (0..words)
                .map(|at| match &child.leaf {
                    Some((_, present)) => word(present, at) & active[at],
                    None => 0,
                })
                .collect();
            let object: Vec<u64> = (0..words)
                .map(|at| match &child.obj {
                    Some(obj) => word(obj, at) & active[at] & !leaf[at],
                    None => 0,
                })
                .collect();
            if let Some((column, _)) = &child.leaf {
                if !Bits::none(&leaf) {
                    out.paths.push(Arc::from(path.as_str()));
                    out.leaves.push(column.clone());
                    out.present.push(leaf.clone());
                }
            }
            if !Bits::none(&leaf) && !child.fields.is_empty() {
                return None;
            }
            match child.fields.is_empty() {
                true if !Bits::none(&object) => return None,
                true => {}
                false => Self::flatten(child, path, &object, false, out)?,
            }
            path.truncate(mark);
            Bits::or(&mut exists, &leaf);
            Bits::or(&mut exists, &object);
        }
        if !root && (0..words).any(|at| active[at] & !exists[at] != 0) {
            return None;
        }
        Some(())
    }
}
