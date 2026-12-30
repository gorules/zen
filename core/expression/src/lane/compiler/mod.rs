use super::builtins::Call;
use super::{Key, Slot, Step, ValueRef as Cell};
mod facts;
mod leaks;
mod names;
use crate::compiler::CompilerError as Error;
use crate::functions::{ClosureFunction as Loop, FunctionKind, InternalFunction as F};
use crate::lexer::{
    ArithmeticOperator as A, Bracket, ComparisonOperator as C, Lexer, LogicalOperator as L,
    Operator,
};
use crate::parser::{Node, Parser};
use crate::{ExpressionKind, IsolateError, Variable};
use bumpalo::Bump;
pub use facts::{Facts, Test};
pub use leaks::Leak;
use leaks::Leaks;
use names::Name;
use rust_decimal::{prelude::ToPrimitive, Decimal};
use std::ops::Bound;
pub type DecimalRange = (Bound<Decimal>, Bound<Decimal>);

#[derive(Debug, Clone)]
pub struct ExpressionStep {
    pub expression: std::sync::Arc<str>,
    pub repeated: bool,
    pub values: Vec<Variable>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    Null,
    Bool(bool),
    Number(Decimal),
    Text(Key),
}
impl Literal {
    pub fn cell<'a>(&self) -> Cell<'a> {
        match self {
            Self::Null => Cell::Null,
            Self::Bool(b) => Cell::Bool(*b),
            Self::Number(n) => Cell::Number(*n),
            Self::Text(s) => Cell::String(s.as_str().into()),
        }
    }
    pub fn matches(&self, v: &Cell) -> bool {
        match self {
            Self::Null => v.is_null(),
            Self::Bool(b) => matches!(v, Cell::Bool(x) if x == b),
            Self::Number(n) => matches!(v, Cell::Number(x) if x == n),
            Self::Text(s) => v.text() == Some(s.as_str()),
        }
    }
}
impl<'a> From<&'a Literal> for Cell<'a> {
    fn from(v: &'a Literal) -> Self {
        match v {
            Literal::Text(s) => Cell::Text(s),
            v => v.cell(),
        }
    }
}

/// Gives the names of an expression their slots.
pub trait Names {
    fn root(&self) -> Slot {
        Slot::ROOT
    }
    /// The root is a record on every row where this slot is one, or on all
    /// rows without it.
    fn record(&self) -> Option<Slot> {
        Some(self.root())
    }
    fn slot(&mut self, path: &[Step]) -> Slot;
}

/// What an expression reads from outside, by its number in the program.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Read(u32);
impl Read {
    pub fn index(self) -> usize {
        self.0 as usize
    }
}
/// A path starts at the item of a loop, by the number of loops around it.
/// Outside of them it starts at the input, and is only kept for all of it, or
/// if the program was compiled without slots.
#[derive(Debug)]
pub(super) enum Source {
    Slot(Slot),
    Path(usize, Vec<Step>),
}
impl Source {
    pub fn depth(&self) -> usize {
        match self {
            Self::Slot(_) => 0,
            Self::Path(depth, _) => *depth,
        }
    }
}

pub struct Program {
    pub facts: Facts,
    pub root: Slot,
    pub record: Option<Slot>,
    /// The source of each step, and whether a loop repeats it.
    pub(super) steps: Vec<(std::sync::Arc<str>, bool)>,
    pub(super) body: Block,
    pub(super) count: usize,
    pub(super) dollar: Option<Read>,
    pub(super) draws: bool,
    pub(super) in_turn: bool,
    pub(super) stores: bool,
    pub(super) clock: bool,
    pub(super) sources: Vec<Source>,
}

