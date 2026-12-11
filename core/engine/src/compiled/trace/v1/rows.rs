use super::collect::{Fact, Hit, Level, NodeT, RuleT, Slot, Template};
use super::core::escape_seg;
use super::native::{
    build_results, deep_merge, empty_fact, function_log, hit_text, looped, place_at, present,
    result_rows, row_shaped, same_prim, scope_of, sorted_results, veq, vpath, write_clean, Kind,
    ResultRows,
};
use super::value::write_str;
use smallvec::SmallVec;
use zen_types::variable::Variable;

pub struct RowWriter<'t> {
    sources: Vec<(&'t str, Variable)>,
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
    timings: Vec<u64>,
    packed: std::cell::RefCell<super::value::FastMap<usize, (Variable, Option<Box<str>>)>>,
}

impl<'t> RowWriter<'t> {
    pub fn new(template: &'t Template) -> Self {
        Self {
            sources: Vec::new(),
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
            timings: Vec::new(),
            packed: Default::default(),
        }
    }

    fn referable(value: &Variable) -> bool {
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

    fn put(&self, value: &Variable, out: &mut String) -> bool {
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

    pub fn begin(
        &mut self,
        engine: Option<&str>,
        evaluation: Option<&super::Evaluation>,
        out: &mut String,
    ) {
        self.open.clear();
        self.count = 0;
        self.used.clear();
        out.push_str("{\"version\":1,\"kind\":\"graph\"");
        if let Some(engine) = engine {
            out.push_str(",\"engine\":");
            write_str(engine, out);
        }
        if let Some(e) = evaluation {
            e.write(out);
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

    pub fn diff_at(&mut self, pointer: &str, before: Option<&Variable>, after: Option<&Variable>) {
        self.path.clear();
        self.path.push_str(pointer);
        let mut path = std::mem::take(&mut self.path);
        self.diff(&mut path, before, after);
        self.path = path;
    }

    fn diff(
        &mut self,
        path: &mut String,
        before: Option<&Variable>,
        after: Option<&Variable>,
    ) -> (Option<usize>, usize) {
        let (sets, deletes) = (self.sets.len(), self.deletes.len());
        let mark = path.len();
        let Some(b) = after else {
            if before.is_none() {
                return (Some(0), 0);
            }
            self.deletes.push(path.clone());
            return (Some(0), path.len() + 3);
        };
        let mut lens: SmallVec<[Option<usize>; 8]> = SmallVec::new();
        let mut cost = 0;
        match (before, b) {
            (None, Variable::Object(y)) if !y.borrow().is_empty() => {
                for (k, v) in y.borrow().iter() {
                    escape_seg(k, path);
                    let (n, c) = self.diff(path, None, Some(v));
                    path.truncate(mark);
                    lens.push(n);
                    cost += c;
                }
            }
            (None, _) => return self.set(path, b),
            (Some(a), _) if same_prim(a, b) => return (None, 0),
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
                    escape_seg(k, path);
                    let (n, c) = self.diff(path, x.get_str(k), Some(v));
                    path.truncate(mark);
                    lens.push(n);
                    cost += c;
                }
            }
            (Some(Variable::Array(x)), Variable::Array(y))
                if x.borrow().len() == y.borrow().len() =>
            {
                for (i, (p, q)) in x.borrow().iter().zip(y.borrow().iter()).enumerate() {
                    path.push('/');
                    push_digits(i, path);
                    let (n, c) = self.diff(path, Some(p), Some(q));
                    path.truncate(mark);
                    lens.push(n);
                    cost += c;
                }
            }
            (Some(a), _) if veq(a, b) => return (None, 0),
            _ => return self.set(path, b),
        }
        if self.sets.len() + self.deletes.len() <= sets + deletes + 1 {
            return (measured(b, &lens, false), cost);
        }
        let len = measured(b, &lens, true).unwrap_or_default();
        if path.len() + 4 + len >= cost {
            return (Some(len), cost);
        }
        self.sets.truncate(sets);
        self.deletes.truncate(deletes);
        self.sets.push((path.clone(), b.clone(), None));
        (Some(len), path.len() + 4 + len)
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
            ok &= write_clean(&v, true, out);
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

    pub fn looped_rules(
        &mut self,
        slot: Slot,
        hits: impl Iterator<Item = (usize, u32)>,
        out: &mut String,
    ) -> bool {
        let Some(node) = self.template.node(slot).filter(|n| n.looped) else {
            return false;
        };
        let mut texts: Vec<String> = Vec::new();
        let mut keys: Vec<(u32, Option<usize>)> = Vec::new();
        let mut at: Vec<u32> = Vec::new();
        let mut next = 0usize;
        for (item, rule) in hits {
            let Some(entry) = node.rules.get(rule as usize) else {
                return false;
            };
            let marker = (item != next).then_some(item);
            next = item + 1;
            let key = (rule, marker);
            let k = match keys.iter().position(|x| *x == key) {
                Some(k) => k,
                None => {
                    let mut text = String::with_capacity(entry.head.len() + 16);
                    text.push_str(&entry.head);
                    if let Some(item) = marker {
                        text.push_str(",\"item\":");
                        push_digits(item, &mut text);
                    }
                    text.push('}');
                    texts.push(text);
                    keys.push(key);
                    keys.len() - 1
                }
            };
            at.push(k as u32);
        }
        out.push_str(&super::collect::RuleT::listing(
            keys.iter()
                .filter_map(|(rule, _)| node.rules.get(*rule as usize)),
        ));
        out.push_str(",\"rules\":");
        if emit_packed(&at, texts.len(), |k| texts[k].as_str(), out) {
            return true;
        }
        out.push('[');
        for (i, k) in at.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&texts[*k as usize]);
        }
        out.push(']');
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

    pub fn hits(
        &mut self,
        slot: Slot,
        hits: &[super::collect::Hit],
        single: bool,
        scope: &Variable,
        out: &mut String,
    ) -> bool {
        let Some(node) = self.template.node(slot).filter(|n| !n.scoped && !n.looped) else {
            return false;
        };
        out.push_str(&super::collect::RuleT::listing(
            hits.iter()
                .filter_map(|hit| node.rules.get(hit.rule as usize)),
        ));
        out.push_str(match single {
            true => ",\"rule\":",
            false => ",\"rules\":[",
        });
        for (i, hit) in hits.iter().enumerate() {
            let Some(rule) = node.rules.get(hit.rule as usize) else {
                return false;
            };
            if i > 0 {
                out.push(',');
            }
            if !super::native::hit_text(rule, hit, Some(scope), None, out) {
                return false;
            }
        }
        if !single {
            out.push(']');
        }
        true
    }

    pub fn rule(&mut self, slot: Slot, rule: u32, out: &mut String) -> bool {
        let Some(rule) = self
            .template
            .node(slot)
            .filter(|n| !n.scoped)
            .and_then(|n| n.rules.get(rule as usize))
        else {
            return false;
        };
        out.push_str(&rule.listed);
        out.push_str(",\"rule\":");
        out.push_str(&rule.head);
        out.push('}');
        true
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
    let mut packed = false;
    if count >= 4 {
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
        if !(firsts.len() * 2 > count && (1..count).all(|i| at[i] != at[i - 1])) {
            packed = emit_packed(&at, firsts.len(), |k| item(firsts[k]), out);
        }
    }
    if !packed {
        out.push('[');
        for i in 0..count {
            if i > 0 {
                out.push(',');
            }
            out.push_str(item(i));
        }
        out.push(']');
    }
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

pub fn reserved(v: &Variable) -> bool {
    let mut clean: SmallVec<[*const (); 8]> = SmallVec::new();
    reserved_in(v, &mut clean)
}

fn reserved_in(v: &Variable, clean: &mut SmallVec<[*const (); 8]>) -> bool {
    match v {
        Variable::Array(a) => a.borrow().iter().any(|x| {
            matches!(x, Variable::Array(_) | Variable::Object(_)) && reserved_in(x, clean)
        }),
        Variable::Object(o) => {
            let o = o.borrow();
            match o.slots() {
                Some((shape, values)) => {
                    let at = shape as *const _ as *const ();
                    if !clean.contains(&at) {
                        if shape.keys().iter().any(|k| &**k == "$nodes") {
                            return true;
                        }
                        if clean.len() < 64 {
                            clean.push(at);
                        }
                    }
                    values.iter().any(|x| {
                        matches!(x, Variable::Array(_) | Variable::Object(_))
                            && reserved_in(x, clean)
                    })
                }
                None => o
                    .iter()
                    .any(|(k, x)| &**k == "$nodes" || reserved_in(x, clean)),
            }
        }
        _ => false,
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

    fn put_value(&self, v: &Variable, out: &mut String) -> bool {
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
                if o.iter()
                    .any(|(k, _)| k.starts_with('$') && &**k != "$nodes")
                {
                    drop(o);
                    return write_clean(v, true, out);
                }
                out.push('{');
                let mut ok = true;
                let mut first = true;
                let mut entries: SmallVec<[(&str, &Variable); 8]> =
                    o.iter().map(|(k, x)| (&**k, x)).collect();
                if o.shape().is_none() {
                    entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
                }
                for (k, x) in entries {
                    if k == "$nodes" {
                        continue;
                    }
                    if !first {
                        out.push(',');
                    }
                    first = false;
                    write_str(k, out);
                    out.push(':');
                    ok &= self.put_value(x, out);
                }
                out.push('}');
                ok
            }
            _ => write_clean(v, true, out),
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

fn pack_list(items: &[Variable], out: &mut String) -> Option<bool> {
    use super::core::Packing;
    if let Some(ints) = int_list(items) {
        let packed = super::core::pack_ints(&ints)?;
        match packed {
            Packing::Runs(runs) => {
                out.push_str("{\"$runs\":[");
                for (i, (v, n, d)) in runs.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push('[');
                    out.push_str(itoa::Buffer::new().format(*v));
                    if *n > 1 || d.is_some() {
                        out.push(',');
                        push_digits(*n, out);
                    }
                    if let Some(d) = d {
                        out.push(',');
                        out.push_str(itoa::Buffer::new().format(*d));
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
                    out.push_str(itoa::Buffer::new().format(*v));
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
        return Some(true);
    }
    let list = super::value::Val::arr(items.iter().map(clean_val).collect());
    let packed = super::core::pack(&super::core::escape(&list));
    if packed.is_arr() {
        return None;
    }
    super::value::write_json(&packed, out);
    Some(true)
}

fn clean_val(v: &Variable) -> super::value::Val {
    match v {
        Variable::Array(a) => super::value::Val::arr(a.borrow().iter().map(clean_val).collect()),
        Variable::Object(o) => {
            let o = o.borrow();
            let mut entries: SmallVec<[(&str, &Variable); 8]> = o
                .iter()
                .filter(|(k, _)| &***k != "$nodes")
                .map(|(k, x)| (&**k, x))
                .collect();
            if o.shape().is_none() {
                entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
            }
            let mut out = super::value::Obj::with_capacity(entries.len());
            for (k, x) in entries {
                out.insert(std::rc::Rc::from(k), clean_val(x));
            }
            super::value::Val::obj(out)
        }
        _ => super::value::from_variable(v),
    }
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
                self.found.insert(text.into(), id);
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
        let long = self.ids.len() >= super::loops::COLUMNS_FROM;
        if long && self.texts.len() * 2 > self.ids.len() {
            let packed = (0..self.texts.len())
                .map(|id| super::core::unpack(&super::value::parse(text(id)).ok()?).ok())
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

pub(crate) fn reserved_key(key: &str) -> bool {
    key == "$nodes" || key.starts_with("$nodes.")
}

fn without_reserved(value: &Variable) -> Option<Variable> {
    if !reserved(value) {
        return None;
    }
    let copy = value.deep_clone();
    crate::decision_graph::cleaner::VariableCleaner::new().clean(&copy);
    Some(copy)
}

#[derive(Default)]
struct Texts {
    text: String,
    starts: Vec<u32>,
}

impl Texts {
    fn next(&mut self) -> &mut String {
        self.starts.push(self.text.len() as u32);
        &mut self.text
    }

    fn write(self, out: &mut String) {
        let mut ends: Vec<u32> = self.starts.iter().skip(1).copied().collect();
        if !self.starts.is_empty() {
            ends.push(self.text.len() as u32);
        }
        list_texts(&self.text, &ends, &vec![0; ends.len()], out);
    }
}

pub struct Shown<'v> {
    pub slot: Slot,
    pub input: &'v Variable,
    pub output: &'v Variable,
    pub fact: &'v Fact,
    pub request: &'v Variable,
    pub failed: bool,
}

fn results_fact(fact: &Fact) -> Option<Vec<&[(std::sync::Arc<str>, Variable)]>> {
    match fact {
        Fact::Results(m) => Some(vec![m.as_slice()]),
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

    pub fn head_of(
        &self,
        slot: Slot,
        fact: &Fact,
        ns: Option<u64>,
        failed: Option<Option<&str>>,
    ) -> String {
        let mut head = String::new();
        if let Some(node) = self.template.node(slot) {
            head.push_str(match node.bare.as_deref() {
                Some(bare) if !function_log(fact) => bare,
                _ => node.head.as_str(),
            });
        }
        match ns {
            Some(ns) => perf(ns, &mut head),
            None => head.truncate(head.len().saturating_sub(",\"perf\":".len())),
        }
        if let Some(error) = failed {
            head.push_str(",\"failed\":true");
            if let Some(error) = error {
                head.push_str(",\"error\":");
                write_str(error, &mut head);
            }
        }
        head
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
        let stripped = without_reserved(input);
        let input = stripped.as_ref().unwrap_or(input);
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
            if !self.diff_objects(base, input, !tag.is_empty()) {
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
        let stripped = without_reserved(input);
        let input = stripped.as_ref().unwrap_or(input);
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

    fn diff_objects(&mut self, before: &Variable, after: &Variable, tagged: bool) -> bool {
        self.retry();
        if veq(before, after) {
            return tagged;
        }
        let (Variable::Object(a), Variable::Object(b)) = (before, after) else {
            return false;
        };
        let (a, b) = (a.borrow(), b.borrow());
        for (key, value) in b.iter() {
            self.touched(key, a.get(key), Some(value));
        }
        for (key, value) in a.iter() {
            if !b.contains_key(key) {
                self.touched(key, Some(value), None);
            }
        }
        tagged || !(self.sets.is_empty() && self.deletes.is_empty())
    }

    pub fn record(&mut self, shown: &Shown<'_>, out: &mut String) -> bool {
        let template = self.template;
        let Some(node) = template.node(shown.slot) else {
            return false;
        };
        let (kind, attrs) = Kind::of(&node.node);
        let mut tail = String::new();
        let mut bases: Vec<(&'static str, Variable)> = Vec::new();
        let mut ok = true;
        let results = match kind {
            Kind::Table | Kind::Decision | Kind::Expression if empty_fact(shown.fact) => {
                self.empty_loop(&mut tail);
                false
            }
            Kind::Expression if results_fact(shown.fact).is_some() => {
                ok = self.result_facts(node, shown, &mut bases, &mut tail);
                true
            }
            _ => {
                ok = self.facts(node, kind, attrs, shown, &mut tail);
                false
            }
        };
        let default = match () {
            _ if shown.failed => "null",
            _ if kind == Kind::Input => "request",
            _ if kind == Kind::Output => "null",
            _ if results => "results",
            _ if kind == Kind::Function && function_log(shown.fact) => "empty",
            _ => "input",
        };
        if kind == Kind::Input {
            bases.push(("request", shown.request.clone()));
        }
        let chosen = self.chosen(shown, default, bases, out);
        out.push_str(&tail);
        if matches!(chosen, Some("items+results" | "input+items+results")) {
            out.push_str(node.items.as_deref().unwrap_or_default());
        }
        ok && chosen != Some("")
    }

    fn chosen(
        &mut self,
        shown: &Shown<'_>,
        default: &'static str,
        mut bases: Vec<(&'static str, Variable)>,
        out: &mut String,
    ) -> Option<&'static str> {
        let stripped = without_reserved(shown.output);
        let output = stripped.as_ref().unwrap_or(shown.output);
        bases.push(("input", shown.input.clone()));
        bases.push(("empty", Variable::empty_object()));
        bases.push(("null", Variable::Null));
        if bases
            .iter()
            .any(|(label, doc)| *label == default && veq(doc, output))
        {
            return None;
        }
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
        }
        let mut text = String::new();
        let ok = self.output(output, &mut text);
        if exact.is_some() {
            if ok && text.len() < out.len() - mark {
                out.truncate(mark);
                out.push_str(&text);
                return None;
            }
            return exact;
        }
        if !ok {
            return Some("");
        }
        out.push_str(&text);
        let mut chosen = None;
        for (label, doc) in &bases {
            if !self.diff_objects(doc, output, false) {
                continue;
            }
            text.clear();
            let ok = match *label == default {
                true => self.bag("output", &[], &mut text),
                false => self.bag("output", &["\"$from\":\"", label, "\""], &mut text),
            };
            if ok && text.len() < out.len() - mark {
                out.truncate(mark);
                out.push_str(&text);
                chosen = Some(*label);
            }
        }
        chosen
    }

    fn result_facts(
        &mut self,
        node: &NodeT,
        shown: &Shown<'_>,
        bases: &mut Vec<(&'static str, Variable)>,
        out: &mut String,
    ) -> bool {
        let Some(found) = results_fact(shown.fact) else {
            return false;
        };
        let many = matches!(shown.fact, Fact::Items(_));
        let sorted: Vec<Vec<(super::value::Key, Variable)>> = found
            .iter()
            .map(|m| {
                let mut sorted = sorted_results(m);
                sorted.retain(|(key, _)| !reserved_key(key));
                sorted
            })
            .collect();
        let rows: Vec<Option<ResultRows>> = found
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
        let built: Vec<Variable> = sorted.iter().map(|m| build_results(m)).collect();
        let placed = match many {
            true => place(Variable::from_array(built.clone())),
            false => place(built.first().cloned().unwrap_or(Variable::Null)),
        };
        bases.push(("input+results", deep_merge(shown.input, &placed)));
        bases.insert(0, ("results", placed));
        if let (true, Some(items_at)) = (many, node.items_at.as_deref()) {
            if let Some(Variable::Array(list)) = vpath(shown.input, &super::core::dotted(items_at))
            {
                let list = list.borrow();
                let merged: Vec<Variable> = built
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
        node: &NodeT,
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
                        write_clean(log, true, out)
                    }
                    _ => true,
                }
            }
            Kind::Table if matches!(shown.fact, Fact::Hit(_) | Fact::Hits(_) | Fact::Items(_)) => {
                self.table(node, attrs, shown, out)
            }
            Kind::Decision if matches!(shown.fact, Fact::Sub(_) | Fact::Items(_)) => {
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
                write_clean(data, true, out)
            }
        }
    }

    fn table(
        &mut self,
        node: &NodeT,
        attrs: Option<&zen_types::decision::TransformAttributes>,
        shown: &Shown<'_>,
        out: &mut String,
    ) -> bool {
        let input = shown.input;
        let scoped = scope_of(input, attrs);
        let is_loop = looped(attrs);
        let list: Option<(String, Vec<Variable>)> = match &scoped {
            Some((p, Variable::Array(a))) if is_loop => Some((p.clone(), a.borrow().clone())),
            _ => None,
        };
        let (scope, single) = match (&scoped, is_loop) {
            (Some((p, v)), false) => (Some(p.as_str()), v.clone()),
            _ => (None, input.clone()),
        };
        let mut hit: Vec<&RuleT> = Vec::new();
        let mut note = |h: &Hit| {
            if let Some(rule) = node.rules.get(h.rule as usize) {
                hit.push(rule);
            }
        };
        let mut each = |f: &Fact| match f {
            Fact::Hit(h) => note(h),
            Fact::Hits(hs) => hs.iter().for_each(&mut note),
            _ => {}
        };
        match shown.fact {
            Fact::Items(items) => items.iter().for_each(&mut each),
            other => each(other),
        }
        let listing = RuleT::listing(hit.into_iter());
        let rule = |h: &Hit| node.rules.get(h.rule as usize);
        let pointer = |field: &str, p: &str, out: &mut String| {
            out.push_str(field);
            write_str(p, out);
        };
        let mut ok = true;
        match shown.fact {
            Fact::Hit(h) => {
                if let Some(p) = scope {
                    pointer(",\"scope\":", p, out);
                }
                out.push_str(&listing);
                out.push_str(",\"rule\":");
                ok = rule(h).is_some_and(|r| hit_text(r, h, Some(&single), None, out));
            }
            Fact::Hits(hits) => {
                if let Some(p) = scope {
                    pointer(",\"scope\":", p, out);
                }
                out.push_str(&listing);
                out.push_str(",\"rules\":");
                let mut texts = Texts::default();
                for h in hits.iter() {
                    ok &=
                        rule(h).is_some_and(|r| hit_text(r, h, Some(&single), None, texts.next()));
                }
                texts.write(out);
            }
            Fact::Items(items) if present(items).all(|f| matches!(f, Fact::Hits(_))) => {
                if let Some((p, _)) = &list {
                    pointer(",\"items\":", p, out);
                }
                out.push_str(&listing);
                out.push_str(",\"rulesPerItem\":");
                let mut lists = Texts::default();
                for (j, f) in present(items).enumerate() {
                    let item = list.as_ref().and_then(|(_, l)| l.get(j));
                    let mut texts = Texts::default();
                    if let Fact::Hits(hits) = f {
                        for h in hits.iter() {
                            ok &= rule(h).is_some_and(|r| hit_text(r, h, item, None, texts.next()));
                        }
                    }
                    texts.write(lists.next());
                }
                lists.write(out);
            }
            Fact::Items(items) => {
                let hits: Option<Vec<(usize, &Hit)>> = items
                    .iter()
                    .enumerate()
                    .filter_map(|(j, f)| match f {
                        Fact::Hit(h) => Some(Some((j, h))),
                        Fact::None => None,
                        _ => Some(None),
                    })
                    .collect();
                let Some(hits) = hits else {
                    return false;
                };
                match (&list, scope) {
                    (Some((p, _)), _) => pointer(",\"items\":", p, out),
                    (None, Some(p)) => pointer(",\"scope\":", p, out),
                    (None, None) => {}
                }
                out.push_str(&listing);
                out.push_str(",\"rules\":");
                let mut texts = Texts::default();
                let mut next = 0usize;
                for (j, h) in hits.iter() {
                    let text = texts.next();
                    ok &= rule(h).is_some_and(|r| match &list {
                        Some((_, l)) => hit_text(r, h, l.get(*j), (*j != next).then_some(*j), text),
                        None => hit_text(r, h, Some(&single), None, text),
                    });
                    next = j + 1;
                }
                texts.write(out);
            }
            _ => return false,
        }
        ok
    }

    fn subs(
        &mut self,
        attrs: Option<&zen_types::decision::TransformAttributes>,
        shown: &Shown<'_>,
        out: &mut String,
    ) -> bool {
        let is_loop = matches!(shown.fact, Fact::Items(_));
        let subs: Option<Vec<&Level>> = match shown.fact {
            Fact::Sub(level) => Some(vec![&**level]),
            Fact::Items(items) => present(items)
                .map(|f| match f {
                    Fact::Sub(level) => Some(&**level),
                    _ => None,
                })
                .collect(),
            _ => None,
        };
        let Some(subs) = subs.filter(|subs| !subs.is_empty()) else {
            return false;
        };
        let input = shown.input;
        let mut items: Option<Vec<Variable>> = None;
        let mut scoped = input.clone();
        match (scope_of(input, attrs), is_loop) {
            (Some((p, Variable::Array(a))), true) => {
                out.push_str(",\"items\":");
                write_str(&p, out);
                items = Some(a.borrow().clone());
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
        for (i, level) in subs.into_iter().enumerate() {
            let request = match is_loop {
                true => items
                    .as_ref()
                    .and_then(|a| a.get(i))
                    .cloned()
                    .unwrap_or(Variable::Null),
                false => scoped.clone(),
            };
            let start = out.len();
            let mut nested = RowWriter::new(&level.template);
            nested.hoist = hoist;
            ok &= nested.level(level, &request, shown.failed && i + 1 == count, out);
            if nested.rows_used() {
                self.rows.set(true);
            }
            if hoist {
                runs.push(start, nested.timings, out);
            }
        }
        match (is_loop, hoist) {
            (true, true) => self.iterations(runs, out),
            (true, false) => out.push(']'),
            (false, true) => {
                self.timings.extend(runs.timings.into_iter().flatten());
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
        } else if uniform && rows.len() >= super::loops::COLUMNS_FROM {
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
        let mut outputs: Vec<Option<&Variable>> = vec![None; self.template.nodes.len()];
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
            let timing = self
                .hoist
                .then(|| super::core::duration_perf(std::time::Duration::from_nanos(record.ns)))
                .and_then(Result::ok);
            self.timings.extend(timing);
            let ns = timing.is_none().then_some(record.ns);
            let head = self.head_of(record.slot, &record.fact, ns, failed.then_some(None));
            let open = merge(&outputs, &self.open);
            let merged = merge(&outputs, &record.parents);
            self.sources(
                request,
                record
                    .parents
                    .iter()
                    .filter_map(|p| Some((*p, (*outputs.get(*p as usize)?)?.clone()))),
            );
            ok &= self.input(
                &head,
                &record.input,
                open.as_ref(),
                &record.parents,
                merged.as_ref(),
                request,
                out,
            );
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
