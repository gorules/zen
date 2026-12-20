use crate::lane::date::Date;
use crate::lane::program::{Const, Kind, Layout};
use crate::lane::scaled::Scaled;
use crate::lane::Bits;
use crate::variable::{Variable, VariableMap};
use crate::vm::VMError;
use chrono::DateTime;
use chrono_tz::Tz;
use rust_decimal::Decimal;
use std::sync::Arc;
use zen_types::symbol::Symbol;

#[derive(Debug)]
pub enum Cell<'a> {
    Number(Decimal),
    Bool(bool),
    Str(&'a str),
    Date(Option<DateTime<Tz>>),
    Value(&'a Variable),
    Struct(&'a [(Arc<str>, Output)], usize),
    List(&'a Output, usize, usize),
    Error(&'a VMError),
}

#[derive(Debug, Clone)]
pub(crate) enum Item {
    Num(i64, u8),
    Text(u32, u32),
    Bool(bool),
    Value(Variable),
    Row(u32),
}

impl Item {
    pub(crate) fn variable(&self, arena: &str) -> Variable {
        match self {
            Item::Num(m, s) => Variable::Number(Scaled::decimal(*m, *s)),
            Item::Text(a, b) => Variable::String(Symbol::from(
                arena.get(*a as usize..*b as usize).unwrap_or_default(),
            )),
            Item::Bool(b) => Variable::Bool(*b),
            Item::Value(v) => v.clone(),
            Item::Row(_) => Variable::Null,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Items {
    tags: Vec<u8>,
    payload: Vec<i64>,
    scales: Vec<u8>,
    values: Vec<Variable>,
}

impl Items {
    const NUM: u8 = 0;
    const TEXT: u8 = 1;
    const BOOL: u8 = 2;
    const VALUE: u8 = 3;
    const ROW: u8 = 4;

    pub(crate) fn len(&self) -> usize {
        self.tags.len()
    }

    pub(crate) fn clear(&mut self) {
        self.tags.clear();
        self.payload.clear();
        self.scales.clear();
        self.values.clear();
    }

    pub(crate) fn truncate(&mut self, len: usize) {
        let dropped = self.tags.get(len..).unwrap_or_default();
        let values = dropped.iter().filter(|t| **t == Self::VALUE).count();
        self.values.truncate(self.values.len() - values);
        self.tags.truncate(len);
        self.payload.truncate(len);
        self.scales.truncate(len);
    }

    pub(crate) fn push(&mut self, item: Item) {
        let (tag, payload, scale) = match item {
            Item::Num(m, s) => (Self::NUM, m, s),
            Item::Text(a, b) => (Self::TEXT, ((a as i64) << 32) | b as i64, 0),
            Item::Bool(b) => (Self::BOOL, b as i64, 0),
            Item::Value(v) => {
                self.values.push(v);
                (Self::VALUE, self.values.len() as i64 - 1, 0)
            }
            Item::Row(index) => (Self::ROW, index as i64, 0),
        };
        self.tags.push(tag);
        self.payload.push(payload);
        self.scales.push(scale);
    }

    pub(crate) fn extend_nums(&mut self, mant: &[i64], scales: &[u8]) {
        self.tags.resize(self.tags.len() + mant.len(), Self::NUM);
        self.payload.extend_from_slice(mant);
        self.scales.extend_from_slice(scales);
    }

    // Only raw column spans need the guard. Registers already contain
    // normalized pairs and can still append a block with extend_nums.
    pub(crate) fn extend_scaled_column(&mut self, mant: &[i64], scales: &[u8]) {
        debug_assert_eq!(mant.len(), scales.len());
        if Scaled::valid_scales(scales) {
            return self.extend_nums(mant, scales);
        }
        self.payload.reserve(mant.len());
        self.scales.reserve(scales.len());
        for (&m, &s) in mant.iter().zip(scales) {
            let (m, s) = Scaled::normalize(m, s);
            self.payload.push(m);
            self.scales.push(s);
        }
        self.tags.resize(self.payload.len(), Self::NUM);
    }

    pub(crate) fn get(&self, index: usize) -> Item {
        let (Some(tag), Some(payload), Some(scale)) = (
            self.tags.get(index),
            self.payload.get(index),
            self.scales.get(index),
        ) else {
            return Item::Value(Variable::Null);
        };
        match *tag {
            Self::NUM => Item::Num(*payload, *scale),
            Self::TEXT => Item::Text((*payload >> 32) as u32, *payload as u32),
            Self::BOOL => Item::Bool(*payload != 0),
            Self::ROW => Item::Row(*payload as u32),
            _ => Item::Value(
                self.values
                    .get(*payload as usize)
                    .cloned()
                    .unwrap_or(Variable::Null),
            ),
        }
    }

    pub(crate) fn value(&self, index: usize) -> Option<&Variable> {
        match self.tags.get(index) {
            Some(&Self::VALUE) => self.values.get(*self.payload.get(index)? as usize),
            _ => None,
        }
    }

    pub(crate) fn row(&self, index: usize) -> Option<u32> {
        match self.tags.get(index) {
            Some(&Self::ROW) => self.payload.get(index).map(|p| *p as u32),
            _ => None,
        }
    }

    pub(crate) fn number(&self, index: usize) -> Option<(i64, u8)> {
        match self.tags.get(index) {
            Some(&Self::NUM) => Some((*self.payload.get(index)?, *self.scales.get(index)?)),
            _ => None,
        }
    }

    pub(crate) fn decimal(&self, index: usize) -> Option<Decimal> {
        match self.get(index) {
            Item::Num(m, s) => Some(Scaled::decimal(m, s)),
            Item::Value(Variable::Number(n)) => Some(n),
            _ => None,
        }
    }

    pub(crate) fn extend_parts(&mut self, parts: impl Iterator<Item = Option<(i64, u8)>>) -> bool {
        let start = self.payload.len();
        for part in parts {
            let Some((m, s)) = part else {
                self.payload.truncate(start);
                self.scales.truncate(start);
                return false;
            };
            self.payload.push(m);
            self.scales.push(s);
        }
        self.tags.resize(self.payload.len(), Self::NUM);
        true
    }

    pub(crate) fn rows(&self, a: usize, b: usize) -> Option<&[i64]> {
        let tags = self.tags.get(a..b)?;
        tags.iter()
            .all(|t| *t == Self::ROW)
            .then(|| self.payload.get(a..b))
            .flatten()
    }

    pub(crate) fn has_rows(&self, a: usize, b: usize) -> bool {
        self.tags
            .get(a..b)
            .is_some_and(|tags| tags.contains(&Self::ROW))
    }

    pub(crate) fn numbers(&self, a: usize, b: usize) -> Option<(&[i64], &[u8])> {
        let tags = self.tags.get(a..b)?;
        tags.iter()
            .all(|t| *t == Self::NUM)
            .then(|| self.payload.get(a..b).zip(self.scales.get(a..b)))
            .flatten()
    }

    pub(crate) fn variable(&self, index: usize, arena: &str) -> Variable {
        self.get(index).variable(arena)
    }
}

#[derive(Debug, Default)]
pub enum Shape {
    #[default]
    Scalar,
    Struct(Vec<(Arc<str>, Output)>),
    List(Box<Output>),
}

#[derive(Debug)]
pub struct Output {
    rows: usize,
    kind: Kind,
    pending: bool,
    pub(crate) shape: Shape,
    pub(crate) mant: Vec<i64>,
    pub(crate) scale: Vec<u8>,
    pub(crate) dates: Vec<Option<DateTime<Tz>>>,
    pub(crate) bits: Vec<u64>,
    pub(crate) boxed: Vec<u64>,
    pub(crate) failed: Vec<u64>,
    pub(crate) values: Vec<Variable>,
    pub(crate) offsets: Vec<u32>,
    pub(crate) data: Vec<u8>,
    pub(crate) extra: Vec<(u32, Variable)>,
    pub(crate) errors: Vec<(u32, Failure)>,
    prefer: bool,
    coding: bool,
    coded: Coded,
}

#[derive(Debug, Default)]
struct Coded {
    keys: Vec<i32>,
    offsets: Vec<i32>,
    data: String,
}

impl Coded {
    const CAP: usize = 64;

    fn clear(&mut self) {
        self.keys.clear();
        self.offsets.clear();
        self.offsets.push(0);
        self.data.clear();
    }

    fn entry(&self, code: usize) -> Option<&str> {
        let (a, b) = (
            *self.offsets.get(code)? as usize,
            *self.offsets.get(code + 1)? as usize,
        );
        self.data.get(a..b)
    }

    fn intern(&mut self, text: &str) -> Option<i32> {
        let count = self.offsets.len() - 1;
        if let Some(code) = (0..count).find(|&code| self.entry(code) == Some(text)) {
            return Some(code as i32);
        }
        if count >= Self::CAP {
            return None;
        }
        self.data.push_str(text);
        self.offsets.push(self.data.len() as i32);
        Some(count as i32)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Failure {
    fault: crate::lane::exec::Fault,
    error: std::cell::OnceCell<VMError>,
}

impl Failure {
    pub(crate) fn new(fault: crate::lane::exec::Fault) -> Self {
        Self {
            fault,
            error: std::cell::OnceCell::new(),
        }
    }

    fn error(&self) -> &VMError {
        self.error.get_or_init(|| self.fault.clone().vm())
    }
}

impl Default for Output {
    fn default() -> Self {
        Self {
            rows: 0,
            kind: Kind::Dyn,
            pending: false,
            shape: Shape::Scalar,
            mant: Vec::new(),
            scale: Vec::new(),
            dates: Vec::new(),
            bits: Vec::new(),
            boxed: Vec::new(),
            failed: Vec::new(),
            values: Vec::new(),
            offsets: Vec::new(),
            data: Vec::new(),
            extra: Vec::new(),
            errors: Vec::new(),
            prefer: false,
            coding: false,
            coded: Coded::default(),
        }
    }
}

impl Output {
    pub fn detach(&mut self) {
        // Projected lists and records store their objects in child outputs.
        match &mut self.shape {
            Shape::Scalar => {}
            Shape::List(child) => child.detach(),
            Shape::Struct(fields) => fields.iter_mut().for_each(|(_, field)| field.detach()),
        }
        let container =
            |value: &Variable| matches!(value, Variable::Object(_) | Variable::Array(_));
        for value in self.values.iter_mut().filter(|value| container(value)) {
            *value = value.deep_clone();
        }
        for (_, value) in self.extra.iter_mut().filter(|(_, value)| container(value)) {
            *value = value.deep_clone();
        }
    }

    pub fn new() -> Self {
        Self::default()
    }

    fn clear_data(&mut self) {
        self.mant.clear();
        self.scale.clear();
        self.dates.clear();
        self.values.clear();
        self.offsets.clear();
        self.data.clear();
        self.extra.clear();
        self.errors.clear();
        self.bits.clear();
        self.boxed.clear();
        self.failed.clear();
    }

    /// Release a result after extraction. Retain reusable buffers and
    /// child allocations without keeping result handles or faults alive.
    #[inline]
    pub fn recycle(&mut self) {
        self.rows = 0;
        self.pending = false;
        self.coding = false;
        self.clear_data();
        if matches!(self.shape, Shape::Scalar) {
            self.kind = Kind::Dyn;
        } else {
            self.recycle_children();
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn recycle_children(&mut self) {
        match &mut self.shape {
            Shape::List(child) => {
                self.offsets.push(0);
                child.recycle();
            }
            Shape::Struct(fields) => {
                for (_, field) in fields {
                    field.recycle();
                }
            }
            Shape::Scalar => unreachable!(),
        }
    }

    pub(crate) fn reset(&mut self, kind: Kind, rows: usize) {
        let words = rows.div_ceil(64);
        // Empty dynamic scalars (new or recycled) have no buffers to
        // clear. Empty text and list outputs can still have an offset.
        if self.rows != 0 || self.kind != Kind::Dyn || self.pending {
            self.clear_data();
        }
        self.rows = rows;
        self.kind = kind;
        self.pending = false;
        let child = match std::mem::take(&mut self.shape) {
            Shape::List(child) => Some(child),
            _ => None,
        };
        self.coding = self.prefer && kind == Kind::Str;
        if self.coding {
            self.coded.clear();
        }
        match kind {
            Kind::Num => {
                self.mant.resize(rows, 0);
                self.scale.resize(rows, 0);
            }
            Kind::Dyn => self.values.resize(rows, Variable::Null),
            Kind::Str => {
                self.offsets.reserve(rows + 1);
                self.data.reserve(rows * 4);
                self.offsets.push(0)
            }
            Kind::Date => self.dates.resize(rows, None),
            Kind::Bool => {}
            Kind::List => {
                self.offsets.push(0);
                let mut child = child.unwrap_or_default();
                child.open();
                self.shape = Shape::List(child);
            }
        }
        for bits in [&mut self.bits, &mut self.boxed, &mut self.failed] {
            bits.resize(words, 0);
        }
    }

    /// Fill a freshly reset column without staging literals in each VM block.
    /// Wide decimals and composite values still use the regular export path.
    pub(super) fn fill_constant(&mut self, value: &Const) -> bool {
        match (self.kind, value) {
            (Kind::Num, Const::Number(n)) => {
                let Some((mantissa, scale)) = Scaled::parts(n) else {
                    return false;
                };
                self.mant.fill(mantissa);
                self.scale.fill(scale);
            }
            (Kind::Bool, Const::Bool(true)) => {
                self.bits.fill(u64::MAX);
                let tail = self.rows % 64;
                if tail != 0 {
                    self.bits[self.rows / 64] = (1 << tail) - 1;
                }
            }
            (Kind::Bool, Const::Bool(false)) | (Kind::Dyn, Const::Null) => {}
            (Kind::Str, Const::String(text)) if !self.coding => {
                self.repeat_text(text.as_bytes(), self.rows);
            }
            _ => return false,
        }
        true
    }

    /// Export a linked table scalar using the same physical representation
    /// as Frame::scalar, including wide or signed-zero decimals and dates.
    #[doc(hidden)]
    pub fn reset_cell_constant(&mut self, value: &Const, rows: usize) -> bool {
        self.reset(value.kind().unwrap_or(Kind::Dyn), rows);
        if self.fill_constant(value) {
            return true;
        }
        match value {
            Const::Number(n) => {
                for row in 0..rows {
                    self.box_at(row, Variable::Number(*n));
                }
            }
            Const::Date(date) => self.dates.fill(*date),
            _ => return false,
        }
        true
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub(crate) fn reset_layout(&mut self, layout: &Layout, kinds: &[Kind], rows: usize) {
        match layout {
            Layout::Value(reg) => self.reset(kinds[*reg as usize], rows),
            Layout::Struct(fields) => {
                let mut outputs = match std::mem::take(&mut self.shape) {
                    Shape::Struct(outputs) if outputs.len() == fields.len() => outputs,
                    _ => fields
                        .iter()
                        .map(|(k, _)| (k.clone(), Output::new()))
                        .collect(),
                };
                self.reset(Kind::Bool, rows);
                for ((key, output), (name, field)) in outputs.iter_mut().zip(fields.iter()) {
                    key.clone_from(name);
                    output.reset_layout(field, kinds, rows);
                }
                self.shape = Shape::Struct(outputs);
            }
            Layout::List(items) => {
                let mut child = match std::mem::take(&mut self.shape) {
                    Shape::List(child) => child,
                    _ => Box::default(),
                };
                self.reset(Kind::Bool, rows);
                let width = items.len();
                match Self::uniform(items, kinds) {
                    Some(kind) => child.reset(kind, rows * width),
                    None => child.reset(Kind::Dyn, rows * width),
                }
                self.offsets.extend((0..=rows).map(|r| (r * width) as u32));
                self.shape = Shape::List(child);
            }
        }
    }

    fn open(&mut self) {
        self.reset(Kind::Dyn, 0);
        self.pending = true;
    }

    fn grow(&mut self) -> usize {
        let row = self.rows;
        self.rows += 1;
        if row.is_multiple_of(64) {
            for bits in [&mut self.bits, &mut self.boxed, &mut self.failed] {
                bits.push(0);
            }
        }
        row
    }

    pub(crate) fn extend_nums(&mut self, mant: &[i64], scales: &[u8]) {
        if self.pending {
            self.pending = false;
            self.kind = Kind::Num;
        }
        if self.kind != Kind::Num {
            for (m, s) in mant.iter().zip(scales) {
                self.push_item(&Item::Num(*m, *s), "");
            }
            return;
        }
        self.rows += mant.len();
        let words = self.rows.div_ceil(64);
        for bits in [&mut self.bits, &mut self.boxed, &mut self.failed] {
            bits.resize(words, 0);
        }
        self.mant.extend_from_slice(mant);
        self.scale.extend_from_slice(scales);
    }

    pub(crate) fn push_item(&mut self, item: &Item, arena: &str) {
        if self.pending {
            self.pending = false;
            self.kind = match item {
                Item::Num(..) => Kind::Num,
                Item::Text(..) => {
                    self.offsets.push(0);
                    Kind::Str
                }
                Item::Bool(_) => Kind::Bool,
                Item::Value(_) | Item::Row(_) => Kind::Dyn,
            };
        }
        let row = self.grow();
        match (self.kind, item) {
            (Kind::Num, Item::Num(m, s)) => {
                self.mant.push(*m);
                self.scale.push(*s);
            }
            (Kind::Str, Item::Text(a, b)) => {
                self.push_text(arena.get(*a as usize..*b as usize).unwrap_or_default())
            }
            (Kind::Bool, Item::Bool(b)) => self.set_bit(row, *b),
            (Kind::Dyn, item) => self.values.push(item.variable(arena)),
            (kind, item) => {
                match kind {
                    Kind::Num => {
                        self.mant.push(0);
                        self.scale.push(0);
                    }
                    Kind::Date => self.dates.push(None),
                    _ => {}
                }
                self.box_at(row, item.variable(arena));
            }
        }
    }

    pub(crate) fn extend_lists(
        &mut self,
        mant: &[i64],
        scales: &[u8],
        ends: impl Iterator<Item = u32>,
    ) -> bool {
        let Shape::List(child) = &mut self.shape else {
            return false;
        };
        let base = child.rows as u32;
        child.extend_nums(mant, scales);
        self.offsets.extend(ends.map(|end| base + end));
        true
    }

    pub(crate) fn close(&mut self) {
        if let Shape::List(child) = &self.shape {
            self.offsets.push(child.rows as u32);
        }
    }

    pub(crate) fn uniform(items: &[Layout], kinds: &[Kind]) -> Option<Kind> {
        let mut kinds = items.iter().map(|item| match item {
            Layout::Value(reg) => Some(kinds[*reg as usize]),
            _ => None,
        });
        let first = kinds.next().flatten()?;
        kinds.all(|k| k == Some(first)).then_some(first)
    }

    pub fn len(&self) -> usize {
        self.rows
    }

    pub fn is_empty(&self) -> bool {
        self.rows == 0
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    pub fn shape(&self) -> &Shape {
        &self.shape
    }

    pub fn fields(&self) -> &[(Arc<str>, Output)] {
        match &self.shape {
            Shape::Struct(fields) => fields,
            _ => &[],
        }
    }

    pub fn child(&self) -> Option<&Output> {
        match &self.shape {
            Shape::List(child) => Some(child),
            _ => None,
        }
    }

    pub fn mantissas(&self) -> &[i64] {
        &self.mant
    }

    pub fn scales(&self) -> &[u8] {
        &self.scale
    }

    pub fn dates(&self) -> &[Option<DateTime<Tz>>] {
        &self.dates
    }

    pub fn bools(&self) -> &[u64] {
        &self.bits
    }

    pub fn offsets(&self) -> &[u32] {
        &self.offsets
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }

    pub fn prefer_codes(&mut self) {
        self.prefer = true;
    }

    pub fn prefer_text(&mut self) {
        self.prefer = false;
    }

    pub fn codes(&self) -> Option<(&[i32], &[i32], &str)> {
        (self.coding && self.kind == Kind::Str).then_some((
            self.coded.keys.as_slice(),
            self.coded.offsets.as_slice(),
            self.coded.data.as_str(),
        ))
    }

    pub(crate) fn coding(&self) -> bool {
        self.coding
    }

    pub(crate) fn push_code(&mut self, code: i32) {
        self.coded.keys.push(code);
    }

    pub(crate) fn last_code(&self) -> Option<i32> {
        self.coded.keys.last().copied().filter(|_| self.coding)
    }

    fn spill(&mut self) {
        self.coding = false;
        let keys = std::mem::take(&mut self.coded.keys);
        for key in &keys {
            let text = usize::try_from(*key)
                .ok()
                .and_then(|code| self.coded.entry(code))
                .unwrap_or_default();
            self.data.extend_from_slice(text.as_bytes());
            self.offsets.push(self.data.len() as u32);
        }
        self.coded.keys = keys;
    }

    pub(crate) fn push_empty(&mut self) {
        match self.coding {
            true => self.coded.keys.push(-1),
            false => self.offsets.push(self.data.len() as u32),
        }
    }

    pub fn text(&self, row: usize) -> Option<&str> {
        if self.coding {
            return match *self.coded.keys.get(row)? {
                code if code < 0 => Some(""),
                code => self.coded.entry(code as usize),
            };
        }
        let (a, b) = (
            *self.offsets.get(row)? as usize,
            *self.offsets.get(row + 1)? as usize,
        );
        std::str::from_utf8(self.data.get(a..b)?).ok()
    }

    pub fn boxed(&self) -> &[u64] {
        &self.boxed
    }

    pub fn failed(&self) -> &[u64] {
        &self.failed
    }

    pub fn boxed_values(&self) -> &[(u32, Variable)] {
        &self.extra
    }

    pub fn take_numbers(&mut self) -> (Vec<i64>, Vec<u8>) {
        (
            std::mem::take(&mut self.mant),
            std::mem::take(&mut self.scale),
        )
    }

    pub fn take_values(&mut self) -> Vec<Variable> {
        std::mem::take(&mut self.values)
    }

    pub fn take_bits(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.bits)
    }

    pub fn take_dates(&mut self) -> Vec<Option<DateTime<Tz>>> {
        std::mem::take(&mut self.dates)
    }

    pub fn take_text(&mut self) -> (Vec<u32>, Vec<u8>) {
        if self.coding {
            self.spill();
        }
        (
            std::mem::take(&mut self.offsets),
            std::mem::take(&mut self.data),
        )
    }

    pub(crate) fn fail_at(&mut self, at: usize) {
        if let Some(w) = self.failed.get_mut(at / 64) {
            *w |= 1 << (at % 64);
        }
        match (&self.shape, self.kind) {
            (Shape::Scalar, Kind::Str) => self.push_empty(),
            (Shape::List(_), Kind::List) => self.close(),
            _ => {}
        }
    }

    pub(crate) fn box_at(&mut self, at: usize, value: Variable) {
        if let Some(w) = self.boxed.get_mut(at / 64) {
            *w |= 1 << (at % 64);
        }
        match self.kind {
            Kind::Str => self.push_empty(),
            Kind::List => self.close(),
            _ => {}
        }
        self.extra.push((at as u32, value));
    }

    pub(crate) fn set_bit(&mut self, at: usize, on: bool) {
        Bits::set(&mut self.bits, at, on);
    }

    pub(crate) fn repeat_text(&mut self, text: &[u8], n: usize) {
        debug_assert!(!self.coding);
        if n == 0 {
            return;
        }
        self.data.reserve(text.len() * n);
        let origin = self.data.len();
        self.data.extend_from_slice(text);
        while self.data.len() - origin < text.len() * n {
            let have = self.data.len() - origin;
            let take = have.min(text.len() * n - have);
            self.data.extend_from_within(origin..origin + take);
        }
        self.offsets
            .extend((1..=n).map(|i| (origin + i * text.len()) as u32));
    }

    pub(crate) fn push_text(&mut self, text: &str) {
        if self.coding {
            match self.coded.intern(text) {
                Some(code) => return self.coded.keys.push(code),
                None => self.spill(),
            }
        }
        self.data.extend_from_slice(text.as_bytes());
        self.offsets.push(self.data.len() as u32);
    }

    fn find<T>(entries: &[(u32, T)], row: usize) -> Option<&T> {
        entries
            .binary_search_by_key(&(row as u32), |(r, _)| *r)
            .ok()
            .map(|i| &entries[i].1)
    }

    pub fn get(&self, row: usize) -> Option<Cell<'_>> {
        if row >= self.rows {
            return None;
        }
        if Bits::get(&self.failed, row) {
            return Self::find(&self.errors, row).map(|failure| Cell::Error(failure.error()));
        }
        if self.kind != Kind::Dyn && Bits::get(&self.boxed, row) {
            return Self::find(&self.extra, row).map(Cell::Value);
        }
        match &self.shape {
            Shape::Struct(fields) => return Some(Cell::Struct(fields, row)),
            Shape::List(child) => {
                let (a, b) = (
                    *self.offsets.get(row)? as usize,
                    *self.offsets.get(row + 1)? as usize,
                );
                return Some(Cell::List(child, a, b));
            }
            Shape::Scalar => {}
        }
        if self.kind == Kind::Dyn {
            return self.values.get(row).map(Cell::Value);
        }
        if Bits::get(&self.boxed, row) {
            return Self::find(&self.extra, row).map(Cell::Value);
        }
        Some(match self.kind {
            Kind::Num => Cell::Number(Scaled::decimal(self.mant[row], self.scale[row])),
            Kind::Str => Cell::Str(self.text(row)?),
            Kind::Date => Cell::Date(*self.dates.get(row)?),
            _ => Cell::Bool(Bits::get(&self.bits, row)),
        })
    }

    pub fn variable(&self, row: usize) -> Option<Result<Variable, VMError>> {
        Some(match self.get(row)? {
            Cell::Number(n) => Ok(Variable::Number(n)),
            Cell::Bool(b) => Ok(Variable::Bool(b)),
            Cell::Str(s) => Ok(Variable::String(s.into())),
            Cell::Date(d) => Ok(Date(d).variable()),
            Cell::Value(v) => Ok(v.clone()),
            Cell::Struct(fields, row) => {
                let mut map = VariableMap::with_capacity(fields.len());
                for (key, field) in fields.iter().rev() {
                    map.insert(Symbol::from(key.as_ref()), field.variable(row)?.ok()?);
                }
                Ok(Variable::from_object(map))
            }
            Cell::List(child, a, b) => Ok(Variable::from_array(
                (a..b)
                    .map(|i| child.variable(i)?.ok())
                    .collect::<Option<Vec<_>>>()?,
            )),
            Cell::Error(e) => Err(e.clone()),
        })
    }
}

#[cfg(test)]
mod recycle_tests {
    use super::*;
    use std::rc::Rc;

    #[test]
    fn recycled_struct_lists_release_every_handle_and_reuse_child_storage() {
        let mut output = Output::new();
        let layout = |key: &str| {
            Layout::Struct(Box::new([
                (Arc::from(key), Layout::List(Box::new([Layout::Value(0)]))),
                (Arc::from("amount"), Layout::Value(1)),
            ]))
        };
        let kinds = [Kind::Dyn, Kind::Num];
        output.reset_layout(&layout("items"), &kinds, 2);
        let value = Variable::empty_object();
        let handle = value.as_object().unwrap();
        let Shape::Struct(fields) = &mut output.shape else {
            panic!()
        };
        let Shape::List(items) = &mut fields[0].1.shape else {
            panic!()
        };
        items.values[0] = value.clone();
        let storage = items.values.as_ptr();
        fields[1].1.box_at(0, value);
        fields[1].1.fail_at(1);
        fields[1].1.errors.push((
            1,
            Failure::new(crate::lane::exec::Fault::Unsupported("test")),
        ));
        let extracted = output.variable(0).unwrap().unwrap();
        output.recycle();
        assert!(output.is_empty() && output.variable(0).is_none());
        assert!(output.fields()[0].1.child().unwrap().is_empty());
        assert_eq!(output.fields()[0].1.offsets(), &[0]);
        assert!(output.fields()[1].1.boxed_values().is_empty());
        assert!(output.fields()[1].1.errors.is_empty());
        assert!(output.fields()[1].1.failed().is_empty());
        drop(extracted);
        assert_eq!(Rc::strong_count(&handle), 1);
        output.reset_layout(&layout("renamed"), &kinds, 2);
        assert_eq!(&*output.fields()[0].0, "renamed");
        assert_eq!(
            output.fields()[0].1.child().unwrap().values.as_ptr(),
            storage
        );
        assert_eq!(output.fields()[1].1.failed(), &[0]);
        assert_eq!(output.fields()[1].1.boxed(), &[0]);
        assert!(matches!(
            output.fields()[0].1.child().unwrap().get(0),
            Some(Cell::Value(Variable::Null))
        ));
        output.reset(Kind::List, 1);
        assert!(output.child().unwrap().pending);
        output.recycle();
        assert!(!output.child().unwrap().pending);
        output.reset(Kind::Bool, 1);
        assert!(matches!(output.get(0), Some(Cell::Bool(false))));
    }
}
