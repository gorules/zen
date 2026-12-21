//! Resolve loader keys once per invocation. Only successful immutable code
//! is cached. A loader miss is an instruction at the originating call site,
//! so a skipped arm or empty list cannot fail another row.
use super::call::Call;
use super::{CompiledGraph, Content, Target};
use crate::compiled::census::Census;
use crate::compiled::host::NodeHandlerExtensions;
use crate::compiled::prepared::{Kept, Loader};
use crate::compiled::runtime::{
    add_member, Action, Body, Edge, HistoryRead, Id, Key, Observation, Op, Program, Site, Snapshot,
    Step,
};
use crate::compiled::switches::SWITCHES;
use crate::compiled::trace::{batch::Admission, collect::Template};
use crate::loader::LoaderResponse;
use crate::model::DecisionContent;
use ahash::HashMap;
use smallvec::{smallvec, SmallVec};
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock, Weak};
use zen_types::path::DotPath;

type Targets = HashMap<Key, Result<Id, Key>>;
type Contents = SmallVec<[Arc<Content>; 4]>;

#[derive(Clone)]
struct Dependency {
    key: Key,
    prepared: Weak<Kept>,
}

impl Dependency {
    fn check(&self, answer: &LoaderResponse) -> Option<Arc<Kept>> {
        let DecisionContent::Graph(graph) = answer.as_deref().ok()? else {
            return None;
        };
        let kept = self.prepared.upgrade()?;
        Arc::ptr_eq(&kept.source, graph).then_some(kept)
    }
}

pub(super) struct Linked {
    pub(super) enabled: bool,
    budget: u8,
    dependencies: Vec<Dependency>,
    starts: Vec<Site>,
    trace: OnceLock<Arc<[Sites]>>,
    pub(super) program: Program,
}

pub(in crate::compiled) struct Bundle<'g> {
    pub(super) linked: Arc<Linked>,
    pub(super) contents: Contents,
    root: &'g CompiledGraph,
}

// Frozen source metadata only. A trace can outlive the program, its
// prepared dependencies, and any later replacement of a loader key.
pub(in crate::compiled) struct Sites {
    pub start: Site,
    pub template: Arc<Template>,
    pub parents: Arc<[Vec<Edge>]>,
    pub linear: Option<Box<[Site]>>,
    pub children: Box<[Option<Id>]>,
    pub admission: Admission,
}

// Every recorded transition must follow the preceding site through
// exactly one unconditional edge. Compare against execution order, which
// need not be document order. The silent ending has no trace coordinate.
fn linear(graph: &CompiledGraph, start: Site) -> Option<Box<[Site]>> {
    let mut previous = None;
    let mut order = Vec::with_capacity(graph.parents.len());
    for site in graph.body.steps.iter().filter_map(|s| s.observation.site()) {
        match graph.parents[site.0].as_slice() {
            [] if previous.is_none() => {}
            [edge] if edge.arm.is_none() && previous == Some(edge.slot.0) => {}
            _ => return None,
        }
        previous = Some(site.0 + 1);
        order.push(Site(start.0 + site.0));
    }
    (order.len() == graph.parents.len()).then(|| order.into_boxed_slice())
}

impl Bundle<'_> {
    fn graph(&self, id: Id) -> &CompiledGraph {
        if id == Id::ROOT {
            self.root
        } else {
            Call::compiled(&self.contents[id.0]).expect("linked child")
        }
    }

    pub(in crate::compiled) fn trace_sites(&self) -> Arc<[Sites]> {
        self.linked
            .trace
            .get_or_init(|| {
                Census::domain("trace graph sites bound", self.linked.starts.len(), 0);
                // Successful dependencies and function starts share BFS
                // order. Resolve local sites once for this exact closure,
                // including recursive edges and replacement loader keys.
                let owners: HashMap<_, _> = self
                    .linked
                    .dependencies
                    .iter()
                    .enumerate()
                    .map(|(i, dep)| (dep.key.as_ref(), Id(i + 1)))
                    .collect();
                let mut sites: Vec<_> = self.linked
                    .starts
                    .iter()
                    .enumerate()
                    .map(|(index, &start)| {
                        let graph = self.graph(Id(index));
                        let mut children = Vec::new();
                        if !graph.targets.is_empty() {
                            children.resize(graph.nodes.len(), None);
                            for step in &graph.body.steps {
                                if let (Some(local), Op::Call(target)) =
                                    (step.observation.site(), &step.action.op)
                                {
                                    children[local.0] =
                                        owners.get(graph.targets[target.0].as_ref()).copied();
                                }
                            }
                        }
                        // Two unconditional successors of the input cannot share
                        // one linear trace. A table can still retain a useful
                        // prefix before the second branch needs its own input.
                        let entry = graph.body.steps.first().map(|s| s.action.dst);
                        let explicit_fork = graph.parents.iter().filter(|edges| {
                            matches!(edges.as_slice(), [e] if Some(e.slot) == entry && e.arm.is_none())
                        }).nth(1).is_some() && !graph.body.steps.iter().any(|s| matches!(s.action.op, Op::Lookup(_)));
                        Sites {
                            start,
                            admission: if explicit_fork { Admission::Explicit } else { Admission::Try },
                            linear: linear(graph, start),
                            children: children.into_boxed_slice(),
                            template: graph.template().clone(),
                            parents: graph.parents.clone(),
                        }
                    })
                    .collect();
                Admission::bind(&mut sites);
                sites.into()
            })
            .clone()
    }

    pub(super) fn coordinate(&self, site: Site) -> (Id, &CompiledGraph, Site) {
        let starts = &self.linked.starts;
        let id = Id(starts.partition_point(|&start| start <= site) - 1);
        (id, self.graph(id), Site(site.0 - starts[id.0].0))
    }
}

