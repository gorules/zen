//! Every producer has a distinct version. A reader can release a version only
//! after its last unconditional use. Unknown demands and escaping references pin it.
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
    pub inputs: Vec<usize>,
    pub lifetime: Lifetime,
    pub release: Vec<usize>,
}
impl Versions {
    pub fn new(inputs: Vec<usize>) -> Self {
        Self {
            inputs,
            ..Self::default()
        }
    }
    pub fn schedule(versions: &mut [Self], order: &[usize]) {
        let mut last = vec![None; versions.len()];
        for &id in order {
            for &input in &versions[id].inputs {
                last[input] = Some(id);
            }
        }
        for (source, reader) in last.into_iter().enumerate() {
            if let Some(id) = reader.filter(|_| versions[source].lifetime != Lifetime::Retained) {
                versions[id].release.push(source);
            }
        }
    }
}
