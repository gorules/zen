use crate::Variable;
use serde::ser::{SerializeMap, SerializeStruct};
use serde::{Serialize, Serializer};
use zen_types::symbol::Text;

const RAW: &str = "$serde_json::private::RawValue";

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Json<'a> {
    size: usize,
    kind: Kind<'a>,
}
#[derive(Debug, Clone, PartialEq)]
enum Kind<'a> {
    Raw(Text<'a>),
    Text(Text<'a>),
    Array(Vec<Json<'a>>),
    Object(Vec<(Text<'a>, Json<'a>)>),
}

impl Serialize for Json<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match &self.kind {
            Kind::Raw(text) => {
                let mut raw = s.serialize_struct(RAW, 1)?;
                raw.serialize_field(RAW, text.as_str())?;
                raw.end()
            }
            Kind::Text(text) => s.serialize_str(text),
            Kind::Array(items) => s.collect_seq(items),
            Kind::Object(fields) => {
                let mut map = s.serialize_map(Some(fields.len()))?;
                for (key, value) in fields {
                    map.serialize_entry(key.as_str(), value)?
                }
                map.end()
            }
        }
    }
}

impl<'a> From<&'a str> for Json<'a> {
    fn from(v: &'a str) -> Self {
        Self::text(Text::borrowed(v))
    }
}
impl From<String> for Json<'_> {
    fn from(v: String) -> Self {
        Self::text(v.into())
    }
}
impl From<bool> for Json<'_> {
    fn from(v: bool) -> Self {
        Self::raw(if v { "true" } else { "false" })
    }
}
macro_rules! integers {
    ($($t:ty),*) => {
        $(impl From<$t> for Json<'_> {
            fn from(v: $t) -> Self {
                Self::rendered(v.to_string())
            }
        })*
    };
}
integers!(usize, u64, i64);
impl<'a, T: Into<Json<'a>>> From<Vec<T>> for Json<'a> {
    fn from(items: Vec<T>) -> Self {
        let items: Vec<Self> = items.into_iter().map(Into::into).collect();
        Self {
            size: Self::list_size(items.iter().map(|v| v.size)),
            kind: Kind::Array(items),
        }
    }
}
impl<'a> From<Fields<'a>> for Json<'a> {
    fn from(Fields(fields): Fields<'a>) -> Self {
        Self {
            size: Self::list_size(fields.iter().map(|(k, v)| Self::text_size(k) + 1 + v.size)),
            kind: Kind::Object(fields),
        }
    }
}

impl<'a> Json<'a> {
    fn list_size(items: impl Iterator<Item = usize>) -> usize {
        items.map(|n| n + 1).sum::<usize>().max(1) + 1
    }
    fn text_size(text: &str) -> usize {
        let escapes = text.bytes().map(|b| match b {
            b'"' | b'\\' | 0x08 | 0x09 | 0x0a | 0x0c | 0x0d => 1,
            0..=0x1f => 5,
            _ => 0,
        });
        2 + text.len() + escapes.sum::<usize>()
    }
    fn offset(start: i64, step: i64, i: usize) -> Option<i64> {
        i64::try_from(i128::from(start) + i as i128 * i128::from(step)).ok()
    }
    pub fn escape(key: &str) -> String {
        key.replace('~', "~0").replace('/', "~1")
    }
    pub fn path(name: &str) -> String {
        format!("/{}", Self::escape(name).replace('.', "/"))
    }
    pub fn null() -> Self {
        Self::raw("null")
    }
    pub fn raw(text: &'a str) -> Self {
        Self {
            size: text.len(),
            kind: Kind::Raw(Text::borrowed(text)),
        }
    }
    fn rendered(text: String) -> Self {
        Self {
            size: text.len(),
            kind: Kind::Raw(text.into()),
        }
    }
    fn text(text: Text<'a>) -> Self {
        Self {
            size: Self::text_size(&text),
            kind: Kind::Text(text),
        }
    }
    pub fn fragment(&self) -> Box<str> {
        serde_json::to_string(self)
            .expect("trace fragment")
            .into_boxed_str()
    }
    pub fn size(&self) -> usize {
        self.size
    }
    pub fn is_null(&self) -> bool {
        matches!(&self.kind, Kind::Raw(v) if v.as_str() == "null")
    }
    fn integer(&self) -> Option<i64> {
        match &self.kind {
            Kind::Raw(v) => v.parse().ok(),
            _ => None,
        }
    }
    fn is_number(&self) -> bool {
        matches!(&self.kind, Kind::Raw(v) if v.starts_with(|c: char| c == '-' || c.is_ascii_digit()))
    }

