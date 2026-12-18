//! Physical registers are reused only within a kind. Pinned outputs and
//! shared reads live until program exit. Fixed imports also survive masking.
use super::{Kind, Program, Reg};
use smallvec::SmallVec;

#[derive(Default)]
pub(super) struct Registers {
    kinds: Vec<Kind>,
    free: [SmallVec<[Reg; 4]>; 6],
    pinned: Vec<Reg>,
    fixed: Vec<Reg>,
    borrowed: Vec<Reg>,
    nulls: Vec<Reg>,
}

impl Registers {
    pub(super) fn retain(&mut self, r: Reg) {
        self.pinned.push(r);
    }

    // The allocator may recycle this register after its last instruction.
    // Earlier instructions still need non-consuming reads in Frame::take.
    pub(super) fn retire(&mut self, r: Reg) {
        let at = self.pinned.iter().position(|&p| p == r).unwrap();
        self.pinned.swap_remove(at);
        self.borrowed.push(r);
        self.nulls.retain(|&n| n != r);
        self.release(r);
    }

    pub(super) fn retained(&self, r: Reg) -> bool {
        self.pinned.contains(&r)
    }

    pub(super) fn mark_null(&mut self, r: Reg) {
        self.nulls.push(r);
    }

    pub(super) fn value_kind(&self, r: Reg) -> Option<Kind> {
        (!self.nulls.contains(&r)).then(|| self.kind(r))
    }

    pub(super) fn alloc(&mut self, kind: Kind) -> Reg {
        match self.free[kind as usize].pop() {
            Some(r) => r,
            None => self.fresh(kind),
        }
    }

    pub(super) fn fresh(&mut self, kind: Kind) -> Reg {
        self.kinds.push(kind);
        self.kinds.len() as Reg - 1
    }

    pub(super) fn kind(&self, r: Reg) -> Kind {
        self.kinds[r as usize]
    }

    pub(super) fn pin(&mut self, kind: Kind) -> Reg {
        let r = self.fresh(kind);
        self.pinned.push(r);
        self.fixed.push(r);
        r
    }

    pub(super) fn finish(self, program: &mut Program) {
        program.regs = self.kinds.len() as u32;
        program.kinds = self.kinds;
        program.pinned = vec![false; program.regs as usize];
        for r in self.pinned.iter().chain(&self.borrowed) {
            program.pinned[*r as usize] = true;
        }
        program.fixed = vec![false; program.regs as usize];
        for r in &self.fixed {
            program.fixed[*r as usize] = true;
        }
    }

    pub(super) fn release(&mut self, r: Reg) {
        let free = &mut self.free[self.kinds[r as usize] as usize];
        if !self.pinned.contains(&r) && !free.contains(&r) {
            free.push(r);
        }
    }
}
