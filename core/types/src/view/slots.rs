use crate::symbol::Symbol;
use std::ops::Index;
use std::sync::atomic::{AtomicU64, Ordering};

/// An address is meaningful only in its owning layout.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
pub struct Slot(u32);

impl Slot {
    pub const ROOT: Self = Self(0);
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Scope,
    Field(Symbol),
    Index(usize),
}

#[derive(Debug)]
pub struct Path {
    pub parent: Slot,
    pub step: Step,
}

#[derive(Debug)]
pub struct Slots {
    id: u64,
    paths: Vec<Path>,
}

impl Default for Slots {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            paths: vec![Path {
                parent: Slot::ROOT,
                step: Step::Scope,
            }],
        }
    }
}

impl Slots {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.paths.len()
    }
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }
    pub fn iter(&self) -> impl Iterator<Item = (Slot, &Path)> {
        self.paths
            .iter()
            .enumerate()
            .map(|(i, path)| (Slot(i as u32), path))
    }
    fn add(&mut self, parent: Slot, step: Step) -> Slot {
        assert!(parent.index() < self.len());
        let slot = Slot(self.len().try_into().expect("too many slots"));
        self.paths.push(Path { parent, step });
        slot
    }
    pub fn scope(&mut self) -> Slot {
        self.add(Slot::ROOT, Step::Scope)
    }

    pub fn field(&mut self, parent: Slot, name: &str) -> Slot {
        for (slot, path) in self.iter() {
            if path.parent == parent && matches!(&path.step,Step::Field(key) if key.as_str()==name)
            {
                return slot;
            }
        }
        self.add(parent, Step::Field(name.into()))
    }
    pub fn element(&mut self, parent: Slot, index: usize) -> Slot {
        for (slot, path) in self.iter() {
            if path.parent == parent && path.step == Step::Index(index) {
                return slot;
            }
        }
        self.add(parent, Step::Index(index))
    }
    /// Dotted object fields. Use field for a literal key containing a dot.
    pub fn intern(&mut self, name: &str) -> Slot {
        name.split('.')
            .fold(Slot::ROOT, |s, key| self.field(s, key))
    }
    pub fn link(&mut self, local: &Slots) -> Mapping {
        self.link_at(Slot::ROOT, local)
    }
    /// Only the outer scope is shared. Each lexical item scope gets a fresh address.
    pub fn link_at(&mut self, root: Slot, local: &Slots) -> Mapping {
        self.link_with(root, local, &[])
    }

    /// Rebase selected local paths (for example unary $) and their descendants.
    pub fn link_with(&mut self, root: Slot, local: &Slots, overrides: &[(Slot, Slot)]) -> Mapping {
        assert!(root.index() < self.len());
        let mut addresses = Vec::with_capacity(local.len());
        addresses.push(root);
        for (id, path) in local.iter().skip(1) {
            if let Some(&(_, target)) = overrides.iter().find(|(s, _)| *s == id) {
                assert!(target.index() < self.len());
                addresses.push(target);
                continue;
            }
            let parent = addresses[path.parent.index()];
            addresses.push(match &path.step {
                Step::Scope => self.scope(),
                Step::Field(key) => self.field(parent, key),
                Step::Index(i) => self.element(parent, *i),
            });
        }
        Mapping {
            source: local.id,
            target: self.id,
            addresses,
        }
    }
}

impl Index<Slot> for Slots {
    type Output = Path;
    fn index(&self, s: Slot) -> &Path {
        &self.paths[s.index()]
    }
}

#[derive(Debug)]
pub struct Mapping {
    source: u64,
    target: u64,
    addresses: Vec<Slot>,
}
impl Mapping {
    pub fn connects(&self, local: &Slots, enclosing: &Slots) -> bool {
        self.source == local.id
            && self.target == enclosing.id
            && self.addresses.len() == local.len()
    }
}
impl Index<Slot> for Mapping {
    type Output = Slot;
    fn index(&self, slot: Slot) -> &Slot {
        &self.addresses[slot.index()]
    }
}
