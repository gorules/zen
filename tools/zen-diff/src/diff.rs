use crate::outcome::{Key, Outcome};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fmt::Write;
use zen_expression::Variable;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    Panic,
    Value,
    Type,
    Missing,
    Extra,
    Length,
    Order,
    V2Error,
    V2Ok,
    #[serde(rename = "error-kind")]
    ErrorType,
    NullVsMissing,
    NumberFormat,
    ErrorMessage,
    V1Panic,
    InputMutated,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Panic => "panic",
            Kind::Value => "value",
            Kind::Type => "type",
            Kind::Missing => "missing",
            Kind::Extra => "extra",
            Kind::Length => "length",
            Kind::Order => "order",
            Kind::V2Error => "v2-error",
            Kind::V2Ok => "v2-ok",
            Kind::ErrorType => "error-kind",
            Kind::NullVsMissing => "null-vs-missing",
            Kind::NumberFormat => "number-format",
            Kind::ErrorMessage => "error-message",
            Kind::V1Panic => "v1-panic",
            Kind::InputMutated => "input-mutated",
        }
    }

    fn semantic(self) -> bool {
        matches!(
            self,
            Kind::Value | Kind::Type | Kind::Missing | Kind::Extra | Kind::Length
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Severity {
    Critical,
    High,
    Medium,
    Low,
}

impl Severity {
    const EXPOSED: [&'static str; 5] = ["single", "compiled", "cold", "engine", "batch"];

    pub fn hint(family: &str, kinds: &BTreeSet<Kind>) -> Severity {
        let exposed = Self::EXPOSED.contains(&family);
        kinds
            .iter()
            .map(|kind| match kind {
                Kind::Panic => Severity::Critical,
                Kind::InputMutated if exposed => Severity::Critical,
                Kind::InputMutated => Severity::High,
                kind if kind.semantic() && exposed => Severity::Critical,
                kind if kind.semantic() => Severity::High,
                Kind::V2Error => Severity::High,
                Kind::V2Ok | Kind::ErrorType | Kind::NullVsMissing | Kind::Order => {
                    Severity::Medium
                }
                _ => Severity::Low,
            })
            .min()
            .unwrap_or(Severity::Low)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Delta {
    pub path: String,
    pub kind: Kind,
    pub v1: Value,
    pub v2: Value,
}

pub struct Diff {
    lenient: bool,
    path: String,
    deltas: Vec<Delta>,
}

impl Diff {
    pub fn between(want: &Outcome, got: &Outcome, lenient: bool) -> Vec<Delta> {
        let mut diff = Diff {
            lenient,
            path: "$".to_string(),
            deltas: Vec::new(),
        };
        match (want, got) {
            (_, Outcome::Panic(message)) => diff.push(Kind::Panic, want.json(), json!(message)),
            (Outcome::Panic(message), _) => diff.push(Kind::V1Panic, json!(message), got.json()),
            (Outcome::Value(a), Outcome::Value(b)) => diff.walk(a, b),
            (Outcome::Value(_), Outcome::Error { .. }) => {
                diff.push(Kind::V2Error, want.json(), got.json())
            }
            (Outcome::Error { .. }, Outcome::Value(_)) => {
                diff.push(Kind::V2Ok, want.json(), got.json())
            }
            (
                Outcome::Error {
                    kind: a,
                    message: x,
                },
                Outcome::Error {
                    kind: b,
                    message: y,
                },
            ) => match (a == b, x == y) {
                (false, _) => diff.push(Kind::ErrorType, json!(a), json!(b)),
                (true, false) => diff.push(Kind::ErrorMessage, json!(x), json!(y)),
                (true, true) => {}
            },
        }
        diff.deltas
    }

    fn push(&mut self, kind: Kind, v1: Value, v2: Value) {
        self.deltas.push(Delta {
            path: self.path.clone(),
            kind,
            v1,
            v2,
        });
    }

    fn walk(&mut self, a: &Variable, b: &Variable) {
        if self.lenient && Self::vacant(a) && Self::vacant(b) {
            return;
        }
        match (a, b) {
            (Variable::Null, Variable::Null) => {}
            (Variable::Bool(x), Variable::Bool(y)) if x == y => {}
            (Variable::Number(x), Variable::Number(y)) if x == y => {
                if x.scale() != y.scale() {
                    self.push(Kind::NumberFormat, a.to_value(), b.to_value());
                }
            }
            (Variable::String(x), Variable::String(y)) if x == y => {}
            (
                Variable::String(_) | Variable::Dynamic(_),
                Variable::String(_) | Variable::Dynamic(_),
            ) if Self::text(a) == Self::text(b) => {}
            (Variable::Array(x), Variable::Array(y)) => {
                let (x, y) = (x.borrow(), y.borrow());
                if x.len() != y.len() {
                    return self.push(Kind::Length, a.to_value(), b.to_value());
                }
                let mark = self.deltas.len();
                let len = self.path.len();
                for (at, (p, q)) in x.iter().zip(y.iter()).enumerate() {
                    let _ = write!(self.path, "[{at}]");
                    self.walk(p, q);
                    self.path.truncate(len);
                }
                if self.deltas.len() > mark && Self::permuted(&x, &y) {
                    self.deltas.truncate(mark);
                    self.push(Kind::Order, a.to_value(), b.to_value());
                }
            }
            (Variable::Object(x), Variable::Object(y)) => {
                let (x, y) = (x.borrow(), y.borrow());
                let keys: BTreeSet<&str> = x.keys().chain(y.keys()).map(|k| k.as_str()).collect();
                let len = self.path.len();
                for key in keys {
                    self.path.push('.');
                    self.path.push_str(key);
                    match (x.get_str(key), y.get_str(key)) {
                        (Some(p), Some(q)) => self.walk(p, q),
                        (Some(p), None) => self.absent(p, Kind::Missing, true),
                        (None, Some(q)) => self.absent(q, Kind::Extra, false),
                        (None, None) => {}
                    }
                    self.path.truncate(len);
                }
            }
            (Variable::Bool(_), Variable::Bool(_))
            | (Variable::Number(_), Variable::Number(_))
            | (Variable::String(_), Variable::String(_))
            | (
                Variable::String(_) | Variable::Dynamic(_),
                Variable::String(_) | Variable::Dynamic(_),
            ) => self.push(Kind::Value, a.to_value(), b.to_value()),
            _ => self.push(Kind::Type, a.to_value(), b.to_value()),
        }
    }

    fn absent(&mut self, present: &Variable, kind: Kind, left: bool) {
        if self.lenient && Self::vacant(present) {
            return;
        }
        let kind = match present {
            Variable::Null => Kind::NullVsMissing,
            _ => kind,
        };
        let (v1, v2) = match left {
            true => (present.to_value(), json!("<missing>")),
            false => (json!("<missing>"), present.to_value()),
        };
        self.push(kind, v1, v2);
    }

    fn vacant(variable: &Variable) -> bool {
        match variable {
            Variable::Null => true,
            Variable::Object(map) => map.borrow().values().all(Self::vacant),
            _ => false,
        }
    }

    fn permuted(x: &[Variable], y: &[Variable]) -> bool {
        let keys = |items: &[Variable]| -> Vec<String> {
            items.iter().map(|item| Key::of(&[], item)).collect()
        };
        let (x, y) = (keys(x), keys(y));
        if x == y {
            return false;
        }
        let (mut xs, mut ys) = (x, y);
        xs.sort_unstable();
        ys.sort_unstable();
        xs == ys
    }

    fn text(variable: &Variable) -> Value {
        variable.to_value()
    }
}
