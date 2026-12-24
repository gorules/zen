use super::Fail;
use crate::context::{Instant, Timezone};
use crate::lane::compiler::Read;
use crate::lane::kernels::Numbers;
use crate::lane::{Column, EvaluationContext, ValueRef as Cell, View};
use crate::variable::DynamicVariable;
use crate::variable::Symbol;
use crate::vm::date::{system_timezone, utc_now, Duration, DurationUnit, VmDate};
use crate::Variable;
use chrono::format::{Item, StrftimeItems};
use chrono_tz::Tz;
#[cfg(not(feature = "regex-lite"))]
use regex::Regex;
#[cfg(feature = "regex-lite")]
use regex_lite::Regex;
use rust_decimal::{prelude::ToPrimitive, Decimal};
use std::borrow::Cow;
use std::cell::{OnceCell, RefCell};
use std::rc::Rc;
use zen_types::view::rows::ByRow;

#[derive(Default)]
pub(in crate::lane) struct Scratch {
    text: RefCell<String>,
    numbers: RefCell<Vec<Decimal>>,
}
pub(in crate::lane) struct Env<'v> {
    pub evaluation: Option<&'v EvaluationContext>,
    pub pattern: Option<&'v Option<Box<Regex>>>,
    pub scratch: &'v Scratch,
}
impl Env<'_> {
    pub fn now(&self) -> Instant {
        self.evaluation.map_or_else(utc_now, |e| e.now)
    }
    pub fn timezone(&self) -> Timezone {
        self.evaluation.map_or_else(system_timezone, |e| e.timezone)
    }
    pub fn draw(&self, limit: i64) -> i64 {
        self.evaluation
            .and_then(|e| e.draw(|stream| stream.i64(0..=limit)))
            .unwrap_or_else(|| fastrand::i64(0..=limit))
    }
    pub fn text<E>(&self, build: impl FnOnce(&mut String) -> Result<(), E>) -> Result<Symbol, E> {
        let mut text = self.scratch.text.borrow_mut();
        text.clear();
        build(&mut text)?;
        Ok(text.as_str().into())
    }
    pub fn sorted<R>(
        &self,
        items: List,
        read: impl FnOnce(&[Decimal]) -> Result<R, Fail>,
    ) -> Result<R, Fail> {
        let mut numbers = self.scratch.numbers.borrow_mut();
        numbers.clear();
        for number in items.numbers() {
            numbers.push(number.ok_or(List::MIXED)?)
        }
        numbers.sort();
        read(&numbers)
    }
}

pub(in crate::lane) trait Rows {
    fn cell(&self, s: Read, row: usize) -> Cell<'_>;
}

#[derive(Clone, Copy)]
pub(in crate::lane) enum Input<'v> {
    Fixed(&'v Cell<'v>),
    Dates(&'v [VmDate]),
    Column(Column<'v>),
    View(View<'v, 'v>),
    Rows(&'v dyn Rows, Read),
    /// The items of filtered lists, the offsets and the rows of the items.
    Picked(View<'v, 'v>, &'v [usize], &'v [usize]),
    Spread(&'v [Input<'v>]),
}
impl<'v> Input<'v> {
    pub fn fixed(&self) -> bool {
        matches!(self, Self::Fixed(_))
    }
    #[inline]
    pub fn at(self, row: usize) -> Arg<'v> {
        match self {
            Self::Fixed(cell) => Arg::Fixed(cell),
            Self::Dates(dates) => Arg::Date(&dates[row]),
            Self::Column(Column::Refs(cells)) => cells.get(row).map_or(Arg::Absent, Arg::Fixed),
            Self::Column(column) => Arg::Cell(column.at(row)),
            Self::View(view) => Arg::Cell(view.at(row)),
            Self::Rows(rows, slot) => Arg::Cell(rows.cell(slot, row)),
            Self::Picked(items, offsets, rows) => {
                Arg::Picked(items, &rows[offsets[row]..offsets[row + 1]])
            }
            Self::Spread(inputs) => Arg::Spread(inputs, row),
        }
    }
    #[inline]
    fn number(&self, row: usize) -> Option<Decimal> {
        match self {
            Self::Column(Column::Decimal(numbers)) => Some(numbers[row]),
            Self::Column(Column::I64(numbers)) => Some(numbers[row].into()),
            Self::Fixed(Cell::Number(n)) => Some(*n),
            Self::Fixed(_) => None,
            _ => self.at(row).number(),
        }
    }
}