    pub fn value(v: &Variable) -> Self {
        Self::variable(v, false)
    }
    pub fn encoded(v: &Variable) -> Self {
        Self::variable(v, true)
    }
    fn variable(v: &Variable, encode: bool) -> Self {
        match v {
            Variable::Null => Self::null(),
            Variable::Bool(b) => (*b).into(),
            Variable::Number(_) => {
                Self::rendered(serde_json::to_string(v).unwrap_or_else(|_| "null".into()))
            }
            Variable::String(s) => Self::text(s.clone()),
            Variable::Dynamic(d) => d.to_string().into(),
            Variable::Array(items) => {
                let items: Vec<_> = items
                    .borrow()
                    .iter()
                    .map(|v| Self::variable(v, encode))
                    .collect();
                if encode {
                    Self::column(items)
                } else {
                    items.into()
                }
            }
            Variable::Object(o) => {
                let mut fields: Vec<_> = o
                    .borrow()
                    .iter()
                    .map(|(k, v)| (k.clone(), Self::variable(v, encode)))
                    .collect();
                fields.sort_unstable_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
                let object = Fields(fields).into();
                if encode {
                    Self::literal(object)
                } else {
                    object
                }
            }
        }
    }
    pub fn literal(self) -> Self {
        match &self.kind {
            Kind::Object(fields) if fields.iter().any(|(k, _)| k.starts_with('$')) => {
                Fields::default().with("$literal", self).into()
            }
            _ => self,
        }
    }

    pub fn output(input: &Variable, output: &Variable) -> Self {
        let whole = Self::encoded(output);
        if !input.is_object() || !output.is_object() {
            return whole;
        }
        let mut set = Fields::default();
        let mut deleted = Vec::new();
        set.diff("", input, output, &mut deleted);
        let mut delta = Fields::default();
        if !set.is_empty() {
            delta.set("$set", set)
        }
        if !deleted.is_empty() {
            delta.set("$delete", deleted)
        }
        if delta.is_empty() {
            return whole;
        }
        let delta = Self::from(delta);
        if delta.size < whole.size {
            delta
        } else {
            whole
        }
    }

