//! Compile-only QuickJS modules. No deserializer or external bytecode input.
use rquickjs::allocator::{Allocator, RustAllocator};
use rquickjs::{CatchResultExt, Ctx, Module};
use std::cell::Cell;
use std::ptr::null_mut;
use std::rc::Rc;
use std::sync::Arc;

/// The bytes never cross the public API. Only this build of QuickJS
/// produces and consumes them, and the plan outlives every request realm.
#[derive(Debug)]
pub(crate) struct Bytecode {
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

pub(crate) struct Heap {
    usage: Rc<Usage>,
    kept: Vec<*mut u8>,
}
#[derive(Default)]
pub(crate) struct Usage {
    pub bytes: Cell<usize>,
    pub limit: Cell<usize>,
    pub keep_freed: Cell<bool>,
}
impl Heap {
    const SMALL: usize = 4096;

    pub fn new(usage: Rc<Usage>) -> Self {
        let kept = Vec::new();
        Self { usage, kept }
    }

    fn admits(&self, size: usize) -> bool {
        size <= Self::SMALL || self.usage.bytes.get().saturating_add(size) <= self.usage.limit.get()
    }

    fn track(&self, ptr: *mut u8, held: usize) -> *mut u8 {
        if !ptr.is_null() {
            let size = unsafe { RustAllocator::usable_size(ptr) };
            let bytes = &self.usage.bytes;
            bytes.set(bytes.get() + size - held);
        }
        ptr
    }
}

impl Drop for Heap {
    fn drop(&mut self) {
        for ptr in self.kept.drain(..) {
            unsafe { RustAllocator.dealloc(ptr) }
        }
    }
}
unsafe impl Allocator for Heap {
    fn alloc(&mut self, size: usize) -> *mut u8 {
        match self.admits(size) {
            true => self.track(RustAllocator.alloc(size), 0),
            false => null_mut(),
        }
    }
    fn calloc(&mut self, count: usize, size: usize) -> *mut u8 {
        match self.admits(count.saturating_mul(size)) {
            true => self.track(RustAllocator.calloc(count, size), 0),
            false => null_mut(),
        }
    }
    unsafe fn dealloc(&mut self, ptr: *mut u8) {
        if self.usage.keep_freed.get() {
            return self.kept.push(ptr);
        }
        let bytes = &self.usage.bytes;
        bytes.set(bytes.get() - RustAllocator::usable_size(ptr));
        RustAllocator.dealloc(ptr)
    }
    unsafe fn realloc(&mut self, ptr: *mut u8, size: usize) -> *mut u8 {
        let held = RustAllocator::usable_size(ptr);
        match size <= held || self.admits(size) {
            true => self.track(RustAllocator.realloc(ptr, size), held),
            false => null_mut(),
        }
    }
    unsafe fn usable_size(ptr: *mut u8) -> usize {
        RustAllocator::usable_size(ptr)
    }
}
