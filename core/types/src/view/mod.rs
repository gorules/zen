//! Borrowed records and columns. Missing is distinct from a present null until
//! the consuming language requests a materialized value.
mod endless;
mod lists;
mod native;
mod output;
mod reader;
pub mod rows;
mod scan;
mod series;
mod slots;
pub use lists::{Lent, Lists};
pub use native::{Buffer, Native, TimeUnit, Zone};
pub use output::{Output, Storage};
pub use reader::Reader;
pub use scan::{Patched, Scan};
pub use series::Series;
pub use slots::{Key, Path, Slot, Slots, Step};

use crate::rccell::RcCell;
use crate::symbol::{Symbol, Text};
use crate::variable::{DynamicVariable, Variable, VariableMap};
use rust_decimal::Decimal;
use serde_json::Value;
use smallvec::SmallVec;
use std::cell::LazyCell;
use std::ops::Range;
use std::rc::Rc;

#[derive(Clone, Debug, Default)]
pub enum ValueRef<'a> {
    #[default]
    Missing,
    Null,
    Bool(bool),
    Number(Decimal),
    Text(&'a str),
    String(Symbol),
    EmptyRecord,
    /// A record or list whose fields still live in their original buffers.
    Computed(&'a Storage<'a>, Slot, usize),
    Json(&'a Value),
    Record(&'a Columns<'a>, usize),
    Patched(&'a Patched<'a>, usize),
    List(&'a Column<'a>, Range<usize>),
    /// Row of a computed list. Only the child column is shared across rows.
    Items(Rc<Output<'a>>, Range<usize>),
    /// Built values stay the same object across field reads. A scalar has the
    /// forms above only.
    Object(RcCell<VariableMap>),
    Array(RcCell<Vec<Variable>>),
    Dynamic(Rc<dyn DynamicVariable>),
}

impl std::fmt::Debug for dyn DynamicVariable {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{self}")
    }
}

/// The kinds of value held by a set of rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Kinds(u8);
pub type Address = (usize, usize, usize);
impl Kinds {
    pub const MISSING: Self = Self(1);
    pub const NULL: Self = Self(2);
    pub const SCALAR: Self = Self(4);
    pub const RECORD: Self = Self(8);
    pub const LIST: Self = Self(16);
    pub const NUMBER: Self = Self(32);
    pub const ABSENT: Self = Self(3);
    pub const FIELDLESS: Self = Self(52);
    /// A merge keeps parts or the form of an older value of these.
    const WEIGHED: Self = Self(56);
    pub const NESTED: Self = Self(24);

    pub fn has(self, any: Self) -> bool {
        self.0 & any.0 != 0
    }
    pub fn within(self, all: Self) -> bool {
        self.0 & !all.0 == 0
    }
}
impl FromIterator<Kinds> for Kinds {
    fn from_iter<T: IntoIterator<Item = Self>>(kinds: T) -> Self {
        Self(kinds.into_iter().fold(0, |all, k| all | k.0))
    }
}

impl From<Variable> for ValueRef<'_> {
    fn from(v: Variable) -> Self {
        match v {
            Variable::Null => Self::Null,
            Variable::Bool(b) => Self::Bool(b),
            Variable::Number(n) => Self::Number(n),
            Variable::String(s) => Self::String(s),
            Variable::Object(o) => Self::Object(o),
            Variable::Array(a) => Self::Array(a),
            Variable::Dynamic(d) => Self::Dynamic(d),
        }
    }
}
impl Variable {
    fn without_nulls(mut self) -> Self {
        if let Self::Object(o) = &mut self {
            Rc::make_mut(o).get_mut().omit_nulls()
        }
        self
    }
}
impl From<ValueRef<'_>> for Variable {
    fn from(v: ValueRef<'_>) -> Self {
        v.materialize()
    }
}
impl<'a> From<&'a Value> for ValueRef<'a> {
    fn from(v: &'a Value) -> Self {
        match v {
            Value::String(s) => Self::Text(s),
            Value::Array(_) | Value::Object(_) => Self::Json(v),
            _ => Variable::from(v).into(),
        }
    }
}

