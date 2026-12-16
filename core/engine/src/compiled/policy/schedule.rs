use crate::compiled::core::segments::{BranchBudget, Children};
use crate::compiled::policy::artifact::Artifact as EvalArtifact;
use crate::policy::blocks::{Block, BlockKind, BlockReadPlan, ConditionalReads};
use crate::workspace::types::BlockRef;
use ahash::{HashMap, HashSet};
use std::sync::Arc;
use zen_types::path::DotPath;

pub(crate) type Demand = Arc<[Arc<str>]>;

#[derive(Debug, Clone, Copy)]
pub(crate) enum Event {
    Select(usize),
    Commit(usize),
}

pub(crate) enum End {
    Finish,
    Branch {
        block: usize,
        children: Children<Demand, Arc<Segment>>,
    },
}

pub(crate) struct Segment {
    pub(crate) path: Arc<[Demand]>,
    pub(crate) start: usize,
    pub(crate) events: Vec<Event>,
    pub(crate) end: End,
}

impl Segment {
    pub(crate) fn finished() -> Self {
        Self {
            path: Arc::from([]),
            start: 0,
            events: Vec::new(),
            end: End::Finish,
        }
    }
}

pub(crate) struct Blocks {
    pub(crate) refs: Vec<BlockRef>,
    pub(crate) rules: Vec<Arc<Block>>,
    index: HashMap<BlockRef, usize>,
    pools: Vec<Pool>,
}

struct Pool {
    path: Arc<str>,
    target: Arc<str>,
    writers: Vec<(Arc<str>, BlockRef)>,
}

impl Blocks {
    pub(crate) fn new(artifact: &EvalArtifact, roots: &[Arc<str>]) -> Self {
        let mut entries: Vec<(&BlockRef, &Arc<Block>)> = artifact.rule_by_ref.iter().collect();
        entries.sort_by(|(a, _), (b, _)| {
            (a.policy_path.as_ref(), a.block_id.as_ref())
                .cmp(&(b.policy_path.as_ref(), b.block_id.as_ref()))
        });
        let refs: Vec<BlockRef> = entries.iter().map(|(r, _)| (*r).clone()).collect();
        let rules = entries.iter().map(|(_, b)| (*b).clone()).collect();
        let index = refs
            .iter()
            .enumerate()
            .map(|(i, r)| (r.clone(), i))
            .collect();
        let pools = Self::pools(artifact, roots);
        Self {
            refs,
            rules,
            index,
            pools,
        }
    }

    fn pools(artifact: &EvalArtifact, roots: &[Arc<str>]) -> Vec<Pool> {
        let mut settled: HashSet<&BlockRef> = HashSet::default();
        let mut paths: Vec<&Arc<str>> = roots.iter().collect();
        while let Some(path) = paths.pop() {
            for writer in artifact.writers_of_longest_prefix(path) {
                if settled.insert(writer) {
                    if let Some(plan) = artifact.read_plans.get(writer) {
                        paths.extend(plan.unconditional.iter());
                    }
                }
            }
        }
        artifact
            .reference_fields
            .iter()
            .map(|field| {
                let mut writers: Vec<(Arc<str>, BlockRef)> = artifact
                    .eval_graph
                    .writers()
                    .filter(|(path, writer)| {
                        DotPath::within(path, &field.target) && settled.contains(writer)
                    })
                    .map(|(path, writer)| (path.clone(), writer.clone()))
                    .collect();
                writers.sort_by(|a, b| a.0.cmp(&b.0));
                Pool {
                    path: field.path.clone(),
                    target: field.target.clone(),
                    writers,
                }
            })
            .collect()
    }

    fn writers<'a>(&'a self, artifact: &'a EvalArtifact, prop: &str) -> Vec<&'a BlockRef> {
        let mut writers: Vec<&BlockRef> = artifact.writers_of_longest_prefix(prop).iter().collect();
        for pool in &self.pools {
            let target: Arc<str> = match DotPath::tail(prop, &pool.path) {
                Some(rest) => Arc::from(format!("{}.{rest}", pool.target)),
                None if DotPath::within(&pool.path, prop) => pool.target.clone(),
                None => continue,
            };
            for (path, writer) in &pool.writers {
                if DotPath::overlaps(path, &target) && !writers.contains(&writer) {
                    writers.push(writer);
                }
            }
        }
        writers
    }

