use crate::functions::{
    ClosureFunction, DateMethod, DeprecatedFunction, FunctionKind, InternalFunction, MethodKind,
};
use crate::lane::date::Date;
use chrono_tz::Tz;
use std::str::FromStr;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Effect {
    Pure,
    Clock,
    Random,
}

// Purity alone does not allow two evaluations to return the same
// receiver. A fresh outer array or object may still borrow its children.
#[derive(Clone, Copy)]
pub(super) enum CallResult {
    Scalar,
    Fresh,
    FreshWithChildren,
    ArrayIfArrayInput,
}

#[derive(Clone, Copy)]
pub(crate) enum Literal<'a> {
    Text(&'a str),
    Constant,
    Computed,
}

impl Effect {
    pub(crate) fn function(kind: &FunctionKind) -> Self {
        Self::classify(kind).0
    }

    pub(super) fn result(kind: &FunctionKind) -> CallResult {
        Self::classify(kind).1
    }

    fn classify(kind: &FunctionKind) -> (Self, CallResult) {
        use CallResult::{ArrayIfArrayInput, Fresh, FreshWithChildren, Scalar};
        match kind {
            FunctionKind::Internal(function) => {
                use InternalFunction::*;
                match function {
                    Rand => (Self::Random, Scalar),
                    Date => (Self::Clock, Scalar),
                    Flatten | Merge | MergeDeep | Values => (Self::Pure, FreshWithChildren),
                    Extract | Split | Keys => (Self::Pure, Fresh),
                    FuzzyMatch => (Self::Pure, ArrayIfArrayInput),
                    Len | Contains | Upper | Lower | Trim | StartsWith | EndsWith | Matches
                    | Abs | Sum | Avg | Min | Max | Median | Mode | Floor | Ceil | Round
                    | Trunc | IsNumeric | String | Number | Bool | Type => (Self::Pure, Scalar),
                }
            }
            FunctionKind::Deprecated(function) => {
                use DeprecatedFunction::*;
                match function {
                    Duration => (Self::Pure, Scalar),
                    Date | Time | Year | DayOfWeek | DayOfMonth | DayOfYear | WeekOfYear
                    | MonthOfYear | MonthString | DateString | WeekdayString | StartOf | EndOf => {
                        (Self::Clock, Scalar)
                    }
                }
            }
            FunctionKind::Closure(function) => match function {
                ClosureFunction::Map | ClosureFunction::Filter | ClosureFunction::FlatMap => {
                    (Self::Pure, FreshWithChildren)
                }
                ClosureFunction::All
                | ClosureFunction::None
                | ClosureFunction::Some
                | ClosureFunction::One
                | ClosureFunction::Count => (Self::Pure, Scalar),
            },
        }
    }

    pub(crate) fn method(kind: &MethodKind) -> Self {
        use DateMethod::*;
        let MethodKind::DateMethod(method) = kind;
        match method {
            IsToday | IsYesterday | IsTomorrow => Self::Clock,
            Add | Sub | Set | Format | StartOf | EndOf | Diff | Tz | IsSame | IsBefore
            | IsAfter | IsSameOrBefore | IsSameOrAfter | Second | Minute | Hour | Day
            | DayOfYear | Week | Weekday | Month | Quarter | Year | Timestamp | OffsetName
            | IsValid | IsLeapYear => Self::Pure,
        }
    }

    pub(crate) fn call<'a>(
        kind: &FunctionKind,
        mut literals: impl Iterator<Item = Literal<'a>>,
    ) -> Self {
        match kind {
            FunctionKind::Internal(InternalFunction::Date) => match literals.next() {
                Some(Literal::Text(text)) if Date::never(text) && Tz::from_str(text).is_err() => {
                    Effect::Pure
                }
                _ => Effect::Clock,
            },
            FunctionKind::Deprecated(DeprecatedFunction::Duration) => Effect::Pure,
            FunctionKind::Deprecated(_) => {
                match literals.all(|l| !matches!(l, Literal::Computed | Literal::Text("now"))) {
                    true => Effect::Pure,
                    false => Effect::Clock,
                }
            }
            _ => Self::function(kind),
        }
    }

    pub(crate) fn formats(pattern: &str) -> bool {
        use chrono::TimeZone;
        let Ok(items) = chrono::format::StrftimeItems::new(pattern).parse_to_owned() else {
            return false;
        };
        Tz::UTC.timestamp_opt(0, 0).earliest().is_some_and(|date| {
            let mut out = String::new();
            std::fmt::Write::write_fmt(
                &mut out,
                format_args!("{}", date.format_with_items(items.iter())),
            )
            .is_ok()
        })
    }
}
