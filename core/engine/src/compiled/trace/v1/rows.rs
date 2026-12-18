use super::collect::{Fact, Level, NodeT, Slot, Template};
use super::core::escape_seg;
use super::native::{
    build_results, deep_merge, empty_fact, function_log, place_at, present, result_rows,
    row_shaped, same_prim, scope_of, sorted_results, veq, vpath, write_variable, Kind, ResultRows,
};
use super::value::write_str;
use smallvec::SmallVec;
use zen_types::variable::Variable;

const COLUMNS_FROM: usize = 16;

enum ObjectEdits {
    Additions,
    Changes,
}

pub struct RowWriter<'t> {
    sources: SmallVec<[(&'t str, Variable); 2]>,
    template: &'t Template,
    open: SmallVec<[Slot; 8]>,
    count: usize,
    used: SmallVec<[Slot; 8]>,
    path: String,
    sets: Vec<(String, Variable, Option<Box<str>>)>,
    deletes: Vec<String>,
    partial: bool,
    missed: std::cell::Cell<bool>,
    rows: std::cell::Cell<bool>,
    hoist: bool,
    reused: bool,
    timings: Vec<u64>,
    packed: std::cell::RefCell<super::value::FastMap<usize, (Variable, Option<Box<str>>)>>,
    cap: std::cell::Cell<usize>,
    varied: bool,
}

impl crate::compiled::graph::data::EditSink for RowWriter<'_> {
    fn diff_at(&mut self, pointer: &str, before: Option<&Variable>, after: Option<&Variable>) {
        self.path.clear();
        self.path.push_str(pointer);
        let mut path = std::mem::take(&mut self.path);
        self.diff(&mut path, before, after);
        self.path = path;
    }

    fn mark(&self) -> (usize, usize) {
        (self.sets.len(), self.deletes.len())
    }

    fn reset(&mut self, mark: (usize, usize)) {
        self.sets.truncate(mark.0);
        self.deletes.truncate(mark.1);
    }
}

impl<'t> RowWriter<'t> {
    pub fn new(template: &'t Template) -> Self {
        Self {
            sources: SmallVec::new(),
            template,
            open: SmallVec::new(),
            count: 0,
            used: SmallVec::new(),
            path: String::new(),
            sets: Vec::new(),
            deletes: Vec::new(),
            partial: false,
            missed: std::cell::Cell::new(false),
            rows: std::cell::Cell::new(false),
            hoist: false,
            reused: false,
            timings: Vec::new(),
            packed: Default::default(),
            cap: std::cell::Cell::new(usize::MAX),
            varied: false,
        }
    }

    pub(crate) fn referable(value: &Variable) -> bool {
        match value {
            Variable::Array(a) => {
                let a = a.borrow();
                a.len() >= 8 || a.iter().any(Self::referable)
            }
            Variable::Object(o) => {
                let o = o.borrow();
                o.len() >= 8 || o.iter().any(|(_, x)| Self::referable(x))
            }
            _ => false,
        }
    }

    pub(crate) fn put(&self, value: &Variable, out: &mut String) -> bool {
        if self.partial && Self::referable(value) {
            self.missed.set(true);
            return true;
        }
        self.put_value(value, out)
    }

    pub fn request_only(&mut self) {
        self.sources.clear();
        self.partial = true;
        self.missed.set(false);
    }

    pub fn missed(&self) -> bool {
        self.missed.get()
    }

    pub fn retry(&mut self) {
        self.sets.clear();
        self.deletes.clear();
        self.missed.set(false);
    }

