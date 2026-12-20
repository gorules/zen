use super::core::dot_to_ptr;
use super::rows::emit_packed;
use super::value::{from_variable, write_json, write_num, write_str, FastMap};
use super::Evaluation;
use crate::compiled::census::Census;
use crate::compiled::runtime::Written;
use smallvec::SmallVec;
use std::cell::Cell;
use std::sync::Arc;
use zen_expression::Variable;

const PACK_MIN: usize = 4;

thread_local! {
    static HINT: Cell<usize> = const { Cell::new(256) };
}

type FieldValue = (Arc<str>, Variable);

// Immutable fragments belong to the site's lazy projection. Keep the
// import separate: its visibility depends on the caller, and member
// coordinates precede it on the wire.
pub(crate) struct PolicySite {
    block: Arc<str>,
    head: Box<str>,
    import: Box<str>,
    write: Option<(Arc<str>, Box<str>)>,
}

impl PolicySite {
    pub(crate) fn bind(
        block: &Arc<str>,
        policy: &str,
        kind: &'static str,
        write: Option<&Arc<str>>,
    ) -> Self {
        let mut head = String::from("{\"block\":");
        write_str(block, &mut head);
        head.push_str(",\"kind\":");
        write_str(kind, &mut head);
        let mut import = String::from(",\"policy\":");
        write_str(policy, &mut import);
        Census::domain("trace policy sites bound", 1, head.len() + import.len());
        let write = write.map(|path| {
            let mut key = String::new();
            pointer(path, &mut key);
            Census::domain("trace policy write pointers bound", 1, key.len());
            (path.clone(), key.into_boxed_str())
        });
        Self {
            block: block.clone(),
            head: head.into_boxed_str(),
            import: import.into_boxed_str(),
            write,
        }
    }

    // The event's actual write is authoritative, including table
    // selections, member paths and writes projected from fused stages.
    fn write_pointer(&self, path: &Arc<str>, out: &mut String) {
        if let Some((key, text)) = &self.write {
            if Arc::ptr_eq(path, key) || path == key {
                #[cfg(test)]
                Census::domain("trace policy write pointer reused", 1, 0);
                out.push_str(text);
                return;
            }
        }
        pointer(path, out);
    }
}

// Policy serialization borrows frozen event columns. A dense sweep carries
// its collection and ordinal directly, including a sparse first ordinal.
pub(crate) struct Execution<'a> {
    pub(crate) site: &'a PolicySite,
    pub(crate) policy: Option<&'a str>,
    pub(crate) member: Option<(&'a str, Option<usize>)>,
    pub(crate) outcome: Outcome<'a>,
    pub(crate) writes: &'a [(Arc<str>, Written)],
    pub(crate) reads: std::borrow::Cow<'a, [Arc<str>]>,
    pub(crate) operands: &'a [FieldValue],
}

