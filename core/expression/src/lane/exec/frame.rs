use crate::lane::builtins::{Arg, Out};
use crate::lane::date::Date;
use crate::lane::mask::{LaneSet, Lanes, Mask};
use crate::lane::ops::Ops;
use crate::lane::output::{Item, Items};
use crate::lane::program::{Const, Input, Kind, Operand, Program, Reg};
use crate::lane::scaled::{Kernel, Scaled};
use crate::lane::ShortKey;
use crate::variable::Variable;
use crate::vm::VMError;
use rust_decimal::Decimal;
use std::rc::Rc;
use zen_types::symbol::Symbol;
use zen_types::variable::{Shape as MapShape, ShapeHint};

#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Position {
    pub stage: u32,
    pub site: u32,
}

#[derive(Debug)]
pub(super) struct StageFault {
    pub lane: usize,
    pub position: Position,
    pub export: Option<usize>,
    pub fault: Option<Fault>,
}

#[derive(Debug, Default)]
pub struct Frame<M: LaneSet = Mask> {
    pub(super) program: u64,
    pub(super) capacity: usize,
    pub(super) width: usize,
    pub(super) kinds: Vec<Kind>,
    pub(super) pinned: Vec<bool>,
    pub(super) fixed: Vec<bool>,
    pub(super) filled: Vec<M>,
    pub(super) regs: Vec<Variable>,
    pub(super) mant: Vec<i64>,
    pub(super) spans: Vec<(u32, u32)>,
    pub(super) lists: Vec<(u32, u32)>,
    pub(super) items: Items,
    pub(super) arena: String,
    pub(super) ranges: Vec<(usize, usize)>,
    pub(super) dicts: Vec<Vec<(u32, u32)>>,
    pub(super) shared: Vec<Vec<(u32, u32)>>,
    pub(super) scales: Vec<u8>,
    pub(super) wide: Vec<M>,
    pub(super) nums: Vec<Decimal>,
    pub(super) dates: Vec<Date>,
    pub(super) bits: Vec<M>,
    pub(super) boxed: Vec<M>,
    pub(super) masks: Vec<M>,
    pub(super) alive: M,
    pub(super) dense: bool,
    pub(super) errors: Vec<Option<Fault>>,
    pub(super) rows: Vec<u32>,
    pub(super) requests: Vec<u32>,
    pub(super) scratch: Scratch,
    pub(super) hints: Vec<ShapeHint>,
    pub(super) consts: Vec<Variable>,
    pub(super) text: String,
    pub(super) buffers: Buffers,
    pub(super) memo: Vec<Vec<CachedCall>>,
    pub(super) owner: u64,
    pub(super) parked: Vec<(u64, Caches)>,
    pub(super) shapes: Vec<Option<Rc<MapShape>>>,
    pub(super) position: Position,
    pub(super) stages: Vec<Position>,
    pub(super) soft: Vec<StageFault>,
    pub(super) views: Vec<Reg>,
    pub(super) elements: Vec<u32>,
    pub(super) origin: Option<usize>,
    pub(super) prefixes: Vec<Prefixes>,
    pub(super) found: Prefixes,
    pub(super) picks: Vec<usize>,
    pub(super) unpacks: Unpacks<M>,
}

#[derive(Debug, Default)]
pub(super) struct Unpacks<M> {
    pub(super) keys: Vec<(u32, bool, usize, usize, M, usize)>,
    pub(super) ranges: Vec<(usize, usize)>,
}

#[derive(Debug, Default)]
pub(super) struct Prefixes {
    pub(super) id: Option<(usize, usize, usize)>,
    pub(super) words: Vec<u64>,
    pub(super) lens: Vec<u32>,
}

impl Prefixes {
    pub(super) fn read(
        &mut self,
        data: &[u8],
        spans: impl ExactSizeIterator<Item = (usize, usize)>,
    ) {
        self.words.resize(spans.len(), 0);
        self.lens.resize(spans.len(), 0);
        for (((a, b), len), word) in spans.zip(&mut self.lens).zip(&mut self.words) {
            let size = b.wrapping_sub(a);
            (*len, *word) = match a <= b && b <= data.len() {
                true => (
                    u32::try_from(size).unwrap_or(u32::MAX),
                    ShortKey::at(data, a, size),
                ),
                false => (u32::MAX, 0),
            };
        }
    }

    pub(super) fn hits<'d, M: LaneSet>(
        &self,
        k: &[u8],
        text: impl Fn(usize) -> Option<&'d [u8]>,
    ) -> M {
        let (n, key) = (u32::try_from(k.len()).unwrap_or(u32::MAX), ShortKey::of(k));
        let mut hits = M::none(self.lens.len());
        for (chunk, (lens, words)) in self.lens.chunks(64).zip(self.words.chunks(64)).enumerate() {
            let mut bits = 0u64;
            for (i, (len, word)) in lens.iter().zip(words).enumerate() {
                bits |= (((*len == n) & (*word == key)) as u64) << i;
            }
            if k.len() > 8 {
                let mut left = bits;
                while left != 0 {
                    if text(chunk * 64 + left.trailing_zeros() as usize) != Some(k) {
                        bits &= !(left & left.wrapping_neg());
                    }
                    left &= left - 1;
                }
            }
            hits.set_word(chunk, bits);
        }
        hits
    }
}

#[derive(Debug, Default)]
pub(super) struct Caches {
    pub(super) memo: Vec<Vec<CachedCall>>,
    pub(super) dicts: Vec<Vec<(u32, u32)>>,
    pub(super) shared: Vec<Vec<(u32, u32)>>,
}

impl Caches {
    pub(super) fn clear_spans(&mut self) {
        self.dicts.iter_mut().for_each(Vec::clear);
        self.shared.iter_mut().for_each(Vec::clear);
    }
}

pub(super) const SEGMENTS: usize = 8;

