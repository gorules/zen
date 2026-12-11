use super::core::dot_to_ptr;
use super::native::veq;
use super::rows::emit_packed;
use super::value::{from_variable, write_json, write_num, write_str, FastMap};
use super::Evaluation;
use crate::compiled::policy::artifact::Property;
use crate::workspace::types::{BlockExecution, BlockTrace, ConditionTrace, WriteTrace};
use smallvec::SmallVec;
use std::borrow::Cow;
use std::cell::Cell;
use std::sync::Arc;
use zen_expression::Variable;

const PACK_MIN: usize = 4;

const FIELDS: [&str; 9] = [
    "arms",
    "conditions",
    "rows",
    "writes",
    "writesAbsent",
    "reads",
    "readsAbsent",
    "operandsAbsent",
    "details",
];

const COLUMNS: [&str; 3] = ["arms", "conditions", "rows"];

thread_local! {
    static HINT: Cell<usize> = const { Cell::new(256) };
}

pub(crate) struct PolicyDocument<'d> {
    pub(crate) executions: &'d [BlockExecution],
    pub(crate) collection: &'d dyn Fn(&str) -> Option<usize>,
    pub(crate) evaluation: &'d Evaluation,
}

type Fields = SmallVec<[(&'static str, u32, u32); 6]>;

fn sweep(e: &BlockExecution) -> Option<(&str, usize)> {
    let member = e.instance_path.as_deref()?;
    let (coll, tail) = member.rsplit_once('.')?;
    if tail.is_empty()
        || !tail.bytes().all(|b| b.is_ascii_digit())
        || (tail.len() > 1 && tail.starts_with('0'))
    {
        return None;
    }
    Some((coll, tail.parse().ok()?))
}

fn same_head(a: &BlockExecution, b: &BlockExecution) -> bool {
    a.block_id == b.block_id && a.policy_path == b.policy_path
}

struct Sink<'b> {
    text: &'b mut String,
    fields: Option<&'b mut Fields>,
}

impl Sink<'_> {
    fn field(&mut self, name: &'static str, write: impl FnOnce(&mut String)) {
        self.part(name, |text| {
            write(text);
            true
        });
    }

    fn part(&mut self, name: &'static str, write: impl FnOnce(&mut String) -> bool) {
        let before = self.text.len();
        if self.fields.is_none() {
            self.text.push_str(",\"");
            self.text.push_str(name);
            self.text.push_str("\":");
        }
        let start = self.text.len();
        if !write(self.text) {
            return self.text.truncate(before);
        }
        if let Some(fields) = self.fields.as_mut() {
            fields.push((name, start as u32, self.text.len() as u32));
        }
    }

    fn flag(&mut self, name: &'static str, absent: bool, default: bool) {
        if absent != default {
            self.field(name, |text| {
                text.push_str(if absent { "true" } else { "false" })
            });
        }
    }
}

#[derive(Clone, Copy)]
struct Absent {
    writes: bool,
    reads: bool,
    operands: bool,
}

impl Absent {
    fn of(executions: &[BlockExecution]) -> Self {
        let n = executions.len();
        let most = |missing: usize| missing >= 2 && missing * 2 > n;
        Self {
            writes: most(executions.iter().filter(|e| e.writes.is_empty()).count()),
            reads: most(executions.iter().filter(|e| e.reads.is_empty()).count()),
            operands: most(
                executions
                    .iter()
                    .filter(|e| e.operand_values.is_empty())
                    .count(),
            ),
        }
    }

    fn any(self) -> bool {
        self.writes || self.reads || self.operands
    }
}

