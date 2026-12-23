use super::scheduler::Route;
use super::*;
use crate::compiled::trace::{Labels, Mark, Model};
use crate::compiled::wire::{Delta, Json};
use crate::model::{DecisionTableContent, TransformExecutionMode};
use lane::{ExpressionStep, Reader, Scan};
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
}

/// How many items of a row ran, up to the first failure.
pub(super) type Items = usize;

struct Change<'s> {
    key: &'s str,
    prior: Reader<'s, 's>,
    next: Reader<'s, 's>,
}

/// The rows a node ran on, with the columns it read and wrote.
#[derive(Clone, Copy)]
struct Batch<'s> {
    data: &'s Storage<'s>,
    rows: &'s [usize],
    scan: &'s Scan<'s>,
}
impl<'s> Batch<'s> {
    /// Finding the columns costs more than so many reads.
    const FEW: usize = 8;
    fn column(&self, slot: Slot) -> Column<'s> {
        match self.rows.len() {
            0..Self::FEW => Column::Computed(self.data, slot),
            _ => self.scan.column(self.data.view(slot).column()),
        }
    }
    fn field(&self, record: Slot, step: &'s Step) -> Reader<'s, 's> {
        let slot = self.data.layout().get(record, step.clone());
        match slot.map(|slot| self.column(slot)) {
            Some(Column::Computed(data, slot)) => data.reader(slot),
            Some(column) => View::from(column).into(),
            None => self.data.project_reader(record, step),
        }
    }
}

struct Results<'s> {
    list: &'s Assign,
    labels: &'s Labels,
    columns: Vec<Column<'s>>,
    notes: &'s Notes,
}
impl<'s> Results<'s> {
    fn new(node: &'s Node, list: &'s Assign, batch: &Batch<'s>, notes: &'s Notes) -> Self {
        Self {
            list,
            labels: node.model.labels(),
            columns: list.iter().map(|a| batch.column(a.target.slot)).collect(),
            notes,
        }
    }
    fn get(&self, row: usize, k: usize) -> Cell<'s> {
        if self.list.clash {
            return self.notes.value(row, k).unwrap_or_default();
        }
        self.columns[k].at(row)
    }
    fn done(&self, row: usize, failed: bool) -> usize {
        let all = if failed { 0 } else { self.list.len() };
        self.notes.stopped(row).unwrap_or(all)
    }
    fn row(&self, node: &Node, row: usize, done: usize, out: &mut Json) {
        if self.labels.listed {
            let Kind::ExpressionNode { content } = &node.model.kind else {
                unreachable!()
            };
            let used = content.used();
            return out.list(used.take(done).enumerate(), |out, (k, e)| {
                out.push('{');
                out.key("id").string(&e.id);
                out.key("key").string(&e.key);
                out.key("value").encoded(&self.get(row, k));
                out.push('}')
            });
        }
        out.push('{');
        for k in 0..done {
            out.item().push_str(&self.labels.keys[k]);
            out.push(':');
            out.encoded(&self.get(row, k))
        }
        out.push('}')
    }
}

