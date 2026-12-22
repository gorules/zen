use super::scheduler::Route;
use super::*;
use crate::compiled::trace::{Labels, Mark, Model};
use crate::compiled::wire::{Delta, Json};
use crate::model::{DecisionTableContent, TransformExecutionMode};
use lane::{ExpressionStep, Reader};
use smallvec::SmallVec;

pub(super) enum Note {
    Stopped(usize),
    Value(usize, Variable),
    Steps(Name, Vec<ExpressionStep>),
    Details(Variable),
}
#[derive(Default)]
pub(super) struct Notes(Vec<(usize, Note)>);
impl Notes {
    pub fn push(&mut self, row: usize, note: Note) {
        self.0.push((row, note))
    }
    pub fn extend(&mut self, row: usize, notes: impl IntoIterator<Item = Note>) {
        self.0.extend(notes.into_iter().map(|note| (row, note)))
    }
    pub fn take(&mut self) -> Self {
        let mut notes = std::mem::take(&mut self.0);
        notes.sort_by_key(|(row, _)| *row);
        Self(notes)
    }
    fn of(&self, row: usize) -> impl Iterator<Item = &Note> {
        let from = self.0.partition_point(|(r, _)| *r < row);
        let notes = self.0[from..].iter();
        notes.take_while(move |(r, _)| *r == row).map(|(_, n)| n)
    }
    fn stopped(&self, row: usize) -> Option<usize> {
        self.of(row).find_map(|note| match note {
            Note::Stopped(at) => Some(*at),
            _ => None,
        })
    }
    fn value(&self, row: usize, at: usize) -> Option<Cell<'_>> {
        self.of(row).find_map(|note| match note {
            Note::Value(i, v) if *i == at => Some(v.clone().into()),
            _ => None,
        })
    }
    fn details(&self, row: usize) -> Option<&Variable> {
        self.of(row).find_map(|note| match note {
            Note::Details(v) => Some(v),
            _ => None,
        })
    }
    fn steps(&self, row: usize) -> impl Iterator<Item = (&Name, &[ExpressionStep])> {
        self.of(row).filter_map(|note| match note {
            Note::Steps(key, steps) => Some((key, steps.as_slice())),
            _ => None,
        })
    }
}

pub(super) struct Trail<'g> {
    graph: &'g Graph,
    visited: Vec<SmallVec<[usize; 14]>>,
    floor: Vec<Option<usize>>,
    absent: Vec<usize>,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Items {
    count: usize,
    uneven: bool,
}

struct Change<'s, 'a> {
    key: &'s str,
    prior: Reader<'s, 'a>,
    next: Reader<'s, 'a>,
}
impl Change<'_, '_> {
    fn same(&self, row: usize) -> bool {
        let (a, b) = (self.prior.observe(row), self.next.observe(row));
        matches!(a, Cell::Missing) == matches!(b, Cell::Missing) && a.equals(&b)
    }
}

struct Results<'s, 'a> {
    list: &'s Assign,
    labels: &'s Labels,
    readers: Vec<Reader<'s, 'a>>,
    notes: &'s Notes,
}
impl<'s, 'a> Results<'s, 'a> {
    fn new(node: &'s Node, list: &'s Assign, data: &'s Storage<'a>, notes: &'s Notes) -> Self {
        Self {
            list,
            labels: node.model.labels(),
            readers: list.iter().map(|a| data.reader(a.target.slot)).collect(),
            notes,
        }
    }
    fn get(&self, row: usize, k: usize) -> Cell<'_> {
        if self.list.clash {
            return self.notes.value(row, k).unwrap_or_default();
        }
        self.readers[k].observe(row)
    }
    fn done(&self, row: usize, failed: bool) -> usize {
        let all = if failed { 0 } else { self.list.len() };
        self.notes.stopped(row).unwrap_or(all)
    }
    fn write(&self, out: &mut Json, v: &Cell) {
        if v.list_len() == Some(2) {
            let (a, b) = (v.element(0), v.element(1));
            if a.is_record() && a.equals(&b) {
                let start = out.len();
                out.push('[');
                out.value(&a);
                if out.len() - start > 25 {
                    out.push_str(",{\"$ref\":\"self/0\"}]");
                    return;
                }
                out.truncate(start)
            }
        }
        out.encoded(v)
    }
    fn row(
        &self,
        node: &Node,
        row: usize,
        done: usize,
        out: &mut Json,
        mut shorten: impl FnMut(&mut Json, usize, &Cell),
    ) -> bool {
        if done > self.labels.repeated {
            let Kind::ExpressionNode { content } = &node.model.kind else {
                unreachable!()
            };
            let used = content.expressions.iter();
            let used = used.filter(|e| !e.key.is_empty() && !e.value.is_empty());
            out.list(used.take(done).enumerate(), |out, (k, e)| {
                out.push('{');
                out.key("id").string(&e.id);
                out.key("key").string(&e.key);
                out.key("value").literal(&self.get(row, k));
                out.push('}')
            });
            return true;
        }
        out.push('{');
        for k in 0..done {
            out.item().push_str(&self.labels.keys[k]);
            out.push(':');
            let (start, v) = (out.len(), self.get(row, k));
            self.write(out, &v);
            if v.is_record() || v.list_len().is_some() {
                shorten(out, start, &v)
            }
        }
        out.push('}');
        false
    }
}

