mod dispatch;
mod graph;
mod javascript;
pub(super) use javascript::Handler;
mod link;
mod policy;
mod schedule;
mod schema;
pub(super) use schema::Validation;

use super::*;
use crate::loader::DynamicLoader;
use crate::model::*;
use ahash::HashMap;
pub(super) use dispatch::{Direct, Dispatch};

#[derive(Copy, Clone, Eq, PartialEq, Hash)]
enum Form {
    Standard,
    Unary,
}

#[derive(Default)]
struct Compiler {
    validators: crate::nodes::validator_cache::ValidatorCache,
    code: Vec<Result<lane::Program, IsolateError>>,
    bindings: HashMap<(ExprId, Vec<Slot>), usize>,
    ids: HashMap<(Name, Form), ExprId>,
    sites: usize,
    steps: bool,
    effects: usize,
    slots: Slots,
    local_effects: usize,
    scripts: HashMap<Name, javascript::Script>,
    js_compiler: Option<rquickjs::Context>,
    shared_state: bool,
    isolate: bool,
}

#[derive(Clone, Copy)]
struct Scope<'g> {
    input: Slot,
    dollar: Option<Slot>,
    nodes: Option<Published<'g>>,
}

#[derive(Clone, Copy)]
struct Published<'g> {
    slot: Slot,
    names: &'g HashMap<Name, Slot>,
    nested_input: Option<Slot>,
    items: bool,
}

impl Scope<'_> {
    fn new(input: Slot) -> Self {
        Self {
            input,
            dollar: None,
            nodes: None,
        }
    }
}
