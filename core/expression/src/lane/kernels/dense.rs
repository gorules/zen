use super::{Cell, Decimal, Kernel, Operator, ToPrimitive, A, C};
use crate::lane::{
    runtime::{Domain, Faults},
    Column, Output,
};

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
            Column::Any(_)
            | Column::Refs(_)
            | Column::Overlay(_)
            | Column::Nullable(..)
            | Column::Present(..) => Some(Self::Guarded(c)),
            _ => None,
        }
    }
    pub fn literal(n: Decimal) -> Self {
        if n.scale() == 0 {
            if let Some(i) = n.to_i64() {
                return Self::Integer(i);
            }
        }
        Self::Decimal(n)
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
    // None checks just the physical type. A concrete index additionally
    // checks every presence and validity layer before reading the buffer.
    #[inline(always)]
    fn integer_column(mut c: Column<'a>, row: Option<usize>) -> Option<&'a [i64]> {
        loop {
            c = match c {
                Column::Nullable(inner, valid) | Column::Present(inner, valid)
                    if row.is_none_or(|i| valid.get(i) == Some(&true)) =>
                {
                    *inner
                }
                Column::Overlay(o) if row.is_none_or(|i| o.exception(i).is_none()) => o.base(),
                Column::I64(v) => return Some(v),
                _ => return None,
            }
        }
    }
    fn integer_base(self) -> bool {
        match self {
            Self::Guarded(c) => Self::integer_column(c, None).is_some(),
            _ => self.is_integer(),
        }
    }
    #[inline(always)]
    fn checked_integer(self, i: usize) -> Option<i64> {
        match self {
            Self::Guarded(c) => Some(Self::integer_column(c, Some(i))?[i]),
            _ => Some(self.integer(i)),
        }
    }
    pub fn run(
        op: Operator,
        a: Self,
        b: Self,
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
                        match Kernel::binary(op, &a.cell(i), &b.cell(i)) {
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
                let simple = matches!(kind, A::Add | A::Subtract | A::Multiply);
                if simple && dense && a.is_integer() && b.is_integer() {
                    Self::dense_integer(kind, a, b, n, out, faults);
                } else if dense {
                    Self::dense_decimal(kind, a, b, n, out, faults);
                } else {
                    let mut unsupported = 0;
                    let mut calculate = |i: usize, faults: &mut Faults| {
                        if let (Some(x), Some(y)) = (a.decimal(i), b.decimal(i)) {
                            return Kernel::decimal(kind, x, y)
                                .ok_or_else(|| Self::exception(kind, i, faults));
                        }
                        if kind == A::Add {
                            if let Some(value) = Kernel::concat(&a.cell(i), &b.cell(i)) {
                                return Err(value);
                            }
                        }
                        faults.share(i, &mut unsupported, || {
                            Kernel::unsupported(Kernel::name(kind)).into()
                        });
                        Ok(Decimal::ZERO)
                    };
                    if simple && a.integer_base() && b.integer_base() {
                        out.collect_integers(n, |i| {
                            if !domain.active(i) || faults.failed(i) {
                                return Ok(0);
                            }
                            if let (Some(x), Some(y)) = (a.checked_integer(i), b.checked_integer(i))
                            {
                                if let Some(v) = Self::checked(kind, x, y) {
                                    return Ok(v);
                                }
                            }
                            match calculate(i, faults) {
                                Ok(_) if faults.failed(i) => Ok(0),
                                Ok(v) => Err(Cell::Number(v)),
                                Err(v) => Err(v),
                            }
                        })
                    } else {
                        out.collect_decimals(n, |i| {
                            if !domain.active(i) || faults.failed(i) {
                                return Ok(Decimal::ZERO);
                            }
                            calculate(i, faults)
                        })
                    }
                }
            }
            _ => return false,
        }
        true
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
                out.collect_decimals(n, |i| {
                    let x = a.number(i);
                    let y = b.number(i);
                    Kernel::decimal($op, x, y).ok_or_else(|| Self::exception($op, i, faults))
                })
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

    fn dense_integer(kind: A, a: Self, b: Self, n: usize, out: &mut Output, faults: &mut Faults) {
        let dst = out.integer_slice(n);
        let exact = |v| match v {
            Self::Integers(values) => Self::Integers(&values[..n]),
            other => other,
        };
        let overflow = match (exact(a), exact(b)) {
            (Self::Integers(x), Self::Integers(y)) => Self::fill(kind, dst, |i| x[i], |i| y[i]),
            (Self::Integers(x), Self::Integer(y)) => Self::fill(kind, dst, |i| x[i], |_| y),
            (Self::Integer(x), Self::Integers(y)) => Self::fill(kind, dst, |_| x, |i| y[i]),
            (Self::Integer(x), Self::Integer(y)) => Self::fill(kind, dst, |_| x, |_| y),
            _ => unreachable!(),
        };
        if overflow {
            for i in 0..n {
                let (x, y) = (a.integer(i), b.integer(i));
                if Self::checked(kind, x, y).is_none() {
                    let v = Kernel::math(kind, x.into(), y.into()).unwrap_or_else(|e| {
                        faults.set(i, e);
                        Cell::Missing
                    });
                    out.replace(i, v)
                }
            }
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