impl<'g> Trail<'g> {
    pub fn new(graph: &'g Graph) -> Self {
        Self {
            graph,
            visited: vec![],
        }
    }
    fn nodes(&self, index: usize, row: usize) -> impl DoubleEndedIterator<Item = usize> + '_ {
        let own = self.visited.get(row).map(|v| v.as_slice());
        let straight = if own.is_none() { index } else { 0 };
        (0..straight).chain(own.unwrap_or(&[]).iter().copied())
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
    /// What the node worked on. Only a loop has items.
    fn scope(&self, data: &Storage, row: usize, out: &mut Json) {
        let path = match (&self.select, &self.scope) {
            (None, _) if !self.looped() => return,
            (None, _) => "\"\"",
            (_, Some(path)) => path,
            _ => "",
        };
        let out = out.key(if self.looped() { "items" } else { "scope" });
        if path.is_empty() {
            return out.encoded(&data.observe(self.arg, row));
        }
        out.push_str("{\"$at\":");
        out.push_str(path);
        out.push('}')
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
                    values.list(&s.values, |out, v| out.encoded(&cell(v)))
                } else {
                    out.key("value").encoded(&cell(&s.values[0]))
                }
                out.push('}')
            })
        };
        let mut body = Json::default();
        body.key("node").push_str(&self.model.labels().id);
        if !own.is_empty() {
            let last = |i: &usize| !own[i + 1..].iter().any(|(k, _)| *k == own[*i].0);
            let last = (0..own.len()).filter(last);
            let fields = last.map(|i| (own[i].0.as_ref(), own[i].1));
            body.key("keys").record(fields, encode)
        }
        let mut keys: Vec<&Name> = vec![];
        for (key, _) in items.iter().flatten() {
            if !keys.contains(key) {
                keys.push(key)
            }
        }
        let values = |key: &Name| -> Vec<&[ExpressionStep]> {
            let of = |item: &Vec<(&Name, &'s [ExpressionStep])>| {
                let found = item.iter().find(|(k, _)| *k == key);
                found.map_or(&[][..], |(_, steps)| *steps)
            };
            items.iter().map(of).collect()
        };
        let fields = keys.into_iter().map(|key| (key.as_ref(), values(key)));
        let aligned = |(_, values): &(&str, Vec<&[ExpressionStep]>)| {
            let first = values[0];
            let single = |(s, t): (&ExpressionStep, &ExpressionStep)| {
                s.expression == t.expression && s.values.len() == 1 && !s.repeated
            };
            let same = |row: &&[ExpressionStep]| {
                row.len() == first.len() && row.iter().zip(first).all(single)
            };
            values.len() > 1 && !first.is_empty() && values.iter().all(same)
        };
        let (columns, singles): (Vec<_>, Vec<_>) = fields.partition(aligned);
        if !columns.is_empty() {
            body.key("columns")
                .record(columns.iter().map(|(k, v)| (*k, v)), |out, values| {
                    out.list(0..values[0].len(), |out, j| {
                        out.push('{');
                        out.key("expr").string(&values[0][j].expression);
                        let values = values.iter().map(|row| &row[j].values[0]);
                        out.key("values")
                            .list(values, |out, v| out.encoded(&cell(v)));
                        out.push('}')
                    })
                })
        }
        if !singles.is_empty() {
            let singles = singles.iter().map(|(k, v)| (*k, v));
            body.key("perItem").record(singles, |out, values| {
                out.list(values, |out, v| encode(out, v))
            })
        }
        Some(body)
    }
}

impl<'a> Frame<'a> {
    /// Names the nodes whose outputs reach a node, but for a record which
    /// is merged over itself: that changes nothing, not even its nulls.
    pub(super) fn begin(
        &mut self,
        index: usize,
        routes: &[Route],
        trail: &mut Trail,
        live: &[usize],
    ) {
        let g = trail.graph;
        let node = &g.nodes[index];
        if !g.straight && trail.visited.is_empty() {
            trail.visited.resize_with(self.data.len(), Default::default)
        }
        for &r in live {
            let trace = &mut self.traces[r];
            trace.text.item().push_str(&node.model.labels().head);
            trace.mark(Mark::Perf(0));
            let last = trail.nodes(index, r).next_back();
            let mut from: SmallVec<[usize; 4]> = node.arrivals(g, routes, r).collect();
            let sent = |i: usize| self.data.observe(g.nodes[i].output, r);
            while from.len() > 1 && sent(from[0]).same_source(&sent(from[1])) {
                from.remove(0);
            }
            let out = &mut trace.text;
            if from.is_empty() && last.is_some() {
                out.key("input").encoded(&self.data.observe(node.input, r))
            } else if from[..] != *last.as_slice() {
                let id = |out: &mut Json, i: usize| out.push_str(&g.nodes[i].model.labels().id);
                out.key("input").push('{');
                out.key("$merge").list(from, id);
                out.push('}')
            }
            if let Some(row) = trail.visited.get_mut(r) {
                row.push(index)
            }
        }
    }

