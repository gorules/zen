use crate::compiled::merge::Merge;
use zen_expression::Variable;

/// Search a read-only value once per shared container. Decision inputs can
/// reference the same upstream result through many branches of their history.
pub(crate) fn any_nested(value: &Variable, predicate: impl Fn(&Variable) -> bool) -> bool {
    use ahash::{HashSet, HashSetExt};
    use std::rc::Rc;

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn visit(
        value: &Variable,
        seen: &mut HashSet<usize>,
        predicate: &impl Fn(&Variable) -> bool,
    ) -> bool {
        let shared = match value {
            Variable::Object(map) if Rc::strong_count(map) > 1 => Some(Rc::as_ptr(map) as usize),
            Variable::Array(items) if Rc::strong_count(items) > 1 => {
                Some(Rc::as_ptr(items) as usize)
            }
            _ => None,
        };
        if shared.is_some_and(|id| !seen.insert(id)) {
            return false;
        }
        predicate(value)
            || match value {
                Variable::Object(map) => map
                    .borrow()
                    .values()
                    .any(|child| visit(child, seen, predicate)),
                Variable::Array(items) => items
                    .borrow()
                    .iter()
                    .any(|child| visit(child, seen, predicate)),
                _ => false,
            }
    }
    visit(value, &mut HashSet::new(), &predicate)
}

pub(crate) struct Failure;

impl Failure {
    pub const EXPRESSION: &'static str = "Failed to evaluate expression";

    pub fn expression(source: &str) -> String {
        format!(r#"{}: "{source}""#, Self::EXPRESSION)
    }

    pub fn input(error: impl std::fmt::Display) -> String {
        format!("{}: {error}", Self::EXPRESSION)
    }
}

pub(crate) struct Attributes;

impl Attributes {
    pub fn item(pass_through: bool, item: &Variable, output: Variable) -> Variable {
        match pass_through {
            true => item.clone().patch_value(&output),
            false => output,
        }
    }

    pub fn finish(
        output_path: Option<&str>,
        pass_through: bool,
        input: &Variable,
        output: Variable,
    ) -> Variable {
        let output = match output_path {
            Some(path) => {
                let wrapped = Variable::empty_object();
                wrapped.dot_insert(path, output);
                wrapped
            }
            None => output,
        };
        match pass_through {
            true => input.clone().patch_value(&output),
            false => output,
        }
    }
}
