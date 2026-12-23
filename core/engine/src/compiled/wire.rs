use super::{Cell, Kinds};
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
                Some(len) => self.list(0..len, |json, i| json.cell(&v.element(i), encode)),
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
            Variable::Array(items) => self.list(items.borrow().iter(), write),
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
    pub fn change(&mut self, from: &Cell, to: &Cell) -> bool {
        if !from.is_record() || !to.is_record() {
            let changed = !from.equals(to);
            if changed {
                self.encoded(to)
            }
            return changed;
        }
        let shorter = to.any_field(|k, v| {
            v.kind().has(Kinds::NESTED) || {
                let prior = from.field(k);
                !matches!(prior, Cell::Missing) && prior.equals(v)
            }
        });
        if shorter || !to.any_field(|_, _| true) {
            let mut delta = Delta::new(self);
            delta.record(from, to);
            return delta.finish();
        }
        self.encoded(to);
        true
    }
}

pub(super) struct Delta<'j> {
    json: &'j mut Json,
    start: usize,
    set: usize,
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
        self.json.key(&self.path).encoded(v)
    }
    fn value(&mut self, from: &Cell, to: &Cell) {
        if from.is_record() && to.is_record() {
            return self.record(from, to);
        }
        if let (Some(a), Some(b)) = (from.list_len(), to.list_len()) {
            if a == b {
                let depth = self.path.len();
                for i in 0..a {
                    write!(self.path, "/{i}").expect("text");
                    self.value(&from.element(i), &to.element(i));
                    self.path.truncate(depth)
                }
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
        let pairs = from.pairs(to);
        let missing = |v: &Cell| matches!(v, Cell::Missing);
        let gone = pairs.iter().filter(|p| missing(&p.2));
        for (k, v, w) in gone.chain(pairs.iter().filter(|p| !missing(&p.2))) {
            self.field(k, v, w)
        }
    }
    pub fn finish(self) -> bool {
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
        set || !deleted.is_empty()
    }
}
