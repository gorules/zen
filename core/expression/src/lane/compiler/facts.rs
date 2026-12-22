use super::{Block, Compiler, DecimalRange, Literal, Op};
use crate::functions::{ClosureFunction as Loop, FunctionKind, InternalFunction as F};
use crate::lexer::{
    ArithmeticOperator as A, Bracket, ComparisonOperator as C, LogicalOperator as L, Operator,
};
use crate::parser::Node;
use rust_decimal::{prelude::ToPrimitive, Decimal};
use std::ops::Bound::{Excluded, Included, Unbounded};
use std::ops::RangeBounds;
use zen_types::variable::Variable;
use zen_types::view::{Slot, ValueRef};

#[derive(Default)]
pub struct Facts {
    pub literal: Option<Literal>,
    pub projection: Option<Slot>,
    pub tests: Option<Vec<(Slot, Test)>>,
    pub integer: Option<Slot>,
    pub unconditional: bool,
    pub fresh: bool,
    pub reduction: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Test {
    Equal(Literal),
    Range(DecimalRange),
    OneOf(Vec<Literal>),
    Any(Vec<Test>),
    Not(Box<Test>),
}
impl Test {
    pub fn check(&self, v: &ValueRef) -> Option<bool> {
        if matches!(v, ValueRef::Owned(Variable::Dynamic(_))) {
            return None;
        }
        Some(match self {
            Self::Equal(literal) => literal.matches(v),
            Self::Range(range) => range.contains(&v.number()?),
            Self::OneOf(_) if v.is_record() || v.list_len().is_some() => return None,
            Self::OneOf(items) => items.iter().any(|item| item.matches(v)),
            Self::Any(tests) => {
                for test in tests {
                    if test.check(v)? {
                        return Some(true);
                    }
                }
                false
            }
            Self::Not(test) => !test.check(v)?,
        })
    }
    pub fn constants<'v>(&'v self, visit: &mut dyn FnMut(ValueRef<'v>)) {
        match self {
            Self::Equal(v) => visit(v.into()),
            Self::OneOf(items) => items.iter().for_each(|v| visit(v.into())),
            Self::Any(tests) => tests.iter().for_each(|test| test.constants(visit)),
            Self::Not(test) => test.constants(visit),
            Self::Range((lo, hi)) => [lo, hi].into_iter().for_each(|bound| {
                if let Included(n) | Excluded(n) = bound {
                    visit(ValueRef::Number(*n))
                }
            }),
        }
    }
    pub fn listed(&self) -> bool {
        match self {
            Self::Equal(_) | Self::OneOf(_) => true,
            Self::Any(tests) => tests.iter().all(Self::listed),
            Self::Range(_) | Self::Not(_) => false,
        }
    }
}

impl<'a> Compiler<'a> {
    pub(super) fn facts(&mut self, root: &'a Node<'a>, body: &Block, unary: bool) -> Facts {
        let root = Self::inner(root);
        let literal = Self::literal(root).filter(|_| !unary);
        let mut facts = Facts {
            unconditional: literal.is_some() || Self::bounded_draw(root),
            literal,
            projection: self.field(root).filter(|_| !unary),
            tests: self.tests(root, unary),
            fresh: Self::fresh(root),
            reduction: !self.ordered && self.reduces(body),
            ..Default::default()
        };
        if let Node::Binary {
            left,
            operator,
            right,
        } = root
        {
            let pair = match (self.field(left), self.field(right)) {
                (Some(s), None) => Some(s).zip(Self::literal(right)),
                (None, Some(s)) => Some(s).zip(Self::literal(left)),
                _ => None,
            };
            if let (Operator::Arithmetic(op), Some((s, Literal::Number(n)))) = (operator, pair) {
                let fits = match op {
                    A::Add | A::Subtract => n.to_i64().is_some(),
                    A::Multiply => n.to_i32().is_some(),
                    _ => false,
                };
                facts.integer = (n.is_integer() && fits).then_some(s)
            }
        }
        facts
    }
    fn inner(mut n: &'a Node<'a>) -> &'a Node<'a> {
        while let Node::Closure { body: next, .. }
        | Node::Parenthesized(next)
        | Node::Unary {
            node: next,
            operator: Operator::Arithmetic(A::Add),
        } = n
        {
            n = next
        }
        n
    }
    pub(super) fn literal(n: &'a Node<'a>) -> Option<Literal> {
        Some(match Self::inner(n) {
            Node::Null => Literal::Null,
            Node::Bool(b) => Literal::Bool(*b),
            Node::Number(n) => Literal::Number(*n),
            Node::String(s) => Literal::Text((*s).into()),
            _ => return None,
        })
    }
    fn field(&mut self, n: &'a Node<'a>) -> Option<Slot> {
        self.path(Self::inner(n)).map(|(s, _)| s)
    }
    fn number(n: &'a Node<'a>) -> Option<Decimal> {
        let (n, negative) = match Self::inner(n) {
            Node::Unary {
                node,
                operator: Operator::Arithmetic(A::Subtract),
            } => (Self::inner(node), true),
            n => (n, false),
        };
        match n {
            Node::Number(n) => Some(if negative { -*n } else { *n }),
            _ => None,
        }
    }
    fn constant(n: &'a Node<'a>) -> Option<Literal> {
        Self::literal(n).or_else(|| Self::number(n).map(Literal::Number))
    }
    fn bounded_draw(root: &'a Node<'a>) -> bool {
        let Node::FunctionCall {
            kind: FunctionKind::Internal(F::Rand),
            arguments: [max],
        } = root
        else {
            return false;
        };
        matches!(Self::literal(max), Some(Literal::Number(n)) if n.round().to_i64().is_some_and(|max| max >= 0))
    }
    fn tests(&mut self, n: &'a Node<'a>, unary: bool) -> Option<Vec<(Slot, Test)>> {
        let n = Self::inner(n);
        if let Node::Binary {
            left,
            operator: Operator::Logical(L::And),
            right,
        } = n
        {
            if let Some((s, range)) = self.range(n) {
                return Some(vec![(s, Test::Range(range))]);
            }
            let mut tests = self.tests(left, true)?;
            tests.extend(self.tests(right, true)?);
            return Some(tests);
        }
        if !unary && matches!(n, Node::Member { .. } | Node::Identifier(_)) {
            return Some(vec![(self.field(n)?, Test::Equal(Literal::Bool(true)))]);
        }
        self.test(n).map(|test| vec![test])
    }
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn test(&mut self, n: &'a Node<'a>) -> Option<(Slot, Test)> {
        let n = Self::inner(n);
        let Node::Binary {
            left,
            operator,
            right,
        } = n
        else {
            return None;
        };
        let negate = |test| Test::Not(Box::new(test));
        match operator {
            Operator::Logical(L::Or) => {
                let (a, left) = self.test(left)?;
                let (b, right) = self.test(right)?;
                let mut tests = match left {
                    Test::Any(tests) => tests,
                    test => vec![test],
                };
                tests.push(right);
                (a == b).then_some((a, Test::Any(tests)))
            }
            Operator::Comparison(op @ (C::Equal | C::NotEqual)) => {
                let (s, v) = match (self.field(left), self.field(right)) {
                    (Some(s), None) => (s, Self::constant(right)?),
                    (None, Some(s)) => (s, Self::constant(left)?),
                    _ => return None,
                };
                let test = Test::Equal(v);
                Some((s, if *op == C::Equal { test } else { negate(test) }))
            }
            Operator::Comparison(op @ (C::In | C::NotIn))
                if matches!(Self::inner(right), Node::Array(_)) =>
            {
                let Node::Array(items) = Self::inner(right) else {
                    return None;
                };
                let items: Option<_> = items.iter().map(|n| Self::constant(n)).collect();
                let test = Test::OneOf(items?);
                Some((
                    self.field(left)?,
                    if *op == C::In { test } else { negate(test) },
                ))
            }
            _ => self.range(n).map(|(s, range)| (s, Test::Range(range))),
        }
    }
    fn range(&mut self, n: &'a Node<'a>) -> Option<(Slot, DecimalRange)> {
        let Node::Binary {
            left,
            operator,
            right,
        } = Self::inner(n)
        else {
            return None;
        };
        let op = match operator {
            Operator::Logical(L::And) => {
                let (a, left) = self.range(left)?;
                let (b, right) = self.range(right)?;
                return match (left, right) {
                    ((lo, Unbounded), (Unbounded, hi)) | ((Unbounded, hi), (lo, Unbounded))
                        if a == b =>
                    {
                        Some((a, (lo, hi)))
                    }
                    _ => None,
                };
            }
            Operator::Comparison(op) => op,
            _ => return None,
        };
        if let (
            C::In,
            Node::Interval {
                left: lo,
                right: hi,
                left_bracket,
                right_bracket,
            },
        ) = (op, Self::inner(right))
        {
            let s = self.field(left)?;
            let (lo, hi) = (Self::number(lo)?, Self::number(hi)?);
            let lo = match left_bracket {
                Bracket::LeftParenthesis => Excluded(lo),
                Bracket::LeftSquareBracket => Included(lo),
                _ => return None,
            };
            let hi = match right_bracket {
                Bracket::RightParenthesis => Excluded(hi),
                Bracket::RightSquareBracket => Included(hi),
                _ => return None,
            };
            return Some((s, (lo, hi)));
        }
        let (s, n, op) = match Self::number(left) {
            Some(n) => {
                let flipped = match op {
                    C::LessThan => C::GreaterThan,
                    C::LessThanOrEqual => C::GreaterThanOrEqual,
                    C::GreaterThan => C::LessThan,
                    C::GreaterThanOrEqual => C::LessThanOrEqual,
                    _ => *op,
                };
                (self.field(right)?, n, flipped)
            }
            None => (self.field(left)?, Self::number(right)?, *op),
        };
        let bounds = match op {
            C::LessThan => (Unbounded, Excluded(n)),
            C::LessThanOrEqual => (Unbounded, Included(n)),
            C::GreaterThan => (Excluded(n), Unbounded),
            C::GreaterThanOrEqual => (Included(n), Unbounded),
            _ => return None,
        };
        Some((s, bounds))
    }
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn fresh(n: &'a Node<'a>) -> bool {
        match Self::inner(n) {
            Node::Null
            | Node::Bool(_)
            | Node::Number(_)
            | Node::String(_)
            | Node::TemplateString(_)
            | Node::Unary { .. }
            | Node::MethodCall { .. } => true,
            Node::Binary {
                left,
                operator,
                right,
            } => {
                !matches!(operator, Operator::Logical(_)) || Self::fresh(left) && Self::fresh(right)
            }
            Node::Conditional {
                on_true, on_false, ..
            } => Self::fresh(on_true) && Self::fresh(on_false),
            Node::Array(items) => items.iter().all(|n| Self::fresh(n)),
            Node::Object(items) => items.iter().all(|(_, n)| Self::fresh(n)),
            Node::FunctionCall {
                kind: FunctionKind::Closure(kind),
                arguments,
            } => match kind {
                Loop::Filter => false,
                Loop::Map | Loop::FlatMap => arguments.get(1).is_some_and(|n| Self::fresh(n)),
                _ => true,
            },
            Node::FunctionCall { kind, .. } => !matches!(
                kind,
                FunctionKind::Internal(F::Flatten | F::Merge | F::MergeDeep | F::Values)
            ),
            _ => false,
        }
    }
    fn reduces(&self, body: &Block) -> bool {
        match body.code.last().map(|i| &i.op) {
            Some(Op::Call(call, _)) => {
                call.length() || call.is_type() || call.keys() || call.aggregate()
            }
            Some(Op::Iterate(it)) if it.kind == Loop::Map && !it.sum => {
                it.independent
                    && matches!(it.body.code.as_slice(), [i] if matches!(i.op, Op::Read(s, _)
                        if self.slots[s].parent == it.scope && s != it.scope))
            }
            Some(Op::Iterate(it)) => {
                it.sum
                    || matches!(
                        it.kind,
                        Loop::Count | Loop::One | Loop::All | Loop::Some | Loop::None
                    )
            }
            _ => false,
        }
    }
}
