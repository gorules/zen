//! Receiver paths use the same coordinates as the physical input fields.
//! A store replaces a member of its parent. A tree is an opaque reference:
//! any container reachable through it may be changed. Array elements inherit
//! the remaining path. No expression is evaluated to discover an effect.
use super::*;
use ahash::{HashMap, HashSet};
use std::borrow::Cow;
use zen_expression::lane::{Const, Op as Lane};
use zen_types::path::DotPath;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Target {
    pub path: Key,
    pub tree: bool,
}

impl Target {
    fn store(path: &str) -> Self {
        Self {
            path: Key::from(path),
            tree: false,
        }
    }

    fn tree(path: &str) -> Self {
        Self {
            path: Key::from(path),
            tree: true,
        }
    }

    fn receiver(&self) -> &str {
        if self.tree {
            &self.path
        } else {
            self.path.rsplit_once('.').map_or("", |(parent, _)| parent)
        }
    }

    fn mutates_receiver(&self) -> bool {
        self.tree || !self.receiver().is_empty()
    }

    fn affects(&self, key: &str) -> bool {
        key.is_empty()
            || self.path.is_empty()
            || DotPath::under(&self.path, key)
            || self.tree && DotPath::within(key, &self.path)
    }
}

fn unique<T: Clone + Eq + std::hash::Hash>(values: &mut Vec<T>) {
    if values.len() > 1 {
        let mut seen = HashSet::default();
        values.retain(|v| seen.insert(v.clone()));
    }
}

fn prefix(path: &str, key: &str) -> Key {
    if path.is_empty() {
        return Key::from(key);
    }
    if key.is_empty() {
        return Key::from(path);
    }
    Key::from(format!("{path}.{key}"))
}

fn tail<'a>(path: &'a str, base: &str) -> Option<&'a str> {
    if base.is_empty() {
        Some(path)
    } else if path == base {
        Some("")
    } else {
        DotPath::tail(path, base)
    }
}

impl Map {
    // Reads and writes through a named member share the parent's
    // coordinates. Most owners already have their canonical field name.
    pub(super) fn owner_path<'a>(&'a self, key: &'a str) -> Option<Cow<'a, str>> {
        let (alias, parent) = self.owner.as_ref()?;
        let field = DotPath::tail(key, self.name.as_deref()?)?;
        let suffix = tail(field, alias)?;
        Some(if alias == parent {
            Cow::Borrowed(field)
        } else if suffix.is_empty() {
            Cow::Borrowed(parent.as_ref())
        } else {
            Cow::Owned(format!("{parent}.{suffix}"))
        })
    }
}

// A point read can expose a member while the rest of its list stays
// columnar. Only loading the container itself can expose its outer handle.
// In a chain take the narrower transfer, across sibling uses the wider.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum Storage {
    Borrowed,
    // The terminal member's shape is a layout fact. The packed read
    // establishes identity only if it reaches an actual container.
    Projected,
    // An indexed reader and one dedicated return in the same instruction.
    // No other reader can observe the original list in this scope.
    Operand,
    Point,
    // A map opens its own item domain. It needs the same item handles
    // as a sibling point read, even when the outer list never escapes.
    Items,
    Shared,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Retention(pub Key, pub Storage);

impl Storage {
    // Packed point reads can share a per-item adapter. Opening a list as
    // a map bypasses that adapter. Competing readers must instead share
    // the item handles at the physical collection boundary.
    fn physical<'a>(self, path: &'a Key, list: Option<&'a Key>) -> (&'a Key, Self) {
        match list {
            Some(root) if self != Self::Borrowed => (root, Self::Items),
            _ => (path, self),
        }
    }

    // Projected reads participate in provenance and compete with whole
    // reads at a fork. Alone, they need only the packed site's adapter.
    fn retained(self) -> bool {
        matches!(self, Self::Point | Self::Items | Self::Shared)
    }
}

// A projected field has an exact suffix. A dynamically constructed object,
// filter or computed subscript may contain any part of the named operand.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Alias {
    output: Key,
    input: Key,
    // A mapped member has two coordinates. A write follows the entire
    // path (items.box.v), while a competing reader opens the outer list
    // (items). Keep that boundary even across exact renames and calls.
    list: Option<Key>,
    exact: bool,
    // Only a field of an item, never the item or collection itself.
    projected: bool,
    // The operand itself can escape. A point read can propagate writes
    // through its source without ever returning the whole collection.
    container: Storage,
}

impl Alias {
    fn direct(output: &str, input: &str) -> Self {
        Self {
            output: output.into(),
            input: input.into(),
            list: None,
            exact: true,
            projected: false,
            container: Storage::Shared,
        }
    }

    // An opaque read may expose any descendant. Count it as a
    // competitor without requesting a whole-scope binding.
    fn opaque(output: &str) -> Self {
        Self {
            exact: false,
            container: Storage::Projected,
            ..Self::direct(output, "")
        }
    }

    fn translate(&self, target: &Target) -> Option<Target> {
        if !target.affects(&self.output) {
            return None;
        }
        if self.exact {
            if let Some(suffix) = tail(&target.path, &self.output) {
                return Some(Target {
                    path: prefix(&self.input, suffix),
                    tree: target.tree,
                });
            }
        }
        Some(Target::tree(&self.input))
    }

    // Called only after matching the precise target. A map on the
    // source side is the outermost collection in source coordinates.
    fn list_origin(&self, list: Option<&Key>) -> Option<Key> {
        self.list.clone().or_else(|| {
            let list = list?;
            if self.exact && self.output.is_empty() && self.input.is_empty() {
                return Some(list.clone());
            }
            self.translate(&Target::tree(list))
                .map(|target| target.path)
        })
    }

    fn through(&self, source: &Self) -> Option<Self> {
        let mut alias = Self::direct(&self.output, &source.input);
        alias.exact = self.exact && source.exact;
        alias.projected = self.projected && source.exact;
        alias.container = self.container.min(source.container);
        if let Some(suffix) = tail(&self.input, &source.output) {
            if source.exact {
                alias.input = prefix(&source.input, suffix);
            }
        } else if let Some(suffix) = tail(&source.output, &self.input) {
            if self.exact {
                alias.output = prefix(&self.output, suffix);
            }
        } else {
            return None;
        }
        alias.list = source.list_origin(self.list.as_ref());
        Some(alias)
    }
}

// Each slot points at a prefix of an append-only list. An assignment
// captures the prefix visible before its own store. Rebinding a name can
// never change the origin of an earlier alias, even across a fork.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
struct View {
    scope: usize,
    end: usize,
}

#[derive(Clone, Copy)]
enum Origin {
    Local,
    Call(View),
    Demand(View),
}

struct Link {
    alias: Alias,
    source: View,
    // A call returns in the callee's coordinates. Its entry is bound to
    // source, which already accounts for the caller's selector and map.
    origin: Origin,
}

impl Link {
    fn new(alias: Alias, source: View) -> Self {
        Self {
            alias,
            source,
            origin: Origin::Local,
        }
    }
}

#[derive(Default)]
struct Scope {
    input: bool,
    links: Vec<Link>,
    fields: HashMap<Key, Vec<usize>>,
    nested: HashMap<Prefix, Vec<usize>>,
}

fn parents(key: &str) -> impl Iterator<Item = &str> {
    key.match_indices('.').map(|(at, _)| &key[..at])
}

impl Scope {
    fn add(&mut self, link: Link) {
        let i = self.links.len();
        let path = &link.alias.output;
        self.fields.entry(path.clone()).or_default().push(i);
        for parent in Prefix::ancestors(path) {
            self.nested.entry(parent).or_default().push(i);
        }
        self.links.push(link);
    }

