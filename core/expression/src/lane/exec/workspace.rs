use super::Frame;
use crate::lane::mask::{LaneSet, Mask, Word};
use std::cell::Cell;
use std::mem::size_of;
use std::thread::LocalKey;

// One empty stack per width. The budget includes the actual outer Vec
// capacity. Bound the slot count too, since a submission visits every slot.
const LIMIT: usize = 256 * 1024;
const DEPTH: usize = 4;
type Slot<M> = LocalKey<Cell<Option<(Vec<Frame<M>>, usize)>>>;

thread_local! {
    static WORDS: Cell<Option<(Vec<Frame<Word>>, usize)>> = const { Cell::new(None) };
    static WIDE: Cell<Option<(Vec<Frame<Mask>>, usize)>> = const { Cell::new(None) };
}

pub(in crate::lane) fn words() -> Vec<Frame<Word>> {
    WORDS
        .try_with(Cell::take)
        .ok()
        .flatten()
        .unwrap_or_default()
        .0
}

pub(in crate::lane) fn wide() -> Vec<Frame<Mask>> {
    WIDE.try_with(Cell::take)
        .ok()
        .flatten()
        .unwrap_or_default()
        .0
}

#[derive(Default)]
struct Budget {
    kept: usize,
    discarded: usize,
}

impl Budget {
    fn admit<T>(&mut self, buf: &Vec<T>) -> bool {
        let bytes = buf.capacity() * size_of::<T>();
        if bytes > LIMIT - self.kept {
            self.discarded += bytes;
            return false;
        }
        self.kept += bytes;
        true
    }

    fn empty<T>(&mut self, buf: &mut Vec<T>) -> Vec<T> {
        if !self.admit(buf) {
            return Vec::new();
        }
        buf.clear();
        std::mem::take(buf)
    }
}

fn store<M: LaneSet + 'static>(slot: &'static Slot<M>, mut frames: Vec<Frame<M>>) -> Budget {
    let mut budget = Budget::default();
    if frames.is_empty() || !budget.admit(&frames) {
        return budget;
    }
    frames.truncate(DEPTH);
    for f in &mut frames {
        // Whitelist only empty backing allocations. Everything else,
        // including new fields, has fresh-frame semantics. Payload drops
        // may re-enter the engine and must all happen outside TLS access.
        *f = Frame {
            kinds: budget.empty(&mut f.kinds),
            pinned: budget.empty(&mut f.pinned),
            fixed: budget.empty(&mut f.fixed),
            filled: budget.empty(&mut f.filled),
            regs: budget.empty(&mut f.regs),
            mant: budget.empty(&mut f.mant),
            spans: budget.empty(&mut f.spans),
            lists: budget.empty(&mut f.lists),
            scales: budget.empty(&mut f.scales),
            wide: budget.empty(&mut f.wide),
            nums: budget.empty(&mut f.nums),
            dates: budget.empty(&mut f.dates),
            bits: budget.empty(&mut f.bits),
            boxed: budget.empty(&mut f.boxed),
            masks: budget.empty(&mut f.masks),
            errors: budget.empty(&mut f.errors),
            rows: budget.empty(&mut f.rows),
            requests: budget.empty(&mut f.requests),
            hints: budget.empty(&mut f.hints),
            consts: budget.empty(&mut f.consts),
            shapes: budget.empty(&mut f.shapes),
            stages: budget.empty(&mut f.stages),
            ..Frame::default()
        };
    }
    match slot.try_with(|cell| cell.replace(Some((frames, budget.kept)))) {
        Ok(Some((_, bytes))) => budget.discarded += bytes,
        Ok(None) => {}
        Err(_) => budget.discarded += std::mem::take(&mut budget.kept),
    }
    budget
}