#[derive(Debug, Default)]
pub(super) struct Buffers {
    pub(super) m: Vec<i64>,
    pub(super) s: Vec<u8>,
    pub(super) ka: Vec<i64>,
    pub(super) sa: Vec<u8>,
    pub(super) kb: Vec<i64>,
    pub(super) sb: Vec<u8>,
}

#[derive(Debug, Default)]
pub(super) struct Scratch {
    pub(super) picks: Vec<u32>,
    pub(super) truths: Vec<u64>,
    pub(super) settled: Vec<u64>,
    pub(super) pending: Vec<(u32, Result<Variable, VMError>)>,
    pub(super) rows: Vec<u32>,
    pub(super) parents: Vec<u32>,
}

#[derive(Debug, Clone)]
pub enum Fault {
    Vm(VMError),
    Unsupported(&'static str),
    Call(Box<CallFault>),
}

#[derive(Debug, Clone)]
pub struct CallFault {
    kind: crate::functions::FunctionKind,
    detail: CallDetail,
}

#[derive(Clone)]
enum CallDetail {
    Message(String),
    Fail(&'static crate::lane::builtins::Builtin, Box<[Variable]>),
}

// Equal dictionary keys permit reuse of the value, never of a result's
// receiver. A pure call can still create a fresh array, object or dynamic
// handle. Even a delayed diagnostic can carry one in its arguments.
#[derive(Debug, Default)]
pub(super) struct CachedCall(Option<Result<Out, Fault>>);

impl CachedCall {
    #[inline]
    pub(super) fn evaluate(
        &mut self,
        call: impl FnOnce() -> Result<Out, Fault>,
    ) -> Result<Out, Fault> {
        if let Some(result) = &self.0 {
            return result.clone();
        }
        let result = call();
        let scalar = |value: &Variable| {
            matches!(
                value,
                Variable::Null | Variable::Bool(_) | Variable::Number(_) | Variable::String(_)
            )
        };
        let reusable = match &result {
            Ok(Out::Var(value)) => scalar(value),
            Ok(Out::Num(_) | Out::Bool(_) | Out::Str(_) | Out::Date(_)) => true,
            Err(Fault::Call(failure)) => match &failure.detail {
                CallDetail::Message(_) => true,
                CallDetail::Fail(_, args) => args.iter().all(scalar),
            },
            Err(Fault::Unsupported(_)) => true,
            Err(Fault::Vm(_)) => false,
        };
        if reusable {
            self.0 = Some(result.clone());
        }
        result
    }
}

impl std::fmt::Debug for CallDetail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallDetail::Message(message) => f.debug_tuple("Message").field(message).finish(),
            CallDetail::Fail(_, values) => f.debug_tuple("Fail").field(values).finish(),
        }
    }
}

impl CallFault {
    pub(crate) fn message(kind: &crate::functions::FunctionKind, message: String) -> Fault {
        Fault::Call(Box::new(CallFault {
            kind: kind.clone(),
            detail: CallDetail::Message(message),
        }))
    }

    pub(crate) fn fail(
        kind: &crate::functions::FunctionKind,
        builtin: &'static crate::lane::builtins::Builtin,
        args: &[crate::lane::builtins::Arg],
    ) -> Fault {
        Fault::Call(Box::new(CallFault {
            kind: kind.clone(),
            detail: CallDetail::Fail(builtin, args.iter().map(|a| a.variable()).collect()),
        }))
    }

    fn error(&self) -> VMError {
        let message = match &self.detail {
            CallDetail::Message(message) => message.clone(),
            CallDetail::Fail(builtin, values) => {
                let args: smallvec::SmallVec<[crate::lane::builtins::Arg; 4]> =
                    values.iter().map(crate::lane::builtins::Arg::of).collect();
                (builtin.fail)(&args)
            }
        };
        crate::lane::ops::Ops::error(
            "CallFunction",
            format!("Function `{}` failed: {message}", self.kind),
        )
    }
}

impl From<VMError> for Fault {
    fn from(error: VMError) -> Self {
        Fault::Vm(error)
    }
}

impl Fault {
    pub fn vm(self) -> VMError {
        match self {
            Fault::Vm(error) => error,
            Fault::Unsupported(opcode) => crate::lane::ops::Ops::unsupported(opcode),
            Fault::Call(call) => call.error(),
        }
    }
}

pub struct Fallbacks;

impl Fallbacks {
    thread_local! {
        static REACHED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    pub fn reached() -> usize {
        Self::REACHED.get()
    }

    pub(crate) fn error() -> VMError {
        Self::REACHED.set(Self::REACHED.get() + 1);
        VMError::NumberConversionError
    }

    pub(crate) fn fault() -> Fault {
        Fault::Vm(Self::error())
    }
}

impl<M: LaneSet> Frame<M> {
    pub(super) const ARENA: usize = 1 << 20;

    pub(super) fn import(&mut self, to: Reg, lane: usize, parent: &Frame<M>, from: Reg, p: usize) {
        let (t, s) = (to as usize, from as usize);
        let (at, src) = (self.at(to, lane), parent.at(from, p));
        let same = self.kinds[t] == parent.kinds[s] && !parent.generic(from, p);
        match (same, self.kinds[t]) {
            (true, Kind::Num) => {
                self.mant[at] = parent.mant[src];
                self.scales[at] = parent.scales[src];
                let wide = parent.wide[s].get(p);
                if wide {
                    self.store_decimal(to, lane, parent.nums[src]);
                }
                self.wide[t].put(lane, wide);
            }
            (true, Kind::Bool) => self.bits[t].put(lane, parent.bits[s].get(p)),
            (true, Kind::Str) => self.put_text(to, lane, parent.text_at(from, p)),
            (true, Kind::Date) => self.dates[at] = parent.dates[src],
            (true, Kind::List) => {
                let (a, b) = parent.lists[src];
                let start = self.items.len() as u32;
                for i in a as usize..b as usize {
                    let item = match parent.items.get(i) {
                        Item::Text(x, y) => {
                            let text = parent.arena.get(x as usize..y as usize).unwrap_or_default();
                            let (x, y) = self.intern(text);
                            Item::Text(x, y)
                        }
                        Item::Row(_) => Item::Value(Variable::Null),
                        item => item,
                    };
                    self.items.push(item);
                }
                self.lists[at] = (start, self.items.len() as u32);
            }
            _ => return self.set(to, lane, parent.value(from, p)),
        }
        self.boxed[t].unset(lane);
    }