impl<'g> Trail<'g> {
    pub fn new(graph: &'g Graph) -> Self {
        Self {
            graph,
            visited: vec![],
            floor: vec![],
            absent: vec![],
        }
    }
    fn nodes(&self, index: usize, row: usize) -> impl DoubleEndedIterator<Item = usize> + '_ {
        let own = self.visited.get(row).map(|v| v.as_slice());
        let straight = if own.is_none() { index } else { 0 };
        (0..straight).chain(own.unwrap_or(&[]).iter().copied())
    }
    fn exceeds(
        &mut self,
        node: &Node,
        data: &Storage,
        row: usize,
        out: &mut Json,
        v: &Cell,
        limit: usize,
        shared: usize,
    ) -> bool {
        if node.carried {
            if self.floor.is_empty() {
                self.floor.resize(data.len(), None)
            }
            let floor = *self.floor[row].get_or_insert_with(|| {
                let start = out.len();
                for (k, v) in &data.observe(self.graph.nodes[0].output, row).fields() {
                    if !v.is_null() && !self.graph.touched.iter().any(|t| **t == **k) {
                        out.key(k).encoded(v);
                        if out.len() - start > 128 {
                            break;
                        }
                    }
                }
                let size = out.len() - start;
                out.truncate(start);
                size.saturating_sub(1)
            });
            if floor + shared > limit {
                return true;
            }
        }
        out.exceeds(v, limit)
    }
    fn reference(
        &self,
        index: usize,
        data: &Storage,
        row: usize,
        out: &mut Json,
        start: usize,
        v: &Cell,
    ) {
        if out.len() - start < 20 {
            return;
        }
        for (i, id) in self.nodes(index, row).enumerate() {
            let node = &self.graph.nodes[id];
            let output = data.observe(node.output, row);
            if !output.is_record() {
                continue;
            }
            let found =
                |v: &Cell, w: &Cell| (w.is_record() || w.list_len().is_some()) && v.equals(w);
            let key = match node.changes.as_ref().filter(|_| i > 0 && node.carries()) {
                Some(keys) => {
                    let mut keys: Vec<_> = keys.iter().filter_map(|k| Node::key(k)).collect();
                    keys.sort_unstable();
                    let key = keys.into_iter().find(|k| found(v, &output.field(k)));
                    key.map(Json::escape)
                }
                None => {
                    let fields = output.entries();
                    let field = fields.iter().find(|(_, w)| found(v, w));
                    field.map(|(k, _)| Json::escape(k))
                }
            };
            if let Some(key) = key {
                let path = match i {
                    0 => format!("request/{key}"),
                    _ => format!("nodes/{}/output/{key}", node.model.id),
                };
                let mut text = Json::default();
                text.push('{');
                text.key("$ref").string(&path);
                text.push('}');
                if text.len() < out.len() - start {
                    out.truncate(start);
                    out.push_str(&text)
                }
                return;
            }
        }
    }
}

