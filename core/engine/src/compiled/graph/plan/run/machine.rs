//! Instruction implementations for the graph register file. The shared VM
//! owns the program counter, return, branch stack and register retirement.
use super::*;
use crate::compiled::graph::plan;
use crate::compiled::vm::{Code, Edges, Machine};
use smallvec::SmallVec;
use std::convert::Infallible;
use std::time::Instant;

type Done = Result<(), Infallible>;

pub(super) struct Activation {
    seg: Arc<SegPlan>,
    entered: Option<Rc<[usize]>>,
    live: Option<Rc<[usize]>>,
    seen: usize,
    specialized: bool,
    // Inside an arm this is its execution mask. At a first-hit terminator
    // it contains only the rows that still need another predicate.
    selected: Option<Rc<[usize]>>,
    hits: SmallVec<[Option<Rc<[u64]>>; 2]>,
}

impl Activation {
    #[inline]
    fn count(&self, rows: usize) -> usize {
        self.live.as_ref().map_or(rows, |rows| rows.len())
    }
}

impl<'a> Machine for Run<'_, 'a> {
    type Target = Arc<SegPlan>;
    type Rows = Option<Rc<[usize]>>;
    type Mark = Mark;
    type Frame = Activation;
    type Error = Infallible;

    fn activate(
        &mut self,
        seg: Self::Target,
        entered: Self::Rows,
    ) -> Result<Activation, Infallible> {
        self.store.enter(&seg);
        let mut seen = 0;
        let live = self.alive(entered.clone(), &mut seen);
        let specialized = seg.specialized(self);
        let hits = match &seg.end {
            SegEnd::Finish(_) => SmallVec::new(),
            SegEnd::Switch { ids, always, .. } => {
                let mut hits = SmallVec::from_elem(None, ids.len());
                for &index in always {
                    hits[index] = Some(self.store.ones.clone());
                }
                hits
            }
        };
        let frame = Activation {
            seg,
            hits,
            entered,
            live,
            seen,
            specialized,
            selected: None,
        };
        Census::movement("graph function", frame.count(self.store.rows), 0);
        Ok(frame)
    }

    #[inline]
    fn code<'f>(&self, frame: &'f Activation) -> &'f Code {
        frame.seg.code(frame.specialized)
    }

    fn resume(&mut self, mark: Mark) {
        self.store.rewind(mark);
    }

    fn mark(&self, frame: &Activation) -> Mark {
        Mark {
            slots: frame.seg.slots.len(),
            masks: frame.seg.masks.exprs.len(),
        }
    }

    #[inline]
    fn live(&mut self, frame: &mut Activation, _: usize) -> bool {
        if self.store.errors.generation() != frame.seen {
            frame.live = self.alive(frame.live.take(), &mut frame.seen);
        }
        frame.live.as_ref().is_none_or(|rows| !rows.is_empty())
    }

    #[inline]
    fn release(&mut self, _: &mut Activation, slot: u32) {
        if self.trace.is_none() {
            self.store.release(slot);
        }
    }

    fn observe(&mut self, frame: &mut Activation) {
        if self.trace.is_some() {
            self.capture(&frame.seg, frame.entered.as_ref(), frame.live.as_ref());
        }
    }

    fn branch(&mut self, frame: Activation, edges: &mut Edges<Self>) -> Done {
        let seg = &frame.seg;
        let SegEnd::Switch { first, ids, .. } = &seg.end else {
            unreachable!("branch has no switch")
        };
        self.fan_out(seg, frame.live.as_ref(), *first, &frame.hits, ids, edges);
        Ok(())
    }

    fn finish(&mut self, frame: Activation) -> Done {
        // A direct call exposes the result registers to the caller. Other
        // returns describe a potentially sparse group of the output.
        if self.nested {
            return Ok(());
        }
        let seg = &frame.seg;
        let SegEnd::Finish(refs) = &seg.end else {
            unreachable!("return has no output bindings")
        };
        let materialized = matches!(refs.as_slice(), [(path, _)] if path.is_empty());
        let mut leaves = if materialized {
            match self.whole {
                true => self.rooted(refs[0].1, frame.live.as_ref()),
                false => self.flattened(refs[0].1, frame.live.as_ref()),
            }
        } else {
            let vacant = std::mem::take(&mut self.store.vacant);
            refs.iter()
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
                .collect()
        };
        if !materialized && !seg.order.is_empty() {
            self.order_columns(seg, &mut leaves);
        }
        self.store.groups.push(Group {
            materialized,
            positions: frame.live,
            leaves,
        });
        Ok(())
    }

    fn enter(&mut self, frame: &mut Activation, mask: u32) -> Done {
        debug_assert!(frame.selected.is_none());
        let active = self.store.mask(&frame.seg, M::Id(mask));
        frame.selected = Some(match &frame.live {
            None => Bits::rows(&active).collect(),
            Some(live) => live
                .iter()
                .copied()
                .filter(|&row| Bits::get(&active, row))
                .collect(),
        });
        Ok(())
    }

    fn leave(&mut self, frame: &mut Activation, _: u32) -> Done {
        frame.selected = None;
        Ok(())
    }

    fn compute(&mut self, frame: &mut Activation, index: u32) -> Done {
        let seg = &frame.seg;
        let lane = &seg.pool.compute[index as usize];
        let positions = frame.selected.as_ref().or(frame.live.as_ref());
        if positions.is_some_and(|indices| indices.is_empty()) {
            return Ok(());
        }
        let observed = self.begin_unit(lane.node, Some(lane.program));
        let timed = Census::on().then(Instant::now);
        if let Some(list) = lane
            .list
            .as_ref()
            .and_then(|list| self.project_list(seg, list))
        {
            Census::movement("bound list", self.store.rows, 0);
            self.store.slots[lane.outs[0] as usize] = Some(list);
        } else {
            self.store.laned += usize::from(matches!(lane.program, Program::Expression));
            self.lane(seg, lane, positions, true);
        }
        if let Some(start) = timed {
            Census::record(
                "lane | lane".into(),
                frame.count(self.store.rows),
                start.elapsed().as_nanos(),
            );
        }
        if let Some(start) = observed {
            self.finish_unit(lane.node, start, positions);
        }
        Ok(())
    }

    fn fused(&mut self, frame: &mut Activation, index: u32) -> Done {
        let seg = &frame.seg;
        let positions = frame.selected.as_ref().or(frame.live.as_ref());
        if !positions.is_some_and(|p| p.is_empty()) {
            self.dispatch(seg, &seg.pool.fused[index as usize], positions);
        }
        Ok(())
    }

    fn predicate(&mut self, frame: &mut Activation, index: u32) -> Done {
        let seg = &frame.seg;
        let SegEnd::Switch { first, tests, .. } = &seg.end else {
            unreachable!("predicate outside switch")
        };
        let index = index as usize;
        let test = &seg.pool.predicate[index];
        let positions = frame.selected.as_ref().or(frame.live.as_ref());
        if positions.is_some_and(|p| p.is_empty()) {
            return Ok(());
        }
        self.lane(seg, test, positions, false);
        // The linker emits either one proven-pure predicate region or
        // one instruction per condition. Snapshot each stage before the
        // next instruction reuses the lane's failure scratch.
        let mut remaining = None;
        for (stage, &slot) in test.outs.iter().enumerate() {
            let value = self.store.leaf(slot);
            // Uniform answers share the all-rows mask or have no hits.
            // For a scalar call the predicate itself is the entire mask.
            let hit = if self.store.rows == 1 {
                (value.truthy(0) && !self.failures.iter().any(|&(_, failed)| failed == stage))
                    .then(|| self.store.ones.clone())
            } else {
                let mut bits = value.truths(self.store.rows);
                for &(at, failed) in &self.failures {
                    if failed == stage {
                        Bits::set(&mut bits, positions.map_or(at, |p| p[at]), false);
                    }
                }
                if Bits::none(&bits) {
                    None
                } else if bits.as_slice() == self.store.ones.as_ref() {
                    Some(self.store.ones.clone())
                } else {
                    Some(bits.into())
                }
            };
            if *first && index + 1 < seg.pool.predicate.len() {
                if let Some(bits) = &hit {
                    let missed = |&row: &usize| !Bits::get(bits, row);
                    remaining = Some(match positions {
                        None => (0..self.store.rows).filter(missed).collect(),
                        Some(rows) => rows.iter().copied().filter(missed).collect(),
                    });
                }
            }
            frame.hits[tests[index + stage]] = hit;
        }
        if let Some(rows) = remaining {
            frame.selected = Some(rows);
        }
        if test.outs.len() > 1 {
            Census::movement(
                "linked switch tests",
                frame.count(self.store.rows) * test.outs.len(),
                0,
            );
        }
        Ok(())
    }

    fn lookup(&mut self, frame: &mut Activation, index: u32) -> Done {
        let seg = &frame.seg;
        let table = &seg.pool.lookup[index as usize];
        let positions = frame.live.as_ref();
        let observed = self.begin_unit(table.node, None);
        let timed = Census::on().then(Instant::now);
        self.store.laned += 1;
        self.table(seg, table, positions);
        for &slot in &table.outs {
            // A pass-through patch may delete a field of an object returned
            // by a table. Each table result owns that object independently.
            if seg.nested.shared_writes
                || (!matches!(table.mode, plan::TableMode::Rows)
                    && self.store.slots[slot as usize]
                        .as_ref()
                        .is_some_and(Leaf::objects))
            {
                self.retain_output(slot, true);
            }
        }
        if let Some(start) = timed {
            let count = frame.count(self.store.rows);
            Census::movement("program table", count, 0);
            Census::record("lane | table".into(), count, start.elapsed().as_nanos());
        }
        if let Some(start) = observed {
            self.finish_unit(table.node, start, positions);
        }
        Ok(())
    }

    fn map(&mut self, frame: &mut Activation, index: u32) -> Done {
        let seg = &frame.seg;
        let op = &seg.pool.map[index as usize];
        let positions = frame.live.as_ref();
        let observed = self.begin_unit(op.node, None);
        Census::movement("program map", frame.count(self.store.rows), 0);
        self.looped(seg, op.node, op.list, op.out, &op.nodes, positions);
        if seg.nested.shared_writes {
            self.retain_output(op.out, false);
        }
        if let Some(start) = observed {
            self.finish_unit(op.node, start, positions);
        }
        Ok(())
    }

    async fn host(&mut self, frame: &mut Activation, index: u32) -> Done {
        let seg = &frame.seg;
        let op = &seg.pool.host[index as usize];
        let positions = frame.live.as_ref();
        Census::begin();
        let start = self.trace.as_ref().map(|_| Instant::now());
        Box::pin(self.rows(seg, op, positions)).await;
        if let Some(start) = start {
            self.timed_rows(op.node, start);
        }
        if Census::on() {
            self.counted(op, positions);
        }
        Ok(())
    }

    async fn invoke(&mut self, frame: &mut Activation, index: u32) -> Done {
        let seg = &frame.seg;
        let op = &seg.pool.invoke[index as usize];
        let positions = frame.live.as_ref();
        Census::begin();
        let start = self.trace.as_ref().map(|_| Instant::now());
        Box::pin(self.receiver(seg, op, positions)).await;
        if let Some(start) = start {
            self.timed_rows(op.receiver.node, start);
        }
        if Census::on() {
            self.counted(&op.receiver, positions);
        }
        Ok(())
    }

    async fn call(&mut self, frame: &mut Activation, index: u32) -> Done {
        let seg = &frame.seg;
        let op = &seg.pool.call[index as usize];
        let positions = frame.live.as_ref();
        Census::begin();
        Box::pin(self.child(seg, op, positions)).await;
        if Census::on() {
            self.measured(positions);
        }
        Ok(())
    }

    async fn map_call(&mut self, frame: &mut Activation, index: u32) -> Done {
        let seg = &frame.seg;
        let op = &seg.pool.map_call[index as usize];
        let positions = frame.live.as_ref();
        Census::begin();
        let start = self.trace.as_ref().map(|_| Instant::now());
        Box::pin(self.each_child(seg, op, positions)).await;
        if let Some(start) = start {
            self.timed_rows(op.node, start);
        }
        if Census::on() {
            self.measured(positions);
        }
        Ok(())
    }

    fn fail(&mut self, frame: &mut Activation, index: u32) -> Done {
        let op = &frame.seg.pool.fail[index as usize];
        self.raise(op.node, &op.message, frame.live.as_ref());
        Ok(())
    }

    fn join(&mut self, frame: &mut Activation, index: u32) -> Done {
        let join = &frame.seg.pool.join[index as usize];
        let leaves: Vec<_> = join
            .inputs
            .iter()
            .map(|r| {
                (
                    self.store.leaf(r.slot),
                    self.store.mask(&frame.seg, r.present),
                )
            })
            .collect();
        // A single object or list passes through the merge unchanged.
        // Keep its physical encoding when the entire input is a container.
        if let (JoinMode::Merge, [(leaf, present)]) = (join.mode, leaves.as_slice()) {
            use zen_expression::lane::Values;
            let rows = self.store.rows;
            if frame.live.is_none()
                && Bits::full(present, 0, rows)
                && leaf.borrowed().is_some_and(|col| {
                    col.validity
                        .is_none_or(|(bits, offset)| Bits::full(bits, offset, rows))
                        && match col.values {
                            Values::Any(v) => {
                                v.len() >= rows
                                    && v[..rows].iter().all(|v| {
                                        matches!(v, Variable::Object(_) | Variable::Array(_))
                                    })
                            }
                            Values::Struct { .. } | Values::List { .. } => true,
                            _ => false,
                        }
                })
            {
                self.store.slots[join.out as usize] = Some(leaf.clone());
                return Ok(());
            }
        }
        let mut values = vec![Variable::Null; self.store.rows];
        let mut parts = Vec::with_capacity(leaves.len());
        for i in 0..frame.count(self.store.rows) {
            let row = frame.live.as_ref().map_or(i, |p| p[i]);
            parts.clear();
            parts.extend(leaves.iter().map(|(leaf, present)| {
                if Bits::get(present, row) {
                    leaf.get(row)
                } else {
                    Variable::Null
                }
            }));
            values[row] = match join.mode {
                JoinMode::Ending => ending::merge(&parts),
                JoinMode::Merge => crate::compiled::merge::merge_values(parts.iter()),
            };
        }
        self.store.slots[join.out as usize] = Some(Leaf::Any(values.into()));
        Ok(())
    }

    fn select(&mut self, frame: &mut Activation, index: u32) -> Done {
        let seg = &frame.seg;
        let op = &seg.pool.select[index as usize];
        let (a, b) = (self.store.value(seg, op.a), self.store.value(seg, op.b));
        let take = self.store.mask(seg, op.take);
        self.store.slots[op.out as usize] = Some(self.pick(a, b, take));
        Ok(())
    }

    fn settle(&mut self, frame: &mut Activation, index: u32) -> Done {
        let seg = &frame.seg;
        let op = &seg.pool.settle[index as usize];
        let (a, b) = (self.store.value(seg, op.a), self.store.value(seg, op.b));
        let take = self.store.mask(seg, op.take);
        // Row kernels do not prove field equality. Keep the full comparison
        // there and for lists from different sources.
        let take = if op.item_patch && matches!(&b, Leaf::Records(_)) {
            take
        } else {
            let rows = self.store.mask(seg, op.rows);
            Self::settled(&a, &b, take, &rows)
        };
        self.store.slots[op.out as usize] = Some(self.pick(a, b, take));
        Ok(())
    }

    fn order(&mut self, frame: &mut Activation, index: u32) -> Done {
        let seg = &frame.seg;
        let op = &seg.pool.order[index as usize];
        self.compact_order(seg, op.width, &op.entries, &op.ranks);
        Ok(())
    }

    fn detach(&mut self, frame: &mut Activation, index: u32) -> Done {
        let seg = &frame.seg;
        let slot = seg.pool.detach[index as usize];
        let input = self.store.leaf(slot);
        if !seg.nested.shared_writes
            && !matches!(
                input.column().values,
                zen_expression::lane::Values::Struct { .. }
                    | zen_expression::lane::Values::List { .. }
            )
        {
            return Ok(());
        }
        // A nested function inherits its caller's private input. Detaching
        // again would lose mutations visible through aliases in that caller.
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
        Census::movement("detached inputs", self.store.rows, 0);
        self.store.slots[slot as usize] = Some(Leaf::Any(values));
        Ok(())
    }

    fn pack(&mut self, frame: &mut Activation, index: u32) -> Done {
        let seg = &frame.seg;
        let op = &seg.pool.pack[index as usize];
        let shape = self.store.shape(seg, &op.node);
        let count = frame.count(self.store.rows);
        let values = Store::objects(&shape, count, frame.live.as_deref());
        Census::movement(
            "packed receivers",
            count,
            std::mem::size_of_val(values.as_slice()),
        );
        self.store.slots[op.out as usize] = Some(
            self.store
                .place(Leaf::Any(values.into()), frame.live.as_ref()),
        );
        Ok(())
    }

    fn merge(&mut self, frame: &mut Activation, index: u32) -> Done {
        let seg = &frame.seg;
        let op = &seg.pool.merge[index as usize];
        let (a, b) = (self.store.shape(seg, &op.a), self.store.shape(seg, &op.b));
        let [rr, rb, ra] = op.parts.map(|m| self.store.mask(seg, m));
        let rows = self.store.rows;
        let restated = Restated::new(&rr);
        let mut bits = vec![0u64; rows.div_ceil(64)];
        // A switch partitions the rows. Merge only rows reaching this branch,
        // using their original mask indices even if the output is compact.
        let values: Rc<[Variable]> = (0..frame.count(rows))
            .map(|i| {
                let row = frame.live.as_ref().map_or(i, |p| p[i]);
                let value = Store::merged(
                    &a,
                    &b,
                    &restated,
                    Bits::get(&rr, row),
                    Bits::get(&rb, row),
                    Bits::get(&ra, row),
                    op.level,
                    self.read_only,
                    row,
                );
                if value.is_some() {
                    Bits::set(&mut bits, row, true);
                }
                value.unwrap_or(Variable::Null)
            })
            .collect();
        self.store.slots[op.out as usize] =
            Some(self.store.place(Leaf::Any(values), frame.live.as_ref()));
        self.store.produce(op.present, bits.into());
        Ok(())
    }

    fn equal(&mut self, frame: &mut Activation, index: u32) -> Done {
        let seg = &frame.seg;
        let op = &seg.pool.equal[index as usize];
        let bits = self.equality_mask(seg, &op.a, &op.b, op.rows, &op.nulls, frame.live.as_ref());
        self.store.produce(op.out, bits.into());
        Ok(())
    }

    fn null(&mut self, frame: &mut Activation, index: u32) -> Done {
        let out = frame.seg.pool.null[index as usize].out;
        self.store.slots[out as usize] = Some(Leaf::nulls(self.store.rows));
        Ok(())
    }

    fn empty(&mut self, frame: &mut Activation, index: u32) -> Done {
        let seg = &frame.seg;
        let op = &seg.pool.empty[index as usize];
        // A caller reading fixed registers can interpret a marker as an
        // object. Ordered return groups need the actual empty value.
        let leaf = if self.nested {
            Leaf::nulls(self.store.rows)
        } else {
            let wanted = self.store.mask(seg, op.present);
            if Bits::none(&wanted) {
                self.store.vacant.push(op.out);
            }
            Leaf::Any(
                (0..self.store.rows)
                    .map(|row| match Bits::get(&wanted, row) {
                        true => Variable::empty_object(),
                        false => Variable::Null,
                    })
                    .collect(),
            )
        };
        self.store.slots[op.out as usize] = Some(leaf);
        Ok(())
    }

    fn coalesce(&mut self, frame: &mut Activation, index: u32) -> Done {
        let seg = &frame.seg;
        let op = &seg.pool.coalesce[index as usize];
        let leaf = self.store.value(seg, op.from);
        let array = Self::coalesced(&leaf.column(), &op.value, self.store.rows);
        self.store.slots[op.out as usize] = Some(Leaf::typed(array));
        Ok(())
    }

    fn extract(&mut self, frame: &mut Activation, index: u32) -> Done {
        let seg = &frame.seg;
        let op = &seg.pool.extract[index as usize];
        if let [key] = op.path.as_slice() {
            if let Some(field) = self.store.member(seg, op.from, key) {
                self.store.slots[op.out as usize] = Some(field);
                return Ok(());
            }
        }
        let leaf = self.store.value(seg, op.from);
        let path = op
            .path
            .iter()
            .map(|s| s.as_ref())
            .collect::<Vec<_>>()
            .join(".");
        let values = (0..self.store.rows)
            .map(|row| Data::lookup(&leaf.get(row), &path).unwrap_or(Variable::Null))
            .collect();
        self.store.slots[op.out as usize] = Some(Leaf::Any(values));
        Ok(())
    }
}