    #[inline]
    pub(super) fn text_at(&self, reg: Reg, lane: usize) -> &str {
        let (a, b) = self.spans[self.at(reg, lane)];
        self.arena.get(a as usize..b as usize).unwrap_or_default()
    }

    pub(super) fn item(&mut self, value: Variable) -> Item {
        match value {
            Variable::Number(n) => match Scaled::parts(&n) {
                Some((m, s)) => Item::Num(m, s),
                None => Item::Value(value),
            },
            Variable::Bool(b) => Item::Bool(b),
            Variable::String(text) if text.len() <= Self::INLINE_TEXT => {
                let (a, b) = self.intern(&text);
                Item::Text(a, b)
            }
            value => Item::Value(value),
        }
    }

    #[inline]
    pub(super) fn text(&self, span: (u32, u32)) -> &str {
        self.arena
            .get(span.0 as usize..span.1 as usize)
            .unwrap_or_default()
    }

    pub(super) fn intern(&mut self, text: &str) -> (u32, u32) {
        let start = self.arena.len() as u32;
        self.arena.push_str(text);
        (start, self.arena.len() as u32)
    }

    #[inline]
    pub(super) fn put_scaled(&mut self, reg: Reg, lane: usize, mant: i64, scale: u8) {
        let at = self.at(reg, lane);
        self.mant[at] = mant;
        self.scales[at] = scale;
        self.wide[reg as usize].unset(lane);
        self.boxed[reg as usize].unset(lane);
    }

    #[inline]
    pub(super) fn put_mask(&mut self, reg: Reg, lanes: M, word: M) {
        let r = reg as usize;
        self.bits[r] = (self.bits[r] & !lanes) | word;
        self.boxed[r] &= !lanes;
    }

    #[inline]
    pub(super) fn fill_typed(&mut self, reg: Reg, lanes: M, value: &Variable) -> bool {
        match (self.kind(reg), value) {
            (Kind::Num, Variable::Number(n)) => self.fill_num(reg, lanes, *n),
            (Kind::Str, Variable::String(text)) => self.fill_text(reg, lanes, text),
            (Kind::Bool, Variable::Bool(b)) => self.fill_bool(reg, lanes, *b),
            (Kind::List, Variable::Array(items)) if items.borrow().is_empty() => {
                let start = self.items.len() as u32;
                for lane in Lanes::of(lanes) {
                    let at = self.at(reg, lane);
                    self.lists[at] = (start, start);
                }
                self.boxed[reg as usize] &= !lanes;
            }
            _ => return false,
        }
        true
    }

    #[inline]
    pub(super) fn split(&mut self, cond: Reg, active: M, opcode: &str) -> (M, M) {
        let (mut t, mut e) = (self.none(), self.none());
        let mut slow = active;
        if self.kind(cond) == Kind::Bool {
            let boxed = self.boxed[cond as usize];
            let bits = self.bits[cond as usize];
            t = active & !boxed & bits;
            e = active & !boxed & !bits;
            slow = active & boxed;
        }
        for lane in Lanes::of(slow) {
            match self.with(cond, lane, |v| Ops::truthy(v, opcode)) {
                Ok(true) => t.set(lane),
                Ok(false) => e.set(lane),
                Err(err) => self.fail(lane, err),
            }
        }
        (t, e)
    }

    #[inline]
    pub(super) fn fill_text(&mut self, reg: Reg, lanes: M, text: &str) {
        let span = self.intern(text);
        let base = reg as usize * self.width;
        for lane in Lanes::of(lanes) {
            self.spans[base + lane] = span;
        }
        self.boxed[reg as usize] &= !lanes;
    }

    pub(super) fn box_lists(&mut self, args: &[Input], lanes: M) {
        for input in args {
            let Input::Reg(r) = *input else {
                continue;
            };
            if self.kinds[r as usize] != Kind::List {
                continue;
            }
            self.box_list(r, lanes);
        }
    }

    pub(super) fn box_list(&mut self, r: Reg, lanes: M) {
        debug_assert_eq!(self.kind(r), Kind::List);
        for lane in Lanes::of(lanes & !self.boxed[r as usize]) {
            let value = self.list_value(r, lane);
            let at = self.at(r, lane);
            self.regs[at] = value;
            self.boxed[r as usize].set(lane);
        }
    }

    pub(super) fn list_value(&self, reg: Reg, lane: usize) -> Variable {
        let (a, b) = self.lists[self.at(reg, lane)];
        Variable::from_array(
            (a as usize..b as usize)
                .map(|i| self.items.variable(i, &self.arena))
                .collect(),
        )
    }

    #[inline]
    pub(super) fn put_text(&mut self, reg: Reg, lane: usize, text: &str) {
        let span = self.intern(text);
        let at = self.at(reg, lane);
        self.spans[at] = span;
    }

    pub(super) fn park(&mut self, id: u64) {
        if self.owner == id {
            return;
        }
        // Scalar arithmetic and comparisons have no caches to park.
        // A nested program may still be returning to a populated owner.
        if !self.memo.is_empty() || !self.dicts.is_empty() || !self.shared.is_empty() {
            let current = Caches {
                memo: std::mem::take(&mut self.memo),
                dicts: std::mem::take(&mut self.dicts),
                shared: std::mem::take(&mut self.shared),
            };
            self.parked.push((self.owner, current));
        } else if self.parked.is_empty() {
            self.owner = id;
            return;
        }
        let next = match self.parked.iter().position(|(owner, _)| *owner == id) {
            Some(i) => self.parked.swap_remove(i).1,
            None => Caches::default(),
        };
        if self.parked.len() > Self::PARKED {
            self.parked.remove(0);
        }
        self.memo = next.memo;
        self.dicts = next.dicts;
        self.shared = next.shared;
        self.owner = id;
    }

