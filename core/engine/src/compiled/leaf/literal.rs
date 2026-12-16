use zen_expression::lane::{LaneProgram, LaneRunner, Scaled};
use zen_expression::{Scope, Variable};

#[derive(Debug, Clone)]
pub(crate) enum Literal {
    Null,
    Bool(bool),
    Num(rust_decimal::Decimal),
    Str(std::sync::Arc<str>),
    Array(Vec<Literal>),
    Object(Vec<(std::sync::Arc<str>, Literal)>),
}

impl Literal {
    pub fn constant(runner: &mut LaneRunner, program: &LaneProgram) -> Option<Literal> {
        let p = program.program();
        if p.read_sites().len() != 0 || p.has_dynamic_scope() || !p.timeless() {
            return None;
        }
        match runner
            .evaluate_one(
                program,
                &zen_expression::context::EvaluationContext::default(),
                &Scope::default(),
            )
            .ok()?
        {
            Variable::Null => Some(Literal::Null),
            Variable::Bool(b) => Some(Literal::Bool(b)),
            Variable::Number(n) => Some(Literal::Num(n)),
            Variable::String(s) => Some(Literal::Str(std::sync::Arc::from(&*s))),
            _ => None,
        }
    }

    pub fn variable(&self) -> Variable {
        match self {
            Literal::Null => Variable::Null,
            Literal::Bool(b) => Variable::Bool(*b),
            Literal::Num(n) => Variable::Number(*n),
            Literal::Str(s) => Variable::String(s.as_ref().into()),
            Literal::Array(items) => {
                Variable::from_array(items.iter().map(Literal::child).collect())
            }
            Literal::Object(fields) => {
                let mut map = zen_types::variable::VariableMap::with_capacity(fields.len());
                for (key, value) in fields {
                    map.insert(key.as_ref().into(), value.child());
                }
                Variable::from_object(map)
            }
        }
    }

    // Keep the common scalar path free of stack checks.
    fn child(&self) -> Variable {
        match self {
            Literal::Array(_) | Literal::Object(_) => self.nested(),
            _ => self.variable(),
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn nested(&self) -> Variable {
        self.variable()
    }

    pub fn equals(&self, value: &Variable) -> bool {
        match (self, value) {
            (Literal::Null, Variable::Null) => true,
            (Literal::Bool(a), Variable::Bool(b)) => a == b,
            (Literal::Num(a), Variable::Number(b)) => a == b,
            (Literal::Str(a), Variable::String(b)) => a.as_ref() == b.as_ref() as &str,
            (Literal::Array(items), Variable::Array(values)) => {
                let values = values.borrow();
                items.len() == values.len()
                    && items
                        .iter()
                        .zip(values.iter())
                        .all(|(item, value)| item.equals(value))
            }
            (Literal::Object(fields), Variable::Object(map)) => {
                let map = map.borrow();
                fields.len() == map.len()
                    && fields.iter().all(|(key, field)| {
                        map.get_str(key).is_some_and(|value| field.equals(value))
                    })
            }
            _ => false,
        }
    }

    pub fn deep(&self) -> bool {
        match self {
            Literal::Object(_) => true,
            Literal::Array(items) => items.iter().any(Literal::deep),
            _ => false,
        }
    }

    pub fn scaled(&self) -> Option<(i64, u8)> {
        match self {
            Literal::Num(n) => Scaled::parts(n),
            _ => None,
        }
    }

    pub fn of(value: &Variable) -> Option<Literal> {
        match value {
            Variable::Null => Some(Literal::Null),
            Variable::Bool(b) => Some(Literal::Bool(*b)),
            Variable::Number(n) => Some(Literal::Num(*n)),
            Variable::String(s) => Some(Literal::Str(std::sync::Arc::from(s.as_ref() as &str))),
            Variable::Array(items) => items
                .borrow()
                .iter()
                .map(Literal::of)
                .collect::<Option<Vec<_>>>()
                .map(Literal::Array),
            Variable::Object(fields) => fields
                .borrow()
                .iter()
                .map(|(key, value)| {
                    Some((
                        std::sync::Arc::from(key.as_ref() as &str),
                        Literal::of(value)?,
                    ))
                })
                .collect::<Option<Vec<_>>>()
                .map(Literal::Object),
            _ => None,
        }
    }
}
