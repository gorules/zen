//! Policies where a block writes into a record that has a second name, or
//! into items which the next items or a reference look at.
use super::{lane, Block, EntityList, Expr, Op, Target};
use crate::policy::queries::scope::ReferenceField;
use lane::{Key, Leak};

type Path = Vec<Key>;

/// Items count as their list, and an entity as the list it goes through.
pub(super) struct Aliases<'p> {
    lists: &'p [EntityList],
    /// Another name and the first one for the same record: an owner or a
    /// reference, which each block looks up, or a value that was handed on.
    looked: Vec<(Path, Path)>,
    handed: Vec<(Path, Path)>,
    writes: Vec<Path>,
    /// Whether a later item or a reference looks at what a block writes.
    shown: bool,
}
impl<'p> Aliases<'p> {
    /// References can go round in a circle.
    const STEPS: usize = 16;

    pub fn new(blocks: &[Block], lists: &'p [EntityList], fields: &[ReferenceField]) -> Self {
        let mut aliases = Self {
            lists,
            looked: vec![],
            handed: vec![],
            writes: vec![],
            shown: false,
        };
        for list in lists {
            if let (Some(owner), Some((parent, _))) = (&list.owner, list.path.rsplit_once('.')) {
                let owner = format!("{}.{owner}", list.path);
                aliases
                    .looked
                    .push((Self::keys(&owner), Self::keys(parent)))
            }
        }
        for field in fields {
            let pair = (Self::keys(&field.path), Self::keys(&field.target));
            aliases.looked.push(pair)
        }
        for block in blocks {
            let earlier = aliases.writes.len();
            match &block.op {
                Op::Assign(assign) => (assign.list.iter())
                    .for_each(|a| aliases.write(&a.target, std::iter::once(&a.source))),
                Op::Assert(target, _) => aliases.write(target, std::iter::empty()),
                Op::Switch(s) => {
                    for (i, field) in s.outputs.iter().enumerate() {
                        let values = s.cases.iter().filter_map(|c| c.values.get(i)?.as_ref());
                        aliases.write(&field.target, values)
                    }
                }
                _ => {}
            }
            let Some(member) = &block.member else {
                continue;
            };
            let entity = lists[member.list].entity_name.as_ref();
            let looked = block.op.expressions().flat_map(|e| e.looked());
            aliases.shown |= looked
                .filter(|path| !matches!(&path[..], [name] if name.as_str() == entity))
                .map(|path| aliases.first(&aliases.full(path)))
                .any(|path| {
                    let mut writes = aliases.writes[earlier..].iter();
                    writes.any(|write| aliases.first(write).starts_with(&path))
                })
        }
        for field in fields {
            let target = Self::keys(&field.target);
            let mut writes = aliases.writes.iter().map(|path| aliases.first(path));
            aliases.shown |=
                writes.any(|path| path.len() > target.len() && path.starts_with(&target))
        }
        aliases
    }
    fn keys(path: &str) -> Path {
        path.split('.').map(Key::from).collect()
    }
    fn full(&self, path: &[Key]) -> Path {
        let name = path.first().map(Key::as_str);
        let named = |l: &&EntityList| Some(l.entity_name.as_ref()) == name;
        match self.lists.iter().find(named) {
            Some(list) => [Self::keys(&list.path), path[1..].to_vec()].concat(),
            None => path.to_vec(),
        }
    }
    fn write<'e>(&mut self, target: &Target, values: impl Iterator<Item = &'e Expr>) {
        let path = self.full(&Self::keys(&target.path));
        for Leak { at, from, .. } in values.flat_map(|e| e.leaks()) {
            let pair = ([&*path, at].concat(), self.full(from));
            if !self.handed.contains(&pair) {
                self.handed.push(pair)
            }
        }
        self.writes.push(path)
    }
    /// Whether a write goes below a name which was handed on, or below another
    /// one for something inside of it, or shows in the next item.
    pub fn written(&self) -> bool {
        if self.shown {
            return true;
        }
        let mut names: Vec<_> = (self.handed.iter())
            .flat_map(|(a, b)| [self.first(a), self.first(b)])
            .collect();
        let mut at = 0;
        while let Some(name) = names.get(at).cloned() {
            for (other, record) in &self.looked {
                let record = self.first(record);
                if other.starts_with(&name) && !names.contains(&record) {
                    names.push(record)
                }
            }
            at += 1
        }
        let mut writes = self.writes.iter().map(|path| self.first(path));
        writes.any(|path| (names.iter()).any(|n| path.len() > n.len() && path.starts_with(n)))
    }
    /// The name without owners and references on its way.
    fn first(&self, path: &[Key]) -> Path {
        let mut path = path.to_vec();
        for _ in 0..Self::STEPS {
            let mut looked = self.looked.iter();
            let Some((name, record)) = looked.find(|(name, _)| path.starts_with(name)) else {
                break;
            };
            path.splice(..name.len(), record.iter().cloned());
        }
        path
    }
}