    #[inline]
    pub(super) fn request(&self, lane: usize) -> u32 {
        self.requests.get(lane).copied().unwrap_or(lane as u32)
    }

    pub(super) fn prepare(&mut self, program: &Program, width: usize) {
        self.park(program.id);
        self.views.clear();
        self.rows.clear();
        self.requests.clear();
        self.unpacks.keys.clear();
        self.unpacks.ranges.clear();
        if self.program != program.id || self.capacity < width {
            let mut end = [0; 6];
            for (reg, kind) in program.kinds.iter().enumerate() {
                end[*kind as usize] = (reg + 1) * width;
            }
            fn grow<T: Clone>(buf: &mut Vec<T>, size: usize, init: T) {
                if buf.len() < size {
                    buf.resize(size, init);
                }
            }
            grow(
                &mut self.regs,
                program.regs as usize * width,
                Variable::Null,
            );
            let numbers = end[Kind::Num as usize];
            grow(&mut self.mant, numbers, 0);
            grow(&mut self.scales, numbers, 0);
            grow(&mut self.spans, end[Kind::Str as usize], (0, 0));
            grow(&mut self.lists, end[Kind::List as usize], (0, 0));
            grow(&mut self.dates, end[Kind::Date as usize], Date(None));
            self.capacity = width;
            self.kinds.clear();
            self.kinds.extend_from_slice(&program.kinds);
            self.pinned.clear();
            self.pinned.extend_from_slice(&program.pinned);
            self.fixed.clear();
            self.fixed.extend_from_slice(&program.fixed);
            self.consts.clear();
            self.consts
                .extend(program.consts.iter().map(Const::variable));
            let hints = program.sites as usize * SEGMENTS;
            self.hints.clear();
            self.hints.resize(hints, ShapeHint::default());
            self.masks
                .resize(program.masks as usize + 1, M::none(width));
            if self.errors.len() < self.capacity {
                self.errors.resize(self.capacity, None);
            }
            if self.stages.len() < self.capacity {
                self.stages.resize(self.capacity, Position::default());
            }
            self.width = usize::MAX;
            self.program = program.id;
            self.shapes.clear();
            if let Some(layout) = &program.layout {
                Self::collect_shapes(layout, &mut self.shapes);
            }
        }
        self.items.clear();
        if self.arena.len() > Self::ARENA {
            self.arena.clear();
            self.dicts.iter_mut().for_each(Vec::clear);
            self.shared.iter_mut().for_each(Vec::clear);
            self.parked
                .iter_mut()
                .for_each(|(_, caches)| caches.clear_spans());
            self.filled.iter_mut().for_each(|w| *w = M::none(width));
        }
        if self.width != width || self.filled.len() != program.regs as usize {
            let regs = program.regs as usize;
            for bits in [
                &mut self.filled,
                &mut self.bits,
                &mut self.boxed,
                &mut self.wide,
            ] {
                bits.clear();
                bits.resize(regs, M::none(width));
            }
        }
        self.width = width;
        self.position = Position::default();
        self.soft.clear();
        self.prefixes.iter_mut().for_each(|p| p.id = None);
        self.masks.iter_mut().for_each(|m| *m = M::none(width));
        self.alive = M::all(width);
        self.masks[0] = self.alive;
    }

    pub fn forget(&mut self) {
        self.memo.iter_mut().for_each(Vec::clear);
        self.dicts.iter_mut().for_each(Vec::clear);
        self.shared.iter_mut().for_each(Vec::clear);
        self.parked.clear();
    }

    const PARKED: usize = 8;
    pub(super) const INLINE_TEXT: usize = 256;

    pub(super) const UNSET: (u32, u32) = (u32::MAX, u32::MAX);

    pub(super) fn cached(
        cache: &mut Vec<Vec<(u32, u32)>>,
        slot: usize,
        size: usize,
    ) -> &mut Vec<(u32, u32)> {
        if cache.len() <= slot {
            cache.resize_with(slot + 1, Vec::new);
        }
        let entries = &mut cache[slot];
        if entries.len() < size {
            entries.resize(size, Self::UNSET);
        }
        entries
    }

    pub fn restrict(&mut self, mask: M) {
        self.masks[0] &= mask;
    }

    pub fn stage_of(&self, lane: usize) -> u32 {
        self.stages[lane].site
    }

    pub fn active(&self, lane: usize) -> bool {
        self.masks[0].get(lane)
    }

    pub fn outputs(&self, program: &Program, lane: usize) -> Vec<Variable> {
        program
            .outputs
            .iter()
            .map(|r| self.value(*r, lane))
            .collect()
    }

    #[inline]
    pub(super) fn none(&self) -> M {
        M::none(self.width)
    }

    #[inline]
    pub(super) fn at(&self, reg: Reg, lane: usize) -> usize {
        reg as usize * self.width + lane
    }

    #[inline]
    pub(super) fn kind(&self, reg: Reg) -> Kind {
        self.kinds[reg as usize]
    }

    #[inline]
    pub(super) fn generic(&self, reg: Reg, lane: usize) -> bool {
        matches!(self.kinds[reg as usize], Kind::Dyn) || self.boxed[reg as usize].get(lane)
    }

    #[inline]
    pub(super) fn value(&self, reg: Reg, lane: usize) -> Variable {
        let at = self.at(reg, lane);
        match self.generic(reg, lane) {
            true => self.regs[at].clone(),
            false => match self.kinds[reg as usize] {
                Kind::Num => Variable::Number(self.number(reg, lane)),
                Kind::Str => Variable::String(Symbol::from(self.text_at(reg, lane))),
                Kind::List => self.list_value(reg, lane),
                Kind::Date => self.dates[at].variable(),
                _ => Variable::Bool(self.bits[reg as usize].get(lane)),
            },
        }
    }

