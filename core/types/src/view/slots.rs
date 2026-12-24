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

pub type Key = hipstr::HipStr<'static>;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Step {
    Scope,
    Field(Key),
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
    index: ahash::HashMap<(Slot, Step), Slot>,
    children: Vec<Vec<Slot>>,
    groups: ahash::HashMap<Slot, (Slots, Vec<Slot>)>,
}

impl Default for Slots {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            index: Default::default(),
            children: vec![vec![]],
            groups: Default::default(),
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
    pub fn add(&mut self, parent: Slot, step: Step) -> Slot {
        assert!(parent.index() < self.len());
        let slot = Slot(self.len().try_into().expect("too many slots"));
        if !matches!(step, Step::Scope) {
            if let Some(&slot) = self.index.get(&(parent, step.clone())) {
                return slot;
            }
            self.index.insert((parent, step.clone()), slot);
            self.children[parent.index()].push(slot)
        }
        self.children.push(vec![]);
        self.paths.push(Path { parent, step });
        slot
    }
    pub fn scope(&mut self) -> Slot {
        self.add(Slot::ROOT, Step::Scope)
    }

    pub fn field(&mut self, parent: Slot, name: &str) -> Slot {
        self.add(parent, Step::Field(name.into()))
    }
    pub fn element(&mut self, parent: Slot, index: usize) -> Slot {
        self.add(parent, Step::Index(index))
    }
    pub fn get(&self, parent: Slot, step: Step) -> Option<Slot> {
        self.index.get(&(parent, step)).copied()
    }
    pub fn children(&self, parent: Slot) -> &[Slot] {
        &self.children[parent.index()]
    }
    pub fn ancestors(&self, s: Slot) -> impl Iterator<Item = Slot> + '_ {
        std::iter::successors(Some(s), |&id| {
            (!matches!(self[id].step, Step::Scope)).then_some(self[id].parent)
        })
        .skip(1)
    }
    pub fn descendants(&self, s: Slot) -> impl Iterator<Item = Slot> + '_ {
        let mut stack = smallvec::SmallVec::<[std::slice::Iter<'_, Slot>; 8]>::new();
        stack.push(self.children(s).iter());
        std::iter::from_fn(move || {
            loop {
                if let Some(&id) = stack.last_mut()?.next() {
                    if !self.children(id).is_empty() {
                        stack.push(self.children(id).iter())
                    }
                    return Some(id);
                }
                stack.pop();
            }
        })
    }
    /// Dotted object fields. Use field for a literal key containing a dot.
    pub fn intern(&mut self, name: &str) -> Slot {
        name.split('.')
            .fold(Slot::ROOT, |s, key| self.field(s, key))
    }
    pub fn fields(&self, root: Slot) -> Vec<(Slot, Slot, Step)> {
        self.descendants(root)
            .map(|s| (s, self[s].parent, self[s].step.clone()))
            .collect()
    }
    pub fn adopt(&mut self, target: Slot, root: Slot, fields: &[(Slot, Slot, Step)]) {
        let mut addresses = ahash::HashMap::from_iter([(root, target)]);
        for (slot, parent, step) in fields {
            let address = self.add(addresses[parent], step.clone());
            addresses.insert(*slot, address);
        }
    }
    /// A grouped result only stores its item fields. It does not need a
    /// second copy of the enclosing program's slot buffers.
    pub fn collection<'b>(&mut self, slot: Slot, paths: impl IntoIterator<Item = &'b str>) {
        let mut items = Slots::new();
        let fields = paths.into_iter().map(|p| items.intern(p)).collect();
        self.groups.insert(slot, (items, fields));
    }
    pub(super) fn items(&self, slot: Slot) -> (&Slots, &[Slot]) {
        let (items, fields) = &self.groups[&slot];
        (items, fields)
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
            record: Some(root),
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
    /// The root is a record on every row where this slot is one, or on all
    /// rows without it.
    pub record: Option<Slot>,
}
impl Mapping {
    /// Rebind one lexical item scope to a published list domain without
    /// extending the prepared layout. An absent field needs general projection.
    pub fn project_scope(
        &self,
        local: &Slots,
        enclosing: &Slots,
        scope: Slot,
        item: Slot,
    ) -> Option<Self> {
        assert_eq!(self.source, local.id);
        // Only the item scope is accessible to an independent closure.
        // The other outer addresses may belong to a different layout.
        let mut addresses = if self.target == enclosing.id {
            self.addresses.clone()
        } else {
            vec![Slot::ROOT; local.len()]
        };
        addresses[scope.index()] = item;
        for s in local.descendants(scope) {
            let p = &local[s];
            addresses[s.index()] = enclosing.get(addresses[p.parent.index()], p.step.clone())?;
        }
        Some(Self {
            source: self.source,
            target: enclosing.id,
            record: Some(item),
            addresses,
        })
    }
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