    // A store can only write through a strict ancestor. A tree can also
    // reach the field itself and descendants. Preserve declaration order
    // across the matching lists without inspecting any sibling bindings.
    fn matching(&self, end: usize, target: &Target, found: &mut Vec<usize>) {
        found.clear();
        if target.path.is_empty() {
            found.extend(0..end);
            return;
        }
        let mut include = |indices: Option<&Vec<usize>>| {
            if let Some(indices) = indices {
                let n = indices.partition_point(|&i| i < end);
                found.extend_from_slice(&indices[..n]);
            }
        };
        include(self.fields.get(""));
        for path in parents(&target.path) {
            include(self.fields.get(path));
        }
        if target.tree {
            include(self.fields.get(&target.path));
            include(self.nested.get(target.path.as_ref()));
        }
        found.sort_unstable();
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Transfer {
    moved: bool,
    container: Storage,
    list: Option<Key>,
}

// The graph lives only during linking. A function returns a view, never
// the transitive closure of all possible output/input pairs.
#[derive(Default)]
struct Origins {
    scopes: Vec<Scope>,
    results: std::cell::RefCell<HashMap<(View, Target, Option<Key>), Rc<[(Target, Transfer)]>>>,
    #[cfg(test)]
    examined: std::cell::Cell<usize>,
}

impl Origins {
    fn input(&mut self) -> View {
        let scope = self.scopes.len();
        self.scopes.push(Scope {
            input: true,
            ..Scope::default()
        });
        View { scope, end: 0 }
    }

    fn append(&mut self, base: Option<View>, links: impl IntoIterator<Item = Link>) -> View {
        let mut links = links.into_iter().peekable();
        let scope = match base {
            Some(view) if links.peek().is_none() => return view,
            Some(view) if self.scopes[view.scope].links.len() == view.end => view.scope,
            other => {
                let mut scope = Scope::default();
                if let Some(prior) = other {
                    scope.add(Link::new(Alias::direct("", ""), prior));
                }
                self.scopes.push(scope);
                self.scopes.len() - 1
            }
        };
        let fields = &mut self.scopes[scope];
        for link in links {
            fields.add(link);
        }
        View {
            scope,
            end: fields.links.len(),
        }
    }

    fn sources(&mut self, slots: &HashMap<Slot, View>, src: &Source) -> View {
        if let Some(id) = src.direct() {
            return slots[&id];
        }
        let mut inputs = Vec::new();
        src.reads(|id| inputs.push(slots[&id]));
        unique(&mut inputs);
        self.append(
            None,
            inputs
                .into_iter()
                .map(|v| Link::new(Alias::direct("", ""), v)),
        )
    }

    // Cache each query once in the callee's coordinates, before applying
    // the caller's selector. Include the list boundary when a child returns
    // a renamed list. The same path can also be an ordinary write.
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn resolve(&self, view: View, target: Target, list: Option<Key>) -> Rc<[(Target, Transfer)]> {
        let key = (view, target, list);
        if let Some(results) = self.results.borrow().get(&key) {
            return results.clone();
        }
        let mut results = Vec::new();
        self.trace(view, &key.1, key.2.clone(), |path, transfer| {
            results.push((path, transfer))
        });
        unique(&mut results);
        let results: Rc<[_]> = results.into();
        self.results.borrow_mut().insert(key, results.clone());
        results
    }

    // Follow only paths reaching this receiver. An explicit work list
    // handles arbitrarily deep assignment chains within a function.
    fn trace(
        &self,
        start: View,
        target: &Target,
        list: Option<Key>,
        mut emit: impl FnMut(Target, Transfer),
    ) {
        let direct = Transfer {
            moved: false,
            container: Storage::Shared,
            list,
        };
        let mut pending = vec![(start, target.clone(), direct)];
        let mut seen = HashSet::default();
        let mut found = Vec::new();
        while let Some((view, write, changed)) = pending.pop() {
            let scope = &self.scopes[view.scope];
            if !seen.insert((view, write.clone(), changed.clone())) {
                continue;
            }
            scope.matching(view.end, &write, &mut found);
            #[cfg(test)]
            self.examined.set(self.examined.get() + found.len());
            for &index in found.iter().rev() {
                let link = &scope.links[index];
                let Some(next) = link.alias.translate(&write) else {
                    continue;
                };
                let transfer = Transfer {
                    moved: changed.moved || link.alias.output != link.alias.input,
                    container: changed.container.min(link.alias.container),
                    list: link.alias.list_origin(changed.list.as_ref()),
                };
                match link.origin {
                    Origin::Local => pending.push((link.source, next, transfer)),
                    Origin::Call(view) | Origin::Demand(view) => {
                        // A writer establishes its own captures when it runs.
                        // Preserve the translated write, but only promote an
                        // earlier caller alias or a mapped call to this scope.
                        let origins = self.resolve(view, next, transfer.list);
                        for (path, inner) in origins.iter().rev() {
                            pending.push((
                                link.source,
                                path.clone(),
                                Transfer {
                                    moved: transfer.moved
                                        || inner.moved && matches!(link.origin, Origin::Call(_)),
                                    container: transfer.container.min(inner.container),
                                    list: inner.list.clone(),
                                },
                            ));
                        }
                    }
                }
            }
            if scope.input {
                emit(write, changed);
            }
        }
    }
}

// Match escaped fields against writes using the same parent/tree rules
// as Target::affects. A wide row with sibling stores needs one pass.
fn live_escapes(writes: impl Iterator<Item = Target>) -> impl Fn(&(Key, bool)) -> bool {
    let mut affected = HashSet::default();
    let mut descendants = HashSet::default();
    let mut trees = HashSet::default();
    let mut any = false;
    for write in writes {
        any = true;
        // Replacing a field cannot mutate its old value. Only proper
        // ancestors of the receiver can be affected through a projection.
        let receiver = write.receiver().len();
        for path in Prefix::ancestors(&write.path) {
            if path.len() < receiver {
                descendants.insert(path.clone());
            }
            affected.insert(path);
        }
        if write.tree || write.path.is_empty() {
            trees.insert(write.path);
        }
    }
    move |(path, projected): &(Key, bool)| {
        let live = if *projected { &descendants } else { &affected };
        any && (path.is_empty()
            || trees.contains("")
            || live.contains(path.as_ref())
            || trees.contains(path)
            || parents(path).any(|p| trees.contains(p)))
    }
}

fn operands(p: &Expression) -> Vec<Key> {
    if p.opaque_inputs() {
        return vec!["".into()];
    }
    p.reads().map(Key::from).collect()
}

fn returns(p: &Expression, output: &str, index: usize, aliases: &mut Vec<Alias>) {
    if p.lane().detached_output(index) {
        return;
    }
    if let Some(path) = p.path() {
        aliases.push(Alias::direct(output, path));
    } else if let Some((path, _)) = p.lane().output_read(index) {
        aliases.push(Alias::direct(output, &path));
    } else if !p.scalar() && !p.lane().program().fresh_map_output() {
        // Preserve the full collection as a possible origin of the
        // projected child. A later descendant store can mutate that child.
        let projected = p.projected_items();
        let emit = |input, container| Alias {
            output: output.into(),
            input,
            list: None,
            exact: false,
            projected,
            container,
        };
        if !projected && p.opaque_inputs() {
            aliases.push(Alias::opaque(output));
        } else {
            aliases.extend(p.origins().map(|(key, whole)| emit(key.clone(), whole)));
        }
    }
}

// A replacement can expose both a parent and one of its children. Bind
// only the common subrecord, not every field of the parent. Repeated uses
// of one Lane register already share its value. Distinct loads (including
// masked loads) instead need a single source for a native object.
fn shared_records(p: &Expression, inherited: bool, retain: &mut Vec<Retention>) {
    if p.scalar() {
        return;
    }
    let sites = p.lane().program();
    if !inherited && sites.site_keys.len() < 2 || p.detached_outputs() {
        return;
    }
    let mut reads = HashSet::<&str>::default();
    if !inherited {
        reads.extend(p.containers().map(|(key, ..)| key.as_ref()));
    }
    for (key, kind, repeated) in p.containers() {
        if !kind.retained() {
            continue;
        }
        if inherited || parents(key).any(|path| reads.contains(path)) {
            retain.push(Retention(key.clone(), kind));
        } else if let Some(local) = repeated {
            retain.push(Retention(key.clone(), local));
        }
    }
}

// Replacing branches can each return the same input under a different
// name. Resolve the intersection before the fork, while the parent is
// still shared. A first-hit switch's different arms are disjoint.
#[derive(Default)]
struct Readers {
    fanout: proof::Fanout,
    paths: HashMap<(Option<usize>, Key), Reader>,
    opaque: HashMap<Option<usize>, OpaqueReads>,
}

// Unlike a pass-through edge, a dynamic selector can open a list without
// leaving a named path. Two such readers on one arm have no narrower
// intersection. Only non-mapped readers can share the *array* itself.
#[derive(Default)]
struct OpaqueReads {
    first: Option<usize>,
    whole: Option<usize>,
    required: Option<Storage>,
}

impl OpaqueReads {
    fn include(&mut self, read: usize, kind: Storage) {
        if *self.first.get_or_insert(read) != read {
            self.required.get_or_insert(Storage::Items);
        }
        if kind != Storage::Items && *self.whole.get_or_insert(read) != read {
            self.required = Some(Storage::Shared);
        }
    }
}

struct Reader {
    // None means at least two different readers. Keep this even for
    // inherited reads so admission is order independent.
    id: Option<usize>,
    kind: Storage,
    opens_items: bool,
}

impl Readers {
    fn forks(body: &Body) -> HashMap<Slot, Self> {
        #[derive(Default)]
        struct Uses<'a> {
            producer: Option<&'a Action>,
            arms: smallvec::SmallVec<[Option<usize>; 2]>,
            other: bool,
        }

        let mut uses = HashMap::<Slot, Uses<'_>>::default();
        for logical in &body.steps {
            if let Source::Join(edges) = &logical.action.src {
                for edge in edges {
                    uses.entry(edge.slot).or_default().arms.push(edge.arm);
                }
            }
        }
        uses.retain(|_, readers| readers.arms.len() > 1);
        if uses.is_empty() {
            return HashMap::default();
        }
        for logical in &body.steps {
            let step = &logical.action;
            if let Some(readers) = uses.get_mut(&step.dst) {
                // A reused slot has no single routing proof.
                readers.other |= readers.producer.replace(step).is_some();
            }
            if !matches!(step.src, Source::Join(_)) {
                step.src.reads(|slot| {
                    if let Some(readers) = uses.get_mut(&slot) {
                        readers.other = true;
                    }
                });
            }
        }
        uses.into_iter()
            .map(|(slot, users)| {
                let mut readers = Self::default();
                if let Some(producer) = users
                    .producer
                    .filter(|_| !users.other && slot != body.result)
                {
                    readers.fanout = producer.fanout(users.arms.into_iter());
                }
                (slot, readers)
            })
            .collect()
    }

    fn include(&mut self, edge: &Edge, read: usize, key: &Key, storage: Storage) {
        if storage == Storage::Borrowed {
            return;
        }
        let arm = self.fanout.arm(edge.arm);
        // Shared at the empty path denotes an inherited scope. It can
        // compete with a named read but it does not itself open a list.
        let opaque = key.is_empty() && matches!(storage, Storage::Items | Storage::Projected);
        if opaque {
            self.opaque.entry(arm).or_default().include(read, storage);
        }
        let prior = self.paths.entry((arm, key.clone())).or_insert(Reader {
            id: Some(read),
            kind: storage,
            opens_items: false,
        });
        prior.kind = prior.kind.max(storage);
        // A dynamic root load, like a map, bypasses named point adapters.
        prior.opens_items |= storage == Storage::Items || opaque;
        if prior.id != Some(read) {
            prior.id = None;
        }
    }

    // An opaque selector can identify only a containing scope. When a
    // sibling has a more precise path, open that list, never the scope.
    fn shared(
        &self,
        arm: Option<usize>,
        key: &Key,
        read: Option<usize>,
        kind: Storage,
    ) -> Option<Storage> {
        let arm = self.fanout.arm(arm);
        let mut shared = read.is_none();
        for path in std::iter::once(key.as_ref())
            .chain(parents(key))
            .chain([""])
        {
            let Some(other) = self.paths.get(&(arm, Key::from(path))) else {
                continue;
            };
            if read.is_some() && other.id == read {
                continue;
            }
            if other.opens_items {
                return Some(kind.max(Storage::Items));
            }
            shared = true;
        }
        shared.then_some(kind)
    }

    fn finish(self) -> Box<[Retention]> {
        let mut retain = Vec::new();
        if let Some(kind) = self.opaque.values().filter_map(|r| r.required).max() {
            retain.push(Retention("".into(), kind));
        }
        for ((arm, key), reader) in &self.paths {
            if key.is_empty() {
                continue;
            }
            if let Some(kind) = self.shared(*arm, key, reader.id, reader.kind) {
                if kind.retained() {
                    retain.push(Retention(key.clone(), kind));
                }
            }
        }
        unique(&mut retain);
        retain.into()
    }
}

// A replacing reader ends the carried scope. A patch, switch, or direct
// relay lets a later stage on that branch capture an unchanged field.
// Keep the first reader's identity until sibling paths meet again.
#[derive(Default)]
struct Branches {
    active: HashMap<Slot, Vec<(Edge, usize)>>,
}

impl Branches {
    fn incoming(
        &self,
        forks: &HashMap<Slot, Readers>,
        source: &Source,
        reader: usize,
    ) -> Vec<(Edge, usize)> {
        if forks.is_empty() {
            return Vec::new();
        }
        let mut active = Vec::new();
        source.reads(|slot| {
            if let Some(prior) = self.active.get(&slot) {
                active.extend_from_slice(prior);
            }
        });
        if let Source::Join(edges) = source {
            for edge in edges {
                if forks.contains_key(&edge.slot) {
                    active.push((*edge, reader));
                }
            }
            if edges.len() > 1 {
                // After reconvergence an observation is not a second
                // reader of either branch. Preserve outer forks only.
                let mut seen = HashMap::default();
                for (edge, read) in &active {
                    let prior = seen.entry(edge.slot).or_insert(Some(*read));
                    if *prior != Some(*read) {
                        *prior = None;
                    }
                }
                active.retain(|(edge, _)| seen[&edge.slot].is_some());
                unique(&mut active);
            }
        }
        active
    }
}

// Lane constructs a fresh local object. A later dotted insert can reach
// an input only through a value inserted earlier. Resolve direct loads
// from the emitted operands. A more complex producer (including a closure)
// keeps its possible source paths, never a guessed single receiver.
fn lane_writes(p: &Expression, writes: &mut Vec<Target>) {
    let code = p.lane().program();
    if !p.shared() {
        return;
    }
    let mut fields: Vec<Alias> = Vec::new();
    let mut precise = true;
    let mut start = None;
    let before = writes.len();
    for (at, step) in code.steps.iter().enumerate() {
        let (key, value) = match &step.op {
            Lane::AssignBegin { .. } => {
                if start.is_some() {
                    precise = false;
                    break;
                }
                start = Some(at + 1);
                continue;
            }
            Lane::AssignStep { key, value, .. } => {
                let Some(key_load) = start.and_then(|i| code.steps.get(i)) else {
                    precise = false;
                    break;
                };
                let Lane::Const { dst, id } = key_load.op else {
                    precise = false;
                    break;
                };
                let Some(Const::String(path)) = code.consts.get(id as usize) else {
                    precise = false;
                    break;
                };
                if dst != *key {
                    precise = false;
                    break;
                }
                start = Some(at + 1);
                (path.as_ref(), *value)
            }
            Lane::DollarInsert { key, value, .. } => (key.as_ref(), *value),
            Lane::Closure(_) | Lane::Branch { .. } | Lane::NullBranch { .. } => {
                precise = false;
                break;
            }
            _ => continue,
        };
        for field in &fields {
            if let Some(write) = field.translate(&Target::store(key)) {
                writes.push(write);
            }
        }
        if !code.steps[at + 1..].iter().any(|s| {
            matches!(
                s.op,
                Lane::AssignStep { .. } | Lane::DollarInsert { .. } | Lane::Closure(_)
            )
        }) {
            continue;
        }
        let Some(producer) = at.checked_sub(1).map(|i| &code.steps[i]) else {
            precise = false;
            break;
        };
        let origin = match &producer.op {
            Lane::Env { dst, site, .. } | Lane::Path { dst, site, .. } if *dst == value => {
                code.site_keys[*site as usize].as_deref()
            }
            Lane::Const { dst, .. } if *dst == value => continue,
            _ => None,
        };
        let Some(path) = origin else {
            precise = false;
            break;
        };
        if fields.iter().any(|a| DotPath::overlaps(&a.output, path)) {
            precise = false;
            break;
        }
        fields.push(Alias::direct(key, path));
    }
    if !precise || before == writes.len() {
        let inputs = operands(p);
        if inputs.is_empty() {
            writes.push(Target::tree(""));
        }
        for key in inputs {
            writes.push(Target::tree(&key));
        }
    }
}

// A mapped patch can expose the original item even without any stores.
// A selector building new item records only shares their member values.
#[derive(Clone, Default)]
pub(super) enum ItemShells {
    Discarded,
    Fresh,
    Replaced(Key),
    Siblings(Retention),
    // The selector is opaque or another branch can see the old items.
    #[default]
    Exposed,
}

#[derive(Clone, Default)]
pub(super) struct Access {
    pub shells: ItemShells,
    // Only an exact assignment can replace an injected owner. A write
    // below the same path still goes through the parent receiver.
    pub owner_store: bool,
    // Parent coordinates, then coordinates inside a mapped invocation.
    pub writes: Vec<Target>,
    // A returned item can alias another return from a locally produced
    // collection. Such a collection has no path back to a function
    // input. Resolve these handles on the reached write, before the
    // temporary through which the mutation occurs can be retired.
    pub mutates_receivers: bool,
    // Paths in the selected record or item, never in its parent.
    pub selected_records: Box<[Retention]>,
    // A direct call executes only its selector in the caller.
    pub selector: usize,
    pub items: Vec<Target>,
    // Identity-dependent commits must rebind the receiver between ordinals.
    pub ordered: bool,
    pub barrier: bool,
    pub history: bool,
}

impl Access {
    // Lane's item directory contains literal keys. Only plain names can
    // be compared directly with the normalized item store paths.
    pub fn disjoint_items(&self, map: &Map, fields: &[Key]) -> bool {
        fields.iter().all(|field| {
            DotPath::plain(field)
                && !map.owner.as_ref().is_some_and(|(owner, _)| owner == field)
                && !self
                    .items
                    .iter()
                    .any(|write| DotPath::overlaps(&write.path, field))
        })
    }
}

// Use the same dependency order for receiver provenance, replay, observation,
// signatures and conditional writer layouts. Count each use, including the
// same writer demanded by several cells. Cyclic dependencies and their users
// stay outside the order and cannot supply proofs to other functions.
pub(super) struct Dependencies {
    pub order: Vec<Id>,
    pub called: Vec<bool>,
    pub demanded: Vec<bool>,
}

impl Dependencies {
    fn new(bodies: &[Body]) -> Self {
        let n = bodies.len();
        let mut called = vec![false; n];
        let mut demanded = vec![false; n];
        let mut users = vec![Vec::new(); n];
        let mut waiting = vec![0usize; n];
        for (id, body) in bodies.iter().enumerate() {
            let mut depend = |target: Id| {
                waiting[id] += 1;
                users[target.0].push(Id(id));
            };
            for step in &body.steps {
                let a = &step.action;
                let writers: &[Id] = match &a.op {
                    Op::Call(target) => {
                        called[target.0] = true;
                        depend(*target);
                        &[]
                    }
                    Op::Demand(ids) => ids.as_slice(),
                    _ => &[],
                };
                for &target in writers
                    .iter()
                    .chain(a.needs.iter().flat_map(|n| &n.targets))
                {
                    demanded[target.0] = true;
                    depend(target);
                }
            }
        }
        let mut order: Vec<_> = (0..n).filter(|&id| waiting[id] == 0).map(Id).collect();
        let mut next = 0;
        while next < order.len() {
            for &id in &users[order[next].0] {
                waiting[id.0] -= 1;
                if waiting[id.0] == 0 {
                    order.push(id);
                }
            }
            next += 1;
        }
        Self {
            order,
            called,
            demanded,
        }
    }
}

// Read sets constrain *movement*, never the work that may fail. Every
// reachable issue is fallible, including selectors, calls and conditional
// demands. A linked body retains their order and sites. Only a successful
// result on the same live rows can discharge a repeatable sibling.
// A transitive upper bound on simultaneously live child and demand
// frames. Validation can suspend even though it does not affect tiling.
// Unknown recursion is never eligible for synchronous activation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Activation {
    Ready(u8),
    Deep,
    External,
    Recursive,
}

