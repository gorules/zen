use super::collect::{Fact, Level, NodeT, Slot, Template};
use super::core::escape_seg;
use super::native::{
    build_results, deep_merge, empty_fact, function_log, place_at, present, result_rows,
    row_shaped, same_prim, sorted_results, veq, write_variable, Kind, Members, ResultRows,
};
use super::value::write_str;
use crate::compiled::census::Census;
use crate::compiled::trace::bound::{Capture, Detail, Output, Patch};
use crate::compiled::trace::chain::{Edit, Field, Group, Paths, Series, Source, Span, Step};
use crate::compiled::trace::frozen::{Part, Pending};
use crate::compiled::trace::publication::Publication;
use crate::compiled::trace::reuse::Reuse;
use smallvec::SmallVec;
use zen_types::variable::Variable;

const COLUMNS_FROM: usize = 16;
pub(in crate::compiled::trace) const REFERENCE_FROM: usize = 8;

// Writers are local to a row or child. Reuse only the two empty buffers
// used to compare output encodings, never a source or a writer's state.
const KEEP_CANDIDATE_BYTES: usize = 4 * 1024;
thread_local! {
    static OUTPUT_SCRATCH: std::cell::Cell<[String; 2]> =
        const { std::cell::Cell::new([String::new(), String::new()]) };
}

// Cancel the changed values, keys and separators common to both objects.
// Each pointer costs at least one extra slash. Literal wins ties.
pub(in crate::compiled::trace) fn literal_fits(kept_bytes: usize, sets: usize) -> bool {
    kept_bytes <= r#"{"$set":{}}"#.len() - 2 + sets
}

enum ObjectEdits {
    Additions,
    Changes,
}

// The decoder's implicit input is the merge of outstanding outputs.
// A sibling appends to that frontier. Keep the growing merge private to
// this writer and only rebuild it when a live source actually disappears.
#[derive(Default)]
struct Frontier {
    count: usize,
    value: Option<Variable>,
}

impl Frontier {
    fn merge(&mut self, outputs: &[Option<&Variable>], slots: &[Slot]) -> Option<Variable> {
        if let [only] = slots {
            return (*outputs.get(*only as usize)?).cloned();
        }
        let tail = &slots[self.count..];
        if !tail.is_empty() {
            // A retained result must remain a snapshot even if its caller
            // holds it across another append. Normal encoding releases each
            // candidate before advancing to the next record.
            if let Some(value) = &self.value {
                if matches!(value, Variable::Object(o) if std::rc::Rc::strong_count(o) > 1) {
                    self.value = Some(value.depth_clone(1));
                }
            }
            crate::compiled::census::Census::movement("trace encoded edges", tail.len(), 0);
            #[cfg(test)]
            crate::compiled::runtime::inspect::column(
                crate::compiled::runtime::inspect::ColumnEvent::Trace(
                    "trace encoded edges",
                    tail.len(),
                ),
            );
        }
        for &slot in tail {
            let value = (*outputs.get(slot as usize)?)?;
            match (&self.value, value) {
                (Some(Variable::Object(base)), Variable::Object(next)) => {
                    super::native::merge_into(&mut base.borrow_mut(), &next.borrow());
                }
                _ => self.value = Some(value.depth_clone(1)),
            }
            self.count += 1;
        }
        self.value.clone()
    }
}

pub(crate) struct RowWriter<'t> {
    pub(in crate::compiled::trace) pending: Option<Pending>,
    pub(in crate::compiled::trace) reuse: Option<&'t Reuse>,
    sources: SmallVec<[(&'t str, Variable); 2]>,
    template: &'t Template,
    open: SmallVec<[Slot; 8]>,
    count: usize,
    used: SmallVec<[Slot; 8]>,
    path: String,
    sets: Vec<(String, Variable)>,
    deletes: Vec<String>,
    rows: std::cell::Cell<bool>,
    projecting: Option<bool>,
    root: bool,
    hoist: bool,
    reused: bool,
    timings: Timings,
    spans: Option<Vec<Span>>,
    packed: std::cell::RefCell<super::value::FastMap<usize, (Variable, Option<Box<str>>)>>,
    cap: std::cell::Cell<usize>,
}

impl<'t> RowWriter<'t> {
    pub fn new(template: &'t Template) -> Self {
        Self {
            pending: None,
            reuse: None,
            sources: SmallVec::new(),
            template,
            open: SmallVec::new(),
            count: 0,
            used: SmallVec::new(),
            path: String::new(),
            sets: Vec::new(),
            deletes: Vec::new(),
            rows: std::cell::Cell::new(false),
            projecting: None,
            root: false,
            hoist: false,
            reused: false,
            timings: Timings::new(),
            spans: None,
            packed: Default::default(),
            cap: std::cell::Cell::new(usize::MAX),
        }
    }

    fn clear_edits(&mut self) {
        self.sets.clear();
        self.deletes.clear();
    }

    pub fn begin(&mut self, header: &str, seed: Option<u64>, out: &mut String) {
        self.root = true;
        self.open.clear();
        self.count = 0;
        self.used.clear();
        out.push_str(header);
        if let Some(seed) = seed {
            out.push_str(",\"seed\":");
            out.push_str(itoa::Buffer::new().format(seed));
        }
        out.push_str(",\"nodes\":[");
    }

    pub fn finish(&mut self, out: &mut String) {
        out.push(']');
        if self.rows.get() {
            out.push_str(",\"requires\":[\"result-rows\"]");
        }
        out.push('}');
    }

    fn node(&mut self, head: &str, parents: &[Slot], out: &mut String) -> bool {
        if self.count > 0 {
            out.push(',');
        }
        out.push_str(head);
        self.used.clear();
        match (self.count, parents.is_empty()) {
            (0, true) => {}
            (0, false) | (_, true) => return false,
            (_, false) => {
                if self.open.as_slice() != parents {
                    out.push_str(",\"input\":{\"$merge\":[");
                    for (i, p) in parents.iter().enumerate() {
                        let Some(key) = self.template.node(*p).map(|n| n.key.as_str()) else {
                            return false;
                        };
                        if i > 0 {
                            out.push(',');
                        }
                        out.push_str(key);
                    }
                    out.push_str("]}");
                }
                self.used.extend_from_slice(parents);
            }
        }
        true
    }

    fn end(&mut self, slot: Slot, out: &mut String, live: &mut [bool], frontier: &mut Frontier) {
        out.push('}');
        let mut removed = false;
        for used in self.used.drain(..) {
            removed |= std::mem::take(&mut live[used as usize]);
        }
        if removed {
            self.open.retain(|id| live[*id as usize]);
            *frontier = Frontier::default();
        }
        live[slot as usize] = true;
        self.open.push(slot);
        self.count += 1;
    }

    fn same_edit(&mut self, old: &Variable, new: &Variable) -> bool {
        let Some(valid) = &mut self.projecting else {
            return veq(old, new);
        };
        super::native::checked_equal(old, new).unwrap_or_else(|| {
            *valid = false;
            false
        })
    }

    fn touched(&mut self, key: &str, before: Option<&Variable>, after: Option<&Variable>) {
        self.path.clear();
        escape_seg(key, &mut self.path);
        let mut path = std::mem::take(&mut self.path);
        self.diff(&mut path, before, after);
        self.path = path;
    }

    fn diff(
        &mut self,
        path: &mut String,
        before: Option<&Variable>,
        after: Option<&Variable>,
    ) -> (Option<usize>, usize, bool) {
        let (sets, deletes) = (self.sets.len(), self.deletes.len());
        let mark = path.len();
        let Some(b) = after else {
            if before.is_none() {
                return (Some(0), 0, false);
            }
            self.deletes.push(path.clone());
            return (Some(0), path.len() + 3, false);
        };
        let mut lens: SmallVec<[Option<usize>; 8]> = SmallVec::new();
        let mut cost = 0;
        let mut kept = false;
        match (before, b) {
            (None, _) => {
                let (len, cost) = self.added(path, b);
                return (Some(len), cost, false);
            }
            (Some(a), _) if same_prim(a, b) => return (None, 0, true),
            (Some(Variable::Object(x)), Variable::Object(y)) => {
                let (x, y) = (x.borrow(), y.borrow());
                let (Some(left), Some(right)) = (Members::bind(&x), Members::bind(&y)) else {
                    // There is no unambiguous member edit. Keep the
                    // complete subtree at its existing array/object path.
                    let (len, cost) = self.set(path, b);
                    return (len, cost, false);
                };
                for (k, _) in x.iter() {
                    if !right.contains(k) {
                        escape_seg(k, path);
                        cost += path.len() + 3;
                        self.deletes.push(path.clone());
                        path.truncate(mark);
                    }
                }
                for (k, v) in y.iter() {
                    let was = left.get(k);
                    if was.is_some_and(|a| same_prim(a, v)) {
                        lens.push(None);
                        kept = true;
                        continue;
                    }
                    escape_seg(k, path);
                    let (n, c, k) = self.diff(path, was, Some(v));
                    path.truncate(mark);
                    lens.push(n);
                    cost += c;
                    kept |= k;
                }
            }
            (Some(Variable::Array(x)), Variable::Array(y))
                if x.borrow().len() == y.borrow().len() =>
            {
                for (i, (p, q)) in x.borrow().iter().zip(y.borrow().iter()).enumerate() {
                    path.push('/');
                    push_digits(i, path);
                    let (n, c, k) = self.diff(path, Some(p), Some(q));
                    path.truncate(mark);
                    lens.push(n);
                    cost += c;
                    kept |= k;
                }
            }
            (Some(a), _) if self.same_edit(a, b) => return (None, 0, true),
            _ => {
                let (len, cost) = self.set(path, b);
                return (len, cost, false);
            }
        }
        if self.sets.len() + self.deletes.len() <= sets + deletes + 1 {
            return (measured(b, &lens, false), cost, kept);
        }
        let len = measured(b, &lens, true).unwrap_or_default();
        if keep_edits(
            path.len(),
            len,
            cost,
            kept && matches!(b, Variable::Object(_)),
        ) {
            return (Some(len), cost, kept);
        }
        self.sets.truncate(sets);
        self.deletes.truncate(deletes);
        self.sets.push((path.clone(), b.clone()));
        (Some(len), path.len() + 4 + len, false)
    }

    // Price each new subtree once. Keep the child edits unless replacing
    // the whole object is cheaper. A single edit keeps its precise path.
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn added(&mut self, path: &mut String, value: &Variable) -> (usize, usize) {
        let mark = path.len();
        let len = match value {
            // A malformed shape can have no visible entries despite a
            // nonzero length, or several children at one pointer. Set
            // the complete wire value at this path in either case.
            Variable::Object(map)
                if !map.borrow().is_empty() && Members::bind(&map.borrow()).is_some() =>
            {
                let map = map.borrow();
                let start = self.sets.len();
                let mut len = 1 + map.len();
                let mut cost = 0;
                for (key, child) in map.iter() {
                    escape_seg(key, path);
                    let (child_len, child_cost) = self.added(path, child);
                    path.truncate(mark);
                    len += key.len() + 3 + child_len;
                    cost += child_cost;
                }
                if self.sets.len() == start + 1 || keep_edits(mark, len, cost, false) {
                    return (len, cost);
                }
                self.sets.truncate(start);
                len
            }
            _ => size(value),
        };
        self.sets.push((path.clone(), value.clone()));
        (len, mark + 4 + len)
    }

    fn set(&mut self, path: &str, b: &Variable) -> (Option<usize>, usize) {
        let len = size(b);
        self.sets.push((path.to_string(), b.clone()));
        (Some(len), path.len() + 4 + len)
    }

    fn bag(&mut self, field: &str, tag: &[&str], out: &mut String) -> bool {
        self.deletes.sort_unstable();
        self.sets.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        out.push_str(",\"");
        out.push_str(field);
        out.push_str("\":{");
        let ok = write_edits(tag, &self.deletes, &self.sets, out, |v, out| {
            self.put(v, out)
        });
        self.sets.clear();
        self.deletes.clear();
        ok
    }

    fn output_from(&mut self, label: &str, out: &mut String) {
        out.push_str(",\"output\":{\"$from\":\"");
        out.push_str(label);
        out.push_str("\"}");
    }

    fn output(&mut self, value: &Variable, out: &mut String) -> bool {
        out.push_str(",\"output\":");
        self.put(value, out)
    }

    fn sources(&mut self, request: &Variable, parents: impl Iterator<Item = (Slot, Variable)>) {
        self.sources.clear();
        self.sources.push(("request", request.clone()));
        for (slot, value) in parents {
            let Some(node) = self.template.node(slot) else {
                continue;
            };
            self.sources.push((node.source.as_str(), value));
        }
    }

    fn list(&mut self, items: &[Variable], out: &mut String) -> bool {
        if items.len() >= 4 {
            if let Some(ok) = pack_list(items, out) {
                return ok;
            }
        }
        out.push('[');
        let mut ok = true;
        for (i, x) in items.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            ok &= self.put(x, out);
        }
        out.push(']');
        ok
    }

    fn items(&mut self, slot: Slot, out: &mut String) -> bool {
        match self.template.node(slot).and_then(|n| n.items.as_deref()) {
            Some(items) => {
                out.push_str(items);
                true
            }
            None => false,
        }
    }

    fn empty_loop(&mut self, out: &mut String) {
        out.push_str(",\"loop\":[]");
    }

    fn rows(&mut self, slot: Slot, rules: &[u32], out: &mut String) -> bool {
        let Some(node) = self.template.node(slot) else {
            return false;
        };
        if rules.is_empty() {
            return true;
        }
        out.push_str(",\"rows\":");
        row_list(node, rules, out)
    }

    fn rows_per_item<'r>(
        &mut self,
        slot: Slot,
        items: impl Iterator<Item = Option<&'r [u32]>>,
        out: &mut String,
    ) -> bool {
        let Some(node) = self.template.node(slot) else {
            return false;
        };
        let mut seen: super::value::FastMap<&[u32], u32> = Default::default();
        let mut text = String::new();
        let mut ends: Vec<usize> = Vec::new();
        let mut at: Vec<u32> = Vec::new();
        for rules in items {
            let Some(rules) = rules else {
                return false;
            };
            let next = ends.len() as u32;
            let found = *seen.entry(rules).or_insert(next);
            if found == next {
                if !row_list(node, rules, &mut text) {
                    return false;
                }
                ends.push(text.len());
            }
            at.push(found);
        }
        let item = |k: usize| match k {
            0 => &text[..ends[0]],
            _ => &text[ends[k - 1]..ends[k]],
        };
        out.push_str(",\"rowsPerItem\":");
        write_indexed(&at, ends.len(), item, out);
        true
    }

    fn branches(&mut self, slot: Slot, taken: &[u32], out: &mut String) -> bool {
        let Some(node) = self.template.node(slot) else {
            return false;
        };
        out.push_str(",\"branches\":[");
        for (i, at) in taken.iter().enumerate() {
            let Some(id) = node.statements.get(*at as usize) else {
                return false;
            };
            if i > 0 {
                out.push(',');
            }
            write_str(id, out);
        }
        out.push(']');
        true
    }
}

