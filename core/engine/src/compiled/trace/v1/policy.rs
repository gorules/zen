use super::core::dot_to_ptr;
use super::rows::emit_packed;
use super::value::{from_variable, write_json, write_num, write_str, FastMap};
use super::Evaluation;
use smallvec::SmallVec;
use std::cell::Cell;
use std::sync::Arc;
use zen_expression::Variable;

const PACK_MIN: usize = 4;

thread_local! {
    static HINT: Cell<usize> = const { Cell::new(256) };
}

pub(crate) struct Execution {
    pub(crate) block: Arc<str>,
    pub(crate) policy: Option<Arc<str>>,
    pub(crate) member: Option<Arc<str>>,
    pub(crate) outcome: Outcome,
    pub(crate) writes: Vec<Write>,
    pub(crate) reads: Vec<Arc<str>>,
    pub(crate) operands: Vec<(Arc<str>, Variable)>,
}

pub(crate) struct Write {
    pub(crate) path: Arc<str>,
    pub(crate) value: Variable,
}

pub(crate) enum Outcome {
    Expression,
    Match(Vec<bool>),
    Assertion(Vec<bool>),
    Table {
        rows: Vec<(u32, Option<Arc<str>>)>,
        passes: Option<String>,
    },
}

impl Outcome {
    fn kind(&self) -> &'static str {
        match self {
            Outcome::Expression => "\"expression\"",
            Outcome::Match(_) => "\"match\"",
            Outcome::Assertion(_) => "\"assertion\"",
            Outcome::Table { .. } => "\"decisionTable\"",
        }
    }

    fn column(&self, out: &mut String) -> Option<&'static str> {
        match self {
            Outcome::Expression => None,
            Outcome::Match(arms) if arms.is_empty() => None,
            Outcome::Match(arms) => {
                bits(arms, out);
                Some("arms")
            }
            Outcome::Assertion(conditions) if conditions.is_empty() => None,
            Outcome::Assertion(conditions) => {
                bits(conditions, out);
                Some("conditions")
            }
            Outcome::Table { rows, .. } if rows.is_empty() => None,
            Outcome::Table { rows, .. } => {
                named(rows, out);
                Some("rows")
            }
        }
    }

    fn passes(&self) -> Option<&str> {
        match self {
            Outcome::Table { passes, .. } => passes.as_deref(),
            _ => None,
        }
    }
}

pub(crate) struct PolicyDocument<'d> {
    pub(crate) executions: &'d [Execution],
    pub(crate) evaluation: &'d Evaluation,
}

impl PolicyDocument<'_> {
    pub(crate) fn write(&self) -> String {
        let mut out = String::with_capacity(HINT.get());
        out.push_str("{\"version\":1,\"kind\":\"policy\",\"engine\":");
        write_str(crate::ENGINE_VERSION, &mut out);
        self.evaluation.write(&mut out);
        out.push_str(",\"executions\":[");
        let mut rest = self.executions;
        while let Some(lead) = rest.first() {
            if rest.len() < self.executions.len() {
                out.push(',');
            }
            let (end, coll) = match sweep(lead) {
                Some((coll, 0)) => (
                    rest.iter()
                        .enumerate()
                        .take_while(|(at, e)| {
                            e.block == lead.block
                                && e.policy == lead.policy
                                && sweep(e) == Some((coll, *at))
                        })
                        .count(),
                    coll,
                ),
                _ => (1, ""),
            };
            match end {
                1 => single(lead, &mut out),
                _ => run(&rest[..end], coll, &mut out),
            }
            rest = &rest[end..];
        }
        out.push_str("]}");
        HINT.set(out.len() + 64);
        out
    }
}

fn sweep(e: &Execution) -> Option<(&str, usize)> {
    let member = e.member.as_deref()?;
    let (coll, tail) = member.rsplit_once('.')?;
    if tail.is_empty()
        || !tail.bytes().all(|b| b.is_ascii_digit())
        || (tail.len() > 1 && tail.starts_with('0'))
    {
        return None;
    }
    Some((coll, tail.parse().ok()?))
}

fn pointer(dot: &str, out: &mut String) {
    if dot
        .bytes()
        .any(|b| b < 0x20 || matches!(b, b'"' | b'\\' | b'~' | b'/'))
    {
        return write_str(&dot_to_ptr(dot), out);
    }
    out.reserve(dot.len() + 3);
    out.push('"');
    if !dot.is_empty() {
        out.push('/');
        out.extend(dot.chars().map(|c| if c == '.' { '/' } else { c }));
    }
    out.push('"');
}

fn entry(key: &str, text: &str, out: &mut String) {
    out.push_str(",\"");
    out.push_str(key);
    out.push_str("\":");
    out.push_str(text);
}

