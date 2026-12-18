//! A projection is a property of the parsed input expression, independent
//! of the physical list encoding. Keep the original program for other data.
use super::{Builder, Node, NodeIndex, Origin, Program, Read, Reduced, Ref, Shape, M};
use zen_expression::functions::{ClosureFunction, FunctionKind};
use zen_expression::intellisense::IntelliSense;
use zen_expression::lane::LaneProgram;
use zen_expression::lexer::{LogicalOperator, Operator};
use zen_expression::parser::Node as Ast;
use zen_types::symbol::Symbol;

type Fields = Vec<(Symbol, Symbol)>;

pub(super) struct Source {
    path: String,
    empty: bool,
    fields: Fields,
}

pub(super) struct Projection {
    pub input: Ref,
    pub empty: bool,
    pub fields: Fields,
}

fn unwrap<'a>(mut node: &'a Ast<'a>) -> &'a Ast<'a> {
    while let Ast::Parenthesized(inner) = node {
        node = inner;
    }
    node
}

impl Source {
    pub fn parse(source: &str) -> Option<Self> {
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
                        || fields
                            .iter()
                            .any(|(k, _): &(Symbol, Symbol)| k.as_str() == *name)
                    {
                        return None;
                    }
                    fields.push((Symbol::from(*name), Symbol::from(*field)));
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
            Some(Self {
                path: path.join("."),
                fields,
                empty,
            })
        })?
    }
}

fn plain(name: &str) -> bool {
    !name.contains('.') && Builder::plain(name)
}

impl Builder<'_> {
    // A nullish default on a bound argument is an empty segment, not
    // a computed array. Whole receivers still need fallible Lane lookup.
    pub(super) fn list_argument(
        &mut self,
        node: NodeIndex,
        view: &Node,
        source: Source,
        program: &LaneProgram,
    ) -> (Ref, bool) {
        if view.leaf.is_none() && source.empty && source.fields.is_empty() {
            if let Read::Column(input) = self.read(view, &source.path, None) {
                return (input, true);
            }
        }
        (self.list_field(node, view, source, program, true), false)
    }

    pub(super) fn list_field(
        &mut self,
        node: NodeIndex,
        view: &Node,
        source: Source,
        program: &LaneProgram,
        decision: bool,
    ) -> Ref {
        let out = self.slot(Shape::List);
        // A whole receiver can be a scalar or list. A plain column
        // projection would turn lookup errors into missing values.
        let origin = match view.leaf {
            Some(value) if view.obj.is_none() && view.fields.is_empty() => Origin::List(value),
            Some(_) => Origin::List(self.whole(view)),
            None => Origin::View(view, None),
        };
        let mut op = self.lane(node, Program::Field, program, origin, vec![out]);
        // A decision's transform lives on the host node, unlike an ordinary
        // transform whose Lane program is already on the compiled step.
        if decision {
            op.own = Some(Box::new(Reduced {
                program: program.clone(),
                entries: Box::new([]),
            }));
        }
        let field = match origin {
            Origin::View(_, _) => self.read(view, &source.path, None),
            Origin::List(_) | Origin::Value(_) => Read::Row,
        };
        if let Read::Column(input) = field {
            op.list = Some(Box::new(Projection {
                input,
                empty: source.empty,
                fields: source.fields,
            }));
        }
        self.catalog.emit(op);
        Ref {
            slot: out,
            present: M::All,
        }
    }
}
