use super::compiler::Reg;
use super::kernels::{Kernel, Result};
use super::ValueRef as Cell;
use crate::compiler::CompilerError;
use crate::functions::internal::imp::NumberSum;
use crate::functions::{
    arguments::Arguments, defs::FunctionDefinition, FunctionKind, FunctionRegistry,
    InternalFunction as F, MethodKind, MethodRegistry,
};
use crate::vm::date::DynamicVariableExt;
use crate::Variable;
#[cfg(not(feature = "regex-lite"))]
use regex::Regex;
#[cfg(feature = "regex-lite")]
use regex_lite::Regex;
use rust_decimal::{prelude::ToPrimitive, RoundingStrategy};
use smallvec::SmallVec;
use std::rc::Rc;

pub(super) struct Call {
    kind: Kind,
    name: String,
    pattern: Option<Option<Box<Regex>>>,
}
enum Kind {
    Function(FunctionKind),
    Method(MethodKind),
}
impl Kind {
    fn definition(&self) -> Option<Rc<dyn FunctionDefinition>> {
        match self {
            Self::Function(kind) => FunctionRegistry::get_definition(kind),
            Self::Method(kind) => MethodRegistry::get_definition(kind),
        }
    }
}

impl Call {
    pub fn function(kind: &FunctionKind, count: usize) -> std::result::Result<Self, CompilerError> {
        Self::new(kind.to_string(), Kind::Function(kind.clone()), count)
    }
    pub fn method(kind: &MethodKind, count: usize) -> std::result::Result<Self, CompilerError> {
        Self::new(kind.to_string(), Kind::Method(kind.clone()), count + 1)
    }
    pub fn prepare_pattern(&mut self, pattern: &str) {
        if matches!(
            self.kind,
            Kind::Function(FunctionKind::Internal(F::Matches | F::Extract))
        ) {
            self.pattern = Some(Regex::new(pattern).ok().map(Box::new))
        }
    }
    fn new(name: String, kind: Kind, count: usize) -> std::result::Result<Self, CompilerError> {
        let Some(definition) = kind.definition() else {
            return Err(CompilerError::UnknownFunction { name });
        };
        let min = definition.required_parameters();
        if !(min..=min + definition.optional_parameters()).contains(&count) {
            let message = "Invalid number of arguments".into();
            return Err(match kind {
                Kind::Function(_) => CompilerError::InvalidFunctionCall { name, message },
                Kind::Method(_) => CompilerError::InvalidMethodCall { name, message },
            });
        }
        Ok(Self {
            kind,
            name,
            pattern: None,
        })
    }
    fn is(&self, f: F) -> bool {
        matches!(&self.kind, Kind::Function(FunctionKind::Internal(k)) if *k == f)
    }
    pub(super) fn aggregate(&self) -> bool {
        matches!(
            self.kind,
            Kind::Function(FunctionKind::Internal(F::Min | F::Max | F::Avg | F::Sum))
        )
    }
    /// The result never borrows the input. Validate numeric elements even
    /// after overflow, as the original array conversion precedes arithmetic.
    pub(super) fn fold<'v>(
        &self,
        n: usize,
        mut get: impl FnMut(usize) -> Cell<'v>,
    ) -> Result<Cell<'static>> {
        let error = |msg: &str| {
            Kernel::error(
                "CallFunction",
                format!("Function `{}` failed: {msg}", self.name),
            )
        };
        let Kind::Function(FunctionKind::Internal(f)) = &self.kind else {
            unreachable!()
        };
        if matches!(f, F::Avg | F::Sum) {
            let mut sum = NumberSum::default();
            for i in 0..n {
                sum.add(get(i).number())
            }
            let total = sum.finish().map_err(error)?;
            return Ok(Cell::Number(if matches!(f, F::Avg) {
                total
                    .checked_div(n.into())
                    .ok_or_else(|| error("Empty array"))?
            } else {
                total
            }));
        }
        if n == 0 {
            return Err(error("Empty array"));
        }
        let min = matches!(f, F::Min);
        let invalid = || error("Expected a number array");
        let first = get(0);
        if let Some(mut best) = first.number() {
            for i in 1..n {
                let v = get(i).number().ok_or_else(invalid)?;
                if (v < best) == min {
                    best = v
                }
            }
            return Ok(Cell::Number(best));
        }
        let date = |item: Cell<'v>| match item {
            Cell::Owned(Variable::Dynamic(d)) => d.as_date().cloned().ok_or_else(invalid),
            _ => Err(invalid()),
        };
        let mut best = date(first)?;
        for i in 1..n {
            let v = date(get(i))?;
            if (v < best) == min {
                best = v
            }
        }
        Ok(Cell::Owned(Variable::Dynamic(Rc::new(best))))
    }
    pub(super) fn length(&self) -> bool {
        self.is(F::Len)
    }
    pub(super) fn is_type(&self) -> bool {
        self.is(F::Type)
    }
    pub(super) fn keys(&self) -> bool {
        self.is(F::Keys)
    }
    pub fn invoke<'a, 'r>(
        &self,
        args: &[Reg],
        get: impl Fn(Reg) -> &'r Cell<'a>,
        evaluation: Option<&super::EvaluationContext>,
    ) -> Result<Cell<'a>>
    where
        'a: 'r,
    {
        if let Some(regex) = &self.pattern {
            // Validate the argument before surfacing an invalid literal.
            // Other input types still use the ordinary argument diagnostics.
            if let Some(text) = get(args[0]).text() {
                let re = regex.as_ref().ok_or_else(|| {
                    Kernel::error(
                        "CallFunction",
                        format!(
                            "Function `{}` failed: Invalid regular expression",
                            self.name
                        ),
                    )
                })?;
                if self.is(F::Matches) {
                    return Ok(Cell::Bool(re.is_match(text)));
                }
                let groups = re
                    .captures(text)
                    .map(|c| {
                        c.iter()
                            .flatten()
                            .map(|m| Variable::String(m.as_str().into()))
                            .collect()
                    })
                    .unwrap_or_default();
                return Ok(Variable::from_array(groups).into());
            }
        }
        if let Kind::Function(FunctionKind::Internal(f)) = &self.kind {
            let first = args.first().map(|r| get(*r));
            if let (F::Round | F::Trunc, Some(Cell::Number(n))) = (f, first) {
                let places = match args.get(1).map(|r| get(*r)) {
                    None => Some(0),
                    Some(places) => places.number().and_then(|n| n.to_u32()),
                };
                if let Some(places) = places {
                    return Ok(Cell::Number(match f {
                        F::Trunc => n.trunc_with_scale(places),
                        _ => {
                            n.round_dp_with_strategy(places, RoundingStrategy::MidpointAwayFromZero)
                        }
                    }));
                }
            }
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
                (_, Some(v)) if self.aggregate() && v.list_len().is_some() => {
                    return self.fold(v.list_len().unwrap(), |i| v.element(i));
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
        self.kind
            .definition()
            .expect("registered function")
            .call(Arguments { values, evaluation })
            .map(Cell::from)
            .map_err(|e| {
                let (op, label) = match self.kind {
                    Kind::Function(_) => ("CallFunction", "Function"),
                    Kind::Method(_) => ("CallMethod", "Method"),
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
