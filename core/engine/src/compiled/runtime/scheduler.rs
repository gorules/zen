use super::*;
use ahash::HashMap;
use std::collections::BTreeSet;

#[derive(Default)]
pub(super) struct Routing {
    routes: Vec<Route>,
    stopped: Vec<bool>,
    selected: Vec<usize>,
}
#[derive(Default)]
pub(super) struct Route {
    all: bool,
    active: Vec<bool>,
    picks: Vec<matching::Pick>,
    selected: Vec<usize>,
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
    fn active(&self, r: usize) -> bool {
        self.all || self.active.get(r) == Some(&true)
    }
    fn mark(&mut self, rows: &[usize], len: usize) {
        if rows.len() == len {
            self.all = true;
            return;
        }
        if !rows.is_empty() {
            self.active.resize(len, false);
            for &r in rows {
                self.active[r] = true
            }
        }
    }
    fn covers(&self, edge: &Edge) -> bool {
        self.all && edge.branch.is_none() && edge.branches.is_empty()
    }
    pub(super) fn passes(&self, edge: &Edge, r: usize) -> bool {
        self.active(r)
            && if edge.branches.is_empty() {
                edge.branch.is_none_or(|i| self.picks[r].hits.contains(&i))
            } else {
                self.picks[r]
                    .hits
                    .first()
                    .is_some_and(|&i| edge.branches[i])
            }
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
    known: HashMap<(usize, usize, smallvec::SmallVec<[usize; 1]>), usize>,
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
    /// Which nodes must wait for the walk of a row to reach them: those that
    /// lead to no output, hang off no input, or can come after an output,
    /// or read what others published before them.
    pub(in crate::compiled) fn plan(links: Vec<Link>, nodes: &[Node]) -> Option<Self> {
        if links.iter().all(|l| l.branch.is_none()) {
            return None;
        }
        let output = |i: usize| matches!(nodes[i].op, Op::Output(_));
        let into = |i: usize| links.iter().filter(move |l| l.to == i);
        let mut loose = vec![false; nodes.len()];
        for i in 1..nodes.len() {
            loose[i] = into(i).next().is_none() || into(i).any(|l| loose[l.from])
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
    fn arms(switch: usize, inward: &[&Link], len: usize) -> Vec<Option<BTreeSet<usize>>> {
        let mut arms: Vec<Option<BTreeSet<usize>>> = vec![None; len];
        for into in inward.chunk_by(|a, b| a.to == b.to) {
            let mut all = Some(BTreeSet::new());
            for link in into {
                let behind = match link.from == switch {
                    true => Some(link.branch.into_iter().collect()),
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
        let seen = 'walk: loop {
            let mut seen = vec![false; nodes.len()];
            let mut stack = vec![];
            if self.select(&live, |l| l.from == 0).next().is_some() {
                stack.push(0)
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
                    let missed = |&l: &usize| {
                        let branch = self.links[l].branch;
                        branch.is_none_or(|b| !hits.contains(&b))
                    };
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
    async fn visit(&mut self, g: &Graph, rows: &[usize], depth: u8, cx: &mut Context<'_>) {
        let n = self.data.len();
        let Routing {
            mut routes,
            mut stopped,
            mut selected,
        } = if g.straight {
            Routing::default()
        } else {
            self.routing.pop().unwrap_or_default()
        };
        if !g.straight {
            if routes.len() < g.nodes.len() {
                routes.resize_with(g.nodes.len(), Route::default)
            }
            for r in &mut routes[..g.nodes.len()] {
                r.active.clear();
                r.all = false;
                r.picks.clear();
                r.selected.clear()
            }
            stopped.clear();
            stopped.resize(n, false)
        }
        let mut outcomes = Outcomes::new(if g.walk.is_some() { n } else { 0 });
        let mut trail = Trail::new(g);
        let all_rows = rows;
        for (visits, rows, serial) in g.span.batches(&g.visits, rows) {
            let opened = cx.enter(serial);
            let mut straight = std::borrow::Cow::Borrowed(rows);
            if g.straight && self.failed > 0 {
                straight.to_mut().retain(|&r| self.live(r))
            }
            for id in visits {
                let index = id.0;
                let node = &g.nodes[index];
                let live = if g.straight {
                    straight.as_ref()
                } else {
                    selected.clear();
                    let candidates =
                        if !serial && matches!(node.edges.as_slice(),[e] if e.branch.is_some()) {
                            routes[index].selected.as_slice()
                        } else {
                            rows
                        };
                    selected.extend(candidates.iter().copied().filter(|&r| {
                        !stopped[r]
                            && !routes[index].active(r)
                            && self.live(r)
                            && (node.edges.is_empty()
                                || node.edges.iter().any(|e| routes[e.from.0].passes(e, r)))
                    }));
                    if let Some(walk) = g.walk.as_ref().filter(|w| w.gated[index]) {
                        selected.retain(|&r| {
                            let reached = || walk.reached(&g.nodes, &routes, r);
                            let order = outcomes.reached(r, reached);
                            walk.admits(index, node, order, |i| routes[i].active(r))
                        })
                    }
                    if let Some(join) = node.join.as_ref().filter(|_| !selected.is_empty()) {
                        let whole = !cx.mutable && !serial && all_rows.len() == n;
                        self.join(join, g, node, &routes, &selected, whole, cx)
                    }
                    &selected
                };
                let before = self.failed;
                let mut choices = Vec::new();
                let mut items = Vec::new();
                if !g.straight {
                    routes[index].mark(live, n)
                }
                if !live.is_empty() {
                    self.receive(node, live, cx);
                    if node.merges {
                        self.data.retain_patched(node.input)
                    }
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
                        self.begin(node, &mut trail, live)
                    }
                    self.argument(node, live, cx);
                    let remaining;
                    let active = if self.failed == before {
                        live
                    } else {
                        remaining = live
                            .iter()
                            .copied()
                            .filter(|&r| self.live(r))
                            .collect::<Vec<_>>();
                        &remaining
                    };
                    if let Some(each) = node.each {
                        items = self.each(node, each, active, depth, cx).await;
                    } else if !active.is_empty() {
                        choices = self.execute(node, active, depth, cx).await;
                        // An ordered child invocation can normalize its result
                        // before the next invocation writes to the same slot.
                        let partial = (all_rows.len() != n || serial) && active.len() != n;
                        if node.output != node.value && (partial || !self.forward(node, active, cx))
                        {
                            cx.observe(|d| d.records += active.len());
                            self.write(node.output, active, |data, r| {
                                let value = match node.op {
                                    Op::Call(Child::Linked(ref g)) if !g.exports.is_empty() => {
                                        data.merged(node.value, r, None)
                                    }
                                    _ => data.at(node.value, r).materialize(),
                                };
                                node.transform(data, r, value).into()
                            })
                        }
                    }
                    if !cx.mutable && (node.retain || cx.options.trace) {
                        self.data.retain(node.output)
                    } else if node.retain
                        && !matches!(
                            self.data.input(node.output),
                            Some(Column::Struct(_) | Column::List(..))
                        )
                    {
                        self.write(node.output, live, |data, r| {
                            data.at(node.output, r).materialize().into()
                        });
                        cx.observe(|d| d.records += live.len());
                    }
                    if let Some(start) = start {
                        let perf = start.elapsed().as_nanos() as u64;
                        self.record(index, &routes, &mut trail, live, &choices, &items, perf)
                    }
                    if let Some(journal) = cx.journal.as_deref_mut() {
                        let failed = live.iter().filter(|_| self.failed > before);
                        let failed = failed.filter(|&&r| !self.live(r));
                        journal.leave(caller, failed.map(|&r| self.origin(r)))
                    }
                    if !g.straight && matches!(node.op, Op::Output(_)) {
                        for &r in live {
                            stopped[r] = true
                        }
                    }
                }
                if !g.straight {
                    if !choices.is_empty() {
                        if let Op::Switch(s) = &node.op {
                            for &r in live.iter().filter(|_| !s.fanout.is_empty()) {
                                for id in choices[r].hits.iter().flat_map(|&i| &s.fanout[i]) {
                                    routes[id.0].selected.push(r)
                                }
                            }
                        }
                        let previous = &mut routes[index].picks;
                        if previous.is_empty() {
                            *previous = choices
                        } else {
                            for &r in live {
                                previous[r] = std::mem::take(&mut choices[r])
                            }
                        }
                        if g.walk.is_some() && node.routes() {
                            for &r in live {
                                outcomes.note(r, index, &routes[index].picks[r])
                            }
                        }
                    }
                } else if before != self.failed {
                    straight.to_mut().retain(|&r| self.live(r));
                    if straight.is_empty() {
                        break;
                    }
                }
            }
            cx.leave(opened);
        }
        if !g.straight {
            self.finish(g, rows, &routes, &mut outcomes);
            self.routing.push(Routing {
                routes,
                stopped,
                selected,
            })
        }
    }
    fn join(
        &mut self,
        join: &Join,
        g: &Graph,
        node: &Node,
        routes: &[Route],
        selected: &[usize],
        whole: bool,
        cx: &mut Context,
    ) {
        let n = self.data.len();
        let passes = |edge: usize, r: usize| {
            let e = &node.edges[edge];
            routes[e.from.0].passes(e, r)
        };
        let covers = |edge: usize, rows: &[usize]| {
            let e = &node.edges[edge];
            routes[e.from.0].covers(e) || rows.iter().all(|&r| passes(edge, r))
        };
        let shared = join.base.filter(|_| whole);
        if let Some(base) = shared {
            self.data.forward(node.input, base);
            self.changed(node.input)
        }
        let live = |r: usize| (0..node.edges.len()).filter(move |&e| passes(e, r));
        let merged = |r: usize| live(r).nth(1).is_some();
        let compared = shared.filter(|_| selected.iter().any(|&r| merged(r)));
        let flat = compared.map(|base| self.data.flat(base, selected, None));
        let clean = flat
            .as_ref()
            .is_none_or(|rows| rows.len() == selected.len());
        let regular = |rows: &[usize]| match shared {
            Some(base) => {
                let flat = |r| {
                    flat.as_ref()
                        .is_some_and(|rows| rows.binary_search(r).is_ok())
                };
                self.data.reader(base).records(rows)
                    && (clean || rows.iter().all(|r| !merged(*r) || flat(r)))
            }
            None => join.fields.iter().any(|f| {
                let last = |s: &&(usize, Slot)| rows.iter().any(|&r| passes(s.0, r));
                let last = f.sources.iter().rfind(last);
                last.is_some_and(|s| covers(s.0, rows) && !self.data.absent(s.1, rows))
            }),
        };
        let mut normal = std::borrow::Cow::Borrowed(selected);
        let mut fallback = std::borrow::Cow::Borrowed(selected);
        if join.base.is_some() && shared.is_none() {
            normal = std::borrow::Cow::Borrowed(&[]);
        } else if !join.fields.is_empty() && regular(selected) {
            fallback = std::borrow::Cow::Borrowed(&[])
        } else if !join.fields.is_empty() {
            let (regular, exceptions): (Vec<_>, Vec<_>) =
                selected.iter().partition(|&&r| regular(&[r]));
            normal = std::borrow::Cow::Owned(regular);
            fallback = std::borrow::Cow::Owned(exceptions);
        }
        if !fallback.is_empty() {
            cx.observe(|d| d.records += fallback.len());
            self.write(node.input, &fallback, |data, r| {
                let mut incoming = node
                    .edges
                    .iter()
                    .filter(|e| routes[e.from.0].passes(e, r))
                    .map(|e| data.at(g.nodes[e.from.0].output, r).materialize());
                let head = incoming
                    .next()
                    .filter(|v| v.is_object() || v.is_array())
                    .unwrap_or_else(Variable::empty_object);
                incoming
                    .fold(head, |mut left, right| left.merge_clone(&right))
                    .into()
            })
        }
        if !normal.is_empty() {
            for f in &join.fields {
                if let [(edge, source)] = f.sources.as_slice() {
                    let settled = |p: Slot| {
                        let prior = self.data.reader(p);
                        prior.kinds(&normal) == Kinds::MISSING
                            || normal
                                .iter()
                                .all(|&r| !merged(r) || matches!(prior.observe(r), Cell::Missing))
                    };
                    if !cx.mutable
                        && normal.len() == n
                        && source.index() < f.target.index()
                        && covers(*edge, &normal)
                        && f.prior.is_none_or(settled)
                        && (*edge == 0 || !self.data.absent(*source, &normal))
                    {
                        self.data.forward(f.target, *source);
                        self.changed(f.target);
                        continue;
                    }
                }
                self.write(f.target, &normal, |data, r| {
                    live(r)
                        .map(|e| match f.sources.iter().find(|s| s.0 == e) {
                            Some(&(_, source)) => data.at(source, r),
                            None => f.prior.map(|p| data.at(p, r)).unwrap_or_default(),
                        })
                        .reduce(Cell::merge)
                        .unwrap_or_default()
                });
            }
        }
    }
    fn receive(&mut self, node: &Node, live: &[usize], cx: &Context) {
        if let Some(slot) = node.incoming {
            // A direct table with no matched rule can have
            // linked fields but no record on that row.
            let record = |data: &Storage| data.reader(slot).kinds(live) == Kinds::RECORD;
            if !cx.mutable
                && self.data.forwards(node.input, slot, live)
                && (record(&self.data) || self.data.list(slot).is_some())
            {
                self.data.forward(node.input, slot);
                self.changed(node.input)
            } else if let Some(v) = self.data.input_view(slot).filter(|v| {
                matches!(v.column(), Column::Struct(_) | Column::List(..))
                    && matches!(v.selection(), lane::Selection::All)
            }) {
                self.data.bind_view(node.input, v);
            } else {
                self.write(node.input, live, |data, r| {
                    let v = data.at(slot, r);
                    if v.is_record() || v.list_len().is_some() {
                        v
                    } else {
                        Cell::EmptyRecord
                    }
                })
            }
        }
    }
    fn argument(&mut self, node: &Node, live: &[usize], cx: &mut Context) {
        let Some(select) = &node.select else { return };
        if select.projection().is_none() {
            let out = self.eval(select, live, Site::Node(node), cx);
            self.scatter(node.arg, live, out)
        } else if !self.data.reader(node.input).records(live) {
            let out = self.eval(select, live, Site::Node(node), cx);
            self.data.recycle(out)
        }
    }
    fn finish(&mut self, g: &Graph, rows: &[usize], routes: &[Route], outcomes: &mut Outcomes) {
        if g.terminals.len() == 1 && g.nodes[g.terminals[0].0].output == g.result {
            let missing: Vec<_> = rows
                .iter()
                .copied()
                .filter(|&r| !routes[g.terminals[0].0].active(r))
                .collect();
            if !missing.is_empty() {
                self.write(g.result, &missing, |_, _| Cell::EmptyRecord)
            }
        }
        if !g
            .terminals
            .iter()
            .any(|id| g.nodes[id.0].output == g.result)
        {
            self.write(g.result, rows, |data, r| {
                let mut result = Variable::empty_object();
                let walk = g.walk.as_ref();
                let find = |w: &Walk| w.reached(&g.nodes, routes, r);
                let reached = walk.map(|w| outcomes.reached(r, || find(w)));
                for id in &g.terminals {
                    if routes[id.0].active(r)
                        && reached.as_ref().is_none_or(|order| order.seen[id.0])
                    {
                        result = result.merge_clone(&data.at(g.nodes[id.0].output, r).materialize())
                    }
                }
                result.into()
            })
        }
    }
    fn forward(&mut self, node: &Node, rows: &[usize], cx: &mut Context) -> bool {
        match &node.publish {
            Publish::Wrap(target) if !cx.mutable && rows.len() == self.data.len() => {
                self.data.forward(*target, node.value);
                self.changed(*target)
            }
            Publish::Fields(patches) if !cx.mutable => {
                let input = node.each.map_or(node.input, |e| e.item);
                if !self.data.forwards(node.output, input, rows)
                    || !self.data.reader(input).records(rows)
                {
                    return false;
                }
                self.data.forward(node.output, input);
                self.changed(node.output);
                for p in patches {
                    self.changed(p.target);
                    self.data.merge_field(p.target, p.prior, p.value, rows)
                }
            }
            Publish::Value
                if !cx.mutable
                    && node.attrs.pass_through
                    && node.attrs.output_path.is_none()
                    && node.value.index() < node.output.index()
                    && self.data.forwards(node.output, node.value, rows)
                    && self.data.flat(node.value, rows, Some(node.input)).len() == rows.len() =>
            {
                self.data.forward(node.output, node.value);
                self.changed(node.output)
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
        cx: &mut Context<'_>,
    ) -> Vec<Pick> {
        let site = Site::Node(node);
        match &node.op {
            Op::Input(None) if depth > 0 && !self.data.record_scope(node.value) => {
                let mut changes = Vec::new();
                let mut out = self.data.buffer();
                let values = out.values();
                for &r in rows {
                    let Cell::Owned(v) = self.data.at(node.value, r) else {
                        continue;
                    };
                    if let Some(value) = crate::nodes::input::dates::DeclaredDates::prepare(
                        &v,
                        None,
                        cx.evaluation.timezone,
                    ) {
                        changes.push(r);
                        values.push(value.into())
                    }
                }
                if changes.is_empty() {
                    self.data.recycle(out)
                } else {
                    self.scatter(node.value, &changes, out)
                }
            }
            Op::Input(None) | Op::Output(None) => {}
            Op::Assign(list) => {
                if list.is_empty() {
                    self.write(node.value, rows, |_, _| Cell::EmptyRecord)
                }
                self.assign(list, rows, site, cx)
            }
            Op::Switch(s) => {
                let mut picks = vec![];
                self.select(s, rows, site, &mut picks, cx);
                return picks;
            }
            Op::Call(Child::Linked(g)) => {
                for &r in rows.iter().filter(|_| cx.options.trace) {
                    self.traces[r].open_call(&node.model.id)
                }
                Box::pin(self.graph(g, rows, depth + 1, cx)).await;
                for &r in rows.iter().filter(|_| cx.options.trace) {
                    self.traces[r].close_call(&node.model.id)
                }
                let settled = |s| {
                    self.data.list(s).is_some()
                        || !(cx.mutable && self.data.column(s).is_some())
                            && self.data.flat(s, rows, None).len() == rows.len()
                };
                let whole = g.exports.is_empty();
                if whole && !g.merged && !settled(g.result) {
                    self.write(g.value, rows, |data, r| {
                        data.merged(g.result, r, None).into()
                    })
                } else if whole && g.value != g.result {
                    if !cx.mutable && self.data.forwards(g.value, g.result, rows) {
                        self.data.forward(g.value, g.result);
                        self.changed(g.value)
                    } else {
                        self.write(g.value, rows, |data, r| data.at(g.result, r))
                    }
                }
                let present = |p: &Patch| !self.data.absent(p.value, rows);
                if !g.exports.is_empty() && !g.exports.iter().any(present) {
                    self.write(g.value, rows, |_, _| Cell::EmptyRecord)
                }
                for p in &g.exports {
                    self.changed(p.target);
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
            Op::Input(_) | Op::Output(_) | Op::Function(_) | Op::Custom => {
                self.host(node, rows, depth, cx).await
            }
            Op::Assert(..) => unreachable!(),
        }
        vec![]
    }

    // Only waive the item barrier if a previous item cannot fail or
    // mutate the next one. Draws remain in the ordinary request interval.
    fn total_items(&self, node: &Node, domain: &[usize], cx: &Context) -> bool {
        if node.effects == 0 {
            return false;
        }
        let check = |n: &Node| {
            n.op.assignments().is_some_and(|list| {
                !list.overlapping
                    && list.iter().all(|a| {
                        (!a.source.ordered
                            || cx.code[a.source.id.0]
                                .as_ref()
                                .is_ok_and(|p| p.facts.unconditional))
                            && self.total(&a.source, domain, cx)
                    })
            })
        };
        let bound = |n: &Node| matches!(n.op, Op::Input(None) | Op::Output(None));
        match &node.op {
            Op::Call(Child::Linked(g)) if g.straight => g
                .nodes
                .iter()
                .all(|n| n.each.is_none() && n.select.is_none() && (bound(n) || check(n))),
            _ => check(node),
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
        let mut offsets = Vec::with_capacity(rows.len() + 1);
        offsets.push(0);
        let mut parents = Vec::new();
        let mut frame = self.take_child();
        let mut items = None;
        let full = rows.len() == self.data.len();
        let dense = |o: &[usize]| full && o.len() == rows.len() + 1;
        let input = self.data.input(node.arg).and_then(Column::items);
        let direct = input.filter(|v| dense(v.0));
        let previous = self.data.list(node.arg).filter(|v| full && v.2 == item);
        let grouped = self.data.grouped(node.arg).filter(|v| dense(v.0));
        let chained = previous.is_some();
        let shared = grouped.map(|(_, items)| items.clone());
        if let Some(o) = previous
            .map(|(o, _, _)| o)
            .or_else(|| direct.map(|(o, _)| o))
            .or_else(|| grouped.map(|(o, _)| o))
        {
            offsets.extend_from_slice(&o[1..]);
        } else {
            let values = items.insert(frame.data.buffer()).values();
            for &r in rows {
                let list = self.data.at(node.arg, r);
                if let Some(len) = list.list_len() {
                    values.extend((0..len).map(|i| list.element(i)))
                } else {
                    self.fail(r, node.error("Expected an array"))
                }
                offsets.push(values.len());
            }
        }
        if node.needs_history || cx.options.seed.is_some() || cx.journal.is_some() {
            for (&r, &end) in rows.iter().zip(&offsets[1..]) {
                parents.resize(end, r)
            }
        }
        let len = offsets[rows.len()];
        frame.start_child(len, cx);
        frame.descend(self, parents.iter().copied(), cx);
        if chained {
            self.data.exchange_list(node.arg, &mut frame.data);
        } else if let Some(child) = shared {
            frame.data.bind_shared(item, child)
        } else if let Some((_, c)) = direct {
            frame.data.bind(item, *c)
        } else if let Some(items) = items {
            frame.publish(item, items)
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
            } else if node.ordered_items && !frame.total_items(node, &domain, cx) {
                for range in offsets.windows(2) {
                    let opened = cx.enter(node.effects > 0);
                    for row in domain[range[0]..range[1]].chunks(1) {
                        let mut own = Box::pin(frame.execute(node, row, depth, cx)).await;
                        if picks.is_empty() {
                            picks = own
                        } else {
                            picks[row[0]] = std::mem::take(&mut own[row[0]])
                        }
                        if !frame.live(row[0]) {
                            break;
                        }
                    }
                    cx.leave(opened);
                }
            } else {
                picks = Box::pin(frame.execute(node, &domain, depth, cx)).await;
            }
        }
        // The item domain may be swapped into another loop or recycled.
        let mut items = vec![];
        if cx.options.trace {
            items = self.record_items(node, rows, &offsets, &mut frame, &picks)
        }
        if frame.failed > 0 {
            for (&r, range) in rows.iter().zip(offsets.windows(2)) {
                let mut errors = frame.errors[range[0]..range[1]].iter_mut();
                if let Some(error) = errors.find_map(Option::take) {
                    self.fail(r, *error)
                }
            }
        }
        let attrs = &node.attrs;
        let result = node.item_result();
        let record = || self.data.reader(node.input).kinds(rows) == Kinds::RECORD;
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
            !attrs.pass_through || !cx.mutable && record() && (node.patched() || flat())
        });
        let list = list.filter(|_| !node.patched() || frame.forward(node, &domain, cx));
        if let Some(target) = list {
            if attrs.pass_through && target != node.output {
                self.data.forward(node.output, node.input);
                self.changed(node.output);
            }
            if chained {
                self.data.exchange_list(node.arg, &mut frame.data);
                self.data.project_list(target, node.arg, result)
            } else {
                self.data
                    .publish_items(target, rows, offsets, &mut frame.data, result)
            }
            self.changed(target);
        } else {
            cx.observe(|d| d.records += len);
            let lists: Vec<_> = (offsets.windows(2))
                .map(|range| {
                    let values = (range[0]..range[1]).map(|i| {
                        let v = frame.data.at(node.value, i).materialize();
                        if attrs.pass_through {
                            frame.data.at(item, i).materialize().merge_clone(&v)
                        } else {
                            v
                        }
                    });
                    Variable::from_array(values.collect())
                })
                .collect();
            if chained {
                self.data.exchange_list(node.arg, &mut frame.data)
            }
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
            data.at(self.input, r).materialize().merge_clone(&v)
        } else {
            v
        }
    }
}
