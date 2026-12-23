use crate::nodes::function::v2::limits::Limits;
use anyhow::Context;
use rquickjs::loader::Bundle;
use rquickjs::{embed, Runtime};
use std::rc::Rc;

static JS_BUNDLE: Bundle = embed! {
    "dayjs": "js/v1/dayjs.js",
    "big": "js/v1/big.js",
    "internals": "js/v1/internals.js"
};

pub(crate) fn create_runtime(limits: Option<&Rc<Limits>>) -> anyhow::Result<Runtime> {
    let runtime = limits
        .map_or_else(Runtime::new, Limits::runtime)
        .context("Failed to create runtime")?;
    runtime.set_loader(JS_BUNDLE, JS_BUNDLE);

    Ok(runtime)
}