// The V1 diff keeps ties and preserves a record with an unchanged member.
// A projected diff can use a lower bound for the literal to prove this same
// choice. A losing bound must still consult the complete recursive pricer.
pub(in crate::compiled::trace) fn keep_edits(
    path: usize,
    literal: usize,
    edits: usize,
    kept_record: bool,
) -> bool {
    kept_record || path + 4 + literal >= edits
}

pub(in crate::compiled::trace) fn write_edits<T>(
    tag: &[&str],
    deletes: &[String],
    sets: &[(String, T)],
    out: &mut String,
    mut write: impl FnMut(&T, &mut String) -> bool,
) -> bool {
    let mut first = true;
    if tag.iter().any(|piece| !piece.is_empty()) {
        tag.iter().for_each(|piece| out.push_str(piece));
        first = false;
    }
    if !deletes.is_empty() {
        if !first {
            out.push(',');
        }
        first = false;
        out.push_str("\"$delete\":[");
        for (i, p) in deletes.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_str(p, out);
        }
        out.push(']');
    }
    let mut ok = true;
    if !sets.is_empty() {
        if !first {
            out.push(',');
        }
        out.push_str("\"$set\":{");
        for (i, (p, v)) in sets.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_str(p, out);
            out.push(':');
            ok &= write(v, out);
        }
        out.push('}');
    }
    out.push('}');
    ok
}

fn perf(ns: u64, out: &mut String) {
    match super::core::duration_perf(std::time::Duration::from_nanos(ns)) {
        Ok(n) => out.push_str(itoa::Buffer::new().format(n)),
        Err(text) => write_str(&text, out),
    }
}

fn reference(sources: &[(&str, Variable)], v: &Variable, out: &mut String) -> bool {
    // Independent snapshots can share a wire reference even when a write
    // barrier required separate backing storage. veq checks identity first.
    let same = |a: &Variable| veq(a, v);
    for (prefix, source) in sources {
        if same(source) {
            out.push_str("{\"$ref\":");
            write_str(prefix, out);
            out.push('}');
            return true;
        }
        let Variable::Object(o) = source else {
            continue;
        };
        let fields = o.borrow();
        // A path through a duplicate name could point at the other
        // occurrence even if this particular child compared equal.
        for (k, child) in fields.iter() {
            if same(child) {
                if Members::bind(&fields).is_none() {
                    break;
                }
                let mut text = prefix.to_string();
                escape_seg(k, &mut text);
                out.push_str("{\"$ref\":");
                write_str(&text, out);
                out.push('}');
                return true;
            }
        }
    }
    false
}

impl RowWriter<'_> {
    fn pack_list(
        &self,
        key: usize,
        v: &Variable,
        items: &[Variable],
        out: &mut String,
    ) -> Option<bool> {
        if items.len() < 8 {
            return pack_list(items, out);
        }
        if let Some((_, text)) = self.packed.borrow().get(&key) {
            out.push_str(text.as_deref()?);
            return Some(true);
        }
        let mark = out.len();
        let done = pack_list(items, out);
        let text = done.map(|_| out[mark..].into());
        self.packed.borrow_mut().insert(key, (v.clone(), text));
        done
    }

    // A projected output can contain a long dotted path even when the
    // request itself is shallow. Keep the writer safe at the same depths
    // as the plan that supplied the value.
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn put(&self, v: &Variable, out: &mut String) -> bool {
        // A candidate that already exceeds the shortest encoding cannot
        // win, even if all remaining values can be written as references.
        if out.len() > self.cap.get() {
            return true;
        }
        let sources = &self.sources;
        let big = match v {
            Variable::Array(a) => a.borrow().len() >= REFERENCE_FROM,
            Variable::Object(o) => o.borrow().len() >= REFERENCE_FROM,
            _ => false,
        };
        if big && reference(sources, v, out) {
            return true;
        }
        match v {
            Variable::Array(rc) => {
                let a = rc.borrow();
                if a.len() >= 4 {
                    if let Some(ok) = self.pack_list(std::rc::Rc::as_ptr(rc) as usize, v, &a, out) {
                        return ok;
                    }
                }
                out.push('[');
                let mut ok = true;
                for (i, x) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    ok &= self.put(x, out);
                }
                out.push(']');
                ok
            }
            Variable::Object(o) => {
                let o = o.borrow();
                if o.iter().any(|(k, _)| k.starts_with('$')) {
                    drop(o);
                    return write_variable(v, true, out);
                }
                out.push('{');
                let mut ok = true;
                let mut first = true;
                super::native::each_entry(&o, |k, x| {
                    if !first {
                        out.push(',');
                    }
                    first = false;
                    write_str(k, out);
                    out.push(':');
                    ok &= self.put(x, out);
                });
                out.push('}');
                ok
            }
            _ => write_variable(v, true, out),
        }
    }
}

fn int_list(items: &[Variable]) -> Option<Vec<i64>> {
    items
        .iter()
        .map(|x| match x {
            Variable::Number(d) if d.scale() == 0 => i64::try_from(d.mantissa()).ok(),
            _ => None,
        })
        .collect()
}

fn push_digits(n: usize, out: &mut String) {
    out.push_str(itoa::Buffer::new().format(n));
}

fn write_ints(packed: super::core::PackedInts, out: &mut String) {
    use super::core::Packing;
    let literal = |v: i64, out: &mut String| {
        out.push_str(itoa::Buffer::new().format(v));
    };
    match packed {
        Packing::Runs(runs) => {
            out.push_str("{\"$runs\":[");
            for (i, (v, n, d)) in runs.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push('[');
                literal(*v, out);
                if *n > 1 || d.is_some() {
                    out.push(',');
                    push_digits(*n, out);
                }
                if let Some(d) = d {
                    out.push(',');
                    literal(*d, out);
                }
                out.push(']');
            }
            out.push_str("]}");
        }
        Packing::Pick(values, at) => {
            out.push_str("{\"$pick\":[");
            for (i, v) in values.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                literal(*v, out);
            }
            out.push_str("],\"at\":[");
            for (i, k) in at.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                push_digits(*k as usize, out);
            }
            out.push_str("]}");
        }
    }
}

fn pack_list(items: &[Variable], out: &mut String) -> Option<bool> {
    pack_values(
        int_list(items),
        || {
            if !may_pack(items) {
                return None;
            }
            let list =
                super::value::Val::arr(items.iter().map(super::value::from_variable).collect());
            Some(super::core::escape(&list))
        },
        out,
    )
}

pub(in crate::compiled::trace) fn pack_values(
    ints: Option<Vec<i64>>,
    tree: impl FnOnce() -> Option<super::value::Val>,
    out: &mut String,
) -> Option<bool> {
    if let Some(ints) = ints {
        let packed = super::core::pack_ints(&ints)?;
        write_ints(packed, out);
        return Some(true);
    }
    let packed = super::core::pack(&tree()?);
    if packed.is_arr() {
        return None;
    }
    super::value::write_json(&packed, out);
    Some(true)
}

fn may_pack(items: &[Variable]) -> bool {
    if items.windows(2).any(|pair| may_follow(&pair[0], &pair[1])) {
        return true;
    }
    let mut hashes: Vec<u64> = Vec::with_capacity(items.len());
    for item in items {
        match item_hash(item) {
            Some(h) => hashes.push(h),
            None => return true,
        }
    }
    hashes.sort_unstable();
    hashes.windows(2).any(|pair| pair[0] == pair[1])
}

fn may_follow(a: &Variable, b: &Variable) -> bool {
    use super::core::PACK_MIN;
    match (a, b) {
        (Variable::Number(_), Variable::Number(_)) => true,
        (Variable::Array(x), Variable::Array(y)) => {
            let (x, y) = (x.borrow(), y.borrow());
            x.len() >= PACK_MIN
                || y.len() >= PACK_MIN
                || (x.len() == y.len() && x.iter().zip(y.iter()).all(|(p, q)| may_follow(p, q)))
        }
        (Variable::Object(x), Variable::Object(y)) => {
            let (x, y) = (x.borrow(), y.borrow());
            if x.len() != y.len() {
                return false;
            }
            match (x.shape_id(), y.shape_id()) {
                (Some(p), Some(q)) if p == q => x
                    .iter()
                    .zip(y.iter())
                    .all(|((_, p), (_, q))| may_follow(p, q)),
                _ => match (Members::bind(&x), Members::bind(&y)) {
                    (Some(_), Some(right)) => x
                        .iter()
                        .all(|(k, p)| right.get(k).is_some_and(|q| may_follow(p, q))),
                    _ => true,
                },
            }
        }
        (Variable::Dynamic(_), _) | (_, Variable::Dynamic(_)) => true,
        (Variable::Null, Variable::Null) => true,
        (Variable::Bool(x), Variable::Bool(y)) => x == y,
        (Variable::String(x), Variable::String(y)) => x == y,
        _ => false,
    }
}

