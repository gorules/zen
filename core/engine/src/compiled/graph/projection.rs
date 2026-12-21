//! Account for history and literal list projections before linking.
use crate::compiled::runtime::{add_member, HistoryRead, HistorySites, Key, Selector};
use zen_expression::functions::{ClosureFunction, FunctionKind, InternalFunction};
use zen_expression::intellisense::IntelliSense;
use zen_expression::lexer::{ComparisonOperator, LogicalOperator, Operator};
use zen_expression::parser::Node as Ast;
use zen_types::path::DotPath;

fn unwrap<'a>(mut node: &'a Ast<'a>) -> &'a Ast<'a> {
    while let Ast::Parenthesized(inner) = node {
        node = inner;
    }
    node
}

// Only value positions preserve the reserved field around the payload.
// A property, object key, condition, closure or builtin can turn that
// same payload into visible data. Count those uses in the full walk below
// but never credit them here.
#[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
fn returned_roots<'a>(node: &'a Ast<'a>) -> usize {
    match unwrap(node) {
        Ast::Root => 1,
        Ast::Array(items) => items.iter().map(|item| returned_roots(item)).sum(),
        Ast::Object(entries) => entries.iter().map(|(_, v)| returned_roots(v)).sum(),
        Ast::Conditional {
            on_true, on_false, ..
        } => returned_roots(on_true) + returned_roots(on_false),
        _ => 0,
    }
}