    pub(crate) fn idle(
        &self,
        artifact: &EvalArtifact,
        owner: &BlockRef,
        plan: &BlockReadPlan,
    ) -> bool {
        let mut demanded: Option<Vec<&BlockRef>> = None;
        let mut quiet = |paths: &[Arc<str>]| {
            paths.iter().all(|path| {
                let writers = self.writers(artifact, path);
                if writers.is_empty() {
                    return true;
                }
                let before = demanded.get_or_insert_with(|| self.demanded(artifact, plan));
                !before.contains(&owner) && writers.iter().all(|writer| before.contains(&writer))
            })
        };
        match &plan.conditional {
            ConditionalReads::None => true,
            ConditionalReads::Match(arms) => arms.iter().all(|arm| quiet(&arm.value_reads)),
            ConditionalReads::DecisionTable(cells) => {
                cells.iter().all(|cell| quiet(&cell.cell_reads))
            }
        }
    }

    fn demanded<'a>(
        &'a self,
        artifact: &'a EvalArtifact,
        plan: &'a BlockReadPlan,
    ) -> Vec<&'a BlockRef> {
        let mut seen: Vec<&BlockRef> = Vec::new();
        let mut paths: Vec<&Arc<str>> = plan.unconditional.iter().collect();
        while let Some(path) = paths.pop() {
            for writer in self.writers(artifact, path) {
                if seen.contains(&writer) {
                    continue;
                }
                seen.push(writer);
                if let Some(next) = artifact.read_plans.get(writer) {
                    paths.extend(next.unconditional.iter());
                }
            }
        }
        seen
    }

    pub(crate) fn selects(rule: &Block) -> bool {
        matches!(rule.kind, BlockKind::Match(_) | BlockKind::DecisionTable(_))
    }
}

struct Stop;

struct Sim<'a> {
    artifact: &'a EvalArtifact,
    blocks: &'a Blocks,
    script: &'a [Demand],
    used: usize,
    start: usize,
    ran: HashSet<usize>,
    in_progress: HashSet<usize>,
    events: Vec<Event>,
    stopped: Option<usize>,
}

impl Sim<'_> {
    fn demand(&mut self, prop: &str) -> Result<(), Stop> {
        let (artifact, blocks) = (self.artifact, self.blocks);
        for owner in blocks.writers(artifact, prop) {
            self.run_block(owner)?;
        }
        Ok(())
    }

    fn run_block(&mut self, owner: &BlockRef) -> Result<(), Stop> {
        let Some(&block) = self.blocks.index.get(owner) else {
            return Ok(());
        };
        if self.ran.contains(&block) || !self.in_progress.insert(block) {
            return Ok(());
        }
        let result = self.inner(owner, block);
        self.in_progress.remove(&block);
        if result.is_ok() {
            self.ran.insert(block);
        }
        result
    }

    fn inner(&mut self, owner: &BlockRef, block: usize) -> Result<(), Stop> {
        let plan = self.artifact.read_plans.get(owner);
        if let Some(plan) = plan {
            for path in plan.unconditional.iter() {
                self.demand(path)?;
            }
        }
        let rule = &self.blocks.rules[block];
        if Blocks::selects(rule) {
            self.events.push(Event::Select(block));
            let conditional = plan.is_some_and(|p| !self.blocks.idle(self.artifact, owner, p));
            if conditional {
                let Some(demand) = self.script.get(self.used) else {
                    self.stopped = Some(block);
                    return Err(Stop);
                };
                self.used += 1;
                if self.used == self.script.len() {
                    self.start = self.events.len();
                }
                for path in demand.iter() {
                    self.demand(path)?;
                }
            }
        }
        self.events.push(Event::Commit(block));
        Ok(())
    }
}

pub(crate) struct Replay<'a> {
    pub(crate) artifact: &'a EvalArtifact,
    pub(crate) blocks: &'a Blocks,
    pub(crate) roots: &'a [Arc<str>],
}

impl Replay<'_> {
    pub(crate) fn segment(&self, script: &[Demand], budget: BranchBudget) -> Segment {
        let mut sim = Sim {
            artifact: self.artifact,
            blocks: self.blocks,
            script,
            used: 0,
            start: 0,
            ran: HashSet::default(),
            in_progress: HashSet::default(),
            events: Vec::new(),
            stopped: None,
        };
        let finished = self
            .roots
            .iter()
            .try_for_each(|root| sim.demand(root))
            .is_ok();
        let start = sim.start.min(sim.events.len());
        let events = sim.events.split_off(start);
        let end = match (finished, sim.stopped) {
            (false, Some(block)) => End::Branch {
                block,
                children: Children::new(budget),
            },
            _ => End::Finish,
        };
        Segment {
            path: script.into(),
            start,
            events,
            end,
        }
    }
}