impl Default for Activation {
    fn default() -> Self {
        Self::Ready(1)
    }
}

impl Activation {
    pub(super) fn include(self, child: Self) -> Self {
        match (self, child) {
            (Self::Recursive, _) | (_, Self::Recursive) => Self::Recursive,
            (Self::External, _) | (_, Self::External) => Self::External,
            (Self::Deep, _) | (_, Self::Deep) => Self::Deep,
            (Self::Ready(_), Self::Ready(4..)) => Self::Deep,
            (Self::Ready(here), Self::Ready(nested)) => Self::Ready(here.max(nested + 1)),
        }
    }
}

#[derive(Default)]
pub(super) struct Effects {
    pub activation: Activation,
    pub writes: Vec<Target>,
    pub receivers: Vec<Key>,
    pub barrier: bool,
    pub host: bool,
    pub watch: bool,
    pub history: bool,
    // A frozen activation can carry a separate observation of the whole
    // environment alongside a projected physical argument. A live receiver
    // must instead be sampled at the actual transition.
    pub transitions: bool,
    pub operands: bool,
    pub frozen: bool,
    pub root_return: Option<Box<proof::RootReturn>>,
    // Local sites drive the backward read pass even in a leaf function.
    pub project_inputs: bool,
    pub calls: bool,
    pub repeatable: bool,
    // Returned fields after a normalized call, including untouched names.
    pub normalized_return: dates::Version,
    returned: View,
}

