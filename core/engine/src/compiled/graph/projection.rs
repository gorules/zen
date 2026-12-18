//! Lower literal list projections without evaluating the selector twice.
use crate::compiled::runtime::{Key, Selector};
use zen_expression::functions::{ClosureFunction, FunctionKind};
use zen_expression::intellisense::IntelliSense;
use zen_expression::lexer::{LogicalOperator, Operator};
use zen_expression::parser::Node as Ast;

fn unwrap<'a>(mut node: &'a Ast<'a>) -> &'a Ast<'a> {
    while let Ast::Parenthesized(inner) = node {
        node = inner;
    }
    node
}

pub(super) fn list(source: &str, program: zen_expression::lane::LaneProgram) -> Option<Selector> {
    IntelliSense::new().with_ast(source, false, |root, _| {
        let mut node = unwrap(root);
        let mut fields = Vec::new();
        if let Ast::FunctionCall {
            kind: FunctionKind::Closure(ClosureFunction::Map),
            arguments,
        } = node
        {
            let [input, closure] = *arguments else {
                return None;
            };
            let Ast::Closure { body, alias: None } = closure else {
                return None;
            };
            let Ast::Object(entries) = unwrap(body) else {
                return None;
            };
            for &(key, value) in *entries {
                let Ast::String(name) = key else { return None };
                let Ast::Member {
                    node: Ast::Pointer,
                    property: Ast::String(field),
                } = unwrap(value)
                else {
                    return None;
                };
                if !plain(name)
                    || !plain(field)
                    || fields.iter().any(|(k, _): &(Key, Key)| k.as_ref() == *name)
                {
                    return None;
                }
                fields.push((Key::from(*name), Key::from(*field)));
            }
            if fields.is_empty() {
                return None;
            }
            node = unwrap(input);
        }
        let mut empty = false;
        if let Ast::Binary {
            left,
            operator: Operator::Logical(LogicalOperator::NullishCoalescing),
            right,
        } = node
        {
            if !matches!(unwrap(right), Ast::Array(items) if items.is_empty()) {
                return None;
            }
            empty = true;
            node = unwrap(left);
        }
        if !empty && fields.is_empty() {
            return None;
        }
        let mut path = Vec::new();
        while let Ast::Member {
            node: base,
            property: Ast::String(name),
        } = node
        {
            if !plain(name) {
                return None;
            }
            path.push(*name);
            node = unwrap(base);
        }
        let Ast::Identifier(name) = node else {
            return None;
        };
        if !plain(name) {
            return None;
        }
        path.push(*name);
        path.reverse();
        Some(Selector::List {
            path: path.join(".").into(),
            fields,
            empty,
            program,
        })
    })?
}

fn plain(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}
