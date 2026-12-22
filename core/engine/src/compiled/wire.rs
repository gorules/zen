use super::Cell;
use crate::Variable;
use rust_decimal::Decimal;
use smallvec::SmallVec;
use std::fmt::Write;

#[derive(Debug, Clone, Default)]
pub(super) struct Json(String);

impl std::ops::Deref for Json {
    type Target = String;
    fn deref(&self) -> &String {
        &self.0
    }
}
impl std::ops::DerefMut for Json {
    fn deref_mut(&mut self) -> &mut String {
        &mut self.0
    }
}

impl Json {
    pub fn escape(key: &str) -> String {
        key.replace('~', "~0").replace('/', "~1")
    }
    pub fn path(name: &str) -> String {
        format!("/{}", Self::escape(name).replace('.', "/"))
    }
    pub fn quoted(text: &str) -> Box<str> {
        let mut json = Self::default();
        json.string(text);
        json.0.into()
    }
    pub fn item(&mut self) -> &mut Self {
        if !matches!(self.0.as_bytes().last(), None | Some(b'[' | b'{')) {
            self.0.push(',')
        }
        self
    }
    pub fn key(&mut self, key: &str) -> &mut Self {
        self.item().string(key);
        self.0.push(':');
        self
    }
    pub fn string(&mut self, text: &str) {
        self.0.push('"');
        let escaped = |b: u8| (b < 0x20) | (b == b'"') | (b == b'\\');
        let any = text.bytes().fold(false, |any, b| any | escaped(b));
        let mut from = 0;
        for (i, b) in text.bytes().enumerate().filter(|_| any) {
            if !escaped(b) {
                continue;
            }
            self.0.push_str(&text[from..i]);
            from = i + 1;
            match b {
                b'"' => self.0.push_str("\\\""),
                b'\\' => self.0.push_str("\\\\"),
                0x08 => self.0.push_str("\\b"),
                b'\t' => self.0.push_str("\\t"),
                b'\n' => self.0.push_str("\\n"),
                0x0c => self.0.push_str("\\f"),
                b'\r' => self.0.push_str("\\r"),
                _ => write!(self.0, "\\u{b:04x}").expect("text"),
            }
        }
        self.0.push_str(&text[from..]);
        self.0.push('"');
    }
    pub fn integer(&mut self, n: u64) {
        self.digits(n, 0)
    }
    pub fn integers(&mut self, items: impl IntoIterator<Item = usize>) {
        self.list(items, |json, n| json.integer(n as u64))
    }
    fn digits(&mut self, mut n: u64, scale: usize) {
        let mut buffer = [0; 56];
        let mut at = buffer.len();
        let mut count = 0;
        while n > 0 || count <= scale {
            if scale > 0 && count == scale {
                at -= 1;
                buffer[at] = b'.'
            }
            at -= 1;
            buffer[at] = b'0' + (n % 10) as u8;
            n /= 10;
            count += 1
        }
        self.0.extend(buffer[at..].iter().map(|&b| char::from(b)))
    }
    fn number(&mut self, n: Decimal) {
        let mut scale = n.scale() as usize;
        match u64::try_from(n.mantissa().unsigned_abs()) {
            Ok(0) => self.0.push('0'),
            Ok(mut digits) if cfg!(feature = "arbitrary_precision") || scale == 0 => {
                while scale > 0 && digits % 10 == 0 {
                    digits /= 10;
                    scale -= 1
                }
                if n.is_sign_negative() {
                    self.0.push('-')
                }
                self.digits(digits, scale)
            }
            _ => match serde_json::to_string(&Variable::Number(n)) {
                Ok(text) => self.0.push_str(&text),
                Err(_) => self.0.push_str("null"),
            },
        }
    }

    pub fn list<T>(
        &mut self,
        items: impl IntoIterator<Item = T>,
        mut write: impl FnMut(&mut Self, T),
    ) {
        self.0.push('[');
        for item in items {
            write(self.item(), item)
        }
        self.0.push(']')
    }
    pub fn column<T>(
        &mut self,
        items: impl IntoIterator<Item = T>,
        mut write: impl FnMut(&mut Self, T),
    ) {
        let mut starts = SmallVec::<[usize; 32]>::new();
        let open = self.0.len();
        self.0.push('[');
        for item in items {
            self.item();
            starts.push(self.0.len());
            write(self, item)
        }
        let shorter = (starts.len() > 2).then(|| {
            let ends = starts.iter().skip(1).map(|next| next - 1);
            let ends = ends.chain([self.0.len()]);
            let values: SmallVec<[&str; 32]> = (starts.iter().zip(ends))
                .map(|(&start, end)| &self.0[start..end])
                .collect();
            Column(&values).shorten(self.0.len() + 1 - open)
        });
        match shorter.flatten() {
            Some(text) => {
                self.0.truncate(open);
                self.0.push_str(&text)
            }
            None => self.0.push(']'),
        }
    }