    #[inline]
    pub(super) fn with<T>(&self, reg: Reg, lane: usize, f: impl FnOnce(&Variable) -> T) -> T {
        match self.generic(reg, lane) {
            true => f(&self.regs[self.at(reg, lane)]),
            false => f(&self.value(reg, lane)),
        }
    }

    #[inline]
    pub(super) fn take(&mut self, reg: Reg, lane: usize) -> Variable {
        if self.pinned[reg as usize] {
            return self.value(reg, lane);
        }
        match self.generic(reg, lane) {
            true => {
                let at = self.at(reg, lane);
                std::mem::replace(&mut self.regs[at], Variable::Null)
            }
            false => self.value(reg, lane),
        }
    }

    #[inline]
    pub(super) fn null(&mut self, reg: Reg, lane: usize) {
        let at = self.at(reg, lane);
        self.regs[at] = Variable::Null;
        if self.kinds[reg as usize] != Kind::Dyn {
            self.boxed[reg as usize].set(lane);
        }
    }

    #[inline]
    pub(super) fn set(&mut self, reg: Reg, lane: usize, value: Variable) {
        let at = self.at(reg, lane);
        let r = reg as usize;
        match (self.kinds[r], value) {
            (Kind::Dyn, v) => self.regs[at] = v,
            (Kind::Str, Variable::String(text)) if text.len() <= Self::INLINE_TEXT => {
                self.put_text(reg, lane, &text);
                self.boxed[r].unset(lane);
            }
            (Kind::Num, Variable::Number(n)) => {
                self.put_number(reg, lane, n);
                self.boxed[r].unset(lane);
            }
            (Kind::Bool, Variable::Bool(b)) => {
                self.bits[r].put(lane, b);
                self.boxed[r].unset(lane);
            }
            (Kind::Date, v) => match Date::of(&v).filter(|_| !Date::sourced(&v)) {
                Some(d) => {
                    self.dates[at] = d;
                    self.boxed[r].unset(lane);
                }
                None => {
                    self.regs[at] = v;
                    self.boxed[r].set(lane);
                }
            },
            (_, v) => {
                self.regs[at] = v;
                self.boxed[r].set(lane);
            }
        }
    }

    #[inline]
    pub(super) fn store(&mut self, reg: Reg, lane: usize, value: &Variable) {
        let r = reg as usize;
        match (self.kinds[r], value) {
            (Kind::Num, Variable::Number(n)) => {
                self.put_number(reg, lane, *n);
                self.boxed[r].unset(lane);
            }
            (Kind::Str, Variable::String(text)) if text.len() <= Self::INLINE_TEXT => {
                self.put_text(reg, lane, text);
                self.boxed[r].unset(lane);
            }
            (Kind::Bool, Variable::Bool(b)) => {
                self.bits[r].put(lane, *b);
                self.boxed[r].unset(lane);
            }
            (_, v) => self.set(reg, lane, v.clone()),
        }
    }

    pub(super) fn arg_view(&self, reg: Reg, lane: usize) -> Arg<'_> {
        let r = reg as usize;
        let boxed = self.boxed[r].get(lane);
        match (self.kinds[r], boxed) {
            (Kind::Num, false) => Arg::Num(self.number(reg, lane)),
            (Kind::Bool, false) => Arg::Bool(self.bits[r].get(lane)),
            (Kind::Str, false) => Arg::Str(self.text_at(reg, lane)),
            (Kind::Date, false) => Arg::Date(self.dates[self.at(reg, lane)]),
            _ => Arg::of(&self.regs[self.at(reg, lane)]),
        }
    }

    #[inline]
    fn store_decimal(&mut self, reg: Reg, lane: usize, value: Decimal) {
        let base = self.at(reg, 0);
        if base + lane >= self.nums.len() {
            self.nums.resize(base + self.width, Decimal::ZERO);
        }
        self.nums[base + lane] = value;
    }

    #[inline]
    pub(super) fn fill_num(&mut self, reg: Reg, active: M, n: Decimal) {
        let base = reg as usize * self.width;
        let r = reg as usize;
        match (Scaled::parts(&n), active == M::all(self.width)) {
            (Some((m, s)), true) => {
                self.mant[base..base + self.width].fill(m);
                self.scales[base..base + self.width].fill(s);
                self.wide[r] &= !active;
            }
            (Some((m, s)), false) => {
                for lane in Lanes::of(active) {
                    self.mant[base + lane] = m;
                    self.scales[base + lane] = s;
                }
                self.wide[r] &= !active;
            }
            (None, _) => {
                Lanes::of(active).for_each(|lane| self.store_decimal(reg, lane, n));
                self.wide[r] |= active;
            }
        }
        self.boxed[r] &= !active;
    }

    #[inline]
    pub(super) fn number(&self, reg: Reg, lane: usize) -> Decimal {
        let at = self.at(reg, lane);
        match self.wide[reg as usize].get(lane) {
            true => self.nums[at],
            false => Scaled::decimal(self.mant[at], self.scales[at]),
        }
    }

    #[inline]
    pub(super) fn put_number(&mut self, reg: Reg, lane: usize, n: Decimal) {
        let at = self.at(reg, lane);
        match Scaled::parts(&n) {
            Some((m, s)) => {
                self.mant[at] = m;
                self.scales[at] = s;
                self.wide[reg as usize].unset(lane);
            }
            None => {
                self.store_decimal(reg, lane, n);
                self.wide[reg as usize].set(lane);
            }
        }
    }

    #[inline]
    pub(super) fn fill_bool(&mut self, reg: Reg, active: M, b: bool) {
        let word = if b { active } else { self.none() };
        self.put_mask(reg, active, word);
    }

    #[inline]
    pub(super) fn typed(&self, reg: Reg) -> M {
        match self.kinds[reg as usize] {
            Kind::Dyn => self.none(),
            _ => !self.boxed[reg as usize],
        }
    }