    pub fn begin(&mut self, header: &str, seed: Option<u64>, out: &mut String) {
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

    pub fn open(&self) -> &[Slot] {
        &self.open
    }

    pub fn first(&self) -> bool {
        self.count == 0
    }

    pub fn head(&self, slot: Slot, ns: u64, out: &mut String) {
        out.push_str(self.template.node(slot).map_or("", |n| n.head.as_str()));
        perf(ns, out);
    }

    pub fn node(&mut self, head: &str, parents: &[Slot], out: &mut String) -> bool {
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

    pub fn end(&mut self, slot: Slot, out: &mut String) {
        out.push('}');
        if !self.used.is_empty() {
            match self.open == self.used {
                true => self.open.clear(),
                false => {
                    let used = std::mem::take(&mut self.used);
                    self.open.retain(|x| !used.contains(x));
                    self.used = used;
                }
            }
            self.used.clear();
        }
        self.open.push(slot);
        self.count += 1;
    }

    pub fn touched(&mut self, key: &str, before: Option<&Variable>, after: Option<&Variable>) {
        self.path.clear();
        escape_seg(key, &mut self.path);
        let mut path = std::mem::take(&mut self.path);
        self.diff(&mut path, before, after);
        self.path = path;
    }

    pub fn set_text(&mut self, pointer: &str, text: String) {
        self.sets
            .push((pointer.to_string(), Variable::Null, Some(text.into())));
    }

    pub fn vary(&mut self) {
        self.varied = true;
    }

    pub fn varied(&mut self) -> bool {
        std::mem::take(&mut self.varied)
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
                for (k, _) in x.iter() {
                    if !y.contains_key_str(k) {
                        escape_seg(k, path);
                        cost += path.len() + 3;
                        self.deletes.push(path.clone());
                        path.truncate(mark);
                    }
                }
                for (k, v) in y.iter() {
                    let was = x.get_str(k);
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
            (Some(a), _) if veq(a, b) => return (None, 0, true),
            _ => {
                let (len, cost) = self.set(path, b);
                return (len, cost, false);
            }
        }
        if self.sets.len() + self.deletes.len() <= sets + deletes + 1 {
            return (measured(b, &lens, false), cost, kept);
        }
        let len = measured(b, &lens, true).unwrap_or_default();
        if path.len() + 4 + len >= cost || kept && matches!(b, Variable::Object(_)) {
            return (Some(len), cost, kept);
        }
        self.sets.truncate(sets);
        self.deletes.truncate(deletes);
        self.sets.push((path.clone(), b.clone(), None));
        (Some(len), path.len() + 4 + len, false)
    }

    // Price each new subtree once. Keep the child edits unless replacing
    // the whole object is cheaper. A single edit keeps its precise path.
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn added(&mut self, path: &mut String, value: &Variable) -> (usize, usize) {
        let mark = path.len();
        let len = match value {
            Variable::Object(map) if !map.borrow().is_empty() => {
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
                if self.sets.len() == start + 1 || mark + 4 + len >= cost {
                    return (len, cost);
                }
                self.sets.truncate(start);
                len
            }
            _ => size(value),
        };
        self.sets.push((path.clone(), value.clone(), None));
        (len, mark + 4 + len)
    }

    fn set(&mut self, path: &str, b: &Variable) -> (Option<usize>, usize) {
        let len = size(b);
        self.sets.push((path.to_string(), b.clone(), None));
        (Some(len), path.len() + 4 + len)
    }

    pub fn edits(&mut self, from: Option<&str>, out: &mut String) -> bool {
        if self.sets.is_empty() && self.deletes.is_empty() {
            if let Some(from) = from {
                self.output_from(from, out);
            }
            return true;
        }
        match from {
            Some(from) => self.bag("output", &["\"$from\":\"", from, "\""], out),
            None => self.bag("output", &[], out),
        }
    }

    fn bag(&mut self, field: &str, tag: &[&str], out: &mut String) -> bool {
        self.deletes.sort_unstable();
        self.sets.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        out.push_str(",\"");
        out.push_str(field);
        out.push_str("\":{");
        let mut first = true;
        if tag.iter().any(|piece| !piece.is_empty()) {
            tag.iter().for_each(|piece| out.push_str(piece));
            first = false;
        }
        if !self.deletes.is_empty() {
            if !first {
                out.push(',');
            }
            first = false;
            out.push_str("\"$delete\":[");
            for (i, p) in self.deletes.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_str(p, out);
            }
            out.push(']');
        }
        let mut ok = true;
        if !self.sets.is_empty() {
            if !first {
                out.push(',');
            }
            out.push_str("\"$set\":{");
            for (i, (p, v, text)) in self.sets.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_str(p, out);
                out.push(':');
                match text {
                    Some(text) => out.push_str(text),
                    None => ok &= self.put(v, out),
                }
            }
            out.push('}');
        }
        out.push('}');
        self.sets.clear();
        self.deletes.clear();
        ok
    }

    pub fn output_from(&mut self, label: &str, out: &mut String) {
        out.push_str(",\"output\":{\"$from\":\"");
        out.push_str(label);
        out.push_str("\"}");
    }

    pub fn output(&mut self, value: &Variable, out: &mut String) -> bool {
        out.push_str(",\"output\":");
        self.put(value, out)
    }

