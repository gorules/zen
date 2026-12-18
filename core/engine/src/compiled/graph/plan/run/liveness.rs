//! Backwards pass over SSA slots and mask expressions. A validity test is
//! a real use even when the data column itself never reaches the output.
use super::{Node, Ref, SegEnd, SegPlan, SlotId, M};
use crate::compiled::graph::plan::{view::Expr, Scoped};
use crate::compiled::vm::Inst;
use std::sync::Arc;

pub(super) struct Uses<'s> {
    seg: &'s SegPlan,
    slots: Vec<usize>,
    masks: Vec<usize>,
    at: usize,
    count: usize,
    defined: Vec<bool>,
}

impl<'s> Uses<'s> {
    pub fn analyse(seg: &'s SegPlan, ops: &[Inst]) -> Self {
        // Zero means dead. Internal PCs are one based. A return is a use
        // beyond the last instruction, including returns to a parent frame.
        let mut uses = Self {
            seg,
            slots: vec![0; seg.slots.len()],
            masks: vec![0; seg.masks.exprs.len()],
            at: ops.len() + 1,
            count: ops.len(),
            defined: vec![false; seg.slots.len()],
        };
        match &seg.end {
            SegEnd::Finish(outputs) => uses.named(outputs),
            // A lazily linked successor may refer to any inherited view.
            SegEnd::Switch { .. } => {
                uses.slots.fill(uses.at);
                uses.masks.fill(uses.at);
            }
        }
        for (i, op) in ops.iter().enumerate().rev() {
            uses.at = i + 1;
            uses.visit(*op);
        }
        uses
    }

    pub fn release(&self) -> Vec<(SlotId, usize)> {
        let mut last = Vec::new();
        for (id, &pc) in self.slots.iter().enumerate() {
            if self.defined[id] && pc > 0 && pc <= self.count {
                last.push((id as u32, pc - 1));
            }
        }
        last.sort_unstable_by_key(|&(_, pc)| pc);
        last
    }

    pub fn escapes(&self, slot: SlotId, end: usize) -> bool {
        self.slots[slot as usize] > end
    }
    pub fn observed(&self, mask: M, end: usize) -> bool {
        matches!(mask,M::Id(id) if self.masks[id as usize]>end)
    }

    fn read(&mut self, slot: SlotId) {
        let last = &mut self.slots[slot as usize];
        *last = (*last).max(self.at);
    }

    fn define(&mut self, slot: SlotId) {
        self.defined[slot as usize] = true;
        self.read(slot);
    }

    fn mask(&mut self, mask: M) {
        let M::Id(root) = mask else { return };
        let mut pending: smallvec::SmallVec<[u32; 8]> = smallvec::smallvec![root];
        while let Some(id) = pending.pop() {
            let last = &mut self.masks[id as usize];
            if *last >= self.at {
                continue;
            }
            *last = self.at;
            let mut push = |m| {
                if let M::Id(id) = m {
                    pending.push(id)
                }
            };
            match self.seg.masks.exprs[id as usize] {
                Expr::Validity(slot) | Expr::Valued(slot) => self.read(slot),
                Expr::And(a, b) | Expr::Or(a, b) => {
                    push(a);
                    push(b);
                }
                Expr::Not(a) => push(a),
                Expr::Produced(_) => {}
            }
        }
    }

    fn value(&mut self, r: Ref) {
        self.read(r.slot);
        self.mask(r.present);
    }
    fn named(&mut self, fields: &[(Arc<str>, Ref)]) {
        for &(_, r) in fields {
            self.value(r);
        }
    }
    fn scope(&mut self, scope: &Option<Box<Scoped>>) {
        if let Some(s) = scope {
            self.value(s.input);
            if let Some(nodes) = &s.nodes {
                self.named(nodes);
            }
        }
    }
    fn object(&mut self, node: &Node) {
        let mut pending: smallvec::SmallVec<[&Node; 8]> = smallvec::smallvec![node];
        while let Some(n) = pending.pop() {
            if let Some(r) = n.leaf {
                self.value(r);
            }
            if let Some(m) = n.obj {
                self.mask(m);
            }
            if let Some(order) = &n.order {
                for &(_, m) in order.iter() {
                    self.mask(m);
                }
            }
            pending.extend(n.fields.iter().map(|(_, n)| n));
        }
    }

