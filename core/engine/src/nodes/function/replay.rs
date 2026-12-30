use rquickjs::prelude::Func;
use rquickjs::{Ctx, Function, JsLifetime, Object};
use std::rc::Rc;
use zen_expression::context::EvaluationContext;
use zen_expression::lane::{Program, Runner};
use zen_expression::{IsolateError, Variable};

pub(crate) type Evaluation = Option<Rc<EvaluationContext>>;

#[derive(Clone, JsLifetime)]
pub(crate) struct Replay(Rc<EvaluationContext>);
impl Replay {
    pub fn attach(ctx: &Ctx, evaluation: &Evaluation) -> rquickjs::Result<()> {
        let Some(current) = evaluation else {
            return Ok(());
        };
        let attached = Self::of(ctx).is_some();
        Self::store(ctx, current);
        if attached {
            return Ok(());
        }
        if current.options.seed.is_some() {
            let random = Function::new(ctx.clone(), Self::random)?.with_name("random")?;
            ctx.globals()
                .get::<_, Object>("Math")?
                .set("random", random)?;
        }
        if current.options.now.is_some() {
            let pin: Function = ctx.eval(include_str!("../../../js/replay.js"))?;
            pin.call::<_, ()>((Func::from(Self::now),))?;
        }
        Ok(())
    }

    pub fn store(ctx: &Ctx, evaluation: &Rc<EvaluationContext>) {
        let _ = ctx.store_userdata(Self(evaluation.clone()));
    }

    pub fn of(ctx: &Ctx) -> Option<Self> {
        ctx.userdata::<Self>().map(|replay| replay.clone())
    }

    fn now(ctx: Ctx) -> Option<f64> {
        let now = Self::of(&ctx)?.0.options.now?;
        Some(now.timestamp_millis() as f64)
    }

    fn random(ctx: Ctx) -> Option<f64> {
        Self::of(&ctx)?.0.draw(|stream| stream.f64())
    }

    pub fn evaluate(&self, program: Program, input: Variable) -> Result<Variable, IsolateError> {
        let row = [self.0.row()];
        let bound = program
            .bind(&input)
            .with_context(&self.0)
            .with_origins(&row);
        Runner::new().one(&bound).map(Variable::from)
    }
}