impl Program {
    pub fn standard(source: &str) -> Result<Self, IsolateError> {
        Self::build(source, ExpressionKind::Standard, false, None)
    }
    pub fn unary(source: &str) -> Result<Self, IsolateError> {
        Self::build(source, ExpressionKind::Unary, false, None)
    }
    /// Work on the slots of a layout, which other programs share.
    pub fn linked(
        source: &str,
        kind: ExpressionKind,
        steps: bool,
        names: &mut dyn Names,
    ) -> Result<Self, IsolateError> {
        Self::build(source, kind, steps, Some(names))
    }
    /// Preserve instruction locations for optional observation of the
    /// intermediate results actually produced by a graph assignment.
    pub fn standard_with_steps(source: &str) -> Result<Self, IsolateError> {
        Self::build(source, ExpressionKind::Standard, true, None)
    }
    pub fn has_steps(&self) -> bool {
        !self.steps.is_empty()
    }
    fn build(
        source: &str,
        kind: ExpressionKind,
        steps: bool,
        scope: Option<&mut dyn Names>,
    ) -> Result<Self, IsolateError> {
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
            root: Some(parsed.root),
            metadata: parsed.metadata,
            scope: scope.map(|names| names as _),
            ..Default::default()
        };
        let dollar = if kind == ExpressionKind::Unary {
            Some(c.source(0, vec![Step::Field("$".into())]))
        } else {
            None
        };
        c.assigns = !c.written(parsed.root).is_empty();
        c.stores = c.assigns && Leaks::written(parsed.root);
        c.whole = c.stores || c.assigns && c.mentions(&None, parsed.root) > 0;
        let mut code = Vec::new();
        let result = c.node(parsed.root, &mut code)?;
        let mut body = Block { code, result };
        if let (Some(last), false) = (
            body.code.last_mut(),
            matches!(Compiler::inner(parsed.root), Node::Assignments { .. }),
        ) {
            last.step = 0
        }
        let facts = c.facts(parsed.root, dollar.is_some());
        let sources = c.sources();
        let root = c.scope.as_ref().map_or(Slot::ROOT, |names| names.root());
        let record = c.scope.as_ref().and_then(|names| names.record());
        Ok(Self {
            facts,
            root,
            record,
            sources,
            steps: c.steps,
            body,
            dollar,
            count: c.peak,
            draws: c.draws > 0,
            in_turn: c.in_turn,
            stores: c.stores,
            clock: c.clock,
        })
    }
    /// The slots read at known addresses, in evaluation order.
    pub fn reads(&self) -> impl Iterator<Item = Slot> + '_ {
        self.sources.iter().filter_map(|source| match source {
            Source::Slot(slot) => Some(*slot),
            Source::Path(0, _) => Some(self.root),
            Source::Path(..) => None,
        })
    }
    /// Does it read all of its input?
    pub fn whole(&self) -> bool {
        self.sources
            .iter()
            .any(|s| matches!(s, Source::Path(0, path) if path.is_empty()))
    }
    /// What loops read of their items.
    pub fn items(&self) -> impl Iterator<Item = &[Step]> {
        self.sources.iter().filter_map(|source| match source {
            Source::Path(1.., path) => Some(&path[..]),
            _ => None,
        })
    }
    pub fn is_unary(&self) -> bool {
        self.dollar.is_some()
    }
    /// Does a loop need its items one after the other?
    pub fn in_turn(&self) -> bool {
        self.in_turn
    }
    pub fn draws(&self) -> bool {
        self.draws
    }
    /// Does it write into records which have other names as well?
    pub fn stores(&self) -> bool {
        self.stores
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
    pub input: Reg,
    pub kind: Loop,
    pub body: Block,
    pub sum: bool,
    /// Registers of an item, filled from registers around the loop.
    pub lifts: Vec<(Reg, Reg)>,
    pub carries: Vec<Carry>,
    /// Items need what earlier items of their row left, or draw after them.
    pub in_turn: bool,
}
/// A name written by items: what a row starts with, what its last item so far
/// left, and the register of an item to take that from.
pub(super) struct Carry {
    pub before: Reg,
    pub after: Reg,
    pub end: Reg,
}