    fn visit(&mut self, op: Inst) {
        let pool = &self.seg.pool;
        match op {
            Inst::Compute(at) | Inst::Predicate(at) => {
                let lane = match op {
                    Inst::Predicate(_) => &pool.predicate[at as usize],
                    _ => &pool.compute[at as usize],
                };
                self.named(&lane.reads);
                self.scope(&lane.scope);
                if let Some(list) = &lane.list {
                    self.value(list.input);
                }
                for &out in &lane.outs {
                    self.define(out);
                }
            }
            Inst::Lookup(at) => {
                let table = &pool.lookup[at as usize];
                for r in table.reads.iter().filter_map(|(_, r)| *r) {
                    self.value(r);
                }
                self.scope(&table.scope);
                for &out in &table.outs {
                    self.define(out);
                }
            }
            Inst::Call(at) => {
                let call = &pool.call[at as usize];
                self.object(&call.view);
                if let Some(caller) = &call.caller {
                    self.object(caller);
                }
                if let Some(nodes) = &call.nodes {
                    self.named(nodes);
                }
                for &r in &call.columns {
                    self.value(r);
                }
                for &m in &call.order {
                    self.mask(m);
                }
                if let Some(previous) = call.previous {
                    for key in &pool.call[previous].keys {
                        self.read(key.out);
                        self.mask(key.present);
                    }
                }
                for key in &call.keys {
                    self.define(key.out);
                }
            }
            Inst::MapCall(at) => {
                let call = &pool.map_call[at as usize];
                self.value(call.list);
                if let Some(nodes) = &call.nodes {
                    self.named(nodes);
                }
                self.define(call.out);
            }
            Inst::Map(at) => {
                let map = &pool.map[at as usize];
                self.value(map.list);
                if let Some(nodes) = &map.nodes {
                    self.named(nodes);
                }
                self.define(map.out);
            }
            Inst::Host(at) | Inst::Invoke(at) => {
                let host = match op {
                    Inst::Invoke(_) => &pool.invoke[at as usize].receiver,
                    _ => &pool.host[at as usize],
                };
                self.object(&host.view);
                if let Some(nodes) = &host.nodes {
                    self.named(nodes);
                }
                self.define(host.out);
            }
            Inst::Select(at) => {
                let select = &pool.select[at as usize];
                self.value(select.a);
                self.value(select.b);
                self.mask(select.take);
                self.define(select.out);
            }
            Inst::Settle(at) => {
                let settle = &pool.settle[at as usize];
                self.value(settle.a);
                self.value(settle.b);
                self.mask(settle.take);
                self.mask(settle.rows);
                self.define(settle.out);
            }
            Inst::Order(at) => {
                for &(_, m) in &pool.order[at as usize].entries {
                    self.mask(m);
                }
            }
            Inst::Detach(at) => self.read(pool.detach[at as usize]),
            Inst::Pack(at) => {
                let pack = &pool.pack[at as usize];
                self.object(&pack.node);
                self.define(pack.out);
            }
            Inst::Extract(at) => {
                let extract = &pool.extract[at as usize];
                self.value(extract.from);
                self.define(extract.out);
            }
            Inst::Coalesce(at) => {
                let coalesce = &pool.coalesce[at as usize];
                self.value(coalesce.from);
                self.define(coalesce.out);
            }
            Inst::Null(at) => self.define(pool.null[at as usize].out),
            Inst::Empty(at) => {
                let empty = &pool.empty[at as usize];
                self.mask(empty.present);
                self.define(empty.out);
            }
            Inst::Merge(at) => {
                let merge = &pool.merge[at as usize];
                self.object(&merge.a);
                self.object(&merge.b);
                for m in merge.parts {
                    self.mask(m);
                }
                self.define(merge.out);
            }
            Inst::Equal(at) => {
                let equal = &pool.equal[at as usize];
                self.object(&equal.a);
                self.object(&equal.b);
                self.mask(equal.rows);
                for &r in equal.nulls.iter().flatten() {
                    self.value(r);
                }
            }
            Inst::Join(at) => {
                let join = &pool.join[at as usize];
                for &r in &join.inputs {
                    self.value(r);
                }
                self.define(join.out);
            }
            Inst::Enter(id) => self.mask(M::Id(id)),
            Inst::Leave(_) | Inst::Fail(_) => {}
            _ => unreachable!("unexpected instruction before graph linking: {op:?}"),
        }
    }
}
