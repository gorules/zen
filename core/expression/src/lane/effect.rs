use crate::functions::{
    DateMethod, DeprecatedFunction, FunctionKind, InternalFunction, MethodKind,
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

#[derive(Clone, Copy)]
pub(crate) enum Literal<'a> {
    Text(&'a str),
    Constant,
    Computed,
}

impl Effect {
    pub(crate) fn function(kind: &FunctionKind) -> Self {
        // A new builtin must choose its effect before it can be folded,
        // shared or assigned a position in the random stream.
        match kind {
            FunctionKind::Internal(function) => {
                use InternalFunction::*;
                match function {
                    Rand => Self::Random,
                    Date => Self::Clock,
                    Len | Contains | Flatten | Merge | MergeDeep | Upper | Lower | Trim
                    | StartsWith | EndsWith | Matches | Extract | FuzzyMatch | Split | Abs
                    | Sum | Avg | Min | Max | Median | Mode | Floor | Ceil | Round | Trunc
                    | IsNumeric | String | Number | Bool | Type | Keys | Values => Self::Pure,
                }
            }
            FunctionKind::Deprecated(function) => {
                use DeprecatedFunction::*;
                match function {
                    Duration => Self::Pure,
                    Date | Time | Year | DayOfWeek | DayOfMonth | DayOfYear | WeekOfYear
                    | MonthOfYear | MonthString | DateString | WeekdayString | StartOf | EndOf => {
                        Self::Clock
                    }
                }
            }
            // The effects of a closure come from its body.
            FunctionKind::Closure(_) => Self::Pure,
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