pub(in crate::lane) enum Arg<'v> {
    Absent,
    Fixed(&'v Cell<'v>),
    Cell(Cell<'v>),
    Date(&'v VmDate),
    Picked(View<'v, 'v>, &'v [usize]),
    Spread(&'v [Input<'v>], usize),
}
impl Arg<'_> {
    #[inline]
    pub fn cell(&self) -> Option<&Cell<'_>> {
        match self {
            Self::Fixed(cell) => Some(cell),
            Self::Cell(cell) => Some(cell),
            _ => None,
        }
    }
    #[inline]
    pub fn number(&self) -> Option<Decimal> {
        self.cell()?.number()
    }
    pub fn string(&self) -> Option<&str> {
        self.cell()?.text()
    }
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Date(date) => date.as_text(),
            _ => match self.cell()? {
                Cell::Dynamic(value) => value.as_text(),
                cell => cell.text(),
            },
        }
    }
    pub fn date(&self) -> Option<&VmDate> {
        match self {
            Self::Date(date) => Some(date),
            _ => match self.cell()? {
                Cell::Dynamic(value) => value.as_any().downcast_ref(),
                _ => None,
            },
        }
    }
    pub fn dynamic(&self) -> bool {
        matches!(self, Self::Date(_)) || matches!(self.cell(), Some(Cell::Dynamic(_)))
    }
    pub fn len(&self) -> Option<usize> {
        match self {
            Self::Picked(_, rows) => Some(rows.len()),
            Self::Spread(inputs, _) => Some(inputs.len()),
            _ => self.cell()?.list_len(),
        }
    }
    #[inline]
    fn item(&self, i: usize) -> Arg<'_> {
        match self {
            Self::Picked(items, rows) => Arg::Cell(items.at(rows[i])),
            Self::Spread(inputs, row) => inputs[i].at(*row),
            Self::Fixed(cell) => Arg::Cell(cell.element(i)),
            Self::Cell(cell) => Arg::Cell(cell.element(i)),
            Self::Absent | Self::Date(_) => Arg::Absent,
        }
    }
    pub fn variable(&self) -> Variable {
        match self {
            Self::Absent => Variable::Null,
            Self::Fixed(cell) => cell.materialize(),
            Self::Cell(cell) => cell.materialize(),
            Self::Date(date) => Variable::Dynamic(Rc::new((*date).clone())),
            Self::Picked(..) | Self::Spread(..) => {
                let items = (0..self.len().unwrap_or(0)).map(|i| self.item(i).variable());
                Variable::from_array(items.collect())
            }
        }
    }
    pub fn type_name(&self) -> &'static str {
        match self.cell() {
            _ if self.len().is_some() => "array",
            Some(cell) if cell.is_record() => "object",
            Some(Cell::Text(_)) => "string",
            _ => self.variable().type_name(),
        }
    }
    fn mismatch(&self, at: usize, kind: &str) -> Fail {
        match self {
            Self::Absent => format!("Argument on {at} position is not a valid {kind}"),
            _ => format!("Argument on {at} is not a {kind}"),
        }
        .into()
    }
}

pub(super) struct Row<'v> {
    inputs: &'v [Input<'v>],
    index: usize,
    args: [OnceCell<Arg<'v>>; 3],
}
impl<'v> Row<'v> {
    #[inline]
    pub fn new(inputs: &'v [Input<'v>], index: usize) -> Self {
        Self {
            inputs,
            index,
            args: [const { OnceCell::new() }; 3],
        }
    }
    #[inline]
    fn arg(&self, at: usize) -> &Arg<'v> {
        self.args[at].get_or_init(|| {
            let input = self.inputs.get(at);
            input.map_or(Arg::Absent, |input| input.at(self.index))
        })
    }
    #[inline]
    fn number(&self, at: usize) -> Option<Decimal> {
        self.inputs.get(at)?.number(self.index)
    }
    #[inline]
    fn text(&self, at: usize) -> Option<&str> {
        match self.inputs.get(at) {
            Some(Input::Column(Column::Text(texts))) => Some(texts[self.index]),
            Some(Input::Column(Column::Utf8(offsets, data))) => {
                data.get(offsets[self.index]..offsets[self.index + 1])
            }
            _ => self.arg(at).text(),
        }
    }
    #[inline]
    fn date(&self, at: usize) -> Option<&VmDate> {
        match self.inputs.get(at) {
            Some(Input::Dates(dates)) => Some(&dates[self.index]),
            _ => self.arg(at).date(),
        }
    }
}

pub(super) trait Argument {
    type Ready<'v>;
    type Value<'r>;
    const SPAN: usize = 1;
    fn read<'v>(row: &'v Row<'_>, at: usize, env: &'v Env<'_>) -> Result<Self::Ready<'v>, Fail>;
    fn lend<'r>(ready: &'r Self::Ready<'_>) -> Self::Value<'r>;
}