pub(crate) enum Outcome<'a> {
    Expression,
    Match(&'a [u8]),
    First {
        hit: Option<usize>,
        len: usize,
    },
    Assertion(&'a [u8]),
    Table {
        rows: &'a [usize],
        ids: &'a [Option<Arc<str>>],
        passes: Option<String>,
    },
}

impl Outcome<'_> {
    fn column(&self, out: &mut String) -> Option<&'static str> {
        match self {
            Outcome::Expression => None,
            Outcome::First { hit, len } => {
                let tried = hit.map_or(*len, |index| index + 1);
                if tried == 0 {
                    return None;
                }
                bits((0..tried).map(|i| *hit == Some(i)), out);
                Some("arms")
            }
            Outcome::Match(arms) if arms.is_empty() => None,
            Outcome::Match(arms) => {
                bits(arms.iter().map(|&v| v != 0), out);
                Some("arms")
            }
            Outcome::Assertion(conditions) if conditions.is_empty() => None,
            Outcome::Assertion(conditions) => {
                bits(conditions.iter().map(|&v| v != 0), out);
                Some("conditions")
            }
            Outcome::Table { rows, .. } if rows.is_empty() => None,
            Outcome::Table { rows, ids, .. } => {
                named(rows, ids, out);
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
    pub(crate) executions: &'d [Execution<'d>],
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
                            e.site.block == lead.site.block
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

fn sweep<'a>(e: &Execution<'a>) -> Option<(&'a str, usize)> {
    let (member, index) = e.member?;
    if let Some(index) = index {
        return Some((member, index));
    }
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

fn single(e: &Execution, out: &mut String) {
    out.push_str(&e.site.head);
    if let Some((member, index)) = e.member {
        out.push_str(",\"member\":");
        match index {
            Some(index) => pointer(&format!("{member}.{index}"), out),
            None => pointer(member, out),
        }
    }
    if e.policy.is_some() {
        out.push_str(&e.site.import);
    }
    let mut text = String::new();
    if let Some(name) = e.outcome.column(&mut text) {
        entry(name, &text, out);
    }
    if !e.writes.is_empty() {
        out.push_str(",\"writes\":");
        writes(e, out);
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
        operands(e.operands, out);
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
    out.push_str(&lead.site.head);
    out.push_str(",\"members\":");
    pointer(coll, out);
    out.push_str(",\"count\":");
    out.push_str(itoa::Buffer::new().format(members.len()));
    if lead.policy.is_some() {
        out.push_str(&lead.site.import);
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
    let lead_paths = || lead.writes.iter().map(|w| &w.0);
    let columned = !lead.writes.is_empty()
        && members.iter().all(|m| {
            m.writes.len() == lead.writes.len() && m.writes.iter().map(|w| &w.0).eq(lead_paths())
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
                    writes(e, text);
                }
            }
        }
    }
    let mut texts: SmallVec<[Option<String>; 8]> = SmallVec::new();
    for (key, write) in SHARED {
        // Do not format every member just to discover the same set of
        // unconditional reads, or allocate columns for absent diagnostics.
        match key {
            "reads" if members.iter().all(|e| e.reads == lead.reads) => {
                let mut text = String::new();
                if write(lead, &mut text) {
                    entry(key, &text, out);
                }
                continue;
            }
            "operands" if members.iter().all(|e| e.operands.is_empty()) => continue,
            "passes" if members.iter().all(|e| e.outcome.passes().is_none()) => continue,
            _ => {}
        }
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
            items.with(|text| write_value(&e.writes[at].1, text));
        }
        items.text()
    };
    if let [only] = lead.writes {
        out.push('{');
        lead.site.write_pointer(&only.0, out);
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
        pointer(&write.0, out);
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

pub(in crate::compiled::trace) fn list<T>(
    items: impl ExactSizeIterator<Item = T>,
    out: &mut String,
    mut write: impl FnMut(T, &mut String),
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

fn bits(values: impl ExactSizeIterator<Item = bool>, out: &mut String) {
    list(values, out, |value, text| {
        text.push_str(if value { "true" } else { "false" })
    });
}

fn named(rows: &[usize], ids: &[Option<Arc<str>>], out: &mut String) {
    list(rows.iter(), out, |&row, item| match &ids[row] {
        Some(id) => {
            item.push_str("{\"index\":");
            item.push_str(itoa::Buffer::new().format(row as u32));
            item.push_str(",\"id\":");
            write_str(id, item);
            item.push('}');
        }
        None => item.push_str(itoa::Buffer::new().format(row as u32)),
    });
}

fn write_value(value: &Written, out: &mut String) {
    match value {
        Written::Value(value) => put(value, out),
        Written::Records(rows) => rows.write_policy(out),
        Written::List(span) => list(span.iter(), out, |item, text| put(&item, text)),
    }
}

fn writes(e: &Execution, out: &mut String) {
    if let [only] = e.writes {
        out.push('{');
        e.site.write_pointer(&only.0, out);
        out.push(':');
        write_value(&only.1, out);
        out.push('}');
        return;
    }
    list(e.writes.iter(), out, |w, item| {
        item.push_str("{\"path\":");
        pointer(&w.0, item);
        item.push_str(",\"value\":");
        write_value(&w.1, item);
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
            let mut first = true;
            super::native::each_entry(&map, |key, item| {
                if !first {
                    out.push(',');
                }
                first = false;
                write_str(key, out);
                out.push(':');
                put(item, out);
            });
            out.push('}');
        }
        Variable::Dynamic(d) => put(&Variable::from(d.to_value()), out),
    }
}

#[test]
fn bound_sites_keep_member_order_policy_identity_and_actual_write_paths() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};

    fn member<'a>(
        site: &'a PolicySite,
        policy: Option<&'a str>,
        ordinal: usize,
        writes: &'a [(Arc<str>, Written)],
    ) -> Execution<'a> {
        Execution {
            site,
            policy,
            member: Some(("rows/~", Some(ordinal))),
            outcome: Outcome::Expression,
            writes,
            reads: std::borrow::Cow::Borrowed(&[]),
            operands: &[],
        }
    }

    let block: Arc<str> = "b\"\n".into();
    let path: Arc<str> = "acct.f~/\"".into();
    let policy = "lib\\é\t";
    let site = PolicySite::bind(&block, policy, "expression", Some(&path));
    let other = PolicySite::bind(&block, "other", "expression", None);
    let ordinary = [(path, Written::Value(Variable::Bool(true)))];
    let changed = [(
        Arc::<str>::from("alt.key\n"),
        Written::Value(Variable::Null),
    )];
    let events = [
        member(&site, Some(policy), 0, &ordinary),
        member(&site, Some(policy), 1, &ordinary),
        // Identical block names and consecutive ordinals in different
        // policies must never turn into a single member run.
        member(&site, Some(policy), 0, &changed),
        member(&other, Some("other"), 1, &ordinary),
        member(&site, None, 0, &ordinary),
        member(&site, None, 1, &changed),
    ];
    inspect::record_columns();
    let text = PolicyDocument {
        executions: &events,
        evaluation: &Evaluation::default(),
    }
    .write();
    // One key for the dense column, one for the matching sparse member.
    let log = inspect::columns();
    assert_eq!(
        log.iter()
            .filter(|e| **e == Domain("trace policy write pointer reused", 1))
            .count(),
        2
    );
    let suffix = concat!(
        r#","executions":[{"block":"b\"\n","kind":"expression","members":"/rows~1~0","count":2,"#,
        r#""policy":"lib\\é\t","writes":{"/acct/f~0~1\"":[true,true]}},"#,
        r#"{"block":"b\"\n","kind":"expression","member":"/rows~1~0/0","#,
        r#""policy":"lib\\é\t","writes":{"/alt/key\n":null}},"#,
        r#"{"block":"b\"\n","kind":"expression","member":"/rows~1~0/1","#,
        r#""policy":"other","writes":{"/acct/f~0~1\"":true}},"#,
        r#"{"block":"b\"\n","kind":"expression","members":"/rows~1~0","count":2,"#,
        r#""perMember":[{"writes":{"/acct/f~0~1\"":true}},{"writes":{"/alt/key\n":null}}]}]}"#
    );
    assert!(text.ends_with(suffix), "{text}");
}