    pub fn value(&mut self, v: &Cell) {
        self.cell(v, false)
    }
    pub fn encoded(&mut self, v: &Cell) {
        self.cell(v, true)
    }
    fn cell(&mut self, v: &Cell, encode: bool) {
        match v {
            Cell::Missing | Cell::Null => self.0.push_str("null"),
            Cell::Bool(b) => self.0.push_str(if *b { "true" } else { "false" }),
            Cell::Number(n) => self.number(*n),
            Cell::Text(text) => self.string(text),
            Cell::String(text) => self.string(text),
            Cell::Owned(v) => self.variable(v, encode),
            v => match v.list_len() {
                Some(len) => {
                    let write = |json: &mut Self, i| json.cell(&v.element(i), encode);
                    match encode {
                        true => self.column(0..len, write),
                        false => self.list(0..len, write),
                    }
                }
                None => {
                    let fields = v.entries();
                    let fields = fields.iter().map(|(k, v)| (k.as_str(), v));
                    self.record(fields, encode, |json, v| json.cell(v, encode))
                }
            },
        }
    }
    fn variable(&mut self, v: &Variable, encode: bool) {
        let write = |json: &mut Self, v: &Variable| json.variable(v, encode);
        match v {
            Variable::Null => self.0.push_str("null"),
            Variable::Bool(b) => self.0.push_str(if *b { "true" } else { "false" }),
            Variable::Number(n) => self.number(*n),
            Variable::String(text) => self.string(text),
            Variable::Dynamic(d) => self.string(&d.to_string()),
            Variable::Array(items) => match encode {
                true => self.column(items.borrow().iter(), write),
                false => self.list(items.borrow().iter(), write),
            },
            Variable::Object(fields) => {
                let fields = fields.borrow();
                let mut sorted: SmallVec<[(&str, &Variable); 16]> =
                    fields.iter().map(|(k, v)| (k.as_str(), v)).collect();
                sorted.sort_unstable_by_key(|(k, _)| *k);
                self.record(sorted.into_iter(), encode, write)
            }
        }
    }
    fn record<'k, V>(
        &mut self,
        fields: impl Iterator<Item = (&'k str, V)> + Clone,
        encode: bool,
        mut write: impl FnMut(&mut Self, V),
    ) {
        let literal = encode && fields.clone().any(|(k, _)| k.starts_with('$'));
        if literal {
            self.0.push_str("{\"$literal\":")
        }
        self.0.push('{');
        for (k, v) in fields {
            write(self.key(k), v)
        }
        self.0.push_str(if literal { "}}" } else { "}" })
    }
    pub fn literal(&mut self, v: &Cell) {
        let marked = v.is_record() && v.entries().iter().any(|(k, _)| k.starts_with('$'));
        if marked {
            self.0.push_str("{\"$literal\":")
        }
        self.value(v);
        if marked {
            self.0.push('}')
        }
    }
    pub fn exceeds(&mut self, v: &Cell, limit: usize) -> bool {
        let start = self.0.len();
        let over = if v.is_record() {
            let mut marked = false;
            self.0.push('{');
            v.any_field(|k, v| {
                marked |= k.starts_with('$');
                self.key(k).encoded(v);
                self.0.len() - start >= limit
            }) || self.0.len() - start + if marked { 14 } else { 1 } > limit
        } else {
            self.encoded(v);
            self.0.len() - start > limit
        };
        self.0.truncate(start);
        over
    }

    pub fn change(&mut self, from: &Cell, to: &Cell) -> bool {
        if !from.is_record() || !to.is_record() {
            let changed = !from.equals(to);
            if changed {
                self.encoded(to)
            }
            return changed;
        }
        let fields = to.entries();
        let shorter = fields.iter().any(|(k, v)| {
            v.is_record() || v.list_len().is_some() || {
                let prior = from.field(k);
                !matches!(prior, Cell::Missing) && prior.equals(v)
            }
        });
        let start = self.0.len();
        if fields.is_empty() || shorter {
            let mut delta = Delta::new(self);
            delta.record(from, to);
            if delta.finish().is_none() {
                self.0.truncate(start);
                return false;
            }
            if self.exceeds(to, self.0.len() - start) {
                return true;
            }
            self.0.truncate(start)
        }
        self.encoded(to);
        true
    }
}

