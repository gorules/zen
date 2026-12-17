use smallvec::SmallVec;
use std::rc::Rc;
use zen_expression::Variable;
use zen_types::symbol::Symbol;
use zen_types::variable::{Shape as MapShape, VariableMap};

pub(crate) type Segments = SmallVec<[Symbol; 1]>;

#[derive(Debug)]
pub(crate) enum Nest {
    Leaf(Symbol, usize),
    Branch(Symbol, Nested),
}

#[derive(Debug)]
pub(crate) struct Nested {
    pub(crate) nodes: Vec<Nest>,
    keys: Option<Rc<MapShape>>,
}

impl Nested {
    pub(crate) fn of(segments: &[Segments], items: &[usize], depth: usize) -> Option<Nested> {
        let nodes = Nest::of(segments, items, depth)?;
        let mut map = VariableMap::with_capacity(nodes.len());
        nodes.iter().for_each(|node| {
            map.insert(node.key().clone(), Variable::Null);
        });
        let keys = map.shape().cloned();
        Some(Nested { nodes, keys })
    }
}

impl Nest {
    pub(crate) fn key(&self) -> &Symbol {
        match self {
            Nest::Leaf(key, _) | Nest::Branch(key, _) => key,
        }
    }

    fn of(segments: &[Segments], items: &[usize], depth: usize) -> Option<Vec<Nest>> {
        let mut nodes: Vec<Nest> = Vec::new();
        let mut seen: ahash::HashSet<&Symbol> = ahash::HashSet::default();
        let mut start = 0;
        while start < items.len() {
            let key = segments[items[start]].get(depth)?;
            let end = (start..items.len())
                .find(|&at| segments[items[at]].get(depth) != Some(key))
                .unwrap_or(items.len());
            if (start > 0 || end < items.len()) && !seen.insert(key) {
                return None;
            }
            let group = &items[start..end];
            let leaf = group
                .iter()
                .any(|&index| segments[index].len() == depth + 1);
            match (leaf, group) {
                (true, [index]) => nodes.push(Nest::Leaf(key.clone(), *index)),
                (true, _) => return None,
                (false, _) => nodes.push(Nest::Branch(
                    key.clone(),
                    Nested::of(segments, group, depth + 1)?,
                )),
            }
            start = end;
        }
        Some(nodes)
    }
}

impl Nested {
    pub(crate) fn build(&self, get: &impl Fn(usize) -> Option<Variable>) -> Option<VariableMap> {
        let values: SmallVec<[Option<Variable>; 8]> = self
            .nodes
            .iter()
            .map(|node| match node {
                Nest::Leaf(_, index) => get(*index),
                Nest::Branch(_, children) => children.build(get).map(Variable::from_object),
            })
            .collect();
        if let (Some(keys), true) = (&self.keys, values.iter().all(Option::is_some)) {
            return Some(VariableMap::from_shape(
                keys.clone(),
                values.into_iter().flatten(),
            ));
        }
        let mut map: Option<VariableMap> = None;
        for (node, value) in self.nodes.iter().zip(values) {
            if let Some(value) = value {
                map.get_or_insert_with(|| VariableMap::with_capacity(self.nodes.len()))
                    .insert(node.key().clone(), value);
            }
        }
        map
    }
}
