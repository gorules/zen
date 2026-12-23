use super::{Test, ValueRef as Cell};
use crate::context::Timezone;
use crate::lexer::{ArithmeticOperator as A, Bracket, ComparisonOperator as C, Operator};
use crate::vm::{
    date::DynamicVariableExt,
    interval::{VmInterval, VmIntervalData as Endpoint},
    VMError, VmDate,
};
use crate::Variable as V;
use rust_decimal::{
    prelude::{FromPrimitive, ToPrimitive},
    Decimal, MathematicalOps,
};
use std::cmp::Ordering;
use std::ops::Bound;
use std::rc::Rc;
mod dense;
pub(super) use dense::Numbers;

pub(super) type Result<T> = std::result::Result<T, VMError>;
pub(super) struct Kernel;
impl Kernel {
    #[cold]
    pub fn error(op: &str, msg: impl Into<String>) -> VMError {
        VMError::OpcodeErr {
            opcode: op.to_owned(),
            message: msg.into(),
        }
    }
    #[cold]
    pub fn unsupported(op: &str) -> VMError {
        Self::error(op, "Unsupported type")
    }

    pub fn boolean(v: &Cell, op: &str) -> Result<bool> {
        if let Cell::Bool(b) = v {
            Ok(*b)
        } else {
            Err(Self::unsupported(op))
        }
    }
    pub fn fetch<'a>(v: &Cell<'a>, key: &Cell) -> Result<Cell<'a>> {
        if let Some(k) = Self::textual(key) {
            return Ok(v.field(k));
        }
        if let Cell::Number(n) = key {
            if v.list_len().is_some() || Self::textual(v).is_some() {
                let i = n
                    .to_usize()
                    .ok_or_else(|| Self::error("Fetch", "Failed to convert to usize"))?;
                return Ok(v.element(i));
            }
        }
        Ok(Cell::Null)
    }
    fn textual<'b>(v: &'b Cell<'_>) -> Option<&'b str> {
        match v {
            Cell::Owned(v) => v.as_str(),
            _ => v.text(),
        }
    }
    pub fn slice<'a>(v: &Cell<'a>, from: &Cell, to: &Cell) -> Result<Cell<'a>> {
        let (Some(a), Some(b)) = (from.number(), to.number()) else {
            return Err(Self::unsupported("Slice"));
        };
        let start = a
            .to_usize()
            .ok_or_else(|| Self::error("Slice", "Failed to get range from"))?;
        let end = b
            .to_usize()
            .ok_or_else(|| Self::error("Slice", "Failed to get range to"))?;
        let err = || Self::error("Slice", "Index out of range");
        if let Some(s) = Self::textual(v) {
            return Ok(V::String(s.get(start..=end).ok_or_else(err)?.into()).into());
        }
        let size = v.list_len().ok_or_else(|| Self::unsupported("Slice"))?;
        let stop = end
            .checked_add(1)
            .filter(|n| *n <= size && *n >= start)
            .ok_or_else(err)?;
        Ok(V::from_array((start..stop).map(|i| v.element(i).materialize()).collect()).into())
    }
    pub fn interval<'a>(
        left_bracket: Bracket,
        right_bracket: Bracket,
        a: &Cell,
        b: &Cell,
    ) -> Result<Cell<'a>> {
        let (left, right) = match (a, b) {
            (Cell::Number(x), Cell::Number(y)) => (Endpoint::Number(*x), Endpoint::Number(*y)),
            (Cell::Owned(V::Dynamic(x)), Cell::Owned(V::Dynamic(y))) => {
                let date = |v: &(dyn crate::variable::DynamicVariable + 'static)| {
                    v.as_date()
                        .cloned()
                        .map(Endpoint::Date)
                        .ok_or_else(|| Self::unsupported("Interval"))
                };
                (date(x.as_ref())?, date(y.as_ref())?)
            }
            _ => return Err(Self::unsupported("Interval")),
        };
        Ok(V::Dynamic(Rc::new(VmInterval {
            left_bracket,
            right_bracket,
            left,
            right,
        }))
        .into())
    }
    pub fn within<'a>(op: Operator, v: &Cell, test: &Test, zone: Timezone) -> Result<Cell<'a>> {
        if let Some(found) = test.check(v) {
            return Ok(Cell::Bool(found ^ (op == Operator::Comparison(C::NotIn))));
        }
        let members = match test {
            Test::OneOf(items) => {
                let items = items.iter().map(|item| item.cell().materialize());
                V::from_array(items.collect()).into()
            }
            Test::Range((lo, hi)) => {
                let end = |bound: &Bound<Decimal>, open, closed| match bound {
                    Bound::Excluded(n) => (open, Cell::Number(*n)),
                    Bound::Included(n) => (closed, Cell::Number(*n)),
                    Bound::Unbounded => unreachable!(),
                };
                let (left, lo) = end(lo, Bracket::LeftParenthesis, Bracket::LeftSquareBracket);
                let (right, hi) = end(hi, Bracket::RightParenthesis, Bracket::RightSquareBracket);
                Self::interval(left, right, &lo, &hi)?
            }
            _ => unreachable!(),
        };
        Self::binary(op, v, &members, zone)
    }
    pub fn binary<'a>(op: Operator, a: &Cell, b: &Cell, zone: Timezone) -> Result<Cell<'a>> {
        match op {
            Operator::Comparison(C::Equal | C::NotEqual) => Ok(Cell::Bool(
                Self::equal(a, b, zone) ^ (op == Operator::Comparison(C::NotEqual)),
            )),
            Operator::Comparison(C::In | C::NotIn) => Ok(Cell::Bool(
                Self::includes(a, b, zone)? ^ (op == Operator::Comparison(C::NotIn)),
            )),
            Operator::Comparison(c) => {
                let order = match (a, b) {
                    (Cell::Number(x), Cell::Number(y)) => x.cmp(y),
                    (Cell::Owned(V::Dynamic(x)), Cell::Owned(V::Dynamic(y))) => {
                        let (Some(x), Some(y)) = (x.as_date(), y.as_date()) else {
                            return Err(Self::unsupported("Compare"));
                        };
                        x.cmp(y)
                    }
                    (Cell::Owned(V::Dynamic(_)), _) | (_, Cell::Owned(V::Dynamic(_))) => {
                        let date = |v: &Cell| {
                            VmDate::coerce(&v.materialize(), zone)
                                .filter(VmDate::is_valid)
                                .ok_or_else(|| Self::unsupported("Compare"))
                        };
                        date(a)?.cmp(&date(b)?)
                    }
                    _ => return Err(Self::unsupported("Compare")),
                };
                Ok(Cell::Bool(Self::compare(c, order)))
            }
            Operator::Arithmetic(kind) => {
                if let (Cell::Number(x), Cell::Number(y)) = (a, b) {
                    return Self::math(kind, *x, *y);
                }
                if kind == A::Add {
                    if let Some(value) = Self::concat(a, b) {
                        return Ok(value);
                    }
                }
                Err(Self::unsupported(Self::name(kind)))
            }
            _ => unreachable!(),
        }
    }
    fn concat<'a>(a: &Cell, b: &Cell) -> Option<Cell<'a>> {
        let (x, y) = (Self::textual(a)?, Self::textual(b)?);
        let mut s = String::with_capacity(x.len() + y.len());
        s.push_str(x);
        s.push_str(y);
        Some(V::String(s.into()).into())
    }
    pub fn compare(c: C, order: Ordering) -> bool {
        match c {
            C::Equal => order.is_eq(),
            C::NotEqual => !order.is_eq(),
            C::LessThan => order.is_lt(),
            C::LessThanOrEqual => order.is_le(),
            C::GreaterThan => order.is_gt(),
            C::GreaterThanOrEqual => order.is_ge(),
            _ => unreachable!(),
        }
    }
    pub(in crate::lane) fn equal(a: &Cell, b: &Cell, zone: Timezone) -> bool {
        match (a, b) {
            (Cell::Number(x), Cell::Number(y)) => x == y,
            (Cell::Bool(x), Cell::Bool(y)) => x == y,
            (Cell::Owned(V::Dynamic(x)), Cell::Owned(V::Dynamic(y))) => {
                x.as_date().is_some() && x.as_date() == y.as_date()
            }
            (Cell::Owned(V::Dynamic(x)), v) | (v, Cell::Owned(V::Dynamic(x))) => {
                v.text().is_some()
                    && x.as_date()
                        .is_some_and(|d| d.matches(&v.materialize(), zone))
            }
            _ => a.is_null() && b.is_null() || a.text().is_some() && a.text() == b.text(),
        }
    }
    fn includes(a: &Cell, b: &Cell, zone: Timezone) -> Result<bool> {
        let err = || Self::unsupported("In");
        if b.is_record() {
            let key = Self::textual(a).ok_or_else(err)?;
            return Ok(!matches!(b.field(key), Cell::Missing));
        }
        if let Cell::Owned(v) = b {
            if let Some(interval) = v.dynamic::<VmInterval>() {
                let point = match a {
                    Cell::Number(n) => Endpoint::Number(*n),
                    Cell::Owned(V::Dynamic(d)) => {
                        Endpoint::Date(d.as_date().ok_or_else(err)?.clone())
                    }
                    _ => return Err(err()),
                };
                return interval
                    .includes(point)
                    .map_err(|e| Self::error("In", e.to_string()));
            }
        }
        let len = b.list_len().ok_or_else(err)?;
        if let Cell::Owned(V::Dynamic(d)) = a {
            let date = d.as_date().ok_or_else(err)?;
            return Ok((0..len).any(|i| date.matches(&b.element(i).materialize(), zone)));
        }
        if a.is_record() || a.list_len().is_some() {
            return Err(err());
        }
        Ok((0..len).any(|i| Self::equal(a, &b.element(i), zone)))
    }
    pub fn name(kind: A) -> &'static str {
        match kind {
            A::Add => "Add",
            A::Subtract => "Subtract",
            A::Multiply => "Multiply",
            A::Divide => "Divide",
            A::Modulus => "Modulo",
            A::Power => "Exponent",
        }
    }
    #[inline(always)]
    pub fn decimal(kind: A, x: Decimal, y: Decimal) -> Option<Decimal> {
        match kind {
            A::Add => x.checked_add(y),
            A::Subtract => x.checked_sub(y),
            A::Multiply => x.checked_mul(y),
            A::Divide => x.checked_div(y),
            A::Modulus => x.checked_rem(y),
            A::Power => Self::power(x, y),
        }
    }
    fn power(x: Decimal, y: Decimal) -> Option<Decimal> {
        x.checked_powd(y)
            .or_else(|| Decimal::from_f64(x.to_f64()?.powf(y.to_f64()?)))
    }
    #[cold]
    pub fn arithmetic_exception<'a>(kind: A) -> Result<Cell<'a>> {
        match kind {
            A::Divide | A::Modulus => Ok(Cell::Null),
            A::Power => Err(Self::error("Exponent", "Failed to calculate exponent")),
            _ => Err(Self::error(Self::name(kind), "Number overflow")),
        }
    }
    pub fn math<'a>(kind: A, x: Decimal, y: Decimal) -> Result<Cell<'a>> {
        match Self::decimal(kind, x, y) {
            Some(n) => Ok(Cell::Number(n)),
            None => Self::arithmetic_exception(kind),
        }
    }
}
