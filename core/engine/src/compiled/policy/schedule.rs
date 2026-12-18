//! Link imported block symbols and lower the reachable goal program.
//! Unresolved conditional dependencies are terminators. A continuation
//! carries the compiler worklist, including the matching pending commit.
//! Resolving a branch never walks the already compiled prefix again.
use super::BlockPlan;
use crate::compiled::core::segments::{BranchBudget, Children};
use crate::compiled::policy::artifact::Artifact as EvalArtifact;
use crate::compiled::vm::{Code, Exit, Inst};
use crate::policy::blocks::{Block, BlockKind, ConditionalReads};
use crate::workspace::types::BlockRef;
use ahash::{HashMap, HashSet};
use std::sync::Arc;

pub(crate) type Demand = Arc<[Arc<str>]>;

pub(crate) struct Blocks {
    pub(crate) refs: Vec<BlockRef>,
    pub(crate) rules: Vec<Arc<Block>>,
    direct: Vec<Targets>,
    conditional: Vec<Targets>,
    symbols: HashMap<Arc<str>, Targets>,
    pub(super) dependencies: Vec<Demand>,
    derived: HashSet<Arc<str>>,
}

impl Blocks {
    pub(crate) fn new(artifact: &EvalArtifact, roots: &[Arc<str>]) -> (Self, Targets) {
        let mut entries: Vec<(&BlockRef, &Arc<Block>)> = artifact.rules().collect();
        entries.sort_by(|(a, _), (b, _)| {
            (a.policy_path.as_ref(), a.block_id.as_ref())
                .cmp(&(b.policy_path.as_ref(), b.block_id.as_ref()))
        });
        let refs: Vec<BlockRef> = entries.iter().map(|(r, _)| (*r).clone()).collect();
        let rules = entries.iter().map(|(_, b)| (*b).clone()).collect();
        let index: HashMap<_, _> = refs
            .iter()
            .enumerate()
            .map(|(i, r)| (r.clone(), i))
            .collect();
        // Resolve imports, alias expansion and longest-prefix reads once.
        // The runtime works with local writer IDs, including on a branch
        // whose continuation has never been visited before.
        let resolve = |path: &str| -> Targets {
            artifact
                .writers_of_longest_prefix(path)
                .iter()
                .filter_map(|owner| index.get(owner).map(|&id| id as u32))
                .collect()
        };
        let entry = roots.iter().flat_map(|key| resolve(key)).collect();
        let mut direct = Vec::with_capacity(refs.len());
        let mut conditional = Vec::with_capacity(refs.len());
        let mut symbols: HashMap<Arc<str>, Targets> = HashMap::default();
        let mut dependencies = Vec::<Demand>::with_capacity(refs.len());
        for owner in &refs {
            let mut readers = Targets::new();
            let mut required = Targets::new();
            if let Some(plan) = artifact.read_plans.get(owner) {
                dependencies.push(plan.unconditional.clone());
                required.extend(plan.unconditional.iter().flat_map(|key| resolve(key)));
                let mut link = |reads: &[Arc<str>]| {
                    for key in reads {
                        let ids = symbols.entry(key.clone()).or_insert_with(|| resolve(key));
                        readers.extend(ids.iter().copied());
                    }
                };
                match &plan.conditional {
                    ConditionalReads::None => {}
                    ConditionalReads::Match(arms) => {
                        for arm in arms.iter() {
                            link(&arm.value_reads);
                        }
                    }
                    ConditionalReads::DecisionTable(cells) => {
                        for cell in cells.iter() {
                            link(&cell.cell_reads);
                        }
                    }
                }
            } else {
                dependencies.push(Arc::from([]));
            }
            readers.sort_unstable();
            readers.dedup();
            conditional.push(readers);
            direct.push(required);
        }
        let derived = artifact
            .eval_graph
            .writers()
            .map(|(path, _)| path.clone())
            .collect();
        (
            Self {
                refs,
                rules,
                direct,
                conditional,
                symbols,
                dependencies,
                derived,
            },
            entry,
        )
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
}

/// A continuation key only contains distinct writers that still have work.
/// Different arms may read different paths yet share the exact same code
/// when those paths are inputs or are supplied by the same writer.
pub(super) type Targets = smallvec::SmallVec<[u32; 2]>;

#[derive(Clone, Copy)]
enum Task {
    Visit(u32),
    Emit(u32),
    Publish(u32),
}

#[derive(Clone, Default)]
struct Cursor {
    work: Vec<Task>,
    // A writer is marked on entry so cycles are cut at their first back edge.
    seen: Vec<bool>,
    rank: u32,
}

struct Branch {
    block: usize,
    resume: Cursor,
    children: Children<Targets, Arc<Segment>>,
}

pub(super) struct Segment {
    pub code: Code,
    pub templates: super::columnar::Templates,
    ranks: Box<[(usize, u32)]>,
    pub end_rank: u32,
    branch: Option<Box<Branch>>,
}

impl Segment {
    pub fn compile(blocks: &Blocks, plans: &[BlockPlan], goals: Targets) -> Arc<Self> {
        let mut cursor = Cursor {
            seen: vec![false; plans.len()],
            ..Default::default()
        };
        cursor.enqueue(&goals);
        cursor.lower(blocks, plans, BranchBudget::default())
    }