impl Node {
    fn key(step: &Step) -> Option<&str> {
        match step {
            Step::Field(k) => Some(k.as_str()),
            _ => None,
        }
    }
    fn looped(&self) -> bool {
        self.attrs.execution_mode == TransformExecutionMode::Loop
    }
    fn table(&self) -> Option<(&DecisionTableContent, &Switch)> {
        match (&self.model.kind, &self.op) {
            (Kind::DecisionTableNode { content }, Op::Switch(s)) => Some((content, s)),
            _ => None,
        }
    }
    fn arrivals<'n>(
        &'n self,
        g: &'n Graph,
        routes: &'n [Route],
        row: usize,
    ) -> impl Iterator<Item = usize> + 'n {
        let edges = self.edges.iter();
        edges
            .filter(move |e| g.straight || routes[e.from.0].passes(e, row))
            .map(|e| e.from.0)
    }
    fn nested<'v>(v: Cell<'v>, path: &str) -> Cell<'v> {
        path.split('.').fold(v, |v, key| match v.is_record() {
            true => v.field(key),
            false => Cell::Missing,
        })
    }
    fn scope(&self, data: &Storage, row: usize, items: usize, failed: bool, out: &mut Json) {
        let Some(field) = &self.attrs.input_field else {
            return;
        };
        let path = Json::path(field);
        if !self.looped() {
            out.key("scope").string(&path)
        } else if failed && items > 0 || self.table().is_some() && items == 1 {
            out.key("scope").string(&format!("{path}/{}", items - 1))
        } else {
            let items = Self::nested(data.observe(self.input, row), field);
            if !matches!(items, Cell::Missing) {
                out.key("items").string(&path)
            }
        }
    }
    fn rules(&self, data: &Storage, row: usize, pick: &Pick, out: &mut Json, one: bool) {
        let (table, s) = self.table().expect("table");
        let input = |j: usize| data.observe(s.inputs[j].slot, row);
        let rule = |out: &mut Json, &i: &usize| self.model.rule(table, s, i, input, out);
        if one {
            rule(out, &pick.hits[0])
        } else {
            out.list(&pick.hits, rule)
        }
    }
    fn steps<'s>(
        &self,
        own: Vec<(&Name, &[ExpressionStep])>,
        items: Vec<Vec<(&Name, &'s [ExpressionStep])>>,
    ) -> Option<Json> {
        if own.is_empty() && items.iter().all(Vec::is_empty) {
            return None;
        }
        let cell = |v: &Variable| Cell::from(v.clone());
        let encode = |out: &mut Json, steps: &[ExpressionStep]| {
            out.list(steps, |out, s| {
                out.push('{');
                out.key("expr").string(&s.expression);
                if s.repeated || s.values.len() != 1 {
                    let values = out.key("values");
                    values.column(&s.values, |out, v| out.encoded(&cell(v)))
                } else {
                    out.key("value").encoded(&cell(&s.values[0]))
                }
                out.push('}')
            })
        };
        let mut body = Json::default();
        body.key("node").push_str(&self.model.labels().id);
        if !own.is_empty() {
            body.key("keys").push('{');
            for (i, (key, steps)) in own.iter().enumerate() {
                if !own[i + 1..].iter().any(|(k, _)| k == key) {
                    encode(body.key(key), steps)
                }
            }
            body.push('}')
        }
        let mut keys: Vec<&Name> = vec![];
        for (key, _) in items.iter().flatten() {
            if !keys.contains(key) {
                keys.push(key)
            }
        }
        let mut columns = Json::default();
        let mut singles = Json::default();
        for key in keys {
            let of = |item: &Vec<(&Name, &'s [ExpressionStep])>| {
                let found = item.iter().find(|(k, _)| *k == key);
                found.map_or(&[][..], |(_, steps)| *steps)
            };
            let values: Vec<&[ExpressionStep]> = items.iter().map(of).collect();
            let first = values[0];
            let aligned = |row: &&[ExpressionStep]| {
                let single = |(s, t): (&ExpressionStep, &ExpressionStep)| {
                    s.expression == t.expression && s.values.len() == 1 && !s.repeated
                };
                row.len() == first.len() && row.iter().zip(first).all(single)
            };
            if values.len() > 1 && !first.is_empty() && values.iter().all(aligned) {
                columns.key(key).list(0..first.len(), |out, j| {
                    out.push('{');
                    out.key("expr").string(&first[j].expression);
                    let values = values.iter().map(|row| &row[j].values[0]);
                    out.key("values")
                        .column(values, |out, v| out.value(&cell(v)));
                    out.push('}')
                })
            } else {
                singles.key(key).column(values, encode)
            }
        }
        for (name, fields) in [("columns", columns), ("perItem", singles)] {
            if !fields.is_empty() {
                body.key(name).push('{');
                body.push_str(&fields);
                body.push('}')
            }
        }
        Some(body)
    }
}

impl<'a> Frame<'a> {
    pub(super) fn begin(&mut self, node: &Node, trail: &mut Trail, live: &[usize]) {
        trail.absent.clear();
        if let Some(path) = &node.attrs.input_field {
            let input = self.data.reader(node.input);
            let absent = |r: usize| matches!(Node::nested(input.observe(r), path), Cell::Missing);
            trail.absent.extend(live.iter().filter(|&&r| absent(r)))
        }
        let labels = node.model.labels();
        for &r in live {
            let trace = &mut self.traces[r];
            trace.text.item().push_str(&labels.head);
            trace.mark(Mark::Perf(0))
        }
    }

