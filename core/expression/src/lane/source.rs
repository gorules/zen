use super::Const;
use crate::functions::{FunctionKind, InternalFunction};
use crate::lexer::{ComparisonOperator, Identifier, Lexer, LogicalOperator, Operator, TokenKind};
use crate::parser::{Node, Parser};
use crate::variable::Variable;
use bumpalo::Bump;
use rust_decimal::Decimal;
use std::cell::Cell;

pub struct SourceInfo;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Summary {
    parses: bool,
    scalar: bool,
    dollar: bool,
    env: bool,
    root: bool,
    nodes: bool,
    rand: bool,
    roots: usize,
    fields: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reads {
    pub root: bool,
    pub nodes: bool,
}

impl SourceInfo {
    fn any(source: &str, test: fn(&Summary) -> bool) -> bool {
        Self::scan(source, false, test)
    }

    fn scan(source: &str, unary: bool, test: fn(&Summary) -> bool) -> bool {
        if source.trim().is_empty() {
            return false;
        }
        let summary = Self::summary(source, unary);
        !summary.parses || test(&summary)
    }

    fn summary(source: &str, unary: bool) -> Summary {
        if let Some(node) = Self::plain(source) {
            let compared = Node::Binary {
                left: &Node::Identifier("$"),
                operator: Operator::Comparison(ComparisonOperator::Equal),
                right: &node,
            };
            return Self::summarised(match unary {
                true => &compared,
                false => &node,
            });
        }
        Self::parsed(source, unary)
    }

    fn parsed(source: &str, unary: bool) -> Summary {
        let bump = Bump::new();
        let mut lexer = Lexer::new();
        let Ok(tokens) = lexer.tokenize(&bump, source) else {
            return Summary::default();
        };
        let Ok(parser) = Parser::try_new(&tokens, &bump) else {
            return Summary::default();
        };
        let parsed = match unary {
            true => parser.unary().parse(),
            false => parser.standard().parse(),
        };
        if parsed.error().is_err() {
            return Summary::default();
        }
        Self::summarised(parsed.root)
    }

    fn plain(source: &str) -> Option<Node<'_>> {
        let text = source.trim_matches([' ', '\n', '\t']);
        let bytes = text.as_bytes();
        match (text, bytes.first()?) {
            ("null", _) => Some(Node::Null),
            ("true", _) => Some(Node::Bool(true)),
            ("false", _) => Some(Node::Bool(false)),
            (_, &quote @ (b'"' | b'\'')) => {
                let inner = text.get(1..text.len().checked_sub(1)?)?;
                (bytes.len() >= 2
                    && bytes[bytes.len() - 1] == quote
                    && !inner.as_bytes().contains(&quote))
                .then_some(Node::String(inner))
            }
            (_, b'0'..=b'9') => {
                let dots = bytes.iter().filter(|b| **b == b'.').count();
                let digits = bytes.iter().all(|b| b.is_ascii_digit() || *b == b'.');
                match digits && dots <= 1 && bytes[bytes.len() - 1] != b'.' {
                    true => Decimal::from_str_exact(text).ok().map(Node::Number),
                    false => None,
                }
            }
            _ => None,
        }
    }

    pub fn constant(source: &str) -> Option<Variable> {
        Self::plain(source)
            .and_then(|node| Const::of(&node))
            .map(|constant| constant.variable())
    }

    fn summarised(root: &Node) -> Summary {
        let summary = Cell::new(Summary {
            parses: true,
            scalar: Self::scalar_node(root),
            ..Summary::default()
        });
        let at = &summary;
        root.walk(move |node| {
            let mut next = at.get();
            match node {
                Node::Root => {
                    next.root = true;
                    next.roots += 1;
                }
                Node::Identifier(name) => {
                    next.dollar |= *name == "$";
                    next.env |= *name != "$";
                    next.nodes |= *name == "$nodes";
                }
                Node::FunctionCall {
                    kind: FunctionKind::Internal(InternalFunction::Rand),
                    ..
                } => next.rand = true,
                _ => {}
            }
            if let Node::Member {
                node: Node::Root,
                property: Node::String(key),
            } = node
            {
                if *key != "$" {
                    next.fields += 1;
                }
            }
            at.set(next);
        });
        summary.get()
    }

    pub fn reads(source: &str, unary: bool) -> Reads {
        let failed = Reads {
            root: true,
            nodes: true,
        };
        if source.trim().is_empty() {
            return Reads::default();
        }
        let summary = Self::summary(source, unary);
        match (summary.parses, summary.root) {
            (false, _) | (true, true) => failed,
            (true, false) => Reads {
                root: false,
                nodes: summary.nodes,
            },
        }
    }

    pub fn reads_whole_root(source: &str, unary: bool) -> bool {
        if source.trim().is_empty() {
            return false;
        }
        let summary = Self::summary(source, unary);
        !summary.parses || summary.roots != summary.fields
    }

    pub fn with_dollar(source: &str, value: &str) -> Option<String> {
        let bump = Bump::new();
        let mut lexer = Lexer::new();
        let tokens = lexer.tokenize(&bump, source).ok()?;
        let mut out = String::with_capacity(source.len() + value.len() + 2);
        let mut at = 0usize;
        for token in tokens.iter() {
            if token.kind != TokenKind::Identifier(Identifier::ContextReference) {
                continue;
            }
            let (start, end) = (token.span.0 as usize, token.span.1 as usize);
            out.push_str(source.get(at..start)?);
            out.push('(');
            out.push_str(value);
            out.push(')');
            at = end;
        }
        out.push_str(source.get(at..)?);
        Some(out)
    }