#[test]
fn public_policy_operands_write_each_visible_key_once_in_first_position() {
    use zen_types::symbol::Symbol;
    use zen_types::variable::{Shape, VariableMap};

    let x = Symbol::from("x");
    let b = Symbol::from("b");
    let item = Variable::from_object(VariableMap::from_shape(
        Shape::of([&x, &b, &x]),
        [Variable::Bool(true), Variable::Null, Variable::Bool(false)],
    ));
    let mut text = String::new();
    put(&item, &mut text);
    assert_eq!(text, r#"{"x":false,"b":null}"#);
}

#[test]
fn scalar_list_writes_use_the_existing_literal_and_packing_rules() {
    use crate::compiled::leaf::{Array, Leaf, Store};
    use rust_decimal::Decimal;
    use std::rc::Rc;

    for items in [
        Store::Scaled {
            mant: vec![-30, 0, 0, -30],
            scale: vec![2, 0, 0, 2],
        },
        Store::Dec(vec![
            Decimal::MAX,
            Decimal::ZERO,
            Decimal::MIN,
            Decimal::MAX,
        ]),
        Store::Bool(vec![0b1001]),
        Store::Text {
            offsets: vec![0, 2, 2, 3, 5],
            data: "é\"é".into(),
        },
    ] {
        let child = Array::parts(items, Some(vec![0b1101]), 4);
        let lists = Leaf::typed(Array::lists(vec![0, 4, 4], child));
        let selected = lists.pick(&Rc::from([1, 0, 0, 0]));
        let selected = Leaf::masked(selected, &Rc::from([7]));
        assert!(lists.immutable_scalar_list() && selected.immutable_scalar_list());
        assert!(selected.scalar_span(3).is_none());
        for row in 0..3 {
            let mut expected = String::new();
            put(&selected.materialize(row), &mut expected);
            let mut actual = String::new();
            let value = Written::List(selected.scalar_span(row).unwrap());
            write_value(&value, &mut actual);
            assert_eq!(actual, expected);
        }
    }
    let opaque = Array::from_values(vec![Variable::empty_object()]);
    let lists = Leaf::typed(Array::lists(vec![0, 1], opaque));
    assert!(!lists.immutable_scalar_list());
    assert!(lists.scalar_span(0).is_none());
}

#[test]
fn policy_record_writes_keep_sparse_order_nulls_and_packing_without_item_objects() {
    use crate::compiled::leaf::{Field, Leaf, Records};
    use crate::compiled::runtime::inspect::{self, ColumnEvent};
    use crate::compiled::trace::RecordWrite;
    use std::rc::Rc;

    for width in [3, 33, 65] {
        let fields: Vec<Field<'static>> = (0..width)
            .rev()
            .map(|index| {
                let values = (0..8)
                    .map(|i| {
                        if i == 4 && index == 1 {
                            Variable::Null
                        } else {
                            Variable::from(serde_json::json!(index + i % 2))
                        }
                    })
                    .collect();
                let mask = if index % 3 == 0 { 0x55 } else { 0xff };
                (
                    format!("part{index}.n").as_str().into(),
                    Leaf::Any(values),
                    Rc::from([mask]),
                )
            })
            .collect();
        let mut slots = fields.clone();
        slots[0].2 = Rc::from([1]);
        slots.push(fields[0].clone());
        let records = Records::new(1, vec![0, 8], vec![1], fields, Some(Rc::from([2])))
            .with_order(Some(slots));
        let leaf = Leaf::Records(Rc::new(records));
        let ordinary = leaf.materialize(0);
        let mut expected = String::new();
        put(&ordinary, &mut expected);
        inspect::record_columns();
        let write = Written::Records(RecordWrite::capture(&leaf, 0).unwrap());
        let mut actual = String::new();
        write_value(&write, &mut actual);
        assert_eq!(actual, expected);
        let work = inspect::columns();
        assert!(work.contains(&ColumnEvent::Domain("trace policy record cells", width * 8)));
        assert!(!work
            .iter()
            .any(|event| matches!(event, ColumnEvent::Domain("record item objects", _))));
        assert_eq!(write.to_value(), ordinary.to_value());
    }
}
