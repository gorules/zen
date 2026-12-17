use crate::compiled::census::Census;
use crate::compiled::graph::data::Data;
use crate::compiled::graph::plan::view::{Node, Ref, SlotId, M};
use crate::compiled::graph::plan::{JoinMode, Layout, Op, Program, SegEnd, SegPlan};
use crate::compiled::graph::CompiledGraph;
use crate::compiled::graph::Host;
use crate::compiled::host::graph::walker::GraphWalker;
use crate::compiled::leaf::{Bits, Leaf};
use petgraph::prelude::NodeIndex;
use std::rc::Rc;
use std::sync::Arc;
use store::{Branch, Group, Mark, Pending, Restated, Shredded, Store};
use zen_expression::lane::LaneRunner;
use zen_expression::Variable;

mod assemble;
pub(crate) use assemble::PlanOutcome;
mod child;
mod dedup;
mod ending;
mod fanout;
mod gather;
mod lane;
mod loops;
mod rows;
mod store;
mod table;
mod trace;
pub(crate) use trace::PlanTrace;

pub(crate) type Parents<'r> = &'r dyn Fn(usize) -> Option<Variable>;

struct Run<'r, 'a> {
    graph: &'r CompiledGraph,
    layout: &'r Layout,
    runner: LaneRunner,
    read_only: bool,
    share_snapshots: bool,
    host: Host<'r>,
    store: Store<'a>,
    failures: Vec<(usize, usize)>,
    shreds: Vec<(Leaf<'a>, Shredded<'a>)>,
    parents: Option<Parents<'r>>,
    trace: Option<Box<PlanTrace<'a>>>,
    whole: bool,
    nested: bool,
}