impl Effects {
    fn include(&mut self, child: &Self) {
        self.activation = self.activation.include(child.activation);
        self.host |= child.host;
        self.watch |= child.watch;
        self.transitions |= child.transitions;
        self.operands |= child.operands;
        self.frozen &= child.frozen;
    }

    // Conditional writers inherit the caller's environment. Index their
    // explicit destinations only. The unchanged input already survives in
    // the caller, so it must not introduce a wildcard on every demand.
    fn demand(&mut self, writer: &Self, graph: &mut Origins, source: View) -> View {
        self.include(writer);
        self.barrier |= writer.barrier;
        self.history |= writer.history;
        // Publish through the selected writer's return binding. Its own
        // receivers need identity only on a first visit. Keep the transitive
        // writes here so an earlier alias in the caller is still protected.
        for write in &writer.writes {
            self.follow(write, graph, source, false);
        }
        let view = writer.returned;
        let mut output = Vec::new();
        let mut seen = HashSet::default();
        for link in &graph.scopes[view.scope].links[..view.end] {
            let path = &link.alias.output;
            if seen.insert(path) {
                output.push(Link {
                    alias: Alias::direct(path, path),
                    source,
                    origin: Origin::Demand(view),
                });
            }
        }
        graph.append(Some(source), output)
    }

    fn follow(&mut self, target: &Target, graph: &Origins, source: View, stabilize: bool) {
        let mut require = |t: &Target| {
            if t.mutates_receiver() {
                self.receivers.push(Key::from(t.receiver()));
            }
        };
        if stabilize {
            require(target);
        }
        graph.trace(source, target, None, |write, changed| {
            if stabilize || changed.moved {
                require(&write);
            }
            self.writes.push(write);
        });
    }

    // An explicit root selector changes the scope shell, but the body
    // still reads its members in the original coordinates. Keep the same
    // named receiver on a competing branch or an inherited publication.
    fn root_selector(p: &Expression) -> bool {
        let code = p.lane().program();
        matches!(code.steps.as_slice(), [step] if matches!(step.op, Lane::RootEnv { dst } if dst == code.out))
    }

    fn select(step: &Action) -> Vec<Alias> {
        let mut inputs = Vec::new();
        match &step.select {
            Some(Selector::Expr(p)) if Self::root_selector(p) => {
                inputs.push(Alias::direct("", ""));
            }
            Some(Selector::Expr(p)) => returns(p, "", 0, &mut inputs),
            Some(Selector::Path(p)) => inputs.push(Alias::direct("", p.path().unwrap())),
            Some(Selector::List { path, fields, .. }) if !fields.is_empty() => {
                for (key, source) in fields {
                    inputs.push(Alias::direct(key, &prefix(path, source)));
                }
            }
            Some(Selector::List { path, .. }) => inputs.push(Alias::direct("", path)),
            None => inputs.push(Alias::direct("", "")),
        }
        if let Some(map) = &step.map {
            if let Some(name) = &map.name {
                inputs.push(Alias::direct(name, &map.path));
                if let Some((owner, path)) = &map.owner {
                    inputs.push(Alias::direct(&prefix(name, owner), path));
                }
            } else {
                if !map.path.is_empty() {
                    inputs = inputs
                        .iter()
                        .filter_map(|a| Alias::direct("", &map.path).through(a))
                        .collect();
                }
                for input in &mut inputs {
                    input.list = Some(match &step.select {
                        // A literal projection can give several names to
                        // one source member. All open the same list.
                        Some(Selector::List { path, .. }) => path.clone(),
                        _ => input.input.clone(),
                    });
                }
            }
        }
        inputs
    }

