use super::*;
use rust_decimal::{prelude::ToPrimitive, Decimal};

/// An address with a set of ordered alternatives. A failed key extraction
/// falls back to the ordered evaluator, which owns errors and dynamic values.
pub(in crate::compiled) struct Dispatch {
    pub source: Slot,
    pub root: Slot,
    pub field: Option<Slot>,
    pub residual: Vec<usize>,
    pub direct: Option<Direct>,
    pub keys: Keys,
    pub ranges: Intervals,
    pub traceable: bool,
}
pub(in crate::compiled) enum Direct {
    Branches,
    Constants,
    Common,
}

#[derive(Default)]
pub(in crate::compiled) struct Keys {
    dense: Vec<Vec<usize>>,
    offset: i64,
    numbers: HashMap<Decimal, Vec<usize>>,
    strings: HashMap<String, Vec<usize>>,
    nulls: Vec<usize>,
    flags: [Vec<usize>; 2],
}
impl Keys {
    fn insert(&mut self, v: &Variable, index: usize) -> bool {
        match v {
            Variable::Null => &mut self.nulls,
            Variable::Bool(b) => &mut self.flags[*b as usize],
            Variable::Number(n) => self.numbers.entry(*n).or_default(),
            Variable::String(s) => self.strings.entry(s.to_string()).or_default(),
            _ => return false,
        }
        .push(index);
        true
    }
    fn pack(&mut self) {
        let Some((&min, &max)) = self.numbers.keys().min().zip(self.numbers.keys().max()) else {
            return;
        };
        if self.numbers.keys().any(|n| !n.fract().is_zero()) {
            return;
        }
        let Some((lo, hi)) = min.to_i64().zip(max.to_i64()) else {
            return;
        };
        if lo.abs_diff(hi) > self.numbers.len() as u64 * 2 {
            return;
        }
        self.offset = lo;
        self.dense.resize_with((hi - lo) as usize + 1, Vec::new);
        for (n, group) in std::mem::take(&mut self.numbers) {
            self.dense[(n.to_i64().expect("dense integer key") - lo) as usize] = group
        }
    }
    pub fn integer(&self, n: i64) -> &[usize] {
        if self.dense.is_empty() {
            return self
                .numbers
                .get(&Decimal::from(n))
                .map_or(&[], Vec::as_slice);
        }
        n.checked_sub(self.offset)
            .and_then(|i| usize::try_from(i).ok())
            .and_then(|i| self.dense.get(i))
            .map_or(&[], Vec::as_slice)
    }
    pub fn find(&self, v: &Cell<'_>) -> Option<&[usize]> {
        Some(match v {
            Cell::Number(n) if self.dense.is_empty() => {
                self.numbers.get(n).map_or(&[][..], Vec::as_slice)
            }
            Cell::Number(n) if n.fract().is_zero() => {
                n.to_i64().map_or(&[][..], |i| self.integer(i))
            }
            Cell::Bool(b) => &self.flags[*b as usize],
            Cell::Missing | Cell::Null => &self.nulls,
            Cell::Owned(Variable::Dynamic(_)) => return None,
            _ => v
                .text()
                .and_then(|t| self.strings.get(t))
                .map_or(&[][..], Vec::as_slice),
        })
    }
}

