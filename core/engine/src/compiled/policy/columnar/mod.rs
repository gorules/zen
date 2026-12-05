mod blocks;
mod by_block;
mod evaluate;
mod fuse;
mod gate;
mod host;
mod lane;
mod member;
mod output;
mod refs;
mod sheet;
mod table;
mod typed;

use super::schedule::{Demand, End, Event, Segment};
use super::{Native, PolicyPlan, Rows};
use crate::compiled::core::list::Kin;
use crate::compiled::diagnostics::Paths;
use crate::compiled::leaf::Leaf;
use crate::compiled::policy::artifact::Artifact as EvalArtifact;
use crate::compiled::policy::blocks::MatchSelection;
use crate::compiled::policy::site::Pick;
use crate::compiled::shred::Listing;
use by_block::{ByBlock, Chosen, Fallback};
pub(super) use fuse::Fusions;
use member::Member;
use sheet::{Bind, Sheet, Slot, Units};
use std::cell::{OnceCell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::LaneRunner;
use zen_expression::{Scope, Variable};

struct Listed<'a> {
    key: Rc<str>,
    stable: bool,
    listing: Option<Rc<Listing<'a>>>,
}

struct Fields<'a> {
    entity: usize,
    leaves: Vec<(Arc<str>, Leaf<'a>)>,
}

struct Extent<'p> {
    len: usize,
    offsets: &'p [i32],
    validity: Option<(&'p [u64], usize)>,
}

struct Pass<'s, 'a> {
    plan: &'s PolicyPlan,
    artifact: &'s EvalArtifact,
    entry: &'s Arc<str>,
    sheet: Sheet<'a>,
    runner: &'s mut LaneRunner,
    fallback: Fallback,
    arms: ByBlock<Vec<Option<usize>>>,
    stores: &'s [OnceCell<Variable>],
    state: Rows<'s>,
    synced: Vec<usize>,
    shared: bool,
    base: usize,
    chosen: ByBlock<Chosen>,
    members: ByBlock<Vec<Option<usize>>>,
    hosting: ByBlock<Vec<bool>>,
    owners: Vec<Option<Arc<str>>>,
    kin: Vec<Kin>,
    delegated: bool,
    counts: Paths,
    listed: RefCell<Vec<Listed<'a>>>,
    casts: RefCell<Vec<(usize, Option<Leaf<'a>>)>>,
    present: Vec<OnceCell<Option<Rc<[bool]>>>>,
    layout: u64,
    absent: Vec<Arc<str>>,
}

impl<'s, 'a> Pass<'s, 'a> {
    fn scope(&mut self, row: usize) -> Scope {
        if !self.shared {
            return Scope::new(self.sheet.view(row));
        }
        match self.host(row) {
            Some(host) => {
                host.state.clear_dollar();
                Scope::new(host.state.env().shallow_clone())
            }
            None => Scope::default(),
        }
    }

    fn scopes(&mut self, positions: &[usize]) -> Vec<Scope> {
        let mut scopes: Vec<Scope> = (0..self.sheet.rows).map(|_| Scope::default()).collect();
        for &row in positions {
            scopes[row] = self.scope(row);
        }
        scopes
    }

    fn fall(&mut self, row: usize) {
        self.fallback.fall(row);
    }

    fn retire(&mut self, at: usize) {
        if self.sheet.tied(at) {
            Pass::dropped("linked list retired", self.sheet.rows);
            (0..self.sheet.rows).for_each(|row| self.fall(row));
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
        Pass::dropped("lane failed", failed.iter().filter(|&&f| f).count());
        for (&row, &f) in positions.iter().zip(failed) {
            if f {
                self.fall(row);
            }
        }
    }

    fn write(&mut self, key: &Arc<str>, leaf: Leaf<'a>, positions: &[usize]) {
        if !key.is_empty() {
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
        if let (Some(picked), Some(host)) = (
            self.state.picked(row, block),
            self.state.hosts.get(row).and_then(Option::as_ref),
        ) {
            return host.state.demanded(owner, picked).into();
        }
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
            arms: Vec::new(),
        });
        let mut demanded = Vec::new();
        pick.collect_reads(plan, &mut demanded);
        demanded.into()
    }

    fn event(&mut self, event: Event, positions: &[usize]) {
        let plan = self.plan;
        let block = match event {
            Event::Select(block) | Event::Commit(block) => block,
        };
        if let Some(owner) = &self.owners[block] {
            if self.absent.contains(owner) {
                return;
            }
            let selected = self.members.has(block) || self.chosen.has(block);
            if let Some(at) = self.entity_of(block) {
                if self.supported_in(at, block, positions, Some(&event)) {
                    return self.member(at, block, event, positions);
                }
                if selected || self.sheet.entities[at].cached() {
                    Pass::dropped("member block unsupported after selection", positions.len());
                    positions.iter().for_each(|&row| self.fall(row));
                    return;
                }
                self.retire(at);
            }
            if selected {
                Pass::dropped(
                    "member block without entity after selection",
                    positions.len(),
                );
                positions.iter().for_each(|&row| self.fall(row));
                return;
            }
            return self.delegate(event, positions);
        }
        if let Some(table) = &plan.flat(block).table {
            let units = |rows: &[usize]| Units {
                member: None,
                units: rows.into(),
                owners: rows.into(),
            };
            return match event {
                Event::Select(block) => self.table_select(block, table, &units(positions)),
                Event::Commit(block) if !self.hosting.has(block) => {
                    self.table_commit(block, table, &units(positions))
                }
                Event::Commit(block) => {
                    let (hosted, native): (Vec<usize>, Vec<usize>) =
                        positions.iter().partition(|&&row| self.hosted(block, row));
                    if !native.is_empty() {
                        self.table_commit(block, table, &units(&native));
                    }
                    if !hosted.is_empty() {
                        self.delegate(event, &hosted);
                    }
                }
            };
        }
        match (event, plan.flat(block).native()) {
            (
                Event::Select(block),
                Some(Native::Match {
                    conditions, pick, ..
                }),
            ) => self.select(block, conditions, pick.as_deref(), positions),
            (
                Event::Commit(block),
                Some(Native::Match {
                    ir,
                    values,
                    constants,
                    ..
                }),
            ) => self.commit(block, ir, values, constants, positions),
            (Event::Commit(_), Some(Native::Expression { key, program })) => {
                self.expression(key, program, positions)
            }
            (Event::Commit(_), Some(Native::Assertion { ir, conditions })) => {
                self.assertion(ir, conditions, positions)
            }
            _ => self.delegate(event, positions),
        }
    }

    fn walk(&mut self, root: Arc<Segment>, live: Vec<usize>) {
        let mut stack: Vec<(Arc<Segment>, Vec<usize>)> = vec![(root, live)];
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
            let mut groups: Vec<(Demand, Vec<usize>)> = Vec::new();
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
                        groups.push((demand, vec![row]));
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