    fn derive(
        body: Body,
        mut readers: HashMap<Slot, Readers>,
        known: &[Option<Self>],
        aliases: bool,
        graph: &mut Origins,
    ) -> (Self, Body<LinkedStep>, Vec<(Key, bool)>) {
        let mut steps = Vec::with_capacity(body.steps.len());
        let mut result = Self {
            repeatable: true,
            frozen: true,
            project_inputs: !readers.is_empty(),
            ..Self::default()
        };
        let mut slots = HashMap::default();
        let input = graph.input();
        slots.insert(Slot::INPUT, input);
        let mut escaped = Vec::new();
        let mut local = Vec::new();
        let mut branches = Branches::default();
        let mut patches = Vec::new();
        let aliases = aliases || !readers.is_empty();
        for logical in body.steps {
            let step = &logical.action;
            let mut source = if aliases {
                graph.sources(&slots, &step.src)
            } else {
                input
            };
            // A later conditional writer can read an earlier writer's
            // publication. Keep both the pre- and post-demand alternatives.
            for &id in step.needs.iter().flat_map(|n| &n.targets) {
                source = result.demand(known[id.0].as_ref().unwrap(), graph, source);
            }
            let mut access = Access::default();
            let mut callee = None;
            let mut outputs = Vec::new();
            let mut stores = Vec::new();
            let mut retain = Vec::new();
            let mut records = Vec::new();
            let mut inherited = step.publish.mode != Write::Replace;
            let named = step.map.as_ref().filter(|m| m.name.is_some());
            let snapshot =
                matches!(&step.op, Op::Lookup(table) if table.mode != lookup::Mode::Ordered);
            step.op.expressions(|program, output| {
                access.barrier |= program.draws();
                lane_writes(program, &mut access.items);
                if output && !snapshot && named.is_none() {
                    shared_records(program, inherited, &mut records);
                }
            });
            // Lane can write through a local history handle even under a
            // projection. Resolve that effect before rebasing item paths.
            // A mapped body shares its history with the other ordinals.
            access.history = step.history.body.whole() && !access.items.is_empty();
            // The selector itself can construct a pair of aliases. A patch
            // also preserves the unselected side in the enclosing object.
            // A map borrows its list and handles escapes on the item domain.
            if let Some(Selector::Expr(p)) = &step.select {
                shared_records(p, inherited && !snapshot && step.map.is_none(), &mut retain);
            }
            if step.map.is_none() {
                match &step.select {
                    None => retain.append(&mut records),
                    Some(Selector::Expr(p)) if inherited && Self::root_selector(p) => {
                        retain.append(&mut records);
                    }
                    Some(Selector::Path(p)) if inherited => {
                        let base = p.path().unwrap();
                        retain.extend(
                            records
                                .drain(..)
                                .map(|Retention(key, kind)| Retention(prefix(base, &key), kind)),
                        );
                    }
                    _ => {}
                }
            }
            match &step.op {
                Op::Host(_) => {
                    result.activation = result.activation.include(Activation::External);
                    result.host = true;
                    access.barrier = true;
                    if !logical.by_value {
                        access.items.push(Target::tree(""));
                        access.history = step.history.body.whole();
                        outputs.push(Alias::opaque(""));
                    }
                }
                Op::Validate(_) | Op::Copy => {
                    if matches!(step.op, Op::Validate(_)) {
                        result.activation = result.activation.include(Activation::External);
                        access.barrier = true;
                    }
                    outputs.push(Alias::direct("", ""));
                }
                Op::Demand(ids) => {
                    inherited = true;
                    for &id in ids {
                        source = result.demand(known[id.0].as_ref().unwrap(), graph, source);
                    }
                }
                Op::Call(id) => {
                    let child = known[id.0].as_ref().unwrap();
                    access.barrier |= child.barrier;
                    access.history |= child.history && step.history.body.whole();
                    result.include(child);
                    result.calls = true;
                    callee = Some(child);
                    if child.history {
                        // A child can reach any of its input receivers through
                        // local history. Its $nodes paths are not caller fields.
                        access.items.push(Target::tree(""));
                    } else {
                        access.items.extend_from_slice(&child.writes);
                    }
                }
                Op::Compute(c) => {
                    if aliases && c.outputs.is_empty() {
                        returns(&c.program, "", 0, &mut outputs);
                    }
                    for (i, key) in c.outputs.iter().enumerate() {
                        stores.push(key.clone());
                        if aliases {
                            returns(&c.program, key, i, &mut outputs);
                        }
                    }
                }
                Op::Choose(c) => {
                    if let Some(key) = &c.output {
                        stores.push(key.clone());
                        for p in c.values.iter().flatten() {
                            returns(p, key, 0, &mut outputs);
                        }
                    } else {
                        inherited = true;
                    }
                }
                Op::Lookup(table) => {
                    // Unary tests bind $ to a header value, not to a field
                    // literally named $ in the request.
                    if access.items.iter().any(|w| DotPath::within(&w.path, "$")) {
                        for header in table.inputs().iter().flatten() {
                            if let Some(p) = &header.program {
                                for key in operands(p) {
                                    access.items.push(Target::tree(&key));
                                }
                            }
                        }
                    }
                    if table.mode == lookup::Mode::Ordered {
                        for (i, (key, _)) in table.outputs().iter().enumerate() {
                            if key.is_empty() {
                                continue;
                            }
                            stores.push(key.clone());
                            for row in &table.rules {
                                if let Some(p) = row
                                    .values
                                    .get(i)
                                    .and_then(Option::as_ref)
                                    .and_then(|cell| cell.program.as_ref())
                                {
                                    returns(p, key, 0, &mut outputs);
                                }
                            }
                        }
                    }
                }
                Op::Assert(a) => stores.push(a.output.clone()),
                Op::Fail(_) => {}
            }
            if let Some(Selector::Expr(p)) = &step.select {
                result.barrier |= p.draws();
                lane_writes(p, &mut access.writes);
            }
            unique(&mut access.items);
            unique(&mut access.writes);
            access.selector = access.writes.len();
            // A collect lookup always publishes an array, including [] for
            // a miss. Root patching replaces its input with that array.
            // The caller still patches the collected list at its own path.
            // Keep selection and receiver writes independent of publication.
            let anonymous = step.map.is_some() && named.is_none();
            if anonymous
                && (step.publish.mode != Write::Patch
                    || matches!(&step.op, Op::Lookup(t) if t.mode == lookup::Mode::Collect))
            {
                access.shells = ItemShells::Discarded;
            }
            let patch_items = anonymous && !matches!(access.shells, ItemShells::Discarded);
            let selected = if aliases || patch_items {
                Self::select(step)
            } else {
                Vec::new()
            };
            if patch_items {
                // An exact replacement can only share an item with a live
                // alias. A second destination exposes both versions, even
                // in a program containing nothing but scalar computations.
                let output = step.publish.path.as_deref().unwrap_or("");
                access.shells = match (&step.select, selected.as_slice()) {
                    (Some(Selector::List { path, fields, .. }), _) if !fields.is_empty() => {
                        if !output.is_empty() && path.as_ref() != output {
                            retain.push(Retention(path.clone(), Storage::Shared));
                        }
                        ItemShells::Fresh
                    }
                    (_, [item]) if item.exact => {
                        if output.is_empty() || item.input.as_ref() == output {
                            ItemShells::Replaced(item.input.clone())
                        } else {
                            result.project_inputs = true;
                            ItemShells::Siblings(Retention(item.input.clone(), Storage::Items))
                        }
                    }
                    _ => {
                        if !output.is_empty() {
                            for item in &selected {
                                retain.push(Retention(item.input.clone(), Storage::Shared));
                            }
                        }
                        ItemShells::Exposed
                    }
                };
            }
            for write in &access.items {
                for input in &selected {
                    if let Some(w) = input.translate(write) {
                        access.writes.push(w);
                    }
                }
            }
            for write in &access.writes {
                if step.history.needed()
                    && (write.path.is_empty() || DotPath::within(&write.path, "$nodes"))
                {
                    access.history = true;
                }
                result.follow(write, graph, source, true);
            }
            // Parent references in a named map are shared by ordinals.
            // An item-only conflict check cannot order a broadcast write.
            let mut shared_parent = false;
            if let Some(name) = named.and_then(|m| m.name.as_deref()) {
                shared_parent = access.items.iter().any(|w| !DotPath::under(&w.path, name));
                let projection = Alias::direct(name, "");
                access.items = access
                    .items
                    .iter()
                    .filter_map(|w| projection.translate(w))
                    .collect();
            }
            if step.publish.mode == Write::Assign {
                for key in &stores {
                    let mut path = key.clone();
                    if let Some(map) = named {
                        let name = map.name.as_deref().unwrap();
                        if let Some(field) = tail(key, name) {
                            access.items.push(Target::store(field));
                            path = prefix(&map.path, field);
                        }
                        if let Some(parent) = map.owner_path(key) {
                            access.owner_store |= map
                                .owner
                                .as_ref()
                                .is_some_and(|(_, path)| path.as_ref() == parent.as_ref());
                            let write = Target::store(&parent);
                            result.follow(&write, graph, source, true);
                            access.writes.push(write);
                        }
                    }
                    let write = Target::store(&path);
                    result.follow(&write, graph, source, false);
                    access.writes.push(write);
                }
                if let Some(map) = named {
                    let parent = Target::store(&map.path);
                    result.follow(&parent, graph, source, false);
                    access.writes.push(parent);
                }
            }
            if aliases {
                let mut links = Vec::new();
                let output = step.publish.path.as_deref().unwrap_or("");
                let active = branches.incoming(&readers, &step.src, steps.len());
                let mut relay = inherited;
                let mut branch = |key: &Key, kind| {
                    for (edge, read) in &active {
                        readers
                            .get_mut(&edge.slot)
                            .expect("linked fork")
                            .include(edge, *read, key, kind);
                    }
                };
                if inherited && !active.is_empty() {
                    branch(&Key::from(""), Storage::Shared);
                }
                // An anonymous loop patches each selected item before
                // patching the resulting list into the caller. The merge
                // can keep either list, independently on each row. The
                // inherited view covers the old list. Also follow fields
                // retained from the selector, even for value-only tables.
                if patch_items {
                    // Even a scalar patch can keep an equal receiver. Bind
                    // the common list before either edge can select an item.
                    // Resolve competing readers only after all arms link.
                    if matches!(&access.shells, ItemShells::Replaced(_)) {
                        patches
                            .extend(active.iter().map(|&(edge, read)| (edge, read, steps.len())));
                    }
                    for item in &selected {
                        let (path, kind) = item.container.physical(&item.input, item.list.as_ref());
                        branch(path, kind);
                        let mut link = item.clone();
                        link.output = prefix(output, &item.output);
                        if link.input != link.output {
                            escaped.push((link.input.clone(), false));
                        }
                        links.push(Link::new(link, source));
                    }
                }
                if let Op::Call(id) = &step.op {
                    let child = known[id.0].as_ref().unwrap().returned;
                    // Resolve only the set of escaping inputs. Keep the
                    // precise output path relation in the callee graph.
                    for (origin, transfer) in graph.resolve(child, Target::tree(""), None).iter() {
                        if patch_items && transfer.moved {
                            let (path, kind) = transfer
                                .container
                                .physical(&origin.path, transfer.list.as_ref());
                            if kind.retained() {
                                records.push(Retention(path.clone(), kind));
                            }
                        }
                        for select in &selected {
                            if let Some(input) = select.translate(origin) {
                                let list = select.list_origin(transfer.list.as_ref());
                                let (path, kind) = transfer
                                    .container
                                    .min(select.container)
                                    .physical(&input.path, list.as_ref());
                                if named.is_none() {
                                    branch(path, kind);
                                }
                                if step.map.is_none() {
                                    relay |= input.path.is_empty()
                                        && output.is_empty()
                                        && !transfer.moved
                                        && select.exact;
                                }
                                if transfer.moved || input.path.as_ref() != output {
                                    // A pass-through caller owns the prior version too.
                                    // A child can return it under another name even
                                    // when neither function contains a store.
                                    if step.publish.mode == Write::Patch
                                        && step.map.is_none()
                                        && kind.retained()
                                    {
                                        retain.push(Retention(path.clone(), kind));
                                    }
                                    escaped.push((input.path, false));
                                }
                            }
                        }
                    }
                    let argument =
                        graph.append(None, selected.into_iter().map(|a| Link::new(a, source)));
                    let mut publish = |alias| {
                        links.push(Link {
                            alias,
                            source: argument,
                            origin: Origin::Call(child),
                        })
                    };
                    publish(Alias::direct(output, ""));
                    if let Some(map) = named {
                        publish(Alias::direct(&map.path, map.name.as_deref().unwrap()));
                    }
                } else {
                    unique(&mut outputs);
                    for mut out in outputs {
                        if let Some(map) = named {
                            if let Some(field) = tail(&out.output, map.name.as_deref().unwrap()) {
                                out.output = prefix(&map.path, field);
                            }
                        } else if let Some(path) = &step.publish.path {
                            out.output = prefix(path, &out.output);
                        }
                        for input in &selected {
                            let Some(link) = out.through(input) else {
                                continue;
                            };
                            if named.is_none() {
                                let (path, kind) =
                                    link.container.physical(&link.input, link.list.as_ref());
                                branch(path, kind);
                            }
                            if step.map.is_none() {
                                relay |=
                                    link.input.is_empty() && link.output.is_empty() && link.exact;
                            }
                            if link.input != link.output {
                                escaped.push((link.input.clone(), link.projected));
                            }
                            links.push(Link::new(link, source));
                        }
                    }
                }
                let next = graph.append(inherited.then_some(source), links);
                slots.insert(step.dst, next);
                if !active.is_empty() {
                    if relay {
                        branches.active.insert(step.dst, active);
                    } else {
                        branches.active.remove(&step.dst);
                    }
                }
            }
            unique(&mut access.writes);
            unique(&mut access.items);
            access.mutates_receivers = access.writes.iter().any(Target::mutates_receiver);
            local.extend(access.writes.iter().cloned());
            result.history |= access.history;
            result.barrier |= access.barrier;
            if step.map.is_some() {
                // A child may write a common ancestor through its inherited
                // history even when the selected item handles are disjoint.
                access.ordered = logical.ordered || shared_parent || access.history;
            } else {
                access.items.clear();
            }
            result.transitions |= logical.observation.full();
            result.operands |= logical
                .observation
                .operands()
                .is_some_and(|keys| !keys.is_empty());
            result.frozen &= step.publish.mode != Write::Assign
                && step.needs.is_empty()
                && access.writes.is_empty()
                && !matches!(step.op, Op::Demand(_));
            unique(&mut retain);
            unique(&mut records);
            access.selected_records = records.into();
            let mut linked = LinkedStep::new(logical, access, callee);
            linked.retain = retain;
            result.repeatable &= linked.proof.repeatable;
            steps.push(linked);
        }
        // A scope relayed all the way to the return can expose the
        // original array alongside a dynamic result. An intermediate
        // relay followed by a named projection contributes only that name.
        if let Some(live) = branches.active.get(&body.result) {
            for &(edge, read) in live {
                let fork = readers.get_mut(&edge.slot).expect("linked fork");
                let arm = fork.fanout.arm(edge.arm);
                if let Some(opaque) = fork.opaque.get_mut(&arm) {
                    opaque.include(read, Storage::Shared);
                }
            }
        }
        for (edge, read, pc) in patches {
            let shells = &mut steps[pc].access.shells;
            if let ItemShells::Replaced(path) = shells {
                if readers[&edge.slot]
                    .shared(edge.arm, path, Some(read), Storage::Items)
                    .is_some()
                {
                    *shells = ItemShells::Exposed;
                }
            }
        }
        unique(&mut escaped);
        unique(&mut result.writes);
        if !escaped.is_empty() {
            let live = live_escapes(local.iter().chain(&result.writes).cloned());
            result.receivers.extend(
                escaped
                    .iter()
                    .filter(|path| live(path))
                    .map(|(key, _)| key.clone()),
            );
        }
        unique(&mut result.receivers);
        result.watch |= result.history
            || local
                .iter()
                .chain(&result.writes)
                .any(Target::mutates_receiver);
        result.frozen &= !result.watch && result.writes.is_empty();
        if result.frozen && !result.host && result.transitions {
            result.root_return = proof::RootReturn::derive(&steps, body.result, known);
        }
        // Keep transitive alias analysis even across exclusive routes.
        // Only the publication of a common receiver is unnecessary when
        // every row has one reader and no mutation can cross the split.
        for step in &mut steps {
            if let Some(fork) = readers.remove(&step.action.dst) {
                let exclusive = fork.fanout == proof::Fanout::Exclusive;
                let records = fork.finish();
                if !(exclusive && result.frozen && !result.host && records.is_empty()) {
                    step.fork = Some(bindings::Fork::whole(records));
                }
            }
        }
        result.returned = slots.get(&body.result).copied().unwrap_or(input);
        (
            result,
            Body {
                steps,
                result: body.result,
            },
            escaped,
        )
    }