    fn received(
        data: &Storage,
        routes: &[Route],
        trail: &mut Trail,
        index: usize,
        row: usize,
        out: &mut Json,
    ) {
        let g = trail.graph;
        let node = &g.nodes[index];
        let mut before = trail.nodes(index, row).rev();
        let Some(last) = before.next() else { return };
        let earlier = before.next();
        drop(before);
        let from: SmallVec<[usize; 4]> = node.arrivals(g, routes, row).collect();
        let consecutive = from.len() > 1
            && from
                .iter()
                .copied()
                .zip(trail.nodes(index, row).rev())
                .all(|(a, b)| a == b);
        let prior = &g.nodes[last];
        let rerouted = matches!(prior.model.kind, Kind::SwitchNode { .. })
            && prior
                .arrivals(g, routes, row)
                .next()
                .is_some_and(|id| earlier.is_some_and(|e| e != id));
        let record = |i: usize| data.observe(g.nodes[i].output, row).is_record();
        let input = data.observe(node.input, row);
        let field = node.attrs.input_field.as_ref();
        let added = trail.absent.binary_search(&row).is_ok()
            && !field
                .is_some_and(|path| matches!(Node::nested(input.clone(), path), Cell::Missing));
        let overlapping = node.op.assignments().is_some_and(|list| list.overlapping);
        let passed = |i: usize| {
            let output = data.observe(g.nodes[i].output, row);
            match overlapping {
                true => output.equals(&input),
                false => output.is_record() || output.list_len().is_some(),
            }
        };
        if !rerouted
            && (consecutive
                || match from.as_slice() {
                    _ if added => false,
                    [only] if *only == last => passed(last),
                    _ => data.observe(prior.output, row).equals(&input),
                })
        {
            return;
        }
        let merged = match from.as_slice() {
            _ if added => false,
            [] => false,
            [only] => passed(*only),
            many if !overlapping && many.iter().all(|&i| record(i)) => true,
            many => {
                let outputs = many
                    .iter()
                    .map(|&i| data.at(g.nodes[i].output, row).materialize());
                let merged = outputs.reduce(|mut v, next| v.merge_clone(&next));
                merged.is_some_and(|v| input.equals(&v.into()))
            }
        };
        out.key("input");
        if merged {
            let start = out.len();
            out.push('{');
            let id = |out: &mut Json, i: usize| out.push_str(&g.nodes[i].model.labels().id);
            out.key("$merge").list(from, id);
            out.push('}');
            let size = out.len() - start;
            if trail.exceeds(node, data, row, out, &input, size - 3, 0) {
                return;
            }
            out.truncate(start)
        }
        out.encoded(&input)
    }

