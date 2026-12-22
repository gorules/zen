use super::argument::{Argument, Env, Input, Row};
use super::{Call, Fail};
use crate::lane::runtime::{Domain, Faults, Vector};
use crate::lane::ValueRef as Cell;
use crate::variable::Symbol;
use crate::vm::VmDate;
use crate::Variable;
use rust_decimal::Decimal;
use std::marker::PhantomData;
use std::rc::Rc;

pub(in crate::lane) trait Lane: Sized {
    fn cell(self) -> Cell<'static>;
    fn idle() -> Self;
    fn collect<'a, G>(out: &mut Vector<'a>, n: usize, get: G)
    where
        G: FnMut(usize) -> Result<Self, Cell<'a>>;
}
macro_rules! lane {
    ($type:ty, $idle:expr, |$value:ident| $cell:expr, |$out:ident, $n:ident, $get:ident| $fill:expr) => {
        impl Lane for $type {
            fn cell(self) -> Cell<'static> {
                let $value = self;
                $cell
            }
            fn idle() -> Self {
                $idle
            }
            fn collect<'a, G>($out: &mut Vector<'a>, $n: usize, $get: G)
            where
                G: FnMut(usize) -> Result<Self, Cell<'a>>,
            {
                $fill
            }
        }
    };
    ($type:ty, $idle:expr, |$value:ident| $cell:expr) => {
        lane!($type, $idle, |$value| $cell, |out, n, get| {
            let mut get = get;
            out.output.collect_typed(n, |i| match get(i) {
                Ok(value) => value.cell(),
                Err(other) => other,
            })
        });
    };
}
lane!(Decimal, Self::ZERO, |n| Cell::Number(n), |out, n, get| out
    .output
    .collect_decimals(n, get));
lane!(i64, 0, |n| Cell::Number(n.into()), |out, n, get| out
    .output
    .collect_integers(n, get));
lane!(bool, false, |flag| Cell::Bool(flag), |out, n, get| out
    .output
    .collect_booleans(n, get));
lane!(
    VmDate,
    None.into(),
    |date| Variable::Dynamic(Rc::new(date)).into(),
    |out, n, get| {
        let mut get = get;
        out.hold((0..n).map(|i| get(i).unwrap_or_else(|_| Self::idle())))
    }
);
lane!(Symbol, Self::new(), |text| Cell::String(text));
lane!(&'static str, "", |text| Cell::Text(text));
lane!(Variable, Self::Null, |value| value.into());
lane!(Cell<'static>, Self::Missing, |cell| cell);

pub(super) enum Stop {
    Null,
    Fail(Fail),
}
impl From<Fail> for Stop {
    fn from(fail: Fail) -> Self {
        Self::Fail(fail)
    }
}
pub(super) trait Reply {
    type Lane: Lane;
    fn reply(self) -> Result<Self::Lane, Stop>;
}
impl<T: Lane> Reply for T {
    type Lane = T;
    fn reply(self) -> Result<T, Stop> {
        Ok(self)
    }
}
impl<T: Lane> Reply for Option<T> {
    type Lane = T;
    fn reply(self) -> Result<T, Stop> {
        self.ok_or(Stop::Null)
    }
}
impl<T: Lane> Reply for Result<T, Fail> {
    type Lane = T;
    fn reply(self) -> Result<T, Stop> {
        self.map_err(Stop::Fail)
    }
}

type Ready<'v, A> = Option<Result<<A as Argument>::Ready<'v>, Fail>>;

pub(super) trait Function<A, R: Reply> {
    type Ready<'v>: Default;
    fn prepare<'v>(inputs: &[Input], row: &'v Row<'_>, env: &'v Env<'_>) -> Self::Ready<'v>;
    fn call(&self, ready: &Self::Ready<'_>, row: &Row, env: &Env) -> Result<R::Lane, Stop>;
}
enum Held<S, O> {
    Shared(S),
    Own(O),
}
macro_rules! function {
    ($($A:ident $a:ident $at:tt),+) => {
        impl<F, R: Reply, $($A: Argument),+> Function<($($A,)+), R> for F
        where
            F: for<'r> Fn($($A::Value<'r>),+) -> R,
        {
            type Ready<'v> = ($(Ready<'v, $A>,)+);
            fn prepare<'v>(
                inputs: &[Input],
                row: &'v Row<'_>,
                env: &'v Env<'_>,
            ) -> Self::Ready<'v> {
                ($({
                    let mut own = inputs.iter().skip($at).take($A::SPAN);
                    own.all(Input::fixed).then(|| $A::read(row, $at, env))
                },)+)
            }
            #[inline]
            fn call(&self, ready: &Self::Ready<'_>, row: &Row, env: &Env) -> Result<R::Lane, Stop> {
                $(let $a = match &ready.$at {
                    Some(Ok(ready)) => Held::Shared(ready),
                    Some(Err(fail)) => return Err(fail.clone().into()),
                    None => Held::Own($A::read(row, $at, env)?),
                };)+
                self($(match &$a {
                    Held::Shared(ready) => $A::lend(ready),
                    Held::Own(ready) => $A::lend(ready),
                }),+)
                .reply()
            }
        }
    };
}
function!(A a 0);
function!(A a 0, B b 1);
function!(A a 0, B b 1, C c 2);

pub(super) trait Builtin: Send + Sync {
    fn one(&self, inputs: &[Input], env: &Env) -> Result<Cell<'static>, Fail>;
    fn many<'a>(
        &self,
        call: &Call,
        inputs: &[Input],
        env: &Env,
        domain: Domain,
        faults: &mut Faults,
        out: &mut Vector<'a>,
    );
}
pub(super) struct Typed<A, R, F>(F, PhantomData<fn() -> (A, R)>);
impl<A: 'static, R: Reply + 'static, F: Function<A, R> + Send + Sync + 'static> Typed<A, R, F> {
    pub fn new(function: F) -> Box<dyn Builtin> {
        Box::new(Self(function, PhantomData))
    }
}
impl<A, R: Reply, F: Function<A, R> + Send + Sync> Builtin for Typed<A, R, F> {
    fn one(&self, inputs: &[Input], env: &Env) -> Result<Cell<'static>, Fail> {
        let row = Row::new(inputs, 0);
        let ready = F::Ready::default();
        match self.0.call(&ready, &row, env) {
            Ok(value) => Ok(value.cell()),
            Err(Stop::Null) => Ok(Cell::Null),
            Err(Stop::Fail(fail)) => Err(fail),
        }
    }
    fn many<'a>(
        &self,
        call: &Call,
        inputs: &[Input],
        env: &Env,
        domain: Domain,
        faults: &mut Faults,
        out: &mut Vector<'a>,
    ) {
        let constants = Row::new(inputs, 0);
        let ready = F::prepare(inputs, &constants, env);
        R::Lane::collect(out, domain.len, |i| {
            if !domain.active(i) || faults.failed(i) {
                return Ok(R::Lane::idle());
            }
            let row = Row::new(inputs, i);
            match self.0.call(&ready, &row, env) {
                Ok(value) => Ok(value),
                Err(Stop::Null) => Err(Cell::Null),
                Err(Stop::Fail(fail)) => {
                    faults.set(i, call.error(&fail));
                    Ok(R::Lane::idle())
                }
            }
        })
    }
}
