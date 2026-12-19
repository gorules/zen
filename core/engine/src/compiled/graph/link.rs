//! Resolve loader keys once per invocation. Only successful immutable code
//! is cached. A loader miss is an instruction at the originating call site,
//! so a skipped arm or empty list cannot fail another row.
use super::call::{Call, Load};
use super::{CompiledGraph, Content};
use crate::compiled::host::NodeHandlerExtensions;
use crate::compiled::runtime::{Body, Key, Op, Program, Step};
use crate::compiled::switches::SWITCHES;
use ahash::HashMap;
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use zen_types::path::DotPath;

type Targets = HashMap<Key, Result<usize, Key>>;

pub(super) struct Linked {
    enabled: bool,
    dependencies: Vec<Weak<Content>>,
    program: Arc<Program>,
}

pub(in crate::compiled) struct Bundle<'g> {
    pub(super) program: Arc<Program>,
    pub(super) enabled: bool,
    pub(super) contents: Vec<Arc<Content>>,
    pub(super) starts: Vec<usize>,
    root: &'g CompiledGraph,
}

impl Bundle<'_> {
    pub(in crate::compiled) fn graphs(&self) -> impl Iterator<Item = (usize, &CompiledGraph)> {
        self.starts
            .iter()
            .map(move |&start| (start, self.coordinate(start).0))
    }

    pub(super) fn owner(&self, site: usize) -> usize {
        self.starts.partition_point(|&start| start <= site) - 1
    }

    pub(in crate::compiled) fn coordinate(&self, site: usize) -> (&CompiledGraph, usize) {
        let id = self.owner(site);
        let graph = if id == 0 {
            self.root
        } else {
            Call::compiled(&self.contents[id]).expect("linked child")
        };
        (graph, site - self.starts[id])
    }
}

// A static descendant of a local snapshot cannot observe the inherited
// parent. An escaping snapshot, dynamic key or whole scope can.
pub(super) fn needs_parent(step: &Step) -> bool {
    if !step.history || step.history_fields.is_some() {
        return false;
    }
    let Op::Compute(op) = &step.op else {
        return true;
    };
    if step.select.is_some() {
        return true;
    }
    let mut local = false;
    for site in op.program.program().read_sites() {
        let Some(path) = site else { return true };
        if path == "$nodes" || path == "$" {
            return true;
        }
        if let Some(path) = path.strip_prefix("$nodes.") {
            let Some((name, field)) = path.split_once('.') else {
                return true;
            };
            if name.is_empty()
                || field
                    .split('.')
                    .any(|part| part.is_empty() || part == "$nodes")
            {
                return true;
            }
            local = true;
        }
    }
    !local
}

impl CompiledGraph {
    pub(super) fn local(&self) -> Arc<Program> {
        let enabled = crate::ZEN_CONFIG.nodes_in_context.load(Ordering::Relaxed);
        self.link(enabled, &[], &Targets::default(), &[0], true)
    }

    pub(super) async fn resolve(
        &self,
        content: &Arc<Content>,
        ext: &NodeHandlerExtensions,
    ) -> Bundle<'_> {
        let enabled = crate::ZEN_CONFIG.nodes_in_context.load(Ordering::Relaxed);
        let mut contents = vec![content.clone()];
        let mut starts = vec![0];
        let mut slots = self.nodes.len();
        let mut targets = Targets::default();
        let mut cacheable = true;
        // Breadth first gives each key the largest remaining depth budget.
        let mut queue: VecDeque<_> = self
            .targets
            .iter()
            .cloned()
            .map(|key| (key, ext.depth.saturating_add(1)))
            .collect();
        while let Some((key, depth)) = queue.pop_front() {
            if targets.contains_key(&key) {
                continue;
            }
            let call = Call {
                node: "",
                key: &key,
                extensions: ext,
            };
            let target = match call.load().await {
                Ok(Load::Graph(content)) => match Call::compiled(&content) {
                    Ok(child) => {
                        if depth < ext.settings.max_depth {
                            queue.extend(child.targets.iter().cloned().map(|k| (k, depth + 1)));
                        } else if !child.targets.is_empty() {
                            cacheable = false;
                        }
                        let id = contents.len();
                        starts.push(slots);
                        slots += child.nodes.len();
                        contents.push(child.schemas(&content, ext.loader()).await);
                        Ok(id)
                    }
                    Err(error) => Err(Key::from(error.to_string())),
                },
                Ok(Load::Kind(kind)) => Err(Key::from(Call::kind(&key, kind).to_string())),
                Err(error) => Err(Key::from(error.to_string())),
            };
            cacheable &= target.is_ok();
            targets.insert(key, target);
        }
        let program = self.link(enabled, &contents[1..], &targets, &starts, cacheable);
        Bundle {
            program,
            enabled,
            contents,
            starts,
            root: self,
        }
    }

    fn link(
        &self,
        enabled: bool,
        children: &[Arc<Content>],
        targets: &Targets,
        starts: &[usize],
        cacheable: bool,
    ) -> Arc<Program> {
        let mut cache = self.cache.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(entry) = cache.as_ref().filter(|entry| {
            cacheable
                && entry.enabled == enabled
                && entry.dependencies.len() == children.len()
                && entry
                    .dependencies
                    .iter()
                    .zip(children)
                    .all(|(a, b)| a.as_ptr() == Arc::as_ptr(b))
        }) {
            return entry.program.clone();
        }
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
            .map(|graph| enabled && graph.body.steps.iter().any(needs_parent))
            .collect();
        loop {
            let mut changed = false;
            for (i, graph) in graphs.iter().enumerate() {
                if !inherits[i]
                    && graph
                        .targets
                        .iter()
                        .any(|key| matches!(targets.get(key), Some(Ok(id)) if inherits[*id]))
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
                let mut remember = inherits[i];
                let mut snapshots = ahash::HashSet::<&str>::default();
                for step in &graph.body.steps {
                    if enabled && step.history {
                        let Some(keys) = step.history_fields.as_ref() else {
                            remember = true;
                            break;
                        };
                        snapshots
                            .extend(keys.iter().filter_map(|k| k.split_once('.').map(|p| p.0)));
                    }
                }
                let mut steps = graph.body.steps.clone();
                for step in &mut steps {
                    let Some(local) = step.site else { continue };
                    let site = starts[i] + local;
                    step.site = Some(site);
                    step.history &= enabled;
                    if remember || snapshots.contains(graph.nodes[local].name.as_ref()) {
                        let name = DotPath::escape(&graph.nodes[local].name);
                        step.remember = Some(Key::from(name.as_ref()));
                    }
                    match step.op {
                        Op::Call(index) => {
                            step.op = match targets.get(&graph.targets[index]) {
                                Some(Ok(target)) => {
                                    step.history |= inherits[*target];
                                    Op::Call(*target)
                                }
                                Some(Err(reason)) => Op::Fail(reason.clone()),
                                None => Op::Fail(Key::from("Depth limit exceeded")),
                            };
                        }
                        Op::Host(_) => step.op = Op::Host(site),
                        Op::Validate(_) => step.op = Op::Validate(site),
                        _ => {}
                    }
                }
                Body {
                    steps,
                    result: graph.body.result,
                }
            })
            .collect();
        let program = Arc::new(Program::link(bodies));
        if cacheable {
            *cache = Some(Linked {
                enabled,
                dependencies: children.iter().map(Arc::downgrade).collect(),
                program: program.clone(),
            });
        }
        program
    }
}