    pub fn rank(&self, block: usize) -> u32 {
        self.ranks
            .binary_search_by_key(&block, |&(b, _)| b)
            .map_or(u32::MAX, |i| self.ranks[i].1)
    }

    pub fn branch(&self) -> usize {
        self.branch.as_ref().expect("conditional terminator").block
    }

    pub fn targets(&self, blocks: &Blocks, demand: &[Arc<str>]) -> Targets {
        let cursor = &self.branch.as_ref().expect("conditional terminator").resume;
        let mut ids = Targets::new();
        for path in demand {
            let Some(writers) = blocks.symbols.get(path) else {
                continue;
            };
            for &block in writers {
                if !cursor.seen[block as usize] && !ids.contains(&block) {
                    ids.push(block);
                }
            }
        }
        ids
    }

    pub fn child(&self, plan: &super::PolicyPlan, targets: Targets) -> Arc<Self> {
        let branch = self.branch.as_ref().expect("conditional terminator");
        branch.children.get(&targets, |budget| {
            let mut cursor = branch.resume.clone();
            cursor.enqueue(&targets);
            cursor.lower(&plan.blocks, &plan.plans, budget)
        })
    }

    /// List only published fields in semantic order. Physical fusion and
    /// reordering must not reorder observations.
    pub fn commits(&self) -> impl Iterator<Item = usize> + '_ {
        self.code
            .instructions()
            .iter()
            .filter_map(|inst| match *inst {
                Inst::Compute(b) | Inst::Assert(b) | Inst::Commit(b) | Inst::Write(b) => {
                    Some(b as usize)
                }
                _ => None,
            })
    }
}

impl Cursor {
    fn enqueue(&mut self, ids: &[u32]) {
        self.work.extend(ids.iter().rev().copied().map(Task::Visit));
    }

    fn lower(mut self, blocks: &Blocks, plans: &[BlockPlan], budget: BranchBudget) -> Arc<Segment> {
        let mut ops = Vec::new();
        let mut ranks = Vec::new();
        let mut stopped = None;
        while let Some(task) = self.work.pop() {
            let (id, publishing) = match task {
                Task::Visit(id) => {
                    let block = id as usize;
                    if !std::mem::replace(&mut self.seen[block], true) {
                        self.work.push(Task::Emit(id));
                        self.enqueue(&blocks.direct[block]);
                    }
                    continue;
                }
                Task::Emit(id) => (id, false),
                Task::Publish(id) => (id, true),
            };
            let block = id as usize;
            let op = match (&blocks.rules[block].kind, publishing) {
                (BlockKind::Expression(_), _) => Inst::Compute(id),
                (BlockKind::Assertion(_), _) => Inst::Assert(id),
                (BlockKind::Match(_), false) => Inst::Match(id),
                (BlockKind::Match(_), true) => Inst::Commit(id),
                (BlockKind::DecisionTable(_), false) => Inst::Lookup(id),
                (BlockKind::DecisionTable(_), true) => Inst::Write(id),
            };
            ranks.push((block, self.rank));
            self.rank = self.rank.saturating_add(1);
            if plans[block].iteration.is_some() {
                ops.extend([Inst::Enter(id), op, Inst::Leave(id)]);
            } else {
                ops.push(op);
            }
            if matches!(op, Inst::Match(_) | Inst::Lookup(_)) {
                self.work.push(Task::Publish(id));
                if blocks.conditional[block]
                    .iter()
                    .any(|&id| !self.seen[id as usize])
                {
                    stopped = Some(block);
                    break;
                }
            }
        }
        ranks.sort_unstable();
        ranks.dedup_by_key(|r| r.0);
        let end_rank = self.rank;
        let branch = stopped.map(|block| {
            Box::new(Branch {
                block,
                resume: self,
                children: Children::new(budget),
            })
        });
        let exit = if branch.is_some() {
            Exit::Branch
        } else {
            Exit::Return
        };
        Arc::new(Segment {
            templates: super::columnar::Templates::link(&ops),
            code: Code::new(ops, exit, &[]),
            ranks: ranks.into(),
            end_rank,
            branch,
        })
    }
}
