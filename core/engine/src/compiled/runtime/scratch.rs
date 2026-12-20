//! Linked scratch requirements, invocation-local buffers and the Lane cache.
use super::{expression::Signature, plan::Memo, registers, Census, Expression, Instruction};
use crate::compiled::core::special::Specialized;
use std::cell::RefCell;
use std::rc::Rc;
use zen_expression::lane::{Columns, Hints, Kind, LaneProgram, Output};
use zen_expression::Scope;

// Slots and saved results can be live across calls. Only one register
// interval, branch or operand file issues at a time. Reserve its maximum
// width lazily so rejected layouts need no unused file.
#[derive(Clone, Copy)]
pub(super) struct Plan {
    pub slots: usize,
    pub cached: usize,
    pub registers: usize,
}

impl Plan {
    pub fn link(slots: usize, code: &[Instruction]) -> Self {
        let mut plan = Self {
            slots,
            cached: 0,
            registers: 0,
        };
        for op in code {
            if op.step.memo == Memo::Save {
                plan.cached = plan.cached.max(op.step.action.dst.0 + 1);
            }
            plan.registers = plan.registers.max(registers::width(op));
        }
        plan
    }
}

// Capacity is measured when it actually grows, including a larger later
// wave. The caller releases every reference before recycling a buffer.
pub(super) fn reserve<T>(
    values: &mut Vec<T>,
    width: usize,
    allocated: &'static str,
    reused: &'static str,
) {
    debug_assert!(values.is_empty());
    if width > values.capacity() {
        values.reserve_exact(width);
        Census::movement(allocated, width, values.capacity() * size_of::<T>());
        #[cfg(test)]
        super::inspect::column(super::inspect::ColumnEvent::Domain(allocated, width));
    } else if width != 0 {
        Census::domain(reused, width, 0);
    }
}

// A parent can lend a dense error vector directly. Separate selections,
// nested visits and observed calls check out their own row coordinates.
// The outermost result leaves the VM with its final vectors.
pub(super) struct Rows<T> {
    free: smallvec::SmallVec<[Vec<T>; 1]>,
    allocated: &'static str,
    reused: &'static str,
}

impl<T: Default> Rows<T> {
    pub fn new(allocated: &'static str, reused: &'static str) -> Self {
        Self {
            free: Default::default(),
            allocated,
            reused,
        }
    }

    pub fn take(&mut self, count: usize) -> Vec<T> {
        let mut values = self.free.pop().unwrap_or_default();
        // Clean failure slots remain initialized across waves. Reusing
        // the same size requires neither clearing nor rewriting the rows.
        if values.is_empty() || count > values.capacity() {
            values.clear();
            reserve(&mut values, count, self.allocated, self.reused);
        } else if count != 0 {
            Census::domain(self.reused, count, 0);
        }
        values.resize_with(count, T::default);
        values
    }

    pub fn recycle(&mut self, mut values: Vec<T>) {
        values.clear();
        if values.capacity() != 0 {
            self.free.push(values);
        }
    }
}

impl Rows<Option<super::Failure>> {
    pub(super) fn keep_clean(&mut self, values: Vec<Option<super::Failure>>) {
        if values.capacity() != 0 {
            self.free.push(values);
        }
    }
}

pub(super) struct Bound;

// Lane applies its subset to scopes, columns and draw streams together.
// Blank scopes share the caller's coordinates. Owned scopes are packed
// in source order of first use, including one slot per repeated receiver.
pub(super) enum Scopes<'s> {
    Blank {
        values: Rc<[Scope]>,
        rows: usize,
        selected: Option<&'s [usize]>,
        source: Option<&'s [usize]>,
    },
    Owned {
        values: Vec<Scope>,
        source: Option<&'s [usize]>,
        repeats: Option<&'s [usize]>,
    },
}

impl Scopes<'_> {
    pub fn slice(&self) -> &[Scope] {
        match self {
            Self::Blank { values, rows, .. } => &values[..*rows],
            Self::Owned { values, .. } => values,
        }
    }

    pub fn subset(&self) -> Option<&[usize]> {
        match self {
            Self::Blank { selected, .. } => *selected,
            Self::Owned { repeats, .. } => *repeats,
        }
    }

    pub fn source(&self) -> Option<&[usize]> {
        match self {
            Self::Blank { source, .. } => *source,
            Self::Owned { source, .. } => *source,
        }
    }

    pub fn caller(&self, result: usize) -> usize {
        let lane = self.subset().map_or(result, |rows| rows[result]);
        self.source().map_or(lane, |rows| rows[lane])
    }
}

