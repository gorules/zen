use super::LaneProgram;
use crate::lexer::{ComparisonOperator, Lexer, LogicalOperator, Operator};
use crate::parser::{Node, Parser};
use crate::IsolateError;
use bumpalo::Bump;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Term {
    Text(Arc<str>),
    Unary(Arc<str>),
    Bool(bool),
    Bind(Arc<[Term; 3]>),
    Choose(Arc<[Term; 3]>),
    Truth(Arc<Term>),
    All(Arc<[Term]>),
    Field(u32),
}

impl Term {
    const MERGED: &'static str = "type($root) == 'object' ? merge([$root, {'$': $}]) : $root";

    pub fn text(source: &str) -> Self {
        Self::Text(Arc::from(source))
    }

    pub fn unary(source: &str) -> Self {
        Self::Unary(Arc::from(source))
    }

    pub fn bind(source: Term, dollar: Term, merged: Term) -> Self {
        Self::Bind(Arc::new([source, dollar, merged]))
    }

    pub fn choose(test: Term, yes: Term, no: Term) -> Self {
        Self::Choose(Arc::new([test, yes, no]))
    }

    pub fn truth(test: Term) -> Self {
        Self::Truth(Arc::new(test))
    }

    pub fn all(tests: Vec<Term>) -> Self {
        Self::All(tests.into())
    }

    pub fn field(at: usize) -> Self {
        Self::Field(at as u32)
    }

    pub fn field_key(at: usize) -> String {
        format!("#{at}")
    }

    pub fn field_at(key: &str) -> Option<usize> {
        key.strip_prefix('#')?.parse().ok()
    }

    pub fn source(&self) -> Option<&str> {
        match self {
            Term::Text(source) | Term::Unary(source) => Some(source),
            _ => None,
        }
    }

    pub fn any(&self, test: &impl Fn(&str) -> bool) -> bool {
        match self {
            Term::Text(source) | Term::Unary(source) => test(source),
            Term::Bool(_) | Term::Field(_) => false,
            Term::Bind(terms) | Term::Choose(terms) => terms.iter().any(|term| term.any(test)),
            Term::Truth(term) => term.any(test),
            Term::All(terms) => terms.iter().any(|term| term.any(test)),
        }
    }

    pub(crate) fn node<'b>(&'b self, bump: &'b Bump) -> Result<&'b Node<'b>, IsolateError> {
        let node = match self {
            Term::Text(source) => return Self::parse(bump, source, false),
            Term::Unary(source) => return Self::parse(bump, source, true),
            Term::Bool(value) => Node::Bool(*value),
            Term::Field(at) => Node::Parenthesized(bump.alloc(Node::Identifier(
                bump.alloc_str(&Self::field_key(*at as usize)),
            ))),
            Term::Bind(terms) => {
                let [source, dollar, merged] = &**terms;
                let dollar = dollar.node(bump)?;
                let root = match merged {
                    Term::Bool(false) => None,
                    Term::Bool(true) => Some(Self::parse(bump, Self::MERGED, false)?),
                    merged => Some(&*bump.alloc(Node::Conditional {
                        condition: merged.node(bump)?,
                        on_true: Self::parse(bump, Self::MERGED, false)?,
                        on_false: &Node::Root,
                    })),
                };
                let root = match root {
                    Some(root) => Some(Self::substituted(bump, root, dollar, None)?),
                    None => None,
                };
                return Self::substituted(bump, source.node(bump)?, dollar, root);
            }
            Term::Choose(terms) => Node::Conditional {
                condition: terms[0].node(bump)?,
                on_true: terms[1].node(bump)?,
                on_false: terms[2].node(bump)?,
            },
            Term::Truth(test) => Node::Binary {
                left: test.node(bump)?,
                operator: Operator::Comparison(ComparisonOperator::Equal),
                right: &Node::Bool(true),
            },
            Term::All(tests) => {
                let mut tests = tests.iter();
                let first = tests
                    .next()
                    .map_or(Ok(&Node::Bool(true)), |t| t.node(bump))?;
                return tests.try_fold(first, |left, right| {
                    Ok(&*bump.alloc(Node::Binary {
                        left,
                        operator: Operator::Logical(LogicalOperator::And),
                        right: right.node(bump)?,
                    }))
                });
            }
        };
        Ok(bump.alloc(node))
    }

    fn substituted<'b>(
        bump: &'b Bump,
        node: &'b Node<'b>,
        dollar: &'b Node<'b>,
        root: Option<&'b Node<'b>>,
    ) -> Result<&'b Node<'b>, IsolateError> {
        LaneProgram::substituted(bump, node, dollar, root)
            .ok_or_else(|| LaneProgram::unsupported("cell"))
    }

    fn parse<'b>(
        bump: &'b Bump,
        source: &'b str,
        unary: bool,
    ) -> Result<&'b Node<'b>, IsolateError> {
        let tokens = Lexer::new().tokenize(bump, source)?;
        let parser = Parser::try_new(&tokens, bump)?;
        let parsed = match unary {
            true => parser.unary().parse(),
            false => parser.standard().parse(),
        };
        parsed.error()?;
        Ok(parsed.root)
    }
}
