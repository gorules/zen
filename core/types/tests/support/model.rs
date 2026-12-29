//! A storage without buffers, masks and caches: one base per slot and row.
use rust_decimal::Decimal;
use std::ops::Range;
use zen_types::variable::Variable;
use zen_types::view::{Kinds, Slot, Slots, Step, ValueRef};

#[derive(Clone, Default)]
pub enum V {
    #[default]
    Missing,
    Null,
    Bool(bool),
    Number(Decimal),
    Text(String),
    List(Vec<V>),
    Record(Vec<(String, V)>),
}
thread_local! { static DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) } }
/// Values which contain themselves fail instead of overflowing the stack.
struct Level;
impl Level {
    fn enter(what: &str) -> Self {
        let level = Self;
        DEPTH.set(DEPTH.get() + 1);
        assert!(DEPTH.get() < 200, "{what} contains itself");
        level
    }
}
impl Drop for Level {
    fn drop(&mut self) {
        DEPTH.set(DEPTH.get() - 1)
    }
}
impl V {
    pub fn kind(&self) -> Kinds {
        match self {
            Self::Missing => Kinds::MISSING,
            Self::Null => Kinds::NULL,
            Self::List(_) => Kinds::LIST,
            Self::Record(_) => Kinds::RECORD,
            Self::Number(_) => Kinds::NUMBER,
            _ => Kinds::SCALAR,
        }
    }
    pub fn absent(&self) -> bool {
        self.kind().has(Kinds::ABSENT)
    }
    pub fn field(&self, key: &str) -> V {
        self.project(&Step::Field(key.into()))
    }
    pub fn project(&self, step: &Step) -> V {
        match (self, step) {
            (Self::Record(fields), Step::Field(key)) => {
                let field = fields.iter().find(|(k, _)| k == key.as_str());
                field.map(|(_, v)| v.clone()).unwrap_or_default()
            }
            (Self::List(items), Step::Index(i)) => items.get(*i).cloned().unwrap_or_default(),
            (Self::Text(text), Step::Index(i)) => {
                let char = text.get(*i..i + 1).map(|c| Self::Text(c.into()));
                char.unwrap_or_default()
            }
            _ => Self::Missing,
        }
    }
    pub fn put(&mut self, key: &str, v: V) {
        match self {
            Self::Missing => *self = Self::Record(vec![(key.into(), v)]),
            Self::Record(fields) => match fields.iter_mut().find(|(k, _)| k == key) {
                Some(field) => field.1 = v,
                None => fields.push((key.into(), v)),
            },
            _ => {}
        }
    }
    fn map(&self, each: &dyn Fn(&V) -> V) -> V {
        match self.clone() {
            Self::List(items) => Self::List(items.iter().map(each).collect()),
            Self::Record(fields) => {
                Self::Record(fields.iter().map(|(k, v)| (k.clone(), each(v))).collect())
            }
            v => v,
        }
    }
    pub fn without(&self, key: &str) -> V {
        let mut v = self.map(&|v| v.without(key));
        if let Self::Record(fields) = &mut v {
            fields.retain(|(k, _)| k != key)
        }
        v
    }
    /// A whole result: a record without null fields, a list, or nothing.
    pub fn merged(&self) -> V {
        match self.clone() {
            Self::Record(mut fields) => {
                fields.retain(|(_, v)| !v.absent());
                Self::Record(fields)
            }
            Self::List(items) => Self::List(items),
            _ => Self::Record(vec![]),
        }
    }
    /// Null removes a field, unless both sides are equal records and the next
    /// one may have been `handed` on.
    pub fn merge(&self, next: V, handed: bool) -> V {
        match (self.clone(), next.clone()) {
            (_, Self::Missing) => self.clone(),
            (_, Self::Null) => Self::Missing,
            (Self::Record(_), Self::Record(_)) if handed && *self == next => self.clone(),
            (mut record @ Self::Record(_), Self::Record(fields)) => {
                for (key, v) in fields
                    .into_iter()
                    .filter(|(_, v)| !matches!(v, Self::Missing))
                {
                    let prior = record.project(&Step::Field(key.as_str().into()));
                    record.put(&key, prior.merge(v, handed))
                }
                record
            }
            _ => next,
        }
    }
    /// Offsets and items of these lists. Other values have no items.
    pub fn spread(lists: &[V]) -> (Vec<usize>, Vec<V>) {
        let (mut offsets, mut items) = (vec![0], vec![]);
        for v in lists {
            if let Self::List(own) = v.clone() {
                items.extend(own)
            }
            offsets.push(items.len())
        }
        (offsets, items)
    }
    pub fn variable(&self) -> Variable {
        match self {
            Self::Missing | Self::Null => Variable::Null,
            Self::Bool(flag) => Variable::Bool(*flag),
            Self::Number(n) => Variable::Number(*n),
            Self::Text(text) => Variable::String(text.as_str().into()),
            Self::List(items) => Variable::from_array(items.iter().map(V::variable).collect()),
            Self::Record(fields) => {
                let fields = fields.iter().filter(|(_, v)| !matches!(v, V::Missing));
                let fields = fields.map(|(k, v)| (k.as_str().into(), v.variable()));
                Variable::from_object(fields.collect())
            }
        }
    }
    fn write(&self, sorted: bool, out: &mut String) {
        let _level = Level::enter("the model");
        match self.clone() {
            Self::Missing => out.push('-'),
            Self::Null => out.push_str("null"),
            Self::Bool(flag) => out.push_str(&flag.to_string()),
            Self::Number(n) => out.push_str(&n.normalize().to_string()),
            Self::Text(text) => out.push_str(&format!("{text:?}")),
            Self::List(items) => {
                out.push('[');
                for v in items {
                    match v {
                        Self::Missing => Self::Null.write(sorted, out),
                        v => v.write(sorted, out),
                    }
                    out.push(',')
                }
                out.push(']')
            }
            Self::Record(mut fields) => {
                if sorted {
                    fields.sort_by(|a, b| a.0.cmp(&b.0))
                }
                out.push('{');
                for (k, v) in fields.iter().filter(|(_, v)| !matches!(v, Self::Missing)) {
                    out.push_str(k);
                    out.push(':');
                    v.write(sorted, out);
                    out.push(',')
                }
                out.push('}')
            }
        }
    }
    pub fn text(&self) -> String {
        let mut out = String::new();
        self.write(true, &mut out);
        out
    }
    pub fn ordered(&self) -> String {
        let mut out = String::new();
        self.write(false, &mut out);
        out
    }
}
impl std::fmt::Debug for V {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.ordered())
    }
}
impl PartialEq for V {
    fn eq(&self, other: &Self) -> bool {
        self.text() == other.text()
    }
}
impl From<&ValueRef<'_>> for V {
    fn from(v: &ValueRef) -> Self {
        let _level = Level::enter("the value");
        match v.kind() {
            Kinds::MISSING => Self::Missing,
            Kinds::NULL => Self::Null,
            Kinds::LIST => {
                let items = 0..v.list_len().expect("a list");
                Self::List(items.map(|i| Self::from(&v.element(i))).collect())
            }
            Kinds::RECORD => {
                let fields = v.fields().into_iter();
                Self::Record(
                    fields
                        .map(|(k, v)| (k.to_string(), Self::from(&v)))
                        .collect(),
                )
            }
            _ => match (v, v.text(), v.number()) {
                (_, Some(text), _) => Self::Text(text.into()),
                (_, _, Some(n)) => Self::Number(n),
                _ => Self::Bool(matches!(v, ValueRef::Bool(true))),
            },
        }
    }
}
impl From<&Variable> for V {
    fn from(v: &Variable) -> Self {
        Self::from(&ValueRef::from(v.shallow_clone()))
    }
}

