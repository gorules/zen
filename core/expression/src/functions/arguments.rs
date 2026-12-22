use crate::variable::DynamicVariable;
use crate::Variable;
use anyhow::Context;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use std::cell::RefCell;
use std::ops::Deref;
use zen_types::rccell::RcCell;

/// Defaults for expression evaluation. Reusing these options starts a new
/// evaluation each time, with no shared random state.
#[derive(Debug, Default, Clone, Copy)]
pub struct RuntimeOptions {
    /// A fixed UTC instant, or the current time at the start of evaluation.
    pub now: Option<DateTime<Utc>>,
    /// A deterministic draw sequence, or the normal random source if omitted.
    pub seed: Option<u64>,
}

/// Shared by all expressions, selections and nested calls in one run.
pub struct EvaluationContext {
    pub now: DateTime<Utc>,
    rng: Option<RefCell<fastrand::Rng>>,
}

impl RuntimeOptions {
    /// Share this context across bindings to advance one stream.
    pub fn start(self) -> EvaluationContext {
        EvaluationContext {
            now: self.now.unwrap_or_else(crate::vm::date::utc_now),
            rng: self
                .seed
                .map(|seed| RefCell::new(fastrand::Rng::with_seed(seed))),
        }
    }
}

pub struct Arguments<'a> {
    pub values: &'a [Variable],
    pub evaluation: Option<&'a EvaluationContext>,
}

impl<'a> Deref for Arguments<'a> {
    type Target = [Variable];

    fn deref(&self) -> &'a Self::Target {
        self.values
    }
}

impl<'a> Arguments<'a> {
    pub fn new(values: &'a [Variable]) -> Self {
        Self {
            values,
            evaluation: None,
        }
    }
    pub fn now(&self) -> DateTime<Utc> {
        self.evaluation
            .map(|b| b.now)
            .unwrap_or_else(crate::vm::date::utc_now)
    }
    pub fn draw(&self, range: std::ops::RangeInclusive<i64>) -> i64 {
        match self.evaluation.and_then(|b| b.rng.as_ref()) {
            Some(rng) => rng.borrow_mut().i64(range),
            None => fastrand::i64(range),
        }
    }

    pub fn ovar(&self, pos: usize) -> Option<&'a Variable> {
        self.values.get(pos)
    }

    pub fn var(&self, pos: usize) -> anyhow::Result<&'a Variable> {
        self.ovar(pos)
            .with_context(|| format!("Argument on {pos} position out of bounds"))
    }

    pub fn obool(&self, pos: usize) -> anyhow::Result<Option<bool>> {
        match self.ovar(pos) {
            Some(v) => v
                .as_bool()
                .map(Some)
                .with_context(|| format!("Argument on {pos} is not a bool")),
            None => Ok(None),
        }
    }

    pub fn bool(&self, pos: usize) -> anyhow::Result<bool> {
        self.obool(pos)?
            .with_context(|| format!("Argument on {pos} position is not a valid bool"))
    }

    pub fn ostr(&self, pos: usize) -> anyhow::Result<Option<&'a str>> {
        match self.ovar(pos) {
            Some(v) => v
                .as_str()
                .map(Some)
                .with_context(|| format!("Argument on {pos} is not a string")),
            None => Ok(None),
        }
    }

    pub fn str(&self, pos: usize) -> anyhow::Result<&'a str> {
        self.ostr(pos)?
            .with_context(|| format!("Argument on {pos} position is not a valid string"))
    }

    pub fn onumber(&self, pos: usize) -> anyhow::Result<Option<Decimal>> {
        match self.ovar(pos) {
            Some(v) => v
                .as_number()
                .map(Some)
                .with_context(|| format!("Argument on {pos} is not a number")),
            None => Ok(None),
        }
    }

    pub fn number(&self, pos: usize) -> anyhow::Result<Decimal> {
        self.onumber(pos)?
            .with_context(|| format!("Argument on {pos} position is not a valid number"))
    }

    pub fn oarray(&self, pos: usize) -> anyhow::Result<Option<RcCell<Vec<Variable>>>> {
        match self.ovar(pos) {
            Some(v) => v
                .as_array()
                .map(Some)
                .with_context(|| format!("Argument on {pos} is not a array")),
            None => Ok(None),
        }
    }

    pub fn array(&self, pos: usize) -> anyhow::Result<RcCell<Vec<Variable>>> {
        self.oarray(pos)?
            .with_context(|| format!("Argument on {pos} position is not a valid array"))
    }

    pub fn oobject(
        &self,
        pos: usize,
    ) -> anyhow::Result<Option<RcCell<crate::variable::VariableMap>>> {
        match self.ovar(pos) {
            Some(v) => v
                .as_object()
                .map(Some)
                .with_context(|| format!("Argument on {pos} is not a object")),
            None => Ok(None),
        }
    }

    pub fn object(&self, pos: usize) -> anyhow::Result<RcCell<crate::variable::VariableMap>> {
        self.oobject(pos)?
            .with_context(|| format!("Argument on {pos} position is not a valid object"))
    }

    pub fn odynamic<T: DynamicVariable + 'static>(&self, pos: usize) -> anyhow::Result<Option<&T>> {
        match self.ovar(pos) {
            None => Ok(None),
            Some(s) => Ok(s.dynamic::<T>()),
        }
    }

    pub fn dynamic<T: DynamicVariable + 'static>(&self, pos: usize) -> anyhow::Result<&T> {
        self.odynamic(pos)?
            .with_context(|| format!("Argument on {pos} position is not a valid dynamic"))
    }
}
