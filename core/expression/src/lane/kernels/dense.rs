use super::{Decimal, Kernel, Operator, ToPrimitive, A, C};
use crate::lane::{Column, Output};

/// Dense operands have already passed length and validity checks. A scalar
/// literal is broadcast without creating a constant column.
#[derive(Copy, Clone)]
pub(in crate::lane) enum Numbers<'a> {
    Integers(&'a [i64]),
    Decimals(&'a [Decimal]),
    Integer(i64),
    Decimal(Decimal),
}
impl<'a> Numbers<'a> {
    pub fn column(c: Column<'a>) -> Option<Self> {
        match c {
            Column::I64(v) => Some(Self::Integers(v)),
            Column::Decimal(v) => Some(Self::Decimals(v)),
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
    fn decimal(self, i: usize) -> Decimal {
        match self {
            Self::Integers(v) => v[i].into(),
            Self::Integer(n) => n.into(),
            Self::Decimals(v) => v[i],
            Self::Decimal(n) => n,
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

    /// Only retry pure machine arithmetic when a wider representation is
    /// needed. No operand, builtin or expression is evaluated again.
    pub fn run(
        op: Operator,
        a: Self,
        b: Self,
        n: usize,
        out: &mut Output,
        mask: Option<(&[bool], bool)>,
    ) -> bool {
        let ints = a.is_integer() && b.is_integer();
        if let Operator::Comparison(c) = op {
            if matches!(c, C::In | C::NotIn) {
                return false;
            }
            let dst = out.booleans();
            if ints {
                dst.extend((0..n).map(|i| Kernel::compare(c, a.integer(i).cmp(&b.integer(i)))));
            } else {
                dst.extend((0..n).map(|i| Kernel::compare(c, a.decimal(i).cmp(&b.decimal(i)))));
            }
            return true;
        }
        let Operator::Arithmetic(kind) = op else {
            return false;
        };
        macro_rules! checked {
            ($dst:expr,$get:ident,$zero:expr,$method:ident) => {{
                let dst = $dst;
                dst.reserve(n);
                for i in 0..n {
                    if mask.is_some_and(|(flags, active)| flags[i] != active) {
                        dst.push($zero);
                        continue;
                    }
                    let Some(v) = a.$get(i).$method(b.$get(i)) else {
                        break;
                    };
                    dst.push(v);
                }
                dst.len() == n
            }};
        }
        macro_rules! arithmetic {
            ($method:ident) => {
                (ints && checked!(out.integers(), integer, 0, $method))
                    || checked!(out.decimals(), decimal, Decimal::ZERO, $method)
            };
        }
        match kind {
            A::Add => arithmetic!(checked_add),
            A::Subtract => arithmetic!(checked_sub),
            A::Multiply => arithmetic!(checked_mul),
            A::Divide => checked!(out.decimals(), decimal, Decimal::ZERO, checked_div),
            A::Modulus => checked!(out.decimals(), decimal, Decimal::ZERO, checked_rem),
            A::Power => false,
        }
    }
}