    pub(super) fn record(
        &mut self,
        node: &Node,
        live: &[usize],
        picks: &[Pick],
        items: &[Items],
        perf: u64,
    ) {
        let labels = node.model.labels();
        let notes = self.notes.take();
        let Self {
            data,
            traces,
            errors,
            ..
        } = self;
        let data = &*data;
        let scan = Scan::new(live);
        let batch = Batch {
            data,
            rows: live,
            scan: &scan,
        };
        let assigns = matches!(node.op, Op::Assign(_));
        let results = match &node.op {
            Op::Assign(list) if !node.looped() => Some(Results::new(node, list, &batch, &notes)),
            _ => None,
        };
        let ends = (node.output != node.input && !assigns && !matches!(node.op, Op::Input(None)))
            .then(|| (batch.column(node.input), batch.column(node.output)));
        let mut changes: Option<Vec<Change>> = None;
        let keys = node.changes.as_ref().filter(|_| node.attrs.pass_through);
        if let Some(keys) = keys.filter(|_| ends.is_some()) {
            let change = |step| {
                Some(Change {
                    key: Node::key(step)?,
                    prior: batch.field(node.input, step),
                    next: batch.field(node.output, step),
                })
            };
            let mut list: Vec<_> = keys.iter().filter_map(change).collect();
            list.sort_by_key(|c| c.key);
            list.dedup_by_key(|c| c.key);
            changes = Some(list)
        }
        let record = data.record_scope(node.input);
        for &r in live {
            let trace = &mut traces[r];
            trace.time(perf);
            let failed = errors[r].is_some();
            let out = &mut trace.text;
            if let Some(e) = &errors[r] {
                out.push_str(",\"failed\":true,\"error\":");
                out.string(&e.to_string());
                if let Some(last) = items.get(r).and_then(|count| count.checked_sub(1)) {
                    out.key("failedItem").integer(last as u64)
                }
            } else if let Some((input, output)) = &ends {
                let start = out.len();
                out.key("output");
                let (from, to) = (input.at(r), output.at(r));
                let changed = match &changes {
                    Some(changes) if record || from.is_record() => {
                        let mut delta = Delta::new(out);
                        for gone in [true, false] {
                            for c in changes {
                                let v = c.next.observe(r);
                                if matches!(v, Cell::Missing) == gone {
                                    delta.field(c.key, &c.prior.observe(r), &v)
                                }
                            }
                        }
                        delta.finish()
                    }
                    _ => out.change(&from, &to),
                };
                if !changed {
                    out.truncate(start)
                }
            } else if assigns && node.attrs.pass_through {
                out.push_str(match node.looped() {
                    true => ",\"output\":{\"$from\":\"input+items+results\"}",
                    false => ",\"output\":{\"$from\":\"input+results\"}",
                })
            }
            node.scope(data, r, out);
            match &node.model.kind {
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
                            out.key("log").encoded(&log)
                        }
                    }
                }
                Kind::ExpressionNode { .. } => {
                    let Some(results) = &results else { continue };
                    out.push_str(&labels.kind);
                    out.key("results");
                    results.row(node, r, results.done(r, failed), out);
                    if let Some(k) = notes.stopped(r) {
                        out.key("failedKey").push_str(&labels.keys[k])
                    }
                    trace.lists |= labels.listed;
                    if let Some(body) = node.steps(notes.steps(r).collect(), vec![]) {
                        trace.step(body)
                    }
                }
                Kind::DecisionTableNode { content } if !node.looped() => {
                    let multiple = Model::multiple(content);
                    let pick = picks.get(r).filter(|p| multiple || !p.hits.is_empty());
                    out.push_str(&labels.kind);
                    if let Some(pick) = pick {
                        out.key(if multiple { "rules" } else { "rule" });
                        node.rules(data, r, pick, out, !multiple)
                    }
                }
                Kind::CustomNode { .. } => {
                    if let Some(d) = notes.details(r).filter(|d| !matches!(d, Variable::Null)) {
                        out.key("details").encoded(&d.clone().into())
                    }
                }
                _ => {}
            }
        }
        for &r in live {
            traces[r].text.push('}')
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
        let mut items = vec![0; self.data.len()];
        let all: Vec<usize> = (0..frame.data.len()).collect();
        let scan = Scan::new(&all);
        let batch = Batch {
            data: &frame.data,
            rows: &all,
            scan: &scan,
        };
        let results = match &node.op {
            Op::Assign(list) => Some(Results::new(node, list, &batch, &notes)),
            _ => None,
        };
        for (&r, range) in rows.iter().zip(offsets.windows(2)) {
            let range = range[0]..range[1];
            let failed = range.clone().find(|&i| !frame.live(i));
            let range = range.start..failed.map_or(range.end, |i| i + 1);
            items[r] = range.len();
            let trace = &mut self.traces[r];
            let out = &mut trace.text;
            if let Some(results) = &results {
                out.push_str(&labels.kind);
                let columns = !labels.listed && !results.list.is_empty();
                if range.len() > 1 && failed.is_none() && columns {
                    out.key("resultColumns").push('{');
                    for (k, key) in labels.keys.iter().enumerate() {
                        out.item().push_str(key);
                        out.push(':');
                        out.list(range.clone(), |out, i| out.encoded(&results.get(i, k)))
                    }
                    out.push('}')
                } else {
                    out.key("results").list(range.clone(), |out, i| {
                        results.row(node, i, results.done(i, !frame.live(i)), out)
                    });
                    trace.lists |= labels.listed
                }
                let steps = range.clone().map(|i| notes.steps(i).collect()).collect();
                if let Some(body) = node.steps(vec![], steps) {
                    trace.step(body)
                }
            } else if let Some((table, _)) = node.table() {
                out.push_str(&labels.kind);
                let none = Pick::default();
                let pick = |i: usize| picks.get(i).unwrap_or(&none);
                let one = |i: usize| pick(i).hits.len() == 1;
                let single = !Model::multiple(table) && range.clone().all(one);
                out.key(if single { "rules" } else { "rulesPerItem" });
                out.list(range, |out, i| {
                    node.rules(&frame.data, i, pick(i), out, single)
                })
            } else {
                trace.calls(&mut frame.traces[range])
            }
        }
        items
    }
}