impl Argument for &Arg<'_> {
    type Ready<'v> = &'v Arg<'v>;
    type Value<'r> = &'r Arg<'r>;
    fn read<'v>(row: &'v Row<'_>, at: usize, _: &'v Env<'_>) -> Result<&'v Arg<'v>, Fail> {
        Ok(row.arg(at))
    }
    fn lend<'r>(ready: &'r &Arg<'_>) -> &'r Arg<'r> {
        ready
    }
}
impl Argument for &Env<'_> {
    type Ready<'v> = &'v Env<'v>;
    type Value<'r> = &'r Env<'r>;
    fn read<'v>(_: &'v Row<'_>, _: usize, env: &'v Env<'_>) -> Result<&'v Env<'v>, Fail> {
        Ok(env)
    }
    fn lend<'r>(ready: &'r &Env<'_>) -> &'r Env<'r> {
        ready
    }
}
impl<T: Argument> Argument for Option<T> {
    type Ready<'v> = Option<T::Ready<'v>>;
    type Value<'r> = Option<T::Value<'r>>;
    fn read<'v>(row: &'v Row<'_>, at: usize, env: &'v Env<'_>) -> Result<Self::Ready<'v>, Fail> {
        match row.arg(at) {
            Arg::Absent => Ok(None),
            _ => T::read(row, at, env).map(Some),
        }
    }
    fn lend<'r>(ready: &'r Self::Ready<'_>) -> Self::Value<'r> {
        ready.as_ref().map(T::lend)
    }
}
impl Argument for &str {
    type Ready<'v> = &'v str;
    type Value<'r> = &'r str;
    fn read<'v>(row: &'v Row<'_>, at: usize, _: &'v Env<'_>) -> Result<&'v str, Fail> {
        row.text(at)
            .ok_or_else(|| row.arg(at).mismatch(at, "string"))
    }
    fn lend<'r>(ready: &'r &str) -> &'r str {
        ready
    }
}
impl Argument for &VmDate {
    type Ready<'v> = &'v VmDate;
    type Value<'r> = &'r VmDate;
    fn read<'v>(row: &'v Row<'_>, at: usize, _: &'v Env<'_>) -> Result<&'v VmDate, Fail> {
        row.date(at)
            .ok_or_else(|| Arg::Absent.mismatch(at, "dynamic"))
    }
    fn lend<'r>(ready: &'r &VmDate) -> &'r VmDate {
        ready
    }
}

pub(super) trait Parsed: Clone + 'static {
    const SPAN: usize = 1;
    fn parse(row: &Row, at: usize, env: &Env) -> Result<Self, Fail>;
}
impl<T: Parsed> Argument for T {
    type Ready<'v> = T;
    type Value<'r> = T;
    const SPAN: usize = T::SPAN;
    fn read<'v>(row: &'v Row<'_>, at: usize, env: &'v Env<'_>) -> Result<T, Fail> {
        T::parse(row, at, env)
    }
    fn lend(ready: &T) -> T {
        ready.clone()
    }
}
impl Parsed for Decimal {
    #[inline]
    fn parse(row: &Row, at: usize, _: &Env) -> Result<Self, Fail> {
        row.number(at)
            .ok_or_else(|| row.arg(at).mismatch(at, "number"))
    }
}
impl Parsed for u32 {
    fn parse(row: &Row, at: usize, env: &Env) -> Result<Self, Fail> {
        let places = Decimal::parse(row, at, env)?.to_u32();
        places.ok_or("Invalid number of decimal places".into())
    }
}
impl Parsed for Tz {
    fn parse(row: &Row, at: usize, env: &Env) -> Result<Self, Fail> {
        let zone = <&str>::read(row, at, env)?.parse();
        zone.map_err(|_| "Invalid timezone".into())
    }
}
impl Parsed for DurationUnit {
    fn parse(row: &Row, at: usize, env: &Env) -> Result<Self, Fail> {
        Self::parse(<&str>::read(row, at, env)?).ok_or("Invalid duration unit".into())
    }
}
impl Parsed for Duration {
    const SPAN: usize = 2;
    fn parse(row: &Row, at: usize, env: &Env) -> Result<Self, Fail> {
        if let Some(text) = row.arg(at).string() {
            return Self::parse(text).map_err(|e| e.to_string().into());
        }
        let count = row.number(at).ok_or("Invalid duration arguments")?;
        let unit = <DurationUnit as Parsed>::parse(row, at + 1, env)?;
        Self::from_unit(count, unit).ok_or("Invalid duration unit".into())
    }
}

