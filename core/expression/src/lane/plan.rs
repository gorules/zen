//! Parsed inputs shared by every specialization of a Lane program.
//!
//! The parser borrows a scratch arena. Save the resolved tree in child-first
//! order so that a new instruction layout can borrow it without retaining the
//! lexer, source spans or parser arena. Shared subexpressions keep their
//! identity, including repeated references to one labelled random draw.

use super::compile::Stages;
use super::{Const, Hints, LaneCompiler, Node, Program, Term};
use crate::compiler::CompilerError;
use crate::functions::{FunctionKind, MethodKind};
use crate::lexer::{Bracket, LogicalOperator, Operator};
use bumpalo::Bump;
use rust_decimal::Decimal;
use std::sync::Arc;

type Id = usize;
type Pairs = Box<[(Id, Id)]>;

#[derive(Debug)]
enum Expr {
    Null,
    Bool(bool),
    Number(Decimal),
    String(Box<str>),
    Identifier(Box<str>),
    Pointer,
    Root,
    Template(Box<[Id]>),
    Array(Box<[Id]>),
    Object(Pairs),
    Assignments(Pairs, Option<Id>),
    Closure(Id, Option<Box<str>>),
    Parenthesized(Id),
    Member(Id, Id),
    Slice(Id, Option<Id>, Option<Id>),
    Interval(Id, Id, Bracket, Bracket),
    Conditional(Id, Id, Id),
    Unary(Id, Operator),
    Binary(Id, Id, Operator),
    Call(FunctionKind, Box<[Id]>),
    Method(MethodKind, Id, Box<[Id]>),
}

#[derive(Default)]
struct Capture<'a> {
    nodes: Vec<Expr>,
    // Most trees are small. Keep pointer identity without allocating a
    // hash table until a tree outgrows the inline list.
    first: smallvec::SmallVec<[*const Node<'a>; 16]>,
    index: Option<ahash::HashMap<*const Node<'a>, Id>>,
}

impl<'a> Capture<'a> {
    fn list(&mut self, items: &[&'a Node<'a>]) -> Box<[Id]> {
        items.iter().map(|n| self.save(n)).collect()
    }