pub(crate) struct Outs(Vec<Output>);

impl Outs {
    const KEEP: usize = 32;

    thread_local! {
        static POOL: RefCell<Vec<Vec<Output>>> = const { RefCell::new(Vec::new()) };
    }

    pub fn take() -> Outs {
        Outs(Self::POOL.with_borrow_mut(Vec::pop).unwrap_or_default())
    }
}

impl std::ops::Deref for Outs {
    type Target = Vec<Output>;

    fn deref(&self) -> &Vec<Output> {
        &self.0
    }
}

impl std::ops::DerefMut for Outs {
    fn deref_mut(&mut self) -> &mut Vec<Output> {
        &mut self.0
    }
}

impl Drop for Outs {
    fn drop(&mut self) {
        let mut outs = std::mem::take(&mut self.0);
        // A singleton, projected child or boxed exception may have been
        // read through Output::variable. Release its copy now, before a
        // later publication checks ownership. Pool only empty buffers.
        for output in &mut outs {
            output.recycle();
        }
        Self::POOL.with_borrow_mut(|pool| {
            if pool.len() < Self::KEEP {
                pool.push(outs);
            }
        });
    }
}

// Program IDs come from Lane at compilation. A key is the ordered set of
// effective hints, never a caller identity, selection, or borrowed value.
#[derive(Default)]
struct Programs {
    key: (u64, Signature),
    cache: Specialized<(u64, Signature), Option<Rc<LaneProgram>>>,
}

impl Bound {
    thread_local! {
        static SPECIALIZED: RefCell<Programs> = RefCell::new(Programs::default());
        static BLANK: RefCell<Rc<[Scope]>> = RefCell::new(Rc::from([]));
    }

    pub fn blank(rows: usize, selected: Option<&[usize]>) -> Scopes<'_> {
        Self::unscoped(rows, selected, None)
    }

    // Every column, including a transient table header, was picked into
    // this dense domain. Faults and draws still use caller coordinates.
    pub fn gathered(source: &[usize]) -> Scopes<'_> {
        Self::unscoped(source.len(), None, Some(source))
    }

    fn unscoped<'s>(
        rows: usize,
        selected: Option<&'s [usize]>,
        source: Option<&'s [usize]>,
    ) -> Scopes<'s> {
        Self::BLANK.with_borrow_mut(|blank| {
            if blank.len() < rows {
                *blank = (0..rows.next_power_of_two())
                    .map(|_| Scope::default())
                    .collect();
            }
            Scopes::Blank {
                values: blank.clone(),
                rows,
                selected,
                source,
            }
        })
    }

    pub(super) fn specialized_over<'d>(
        columns: &Columns<'_>,
        program: &Expression,
        descriptor: impl Fn(usize) -> Option<super::ItemLayout<'d>>,
    ) -> Option<Rc<LaneProgram>> {
        let lane = program.lane();
        let source = lane.program();
        Self::SPECIALIZED.with_borrow_mut(|Programs { key, cache }| {
            key.0 = source.id;
            program.signature(columns, &mut key.1, descriptor);
            let width = key.1.len();
            if key.1.iter().all(|k| *k == Kind::Dyn) {
                Census::movement("Lane dynamic kinds", width, 0);
                return None;
            }
            let mut cost = "Lane kind reuse";
            let result = cache.get_or_insert_with(key, || {
                cost = "Lane kind miss";
                let hints: Hints = source
                    .keys
                    .iter()
                    .zip(&key.1)
                    .filter_map(|(key, &kind)| (kind != Kind::Dyn).then(|| (key.clone(), kind)))
                    .collect();
                let code = lane.recompile(&hints).ok()?;
                let specialized = code.program();
                // An incompatible lowering must run its original program
                // with its original sites. Never retry a live evaluation.
                if specialized.site_keys != source.site_keys
                    || specialized.record_roots() != source.record_roots()
                    || specialized.output_count() != source.output_count()
                    || specialized.needs_scope() != source.needs_scope()
                    || specialized.opaque() != source.opaque()
                    || specialized.draws != source.draws
                    || specialized.writes_env != source.writes_env
                    || specialized.shared_writes != source.shared_writes
                    || !program.compatible_records(specialized)
                {
                    return None;
                }
                Some(Rc::new(code))
            });
            Census::movement(cost, width, 0);
            if result.is_none() {
                Census::movement("Lane incompatible lowering", width, 0);
            }
            result
        })
    }
}
