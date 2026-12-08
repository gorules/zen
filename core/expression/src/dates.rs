use crate::variable::Variable;
use crate::vm::date::VmDate;
use std::rc::Rc;

pub struct DateValue;

impl DateValue {
    pub fn from_text(text: &str) -> Option<Variable> {
        VmDate::from_text(text).map(|date| Variable::Dynamic(Rc::new(date)))
    }

    pub fn from_text_in(text: &str, tz: crate::context::Timezone) -> Option<Variable> {
        VmDate::from_text_in(text, tz).map(|date| Variable::Dynamic(Rc::new(date)))
    }

    pub fn is_text(text: &str) -> bool {
        VmDate::parses(text)
    }

    pub fn plain_in(text: &str, tz: crate::context::Timezone) -> Option<Option<Variable>> {
        VmDate::plain_in(text, tz).map(|date| date.map(|date| Variable::Dynamic(Rc::new(date))))
    }

    pub fn plain_valid(text: &str) -> Option<bool> {
        VmDate::plain_parses(text)
    }

    pub fn read_in(text: &str, tz: crate::context::Timezone) -> Option<Variable> {
        Self::plain_in(text, tz).unwrap_or_else(|| Self::from_text_in(text, tz))
    }

    pub fn valid(text: &str) -> bool {
        Self::plain_valid(text).unwrap_or_else(|| Self::is_text(text))
    }

    pub fn reads(text: &str) -> bool {
        crate::lane::date::Date::remembered(text, crate::context::system_timezone()).is_valid()
    }

    pub fn source_text(value: &Variable) -> Option<Variable> {
        let text = value.dynamic::<VmDate>()?.source()?;
        Some(Variable::String(text.into()))
    }

    pub fn source(value: &Variable) -> Option<&str> {
        value.dynamic::<VmDate>()?.source()
    }

    pub fn is(value: &Variable) -> bool {
        matches!(value, Variable::Dynamic(dynamic) if dynamic.type_name() == "date")
    }
}
