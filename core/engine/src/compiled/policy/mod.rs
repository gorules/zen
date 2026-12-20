//! Policy frontend. Source definitions and import resolution end at linking.
//! After validation, every entry runs the same physical program. Only the
//! observation adapter needs the source names behind its numbered sites.
pub(crate) mod artifact;
mod lower;
mod observe;
mod references;
mod requirements;
mod run;
pub(crate) mod validator;

use crate::compiled::runtime::{Key, Program};
use crate::workspace::BlockRef;
use artifact::Iteration;

pub(crate) struct PolicyPlan {
    program: Program,
    sites: Vec<BlockSite>,
    inputs: requirements::Requirements,
    references: references::Plan,
    layout: crate::compiled::runtime::InputSite<run::Layout>,
    derived_dates: Vec<Key>,
}

struct BlockSite {
    owner: BlockRef,
    projection: std::sync::OnceLock<Box<observe::Projection>>,
    iteration: Option<Iteration>,
    expressions: Vec<Key>,
    invalid: Vec<(usize, zen_expression::IsolateError)>,
}

#[cfg(test)]
mod tests;