    // Resolve each acyclic function once. Unresolved recursive calls use a
    // whole receiver: no finite path suffix describes arbitrarily deep maps.
    pub fn link(mut bodies: Vec<Body>) -> (Vec<(Self, Body<LinkedStep>)>, Dependencies) {
        let dependencies = Dependencies::new(&bodies);
        let mut forks: Vec<_> = bodies.iter().map(Readers::forks).collect();
        // A patch or two competing branches can export an input and a
        // renamed return even when there are no receiver writes.
        let competing = forks.iter().any(|fork| !fork.is_empty());
        let aliases = bodies.iter().flat_map(|b| &b.steps).any(|logical| {
            let step = &logical.action;
            step.publish.mode == Write::Assign
                || matches!(step.op, Op::Call(_))
                    && (step.publish.mode == Write::Patch || competing)
                || matches!(step.op, Op::Host(_)) && !logical.by_value
                || matches!(&step.select, Some(Selector::Expr(p)) if p.shared())
                || step.op.shared()
        });
        let mut graph = Origins::default();
        let mut known: Vec<Option<Self>> = (0..bodies.len()).map(|_| None).collect();
        let mut linked: Vec<_> = (0..bodies.len()).map(|_| None).collect();
        let mut captures = Vec::new();
        for &id in &dependencies.order {
            let (mut effects, mut code, escaped) = Self::derive(
                std::mem::take(&mut bodies[id.0]),
                std::mem::take(&mut forks[id.0]),
                &known,
                aliases,
                &mut graph,
            );
            if (effects.calls || dependencies.called[id.0])
                && effects.frozen
                && !effects.host
                && !effects.history
            {
                effects.normalized_return = dates::link(&mut code.steps, code.result, &known);
            }
            if dependencies.demanded[id.0] && !escaped.is_empty() {
                captures.push((id, escaped));
            }
            known[id.0] = Some(effects);
            linked[id.0] = Some(code);
        }
        let mut pending = Vec::new();
        for (id, summary) in known.iter_mut().enumerate() {
            if summary.is_none() {
                pending.push(Id(id));
                *summary = Some(Self {
                    activation: Activation::Recursive,
                    barrier: true,
                    host: true,
                    history: true,
                    watch: true,
                    transitions: true,
                    operands: true,
                    writes: vec![Target::tree("")],
                    returned: {
                        let input = graph.input();
                        graph.append(None, [Link::new(Alias::opaque(""), input)])
                    },
                    ..Self::default()
                });
            }
        }
        // Never substitute one recursive expansion for another. A selector
        // might narrow that expansion and make the next proof depend on ID
        // order. Every unresolved edge sees the same opaque summary.
        let mut unresolved = Vec::with_capacity(pending.len());
        for id in pending {
            let (effects, code, escaped) = Self::derive(
                std::mem::take(&mut bodies[id.0]),
                std::mem::take(&mut forks[id.0]),
                &known,
                true,
                &mut graph,
            );
            if dependencies.demanded[id.0] && !escaped.is_empty() {
                captures.push((id, escaped));
            }
            unresolved.push((id, effects));
            linked[id.0] = Some(code);
        }
        for (id, effects) in unresolved {
            known[id.0] = Some(effects);
        }
        // All policy writers use the same coordinates, including siblings
        // reached through different chains of demands. A writer that captures
        // a reference can execute before the writer that changes it. Establish
        // that reference when the capturing writer runs, never at root entry.
        if !captures.is_empty() {
            {
                let live = live_escapes(
                    known
                        .iter()
                        .flatten()
                        .flat_map(|e| e.writes.iter().cloned()),
                );
                for (_, escaped) in &mut captures {
                    escaped.retain(&live);
                }
            }
            for (id, escaped) in captures {
                let receivers = &mut known[id.0].as_mut().unwrap().receivers;
                receivers.extend(escaped.into_iter().map(|(key, _)| key));
                unique(receivers);
            }
        }
        let functions = known
            .into_iter()
            .zip(linked)
            .map(|(effects, body)| (effects.unwrap(), body.unwrap()))
            .collect();
        (functions, dependencies)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn member_owner_paths_follow_component_boundaries() {
        let map = Map {
            name: Some("item".into()),
            path: "order.customer.items".into(),
            owner: Some(("customer".into(), "order.customer".into())),
            singleton: true,
        };
        assert_eq!(
            map.owner_path("item.customer").as_deref(),
            Some("order.customer")
        );
        assert_eq!(
            map.owner_path("item.customer.fav.id").as_deref(),
            Some("order.customer.fav.id")
        );
        for key in ["item", "item.customers", "items.customer", "customer.fav"] {
            assert_eq!(map.owner_path(key), None);
        }
    }

    fn assign(output: &str, expr: &str) -> Step {
        let mut step = Step::compute(
            Slot(0),
            Slot(0),
            LaneProgram::standard(expr).unwrap(),
            vec![output.into()],
        );
        step.action.publish.mode = Write::Assign;
        step
    }

    #[test]
    fn indexed_field_escapes_protect_only_writes_that_can_reach_the_capture() {
        for (read, write, protect) in [
            ("players[0].box", "players.rank", false),
            ("players[0].box", "players.box", false),
            ("players[0].box", "players.box.n", true),
            ("players[0].box", "saved.n", true),
            ("players[0]", "players.rank", true),
        ] {
            let (effects, _) = Effects::link(vec![Body {
                steps: vec![assign("saved", read), assign(write, "1")],
                result: Slot(0),
            }]);
            assert_eq!(
                effects[0]
                    .0
                    .receivers
                    .iter()
                    .any(|k| k.as_ref() == "players"),
                protect,
                "{read} then {write}"
            );
        }
    }

    #[test]
    fn sibling_stores_do_not_expand_or_search_their_predecessors() {
        const WIDTH: usize = 1500;
        for suffix in [" + 1", ""] {
            let steps = (0..WIDTH)
                .map(|i| {
                    assign(
                        &format!("customer.c{}", i + 1),
                        &format!("customer.c{i}{suffix}"),
                    )
                })
                .collect();
            let mut graph = Origins::default();
            let body = Body {
                steps,
                result: Slot(0),
            };
            let (effects, _, _) = Effects::derive(body, Default::default(), &[], true, &mut graph);

            assert_eq!(effects.writes.len(), WIDTH);
            assert!(effects.receivers.is_empty());
            assert_eq!(graph.scopes.len(), 1);
            assert!(graph.scopes[0].links.len() <= WIDTH);
            assert_eq!(graph.examined.get(), 0);

            if suffix.is_empty() {
                // Only a later write below the forwarded value needs the
                // chain. It must still find the first input, at any depth.
                let store = Target::store(&format!("customer.c{WIDTH}.n"));
                let mut reached = Vec::new();
                graph.trace(effects.returned, &store, None, |w, _| reached.push(w));
                assert_eq!(graph.examined.get(), WIDTH);
                assert_eq!(reached.len(), WIDTH + 1);
                assert_eq!(reached.last(), Some(&Target::store("customer.c0.n")));
            }
        }
    }

    #[test]
    fn an_escaped_alias_uses_the_bindings_at_its_store() {
        let body = Body {
            steps: vec![
                assign("current", "original"),
                assign("saved", "current"),
                assign("current", "later"),
                assign("saved.n", "1"),
            ],
            result: Slot(0),
        };
        let (effects, _) = Effects::link(vec![body]);
        let writes = &effects[0].0.writes;
        assert!(writes.contains(&Target::store("original.n")));
        assert!(!writes.contains(&Target::store("later.n")));
    }

    #[test]
    fn a_nested_return_resolves_demanded_aliases_in_the_selected_coordinates() {
        for mapped in [false, true] {
            let mut call = Step::new(Slot(0), Slot(0), Op::Call(Id(1)));
            call.action.publish.path = Some("out".into());
            if mapped {
                call.action.map = Some(Map {
                    path: "items".into(),
                    ..Map::default()
                });
            } else {
                call.action.select = Some(Selector::Path(
                    LaneProgram::standard("items").unwrap().into(),
                ));
            }
            let bodies = vec![
                Body {
                    steps: vec![call, assign("out.copy.n", "7")],
                    result: Slot(0),
                },
                Body {
                    steps: vec![Step::new(Slot(0), Slot(0), Op::Call(Id(2)))],
                    result: Slot(0),
                },
                Body {
                    steps: vec![
                        Step::new(Slot(0), Slot(0), Op::Demand(vec![Id(3)])),
                        assign("copy", "selected"),
                    ],
                    result: Slot(0),
                },
                Body {
                    steps: vec![assign("selected", "raw"), assign("unused", "cold")],
                    result: Slot(0),
                },
            ];
            let (effects, _) = Effects::link(bodies);
            let writes = &effects[0].0.writes;
            assert!(writes.contains(&Target::store("items.raw.n")), "{writes:?}");
            assert!(!writes.contains(&Target::store("items.cold.n")));
            assert!(!writes.contains(&Target::tree("items")));
        }
    }

    #[test]
    fn mapped_returns_keep_the_list_boundary_across_calls_selectors_and_renames() {
        // One arm invokes a child on env. Inside it, one call renames
        // items and the next maps another child over that returned list.
        // The other arm reads an item in the original input coordinates.
        for (selector, value, escapes) in [
            (None, "box", true),
            (None, "$root", true),
            (None, "box ?? {}", true),
            (Some("filter(renamed, true)"), "box", true),
            (Some("$root[key]"), "box", true),
            (Some("map(renamed ?? [], #.box)"), "$root", true),
            (None, "1", false),
            (None, "len(keys(box))", false),
            (Some("filter(renamed, true)"), "1", false),
        ] {
            for disjoint in [false, true] {
                let edge = |arm| {
                    Source::Join(vec![Edge {
                        slot: Slot(1),
                        arm: Some(arm),
                        rank: 0,
                    }])
                };
                let choose = Step::new(
                    Slot(0),
                    Slot(1),
                    Op::Choose(Choice {
                        first: true,
                        tests: vec![
                            Test::Expr(LaneProgram::standard("flag").unwrap().into()),
                            Test::Always,
                        ],
                        suppress: false,
                        values: Vec::new(),
                        invalid_values: Vec::new(),
                        output: None,
                    }),
                );
                let mut call = Step::new(Slot(1), Slot(2), Op::Call(Id(1)));
                call.action.src = edge(0);
                call.action.select =
                    Some(Selector::Path(LaneProgram::standard("env").unwrap().into()));
                let mut side = Step::compute(
                    Slot(1),
                    Slot(3),
                    LaneProgram::standard("env.items[0]").unwrap(),
                    vec!["alias".into()],
                );
                side.action.src = edge(usize::from(disjoint));
                let mut join = Step::new(Slot(2), Slot(4), Op::Copy);
                join.action.src = Source::Join(vec![Slot(2).into(), Slot(3).into()]);
                let mut map = Step::new(Slot(1), Slot(2), Op::Call(Id(3)));
                map.action.map = Some(Map {
                    path: if selector.is_some() { "" } else { "renamed" }.into(),
                    ..Map::default()
                });
                map.action.select = selector
                    .map(|source| Selector::Expr(LaneProgram::standard(source).unwrap().into()));
                let leaf = |name: &str, expression: &str| Body {
                    steps: vec![Step::compute(
                        Slot(0),
                        Slot(1),
                        LaneProgram::standard(expression).unwrap(),
                        vec![name.into()],
                    )],
                    result: Slot(1),
                };
                let (linked, _) = Effects::link(vec![
                    Body {
                        steps: vec![choose, call, side, join],
                        result: Slot(4),
                    },
                    Body {
                        steps: vec![Step::new(Slot(0), Slot(1), Op::Call(Id(2))), map],
                        result: Slot(2),
                    },
                    leaf("renamed", "items"),
                    leaf("left", value),
                ]);
                let records = linked[0].1.steps[0].fork_records();
                if escapes && !disjoint {
                    assert_eq!(
                        records,
                        &[Retention("env.items".into(), Storage::Items)],
                        "{selector:?} {value}"
                    );
                } else {
                    assert!(records.is_empty(), "{selector:?} {value}: {records:?}");
                }
            }
        }
    }

    #[test]
    fn opaque_readers_share_only_the_smallest_proven_boundary() {
        let child = |expr: &str, mapped: bool| {
            let mut op = Step::compute(
                Slot(0),
                Slot(1),
                LaneProgram::standard(expr).unwrap(),
                vec!["alias".into()],
            );
            if mapped {
                op.action.map = Some(Map::default());
                op.action.select = Some(Selector::Expr(
                    LaneProgram::standard("$root[which]").unwrap().into(),
                ));
            }
            Body {
                steps: vec![op],
                result: Slot(1),
            }
        };
        let call = |id| {
            let mut step = Step::new(Slot(1), Slot(id + 1), Op::Call(Id(id)));
            step.action.src = Source::Join(vec![Slot(1).into()]);
            step
        };
        for (mapped, side, path, kind) in [
            (true, "$root[which][0]", "", Storage::Items),
            (true, "items[0]", "items", Storage::Items),
            (false, "$root[which]", "", Storage::Shared),
            (false, "items[0]", "items", Storage::Items),
        ] {
            let (linked, _) = Effects::link(vec![
                Body {
                    steps: vec![Step::new(Slot(0), Slot(1), Op::Copy), call(1), call(2)],
                    result: Slot(3),
                },
                child(if mapped { "box" } else { "$root[which]" }, mapped),
                child(side, false),
            ]);
            assert_eq!(
                linked[0].1.steps[0].fork_records(),
                &[Retention(path.into(), kind)]
            );
        }

        let mut relay = Step::new(Slot(1), Slot(3), Op::Copy);
        relay.action.src = Source::Join(vec![Slot(1).into()]);
        let mut end = Step::new(Slot(2), Slot(4), Op::Copy);
        end.action.src = Source::Ending(vec![Slot(2).into(), Slot(3).into()]);
        let (linked, _) = Effects::link(vec![
            Body {
                steps: vec![Step::new(Slot(0), Slot(1), Op::Copy), call(1), relay, end],
                result: Slot(4),
            },
            child("$root[which]", false),
        ]);
        assert_eq!(
            linked[0].1.steps[0].fork_records(),
            &[Retention("".into(), Storage::Shared)]
        );

        let mut readers = Readers {
            fanout: proof::Fanout::PerArm,
            ..Readers::default()
        };
        let mut edge = Edge::from(Slot(1));
        edge.arm = Some(0);
        readers.include(&edge, 1, &"".into(), Storage::Items);
        readers.include(&edge, 1, &"".into(), Storage::Projected);
        readers.include(&edge, 2, &"".into(), Storage::Shared);
        edge.arm = Some(1);
        readers.include(&edge, 3, &"".into(), Storage::Projected);
        assert!(readers.finish().is_empty());
    }

    #[test]
    fn a_diamond_resolves_each_return_once_per_receiver() {
        const DEPTH: usize = 16;
        let mut graph = Origins::default();
        let mut known = Vec::new();
        let leaf = Body {
            steps: vec![assign("picked", "raw")],
            result: Slot(0),
        };
        let (result, _, _) = Effects::derive(leaf, Default::default(), &known, true, &mut graph);
        known.push(Some(result));
        for id in 0..DEPTH {
            let mut join = Step::new(Slot(1), Slot(3), Op::Copy);
            join.action.src = Source::Join(vec![Slot(1).into(), Slot(2).into()]);
            let body = Body {
                steps: vec![
                    Step::new(Slot(0), Slot(1), Op::Call(Id(id))),
                    Step::new(Slot(0), Slot(2), Op::Call(Id(id))),
                    join,
                ],
                result: Slot(3),
            };
            let (result, _, _) =
                Effects::derive(body, Default::default(), &known, true, &mut graph);
            known.push(Some(result));
        }
        let last = known[DEPTH].as_ref().unwrap().returned;
        let writes = graph.resolve(last, Target::store("picked.n"), None);
        assert!(writes.iter().any(|(w, _)| *w == Target::store("raw.n")));
        // One escape query per callee plus one store query per level.
        assert_eq!(graph.results.borrow().len(), DEPTH + DEPTH + 1);
        let examined = graph.examined.get();
        graph.resolve(last, Target::store("picked.n"), None);
        assert_eq!(graph.examined.get(), examined);
    }

    #[test]
    fn a_later_demand_can_write_through_an_earlier_import() {
        let bodies = vec![
            Body {
                steps: vec![Step::new(Slot(0), Slot(0), Op::Demand(vec![Id(1), Id(2)]))],
                result: Slot(0),
            },
            Body {
                steps: vec![assign("alias", "original")],
                result: Slot(0),
            },
            Body {
                steps: vec![assign("alias.n", "1")],
                result: Slot(0),
            },
        ];
        let (effects, _) = Effects::link(bodies);
        assert!(effects[0].0.writes.contains(&Target::store("original.n")));
        assert!(effects[0].0.receivers.is_empty());
        assert!(effects[1]
            .0
            .receivers
            .iter()
            .any(|k| k.as_ref() == "original"));
    }

    #[test]
    fn unconditional_capture_before_a_demand_is_still_protected() {
        let (effects, _) = Effects::link(vec![
            Body {
                steps: vec![
                    assign("alias", "original"),
                    Step::new(Slot(0), Slot(0), Op::Demand(vec![Id(1)])),
                ],
                result: Slot(0),
            },
            Body {
                steps: vec![assign("alias.n", "1")],
                result: Slot(0),
            },
        ]);
        assert!(effects[0]
            .0
            .receivers
            .iter()
            .any(|k| k.as_ref() == "original"));
    }
}
