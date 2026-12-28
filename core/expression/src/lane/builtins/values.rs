use super::adapter::Lane;
use super::argument::{Arg, Env, List};
use super::Fail;
use crate::context::Timezone;
use crate::functions::internal::imp::NumberSum;
use crate::lane::{kernels::Kernel, ValueRef as Cell};
use crate::variable::Symbol;
use crate::variable::VariableMap;
use crate::vm::VmDate;
use crate::Variable;
#[cfg(not(feature = "regex-lite"))]
use regex::Regex;
#[cfg(feature = "regex-lite")]
use regex_lite::Regex;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::{Decimal, RoundingStrategy};
use std::cmp::Ordering;
use std::fmt::Write;

pub(super) struct Text;
impl Text {
    pub fn starts_with(text: &str, start: &str) -> bool {
        text.starts_with(start)
    }
    pub fn ends_with(text: &str, end: &str) -> bool {
        text.ends_with(end)
    }
    pub fn matches(text: &str, pattern: &Regex) -> bool {
        pattern.is_match(text)
    }
    fn cased(
        text: &str,
        env: &Env,
        ascii: fn(&mut str),
        unicode: fn(&str) -> String,
    ) -> Result<Symbol, Fail> {
        if !text.is_ascii() {
            return Ok(unicode(text).into());
        }
        env.text(|out| {
            out.push_str(text);
            ascii(out);
            Ok(())
        })
    }
    pub fn upper(text: &str, env: &Env) -> Result<Symbol, Fail> {
        Self::cased(text, env, str::make_ascii_uppercase, str::to_uppercase)
    }
    pub fn lower(text: &str, env: &Env) -> Result<Symbol, Fail> {
        Self::cased(text, env, str::make_ascii_lowercase, str::to_lowercase)
    }
    pub fn trim(text: &str) -> Symbol {
        text.trim().into()
    }
    pub fn extract(text: &str, pattern: &Regex) -> Variable {
        let captures = pattern.captures(text);
        let groups = captures.iter().flat_map(|found| found.iter().flatten());
        Variable::from_array(
            groups
                .map(|group| Variable::String(group.as_str().into()))
                .collect(),
        )
    }
    pub fn split(text: &str, separator: &str) -> Variable {
        let parts = text.split(separator);
        Variable::from_array(parts.map(|part| Variable::String(part.into())).collect())
    }
    pub fn fuzzy_match(value: &Arg, other: &str) -> Result<Variable, Fail> {
        let score = |text: &str| {
            let similarity = strsim::normalized_damerau_levenshtein(text, other);
            Variable::Number(Decimal::from_f64(similarity).unwrap_or_default())
        };
        if let Some(text) = value.text() {
            return Ok(score(text));
        }
        let items = List::of(value).ok_or("Fuzzy match not available for type")?;
        let scores = items
            .iter()
            .map(|item| item.text().map(score).ok_or("Expected string array".into()));
        Ok(Variable::from_array(scores.collect::<Result<_, Fail>>()?))
    }
}