/// The operands it had, the conditional cells it took and the order of
/// its writes. Items which agree on all of them share an execution.
type Facts = SmallVec<[usize; 8]>;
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
    operands: Vec<(Reader<'s, 'a>, Option<bool>)>,
    known: ahash::HashMap<Facts, Access>,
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
        let all: Vec<usize> = (0..data.len()).collect();
        let operand = |slot| {
            let reader = data.reader(slot);
            let kinds = reader.kinds(&all);
            let even = kinds == Kinds::MISSING || !kinds.has(Kinds::MISSING);
            (reader, even.then_some(kinds != Kinds::MISSING))
        };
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
            operands: operands.map(|(_, slot)| operand(*slot)).collect(),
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
            _ => out.list(items, |out, &i| each(out, i)),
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
    fn facts(&self, i: usize) -> Facts {
        let operands = self.operands.iter().enumerate();
        let missing = |v: &Reader| matches!(v.observe(i), Cell::Missing);
        let present = operands.filter(|(_, (v, even))| even.unwrap_or_else(|| !missing(v)));
        let mut facts: Facts = present.map(|(j, _)| j).collect();
        if let Some(s) = self.switch() {
            facts.push(usize::MAX);
            for &(i, j) in &self.picks[i].cells {
                if !s.cases[i].needs[j].is_empty() {
                    facts.extend([i, j])
                }
            }
            if s.clash {
                facts.push(usize::MAX);
                facts.extend(self.order(i))
            }
        }
        facts
    }
    pub fn write(&mut self, trace: &mut Trace, items: &[usize], member: Option<&str>) {
        let facts = self.facts(items[0]);
        if self.switch().is_none() && self.operands.iter().all(|(_, even)| even.is_some()) {
            return self.execution(trace, items, member, facts, items);
        }
        let mut groups = vec![(facts, vec![items[0]])];
        for &i in &items[1..] {
            let facts = self.facts(i);
            match groups.iter_mut().find(|(known, _)| *known == facts) {
                Some((_, group)) => group.push(i),
                None => groups.push((facts, vec![i])),
            }
        }
        for (facts, group) in groups {
            self.execution(trace, &group, member, facts, items)
        }
    }
    fn execution(
        &mut self,
        trace: &mut Trace,
        items: &[usize],
        member: Option<&str>,
        facts: Facts,
        all: &[usize],
    ) {
        let first = items[0];
        let many = items.len() > 1;
        trace.mark(Mark::Execution);
        let out = &mut trace.text;
        out.item().push_str(&self.head);
        if let Some(path) = member {
            match (many, all.len()) {
                (false, 2..) => out
                    .key("member")
                    .string(&format!("{path}/{}", first - all[0])),
                (false, _) => out.key("member").string(path),
                _ => out.key("members").string(path),
            }
            if many && (items.len() < all.len() || self.fields.is_empty()) {
                out.key("items").integers(items.iter().map(|i| i - all[0]))
            }
        }
        let conditions = |out: &mut Json, i: usize| {
            out.list(&self.picks[i].conditions, |out, flag| {
                out.encoded(&Cell::Bool(*flag))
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
                out.encoded(&self.result(i, j));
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
        if !self.known.contains_key(&facts) {
            let present = facts.iter().copied().take_while(|&j| j != usize::MAX);
            let access = self.access(first, &present.collect::<Facts>());
            self.known.insert(facts.clone(), access);
        }
        let access = &self.known[&facts];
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
