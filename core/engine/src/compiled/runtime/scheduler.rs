use super::{
    history, Cell, Child, Column, Context, Each, Edge, EvaluationError, Frame, Graph, Instant,
    Items, Join, JoinField, Kinds, Node, Op, Patch, Paths, PerRow, Picks, Publish, Site, Slot,
    SmallVec, Storage, Variable,
};
use crate::nodes::input::dates::DeclaredDates;
use std::borrow::Cow;
use zen_expression::lane::rows::{ByRow, BySlot, Observe};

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
    /// Nodes run on all rows whose turn it is. Between two nodes whose
    /// effects others can see, one row goes on before the next one starts,
    /// or as many as may wait together.
    async fn visit(&mut self, g: &Graph, rows: &[usize], depth: u8, cx: &mut Context<'_>) {
        let mut paths = Paths::new(g, rows);
        if let Some(first) = g.serial {
            while self.step(g, &mut paths, first, depth, cx).await {}
            let mut done = vec![];
            for group in paths.divide(cx.together(g.free())) {
                paths.all = group;
                let opened = cx.enter(true);
                while paths.serial() && self.step(g, &mut paths, usize::MAX, depth, cx).await {}
                cx.leave(opened);
                done.append(&mut paths.all)
            }
            paths.all = done
        }
        while self.step(g, &mut paths, usize::MAX, depth, cx).await {}
    }
    async fn step(
        &mut self,
        g: &Graph,
        paths: &mut Paths<'_, Graph>,
        end: usize,
        depth: u8,
        cx: &mut Context<'_>,
    ) -> bool {
        let Some((index, _)) = paths.next(end, self.data.len()) else {
            return false;
        };
        let node = g.nodes.get(index);
        let mut picks = Picks::default();
        let live = self.lively(paths.rows());
        match node.filter(|_| !live.is_empty()) {
            Some(node) => {
                self.node(g, node, &live, paths, &mut picks, depth, cx)
                    .await
            }
            None if node.is_none() => self.finish(g, &live, paths, cx),
            _ => {}
        }
        drop(live);
        let hits = |r: usize| picks.hits(r).iter().copied().collect();
        match node.is_some_and(Node::routes) {
            true => paths.part(|_, r| self.live(r).then(|| hits(r))),
            false => paths.pass(),
        }
        true
    }
    async fn node(
        &mut self,
        g: &Graph,
        node: &Node,
        live: &[usize],
        paths: &Paths<'_, Graph>,
        picks: &mut Picks,
        depth: u8,
        cx: &mut Context<'_>,
    ) {
        if let Some(join) = &node.join {
            self.join(join, &node.edges, node.input, g, paths, live, cx)
        }
        self.receive(node, live);
        let view = history::Published {
            graph: g,
            paths,
            parent: cx.history,
        };
        let cx = &mut cx.scoped(node.needs_history.then_some(&view));
        let caller = cx.journal.as_deref_mut().and_then(|journal| {
            let rows = live.iter().map(|&r| self.origin(r));
            journal.enter(None, &node.model.id, rows)
        });
        let trace = cx.options.trace;
        let start = trace.then(|| (Instant::now(), self.begin(g, node, paths, live)));
        let before = self.failed;
        self.argument(node, live, cx);
        let active = self.lively(Cow::Borrowed(live));
        let mut items = PerRow::default();
        if let Some(each) = node.each {
            items = Box::pin(self.each(node, each, &active, depth, cx)).await;
        } else if !active.is_empty() {
            self.execute(node, &active, depth, picks, cx).await;
            if node.output != node.value && !self.forward(node, &active) {
                cx.observe(|d| d.records += active.len());
                self.build(node.output, &active, |data, r| {
                    let value = match &node.op {
                        Op::Call(Child::Linked(g)) if !g.exports.is_empty() => {
                            data.merged(node.value, r, None)
                        }
                        _ => data.at(node.value, r).materialize(),
                    };
                    node.transform(data, r, value)
                })
            }
        }
        if let Some((start, time)) = start {
            time.set(start.elapsed().as_nanos() as u64);
            self.record(node, live, picks, &items)
        }
        if let Some(journal) = cx.journal.as_deref_mut() {
            let failed = live.iter().filter(|_| self.failed > before);
            let failed = failed.filter(|&&r| !self.live(r));
            journal.leave(caller, failed.map(|&r| self.origin(r)))
        }
    }
    /// Join the rows of the nodes which nothing follows. Rows that reach none
    /// of them end with an empty record.
    fn finish(&mut self, g: &Graph, rows: &[usize], paths: &Paths<Graph>, cx: &mut Context) {
        let (edges, join) = g.end.as_ref().expect("several ends");
        let ends = |r: &&usize| !paths.incoming(**r).is_empty();
        let (reached, mut lost): (Vec<_>, Vec<usize>) = rows.iter().partition(ends);
        self.join(join, edges, g.result, g, paths, &reached, cx);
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
        paths: &Paths<Graph>,
        selected: &[usize],
        cx: &mut Context,
    ) {
        let n = self.data.len();
        let incoming = |r: usize| paths.incoming(r);
        let output = |edge: usize| g.nodes[edges[edge].from.0].output;
        let live = |r: usize| incoming(r).iter().copied();
        if self.data.layout().references {
            return self.build(target, selected, |data, r| {
                let mut incoming = live(r).map(|e| data.at(output(e), r));
                let head = if join.fresh { None } else { incoming.next() };
                let head = head.filter(|v| v.kind().has(Kinds::NESTED));
                let head = head.unwrap_or(Cell::EmptyRecord).materialize();
                incoming.try_fold(head, |all, next| match join.fresh {
                    true => all.merged_in_place(&next.into()),
                    false => all.merged(&next.into()),
                })
            });
        }
        let covers =
            |edge: usize, rows: &[usize]| rows.iter().all(|&r| incoming(r).contains(&edge));
        let merged = |r: usize| join.fresh || incoming(r).len() > 1;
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
                            |s: &&(usize, Slot)| rows.iter().any(|&r| incoming(r).contains(&s.0));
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
                let mut incoming = live(r).map(|e| (e, data.at(output(e), r)));
                let head = if join.fresh { None } else { incoming.next() };
                let head = head.map(|(_, v)| v).filter(|v| v.kind().has(Kinds::NESTED));
                incoming.fold(head.unwrap_or(Cell::EmptyRecord), |all, (e, next)| {
                    let origins = join.origins[e].iter();
                    let origins = origins.map(|id| data.at(g.nodes[id.0].output, r));
                    all.overlay(next, &origins.collect::<SmallVec<[_; 2]>>())
                })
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
                let field = |record| data.project_reader(record, &data.layout()[f.target].step);
                let mut values = live(r).map(|e| match f.sources.iter().find(|s| s.0 == e) {
                    Some(&(_, source)) => (e, data.at(source, r)),
                    None => (e, f.prior.map(|p| data.at(p, r)).unwrap_or_default()),
                });
                let first = if join.fresh { None } else { values.next() };
                let first = first.map(|(_, v)| v).unwrap_or_default();
                values.fold(first, |all, (e, next)| {
                    let both = all.is_record() && next.is_record();
                    let mut origins = join.origins[e].iter().filter(|_| both);
                    let origin = origins.find_map(|id| {
                        let v = field(g.nodes[id.0].output).at(r);
                        v.is_record().then_some(v)
                    });
                    all.merge(next, origin.as_slice())
                })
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
            _ if self.data.layout().references => return false,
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
                    let Patch {
                        target,
                        prior,
                        value,
                    } = *p;
                    self.data
                        .merge_field(target, prior, value, rows, |data, r| {
                            Some(
                                node.handed
                                    .at(data, r)?
                                    .project(&data.layout()[target].step),
                            )
                        })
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
        picks: &mut Picks,
        cx: &mut Context<'_>,
    ) {
        let site = Site::Node(node);
        match &node.op {
            // Dates reach a called decision as text and stay dates outside.
            Op::Input(None) if node.value != node.input => {
                self.hand(node.value, node.input, rows);
                let dated = self.data.dynamic(node.input, rows);
                let zone = cx.evaluation.timezone;
                self.build(node.value, &dated, |data, r| {
                    let v = data.at(node.input, r).materialize();
                    let dates = |v: Variable| DeclaredDates::prepare(&v, None, zone).unwrap_or(v);
                    (!v.endless()).then(|| dates(v))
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
                    self.data
                        .merge_field(p.target, p.prior, p.value, rows, |_, _| None)
                }
                for &r in rows {
                    if let Some(err) = self.errors[r].take() {
                        self.errors[r] = Some(Box::new(node.error(err.to_string())))
                    }
                }
            }
            Op::Call(Child::Dynamic(key)) => {
                Box::pin(self.dynamic(node, key, rows, None, depth, cx)).await
            }
            Op::Call(Child::Invalid(message)) => {
                for &r in rows {
                    self.fail(r, node.error(message.clone()))
                }
            }
            Op::Function(script) => Box::pin(self.javascript(node, script, rows, depth, cx)).await,
            Op::Input(_) | Op::Output(_) | Op::Custom => {
                Box::pin(self.host(node, rows, depth, cx)).await
            }
            Op::Assert(..) => unreachable!(),
        }
    }

    async fn each(
        &mut self,
        node: &Node,
        Each { item, list, older }: Each,
        rows: &[usize],
        depth: u8,
        cx: &mut Context<'_>,
    ) -> PerRow<Items> {
        let full = rows.len() == self.data.len();
        // The body may read the list again as a result of the node before.
        let lent = |v: &(_, _, Slot)| full && v.2 == item && !node.needs_history;
        let previous = self.data.list(node.arg).filter(lent);
        let previous = previous.map(|(offsets, ..)| offsets.to_vec());
        let chained = previous.is_some();
        let (mut frame, offsets, parents, absent) = match previous {
            Some(offsets) => {
                let parents = Column::parents(&offsets, rows.iter().copied());
                let mut frame = self.take_child();
                frame.start_child(self, &parents, cx);
                self.data.exchange_list(node.arg, &mut frame.data);
                (frame, offsets, parents, vec![])
            }
            None => self.open(node.arg, item, rows, false, cx),
        };
        for (r, _) in absent {
            self.fail(r, node.error("Expected an array"))
        }
        let len = parents.len();
        let mut picks = Picks::default();
        let domain: Vec<_> = (0..len).collect();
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
                // Each request goes from item to item until one fails.
                let requests = offsets.windows(2).map(|range| range[0]..range[1]);
                let requests: Vec<_> = requests.filter(|items| !items.is_empty()).collect();
                for group in requests.chunks(cx.together(node.op.free())) {
                    let opened = cx.enter(true);
                    let mut left = group.to_vec();
                    while !left.is_empty() {
                        let next: Vec<_> = left.iter_mut().filter_map(Iterator::next).collect();
                        Box::pin(frame.execute(node, &next, depth, &mut picks, cx)).await;
                        left.retain(|items| !items.is_empty() && frame.live(items.start - 1))
                    }
                    cx.leave(opened);
                }
            } else {
                Box::pin(frame.execute(node, &domain, depth, &mut picks, cx)).await
            }
        }
        // The item domain may be swapped into another loop or recycled.
        let mut items = PerRow::default();
        if cx.options.trace {
            items = self.record_items(node, rows, &offsets, &mut frame, &picks)
        }
        let ranges = offsets.windows(2).map(|range| range[0]..range[1]);
        self.raise(&mut frame, rows.iter().copied().zip(ranges));
        let attrs = &node.attrs;
        let result = node.item_result();
        let replaces = |s| self.data.reader(s).kinds(rows).has(Kinds::LIST);
        let shared = self.data.layout().references;
        let list = list.filter(|_| !shared && !older.is_some_and(replaces));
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
                let mut values = (range[0]..range[1]).map(|i| {
                    let v = frame.data.at(node.value, i);
                    let handed = node.handed.at(&frame.data, i);
                    Some(Variable::from(match attrs.pass_through {
                        true if frame.data.layout().references => {
                            let item = frame.data.at(item, i).materialize();
                            return item.merged(&v.into());
                        }
                        true => frame.data.at(item, i).overlay(v, handed.as_slice()),
                        false => v,
                    }))
                });
                let list = values.try_fold(vec![], |mut list, v| {
                    list.push(v?);
                    Some(list)
                });
                list.map(Variable::from_array)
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
            let live = |(&r, list)| self.live(r).then_some((r, list));
            let lists: Vec<_> = rows.iter().zip(lists).filter_map(live).collect();
            let rows: Vec<_> = lists.iter().map(|(r, _)| *r).collect();
            let mut lists = lists.into_iter().map(|(_, list)| list);
            self.build(node.output, &rows, |data, r| {
                node.transform(data, r, lists.next().flatten()?)
            })
        }
        self.children.push(frame);
        items
    }
}
impl Node {
    fn transform(&self, data: &Storage<'_>, r: usize, mut v: Variable) -> Option<Variable> {
        if let Some(path) = &self.attrs.output_path {
            let wrapper = Variable::empty_object();
            wrapper.dot_insert(path, v);
            v = wrapper;
        }
        if self.attrs.pass_through && data.layout().references {
            data.at(self.input, r).materialize().merged(&v)
        } else if self.attrs.pass_through {
            let handed = self.handed.at(data, r).filter(|_| self.each.is_none());
            let input = data.at(self.input, r);
            Some(input.overlay(v.into(), handed.as_slice()).into())
        } else {
            Some(v)
        }
    }
}
