use crate::compiled::core::segments::{BranchBudget, Children};
use crate::compiled::policy::artifact::Artifact as EvalArtifact;
use crate::policy::blocks::{Block, BlockKind, BlockReadPlan, ConditionalReads};
use crate::workspace::types::BlockRef;
use ahash::{HashMap, HashSet};
use std::sync::Arc;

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
    pub(super) dependencies: Vec<Demand>,
    derived: HashSet<Arc<str>>,
}

impl Blocks {
    pub(crate) fn new(artifact: &EvalArtifact) -> Self {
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
        // Share the exact same alias-expanded paths with the scheduler
        // and the optimizer. Conditional reads stay on Select until chosen.
        let dependencies = refs
            .iter()
            .map(|r| {
                artifact
                    .read_plans
                    .get(r)
                    .map_or_else(|| Arc::from([]), |plan| plan.unconditional.clone())
            })
            .collect();
        let derived = artifact
            .eval_graph
            .writers()
            .map(|(path, _)| path.clone())
            .collect();
        Self {
            refs,
            rules,
            index,
            dependencies,
            derived,
        }
    }

    pub(super) fn derived(&self, path: &str) -> bool {
        let mut key = path;
        loop {
            if self.derived.contains(key) {
                return true;
            }
            match key.rsplit_once('.') {
                Some((parent, _)) => key = parent,
                None => return false,
            }
        }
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
                let writers = artifact.writers_of_longest_prefix(path);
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
            for writer in artifact.writers_of_longest_prefix(path) {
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
        let artifact = self.artifact;
        for owner in artifact.writers_of_longest_prefix(prop) {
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
        for path in self.blocks.dependencies[block].iter() {
            self.demand(path)?;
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
