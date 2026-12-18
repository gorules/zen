mod access;
mod blocks;
mod by_block;
mod bytecode;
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

use super::schedule::{Demand, Segment};
use super::{Native, PolicyPlan, Refused, Rows};
use crate::compiled::core::list::Kin;
use crate::compiled::diagnostics::Paths;
use crate::compiled::leaf::Leaf;
use crate::compiled::policy::artifact::Artifact as EvalArtifact;
use crate::compiled::policy::blocks::MatchSelection;
use crate::compiled::policy::site::Pick;
use crate::policy::blocks::{BlockKind, ExecutionError};
use by_block::{ByBlock, Chosen, Fallback};
pub(super) use fuse::{Fusions, Templates};
use sheet::{Bind, Sheet, Slot, Units};
use std::cell::OnceCell;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::{Fault, LaneProgram, LaneRunner, Term};

pub(super) type Failed = smallvec::SmallVec<[bool; 16]>;

pub(super) type Live = smallvec::SmallVec<[usize; 4]>;

#[derive(Clone, Copy)]
enum Stage {
    Expression(usize),
    Test(usize, usize),
    Value(usize, usize),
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

struct Pass<'s, 'a> {
    plan: &'s PolicyPlan,
    step: Arc<Segment>,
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

    fn delegate(&mut self, block: usize, positions: &[usize]) {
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
        self.step.rank(block)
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

    fn staged(&mut self, sites: &[Stage], positions: &[usize]) {
        // The driver selects *all* members before committing any values.
        // Block ranks still arbitrate between different blocks. For equal
        // ranks the first fault wins, so preserve phase and member order.
        let mut faults = std::mem::take(&mut self.faults);
        if faults.len() > 1 {
            faults.sort_unstable_by_key(|&(at, site, _)| {
                (matches!(sites.get(site), Some(Stage::Value(..))), at, site)
            });
        }
        for (at, site, fault) in faults {
            let Some(&row) = positions.get(at) else {
                continue;
            };
            match sites.get(site).copied() {
                Some(Stage::Expression(block)) => self.expressed(block, row, fault),
                Some(Stage::Condition(block, at)) => self.asserted(block, at, row, fault),
                Some(Stage::Test(block, arm)) => self.matched(block, arm, row, fault),
                Some(Stage::Value(block, arm)) => self.evaluated(block, arm, row, fault),
                None => debug_assert!(false, "unlinked policy fault site"),
            }
        }
    }

    // A linked selector reports the arm as its fault site. The iterative
    // implementation instead issues one program with a known arm.
    fn conditioned(
        &mut self,
        block: usize,
        arm: Option<usize>,
        positions: &[usize],
        failed: &[bool],
    ) {
        if !failed.contains(&true) {
            return;
        }
        let mut faults = std::mem::take(&mut self.faults);
        faults.sort_unstable_by_key(|&(at, site, _)| (at, site));
        for (at, site, fault) in faults {
            if let Some(&row) = positions.get(at) {
                self.matched(block, arm.unwrap_or(site), row, fault);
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
}
