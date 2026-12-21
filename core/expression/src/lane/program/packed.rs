//! A struct used as a field directory can omit unreferenced members and
//! collapse missing and null to the same read value. It must never be
//! decoded as an object. Prove that property on sealed physical operations,
//! over *all* sites of a bound operand, including closure bodies and the
//! masked instructions that remain behind a fold.
use super::{Binding, ClosureFunction, FetchFastTarget, FetchProjection, Kind, Op, Program, Reg};
use smallvec::SmallVec;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PackedAccess {
    #[default]
    Fields,
    // A single direct export can coexist with projected field readers.
    // The owning engine transfers that list after the failure mask.
    Forward(usize),
    // One indexed object at most per parent, with no whole-list load.
    Indexed,
    // Multiple observations can address the very same object.
    Shared,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PackedRead {
    fields: Vec<Arc<str>>,
    paths: Vec<PackedPath>,
    access: PackedAccess,
    indexed_return: Option<usize>,
    item_keys: bool,
}

/// All of these accesses are point reads in the original item domain.
/// Keep literal keys separate. A dot in a literal member is not a path
/// separator. The site is unique across the program and its closures.
#[derive(Debug, PartialEq, Eq)]
pub struct PackedPath {
    pub site: u32,
    pub keys: Box<[Arc<str>]>,
    pub element: bool,
}

impl PackedRead {
    /// This consumer needs the entire member order, even when its
    /// projected value directory is empty.
    pub fn item_keys(&self) -> bool {
        self.item_keys
    }

    pub fn fields(&self) -> &[Arc<str>] {
        &self.fields
    }

    pub fn access(&self) -> PackedAccess {
        self.access
    }

    /// One dedicated whole-list export, one indexed load per parent at
    /// most, and no item directory reads. A caller that can install that
    /// item in the returned list can forward it. Other bindings keep the
    /// ordinary Shared contract, including repeated parent selections.
    pub fn indexed_return(&self) -> Option<usize> {
        self.indexed_return
    }

    pub fn paths(&self) -> &[PackedPath] {
        &self.paths
    }

    fn path(&mut self, site: u32, keys: Box<[Arc<str>]>, element: bool) {
        self.field(&keys[0]);
        self.paths.push(PackedPath {
            site,
            keys,
            element,
        });
    }

    fn field(&mut self, key: &Arc<str>) {
        self.fields.push(key.clone());
    }

    fn index(&mut self, repeated: bool) {
        self.indexed_return = match (self.access, repeated) {
            (PackedAccess::Forward(output), false) => Some(output),
            _ => None,
        };
        self.access = match (self.access, repeated) {
            (PackedAccess::Fields, false) => PackedAccess::Indexed,
            _ => PackedAccess::Shared,
        };
    }
}

impl Program {
    // Retire adjacent field instructions only when their predecessor
    // has no other use, on the exact same mask. A later read of a live
    // intermediate still receives its complete object.
    pub(super) fn packed_chain(
        &self,
        mut at: usize,
        mut dst: Reg,
        first: &Arc<str>,
    ) -> Box<[Arc<str>]> {
        let mut keys = vec![first.clone()];
        while let Some(FetchProjection::Field(key)) = self.fetch_projection(at, dst) {
            keys.push(key);
            at += 1;
            dst = self.steps[at].op.dst().expect("sealed field");
        }
        keys.into_boxed_slice()
    }

    /// The site vector belongs to the root, even for nested closures.
    /// No proof for a mutable scope or for an unrecognized consumer.
    #[doc(hidden)]
    pub fn packed_reads(
        &self,
        sites: &[Binding],
        width: usize,
        borrowed: impl Fn(u32) -> Option<usize>,
    ) -> Vec<Option<PackedRead>> {
        if self.shared_writes || self.writes_env || sites.len() != self.site_keys.len() {
            return Vec::new();
        }
        let mut reads: Vec<_> = (0..width).map(|_| Some(PackedRead::default())).collect();
        let mut pending: SmallVec<[&Program; 4]> = smallvec::smallvec![self];
        while let Some(code) = pending.pop() {
            let nested = !std::ptr::eq(self, code);
            // A selected filter carries source item indices, even when
            // its consumer is itself a filter. Track those registers only
            // within the owning body and through their sealed lifetimes.
            let mut selected = SmallVec::<[(Reg, usize); 2]>::new();
            for (pos, step) in code.steps.iter().enumerate() {
                let op = &step.op;
                let source = match op {
                    Op::Fetch { source, .. } => *source,
                    _ => op.site(),
                };
                let mut slot = source.and_then(|site| match sites.get(site as usize)? {
                    Binding::Column(slot) => Some(*slot),
                    _ => None,
                });
                if let Op::Closure(c) = op {
                    pending.push(&c.body);
                    if c.source.is_none() {
                        slot = selected.iter().find(|(r, ..)| *r == c.list).map(|s| s.1);
                    }
                }
                if let Some(dst) = op.dst() {
                    // bind_selections already rejected reads that can
                    // observe two definitions across a partial overwrite.
                    selected.retain(|(reg, _)| *reg != dst);
                }
                let Some(slot) = slot else { continue };
                let Some(entry) = reads.get_mut(slot) else {
                    return Vec::new();
                };
                let Some(read) = entry else { continue };
                match op {
                    // A string suffix projects a literal receiver. It
                    // supplies no proof about packed list elements.
                    Op::Indexed { path, at, .. }
                        if !matches!(path.get(*at), Some(FetchFastTarget::Number(_))) =>
                    {
                        *entry = None;
                    }
                    Op::Indexed { path, at, site, .. } => match path.get(at + 1) {
                        Some(FetchFastTarget::String(_)) => {
                            let keys = path[at + 1..]
                                .iter()
                                .map_while(|target| match target {
                                    FetchFastTarget::String(key) => Some(key.clone()),
                                    _ => None,
                                })
                                .collect();
                            read.path(*site, keys, false);
                        }
                        _ => read.index(nested),
                    },
                    // IndexSource is private to Fetch and cannot be
                    // consumed by another instruction before the key.
                    Op::IndexSource {
                        load: super::Load::Path(path),
                        ..
                    } if super::literal_members(path).is_some() => *entry = None,
                    Op::IndexSource { .. } => {}
                    Op::Fetch {
                        projection: Some(FetchProjection::Field(key)),
                        source: Some(site),
                        ..
                    } => {
                        let dst = code.steps[pos + 1].op.dst().expect("sealed projection");
                        read.path(*site, code.packed_chain(pos + 1, dst, key), false);
                    }
                    Op::Fetch { .. } => read.index(nested),
                    Op::Env { site, .. } | Op::Path { site, .. } => {
                        let output = borrowed(*site);
                        read.indexed_return = match read.access {
                            PackedAccess::Indexed if !nested => output,
                            _ => None,
                        };
                        read.access = match (read.access, output) {
                            (PackedAccess::Fields, Some(output)) => PackedAccess::Forward(output),
                            _ => PackedAccess::Shared,
                        };
                    }
                    Op::LoadCall(c) if c.direct_length() => {}
                    Op::Fold(fold) => {
                        read.field(&fold.field);
                        if let Some(key) = &fold.filter {
                            read.field(key);
                        }
                    }
                    Op::Closure(c)
                        if !c.sequential
                            && (!c.body.whole_element || c.body.element_keys.is_some()) =>
                    {
                        read.item_keys |= c.body.element_keys.is_some();
                        for (at, inner) in c.body.steps.iter().enumerate() {
                            if let Op::Field {
                                src,
                                key,
                                site,
                                dst,
                                ..
                            } = &inner.op
                            {
                                if Some(*src) == c.body.element {
                                    read.path(*site, c.body.packed_chain(at, *dst, key), true);
                                }
                            }
                        }
                        if c.kind == ClosureFunction::Filter {
                            if !c.select || code.kinds[c.dst as usize] != Kind::List {
                                *entry = None;
                                continue;
                            }
                            if let Some(tally) = &c.tally {
                                read.field(&tally.field);
                            }
                            selected.push((c.dst, slot));
                        }
                    }
                    _ => *entry = None,
                }
            }
        }
        // The directory has no observable insertion order. A specialized
        // fold may discover the same keys in the opposite order.
        for read in reads.iter_mut().flatten() {
            if !read.fields.is_empty() || read.item_keys {
                read.indexed_return = None;
            }
            read.fields.sort_unstable();
            read.fields.dedup();
            read.paths.sort_unstable_by_key(|path| path.site);
        }
        reads
    }
}