impl PolicyDocument<'_> {
    pub(crate) fn pointer(path: &str) -> Arc<str> {
        let mut out = String::new();
        pointer(path, &mut out);
        out.into()
    }

    pub(crate) fn write<'p>(
        &self,
        properties: impl Iterator<Item = (&'p Property, Variable)>,
    ) -> String {
        let mut out = String::with_capacity(HINT.get());
        out.push_str("{\"version\":1,\"kind\":\"policy\",\"engine\":");
        write_str(crate::ENGINE_VERSION, &mut out);
        self.evaluation.write(&mut out);
        let def = Absent::of(self.executions);
        if def.any() {
            out.push_str(",\"requires\":[\"absent-default\"],\"absent\":[");
            let mut first = true;
            for (name, on) in [
                ("writes", def.writes),
                ("reads", def.reads),
                ("operands", def.operands),
            ] {
                if on {
                    if !first {
                        out.push(',');
                    }
                    first = false;
                    write_str(name, &mut out);
                }
            }
            out.push(']');
        }
        out.push_str(",\"executions\":[");
        let counted = self.executions.iter().any(|e| !e.writes.is_empty());
        let mut rest = self.executions;
        while let Some(first) = rest.first() {
            if rest.len() < self.executions.len() {
                out.push(',');
            }
            let coll = match sweep(first) {
                Some((coll, 0)) => coll,
                _ => "",
            };
            let end = match coll.is_empty() {
                true => 1,
                false => rest
                    .iter()
                    .enumerate()
                    .take_while(|(at, e)| same_head(e, first) && sweep(e) == Some((coll, *at)))
                    .count(),
            };
            if end < 2 {
                single(first, def, &mut out);
                rest = &rest[1..];
                continue;
            }
            let count = match counted {
                true => None,
                false => (self.collection)(coll),
            };
            run(&rest[..end], def, coll, count, &mut out);
            rest = &rest[end..];
        }
        out.push(']');
        match counted {
            false => {
                let mut open = false;
                for (property, value) in properties {
                    out.push_str(match open {
                        true => ",",
                        false => ",\"properties\":{\"set\":{",
                    });
                    open = true;
                    out.push_str(&property.pointer);
                    out.push(':');
                    put(&value, &mut out);
                }
                if open {
                    out.push_str("}}");
                }
            }
            true => {
                let owned: SmallVec<[(&Property, Variable); 8]> = properties.collect();
                let entries: SmallVec<[(&Arc<str>, &Variable); 8]> =
                    owned.iter().map(|(p, value)| (&p.path, value)).collect();
                out.push_str(",\"properties\":{\"verbatim\":");
                map(&entries, &mut out);
                out.push('}');
            }
        }
        out.push('}');
        HINT.set(out.len() + 64);
        out
    }
}

fn pointer(dot: &str, out: &mut String) {
    let mut dots = 0usize;
    let mut plain = true;
    for b in dot.bytes() {
        plain &= !(b < 0x20 || matches!(b, b'"' | b'\\' | b'~' | b'/'));
        dots += (b == b'.') as usize;
    }
    if !plain {
        return write_str(&dot_to_ptr(dot), out);
    }
    out.reserve(dot.len() + 3);
    out.push('"');
    if !dot.is_empty() {
        out.push('/');
    }
    match dots {
        0 => out.push_str(dot),
        _ => {
            for (at, segment) in dot.split('.').enumerate() {
                if at > 0 {
                    out.push('/');
                }
                out.push_str(segment);
            }
        }
    }
    out.push('"');
}

fn head(e: &BlockExecution, out: &mut String) {
    out.push_str("{\"block\":");
    write_str(&e.block_id, out);
}

fn single(e: &BlockExecution, def: Absent, out: &mut String) {
    head(e, out);
    entry("kind", kind(e), out);
    if let Some(member) = &e.instance_path {
        out.push_str(",\"member\":");
        pointer(member, out);
    }
    if let Some(policy) = &e.policy_path {
        out.push_str(",\"policy\":");
        write_str(policy, out);
    }
    fields(
        e,
        def,
        Sink {
            text: out,
            fields: None,
        },
    );
    out.push('}');
}

fn entry(key: &str, text: &str, out: &mut String) {
    out.push_str(",\"");
    out.push_str(key);
    out.push_str("\":");
    out.push_str(text);
}