impl<'a> Run<'_, 'a> {
    fn alive(&self, positions: Option<Rc<[usize]>>, seen: &mut usize) -> Option<Rc<[usize]>> {
        self.store.errors.alive(positions, seen)
    }

    #[cold]
    fn fail(&mut self, node: NodeIndex, message: &Arc<str>, positions: Option<&Rc<[usize]>>) {
        let Some(step) = self.graph.step_at(node) else {
            return;
        };
        let message: Rc<str> = Rc::from(message.as_ref());
        let at: Vec<usize> = match positions {
            Some(positions) => positions.to_vec(),
            None => (0..self.store.rows).collect(),
        };
        for row in at {
            if self.store.errors.ok(row) {
                self.store.errors.fail(row, &step.node, message.clone());
            }
        }
    }

    #[cold]
    async fn walk(&mut self, root: Arc<SegPlan>) {
        let mut stack: Vec<Pending> = vec![Pending {
            branch: Branch {
                seg: root,
                positions: None,
            },
            parent: None,
        }];
        let mut children = Vec::new();
        while let Some(Pending { branch, parent }) = stack.pop() {
            if let Some(parent) = parent {
                self.store.rewind(parent);
            }
            let Branch { seg, positions } = branch;
            self.segment(&seg, positions, &mut children).await;
            let parent = Some(Mark {
                slots: seg.slots.len(),
                masks: seg.masks.exprs.len(),
            });
            stack.extend(
                children
                    .drain(..)
                    .rev()
                    .map(|branch| Pending { branch, parent }),
            );
        }
    }

    // Each row inserts a field at most once. The output is indexed by
    // position, then by field, so it is read like any other ordered view.
    fn compact_order(
        &mut self,
        seg: &SegPlan,
        width: usize,
        entries: &[(usize, M)],
        ranks: &[(usize, M)],
    ) {
        let mut next = vec![0; self.store.rows];
        let mut bits = vec![vec![0; self.store.words]; ranks.len()];
        for &(field, mask) in entries {
            let rows = self.store.mask(seg, mask);
            for (word, &active) in rows.iter().enumerate() {
                Bits::each(active, word * 64, |row| {
                    let at = next[row] * width + field;
                    Bits::set(&mut bits[at], row, true);
                    next[row] += 1;
                });
            }
        }
        for (&(_, mask), values) in ranks.iter().zip(bits) {
            self.store.produce(mask, values.into());
        }
    }

    fn equal(
        &mut self,
        seg: &SegPlan,
        a: &Node,
        b: &Node,
        rows: M,
        nulls: &[[Ref; 2]],
        positions: Option<&Rc<[usize]>>,
    ) -> Vec<u64> {
        let words = self.store.rows.div_ceil(64);
        let mut wanted = self.store.mask(seg, rows).to_vec();
        if let Some(positions) = positions {
            let mut live = vec![0u64; words];
            positions
                .iter()
                .for_each(|&row| Bits::set(&mut live, row, true));
            wanted
                .iter_mut()
                .zip(&live)
                .for_each(|(word, live)| *word &= live);
        }
        let mut found = vec![0u64; words];
        if wanted.iter().all(|word| *word == 0) {
            return found;
        }
        let mut null = |side: &Ref, into: &mut [u64]| {
            let present = self.store.mask(seg, side.present);
            into.iter_mut()
                .zip(present.iter())
                .for_each(|(word, present)| *word &= present);
            if into.iter().any(|word| *word != 0) {
                self.store.leaf(side.slot).keep_nulls(into);
            }
            into.iter().any(|word| *word != 0)
        };
        let mut candidates = vec![0u64; words];
        for [ours, theirs] in nulls {
            let mut both = wanted.clone();
            if null(theirs, &mut both) && null(ours, &mut both) {
                candidates
                    .iter_mut()
                    .zip(&both)
                    .for_each(|(word, both)| *word |= both);
            }
        }
        if candidates.iter().all(|word| *word == 0) {
            return found;
        }
        let (sa, sb) = (self.store.shape(seg, a), self.store.shape(seg, b));
        let eq = Store::equality(&sa, &sb, self.store.rows);
        for (at, &word) in candidates.iter().enumerate() {
            Bits::each(word, at * 64, |row| {
                if Store::equal(&sa, &sb, &eq, row) {
                    Bits::set(&mut found, row, true);
                }
            });
        }
        found
    }

    async fn segment(
        &mut self,
        seg: &SegPlan,
        positions: Option<Rc<[usize]>>,
        children: &mut Vec<Branch>,
    ) {
        self.store.enter(seg);
        let entered = positions.clone();
        let mut seen = 0usize;
        let mut live = self.alive(positions, &mut seen);
        let mut positions = live.as_ref();
        for op in &seg.ops {
            if self.store.errors.generation() != seen {
                live = self.alive(live, &mut seen);
                positions = live.as_ref();
            }
            if positions.is_some_and(|p| p.is_empty()) {
                if self.trace.is_some() {
                    self.capture(seg, entered.as_ref(), positions);
                }
                return;
            }
            match op {
                Op::Lane(_) | Op::Table(_) | Op::Loop { .. } => {
                    let observed = self.begin_unit(op);
                    if Census::on() && !matches!(op, Op::Loop { .. }) {
                        self.timed(seg, op, positions);
                    } else {
                        self.unit(seg, op, positions);
                    }
                    if let Some((node, start)) = observed {
                        self.finish_unit(node, start, positions);
                    }
                }
                Op::Rows(op) => {
                    Census::begin();
                    let start = self.trace.as_ref().map(|_| std::time::Instant::now());
                    Box::pin(self.rows(seg, op, positions)).await;
                    if let Some(start) = start {
                        self.timed_rows(op.node, start);
                    }
                    if Census::on() {
                        self.counted(op, positions);
                    }
                }
                Op::Fail { node, message } => self.fail(*node, message, positions),
                Op::EachChild(op) => {
                    Census::begin();
                    let start = self.trace.as_ref().map(|_| std::time::Instant::now());
                    Box::pin(self.each_child(seg, op, positions)).await;
                    if let Some(start) = start {
                        self.timed_rows(op.node, start);
                    }
                    if Census::on() {
                        self.measured(positions);
                    }
                }
                Op::Child(op) => {
                    Census::begin();
                    Box::pin(self.child(seg, op, positions)).await;
                    if Census::on() {
                        self.measured(positions);
                    }
                }
                Op::Join { inputs, out, mode } => {
                    let leaves: Vec<Leaf<'a>> =
                        inputs.iter().map(|r| self.store.leaf(r.slot)).collect();
                    let mut values = vec![Variable::Null; self.store.rows];
                    let mut parts = Vec::with_capacity(leaves.len());
                    let at: Box<dyn Iterator<Item = usize>> = match positions {
                        Some(positions) => Box::new(positions.iter().copied()),
                        None => Box::new(0..self.store.rows),
                    };
                    for row in at {
                        parts.clear();
                        parts.extend(leaves.iter().map(|leaf| leaf.get(row)));
                        values[row] = match mode {
                            JoinMode::Ending => ending::merge(&parts),
                            JoinMode::Merge => GraphWalker::merge_values(parts.iter()),
                        };
                    }
                    self.store.slots[*out as usize] = Some(Leaf::Any(values.into()));
                }
                Op::Select { a, b, take, out } => {
                    let (a, b) = (self.store.value(seg, *a), self.store.value(seg, *b));
                    let take = self.store.mask(seg, *take);
                    self.store.slots[*out as usize] = Some(self.pick(a, b, take));
                }
                Op::Settle {
                    a,
                    b,
                    take,
                    rows,
                    out,
                } => {
                    let (a, b) = (self.store.value(seg, *a), self.store.value(seg, *b));
                    let take = self.store.mask(seg, *take);
                    let rows = self.store.mask(seg, *rows);
                    let take = Self::settled(&a, &b, take, &rows);
                    self.store.slots[*out as usize] = Some(self.pick(a, b, take));
                }
                Op::CompactOrder {
                    width,
                    entries,
                    ranks,
                } => {
                    self.compact_order(seg, *width, entries, ranks);
                }
                Op::PrivateInput(slot) => {
                    let input = self.store.leaf(*slot);
                    if !seg.nested.shared_writes
                        && !matches!(
                            input.column().values,
                            zen_expression::lane::Values::Struct { .. }
                                | zen_expression::lane::Values::List { .. }
                        )
                    {
                        continue;
                    }
                    let values = (0..self.store.rows)
                        .map(|row| {
                            let value = input.get(row);
                            if self.parents.is_some() {
                                value
                            } else {
                                value.deep_clone()
                            }
                        })
                        .collect();
                    self.store.slots[*slot as usize] = Some(Leaf::Any(values));
                }
                Op::Materialize { node, out } => {
                    let shape = self.store.shape(seg, node);
                    let count = positions.map_or(self.store.rows, |p| p.len());
                    let values = Store::objects(&shape, count, positions.map(|p| &**p));
                    self.store.slots[*out as usize] =
                        Some(self.store.place(Leaf::Any(values.into()), positions));
                }
                Op::MergeRows {
                    a,
                    b,
                    parts,
                    present,
                    level,
                    out,
                } => {
                    let (sa, sb) = (self.store.shape(seg, a), self.store.shape(seg, b));
                    let [rr, rb, ra] = parts.map(|m| self.store.mask(seg, m));
                    let rows = self.store.rows;
                    let restated = Restated::new(&rr);
                    let mut bits = vec![0u64; rows.div_ceil(64)];
                    // A switch partitions the rows. Merge only the rows
                    // reaching this branch, using their original mask indices.
                    let count = positions.map_or(rows, |p| p.len());
                    let values: Rc<[Variable]> = (0..count)
                        .map(|i| {
                            let row = positions.map_or(i, |p| p[i]);
                            let value = Store::merged(
                                &sa,
                                &sb,
                                &restated,
                                Bits::get(&rr, row),
                                Bits::get(&rb, row),
                                Bits::get(&ra, row),
                                *level,
                                self.read_only,
                                row,
                            );
                            if value.is_some() {
                                Bits::set(&mut bits, row, true);
                            }
                            value.unwrap_or(Variable::Null)
                        })
                        .collect();
                    self.store.slots[*out as usize] =
                        Some(self.store.place(Leaf::Any(values), positions));
                    self.store.produce(*present, bits.into());
                }
                Op::Equal {
                    a,
                    b,
                    rows,
                    nulls,
                    out,
                } => {
                    let bits = self.equal(seg, a, b, *rows, nulls, positions);
                    self.store.produce(*out, bits.into());
                }
                Op::Null { out } => {
                    self.store.slots[*out as usize] = Some(Leaf::nulls(self.store.rows));
                }
                // Only a caller reading fixed slots interprets a marker
                // as an object. Ordered groups need the actual empty value.
                Op::Empty { out, .. } if self.nested => {
                    self.store.slots[*out as usize] = Some(Leaf::nulls(self.store.rows));
                }
                Op::Empty { out, present } => {
                    let wanted = self.store.mask(seg, *present);
                    if Bits::none(&wanted) {
                        self.store.vacant.push(*out);
                    }
                    let values: Vec<Variable> = (0..self.store.rows)
                        .map(|row| match Bits::get(&wanted, row) {
                            true => Variable::empty_object(),
                            false => Variable::Null,
                        })
                        .collect();
                    self.store.slots[*out as usize] = Some(Leaf::Any(values.into()));
                }
                Op::Coalesce { from, value, out } => {
                    let leaf = self.store.value(seg, *from);
                    let array = Self::coalesced(&leaf.column(), value, self.store.rows);
                    self.store.slots[*out as usize] = Some(Leaf::typed(array));
                }
                Op::Extract { from, path, out } => {
                    if path.len() == 1 {
                        if let Some(field) = self.store.member(seg, *from, &path[0]) {
                            self.store.slots[*out as usize] = Some(field);
                            continue;
                        }
                    }
                    let leaf = self.store.value(seg, *from);
                    let path = path
                        .iter()
                        .map(|s| s.as_ref())
                        .collect::<Vec<_>>()
                        .join(".");
                    let values: Vec<Variable> = (0..self.store.rows)
                        .map(|row| Data::lookup(&leaf.get(row), &path).unwrap_or(Variable::Null))
                        .collect();
                    self.store.slots[*out as usize] = Some(Leaf::Any(values.into()));
                }
            }
        }
        if self.store.errors.generation() != seen {
            live = self.alive(live, &mut seen);
            positions = live.as_ref();
        }
        if self.trace.is_some() {
            self.capture(seg, entered.as_ref(), positions);
        }
        match &seg.end {
            SegEnd::Finish(_) if self.nested => {}
            SegEnd::Finish(refs) if matches!(refs.as_slice(), [(path, _)] if path.is_empty()) => {
                let leaves = match self.whole {
                    true => self.rooted(refs[0].1, positions),
                    false => self.flattened(refs[0].1, positions),
                };
                self.store.groups.push(Group {
                    materialized: true,
                    positions: positions.cloned(),
                    leaves,
                });
            }
            SegEnd::Finish(refs) => {
                let vacant = std::mem::take(&mut self.store.vacant);
                let leaves = refs
                    .iter()
                    .filter_map(|(path, r)| {
                        if vacant.contains(&r.slot) || self.store.missing(seg, path, *r) {
                            return None;
                        }
                        let base = self.store.leaf(r.slot);
                        let exact = r.present != M::All && path.contains('.');
                        let presence = (exact || !Store::implied(seg, *r))
                            .then(|| self.store.mask(seg, r.present));
                        Some((path.clone(), base, presence))
                    })
                    .collect();
                self.store.groups.push(Group {
                    materialized: false,
                    positions: positions.cloned(),
                    leaves,
                });
            }
            SegEnd::Switch {
                first,
                conditions,
                ids,
                ..
            } => self.fan_out(seg, positions, *first, conditions, ids, children),
        }
    }

    #[cold]
    #[inline(never)]
    fn timed(&mut self, seg: &SegPlan, op: &Op, positions: Option<&Rc<[usize]>>) {
        let start = std::time::Instant::now();
        self.unit(seg, op, positions);
        let what = match op {
            Op::Table(_) => "lane | table",
            _ => "lane | lane",
        };
        Census::record(
            what.into(),
            positions.map_or(self.store.rows, |p| p.len()),
            start.elapsed().as_nanos(),
        );
    }

    // Dictionaries and record columns can share a template across rows or
    // rebuild it on each read. Once writable, each row needs a stable value.
    fn retain_output(&mut self, slot: SlotId, table: bool) {
        let Some(leaf) = &self.store.slots[slot as usize] else {
            return;
        };
        if leaf.scalar() || (!table && matches!(leaf, Leaf::Any(_))) {
            return;
        }
        // A later write can distinguish formerly equal dictionary entries.
        self.store.hints.retain(|(source, _, _)| *source != slot);
        let values = (0..self.store.rows)
            .map(|row| {
                let value = leaf.get(row);
                if table {
                    value.deep_clone()
                } else {
                    value
                }
            })
            .collect();
        self.store.slots[slot as usize] = Some(Leaf::Any(values));
    }

    #[inline]
    fn unit(&mut self, seg: &SegPlan, op: &Op, positions: Option<&Rc<[usize]>>) {
        match op {
            Op::Lane(lane) => {
                if let Some(list) = &lane.list {
                    if let Some(projected) = self.project_list(seg, list) {
                        Census::movement("bound list", self.store.rows, 0);
                        self.store.slots[lane.outs[0] as usize] = Some(projected);
                        return;
                    }
                }
                self.store.laned += usize::from(matches!(lane.program, Program::Expression));
                self.lane(seg, lane, positions, true);
            }
            Op::Table(table) => {
                self.store.laned += 1;
                self.table(seg, table, positions);
                for &slot in &table.outs {
                    // Returning an object from a table produces an independent
                    // value. A pass-through patch can observe this via null deletes.
                    if seg.nested.shared_writes
                        || (!matches!(table.mode, super::TableMode::Rows)
                            && self.store.slots[slot as usize]
                                .as_ref()
                                .is_some_and(Leaf::objects))
                    {
                        self.retain_output(slot, true);
                    }
                }
            }
            Op::Loop {
                node,
                list,
                out,
                nodes,
            } => {
                self.looped(seg, *node, *list, *out, nodes, positions);
                if seg.nested.shared_writes {
                    self.retain_output(*out, false);
                }
            }
            _ => unreachable!("only kernels are dispatched as units"),
        }
    }
}