fn item_hash(v: &Variable) -> Option<u64> {
    use super::core::{hmix, hnum, hstr};
    Some(match v {
        Variable::Null => 1,
        Variable::Bool(b) => 2 + *b as u64,
        Variable::Number(d) => hmix(4, hnum(d)),
        Variable::String(s) => hmix(5, hstr(s)),
        Variable::Array(a) => {
            let mut h: u64 = 6;
            for x in a.borrow().iter() {
                h = hmix(h, item_hash(x)?);
            }
            h
        }
        Variable::Object(o) => {
            let mut h: u64 = 0;
            for (k, x) in o.borrow().iter() {
                h = h.wrapping_add(hmix(hstr(k), item_hash(x)?));
            }
            hmix(7, h)
        }
        Variable::Dynamic(_) => return None,
    })
}

pub(super) fn emit_packed<'t>(
    at: &[u32],
    distinct: usize,
    text: impl Fn(usize) -> &'t str,
    out: &mut String,
) -> bool {
    let n = at.len();
    if n < 4 {
        return false;
    }
    let len = |i: usize| text(at[i] as usize).len();
    let plain: usize = (0..n).map(|i| len(i) + 1).sum::<usize>() + 1;
    let mut runs: Vec<(u32, usize)> = Vec::new();
    for &k in at {
        match runs.last_mut() {
            Some((last, count)) if *last == k => *count += 1,
            _ => runs.push((k, 1)),
        }
    }
    let runs_size: usize = runs
        .iter()
        .map(|(k, count)| text(*k as usize).len() + super::core::digits(*count) + 4)
        .sum::<usize>()
        + 12;
    let pick_size: usize = (0..distinct).map(|k| text(k).len() + 1).sum::<usize>()
        + at.iter()
            .map(|&k| super::core::digits(k as usize) + 1)
            .sum::<usize>()
        + 16;
    let plain8 = plain as f64 * 0.8;
    if (runs_size as f64) < plain8 && runs_size <= pick_size {
        out.push_str("{\"$runs\":[");
        for (i, (k, count)) in runs.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push('[');
            out.push_str(text(*k as usize));
            if *count > 1 {
                out.push(',');
                push_digits(*count, out);
            }
            out.push(']');
        }
        out.push_str("]}");
        return true;
    }
    if (pick_size as f64) < plain8 {
        out.push_str("{\"$pick\":[");
        for k in 0..distinct {
            if k > 0 {
                out.push(',');
            }
            out.push_str(text(k));
        }
        out.push_str("],\"at\":[");
        for (i, k) in at.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            push_digits(*k as usize, out);
        }
        out.push_str("]}");
        return true;
    }
    false
}

fn comma<T>(
    out: &mut String,
    items: impl IntoIterator<Item = T>,
    mut write: impl FnMut(T, &mut String),
) {
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write(item, out);
    }
}

fn digits(out: &mut String, items: impl IntoIterator<Item = u64>) {
    out.push('[');
    comma(out, items, |n, out| {
        out.push_str(itoa::Buffer::new().format(n))
    });
    out.push(']');
}

type Timings = SmallVec<[u64; 6]>;

#[derive(Default)]
struct Runs {
    texts: Vec<std::ops::Range<usize>>,
    ids: Vec<u32>,
    found: super::value::FastMap<u64, SmallVec<[u32; 1]>>,
    timings: Vec<Timings>,
    spans: Vec<Span>,
    ends: Vec<usize>,
}

impl Runs {
    fn track(&mut self, enabled: bool, child: &mut RowWriter<'_>) {
        if enabled {
            child.spans = Some(std::mem::take(&mut self.spans));
        }
    }

    fn push(&mut self, start: usize, child: RowWriter<'_>, out: &mut String) {
        use std::hash::BuildHasher;
        // Keep one copy of each path, even for deep subtrees. A digest
        // only finds candidates. Compare the original bytes on every hit.
        let (seen, text) = out.split_at(start);
        let next = self.texts.len() as u32;
        let known = if self.texts.first().is_some_and(|r| seen[r.clone()] == *text) {
            Some(0)
        } else if next == 0 {
            None
        } else {
            let key = self.found.hasher().hash_one(text);
            let candidates = self.found.entry(key).or_default();
            let found = candidates
                .iter()
                .copied()
                .find(|&id| seen[self.texts[id as usize].clone()] == *text);
            if found.is_none() {
                candidates.push(next);
            }
            found
        };
        if known.is_some() {
            out.truncate(start);
        } else {
            self.texts.push(start..out.len());
        }
        self.ids.push(known.unwrap_or(next));
        self.timings.push(child.timings);
        if let Some(mut spans) = child.spans {
            if known.is_some() {
                spans.truncate(self.ends.last().copied().unwrap_or_default());
            } else {
                self.ends.push(spans.len());
            }
            self.spans = spans;
        }
    }

    fn paths<'a>(&self, base: usize, source: impl Fn(usize) -> Source<'a>, out: &mut String) {
        let body = out.split_off(base);
        let text = |id: usize| &body[self.texts[id].start - base..self.texts[id].end - base];
        out.truncate(base - "\"path\":".len());
        out.push_str("\"iterationPaths\":");
        let long = self.ids.len() >= COLUMNS_FROM;
        if long && self.texts.len() * 2 > self.ids.len() {
            let mut paths = Paths::default();
            let mut firsts = self.ids.iter().enumerate();
            let packed = (0..self.texts.len())
                .map(|id| {
                    let (item, _) = firsts.find(|(_, found)| **found as usize == id)?;
                    let first = if id == 0 { 0 } else { self.ends[id - 1] };
                    paths.read(
                        source(item),
                        self.texts[id].start,
                        text(id),
                        &self.spans[first..self.ends[id]],
                    )
                })
                .collect::<Option<Vec<_>>>()
                .map(|runs| {
                    self.ids
                        .iter()
                        .map(|id| runs[*id as usize].clone())
                        .collect()
                })
                .map(|runs| super::core::pack(&super::value::Val::arr(runs)));
            if let Some(packed) = packed.filter(|packed| !packed.is_arr()) {
                return super::value::write_json(&packed, out);
            }
        } else if emit_packed(&self.ids, self.texts.len(), text, out) {
            return;
        }
        out.push('[');
        comma(out, &self.ids, |&id, out| out.push_str(text(id as usize)));
        out.push(']');
    }
}

fn measured(v: &Variable, lens: &[Option<usize>], walk: bool) -> Option<usize> {
    let each = |x: &Variable, n: &Option<usize>| n.or_else(|| walk.then(|| size(x)));
    match v {
        Variable::Object(o) => {
            let o = o.borrow();
            o.iter()
                .zip(lens)
                .try_fold(1 + o.len().max(1), |len, ((k, x), n)| {
                    Some(len + k.len() + 3 + each(x, n)?)
                })
        }
        Variable::Array(a) => {
            let a = a.borrow();
            a.iter()
                .zip(lens)
                .try_fold(1 + a.len().max(1), |len, (x, n)| Some(len + each(x, n)?))
        }
        _ => Some(size(v)),
    }
}

fn size(v: &Variable) -> usize {
    let mut budget = isize::MAX;
    lower_len(v, &mut budget);
    (isize::MAX - budget) as usize
}

fn disjoint(base: &Variable, output: &Variable) -> bool {
    let (Variable::Object(base), Variable::Object(output)) = (base, output) else {
        return false;
    };
    let base = base.borrow();
    let Some(base) = Members::bind(&base) else {
        return false;
    };
    output.borrow().iter().all(|(key, value)| {
        !key.starts_with('$')
            && !matches!(value, Variable::Object(map) if !map.borrow().is_empty())
            && !base.contains(key)
    })
}

fn shorter(v: &Variable, limit: usize) -> bool {
    let mut budget = limit as isize;
    lower_len(v, &mut budget)
}

pub(in crate::compiled::trace) const INPUT_RESULTS: &str = "input+results";

// Same lower bound as lower_len for an object, taking one byte for
// each value and allowing the sole inherited key to be empty.
pub(in crate::compiled::trace) fn results_tag_fits(
    keys: &[(std::sync::Arc<str>, std::sync::Arc<str>)],
) -> bool {
    let minimum = 1 + 5 + keys.iter().map(|(_, key)| key.len() + 5).sum::<usize>();
    minimum >= r#"{"$from":""}"#.len() + INPUT_RESULTS.len()
}

fn lower_len(v: &Variable, budget: &mut isize) -> bool {
    *budget -= match v {
        Variable::Null | Variable::Bool(true) => 4,
        Variable::Bool(false) => 5,
        Variable::Number(n) => super::value::js_num_len(n) as isize,
        Variable::Dynamic(_) => 8,
        Variable::String(s) => s.len() as isize + 2,
        Variable::Array(a) => {
            let a = a.borrow();
            *budget -= 1 + a.len().max(1) as isize;
            if !a.iter().all(|x| lower_len(x, budget)) {
                return false;
            }
            0
        }
        Variable::Object(o) => {
            let o = o.borrow();
            *budget -= 1 + o.len().max(1) as isize;
            if !o.iter().all(|(k, x)| {
                *budget -= k.len() as isize + 3;
                lower_len(x, budget)
            }) {
                return false;
            }
            0
        }
    };
    *budget > 0
}

fn row_list(node: &NodeT, rules: &[u32], out: &mut String) -> bool {
    let mut texts: SmallVec<[&str; 4]> = SmallVec::new();
    for rule in rules {
        let Some(text) = node.rows.get(*rule as usize) else {
            return false;
        };
        texts.push(text);
    }
    match texts.len() {
        0..4 => {
            out.push('[');
            for (i, text) in texts.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(text);
            }
            out.push(']');
        }
        _ => {
            let mut seen: super::value::FastMap<&str, u32> = Default::default();
            let mut distinct: SmallVec<[&str; 4]> = SmallVec::new();
            let at: Vec<u32> = texts
                .iter()
                .map(|text| {
                    let next = distinct.len() as u32;
                    let found = *seen.entry(*text).or_insert(next);
                    if found == next {
                        distinct.push(text);
                    }
                    found
                })
                .collect();
            write_indexed(&at, distinct.len(), |k| distinct[k], out);
        }
    }
    true
}

fn write_indexed<'t>(
    at: &[u32],
    distinct: usize,
    item: impl Fn(usize) -> &'t str,
    out: &mut String,
) {
    let count = at.len();
    let pack = count >= 4 && !(distinct * 2 > count && (1..count).all(|i| at[i] != at[i - 1]));
    if pack && emit_packed(at, distinct, &item, out) {
        return;
    }
    out.push('[');
    for (i, k) in at.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(item(*k as usize));
    }
    out.push(']');
}

struct Shown<'v> {
    slot: Slot,
    input: &'v Variable,
    output: &'v Variable,
    fact: &'v Fact,
    request: &'v Variable,
    failed: bool,
    direct: bool,
    joined: bool,
}