    fn sequence(values: &[Self]) -> Option<(usize, Self)> {
        let (Kind::Object(a), Kind::Object(b)) = (&values[0].kind, &values[1].kind) else {
            return None;
        };
        if a.len() != b.len() {
            return None;
        }
        let mut steps = Vec::with_capacity(a.len());
        for ((key, start), (other, next)) in a.iter().zip(b) {
            if key != other {
                return None;
            }
            steps.push(if start == next {
                None
            } else {
                let start = start.integer()?;
                Some((start, next.integer()?.checked_sub(start)?))
            })
        }
        let follows = |i: usize, value: &Self| {
            let Kind::Object(v) = &value.kind else {
                return false;
            };
            v.len() == a.len()
                && v.iter()
                    .zip(a)
                    .zip(&steps)
                    .all(|(((key, v), (k, start)), step)| {
                        key == k
                            && match step {
                                None => v == start,
                                Some((start, step)) => {
                                    v.integer() == Self::offset(*start, *step, i)
                                }
                            }
                    })
        };
        let len = values
            .iter()
            .enumerate()
            .take_while(|(i, v)| follows(*i, v))
            .count();
        (len > 2).then(|| {
            let steps = a.iter().zip(&steps).filter_map(|((key, _), step)| {
                step.map(|(_, step)| (key.clone(), Self::from(step)))
            });
            (len, Fields(steps.collect()).into())
        })
    }
    fn run(values: &[Self]) -> (usize, Option<Self>) {
        let n = values.iter().take_while(|v| **v == values[0]).count();
        if n > 1 || values.len() < 3 {
            return (n, None);
        }
        if let Some((len, step)) = Self::sequence(values) {
            return (len, Some(step));
        }
        let step = values[0].integer().zip(values[1].integer());
        if let Some((start, step)) = step.and_then(|(x, y)| Some((x, y.checked_sub(x)?))) {
            let len = values
                .iter()
                .enumerate()
                .take_while(|(i, v)| {
                    v.integer().is_some() && v.integer() == Self::offset(start, step, *i)
                })
                .count();
            if len > 2 {
                return (len, Some(step.into()));
            }
        }
        (1, None)
    }
    pub fn column(mut values: Vec<Self>) -> Self {
        if values.len() < 3 {
            return values.into();
        }
        let mut runs = Vec::new();
        let mut at = 0;
        while at < values.len() {
            let (len, step) = Self::run(&values[at..]);
            let mut tail = Vec::new();
            if len > 1 {
                tail.push(Self::from(len));
                tail.extend(step)
            }
            runs.push((at, tail));
            at += len
        }
        let mut unique = Vec::new();
        let mut picks = Vec::with_capacity(values.len());
        for (i, v) in values.iter().enumerate() {
            picks.push(
                unique
                    .iter()
                    .position(|&k| values[k] == *v)
                    .unwrap_or_else(|| {
                        unique.push(i);
                        unique.len() - 1
                    }),
            );
            if unique.len() > 128 {
                break;
            }
        }
        let mut size = Self::list_size(values.iter().map(|v| v.size));
        let mut best = 0;
        if runs.len() < values.len() {
            let bytes = 10
                + Self::list_size(runs.iter().map(|(at, tail)| {
                    Self::list_size(std::iter::once(&values[*at]).chain(tail).map(|v| v.size))
                }));
            if bytes + 4 < size {
                (size, best) = (bytes, 1)
            }
        }
        if picks.len() == values.len()
            && unique.len() < values.len()
            && (unique.len() < 10 || !values[0].is_number())
        {
            let digits = |i: &usize| i.checked_ilog10().unwrap_or(0) as usize + 1;
            let bytes = 16
                + Self::list_size(unique.iter().map(|&i| values[i].size))
                + Self::list_size(picks.iter().map(digits));
            if bytes + 4 < size {
                best = 2
            }
        }
        let mut take = |i: usize| std::mem::replace(&mut values[i], Self::null());
        match best {
            1 => {
                let runs = runs.into_iter().map(|(at, mut tail)| {
                    tail.insert(0, take(at));
                    tail
                });
                let runs: Vec<_> = runs.collect();
                Fields::default().with("$runs", runs).into()
            }
            2 => {
                let unique: Vec<_> = unique.into_iter().map(take).collect();
                Fields::default()
                    .with("$pick", unique)
                    .with("at", picks)
                    .into()
            }
            _ => values.into(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct Fields<'a>(Vec<(Text<'a>, Json<'a>)>);
impl<'a> Fields<'a> {
    pub fn set(&mut self, key: &'a str, value: impl Into<Json<'a>>) {
        self.insert(Text::borrowed(key), value)
    }
    pub fn insert(&mut self, key: Text<'a>, value: impl Into<Json<'a>>) {
        let value = value.into();
        match self.find(&key) {
            Ok(i) => self.0[i].1 = value,
            Err(i) => self.0.insert(i, (key, value)),
        }
    }
    pub fn with(mut self, key: &'a str, value: impl Into<Json<'a>>) -> Self {
        self.set(key, value);
        self
    }
    pub fn take(&mut self, key: &str) -> Option<Json<'a>> {
        self.find(key).ok().map(|i| self.0.remove(i).1)
    }
    pub fn shorten(&mut self, key: &str, value: Json<'a>) {
        if let Ok(i) = self.find(key) {
            if value.size < self.0[i].1.size {
                self.0[i].1 = value
            }
        }
    }
    pub fn contains(&self, key: &str) -> bool {
        self.find(key).is_ok()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    fn diff(&mut self, path: &str, from: &Variable, to: &Variable, deleted: &mut Vec<String>) {
        if from == to {
            return;
        }
        let next = |k: &str| format!("{path}/{}", Json::escape(k));
        match (from, to) {
            (Variable::Object(a), Variable::Object(b)) => {
                let (a, b) = (a.borrow(), b.borrow());
                let mut gone: Vec<_> = a.keys().filter(|k| !b.contains_key(k)).collect();
                gone.sort_unstable_by_key(|k| k.as_str());
                deleted.extend(gone.into_iter().map(|k| next(k)));
                let mut fields: Vec<_> = b.iter().collect();
                fields.sort_unstable_by_key(|(k, _)| k.as_str());
                for (k, v) in fields {
                    match a.get(k) {
                        Some(old) => self.diff(&next(k), old, v, deleted),
                        None if v.as_object().is_some_and(|o| o.borrow().len() == 1) => {
                            self.diff(&next(k), &Variable::empty_object(), v, deleted)
                        }
                        None => self.insert(next(k).into(), Json::encoded(v)),
                    }
                }
            }
            (Variable::Array(a), Variable::Array(b)) if a.borrow().len() == b.borrow().len() => {
                for (i, (a, b)) in a.borrow().iter().zip(b.borrow().iter()).enumerate() {
                    self.diff(&format!("{path}/{i}"), a, b, deleted)
                }
            }
            _ => self.insert(path.to_owned().into(), Json::encoded(to)),
        }
    }
    fn find(&self, key: &str) -> Result<usize, usize> {
        self.0.binary_search_by(|(k, _)| k.as_str().cmp(key))
    }
}
