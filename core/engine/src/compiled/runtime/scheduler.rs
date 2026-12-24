use super::*;
use crate::nodes::input::dates::DeclaredDates;
use ahash::HashMap;
use smallvec::SmallVec;
use std::borrow::Cow;
use std::collections::BTreeSet;
use zen_expression::lane::rows::{BySlot, Observe};

/// The rows of a graph that a node ran on: all of them, or those marked.
#[derive(Default)]
pub(super) struct Route {
    whole: bool,
    rows: Vec<usize>,
    marks: Vec<bool>,
    picks: Vec<matching::Pick>,
}
impl Route {
    pub(super) fn published(&self, node: &Node, row: usize) -> bool {
        self.active(row)
            && match &node.op {
                Op::Switch(s) if !s.connected.is_empty() => {
                    let picks = self.picks.get(row);
                    picks.is_some_and(|p| p.hits.iter().any(|&i| s.connected[i]))
                }
                _ => true,
            }
    }
    fn ran(&self) -> bool {
        self.whole || !self.rows.is_empty()
    }
    fn active(&self, r: usize) -> bool {
        self.whole || self.marks.get(r) == Some(&true)
    }
    fn mark(&mut self, rows: &[usize], len: usize) {
        self.marks.resize(len, false);
        rows.iter().for_each(|&r| self.marks[r] = true);
        self.rows.extend(rows);
        if !self.rows.is_sorted() {
            self.rows.sort_unstable()
        }
    }
    fn clear(&mut self) {
        self.whole = false;
        self.rows.clear();
        self.marks.clear();
        self.picks.clear()
    }
    fn covers(&self, edge: &Edge) -> bool {
        self.whole && edge.gate == Gate::Open
    }
    pub(super) fn passes(&self, edge: &Edge, r: usize) -> bool {
        self.active(r) && (edge.gate == Gate::Open || edge.gate.admits(&self.picks[r].hits))
    }
}
/// The order in which V1 runs the nodes of a row. Dropping a branch starts
/// its walk again, and only nodes seen by the last one count as results.
#[derive(Clone)]
struct Reached {
    places: Vec<Option<usize>>,
    seen: Vec<bool>,
}
/// Rows whose switches agreed so far have reached the same nodes.
#[derive(Default)]
pub(super) struct Outcomes {
    rows: Vec<usize>,
    known: HashMap<(usize, usize, SmallVec<[usize; 1]>), usize>,
    reached: Vec<Option<Reached>>,
}
impl Outcomes {
    fn new(len: usize) -> Self {
        Self {
            rows: vec![0; len],
            reached: vec![None],
            ..Default::default()
        }
    }
    fn reached(&mut self, row: usize, find: impl FnOnce() -> Reached) -> &Reached {
        self.reached[self.rows[row]].get_or_insert_with(find)
    }
    pub(super) fn before(&self, row: usize, node: usize, current: usize) -> bool {
        let order = self.rows.get(row).and_then(|&i| self.reached[i].as_ref());
        order.is_none_or(|order| match (order.places[node], order.places[current]) {
            (place, Some(current)) => place.is_some_and(|place| place < current),
            _ => true,
        })
    }
    fn note(&mut self, row: usize, switch: usize, pick: &matching::Pick) {
        let next = self.reached.len();
        let key = (self.rows[row], switch, pick.hits.clone());
        self.rows[row] = *self.known.entry(key).or_insert(next);
        if self.rows[row] == next {
            self.reached.push(None)
        }
    }
}
impl Walk {
    fn entry(nodes: &[Node]) -> usize {
        let input = nodes.iter().position(|n| matches!(n.op, Op::Input(_)));
        input.expect("a graph has one input")
    }
    /// Which nodes must wait for the walk of a row to reach them: those that
    /// lead to no output, hang off no input, or can come after an output,
    /// or read what others published before them.
    pub(in crate::compiled) fn plan(links: Vec<Link>, nodes: &[Node]) -> Option<Self> {
        if links.iter().all(|l| l.gate == Gate::Open) {
            return None;
        }
        let output = |i: usize| matches!(nodes[i].op, Op::Output(_));
        let into = |i: usize| links.iter().filter(move |l| l.to == i);
        let mut loose = vec![false; nodes.len()];
        for i in 0..nodes.len() {
            loose[i] = i != Self::entry(nodes)
                && (into(i).next().is_none() || into(i).any(|l| loose[l.from]))
        }
        let mut upward: Vec<_> = links.iter().map(|l| (l.from, l.to)).collect();
        upward.sort_unstable();
        let leads = |end: usize| {
            let mut leads = vec![false; nodes.len()];
            leads[end] = true;
            for &(from, to) in upward.iter().rev() {
                leads[from] |= leads[to]
            }
            (end, leads)
        };
        let ends = |i: &usize| output(*i);
        let outputs: Vec<_> = (0..nodes.len()).filter(ends).map(leads).collect();
        let mut inward: Vec<_> = links.iter().collect();
        inward.sort_unstable_by_key(|l| l.to);
        let arms: Vec<_> = (0..nodes.len())
            .map(|i| {
                nodes[i]
                    .routes()
                    .then(|| Self::arms(i, &inward, nodes.len()))
            })
            .collect();
        let first = |i: usize| matches!(&nodes[i].op, Op::Switch(s) if s.mode == Mode::Route);
        let apart = |a: usize, b: usize| {
            let mut arms = arms.iter().enumerate();
            arms.any(|(i, arms)| match arms.as_ref().map(|v| (&v[a], &v[b])) {
                Some((Some(a), Some(b))) => first(i) && a.is_disjoint(b),
                _ => false,
            })
        };
        let mut gated = loose;
        for i in 0..nodes.len() {
            let races = |(end, leads): &(usize, Vec<bool>)| !leads[i] && !apart(i, *end);
            gated[i] |= into(i).any(|l| gated[l.from])
                || !outputs.is_empty() && !outputs.iter().any(|(_, leads)| leads[i])
                || outputs.iter().any(races)
                || nodes[i].needs_history && {
                    let (_, leads) = leads(i);
                    let mut follows = vec![false; nodes.len()];
                    follows[i] = true;
                    for &(from, to) in &upward {
                        follows[to] |= follows[from]
                    }
                    // Past a dropped branch the switch itself comes later.
                    let sure =
                        |j: usize| leads[j] && arms[j].as_ref().is_none_or(|v| v[i].is_some());
                    (0..nodes.len()).any(|j| j != i && !sure(j) && !follows[j] && !apart(i, j))
                }
        }
        gated.contains(&true).then_some(Self { gated, links })
    }
    /// The arms of a switch behind which each node lies, if it can
    /// only be reached through that switch.
    fn arms<'l>(switch: usize, inward: &[&'l Link], len: usize) -> Vec<Option<BTreeSet<&'l Gate>>> {
        let mut arms: Vec<Option<BTreeSet<_>>> = vec![None; len];
        for into in inward.chunk_by(|a, b| a.to == b.to) {
            let mut all = Some(BTreeSet::new());
            for link in into {
                let behind = match link.from == switch {
                    true => Some([&link.gate].into()),
                    false => arms[link.from].clone(),
                };
                all = all.zip(behind).map(|(a, b)| &a | &b)
            }
            arms[into[0].to] = all
        }
        arms
    }
    fn select<'w>(
        &'w self,
        live: &'w [bool],
        test: impl Fn(&Link) -> bool + 'w,
    ) -> impl DoubleEndedIterator<Item = usize> + 'w {
        (0..live.len()).filter(move |&i| live[i] && test(&self.links[i]))
    }
    fn cut(&self, link: usize, live: &mut [bool]) {
        if !std::mem::take(&mut live[link]) {
            return;
        }
        let Link { from, to, .. } = self.links[link];
        let mut orphans = vec![];
        if self.select(live, |l| l.to == to).next().is_none() {
            orphans.extend(self.select(live, |l| l.from == to))
        }
        if self.select(live, |l| l.from == from).next().is_none() {
            orphans.extend(self.select(live, |l| l.to == from))
        }
        for link in orphans {
            self.cut(link, live)
        }
    }
    fn admits(&self, id: usize, node: &Node, order: &Reached, ran: impl Fn(usize) -> bool) -> bool {
        let places = &order.places;
        let done = |i: usize| places[i].is_none() || ran(i);
        let mut into = self.links.iter().filter(|l| l.to == id);
        places[id].is_some()
            && into.all(|l| done(l.from))
            && (!node.needs_history
                || (0..places.len()).all(|i| places[i] >= places[id] || done(i)))
    }
    fn reached(&self, nodes: &[Node], routes: &[Route], row: usize) -> Reached {
        let mut live = vec![true; self.links.len()];
        let mut places = vec![None; nodes.len()];
        let mut next = 0..;
        let entry = Self::entry(nodes);
        let seen = 'walk: loop {
            let mut seen = vec![false; nodes.len()];
            let mut stack = vec![];
            let linked = |l: &Link| l.from == entry || l.to == entry;
            if self.select(&live, linked).next().is_some() {
                stack.push(entry)
            }
            while let Some(i) = stack.pop() {
                if seen[i] {
                    continue;
                }
                let depth = stack.len();
                stack.push(i);
                let waits = self.select(&live, |l| l.to == i && !seen[l.from]);
                stack.extend(waits.rev().map(|l| self.links[l].from));
                if stack.len() > depth + 1 {
                    continue;
                }
                stack.pop();
                seen[i] = true;
                if nodes[i].routes() && routes[i].active(row) {
                    let hits = &routes[i].picks[row].hits;
                    let missed = |&l: &usize| !self.links[l].gate.admits(hits);
                    let next = self.select(&live, |l| l.from == i);
                    let missed: Vec<_> = next.filter(missed).collect();
                    if !missed.is_empty() {
                        missed.into_iter().for_each(|l| self.cut(l, &mut live));
                        continue 'walk;
                    }
                }
                places[i] = places[i].or_else(|| next.next());
                let waiting = nodes[i].routes() && !routes[i].active(row);
                if waiting || matches!(nodes[i].op, Op::Output(_)) {
                    break 'walk seen;
                }
                let next = self.select(&live, |l| l.from == i);
                stack.extend(next.rev().map(|l| self.links[l].to))
            }
            break seen;
        };
        Reached { places, seen }
    }
}
impl<'a> Frame<'a> {
    pub(super) async fn graph(
        &mut self,
        g: &Graph,
        rows: &[usize],
        depth: u8,
        cx: &mut Context<'_>,
    ) {
        for &r in rows.iter().filter(|_| cx.options.trace) {
            self.traces[r].text.push_str("\"nodes\":[")
        }
        if depth < cx.options.max_depth {
            self.visit(g, rows, depth, cx).await
        } else {
            for &r in rows {
                self.fail(r, EvaluationError::DepthLimitExceeded)
            }
        }
        for &r in rows.iter().filter(|_| cx.options.trace) {
            self.traces[r].text.push(']')
        }
    }
    /// Every node runs on the rows that reach it. Where these are all rows of
    /// the graph, the list of rows and the columns are shared as they are.
    async fn visit(&mut self, g: &Graph, all: &[usize], depth: u8, cx: &mut Context<'_>) {
        let n = self.data.len();
        let mut routes = self.routing.pop().unwrap_or_default();
        routes.iter_mut().for_each(Route::clear);
        routes.resize_with(g.nodes.len(), Route::default);
        let mut outcomes = Outcomes::new(if g.walk.is_some() { n } else { 0 });
        let mut ended: Vec<usize> = vec![];
        let mut trail = vec![None; if cx.options.trace { n } else { 0 }];
        for (visits, rows, serial) in g.span.batches(&g.visits, all) {
            let opened = cx.enter(serial);
            for &NodeId(index) in visits {
                let node = &g.nodes[index];
                let mut live = match &node.edges[..] {
                    [e] if !routes[e.from.0].whole && rows.len() == all.len() => {
                        Cow::Owned(routes[e.from.0].rows.clone())
                    }
                    _ => Cow::Borrowed(rows),
                };
                let own = &routes[index];
                let open =
                    node.edges.is_empty() || node.edges.iter().any(|e| routes[e.from.0].covers(e));
                let first = open && ended.is_empty() && !own.ran();
                if !first || self.failed > 0 {
                    live.to_mut().retain(|&r| {
                        self.live(r)
                            && !own.active(r)
                            && !ended.iter().any(|&i: &usize| routes[i].active(r))
                            && (open || node.edges.iter().any(|e| routes[e.from.0].passes(e, r)))
                    })
                }
                let gated = g.walk.as_ref().filter(|w| w.gated[index]);
                if let Some(walk) = gated {
                    live.to_mut().retain(|&r| {
                        let reached = || walk.reached(&g.nodes, &routes, r);
                        let order = outcomes.reached(r, reached);
                        walk.admits(index, node, order, |i| routes[i].active(r))
                    })
                }
                if live.is_empty() {
                    continue;
                }
                if let Some(join) = &node.join {
                    self.join(join, &node.edges, node.input, g, &routes, &live, cx)
                }
                match first && gated.is_none() && rows.len() == all.len() {
                    true => routes[index].whole = true,
                    false => routes[index].mark(&live, n),
                }
                if matches!(node.op, Op::Output(_)) && !ended.contains(&index) {
                    ended.push(index)
                }
                self.receive(node, &live);
                if node.merges {
                    self.data.retain_patched(node.input)
                }
                let mut picks = std::mem::take(&mut routes[index].picks);
                let mut items = Vec::new();
                let view = history::Published {
                    graph: g,
                    routes: &routes,
                    outcomes: &outcomes,
                    current: index,
                    parent: cx.history,
                };
                let cx = &mut cx.scoped(node.needs_history.then_some(&view));
                let caller = cx.journal.as_deref_mut().and_then(|journal| {
                    let rows = live.iter().map(|&r| self.origin(r));
                    journal.enter(None, &node.model.id, rows)
                });
                let start = cx.options.trace.then(Instant::now);
                if start.is_some() {
                    self.begin(g, index, &routes, &mut trail, &live)
                }
                let before = self.failed;
                self.argument(node, &live, cx);
                let mut active = Cow::Borrowed(&*live);
                if self.failed > before {
                    active.to_mut().retain(|&r| self.live(r))
                }
                if let Some(each) = node.each {
                    items = self.each(node, each, &active, depth, cx).await;
                } else if !active.is_empty() {
                    self.execute(node, &active, depth, &mut picks, cx).await;
                    if node.output != node.value && !self.forward(node, &active) {
                        cx.observe(|d| d.records += active.len());
                        self.write(node.output, &active, |data, r| {
                            let value = match &node.op {
                                Op::Call(Child::Linked(g)) if !g.exports.is_empty() => {
                                    data.merged(node.value, r, None)
                                }
                                _ => data.at(node.value, r).materialize(),
                            };
                            node.transform(data, r, value).into()
                        })
                    }
                }
                if node.retain || cx.options.trace {
                    self.data.retain(node.output)
                }
                if let Some(start) = start {
                    let perf = start.elapsed().as_nanos() as u64;
                    self.record(node, &live, &picks, &items, perf)
                }
                if let Some(journal) = cx.journal.as_deref_mut() {
                    let failed = live.iter().filter(|_| self.failed > before);
                    let failed = failed.filter(|&&r| !self.live(r));
                    journal.leave(caller, failed.map(|&r| self.origin(r)))
                }
                if g.walk.is_some() && node.routes() {
                    for &r in &*live {
                        outcomes.note(r, index, &picks[r])
                    }
                }
                routes[index].picks = picks
            }
            cx.leave(opened);
        }
        if let Some((edges, join)) = &g.end {
            self.finish(g, edges, join, all, &mut routes, &mut outcomes, cx)
        }
        self.routing.push(routes)
    }
    /// Join the rows of the nodes which nothing follows. Rows that reach none
    /// of them end with an empty record.
    fn finish(
        &mut self,
        g: &Graph,
        edges: &[Edge],
        join: &Join,
        rows: &[usize],
        routes: &mut [Route],
        outcomes: &mut Outcomes,
        cx: &mut Context,
    ) {
        let rows: Vec<_> = rows.iter().copied().filter(|&r| self.live(r)).collect();
        if let Some(walk) = &g.walk {
            let mut ends = vec![vec![]; edges.len()];
            for &r in &rows {
                let order = outcomes.reached(r, || walk.reached(&g.nodes, routes, r));
                let nodes = edges.iter().map(|e| e.from.0).zip(&mut ends);
                nodes
                    .filter(|(i, _)| order.seen[*i] && routes[*i].active(r))
                    .for_each(|(_, rows)| rows.push(r))
            }
            for (e, rows) in edges.iter().zip(ends) {
                routes[e.from.0].clear();
                routes[e.from.0].mark(&rows, self.data.len())
            }
        }
        let ends = |&r: &usize| edges.iter().any(|e| routes[e.from.0].active(r));
        let (reached, mut lost): (Vec<_>, Vec<_>) = rows.into_iter().partition(ends);
        self.join(join, edges, g.result, g, routes, &reached, cx);
        let bare = |r: &usize| !self.data.observe(g.result, *r).kind().has(Kinds::NESTED);
        lost.retain(|r| join.fresh || !bare(r));
        self.write(g.result, &lost, |_, _| Cell::EmptyRecord)
    }
    fn join(
        &mut self,
        join: &Join,
        edges: &[Edge],
        target: Slot,
        g: &Graph,
        routes: &[Route],
        selected: &[usize],
        cx: &mut Context,
    ) {
        let n = self.data.len();
        let mut incoming = vec![SmallVec::<[usize; 4]>::new(); n];
        for (k, e) in edges.iter().enumerate() {
            let route = &routes[e.from.0];
            let passing = selected.iter().filter(|&&r| route.passes(e, r));
            passing.for_each(|&r| incoming[r].push(k))
        }
        let live = |r: usize| incoming[r].iter().copied();
        let covers = |edge: usize, rows: &[usize]| {
            let e = &edges[edge];
            routes[e.from.0].covers(e) || rows.iter().all(|&r| incoming[r].contains(&edge))
        };
        let merged = |r: usize| join.fresh || incoming[r].len() > 1;
        let free = |&base: &Slot| self.data.forwards(target, base, selected);
        let shared = join.base.filter(free);
        if let Some(base) = shared {
            self.data.forward(target, base)
        }
        let several = selected.iter().any(|&r| merged(r));
        let compared = shared.filter(|_| several);
        let flat = compared.map(|base| self.data.flat(base, selected, None));
        let kind = |s, r| self.data.observe(s, r).kind();
        let new = |p| self.data.reader(p).kinds(selected) == Kinds::MISSING;
        let steady = |f: &JoinField| {
            f.sources.len() == 1 && f.prior.is_none_or(new)
                || f.sources.iter().all(|s| !self.data.absent(s.1, selected))
        };
        let aligned =
            join.aligned[usize::from(several)] && (!several || join.fields.iter().all(steady));
        let ordered = |r: usize| aligned || join.ordered(live(r), |s| kind(s, r));
        let flat = |r: usize| match &flat {
            Some(rows) => rows.len() == selected.len() || rows.binary_search(&r).is_ok(),
            None => true,
        };
        let regular = |rows: &[usize]| match shared {
            _ if !rows.iter().all(|&r| ordered(r)) => false,
            Some(base) => {
                self.data.reader(base).records(rows) && rows.iter().all(|&r| flat(r) || !merged(r))
            }
            None => {
                join.base.is_none()
                    && join.fields.iter().any(|f| {
                        let last =
                            |s: &&(usize, Slot)| rows.iter().any(|&r| incoming[r].contains(&s.0));
                        let last = f.sources.iter().rfind(last);
                        last.is_some_and(|s| covers(s.0, rows) && !self.data.absent(s.1, rows))
                    })
            }
        };
        let (normal, fallback) = match regular(selected) {
            true => (Cow::Borrowed(selected), vec![]),
            false => {
                let (normal, rest): (Vec<_>, _) =
                    selected.iter().copied().partition(|&r| regular(&[r]));
                (Cow::Owned(normal), rest)
            }
        };
        if !fallback.is_empty() {
            cx.observe(|d| d.records += fallback.len());
            self.write(target, &fallback, |data, r| {
                let mut incoming = live(r).map(|e| data.at(g.nodes[edges[e].from.0].output, r));
                let head = if join.fresh { None } else { incoming.next() };
                let head = head.filter(|v| v.kind().has(Kinds::NESTED));
                incoming.fold(head.unwrap_or(Cell::EmptyRecord), Cell::overlay)
            })
        }
        for f in join.fields.iter().filter(|_| !normal.is_empty()) {
            if let [(edge, source)] = f.sources.as_slice() {
                let settled = |p: Slot| {
                    let prior = self.data.reader(p);
                    let unset = |r| matches!(prior.observe(r), Cell::Missing);
                    prior.kinds(&normal) == Kinds::MISSING
                        || normal.iter().all(|&r| !merged(r) || unset(r))
                };
                if normal.len() == n
                    && source.index() < f.target.index()
                    && covers(*edge, &normal)
                    && f.prior.is_none_or(settled)
                    && (!join.fresh && *edge == 0 || !self.data.absent(*source, &normal))
                {
                    self.data.forward(f.target, *source);
                    continue;
                }
            }
            self.write(f.target, &normal, |data, r| {
                let values = live(r).map(|e| match f.sources.iter().find(|s| s.0 == e) {
                    Some(&(_, source)) => data.at(source, r),
                    None => f.prior.map(|p| data.at(p, r)).unwrap_or_default(),
                });
                let start = join.fresh.then_some(Cell::Missing).into_iter();
                start.chain(values).reduce(Cell::merge).unwrap_or_default()
            })
        }
    }
    /// Read a version in the place of another one.
    pub(super) fn hand(&mut self, target: Slot, source: Slot, rows: &[usize]) {
        if self.data.forwards(target, source, rows) {
            self.data.forward(target, source)
        } else {
            self.copy(target, source, rows)
        }
    }
    fn receive(&mut self, node: &Node, live: &[usize]) {
        if let Some(slot) = node.incoming {
            if self.data.reader(slot).kinds(live).within(Kinds::NESTED) {
                return self.hand(node.input, slot, live);
            }
            self.write(node.input, live, |data, r| match data.at(slot, r) {
                v if v.kind().has(Kinds::NESTED) => v,
                _ => Cell::EmptyRecord,
            })
        } else if node.edges.is_empty() && !matches!(node.op, Op::Input(_)) {
            self.write(node.input, live, |_, _| Cell::EmptyRecord)
        }
    }
    fn argument(&mut self, node: &Node, live: &[usize], cx: &mut Context) {
        let Some(select) = &node.select else { return };
        if select.projection().is_none() {
            let out = self.eval(select, live, Site::Node(node), cx);
            self.scatter(node.arg, live, out)
        } else if !self.records(node.given, live) {
            let out = self.eval(select, live, Site::Node(node), cx);
            self.data.recycle(out)
        }
    }
    fn records(&self, given: Option<Slot>, rows: &[usize]) -> bool {
        given.is_none_or(|s| self.data.reader(s).records(rows))
    }
    fn forward(&mut self, node: &Node, rows: &[usize]) -> bool {
        match &node.publish {
            Publish::Wrap(target) if rows.len() == self.data.len() => {
                self.data.forward(*target, node.value)
            }
            Publish::Fields(patches) => {
                let whole = (node.input, node.given);
                let (input, given) = node.each.map_or(whole, |e| (e.item, Some(e.item)));
                if !self.data.forwards(node.output, input, rows) || !self.records(given, rows) {
                    return false;
                }
                self.data.forward(node.output, input);
                for p in patches {
                    self.data.merge_field(p.target, p.prior, p.value, rows)
                }
            }
            Publish::Value
                if node.attrs.pass_through
                    && node.attrs.output_path.is_none()
                    && node.value.index() < node.output.index()
                    && self.data.forwards(node.output, node.value, rows)
                    && self.data.flat(node.value, rows, Some(node.input)).len() == rows.len() =>
            {
                self.data.forward(node.output, node.value)
            }
            _ => return false,
        }
        true
    }
    async fn execute(
        &mut self,
        node: &Node,
        rows: &[usize],
        depth: u8,
        picks: &mut Vec<Pick>,
        cx: &mut Context<'_>,
    ) {
        let site = Site::Node(node);
        match &node.op {
            // Dates reach a called decision as text and stay dates outside.
            Op::Input(None) if node.value != node.input => {
                self.hand(node.value, node.input, rows);
                let dated = self.data.dynamic(node.input, rows);
                let zone = cx.evaluation.timezone;
                self.write(node.value, &dated, |data, r| {
                    let v = data.at(node.input, r).materialize();
                    DeclaredDates::prepare(&v, None, zone).unwrap_or(v).into()
                })
            }
            Op::Input(None) | Op::Output(None) => {}
            Op::Assign(list) => {
                if list.is_empty() {
                    self.write(node.value, rows, |_, _| Cell::EmptyRecord)
                }
                self.assign(list, rows, site, cx)
            }
            Op::Switch(s) => self.select(s, rows, site, picks, cx),
            Op::Call(Child::Linked(g)) => {
                for &r in rows.iter().filter(|_| cx.options.trace) {
                    self.traces[r].open_call(&node.model.id)
                }
                Box::pin(self.graph(g, rows, depth + 1, cx)).await;
                for &r in rows.iter().filter(|_| cx.options.trace) {
                    self.traces[r].close_call()
                }
                let settled = |s| {
                    self.data.list(s).is_some() || self.data.flat(s, rows, None).len() == rows.len()
                };
                let whole = g.exports.is_empty();
                if whole && !g.merged() && !settled(g.result) {
                    self.write(g.value, rows, |data, r| {
                        data.merged(g.result, r, None).into()
                    })
                } else if whole && g.value != g.result {
                    self.hand(g.value, g.result, rows)
                }
                let present = |p: &Patch| !self.data.absent(p.value, rows);
                if !g.exports.is_empty() && !g.exports.iter().any(present) {
                    self.write(g.value, rows, |_, _| Cell::EmptyRecord)
                }
                for p in &g.exports {
                    self.data.merge_field(p.target, p.prior, p.value, rows)
                }
                for &r in rows {
                    if let Some(err) = self.errors[r].take() {
                        self.errors[r] = Some(Box::new(node.error(err.to_string())))
                    }
                }
            }
            Op::Call(Child::Dynamic(key)) => self.dynamic(node, key, rows, None, depth, cx).await,
            Op::Call(Child::Invalid(message)) => {
                for &r in rows {
                    self.fail(r, node.error(message.clone()))
                }
            }
            Op::Function(script) => self.javascript(node, script, rows, depth, cx).await,
            Op::Input(_) | Op::Output(_) | Op::Legacy | Op::Custom => {
                self.host(node, rows, depth, cx).await
            }
            Op::Assert(..) => unreachable!(),
        }
    }

