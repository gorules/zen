//! Lower literal list projections without evaluating the selector twice.
use crate::compiled::runtime::{Key, Selector};
use zen_expression::functions::{ClosureFunction, FunctionKind, InternalFunction};
use zen_expression::intellisense::IntelliSense;
use zen_expression::lexer::{LogicalOperator, Operator};
use zen_expression::parser::Node as Ast;

fn unwrap<'a>(mut node: &'a Ast<'a>) -> &'a Ast<'a> {
    while let Ast::Parenthesized(inner) = node {
        node = inner;
    }
    node
}

// Account for every root and history reference. A static property other
// than $nodes, type(), and keys() cannot expose the history payload. A
// direct $nodes.<site>.<field> reads a local snapshot. All other uses,
// including dynamic keys or forwarding the entire scope, keep full history.
pub(super) fn history(entries: &[(&str, &str)]) -> Option<std::sync::Arc<[Key]>> {
    use std::cell::{Cell, RefCell};

    let fields = RefCell::new(Vec::new());
    let mut parser = IntelliSense::new();
    for &(_, source) in entries {
        let safe = parser.with_ast(source, false, |root, _| {
            let references = Cell::new(0usize);
            let resolved = Cell::new(0usize);
            root.walk(|node| {
                let consumes = match node {
                    Ast::Root | Ast::Identifier("$nodes") => {
                        references.set(references.get() + 1);
                        false
                    }
                    Ast::Member {
                        node,
                        property: Ast::String(key),
                    } => match unwrap(node) {
                        Ast::Root => plain(key),
                        Ast::Member {
                            node: Ast::Identifier("$nodes"),
                            property: Ast::String(site),
                        } if plain(site) && plain(key) => {
                            let path = Key::from(format!("{site}.{key}"));
                            if !fields.borrow().contains(&path) {
                                fields.borrow_mut().push(path);
                            }
                            true
                        }
                        _ => false,
                    },
                    Ast::FunctionCall {
                        kind:
                            FunctionKind::Internal(InternalFunction::Type | InternalFunction::Keys),
                        arguments,
                    } if arguments.len() == 1 => {
                        let arg = unwrap(arguments[0]);
                        let arg = match arg {
                            Ast::Binary {
                                left,
                                operator: Operator::Logical(LogicalOperator::NullishCoalescing),
                                ..
                            } => unwrap(left),
                            _ => arg,
                        };
                        matches!(arg, Ast::Root)
                    }
                    _ => false,
                };
                if consumes {
                    resolved.set(resolved.get() + 1);
                }
            });
            references.get() == resolved.get()
        })?;
        if !safe {
            return None;
        }
    }
    Some(fields.into_inner().into())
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
            program: program.into(),
        })
    })?
}

fn plain(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}
