//! Local instruction rewrites. The original instructions run under a
//! fallback mask for lanes that cannot take a fused path.
use super::{
    Arc, Builder, ClosureFunction, ClosureOp, Const, Expr, FunctionKind, Id, Input,
    InternalFunction, Kind, LaneCompiler, MaskId, NumOp, Op, Program, Reg, Step, Tree,
};
use crate::lane::{
    date::Date,
    effect::Effect,
    program::{FoldOp, Tally},
    scaled::Scaled,
};
use crate::variable::Variable;
use rust_decimal::prelude::ToPrimitive;

impl Builder {
    fn element_field(body: &Program) -> Option<(Arc<str>, Option<(i64, u8)>)> {
        match body.steps.as_slice() {
            [Step {
                op: Op::Field { dst, src, key, .. },
                ..
            }] if Some(*src) == body.element && *dst == body.out => Some((key.clone(), None)),
            [Step {
                op: Op::Field { dst, src, key, .. },
                ..
            }, Step {
                op: Op::Coalesce { dst: out, a, id },
                ..
            }] if Some(*src) == body.element && a == dst && *out == body.out => {
                match body.consts.get(*id as usize)? {
                    Const::Number(n) => Some((key.clone(), Some(Scaled::parts(n)?))),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    pub(super) fn quotient(&mut self) {
        let program = &self.program;
        let [.., Step {
            mask,
            op:
                Op::Num {
                    dst: ratio,
                    op: NumOp::Divide,
                    a,
                    b,
                },
        }, Step {
            mask: rounded,
            op:
                Op::Call {
                    dst,
                    kind: FunctionKind::Internal(InternalFunction::Round),
                    args,
                    ..
                },
        }] = program.steps.as_slice()
        else {
            return;
        };
        let places = match args.as_ref() {
            [Input::Reg(r)] if r == ratio => Some(0),
            [Input::Reg(r), Input::Const(id)] if r == ratio => {
                match &program.consts[*id as usize] {
                    Const::Number(n) if n.is_integer() => n.to_u8(),
                    _ => None,
                }
            }
            _ => None,
        };
        let Some(places) = places.filter(|places| *places <= 9 && mask == rounded) else {
            return;
        };
        let (mask, dst, a, b) = (*mask, *dst, *a, *b);
        let rest = self.mask();
        let steps = &mut self.program.steps;
        let at = steps.len() - 2;
        steps[at..].iter_mut().for_each(|step| step.mask = rest);
        steps.insert(
            at,
            Step {
                mask,
                op: Op::Quotient {
                    dst,
                    a,
                    b,
                    places,
                    rest,
                },
            },
        );
    }

    pub(super) fn fold_region(
        &mut self,
        start: usize,
        mask: MaskId,
        function: InternalFunction,
        dst: Reg,
    ) {
        if self.registers.kind(dst) != Kind::Num {
            return;
        }
        let steps = &self.program.steps[start..];
        if steps.iter().any(|step| step.mask != mask) {
            return;
        }
        let plain = |c: &ClosureOp| c.imports.is_empty() && !c.sequential;
        let found = match steps {
            [Step {
                op: Op::Closure(filter),
                ..
            }, Step {
                op: Op::Closure(map),
                ..
            }, Step {
                op: Op::Call { dst: out, args, .. },
                ..
            }] if filter.kind == ClosureFunction::Filter
                && map.kind == ClosureFunction::Map
                && map.source.is_none()
                && map.list == filter.dst
                && !filter.sequential
                && plain(map)
                && *out == dst
                && matches!(args.as_ref(), [Input::Reg(r)] if *r == map.dst) =>
            {
                let flag = Self::element_field(&filter.body)
                    .filter(|(_, default)| default.is_none() && plain(filter));
                let source = filter
                    .source
                    .as_ref()
                    .zip(flag)
                    .map(|((_, site), (key, _))| (*site, Some(key), filter.guarded));
                Self::element_field(&map.body).map(|number| (source, number))
            }
            [Step {
                op: Op::Closure(map),
                ..
            }, Step {
                op: Op::Call { dst: out, args, .. },
                ..
            }] if map.kind == ClosureFunction::Map
                && plain(map)
                && *out == dst
                && matches!(args.as_ref(), [Input::Reg(r)] if *r == map.dst) =>
            {
                map.source
                    .as_ref()
                    .zip(Self::element_field(&map.body))
                    .map(|((_, site), number)| (Some((*site, None, map.guarded)), number))
            }
            _ => None,
        };
        let Some((source, (field, default))) = found else {
            return;
        };
        let rest = self.mask();
        let steps = &mut self.program.steps;
        steps[start..].iter_mut().for_each(|step| step.mask = rest);
        match (source, &mut steps[start].op) {
            (Some((site, filter, guarded)), _) => {
                let fold = FoldOp {
                    dst,
                    function,
                    site,
                    filter,
                    field,
                    default,
                    guarded,
                    rest,
                };
                let op = Op::Fold(Box::new(fold));
                steps.insert(start, Step { mask, op });
            }
            (None, Op::Closure(filter)) => {
                filter.tally = Some(Tally {
                    dst,
                    function,
                    field,
                    default,
                    rest,
                });
                steps[start].mask = mask;
            }
            _ => {}
        }
    }
}

impl LaneCompiler<'_> {
    pub(super) fn fold(&mut self, node: Id) -> Option<Reg> {
        let value = self.fold_value(node)?;
        Some(self.constant(value))
    }

    fn fold_value(&self, node: Id) -> Option<Const> {
        // Literal nodes already have a direct instruction. Probing them with
        // literal() would allocate and immediately discard string constants.
        if self.folding
            || matches!(
                &self.tree[node],
                Expr::Null | Expr::Bool(_) | Expr::String(_) | Expr::Number(_)
            )
            || (matches!(
                &self.tree[node],
                Expr::Parenthesized(_) | Expr::Unary { .. }
            ) && self.tree.number(node).is_some())
            || !node.effects.foldable()
        {
            return None;
        }
        let program = Self::build(self.tree, node, None, true, 0).ok()?;
        Some(match crate::lane::LaneRunner::constant(&program)? {
            Variable::Null => Const::Null,
            Variable::Bool(b) => Const::Bool(b),
            Variable::Number(n) => Const::Number(n),
            Variable::String(s) => Const::String(Arc::from(s.as_str())),
            v @ Variable::Dynamic(_) if !Date::sourced(&v) => Const::Date(Date::of(&v)?.0),
            _ => return None,
        })
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub(super) fn shareable(&self, node: Id) -> bool {
        match &self.tree[node] {
            // Decimal equality ignores scale. Preserve expressions that
            // observe the spelling of scaled values through string conversion.
            Expr::Number(n) => n.scale() == 0 && !n.is_sign_negative(),
            Expr::Null | Expr::Bool(_) | Expr::String(_) => true,
            Expr::Identifier(name) => !name.starts_with('$') && self.linked(node).is_none(),
            Expr::Member {
                node: inner,
                property,
            } => {
                !self.dollar_rooted(node)
                    && self.linked(node).is_none()
                    && self.shareable(*inner)
                    && self.shareable(*property)
            }
            Expr::Parenthesized(inner) | Expr::Unary { node: inner, .. } => self.shareable(*inner),
            Expr::Binary { left, right, .. } => self.shareable(*left) && self.shareable(*right),
            Expr::Conditional {
                condition,
                on_true,
                on_false,
            } => {
                self.shareable(*condition) && self.shareable(*on_true) && self.shareable(*on_false)
            }
            Expr::Interval { left, right, .. } => self.shareable(*left) && self.shareable(*right),
            Expr::FunctionCall {
                kind: kind @ (FunctionKind::Internal(_) | FunctionKind::Deprecated(_)),
                arguments,
                ..
            } => {
                Effect::function(kind) != Effect::Random
                    && arguments.iter().all(|a| self.shareable(*a))
            }
            Expr::MethodCall {
                kind,
                this,
                arguments,
            } => {
                Effect::method(kind) != Effect::Random
                    && self.shareable(*this)
                    && arguments.iter().all(|a| self.shareable(*a))
            }
            _ => false,
        }
    }
}

impl Tree {
    // Only compare subtrees admitted by the compiler's sharing policy.
    // Two equal expressions can have distinct ids after separate parses.
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub(super) fn same_call(&self, a: Id, b: Id) -> bool {
        use Expr::*;
        let eq = |x: &Id, y: &Id| self.same_call(*x, *y);
        let args =
            |xs: &[Id], ys: &[Id]| xs.len() == ys.len() && xs.iter().zip(ys).all(|(x, y)| eq(x, y));
        match (&self[a], &self[b]) {
            (Number(x), Number(y)) => x.serialize() == y.serialize(),
            (
                Member {
                    node: x,
                    property: p,
                },
                Member {
                    node: y,
                    property: q,
                },
            ) => eq(x, y) && eq(p, q),
            (
                Unary {
                    node: x,
                    operator: l,
                },
                Unary {
                    node: y,
                    operator: r,
                },
            ) => l == r && eq(x, y),
            (
                Binary {
                    left: x,
                    right: y,
                    operator: l,
                },
                Binary {
                    left: u,
                    right: v,
                    operator: r,
                },
            ) => l == r && eq(x, u) && eq(y, v),
            (
                Interval {
                    left: x,
                    right: y,
                    left_bracket: l,
                    right_bracket: r,
                },
                Interval {
                    left: u,
                    right: v,
                    left_bracket: m,
                    right_bracket: n,
                },
            ) => l == m && r == n && eq(x, u) && eq(y, v),
            (Parenthesized(x), Parenthesized(y)) => eq(x, y),
            (
                Conditional {
                    condition: c,
                    on_true: x,
                    on_false: y,
                },
                Conditional {
                    condition: d,
                    on_true: u,
                    on_false: v,
                },
            ) => eq(c, d) && eq(x, u) && eq(y, v),
            (
                FunctionCall {
                    kind: k,
                    arguments: x,
                    ..
                },
                FunctionCall {
                    kind: l,
                    arguments: y,
                    ..
                },
            ) => k == l && args(x, y),
            (
                MethodCall {
                    kind: k,
                    this: x,
                    arguments: xs,
                },
                MethodCall {
                    kind: l,
                    this: y,
                    arguments: ys,
                },
            ) => k == l && eq(x, y) && args(xs, ys),
            (l, r) => l == r,
        }
    }
}
