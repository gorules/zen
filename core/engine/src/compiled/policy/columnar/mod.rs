mod access;
mod blocks;
mod by_block;
mod evaluate;
mod fuse;
mod gate;
mod lane;
mod member;
mod output;
mod records;
mod refs;
mod sheet;
mod table;
mod trace;

use super::schedule::{Demand, End, Event, Segment};
use super::{Native, PolicyPlan, Refused, Rows};
use crate::compiled::core::list::Kin;
use crate::compiled::diagnostics::Paths;
use crate::compiled::leaf::Leaf;
use crate::compiled::policy::artifact::Artifact as EvalArtifact;
use crate::compiled::policy::blocks::MatchSelection;
use crate::compiled::policy::site::Pick;
use crate::policy::blocks::{BlockKind, ExecutionError};
use by_block::{ByBlock, Chosen, Fallback};
pub(super) use fuse::Fusions;
use sheet::{Bind, Sheet, Slot, Units};
use std::cell::OnceCell;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::{Fault, LaneProgram, LaneRunner, Term};

pub(super) type Failed = smallvec::SmallVec<[bool; 16]>;

pub(super) type Live = smallvec::SmallVec<[usize; 4]>;

enum Stage {
    Expression(usize),
    Match(usize),
    Condition(usize, usize),
}

pub(super) type Leaves<'a> = smallvec::SmallVec<[Leaf<'a>; 2]>;
use zen_expression::vm::VMError;
use zen_expression::{IsolateError, Scope};
use zen_types::symbol::Symbol;

struct Fields<'a> {
    entity: usize,
    listed: bool,
    leaves: Vec<(Arc<str>, Leaf<'a>)>,
}

#[derive(Clone, Copy, PartialEq)]
enum Origin {
    Entry(usize),
    Field(usize, usize),
}

struct Listed<'a> {
    origin: Origin,
    source: Leaf<'a>,
    entity: Option<crate::compiled::policy::entity::Entity<'a>>,
}

