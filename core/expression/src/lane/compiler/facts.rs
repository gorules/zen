use super::{Block, Compiler, DecimalRange, Literal, Op};
use crate::functions::{ClosureFunction as Loop, FunctionKind, InternalFunction as F};
use crate::lexer::{
    ArithmeticOperator as A, Bracket, ComparisonOperator as C, LogicalOperator as L, Operator,
};
use crate::parser::Node;
use rust_decimal::{prelude::ToPrimitive, Decimal};
use std::ops::Bound::{Excluded, Included, Unbounded};
use zen_types::view::Slot;

#[derive(Default)]
pub struct Facts {
    pub literal: Option<Literal>,
    pub projection: Option<Slot>,
    pub equality: Option<(Slot, Literal)>,
    pub range: Option<(Slot, DecimalRange)>,
    pub integer: Option<Slot>,
    pub unconditional: bool,
    pub fresh: bool,
    pub reduction: bool,
}

impl<'a> Compiler<'a> {
    pub(super) fn facts(&mut self, root: &'a Node<'a>, body: &Block, unary: bool) -> Facts {
        let root = Self::inner(root);
        let literal = Self::literal(root).filter(|_| !unary);
        let mut facts = Facts {
            unconditional: literal.is_some() || Self::bounded_draw(root),
            literal,
            projection: self.field(root).filter(|_| !unary),
            range: self.range(root),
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
            match (operator, pair) {
                (Operator::Comparison(C::Equal), pair) => facts.equality = pair,
                (Operator::Arithmetic(op), Some((s, Literal::Number(n)))) if n.is_integer() => {
                    let fits = match op {
                        A::Add | A::Subtract => n.to_i64().is_some(),
                        A::Multiply => n.to_i32().is_some(),
                        _ => false,
                    };
                    facts.integer = fits.then_some(s)
                }
                _ => {}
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
            C::Equal => (Included(n), Included(n)),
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
