//! A typed list span is a value until two observers need the same
//! receiver. Follow the final register definitions, not syntactic reads:
//! one load can feed many aliases and one register can hold many lists.
use super::{Kind, Layout, MaskId, Op, Program, Reg, Step};
use smallvec::SmallVec;
use std::collections::BTreeMap;

pub(super) type Captures = SmallVec<[u8; 16]>;

// Counts saturate at two. Only actual observers enter masked scopes.
// At a branch, opposite arms combine by maximum; sequential users add.
pub(super) struct Observers {
    direct: Captures,
    other: SmallVec<[MaskId; 16]>,
    masked: BTreeMap<(MaskId, Reg), u8>,
    captures: SmallVec<[(usize, Reg); 2]>,
}

impl Observers {
    pub(super) fn new(program: &Program) -> Self {
        let mut direct = SmallVec::new();
        direct.resize(program.regs as usize, 0);
        let mut other = SmallVec::new();
        other.resize(program.masks as usize + 1, 0);
        Self {
            direct,
            other,
            masked: BTreeMap::new(),
            captures: SmallVec::new(),
        }
    }

    pub(super) fn split(&mut self, a: MaskId, b: MaskId) {
        self.other[a as usize] = b;
        self.other[b as usize] = a;
    }

    pub(super) fn capture(&mut self, at: usize, reg: Reg) {
        self.captures.push((at, reg));
    }

    fn add(&mut self, mask: MaskId, reg: Reg, count: u8) {
        if count == 0 {
            return;
        }
        let n = if mask == 0 {
            &mut self.direct[reg as usize]
        } else {
            self.masked.entry((mask, reg)).or_default()
        };
        *n = (*n + count).min(2);
    }

    fn take(&mut self, mask: MaskId, reg: Reg) -> u8 {
        if mask == 0 {
            return std::mem::take(&mut self.direct[reg as usize]);
        }
        self.masked.remove(&(mask, reg)).unwrap_or_default()
    }

    fn join(&mut self, mask: MaskId, arm: MaskId) {
        let other = self.other[arm as usize];
        // Group by mask so neither nested nor wide projections have
        // to scan unrelated live registers to find the opposite use.
        for side in [arm, other] {
            if side == 0 || side == mask {
                continue;
            }
            let keys = (side, 0)..=(side, Reg::MAX);
            while let Some((&(_, reg), _)) = self.masked.range(keys.clone()).next() {
                let mut n = self.take(side, reg);
                if side == arm && other != 0 {
                    n = n.max(self.take(other, reg));
                }
                self.add(mask, reg, n);
            }
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn export(&mut self, layout: &Layout) {
        match layout {
            Layout::Value(reg) => self.add(0, *reg, 1),
            Layout::List(items) => items.iter().for_each(|item| self.export(item)),
            Layout::Struct(fields) => fields.iter().for_each(|(_, field)| self.export(field)),
        }
    }

    pub(super) fn link(mut self, program: &mut Program) -> Captures {
        match &program.layout {
            Some(layout) => self.export(layout),
            None => {
                for &reg in program.output_registers() {
                    self.add(0, reg, 1);
                }
            }
        }
        let mut handles = Vec::new();
        for (at, step) in program.steps.iter().enumerate().rev() {
            let mask = match &step.op {
                Op::Closure(c) => c.tally.as_ref().map_or(step.mask, |t| t.rest),
                _ => step.mask,
            };
            // Read a definition's demand before propagating to its
            // operands: a Merge or Coalesce may recycle its input slot.
            let mut count = 0;
            if let Some(dst) = step.op.dst() {
                count = self.take(mask, dst);
                if program.kinds[dst as usize] != Kind::List {
                    count = count.min(1); // A boxed destination already owns a handle.
                } else if count > 1 && !matches!(step.op, Op::Move { .. } | Op::Merge { .. }) {
                    handles.push((at + 1, mask, dst));
                }
            }
            match &step.op {
                Op::Move { src, .. } => self.add(mask, *src, count),
                // A null fallback can create its own empty span.
                Op::Coalesce { a, .. } => self.add(mask, *a, count.min(1)),
                Op::Merge {
                    a, b, mask: left, ..
                } => {
                    let right = self.other[*left as usize];
                    self.add(*left, *a, count);
                    self.add(right, *b, count);
                }
                Op::Branch { on_true, .. } => self.join(mask, *on_true),
                Op::NullBranch { null, .. } => self.join(mask, *null),
                Op::Fold(fold) => self.join(mask, fold.rest),
                Op::Quotient { rest, .. } => self.join(mask, *rest),
                Op::Switch(s) if matches!(s.subject, super::Subject::Site(_)) => {
                    self.join(mask, s.rest)
                }
                Op::Object { pairs, .. } => {
                    for (_, reg) in pairs.iter() {
                        self.add(mask, *reg, 1);
                    }
                }
                Op::Array { items, .. } => {
                    for &reg in items.iter() {
                        self.add(mask, reg, 1);
                    }
                }
                Op::AssignStep { value, .. }
                | Op::DollarInsert {
                    value, copy: false, ..
                } => {
                    self.add(mask, *value, 1);
                }
                Op::Snapshot { value }
                | Op::DollarInsert {
                    value, copy: true, ..
                } => {
                    self.take(mask, *value); // Independent snapshot from here on.
                }
                Op::Closure(c) => {
                    if c.tally.is_some() {
                        self.join(step.mask, mask);
                    }
                    // One captured read can expose the same parent list
                    // for every child. Scalar-only imports are absent.
                    while self.captures.last().is_some_and(|&(i, _)| i == at) {
                        let (_, parent) = self.captures.pop().unwrap();
                        self.add(step.mask, parent, 2);
                    }
                }
                _ => {}
            }
        }
        if let Some(reg) = program.element {
            if program.kinds[reg as usize] == Kind::List && self.direct[reg as usize] > 1 {
                handles.push((0, 0, reg));
            }
        }
        if !handles.is_empty() {
            program.install_handles(handles);
        }
        // After retiring all writes, only entry values can still have
        // observers. The caller looks up just its imported registers.
        self.direct
    }
}

impl Program {
    // Replace prior proofs on re-sealing. Preserve the relative jump to
    // each guarded record's final call, including nested fallbacks.
    pub(super) fn install_handles(&mut self, mut handles: Vec<(usize, MaskId, Reg)>) {
        let original = std::mem::take(&mut self.steps);
        self.steps.reserve(original.len() + handles.len());
        let mut guards = SmallVec::<[(usize, usize); 2]>::new();
        for (at, step) in original.into_iter().map(Some).chain([None]).enumerate() {
            while handles.last().is_some_and(|&(pos, ..)| pos == at) {
                let (_, mask, value) = handles.pop().unwrap();
                self.steps.push(Step {
                    mask,
                    op: Op::ListHandle { value },
                });
            }
            let Some(step) = step else { break };
            if matches!(step.op, Op::ListHandle { .. }) {
                continue;
            }
            while guards.last().is_some_and(|&(end, _)| end == at) {
                let (_, start) = guards.pop().unwrap();
                let distance = self.steps.len() - start;
                let Op::GuardedRecord { skip, .. } = &mut self.steps[start].op else {
                    unreachable!()
                };
                *skip = distance;
            }
            if let Op::GuardedRecord { skip, .. } = &step.op {
                guards.push((at + *skip, self.steps.len()));
            }
            self.steps.push(step);
        }
    }
}