    pub(super) fn record(
        &mut self,
        index: usize,
        routes: &[Route],
        trail: &mut Trail,
        live: &[usize],
        picks: &[Pick],
        items: &[Items],
        perf: u64,
    ) {
        let g = trail.graph;
        let node = &g.nodes[index];
        let kind = &node.model.kind;
        let labels = node.model.labels();
        let notes = self.notes.take();
        let Self {
            data,
            traces,
            errors,
            ..
        } = self;
        let data = &*data;
        if !g.straight && trail.visited.is_empty() {
            trail.visited.resize_with(data.len(), Default::default)
        }
        let results = match &node.op {
            Op::Assign(list) if !node.looped() => Some(Results::new(node, list, data, &notes)),
            _ => None,
        };
        let mut changes: Vec<Change> = vec![];
        if let Some(keys) = node.changes.as_ref().filter(|_| node.attrs.pass_through) {
            changes.extend(keys.iter().filter_map(|step| {
                Some(Change {
                    key: Node::key(step)?,
                    prior: data.project_reader(node.input, step),
                    next: data.project_reader(node.output, step),
                })
            }));
            changes.sort_by_key(|c| c.key);
            changes.dedup_by_key(|c| c.key)
        }
        let patched = node.changes.is_some() && node.attrs.pass_through;
        let record = data.record_scope(node.input);
        let plain = |row: usize| record || data.observe(node.input, row).is_record();
        for &r in live {
            let trace = &mut traces[r];
            trace.time(perf);
            let failed = errors[r].is_some();
            let count = items.get(r).copied().unwrap_or_default();
            Self::received(data, routes, trail, index, r, &mut trace.text);
            let out = &mut trace.text;
            if let Some(e) = &errors[r] {
                out.push_str(",\"failed\":true,\"error\":");
                out.string(&e.to_string())
            }
            let published =
                results.is_some() || matches!(node.op, Op::Assign(_)) && count.count > 0;
            if !failed
                && !published
                && !matches!(kind, Kind::OutputNode { .. })
                && node.output != node.input
            {
                let start = out.len();
                out.key("output");
                let from = out.len();
                let mut done = false;
                if patched && plain(r) {
                    let mut delta = Delta::new(out);
                    for c in &changes {
                        let v = c.next.observe(r);
                        if matches!(v, Cell::Missing) {
                            delta.field(c.key, &c.prior.observe(r), &v)
                        }
                    }
                    for c in &changes {
                        let v = c.next.observe(r);
                        if !matches!(v, Cell::Missing) {
                            delta.field(c.key, &c.prior.observe(r), &v)
                        }
                    }
                    if let Some(shared) = delta.finish() {
                        let output = data.observe(node.output, r);
                        let size = out.len() - from;
                        done = trail.exceeds(node, data, r, out, &output, size, shared)
                    } else {
                        out.truncate(start);
                        done = true
                    }
                }
                if !done {
                    out.truncate(from);
                    let (input, output) =
                        (data.observe(node.input, r), data.observe(node.output, r));
                    if !out.change(&input, &output) {
                        out.truncate(start)
                    }
                }
            }
            match kind {
                Kind::InputNode { .. } if !failed => out.push_str(",\"type\":\"input\""),
                Kind::OutputNode { .. } if !failed => out.push_str(",\"type\":\"output\""),
                Kind::SwitchNode { .. } => {
                    out.push_str(",\"type\":\"switch\",\"branches\":");
                    let hits = picks.get(r).map_or(&[][..], |p| &p.hits);
                    out.list(hits, |out, &i| out.push_str(&labels.keys[i]))
                }
                Kind::FunctionNode { .. } => {
                    out.push_str(",\"type\":\"function\"");
                    let log = notes.details(r).and_then(|d| d.dot("log"));
                    if let Some(log) = log.map(Cell::from) {
                        if log.list_len().is_some_and(|n| n > 0) {
                            out.key("log").value(&log)
                        }
                    }
                }
                Kind::DecisionNode { .. } => node.scope(data, r, count.count, failed, out),
                Kind::ExpressionNode { content } if node.looped() => {
                    if count.count == 0 {
                        if !failed {
                            out.push_str(",\"loop\":[]")
                        }
                        continue;
                    }
                    if !node.attrs.pass_through || failed {
                        continue;
                    }
                    node.scope(data, r, count.count, failed, out);
                    let attrs = &content.transform_attributes;
                    let input = data.observe(node.input, r);
                    let replaced =
                        attrs.input_field == attrs.output_path && input.entries().len() == 1;
                    let marker = match replaced {
                        true => "{\"$from\":\"items+results\"}",
                        false => "{\"$from\":\"input+items+results\"}",
                    };
                    let output = data.observe(node.output, r);
                    out.key("output");
                    if trail.exceeds(node, data, r, out, &output, marker.len(), 0) {
                        out.push_str(marker)
                    } else {
                        out.encoded(&output)
                    }
                }
                Kind::ExpressionNode { content } => {
                    let results = results.as_ref().expect("results");
                    out.push_str(",\"type\":\"expression\"");
                    if let Some(path) = &node.attrs.output_path {
                        out.key("resultsAt").string(&Json::path(path))
                    }
                    let done = results.done(r, failed);
                    out.key("results");
                    let lists = results.row(node, r, done, out, |out, start, v| {
                        trail.reference(index, data, r, out, start, v)
                    });
                    if failed {
                        let used = content.expressions.iter();
                        let mut used = used.filter(|e| !e.key.is_empty() && !e.value.is_empty());
                        if let Some(key) = used.nth(done).filter(|_| done > 0 || node.stepped) {
                            out.key("failedKey").string(&key.key)
                        }
                    } else if node.attrs.pass_through {
                        let output = data.observe(node.output, r);
                        let same = match patched && plain(r) {
                            true => changes.iter().all(|c| c.same(r)),
                            false => data.observe(node.input, r).equals(&output),
                        };
                        let marker = match same {
                            true => "{\"$from\":\"input\"}",
                            false => "{\"$from\":\"input+results\"}",
                        };
                        out.key("output");
                        if trail.exceeds(node, data, r, out, &output, marker.len(), 0) {
                            out.push_str(marker)
                        } else if node.attrs.output_path.is_some() {
                            out.encoded(&output)
                        } else {
                            let patch = Variable::empty_object();
                            for k in 0..done {
                                let v = results.get(r, k).materialize();
                                patch.dot_insert(&results.list[k].target.path, v);
                            }
                            if !out.change(&patch.into(), &output) {
                                out.encoded(&output)
                            }
                        }
                    }
                    trace.lists |= lists;
                    if let Some(body) = node.steps(notes.steps(r).collect(), vec![]) {
                        trace.step(body)
                    }
                }
                Kind::DecisionTableNode { content } => {
                    let each = node.looped();
                    let hits = picks.get(r).map_or(0, |p| p.hits.len());
                    let multiple = Model::multiple(content);
                    if each && count.count == 0 {
                        out.push_str(",\"loop\":[]");
                        continue;
                    }
                    if !multiple && !each && hits == 0 {
                        continue;
                    }
                    if !each || node.attrs.pass_through || count.uneven {
                        node.scope(data, r, count.count, failed, out)
                    }
                    if each {
                        continue;
                    }
                    out.push_str(",\"type\":\"table\"");
                    if let Some(inputs) = &labels.inputs {
                        out.key("inputs").push_str(inputs)
                    }
                    out.key(if multiple { "rules" } else { "rule" });
                    match picks.get(r) {
                        Some(pick) => node.rules(data, r, pick, out, !multiple),
                        None => out.push_str("[]"),
                    }
                }
                _ => {
                    if let Some(d) = notes.details(r).filter(|d| !matches!(d, Variable::Null)) {
                        out.key("details").literal(&d.clone().into())
                    }
                }
            }
        }
        for &r in live {
            traces[r].text.push('}');
            if let Some(row) = trail.visited.get_mut(r) {
                row.push(index)
            }
        }
    }

