mod adapter;
mod argument;
mod dates;
mod values;

use super::kernels::{Kernel, Result};
use super::runtime::{Domain, Faults, Vector};
use super::ValueRef as Cell;
use crate::compiler::CompilerError;
use crate::functions::{
    defs::FunctionDefinition, internal::imp::NumberSum, DateMethod as M, DeprecatedFunction as D,
    FunctionKind, FunctionRegistry, InternalFunction as F, MethodKind, MethodRegistry,
};
use crate::vm::date::{Duration, DurationUnit};
use crate::vm::{VMError, VmDate};
pub(super) use adapter::Lane;
use adapter::{Builtin, Typed};
pub(super) use argument::{Arg, Env, Input, Rows, Scratch};
use argument::{Layout, List, Moment, Pattern};
use chrono_tz::Tz;
use dates::{Dates, Times};
#[cfg(not(feature = "regex-lite"))]
use regex::Regex;
#[cfg(feature = "regex-lite")]
use regex_lite::Regex;
use rust_decimal::Decimal;
use std::borrow::Cow;
use std::rc::Rc;
pub(super) use values::Items;
use values::{Convert, Math, Text};

pub(super) type Fail = Cow<'static, str>;

pub(super) struct Call {
    function: Option<F>,
    op: &'static str,
    name: String,
    body: Box<dyn Builtin>,
    pattern: Option<Option<Box<Regex>>>,
}
impl Call {
    pub fn function(kind: &FunctionKind, count: usize) -> std::result::Result<Self, CompilerError> {
        let name = kind.to_string();
        let (function, body) = match kind {
            FunctionKind::Internal(f) => (Some(*f), Self::internal(*f)),
            FunctionKind::Deprecated(f) => (None, Self::deprecated(*f)),
            FunctionKind::Closure(_) => return Err(CompilerError::UnknownFunction { name }),
        };
        if !Self::accepts(FunctionRegistry::get_definition(kind), count) {
            let message = "Invalid number of arguments".into();
            return Err(CompilerError::InvalidFunctionCall { name, message });
        }
        Ok(Self {
            function,
            op: "CallFunction",
            name,
            body,
            pattern: None,
        })
    }
    pub fn method(kind: &MethodKind, count: usize) -> std::result::Result<Self, CompilerError> {
        let name = kind.to_string();
        if !Self::accepts(MethodRegistry::get_definition(kind), count + 1) {
            let message = "Invalid number of arguments".into();
            return Err(CompilerError::InvalidMethodCall { name, message });
        }
        let MethodKind::DateMethod(method) = kind;
        Ok(Self {
            function: None,
            op: "CallMethod",
            name,
            body: Self::date_method(*method),
            pattern: None,
        })
    }
    fn accepts(definition: Option<Rc<dyn FunctionDefinition>>, count: usize) -> bool {
        definition.is_some_and(|definition| {
            let min = definition.required_parameters();
            (min..=min + definition.optional_parameters()).contains(&count)
        })
    }
    fn internal(function: F) -> Box<dyn Builtin> {
        match function {
            F::Len => Typed::<(&Arg,), _, _>::new(Items::len),
            F::Contains => Typed::<(&Arg, &Arg, &Env), _, _>::new(Items::contains),
            F::Flatten => Typed::<(List,), _, _>::new(Items::flatten),
            F::Merge => Typed::<(List,), _, _>::new(Items::merge),
            F::MergeDeep => Typed::<(List,), _, _>::new(Items::merge_deep),
            F::Keys => Typed::<(&Arg,), _, _>::new(Items::keys),
            F::Values => Typed::<(&Arg,), _, _>::new(Items::values),

            F::Upper => Typed::<(&str, &Env), _, _>::new(Text::upper),
            F::Lower => Typed::<(&str, &Env), _, _>::new(Text::lower),
            F::Trim => Typed::<(&str,), _, _>::new(Text::trim),
            F::StartsWith => Typed::<(&str, &str), _, _>::new(Text::starts_with),
            F::EndsWith => Typed::<(&str, &str), _, _>::new(Text::ends_with),
            F::Matches => Typed::<(&str, Pattern), _, _>::new(Text::matches),
            F::Extract => Typed::<(&str, Pattern), _, _>::new(Text::extract),
            F::Split => Typed::<(&str, &str), _, _>::new(Text::split),
            F::FuzzyMatch => Typed::<(&Arg, &str), _, _>::new(Text::fuzzy_match),

            F::Abs => Typed::<(Decimal,), _, _>::new(Math::abs),
            F::Floor => Typed::<(Decimal,), _, _>::new(Math::floor),
            F::Ceil => Typed::<(Decimal,), _, _>::new(Math::ceil),
            F::Round => Typed::<(Decimal, Option<u32>), _, _>::new(Math::round),
            F::Trunc => Typed::<(Decimal, Option<u32>), _, _>::new(Math::trunc),
            F::Rand => Typed::<(Decimal, &Env), _, _>::new(Math::rand),
            F::Sum => Typed::<(List,), _, _>::new(Math::sum),
            F::Avg => Typed::<(List,), _, _>::new(Math::avg),
            F::Min => Typed::<(List,), _, _>::new(Math::min),
            F::Max => Typed::<(List,), _, _>::new(Math::max),
            F::Median => Typed::<(List, &Env), _, _>::new(Math::median),
            F::Mode => Typed::<(List, &Env), _, _>::new(Math::mode),

            F::Type => Typed::<(&Arg,), _, _>::new(Convert::type_name),
            F::String => Typed::<(&Arg, &Env), _, _>::new(Convert::string),
            F::Number => Typed::<(&Arg,), _, _>::new(Convert::number),
            F::Bool => Typed::<(&Arg,), _, _>::new(Convert::bool),
            F::IsNumeric => Typed::<(&Arg,), _, _>::new(Convert::is_numeric),

            F::Date => Typed::<(&Arg, Option<Tz>, &Env), _, _>::new(Dates::date),
        }
    }
    fn date_method(method: M) -> Box<dyn Builtin> {
        type Part = (&'static VmDate,);
        type Shift = (&'static VmDate, Duration);
        type Bound = (&'static VmDate, DurationUnit);
        type Pair = (&'static VmDate, Moment, Option<DurationUnit>);
        type Live = (&'static VmDate, &'static Env<'static>);
        match method {
            M::Add => Typed::<Shift, _, _>::new(VmDate::add),
            M::Sub => Typed::<Shift, _, _>::new(VmDate::sub),
            M::Set => Typed::<(&VmDate, DurationUnit, Decimal), _, _>::new(Dates::set),
            M::Format => Typed::<(&VmDate, Option<Layout>, &Env), _, _>::new(Dates::format),
            M::StartOf => Typed::<Bound, _, _>::new(VmDate::start_of),
            M::EndOf => Typed::<Bound, _, _>::new(VmDate::end_of),
            M::Tz => Typed::<(&VmDate, Tz), _, _>::new(VmDate::tz),

            M::Diff => Typed::<Pair, _, _>::new(VmDate::diff),
            M::IsSame => Typed::<Pair, _, _>::new(VmDate::is_same),
            M::IsBefore => Typed::<Pair, _, _>::new(VmDate::is_before),
            M::IsAfter => Typed::<Pair, _, _>::new(VmDate::is_after),
            M::IsSameOrBefore => Typed::<Pair, _, _>::new(VmDate::is_same_or_before),
            M::IsSameOrAfter => Typed::<Pair, _, _>::new(VmDate::is_same_or_after),

            M::Second => Typed::<Part, _, _>::new(Dates::second),
            M::Minute => Typed::<Part, _, _>::new(Dates::minute),
            M::Hour => Typed::<Part, _, _>::new(Dates::hour),
            M::Day => Typed::<Part, _, _>::new(Dates::day),
            M::DayOfYear => Typed::<Part, _, _>::new(Dates::day_of_year),
            M::Week => Typed::<Part, _, _>::new(Dates::week),
            M::Weekday => Typed::<Part, _, _>::new(Dates::weekday),
            M::Month => Typed::<Part, _, _>::new(Dates::month),
            M::Quarter => Typed::<Part, _, _>::new(Dates::quarter),
            M::Year => Typed::<Part, _, _>::new(Dates::year),
            M::Timestamp => Typed::<Part, _, _>::new(Dates::timestamp),
            M::OffsetName => Typed::<Part, _, _>::new(Dates::offset_name),

            M::IsValid => Typed::<Part, _, _>::new(VmDate::is_valid),
            M::IsYesterday => Typed::<Live, _, _>::new(Dates::is_yesterday),
            M::IsToday => Typed::<Live, _, _>::new(Dates::is_today),
            M::IsTomorrow => Typed::<Live, _, _>::new(Dates::is_tomorrow),
            M::IsLeapYear => Typed::<Part, _, _>::new(Dates::is_leap_year),
        }
    }
    fn deprecated(function: D) -> Box<dyn Builtin> {
        type Value = (&'static Arg<'static>, &'static Env<'static>);
        type Bound = (&'static Arg<'static>, &'static str, &'static Env<'static>);
        match function {
            D::Date => Typed::<Value, _, _>::new(Times::date),
            D::Time => Typed::<Value, _, _>::new(Times::time),
            D::Duration => Typed::<(&Arg,), _, _>::new(Times::duration),
            D::Year => Typed::<Value, _, _>::new(Times::year),
            D::DayOfWeek => Typed::<Value, _, _>::new(Times::day_of_week),
            D::DayOfMonth => Typed::<Value, _, _>::new(Times::day_of_month),
            D::DayOfYear => Typed::<Value, _, _>::new(Times::day_of_year),
            D::WeekOfYear => Typed::<Value, _, _>::new(Times::week_of_year),
            D::MonthOfYear => Typed::<Value, _, _>::new(Times::month_of_year),
            D::MonthString => Typed::<Value, _, _>::new(Times::month_string),
            D::DateString => Typed::<Value, _, _>::new(Times::date_string),
            D::WeekdayString => Typed::<Value, _, _>::new(Times::weekday_string),
            D::StartOf => Typed::<Bound, _, _>::new(Times::start_of),
            D::EndOf => Typed::<Bound, _, _>::new(Times::end_of),
        }
    }

    pub fn prepare_pattern(&mut self, pattern: &str) {
        if matches!(self.function, Some(F::Matches | F::Extract)) {
            self.pattern = Some(Regex::new(pattern).ok().map(Box::new))
        }
    }
    pub fn aggregate(&self) -> bool {
        matches!(self.function, Some(F::Min | F::Max | F::Avg | F::Sum))
    }
    pub fn is_type(&self) -> bool {
        self.function == Some(F::Type)
    }
    pub fn keys(&self) -> bool {
        self.function == Some(F::Keys)
    }
    pub fn draws(&self) -> bool {
        self.function == Some(F::Rand)
    }
    pub fn env<'v>(
        &'v self,
        evaluation: Option<&'v super::EvaluationContext>,
        scratch: &'v Scratch,
    ) -> Env<'v> {
        Env {
            evaluation,
            pattern: self.pattern.as_ref(),
            scratch,
        }
    }
    fn error(&self, fail: &str) -> VMError {
        let label = &self.op["Call".len()..];
        Kernel::error(self.op, format!("{label} `{}` failed: {fail}", self.name))
    }
    pub fn row(&self, inputs: &[Input], env: &Env) -> Result<Cell<'static>> {
        self.body.one(inputs, env).map_err(|fail| self.error(&fail))
    }
    pub fn batch<'a>(
        &self,
        inputs: &[Input],
        env: &Env,
        domain: Domain,
        faults: &mut Faults,
        out: &mut Vector<'a>,
    ) {
        if inputs.iter().all(Input::fixed) {
            if let Ok(value) = self.body.one(inputs, env) {
                if !value.is_record() && value.list_len().is_none() {
                    return out.fix(value);
                }
            }
        }
        self.body.many(self, inputs, env, domain, faults, out)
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
