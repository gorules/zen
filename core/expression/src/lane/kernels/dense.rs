use super::{Cell, Decimal, Kernel, Operator, Timezone, A, C};
use crate::lane::{
    runtime::{Domain, Faults},
    Column, Output,
};
use zen_types::view::rows::ByRow;

/// Lengths are checked at binding. Guarded inputs make no promise about
/// the type or validity of any particular row.
#[derive(Copy, Clone)]
pub(in crate::lane) enum Numbers<'a> {
    Integers(&'a [i64]),
    Decimals(&'a [Decimal]),
    Integer(i64),
    Decimal(Decimal),
    Guarded(Column<'a>),
}
impl<'a> Numbers<'a> {
    pub fn column(c: Column<'a>) -> Option<Self> {
        match c {
            Column::I64(v) => Some(Self::Integers(v)),
            Column::Decimal(v) => Some(Self::Decimals(v)),
            Column::Dictionary(_, v) => Self::column(*v).map(|_| Self::Guarded(c)),
            Column::Any(_)
            | Column::Refs(_)
            | Column::Overlay(_)
            | Column::Nullable(..)
            | Column::Present(..) => Some(Self::Guarded(c)),
            Column::Bool(_) | Column::Text(_) | Column::Utf8(..) => None,
            Column::Struct(_) | Column::Patched(_) | Column::Computed(..) => None,
            Column::List(..) | Column::Groups(..) => None,
            Column::Native(_) | Column::Json(_) => None,
        }
    }
    pub fn literal(n: Decimal) -> Self {
        Output::exact(n)
            .map(Self::Integer)
            .unwrap_or(Self::Decimal(n))
    }
    #[inline(always)]
    fn number(self, i: usize) -> Decimal {
        match self {
            Self::Integers(v) => v[i].into(),
            Self::Integer(n) => n.into(),
            Self::Decimals(v) => v[i],
            Self::Decimal(n) => n,
            Self::Guarded(_) => unreachable!(),
        }
    }
    #[inline(always)]
    fn decimal(self, i: usize) -> Option<Decimal> {
        match self {
            Self::Guarded(Column::Any(v)) => v[i].as_number(),
            Self::Guarded(Column::Refs(v)) => v[i].number(),
            Self::Guarded(c) => c.at(i).number(),
            _ => Some(self.number(i)),
        }
    }
    fn cell(self, i: usize) -> Cell<'a> {
        match self {
            Self::Guarded(c) => c.at(i),
            _ => Cell::Number(self.number(i)),
        }
    }
    pub fn is_integer(self) -> bool {
        matches!(self, Self::Integers(_) | Self::Integer(_))
    }
    pub fn integer(self, i: usize) -> i64 {
        match self {
            Self::Integers(v) => v[i],
            Self::Integer(n) => n,
            _ => unreachable!(),
        }
    }
    pub fn integer_base(self) -> bool {
        let Self::Guarded(mut c) = self else {
            return self.is_integer();
        };
        loop {
            c = match c {
                Column::Nullable(inner, _) | Column::Present(inner, _) => *inner,
                Column::Dictionary(_, entries) => *entries,
                Column::Overlay(o) => o.base(),
                _ => return matches!(c, Column::I64(_) | Column::Any(_) | Column::Refs(_)),
            }
        }
    }
    #[inline(always)]
    pub fn checked_integer(self, i: usize) -> Option<i64> {
        if self.is_integer() {
            return Some(self.integer(i));
        }
        self.decimal(i).and_then(Output::exact)
    }
    // Only initialized integer buffers can ignore the masks during pure
    // arithmetic. Repair exceptional cells before their result is consumed.
    fn physical(self) -> Option<Self> {
        match self {
            Self::Integer(_) | Self::Integers(_) => Some(self),
            Self::Guarded(c) => {
                let base = match c {
                    Column::Nullable(inner, _) | Column::Present(inner, _) => *inner,
                    Column::Overlay(o) => o.base(),
                    _ => return None,
                };
                match base {
                    Column::I64(v) => Some(Self::Integers(v)),
                    _ => None,
                }
            }
            _ => None,
        }
    }
    fn exceptional(self, i: usize) -> bool {
        match self {
            Self::Guarded(Column::Nullable(_, bits) | Column::Present(_, bits)) => {
                bits.get(i) != Some(&true)
            }
            Self::Guarded(Column::Overlay(o)) => o.exception(i).is_some(),
            _ => false,
        }
    }
    fn visit_exceptions(self, n: usize, mut visit: impl FnMut(usize)) {
        match self {
            Self::Guarded(Column::Nullable(_, bits) | Column::Present(_, bits)) => {
                let valid = &bits[..bits.len().min(n)];
                for (chunk, part) in valid.chunks(16).enumerate() {
                    if part == [true; 16] {
                        continue;
                    }
                    for (j, &ok) in part.iter().enumerate() {
                        if !ok {
                            visit(chunk * 16 + j)
                        }
                    }
                }
                (valid.len()..n).for_each(visit);
            }
            Self::Guarded(Column::Overlay(o)) => {
                o.exception_rows().take_while(|&i| i < n).for_each(visit)
            }
            _ => {}
        }
    }
    /// None if it takes a wider number. The halves cannot overflow on their
    /// own, which leaves both sums free of branches.
    pub fn integer_total(values: &[i64]) -> Option<i64> {
        let (high, low) = values.iter().fold((0i64, 0u64), |(high, low), v| {
            (high + (v >> 32), low + (*v as u32) as u64)
        });
        i64::try_from((i128::from(high) << 32) + i128::from(low)).ok()
    }
    /// The same digits as adding one at a time, where zeros do not count. None
    /// if a step could be zero or not fit, so that its scale would matter.
    pub fn decimal_total(values: &[Decimal]) -> Option<Decimal> {
        const LIFT: [i128; 8] = [1, 10, 100, 1_000, 10_000, 100_000, 1_000_000, 10_000_000];
        let (mut low, mut high, mut positive) = (u32::MAX, 0, true);
        for v in values.iter().filter(|v| !v.is_zero()) {
            low = low.min(v.scale());
            high = high.max(v.scale());
            positive &= v.is_sign_positive() && v.mantissa() <= i64::MAX.into()
        }
        if !positive || high.checked_sub(low)? as usize >= LIFT.len() {
            return None;
        }
        let lifted = |v: &Decimal| v.mantissa() * LIFT[high.saturating_sub(v.scale()) as usize % 8];
        Decimal::try_from_i128_with_scale(values.iter().map(lifted).sum(), high).ok()
    }
    /// The sum of some rows, unless they have to be added one at a time.
    pub fn total(self, rows: std::ops::Range<usize>) -> Option<Decimal> {
        match self {
            Self::Integers(v) => Self::integer_total(&v[rows]).map(Decimal::from),
            Self::Decimals(v) => Self::decimal_total(&v[rows]),
            _ => None,
        }
    }
    pub fn run(
        op: Operator,
        a: Self,
        b: Self,
        zone: Timezone,
        domain: Domain,
        out: &mut Output,
        faults: &mut Faults,
    ) -> bool {
        let n = domain.len;
        let dense = domain.mask.is_none()
            && faults.is_empty()
            && !matches!(a, Self::Guarded(_))
            && !matches!(b, Self::Guarded(_));
        match op {
            Operator::Comparison(C::In | C::NotIn) => return false,
            Operator::Comparison(c) => {
                let dst = out.booleans();
                if dense && a.is_integer() && b.is_integer() {
                    dst.extend((0..n).map(|i| Kernel::compare(c, a.integer(i).cmp(&b.integer(i)))));
                } else {
                    dst.extend((0..n).map(|i| {
                        if !dense && (!domain.active(i) || faults.failed(i)) {
                            return false;
                        }
                        if let (Some(x), Some(y)) = (a.decimal(i), b.decimal(i)) {
                            return Kernel::compare(c, x.cmp(&y));
                        }
                        match Kernel::binary(op, &a.cell(i), &b.cell(i), zone) {
                            Ok(Cell::Bool(v)) => v,
                            Err(e) => {
                                faults.set(i, e);
                                false
                            }
                            _ => unreachable!(),
                        }
                    }));
                }
            }
            Operator::Arithmetic(kind) => {
                if matches!(kind, A::Add | A::Subtract | A::Multiply)
                    && a.integer_base()
                    && b.integer_base()
                {
                    Self::integers(kind, a, b, domain, out, faults)
                } else if dense {
                    Self::dense_decimal(kind, a, b, n, out, faults);
                } else {
                    let mut unsupported = 0;
                    out.collect_decimals(n, |i| {
                        if !domain.active(i) || faults.failed(i) {
                            return Ok(Decimal::ZERO);
                        }
                        Self::guarded(kind, a, b, i, faults, &mut unsupported)
                    })
                }
            }
            _ => return false,
        }
        true
    }
    #[inline]
    fn guarded<'v>(
        kind: A,
        a: Self,
        b: Self,
        i: usize,
        faults: &mut Faults,
        unsupported: &mut usize,
    ) -> Result<Decimal, Cell<'v>> {
        if let (Some(x), Some(y)) = (a.decimal(i), b.decimal(i)) {
            return Kernel::decimal(kind, x, y).ok_or_else(|| Self::exception(kind, i, faults));
        }
        if kind == A::Add {
            if let Some(value) = Kernel::concat(&a.cell(i), &b.cell(i)) {
                return Err(value);
            }
        }
        faults.share(i, unsupported, || {
            Kernel::unsupported(Kernel::name(kind)).into()
        });
        Err(Cell::Missing)
    }
    #[cold]
    fn exception<'v>(kind: A, i: usize, faults: &mut Faults) -> Cell<'v> {
        Kernel::arithmetic_exception(kind).unwrap_or_else(|e| {
            faults.set(i, e);
            Cell::Missing
        })
    }
    fn checked(kind: A, x: i64, y: i64) -> Option<i64> {
        match kind {
            A::Add => x.checked_add(y),
            A::Subtract => x.checked_sub(y),
            A::Multiply => x.checked_mul(y),
            _ => unreachable!(),
        }
    }

    // Dispatch outside the slice loop. The checked operations are shared
    // with scalar and guarded rows, including division by zero.
    fn dense_decimal(kind: A, a: Self, b: Self, n: usize, out: &mut Output, faults: &mut Faults) {
        macro_rules! fill {
            ($op:expr) => {
                out.collect_checked_decimals(
                    n,
                    |i| Kernel::decimal($op, a.number(i), b.number(i)),
                    |i| Self::exception($op, i, faults),
                )
            };
        }
        match kind {
            A::Add => fill!(A::Add),
            A::Subtract => fill!(A::Subtract),
            A::Multiply => fill!(A::Multiply),
            A::Divide => fill!(A::Divide),
            A::Modulus => fill!(A::Modulus),
            A::Power => fill!(A::Power),
        }
    }

    fn integers(kind: A, a: Self, b: Self, domain: Domain, out: &mut Output, faults: &mut Faults) {
        let n = domain.len;
        let mut unsupported = 0;
        let mut fallback =
            |i, faults: &mut Faults| match Self::guarded(kind, a, b, i, faults, &mut unsupported) {
                Ok(n) => Cell::Number(n),
                Err(other) => other,
            };
        if let (None, true, Some(x), Some(y)) =
            (domain.mask, faults.is_empty(), a.physical(), b.physical())
        {
            let overflow = Self::dense_integer(kind, x, y, out.integer_slice(n));
            let mut repair = |i| {
                if domain.active(i) && !faults.failed(i) {
                    let value = fallback(i, faults);
                    if !faults.failed(i) {
                        out.replace(i, value)
                    }
                }
            };
            if overflow {
                for i in 0..n {
                    if Self::checked(kind, x.integer(i), y.integer(i)).is_none()
                        && !a.exceptional(i)
                        && !b.exceptional(i)
                    {
                        repair(i)
                    }
                }
            }
            a.visit_exceptions(n, &mut repair);
            b.visit_exceptions(n, |i| {
                if !a.exceptional(i) {
                    repair(i)
                }
            });
        } else {
            out.collect_integers(n, |i| {
                if !domain.active(i) || faults.failed(i) {
                    return Ok(0);
                }
                if let (Some(x), Some(y)) = (a.checked_integer(i), b.checked_integer(i)) {
                    if let Some(v) = Self::checked(kind, x, y) {
                        return Ok(v);
                    }
                }
                let result = fallback(i, faults);
                if faults.failed(i) {
                    Ok(0)
                } else {
                    Err(result)
                }
            })
        }
    }
    fn dense_integer(kind: A, a: Self, b: Self, dst: &mut [i64]) -> bool {
        let n = dst.len();
        let exact = |v| match v {
            Self::Integers(values) => Self::Integers(&values[..n]),
            other => other,
        };
        match (exact(a), exact(b)) {
            (Self::Integers(x), Self::Integers(y)) => Self::fill(kind, dst, |i| x[i], |i| y[i]),
            (Self::Integers(x), Self::Integer(y)) => Self::fill(kind, dst, |i| x[i], |_| y),
            (Self::Integer(x), Self::Integers(y)) => Self::fill(kind, dst, |_| x, |i| y[i]),
            (Self::Integer(x), Self::Integer(y)) => Self::fill(kind, dst, |_| x, |_| y),
            _ => unreachable!(),
        }
    }
    // Only the sign bit matters. OR reduction keeps the loop branch-free.
    // Widen overflowing rows using the original operands after the pass.
    #[inline(always)]
    fn fill(kind: A, dst: &mut [i64], a: impl Fn(usize) -> i64, b: impl Fn(usize) -> i64) -> bool {
        let mut overflow = 0i64;
        match kind {
            A::Add => {
                for (i, d) in dst.iter_mut().enumerate() {
                    let (x, y) = (a(i), b(i));
                    *d = x.wrapping_add(y);
                    overflow |= (x ^ *d) & (y ^ *d);
                }
            }
            A::Subtract => {
                for (i, d) in dst.iter_mut().enumerate() {
                    let (x, y) = (a(i), b(i));
                    *d = x.wrapping_sub(y);
                    overflow |= (x ^ y) & (x ^ *d);
                }
            }
            A::Multiply => {
                for (i, d) in dst.iter_mut().enumerate() {
                    let (v, bad) = a(i).overflowing_mul(b(i));
                    *d = v;
                    overflow |= -(bad as i64);
                }
            }
            _ => unreachable!(),
        }
        overflow < 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn totals_equal_adding_one_at_a_time() {
        let mut state = 7u64;
        let mut random = |n: u64| {
            state = state
                .wrapping_mul(0x5851F42D4C957F2D)
                .wrapping_add(0x14057B7EF767814F);
            (state >> 33) % n
        };
        let (mut whole, mut fast) = (0, 0);
        for _ in 0..20_000 {
            let (odd, n) = (random(4) == 0, random(9) as usize);
            let values: Vec<_> = (0..n)
                .map(|_| {
                    let sign = if odd && random(5) == 0 { -1 } else { 1 };
                    let digits = [3, 1_000, 1 << 31, 1 << 31][random(4) as usize];
                    let wide = if odd { random(1 << 31) as i64 + 1 } else { 1 };
                    let scale = random(if odd { 12 } else { 4 }) as u32;
                    Decimal::new(sign * random(digits) as i64 * wide, scale)
                })
                .collect();
            let sum = values.iter().fold(Decimal::ZERO, |a, b| a + b);
            if let Some(total) = Numbers::decimal_total(&values) {
                assert_eq!(total.to_string(), sum.to_string(), "{values:?}");
                fast += 1
            }
            let edge = [i64::MAX, i64::MIN, -1, 0, 1][random(5) as usize];
            let mut values: Vec<_> = (0..n).map(|_| random(1 << 31) as i64 - (1 << 30)).collect();
            values.extend((random(3) == 0).then_some(edge));
            let sum: i128 = values.iter().map(|&v| i128::from(v)).sum();
            assert_eq!(Numbers::integer_total(&values), sum.try_into().ok());
            whole += 1
        }
        assert!(fast > whole / 2)
    }
}
