use super::builtins::Call;
use super::{Slot, Slots, Step};
use crate::compiler::CompilerError as Error;
use crate::functions::{ClosureFunction as Loop, FunctionKind, InternalFunction as F};
use crate::lexer::{ArithmeticOperator as A, Bracket, Lexer, LogicalOperator as L, Operator};
use crate::parser::{Node, Parser};
use crate::{ExpressionKind, IsolateError, Variable};
use bumpalo::Bump;
use rust_decimal::prelude::ToPrimitive;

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

pub struct Program {
    pub(super) body: Block,
    pub(super) count: usize,
    pub(super) dollar: Option<Slot>,
    pub(super) ordered: bool,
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
        let arena = Bump::new();
        let mut lexer = Lexer::new();
        let tokens = lexer.tokenize(&arena, source)?;
        let parser = Parser::try_new(&tokens, &arena)?;
        let parsed = match kind {
            ExpressionKind::Standard => parser.standard().parse(),
            ExpressionKind::Unary => parser.unary().parse(),
        };
        parsed.error()?;
        let mut c = Compiler::default();
        let dollar = if kind == ExpressionKind::Unary {
            let slot = c.slots.intern("$");
            c.note(Access::Read(slot), false);
            Some(slot)
        } else {
            None
        };
        let body = c.block(parsed.root)?;
        Ok(Self {
            body,
            dollar,
            count: c.peak,
            slots: c.slots,
            dependencies: c.dependencies,
            ordered: c.ordered,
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
pub(super) struct Instruction {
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
    slots: Slots,
    dependencies: Vec<Dependency>,
    scopes: Vec<(Slot, Option<&'a str>)>,
    guards: usize,
    version: u32,
    next: usize,
    peak: usize,
    ordered: bool,
    mutable_aliases: bool,
}
type ResultReg = Result<Reg, Error>;
impl<'a> Compiler<'a> {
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
        code.push(Instruction { dst, op });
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
                        })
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
                        })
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
                let call = Call::function(kind, arguments.len())?;
                if matches!(
                    kind,
                    FunctionKind::Internal(F::Rand | F::Date) | FunctionKind::Deprecated(_)
                ) {
                    self.ordered = true
                }
                if let (
                    FunctionKind::Internal(F::Sum),
                    [Node::FunctionCall {
                        kind: FunctionKind::Closure(Loop::Map),
                        arguments: inner,
                    }],
                ) = (kind, *arguments)
                {
                    self.iteration(Loop::Map, inner, true, code)?
                } else {
                    Op::Call(Box::new(call), self.args(arguments, code)?)
                }
            }
            Node::MethodCall {
                kind,
                this,
                arguments,
            } => {
                let first = self.node(this, code)?;
                let call = Call::method(kind, arguments.len())?;
                let mut args = vec![first];
                args.extend(self.args(arguments, code)?.iter().copied());
                Op::Call(Box::new(call), args.into_boxed_slice())
            }
            Node::Error { .. } => return Err(Error::UnexpectedErrorNode),
        };
        self.next = mark;
        code.push(Instruction { dst, op });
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
                s == scope
            }
            _ => false,
        });
        Ok(Op::Iterate(Box::new(Iteration {
            kind,
            input,
            body,
            scope,
            sum,
            independent,
        })))
    }
}
