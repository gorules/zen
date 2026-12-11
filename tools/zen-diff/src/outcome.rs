use serde_json::{json, Value};
use std::cell::RefCell;
use std::fmt::Write;
use std::panic::AssertUnwindSafe;
use zen_engine::EvaluationError;
use zen_expression::Variable;

#[derive(Debug, Clone)]
pub enum Outcome {
    Value(Variable),
    Error { kind: String, message: String },
    Panic(String),
}

impl Outcome {
    pub fn graph(error: &EvaluationError) -> Outcome {
        if let EvaluationError::Policy(error) = error {
            return Self::policy(error);
        }
        let mut value = serde_json::to_value(error).unwrap_or_else(|_| json!(error.to_string()));
        if let Some(map) = value.as_object_mut() {
            map.remove("trace");
        }
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| Self::variant(&format!("{error:?}")));
        Outcome::Error {
            kind,
            message: value.to_string(),
        }
    }

    pub fn policy(error: &zen_engine::policy::EvaluationError) -> Outcome {
        let message = match error {
            zen_engine::policy::EvaluationError::InputValidationFailed { errors } => {
                let mut errors = errors.clone();
                errors.sort_by(|a, b| {
                    (&a.path, &a.expected, &a.got).cmp(&(&b.path, &b.expected, &b.got))
                });
                format!("InputValidationFailed {{ errors: {errors:?} }}")
            }
            zen_engine::policy::EvaluationError::ExpressionFailed {
                policy_path,
                block_id,
                expression,
                source,
                ..
            } => format!(
                "ExpressionFailed {{ policy_path: {policy_path:?}, block_id: {block_id:?}, expression: {expression:?}, source: {source:?} }}"
            ),
            other => format!("{other:?}"),
        };
        Outcome::Error {
            kind: Self::variant(&message),
            message,
        }
    }

    fn variant(debug: &str) -> String {
        debug
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .next()
            .unwrap_or_default()
            .to_string()
    }

    pub fn json(&self) -> Value {
        match self {
            Outcome::Value(value) => value.to_value(),
            Outcome::Error { kind, message } => json!({"!error": kind, "message": message}),
            Outcome::Panic(message) => json!({"!panic": message}),
        }
    }
}

pub struct Recall(Vec<Option<Outcome>>);

impl Recall {
    pub fn new(rows: usize) -> Recall {
        Recall(vec![None; rows])
    }

    pub fn get(&mut self, base: Option<usize>, compute: impl FnOnce() -> Outcome) -> Outcome {
        match base.and_then(|base| self.0.get_mut(base)) {
            Some(slot) => slot.get_or_insert_with(compute).clone(),
            None => compute(),
        }
    }
}

pub struct Key;

impl Key {
    pub fn of(goals: &[std::sync::Arc<str>], input: &Variable) -> String {
        let mut out = String::new();
        for goal in goals {
            let _ = write!(out, "{goal}|");
        }
        Self::write(input, &mut out);
        out
    }

    fn write(variable: &Variable, out: &mut String) {
        match variable {
            Variable::Null => out.push('n'),
            Variable::Bool(b) => out.push(if *b { 't' } else { 'f' }),
            Variable::Number(n) => {
                let _ = write!(out, "#{n};");
            }
            Variable::String(s) => {
                let _ = write!(out, "s{}:{s}", s.len());
            }
            Variable::Dynamic(d) => {
                let text = d.to_string();
                let _ = write!(out, "d{}{}:{text}", d.type_name(), text.len());
            }
            Variable::Array(items) => {
                out.push('[');
                for item in items.borrow().iter() {
                    Self::write(item, out);
                    out.push(',');
                }
                out.push(']');
            }
            Variable::Object(map) => {
                let map = map.borrow();
                let mut entries: Vec<_> = map.iter().collect();
                entries.sort_by(|a, b| a.0.cmp(b.0));
                out.push('{');
                for (key, value) in entries {
                    let _ = write!(out, "{}:{key}=", key.len());
                    Self::write(value, out);
                    out.push(',');
                }
                out.push('}');
            }
        }
    }
}

pub struct Guard;

impl Guard {
    thread_local! {
        static LAST: RefCell<String> = const { RefCell::new(String::new()) };
    }

    pub fn install() {
        std::panic::set_hook(Box::new(|info| {
            let message = info
                .payload()
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| info.payload().downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default();
            let location = info
                .location()
                .map(|l| format!("{}:{}", l.file(), l.line()))
                .unwrap_or_default();
            Self::LAST.with_borrow_mut(|last| *last = format!("{message} at {location}"));
        }));
    }

    pub fn catch<T>(work: impl FnOnce() -> T) -> Result<T, String> {
        std::panic::catch_unwind(AssertUnwindSafe(work))
            .map_err(|_| Self::LAST.with_borrow_mut(std::mem::take))
    }
}