pub(super) struct Delta<'j> {
    json: &'j mut Json,
    start: usize,
    set: usize,
    shared: usize,
    listed: bool,
    path: String,
    deleted: Vec<String>,
}
impl<'j> Delta<'j> {
    pub fn new(json: &'j mut Json) -> Self {
        let start = json.len();
        json.push_str("{\"$set\":{");
        Self {
            set: json.len(),
            json,
            start,
            shared: 0,
            listed: false,
            path: String::new(),
            deleted: vec![],
        }
    }
    pub fn field(&mut self, key: &str, from: &Cell, to: &Cell) {
        let depth = self.path.len();
        self.path.push('/');
        if key.contains(['~', '/']) {
            self.path.push_str(&Json::escape(key))
        } else {
            self.path.push_str(key)
        }
        match (from, to) {
            (Cell::Missing, Cell::Missing) => {}
            (_, Cell::Missing) => self.deleted.push(self.path.clone()),
            (Cell::Missing, to) if to.is_record() && to.entries().len() == 1 => {
                self.record(&Cell::EmptyRecord, to)
            }
            (Cell::Missing, to) => self.write(to),
            _ => self.value(from, to),
        }
        self.path.truncate(depth)
    }
    fn write(&mut self, v: &Cell) {
        self.json.key(&self.path);
        let start = self.json.len();
        self.json.encoded(v);
        if !self.listed {
            self.shared += self.json.len() - start
        }
    }
    fn value(&mut self, from: &Cell, to: &Cell) {
        if from.is_record() && to.is_record() {
            return self.record(from, to);
        }
        if let (Some(a), Some(b)) = (from.list_len(), to.list_len()) {
            if a == b {
                let depth = self.path.len();
                let listed = std::mem::replace(&mut self.listed, true);
                for i in 0..a {
                    write!(self.path, "/{i}").expect("text");
                    self.value(&from.element(i), &to.element(i));
                    self.path.truncate(depth)
                }
                self.listed = listed;
                return;
            }
        }
        if !from.equals(to) {
            self.write(to)
        }
    }
    fn record(&mut self, from: &Cell, to: &Cell) {
        if from.same_source(to) {
            return;
        }
        let fields = to.entries();
        for (k, v) in &from.entries() {
            if fields.binary_search_by(|(f, _)| f.cmp(k)).is_err() {
                self.field(k, v, &Cell::Missing)
            }
        }
        for (k, v) in &fields {
            self.field(k, &from.field(k), v)
        }
    }
    pub fn finish(self) -> Option<usize> {
        let Self { json, deleted, .. } = self;
        let set = json.len() > self.set;
        if set {
            json.push('}')
        } else {
            json.truncate(self.start + 1)
        }
        if !deleted.is_empty() {
            json.key("$delete")
                .list(&deleted, |json, path| json.string(path))
        }
        json.push('}');
        (set || !deleted.is_empty()).then_some(self.shared)
    }
}

struct Members<'t>(&'t str);
impl<'t> Members<'t> {
    fn take(&mut self) -> &'t str {
        let bytes = self.0.as_bytes();
        let (mut depth, mut quoted, mut i) = (0, false, 0);
        while let Some(&b) = bytes.get(i) {
            match b {
                b'\\' if quoted => i += 1,
                b'"' => quoted = !quoted,
                _ if quoted => {}
                b'{' | b'[' => depth += 1,
                b',' | b':' | b'}' | b']' if depth == 0 => break,
                b'}' | b']' => depth -= 1,
                _ => {}
            }
            i += 1
        }
        let (value, rest) = self.0.split_at(i);
        self.0 = rest;
        value
    }
}
impl<'t> Iterator for Members<'t> {
    type Item = (&'t str, &'t str);
    fn next(&mut self) -> Option<Self::Item> {
        self.0 = self.0.strip_prefix(['{', ','])?;
        let key = self.take();
        self.0 = self.0.strip_prefix(':')?;
        Some((key, self.take()))
    }
}