fn head(e: &Execution, out: &mut String) {
    out.push_str("{\"block\":");
    write_str(&e.block, out);
    entry("kind", e.outcome.kind(), out);
}

fn single(e: &Execution, out: &mut String) {
    head(e, out);
    if let Some(member) = &e.member {
        out.push_str(",\"member\":");
        pointer(member, out);
    }
    if let Some(policy) = &e.policy {
        out.push_str(",\"policy\":");
        write_str(policy, out);
    }
    let mut text = String::new();
    if let Some(name) = e.outcome.column(&mut text) {
        entry(name, &text, out);
    }
    if !e.writes.is_empty() {
        out.push_str(",\"writes\":");
        writes(&e.writes, out);
    }
    for (name, write) in SHARED {
        text.clear();
        if write(e, &mut text) {
            entry(name, &text, out);
        }
    }
    out.push('}');
}

type Field = fn(&Execution, &mut String) -> bool;

const SHARED: [(&str, Field); 3] = [
    ("reads", |e, out| {
        if e.reads.is_empty() {
            return false;
        }
        list(e.reads.iter(), out, |read, text| pointer(read, text));
        true
    }),
    ("operands", |e, out| {
        if e.operands.is_empty() {
            return false;
        }
        operands(&e.operands, out);
        true
    }),
    ("passes", |e, out| match e.outcome.passes() {
        Some(passes) => {
            write_str(passes, out);
            true
        }
        None => false,
    }),
];

fn run(members: &[Execution], coll: &str, out: &mut String) {
    let lead = &members[0];
    head(lead, out);
    out.push_str(",\"members\":");
    pointer(coll, out);
    out.push_str(",\"count\":");
    out.push_str(itoa::Buffer::new().format(members.len()));
    if let Some(policy) = &lead.policy {
        out.push_str(",\"policy\":");
        write_str(policy, out);
    }
    let mut own: SmallVec<[String; 8]> = members.iter().map(|_| String::new()).collect();
    let mut column = Items::default();
    let mut name = None;
    for e in members {
        column.with(|text| {
            let start = text.len();
            name = e.outcome.column(text).or(name);
            if text.len() == start {
                text.push_str("null");
            }
        });
    }
    if let Some(name) = name {
        entry(name, &column.text(), out);
    }
    let lead_paths = || lead.writes.iter().map(|w| &w.path);
    let columned = !lead.writes.is_empty()
        && members.iter().all(|m| {
            m.writes.len() == lead.writes.len() && m.writes.iter().map(|w| &w.path).eq(lead_paths())
        });
    match columned {
        true => {
            out.push_str(",\"writes\":");
            write_columns(members, out);
        }
        false => {
            for (e, text) in members.iter().zip(own.iter_mut()) {
                if !e.writes.is_empty() {
                    text.push_str(",\"writes\":");
                    writes(&e.writes, text);
                }
            }
        }
    }
    let mut texts: SmallVec<[Option<String>; 8]> = SmallVec::new();
    for (key, write) in SHARED {
        texts.clear();
        texts.extend(members.iter().map(|e| {
            let mut text = String::new();
            write(e, &mut text).then_some(text)
        }));
        if texts.iter().all(|t| *t == texts[0]) {
            if let Some(text) = &texts[0] {
                entry(key, text, out);
            }
            continue;
        }
        for (text, slot) in texts.iter().zip(own.iter_mut()) {
            if let Some(text) = text {
                entry(key, text, slot);
            }
        }
    }
    if own.iter().any(|text| !text.is_empty()) {
        let mut items = Items::default();
        for text in &own {
            items.with(|item| {
                item.push('{');
                item.push_str(text.strip_prefix(',').unwrap_or(text));
                item.push('}');
            });
        }
        out.push_str(",\"perMember\":");
        items.write(out);
    }
    out.push('}');
}

fn write_columns(members: &[Execution], out: &mut String) {
    let lead = &members[0];
    let values = |at: usize| {
        let mut items = Items::default();
        for e in members {
            items.with(|text| put(&e.writes[at].value, text));
        }
        items.text()
    };
    if let [only] = lead.writes.as_slice() {
        out.push('{');
        pointer(&only.path, out);
        out.push(':');
        out.push_str(&values(0));
        out.push('}');
        return;
    }
    out.push('[');
    for (at, write) in lead.writes.iter().enumerate() {
        if at > 0 {
            out.push(',');
        }
        out.push_str("{\"path\":");
        pointer(&write.path, out);
        out.push_str(",\"values\":");
        out.push_str(&values(at));
        out.push('}');
    }
    out.push(']');
}

#[derive(Default)]
struct Items {
    buf: String,
    ends: SmallVec<[usize; 16]>,
}

impl Items {
    fn with(&mut self, write: impl FnOnce(&mut String)) {
        write(&mut self.buf);
        self.ends.push(self.buf.len());
    }