type ResultSets<'a> = SmallVec<[&'a [(std::sync::Arc<str>, Variable)]; 1]>;
type ResultBases = SmallVec<[(&'static str, Variable); 4]>;

#[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
fn contains_null(value: &Variable) -> bool {
    match value {
        Variable::Null => true,
        Variable::Array(a) => a.borrow().iter().any(contains_null),
        Variable::Object(o) => o.borrow().iter().any(|(_, v)| contains_null(v)),
        _ => false,
    }
}

fn results_fact(fact: &Fact) -> Option<ResultSets<'_>> {
    match fact {
        Fact::Results(m) => Some(smallvec::smallvec![m.as_slice()]),
        Fact::Items(items) => present(items)
            .map(|f| match f {
                Fact::Results(m) => Some(m.as_slice()),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

impl<'t> RowWriter<'t> {
    fn rows_used(&self) -> bool {
        self.rows.get()
    }

    fn prefix(&self, slot: Slot, fact: &Fact) -> &'t str {
        self.template
            .node(slot)
            .map_or("", |node| match node.bare.as_deref() {
                Some(bare) if !function_log(fact) => bare,
                _ => node.head.as_str(),
            })
    }

    fn append_head(
        &self,
        prefix: &str,
        ns: Option<u64>,
        failed: Option<Option<&str>>,
        head: &mut String,
    ) {
        match ns {
            Some(ns) => {
                head.push_str(prefix);
                perf(ns, head);
            }
            None => head.push_str(prefix.strip_suffix(",\"perf\":").unwrap_or(prefix)),
        }
        if let Some(error) = failed {
            head.push_str(",\"failed\":true");
            if let Some(error) = error {
                head.push_str(",\"error\":");
                write_str(error, head);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn input(
        &mut self,
        head: &str,
        input: &Variable,
        open: Option<&Variable>,
        parents: &[Slot],
        merged: Option<&Variable>,
        request: &Variable,
        out: &mut String,
    ) -> bool {
        if self.count == 0 && matches!(input, Variable::Null) {
            return self.node(head, &[], out);
        }
        if self.count > 0 && open.is_some_and(|open| veq(open, input)) {
            let open = self.open.clone();
            return self.node(head, &open, out);
        }
        if !parents.is_empty() && merged.is_some_and(|merged| veq(merged, input)) {
            return self.merged_input(head, input, parents, out);
        }
        if self.count > 0 {
            out.push(',');
        }
        out.push_str(head);
        self.used.clear();
        let mark = out.len();
        out.push_str(",\"input\":");
        let ok = self.put(input, out);
        let mut merge = String::new();
        self.merge_tag(parents, &mut merge);
        let mut text = String::new();
        let candidates = [
            (open.filter(|_| self.count > 0), "", false),
            (merged.filter(|_| !parents.is_empty()), merge.as_str(), true),
            (Some(request), "\"$from\":\"request\"", false),
        ];
        for (base, tag, uses) in candidates {
            let Some(base) = base else {
                continue;
            };
            if disjoint(base, input) || self.diff_objects(base, input, !tag.is_empty()).is_none() {
                continue;
            }
            text.clear();
            if self.bag("input", &[tag], &mut text) && text.len() < out.len() - mark {
                out.truncate(mark);
                out.push_str(&text);
                self.used.clear();
                if uses {
                    self.used.extend_from_slice(parents);
                }
            }
        }
        ok
    }

    fn merged_input(
        &mut self,
        head: &str,
        input: &Variable,
        parents: &[Slot],
        out: &mut String,
    ) -> bool {
        if self.count > 0 {
            out.push(',');
        }
        out.push_str(head);
        let mark = out.len();
        out.push_str(",\"input\":{");
        self.merge_tag(parents, out);
        out.push('}');
        self.used.clear();
        self.used.extend_from_slice(parents);
        if !shorter(input, out.len() - mark - 9) {
            return true;
        }
        let at = out.len();
        out.push_str(",\"input\":");
        match self.put(input, out) && out.len() - at < at - mark {
            true => {
                out.drain(mark..at);
                self.used.clear();
            }
            false => out.truncate(at),
        }
        true
    }

    fn merge_tag(&self, parents: &[Slot], out: &mut String) {
        if parents.is_empty() {
            return;
        }
        out.push_str("\"$merge\":[");
        for (i, p) in parents.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(self.template.node(*p).map_or("null", |n| n.key.as_str()));
        }
        out.push(']');
    }

    fn diff_objects(
        &mut self,
        before: &Variable,
        after: &Variable,
        tagged: bool,
    ) -> Option<ObjectEdits> {
        self.clear_edits();
        if self.projecting.is_none() && veq(before, after) {
            return tagged.then_some(ObjectEdits::Additions);
        }
        let (Variable::Object(a), Variable::Object(b)) = (before, after) else {
            return None;
        };
        let (a, b) = (a.borrow(), b.borrow());
        let left = Members::bind(&a)?;
        let right = Members::bind(&b)?;
        let mut edits = ObjectEdits::Additions;
        for (key, value) in b.iter() {
            let old = left.get(key);
            if let Some(old) = old {
                if self.same_edit(old, value) {
                    continue;
                }
                edits = ObjectEdits::Changes;
            }
            self.touched(key, old, Some(value));
        }
        for (key, value) in a.iter() {
            if !right.contains(key) {
                edits = ObjectEdits::Changes;
                self.touched(key, Some(value), None);
            }
        }
        (tagged || !self.sets.is_empty() || !self.deletes.is_empty()).then_some(edits)
    }

    // A pass-through node reports changes to the input, including deletion
    // of the last member of a nested object. A short literal output would
    // discard that distinction. Compare only the two recorded snapshots.
    fn patch(&mut self, shown: &Shown<'_>, results: bool, out: &mut String) -> bool {
        if self.diff_objects(shown.input, shown.output, true).is_none() {
            return self.output(shown.output, out);
        }
        if self.sets.is_empty() && self.deletes.is_empty() {
            if results {
                self.output_from("input", out);
            }
            return true;
        }
        if results {
            self.bag("output", &["\"$from\":\"input\""], out)
        } else {
            self.bag("output", &[], out)
        }
    }

    // The materialized writer also handles partial paths and siblings.
    // Verify plain replacements or a pure union directly against the
    // committed object. No temporary results object, deep merge or diff.
    fn flat_results(&mut self, node: &NodeT, shown: &Shown<'_>, out: &mut String) -> bool {
        let (Fact::Results(results), Variable::Object(output)) = (shown.fact, shown.output) else {
            return false;
        };
        if shown.failed || !node.flat || results.len() != node.order.len() {
            return false;
        }
        let output = output.borrow();
        let Some(output) = Members::bind(&output) else {
            return false;
        };
        // A replacing expression can return lists and aliases unchanged.
        // Verify the committed values before using the results as its
        // default. put() still selects real references and escaped literals.
        if !results.iter().all(|(key, value)| {
            output.get(key).is_some_and(|v| {
                if node.pass {
                    matches!(
                        value,
                        Variable::Bool(_) | Variable::Number(_) | Variable::String(_)
                    ) && same_prim(value, v)
                } else {
                    super::native::stable_equal(value, v)
                }
            })
        }) {
            return false;
        }
        if node.pass && (shown.direct || output.len() != results.len()) {
            let Variable::Object(input) = shown.input else {
                return false;
            };
            let input = input.borrow();
            let Some(members) = Members::bind(&input) else {
                return false;
            };
            let overlap = results
                .iter()
                .filter(|(key, _)| members.contains(key))
                .count();
            if output.len() != input.len() + results.len() - overlap
                || !input.iter().all(|(key, v)| {
                    output.get(key).is_some_and(|after| same_prim(v, after))
                        || node.result_slot(key.as_str()).is_some()
                })
            {
                return false;
            }
            if shown.direct {
                self.output_from("input+results", out);
            } else {
                self.exact_output("input+results", shown.output, out);
            }
        } else if output.len() != results.len() {
            return false;
        }
        Census::domain("trace verified results", results.len(), 0);
        let start = out.len();
        out.push_str(",\"results\":{");
        for key in &node.order {
            out.push_str(&key.prefix);
            let value = &results[key.ordinal].1;
            match value {
                Variable::Array(_) | Variable::Object(_) => self.put(value, out),
                _ => write_variable(value, true, out),
            };
        }
        out.push('}');
        if let Some(spans) = &mut self.spans {
            if results.iter().all(|(_, cell)| {
                matches!(
                    cell,
                    Variable::Null | Variable::Bool(_) | Variable::Number(_) | Variable::String(_)
                )
            }) {
                spans.push(Span {
                    node: self.count,
                    bytes: start..out.len(),
                    field: Field::Results,
                });
            }
        }
        true
    }

    fn record(&mut self, shown: &Shown<'_>, out: &mut String) -> bool {
        let template = self.template;
        let Some(node) = template.node(shown.slot) else {
            return false;
        };
        let kind = node.kind;
        let empty = matches!(kind, Kind::Decision | Kind::Expression) && empty_fact(shown.fact);
        let pass = node.pass;
        let patch = shown.direct && pass && shown.input.is_object() && shown.output.is_object();
        if shown.direct
            && !shown.failed
            && (!pass || patch)
            && (kind == Kind::Table || empty && kind == Kind::Expression)
        {
            let ok = if patch {
                self.patch(shown, false, out)
            } else {
                self.output(shown.output, out)
            };
            if empty {
                self.empty_loop(out);
                return ok;
            }
            return self.facts(kind, shown, out) && ok;
        }
        // Only expressions need their facts to choose an output base. A child
        // decision can write its entire subtree directly into the final buffer.
        if kind == Kind::Expression && !empty {
            if self.flat_results(node, shown, out) {
                return true;
            }
            if let Some(found) = results_fact(shown.fact) {
                let mut tail = String::new();
                let mut bases = ResultBases::new();
                let direct = shown.direct && !shown.failed && node.distinct;
                let many = matches!(shown.fact, Fact::Items(_));
                let combine = direct
                    && pass
                    && (shown.joined && node.at.is_none()
                        || !found
                            .iter()
                            .any(|row| row.iter().any(|(_, value)| contains_null(value))));
                // A dotted extension can mutate a copied request object.
                // V1 describes the field snapshots at the time of the write,
                // even when another field later writes through an alias.
                let observed = direct
                    && !many
                    && !node.extended.is_empty()
                    && node.extended.iter().all(|&index| {
                        matches!(found[0].get(index), Some((_, Variable::Object(_))))
                    });
                let ok = self.result_facts(node, shown, found, combine, &mut bases, &mut tail);
                if observed && !pass {
                    out.push_str(&tail);
                    return ok;
                }
                if combine {
                    // Scalar items have no object fields to inherit. The
                    // shorter source then reconstructs the same list.
                    let items = many && node.selected(shown.input)
                        .is_some_and(|v| matches!(v, Variable::Array(a) if a.borrow().iter().any(Variable::is_object)));
                    let source = if items {
                        "input+items+results"
                    } else {
                        "input+results"
                    };
                    if observed
                        || bases
                            .iter()
                            .any(|(label, value)| *label == source && veq(value, shown.output))
                    {
                        self.output_from(source, out);
                        out.push_str(&tail);
                        if items {
                            self.items(shown.slot, out);
                        }
                        return ok;
                    }
                }
                if direct && patch {
                    let written = self.patch(shown, true, out);
                    out.push_str(&tail);
                    return written && ok;
                }
                let default = if shown.failed { "null" } else { "results" };
                let chosen = self.chosen(shown, kind, default, &bases, out);
                out.push_str(&tail);
                if matches!(chosen, Some("items+results" | "input+items+results")) {
                    out.push_str(node.items.as_deref().unwrap_or_default());
                }
                return ok && chosen != Some("");
            }
        }
        let default = match kind {
            _ if shown.failed => "null",
            Kind::Input => "request",
            Kind::Output => "null",
            Kind::Function if function_log(shown.fact) => "empty",
            _ => "input",
        };
        let chosen = self.chosen(shown, kind, default, &[], out);
        let ok = if empty {
            self.empty_loop(out);
            true
        } else {
            self.facts(kind, shown, out)
        };
        ok && chosen != Some("")
    }

    fn exact_output(
        &mut self,
        label: &'static str,
        output: &Variable,
        out: &mut String,
    ) -> Option<&'static str> {
        let mark = out.len();
        self.output_from(label, out);
        if !shorter(output, out.len() - mark - 10) {
            return Some(label);
        }
        let at = out.len();
        if self.output(output, out) && out.len() - at < at - mark {
            out.drain(mark..at);
            None
        } else {
            out.truncate(at);
            Some(label)
        }
    }

    // A nested expression can use its results as the exact output base
    // without materializing any inherited input fields. V1 compares the
    // corresponding literal only if its lower bound fits the tag.
    pub(in crate::compiled::trace) fn from_results(
        capture: &mut Capture,
        output: &Variable,
        label: &'static str,
    ) -> Option<Output> {
        if !shorter(output, r#"{"$from":""}"#.len() + label.len()) {
            return Some(Output::From(label));
        }
        Some(Output::Exact(label, capture.detach(output)?))
    }

    // Pass-through can delete a null result. In this case the raw results,
    // their non-deleting V1 union, and the committed output differ. Build
    // the extra two candidate bases only for those actual collisions.
    pub(in crate::compiled::trace) fn project_collision(
        &mut self,
        capture: &mut Capture,
        node: &NodeT,
        values: &[Variable],
        input: &Variable,
        output: &Variable,
    ) -> Option<Output> {
        let fields: Vec<_> = node
            .exprs
            .iter()
            .zip(values)
            .map(|((_, key), value)| (std::rc::Rc::<str>::from(key.as_ref()), value.clone()))
            .collect();
        let results = build_results(&fields);
        if super::native::checked_equal(&results, output)? {
            return Some(Output::Default);
        }
        let union = deep_merge(input, &results);
        let bases = [
            ("results", &results),
            ("input+results", &union),
            ("input", input),
        ];
        for &(label, base) in &bases[1..] {
            if super::native::checked_equal(base, output)? {
                return Self::from_results(capture, output, label);
            }
        }
        Census::domain("trace projected collisions", 1, 0);
        self.project_edits(capture, output, None, &bases)
    }

    // For a decision or a nested table the default is its input, and the
    // only other editable base is the empty object. Retain the actual
    // ordered edits. A packed list can change the winner at encoding.
    pub(in crate::compiled::trace) fn project_output(
        &mut self,
        capture: &mut Capture,
        input: &Variable,
        output: &Variable,
        request: Option<&Variable>,
    ) -> Option<Output> {
        if super::native::checked_equal(input, output)? {
            return Some(Output::Default);
        }
        let sources = request.map(|request| [request, input]);
        if !output.is_object() || disjoint(input, output) {
            return Some(Output::Literal(capture.output(output, sources)?));
        }
        self.project_edits(capture, output, sources, &[("input", input)])
    }

    // For an input node the default editable base is request. Its input
    // and null alternatives are both null; {} and null themselves always
    // cost less as literals than as tags. Only the request can supply a ref.
    pub(in crate::compiled::trace) fn project_entry(
        &mut self,
        capture: &mut Capture,
        request: &Variable,
        output: &Variable,
    ) -> Option<Output> {
        let sources = Some([request, &Variable::Null]);
        if !output.is_object() || disjoint(request, output) {
            return Some(Output::Literal(capture.output(output, sources)?));
        }
        self.project_edits(capture, output, sources, &[("request", request)])
    }

    fn project_edits(
        &mut self,
        capture: &mut Capture,
        output: &Variable,
        sources: Option<[&Variable; 2]>,
        bases: &[(&'static str, &Variable)],
    ) -> Option<Output> {
        let default = bases[0].0;
        let mut candidates = Vec::new();
        let blank = Variable::empty_object();
        for (label, base) in bases.iter().copied().chain([("empty", &blank)]) {
            if disjoint(base, output) {
                continue;
            }
            self.projecting = Some(true);
            let edits = self.diff_objects(base, output, false);
            if !self.projecting.take()? {
                return None;
            }
            let Some(edits) = edits else { continue };
            let last = label == "input"
                && (matches!(edits, ObjectEdits::Additions) || disjoint(&blank, output));
            if last && default == "input" && self.deletes.is_empty() {
                if let [(path, value)] = self.sets.as_slice() {
                    if let Some(prefer) = Self::single_set(output, path, value, sources) {
                        if !prefer {
                            return Some(Output::Literal(capture.output(output, sources)?));
                        }
                        Census::domain("trace selected patches", 1, 0);
                        return Some(Output::Patch(Patch {
                            from: None,
                            sets: vec![(path.clone(), capture.output(value, sources)?)],
                            deletes: Vec::new(),
                        }));
                    }
                }
            }
            self.deletes.sort_unstable();
            self.sets.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            let sets = self
                .sets
                .drain(..)
                .map(|(path, v)| Some((path, capture.output(&v, sources)?)))
                .collect::<Option<Vec<_>>>()?;
            candidates.push(Patch {
                from: (label != default).then_some(label),
                sets,
                deletes: std::mem::take(&mut self.deletes),
            });
            if last {
                break;
            }
        }
        let literal = capture.output(output, sources)?;
        if candidates.is_empty() {
            Some(Output::Literal(literal))
        } else {
            Some(Output::Priced {
                literal,
                candidates,
            })
        }
    }

    // Both alternatives emit this exact value (even when packed). Cancel
    // it and the key from the comparison. Each additional literal member
    // costs a comma, two quotes, a colon and at least one byte of value.
    // A tie still goes to the literal. No cold input is detached for a
    // proven patch. Check wide root references before using that bound.
    fn single_set(
        output: &Variable,
        path: &str,
        value: &Variable,
        sources: Option<[&Variable; 2]>,
    ) -> Option<bool> {
        let key = path.strip_prefix('/')?;
        if key.contains(['/', '~']) {
            return None;
        }
        let Variable::Object(map) = output else {
            return None;
        };
        let map = map.borrow();
        if !same_prim(Members::bind(&map)?.get(key)?, value)
            || map.iter().any(|(k, _)| k.starts_with('$'))
        {
            return None;
        }
        if map.len() == 1 {
            return Some(false);
        }
        if map.len() >= REFERENCE_FROM {
            Capture::literal(output, sources)?;
        }
        let mut min = 0;
        for (k, _) in map.iter() {
            if k.as_str() != key {
                min += k.len() + 5;
                if !literal_fits(min, 1) {
                    return Some(true);
                }
            }
        }
        None
    }

    fn chosen(
        &mut self,
        shown: &Shown<'_>,
        kind: Kind,
        default: &'static str,
        bases: &[(&'static str, Variable)],
        out: &mut String,
    ) -> Option<&'static str> {
        let output = shown.output;
        // Most records inherit their default value. Build alternatives
        // only when an override is required.
        let by_default = match default {
            "null" => veq(&Variable::Null, output),
            "request" => veq(shown.request, output),
            "input" => veq(shown.input, output),
            // result_facts builds alternatives only when the result differs.
            "results" => bases.is_empty(),
            _ => veq(&Variable::empty_object(), output),
        };
        if by_default {
            return None;
        }
        // Arrays cannot have object edits. For disjoint flat roots the
        // input and empty alternatives would both repeat every field.
        if default == "input"
            && bases.is_empty()
            && (matches!(
                output,
                Variable::Array(_) | Variable::Number(_) | Variable::Bool(_) | Variable::String(_)
            ) || disjoint(shown.input, output))
        {
            Census::domain("trace direct literals", 1, 0);
            return (!self.output(output, out)).then_some("");
        }
        let empty = Variable::empty_object();
        let common = [
            ("request", shown.request),
            ("input", shown.input),
            ("empty", &empty),
            ("null", &Variable::Null),
        ];
        let common = &common[usize::from(kind != Kind::Input)..];
        let choices = || {
            bases
                .iter()
                .map(|(label, doc)| (*label, doc))
                .chain(common.iter().copied())
        };
        if let Some((label, _)) = choices().find(|(_, doc)| veq(doc, output)) {
            return self.exact_output(label, output, out);
        }
        // Take both buffers before encoding. A dynamic value can reenter
        // the trace writer without borrowing or overwriting either string.
        let [mut text, mut winner] = OUTPUT_SCRATCH.take();
        let mut best = None;
        let mut skip_empty = false;
        for (label, doc) in choices() {
            if (skip_empty && label == "empty") || disjoint(doc, output) {
                continue;
            }
            let Some(edits) = self.diff_objects(doc, output, false) else {
                continue;
            };
            text.clear();
            let ok = match label == default {
                true => self.bag("output", &[], &mut text),
                false => self.bag("output", &["\"$from\":\"", label, "\""], &mut text),
            };
            // Starting from an empty object would repeat every added
            // subtree and also encode all unchanged input fields.
            if ok
                && label == "input"
                && default != "empty"
                && matches!(edits, ObjectEdits::Additions)
            {
                skip_empty = true;
            }
            if ok && text.len() < self.cap.get() {
                self.cap.set(text.len());
                best = Some(label);
                std::mem::swap(&mut winner, &mut text);
            }
        }
        text.clear();
        let ok = self.output(output, &mut text);
        self.cap.set(usize::MAX);
        let selected = match best {
            _ if !ok => Some(""),
            Some(label) if winner.len() < text.len() => {
                out.push_str(&winner);
                Some(label)
            }
            _ => {
                out.push_str(&text);
                None
            }
        };
        OUTPUT_SCRATCH.set([text, winner].map(|mut buffer| {
            if buffer.capacity() > KEEP_CANDIDATE_BYTES {
                return String::new();
            }
            buffer.clear();
            buffer
        }));
        selected
    }

    fn result_facts(
        &mut self,
        node: &NodeT,
        shown: &Shown<'_>,
        found: ResultSets<'_>,
        patch: bool,
        bases: &mut ResultBases,
        out: &mut String,
    ) -> bool {
        let many = matches!(shown.fact, Fact::Items(_));
        let sorted: SmallVec<[Vec<(super::value::Key, Variable)>; 1]> =
            found.iter().map(|m| sorted_results(node, m)).collect();
        let rows: SmallVec<[Option<ResultRows>; 1]> = found
            .iter()
            .zip(&sorted)
            .map(|(m, s)| result_rows(node, m, m.len() != s.len() || many && row_shaped(s)))
            .collect();
        if rows.iter().any(Option::is_some) {
            self.rows.set(true);
        }
        let mut ok = true;
        let columns = many
            && sorted.len() >= 2
            && rows.iter().all(Option::is_none)
            && sorted.first().is_some_and(|first| {
                !first.is_empty()
                    && sorted.iter().all(|m| {
                        m.len() == first.len() && m.iter().zip(first).all(|(a, b)| a.0 == b.0)
                    })
            });
        if columns {
            out.push_str(",\"resultColumns\":{");
            for (at, (key, _)) in sorted[0].iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                write_str(key, out);
                out.push(':');
                let values: Vec<Variable> = sorted.iter().map(|m| m[at].1.clone()).collect();
                ok &= self.list(&values, out);
            }
            out.push('}');
        } else {
            out.push_str(",\"results\":");
            if many {
                out.push('[');
            }
            for (i, (m, rows)) in sorted.iter().zip(&rows).enumerate() {
                if i > 0 {
                    out.push(',');
                }
                match rows {
                    Some(rows) => {
                        out.push('[');
                        for (j, (id, key, value)) in rows.iter().enumerate() {
                            if j > 0 {
                                out.push(',');
                            }
                            out.push_str("{\"id\":");
                            write_str(id, out);
                            out.push_str(",\"key\":");
                            write_str(key, out);
                            out.push_str(",\"value\":");
                            ok &= self.put(value, out);
                            out.push('}');
                        }
                        out.push(']');
                    }
                    None => {
                        out.push('{');
                        for (j, (key, value)) in m.iter().enumerate() {
                            if j > 0 {
                                out.push(',');
                            }
                            write_str(key, out);
                            out.push(':');
                            ok &= self.put(value, out);
                        }
                        out.push('}');
                    }
                }
            }
            if many {
                out.push(']');
            }
        }
        if shown.failed {
            return ok;
        }
        let at = node.at.as_deref().unwrap_or_default();
        if !at.is_empty() {
            out.push_str(node.results_at.as_deref().unwrap_or_default());
        }
        let place = |v: Variable| match at.is_empty() {
            true => v,
            false => place_at(at, v),
        };
        let built = if many {
            Variable::from_array(sorted.iter().map(|m| build_results(m)).collect())
        } else {
            build_results(&sorted[0])
        };
        let placed = place(built.clone());
        if !patch && veq(shown.output, &placed) {
            return ok;
        }
        let with_input = deep_merge(shown.input, &placed);
        bases.push(("results", placed));
        bases.push(("input+results", with_input));
        if let (true, Variable::Array(built)) = (many, built) {
            if let Some(Variable::Array(list)) = node.selected(shown.input) {
                let list = list.borrow();
                let merged: Vec<Variable> = built
                    .borrow()
                    .iter()
                    .enumerate()
                    .map(|(i, x)| match list.get(i) {
                        Some(item) => deep_merge(item, x),
                        None => x.clone(),
                    })
                    .collect();
                let placed = place(Variable::from_array(merged));
                bases.push(("input+items+results", deep_merge(shown.input, &placed)));
                bases.push(("items+results", placed));
            }
        }
        ok
    }

    fn facts(&mut self, kind: Kind, shown: &Shown<'_>, out: &mut String) -> bool {
        let data = match shown.fact {
            Fact::Data(data) => data,
            _ => &Variable::Null,
        };
        match kind {
            Kind::Switch => {
                let taken: &[u32] = match shown.fact {
                    Fact::Branches(taken) => taken,
                    _ => &[],
                };
                self.branches(shown.slot, taken, out)
            }
            Kind::Function if function_log(shown.fact) => {
                let Variable::Object(o) = data else {
                    return true;
                };
                match super::native::function_data(&o.borrow()) {
                    Some(log @ Variable::Array(a)) if !a.borrow().is_empty() => {
                        out.push_str(",\"log\":");
                        write_variable(log, true, out)
                    }
                    _ => true,
                }
            }
            Kind::Table if matches!(shown.fact, Fact::Hit(_) | Fact::Hits(_) | Fact::Items(_)) => {
                self.table(shown, out)
            }
            Kind::Decision if matches!(shown.fact, Fact::Sub { .. } | Fact::Items(_)) => {
                self.subs(shown, out)
            }
            Kind::Input | Kind::Output | Kind::Custom if matches!(data, Variable::Array(a) if a.borrow().is_empty()) =>
            {
                self.empty_loop(out);
                true
            }
            _ if matches!(data, Variable::Null) => true,
            _ => {
                out.push_str(",\"details\":");
                write_variable(data, true, out)
            }
        }
    }

    fn table(&mut self, shown: &Shown<'_>, out: &mut String) -> bool {
        let rules = match shown.fact {
            Fact::Hit(rule) => std::slice::from_ref(rule),
            Fact::Hits(rules) => rules.as_slice(),
            Fact::Items(items) => {
                self.items(shown.slot, out);
                return self.rows_per_item(
                    shown.slot,
                    items.iter().map(|fact| match fact {
                        Fact::Hit(rule) => Some(std::slice::from_ref(rule)),
                        Fact::Hits(rules) => Some(rules.as_slice()),
                        Fact::None => Some(&[][..]),
                        _ => None,
                    }),
                    out,
                );
            }
            _ => return false,
        };
        self.rows(shown.slot, rules, out)
    }

    fn open_children(&self, looped: bool, count: usize, out: &mut String) -> bool {
        let hoist = self.hoist || looped && count > 1;
        out.push_str(match (looped, hoist) {
            (true, true) => ",\"loop\":{\"path\":",
            (true, false) => ",\"loop\":[",
            (false, true) => ",\"sub\":{\"path\":",
            (false, false) => ",\"sub\":",
        });
        hoist
    }

    fn close_children<'a>(
        &mut self,
        looped: bool,
        hoist: bool,
        runs: Runs,
        source: impl Fn(usize) -> Source<'a>,
        out: &mut String,
    ) {
        match (looped, hoist) {
            (true, true) => self.iterations(&runs, source, out),
            (true, false) => out.push(']'),
            (false, true) => out.push('}'),
            (false, false) => {}
        }
        if let Some(spans) = &mut self.spans {
            // A nested child of a tracked group always hoists timings.
            // The wrapper starts before "path", even if paths() replaced
            // that member by iterationPaths.
            if let Some(first) = runs.texts.first().filter(|_| hoist) {
                spans.push(Span {
                    node: self.count,
                    bytes: first.start - "{\"path\":".len()..out.len(),
                    field: Field::Children(Box::new(Group {
                        looped,
                        ids: runs.ids,
                        texts: runs.texts,
                        spans: runs.spans,
                        ends: runs.ends,
                    })),
                });
            }
        }
    }

    fn subs(&mut self, shown: &Shown<'_>, out: &mut String) -> bool {
        let is_loop = matches!(shown.fact, Fact::Items(_));
        let subs: Option<SmallVec<[&Level; 1]>> = match shown.fact {
            Fact::Sub { level, .. } => Some(smallvec::smallvec![&**level]),
            Fact::Items(items) => present(items)
                .map(|f| match f {
                    Fact::Sub { level, .. } => Some(&**level),
                    _ => None,
                })
                .collect(),
            _ => None,
        };
        let Some(subs) = subs.filter(|subs| !subs.is_empty()) else {
            return false;
        };
        let input = shown.input;
        let mut items = None;
        let mut scoped = input.clone();
        let node = self.template.node(shown.slot).expect("decision site");
        let selected = node.selected(input);
        match (selected, is_loop) {
            (Some(Variable::Array(a)), true) => {
                out.push_str(node.items.as_deref().unwrap());
                items = Some(a);
            }
            (Some(v), false) if !veq(&v, input) => {
                out.push_str(node.scope.as_deref().unwrap());
                scoped = v;
            }
            _ => {}
        }
        let count = subs.len();
        let mut ok = true;
        let hoist = self.open_children(is_loop, count, out);
        let mut runs = Runs::default();
        let items = items.as_ref().map(|a| a.borrow());
        let request = |i: usize| {
            if is_loop {
                items
                    .as_ref()
                    .and_then(|a| a.get(i))
                    .unwrap_or(&Variable::Null)
            } else {
                &scoped
            }
        };
        let reused = self.reused || matches!(shown.fact, Fact::Sub { reused: true, .. });
        // At the root no enclosing run needs to inspect the bytes or hoist
        // timings until the consumer asks for the document. Keep a whole
        // mapped group together. Irregular children use the ordinary loop.
        if !shown.failed && (self.pending.is_some() || is_loop && count >= COLUMNS_FROM) {
            let mut capture = Capture::default();
            let calls: Option<Vec<_>> = subs
                .iter()
                .enumerate()
                .map(|(i, level)| Series::bind_child(level, request(i), &mut capture))
                .collect();
            if let Some(calls) = calls {
                if let Some(pending) = &mut self.pending {
                    pending.push(
                        out.len(),
                        Part::Children {
                            calls,
                            looped: is_loop,
                            reused,
                        },
                    );
                } else {
                    self.children(&calls, is_loop, reused, out);
                }
                return true;
            }
        }
        for (i, &level) in subs.iter().enumerate() {
            let request = request(i);
            let start = out.len();
            let mut nested = RowWriter::new(&level.template);
            nested.hoist = hoist;
            nested.reused = reused;
            runs.track(count >= COLUMNS_FROM || self.spans.is_some(), &mut nested);
            ok &= nested.level(level, request, shown.failed && i + 1 == count, out);
            if nested.rows_used() {
                self.rows.set(true);
            }
            if hoist && is_loop {
                runs.push(start, nested, out);
            } else if hoist && self.spans.is_some() {
                self.timings.extend(nested.timings.iter().copied());
                runs.push(start, nested, out);
            } else if hoist {
                self.timings.extend(nested.timings);
            }
        }
        self.close_children(is_loop, hoist, runs, |i| Source::Level(subs[i]), out);
        ok
    }

    pub(in crate::compiled::trace) fn children(
        &mut self,
        calls: &[Series],
        looped: bool,
        reused: bool,
        out: &mut String,
    ) {
        let hoist = self.hoist || looped && calls.len() > 1;
        Census::domain("trace encoded children", calls.len(), 0);
        let mut runs = Runs::default();
        for call in calls {
            let start = out.len();
            let mut child = RowWriter::new(&call.template);
            child.hoist = hoist;
            child.reused = reused || self.reused;
            runs.track(
                calls.len() >= COLUMNS_FROM || self.spans.is_some(),
                &mut child,
            );
            out.push_str("{\"nodes\":[");
            child.series(call, out);
            out.push_str("]}");
            if hoist && looped {
                runs.push(start, child, out);
            } else if hoist && self.spans.is_some() {
                self.timings.extend(child.timings.iter().copied());
                runs.push(start, child, out);
            } else if hoist {
                self.timings.extend(child.timings);
            }
        }
        self.close_children(looped, hoist, runs, |i| Source::Call(&calls[i]), out);
    }

    fn iterations<'a>(
        &mut self,
        runs: &Runs,
        source: impl Fn(usize) -> Source<'a>,
        out: &mut String,
    ) {
        let rows = &runs.timings;
        let uniform = runs.texts.len() == 1;
        match runs.texts.as_slice() {
            [first, _, ..] => runs.paths(first.start, source, out),
            _ => {
                out.push_str(",\"iterations\":");
                push_digits(runs.ids.len(), out);
            }
        }
        let width = rows.first().map_or(0, Timings::len);
        let column = |j: usize| rows.iter().map(move |row| row[j]);
        if self.hoist {
            match rows.len() > 1 && rows.iter().all(|row| row.len() == width) {
                true => (0..width).for_each(|j| self.timings.extend(column(j))),
                false => self.timings.extend(rows.iter().flatten().copied()),
            }
        } else if uniform && rows.len() >= COLUMNS_FROM {
            out.push_str(",\"timingColumns\":[[");
            comma(out, 0..width, |j, out| digits(out, column(j)));
            out.push_str("]]");
        } else {
            out.push_str(",\"timings\":[");
            comma(out, rows, |row, out| digits(out, row.iter().copied()));
            out.push(']');
        }
        out.push('}');
    }

    fn level(
        &mut self,
        level: &Level,
        request: &Variable,
        failing: bool,
        out: &mut String,
    ) -> bool {
        out.push_str("{\"nodes\":[");
        let ok = self.records(level, request, failing.then_some(None), &[], out);
        out.push_str("]}");
        ok
    }

    fn edge_input<'v>(
        &self,
        record: &'v super::collect::Record,
        outputs: &[Option<&'v Variable>],
        request: &'v Variable,
    ) -> &'v Variable {
        let input = &record.input;
        let Some((&parent, rest)) = record.parents.split_first() else {
            return input;
        };
        let output = |slot: Slot| outputs.get(slot as usize).copied().flatten();
        let Some(first) = output(parent) else {
            return input;
        };
        let Variable::Object(base) = first else {
            return input;
        };
        let from_input = self
            .template
            .node(parent)
            .is_some_and(|n| n.kind == Kind::Input);
        if rest.is_empty() {
            // A sibling may have written through an alias since the input
            // node ran. The trace describes the original edge.
            return if from_input
                && input.is_object()
                && self.open.as_slice() != record.parents.as_slice()
            {
                first
            } else {
                input
            };
        }
        // Null results and deletions of absent fields leave the receiver
        // untouched. Native columns can materialize it twice, so use the
        // source edge for the same reference the row writer would see.
        let base = base.borrow();
        if base.len() < REFERENCE_FROM {
            return input;
        }
        let Some(base) = Members::bind(&base) else {
            return input;
        };
        if !rest.iter().all(|&slot| match output(slot) {
            Some(Variable::Null) => true,
            Some(Variable::Object(fields)) => fields
                .borrow()
                .iter()
                .all(|(key, value)| matches!(value, Variable::Null) && !base.contains(key)),
            _ => false,
        }) || !veq(first, input)
        {
            return input;
        }
        if from_input && veq(request, first) {
            request
        } else {
            first
        }
    }

    fn timing(&mut self, ns: u64) -> Option<u64> {
        let duration = if self.reused { 0 } else { ns };
        let timing = self
            .hoist
            .then(|| super::core::duration_perf(std::time::Duration::from_nanos(duration)))
            .and_then(Result::ok);
        self.timings.extend(timing);
        timing.is_none().then_some(duration)
    }

    pub(in crate::compiled::trace) fn series(&mut self, series: &Series, out: &mut String) {
        let ns = self.timing(series.ns);
        let node = self.template.node(series.slot).expect("input site");
        self.append_head(&node.head, ns, None, out);
        if let Some(entry) = &series.entry {
            self.bound_output(0, entry, out);
        }
        out.push('}');
        self.inherited(&series.tail, out);
    }

    fn bound_output(&mut self, node: usize, output: &Output, out: &mut String) {
        let start = out.len();
        if let Some(chosen) = output.write(out) {
            if let Some(spans) = &mut self.spans {
                spans.push(Span {
                    node,
                    bytes: start..out.len(),
                    field: Field::Output(chosen),
                });
            }
        }
    }

    fn finish_results(&mut self, node: usize, start: usize, out: &mut String) {
        out.push('}');
        if let Some(spans) = &mut self.spans {
            spans.push(Span {
                node,
                bytes: start..out.len(),
                field: Field::Results,
            });
        }
    }

    fn inherited(&mut self, steps: &[Step], out: &mut String) {
        Census::domain("trace encoded edits", steps.len(), 0);
        for (index, step) in steps.iter().enumerate() {
            self.count = index + 1;
            out.push(',');
            let ns = self.timing(step.ns);
            let node = self.template.node(step.slot).expect("inherited site");
            self.append_head(&node.head, ns, None, out);
            if step.empty_input {
                out.push_str(",\"input\":{}");
            }
            match &step.edit {
                Edit::Output => {}
                Edit::Bound(bound) => {
                    self.bound_output(index + 1, &bound.output, out);
                    match &bound.detail {
                        Detail::Decision {
                            scope,
                            calls,
                            reused,
                        } => {
                            if calls.is_empty() {
                                self.empty_loop(out);
                            } else {
                                scope.write(node, out);
                                self.open_children(node.looped, calls.len(), out);
                                self.children(calls, node.looped, *reused, out);
                            }
                        }
                        Detail::Results(values) => {
                            let start = out.len();
                            out.push_str(",\"results\":{");
                            for key in &node.order {
                                out.push_str(&key.prefix);
                                values[key.ordinal].write(out);
                            }
                            self.finish_results(index + 1, start, out);
                        }
                        Detail::Table { hits, ends } => {
                            self.table_hits(step.slot, node, hits, ends, out);
                        }
                    }
                }
                Edit::Published(publication) => self.published(step.slot, node, publication, out),
                Edit::Branches(hits) => {
                    self.branches(step.slot, hits, out);
                }
                Edit::Results(values) => {
                    if node.pass {
                        self.output_from("input+results", out);
                    }
                    let start = out.len();
                    out.push_str(",\"results\":{");
                    for key in &node.order {
                        out.push_str(&key.prefix);
                        values[key.ordinal].write(out);
                    }
                    self.finish_results(index + 1, start, out);
                }
            }
            out.push('}');
        }
    }

    pub(in crate::compiled::trace) fn projected_results(
        &mut self,
        node: &NodeT,
        columns: &[Vec<Variable>],
        items: bool,
    ) -> String {
        let mut out = String::new();
        if node.wrapped_patch()
            && columns.len() < REFERENCE_FROM
            && columns.iter().any(|c| matches!(c[0], Variable::Null))
        {
            // A null disables input+results. The proven fresh head is the
            // only changed member. Price its additions in commit order,
            // including the ordinary ancestor replacement and tie rules.
            // Each leaf contributes once on both sides of every comparison,
            // so using the wire text of a native date preserves this choice.
            let path = node.at.as_deref().expect("wrapped result");
            let fields = Variable::empty_object();
            for ((_, key), values) in node.exprs.iter().zip(columns) {
                fields.escaped_insert(key, values[0].clone());
            }
            self.touched(&path[0], None, Some(&place_at(&path[1..], fields)));
            self.bag("output", &["\"$from\":\"input\""], &mut out);
            Census::domain("trace added result subtrees priced", 1, 0);
        } else if node.pass {
            let label = if items {
                "input+items+results"
            } else {
                "input+results"
            };
            self.output_from(label, &mut out);
        }
        let many = node.looped && columns[0].len() > 1;
        out.push_str(match (many, node.looped) {
            (true, _) => ",\"resultColumns\":{",
            (_, true) => ",\"results\":[{",
            _ => ",\"results\":{",
        });
        for key in &node.order {
            out.push_str(&key.prefix);
            let values = &columns[key.ordinal];
            if many {
                self.list(values, &mut out);
            } else {
                self.put(&values[0], &mut out);
            }
        }
        out.push('}');
        if node.looped && !many {
            out.push(']');
        }
        out.push_str(node.results_at.as_deref().unwrap_or_default());
        if items {
            out.push_str(node.items.as_deref().unwrap_or_default());
        }
        out
    }

    fn published(&mut self, slot: Slot, node: &NodeT, publication: &Publication, out: &mut String) {
        let (payload, hits, ends) = match publication {
            Publication::Results(fragment) => return out.push_str(fragment.text()),
            Publication::Table {
                payload,
                hits,
                ends,
            } => (payload, hits, ends),
        };
        payload.write(node, out);
        self.table_hits(slot, node, hits, ends, out);
    }

    fn table_hits(
        &mut self,
        slot: Slot,
        node: &NodeT,
        hits: &[u32],
        ends: &[usize],
        out: &mut String,
    ) {
        if node.looped {
            self.items(slot, out);
            let mut start = 0;
            self.rows_per_item(
                slot,
                ends.iter().map(|&end| {
                    let rules = &hits[start..end];
                    start = end;
                    Some(rules)
                }),
                out,
            );
        } else {
            self.rows(slot, hits, out);
        }
    }

    pub(in crate::compiled::trace) fn root_series(&mut self, series: Series, out: &mut String) {
        if let Some(pending) = &mut self.pending {
            pending.push(out.len(), Part::Root(std::sync::Arc::new(series)));
        } else if let Some(reuse) = self.reuse {
            reuse.row(&series, out, |out| self.series(&series, out));
        } else {
            self.series(&series, out);
        }
    }

    pub(crate) fn records(
        &mut self,
        level: &Level,
        request: &Variable,
        failure: Option<Option<&str>>,
        mixed: &[bool],
        out: &mut String,
    ) -> bool {
        if let Some(series) = Series::bind(level, request) {
            self.root_series(series, out);
            return true;
        }
        let mut outputs: SmallVec<[Option<&Variable>; 8]> =
            SmallVec::from_elem(None, self.template.nodes.len());
        let mut head = String::new();
        let mut frontier = Frontier::default();
        let mut live = vec![false; self.template.nodes.len()];
        if let Some(series) = &level.prefix {
            if let Some(pending) = &mut self.pending {
                pending.push(out.len(), Part::Root(series.clone()));
            } else {
                self.series(series, out);
            }
            for (slot, value) in &level.sources {
                outputs[*slot as usize] = Some(value);
            }
            let last = series.tail.last().expect("nonempty prefix").slot;
            self.count = series.tail.len() + 1;
            self.open.push(last);
            live[last as usize] = true;
        }
        let total = level.records.len();
        let mut ok = true;
        for (at, record) in level.records.iter().enumerate() {
            let failed =
                failure.is_some() && at + 1 == total && matches!(record.output, Variable::Null);
            let ns = self.timing(record.ns);
            head.clear();
            self.append_head(
                self.prefix(record.slot, &record.fact),
                ns,
                if failed { failure } else { None },
                &mut head,
            );
            self.sources(
                request,
                record
                    .parents
                    .iter()
                    .filter_map(|p| Some((*p, (*outputs.get(*p as usize)?)?.clone()))),
            );
            let input = self.edge_input(record, &outputs, request);
            // The decoder inherits the open outputs. Verify that projection
            // directly and construct a merged object only for an explicit edit.
            let same = self.open.as_slice() == record.parents.as_slice();
            let inherited = same
                && self.count > 0
                && if record.parents.len() > 4 {
                    frontier
                        .merge(&outputs, &self.open)
                        .is_some_and(|open| veq(&open, input))
                } else {
                    let parts: SmallVec<[&Variable; 4]> = record
                        .parents
                        .iter()
                        .filter_map(|p| outputs.get(*p as usize).copied().flatten())
                        .collect();
                    parts.len() == record.parents.len() && super::native::merges_to(&parts, input)
                };
            let mut direct = inherited;
            ok &= if inherited {
                self.node(&head, &record.parents, out)
            } else {
                let open = frontier.merge(&outputs, &self.open);
                let merged = if same {
                    open.clone()
                } else {
                    Frontier::default().merge(&outputs, &record.parents)
                };
                direct = merged.as_ref().is_some_and(|v| veq(v, input));
                self.input(
                    &head,
                    input,
                    open.as_ref(),
                    &record.parents,
                    merged.as_ref(),
                    request,
                    out,
                )
            };
            self.clear_edits();
            ok &= self.record(
                &Shown {
                    slot: record.slot,
                    input,
                    output: &record.output,
                    fact: &record.fact,
                    request,
                    failed,
                    direct: self.root
                        && direct
                        && !(mixed.get(record.slot as usize) == Some(&true)
                            && matches!(&record.fact, Fact::Items(items) if !items.is_empty())),
                    joined: record.parents.len() > 1,
                },
                out,
            );
            self.end(record.slot, out, &mut live, &mut frontier);
            if let Some(slot) = outputs.get_mut(record.slot as usize) {
                *slot = Some(&record.output);
            }
        }
        if let Some(steps) = &level.inherited {
            self.inherited(steps, out);
        }
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_buffers_keep_literal_and_base_ties_in_wire_order() {
        use serde_json::json;
        let template = Template::new([]);
        let mut writer = RowWriter::new(&template);
        let input = Variable::from(json!({"abcde":1}));
        let output = Variable::from(json!({"abcde":1,"z":2}));
        let shown = Shown {
            slot: 0,
            input: &input,
            output: &output,
            request: &output,
            fact: &Fact::None,
            failed: false,
            direct: false,
            joined: false,
        };
        let mut out = String::from("prefix");
        let buffers = [String::with_capacity(512), String::with_capacity(512)];
        let pointers = buffers.each_ref().map(|s| s.as_ptr());
        OUTPUT_SCRATCH.set(buffers);
        // The literal and the edit setting /z both cost 27 bytes.
        assert_eq!(
            writer.chosen(&shown, Kind::Decision, "input", &[], &mut out),
            None
        );
        assert_eq!(out, r#"prefix,"output":{"abcde":1,"z":2}"#);
        assert_eq!(writer.cap.get(), usize::MAX);

        let kept = "k".repeat(100);
        let base = Variable::from(json!({"kept":kept,"n/a~":1}));
        let changed = Variable::from(json!({"kept":kept,"n/a~":2}));
        let shown = Shown {
            input: &Variable::Null,
            output: &changed,
            request: &changed,
            ..shown
        };
        // The first edit loses to a shorter tagged edit. The last base
        // ties it. A non-input node must not use the matching request.
        let bases = [
            ("results", Variable::from(json!({"kept":""}))),
            ("input+results", base.clone()),
            ("input+items+results", Variable::Null),
            ("items+results", base),
        ];
        let mark = out.len();
        assert_eq!(
            writer.chosen(&shown, Kind::Expression, "results", &bases, &mut out),
            Some("input+results")
        );
        assert_eq!(
            &out[mark..],
            r#","output":{"$from":"input+results","$set":{"/n~1a~0":2}}"#
        );
        assert_eq!(writer.cap.get(), usize::MAX);
        let buffers = OUTPUT_SCRATCH.take();
        assert!(buffers.iter().all(String::is_empty));
        assert!(buffers.iter().all(|s| pointers.contains(&s.as_ptr())));
    }

    #[test]
    fn candidate_scratch_is_bounded_across_nested_and_failed_records() {
        use serde_json::json;
        let template = Template::new([]);
        let before = Variable::from(json!({"a":"old"}));
        let after = Variable::from(json!({"a":"x".repeat(KEEP_CANDIDATE_BYTES + 1)}));
        let shown = Shown {
            slot: 0,
            input: &before,
            output: &after,
            request: &before,
            fact: &Fact::None,
            failed: false,
            direct: false,
            joined: false,
        };
        // While another writer owns both buffers a nested call gets fresh
        // storage. Neither the literal nor the losing edit may be retained.
        OUTPUT_SCRATCH.set([String::with_capacity(128), String::with_capacity(128)]);
        let mut outer = OUTPUT_SCRATCH.take();
        outer[0].push_str("outer");
        let mut child = RowWriter::new(&template);
        let mut out = String::new();
        assert_eq!(
            child.chosen(&shown, Kind::Decision, "input", &[], &mut out),
            None
        );
        assert_eq!(out, format!(r#","output":{}"#, after.to_value()));
        assert!(OUTPUT_SCRATCH.take().iter().all(|s| s.capacity() == 0));
        assert_eq!(outer[0], "outer");
        assert_eq!(child.cap.get(), usize::MAX);

        let failed = Shown {
            failed: true,
            output: &Variable::Null,
            ..shown
        };
        let mark = out.len();
        assert_eq!(
            child.chosen(&failed, Kind::Decision, "null", &[], &mut out),
            None
        );
        assert_eq!(out.len(), mark);
        assert!(OUTPUT_SCRATCH.take().iter().all(|s| s.capacity() == 0));
    }

    #[test]
    fn references_require_a_unique_source_path_and_checked_log_and_merge_slots() {
        use super::super::native::function_data;
        use zen_types::symbol::Symbol;
        use zen_types::variable::{Shape, VariableMap};

        let key = Symbol::from("saved/~");
        let log = Symbol::from("log");
        let items = Variable::from_array(vec![Variable::Bool(true); REFERENCE_FROM]);
        let duplicate =
            VariableMap::from_shape(Shape::of([&key, &key]), [Variable::Null, items.clone()]);
        let missing = VariableMap::from_shape(Shape::of([&key, &log]), [items.clone()]);
        assert!(function_data(&missing).is_none());
        for fields in [duplicate, missing] {
            let source = Variable::from_object(fields);
            let mut out = String::new();
            assert!(!reference(&[("request", source.clone())], &items, &mut out));
            assert!(out.is_empty());
            let patch =
                Variable::from_object(VariableMap::from_shape(Shape::of([&log]), [items.clone()]));
            let merged = deep_merge(&source, &patch);
            let object = merged.as_object().unwrap();
            let fields = object.borrow();
            let checked = Members::bind(&fields).unwrap();
            assert_eq!(checked.get(&key), Some(&items));
            assert_eq!(checked.get(&log), Some(&items));
        }
        let source =
            Variable::from_object(VariableMap::from_shape(Shape::of([&key]), [items.clone()]));
        let mut out = String::new();
        assert!(reference(&[("request", source)], &items, &mut out));
        assert_eq!(out, r#"{"$ref":"request/saved~1~0"}"#);
    }

    #[test]
    fn nested_frontier_merges_only_the_last_visible_value_of_each_incoming_key() {
        use serde_json::json;
        use zen_types::symbol::Symbol;
        use zen_types::variable::{Shape, VariableMap};

        let name = Symbol::from("x");
        let absent = Symbol::from("missing");
        let repeated = |last: Variable| {
            place_at(
                &["z"],
                Variable::from_object(VariableMap::from_shape(
                    Shape::of([&name, &name, &absent]),
                    [json!({"hidden":1}).into(), last],
                )),
            )
        };
        let left: Variable = json!({"z":{"x":{"keep":1}}}).into();
        let right = repeated(json!({"b":2}).into());
        let last = repeated(Variable::empty_object());
        let parts = [Some(&left), Some(&right), Some(&last)];
        let mut frontier = Frontier::default();
        let first = frontier.merge(&parts, &[0, 1]).unwrap();
        let next = frontier.merge(&parts, &[0, 1, 2]).unwrap();
        let expected = json!({"z":{"x":{"keep":1,"b":2}}});
        assert_eq!(next.to_value(), expected);
        assert_eq!(first.to_value(), expected);
        assert_eq!(deep_merge(&right, &left).to_value(), expected);
        assert_eq!(left.to_value(), json!({"z":{"x":{"keep":1}}}));
        assert_eq!(right.to_value(), json!({"z":{"x":{"b":2}}}));
    }

    #[test]
    fn outstanding_outputs_match_a_fresh_merge_after_growth_and_removal() {
        use serde_json::json;
        let mut values = [
            json!({"key":{"a":1,"b":2},"keep":7}),
            json!({"key":{"a":null},"array":[1,2]}),
            json!({"keep":null,"key":{"b":3,"c":4}}),
            json!({"key":{"a":8},"last":1}),
            json!({"key":{"c":null},"keep":0}),
            json!(null),
            json!({"key":{"b":10}}),
            json!({"key":{"a":11},"extra":true}),
            json!({"array":[false],"keep":5}),
        ]
        .map(Variable::from);
        let reversed = Variable::empty_object();
        reversed.dot_insert("key.c", Variable::Null);
        reversed.dot_insert("key.a", Variable::Bool(true));
        reversed.dot_insert("keep", Variable::Null);
        values[4] = reversed;
        let original = values.each_ref().map(Variable::to_string);
        let outputs = values.each_ref().map(Some);
        let template = Template::new([]);
        let mut writer = RowWriter::new(&template);
        let mut frontier = Frontier::default();
        let mut live = vec![false; values.len()];
        let mut retained = Vec::new();
        let mut out = String::new();
        let sequence: &[(&[Slot], &[Slot])] = &[
            (&[], &[0]),
            (&[], &[0, 1]),
            (&[], &[0, 1, 2]),
            (&[1, 0], &[2, 3]),
            (&[1], &[2, 3, 4]),
            (&[], &[2, 3, 4, 5]),
            (&[], &[2, 3, 4, 5, 6]),
            (&[5, 2, 6], &[3, 4, 7]),
            (&[], &[3, 4, 7, 8]),
        ];
        for (index, &(consumed, expected)) in sequence.iter().enumerate() {
            writer.used.extend_from_slice(consumed);
            writer.end(index as Slot, &mut out, &mut live, &mut frontier);
            assert_eq!(writer.open.as_slice(), expected);
            let fresh = expected
                .iter()
                .map(|&i| values[i as usize].clone())
                .reduce(|a, b| deep_merge(&a, &b))
                .unwrap();
            let merged = frontier.merge(&outputs, &writer.open).unwrap();
            assert_eq!(merged.to_string(), fresh.to_string());
            retained.push((merged, fresh.to_string()));
        }
        assert_eq!(values.each_ref().map(Variable::to_string), original);
        for (result, expected) in retained {
            assert_eq!(result.to_string(), expected);
        }
    }

    #[test]
    fn nested_integer_records_round_trip_through_runs_and_picks() {
        use super::super::{core, value};

        for ints in [
            (0..40).map(|i| 9 - 3 * i).collect::<Vec<i64>>(),
            vec![5; 40],
            [1, 10, 10, -9, 3].repeat(9),
        ] {
            let path = "detail.a\"b.score";
            let rows: Vec<_> = ints
                .iter()
                .map(|&n| {
                    let value = Variable::empty_object();
                    value.dot_insert(path, Variable::Number(n.into()));
                    value
                })
                .collect();
            let mut encoded = String::new();
            assert_eq!(pack_list(&rows, &mut encoded), Some(true));
            let decoded = core::unpack(&value::parse(&encoded).unwrap()).unwrap();
            let expected = value::from_variable(&Variable::from_array(rows));
            assert!(value::eq(&decoded, &expected));
        }
        for ints in [vec![1, 2, 3], vec![i64::MAX; 8]] {
            let values: Vec<_> = ints
                .into_iter()
                .map(|v| Variable::Number(v.into()))
                .collect();
            assert!(pack_list(&values, &mut String::new()).is_none());
        }
    }

    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn deeply_nested_trace_values_are_written_through_to_the_leaf() {
        let template = Template::new([]);
        let writer = RowWriter::new(&template);
        let mut out = String::new();
        const DEPTH: usize = 16_000;
        // Keep each level alive separately so teardown uses a bounded stack.
        let mut levels = vec![Variable::Bool(true)];
        for _ in 0..DEPTH {
            let outer = Variable::empty_object();
            outer.dot_insert("a", levels.last().unwrap().clone());
            levels.push(outer);
        }
        assert!(writer.put(levels.last().unwrap(), &mut out));
        while levels.pop().is_some() {}
        assert_eq!(
            out,
            format!("{}true{}", r#"{"a":"#.repeat(DEPTH), "}".repeat(DEPTH))
        );
    }

    #[test]
    fn identity_of_a_retained_empty_array_changes_the_price_of_nested_deletions() {
        use serde_json::json;
        let template = Template::new([]);
        let mut writer = RowWriter::new(&template);
        let before = Variable::from(json!({
            "a":{"b":[[]],"long_deleted_one":null,"long_deleted_two":null}
        }));
        let after = Variable::from(json!({"a":{"b":[[]]}}));
        assert!(writer.diff_objects(&before, &after, false).is_some());
        assert_eq!(writer.sets.len(), 1);
        assert_eq!(writer.sets[0].0, "/a");
        assert!(writer.deletes.is_empty());
        after.dot_insert("a.b", before.dot("a.b").unwrap());
        assert!(writer.diff_objects(&before, &after, false).is_some());
        assert!(writer.sets.is_empty());
        assert_eq!(writer.deletes.len(), 2);
    }

    #[test]
    fn only_new_top_level_subtrees_are_pure_additions() {
        let template = Template::new([]);
        let mut writer = RowWriter::new(&template);
        let input = Variable::from(serde_json::json!({"a": {"b": [1, 2]}}));
        let output = Variable::from(serde_json::json!({"a": {"b": [1, 2]}, "p": {"q": 3}}));
        assert!(matches!(
            writer.diff_objects(&input, &output, false),
            Some(ObjectEdits::Additions)
        ));
        assert!(matches!(
            writer.diff_objects(&output, &input, false),
            Some(ObjectEdits::Changes)
        ));
        let reordered = Variable::from(serde_json::json!({"a": {"b": [2, 1]}, "p": {"q": 3}}));
        assert!(matches!(
            writer.diff_objects(&input, &reordered, false),
            Some(ObjectEdits::Changes)
        ));
    }

    #[test]
    fn large_literals_do_not_replace_the_merge_with_an_empty_input() {
        let template = Template::new(["a", "b", "c", "d"].map(|id| {
            let node = serde_json::json!({"id":id,"name":id,"type":"inputNode"});
            Some(std::sync::Arc::new(serde_json::from_value(node).unwrap()))
        }));
        let mut writer = RowWriter::new(&template);
        let mut out = String::new();
        writer.sources(&Variable::Null, std::iter::empty());
        let short = serde_json::json!([1, 4, 2, 6, 9, 3, 7, 5]);
        let input = Variable::from(short.clone());
        assert!(writer.merged_input(r#"{"id":"join""#, &input, &[0, 1, 2, 3], &mut out));
        out.push('}');
        let doc: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(doc["input"], short);

        out.clear();
        let input = Variable::from(serde_json::json!([
            17, 96, 78, 57, 382, 579, 840, 950, 1002
        ]));
        assert!(writer.merged_input(r#"{"id":"join""#, &input, &[0, 1, 2, 3], &mut out));
        out.push('}');
        let doc: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            doc["input"]["$merge"],
            serde_json::json!(["a", "b", "c", "d"])
        );
    }
}
