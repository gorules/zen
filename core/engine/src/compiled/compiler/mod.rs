mod dispatch;
mod graph;
mod javascript;
mod link;
mod policy;
mod schema;
pub(super) use schema::Validation;

use super::*;
use crate::model::*;
use ahash::HashMap;
pub(super) use dispatch::{Address, Classes, Dispatch, Hit, Subject};

/// What the names of an expression mean: the input, the local `$`, and the
/// graph with the number of nodes before it.
type Place = (Slot, Option<Slot>, Option<(Slot, usize)>);

#[derive(Default)]
struct Compiler {
    validators: crate::nodes::validator_cache::ValidatorCache,
    code: Vec<Arc<Code>>,
    ids: HashMap<(Name, ExpressionKind, Place), ExprId>,
    sites: usize,
    steps: bool,
    effects: usize,
    slots: Slots,
    scripts: HashMap<(Name, Name), Script>,
    js_compiler: Option<rquickjs::Context>,
    shared_state: bool,
    merges: bool,
    nodes: usize,
}

#[derive(Clone, Copy)]
struct Scope<'g> {
    input: Slot,
    record: Option<Slot>,
    dollar: Option<Slot>,
    nodes: Option<Published<'g>>,
}

#[derive(Clone, Copy)]
struct Published<'g> {
    slot: Slot,
    nodes: &'g [Node],
    edges: &'g [Edge],
    occurrences: &'g HashMap<Name, usize>,
    nested_input: Option<Slot>,
    items: bool,
    /// Read each field where it was written, not through later versions.
    fields: bool,
}

impl Scope<'_> {
    fn new(input: Slot) -> Self {
        Self {
            input,
            record: Some(input),
            dollar: None,
            nodes: None,
        }
    }
}