    fn pairs(&mut self, items: &[(&'a Node<'a>, &'a Node<'a>)]) -> Pairs {
        items
            .iter()
            .map(|(k, v)| (self.save(k), self.save(v)))
            .collect()
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn save(&mut self, node: &'a Node<'a>) -> Id {
        let ptr = std::ptr::from_ref(node);
        let known = match &self.index {
            Some(index) => index.get(&ptr).copied(),
            None => self.first.iter().position(|&p| p == ptr),
        };
        if let Some(id) = known {
            return id;
        }
        let expr = match node {
            Node::Null => Expr::Null,
            Node::Bool(v) => Expr::Bool(*v),
            Node::Number(v) => Expr::Number(*v),
            Node::String(v) => Expr::String((*v).into()),
            Node::Identifier(v) => Expr::Identifier((*v).into()),
            Node::Pointer => Expr::Pointer,
            Node::Root => Expr::Root,
            Node::TemplateString(items) => Expr::Template(self.list(items)),
            Node::Array(items) => Expr::Array(self.list(items)),
            Node::Object(items) => Expr::Object(self.pairs(items)),
            Node::Assignments { list, output } => {
                Expr::Assignments(self.pairs(list), output.map(|v| self.save(v)))
            }
            Node::Closure { body, alias } => Expr::Closure(self.save(body), alias.map(Into::into)),
            Node::Parenthesized(v) => Expr::Parenthesized(self.save(v)),
            Node::Member { node, property } => Expr::Member(self.save(node), self.save(property)),
            Node::Slice { node, from, to } => Expr::Slice(
                self.save(node),
                from.map(|v| self.save(v)),
                to.map(|v| self.save(v)),
            ),
            Node::Interval {
                left,
                right,
                left_bracket,
                right_bracket,
            } => Expr::Interval(
                self.save(left),
                self.save(right),
                *left_bracket,
                *right_bracket,
            ),
            Node::Conditional {
                condition,
                on_true,
                on_false,
            } => Expr::Conditional(
                self.save(condition),
                self.save(on_true),
                self.save(on_false),
            ),
            Node::Unary { node, operator } => Expr::Unary(self.save(node), *operator),
            Node::Binary {
                left,
                right,
                operator,
            } => Expr::Binary(self.save(left), self.save(right), *operator),
            Node::FunctionCall { kind, arguments } => {
                Expr::Call(kind.clone(), self.list(arguments))
            }
            Node::MethodCall {
                kind,
                this,
                arguments,
            } => Expr::Method(kind.clone(), self.save(this), self.list(arguments)),
            Node::Error { .. } => unreachable!("only successfully compiled roots are retained"),
        };
        let id = self.nodes.len();
        self.nodes.push(expr);
        if let Some(index) = &mut self.index {
            index.insert(ptr, id);
        } else {
            self.first.push(ptr);
            if self.first.len() == self.first.inline_size() {
                self.index = Some(self.first.iter().copied().zip(0..).collect());
            }
        }
        id
    }
}

impl Expr {
    fn view<'a>(&'a self, arena: &'a Bump, nodes: &[&'a Node<'a>]) -> Node<'a> {
        let at = |id: Id| nodes[id];
        let list = |ids: &[Id]| -> &'a [&'a Node<'a>] {
            arena.alloc_slice_fill_iter(ids.iter().copied().map(at))
        };
        let pairs = |ids: &[(Id, Id)]| -> &'a [(&'a Node<'a>, &'a Node<'a>)] {
            arena.alloc_slice_fill_iter(ids.iter().map(|&(k, v)| (at(k), at(v))))
        };
        match self {
            Expr::Null => Node::Null,
            Expr::Bool(v) => Node::Bool(*v),
            Expr::Number(v) => Node::Number(*v),
            Expr::String(v) => Node::String(v),
            Expr::Identifier(v) => Node::Identifier(v),
            Expr::Pointer => Node::Pointer,
            Expr::Root => Node::Root,
            Expr::Template(items) => Node::TemplateString(list(items)),
            Expr::Array(items) => Node::Array(list(items)),
            Expr::Object(items) => Node::Object(pairs(items)),
            Expr::Assignments(items, output) => Node::Assignments {
                list: pairs(items),
                output: output.map(at),
            },
            Expr::Closure(body, alias) => Node::Closure {
                body: at(*body),
                alias: alias.as_deref(),
            },
            Expr::Parenthesized(v) => Node::Parenthesized(at(*v)),
            Expr::Member(n, p) => Node::Member {
                node: at(*n),
                property: at(*p),
            },
            Expr::Slice(n, from, to) => Node::Slice {
                node: at(*n),
                from: from.map(at),
                to: to.map(at),
            },
            Expr::Interval(l, r, lb, rb) => Node::Interval {
                left: at(*l),
                right: at(*r),
                left_bracket: *lb,
                right_bracket: *rb,
            },
            Expr::Conditional(test, yes, no) => Node::Conditional {
                condition: at(*test),
                on_true: at(*yes),
                on_false: at(*no),
            },
            Expr::Unary(n, op) => Node::Unary {
                node: at(*n),
                operator: *op,
            },
            Expr::Binary(l, r, op) => Node::Binary {
                left: at(*l),
                right: at(*r),
                operator: *op,
            },
            Expr::Call(kind, args) => Node::FunctionCall {
                kind: kind.clone(),
                arguments: list(args),
            },
            Expr::Method(kind, n, args) => Node::MethodCall {
                kind: kind.clone(),
                this: at(*n),
                arguments: list(args),
            },
        }
    }
}

#[derive(Debug)]
enum Input {
    // A single root is always the last node in postorder. Only projections
    // need to share their nodes independently of the surrounding plan.
    Single {
        term: Term,
        nodes: Box<[Expr]>,
    },
    Entries {
        stages: Stages,
        nodes: Arc<[Expr]>,
        roots: Box<[(Box<str>, Id)]>,
        independent: bool,
    },
}

#[derive(Debug)]
pub(super) struct Plan {
    input: Input,
    pub labels: Box<[u64]>,
}

impl Plan {
    pub fn single(term: Term, root: &Node, label: u64) -> Self {
        let mut capture = Capture::default();
        capture.save(root);
        Self {
            input: Input::Single {
                term,
                nodes: capture.nodes.into_boxed_slice(),
            },
            labels: if label == 0 {
                Box::default()
            } else {
                Box::new([label])
            },
        }
    }

