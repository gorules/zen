//! Linked scratch requirements, invocation-local buffers and the Lane cache.
use super::{expression::Signature, plan::Memo, registers, Census, Expression, Instruction};
use crate::compiled::core::special::Specialized;
use std::cell::RefCell;
use std::rc::Rc;
use zen_expression::lane::{Columns, Hints, Kind, LaneProgram, Output, RecordScopes};
use zen_expression::Scope;

// Slots and saved results can be live across calls. Only one register
// interval, branch or operand file issues at a time. Reserve its maximum
// width lazily so rejected layouts need no unused file.
#[derive(Clone, Copy)]
pub(super) struct Plan {
    pub slots: usize,
    pub cached: usize,
    pub registers: usize,
    pub events: usize,
}

impl Plan {
    pub fn link(slots: usize, code: &[Instruction]) -> Self {
        let mut plan = Self {
            slots,
            cached: 0,
            registers: 0,
            events: 0,
        };
        for op in code {
            // One column per visible source. Keep the first reservation
            // bounded even when a large function faults or branches early.
            const INITIAL_EVENTS: usize = 8;
            if plan.events < INITIAL_EVENTS {
                plan.events += op
                    .sources()
                    .iter()
                    .filter(|s| s.observation.site().is_some())
                    .take(INITIAL_EVENTS - plan.events)
                    .count();
            }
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

pub(super) struct Bound;

// Lane applies its subset to scopes, columns and draw streams together.
// Blank scopes share the caller's coordinates. Owned scopes are packed
// in source order of first use, including one slot per repeated receiver.
pub(super) enum Scopes<'s> {
    Blank {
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
    pub fn len(&self) -> usize {
        match self {
            Self::Blank { rows, .. } => *rows,
            Self::Owned { values, .. } => values.len(),
        }
    }

    pub fn records(&self) -> RecordScopes<'_> {
        match self {
            Self::Blank { rows, .. } => RecordScopes::Blank(*rows),
            Self::Owned { values, .. } => RecordScopes::Supplied(values),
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
    }

    pub fn blank(rows: usize, selected: Option<&[usize]>) -> Scopes<'_> {
        Scopes::Blank {
            rows,
            selected,
            source: None,
        }
    }

    // Every column, including a transient table header, was picked into
    // this dense domain. Faults and draws still use caller coordinates.
    pub fn gathered(source: &[usize]) -> Scopes<'_> {
        Scopes::Blank {
            rows: source.len(),
            selected: None,
            source: Some(source),
        }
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