pub(super) struct Moment;
impl Moment {
    pub fn of(arg: &Arg, zone: Option<Tz>, env: &Env) -> VmDate {
        match (arg.date(), zone) {
            (Some(date), None) => date.0.into(),
            _ => {
                let zone = zone.unwrap_or_else(|| env.timezone());
                VmDate::new_at(arg.variable(), Some(zone), || env.now())
            }
        }
    }
}
impl Argument for Moment {
    type Ready<'v> = Cow<'v, VmDate>;
    type Value<'r> = &'r VmDate;
    fn read<'v>(row: &'v Row<'_>, at: usize, env: &'v Env<'_>) -> Result<Self::Ready<'v>, Fail> {
        let arg = row.arg(at);
        Ok(match arg.date() {
            Some(date) => Cow::Borrowed(date),
            None => Cow::Owned(Self::of(arg, None, env)),
        })
    }
    fn lend<'r>(ready: &'r Cow<'_, VmDate>) -> &'r VmDate {
        ready
    }
}

pub(super) struct Pattern;
impl Argument for Pattern {
    type Ready<'v> = Cow<'v, Regex>;
    type Value<'r> = &'r Regex;
    fn read<'v>(row: &'v Row<'_>, at: usize, env: &'v Env<'_>) -> Result<Self::Ready<'v>, Fail> {
        let text = <&str>::read(row, at, env)?;
        match env.pattern {
            Some(pattern) => pattern.as_deref().map(Cow::Borrowed),
            None => Regex::new(text).ok().map(Cow::Owned),
        }
        .ok_or("Invalid regular expression".into())
    }
    fn lend<'r>(ready: &'r Cow<'_, Regex>) -> &'r Regex {
        ready
    }
}

pub(super) struct Layout;
impl Argument for Layout {
    type Ready<'v> = Vec<Item<'v>>;
    type Value<'r> = &'r [Item<'r>];
    fn read<'v>(row: &'v Row<'_>, at: usize, env: &'v Env<'_>) -> Result<Self::Ready<'v>, Fail> {
        Ok(StrftimeItems::new(<&str>::read(row, at, env)?).collect())
    }
    fn lend<'r>(ready: &'r Vec<Item<'_>>) -> &'r [Item<'r>] {
        ready
    }
}

#[derive(Clone, Copy)]
pub(in crate::lane) struct List<'v> {
    arg: &'v Arg<'v>,
    run: Option<(Input<'v>, usize)>,
    len: usize,
}
impl<'v> List<'v> {
    pub const MIXED: Fail = Cow::Borrowed("Expected a number array");
    pub const EMPTY: Fail = Cow::Borrowed("Empty array");
    #[inline]
    pub fn of(arg: &'v Arg<'v>) -> Option<Self> {
        let run = match arg.cell() {
            Some(Cell::List(column, range)) => Some((Input::Column(**column), range.start)),
            Some(Cell::Items(items, range)) => Some((Input::Column(items.column()), range.start)),
            _ => None,
        };
        arg.len().map(|len| Self { arg, run, len })
    }
    pub fn len(self) -> usize {
        self.len
    }
    pub fn iter(self) -> impl Iterator<Item = Arg<'v>> {
        (0..self.len).map(move |i| match self.run {
            Some((input, start)) => input.at(start + i),
            None => self.arg.item(i),
        })
    }
    #[inline]
    fn number(&self, i: usize) -> Option<Decimal> {
        match (&self.run, self.arg) {
            (Some((input, start)), _) => input.number(start + i),
            (None, Arg::Spread(inputs, row)) => inputs[i].number(*row),
            _ => self.arg.item(i).number(),
        }
    }
    pub fn numbers(self) -> impl Iterator<Item = Option<Decimal>> + 'v {
        (0..self.len).map(move |i| self.number(i))
    }
    /// The sum, unless the numbers have to be added one at a time.
    pub fn total(self) -> Option<Decimal> {
        let (Input::Column(column), start) = self.run? else {
            return None;
        };
        Numbers::column(column)?.total(start..start + self.len)
    }
    pub fn variables(self) -> Vec<Variable> {
        match self.arg.variable() {
            Variable::Array(items) => items.borrow().clone(),
            _ => Vec::new(),
        }
    }
}
impl Argument for List<'_> {
    type Ready<'v> = List<'v>;
    type Value<'r> = List<'r>;
    #[inline]
    fn read<'v>(row: &'v Row<'_>, at: usize, _: &'v Env<'_>) -> Result<List<'v>, Fail> {
        let arg = row.arg(at);
        List::of(arg).ok_or_else(|| arg.mismatch(at, "array"))
    }
    fn lend<'r>(ready: &'r List<'_>) -> List<'r> {
        *ready
    }
}