pub(super) struct Math;
impl Math {
    pub fn abs(n: Decimal) -> Decimal {
        n.abs()
    }
    pub fn floor(n: Decimal) -> Decimal {
        n.floor()
    }
    pub fn ceil(n: Decimal) -> Decimal {
        n.ceil()
    }
    pub fn round(n: Decimal, places: Option<u32>) -> Decimal {
        n.round_dp_with_strategy(places.unwrap_or(0), RoundingStrategy::MidpointAwayFromZero)
    }
    pub fn trunc(n: Decimal, places: Option<u32>) -> Decimal {
        n.trunc_with_scale(places.unwrap_or(0).min(Decimal::MAX_SCALE))
    }
    pub fn rand(limit: Decimal, env: &Env) -> Result<i64, Fail> {
        let limit = limit.round().to_i64().filter(|n| *n >= 0);
        Ok(env.draw(limit.ok_or("Invalid upper range")?))
    }
    pub fn sum(items: List) -> Result<Decimal, Fail> {
        if let Some(total) = items.total() {
            return Ok(total);
        }
        let mut sum = NumberSum::default();
        items.numbers().for_each(|number| sum.add(number));
        sum.finish().map_err(Into::into)
    }
    pub fn avg(items: List) -> Result<Decimal, Fail> {
        let mean = Self::sum(items)?.checked_div(items.len().into());
        mean.ok_or(List::EMPTY)
    }
    fn extreme(items: List, better: impl Fn(Ordering) -> bool) -> Result<Cell<'static>, Fail> {
        let mut numbers = items.numbers();
        if let Some(mut best) = numbers.next().ok_or(List::EMPTY)? {
            for number in numbers {
                let n = number.ok_or(List::MIXED)?;
                if better(n.cmp(&best)) {
                    best = n
                }
            }
            return Ok(Cell::Number(best));
        }
        let mut best: Option<VmDate> = None;
        for item in items.iter() {
            let date = item.date().ok_or(List::MIXED)?;
            if best.as_ref().is_none_or(|best| better(date.cmp(best))) {
                best = Some(date.clone())
            }
        }
        Ok(best.ok_or(List::EMPTY)?.cell())
    }
    pub fn min(items: List) -> Result<Cell<'static>, Fail> {
        Self::extreme(items, Ordering::is_lt)
    }
    pub fn max(items: List) -> Result<Cell<'static>, Fail> {
        Self::extreme(items, Ordering::is_ge)
    }
    pub fn median(items: List, env: &Env) -> Result<Decimal, Fail> {
        env.sorted(items, |numbers| {
            let center = numbers.len() / 2;
            let right = *numbers.get(center).ok_or("Index out of bounds")?;
            if numbers.len() % 2 == 1 {
                return Ok(right);
            }
            let total = numbers[center - 1].checked_add(right);
            Ok(total.ok_or("Number overflow")? / Decimal::TWO)
        })
    }
    pub fn mode(items: List, env: &Env) -> Result<Decimal, Fail> {
        env.sorted(items, |numbers| {
            let runs = numbers.chunk_by(|a, b| a == b);
            let most = runs.max_by_key(|run| run.len()).ok_or(List::EMPTY)?;
            Ok(most[0])
        })
    }
}

pub(super) struct Convert;
impl Convert {
    pub fn type_name(value: &Arg) -> &'static str {
        value.type_name()
    }
    fn truthy(text: &str) -> bool {
        match text.trim() {
            "true" => true,
            "false" => false,
            _ => text.is_empty(),
        }
    }
    pub fn bool(value: &Arg) -> bool {
        if let Some(date) = value.date() {
            return date.source().is_none_or(Self::truthy);
        }
        match value.cell() {
            Some(Cell::Null | Cell::Missing) => false,
            Some(Cell::Bool(flag)) => *flag,
            Some(Cell::Number(n)) => !n.is_zero(),
            Some(cell) => cell.text().is_none_or(Self::truthy),
            None => true,
        }
    }
    pub fn string(value: &Arg, env: &Env) -> Result<Symbol, Fail> {
        match value.cell() {
            Some(Cell::Null | Cell::Missing) => Ok("null".into()),
            Some(Cell::Bool(flag)) => Ok(if *flag { "true" } else { "false" }.into()),
            Some(Cell::Number(n)) => {
                env.text(|out| write!(out, "{n}").map_err(|e| e.to_string().into()))
            }
            Some(Cell::String(text)) => Ok(text.clone()),
            _ => match (value.text(), value.date()) {
                (Some(text), _) => Ok(text.into()),
                (None, Some(date)) => Ok(date.to_string().into()),
                _ => Err(format!("Cannot convert type {} to string", value.type_name()).into()),
            },
        }
    }
    fn parse(text: &str) -> Option<Decimal> {
        let text = text.trim();
        Decimal::from_str_exact(text)
            .or_else(|_| Decimal::from_scientific(text))
            .ok()
    }
    pub fn number(value: &Arg) -> Result<Decimal, Fail> {
        match (value.cell(), value.string()) {
            (Some(Cell::Number(n)), _) => Ok(*n),
            (Some(Cell::Bool(flag)), _) => Ok(Decimal::from(u8::from(*flag))),
            (_, Some(text)) => Self::parse(text).ok_or("Invalid number".into()),
            _ => Err(format!("Cannot convert type {} to number", value.type_name()).into()),
        }
    }
    pub fn is_numeric(value: &Arg) -> bool {
        value.number().is_some()
            || value
                .string()
                .is_some_and(|text| Self::parse(text).is_some())
    }
}