    async fn each(
        &mut self,
        node: &Node,
        Each { item, list }: Each,
        rows: &[usize],
        depth: u8,
        cx: &mut Context<'_>,
    ) -> Vec<Items> {
        let mut frame = self.take_child();
        let full = rows.len() == self.data.len();
        // The body may read the list again as a result of the node before.
        let lent = |v: &(_, _, Slot)| full && v.2 == item && !node.needs_history;
        let previous = self.data.list(node.arg).filter(lent);
        let chained = previous.is_some();
        let (offsets, items) = match previous {
            Some((offsets, ..)) => (offsets.to_vec(), None),
            None => {
                let (rows, data) = (rows.iter().copied(), &mut frame.data);
                let (offsets, items, absent) = self.data.spread(node.arg, rows, data);
                for (r, _) in absent {
                    self.fail(r, node.error("Expected an array"))
                }
                (offsets, Some(items))
            }
        };
        let parents = Column::parents(&offsets, rows.iter().copied());
        let len = offsets[rows.len()];
        frame.start_child(len, cx);
        frame.descend(self, parents.iter().copied());
        match items {
            Some(items) => frame.data.adopt(item, items),
            None => self.data.exchange_list(node.arg, &mut frame.data),
        }
        if node.merges {
            frame.data.retain_patched(item)
        }
        let mut picks: Vec<Pick> = Vec::new();
        let mut domain = std::mem::take(&mut frame.indices);
        domain.clear();
        domain.extend(0..len);
        if len > 0 {
            let parent = cx
                .history
                .filter(|_| node.needs_history)
                .map(|view| history::Rows {
                    last: Default::default(),
                    view,
                    data: &self.data,
                    rows: &parents,
                });
            let cx = &mut cx.scoped(parent.as_ref().map(|v| v as &dyn history::History));
            if let Op::Call(Child::Dynamic(key)) = &node.op {
                frame
                    .dynamic(node, key, &domain, Some(&offsets), depth, cx)
                    .await;
            } else if node.in_turn() {
                for range in offsets.windows(2) {
                    let opened = cx.enter(true);
                    for row in domain[range[0]..range[1]].chunks(1) {
                        Box::pin(frame.execute(node, row, depth, &mut picks, cx)).await;
                        if !frame.live(row[0]) {
                            break;
                        }
                    }
                    cx.leave(opened);
                }
            } else {
                Box::pin(frame.execute(node, &domain, depth, &mut picks, cx)).await
            }
        }
        // The item domain may be swapped into another loop or recycled.
        let mut items = vec![];
        if cx.options.trace {
            items = self.record_items(node, rows, &offsets, &mut frame, &picks)
        }
        let ranges = offsets.windows(2).map(|range| range[0]..range[1]);
        self.raise(&mut frame, rows.iter().copied().zip(ranges));
        let attrs = &node.attrs;
        let result = node.item_result();
        let list = list.filter(|&target| {
            let ordered = || rows.windows(2).all(|r| r[0] < r[1]);
            let flat = || frame.data.flat(node.value, &domain, Some(item)).len() == len;
            let fresh = if attrs.pass_through {
                node.output
            } else {
                target
            };
            if !full && !(self.data.vacant(fresh) && ordered()) {
                return false;
            }
            !attrs.pass_through || self.records(node.given, rows) && (node.patched() || flat())
        });
        let list = list.filter(|_| !node.patched() || frame.forward(node, &domain));
        let mut lists = vec![];
        if list.is_none() {
            cx.observe(|d| d.records += len);
            lists.extend(offsets.windows(2).map(|range| {
                let values = (range[0]..range[1]).map(|i| {
                    let v = frame.data.at(node.value, i);
                    Variable::from(match attrs.pass_through {
                        true => frame.data.at(item, i).overlay(v),
                        false => v,
                    })
                });
                Variable::from_array(values.collect())
            }))
        }
        if chained {
            self.data.exchange_list(node.arg, &mut frame.data)
        }
        if let Some(target) = list {
            if attrs.pass_through && target != node.output {
                self.data.forward(node.output, node.input)
            }
            if chained {
                self.data.project_list(target, node.arg, result)
            } else {
                self.data
                    .publish_items(target, rows, offsets, &mut frame.data, result)
            }
        } else {
            let mut output = self.data.buffer();
            let dst = output.values();
            for (&r, list) in rows.iter().zip(lists) {
                dst.push(match self.live(r) {
                    true => node.transform(&self.data, r, list).into(),
                    false => Cell::Missing,
                })
            }
            self.scatter(node.output, rows, output);
        }
        frame.indices = domain;
        self.children.push(frame);
        items
    }
}
impl Node {
    fn transform(&self, data: &Storage<'_>, r: usize, mut v: Variable) -> Variable {
        if let Some(path) = &self.attrs.output_path {
            let wrapper = Variable::empty_object();
            wrapper.dot_insert(path, v);
            v = wrapper;
        }
        if self.attrs.pass_through {
            data.at(self.input, r).overlay(v.into()).into()
        } else {
            v
        }
    }
}