impl Compiler {
    /// Recognize a common leading equality *after* lowering all four switch
    /// forms. Leave later tests and non-equality alternatives in source order.
    pub(super) fn optimize(&self, op: &mut Op) {
        let Op::Switch(s) = op else { return };
        if s.cases.is_empty() || s.reference.is_some() {
            return;
        }
        let field = s.inputs.first().filter(|input| input.source.is_some());
        let projection = if let Some(input) = field {
            let Some(e) = &input.source else { return };
            let Some(slot) = e.projection else { return };
            if e.uses_local || e.environment.is_some() {
                return;
            }
            Some((
                slot,
                e.linked.as_ref().expect("linked projection")[Slot::ROOT],
            ))
        } else {
            None
        };
        enum Pattern<'v> {
            Exact(&'v Variable),
            Range(lane::DecimalRange),
        }
        let pattern = |e: &Expr| {
            if e.environment.is_some() {
                return None;
            }
            let map = e.linked.as_ref().ok()?;
            let program = self.code[e.id.0].as_ref().ok()?;
            let (slot, v) = if let Some((slot, v)) = program.equality() {
                (slot, Pattern::Exact(v))
            } else {
                let (slot, range) = program.numeric_range()?;
                (slot, Pattern::Range(range))
            };
            if let Some(f) = field {
                if map[slot] != f.slot {
                    return None;
                }
            } else if e.uses_local {
                return None;
            }
            Some((projection.unwrap_or((map[slot], map[Slot::ROOT])), v))
        };
        let Some(((source, root), _)) = s
            .cases
            .iter()
            .find_map(|case| case.tests.first()?.as_ref().and_then(pattern))
        else {
            return;
        };
        let mut ranges = vec![];
        let mut keys = Keys::default();
        let mut residual = Vec::new();
        let mut simple = true;
        let mut constants = true;
        let mut common = true;
        let first = s.cases[0]
            .values
            .first()
            .and_then(Option::as_ref)
            .map(|e| e.id);
        let count = s.cases.len();
        for (index, case) in s.cases.iter_mut().enumerate() {
            if case
                .tests
                .iter()
                .chain(&case.values)
                .flatten()
                .any(Expr::ordered)
            {
                return;
            }
            case.keyed = case
                .tests
                .first()
                .and_then(Option::as_ref)
                .and_then(pattern)
                .is_some_and(|(pair, value)| {
                    pair == (source, root)
                        && match value {
                            Pattern::Exact(v) => keys.insert(v, index),
                            Pattern::Range(range) => {
                                ranges.push((range, index));
                                true
                            }
                        }
                });
            if !case.keyed {
                residual.push(index);
                simple &= index + 1 == count && case.tests.iter().all(Option::is_none)
            }
            simple &= case.tests.iter().skip(1).all(Option::is_none);
            if let Some(e) = case.values.first().and_then(Option::as_ref) {
                constants &= self.code[e.id.0]
                    .as_ref()
                    .is_ok_and(|p| p.literal().is_some());
                common &= Some(e.id) == first
                    && !e.uses_local
                    && e.environment.is_none()
                    && e.linked.is_ok()
            } else {
                constants = false;
                common = false
            }
        }
        if count == residual.len()
            || s.inputs
                .iter()
                .filter_map(|f| f.source.as_ref())
                .any(Expr::ordered)
        {
            return;
        }
        keys.pack();
        let direct = if !simple {
            None
        } else if matches!(s.mode, Mode::Route | Mode::Routes) {
            Some(Direct::Branches)
        } else if s.outputs.len() == 1 && !s.outputs[0].collect && s.mode != Mode::Collect {
            if constants {
                Some(Direct::Constants)
            } else if common {
                Some(Direct::Common)
            } else {
                None
            }
        } else {
            None
        };
        s.dispatch = Some(Box::new(Dispatch {
            source,
            root,
            field: field.map(|f| f.slot),
            traceable: s
                .cases
                .iter()
                .all(|c| c.tests.iter().skip(1).all(Option::is_none))
                && residual
                    .iter()
                    .all(|&i| s.cases[i].tests.iter().all(Option::is_none)),
            residual,
            ranges: Intervals::build(ranges),
            keys,
            direct,
        }));
    }
}

/// Rank exact endpoints at odd positions, with even positions for gaps.
/// A covering interval is stored in at most two nodes at each tree level.
/// This avoids expanding overlapping ranges into per-gap candidate lists.
#[derive(Default)]
pub(in crate::compiled) struct Intervals {
    bounds: Vec<Decimal>,
    tree: Vec<Vec<usize>>,
    small: Vec<(lane::DecimalRange, usize)>,
}
impl Intervals {
    fn build(ranges: Vec<(lane::DecimalRange, usize)>) -> Self {
        use std::ops::Bound::*;
        if ranges.len() <= 4 {
            return Self {
                small: ranges,
                ..Self::default()
            };
        }
        let mut bounds: Vec<_> = ranges
            .iter()
            .flat_map(|&((l, r), _)| [l, r])
            .filter_map(|b| match b {
                Included(v) | Excluded(v) => Some(v),
                Unbounded => None,
            })
            .collect();
        bounds.sort_unstable();
        bounds.dedup();
        let size = (bounds.len() * 2 + 1).next_power_of_two();
        let mut tree = vec![Vec::new(); size * 2];
        let rank = |n| size + 2 * bounds.binary_search(&n).expect("compiled endpoint") + 1;
        for ((lo, hi), i) in ranges {
            let mut l = match lo {
                Unbounded => size,
                Included(v) => rank(v),
                Excluded(v) => rank(v) + 1,
            };
            let mut r = match hi {
                Unbounded => size * 2,
                Included(v) => rank(v) + 1,
                Excluded(v) => rank(v),
            };
            while l < r {
                if l & 1 != 0 {
                    tree[l].push(i);
                    l += 1
                }
                if r & 1 != 0 {
                    r -= 1;
                    tree[r].push(i)
                }
                l /= 2;
                r /= 2;
            }
        }
        Self {
            bounds,
            tree,
            small: vec![],
        }
    }
    pub fn is_empty(&self) -> bool {
        self.small.is_empty() && self.tree.is_empty()
    }
    pub fn find(&self, n: Decimal, first: bool, out: &mut smallvec::SmallVec<[usize; 4]>) {
        use std::ops::RangeBounds;
        if self.tree.is_empty() {
            for &(range, i) in &self.small {
                if range.contains(&n) {
                    out.push(i);
                    if first {
                        break;
                    }
                }
            }
            return;
        }
        let rank = match self.bounds.binary_search(&n) {
            Ok(k) => 2 * k + 1,
            Err(k) => 2 * k,
        };
        let mut cursor = self.tree.len() / 2 + rank;
        while cursor != 0 {
            let bucket = &self.tree[cursor];
            if first {
                if let Some(&i) = bucket.first() {
                    out.push(i)
                }
            } else {
                out.extend_from_slice(bucket)
            }
            cursor /= 2;
        }
    }
}
