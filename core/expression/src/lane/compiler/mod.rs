use super::builtins::Call;
use super::{Slot, Slots, Step};
use crate::compiler::CompilerError as Error;
use crate::functions::{ClosureFunction as Loop, FunctionKind, InternalFunction as F};
use crate::lexer::{ArithmeticOperator as A, Bracket, Lexer, LogicalOperator as L, Operator};
use crate::parser::{Node, Parser};
use crate::{ExpressionKind, IsolateError, Variable};
use bumpalo::Bump;
use rust_decimal::{prelude::ToPrimitive, Decimal};
use std::ops::Bound;
pub type DecimalRange = (Bound<Decimal>, Bound<Decimal>);

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Access {
    Read(Slot),
    Write(Slot),
    /// The base and key dependencies precede this access in evaluation order.
    Dynamic {
        base: Option<Slot>,
    },
}
#[derive(Debug, Copy, Clone)]
pub struct Dependency {
    pub access: Access,
    pub scope: Slot,
    pub conditional: bool,
    /// Sequence number of the last preceding (possibly guarded) store.
    pub version: u32,
    pub original: bool,
}

#[derive(Debug, Clone)]
pub struct ExpressionStep {
    pub expression: std::sync::Arc<str>,
    pub repeated: bool,
    pub values: Vec<Variable>,
    pub(super) id: u32,
}

pub struct Program {
    pub(super) steps: Vec<ExpressionStep>,
    pub(super) body: Block,
    pub(super) count: usize,
    pub(super) dollar: Option<Slot>,
    pub(super) ordered: bool,
    pub(super) locals: bool,
    draws: bool,
    pub(super) clock: bool,
    pub(super) mutable_aliases: bool,
    slots: Slots,
    dependencies: Vec<Dependency>,
}

