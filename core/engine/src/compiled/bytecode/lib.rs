//! Compile-only QuickJS modules. No deserializer or external bytecode input.
use rquickjs::{CatchResultExt, Ctx, Module};
use std::sync::Arc;

/// The bytes never cross the public API. Only this build of QuickJS
/// produces and consumes them, and the plan outlives every request realm.
#[derive(Debug)]
pub struct Bytecode {
    name: String,
    bytes: Vec<u8>,
}
impl Bytecode {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn compile(ctx: &rquickjs::Context, id: &str, source: &str) -> Option<Arc<Self>> {
        let name = format!("node:{id}");
        // Compile-only declaration. Invalid or unresolved modules are left
        // to normal registration, and can still be skipped by routing.
        let bytes = ctx.with(|ctx| {
            Module::declare(ctx.clone(), name.as_str(), source.as_bytes())
                .and_then(|m| m.write(Default::default()))
                .catch(&ctx)
                .ok()
        })?;
        Some(Arc::new(Self { name, bytes }))
    }
    pub fn load<'js>(&self, ctx: Ctx<'js>) -> rquickjs::Result<Module<'js>> {
        // SAFETY: private, unchanged Module::write output, same process,
        // same engine and endianness. No user-supplied byte buffers.
        unsafe { Module::load(ctx, &self.bytes) }
    }
}
