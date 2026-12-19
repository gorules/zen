//! Receiver paths use the same coordinates as the physical input fields.
//! A store replaces a member of its parent. A tree is an opaque reference:
//! any container reachable through it may be changed. Array elements inherit
//! the remaining path. No expression is evaluated to discover an effect.
use super::*;
use ahash::{HashMap, HashSet};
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

// A projected field has an exact suffix. A dynamically constructed object,
// filter or computed subscript may contain any part of the named operand.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Alias {
    output: Key,
    input: Key,
    exact: bool,
    // Only a field of an item, never the item or collection itself.
    projected: bool,
}

impl Alias {
    fn direct(output: &str, input: &str) -> Self {
        Self {
            output: output.into(),
            input: input.into(),
            exact: true,
            projected: false,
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

    fn through(&self, source: &Self) -> Option<Self> {
        let mut alias = Self::direct(&self.output, &source.input);
        alias.exact = self.exact && source.exact;
        alias.projected = self.projected && source.exact;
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

struct Link {
    alias: Alias,
    source: View,
    // A call returns in the callee's coordinates. Its entry is bound to
    // source, which already accounts for the caller's selector and map.
    callee: Option<View>,
}

impl Link {
    fn new(alias: Alias, source: View) -> Self {
        Self {
            alias,
            source,
            callee: None,
        }
    }
}

#[derive(Default)]
struct Scope {
    input: bool,
    links: Vec<Link>,
    fields: HashMap<Key, Vec<usize>>,
    nested: HashMap<Key, Vec<usize>>,
}

fn parents(key: &str) -> impl Iterator<Item = &str> {
    key.match_indices('.').map(|(at, _)| &key[..at])
}

impl Scope {
    fn add(&mut self, link: Link) {
        let i = self.links.len();
        let path = &link.alias.output;
        self.fields.entry(path.clone()).or_default().push(i);
        for parent in parents(path) {
            self.nested.entry(Key::from(parent)).or_default().push(i);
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
            include(self.nested.get(&target.path));
        }
        found.sort_unstable();
    }
}

// The graph lives only during linking. A function returns a view, never
// the transitive closure of all possible output/input pairs.
#[derive(Default)]
struct Origins {
    scopes: Vec<Scope>,
    results: std::cell::RefCell<HashMap<(View, Target), Rc<[(Target, bool)]>>>,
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

    // Cache in the callee's coordinates, before applying the caller's
    // selector. A shared child in a diamond is resolved once per target,
    // including the whole-return escape query.
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn resolve(&self, view: View, target: Target) -> Rc<[(Target, bool)]> {
        let key = (view, target);
        if let Some(results) = self.results.borrow().get(&key) {
            return results.clone();
        }
        let mut results = Vec::new();
        self.trace(view, &key.1, |path, moved| results.push((path, moved)));
        unique(&mut results);
        let results: Rc<[_]> = results.into();
        self.results.borrow_mut().insert(key, results.clone());
        results
    }

    // Follow only paths reaching this receiver. An explicit work list
    // handles arbitrarily deep assignment chains within a function.
    fn trace(&self, start: View, target: &Target, mut emit: impl FnMut(Target, bool)) {
        let mut pending = vec![(start, target.clone(), false)];
        let mut seen = HashSet::default();
        let mut found = Vec::new();
        while let Some((view, write, changed)) = pending.pop() {
            let scope = &self.scopes[view.scope];
            if !seen.insert((view, write.clone(), changed)) {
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
                let moved = changed || link.alias.output != link.alias.input;
                if let Some(callee) = link.callee {
                    for (path, inner) in self.resolve(callee, next).iter().rev() {
                        pending.push((link.source, path.clone(), moved || *inner));
                    }
                } else {
                    pending.push((link.source, next, moved));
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
fn retain_escapes(
    escaped: Vec<(Key, bool)>,
    writes: impl Iterator<Item = Target>,
    out: &mut Vec<Key>,
) {
    if escaped.is_empty() {
        return;
    }
    let mut affected = HashSet::default();
    let mut descendants = HashSet::default();
    let mut trees = HashSet::default();
    let mut any = false;
    for write in writes {
        any = true;
        affected.extend(parents(&write.path).map(Key::from));
        // Replacing a field cannot mutate its old value. A store below
        // that field, or an opaque tree effect, can.
        descendants.extend(parents(write.receiver()).map(Key::from));
        if write.tree || write.path.is_empty() {
            trees.insert(write.path);
        }
    }
    for (path, projected) in escaped {
        let live = if projected { &descendants } else { &affected };
        if any
            && (path.is_empty()
                || trees.contains("")
                || live.contains(&path)
                || trees.contains(&path)
                || parents(&path).any(|p| trees.contains(p)))
        {
            out.push(path);
        }
    }
}

fn operands(p: &LaneProgram) -> Vec<Key> {
    if (0..).map_while(|i| p.effects(i)).any(|e| e.reads_root())
        || p.program().read_sites().any(|s| s.is_none())
    {
        return vec!["".into()];
    }
    p.program().reads().map(Key::from).collect()
}

// A Fetch followed by a field load can return the nested value, but
// cannot export the selected item itself. Account for every read site:
// the unnamed one belongs to Field, never to an opaque row load.
pub(crate) fn indexed_field(program: &LaneProgram) -> Option<&str> {
    use zen_expression::functions::{FunctionKind, InternalFunction};
    let p = program.program();
    if p.needs_scope() || p.shared_writes || program.effects(0)?.reads_root() {
        return None;
    }
    let mut source = None;
    let mut reads = 0;
    for (i, step) in p.steps.iter().enumerate() {
        match &step.op {
            Lane::Fetch {
                dst,
                source: Some(site),
                ..
            } => {
                let Lane::Field { src, .. } = &p.steps.get(i + 1)?.op else {
                    return None;
                };
                if src != dst || source.is_some() {
                    return None;
                }
                source = p.site_keys.get(*site as usize)?.as_deref();
                reads += 2;
            }
            Lane::LoadCall(call)
                if matches!(call.kind, FunctionKind::Internal(InternalFunction::Len)) =>
            {
                reads += 1;
            }
            _ => {}
        }
    }
    let key = source?;
    (reads == p.site_keys.len() && p.reads().all(|input| input == key)).then_some(key)
}

fn returns(p: &LaneProgram, output: &str, index: usize, aliases: &mut Vec<Alias>) {
    if let Some(path) = p.path() {
        aliases.push(Alias::direct(output, path));
    } else if let Some((path, _)) = p.output_read(index) {
        aliases.push(Alias::direct(output, &path));
    } else if !p.program().scalar_outputs() {
        // Preserve the full collection as a possible origin of the
        // projected child. A later descendant store can mutate that child.
        let code = p.program();
        let projected = indexed_field(p).is_some()
            || (!code.needs_scope()
                && !code.shared_writes
                && !(0..).map_while(|i| p.effects(i)).any(|e| e.reads_root())
                && code.reads().next().is_some()
                && code.reads().all(|key| code.itemized(key)));
        let inputs = if projected {
            code.reads().map(Key::from).collect()
        } else {
            operands(p)
        };
        for input in inputs {
            if projected || !code.itemized(&input) {
                aliases.push(Alias {
                    output: output.into(),
                    input,
                    exact: false,
                    projected,
                });
            }
        }
    }
}

// Lane constructs a fresh local object. A later dotted insert can reach
// an input only through a value inserted earlier. Resolve direct loads
// from the emitted operands. A more complex producer (including a closure)
// keeps its possible source paths, never a guessed single receiver.
fn lane_writes(p: &LaneProgram, writes: &mut Vec<Target>) {
    let code = p.program();
    if !code.shared_writes {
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

#[derive(Clone, Default)]
pub(super) struct Access {
    // Parent coordinates, then coordinates inside a mapped invocation.
    pub writes: Vec<Target>,
    // A direct call executes only its selector in the caller.
    pub selector: usize,
    pub items: Vec<Target>,
    pub barrier: bool,
    pub history: bool,
}

#[derive(Default)]
pub(super) struct Effects {
    pub writes: Vec<Target>,
    pub receivers: Vec<Key>,
    pub barrier: bool,
    pub host: bool,
    pub watch: bool,
    pub history: bool,
    returned: View,
}

impl Effects {
    // Conditional writers inherit the caller's environment. Index their
    // explicit destinations only. The unchanged input already survives in
    // the caller, so it must not introduce a wildcard on every demand.
    fn demand(&mut self, writer: &Self, graph: &mut Origins, source: View) -> View {
        self.barrier |= writer.barrier;
        self.host |= writer.host;
        self.watch |= writer.watch;
        self.history |= writer.history;
        self.receivers.extend_from_slice(&writer.receivers);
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
                    callee: Some(view),
                });
            }
        }
        graph.append(Some(source), output)
    }

    fn follow(&mut self, target: &Target, graph: &Origins, source: View, stabilize: bool) {
        let mut require = |t: &Target| {
            if t.tree || !t.receiver().is_empty() {
                self.receivers.push(Key::from(t.receiver()));
            }
        };
        if stabilize {
            require(target);
        }
        graph.trace(source, target, |write, changed| {
            if stabilize || changed {
                require(&write);
            }
            self.writes.push(write);
        });
    }

    fn select(step: &Step) -> Vec<Alias> {
        let mut inputs = Vec::new();
        match &step.select {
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
            } else if !map.path.is_empty() {
                inputs = inputs
                    .iter()
                    .filter_map(|a| Alias::direct("", &map.path).through(a))
                    .collect();
            }
        }
        inputs
    }

    fn derive(body: &mut Body, known: &[Option<Self>], aliases: bool, graph: &mut Origins) -> Self {
        let mut result = Self::default();
        let mut slots = HashMap::default();
        let input = graph.input();
        slots.insert(0, input);
        let mut escaped = Vec::new();
        let mut local = Vec::new();
        for step in &mut body.steps {
            let mut source = if aliases {
                graph.sources(&slots, &step.src)
            } else {
                input
            };
            // A later conditional writer can read an earlier writer's
            // publication. Keep both the pre- and post-demand alternatives.
            for &id in step.needs.iter().flat_map(|n| &n.targets) {
                source = result.demand(known[id].as_ref().unwrap(), graph, source);
            }
            let mut access = Access::default();
            let mut outputs = Vec::new();
            let mut stores = Vec::new();
            for (program, _) in step.op.programs() {
                access.barrier |= program.program().draws;
                lane_writes(program, &mut access.items);
            }
            let mut inherited = step.publish.mode != Write::Replace;
            match &step.op {
                Op::Host(_) => {
                    result.host = true;
                    access.barrier = true;
                    if !step.by_value {
                        access.items.push(Target::tree(""));
                        access.history = step.history;
                        outputs.push(Alias {
                            output: "".into(),
                            input: "".into(),
                            exact: false,
                            projected: false,
                        });
                    }
                }
                Op::Validate(_) | Op::Copy => {
                    access.barrier |= matches!(step.op, Op::Validate(_));
                    outputs.push(Alias::direct("", ""));
                }
                Op::Demand(ids) => {
                    inherited = true;
                    for &id in ids {
                        source = result.demand(known[id].as_ref().unwrap(), graph, source);
                    }
                }
                Op::Call(id) => {
                    let child = known[*id].as_ref().unwrap();
                    access.barrier |= child.barrier;
                    access.history |= child.history && step.history;
                    result.host |= child.host;
                    result.watch |= child.watch;
                    access.items.extend_from_slice(&child.writes);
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
                        for header in table.inputs.iter().flatten() {
                            if let Some(p) = &header.program {
                                for key in operands(p) {
                                    access.items.push(Target::tree(&key));
                                }
                            }
                        }
                    }
                    if table.mode == lookup::Mode::Ordered {
                        for (i, (key, _)) in table.outputs.iter().enumerate() {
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
                result.barrier |= p.program().draws;
                lane_writes(p, &mut access.writes);
            }
            unique(&mut access.items);
            unique(&mut access.writes);
            access.selector = access.writes.len();
            let selected = if aliases {
                Self::select(step)
            } else {
                Vec::new()
            };
            let named = step.map.as_ref().filter(|m| m.name.is_some());
            for write in &access.items {
                for input in &selected {
                    if let Some(w) = input.translate(write) {
                        access.writes.push(w);
                    }
                }
            }
            for write in &access.writes {
                if step.history && (write.path.is_empty() || DotPath::within(&write.path, "$nodes"))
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
                        if let Some((owner, parent)) = &map.owner {
                            if let Some(field) = tail(key, &prefix(name, owner)) {
                                let write = Target::store(&prefix(parent, field));
                                result.follow(&write, graph, source, true);
                                access.writes.push(write);
                            }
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
                // An anonymous loop patches each selected item before
                // patching the resulting list into the caller. The merge
                // can keep either list, independently on each row. The
                // inherited view covers the old list. Also follow fields
                // retained from the selector, even for value-only tables.
                if step.publish.mode == Write::Patch && step.map.is_some() && named.is_none() {
                    for item in &selected {
                        let mut link = item.clone();
                        link.output = prefix(output, &item.output);
                        if link.input != link.output {
                            escaped.push((link.input.clone(), false));
                        }
                        links.push(Link::new(link, source));
                    }
                }
                if let Op::Call(id) = &step.op {
                    let child = known[*id].as_ref().unwrap().returned;
                    // Resolve only the set of escaping inputs. Keep the
                    // precise output path relation in the callee graph.
                    for (origin, moved) in graph.resolve(child, Target::tree("")).iter() {
                        for select in &selected {
                            if let Some(input) = select.translate(origin) {
                                if *moved || input.path.as_ref() != output {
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
                            callee: Some(child),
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
                            if link.input != link.output {
                                escaped.push((link.input.clone(), link.projected));
                            }
                            links.push(Link::new(link, source));
                        }
                    }
                }
                let next = graph.append(inherited.then_some(source), links);
                slots.insert(step.dst, next);
            }
            unique(&mut access.writes);
            unique(&mut access.items);
            local.extend(access.writes.iter().cloned());
            result.history |= access.history;
            result.barrier |= access.barrier;
            if let Some(map) = &mut step.map {
                map.barrier = access.barrier;
                map.ordered |= shared_parent;
            }
            if step.map.is_none() {
                access.items.clear();
            }
            step.access = Arc::new(access);
        }
        unique(&mut escaped);
        unique(&mut result.writes);
        retain_escapes(
            escaped,
            local.iter().chain(&result.writes).cloned(),
            &mut result.receivers,
        );
        unique(&mut result.receivers);
        result.watch |= result.history
            || local
                .iter()
                .chain(&result.writes)
                .any(|w| w.tree || !w.receiver().is_empty());
        result.returned = slots.get(&body.result).copied().unwrap_or(input);
        result
    }

    // Resolve each acyclic function once. Unresolved recursive calls use a
    // whole receiver: no finite path suffix describes arbitrarily deep maps.
    pub fn link(bodies: &mut [Body]) -> Vec<Self> {
        // Most graphs only replace values. Avoid constructing return
        // provenance at all when nothing can write through an alias.
        let aliases = bodies.iter().flat_map(|b| &b.steps).any(|step| {
            step.publish.mode == Write::Assign
                || matches!(step.op, Op::Host(_)) && !step.by_value
                || matches!(&step.select, Some(Selector::Expr(p)) if p.program().shared_writes)
                || step
                    .op
                    .programs()
                    .iter()
                    .any(|(p, _)| p.program().shared_writes)
        });
        let mut graph = Origins::default();
        let mut known: Vec<Option<Self>> = (0..bodies.len()).map(|_| None).collect();
        loop {
            let mut changed = false;
            for (id, body) in bodies.iter_mut().enumerate().rev() {
                if known[id].is_some() {
                    continue;
                }
                let ready = body.steps.iter().all(|s| {
                    s.needs
                        .iter()
                        .flat_map(|n| &n.targets)
                        .all(|&t| known[t].is_some())
                        && match &s.op {
                            Op::Call(t) => known[*t].is_some(),
                            Op::Demand(ids) => ids.iter().all(|&t| known[t].is_some()),
                            _ => true,
                        }
                });
                if ready {
                    known[id] = Some(Self::derive(body, &known, aliases, &mut graph));
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let mut pending = Vec::new();
        for (id, summary) in known.iter_mut().enumerate() {
            if summary.is_none() {
                pending.push(id);
                *summary = Some(Self {
                    barrier: true,
                    host: true,
                    history: true,
                    writes: vec![Target::tree("")],
                    returned: {
                        let input = graph.input();
                        graph.append(
                            None,
                            [Link::new(
                                Alias {
                                    output: "".into(),
                                    input: "".into(),
                                    exact: false,
                                    projected: false,
                                },
                                input,
                            )],
                        )
                    },
                    ..Self::default()
                });
            }
        }
        for id in pending {
            known[id] = Some(Self::derive(&mut bodies[id], &known, true, &mut graph));
        }
        known.into_iter().map(Option::unwrap).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assign(output: &str, expr: &str) -> Step {
        let mut step = Step::compute(
            0,
            0,
            LaneProgram::standard(expr).unwrap(),
            vec![output.into()],
        );
        step.publish.mode = Write::Assign;
        step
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
            let mut body = Body { steps, result: 0 };
            let effects = Effects::derive(&mut body, &[], true, &mut graph);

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
                graph.trace(effects.returned, &store, |w, _| reached.push(w));
                assert_eq!(graph.examined.get(), WIDTH);
                assert_eq!(reached.len(), WIDTH + 1);
                assert_eq!(reached.last(), Some(&Target::store("customer.c0.n")));
            }
        }
    }

    #[test]
    fn an_escaped_alias_uses_the_bindings_at_its_store() {
        let mut body = Body {
            steps: vec![
                assign("current", "original"),
                assign("saved", "current"),
                assign("current", "later"),
                assign("saved.n", "1"),
            ],
            result: 0,
        };
        let effects = Effects::link(std::slice::from_mut(&mut body));
        let writes = &effects[0].writes;
        assert!(writes.contains(&Target::store("original.n")));
        assert!(!writes.contains(&Target::store("later.n")));
    }

    #[test]
    fn a_nested_return_resolves_demanded_aliases_in_the_selected_coordinates() {
        for mapped in [false, true] {
            let mut call = Step::new(0, 0, Op::Call(1));
            call.publish.path = Some("out".into());
            if mapped {
                call.map = Some(Map {
                    path: "items".into(),
                    ..Map::default()
                });
            } else {
                call.select = Some(Selector::Path(LaneProgram::standard("items").unwrap()));
            }
            let mut bodies = [
                Body {
                    steps: vec![call, assign("out.copy.n", "7")],
                    result: 0,
                },
                Body {
                    steps: vec![Step::new(0, 0, Op::Call(2))],
                    result: 0,
                },
                Body {
                    steps: vec![
                        Step::new(0, 0, Op::Demand(vec![3])),
                        assign("copy", "selected"),
                    ],
                    result: 0,
                },
                Body {
                    steps: vec![assign("selected", "raw"), assign("unused", "cold")],
                    result: 0,
                },
            ];
            let effects = Effects::link(&mut bodies);
            let writes = &effects[0].writes;
            assert!(writes.contains(&Target::store("items.raw.n")), "{writes:?}");
            assert!(!writes.contains(&Target::store("items.cold.n")));
            assert!(!writes.contains(&Target::tree("items")));
        }
    }

    #[test]
    fn a_diamond_resolves_each_return_once_per_receiver() {
        const DEPTH: usize = 16;
        let mut graph = Origins::default();
        let mut known = Vec::new();
        let mut leaf = Body {
            steps: vec![assign("picked", "raw")],
            result: 0,
        };
        let result = Effects::derive(&mut leaf, &known, true, &mut graph);
        known.push(Some(result));
        for id in 0..DEPTH {
            let mut join = Step::new(1, 3, Op::Copy);
            join.src = Source::Join(vec![1.into(), 2.into()]);
            let mut body = Body {
                steps: vec![
                    Step::new(0, 1, Op::Call(id)),
                    Step::new(0, 2, Op::Call(id)),
                    join,
                ],
                result: 3,
            };
            let result = Effects::derive(&mut body, &known, true, &mut graph);
            known.push(Some(result));
        }
        let last = known[DEPTH].as_ref().unwrap().returned;
        let writes = graph.resolve(last, Target::store("picked.n"));
        assert!(writes.iter().any(|(w, _)| *w == Target::store("raw.n")));
        // One escape query per callee plus one store query per level.
        assert_eq!(graph.results.borrow().len(), DEPTH + DEPTH + 1);
        let examined = graph.examined.get();
        graph.resolve(last, Target::store("picked.n"));
        assert_eq!(graph.examined.get(), examined);
    }

    #[test]
    fn a_later_demand_can_write_through_an_earlier_import() {
        let mut bodies = [
            Body {
                steps: vec![Step::new(0, 0, Op::Demand(vec![1, 2]))],
                result: 0,
            },
            Body {
                steps: vec![assign("alias", "original")],
                result: 0,
            },
            Body {
                steps: vec![assign("alias.n", "1")],
                result: 0,
            },
        ];
        let effects = Effects::link(&mut bodies);
        assert!(effects[0].writes.contains(&Target::store("original.n")));
    }
}