// Account for every root and history reference. A static property other
// than $nodes, type(), and keys() cannot expose the history payload. A
// dynamic site lookup with a known suffix reads those members of any
// live definition. A null test observes the container or site's presence.
// Escaping a site or reading its injected $nodes can expose ancestors.
pub(super) fn history(demand: &mut HistoryRead, source: &str, unary: bool) {
    use std::cell::{Cell, RefCell};

    if !source.contains('$') || matches!(demand, HistoryRead::Whole) {
        return;
    }
    if matches!(demand, HistoryRead::ReturnedRoot) {
        // A later expression could inspect a previous result through $.
        *demand = HistoryRead::Whole;
        return;
    }
    let result =
        IntelliSense::new().with_ast(source, unary, |root, _| {
            let references = Cell::new(0usize);
            let resolved = Cell::new(0usize);
            let fields = RefCell::new(Vec::<Key>::new());
            let sites = RefCell::new(None::<HistorySites>);
            let version = |name: &str| {
                sites
                    .borrow_mut()
                    .get_or_insert_default()
                    .version(DotPath::escape(name).as_ref().into());
            };
            // walk visits each member before its base. Count the maximal
            // static chain once, even when the same program has unnamed Lane
            // sites (an index, closure or a read of the root shape).
            let nested = Cell::new(0usize);
            let escaped = Cell::new(false);
            root.walk(|node| {
                let consumes = match node {
                    Ast::Root | Ast::Identifier("$nodes") => {
                        references.set(references.get() + 1);
                        false
                    }
                    Ast::Member { .. } if nested.get() != 0 => {
                        nested.set(nested.get() - 1);
                        false
                    }
                    Ast::Member {
                        node: base,
                        property: Ast::String(key),
                    } => {
                        if matches!(unwrap(base), Ast::Identifier("$nodes")) {
                            version(key);
                            true
                        } else if matches!(unwrap(base), Ast::Root) {
                            plain(key)
                        } else {
                            let mut parts = smallvec::SmallVec::<[&str; 4]>::new();
                            let mut current = node;
                            while let Ast::Member {
                                node: parent,
                                property: Ast::String(name),
                            } = current
                            {
                                if matches!(unwrap(parent), Ast::Identifier("$nodes"))
                                    || !DotPath::plain(name)
                                {
                                    break;
                                }
                                parts.push(*name);
                                current = unwrap(parent);
                            }
                            if let Ast::Member {
                                node: base,
                                property,
                            } = current
                            {
                                if parts.is_empty()
                                    || !matches!(unwrap(base), Ast::Identifier("$nodes"))
                                {
                                    return;
                                }
                                // Skip just the inner member nodes on this spine. The
                                // key expression itself is walked and accounted for too.
                                nested.set(parts.len());
                                parts.reverse();
                                if parts.contains(&"$nodes") {
                                    // An ancestor is visible through the complete named
                                    // record. A dynamic choice can expose any record.
                                    match unwrap(property) {
                                        Ast::String(name) => version(name),
                                        _ => escaped.set(true),
                                    }
                                } else {
                                    let path = parts.join(".");
                                    match unwrap(property) {
                                        Ast::String(name) => fields.borrow_mut().push(Key::from(
                                            format!("{}.{path}", DotPath::escape(name)),
                                        )),
                                        _ => add_member(
                                            &mut sites.borrow_mut().get_or_insert_default().members,
                                            path.into(),
                                        ),
                                    }
                                }
                                true
                            } else {
                                false
                            }
                        }
                    }
                    Ast::Binary {
                        left,
                        operator:
                            Operator::Comparison(
                                ComparisonOperator::Equal | ComparisonOperator::NotEqual,
                            ),
                        right,
                    } => match (unwrap(left), unwrap(right)) {
                        (Ast::Null, other) | (other, Ast::Null) => match other {
                            // The root test needs the same binding as
                            // type($root), without reading any history.
                            Ast::Root => true,
                            Ast::Identifier("$nodes") => {
                                // Like type($nodes), this needs the injected
                                // object but no entries or parent versions.
                                sites.borrow_mut().get_or_insert_default();
                                true
                            }
                            Ast::Member { node, property }
                                if matches!(unwrap(node), Ast::Identifier("$nodes")) =>
                            {
                                match unwrap(property) {
                                    Ast::String(site) => {
                                        // Do not also count the operand as a value read.
                                        nested.set(1);
                                        fields
                                            .borrow_mut()
                                            .push(DotPath::escape(site).as_ref().into());
                                    }
                                    _ => sites.borrow_mut().get_or_insert_default().presence = true,
                                }
                                true
                            }
                            _ => false,
                        },
                        _ => false,
                    },
                    Ast::FunctionCall {
                        kind:
                            FunctionKind::Internal(
                                kind @ (InternalFunction::Type | InternalFunction::Keys),
                            ),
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
                        if matches!(arg, Ast::Identifier("$nodes")) {
                            sites.borrow_mut().get_or_insert_default().keys |=
                                matches!(kind, InternalFunction::Keys);
                            true
                        } else {
                            matches!(arg, Ast::Root)
                        }
                    }
                    _ => false,
                };
                if consumes {
                    resolved.set(resolved.get() + 1);
                }
            });
            let returned = references.get() > 0
                && resolved.get() == 0
                && returned_roots(root) == references.get();
            (
                references.get(),
                resolved.get(),
                fields.into_inner(),
                sites.into_inner(),
                escaped.get(),
                returned,
            )
        });
    match result {
        Some((0, _, _, _, _, _)) => {}
        Some((_, _, _, _, _, true)) if matches!(demand, HistoryRead::None) => {
            *demand = HistoryRead::ReturnedRoot;
        }
        Some((uses, resolved, fields, sites, false, _)) if uses == resolved => {
            if matches!(demand, HistoryRead::None) {
                *demand = HistoryRead::Fields(Vec::new());
            }
            if let (Some(_), HistoryRead::Fields(named)) = (&sites, &mut *demand) {
                *demand = HistoryRead::Sites(Box::new(HistorySites {
                    named: std::mem::take(named),
                    ..Default::default()
                }));
            }
            let keys = match demand {
                HistoryRead::Fields(keys) => keys,
                HistoryRead::Sites(all) => {
                    if let Some(sites) = sites {
                        all.keys |= sites.keys;
                        all.presence |= sites.presence;
                        for version in sites.versions {
                            all.version(version);
                        }
                        for member in sites.members {
                            add_member(&mut all.members, member);
                        }
                    }
                    &mut all.named
                }
                _ => unreachable!(),
            };
            for key in fields {
                // A whole field already exposes every descendant.
                // A site-only key is a null test, not a field read.
                if keys.iter().any(|prior| {
                    prior == &key || prior.contains('.') && DotPath::under(&key, prior)
                }) {
                    continue;
                }
                if key.contains('.') {
                    keys.retain(|prior| !DotPath::under(prior, &key));
                }
                keys.push(key);
            }
        }
        _ => *demand = HistoryRead::Whole,
    }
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