struct Extent<'p> {
    len: usize,
    offsets: &'p [i32],
    validity: Option<(&'p [u64], usize)>,
    items: Option<(&'p [u64], usize)>,
}

enum Step {
    Segment(Arc<Segment>),
    Chained(usize, Arc<Vec<Event>>),
}

struct Pass<'s, 'a> {
    plan: &'s PolicyPlan,
    step: Step,
    artifact: &'s EvalArtifact,
    sheet: Sheet<'a>,
    runner: &'s mut LaneRunner,
    fallback: Fallback,
    arms: ByBlock<Vec<Option<usize>>>,
    state: Rows,
    base: usize,
    chosen: ByBlock<Chosen>,
    members: ByBlock<Vec<Option<usize>>>,
    owners: &'s [Option<Arc<str>>],
    kin: Vec<Kin>,
    faults: Vec<(usize, usize, Fault)>,
    counts: Paths,
    present: Vec<OnceCell<Option<Rc<[bool]>>>>,
    absent: Vec<Arc<str>>,
    listed: Vec<Listed<'a>>,
    evaluated: Vec<(Arc<str>, Leaf<'a>)>,
    trace: Option<Box<trace::Recorder>>,
}

impl<'s, 'a> Pass<'s, 'a> {
    fn scope(&mut self, row: usize) -> Scope {
        Scope::new(self.sheet.view(row))
    }

    fn field_column(&self, key: &str) -> Option<usize> {
        self.evaluated.iter().position(|(field, _)| **field == *key)
    }

    fn hold(&mut self, units: &Units, input: usize, leaf: Leaf<'a>) {
        let rows = match units.member {
            Some(at) => self.sheet.entities[at].frame.children,
            None => self.sheet.rows,
        };
        let leaf = match units.units.len() == rows {
            true => leaf,
            false => Leaf::scattered(leaf, units.units.clone(), rows),
        };
        self.evaluated
            .push((Arc::from(Term::field_key(input)), leaf));
    }

    fn localize(&self, program: &LaneProgram, scopes: &mut [Scope], units: &[usize]) {
        for key in program.program().reads() {
            let Some(at) = self.field_column(key) else {
                continue;
            };
            let leaf = &self.evaluated[at].1;
            let name = Symbol::from(key);
            for (scope, &unit) in scopes.iter_mut().zip(units) {
                scope.set_local(name.clone(), leaf.get(unit));
            }
        }
    }

    fn scopes(&mut self, positions: &[usize]) -> Vec<Scope> {
        let mut scopes: Vec<Scope> = (0..self.sheet.rows).map(|_| Scope::default()).collect();
        for &row in positions {
            scopes[row] = self.scope(row);
        }
        scopes
    }

    fn fall(&mut self, row: usize, why: &'static str) {
        self.fallback.fall(row, why);
    }

    fn delegate(&mut self, event: Event, positions: &[usize]) {
        let block = match event {
            Event::Select(block) | Event::Commit(block) => block,
        };
        let rank = self.rank(block);
        if let Some(Refused::Unparsed(expression)) = self.plan.flat(block).refused() {
            for &row in positions {
                if self.state.failures.precedes(row, rank) && !self.fallback.fallen(row) {
                    let Err(source) = zen_expression::compile_expression(expression) else {
                        break;
                    };
                    let error = ExecutionError {
                        block_id: self.plan.blocks.rules[block].id.clone(),
                        policy_path: self.plan.blocks.refs[block].policy_path.clone(),
                        expression: expression.clone(),
                        source,
                    };
                    self.state.failures.raise(row, rank, error.into());
                }
            }
            return;
        }
        let why = match self.plan.flat(block).refused() {
            Some(refused) => refused.to_string(),
            None => "needs per-row evaluation".to_string(),
        };
        let reason: Arc<str> = Arc::from(format!(
            "block '{}' in policy '{}': {why}",
            self.plan.blocks.rules[block].id, self.plan.blocks.refs[block].policy_path
        ));
        Pass::dropped("unsupported block", positions.len());
        for &row in positions {
            if self.state.failures.precedes(row, rank) && !self.fallback.fallen(row) {
                self.state.failures.raise(
                    row,
                    rank,
                    crate::workspace::EvaluationError::Unsupported(reason.clone()),
                );
            }
        }
    }

    pub(super) fn quiet(&self, block: usize) -> bool {
        let quiet = self.plan.quiet.get_or_init(|| {
            self.plan
                .blocks
                .refs
                .iter()
                .map(|owner| {
                    self.artifact
                        .read_plans
                        .get(owner)
                        .is_none_or(|plan| self.plan.blocks.idle(self.artifact, owner, plan))
                })
                .collect()
        });
        quiet.get(block).copied().unwrap_or(false)
    }

    fn retire(&mut self, at: usize) {
        if self.sheet.tied(at) {
            Pass::dropped("linked list retired", self.sheet.rows);
            (0..self.sheet.rows).for_each(|row| self.fall(row, "linked list retired"));
        }
        self.sheet.retire(at);
    }

    fn dropped(why: &str, rows: usize) {
        if rows > 0 && crate::compiled::census::Census::on() {
            crate::compiled::census::Census::record(format!("policy fall | {why}"), rows, 0);
        }
    }

    fn fail(&mut self, positions: &[usize], failed: &[bool]) {
        if !failed.contains(&true) {
            return;
        }
        for (&row, &f) in positions.iter().zip(failed) {
            if f {
                self.faulted(row, "lane failed");
            }
        }
    }

    fn faulted(&mut self, row: usize, why: &'static str) {
        if self.state.failures.is_none(row) {
            Pass::dropped(why, 1);
            self.fall(row, why);
        }
    }

    fn rank(&self, block: usize) -> u32 {
        let (start, events) = match &self.step {
            Step::Segment(segment) => (segment.start, segment.events.as_slice()),
            Step::Chained(start, events) => (*start, events.as_slice()),
        };
        events
            .iter()
            .position(
                |event| matches!(event, Event::Select(at) | Event::Commit(at) if *at == block),
            )
            .map_or(u32::MAX, |at| (start + at) as u32)
    }

    fn blame(&mut self, block: usize, row: usize, expression: Arc<str>, fault: Fault) {
        let rank = self.rank(block);
        if matches!(fault, Fault::Vm(VMError::NumberConversionError))
            || !self.state.failures.precedes(row, rank)
        {
            return;
        }
        let error = self.failure(block, expression, fault);
        self.state.failures.raise(row, rank, error.into());
    }

    fn failure(&self, block: usize, expression: Arc<str>, fault: Fault) -> ExecutionError {
        ExecutionError {
            block_id: self.plan.blocks.rules[block].id.clone(),
            policy_path: self.plan.blocks.refs[block].policy_path.clone(),
            expression,
            source: IsolateError::VMError { source: fault.vm() },
        }
    }

    fn stages(&self, blocks: &[usize]) -> Option<smallvec::SmallVec<[Stage; 4]>> {
        let mut stages: smallvec::SmallVec<[Stage; 4]> = smallvec::SmallVec::new();
        for &block in blocks {
            match Self::native(self.plan, block)? {
                Native::Expression { .. } => stages.push(Stage::Expression(block)),
                Native::Match { .. } => stages.push(Stage::Match(block)),
                Native::Assertion { ir, .. } => {
                    stages.extend((0..ir.conditions.len()).map(|at| Stage::Condition(block, at)))
                }
            }
        }
        Some(stages)
    }

    fn staged(&mut self, blocks: &[usize], positions: &[usize]) -> Vec<(usize, usize, Fault)> {
        let mut faults = std::mem::take(&mut self.faults);
        let mut pending = Vec::new();
        let Some(stages) = (!faults.is_empty()).then(|| self.stages(blocks)).flatten() else {
            return pending;
        };
        faults.retain(|(_, _, fault)| !matches!(fault, Fault::Vm(VMError::NumberConversionError)));
        for (at, stage, fault) in faults {
            let Some(&row) = positions.get(at) else {
                continue;
            };
            match stages.get(stage) {
                Some(&Stage::Expression(block)) => self.expressed(block, row, fault),
                Some(&Stage::Match(block)) => pending.push((block, row, fault)),
                Some(&Stage::Condition(block, at)) => self.asserted(block, at, row, fault),
                None => {}
            }
        }
        pending
    }

    fn diagnosed(&mut self, mut pending: Vec<(usize, usize, Fault)>) {
        pending.sort_by_key(|&(block, row, _)| (block, row));
        let plan = self.plan;
        for group in pending.chunk_by(|a, b| a.0 == b.0) {
            let block = group[0].0;
            if let Some(Native::Match { conditions, .. }) = plan.flat(block).native() {
                self.diagnose(
                    block,
                    conditions,
                    group
                        .iter()
                        .map(|(_, row, fault)| (*row, Some(fault.clone())))
                        .collect(),
                );
            }
        }
    }

    fn raise(&mut self, blocks: &[usize], positions: &[usize], failed: &[bool]) {
        let pending = self.staged(blocks, positions);
        self.diagnosed(pending);
        self.fail(positions, failed);
    }

    fn conditioned(&mut self, block: usize, arm: usize, positions: &[usize], failed: &[bool]) {
        let faults = std::mem::take(&mut self.faults);
        for (at, _, fault) in faults {
            if let Some(&row) = positions.get(at) {
                self.matched(block, arm, row, fault);
            }
        }
        self.fail(positions, failed);
    }

    fn asserted(&mut self, block: usize, condition: usize, row: usize, fault: Fault) {
        if let BlockKind::Assertion(ir) = &self.plan.blocks.rules[block].kind {
            if let Some(condition) = ir.conditions.get(condition) {
                self.blame(block, row, condition.expression.clone(), fault);
            }
        }
    }

    fn conditions_raised(&mut self, block: usize, condition: usize, positions: &[usize]) {
        let faults = std::mem::take(&mut self.faults);
        for (at, _, fault) in faults {
            if let Some(&row) = positions.get(at) {
                self.asserted(block, condition, row, fault);
            }
        }
    }

    fn valued(&mut self, block: usize, arm: usize, positions: &[usize]) {
        let faults = std::mem::take(&mut self.faults);
        for (at, _, fault) in faults {
            if let Some(&row) = positions.get(at) {
                self.evaluated(block, arm, row, fault);
            }
        }
    }

    fn matched(&mut self, block: usize, arm: usize, row: usize, fault: Fault) {
        if let BlockKind::Match(ir) = &self.plan.blocks.rules[block].kind {
            if let Some(arm) = ir.arms.get(arm) {
                self.blame(block, row, arm.condition.clone(), fault);
            }
        }
    }

    pub(super) fn evaluated(&mut self, block: usize, arm: usize, row: usize, fault: Fault) {
        if let BlockKind::Match(ir) = &self.plan.blocks.rules[block].kind {
            if let Some(arm) = ir.arms.get(arm) {
                self.blame(block, row, arm.value.clone(), fault);
            }
        }
    }

    fn expressed(&mut self, block: usize, row: usize, fault: Fault) {
        if let BlockKind::Expression(ir) = &self.plan.blocks.rules[block].kind {
            self.blame(block, row, ir.value.clone(), fault);
        }
    }

    fn write(&mut self, key: &Arc<str>, leaf: Leaf<'a>, positions: &[usize]) {
        self.wrote(key, &leaf, positions, None);
        if key.is_empty() {
            return;
        }
        // A computed date fallback may be consumed by a dependent policy
        // even when the declared entity is null. Keep the computed column
        // available to readers. Materializing the row still preserves null.
        let schema = &self.artifact.input_schema;
        if schema.has_dates()
            && key.split_once('.').is_some_and(|(root, field)| {
                !field.contains('.') && schema.root(root) && schema.dates_at(root).is_some()
            })
        {
            self.sheet.commit(key.clone(), leaf, positions);
        } else {
            self.sheet.write(key.clone(), leaf, positions);
        }
    }

    fn demand(&self, block: usize, row: usize) -> Demand {
        if self.absent(block, row) {
            return Arc::from([]);
        }
        if let Some(demand) = self
            .member_demand(block, row)
            .or_else(|| self.table_demand(block, row))
        {
            return demand;
        }
        let owner = &self.plan.blocks.refs[block];
        let Some(plan) = self.artifact.read_plans.get(owner) else {
            return Arc::from([]);
        };
        let Some(Native::Match { ir, .. }) = self.plan.flat(block).native() else {
            return Arc::from([]);
        };
        let pick = Pick::Match(MatchSelection {
            matched_arm: self
                .arm(block, row)
                .and_then(|arm| ir.arms.get(arm))
                .map(|arm| arm.id.clone()),
        });
        let mut demanded = Vec::new();
        pick.collect_reads(plan, &mut demanded);
        if self.plan.gate(block).is_some() {
            demanded.sort();
            demanded.dedup();
        }
        demanded.into()
    }

    fn event(&mut self, event: Event, positions: &[usize]) {
        let plan = self.plan;
        let block = match event {
            Event::Select(block) | Event::Commit(block) => block,
        };
        self.recorded(event, positions);
        if let Some(owner) = &self.owners[block] {
            if self.absent.contains(owner) {
                return;
            }
            let selected = self.members.has(block) || self.chosen.has(block);
            if let Some(at) = self.entity_of(block) {
                if self.supported(at, block) {
                    return self.member(at, block, event, positions);
                }
                if selected || self.sheet.entities[at].cached() {
                    Pass::dropped("member block unsupported after selection", positions.len());
                    positions.iter().for_each(|&row| {
                        self.fall(row, "member block unsupported after selection")
                    });
                    return;
                }
                self.retire(at);
            }
            if selected {
                Pass::dropped(
                    "member block without entity after selection",
                    positions.len(),
                );
                positions
                    .iter()
                    .for_each(|&row| self.fall(row, "member block without entity after selection"));
                return;
            }
            return self.delegate(event, positions);
        }
        if let Some(table) = &plan.flat(block).table {
            let units = |rows: &[usize]| {
                let rows: Rc<[usize]> = rows.into();
                Units {
                    member: None,
                    units: rows.clone(),
                    owners: rows,
                }
            };
            return match event {
                Event::Select(block) => self.table_select(block, table, &units(positions)),
                Event::Commit(block) => self.table_commit(block, table, &units(positions)),
            };
        }
        match (event, plan.flat(block).native()) {
            (
                Event::Select(block),
                Some(Native::Match {
                    conditions, pick, ..
                }),
            ) => {
                self.select(block, conditions, pick.as_deref(), positions);
                self.rows_tested(block, positions);
            }
            (
                Event::Commit(block),
                Some(Native::Match {
                    ir,
                    values,
                    constants,
                    ..
                }),
            ) => self.commit(block, ir, values, constants, positions),
            (Event::Commit(block), Some(Native::Expression { key, program })) => {
                self.expression(block, key, program, positions)
            }
            (Event::Commit(block), Some(Native::Assertion { ir, conditions })) => {
                self.assertion(block, ir, conditions, positions)
            }
            _ => self.delegate(event, positions),
        }
    }

    fn walk(&mut self, root: Arc<Segment>, live: Live) {
        let mut stack: smallvec::SmallVec<[(Arc<Segment>, Live); 4]> =
            smallvec::smallvec![(root, live)];
        while let Some((segment, mut rows)) = stack.pop() {
            let segment = self.events(segment, &mut rows);
            let End::Branch { block, .. } = &segment.end else {
                continue;
            };
            if rows.is_empty() {
                continue;
            }
            if self.quiet(*block) {
                stack.push((
                    self.plan.child(self.artifact, &segment, Arc::from([])),
                    rows,
                ));
                continue;
            }
            if let [row] = rows[..] {
                let demand = self.demand(*block, row);
                stack.push((self.plan.child(self.artifact, &segment, demand), rows));
                continue;
            }
            let mut groups: Vec<(Demand, Live)> = Vec::new();
            let mut memo: ahash::HashMap<Vec<u32>, usize> = ahash::HashMap::default();
            for &row in &rows {
                let key = self.selection(*block, row);
                if let Some(&at) = key.as_ref().and_then(|key| memo.get(key)) {
                    groups[at].1.push(row);
                    continue;
                }
                let demand = self.demand(*block, row);
                let at = match groups.iter().position(|(d, _)| *d == demand) {
                    Some(at) => {
                        groups[at].1.push(row);
                        at
                    }
                    None => {
                        groups.push((demand, smallvec::smallvec![row]));
                        groups.len() - 1
                    }
                };
                if let Some(key) = key {
                    memo.insert(key, at);
                }
            }
            for (demand, members) in groups.into_iter().rev() {
                stack.push((self.plan.child(self.artifact, &segment, demand), members));
            }
        }
    }
}
