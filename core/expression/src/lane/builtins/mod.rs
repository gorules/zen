use super::ValueRef as Cell;
use super::compiler::Reg;
use super::kernels::{Kernel, Result};
use crate::Variable;
use crate::compiler::CompilerError;
use crate::functions::internal::imp::NumberSum;
use crate::functions::{
    FunctionKind, FunctionRegistry, InternalFunction as F, MethodKind, MethodRegistry,
    arguments::Arguments, defs::FunctionDefinition,
};
use smallvec::SmallVec;
use std::rc::Rc;

pub(super) struct Call {
    definition: Rc<dyn FunctionDefinition>,
    name: String,
    kind: Kind,
}
enum Kind {
    Function(FunctionKind),
    Method,
}

impl Call {
    pub(super) fn is_draw(&self) -> bool {
        matches!(self.kind, Kind::Function(FunctionKind::Internal(F::Rand)))
    }
    pub fn function(kind: &FunctionKind, count: usize) -> std::result::Result<Self, CompilerError> {
        let definition = FunctionRegistry::get_definition(kind).ok_or_else(|| {
            CompilerError::UnknownFunction {
                name: kind.to_string(),
            }
        })?;
        Self::new(
            definition,
            kind.to_string(),
            Kind::Function(kind.clone()),
            count,
        )
    }
    pub fn method(kind: &MethodKind, count: usize) -> std::result::Result<Self, CompilerError> {
        let definition =
            MethodRegistry::get_definition(kind).ok_or_else(|| CompilerError::UnknownFunction {
                name: kind.to_string(),
            })?;
        Self::new(definition, kind.to_string(), Kind::Method, count + 1)
    }
    fn new(
        definition: Rc<dyn FunctionDefinition>,
        name: String,
        kind: Kind,
        count: usize,
    ) -> std::result::Result<Self, CompilerError> {
        let min = definition.required_parameters();
        if !(min..=min + definition.optional_parameters()).contains(&count) {
            let message = "Invalid number of arguments".into();
            return Err(match kind {
                Kind::Function(_) => CompilerError::InvalidFunctionCall { name, message },
                Kind::Method => CompilerError::InvalidMethodCall { name, message },
            });
        }
        Ok(Self {
            definition,
            name,
            kind,
        })
    }
    pub fn invoke<'a, 'r>(
        &self,
        args: &[Reg],
        get: impl Fn(Reg) -> &'r Cell<'a>,
    ) -> Result<Cell<'a>>
    where
        'a: 'r,
    {
        if let Kind::Function(FunctionKind::Internal(f)) = &self.kind {
            let first = args.first().map(|r| get(*r));
            match (f, first) {
                (F::Type, Some(v)) if v.is_record() => return Ok(Cell::Text("object")),
                (F::Type, Some(v)) if v.list_len().is_some() => return Ok(Cell::Text("array")),
                (F::Bool | F::IsNumeric, Some(v)) if v.is_record() || v.list_len().is_some() => {
                    return Ok(Cell::Bool(matches!(f, F::Bool)));
                }
                (F::Keys, Some(v)) if v.list_len().is_some() => {
                    let indices = (0..v.list_len().unwrap())
                        .map(|i| Variable::Number(i.into()))
                        .collect();
                    return Ok(Variable::from_array(indices).into());
                }
                (F::Len, Some(v)) => {
                    if let Some(n) = v.list_len().or_else(|| v.text().map(str::len)) {
                        return Ok(Cell::Number(n.into()));
                    }
                }
                (F::Sum, Some(v)) => {
                    if let Some(len) = v.list_len() {
                        let mut sum = Sum::default();
                        for i in 0..len {
                            sum.add(&v.element(i))
                        }
                        return sum.finish();
                    }
                }
                (F::Abs, Some(Cell::Number(n))) => return Ok(Cell::Number(n.abs())),
                (F::Floor, Some(Cell::Number(n))) => return Ok(Cell::Number(n.floor())),
                (F::Ceil, Some(Cell::Number(n))) => return Ok(Cell::Number(n.ceil())),
                _ => {}
            }
        }
        let scratch: SmallVec<[Variable; 4]>;
        let borrowed = match args {
            [r] => match get(*r) {
                Cell::Owned(v) => Some(std::slice::from_ref(v)),
                _ => None,
            },
            _ => None,
        };
        let values = if let Some(values) = borrowed {
            values
        } else {
            scratch = args.iter().map(|r| get(*r).materialize()).collect();
            scratch.as_slice()
        };
        self.definition
            .call(Arguments(values))
            .map(Cell::from)
            .map_err(|e| {
                let (op, label) = match self.kind {
                    Kind::Function(_) => ("CallFunction", "Function"),
                    Kind::Method => ("CallMethod", "Method"),
                };
                Kernel::error(op, format!("{label} `{}` failed: {e}", self.name))
            })
    }
}

/// V1 validates the entire number array before checking overflow. Either
/// error must wait until all map bodies have run successfully.
#[derive(Default)]
pub(super) struct Sum(NumberSum);
impl Sum {
    pub fn add(&mut self, v: &Cell) {
        self.0.add(v.number())
    }
    pub fn finish<'a>(self) -> Result<Cell<'a>> {
        self.0.finish().map(Cell::Number).map_err(|message| {
            Kernel::error("CallFunction", format!("Function `sum` failed: {message}"))
        })
    }
}
