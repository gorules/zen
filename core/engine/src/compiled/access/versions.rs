use crate::compiled::program::Id;
// Every producer has a distinct version. A reader can release a version only
// after its last unconditional use. Unknown demands and escaping references pin it.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lifetime {
    #[default]
    LastRead,
    // A field frame contains no observable containers. A scope cursor
    // may still publish this version through history or a live branch.
    Observable,
    Retained,
}
#[derive(Default)]
pub(crate) struct Versions {
    pub inputs: Vec<Id>,
    pub lifetime: Lifetime,
    pub release: Vec<Id>,
}
impl Versions {
    pub fn new(inputs: Vec<Id>) -> Self {
        Self {
            inputs,
            ..Self::default()
        }
    }
}