// Only the inherited entry receives the caller's namespace. A stored
// version of any other site is local, even when returned in its entirety.
pub(super) fn needs_parent(graph: &CompiledGraph) -> bool {
    let entry = graph
        .body
        .steps
        .iter()
        .find(|step| step.action.inherit)
        .and_then(|step| step.observation.site())
        .map(|site| DotPath::escape(&graph.nodes[site.0].name));
    graph.body.steps.iter().any(|step| {
        let history = &step.action.history;
        history.whole()
            || [&history.selector, &history.body].into_iter().any(|read| {
                matches!(read, HistoryRead::Sites(sites)
                if sites.versions.iter().any(|key| Some(key.as_ref()) == entry.as_deref()))
            })
    })
}

// The same name can be assigned on competing branches. Every definition
// installs the entire demanded version, including absent fields, so no row
// can see part of a shadowed definition.
#[derive(Default)]
struct Snapshots {
    // None denotes a complete version. An empty projection preserves
    // presence and nullability without requesting any fields.
    named: HashMap<Key, Option<Arc<[Key]>>>,
    all: bool,
    // None means names only. An empty slice still needs site nullability.
    any: Option<Arc<[Key]>>,
}

impl Snapshots {
    fn get(&self, name: &str) -> Option<Snapshot> {
        let escaped = DotPath::escape(name);
        if let Some((key, fields)) = self.named.get_key_value(escaped.as_ref()) {
            return Some(match fields {
                Some(fields) => Snapshot::Fields(key.clone(), fields.clone()),
                None => Snapshot::Whole(key.clone()),
            });
        }
        if !self.all {
            return None;
        }
        let key = Key::from(escaped.as_ref());
        Some(match &self.any {
            Some(members) => Snapshot::Fields(key, members.clone()),
            None => Snapshot::Name(key),
        })
    }
}

fn snapshots(graph: &CompiledGraph) -> Snapshots {
    let mut fields = HashMap::<&str, Option<Vec<Key>>>::default();
    let mut members = Vec::new();
    let mut all = false;
    let mut presence = false;
    for step in &graph.body.steps {
        let history = &step.action.history;
        for read in [&history.selector, &history.body] {
            let paths = match read {
                HistoryRead::Fields(paths) => paths,
                HistoryRead::Sites(sites) => {
                    for name in &sites.versions {
                        fields.insert(name.as_ref(), None);
                    }
                    all |= sites.all();
                    presence |= sites.presence;
                    for member in &sites.members {
                        add_member(&mut members, member.clone());
                    }
                    &sites.named
                }
                _ => continue,
            };
            for path in paths {
                let (site, field) = path.split_once('.').unwrap_or((path.as_ref(), ""));
                let entry = fields.entry(site).or_insert_with(|| Some(Vec::new()));
                if let Some(entry) = entry.as_mut().filter(|_| !field.is_empty()) {
                    add_member(entry, field.into());
                }
            }
        }
    }
    // Share one projection across sites with no extra named reads.
    let named = fields
        .into_iter()
        .map(|(name, paths)| {
            let projection = paths.map(|mut paths| {
                for member in &members {
                    add_member(&mut paths, member.clone());
                }
                Arc::from(paths)
            });
            (Key::from(name), projection)
        })
        .collect();
    Snapshots {
        named,
        all,
        any: (presence || !members.is_empty()).then(|| members.into()),
    }
}