    pub fn sources(&mut self, request: &Variable, parents: impl Iterator<Item = (Slot, Variable)>) {
        self.partial = false;
        self.sources.clear();
        self.sources.push(("request", request.clone()));
        for (slot, value) in parents {
            let Some(node) = self.template.node(slot) else {
                continue;
            };
            self.sources.push((node.source.as_str(), value));
        }
    }

    pub fn list(&mut self, items: &[Variable], out: &mut String) -> bool {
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

    pub fn results<'v>(
        &mut self,
        slot: Slot,
        entries: impl Iterator<Item = (&'v str, Variable)>,
        out: &mut String,
    ) -> bool {
        out.push_str(",\"results\":{");
        let mut ok = true;
        for (i, (k, v)) in entries.enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_str(k, out);
            out.push(':');
            ok &= self.put(&v, out);
        }
        out.push('}');
        if let Some(at) = self
            .template
            .node(slot)
            .and_then(|n| n.results_at.as_deref())
        {
            out.push_str(at);
        }
        ok
    }

    pub fn results_with<'v>(
        &mut self,
        slot: Slot,
        entries: impl Iterator<Item = (&'v str, &'v Variable, Option<&'v str>)>,
        out: &mut String,
    ) -> bool {
        out.push_str(",\"results\":{");
        let mut ok = true;
        for (key, value, text) in entries {
            out.push_str(key);
            match text {
                Some(text) => out.push_str(text),
                None => ok &= self.put(value, out),
            }
        }
        out.push('}');
        if let Some(at) = self
            .template
            .node(slot)
            .and_then(|n| n.results_at.as_deref())
        {
            out.push_str(at);
        }
        ok
    }

    pub fn items(&mut self, slot: Slot, out: &mut String) -> bool {
        match self.template.node(slot).and_then(|n| n.items.as_deref()) {
            Some(items) => {
                out.push_str(items);
                true
            }
            None => false,
        }
    }

    pub fn empty_loop(&mut self, out: &mut String) {
        out.push_str(",\"loop\":[]");
    }

    pub fn results_list(&mut self, slot: Slot, items: &[Variable], out: &mut String) -> bool {
        out.push_str(",\"results\":");
        let ok = self.list(items, out);
        if let Some(at) = self
            .template
            .node(slot)
            .and_then(|n| n.results_at.as_deref())
        {
            out.push_str(at);
        }
        ok
    }

    pub fn result_columns<'v>(
        &mut self,
        slot: Slot,
        columns: impl Iterator<Item = (&'v str, Vec<Variable>)>,
        out: &mut String,
    ) -> bool {
        out.push_str(",\"resultColumns\":{");
        let mut ok = true;
        for (label, values) in columns {
            out.push_str(label);
            ok &= self.list(&values, out);
        }
        out.push('}');
        if let Some(at) = self
            .template
            .node(slot)
            .and_then(|n| n.results_at.as_deref())
        {
            out.push_str(at);
        }
        ok
    }

    pub fn results_open(&mut self, out: &mut String) {
        out.push_str(",\"results\":[");
    }