    fn item(&self, at: usize) -> &str {
        let start = match at {
            0 => 0,
            _ => self.ends[at - 1],
        };
        &self.buf[start..self.ends[at]]
    }

    fn packed(&self, out: &mut String) -> bool {
        let n = self.ends.len();
        if n < PACK_MIN {
            return false;
        }
        let mut firsts: SmallVec<[u32; 16]> = SmallVec::new();
        let mut index: FastMap<&str, u32> = FastMap::default();
        let at: SmallVec<[u32; 16]> = (0..n)
            .map(|i| {
                let text = self.item(i);
                let found = match n > 16 {
                    true => index.get(text).copied(),
                    false => firsts
                        .iter()
                        .position(|&f| self.item(f as usize) == text)
                        .map(|k| k as u32),
                };
                found.unwrap_or_else(|| {
                    firsts.push(i as u32);
                    let k = firsts.len() as u32 - 1;
                    if n > 16 {
                        index.insert(text, k);
                    }
                    k
                })
            })
            .collect();
        firsts.len() < n && emit_packed(&at, firsts.len(), |k| self.item(firsts[k] as usize), out)
    }

    fn write(&self, out: &mut String) {
        if self.packed(out) {
            return;
        }
        out.reserve(self.buf.len() + self.ends.len() + 1);
        out.push('[');
        for at in 0..self.ends.len() {
            if at > 0 {
                out.push(',');
            }
            out.push_str(self.item(at));
        }
        out.push(']');
    }

    fn text(&self) -> String {
        let mut out = String::with_capacity(self.buf.len() + self.ends.len() + 2);
        self.write(&mut out);
        out
    }
}

fn list<T>(
    items: impl ExactSizeIterator<Item = T>,
    out: &mut String,
    write: impl Fn(T, &mut String),
) {
    if items.len() >= PACK_MIN {
        let mut texts = Items::default();
        items.for_each(|item| texts.with(|text| write(item, text)));
        return texts.write(out);
    }
    out.push('[');
    for (at, item) in items.enumerate() {
        if at > 0 {
            out.push(',');
        }
        write(item, out);
    }
    out.push(']');
}

fn bits(values: &[bool], out: &mut String) {
    list(values.iter(), out, |value, text| {
        text.push_str(if *value { "true" } else { "false" })
    });
}

fn named(rows: &[(u32, Option<Arc<str>>)], out: &mut String) {
    list(rows.iter(), out, |(row, id), item| match id {
        Some(id) => {
            item.push_str("{\"index\":");
            item.push_str(itoa::Buffer::new().format(*row));
            item.push_str(",\"id\":");
            write_str(id, item);
            item.push('}');
        }
        None => item.push_str(itoa::Buffer::new().format(*row)),
    });
}

fn writes(writes: &[Write], out: &mut String) {
    if let [only] = writes {
        out.push('{');
        pointer(&only.path, out);
        out.push(':');
        put(&only.value, out);
        out.push('}');
        return;
    }
    list(writes.iter(), out, |w, item| {
        item.push_str("{\"path\":");
        pointer(&w.path, item);
        item.push_str(",\"value\":");
        put(&w.value, item);
        item.push('}');
    });
}

fn operands(operands: &[(Arc<str>, Variable)], out: &mut String) {
    let mut entries: SmallVec<[&(Arc<str>, Variable); 8]> = operands.iter().collect();
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    out.push('{');
    for (at, (path, value)) in entries.into_iter().enumerate() {
        if at > 0 {
            out.push(',');
        }
        pointer(path, out);
        out.push(':');
        put(value, out);
    }
    out.push('}');
}

fn put(v: &Variable, out: &mut String) {
    match v {
        Variable::Null => out.push_str("null"),
        Variable::Bool(true) => out.push_str("true"),
        Variable::Bool(false) => out.push_str("false"),
        Variable::Number(d) => write_num(d, out),
        Variable::String(s) => write_str(s, out),
        Variable::Array(items) => list(items.borrow().iter(), out, put),
        Variable::Object(map) => {
            let map = map.borrow();
            if map.iter().any(|(key, _)| key.starts_with('$')) {
                out.push_str("{\"$literal\":");
                write_json(&from_variable(v), out);
                out.push('}');
                return;
            }
            out.push('{');
            let mut entries: SmallVec<[(&str, &Variable); 8]> =
                map.iter().map(|(k, x)| (&**k, x)).collect();
            if map.shape().is_none() {
                entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
            }
            for (at, (key, item)) in entries.into_iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                write_str(key, out);
                out.push(':');
                put(item, out);
            }
            out.push('}');
        }
        Variable::Dynamic(d) => put(&Variable::from(d.to_value()), out),
    }
}