pub(in crate::lane) struct Items;
impl Items {
    const DEPTH: usize = 10_000;
    pub fn len(value: &Arg) -> Result<i64, Fail> {
        let len = value.len().or_else(|| value.text().map(str::len));
        len.map(|n| n as i64)
            .ok_or_else(|| format!("Cannot determine len of type {}", value.type_name()).into())
    }
    fn holds(item: &Arg, other: &Arg, zone: Timezone) -> bool {
        for (value, against) in [(item, other), (other, item)] {
            if value.dynamic() {
                return value
                    .date()
                    .is_some_and(|date| date.matches(&against.variable(), zone));
            }
        }
        matches!((item.cell(), other.cell()), (Some(a), Some(b)) if Kernel::equal(a, b, zone))
    }
    pub(super) fn contains(value: &Arg, other: &Arg, env: &Env) -> Result<bool, Fail> {
        if let Some(items) = List::of(value) {
            let zone = env.timezone();
            return Ok(items.iter().any(|item| Self::holds(&item, other, zone)));
        }
        let (Some(text), Some(part)) = (value.text(), other.text()) else {
            let (a, b) = (value.type_name(), other.type_name());
            return Err(format!("Cannot determine contains for type {a} and {b}").into());
        };
        Ok(text.contains(part))
    }
    pub(super) fn flatten(items: List) -> Variable {
        let mut flat = Vec::with_capacity(items.len());
        for item in items.variables() {
            match item {
                Variable::Array(inner) => flat.extend(inner.borrow().iter().cloned()),
                item => flat.push(item),
            }
        }
        Variable::from_array(flat)
    }
    pub(super) fn merge(items: List) -> Result<Variable, Fail> {
        let mut items = items.variables();
        items.retain(|item| !matches!(item, Variable::Null));
        match items.first() {
            None => Ok(Variable::empty_object()),
            Some(Variable::Array(_)) => {
                let mut merged = Vec::new();
                for item in &items {
                    let inner = item.as_array().ok_or("Expected array of arrays")?;
                    merged.extend(inner.borrow().iter().cloned());
                }
                Ok(Variable::from_array(merged))
            }
            Some(Variable::Object(_)) => {
                let sizes = items.iter().filter_map(Variable::as_object);
                let size = sizes.map(|object| object.borrow().len()).sum();
                let mut merged = VariableMap::with_capacity(size);
                for item in &items {
                    let inner = item.as_object().ok_or("Expected array of objects")?;
                    for (key, value) in inner.borrow().iter() {
                        merged.insert(key.clone(), value.clone());
                    }
                }
                Ok(Variable::from_object(merged))
            }
            Some(other) => {
                let found = other.type_name();
                Err(format!("merge expects an array of arrays or objects, got {found}").into())
            }
        }
    }
    pub(super) fn merge_deep(items: List) -> Result<Variable, Fail> {
        let mut result = Variable::empty_object();
        for item in items.variables() {
            match item {
                Variable::Object(_) => result = Self::combine(&result, &item, Self::DEPTH)?,
                Variable::Null => {}
                _ => return Err("Expected array of objects".into()),
            }
        }
        Ok(result)
    }
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn combine(base: &Variable, patch: &Variable, depth: usize) -> Result<Variable, Fail> {
        Ok(match (base, patch) {
            _ if depth == 0 => {
                return Err("Objects are nested too deeply or contain themselves".into())
            }
            (Variable::Object(base), Variable::Object(patch)) => {
                let (base, patch) = (base.borrow(), patch.borrow());
                let mut merged = VariableMap::with_capacity(base.len() + patch.len());
                for (key, value) in base.iter() {
                    merged.insert(key.clone(), value.clone());
                }
                for (key, value) in patch.iter() {
                    let combined = match merged.get(key) {
                        Some(prior) => Self::combine(prior, value, depth - 1)?,
                        None => value.clone(),
                    };
                    merged.insert(key.clone(), combined);
                }
                Variable::from_object(merged)
            }
            (Variable::Array(base), Variable::Array(patch)) => {
                Variable::from_array([&base.borrow()[..], &patch.borrow()[..]].concat())
            }
            _ => patch.clone(),
        })
    }
    pub(super) fn keys(value: &Arg) -> Result<Variable, Fail> {
        if let Some(len) = value.len() {
            let indices = (0..len).map(|i| Variable::Number(i.into()));
            return Ok(Variable::from_array(indices.collect()));
        }
        let Variable::Object(object) = value.variable() else {
            return Err(format!("Cannot determine keys of type {}", value.type_name()).into());
        };
        let keys = object.borrow();
        Ok(Variable::from_array(
            keys.keys().cloned().map(Variable::String).collect(),
        ))
    }
    pub(super) fn values(value: &Arg) -> Result<Variable, Fail> {
        let Variable::Object(object) = value.variable() else {
            return Err("Argument on 0 is not a object".into());
        };
        let values = object.borrow().values().cloned().collect();
        Ok(Variable::from_array(values))
    }
}