    pub fn result_item<'v>(
        &mut self,
        first: bool,
        entries: impl Iterator<Item = (&'v str, Variable)>,
        out: &mut String,
    ) -> bool {
        if !first {
            out.push(',');
        }
        out.push('{');
        let mut ok = true;
        for (i, (k, v)) in entries.enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_str(k, out);
            out.push(':');
            ok &= write_variable(&v, true, out);
        }
        out.push('}');
        ok
    }

    pub fn results_close(&mut self, slot: Slot, out: &mut String) {
        out.push(']');
        if let Some(at) = self
            .template
            .node(slot)
            .and_then(|n| n.results_at.as_deref())
        {
            out.push_str(at);
        }
    }

    pub fn rows(&mut self, slot: Slot, rules: &[u32], out: &mut String) -> bool {
        let Some(node) = self.template.node(slot) else {
            return false;
        };
        if rules.is_empty() {
            return true;
        }
        out.push_str(",\"rows\":");
        row_list(node, rules, out)
    }

    pub fn rows_per_item<'r>(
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

    pub fn expected(
        &self,
        slot: Slot,
        before: Option<&Variable>,
        results: &[Vec<(&str, Variable)>],
        looped: bool,
    ) -> Option<Variable> {
        let node = self.template.node(slot)?;
        let built = |entries: &Vec<(&str, Variable)>| {
            let keyed: Vec<(super::value::Key, Variable)> = entries
                .iter()
                .map(|(k, v)| (std::rc::Rc::from(*k), v.clone()))
                .collect();
            build_results(&keyed)
        };
        let at = node
            .at
            .as_deref()
            .map(super::core::dotted)
            .unwrap_or_default();
        let place = |v: Variable| match at.is_empty() {
            true => v,
            false => place_at(&at, v),
        };
        let placed = match looped {
            false => place(built(results.first()?)),
            true => {
                let list: Vec<Variable> = match before {
                    None => results.iter().map(built).collect(),
                    Some(before) => {
                        let items_at = super::core::dotted(node.items_at.as_deref()?);
                        let items = vpath(before, &items_at)?;
                        let items = items.as_array()?;
                        let items = items.borrow();
                        results
                            .iter()
                            .enumerate()
                            .map(|(i, r)| match items.get(i) {
                                Some(item) => deep_merge(item, &built(r)),
                                None => built(r),
                            })
                            .collect()
                    }
                };
                place(Variable::from_array(list))
            }
        };
        Some(match before {
            Some(before) => deep_merge(before, &placed),
            None => placed,
        })
    }

    pub fn branches(&mut self, slot: Slot, taken: &[u32], out: &mut String) -> bool {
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

pub fn list_texts(text: &str, ends: &[u32], marks: &[u64], out: &mut String) {
    let count = ends.len();
    let item = |i: usize| {
        let start = match i {
            0 => 0,
            _ => ends[i - 1] as usize,
        };
        &text[start..ends[i] as usize]
    };
    if count < 4 {
        out.push('[');
        for i in 0..count {
            if i > 0 {
                out.push(',');
            }
            out.push_str(item(i));
        }
        out.push(']');
        return;
    }
    let mut seen: super::value::FastMap<(&str, u64), u32> = Default::default();
    let mut firsts: Vec<usize> = Vec::new();
    let mut at: Vec<u32> = Vec::with_capacity(count);
    for i in 0..count {
        let next = firsts.len() as u32;
        let found = *seen.entry((item(i), marks[i])).or_insert(next);
        if found == next {
            firsts.push(i);
        }
        at.push(found);
    }
    write_indexed(&at, firsts.len(), |k| item(firsts[k]), out);
}

pub fn perf(ns: u64, out: &mut String) {
    match super::core::duration_perf(std::time::Duration::from_nanos(ns)) {
        Ok(n) => out.push_str(itoa::Buffer::new().format(n)),
        Err(text) => write_str(&text, out),
    }
}

pub fn null_free(v: &Variable) -> bool {
    match v {
        Variable::Null => false,
        Variable::Array(a) => a.borrow().iter().all(null_free),
        Variable::Object(o) => o.borrow().iter().all(|(_, x)| null_free(x)),
        _ => true,
    }
}

pub fn merge_exact(base: &Variable, patch: &Variable) -> bool {
    let (Variable::Object(a), Variable::Object(b)) = (base, patch) else {
        return true;
    };
    if std::rc::Rc::ptr_eq(a, b) {
        return true;
    }
    let (a, b) = (a.borrow(), b.borrow());
    b.iter().all(|(k, v)| match v {
        Variable::Null => false,
        Variable::Object(_) => a.get(k).is_none_or(|x| merge_exact(x, v)),
        _ => true,
    })
}

fn reference(sources: &[(&str, Variable)], v: &Variable, out: &mut String) -> bool {
    let same = |a: &Variable| match (a, v) {
        (Variable::Array(x), Variable::Array(y)) => std::rc::Rc::ptr_eq(x, y),
        (Variable::Object(x), Variable::Object(y)) => std::rc::Rc::ptr_eq(x, y),
        _ => false,
    };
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
        for (k, child) in o.borrow().iter() {
            if same(child) {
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

thread_local! {
    static UNRESOLVED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn unresolved(reset: bool) -> bool {
    UNRESOLVED.with(|unresolved| match reset {
        true => unresolved.replace(false),
        false => unresolved.get(),
    })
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
    fn put_value(&self, v: &Variable, out: &mut String) -> bool {
        // A candidate that already exceeds the shortest encoding cannot
        // win, even if all remaining values can be written as references.
        if out.len() > self.cap.get() {
            return true;
        }
        let sources = &self.sources;
        let big = match v {
            Variable::Array(a) => a.borrow().len() >= 8,
            Variable::Object(o) => o.borrow().len() >= 8,
            _ => false,
        };
        if big {
            if reference(sources, v, out) {
                return true;
            }
            UNRESOLVED.with(|unresolved| unresolved.set(true));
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
                    ok &= self.put_value(x, out);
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
                    ok &= self.put_value(x, out);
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

fn write_ints(packed: super::core::PackedInts, prefix: &str, suffix: &str, out: &mut String) {
    use super::core::Packing;
    let literal = |v: i64, out: &mut String| {
        out.push_str(prefix);
        out.push_str(itoa::Buffer::new().format(v));
        out.push_str(suffix);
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

// Encode a list of single-path records without constructing nested maps
// for each item. The ordinary writer handles sparse and mixed records.
pub(crate) fn integer_records(path: &str, ints: &[i64]) -> Option<String> {
    let mut prefix = String::new();
    let mut suffix = String::new();
    for key in path.split('.') {
        prefix.push('{');
        write_str(key, &mut prefix);
        prefix.push(':');
        suffix.push('}');
    }
    let packed = super::core::pack_record_ints(ints, prefix.len() + suffix.len())?;
    let mut out = String::new();
    write_ints(packed, &prefix, &suffix, &mut out);
    Some(out)
}

fn pack_list(items: &[Variable], out: &mut String) -> Option<bool> {
    if let Some(ints) = int_list(items) {
        let packed = super::core::pack_ints(&ints)?;
        write_ints(packed, "", "", out);
        return Some(true);
    }
    if !may_pack(items) {
        return None;
    }
    let list = super::value::Val::arr(items.iter().map(super::value::from_variable).collect());
    let packed = super::core::pack(&super::core::escape(&list));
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
                _ => x
                    .iter()
                    .all(|(k, p)| y.get_str(k).is_some_and(|q| may_follow(p, q))),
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

#[derive(Default)]
struct Runs {
    texts: Vec<std::ops::Range<usize>>,
    ids: Vec<u32>,
    found: super::value::FastMap<Box<str>, u32>,
    timings: Vec<Vec<u64>>,
}

impl Runs {
    fn push(&mut self, start: usize, timings: Vec<u64>, out: &mut String) {
        let (seen, text) = out.split_at(start);
        let known = match self.texts.first() {
            Some(first) if seen[first.clone()] == *text => Some(0),
            _ => self.found.get(text).copied(),
        };
        let id = known.unwrap_or(self.texts.len() as u32);
        match known {
            Some(_) => out.truncate(start),
            None => {
                // The first path is compared in place above.
                if id != 0 {
                    self.found.insert(text.into(), id);
                }
                self.texts.push(start..out.len());
            }
        }
        self.ids.push(id);
        self.timings.push(timings);
    }

    fn paths(&self, base: usize, out: &mut String) {
        let body = out.split_off(base);
        let text = |id: usize| &body[self.texts[id].start - base..self.texts[id].end - base];
        out.truncate(base - "\"path\":".len());
        out.push_str("\"iterationPaths\":");
        let long = self.ids.len() >= COLUMNS_FROM;
        if long && self.texts.len() * 2 > self.ids.len() {
            let packed = (0..self.texts.len())
                .map(|id| {
                    let body = text(id);
                    let path = super::value::parse(body).ok()?;
                    if body.contains("\"$runs\"") || body.contains("\"$pick\"") {
                        super::core::unpack(&path).ok()
                    } else {
                        Some(path)
                    }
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
    output.borrow().iter().all(|(key, value)| {
        !key.starts_with('$')
            && !matches!(value, Variable::Object(map) if !map.borrow().is_empty())
            && !base.contains_key(key)
    })
}

fn shorter(v: &Variable, limit: usize) -> bool {
    let mut budget = limit as isize;
    lower_len(v, &mut budget)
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

pub struct Shown<'v> {
    pub slot: Slot,
    pub input: &'v Variable,
    pub output: &'v Variable,
    pub fact: &'v Fact,
    pub request: &'v Variable,
    pub failed: bool,
}

type ResultSets<'a> = SmallVec<[&'a [(std::sync::Arc<str>, Variable)]; 1]>;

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
    pub fn rows_used(&self) -> bool {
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

    pub fn head_of(
        &self,
        slot: Slot,
        fact: &Fact,
        ns: Option<u64>,
        failed: Option<Option<&str>>,
    ) -> String {
        let mut head = String::new();
        self.append_head(self.prefix(slot, fact), ns, failed, &mut head);
        head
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
    pub fn input(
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

    pub fn merged_input(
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
        // The request-only pass can defer writing a large literal until
        // sources are available. Its empty buffer is not a shorter input.
        if !shorter(input, out.len() - mark - 9) || (self.partial && Self::referable(input)) {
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
        self.retry();
        if veq(before, after) {
            return tagged.then_some(ObjectEdits::Additions);
        }
        let (Variable::Object(a), Variable::Object(b)) = (before, after) else {
            return None;
        };
        let (a, b) = (a.borrow(), b.borrow());
        let mut edits = ObjectEdits::Additions;
        for (key, value) in b.iter() {
            let old = a.get(key);
            if let Some(old) = old {
                if veq(old, value) {
                    continue;
                }
                edits = ObjectEdits::Changes;
            }
            self.touched(key, old, Some(value));
        }
        for (key, value) in a.iter() {
            if !b.contains_key(key) {
                edits = ObjectEdits::Changes;
                self.touched(key, Some(value), None);
            }
        }
        (tagged || !self.sets.is_empty() || !self.deletes.is_empty()).then_some(edits)
    }

    pub fn record(&mut self, shown: &Shown<'_>, out: &mut String) -> bool {
        let template = self.template;
        let Some(node) = template.node(shown.slot) else {
            return false;
        };
        let (kind, attrs) = Kind::of(&node.node);
        let empty = matches!(kind, Kind::Decision | Kind::Expression) && empty_fact(shown.fact);
        // Only expressions need their facts to choose an output base. A child
        // decision can write its entire subtree directly into the final buffer.
        if kind == Kind::Expression && !empty {
            if let Some(found) = results_fact(shown.fact) {
                let mut tail = String::new();
                let mut bases = Vec::new();
                let ok = self.result_facts(node, shown, found, &mut bases, &mut tail);
                let default = if shown.failed { "null" } else { "results" };
                let chosen = self.chosen(shown, kind, default, bases, out);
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
        let chosen = self.chosen(shown, kind, default, Vec::new(), out);
        let ok = if empty {
            self.empty_loop(out);
            true
        } else {
            self.facts(kind, attrs, shown, out)
        };
        ok && chosen != Some("")
    }

    fn chosen(
        &mut self,
        shown: &Shown<'_>,
        kind: Kind,
        default: &'static str,
        mut bases: Vec<(&'static str, Variable)>,
        out: &mut String,
    ) -> Option<&'static str> {
        let output = shown.output;
        // Most records inherit their default value. Do not build candidate
        // objects, or clone the source values, until an override is required.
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
        if kind == Kind::Input {
            bases.push(("request", shown.request.clone()));
        }
        bases.push(("input", shown.input.clone()));
        bases.push(("empty", Variable::empty_object()));
        bases.push(("null", Variable::Null));
        let mark = out.len();
        let exact = bases
            .iter()
            .find(|(_, doc)| veq(doc, output))
            .map(|(label, _)| *label);
        if let Some(label) = exact {
            self.output_from(label, out);
            if !shorter(output, out.len() - mark - 10) {
                return exact;
            }
            let mut text = String::new();
            let ok = self.output(output, &mut text);
            if ok && text.len() < out.len() - mark {
                out.truncate(mark);
                out.push_str(&text);
                return None;
            }
            return exact;
        }
        let mut best: Option<(&'static str, String)> = None;
        let mut text = String::new();
        let mut skip_empty = false;
        for (label, doc) in &bases {
            if (skip_empty && *label == "empty") || disjoint(doc, output) {
                continue;
            }
            let Some(edits) = self.diff_objects(doc, output, false) else {
                continue;
            };
            text.clear();
            let ok = match *label == default {
                true => self.bag("output", &[], &mut text),
                false => self.bag("output", &["\"$from\":\"", label, "\""], &mut text),
            };
            // Starting from an empty object would repeat every added
            // subtree and also encode all unchanged input fields.
            if ok
                && *label == "input"
                && default != "empty"
                && matches!(edits, ObjectEdits::Additions)
            {
                skip_empty = true;
            }
            if ok && text.len() < self.cap.get() {
                self.cap.set(text.len());
                best = Some((label, std::mem::take(&mut text)));
            }
        }
        text.clear();
        let ok = self.output(output, &mut text);
        self.cap.set(usize::MAX);
        if !ok {
            return Some("");
        }
        match best {
            Some((label, edits)) if edits.len() < text.len() => {
                out.push_str(&edits);
                Some(label)
            }
            _ => {
                out.push_str(&text);
                None
            }
        }
    }

    fn result_facts(
        &mut self,
        node: &NodeT,
        shown: &Shown<'_>,
        found: ResultSets<'_>,
        bases: &mut Vec<(&'static str, Variable)>,
        out: &mut String,
    ) -> bool {
        let many = matches!(shown.fact, Fact::Items(_));
        let sorted: SmallVec<[Vec<(super::value::Key, Variable)>; 1]> =
            found.iter().map(|m| sorted_results(m)).collect();
        let rows: SmallVec<[Option<ResultRows>; 1]> = found
            .iter()
            .zip(&sorted)
            .map(|(m, s)| result_rows(node, m, many && row_shaped(s)))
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
        let at = node
            .at
            .as_deref()
            .map(super::core::dotted)
            .unwrap_or_default();
        if !at.is_empty() {
            out.push_str(node.results_at.as_deref().unwrap_or_default());
        }
        let place = |v: Variable| match at.is_empty() {
            true => v,
            false => place_at(&at, v),
        };
        let built = if many {
            Variable::from_array(sorted.iter().map(|m| build_results(m)).collect())
        } else {
            build_results(&sorted[0])
        };
        let placed = place(built.clone());
        if veq(shown.output, &placed) {
            return ok;
        }
        let with_input = deep_merge(shown.input, &placed);
        bases.push(("results", placed));
        bases.push(("input+results", with_input));
        if let (true, Variable::Array(built), Some(items_at)) =
            (many, built, node.items_at.as_deref())
        {
            if let Some(Variable::Array(list)) = vpath(shown.input, &super::core::dotted(items_at))
            {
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

    fn facts(
        &mut self,
        kind: Kind,
        attrs: Option<&zen_types::decision::TransformAttributes>,
        shown: &Shown<'_>,
        out: &mut String,
    ) -> bool {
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
                match o.borrow().get_str("log") {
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
                self.subs(attrs, shown, out)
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

    fn subs(
        &mut self,
        attrs: Option<&zen_types::decision::TransformAttributes>,
        shown: &Shown<'_>,
        out: &mut String,
    ) -> bool {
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
        match (scope_of(input, attrs), is_loop) {
            (Some((p, Variable::Array(a))), true) => {
                out.push_str(",\"items\":");
                write_str(&p, out);
                items = Some(a);
            }
            (Some((p, v)), false) if !veq(&v, input) => {
                out.push_str(",\"scope\":");
                write_str(&p, out);
                scoped = v;
            }
            _ => {}
        }
        let count = subs.len();
        let mut ok = true;
        let hoist = self.hoist || is_loop && count > 1;
        out.push_str(match (is_loop, hoist) {
            (true, true) => ",\"loop\":{\"path\":",
            (true, false) => ",\"loop\":[",
            (false, true) => ",\"sub\":{\"path\":",
            (false, false) => ",\"sub\":",
        });
        let mut runs = Runs::default();
        let items = items.as_ref().map(|a| a.borrow());
        for (i, level) in subs.into_iter().enumerate() {
            let request = if is_loop {
                items
                    .as_ref()
                    .and_then(|a| a.get(i))
                    .unwrap_or(&Variable::Null)
            } else {
                &scoped
            };
            let start = out.len();
            let mut nested = RowWriter::new(&level.template);
            nested.hoist = hoist;
            nested.reused = self.reused || matches!(shown.fact, Fact::Sub { reused: true, .. });
            ok &= nested.level(level, request, shown.failed && i + 1 == count, out);
            if nested.rows_used() {
                self.rows.set(true);
            }
            if hoist && is_loop {
                runs.push(start, nested.timings, out);
            } else if hoist {
                self.timings.extend(nested.timings);
            }
        }
        match (is_loop, hoist) {
            (true, true) => self.iterations(runs, out),
            (true, false) => out.push(']'),
            (false, true) => {
                out.push('}');
            }
            (false, false) => {}
        }
        ok
    }

    fn iterations(&mut self, runs: Runs, out: &mut String) {
        let rows = &runs.timings;
        let uniform = runs.texts.len() == 1;
        match runs.texts.as_slice() {
            [first, _, ..] => runs.paths(first.start, out),
            _ => {
                out.push_str(",\"iterations\":");
                push_digits(runs.ids.len(), out);
            }
        }
        let width = rows.first().map_or(0, Vec::len);
        let column = |j: usize| rows.iter().map(move |row| row[j]);
        if self.hoist {
            match rows.len() > 1 && rows.iter().all(|row| row.len() == width) {
                true => (0..width).for_each(|j| self.timings.extend(column(j))),
                false => self.timings.extend(rows.iter().flatten()),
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
        let mut outputs: SmallVec<[Option<&Variable>; 8]> =
            SmallVec::from_elem(None, self.template.nodes.len());
        let mut head = String::new();
        let merge = |outputs: &[Option<&Variable>], slots: &[Slot]| -> Option<Variable> {
            let mut merged: Option<Variable> = None;
            for slot in slots {
                let value = (*outputs.get(*slot as usize)?)?;
                merged = Some(match merged {
                    None => value.clone(),
                    Some(cur) => deep_merge(&cur, value),
                });
            }
            merged
        };
        out.push_str("{\"nodes\":[");
        let total = level.records.len();
        let mut ok = true;
        for (at, record) in level.records.iter().enumerate() {
            let failed = failing && at + 1 == total && matches!(record.output, Variable::Null);
            let duration = if self.reused { 0 } else { record.ns };
            let timing = self
                .hoist
                .then(|| super::core::duration_perf(std::time::Duration::from_nanos(duration)))
                .and_then(Result::ok);
            self.timings.extend(timing);
            let ns = timing.is_none().then_some(duration);
            head.clear();
            self.append_head(
                self.prefix(record.slot, &record.fact),
                ns,
                failed.then_some(None),
                &mut head,
            );
            self.sources(
                request,
                record
                    .parents
                    .iter()
                    .filter_map(|p| Some((*p, (*outputs.get(*p as usize)?)?.clone()))),
            );
            // The decoder inherits the open outputs. Verify that projection
            // directly and construct a merged object only for an explicit edit.
            let same = self.open.as_slice() == record.parents.as_slice();
            let inherited = same && self.count > 0 && {
                let parts: SmallVec<[&Variable; 4]> = record
                    .parents
                    .iter()
                    .filter_map(|p| outputs.get(*p as usize).copied().flatten())
                    .collect();
                parts.len() == record.parents.len()
                    && super::native::merges_to(&parts, &record.input)
            };
            ok &= if inherited {
                self.node(&head, &record.parents, out)
            } else {
                let open = merge(&outputs, &self.open);
                let merged = if same {
                    open.clone()
                } else {
                    merge(&outputs, &record.parents)
                };
                self.input(
                    &head,
                    &record.input,
                    open.as_ref(),
                    &record.parents,
                    merged.as_ref(),
                    request,
                    out,
                )
            };
            self.retry();
            ok &= self.record(
                &Shown {
                    slot: record.slot,
                    input: &record.input,
                    output: &record.output,
                    fact: &record.fact,
                    request,
                    failed,
                },
                out,
            );
            self.end(record.slot, out);
            if let Some(slot) = outputs.get_mut(record.slot as usize) {
                *slot = Some(&record.output);
            }
        }
        out.push_str("]}");
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn column_records_pack_like_materialized_runs_and_picks() {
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
            let mut expected = String::new();
            assert_eq!(pack_list(&rows, &mut expected), Some(true));
            assert_eq!(integer_records(path, &ints).unwrap(), expected);
        }
        assert!(integer_records("a.b", &[1, 2, 3]).is_none());
        assert!(integer_records("a.b", &[i64::MAX; 8]).is_none());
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
    fn deferred_literals_do_not_replace_the_merge_with_an_empty_input() {
        let template = Template::new([]);
        let mut writer = RowWriter::new(&template);
        let mut out = String::new();
        writer.request_only();
        let input = Variable::from(serde_json::json!([1, 2, 3, 4, 5, 6, 7, 8]));
        assert!(writer.merged_input(r#"{"id":"join""#, &input, &[0, 1, 2, 3], &mut out));
        out.push('}');
        let doc: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(doc["input"]["$merge"].as_array().unwrap().len(), 4);
    }
}