impl<'a> ValueRef<'a> {
    const DEPTH: usize = 10_000;
    #[inline]
    pub fn kind(&self) -> Kinds {
        match self {
            Self::Missing => Kinds::MISSING,
            Self::Null => Kinds::NULL,
            Self::EmptyRecord
            | Self::Record(..)
            | Self::Patched(..)
            | Self::Json(Value::Object(_))
            | Self::Object(_) => Kinds::RECORD,
            Self::Computed(data, s, row) if data.length(*s, *row).is_none() => Kinds::RECORD,
            Self::Computed(..)
            | Self::List(..)
            | Self::Items(..)
            | Self::Json(Value::Array(_))
            | Self::Array(_) => Kinds::LIST,
            Self::Number(_) | Self::Json(Value::Number(_)) => Kinds::NUMBER,
            _ => Kinds::SCALAR,
        }
    }
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null | Self::Missing)
    }
    /// Does it hold no date or other dynamic value?
    pub fn plain(&self) -> bool {
        match self {
            Self::Json(_) => true,
            Self::Object(o) => o.borrow().values().all(Column::settled),
            Self::Array(a) => a.borrow().iter().all(Column::settled),
            Self::Dynamic(_) => false,
            v => match v.list_len() {
                Some(len) => (0..len).all(|i| v.element(i).plain()),
                None => !v.any_field(|_, v| !v.plain()),
            },
        }
    }
    pub fn is_record(&self) -> bool {
        self.kind() == Kinds::RECORD
    }
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Text(s) => Some(s),
            Self::String(s) => Some(s),
            _ => None,
        }
    }
    pub fn number(&self) -> Option<Decimal> {
        match self {
            Self::Number(n) => Some(*n),
            _ => None,
        }
    }
    pub fn list_len(&self) -> Option<usize> {
        match self {
            Self::Computed(data, s, row) => data.length(*s, *row),
            Self::List(_, range) | Self::Items(_, range) => Some(range.len()),
            Self::Json(Value::Array(a)) => Some(a.len()),
            Self::Array(a) => Some(a.borrow().len()),
            _ => None,
        }
    }
    pub fn fields(&self) -> Entries<'a> {
        let mut out: Entries = match self {
            Self::Computed(data, s, row) => data.fields(*s, *row),
            Self::Record(c, row) => (c.fields.iter())
                .map(|(k, v)| (Text::borrowed(k.as_str()), v.at(*row)))
                .collect(),
            Self::Patched(p, row) => p.fields(*row),
            Self::Json(Value::Object(o)) => (o.iter())
                .map(|(k, v)| (Text::borrowed(k.as_str()), v.into()))
                .collect(),
            Self::Object(o) => (o.borrow().iter())
                .map(|(k, v)| (k.clone(), v.clone().into()))
                .collect(),
            _ => Entries::new(),
        };
        out.retain(|(_, v)| !matches!(v, Self::Missing));
        out
    }
    pub fn any_field(&self, mut test: impl FnMut(&str, &ValueRef) -> bool) -> bool {
        match self {
            Self::Computed(data, s, row) => data.any_field(*s, *row, &mut test),
            Self::Object(o) => {
                let fields = o.borrow();
                fields.iter().any(|(k, v)| test(k, &v.clone().into()))
            }
            _ => self.fields().iter().any(|(k, v)| test(k.as_str(), v)),
        }
    }
    /// Whether a null is in this record, or in one which it holds.
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub fn keeps_null(&self) -> bool {
        self.is_record() && self.any_field(|_, v| v.is_null() || v.keeps_null())
    }
    pub fn entries(&self) -> Entries<'a> {
        let mut out = self.fields();
        if !out.is_sorted_by(|a, b| a.0.as_str() <= b.0.as_str()) {
            out.sort_unstable_by(|a, b| a.0.as_str().cmp(b.0.as_str()))
        }
        out
    }
    pub fn equals(&self, other: &Self) -> bool {
        self.equal_within(other, Self::DEPTH)
    }
    /// Records which contain themselves are never found to be equal.
    fn equal_within(&self, other: &Self, depth: usize) -> bool {
        match (self, other) {
            (Self::Number(a), Self::Number(b)) => a == b,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Dynamic(a), Self::Dynamic(b)) => {
                Rc::ptr_eq(a, b) || a.to_value() == b.to_value()
            }
            (a, b) if a.is_null() || b.is_null() => a.is_null() && b.is_null(),
            (a, b) if a.text().is_some() || b.text().is_some() => a.text() == b.text(),
            (a, b) if a.same_source(b) => true,
            (a, b) => depth > 0 && a.equal_parts(b, depth - 1),
        }
    }
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn equal_parts(&self, other: &Self, depth: usize) -> bool {
        match (self.list_len(), other.list_len()) {
            (Some(x), Some(y)) => {
                let same = |i| self.element(i).equal_within(&other.element(i), depth);
                x == y && (0..x).all(same)
            }
            (None, None) if self.is_record() && other.is_record() => {
                let own = self.fields();
                let same = |(k, v): &(Text, Self)| match other.field(k) {
                    Self::Missing => false,
                    w => v.equal_within(&w, depth),
                };
                own.iter().all(same) && own.len() == other.fields().len()
            }
            _ => false,
        }
    }
    /// Equal, but it may read differently: `2.50` and `2.5`. A merge keeps the
    /// older of the two.
    pub(super) fn restates(&self, older: &Self) -> bool {
        match (self, older) {
            (Self::Number(a), Self::Number(b)) => a == b && a.unpack() != b.unpack(),
            (a, b) => a.list_len().is_some() && !a.same_source(b) && a.equals(b),
        }
    }
    /// The fields of two records in order of their keys. Fields known
    /// to be equal are left out. Inlined, it would need too much stack in
    /// callers which go down deep records.
    #[inline(never)]
    pub fn pairs(&self, other: &Self) -> SmallVec<[(Text<'a>, Self, Self); 4]> {
        let split = |v: &Self| match v {
            Self::Patched(p, row) => (p.base.at(*row), p.own.as_slice()),
            v => (v.clone(), &[][..]),
        };
        let ((a, own), (b, next)) = (split(self), split(other));
        let read = |k: Text<'a>| (k.clone(), self.field(&k), other.field(&k));
        let mut pairs: SmallVec<[_; 4]> = if a.same_source(&b) {
            let added = next.iter().filter(|(k, _)| own.iter().all(|(l, _)| k != l));
            let written = own.iter().chain(added);
            written
                .map(|(k, _)| read(Text::borrowed(k.as_str())))
                .collect()
        } else if let (Self::Object(a), Self::Object(b)) = (self, other) {
            let (a, b) = (a.borrow(), b.borrow());
            let changed = a.iter().filter(|(k, v)| b.get(k) != Some(*v));
            let added = b.iter().filter(|(k, _)| !a.contains_key(k));
            changed.chain(added).map(|(k, _)| read(k.clone())).collect()
        } else {
            let old = self
                .fields()
                .into_iter()
                .map(|(k, v)| (k, v, Self::Missing));
            let new = other.fields().into_iter();
            old.chain(new.map(|(k, w)| (k, Self::Missing, w))).collect()
        };
        pairs.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
        pairs.dedup_by(|new, old| {
            let same = new.0 == old.0;
            if same {
                old.2 = std::mem::take(&mut new.2)
            }
            same
        });
        pairs
    }
    pub fn field(&self, key: &str) -> Self {
        match self {
            Self::Computed(data, s, row) => return data.field(*s, *row, &Step::Field(key.into())),
            Self::Record(c, row) => c.get(key).map(|v| v.at(*row)),
            Self::Patched(p, row) => return p.field(key, *row),
            Self::Json(v) => v.get(key).map(Self::from),
            Self::Object(o) => o.borrow().get_str(key).cloned().map(Self::from),
            _ => None,
        }
        .unwrap_or_default()
    }
    pub fn element(&self, i: usize) -> Self {
        match self {
            Self::Computed(data, s, row) => return data.field(*s, *row, &Step::Index(i)),
            Self::String(t) => t
                .get(i..i.saturating_add(1))
                .map(|s| Self::String(s.into())),
            Self::Items(c, r) if i < r.len() => Some(c.at(r.start + i)),
            Self::List(c, r) if i < r.len() => Some(c.at(r.start + i)),
            Self::Json(Value::Array(a)) => a.get(i).map(Self::from),
            Self::Array(a) => a.borrow().get(i).cloned().map(Self::from),
            Self::Text(t) => i
                .checked_add(1)
                .and_then(|end| t.get(i..end))
                .map(Self::Text),
            Self::Dynamic(d) => d
                .as_text()
                .and_then(|t| t.get(i..i.checked_add(1)?))
                .map(|s| Self::String(s.into())),
            _ => None,
        }
        .unwrap_or_default()
    }
    /// Append the items of a list. False for any other value.
    pub fn spread(&self, out: &mut Vec<Self>) -> bool {
        match self {
            Self::Array(a) => out.extend(a.borrow().iter().cloned().map(Self::from)),
            list => match list.list_len() {
                Some(len) => out.extend((0..len).map(|i| list.element(i))),
                None => return false,
            },
        }
        true
    }
    pub fn project(&self, step: &Step) -> Self {
        match step {
            Step::Field(k) => self.field(k),
            Step::Index(i) => self.element(*i),
            Step::Scope => Self::Missing,
        }
    }
    /// Where a record or list is, which is the same for all its names. An
    /// empty list of a column has no place of its own.
    pub fn address(&self) -> Option<Address> {
        let of = |place: *const (), from, to| Some((place as usize, from, to));
        match self {
            Self::Object(fields) => of(Rc::as_ptr(fields).cast(), 0, 0),
            Self::Array(items) => of(Rc::as_ptr(items).cast(), 0, 0),
            Self::Json(Value::Object(fields)) => of(std::ptr::from_ref(fields).cast(), 0, 0),
            Self::Json(Value::Array(items)) => of(std::ptr::from_ref(items).cast(), 0, 0),
            Self::Record(columns, row) => of(std::ptr::from_ref(*columns).cast(), *row, 0),
            Self::Patched(patched, row) => of(std::ptr::from_ref(*patched).cast(), *row, 0),
            Self::List(column, r) if !r.is_empty() => {
                of(std::ptr::from_ref(*column).cast(), r.start, r.end)
            }
            _ => None,
        }
    }
    /// Compare backing storage, not structural equality. Only borrowed
    /// containers need identity tracking when converting into Rc-backed values.
    pub fn same_source(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Computed(a, s, i), Self::Computed(b, t, j)) => {
                i == j && s == t && std::ptr::eq(*a, *b)
            }
            (Self::Json(a), Self::Json(b)) => std::ptr::eq(*a, *b),
            (Self::Record(a, i), Self::Record(b, j)) => i == j && std::ptr::eq(*a, *b),
            (Self::Patched(a, i), Self::Patched(b, j)) => i == j && std::ptr::eq(*a, *b),
            (Self::Missing, Self::Missing) => true,
            (Self::Object(a), Self::Object(b)) => Rc::ptr_eq(a, b),
            (Self::Array(a), Self::Array(b)) => Rc::ptr_eq(a, b),
            (Self::Items(a, r), Self::Items(b, t)) => r == t && Rc::ptr_eq(a, b),
            (Self::List(a, r), Self::List(b, t)) => r == t && std::ptr::eq(*a, *b),
            _ => false,
        }
    }
    /// Write a whole result over this one. A list takes its place. Nulls,
    /// scalars and missing results leave it as it is.
    pub fn overlay(&self, next: Self, origin: &dyn Fn() -> Option<Self>) -> Self {
        match next.kind() {
            Kinds::RECORD if matches!(self, Self::EmptyRecord) => {
                Variable::from(next).without_nulls().into()
            }
            Kinds::RECORD => self.merge(next, origin),
            Kinds::LIST => next,
            _ => self.clone(),
        }
    }
    /// Write one field of a result over this one. Null removes the field, also
    /// inside of records, and missing leaves it alone. Only a record which both
    /// sides still hold as it was in their origin keeps its nulls. That is only
    /// asked for where a null is.
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub fn merge(&self, next: Self, origin: &dyn Fn() -> Option<Self>) -> Self {
        match next {
            Self::Missing => self.clone(),
            Self::Null => Self::Missing,
            next if self.is_record() && next.is_record() => self.merge_fields(&next, origin),
            next if self.equals(&next) => self.clone(),
            next => next,
        }
    }
    /// Only a null over a null can tell whether the records are untouched.
    fn merge_fields(&self, next: &Self, origin: &dyn Fn() -> Option<Self>) -> Self {
        let origin = LazyCell::new(origin);
        let same = LazyCell::new(|| {
            let untouched = origin.as_ref().is_some_and(|v| next.equals(v));
            untouched && self.equals(next)
        });
        let Variable::Object(fields) = self.materialize() else {
            unreachable!("a record")
        };
        let mut fields = Rc::unwrap_or_clone(fields).into_inner();
        for (key, v) in next.fields() {
            let prior = fields.get_str(&key).cloned();
            let prior = prior.map(Self::from).unwrap_or_default();
            match v {
                Self::Null if matches!(prior, Self::Null) && *same => {}
                Self::Null => {
                    fields.remove_str(&key);
                }
                v => {
                    let below = || {
                        let below = origin.as_ref().map(|v| v.field(&key));
                        below.filter(Self::is_record)
                    };
                    fields.insert_str(&key, prior.merge(v, &below).into());
                }
            }
        }
        Variable::from_object(fields).into()
    }
    /// A copy of its own, in which a record with two names is still one record.
    pub fn copied(&self) -> Variable {
        #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
        fn copy(v: &Variable, known: &mut ahash::HashMap<usize, Variable>) -> Variable {
            let (at, own) = match v {
                Variable::Object(o) => (
                    Rc::as_ptr(o) as *const () as usize,
                    Variable::empty_object(),
                ),
                Variable::Array(a) => {
                    (Rc::as_ptr(a) as *const () as usize, Variable::empty_array())
                }
                v => return v.clone(),
            };
            if let Some(own) = known.get(&at) {
                return own.clone();
            }
            known.insert(at, own.clone());
            match (v, &own) {
                (Variable::Object(from), Variable::Object(to)) => {
                    for (key, v) in from.borrow().iter() {
                        let v = copy(v, known);
                        to.borrow_mut().insert(key.clone(), v);
                    }
                }
                (Variable::Array(from), Variable::Array(to)) => {
                    for v in from.borrow().iter() {
                        let v = copy(v, known);
                        to.borrow_mut().push(v)
                    }
                }
                _ => unreachable!("both are of one kind"),
            }
            own
        }
        copy(&self.materialize(), &mut Default::default())
    }
    pub fn materialize(&self) -> Variable {
        self.build(None)
    }
    fn build(&self, omit: Omit) -> Variable {
        match self {
            Self::Missing | Self::Null => Variable::Null,
            Self::Bool(b) => Variable::Bool(*b),
            Self::Number(n) => Variable::Number(*n),
            Self::Text(s) => Variable::String((*s).into()),
            Self::String(s) => Variable::String(s.clone()),
            Self::EmptyRecord => Variable::empty_object(),
            Self::Computed(data, s, row) => data.read(*s, *row, omit).materialize(),
            Self::Json(Value::Object(o)) if omit.is_some() => {
                Self::record(o.iter().map(|(k, v)| (k.as_str().into(), v.into())), omit)
            }
            Self::Json(v) if omit.is_none() || !v.is_array() => Variable::from(*v),
            Self::Object(o) if omit.is_some() => Self::record(
                o.borrow()
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone().into())),
                omit,
            ),
            Self::Object(o) => Variable::Object(o.clone()),
            Self::Array(a) if omit.is_none() => Variable::Array(a.clone()),
            Self::Dynamic(d) => Variable::Dynamic(d.clone()),
            Self::Record(c, row) => {
                let fields = c.fields.iter().map(|(k, v)| (k.clone(), v.at(*row)));
                Self::record(fields, omit)
            }
            Self::Patched(..) => {
                let fields = self.fields().into_iter();
                Self::record(fields.map(|(k, v)| (k.as_str().into(), v)), omit)
            }
            list => list.items(omit),
        }
    }
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn items(&self, omit: Omit) -> Variable {
        let len = self.list_len().unwrap_or(0);
        let items = (0..len).map(|i| self.element(i).build(omit));
        Variable::from_array(items.collect())
    }
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn record(fields: impl Iterator<Item = (Symbol, ValueRef<'a>)>, omit: Omit) -> Variable {
        let mut map = VariableMap::with_capacity(fields.size_hint().0);
        for (k, v) in fields {
            if !matches!(v, ValueRef::Missing)
                && !omit.is_some_and(|keys| keys.contains(&k.as_str()))
            {
                map.insert(k, v.build(omit));
            }
        }
        Variable::from_object(map)
    }
    pub fn capture(self, omit: Omit) -> Self {
        let nested = self.is_record() || self.list_len().is_some();
        if omit.is_some() && nested {
            self.build(omit).into()
        } else {
            self
        }
    }
}