    pub(super) fn record_items(
        &mut self,
        node: &Node,
        rows: &[usize],
        offsets: &[usize],
        frame: &mut Self,
        picks: &[Pick],
    ) -> Vec<Items> {
        let labels = node.model.labels();
        let notes = frame.notes.take();
        let mut items = vec![Items::default(); self.data.len()];
        let results = match &node.op {
            Op::Assign(list) => Some(Results::new(node, list, &frame.data, &notes)),
            _ => None,
        };
        for (&r, range) in rows.iter().zip(offsets.windows(2)) {
            let range = range[0]..range[1];
            let failed = range.clone().find(|&i| !frame.live(i));
            let range = range.start..failed.map_or(range.end, |i| i + 1);
            items[r].count = range.len();
            if range.is_empty() {
                continue;
            }
            let trace = &mut self.traces[r];
            let out = &mut trace.text;
            if let Some(results) = &results {
                out.push_str(",\"type\":\"expression\"");
                if let Some(path) = &node.attrs.output_path {
                    out.key("resultsAt").string(&Json::path(path))
                }
                let done = |i: usize| results.done(i, !frame.live(i));
                if range.len() > 1 && range.clone().all(|i| done(i) <= labels.repeated) {
                    out.key("resultColumns").push('{');
                    for k in 0..done(range.start) {
                        out.item().push_str(&labels.keys[k]);
                        out.push(':');
                        out.column(range.clone(), |out, i| match k < done(i) {
                            true => results.write(out, &results.get(i, k)),
                            false => out.push_str("null"),
                        })
                    }
                    out.push('}')
                } else {
                    let mut lists = false;
                    out.key("results").list(range.clone(), |out, i| {
                        lists |= results.row(node, i, done(i), out, |_, _, _| {})
                    });
                    trace.lists |= lists
                }
                let steps = range.clone().map(|i| notes.steps(i).collect()).collect();
                if let Some(body) = node.steps(vec![], steps) {
                    trace.step(body)
                }
            } else if let Some((table, _)) = node.table() {
                out.push_str(",\"type\":\"table\"");
                if let Some(inputs) = &labels.inputs {
                    out.key("inputs").push_str(inputs)
                }
                let none = Pick::default();
                let pick = |i: usize| picks.get(i).unwrap_or(&none);
                items[r].uneven = range.clone().any(|i| pick(i).hits.len() != 1);
                let single = !Model::multiple(table) && !items[r].uneven;
                out.key(if single { "rules" } else { "rulesPerItem" });
                out.column(range, |out, i| {
                    node.rules(&frame.data, i, pick(i), out, single)
                })
            } else {
                trace.calls(&node.model.id, &mut frame.traces[range])
            }
        }
        items
    }
}