impl CompiledGraph {
    pub(super) fn local(&self) -> Arc<Linked> {
        debug_assert!(self.targets.is_empty());
        let enabled = crate::ZEN_CONFIG.nodes_in_context.load(Ordering::Relaxed);
        let mut cache = self.cache.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(linked) = cache.as_ref().filter(|linked| linked.enabled == enabled) {
            return linked.clone();
        }
        let starts = vec![Site(0)];
        let linked = Arc::new(Linked {
            enabled,
            budget: 0,
            dependencies: Vec::new(),
            program: self.link(enabled, &[], &Targets::default(), &starts),
            starts,
            trace: OnceLock::new(),
        });
        *cache = Some(linked.clone());
        linked
    }

    pub(super) async fn resolve(
        &self,
        content: &Arc<Content>,
        ext: &NodeHandlerExtensions,
    ) -> Bundle<'_> {
        if self.targets.is_empty() {
            return Bundle {
                linked: self.local(),
                contents: smallvec![content.clone()],
                root: self,
            };
        }
        let enabled = crate::ZEN_CONFIG.nodes_in_context.load(Ordering::Relaxed);
        let budget = ext.settings.max_depth.saturating_sub(ext.depth);
        // Keep a snapshot, never a lock, across callbacks. A truncated closure
        // is valid at the same remaining budget, including recursive calls.
        let cached = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|c| c.enabled == enabled && c.budget == budget)
            .cloned();
        let loader = Loader::new(ext.loader());
        let mut contents = Contents::with_capacity(cached.as_ref().map_or(1, |c| c.starts.len()));
        contents.push(content.clone());
        let mut changed = None;
        let mut dependencies = Vec::new();
        if let Some(linked) = cached {
            for dependency in &linked.dependencies {
                let answer = loader.load(&dependency.key).await;
                let Some(kept) = dependency.check(&answer) else {
                    Census::domain("graph dependency invalidation", contents.len(), 0);
                    changed = Some(answer);
                    break;
                };
                contents.push(kept.ready.bind(loader).await);
            }
            if changed.is_none() {
                Census::domain("graph dependencies reused", linked.dependencies.len(), 0);
                return Bundle {
                    linked,
                    contents,
                    root: self,
                };
            }
            // The checked children (including their current schema bindings)
            // form the exact prefix of the new BFS. Never reload them or
            // visit an old successor after a replacement or miss.
            dependencies.extend_from_slice(&linked.dependencies[..contents.len() - 1]);
        }

        let mut starts = vec![Site(0)];
        let mut slots = self.nodes.len();
        let mut targets = Targets::default();
        let mut cacheable = true;
        let mut queue = VecDeque::new();
        self.enqueue(&mut queue, 1);
        while let Some((key, depth)) = queue.pop_front() {
            if targets.contains_key(&key) {
                continue;
            }
            let id = Id(starts.len());
            if id.0 == contents.len() {
                let answer = match changed.take() {
                    Some(answer) => answer,
                    None => loader.load(&key).await,
                };
                match Self::prepare(ext, loader, &key, answer).await {
                    Ok((child, prepared)) => {
                        contents.push(child);
                        dependencies.push(Dependency {
                            key: key.clone(),
                            prepared,
                        });
                    }
                    Err(reason) => {
                        cacheable = false;
                        targets.insert(key, Err(reason));
                        continue;
                    }
                }
            } else {
                debug_assert_eq!(dependencies[id.0 - 1].key, key);
            }
            let child = Call::compiled(&contents[id.0]).expect("validated target");
            if depth < budget {
                child.enqueue(&mut queue, depth + 1);
            }
            starts.push(Site(slots));
            slots += child.nodes.len();
            targets.insert(key, Ok(id));
        }
        let linked = Arc::new(Linked {
            enabled,
            budget,
            dependencies,
            program: self.link(enabled, &contents[1..], &targets, &starts),
            starts,
            trace: OnceLock::new(),
        });
        if cacheable {
            *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(linked.clone());
        }
        Bundle {
            linked,
            contents,
            root: self,
        }
    }

    // Breadth first gives each distinct key its largest remaining budget.
    fn enqueue(&self, queue: &mut VecDeque<(Key, u8)>, depth: u8) {
        Census::domain("graph dependency edges scanned", self.targets.len(), 0);
        queue.extend(self.targets.iter().cloned().map(|key| (key, depth)));
    }

    async fn prepare(
        ext: &NodeHandlerExtensions,
        loader: Loader<'_>,
        key: &str,
        answer: LoaderResponse,
    ) -> Result<(Arc<Content>, Weak<Kept>), Key> {
        let source = answer.map_err(|e| Key::from(e.to_string()))?;
        let DecisionContent::Graph(graph) = source.as_ref() else {
            return Err(Key::from(Call::kind(key, source.kind()).to_string()));
        };
        let kept = ext.prepared.graph(key, graph.clone());
        let content = kept.ready.bind(loader).await;
        Call::compiled(&content).map_err(|e| Key::from(e.to_string()))?;
        Ok((content, Arc::downgrade(&kept)))
    }

    fn link(
        &self,
        enabled: bool,
        children: &[Arc<Content>],
        targets: &Targets,
        starts: &[Site],
    ) -> Program {
        SWITCHES.planned_once();
        let graphs: Vec<_> = std::iter::once(self)
            .chain(
                children
                    .iter()
                    .map(|content| Call::compiled(content).expect("validated target")),
            )
            .collect();
        // Only calls whose reachable body can observe history require the
        // caller to retain named results. Recursive closures converge here.
        let mut inherits: Vec<_> = graphs
            .iter()
            .map(|graph| enabled && needs_parent(graph))
            .collect();
        loop {
            let mut changed = false;
            for (i, graph) in graphs.iter().enumerate() {
                if !inherits[i]
                    && graph
                        .targets
                        .iter()
                        .any(|key| matches!(targets.get(key), Some(Ok(id)) if inherits[id.0]))
                {
                    inherits[i] = true;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let bodies = graphs
            .iter()
            .enumerate()
            .map(|(i, graph)| {
                let mut steps: Vec<_> = graph
                    .body
                    .steps
                    .iter()
                    .cloned()
                    .map(|mut step| {
                        if let Some(local) = step.observation.site() {
                            let site = Site(starts[i].0 + local.0);
                            step.observation = Observation::Transition(site);
                            if !enabled {
                                step.action.history = Default::default();
                            }
                        }
                        resolve_step(step, &graph.targets, targets, &inherits)
                    })
                    .collect();
                if enabled {
                    let local = snapshots(graph);
                    // Callees with inherited reads and opaque consumers
                    // see all preceding definitions. Pruning a switch can
                    // reorder a join, so do not use a PC cutoff there.
                    let mut whole = steps
                        .iter()
                        .rposition(|s| s.action.history.whole())
                        .unwrap_or(0);
                    if whole != 0 && steps.iter().any(|s| matches!(s.action.op, Op::Choose(_))) {
                        whole = steps.len();
                    }
                    for (pc, step) in steps.iter_mut().enumerate() {
                        let Some(site) = step.observation.site() else {
                            continue;
                        };
                        let name = &graph.nodes[site.0 - starts[i].0].name;
                        step.action.remember = if pc < whole {
                            Some(Snapshot::Whole(DotPath::escape(name).as_ref().into()))
                        } else {
                            local.get(name)
                        };
                    }
                }
                Body {
                    steps,
                    result: graph.body.result,
                }
            })
            .collect();
        Program::link(bodies)
    }
}

// Resolve the import and rebase service coordinates in the same pass.
// Only Step<Id> reaches dependency analysis and physical linking.
fn resolve_step(step: Step<Target>, keys: &[Key], targets: &Targets, inherits: &[bool]) -> Step {
    let Step {
        action,
        observation,
        by_value,
        shared,
        ordered,
    } = step;
    let Action {
        src,
        dst,
        op,
        select,
        map,
        publish,
        needs,
        gate,
        context,
        remember,
        mut history,
        inherit,
        terminal,
    } = action;
    let op = match op {
        Op::Call(target) => match targets.get(&keys[target.0]) {
            Some(Ok(id)) => {
                if inherits[id.0] {
                    history.body = HistoryRead::Whole;
                }
                Op::Call(*id)
            }
            Some(Err(reason)) => Op::Fail(reason.clone()),
            None => Op::Fail(Key::from("Depth limit exceeded")),
        },
        Op::Host(_) => Op::Host(observation.site().expect("host site")),
        Op::Validate(_) => Op::Validate(observation.site().expect("validation site")),
        Op::Copy => Op::Copy,
        Op::Compute(c) => Op::Compute(c),
        Op::Lookup(table) => Op::Lookup(table),
        Op::Choose(c) => Op::Choose(c),
        Op::Assert(a) => Op::Assert(a),
        Op::Demand(ids) => Op::Demand(ids),
        Op::Fail(message) => Op::Fail(message),
    };
    Step {
        action: Action {
            src,
            dst,
            op,
            select,
            map,
            publish,
            needs,
            gate,
            context,
            remember,
            history,
            inherit,
            terminal,
        },
        observation,
        by_value,
        shared,
        ordered,
    }
}