pub(in crate::lane) fn recycle(words: Vec<Frame<Word>>, wide: Vec<Frame<Mask>>) -> (usize, usize) {
    let a = store(&WORDS, words);
    let b = store(&WIDE, wide);
    (a.kept + b.kept, a.discarded + b.discarded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lane::output::Item;
    use crate::lane::{Fault, LaneProgram, LaneRunner};
    use crate::scope::Scope;
    use crate::variable::{DynamicVariable, Variable};
    use std::rc::Rc;

    struct Reenter;

    impl std::fmt::Display for Reenter {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("reenter")
        }
    }

    impl DynamicVariable for Reenter {
        fn type_name(&self) -> &'static str {
            "reenter"
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn to_value(&self) -> serde_json::Value {
            serde_json::Value::Null
        }
    }

    impl Drop for Reenter {
        fn drop(&mut self) {
            // During teardown the outer stack must still be private.
            assert!(words().is_empty());
            let mut nested = LaneRunner::new().with_workspace();
            nested.frames(LaneProgram::standard("x").unwrap().program());
            assert!(nested.recycle_workspace().0 > 0);
        }
    }

    #[test]
    fn recycling_only_keeps_empty_backing_even_across_destructor_reentry() {
        drop(words());
        let program = LaneProgram::standard("x + 1").unwrap();
        let mut runner = LaneRunner::new()
            .with_graph_inputs(true, true)
            .with_workspace();
        runner.frames(program.program());
        let owner = Rc::downgrade(runner.packed_owner());
        let value = Variable::empty_object();
        let weak = Rc::downgrade(&value.as_object().unwrap());
        runner.scopes.push(Scope::new(value.clone()));
        let f = &mut runner.frames[0];
        f.prepare(program.program(), 1);
        f.regs[0] = Variable::Dynamic(Rc::new(Reenter));
        f.consts.push(value.clone());
        f.items.push(Item::Value(value.clone()));
        f.scratch.pending.push((0, Ok(value)));
        f.errors[0] = Some(Fault::Unsupported("discard"));
        f.filled[0] = Word::all(1);
        let ptr = f.regs.as_ptr();
        let (kept, evicted) = runner.recycle_workspace();
        assert!(kept > 0 && kept <= LIMIT && evicted > 0);
        assert!(owner.upgrade().is_none() && weak.upgrade().is_none());

        let mut next = LaneRunner::new().with_workspace();
        next.frames(program.program());
        assert!(next.active_packed_owner().is_none() && next.scopes.is_empty());
        assert!(!next.graph.owned && !next.graph.traced);
        let f = &next.frames[0];
        assert_eq!(f.regs.as_ptr(), ptr);
        assert_eq!((f.program, f.owner, f.width, f.capacity), (0, 0, 0, 0));
        assert!(f.regs.is_empty() && f.consts.is_empty() && f.items.len() == 0);
        assert!(f.scratch.pending.is_empty() && f.errors.is_empty());
        assert!(f.filled.is_empty() && f.masks.is_empty() && f.alive.is_empty());
        drop(next);
        assert!(words().is_empty(), "abandoned checkout must not return");
    }

    #[test]
    fn wide_recycling_bounds_slots_and_discards_oversized_backing() {
        drop(wide());
        let mut runner = LaneRunner::new().with_workspace();
        runner.wide.resize_with(DEPTH + 2, Frame::default);
        runner.wide[0].scales = Vec::with_capacity(LIMIT + 1);
        runner.wide[0].masks.push(Mask::all(65));
        let ptr = runner.wide[0].masks.as_ptr();
        let (kept, discarded) = runner.recycle_workspace();
        assert!(kept <= LIMIT && discarded > LIMIT);
        let program = LaneProgram::standard("x").unwrap();
        let mut plain = LaneRunner::new();
        plain.wide(program.program());
        assert_eq!(plain.wide[0].masks.capacity(), 0);
        let mut next = LaneRunner::new().with_workspace();
        next.wide(program.program());
        assert_eq!(next.wide.len(), DEPTH);
        assert_eq!(next.wide[0].masks.as_ptr(), ptr);
        assert!(next.wide[0].masks.is_empty());
        assert_eq!(next.wide[0].scales.capacity(), 0);
    }
}