pub(super) enum Op {
    Literal(Literal),
    Read(Read, Lookup),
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
    Fold(Box<Call>, Box<[Reg]>),
    Within(Reg, Box<Test>, Operator),
    Iterate(Box<Iteration>),
    Project(Reg, Box<[Step]>),
    Overlay(Box<Overlay>),
    /// A written value is present, even one that came from a missing input.
    Given(Reg),
    /// Only a record has names to write.
    Writable,
    /// A copy of a record with one more value, as its name shows it.
    Insert(Reg, Key, Reg),
    /// Write into the record itself, for whoever holds it.
    Store(Reg, Key, Reg),
}
/// Without a kind the test chooses. Otherwise `yes` is the right side of a
/// logical operator and `no` keeps the left one. Merges are (to, yes, no).
pub(super) struct Branch {
    pub kind: Option<L>,
    pub yes: Block,
    pub no: Block,
    pub merges: Vec<(Reg, Reg, Reg)>,
}
/// Fields over a record. Other values give way to a record, unless `fixed`.
/// A flag marks a value that a row can be without.
pub(super) struct Overlay {
    pub base: (Reg, bool),
    pub fixed: bool,
    pub fields: Vec<(Key, Reg, bool)>,
}
impl Loop {
    /// The answer of an item that ends the loop.
    pub(super) fn stop(self) -> Option<bool> {
        match self {
            Self::Some | Self::None => Some(true),
            Self::All => Some(false),
            _ => None,
        }
    }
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
    steps: Vec<(std::sync::Arc<str>, bool)>,
    scope: Option<&'a mut (dyn Names + 'a)>,
    paths: Vec<(usize, Vec<Step>)>,
    /// The names of the items of the loops around.
    scopes: Vec<Option<&'a str>>,
    root: Option<&'a Node<'a>>,
    names: Name,
    /// What names hold when an item starts, and whether an item reads that.
    starts: Vec<(Reg, Option<Step>, bool)>,
    lifts: Vec<Vec<(Reg, Reg)>>,
    assigns: bool,
    whole: bool,
    next: usize,
    peak: usize,
    draws: usize,
    in_turn: bool,
    /// Whether assignments write into records, and how many did so far.
    stores: bool,
    stored: usize,
    clock: bool,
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
        self.steps.push((text.into(), !self.scopes.is_empty()));
        id
    }
    fn alias(&self, name: &str) -> Option<usize> {
        let found = self.scopes.iter().rposition(|a| *a == Some(name));
        found.map(|i| i + 1)
    }
    fn source(&mut self, depth: usize, path: Vec<Step>) -> Read {
        let key = (depth, path);
        let known = self.paths.iter().position(|p| *p == key);
        Read(known.unwrap_or_else(|| {
            self.paths.push(key);
            self.paths.len() - 1
        }) as u32)
    }
    fn sources(&mut self) -> Vec<Source> {
        let place = |(depth, path): (usize, Vec<Step>)| match &mut self.scope {
            Some(names) if depth == 0 && !path.is_empty() => Source::Slot(names.slot(&path)),
            _ => Source::Path(depth, path),
        };
        std::mem::take(&mut self.paths)
            .into_iter()
            .map(place)
            .collect()
    }
    fn keys(name: &str) -> Vec<Step> {
        name.split('.').map(|key| Step::Field(key.into())).collect()
    }
    fn block(&mut self, node: &'a Node<'a>) -> Result<Block, Error> {
        let mark = self.next;
        let mut code = Vec::new();
        let result = self.node(node, &mut code)?;
        let result = self.own(result, &mut code);
        self.release(mark);
        Ok(Block { code, result })
    }
    // A block can reuse child registers after their consuming instruction.
    // Its destination remains distinct from all live operands. Registers of
    // names live on.
    fn release(&mut self, mark: usize) {
        if !self.assigns {
            self.next = mark
        }
    }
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
    fn path(&self, n: &'a Node<'a>) -> Option<(usize, Vec<Step>, Lookup)> {
        match n {
            Node::Root => Some((0, vec![], Lookup::Original)),
            Node::Identifier(name) => Some(match self.alias(name) {
                Some(depth) => (depth, vec![], Lookup::Env),
                None => (0, Self::keys(name), Lookup::Env),
            }),
            Node::Pointer if !self.scopes.is_empty() => {
                Some((self.scopes.len(), vec![], Lookup::Env))
            }
            Node::Member { node, property } => {
                let (depth, mut path, mode) = self.path(node)?;
                path.push(match property {
                    Node::String(k) => Step::Field((*k).into()),
                    Node::Number(n) => Step::Index(n.to_u32()? as usize),
                    _ => return None,
                });
                Some((depth, path, mode))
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
            Node::Null | Node::Bool(_) | Node::String(_) | Node::Number(_) => {
                Op::Literal(Self::literal(n).expect("scalar node"))
            }
            Node::Pointer if self.scopes.is_empty() => Op::PointerError,
            Node::Member { .. } | Node::Root | Node::Identifier(_) | Node::Pointer => {
                if let Some((depth, path, mut mode)) = self.path(n) {
                    if matches!(n, Node::Root) {
                        mode = Lookup::Env
                    }
                    if matches!(n,Node::Identifier(k) if self.alias(k).is_none()) {
                        mode = Lookup::Identifier
                    }
                    let op = self.read(depth, path, mode, code);
                    // Adjacent reads of the same live sibling need one load,
                    // unless an assignment stands between them.
                    if let Some(Instruction {
                        dst: prev,
                        op: last,
                        step: noted,
                    }) = code.last()
                    {
                        let text = |step: u32| self.steps.get((step as usize).wrapping_sub(1));
                        let same = match (&op, last) {
                            _ if step > 0 => text(step) == text(*noted),
                            (Op::Read(s, mode), Op::Read(other, lookup)) => {
                                other == s && lookup == mode
                            }
                            _ => false,
                        } && !self.names.holds(*prev);
                        if prev.index() + 1 == dst.index() && same {
                            self.next -= 1;
                            return Ok(*prev);
                        }
                    }
                    op
                } else if let Node::Member { node, property } = n {
                    let a = self.node(node, code)?;
                    Op::Fetch(a, self.node(property, code)?)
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
                        let a = self.own(a, code);
                        self.branch(n, Some(*l), a, right, None)?
                    }
                    Operator::Comparison(C::In | C::NotIn)
                        if self.metadata.is_none() && Self::members(right).is_some() =>
                    {
                        let test = Self::members(right).expect("constant members");
                        Op::Within(a, Box::new(test), *operator)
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
                let a = self.own(a, code);
                self.branch(n, None, a, on_true, Some(on_false))?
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
                    None => self.emit(Op::Literal(Literal::Number(0.into())), code),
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
            Node::Assignments { list, output } => self.assignments(list, *output, code)?,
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
                    FunctionKind::Internal(F::Rand) => self.draws += 1,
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
                match *arguments {
                    _ if self.metadata.is_some() => {
                        Op::Call(Box::new(call), self.args(arguments, code)?)
                    }
                    [Node::FunctionCall {
                        kind: FunctionKind::Closure(Loop::Map),
                        arguments: inner,
                    }] if matches!(kind, FunctionKind::Internal(F::Sum)) => {
                        self.iteration(Loop::Map, inner, true, code)?
                    }
                    [Node::Array(items)] if call.aggregate() && !items.is_empty() => {
                        Op::Fold(Box::new(call), self.args(items, code)?)
                    }
                    _ => Op::Call(Box::new(call), self.args(arguments, code)?),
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
        self.release(mark);
        let step = if matches!(op, Op::Read(..) | Op::Project(..) | Op::Overlay(_))
            && step > 0
            && !self.steps[step as usize - 1].0.contains('[')
        {
            0
        } else {
            step
        };
        match op {
            Op::Project(r, steps) if steps.is_empty() && step == 0 => return Ok(r),
            op => code.push(Instruction { dst, op, step }),
        }
        Ok(dst)
    }
}