struct Column<'c, 't>(&'c [&'t str]);
impl Column<'_, '_> {
    fn list_size(items: impl Iterator<Item = usize>) -> usize {
        items.map(|n| n + 1).sum::<usize>().max(1) + 1
    }
    fn offset(start: i64, step: i64, i: usize) -> Option<i64> {
        i64::try_from(i128::from(start) + i as i128 * i128::from(step)).ok()
    }
    fn number(text: &str) -> bool {
        text.starts_with(|c: char| c == '-' || c.is_ascii_digit())
    }
    fn integer(text: &str) -> Option<i64> {
        Self::number(text).then(|| text.parse().ok())?
    }
    fn step(a: &str, b: &str) -> Option<i64> {
        Self::integer(b)?.checked_sub(Self::integer(a)?)
    }
    fn follows(start: &str, step: Option<i64>, i: usize, value: &str) -> bool {
        match step.zip(Self::integer(start)) {
            None => value == start,
            Some((step, start)) => {
                let value = Self::integer(value);
                value.is_some() && value == Self::offset(start, step, i)
            }
        }
    }
    fn aligned(mut a: &str, mut b: &str) -> bool {
        let digits = |c: char| c.is_ascii_digit() || c == '-';
        while a != b {
            let same = a.bytes().zip(b.bytes()).take_while(|(a, b)| a == b);
            let Some((before, rest)) = b.split_at_checked(same.count()) else {
                return false;
            };
            if !before.trim_end_matches(digits).ends_with(':') {
                return false;
            }
            a = a[before.len()..].trim_start_matches(digits);
            b = rest.trim_start_matches(digits)
        }
        true
    }
    fn sequence(values: &[&str]) -> Option<(usize, String)> {
        if !values[0].starts_with('{') || !values[1].starts_with('{') {
            return None;
        }
        if !Self::aligned(values[0], values[1]) {
            return None;
        }
        let mut next = Members(values[1]);
        let mut fields = SmallVec::<[_; 8]>::new();
        for (key, start) in Members(values[0]) {
            let (_, other) = next.next().filter(|(k, _)| *k == key)?;
            let step = match start == other {
                true => None,
                false => Some(Self::step(start, other)?),
            };
            fields.push((key, start, step))
        }
        if next.next().is_some() {
            return None;
        }
        let follows = |(i, value): &(usize, &&str)| {
            let mut members = Members(value);
            value.starts_with('{')
                && fields.iter().all(|&(key, start, step)| {
                    let field = members.next().filter(|(k, _)| *k == key);
                    field.is_some_and(|(_, v)| Self::follows(start, step, *i, v))
                })
                && members.next().is_none()
        };
        let len = values.iter().enumerate().take_while(follows).count();
        (len > 2).then(|| {
            let mut steps = Json::default();
            steps.push('{');
            for (key, _, step) in fields {
                if let Some(step) = step {
                    write!(steps.item(), "{key}:{step}").expect("text")
                }
            }
            steps.push('}');
            (len, steps.0)
        })
    }
    fn run(values: &[&str]) -> (usize, Option<String>) {
        let same = values.iter().take_while(|v| **v == values[0]).count();
        if same > 1 || values.len() < 3 {
            return (same, None);
        }
        if let Some((len, step)) = Self::sequence(values) {
            return (len, Some(step));
        }
        if let Some(step) = Self::step(values[0], values[1]) {
            let follows = |(i, v): &(usize, &&str)| Self::follows(values[0], Some(step), *i, v);
            let len = values.iter().enumerate().take_while(follows).count();
            if len > 2 {
                return (len, Some(step.to_string()));
            }
        }
        (1, None)
    }
    fn shorten(&self, mut size: usize) -> Option<String> {
        let values = self.0;
        let mut runs = SmallVec::<[_; 32]>::new();
        let mut at = 0;
        while at < values.len() {
            let (len, step) = Self::run(&values[at..]);
            let tail = match step {
                _ if len == 1 => String::new(),
                None => format!(",{len}"),
                Some(step) => format!(",{len},{step}"),
            };
            runs.push((at, tail));
            at += len
        }
        let mut unique = SmallVec::<[&str; 32]>::new();
        let mut picks = SmallVec::<[usize; 32]>::new();
        for v in values {
            picks.push(unique.iter().position(|u| u == v).unwrap_or_else(|| {
                unique.push(v);
                unique.len() - 1
            }));
            if unique.len() > 128 {
                break;
            }
        }
        let mut best = None;
        if runs.len() < values.len() {
            let entries = runs
                .iter()
                .map(|(at, tail)| values[*at].len() + tail.len() + 2);
            let bytes = 10 + Self::list_size(entries);
            if bytes + 4 < size {
                (size, best) = (bytes, Some(true))
            }
        }
        if picks.len() == values.len()
            && unique.len() < values.len()
            && (unique.len() < 10 || !Self::number(values[0]))
        {
            let digits = |i: &usize| i.checked_ilog10().unwrap_or(0) as usize + 1;
            let bytes = 16
                + Self::list_size(unique.iter().map(|v| v.len()))
                + Self::list_size(picks.iter().map(digits));
            if bytes + 4 < size {
                best = Some(false)
            }
        }
        let mut json = Json::default();
        json.push('{');
        if best? {
            let run = |json: &mut Json, (at, tail): (usize, String)| {
                write!(json, "[{}{tail}]", values[at]).expect("text")
            };
            json.key("$runs").list(runs, run)
        } else {
            json.key("$pick").list(unique, |json, v| json.push_str(v));
            json.key("at").integers(picks)
        }
        json.push('}');
        Some(json.0)
    }
}
