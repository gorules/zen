//! Which records of a version are the same as others, under another name.
use super::lane::{Key, Leak};
use super::{Arc, Slot};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound::{Included, Unbounded};

pub(super) type Path = Vec<Key>;

/// A version and the place of a record in it.
#[derive(Clone, PartialEq)]
pub(super) struct Origin {
    pub version: Slot,
    pub path: Path,
    /// Whether only the records inside of it are the same, as in one that was
    /// put together from others.
    pub inner: bool,
    /// What it was merged over. A record there makes it only the inner ones too.
    pub over: Vec<(Slot, Path)>,
}

/// Where the records at each path come from, which is nowhere for a value that
/// is none. All others are where they were in the versions before.
#[derive(Clone)]
pub(super) struct Names {
    version: Slot,
    before: Vec<Slot>,
    known: BTreeMap<Path, Arc<[Origin]>>,
}
impl Names {
    /// How far down records are told apart.
    const DEPTH: usize = 8;
    /// How many places a record is looked for in, the last ones first.
    const ORIGINS: usize = 128;
    /// How many versions a record is merged over before it may be any.
    const OVER: usize = 8;
    pub fn new(version: Slot) -> Self {
        Self {
            version,
            before: vec![version],
            known: BTreeMap::new(),
        }
    }
    /// The names in what may have been made of anything in this version.
    pub fn unknown(&self, version: Slot) -> Self {
        Self::new(version).joined(self, &[], version)
    }
    /// The names in a version that starts as this one.
    pub fn then(self, version: Slot) -> Self {
        Self { version, ..self }
    }
    pub fn path(path: &str) -> Path {
        let keys = path.split('.').filter(|key| !key.is_empty());
        keys.map(Key::from).collect()
    }
    fn of(&self, path: &[Key]) -> Vec<Origin> {
        let known = |n: usize| Some((self.known.get(&path[..n])?, &path[n..]));
        let Some((origins, rest)) = (0..=path.len()).rev().find_map(known) else {
            let whole = |version: &Slot| Origin {
                version: *version,
                path: path.to_vec(),
                inner: false,
                over: vec![],
            };
            let own = Some(&self.version);
            let own = own.filter(|own| path.is_empty() && !self.before.contains(own));
            return own.into_iter().chain(&self.before).map(whole).collect();
        };
        origins.iter().map(|origin| origin.below(rest)).collect()
    }
    /// A record that this version made there, of what was in the others.
    fn make(&mut self, path: Path, origins: impl IntoIterator<Item = Origin>) {
        if path.len() > Self::DEPTH {
            return;
        }
        let own = Origin {
            version: self.version,
            path: path.clone(),
            inner: false,
            over: vec![],
        };
        let mut all = vec![own];
        for origin in origins {
            if let Some(known) = all.iter_mut().find(|v| v.is(&origin)) {
                known.inner &= origin.inner;
                known.over.retain(|v| origin.over.contains(v))
            } else if all.len() < Self::ORIGINS {
                all.push(origin)
            }
        }
        self.known.insert(path, all.into());
    }
    /// Whether there is no record in a place, as far as that is known.
    fn plain(&self, path: &[Key]) -> bool {
        let known = (0..=path.len())
            .rev()
            .find_map(|n| self.known.get(&path[..n]));
        known.is_some_and(|origins| origins.is_empty())
    }
    /// The known places in one, itself first.
    fn inside(&self, place: &[Key]) -> Vec<(&Path, &Arc<[Origin]>)> {
        let known = self.known.range::<[Key], _>((Included(place), Unbounded));
        let inside = known.take_while(|(path, _)| path.starts_with(place));
        inside.collect()
    }
    fn clear(&mut self, place: &[Key]) {
        let inside = self.inside(place).into_iter();
        let paths: Vec<_> = inside.map(|(path, _)| path.clone()).collect();
        paths.iter().for_each(|path| {
            self.known.remove(path);
        })
    }
    /// Put a value in a place which is not a record.
    pub fn fill(&mut self, place: &[Key]) {
        self.clear(place);
        self.known.insert(place.to_vec(), Arc::default());
    }
    fn copy(&mut self, place: &[Key], from: &Self, part: &[Key], inner: bool) {
        let mut whole = from.of(part);
        whole.iter_mut().for_each(|origin| origin.inner |= inner);
        let inside = from.inside(part).into_iter();
        let inside = inside.map(|(path, origins)| (&path[part.len()..], origins.to_vec()));
        let inside = inside.filter(|(rest, _)| !rest.is_empty());
        for (rest, mut origins) in std::iter::once((&[][..], whole)).chain(inside) {
            let path = [place, rest].concat();
            if origins.is_empty() && !self.known.contains_key(&path) {
                self.known.insert(path, Arc::default());
                continue;
            }
            origins.extend(self.known.get(&path).iter().flat_map(|v| v.iter()).cloned());
            self.make(path, origins)
        }
    }
    /// Put a value in a place, which passes on parts of another version.
    pub fn write<'l>(
        &mut self,
        place: &[Key],
        from: &Self,
        leaks: impl IntoIterator<Item = &'l Leak>,
    ) {
        self.clear(place);
        self.make(place.to_vec(), []);
        for leak in leaks {
            self.copy(&[place, &leak.at].concat(), from, &leak.from, leak.merged)
        }
    }
    /// Put a part of another version in place of what was there.
    pub fn put(&mut self, place: &[Key], from: &Self, part: &[Key]) {
        self.clear(place);
        self.copy(place, from, part, false)
    }
    /// What the next version brings to a path, and then what was in the ones
    /// that it is merged over.
    fn over(next: Vec<Origin>, own: Vec<Origin>, over: &[Slot], path: &[Key]) -> Vec<Origin> {
        let mut origins = next;
        for origin in &mut origins {
            let room = origin.over.len() + over.len() <= Self::OVER;
            if room && !own.iter().any(|v| v.is(origin)) {
                let over = over.iter().map(|version| (*version, path.to_vec()));
                origin.over.extend(over)
            }
        }
        origins.extend(own);
        origins
    }
    /// Merge a part of another version over a place in the version `over`.
    pub fn merge(&mut self, place: &[Key], next: &Self, part: &[Key], over: Slot) {
        let above = 1..place.len().min(Self::DEPTH + 1);
        let above = above.map(|n| (place[..n].to_vec(), self.of(&place[..n])));
        let above: Vec<_> = above.collect();
        if next.plain(part) {
            for (path, origins) in above {
                self.make(path, origins)
            }
            return self.fill(place);
        }
        let own = self.inside(place).into_iter();
        let own = own.map(|(path, _)| path[place.len()..].to_vec());
        let inside = next.inside(part).into_iter();
        let inside = inside.map(|(path, _)| path[part.len()..].to_vec());
        let mut paths: BTreeSet<_> = own.chain(inside).collect();
        paths.insert(vec![]);
        let origins = |rest: Path| {
            let path = [place, &rest].concat();
            let next = next.of(&[part, &rest].concat());
            let origins = Self::over(next, self.of(&path), &[over], &path);
            (path, origins)
        };
        let (plain, paths): (Vec<_>, Vec<_>) =
            (paths.into_iter()).partition(|rest| next.plain(&[part, rest].concat()));
        let merged: Vec<_> = paths.into_iter().map(origins).chain(above).collect();
        for (path, origins) in merged {
            self.make(path, origins)
        }
        plain
            .iter()
            .for_each(|rest| self.fill(&[place, rest].concat()))
    }
    /// The version in which another one is merged over this one, which is made
    /// of the versions `over`.
    pub fn joined(&self, next: &Self, over: &[Slot], version: Slot) -> Self {
        let mut joined = self.clone().then(version);
        for version in &next.before {
            if !joined.before.contains(version) {
                joined.before.push(*version)
            }
        }
        for path in self.apart(next) {
            if next.plain(path) {
                match next.known.contains_key(path) {
                    true => joined.known.insert(path.clone(), Arc::default()),
                    false => joined.known.remove(path),
                };
                continue;
            }
            if self.plain(path) {
                match next.known.get(path) {
                    Some(origins) => joined.known.insert(path.clone(), origins.clone()),
                    None => joined.known.remove(path),
                };
                continue;
            }
            let origins = Self::over(next.of(path), self.of(path), over, path);
            joined.make(path.clone(), origins)
        }
        joined
    }
    /// The known paths which are not the same record in both.
    fn apart<'n>(&'n self, next: &'n Self) -> BTreeSet<&'n Path> {
        let same = |path: &&Path| match (self.known.get(*path), next.known.get(*path)) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a.is_empty() && b.is_empty(),
            _ => false,
        };
        let paths = self.known.keys().chain(next.known.keys());
        paths.filter(|path| !same(path)).collect()
    }
    /// The names in a new record with all that is in this one.
    pub fn renewed(mut self) -> Self {
        let mut origins = self.of(&[]);
        origins.iter_mut().for_each(|origin| origin.inner = true);
        self.make(vec![], origins);
        self
    }
    /// What the places in a version, which is merged over a place of this one,
    /// were in both, the version itself first. They are other records if there
    /// is nothing. All that is left out is what it was.
    pub fn shared(&self, place: &[Key], next: &Self) -> Vec<(Path, Option<Vec<Origin>>)> {
        let common = |path: &[Key]| {
            let own = self.of(&[place, path].concat());
            Origin::common(&own, &next.of(path))
        };
        let whole = common(&[]);
        let known = || next.known.keys();
        let new = next.before == [next.version] && next.version.index() > self.version.index();
        let own: Vec<_> = match new {
            true => known()
                .flat_map(|path| self.inside(&[place, path].concat()))
                .collect(),
            false => self.inside(place),
        };
        let own = own.into_iter().map(|(path, origins)| {
            let path = &path[place.len()..];
            let same = |other: &Arc<_>| Arc::ptr_eq(origins, other);
            (path, next.known.get(path).is_some_and(same))
        });
        let mut paths: BTreeMap<&[Key], bool> = own.collect();
        for path in known() {
            paths.entry(path).or_insert(false);
        }
        let plain = |path: &[Key]| !path.is_empty() && path.iter().all(|key| !key.contains('.'));
        let paths = paths
            .into_iter()
            .filter(|(path, same)| !same && plain(path))
            .filter(|(path, _)| !next.plain(path) && !self.plain(&[place, path].concat()));
        let paths = paths.map(|(path, _)| (path.to_vec(), common(path)));
        let mut shared = vec![(vec![], whole)];
        let mut new: Option<Path> = None;
        for (path, same) in paths {
            let known = match &new {
                Some(new) if path.starts_with(new) => true,
                _ => shared[0].1.is_none(),
            };
            if same.is_none() {
                if known {
                    continue;
                }
                new = Some(path.clone())
            }
            let above = |(above, _): &&(Path, _)| !above.is_empty() && path.starts_with(above);
            let as_above = shared.iter().rfind(above).is_some_and(|(above, origins)| {
                let below = |v: &Origin| v.below(&path[above.len()..]);
                let origins = origins.as_ref().map(|v| v.iter().map(below).collect());
                same.is_some() && same == origins
            });
            if as_above {
                continue;
            }
            shared.push((path, same))
        }
        shared
    }
}
impl Origin {
    /// A place inside of it.
    fn below(&self, rest: &[Key]) -> Self {
        let whole = rest.is_empty();
        Self {
            version: self.version,
            path: [&self.path, rest].concat(),
            inner: self.inner && whole,
            over: self.over.iter().filter(|_| whole).cloned().collect(),
        }
    }
    fn is(&self, other: &Self) -> bool {
        (self.version, &self.path) == (other.version, &other.path)
    }
    /// Where both can come from, if that is the same at all.
    fn common(own: &[Self], next: &[Self]) -> Option<Vec<Self>> {
        let mut same: Vec<Self> = vec![];
        for a in own {
            for b in next.iter().filter(|b| a.is(b)) {
                same.push(Self {
                    inner: a.inner || b.inner,
                    over: [&a.over[..], &b.over].concat(),
                    ..a.clone()
                })
            }
        }
        (!same.is_empty()).then_some(same)
    }
}
