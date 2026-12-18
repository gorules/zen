use crate::compiled::census::Census;
use crate::compiled::graph::data::Data;
use crate::compiled::graph::plan::view::{Node, Ref, SlotId, M};
use crate::compiled::graph::plan::{JoinMode, Layout, Program, SegEnd, SegPlan};
use crate::compiled::graph::CompiledGraph;
use crate::compiled::graph::Host;
use crate::compiled::leaf::{Bits, Leaf};
use petgraph::prelude::NodeIndex;
use std::rc::Rc;
use std::sync::Arc;
use store::{Group, Mark, Restated, Shredded, Store};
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
mod liveness;
mod loops;
mod machine;
mod rows;
mod store;
mod table;
pub(super) mod tape;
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
    fn raise(&mut self, node: NodeIndex, message: &Arc<str>, positions: Option<&Rc<[usize]>>) {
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

    async fn execute(&mut self, root: Arc<SegPlan>) {
        // Row errors live in the register file. No graph instruction can
        // fail the whole machine, including a child returning failed rows.
        let Ok(()) = crate::compiled::vm::execute(self, root, None).await;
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

    fn equality_mask(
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
}