fn run(
    members: &[BlockExecution],
    def: Absent,
    coll: &str,
    count: Option<usize>,
    out: &mut String,
) {
    let first = &members[0];
    let mut buf = String::with_capacity(members.len() * 64);
    let recs: SmallVec<[Fields; 8]> = members
        .iter()
        .map(|e| {
            let mut list = Fields::new();
            let sink = Sink {
                text: &mut buf,
                fields: Some(&mut list),
            };
            fields(e, def, sink);
            list
        })
        .collect();
    let buf = buf.as_str();
    let get = |fields: &Fields, name: &str| {
        fields
            .iter()
            .find(|(key, _, _)| *key == name)
            .map(|&(_, start, end)| &buf[start as usize..end as usize])
    };
    head(first, out);
    entry("kind", kind(first), out);
    let mut hoisted: SmallVec<[(&str, Cow<str>); 8]> = SmallVec::new();
    let mut kept: SmallVec<[SmallVec<[(&str, &str); 6]>; 8]> =
        (0..recs.len()).map(|_| SmallVec::new()).collect();
    for name in FIELDS {
        let texts: SmallVec<[Option<&str>; 8]> = recs.iter().map(|r| get(r, name)).collect();
        let Some(lead) = texts.iter().copied().flatten().next() else {
            continue;
        };
        if COLUMNS.contains(&name) {
            let mut items = Items::default();
            texts.iter().for_each(|t| items.push(t.unwrap_or("null")));
            hoisted.push((name, Cow::Owned(items.text())));
            continue;
        }
        if name != "writes" && texts.iter().all(|t| *t == Some(lead)) {
            hoisted.push((name, Cow::Borrowed(lead)));
            continue;
        }
        for (slot, text) in kept.iter_mut().zip(&texts) {
            if let Some(text) = text {
                slot.push((name, text));
            }
        }
    }
    out.push_str(",\"members\":");
    pointer(coll, out);
    if count != Some(recs.len()) {
        out.push_str(",\"count\":");
        out.push_str(itoa::Buffer::new().format(recs.len()));
    }
    if let Some(policy) = &first.policy_path {
        out.push_str(",\"policy\":");
        write_str(policy, out);
    }
    for (key, text) in &hoisted {
        entry(key, text, out);
    }
    if kept.iter().any(|fields| !fields.is_empty()) {
        let mut items = Items::default();
        for fields in &kept {
            items.with(|text| {
                text.push('{');
                for (at, (key, value)) in fields.iter().enumerate() {
                    if at > 0 {
                        text.push(',');
                    }
                    text.push('"');
                    text.push_str(key);
                    text.push_str("\":");
                    text.push_str(value);
                }
                text.push('}');
            });
        }
        out.push_str(",\"perMember\":");
        items.write(out);
    }
    out.push('}');
}

#[derive(Default)]
struct Items {
    buf: String,
    ends: SmallVec<[usize; 16]>,
}

impl Items {
    fn push(&mut self, text: &str) {
        self.buf.push_str(text);
        self.ends.push(self.buf.len());
    }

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

fn kind(e: &BlockExecution) -> &'static str {
    match &e.trace {
        BlockTrace::Expression { .. } => "\"expression\"",
        BlockTrace::Match { .. } => "\"match\"",
        BlockTrace::Assertion { .. } => "\"assertion\"",
        BlockTrace::DecisionTable { .. } => "\"decisionTable\"",
    }
}

fn fields(e: &BlockExecution, def: Absent, mut sink: Sink) {
    match &e.trace {
        BlockTrace::Match { arms, .. } => sink.field("arms", |buf| bits(arms, buf)),
        BlockTrace::Assertion { conditions, .. } => {
            sink.field("conditions", |buf| bits(conditions, buf))
        }
        BlockTrace::DecisionTable {
            matched_rows,
            matched_ids,
            ..
        } if matched_ids.iter().any(Option::is_some) => {
            sink.field("rows", |buf| named(matched_rows, matched_ids, buf))
        }
        _ => {}
    }
    let good = !e.writes.is_empty() && unique(&e.writes);
    if good {
        sink.field("writes", |buf| writes(&e.writes, buf));
    }
    sink.flag("writesAbsent", e.writes.is_empty(), def.writes);
    if !e.reads.is_empty() {
        sink.field("reads", |buf| {
            list(e.reads.iter(), buf, |read, text| pointer(read, text))
        });
    }
    sink.flag("readsAbsent", e.reads.is_empty(), def.reads);
    sink.flag("operandsAbsent", e.operand_values.is_empty(), def.operands);
    sink.part("details", |buf| {
        let start = buf.len();
        details(e, good.then(|| &e.writes[0]), buf);
        buf.len() - start > 2
    });
}

fn unique(writes: &[WriteTrace]) -> bool {
    writes
        .iter()
        .enumerate()
        .all(|(at, w)| writes[..at].iter().all(|x| x.path != w.path))
}

fn bits(conditions: &[ConditionTrace], out: &mut String) {
    list(conditions.iter(), out, |c, text| {
        text.push_str(if c.result { "true" } else { "false" })
    });
}