type Entries<'a> = SmallVec<[(Text<'a>, ValueRef<'a>); 8]>;
type Omit<'k> = Option<&'k [&'k str]>;

/// Offsets are absolute indices in the corresponding child or byte buffer.
/// Malformed, truncated or out-of-range cells read as missing.
#[derive(Clone, Copy, Debug)]
pub enum Column<'a> {
    Computed(&'a Storage<'a>, Slot),
    I64(&'a [i64]),
    /// Indices into a shared column. Invalid indices represent missing cells.
    Dictionary(&'a [usize], &'a Column<'a>),
    Decimal(&'a [Decimal]),
    Native(&'a Native<'a>),
    Bool(&'a [bool]),
    Text(&'a [&'a str]),
    Utf8(&'a [usize], &'a str),
    Any(&'a [Variable]),
    Json(&'a [Value]),
    Refs(&'a [ValueRef<'a>]),
    Overlay(&'a Output<'a>),
    Struct(&'a Columns<'a>),
    Patched(&'a Patched<'a>),
    List(&'a [usize], &'a Column<'a>),
    Groups(&'a [usize], &'a Rc<Output<'a>>),
    Nullable(&'a Column<'a>, &'a [bool]),
    Present(&'a Column<'a>, &'a [bool]),
}
impl<'a> Column<'a> {
    /// Resolve a linked child column before falling back to row lookup.
    pub fn field(self, key: &str) -> Option<Self> {
        match self {
            Self::Struct(c) => c.get(key).filter(|v| v.len() == c.len()),
            Self::Computed(data, slot) => {
                let child = data.layout().get(slot, Step::Field(key.into()))?;
                data.view(child).whole()
            }
            _ => None,
        }
    }
    /// The row each item belongs to.
    pub fn parents(offsets: &[usize], rows: impl Iterator<Item = usize>) -> Vec<usize> {
        let mut parents = Vec::with_capacity(offsets[offsets.len() - 1]);
        for (&end, row) in offsets[1..].iter().zip(rows) {
            parents.resize(end, row)
        }
        parents
    }
    pub fn primitive(self) -> bool {
        matches!(
            self,
            Self::I64(_) | Self::Decimal(_) | Self::Bool(_) | Self::Text(_)
        )
    }
    /// None where the type does not tell.
    pub(super) fn kinds(self, rows: &[usize]) -> Option<Kinds> {
        let gaps = |v: Self, given: &[bool], gap| {
            let held = |r: &usize| given.get(*r) == Some(&true);
            if rows.iter().any(|&r| r >= given.len()) {
                return None;
            }
            if rows.iter().all(held) {
                return v.kinds(rows);
            }
            let held: Vec<_> = rows.iter().copied().filter(held).collect();
            match held.is_empty() {
                true => Some(gap),
                false => Some([gap, v.kinds(&held)?].into_iter().collect()),
            }
        };
        let len = self.len();
        match self {
            _ if rows.iter().any(|&r| r >= len) => None,
            Self::Struct(_) => Some(Kinds::RECORD),
            Self::Bool(_) | Self::Text(_) | Self::Utf8(..) => Some(Kinds::SCALAR),
            Self::I64(_) | Self::Decimal(_) => Some(Kinds::NUMBER),
            Self::Refs(v) => Some(rows.iter().map(|&r| v[r].kind()).collect()),
            Self::List(offsets, items) if Self::contiguous(offsets, items.len()) => {
                Some(Kinds::LIST)
            }
            Self::Nullable(v, valid) => gaps(*v, valid, Kinds::NULL),
            Self::Present(v, given) => gaps(*v, given, Kinds::MISSING),
            _ => None,
        }
    }
    pub fn plain(self) -> bool {
        match self {
            Self::Struct(c) => c.fields.iter().all(|(_, v)| v.plain()),
            Self::List(_, v)
            | Self::Dictionary(_, v)
            | Self::Nullable(v, _)
            | Self::Present(v, _) => v.plain(),
            Self::Any(values) => values.iter().all(Self::settled),
            Self::Utf8(..) | Self::Json(_) | Self::Native(_) => true,
            Self::Groups(_, items) => items.column().plain(),
            Self::Computed(data, slot) => match data.patches(slot) {
                Some((base, own)) => base.plain() && own.iter().all(|(_, v)| v.plain()),
                None => (0..data.len()).all(|r| self.at(r).plain()),
            },
            _ => self.primitive() || (0..self.len()).all(|r| self.at(r).plain()),
        }
    }
    fn settled(v: &Variable) -> bool {
        Self::settled_within(v, ValueRef::DEPTH)
    }
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn settled_within(v: &Variable, depth: usize) -> bool {
        let settled = |v: &Variable| depth > 0 && Self::settled_within(v, depth - 1);
        match v {
            Variable::Array(a) => a.borrow().iter().all(settled),
            Variable::Object(o) => o.borrow().values().all(settled),
            Variable::Dynamic(_) => false,
            _ => true,
        }
    }
    pub fn len(self) -> usize {
        match self {
            Self::Computed(data, _) => data.len(),
            Self::I64(v) => v.len(),
            Self::Dictionary(ids, _) => ids.len(),
            Self::Decimal(v) => v.len(),
            Self::Native(v) => v.len(),
            Self::Bool(v) => v.len(),
            Self::Text(v) => v.len(),
            Self::Any(v) => v.len(),
            Self::Json(v) => v.len(),
            Self::Refs(v) => v.len(),
            Self::Overlay(o) => o.len(),
            Self::Struct(c) => c.len(),
            Self::Patched(p) => p.len,
            Self::List(o, _) | Self::Groups(o, _) | Self::Utf8(o, _) => o.len().saturating_sub(1),
            Self::Nullable(v, _) | Self::Present(v, _) => v.len(),
        }
    }
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }
    pub(super) fn at(self, i: usize) -> ValueRef<'a> {
        self.get(i).unwrap_or_default()
    }
    /// Each kind checks its own buffer, so that no length is worked out first.
    fn get(self, i: usize) -> Option<ValueRef<'a>> {
        let span = |ends: &[usize], len| {
            let (start, end) = (*ends.get(i)?, *ends.get(i + 1)?);
            (start <= end && end <= len).then_some(start..end)
        };
        Some(match self {
            Self::Computed(data, s) => data.observe(s, i),
            Self::I64(v) => ValueRef::Number((*v.get(i)?).into()),
            Self::Dictionary(ids, entries) => return entries.get(*ids.get(i)?),
            Self::Decimal(v) => ValueRef::Number(*v.get(i)?),
            Self::Native(v) => return v.column().get(i),
            Self::Bool(v) => ValueRef::Bool(*v.get(i)?),
            Self::Text(v) => ValueRef::Text(v.get(i)?),
            Self::Any(v) => v.get(i)?.clone().into(),
            Self::Json(v) => v.get(i)?.into(),
            Self::Refs(v) => v.get(i)?.clone(),
            Self::Overlay(o) => o.at(i),
            Self::Struct(c) => return (i < c.len).then_some(ValueRef::Record(c, i)),
            Self::Patched(p) => return (i < p.len).then_some(ValueRef::Patched(p, i)),
            Self::Groups(ends, child) => ValueRef::Items(child.clone(), span(ends, child.len())?),
            Self::List(ends, child) => ValueRef::List(child, span(ends, child.len())?),
            Self::Utf8(ends, data) => ValueRef::Text(data.get(span(ends, data.len())?)?),
            Self::Nullable(v, valid) => match valid.get(i)? {
                true => return v.get(i),
                false => return (i < v.len()).then_some(ValueRef::Null),
            },
            Self::Present(v, given) => return given.get(i).filter(|v| **v).and_then(|_| v.get(i)),
        })
    }
}

#[derive(Debug)]
pub struct Columns<'a> {
    len: usize,
    fields: Vec<(Symbol, Column<'a>)>,
}
impl<'a> Columns<'a> {
    pub fn new(len: usize) -> Self {
        Self {
            len,
            fields: Vec::new(),
        }
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn with(mut self, key: &str, column: Column<'a>) -> Self {
        if let Some((_, c)) = self.fields.iter_mut().find(|(k, _)| k.as_str() == key) {
            *c = column;
        } else {
            self.fields.push((key.into(), column))
        }
        self
    }
    pub fn get(&self, key: &str) -> Option<Column<'a>> {
        self.fields
            .iter()
            .find(|(k, _)| k.as_str() == key)
            .map(|(_, c)| match c {
                Column::Native(native) => native.column(),
                column => *column,
            })
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub enum Selection<'a> {
    #[default]
    All,
    Indices(&'a [usize]),
}
impl<'a> Selection<'a> {
    pub fn index(self, row: usize) -> Option<usize> {
        match self {
            Self::All => Some(row),
            Self::Indices(v) => v.get(row).copied(),
        }
    }
    pub fn compose<'b>(self, positions: &[usize], out: &'b mut Vec<usize>) -> Selection<'b> {
        out.clear();
        out.extend(
            positions
                .iter()
                .map(|&i| self.index(i).unwrap_or(usize::MAX)),
        );
        Selection::Indices(out)
    }
}
/// Some rows of a column. The positions may be shorter-lived than the input.
#[derive(Clone, Copy, Debug)]
pub struct View<'s, 'a> {
    column: Column<'a>,
    selection: Selection<'s>,
}
impl<'s, 'a> View<'s, 'a> {
    /// Indices always address the original input. Out-of-range rows are missing.
    pub fn select<'t>(self, indices: &'t [usize]) -> View<'t, 'a> {
        View {
            column: self.column,
            selection: Selection::Indices(indices),
        }
    }
    pub fn selection(self) -> Selection<'s> {
        self.selection
    }
    pub fn len(self) -> usize {
        match self.selection {
            Selection::All => self.column.len(),
            Selection::Indices(v) => v.len(),
        }
    }
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }
    pub fn physical(self, row: usize) -> Option<usize> {
        let i = self.selection.index(row)?;
        (i < self.column.len()).then_some(i)
    }
    pub(super) fn at(self, row: usize) -> ValueRef<'a> {
        let cell = |i| self.column.get(i);
        self.selection.index(row).and_then(cell).unwrap_or_default()
    }
    /// The column these are rows of. Consumers must honor the selection.
    pub fn base(self) -> Column<'a> {
        self.column
    }
    /// The column, if these are all its rows in order.
    pub fn whole(self) -> Option<Column<'a>> {
        matches!(self.selection, Selection::All).then_some(self.column)
    }
    pub fn field(self, key: &str) -> Option<Self> {
        Some(self.over(self.column.field(key)?))
    }
    pub(super) fn plain(self) -> bool {
        match self.selection {
            Selection::All => self.column.plain(),
            Selection::Indices(rows) => (0..rows.len()).all(|i| self.at(i).plain()),
        }
    }
    pub(super) fn over(self, column: Column<'a>) -> Self {
        Self { column, ..self }
    }
}
impl<'a> From<Column<'a>> for View<'_, 'a> {
    fn from(column: Column<'a>) -> Self {
        Self {
            column,
            selection: Selection::All,
        }
    }
}
impl<'a> From<&'a Columns<'a>> for View<'_, 'a> {
    fn from(c: &'a Columns<'a>) -> Self {
        Column::Struct(c).into()
    }
}
macro_rules! views {
    ($t:ty,$column:ident) => {
        impl<'a> From<&'a $t> for View<'_, 'a> {
            fn from(v: &'a $t) -> Self {
                Self::from(std::slice::from_ref(v))
            }
        }
        impl<'a> From<&'a [$t]> for View<'_, 'a> {
            fn from(v: &'a [$t]) -> Self {
                Column::$column(v).into()
            }
        }
        impl<'a> From<&'a Vec<$t>> for View<'_, 'a> {
            fn from(v: &'a Vec<$t>) -> Self {
                v.as_slice().into()
            }
        }
    };
}
views!(Value, Json);
views!(Variable, Any);
