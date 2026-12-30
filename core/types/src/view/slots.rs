use std::ops::Index;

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
    paths: Vec<Path>,
    index: ahash::HashMap<(Slot, Step), Slot>,
    children: Vec<Vec<Slot>>,
    groups: ahash::HashMap<Slot, (Slots, Vec<Slot>)>,
    /// Scopes hold their records by reference. A copy is another name for the
    /// same record, and what is written below one shows below all of them.
    pub references: bool,
}

impl Default for Slots {
    fn default() -> Self {
        Self {
            index: Default::default(),
            children: vec![vec![]],
            groups: Default::default(),
            references: false,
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
    pub fn below(&mut self, root: Slot, path: &[Step]) -> Slot {
        let next = |parent, step: &Step| self.add(parent, step.clone());
        path.iter().fold(root, next)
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
}

impl Index<Slot> for Slots {
    type Output = Path;
    fn index(&self, s: Slot) -> &Path {
        &self.paths[s.index()]
    }
}