fn named(rows: &[u32], ids: &[Option<Arc<str>>], out: &mut String) {
    list(rows.iter().zip(ids), out, |(row, id), item| match id {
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

fn writes(writes: &[WriteTrace], out: &mut String) {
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

fn default_ids(block: &str, list: &[ConditionTrace]) -> bool {
    list.iter().enumerate().all(|(at, c)| {
        c.id.strip_prefix(block)
            .and_then(|rest| rest.strip_prefix(':'))
            .is_some_and(|n| n == itoa::Buffer::new().format(at))
    })
}

struct Details<'b> {
    out: &'b mut String,
    start: usize,
}

impl Details<'_> {
    fn key(&mut self, key: &str) -> &mut String {
        if self.out.len() > self.start + 1 {
            self.out.push(',');
        }
        self.out.push('"');
        self.out.push_str(key);
        self.out.push_str("\":");
        self.out
    }

    fn ids(&mut self, block: &str, conditions: &[ConditionTrace]) {
        if !default_ids(block, conditions) {
            list(conditions.iter(), self.key("ids"), |c, item| {
                write_str(&c.id, item)
            });
        }
    }
}

fn details(e: &BlockExecution, first: Option<&WriteTrace>, out: &mut String) {
    let start = out.len();
    out.push('{');
    let mut d = Details { out, start };
    let same = |value: &Variable| first.is_some_and(|w| veq(&w.value, value));
    match &e.trace {
        BlockTrace::Expression { property, value } => {
            if first.is_none_or(|w| w.path != *property) {
                write_str(property, d.key("property"));
            }
            if !same(value) {
                put(value, d.key("value"));
            }
        }
        BlockTrace::Match {
            matched_arm,
            value,
            arms,
        } => {
            d.ids(&e.block_id, arms);
            if !same(value) {
                put(value, d.key("value"));
            }
            let lead = arms.iter().find(|arm| arm.result).map(|arm| &arm.id);
            if lead != matched_arm.as_ref() {
                match matched_arm {
                    Some(arm) => write_str(arm, d.key("matchedArm")),
                    None => d.key("matchedArm").push_str("null"),
                }
            }
        }
        BlockTrace::Assertion { result, conditions } => {
            d.ids(&e.block_id, conditions);
            if !same(&Variable::Bool(*result)) {
                d.key("value")
                    .push_str(if *result { "true" } else { "false" });
            }
        }
        BlockTrace::DecisionTable {
            matched_rows,
            evaluations,
            extras,
            ..
        } => {
            let out = d.key("trace");
            out.push_str("{\"evaluations\":");
            list(evaluations.iter(), out, |fields, item| {
                let mut entries: SmallVec<[(&Arc<str>, &Variable); 8]> = fields.iter().collect();
                entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
                map(&entries, item);
            });
            if let Some(extras) = extras {
                out.push_str(",\"extras\":{\"inputPass\":");
                write_str(&extras.input_pass, out);
                out.push('}');
            }
            out.push_str(",\"kind\":\"decisionTable\",\"matchedRows\":");
            list(matched_rows.iter(), out, |row, item| {
                item.push_str(itoa::Buffer::new().format(*row))
            });
            out.push('}');
        }
    }
    if first.is_none() && !e.writes.is_empty() {
        let out = d.key("writes");
        out.push('[');
        for (at, w) in e.writes.iter().enumerate() {
            if at > 0 {
                out.push(',');
            }
            out.push_str("{\"path\":");
            write_str(&w.path, out);
            out.push_str(",\"value\":");
            put(&w.value, out);
            out.push('}');
        }
        out.push(']');
    }
    if !e.operand_values.is_empty() {
        let mut entries: SmallVec<[(&Arc<str>, &Variable); 8]> = e.operand_values.iter().collect();
        entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
        map(&entries, d.key("operandValues"));
    }
    d.out.push('}');
}

fn map(entries: &[(&Arc<str>, &Variable)], out: &mut String) {
    let literal = entries.iter().any(|(key, _)| key.starts_with('$'));
    out.push_str(if literal { "{\"$literal\":{" } else { "{" });
    for (at, (key, value)) in entries.iter().enumerate() {
        if at > 0 {
            out.push(',');
        }
        write_str(key, out);
        out.push(':');
        match literal {
            true => write_json(&from_variable(value), out),
            false => put(value, out),
        }
    }
    out.push_str(if literal { "}}" } else { "}" });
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
