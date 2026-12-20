//! Link-time field versions. A slot's binary digits below its leading 1
//! are its path. Assigning slots consecutively bounds the height by the
//! number of distinct names, independently of graph depth and key order.
//! Only the edited path changes. A fork copies one root and joining two
//! versions stops at every shared subtree.
use super::*;

#[derive(Clone, Copy, Default)]
pub(super) struct Scope {
    pub replaced: bool,
    root: usize,
}

#[derive(Clone, Copy, Default)]
struct Node {
    value: Option<Reg>,
    child: [usize; 2],
}

pub(super) struct Scopes {
    slots: HashMap<Key, usize>,
    names: Vec<Key>,
    nodes: Vec<Node>,
}

impl Default for Scopes {
    fn default() -> Self {
        Self {
            slots: HashMap::default(),
            names: Vec::new(),
            // Index zero is the empty subtree at every depth.
            nodes: vec![Node::default()],
        }
    }
}

impl Scopes {
    fn path(slot: usize) -> impl Iterator<Item = usize> {
        (0..slot.ilog2()).rev().map(move |bit| (slot >> bit) & 1)
    }

    pub fn get(&self, scope: &Scope, key: &str) -> Option<Reg> {
        let slot = *self.slots.get(key)?;
        let mut index = scope.root;
        for edge in Self::path(slot) {
            index = self.nodes[index].child[edge];
        }
        self.nodes[index].value
    }

    pub fn define(&mut self, scope: &mut Scope, key: &Key, value: Reg) {
        let slot = *self.slots.entry(key.clone()).or_insert_with(|| {
            self.names.push(key.clone());
            self.names.len()
        });
        let mut node = self.nodes[scope.root];
        scope.root = self.nodes.len();
        for edge in Self::path(slot) {
            let child = node.child[edge];
            node.child[edge] = self.nodes.len() + 1;
            self.nodes.push(node);
            node = self.nodes[child];
        }
        node.value = Some(value);
        self.nodes.push(node);
    }

    fn compare(
        &self,
        a: usize,
        b: usize,
        slot: usize,
        changed: &mut impl FnMut(&Key, Option<Reg>, Option<Reg>),
    ) -> usize {
        if a == b {
            return 0;
        }
        let a = self.nodes[a];
        let b = self.nodes[b];
        if a.value != b.value {
            changed(&self.names[slot - 1], a.value, b.value);
        }
        1 + self.compare(a.child[0], b.child[0], slot * 2, changed)
            + self.compare(a.child[1], b.child[1], slot * 2 + 1, changed)
    }

    // Each change between adjacent edges ends one run of the same
    // register. Preserve gaps for replacements and external imports for
    // patches, without a second pass over every parent for every field.
    pub fn runs(&self, parents: &[&View]) -> HashMap<Key, Vec<(Range<usize>, Option<Reg>)>> {
        let mut runs = HashMap::default();
        let mut visited = 0;
        for (i, pair) in parents.windows(2).enumerate() {
            visited += self.compare(
                pair[0].scope.root,
                pair[1].scope.root,
                1,
                &mut |key, before, after| {
                    let ranges = runs
                        .entry(key.clone())
                        .or_insert_with(|| vec![(0..parents.len(), before)]);
                    ranges.last_mut().unwrap().0.end = i + 1;
                    ranges.push((i + 1..parents.len(), after));
                },
            );
        }
        layout::count("branch scope nodes compared", visited);
        runs
    }

    pub fn exports(&self, scope: Scope) -> Exports {
        let mut fields = HashMap::default();
        self.compare(0, scope.root, 1, &mut |key, _, reg| {
            fields.insert(key.clone(), reg.unwrap());
        });
        layout::count("branch scope nodes linked", self.nodes.len() - 1);
        Exports {
            replaced: scope.replaced,
            fields,
        }
    }
}