impl Program {
    pub fn standard(source: &str) -> Result<Self, IsolateError> {
        Self::compile(source, ExpressionKind::Standard)
    }
    pub fn unary(source: &str) -> Result<Self, IsolateError> {
        Self::compile(source, ExpressionKind::Unary)
    }
    pub fn compile(source: &str, kind: ExpressionKind) -> Result<Self, IsolateError> {
        Self::build(source, kind, false)
    }
    /// Preserve instruction locations for optional observation of the
    /// intermediate results actually produced by a graph assignment.
    pub fn standard_with_steps(source: &str) -> Result<Self, IsolateError> {
        Self::build(source, ExpressionKind::Standard, true)
    }
    pub fn has_steps(&self) -> bool {
        !self.steps.is_empty()
    }
    fn build(source: &str, kind: ExpressionKind, steps: bool) -> Result<Self, IsolateError> {
        let arena = Bump::new();
        let mut lexer = Lexer::new();
        let tokens = lexer.tokenize(&arena, source)?;
        let parser = Parser::try_new(&tokens, &arena)?;
        let parser = if steps {
            parser.with_metadata()
        } else {
            parser
        };
        let parsed = match kind {
            ExpressionKind::Standard => parser.standard().parse(),
            ExpressionKind::Unary => parser.unary().parse(),
        };
        parsed.error()?;
        let mut c = Compiler {
            source,
            metadata: parsed.metadata,
            ..Default::default()
        };
        let dollar = if kind == ExpressionKind::Unary {
            let slot = c.slots.intern("$");
            c.note(Access::Read(slot), false);
            Some(slot)
        } else {
            None
        };
        let mut body = c.block(parsed.root)?;
        if let Some(last) = body.code.last_mut() {
            last.step = 0
        }
        // Flat expression-local stores have no cross-row visibility. Nested
        // paths, escaping result objects and item scopes retain Row semantics.
        let locals = c.ordered
            && !c.draws
            && !c.mutable_aliases
            && matches!(
                body.code.first().map(|i| &i.op),
                Some(Op::BeginAssignments(false))
            )
            && matches!(
                body.code.last().map(|i| &i.op),
                Some(Op::EndAssignments(Some(_)))
            )
            && body.code.iter().all(|i| match i.op {
                Op::Read(s, _) | Op::Store(s, _) => {
                    matches!(c.slots[s].step, Step::Field(_)) && c.slots[s].parent == Slot::ROOT
                }
                Op::BeginAssignments(true)
                | Op::EndAssignments(None)
                | Op::Branch(..)
                | Op::Iterate(_) => false,
                _ => true,
            })
            && body
                .code
                .iter()
                .filter(|i| matches!(i.op, Op::BeginAssignments(_)))
                .count()
                == 1;
        Ok(Self {
            locals,
            steps: c.steps,
            body,
            dollar,
            count: c.peak,
            slots: c.slots,
            dependencies: c.dependencies,
            ordered: c.ordered && !locals,
            draws: c.draws,
            clock: c.clock,
            mutable_aliases: c.mutable_aliases,
        })
    }
    pub fn slots(&self) -> &Slots {
        &self.slots
    }
    pub fn dependencies(&self) -> &[Dependency] {
        &self.dependencies
    }
    pub fn reads(&self) -> impl Iterator<Item = &Dependency> {
        self.dependencies
            .iter()
            .filter(|d| !matches!(d.access, Access::Write(_)))
    }
    pub fn writes(&self) -> impl Iterator<Item = &Dependency> {
        self.dependencies
            .iter()
            .filter(|d| matches!(d.access, Access::Write(_)))
    }
    pub fn is_unary(&self) -> bool {
        self.dollar.is_some()
    }
    pub fn local_stores(&self) -> bool {
        self.locals
    }
    /// With a live clock, reads of the current time are observable too.
    pub fn ordered(&self) -> bool {
        self.ordered || self.clock
    }
    pub fn observable(&self) -> bool {
        self.draws || self.clock
    }
    /// A fixed instant is immutable. Local stores can still require row order.
    pub fn ordered_with_frozen_time(&self) -> bool {
        self.ordered
    }
    pub fn draws(&self) -> bool {
        self.draws
    }
    /// A compiled scalar literal, with no reads or effects.
    pub fn literal(&self) -> Option<&Variable> {
        match self.body.code.as_slice() {
            [Instruction {
                op: Op::Literal(v), ..
            }] if self.dollar.is_none() => Some(v),
            _ => None,
        }
    }
    /// A single exact comparison against a static address, including unary $.
    pub fn equality(&self) -> Option<(Slot, &Variable)> {
        use crate::lexer::ComparisonOperator::Equal;
        let [a, b, cmp] = self.body.code.as_slice() else {
            return None;
        };
        if !matches!(cmp.op, Op::Binary(Operator::Comparison(Equal), _, _)) {
            return None;
        }
        match (&a.op, &b.op) {
            (Op::Read(s, _), Op::Literal(v)) | (Op::Literal(v), Op::Read(s, _)) => Some((*s, v)),
            _ => None,
        }
    }
    /// Extract a comparison only when the entire instruction sequence is
    /// a static numeric test. Other cell types must still go through Lane.
    pub fn numeric_range(&self) -> Option<(Slot, DecimalRange)> {
        Block::range(&self.body.code)
    }
    pub fn projection(&self) -> Option<Slot> {
        match self.body.code.as_slice() {
            [Instruction {
                op: Op::Read(slot, _),
                ..
            }] if self.dollar.is_none() => Some(*slot),
            _ => None,
        }
    }
    /// A closed expression guaranteed to complete without observing or
    /// mutating its input. A bounded draw still requires ordered execution.
    pub fn unconditional(&self) -> bool {
        if self.literal().is_some() {
            return true;
        }
        let [a, b] = self.body.code.as_slice() else {
            return false;
        };
        matches!((&a.op,&b.op),(Op::Literal(v),Op::Call(call,_)) if call.is_draw() &&
            matches!(v.as_ref(),Variable::Number(n) if n.round().to_i64().is_some_and(|max|max>=0)))
    }
    /// A single field whose successful integer read proves the whole
    /// expression can run without a row fault. Integer addition/subtraction
    /// with an i64 literal and multiplication by a small integer fit Decimal.
    pub fn total_integer_input(&self) -> Option<Slot> {
        let [a, b, c] = self.body.code.as_slice() else {
            return None;
        };
        let (s, n) = match (&a.op, &b.op) {
            (Op::Read(s, _), Op::Literal(n)) | (Op::Literal(n), Op::Read(s, _)) => (*s, n),
            _ => return None,
        };
        let Variable::Number(n) = n.as_ref() else {
            return None;
        };
        if !n.is_integer() {
            return None;
        }
        match c.op {
            Op::Binary(Operator::Arithmetic(A::Add | A::Subtract), _, _)
                if n.to_i64().is_some() =>
            {
                Some(s)
            }
            Op::Binary(Operator::Arithmetic(A::Multiply), _, _) if n.to_i32().is_some() => Some(s),
            _ => None,
        }
    }
    /// Whether an aggregate consumes its collection without exporting a
    /// reference to any of its members.
    pub fn is_reduction(&self) -> bool {
        if self.ordered || self.locals {
            return false;
        }
        match self.body.code.last().map(|i| &i.op) {
            Some(Op::Call(call, _)) => {
                call.length() || call.is_type() || call.keys() || call.aggregate()
            }
            Some(Op::Iterate(it)) => {
                it.sum
                    || matches!(
                        it.kind,
                        Loop::Count | Loop::One | Loop::All | Loop::Some | Loop::None
                    )
                    || it.kind == Loop::Map
                        && it.independent
                        && matches!(it.body.code.as_slice(),[Instruction{op:Op::Read(s,_),..}] if self.slots[*s].parent==it.scope && *s!=it.scope)
            }
            _ => false,
        }
    }
    pub fn registers(&self) -> usize {
        self.count
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Reg(pub u32);
impl Reg {
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

pub(super) struct Block {
    pub code: Vec<Instruction>,
    pub result: Reg,
}
impl Block {
    fn number(code: &mut &[Instruction]) -> Option<Decimal> {
        let (head, rest) = code.split_first()?;
        let Op::Literal(v) = &head.op else {
            return None;
        };
        let Variable::Number(n) = **v else {
            return None;
        };
        *code = rest;
        if let [Instruction { op: Op::Neg(_), .. }, tail @ ..] = rest {
            *code = tail;
            Some(-n)
        } else {
            Some(n)
        }
    }
    fn range(mut code: &[Instruction]) -> Option<(Slot, DecimalRange)> {
        use crate::lexer::ComparisonOperator as C;
        use Bound::{Excluded as E, Included as I, Unbounded as U};
        let (last, prefix) = code.split_last()?;
        if let Op::Branch(_, branch) = &last.op {
            let Branch::Short(L::And, rhs) = branch.as_ref() else {
                return None;
            };
            let (a, left) = Self::range(prefix)?;
            let (b, right) = Self::range(&rhs.code)?;
            if a != b {
                return None;
            }
            return match (left, right) {
                ((lo, U), (U, hi)) | ((U, hi), (lo, U)) => Some((a, (lo, hi))),
                _ => None,
            };
        }
        let Op::Binary(Operator::Comparison(op), _, _) = last.op else {
            return None;
        };
        code = prefix;
        let reverse = !matches!(code.first()?.op, Op::Read(..));
        let left = if reverse {
            Some(Self::number(&mut code)?)
        } else {
            None
        };
        let [Instruction {
            op: Op::Read(s, _), ..
        }, rest @ ..] = code
        else {
            return None;
        };
        code = rest;
        let n = match left {
            Some(v) => v,
            None => Self::number(&mut code)?,
        };
        if op == C::In && !reverse {
            let high = Self::number(&mut code)?;
            let [Instruction {
                op: Op::Interval(l, r, _, _),
                ..
            }] = code
            else {
                return None;
            };
            let lo = match l {
                Bracket::LeftParenthesis => E(n),
                Bracket::LeftSquareBracket => I(n),
                _ => return None,
            };
            let hi = match r {
                Bracket::RightParenthesis => E(high),
                Bracket::RightSquareBracket => I(high),
                _ => return None,
            };
            return Some((*s, (lo, hi)));
        }
        if !code.is_empty() {
            return None;
        }
        let bounds = match (op, reverse) {
            (C::LessThan, false) | (C::GreaterThan, true) => (U, E(n)),
            (C::LessThanOrEqual, false) | (C::GreaterThanOrEqual, true) => (U, I(n)),
            (C::GreaterThan, false) | (C::LessThan, true) => (E(n), U),
            (C::GreaterThanOrEqual, false) | (C::LessThanOrEqual, true) => (I(n), U),
            (C::Equal, _) => (I(n), I(n)),
            _ => return None,
        };
        Some((*s, bounds))
    }
}
pub(super) struct Instruction {
    pub step: u32,
    pub dst: Reg,
    pub op: Op,
}

#[derive(Copy, Clone, PartialEq)]
pub(super) enum Lookup {
    Env,
    Original,
    Identifier,
}

pub(super) struct Iteration {
    pub map_step: u32,
    pub input: Reg,
    pub kind: Loop,
    pub scope: Slot,
    pub body: Block,
    pub sum: bool,
    pub independent: bool,
}

pub(super) enum Op {
    Literal(Box<Variable>),
    Read(Slot, Lookup),
    PointerError,
    Fetch(Reg, Reg),
    Neg(Reg),
    Not(Reg),
    Binary(Operator, Reg, Reg),
    Branch(Reg, Box<Branch>),
    Slice(Reg, Reg, Reg),
    LastIndex(Reg),
    Interval(Bracket, Bracket, Reg, Reg),
    Array(Box<[Reg]>),
    Object(Box<[(Reg, Reg)]>),
    Join(Box<[Reg]>),
    Call(Box<Call>, Box<[Reg]>),
    Iterate(Box<Iteration>),
    Store(Slot, Reg),
    BeginAssignments(bool),
    EndAssignments(Option<Reg>),
}
pub(super) enum Branch {
    If(Block, Block),
    Short(L, Block),
}

#[derive(Default)]
struct Compiler<'a> {
    source: &'a str,
    metadata: Option<
        std::collections::HashMap<
            usize,
            crate::parser::NodeMetadata,
            nohash_hasher::BuildNoHashHasher<usize>,
        >,
    >,
    steps: Vec<ExpressionStep>,
    slots: Slots,
    dependencies: Vec<Dependency>,
    scopes: Vec<(Slot, Option<&'a str>)>,
    guards: usize,
    version: u32,
    next: usize,
    peak: usize,
    ordered: bool,
    draws: bool,
    pub(super) clock: bool,
    mutable_aliases: bool,
}
type ResultReg = Result<Reg, Error>;
impl<'a> Compiler<'a> {
    fn step(&mut self, n: &Node) -> u32 {
        let Some(metadata) = &self.metadata else {
            return 0;
        };
        let Some(m) = metadata.get(&(n as *const _ as usize)) else {
            return 0;
        };
        let Some(text) = self.source.get(m.span.0 as usize..m.span.1 as usize) else {
            return 0;
        };
        let id = self.steps.len() as u32 + 1;
        self.steps.push(ExpressionStep {
            expression: text.into(),
            repeated: !self.scopes.is_empty(),
            id,
            values: Vec::new(),
        });
        id
    }
    fn scope(&self) -> Slot {
        self.scopes.last().map_or(Slot::ROOT, |s| s.0)
    }
    fn note(&mut self, access: Access, original: bool) {
        self.dependencies.push(Dependency {
            access,
            scope: self.scope(),
            conditional: self.guards > 0,
            version: self.version,
            original,
        });
    }
    fn alias(&self, name: &str) -> Option<Slot> {
        self.scopes
            .iter()
            .rev()
            .find(|(_, a)| *a == Some(name))
            .map(|s| s.0)
    }
    fn block(&mut self, node: &'a Node<'a>) -> Result<Block, Error> {
        let mark = self.next;
        let mut code = Vec::new();
        let result = self.node(node, &mut code)?;
        self.next = mark;
        Ok(Block { code, result })
    }
    // A block can reuse child registers after their consuming instruction.
    // Its destination remains distinct from all live operands.
    fn reserve(&mut self) -> Reg {
        let r = Reg(self.next as u32);
        self.next += 1;
        self.peak = self.peak.max(self.next);
        r
    }
    fn emit(&mut self, op: Op, code: &mut Vec<Instruction>) -> Reg {
        let dst = self.reserve();
        code.push(Instruction { dst, op, step: 0 });
        dst
    }
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn path(&mut self, n: &'a Node<'a>) -> Option<(Slot, Lookup)> {
        match n {
            Node::Root => Some((Slot::ROOT, Lookup::Original)),
            Node::Identifier(name) => Some((
                self.alias(name).unwrap_or_else(|| self.slots.intern(name)),
                Lookup::Env,
            )),
            Node::Pointer if !self.scopes.is_empty() => Some((self.scope(), Lookup::Env)),
            Node::Member { node, property } => {
                let (p, mode) = self.path(node)?;
                let s = match property {
                    Node::String(k) => self.slots.field(p, k),
                    Node::Number(n) => self.slots.element(p, n.to_u32()? as usize),
                    _ => return None,
                };
                Some((s, mode))
            }
            _ => None,
        }
    }
    fn args(
        &mut self,
        nodes: &[&'a Node<'a>],
        code: &mut Vec<Instruction>,
    ) -> Result<Box<[Reg]>, Error> {
        nodes.iter().map(|n| self.node(n, code)).collect()
    }
    fn string(&mut self, n: &'a Node<'a>, code: &mut Vec<Instruction>) -> ResultReg {
        let r = self.node(n, code)?;
        if matches!(n, Node::String(_)) {
            return Ok(r);
        }
        let call = Call::function(&FunctionKind::Internal(F::String), 1)?;
        Ok(self.emit(Op::Call(Box::new(call), Box::new([r])), code))
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn node(&mut self, n: &'a Node<'a>, code: &mut Vec<Instruction>) -> ResultReg {
        let dst = self.reserve();
        let mark = self.next;
        let step = if self.metadata.is_some()
            && matches!(
                n,
                Node::Binary { .. }
                    | Node::FunctionCall { .. }
                    | Node::MethodCall { .. }
                    | Node::Conditional { .. }
                    | Node::Array(_)
                    | Node::Object(_)
                    | Node::Slice { .. }
                    | Node::Member { .. }
            ) {
            self.step(n)
        } else {
            0
        };
        let op = match n {
            Node::Null => Op::Literal(Box::new(Variable::Null)),
            Node::Bool(b) => Op::Literal(Box::new(Variable::Bool(*b))),
            Node::String(s) => Op::Literal(Box::new(Variable::String((*s).into()))),
            Node::Number(num) => Op::Literal(Box::new(Variable::Number(*num))),
            Node::Pointer if self.scopes.is_empty() => Op::PointerError,
            Node::Member { .. } | Node::Root | Node::Identifier(_) | Node::Pointer => {
                if let Some((s, mut mode)) = self.path(n) {
                    if matches!(n, Node::Root) {
                        mode = Lookup::Env
                    }
                    if matches!(n,Node::Identifier(k) if self.alias(k).is_none()) {
                        mode = Lookup::Identifier
                    }
                    self.note(Access::Read(s), mode == Lookup::Original);
                    // Adjacent reads of the same live sibling need one load.
                    if let Some(Instruction {
                        dst: prev,
                        op: Op::Read(slot, lookup),
                        ..
                    }) = code.last()
                    {
                        if prev.index() + 1 == dst.index() && *slot == s && *lookup == mode {
                            self.next -= 1;
                            return Ok(*prev);
                        }
                    }
                    Op::Read(s, mode)
                } else if let Node::Member { node, property } = n {
                    let a = self.node(node, code)?;
                    let b = self.node(property, code)?;
                    let base = self.path(node).map(|p| p.0);
                    self.note(Access::Dynamic { base }, false);
                    Op::Fetch(a, b)
                } else {
                    unreachable!()
                }
            }
            Node::Closure { body, .. } | Node::Parenthesized(body) => {
                self.next -= 1;
                return self.node(body, code);
            }
            Node::Unary { node, operator } => {
                if matches!(operator, Operator::Arithmetic(A::Add)) {
                    self.next -= 1;
                    return self.node(node, code);
                }
                let a = self.node(node, code)?;
                match operator {
                    Operator::Arithmetic(A::Subtract) => Op::Neg(a),
                    Operator::Logical(L::Not) => Op::Not(a),
                    _ => {
                        return Err(Error::UnknownUnaryOperator {
                            operator: operator.to_string(),
                        });
                    }
                }
            }
            Node::Binary {
                left,
                right,
                operator,
            } => {
                let a = self.node(left, code)?;
                match operator {
                    Operator::Logical(l @ (L::Or | L::And | L::NullishCoalescing)) => {
                        self.guards += 1;
                        let rhs = self.block(right)?;
                        self.guards -= 1;
                        Op::Branch(a, Box::new(Branch::Short(*l, rhs)))
                    }
                    Operator::Arithmetic(_) | Operator::Comparison(_) => {
                        Op::Binary(*operator, a, self.node(right, code)?)
                    }
                    _ => {
                        return Err(Error::UnknownBinaryOperator {
                            operator: operator.to_string(),
                        });
                    }
                }
            }
            Node::Conditional {
                condition,
                on_true,
                on_false,
            } => {
                let a = self.node(condition, code)?;
                self.guards += 1;
                let branch = Branch::If(self.block(on_true)?, self.block(on_false)?);
                self.guards -= 1;
                Op::Branch(a, Box::new(branch))
            }
            Node::Interval {
                left,
                right,
                left_bracket,
                right_bracket,
            } => Op::Interval(
                *left_bracket,
                *right_bracket,
                self.node(left, code)?,
                self.node(right, code)?,
            ),
            Node::Slice { node, from, to } => {
                let base = self.node(node, code)?;
                let end = match to {
                    Some(t) => self.node(t, code)?,
                    None => self.emit(Op::LastIndex(base), code),
                };
                let start = match from {
                    Some(f) => self.node(f, code)?,
                    None => self.emit(Op::Literal(Box::new(Variable::Number(0.into()))), code),
                };
                Op::Slice(base, start, end)
            }
            Node::Array(items) => Op::Array(self.args(items, code)?),
            Node::TemplateString(parts) => Op::Join(
                parts
                    .iter()
                    .map(|p| self.string(p, code))
                    .collect::<Result<_, _>>()?,
            ),
            Node::Object(items) => Op::Object(
                items
                    .iter()
                    .map(|(k, v)| Ok((self.string(k, code)?, self.node(v, code)?)))
                    .collect::<Result<_, Error>>()?,
            ),
            Node::Assignments { list, output } => {
                self.ordered = true;
                self.emit(Op::BeginAssignments(output.is_none()), code);
                let mut assigned = Vec::new();
                for (key, v) in *list {
                    let Node::String(key) = key else {
                        return Err(Error::UnexpectedAssignedObject);
                    };
                    let value = self.node(v, code)?;
                    let s = self.slots.intern(key);
                    let mut p = self.slots[s].parent;
                    while p != Slot::ROOT {
                        if assigned.contains(&p) {
                            self.mutable_aliases = true
                        }
                        p = self.slots[p].parent;
                    }
                    assigned.push(s);
                    self.note(Access::Write(s), false);
                    self.version += 1;
                    self.emit(Op::Store(s, value), code);
                    self.next = mark;
                }
                Op::EndAssignments(output.map(|o| self.node(o, code)).transpose()?)
            }
            Node::FunctionCall {
                kind: FunctionKind::Closure(kind),
                arguments,
            } => self.iteration(*kind, arguments, false, code)?,
            Node::FunctionCall { kind, arguments } => {
                let mut call = Call::function(kind, arguments.len())?;
                if let Some(Node::String(pattern)) = arguments.get(1) {
                    call.prepare_pattern(pattern)
                }
                match kind {
                    FunctionKind::Internal(F::Rand) => {
                        self.draws = true;
                        self.ordered = true;
                    }
                    // A dynamic value can name a time zone, which reads now.
                    FunctionKind::Internal(F::Date) => {
                        self.clock |= match arguments.first() {
                            Some(Node::Number(_)) => false,
                            Some(Node::String(s)) => s.parse::<chrono_tz::Tz>().is_ok(),
                            _ => true,
                        }
                    }
                    FunctionKind::Deprecated(_) => self.clock = true,
                    _ => {}
                }
                if let (
                    FunctionKind::Internal(F::Sum),
                    [Node::FunctionCall {
                        kind: FunctionKind::Closure(Loop::Map),
                        arguments: inner,
                    }],
                ) = (kind, *arguments)
                {
                    let map_step = self.step(arguments[0]);
                    let mut op = self.iteration(Loop::Map, inner, true, code)?;
                    if let Op::Iterate(it) = &mut op {
                        it.map_step = map_step
                    }
                    op
                } else {
                    Op::Call(Box::new(call), self.args(arguments, code)?)
                }
            }
            Node::MethodCall {
                kind,
                this,
                arguments,
            } => {
                use crate::functions::{DateMethod as D, MethodKind};
                self.clock |= matches!(
                    kind,
                    MethodKind::DateMethod(
                        D::IsToday
                            | D::IsYesterday
                            | D::IsTomorrow
                            | D::Diff
                            | D::IsSame
                            | D::IsBefore
                            | D::IsAfter
                            | D::IsSameOrBefore
                            | D::IsSameOrAfter
                    )
                );
                let first = self.node(this, code)?;
                let call = Call::method(kind, arguments.len())?;
                let mut args = vec![first];
                args.extend(self.args(arguments, code)?.iter().copied());
                Op::Call(Box::new(call), args.into_boxed_slice())
            }
            Node::Error { .. } => return Err(Error::UnexpectedErrorNode),
        };
        self.next = mark;
        let step = if matches!(op, Op::Read(..))
            && step > 0
            && !self.steps[step as usize - 1].expression.contains('[')
        {
            0
        } else {
            step
        };
        code.push(Instruction { dst, op, step });
        Ok(dst)
    }
    fn iteration(
        &mut self,
        kind: Loop,
        args: &[&'a Node<'a>],
        sum: bool,
        code: &mut Vec<Instruction>,
    ) -> Result<Op, Error> {
        let arg = |i: usize| {
            args.get(i).copied().ok_or_else(|| Error::ArgumentNotFound {
                function: kind.to_string(),
                index: i,
            })
        };
        let input = self.node(arg(0)?, code)?;
        let (body, alias) = match arg(1)? {
            Node::Closure { body, alias } => (*body, *alias),
            n => (n, None),
        };
        let scope = self.slots.scope();
        self.scopes.push((scope, alias));
        self.guards += 1;
        let start = self.dependencies.len();
        let body = self.block(body)?;
        self.scopes.pop();
        self.guards -= 1;
        let independent = self.dependencies[start..].iter().all(|d| match d.access {
            Access::Read(mut s) => {
                while !matches!(self.slots[s].step, Step::Scope) {
                    s = self.slots[s].parent
                }
                // Nested lexical scopes are allocated after this one. An
                // outer scope is a correlation and still requires row order.
                s.index() >= scope.index()
            }
            _ => false,
        });
        Ok(Op::Iterate(Box::new(Iteration {
            map_step: 0,
            kind,
            input,
            body,
            scope,
            sum,
            independent,
        })))
    }
}