    pub fn renamed(source: &str, unary: bool, from: &str, to: &str) -> Option<String> {
        if !source.contains(from) {
            return Some(source.to_string());
        }
        let bump = Bump::new();
        let mut lexer = Lexer::new();
        let tokens = lexer.tokenize(&bump, source).ok()?;
        let parser = Parser::try_new(&tokens, &bump).ok()?;
        let parsed = match unary {
            true => parser.unary().parse(),
            false => parser.standard().parse(),
        };
        if parsed.error().is_err() {
            return None;
        }
        let uses = Cell::new(0usize);
        let shadowed = Cell::new(false);
        let (uses_ref, shadowed_ref) = (&uses, &shadowed);
        parsed.root.walk(move |node| match node {
            Node::Identifier(name) if *name == from => uses_ref.set(uses_ref.get() + 1),
            Node::Closure {
                alias: Some(alias), ..
            } if *alias == from => shadowed_ref.set(true),
            _ => {}
        });
        if shadowed.get() {
            return None;
        }
        let tokens = tokens.iter().collect::<Vec<_>>();
        let sites: Vec<(usize, usize)> = tokens
            .iter()
            .enumerate()
            .filter(|(at, token)| {
                token.kind == TokenKind::Literal
                    && token.value == from
                    && !at.checked_sub(1).is_some_and(|before| {
                        tokens[before].kind == TokenKind::Operator(Operator::Dot)
                    })
            })
            .map(|(_, token)| (token.span.0 as usize, token.span.1 as usize))
            .collect();
        if sites.len() != uses.get() {
            return None;
        }
        let mut out = String::with_capacity(source.len() + sites.len() * to.len());
        let mut at = 0usize;
        for (start, end) in sites {
            if source.get(start..end)? != from {
                return None;
            }
            out.push_str(source.get(at..start)?);
            out.push_str(to);
            at = end;
        }
        out.push_str(source.get(at..)?);
        Self::parses(&out, unary).then_some(out)
    }

    pub fn scalar(source: &str) -> bool {
        if source.trim().is_empty() {
            return true;
        }
        let summary = Self::summary(source, false);
        summary.parses && summary.scalar
    }

    fn scalar_node(node: &Node) -> bool {
        match node {
            Node::Null
            | Node::Bool(_)
            | Node::Number(_)
            | Node::String(_)
            | Node::TemplateString(_)
            | Node::Interval { .. }
            | Node::Unary { .. } => true,
            Node::Parenthesized(inner) => Self::scalar_node(inner),
            Node::Conditional {
                on_true, on_false, ..
            } => Self::scalar_node(on_true) && Self::scalar_node(on_false),
            Node::Binary {
                left,
                operator,
                right,
            } => match operator {
                Operator::Arithmetic(_) | Operator::Comparison(_) => true,
                Operator::Logical(
                    LogicalOperator::And | LogicalOperator::Or | LogicalOperator::NullishCoalescing,
                ) => Self::scalar_node(left) && Self::scalar_node(right),
                _ => false,
            },
            _ => false,
        }
    }

    pub fn draws(source: &str) -> bool {
        source.as_bytes().windows(4).any(|w| w == b"rand")
            && (Self::scan(source, false, |s| s.rand) || Self::scan(source, true, |s| s.rand))
    }

    pub fn parses(source: &str, unary: bool) -> bool {
        Self::summary(source, unary).parses
    }

    pub fn reads_dollar(source: &str) -> bool {
        Self::any(source, |s| s.dollar)
    }

    pub fn reads_env(source: &str) -> bool {
        Self::scan(source, true, |s| s.env || s.root)
    }

    pub fn reads_root(source: &str) -> bool {
        Self::any(source, |s| s.root)
    }
}

#[cfg(test)]
mod tests {
    use super::SourceInfo;
    use crate::lane::LaneProgram;

    #[test]
    fn plain_sources_match_the_parser() {
        let sources = [
            "1",
            "0",
            "007",
            "1.50",
            "0.0",
            "12345678901234567890",
            "123456789012345678901234567890123",
            "1.",
            ".5",
            "1..2",
            "1_000",
            "1e3",
            "-1",
            "+1",
            "1 + 2",
            " 42 ",
            "\t7\n",
            "\r7",
            "'a'",
            "\"a\"",
            "''",
            "\"\"",
            "'it\"s'",
            "\"it's\"",
            "'a' + 'b'",
            "'a\\'",
            "'unterminated",
            "`x`",
            "true",
            "false",
            "null",
            " true ",
            "True",
            "nul",
            "truex",
            "$",
            "x",
            "[1, 2]",
            "",
            "   ",
            "'",
            "\"",
        ];
        for source in sources {
            for unary in [false, true] {
                assert_eq!(
                    SourceInfo::summary(source, unary),
                    SourceInfo::parsed(source, unary),
                    "{source:?} unary {unary}"
                );
            }
            let slow = LaneProgram::standard(source).ok().and_then(|p| p.literal());
            if let Some(fast) = SourceInfo::constant(source) {
                assert_eq!(
                    Some(format!("{fast:?}")),
                    slow.map(|v| format!("{v:?}")),
                    "{source:?}"
                );
            }
        }
    }
}