    fn pick<T: Copy>(values: &mut [T], width: usize, pick: M, at: (usize, usize, usize)) {
        let (d, a, b) = at;
        for w in 0..width.div_ceil(64) {
            let (bits, lo) = (pick.word(w), w * 64);
            for j in 0..(width - lo).min(64) {
                let lane = lo + j;
                let from = match (bits >> j) & 1 {
                    1 => a + lane,
                    _ => b + lane,
                };
                values[d + lane] = values[from];
            }
        }
    }

    pub(super) fn select_typed(&mut self, dst: Reg, a: Reg, b: Reg, pick: M) -> bool {
        let width = self.width;
        let all = M::all(width);
        let (d, ra, rb) = (dst as usize, a as usize, b as usize);
        let kind = self.kinds[d];
        let other = all & !pick;
        let clean = self.kinds[ra] == kind
            && self.kinds[rb] == kind
            && (self.boxed[ra] & pick).is_empty()
            && (self.boxed[rb] & other).is_empty();
        let at = (d * width, ra * width, rb * width);
        match (clean, kind) {
            (true, Kind::Num)
                if (self.wide[ra] & pick).is_empty() && (self.wide[rb] & other).is_empty() =>
            {
                Self::pick(&mut self.mant, width, pick, at);
                Self::pick(&mut self.scales, width, pick, at);
                self.wide[d] &= !all;
            }
            (true, Kind::Str) => Self::pick(&mut self.spans, width, pick, at),
            _ => return false,
        }
        self.boxed[d] &= !all;
        true
    }

    pub(super) fn select_const(&mut self, dst: Reg, pick: M, a: &Variable, b: &Variable) -> bool {
        let width = self.width;
        let all = M::all(width);
        let base = dst as usize * width;
        let (x, y) = match (a, b) {
            (Variable::Null, y) => (y, y),
            (x, Variable::Null) => (x, x),
            pair => pair,
        };
        match (self.kinds[dst as usize], x, y) {
            (Kind::Num, Variable::Number(x), Variable::Number(y)) => {
                let (Some(x), Some(y)) = (Scaled::parts(x), Scaled::parts(y)) else {
                    return false;
                };
                for w in 0..width.div_ceil(64) {
                    let (bits, lo) = (pick.word(w), w * 64);
                    for j in 0..(width - lo).min(64) {
                        let (m, s) = match (bits >> j) & 1 {
                            1 => x,
                            _ => y,
                        };
                        self.mant[base + lo + j] = m;
                        self.scales[base + lo + j] = s;
                    }
                }
                self.wide[dst as usize] &= !all;
            }
            (Kind::Str, Variable::String(x), Variable::String(y)) => {
                let (x, y) = (self.intern(x), self.intern(y));
                for w in 0..width.div_ceil(64) {
                    let (bits, lo) = (pick.word(w), w * 64);
                    for j in 0..(width - lo).min(64) {
                        self.spans[base + lo + j] = match (bits >> j) & 1 {
                            1 => x,
                            _ => y,
                        };
                    }
                }
            }
            _ => return false,
        }
        self.boxed[dst as usize] &= !all;
        for (value, lanes) in [(a, pick), (b, all & !pick)] {
            if matches!(value, Variable::Null) {
                self.fill_null(dst, lanes);
            }
        }
        true
    }

    pub(super) fn fill_null(&mut self, reg: Reg, lanes: M) {
        let base = reg as usize * self.width;
        for lane in Lanes::of(lanes) {
            self.regs[base + lane] = Variable::Null;
        }
        self.boxed[reg as usize] |= lanes;
    }

    #[inline]
    pub(super) fn copy_typed(&mut self, dst: Reg, src: Reg, lanes: M) {
        let (d, s) = (dst as usize, src as usize);
        let (db, sb) = (d * self.width, s * self.width);
        if lanes == M::all(self.width) && d != s {
            let width = self.width;
            match self.kinds[s] {
                Kind::Num => {
                    self.mant.copy_within(sb..sb + width, db);
                    self.scales.copy_within(sb..sb + width, db);
                    for lane in Lanes::of(self.wide[s]) {
                        self.store_decimal(dst, lane, self.nums[sb + lane]);
                    }
                    self.wide[d] = self.wide[s];
                }
                Kind::Str => self.spans.copy_within(sb..sb + width, db),
                Kind::List => self.lists.copy_within(sb..sb + width, db),
                Kind::Date => {
                    for lane in 0..width {
                        self.dates[db + lane] = self.dates[sb + lane];
                    }
                }
                _ => self.bits[d] = self.bits[s],
            }
            self.boxed[d] &= !lanes;
            return;
        }
        match self.kinds[s] {
            Kind::Num => {
                for w in 0..lanes.words() {
                    let (word, at) = (lanes.word(w), w * 64);
                    match word {
                        0 => {}
                        u64::MAX => {
                            self.mant.copy_within(sb + at..sb + at + 64, db + at);
                            self.scales.copy_within(sb + at..sb + at + 64, db + at);
                        }
                        mut bits => {
                            while bits != 0 {
                                let lane = at + bits.trailing_zeros() as usize;
                                self.mant[db + lane] = self.mant[sb + lane];
                                self.scales[db + lane] = self.scales[sb + lane];
                                bits &= bits - 1;
                            }
                        }
                    }
                }
                for lane in Lanes::of(lanes & self.wide[s]) {
                    self.store_decimal(dst, lane, self.nums[sb + lane]);
                }
                self.wide[d] = (self.wide[d] & !lanes) | (self.wide[s] & lanes);
            }
            Kind::Str => {
                for lane in Lanes::of(lanes) {
                    self.spans[db + lane] = self.spans[sb + lane];
                }
            }
            Kind::List => {
                for lane in Lanes::of(lanes) {
                    self.lists[db + lane] = self.lists[sb + lane];
                }
            }
            Kind::Date => {
                for lane in Lanes::of(lanes) {
                    self.dates[db + lane] = self.dates[sb + lane];
                }
            }
            _ => self.bits[d] = (self.bits[d] & !lanes) | (self.bits[s] & lanes),
        }
        self.boxed[d] &= !lanes;
    }