/// What a slot holds on one row below its own fields.
#[derive(Clone, Debug)]
pub enum Base {
    /// The field of whatever its parent holds.
    Inherit,
    Value(V),
    /// An item of a list which a row has in place of the list.
    Item(usize, Slot, usize),
    Link(Slot),
    List(usize, Slot, Range<usize>),
    /// Follows a slot on a row nobody has forwarded yet.
    Open(Slot),
    /// Nobody may rely on this row until it is written.
    Unknown,
}
/// Err(true) must not even be read.
pub type Known = Result<V, bool>;

pub struct Domain<'s> {
    pub model: Model<'s>,
    pub parents: Vec<usize>,
    pub id: Option<usize>,
}
pub struct Model<'s> {
    pub slots: &'s Slots,
    pub rows: usize,
    base: Vec<Vec<Base>>,
    /// The written fields of each record, in order of their first write.
    order: Vec<Vec<Slot>>,
    pub domains: Vec<Domain<'s>>,
    /// Slots which a list outside shows, and whether their fields are final.
    pub pinned: Vec<Slot>,
    pub locked: bool,
}
impl<'s> Model<'s> {
    pub fn new(slots: &'s Slots, rows: usize) -> Self {
        Self {
            slots,
            rows,
            base: vec![vec![Base::Inherit; rows]; slots.len()],
            order: vec![vec![]; slots.len()],
            domains: vec![],
            pinned: vec![],
            locked: false,
        }
    }
    fn scope(&self, s: Slot) -> bool {
        matches!(self.slots[s].step, Step::Scope)
    }
    fn below(&self, s: Slot, r: usize) -> Known {
        match &self.base[s.index()][r] {
            Base::Inherit if self.scope(s) => Ok(V::Missing),
            Base::Inherit => Ok(self
                .below(self.slots[s].parent, r)?
                .project(&self.slots[s].step)),
            Base::Value(v) => Ok(v.clone()),
            Base::Link(source) => self.value(*source, r),
            Base::Item(d, item, i) => self.domains[*d].model.value(*item, *i),
            Base::List(d, item, range) => {
                let items = range
                    .clone()
                    .map(|i| self.domains[*d].model.value(*item, i));
                Ok(V::List(items.collect::<Result<_, _>>()?))
            }
            Base::Open(source) => Err(!matches!(self.value(*source, r), Ok(V::Missing))),
            Base::Unknown => Err(false),
        }
    }
    pub fn value(&self, s: Slot, r: usize) -> Known {
        let base = self.below(s, r)?;
        let mut v = base.clone();
        for &field in &self.order[s.index()] {
            match (&self.slots[field].step, self.value(field, r)?) {
                (Step::Field(_), V::Missing) if matches!(v, V::Missing) => {}
                (Step::Field(key), field) => v.put(key, field),
                (Step::Index(i), field) => match &mut v {
                    V::List(items) if *i < items.len() => items[*i] = field,
                    // Only items of a list which is there have a place.
                    _ if !field.absent() => return Err(false),
                    _ => {}
                },
                (Step::Scope, _) => unreachable!(),
            }
        }
        Ok(if v.text() == base.text() { base } else { v })
    }
    pub fn related(&self, a: Slot, b: Slot) -> bool {
        let within = |a, b| a == b || self.slots.ancestors(a).any(|s| s == b);
        within(a, b) || within(b, a)
    }
    pub fn vacant(&self, s: Slot) -> bool {
        let unbound = |s: Slot| {
            self.base[s.index()]
                .iter()
                .all(|b| matches!(b, Base::Inherit))
        };
        std::iter::once(s)
            .chain(self.slots.ancestors(s))
            .all(unbound)
            && self.order[s.index()].is_empty()
    }
    pub fn domain(&self, s: Slot) -> Option<usize> {
        self.base[s.index()].iter().find_map(|b| match b {
            Base::List(d, ..) => Some(*d),
            Base::Link(source) => self.domain(*source),
            _ => None,
        })
    }
    /// Where some lists have their items, if all of those are in one domain.
    pub fn picks(&self, s: Slot, rows: &[usize]) -> Option<(usize, Vec<usize>)> {
        let (domain, mut picks) = (self.domain(s)?, vec![]);
        for &r in rows {
            let mut from = s;
            while let Base::Link(source) = &self.base[from.index()][r] {
                from = *source
            }
            match &self.base[from.index()][r] {
                Base::List(d, _, range) if *d == domain => picks.extend(range.clone()),
                _ if matches!(self.value(s, r), Ok(V::List(items)) if !items.is_empty()) => {
                    return None;
                }
                _ => {}
            }
        }
        Some((domain, picks))
    }
    /// A copy of some rows. Lists in them become values.
    pub fn select(&self, rows: &[usize]) -> Self {
        let mut model = Self::new(self.slots, rows.len());
        for (s, _) in self.slots.iter() {
            let row = |&r: &usize| match &self.base[s.index()][r] {
                Base::List(..) | Base::Item(..) => {
                    self.below(s, r).map_or(Base::Unknown, Base::Value)
                }
                base => base.clone(),
            };
            model.base[s.index()] = rows.iter().map(row).collect()
        }
        model.order.clone_from(&self.order);
        model.pinned.clone_from(&self.pinned);
        model
    }
    pub fn values(&self, s: Slot, rows: &[usize]) -> Option<Vec<V>> {
        let values = rows.iter().map(|&r| self.value(s, r).ok());
        values.collect()
    }
    /// May its lists change without a copy of them elsewhere?
    pub fn private(&self) -> bool {
        !self.locked
    }
    /// A version which others show may not change on their rows.
    fn free(&self, s: Slot, rows: &[usize]) -> bool {
        let mut changed = vec![s];
        let mut k = 0;
        while k < changed.len() {
            for (t, _) in self.slots.iter() {
                let shows = |&r: &usize| matches!(self.base[t.index()][r], Base::Link(source) if self.related(source, changed[k]));
                let shown = rows.iter().any(shows) && !changed.contains(&t);
                if !shown {
                    continue;
                }
                if k == 0 {
                    return false;
                }
                changed.push(t)
            }
            k += 1
        }
        let whole = |&p: &Slot| p == s || self.slots.ancestors(p).any(|a| a == s);
        !self.pinned.iter().any(whole)
            && !(self.locked
                && changed
                    .iter()
                    .any(|&s| self.pinned.iter().any(|&p| self.related(s, p))))
    }
    /// The rows where nothing may stay below a value without fields, or
    /// None where the slot may not be written.
    pub fn writes(&self, s: Slot, rows: &[usize]) -> Option<Vec<usize>> {
        if rows.is_empty() || !self.free(s, rows) {
            return None;
        }
        let mut bare = vec![];
        for &r in rows {
            for parent in self.slots.ancestors(s) {
                let v = self.below(parent, r).ok()?;
                let list = v.kind() == Kinds::LIST && matches!(self.slots[s].step, Step::Index(_));
                let open = v.kind() == Kinds::RECORD || matches!(v, V::Missing) || list;
                if !open && !bare.contains(&r) {
                    bare.push(r)
                }
            }
        }
        Some(bare)
    }
    pub fn opens(&self, s: Slot, rows: &[usize]) -> bool {
        self.writes(s, rows).is_some_and(|bare| bare.is_empty())
    }
    fn publish(&mut self, mut s: Slot) {
        while !self.scope(s) {
            let parent = self.slots[s].parent;
            if !self.order[parent.index()].contains(&s) {
                self.order[parent.index()].push(s)
            }
            s = parent
        }
    }
    /// Replace every row.
    pub fn set(&mut self, s: Slot, base: Vec<Base>) {
        for d in self.slots.descendants(s) {
            self.base[d.index()].fill(Base::Inherit);
            self.order[d.index()].clear()
        }
        self.order[s.index()].clear();
        self.base[s.index()] = base;
        self.publish(s)
    }
    pub fn write(&mut self, s: Slot, rows: &[usize], values: Vec<V>) {
        if rows.is_empty() {
            return;
        }
        if rows.iter().copied().eq(0..self.rows) {
            self.set(s, values.into_iter().map(Base::Value).collect())
        } else {
            for r in 0..self.rows {
                self.base[s.index()][r] = self.below(s, r).map_or(Base::Unknown, Base::Value)
            }
            for (&r, v) in rows.iter().zip(values) {
                self.base[s.index()][r] = Base::Value(v);
                for d in self.slots.descendants(s) {
                    self.base[d.index()][r] = Base::Inherit
                }
            }
            self.publish(s)
        }
    }
    /// Show a source from now on. Other rows follow it until they are
    /// forwarded too. False where that is not allowed.
    pub fn forward(&mut self, target: Slot, source: Slot, rows: &[usize]) -> Option<()> {
        let all: Vec<_> = (0..self.rows).collect();
        let base = &self.base[target.index()];
        let open = |r: usize| matches!(base[r], Base::Open(s) if s == source);
        let follows = rows.iter().all(|&r| open(r));
        let later = follows
            || base
                .iter()
                .any(|b| matches!(b, Base::Link(_) | Base::Open(_)));
        let known = rows.iter().all(|&r| self.value(source, r).is_ok());
        if rows.is_empty() || !known || later && !follows || !later && !self.opens(target, &all) {
            return None;
        }
        if follows {
            for &r in rows {
                self.base[target.index()][r] = Base::Link(source);
                for d in self.slots.descendants(target) {
                    if !matches!(self.base[d.index()][r], Base::Inherit) {
                        self.base[d.index()][r] = Base::Unknown
                    }
                }
            }
            return Some(());
        }
        let row = |r| {
            if rows.contains(&r) {
                Base::Link(source)
            } else {
                Base::Open(source)
            }
        };
        self.set(target, all.into_iter().map(row).collect());
        Some(())
    }
    pub fn merge(
        &mut self,
        target: Slot,
        prior: Option<Slot>,
        value: Slot,
        rows: &[usize],
        handed: bool,
    ) -> Option<()> {
        let prior = match prior {
            Some(prior) => self.values(prior, rows)?,
            None => vec![V::Missing; rows.len()],
        };
        let pairs: Vec<_> = prior.into_iter().zip(self.values(value, rows)?).collect();
        let inside = self.slots.ancestors(target).any(|s| s == value);
        if inside || !self.opens(target, rows) {
            return None;
        }
        let fresh = self.base[target.index()]
            .iter()
            .all(|b| matches!(b, Base::Inherit))
            && self.order[target.index()].is_empty();
        let values = pairs
            .iter()
            .map(|(a, b)| a.merge(b.clone(), handed))
            .collect();
        self.write(target, rows, values);
        for r in 0..self.rows {
            match rows.iter().position(|&q| q == r) {
                Some(k)
                    if value.index() < target.index() && pairs[k].1.kind() != Kinds::MISSING =>
                {
                    let (a, b) = &pairs[k];
                    let records = a.kind() == Kinds::RECORD && b.kind() == Kinds::RECORD;
                    if (!records || a == b) && a.merge(b.clone(), handed).text() == b.text() {
                        self.base[target.index()][r] = Base::Link(value)
                    }
                }
                None if fresh => self.base[target.index()][r] = Base::Unknown,
                _ => {}
            }
        }
        Some(())
    }
}