struct Access {
    text: Json,
    reads: bool,
    operands: bool,
}
pub(super) struct Executions<'p, 's, 'a> {
    policy: &'p Policy,
    block: &'p Block,
    picks: &'s [Pick],
    notes: Notes,
    head: Json,
    fields: Vec<(&'p Target, Reader<'s, 'a>)>,
    operands: Vec<Reader<'s, 'a>>,
    known: ahash::HashMap<Vec<usize>, Access>,
}
impl<'p, 's, 'a> Executions<'p, 's, 'a> {
    pub fn new(
        policy: &'p Policy,
        block: &'p Block,
        data: &'s Storage<'a>,
        picks: &'s [Pick],
        notes: Notes,
    ) -> Self {
        let (kind, targets): (_, Vec<_>) = match &block.op {
            Op::Assign(list) => ("expression", list.iter().map(|a| &a.target).collect()),
            Op::Assert(target, _) => ("assertion", vec![target]),
            Op::Switch(s) => (
                match s.mode {
                    Mode::Match => "match",
                    _ => "decisionTable",
                },
                s.outputs.iter().map(|o| &o.target).collect(),
            ),
            _ => unreachable!(),
        };
        let mut head = Json::default();
        head.push('{');
        head.key("block").string(&block.owner.block_id);
        head.key("kind").string(kind);
        if block.owner.policy_path != policy.entry {
            head.key("policy").string(&block.owner.policy_path)
        }
        let operands = block.operands.iter();
        Self {
            policy,
            block,
            picks,
            notes,
            head,
            fields: targets
                .into_iter()
                .map(|t| (t, data.reader(t.slot)))
                .collect(),
            operands: operands.map(|(_, slot)| data.reader(*slot)).collect(),
            known: Default::default(),
        }
    }
    fn switch(&self) -> Option<&'p Switch> {
        match &self.block.op {
            Op::Switch(s) => Some(s),
            _ => None,
        }
    }
    fn clash(&self) -> bool {
        match &self.block.op {
            Op::Assign(list) => list.clash,
            Op::Switch(s) => s.clash,
            _ => false,
        }
    }
    fn order(&self, i: usize) -> SmallVec<[usize; 8]> {
        let mut order: SmallVec<[usize; 8]> = (0..self.fields.len()).collect();
        if let Some(s) = self.switch() {
            order.sort_by_key(|&j| {
                let mut cells = self.picks[i].cells.iter();
                let cell = cells.find(|c| c.1 == j && s.cases[c.0].values[j].is_some());
                cell.filter(|_| !s.outputs[j].collect)
                    .map_or(usize::MAX, |c| c.0)
            })
        }
        order
    }
    fn result(&self, i: usize, j: usize) -> Cell<'_> {
        if !self.clash() {
            return self.fields[j].1.observe(i);
        }
        let same = |k: &usize| self.fields[*k].0.path == self.fields[j].0.path;
        let first = self.order(i).into_iter().find(same).expect("result");
        let noted = self.notes.value(i, first);
        noted.unwrap_or_else(|| self.fields[first].1.observe(i))
    }
    fn column(
        out: &mut Json,
        key: &str,
        items: &[usize],
        mut write: impl FnMut(&mut Json, usize) -> bool,
    ) -> bool {
        let mut present = false;
        let mut each = |out: &mut Json, i: usize| {
            let written = write(out, i);
            if !written {
                out.push_str("null")
            }
            present |= written
        };
        out.key(key);
        match items {
            [i] => each(out, *i),
            _ => out.column(items, |out, &i| each(out, i)),
        }
        present
    }
    fn table(&self, s: &Switch, items: &[usize], out: &mut Json) {
        let hits = |out: &mut Json, i: usize| {
            out.integers(self.picks[i].hits.iter().copied());
            true
        };
        Self::column(out, "rows", items, hits);
        let rules = if s.inputs.is_empty() {
            0
        } else {
            s.cases.len()
        };
        out.key("ruleCount").integer(rules as u64);
        out.key("inputCount").integer(s.inputs.len() as u64);
        let mut sorted: Vec<_> = (0..self.fields.len()).collect();
        let paths: Vec<_> = self.fields.iter().map(|f| Json::path(&f.0.path)).collect();
        sorted.sort_by_key(|&j| &paths[j]);
        let paths = |out: &mut Json, used: &dyn Fn(usize) -> bool| {
            let used = sorted.iter().filter(|&&j| used(j));
            out.list(used, |out, &j| out.string(&paths[j]))
        };
        let failed = |out: &mut Json, i: usize| {
            let mut failed = self.picks[i].failed.clone();
            failed.sort_by_key(|f| f.0);
            if failed.is_empty() {
                return false;
            }
            out.push('{');
            for cells in failed.chunk_by(|a, b| a.0 == b.0) {
                let key = cells[0].0.to_string();
                out.key(&key).integers(cells.iter().map(|c| c.1))
            }
            out.push('}');
            true
        };
        let collects = s.outputs.iter().any(|o| o.collect);
        let evaluations = |out: &mut Json, i: usize| {
            let Pick { hits, cells, .. } = &self.picks[i];
            let direct = hits.len() == 1 && cells.len() == s.outputs.len() && !collects;
            if hits.is_empty() || direct {
                return false;
            }
            out.list(hits, |out, &hit| paths(out, &|j| cells.contains(&(hit, j))));
            true
        };
        let collected = |out: &mut Json, i: usize| {
            let cells = &self.picks[i].cells;
            let used = |j: usize| {
                let path = &s.outputs[j].target.path;
                let same = |c: &(usize, usize)| s.outputs[c.1].target.path == *path;
                s.outputs[j].collect && cells.iter().any(same)
            };
            let any = (0..s.outputs.len()).any(used);
            if any {
                paths(out, &used)
            }
            any
        };
        let optional: [(&str, &dyn Fn(&mut Json, usize) -> bool); 3] = [
            ("failedCells", &failed),
            ("evaluations", &evaluations),
            ("collected", &collected),
        ];
        for (key, write) in optional {
            let start = out.len();
            if !Self::column(out, key, items, write) {
                out.truncate(start)
            }
        }
    }
    fn access(&self, i: usize, present: &[usize]) -> Access {
        let mut reads: Vec<_> = self.block.needs.iter().map(|rd| &rd.path).collect();
        if let Some(s) = self.switch() {
            reads.extend(self.picks[i].reads(s).map(|rd| &rd.path))
        }
        reads.sort();
        reads.dedup();
        let named = present.iter().map(|&j| &self.block.operands[j].0);
        let mut operands: Vec<_> = named.collect();
        if self.block.member.is_none() && !operands.is_empty() {
            let sources = &self.policy.schema.entity_sources;
            let entity = |name: &&&Name| {
                let entity = name.split_once('.');
                entity.is_some_and(|(entity, _)| sources.contains_key(entity))
            };
            operands.extend(reads.iter().filter(entity))
        }
        operands.sort();
        operands.dedup();
        let mut text = Json::default();
        let paths = |out: &mut Json, key: &str, names: Vec<&&Name>| {
            if !names.is_empty() {
                out.key(key)
                    .list(names, |out, name| out.string(&Json::path(name)))
            }
        };
        paths(&mut text, "reads", reads.iter().collect());
        if !operands.is_empty() {
            let mut delta = Json::default();
            let add = operands.iter().filter(|k| !reads.contains(k));
            paths(&mut delta, "add", add.collect());
            let remove = reads.iter().filter(|k| !operands.contains(k));
            paths(&mut delta, "remove", remove.collect());
            if !delta.is_empty() {
                text.key("operandKeys").push('{');
                text.push_str(&delta);
                text.push('}')
            }
            let written = |k: &&&Name| self.fields.iter().any(|f| f.0.path == ***k);
            let after = operands.iter().filter(written);
            paths(&mut text, "operandsAfterWrite", after.collect())
        }
        Access {
            text,
            reads: !reads.is_empty(),
            operands: !operands.is_empty(),
        }
    }
    pub fn write(&mut self, trace: &mut Trace, items: &[usize], member: Option<&str>) {
        let first = items[0];
        let many = items.len() > 1;
        trace.mark(Mark::Execution);
        let out = &mut trace.text;
        out.item().push_str(&self.head);
        if let Some(path) = member {
            out.key(if many { "members" } else { "member" })
                .string(path)
        }
        let conditions = |out: &mut Json, i: usize| {
            out.list(&self.picks[i].conditions, |out, flag| {
                out.value(&Cell::Bool(*flag))
            });
            true
        };
        match &self.block.op {
            Op::Assert(..) => {
                Self::column(out, "conditions", items, conditions);
            }
            Op::Switch(s) if s.mode == Mode::Match => {
                Self::column(out, "arms", items, conditions);
            }
            Op::Switch(s) => self.table(s, items, out),
            _ => {}
        }
        let shared = !self.policy.written.is_empty();
        let held = &mut trace.held;
        let mut result = |out: &mut Json, key: &str, j: usize| {
            let nested = |&i: &usize| {
                let v = self.result(i, j);
                v.is_record() || v.list_len().is_some()
            };
            if shared && items.iter().any(nested) {
                out.key(key);
                let values = items.iter().map(|&i| self.result(i, j).materialize());
                held.push((out.len(), values.collect()));
                return;
            }
            Self::column(out, key, items, |out, i| {
                out.literal(&self.result(i, j));
                true
            });
        };
        match self.order(first).as_slice() {
            [] => {}
            [j] => {
                out.key("writes").push('{');
                result(out, &Json::path(&self.fields[*j].0.path), *j);
                out.push('}')
            }
            order => out.key("writes").list(order, |out, &j| {
                out.push('{');
                out.key("path").string(&Json::path(&self.fields[j].0.path));
                result(out, if many { "values" } else { "value" }, j);
                out.push('}')
            }),
        }
        let present = self.operands.iter().enumerate();
        let present = present.filter(|(_, v)| !matches!(v.observe(first), Cell::Missing));
        let mut key: Vec<usize> = present.map(|(j, _)| j).collect();
        let count = key.len();
        if let Some(s) = self.switch() {
            key.push(usize::MAX);
            for &(i, j) in &self.picks[first].cells {
                if !s.cases[i].needs[j].is_empty() {
                    key.extend([i, j])
                }
            }
        }
        if !self.known.contains_key(&key) {
            let access = self.access(first, &key[..count]);
            self.known.insert(key.clone(), access);
        }
        let access = &self.known[&key];
        if !access.text.is_empty() {
            out.item().push_str(&access.text)
        }
        if !access.reads {
            trace.mark(Mark::Reads)
        }
        if !access.operands {
            trace.mark(Mark::Operands)
        }
        trace.text.push('}')
    }
}