    pub fn term(&self) -> Option<&Term> {
        match &self.input {
            Input::Single { term, .. } => Some(term),
            _ => None,
        }
    }

    pub fn entries(stages: Stages, roots: &[(&str, &Node)], labels: &[u64]) -> Self {
        let mut capture = Capture::default();
        let roots = roots
            .iter()
            .map(|(name, root)| (Box::from(*name), capture.save(root)))
            .collect();
        let labels = if labels.iter().any(|&x| x != 0) {
            labels.into()
        } else {
            Box::default()
        };
        let independent = stages.projects_outputs()
            && !capture.nodes.iter().any(|expr| match expr {
                Expr::Root => true,
                Expr::Identifier(name) => name.as_ref() == "$",
                _ => false,
            });
        Self {
            input: Input::Entries {
                stages,
                roots,
                independent,
                nodes: capture.nodes.into(),
            },
            labels,
        }
    }

    // Projection never renumbers random sites. The planner may remove
    // independent outputs, but cannot reorder them or change their scope.
    pub fn project(&self, indices: &[usize]) -> Option<Self> {
        let Input::Entries {
            stages,
            roots,
            nodes,
            independent: true,
        } = &self.input
        else {
            return None;
        };
        if indices.is_empty() || indices.windows(2).any(|w| w[0] >= w[1]) {
            return None;
        }
        let roots = indices
            .iter()
            .map(|&i| roots.get(i).cloned())
            .collect::<Option<Box<[_]>>>()?;
        let labels = if self.labels.is_empty() {
            Box::default()
        } else {
            indices
                .iter()
                .map(|&i| self.labels.get(i).copied().unwrap_or(0))
                .collect()
        };
        Some(Self {
            input: Input::Entries {
                stages: *stages,
                roots,
                nodes: nodes.clone(),
                independent: true,
            },
            labels,
        })
    }

    pub fn read(&self, index: usize) -> Option<(String, Option<Const>)> {
        let Input::Entries {
            roots,
            nodes,
            independent: true,
            ..
        } = &self.input
        else {
            return None;
        };
        let mut id = roots.get(index)?.1;
        let mut fallback = None;
        if let Expr::Binary(left, right, Operator::Logical(LogicalOperator::NullishCoalescing)) =
            &nodes[id]
        {
            fallback = Some(match &nodes[*right] {
                Expr::Bool(v) => Const::Bool(*v),
                Expr::Number(v) => Const::Number(*v),
                Expr::String(v) => Const::String(Arc::from(v.as_ref())),
                _ => return None,
            });
            id = *left;
        }
        let mut path = Vec::new();
        while let Expr::Member(parent, key) = &nodes[id] {
            let Expr::String(name) = &nodes[*key] else {
                return None;
            };
            if !zen_types::path::DotPath::plain(name) {
                return None;
            }
            path.push(name.as_ref());
            id = *parent;
        }
        let Expr::Identifier(head) = &nodes[id] else {
            return None;
        };
        if head.starts_with(['$', '#']) || !zen_types::path::DotPath::plain(head) {
            return None;
        }
        path.push(head);
        path.reverse();
        Some((path.join("."), fallback))
    }

    pub fn lower(&self, hints: Option<&Hints>) -> Result<Program, CompilerError> {
        let arena = Bump::new();
        let exprs: &[Expr] = match &self.input {
            Input::Single { nodes, .. } => nodes,
            Input::Entries { nodes, .. } => nodes,
        };
        let mut nodes: Vec<&Node> = Vec::with_capacity(exprs.len());
        for expr in exprs {
            nodes.push(arena.alloc(expr.view(&arena, &nodes)));
        }
        match &self.input {
            Input::Single { .. } => LaneCompiler::compile_located(
                nodes.last().expect("single plan has a root"),
                hints,
                self.labels.first().copied().unwrap_or(0),
            ),
            Input::Entries { stages, roots, .. } => {
                let roots: Vec<_> = roots
                    .iter()
                    .map(|(key, id)| (key.as_ref(), nodes[*id]))
                    .collect();
                LaneCompiler::stages(&roots, *stages, hints, &self.labels)
            }
        }
    }
}