    pub(super) fn block(spans: &[(u32, u32)]) -> Option<(usize, usize)> {
        let (first, last) = (spans.first()?, spans.last()?);
        spans
            .windows(2)
            .all(|w| w[0].1 == w[1].0)
            .then_some((first.0 as usize, last.1 as usize))
    }

    #[inline]
    pub(super) fn num(&self, o: Operand, lane: usize) -> Decimal {
        match o {
            Operand::Num(n) => n,
            Operand::Reg(r) => self.number(r, lane),
        }
    }

    #[inline]
    pub(super) fn operand_boxed(&self, o: Operand) -> M {
        match o {
            Operand::Num(_) => self.none(),
            Operand::Reg(r) => match self.kinds[r as usize] {
                Kind::Num => self.boxed[r as usize],
                _ => M::all(self.width),
            },
        }
    }

    #[inline]
    pub(super) fn side<'s>(
        &'s self,
        o: Operand,
        m: &'s mut Vec<i64>,
        sc: &'s mut Vec<u8>,
    ) -> Option<(&'s [i64], &'s [u8])> {
        let width = self.width;
        match o {
            Operand::Num(n) => {
                let (mm, ss) = Scaled::parts(&n)?;
                if m.len() < width {
                    m.resize(width, 0);
                    sc.resize(width, 0);
                }
                m[..width].fill(mm);
                sc[..width].fill(ss);
                Some((&m[..width], &sc[..width]))
            }
            Operand::Reg(r) => {
                let base = r as usize * width;
                Some((
                    &self.mant[base..base + width],
                    &self.scales[base..base + width],
                ))
            }
        }
    }

    #[inline]
    pub(super) fn operand_wide(&self, o: Operand) -> M {
        match o {
            Operand::Num(_) => self.none(),
            Operand::Reg(r) => self.wide[r as usize],
        }
    }

    #[inline]
    pub(super) fn uniform(s: &[u8], lanes: M) -> Option<u8> {
        let first = *s.get(lanes.first()?)?;
        if lanes == M::all(s.len()) {
            return (s.iter().fold(0u8, |acc, x| acc | (x ^ first)) == 0).then_some(first);
        }
        let same = Kernel::threshold::<M, _>(s, first, |o| o.is_eq());
        (lanes & !same).is_empty().then_some(first)
    }

    #[inline]
    pub(super) fn operand_value(&mut self, o: Operand, lane: usize) -> Variable {
        match o {
            Operand::Num(n) => Variable::Number(n),
            Operand::Reg(r) => self.take(r, lane),
        }
    }

    #[inline]
    pub(super) fn fail(&mut self, lane: usize, error: VMError) {
        self.fault(lane, Fault::Vm(error));
    }

    pub(super) fn revive(&mut self, program: &Program) {
        let dead = self.masks[0] & !self.alive;
        if dead.is_empty() {
            return;
        }
        // This is the stage's own result, before any reuse at its last
        // consumer. Retained inputs and constants have separate registers.
        // Boxing null invalidates even a list span backed by selected rows.
        let result = program.stage_result(self.position.stage as usize);
        for lane in Lanes::of(dead) {
            self.null(result.reg, lane);
            self.soft.push(StageFault {
                lane,
                position: self.stages[lane],
                export: result.export,
                fault: self.errors[lane].take(),
            });
        }
        self.alive |= dead;
    }

    pub(super) fn finish_isolated(&mut self, program: &Program) {
        self.revive(program);
        // Single-result sinks need the first fault per lane. Multi-output
        // sinks can still consume every fault in stage order, without
        // cloning a diagnostic or the values it may hold.
        for entry in &mut self.soft {
            let lane = entry.lane;
            if self.alive.get(lane) {
                self.alive.unset(lane);
                self.stages[lane] = entry.position;
                self.errors[lane] = entry.fault.take();
            }
        }
    }

    pub(super) fn fault(&mut self, lane: usize, fault: Fault) {
        if self.alive.get(lane) {
            self.alive.unset(lane);
            self.errors[lane] = Some(fault);
            self.stages[lane] = self.position;
        }
    }

    pub(super) fn write_num(&mut self, reg: Reg, lane: usize, n: Decimal) {
        let r = reg as usize;
        match self.kinds[r] {
            Kind::Num => {
                self.put_number(reg, lane, n);
                self.boxed[r].unset(lane);
            }
            _ => self.set(reg, lane, Variable::Number(n)),
        }
    }

    pub(super) fn write_bool(&mut self, reg: Reg, lane: usize, b: bool) {
        let r = reg as usize;
        match self.kinds[r] {
            Kind::Bool => {
                self.bits[r].put(lane, b);
                self.boxed[r].unset(lane);
            }
            _ => self.set(reg, lane, Variable::Bool(b)),
        }
    }

    pub(super) fn write_date(&mut self, reg: Reg, lane: usize, d: Date) {
        let r = reg as usize;
        match self.kinds[r] {
            Kind::Date => {
                let at = self.at(reg, lane);
                self.dates[at] = d;
                self.boxed[r].unset(lane);
            }
            _ => self.set(reg, lane, d.variable()),
        }
    }

    #[inline(always)]
    pub(super) fn write(&mut self, reg: Reg, lane: usize, out: Out) {
        match out {
            Out::Num(n) => self.write_num(reg, lane, n),
            Out::Bool(b) => self.write_bool(reg, lane, b),
            Out::Date(d) => self.write_date(reg, lane, d),
            Out::Str(s) => self.set(reg, lane, Variable::String(s)),
            Out::Var(v) => self.set(reg, lane, v),
        }
    }

    #[inline(always)]
    pub(super) fn settle(
        &mut self,
        reg: Reg,
        lane: usize,
        result: Result<impl Into<Out>, impl Into<Fault>>,
    ) {
        match result {
            Ok(value) => self.write(reg, lane, value.into()),
            Err(fault) => self.fault(lane, fault.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lane::LaneProgram;

    #[test]
    fn dictionary_cache_never_copies_or_retains_a_receiver() {
        use crate::functions::{FunctionKind, InternalFunction};
        use crate::lane::builtins::Builtins;

        let shared = Variable::empty_object();
        let mut entry = CachedCall::default();
        for _ in 0..2 {
            let value = entry
                .evaluate(|| Ok(Out::Var(shared.clone())))
                .unwrap()
                .variable();
            assert!(Rc::ptr_eq(
                &value.as_object().unwrap(),
                &shared.as_object().unwrap()
            ));
            assert!(entry.0.is_none());
        }
        let dynamic = Date(None).variable();
        let result = entry.evaluate(|| Ok(Out::Var(dynamic.clone()))).unwrap();
        assert!(matches!(result, Out::Var(Variable::Dynamic(_))));
        assert!(entry.0.is_none());

        let split = FunctionKind::Internal(InternalFunction::Split);
        let builtin = Builtins::of(&split).unwrap();
        let failure = entry.evaluate(|| {
            Err(CallFault::fail(
                &split,
                builtin,
                &[Arg::Var(&dynamic), Arg::Str(",")],
            ))
        });
        assert!(failure.is_err() && entry.0.is_none());
        entry
            .evaluate(|| Ok(Out::Var(Variable::Bool(true))))
            .unwrap();
        let hit = entry.evaluate(|| panic!("missing immutable result"));
        assert!(matches!(hit, Ok(Out::Var(Variable::Bool(true)))));
    }

    #[test]
    fn switching_programs_parks_only_live_caches() {
        let a = LaneProgram::standard("x + 1").unwrap();
        let b = LaneProgram::standard("x > 0").unwrap();
        let mut frame = Frame::<crate::lane::Word>::default();
        for program in [&a, &b, &a] {
            frame.prepare(program.program(), 1);
            assert_eq!(frame.parked.capacity(), 0);
        }
        frame.dicts.push(vec![(3, 5)]);
        frame.prepare(b.program(), 3);
        assert!(frame.dicts.is_empty());
        frame.prepare(a.program(), 1);
        assert_eq!(frame.dicts[0], [(3, 5)]);
        frame.forget();
        assert!(frame.dicts[0].is_empty());
    }

    #[test]
    fn mapped_items_do_not_accumulate_across_blocks() {
        use crate::context::EvaluationContext;
        use crate::lane::{Column, Columns, LaneRunner, Output, Values};
        use serde_json::json;

        let child = Column::new(Values::I64(&[1, 2, 3]));
        let columns = Columns::new(2).column(
            "items",
            Column::new(Values::List {
                offsets: &[0, 2, 3],
                child: (&child).into(),
            }),
        );
        let program = LaneProgram::standard("map(items, # * 2)")
            .unwrap()
            .specialize_columns(&columns)
            .unwrap();
        let mut runner = LaneRunner::new();
        let mut out = Output::new();
        let context = EvaluationContext::default();
        for _ in 0..8 {
            runner.evaluate_columns_into(&program, &context, &columns, &mut out);
            assert_eq!(out.variable(0).unwrap().unwrap().to_value(), json!([2, 4]));
            assert_eq!(out.variable(1).unwrap().unwrap().to_value(), json!([6]));
            assert_eq!(runner.wide[0].items.len(), 3);
        }
    }

    #[test]
    fn full_precision_storage_follows_wide_values_across_frames() {
        let plan = LaneProgram::compile_many(&[("a", "1"), ("b", "2")], false).unwrap();
        let program = plan.program();
        let (a, b) = (program.outputs[0], program.outputs[1]);
        let mut parent = Frame::<Mask>::default();
        let mut child = Frame::<Mask>::default();
        parent.prepare(program, 512);
        parent.fill_num(a, Mask::all(512), Decimal::ONE);
        child.prepare(program, 2);
        child.import(a, 0, &parent, a, 0);
        assert!(parent.nums.is_empty() && child.nums.is_empty());

        parent.put_number(a, 511, Decimal::MAX);
        child.import(a, 1, &parent, a, 511);
        child.copy_typed(b, a, Mask::all(2));
        assert_eq!(child.number(b, 0), Decimal::ONE);
        assert_eq!(child.number(b, 1), Decimal::MAX);

        // Shrink the active width, then write a wide value at the new stride.
        parent.prepare(program, 1);
        parent.fill_num(b, Mask::all(1), Decimal::MIN);
        child.import(a, 0, &parent, b, 0);
        child.copy_typed(b, a, Mask::all(1));
        assert_eq!(child.number(b, 0), Decimal::MIN);
        assert_eq!(child.number(b, 1), Decimal::MAX);
    }

    #[test]
    fn typed_buffers_follow_the_active_program_and_width() {
        let mut f = Frame::<Mask>::default();
        let wide = LaneProgram::standard("x").unwrap();
        let narrow = LaneProgram::standard(&format!(
            "[{}]",
            (0..256)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(",")
        ))
        .unwrap();
        f.prepare(wide.program(), 512);
        assert_eq!(f.regs.len(), 512);
        assert!(
            f.lists.is_empty() && f.dates.is_empty() && f.spans.is_empty() && f.mant.is_empty()
        );
        f.prepare(narrow.program(), 1);
        assert_eq!(narrow.program().regs, 256);
        assert_eq!(f.regs.len(), 512);
        assert_eq!(f.mant.len(), 256);
        f.prepare(narrow.program(), 3);
        assert_eq!(f.mant.len(), 768);
        f.prepare(wide.program(), 512);
        assert_eq!(f.mant.len(), 768);
        assert!(f.lists.is_empty() && f.dates.is_empty() && f.spans.is_empty());
    }
}
