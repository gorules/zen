use super::by_block::{ByBlock, Chosen};
use super::{Live, Pass, Units};
use crate::compiled::core::list::Frame;
use crate::compiled::leaf::{Bits, Leaf};
use crate::compiled::policy::artifact::{Artifact, Iteration, Property};
use crate::compiled::policy::blocks::{MatchSelection, TableSelection};
use crate::compiled::policy::schedule::Event;
use crate::compiled::policy::site::Pick;
use crate::compiled::policy::{Native, PolicyPlan};
use crate::compiled::table::Table;
use crate::compiled::trace::PolicyDocument;
use crate::compiled::trace::{Evaluation, PolicyTrace, TraceDocument, TraceFormat};
use crate::compiled::ColumnarOutput;
use crate::policy::blocks::{BlockKind, DecisionTableIr};
use crate::workspace::types::{
    BlockExecution, BlockTrace, ConditionTrace, DecisionTableExtras, Trace, WriteTrace,
};
use ahash::{HashMap, HashMapExt};
use base64::Engine;
use smallvec::SmallVec;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::Variable;

pub(super) struct Recorder {
    extras: bool,
    walked: SmallVec<[(SmallVec<[Event; 8]>, Live); 1]>,
    commits: Vec<Commit>,
    open: bool,
    arms: Vec<(usize, usize, Rc<[usize]>, Vec<bool>)>,
    passes: Vec<(usize, Rc<[usize]>, Vec<Vec<u8>>)>,
}

type Alias = (Option<usize>, Arc<str>, usize);

struct Written {
    key: Arc<str>,
    values: SmallVec<[Variable; 1]>,
    units: Live,
    shared: Vec<Vec<Alias>>,
}

struct Commit {
    block: usize,
    rows: Live,
    writes: SmallVec<[Written; 1]>,
    truths: Vec<(Vec<Vec<u64>>, Live)>,
}

impl Commit {
    fn found(&self, key: Option<&str>, unit: usize) -> Option<(&Written, usize)> {
        self.writes
            .iter()
            .filter(|w| key.is_none_or(|key| w.key.as_ref() == key))
            .find_map(|w| {
                let at = local(&w.units, unit)?;
                w.values.get(at).map(|_| (w, at))
            })
    }

    fn written(&self, key: Option<&str>, unit: usize) -> Option<Variable> {
        self.found(key, unit).map(|(w, at)| w.values[at].clone())
    }

    fn shared(&self, unit: usize) -> Vec<Alias> {
        self.found(None, unit)
            .and_then(|(w, at)| w.shared.get(at).cloned())
            .unwrap_or_default()
    }
}

fn local(units: &[usize], unit: usize) -> Option<usize> {
    units
        .binary_search(&unit)
        .ok()
        .or_else(|| units.iter().position(|&u| u == unit))
}

pub(super) struct Facts {
    recorder: Box<Recorder>,
    arms: ByBlock<Vec<Option<usize>>>,
    members: ByBlock<Vec<Option<usize>>>,
    chosen: ByBlock<Chosen>,
    frames: Vec<Option<Frame>>,
}

pub(super) struct Cx<'c> {
    pub(super) plan: &'c PolicyPlan,
    pub(super) artifact: &'c Artifact,
    pub(super) entry: &'c Arc<str>,
}

pub(crate) struct Render<'r> {
    pub(crate) format: &'r dyn Fn(usize) -> TraceFormat,
    pub(crate) bare: &'r dyn Fn(usize) -> bool,
    pub(crate) request: &'r dyn Fn(usize) -> Variable,
    pub(crate) evaluation: &'r dyn Fn(usize) -> Evaluation,
}

#[derive(Default)]
pub(crate) struct Rendered {
    pub(crate) stores: SmallVec<[Option<Variable>; 1]>,
    pub(crate) traces: SmallVec<[Option<PolicyTrace>; 1]>,
}

fn engine_version() -> Arc<str> {
    static VERSION: std::sync::OnceLock<Arc<str>> = std::sync::OnceLock::new();
    VERSION
        .get_or_init(|| Arc::from(crate::ENGINE_VERSION))
        .clone()
}

struct Executed {
    trace: BlockTrace,
    writes: Vec<WriteTrace>,
    pick: Option<Pick>,
    shared: Vec<Alias>,
}

impl Recorder {
    pub(super) fn new(extras: bool, blocks: usize) -> Self {
        Self {
            extras,
            walked: SmallVec::new(),
            commits: Vec::with_capacity(blocks),
            open: false,
            arms: Vec::new(),
            passes: Vec::new(),
        }
    }
}

impl<'s, 'a> Pass<'s, 'a> {
    fn extras(&self) -> bool {
        self.trace.as_ref().is_some_and(|recorder| recorder.extras)
    }

    pub(super) fn walked(&mut self, events: &[Event], rows: &[usize]) {
        if let Some(recorder) = self.trace.as_mut() {
            recorder.walked.push((events.into(), rows.into()));
        }
    }

    pub(super) fn recorded(&mut self, event: Event, rows: &[usize]) {
        let Some(recorder) = self.trace.as_mut() else {
            return;
        };
        recorder.open = matches!(event, Event::Commit(_));
        if let Event::Commit(block) = event {
            recorder.commits.push(Commit {
                block,
                rows: rows.into(),
                writes: SmallVec::new(),
                truths: Vec::new(),
            });
        }
    }

    pub(super) fn wrote(&mut self, key: &Arc<str>, leaf: &Leaf<'a>, units: &[usize]) {
        let Some(extras) = self.trace.as_ref().filter(|r| r.open).map(|r| r.extras) else {
            return;
        };
        let (values, shared) = match extras {
            true => {
                let values: Vec<Variable> = (0..units.len()).map(|at| leaf.get(at)).collect();
                let shared = self.shared(&values);
                (values.iter().map(Variable::deep_clone).collect(), shared)
            }
            false => (
                (0..units.len())
                    .map(|at| leaf.get(at).deep_clone())
                    .collect(),
                Vec::new(),
            ),
        };
        if let Some(commit) = self.trace.as_mut().and_then(|r| r.commits.last_mut()) {
            commit.writes.push(Written {
                key: key.clone(),
                values,
                units: units.into(),
                shared,
            });
        }
    }

    fn shared(&self, values: &[Variable]) -> Vec<Vec<Alias>> {
        let pointer = |value: &Variable| match value {
            Variable::Object(map) => Some(Rc::as_ptr(map) as *const () as usize),
            _ => None,
        };
        let mut known: Option<HashMap<usize, (usize, usize)>> = None;
        let mut out: Vec<Vec<Alias>> = Vec::new();
        for (at, value) in values.iter().enumerate() {
            let candidates: Vec<(Option<usize>, usize)> = match value {
                Variable::Array(items) => items
                    .borrow()
                    .iter()
                    .enumerate()
                    .filter_map(|(position, item)| Some((Some(position), pointer(item)?)))
                    .collect(),
                other => pointer(other).map(|p| (None, p)).into_iter().collect(),
            };
            if candidates.is_empty() {
                continue;
            }
            let known = known.get_or_insert_with(|| {
                let mut known = HashMap::new();
                for (at, entity) in self.sheet.entities.iter().enumerate() {
                    for (child, object) in entity.objects().iter().enumerate() {
                        if let Some(p) = pointer(object) {
                            known.insert(p, (at, child));
                        }
                    }
                }
                known
            });
            let aliases: Vec<Alias> = candidates
                .into_iter()
                .filter_map(|(position, p)| {
                    let &(entity, child) = known.get(&p)?;
                    let entity = &self.sheet.entities[entity];
                    let offsets = &entity.frame.offsets;
                    let row = offsets
                        .partition_point(|&o| o as usize <= child)
                        .checked_sub(1)?;
                    Some((position, entity.path.clone(), child - offsets[row] as usize))
                })
                .collect();
            if !aliases.is_empty() {
                out.resize_with(values.len(), Vec::new);
                out[at] = aliases;
            }
        }
        out
    }

    pub(super) fn tested(&mut self, truths: &[Vec<u64>], units: &[usize]) {
        if let Some(commit) = self.trace.as_mut().and_then(|r| r.commits.last_mut()) {
            commit.truths.push((truths.to_vec(), units.into()));
        }
    }

    pub(super) fn rows_tested(&mut self, block: usize, positions: &[usize]) {
        if self.extras() {
            let rows: Rc<[usize]> = positions.into();
            let units = Units {
                member: None,
                units: rows.clone(),
                owners: rows,
            };
            self.arms_tested(block, &units);
        }
    }

    pub(super) fn members_tested(
        &mut self,
        at: usize,
        block: usize,
        kids: Rc<[usize]>,
        parents: Rc<[usize]>,
    ) {
        if self.extras() {
            let units = Units {
                member: Some(at),
                units: kids,
                owners: parents,
            };
            self.arms_tested(block, &units);
        }
    }

    fn arms_tested(&mut self, block: usize, units: &Units) {
        if !self.extras() {
            return;
        }
        let plan = self.plan;
        let Some(Native::Match { conditions, .. }) = plan.flat(block).native() else {
            return;
        };
        let picks = match units.member {
            Some(_) => self.members.get(block),
            None => self.arms.get(block),
        };
        let chosen: Vec<Option<usize>> = units
            .units
            .iter()
            .map(|&unit| picks.and_then(|picks| picks.get(unit).copied().flatten()))
            .collect();
        for (arm, condition) in conditions.iter().enumerate() {
            let locals: Vec<usize> = (0..chosen.len())
                .filter(|&at| chosen[at].is_some_and(|picked| picked < arm))
                .collect();
            if locals.is_empty() {
                continue;
            }
            let subset = units.subset(&locals);
            let truths = match condition {
                None => vec![true; locals.len()],
                Some(program) => {
                    let (leaf, failed) = self.attempt(&subset, program);
                    self.faults.clear();
                    (0..locals.len())
                        .map(|at| !failed.get(at).copied().unwrap_or(false) && leaf.truthy(at))
                        .collect()
                }
            };
            if let Some(recorder) = self.trace.as_mut() {
                recorder.arms.push((block, arm, subset.units, truths));
            }
        }
    }

    pub(super) fn inputs_tested(&mut self, block: usize, table: &Table, units: &Units) {
        if !self.extras() {
            return;
        }
        let plan = self.plan;
        let BlockKind::DecisionTable(ir) = &plan.rule(block).kind else {
            return;
        };
        let compiled: Vec<_> = table.inputs().collect();
        let Some(columns) = Self::table_columns(ir, compiled.len()) else {
            return;
        };
        let count = units.units.len();
        let words = table.words();
        let rules = table
            .picked()
            .first()
            .map_or(words * 64, |output| output.cells.len());
        let cell = |rule: usize, column: usize| -> Option<Arc<str>> {
            let rule = ir.rules.get(table.origin(rule) as usize)?;
            rule.get(&ir.inputs[columns[column]].id)
                .filter(|cell| !cell.is_empty())
                .cloned()
        };
        let mut passed: Vec<Vec<u64>> = Vec::with_capacity(compiled.len());
        for &(input, field) in &compiled {
            let mut matching = table.matching(count);
            let blank = table.blank(input).to_vec();
            let mut exact: Vec<usize> = Vec::new();
            match field {
                Some(field) => {
                    let (leaf, failed) = self.attempt(units, field);
                    self.faults.clear();
                    table.matched(
                        self.runner,
                        &self.state.context,
                        input,
                        &leaf,
                        &mut matching,
                    );
                    let mut values: Vec<(usize, usize, Variable)> = Vec::new();
                    for at in 0..count {
                        if failed.get(at).copied().unwrap_or(false) {
                            exact.push(at);
                        } else if matching.host[at] {
                            exact.push(at);
                            values.push((at, input, leaf.get(at)));
                        }
                    }
                    for &at in &exact {
                        matching.all[at * words..(at + 1) * words].copy_from_slice(&blank);
                    }
                    for (at, _, rule, outcome) in self.cells_tested(&mut values, rules, &cell) {
                        if matches!(outcome, Ok(true)) {
                            Bits::set(&mut matching.all[at * words..(at + 1) * words], rule, true);
                        }
                    }
                }
                None => {
                    table.plain(input, &mut matching, |program, locals| {
                        let out = self.attempt(&units.subset(locals), program);
                        self.faults.clear();
                        out
                    });
                    exact = (0..count).filter(|&at| matching.host[at]).collect();
                    for &at in &exact {
                        matching.all[at * words..(at + 1) * words].copy_from_slice(&blank);
                    }
                    let mut groups: Vec<(u64, Vec<usize>)> = Vec::new();
                    for rule in (0..rules).filter(|&rule| !Bits::get(&blank, rule)) {
                        let Some(program) = table.program(input, rule) else {
                            continue;
                        };
                        let id = program.program().id;
                        match groups.iter_mut().find(|(seen, _)| *seen == id) {
                            Some((_, rules)) => rules.push(rule),
                            None => groups.push((id, vec![rule])),
                        }
                    }
                    if !exact.is_empty() {
                        let subset = units.subset(&exact);
                        for (_, group) in &groups {
                            let Some(program) = table.program(input, group[0]) else {
                                continue;
                            };
                            let (leaf, failed) = self.attempt(&subset, program);
                            self.faults.clear();
                            for (i, &at) in exact.iter().enumerate() {
                                if !failed.get(i).copied().unwrap_or(false) && leaf.truthy(i) {
                                    for &rule in group {
                                        Bits::set(
                                            &mut matching.all[at * words..(at + 1) * words],
                                            rule,
                                            true,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
            passed.push(matching.all);
        }
        let same = |a: usize, b: usize| {
            ir.inputs
                .iter()
                .all(|input| ir.rules[a].get(&input.id) == ir.rules[b].get(&input.id))
        };
        let origins: Vec<usize> = (0..rules).map(|rule| table.origin(rule) as usize).collect();
        let mapped: Vec<Option<usize>> = (0..ir.rules.len())
            .map(|rule| {
                origins.iter().position(|&o| o == rule).or_else(|| {
                    origins
                        .iter()
                        .position(|&o| o < ir.rules.len() && same(o, rule))
                })
            })
            .collect();
        let width = ir.inputs.len().div_ceil(8);
        let bytes: Vec<Vec<u8>> = (0..count)
            .map(|at| {
                let mut bytes = vec![0u8; ir.rules.len() * width];
                for (rule, compiled) in mapped.iter().enumerate() {
                    for column in 0..ir.inputs.len() {
                        let pass = match columns.iter().position(|&c| c == column) {
                            None => true,
                            Some(k) => compiled.is_some_and(|compiled| {
                                Bits::get(&passed[k][at * words..(at + 1) * words], compiled)
                            }),
                        };
                        if pass {
                            bytes[rule * width + column / 8] |= 1 << (column % 8);
                        }
                    }
                }
                bytes
            })
            .collect();
        if let Some(recorder) = self.trace.as_mut() {
            recorder.passes.push((block, units.units.clone(), bytes));
        }
    }

    pub(super) fn facts(&mut self) -> Option<Facts> {
        let recorder = self.trace.take()?;
        let blocks = match self.sheet.entities.is_empty() {
            true => 0,
            false => self.plan.blocks.rules.len(),
        };
        let frames = (0..blocks)
            .map(|block| {
                let entity = &self.sheet.entities[self.entity_of(block)?];
                Some(entity.frame.clone())
            })
            .collect();
        Some(Facts {
            recorder,
            arms: std::mem::take(&mut self.arms),
            members: std::mem::take(&mut self.members),
            chosen: std::mem::take(&mut self.chosen),
            frames,
        })
    }
}

impl Facts {
    pub(super) fn extras(&self) -> bool {
        self.recorder.extras
    }

    pub(super) fn traces(
        &self,
        cx: &Cx,
        order: &[Property],
        output: &ColumnarOutput,
        starts: Option<Vec<Option<Variable>>>,
        render: &Render,
    ) -> Rendered {
        let stores: SmallVec<[Option<Variable>; 1]> = (0..output.rows)
            .map(|row| {
                output
                    .errors
                    .get(row)
                    .is_none_or(Option::is_none)
                    .then(|| output.row(row))
            })
            .collect();
        let mut replays = starts.unwrap_or_default();
        let mut executions: SmallVec<[Vec<BlockExecution>; 1]> =
            (0..output.rows).map(|_| Vec::new()).collect();
        let mut commits: SmallVec<[(usize, usize); 16]> = self
            .recorder
            .commits
            .iter()
            .enumerate()
            .map(|(at, commit)| (commit.block, at))
            .collect();
        commits.sort_unstable();
        for (events, rows) in &self.recorder.walked {
            let blocks = || {
                events.iter().filter_map(|event| match event {
                    Event::Commit(block) => Some(*block),
                    Event::Select(_) => None,
                })
            };
            let count = blocks().count();
            for &row in rows {
                let Some(store) = &stores[row] else {
                    continue;
                };
                executions[row].reserve(count);
                for block in blocks() {
                    let first = commits.partition_point(|&(b, _)| b < block);
                    if let Some(commit) = commits[first..]
                        .iter()
                        .take_while(|&&(b, _)| b == block)
                        .map(|&(_, at)| &self.recorder.commits[at])
                        .find(|commit| local(&commit.rows, row).is_some())
                    {
                        let replay = replays.get_mut(row).and_then(Option::as_mut);
                        self.executed(cx, commit, row, store, replay, &mut executions[row]);
                    }
                }
            }
        }
        let traces = stores
            .iter()
            .zip(executions)
            .enumerate()
            .map(|(row, (store, executions))| {
                let store = store.as_ref()?;
                let bare = (render.bare)(row);
                let properties = || {
                    order
                        .iter()
                        .filter(|_| !bare)
                        .filter_map(|property| Some((property, store.dot(&property.path)?)))
                };
                match (render.format)(row) {
                    TraceFormat::Off => None,
                    TraceFormat::Legacy => Some(PolicyTrace::Legacy(Trace {
                        engine_version: engine_version(),
                        properties: properties()
                            .map(|(property, v)| (property.path.clone(), v.deep_clone()))
                            .collect(),

                        executions,
                    })),
                    TraceFormat::V1 => {
                        let request = std::cell::OnceCell::new();
                        let collection = |path: &str| match request
                            .get_or_init(|| (render.request)(row))
                            .dot(path)
                        {
                            Some(Variable::Array(items)) => Some(items.borrow().len()),
                            _ => None,
                        };
                        let document = PolicyDocument {
                            executions: &executions,
                            collection: &collection,
                            evaluation: &(render.evaluation)(row),
                        };
                        let text = document.write(properties());
                        Some(PolicyTrace::V1(TraceDocument::new(text, None)))
                    }
                }
            })
            .collect();
        Rendered { stores, traces }
    }

    fn executed(
        &self,
        cx: &Cx,
        commit: &Commit,
        row: usize,
        store: &Variable,
        mut replay: Option<&mut Variable>,
        out: &mut Vec<BlockExecution>,
    ) {
        let block = commit.block;
        let owner = &cx.plan.blocks.refs[block];
        let iteration = cx.plan.plans[block].iteration.as_ref();
        let mut execution = |instance_path: Option<Arc<str>>, unit: usize, member: bool, index| {
            let executed = self.block_trace(cx.plan, commit, unit, member);
            let mut execution = BlockExecution {
                block_id: cx.plan.blocks.rules[block].id.clone(),
                policy_path: (owner.policy_path != *cx.entry).then(|| owner.policy_path.clone()),
                instance_path,
                trace: executed.trace,
                operand_values: HashMap::new(),
                writes: Vec::new(),
                reads: Vec::new(),
            };
            if let Some(replay) = replay.as_deref_mut() {
                let bound = iteration.map(|iteration| (iteration, index));
                let facts = (executed.writes, executed.pick, executed.shared);
                Self::replayed(cx, block, bound, &mut execution, facts, replay);
            }
            out.push(execution);
        };
        let Some((_, path, _)) = iteration else {
            return execution(None, row, false, None);
        };
        if cx.plan.rooted[block].is_some() {
            return execution(Some(path.clone()), row, false, None);
        }
        let Some(Some(frame)) = self.frames.get(block) else {
            return;
        };
        let Some((a, b)) = frame.range(row) else {
            return;
        };
        let single = matches!(store.dot(path), Some(Variable::Object(_)));
        for kid in a..b {
            let instance: Arc<str> = match single {
                true => path.clone(),
                false => Arc::from(format!("{path}.{}", kid - a)),
            };
            execution(Some(instance), kid, true, (!single).then_some(kid - a));
        }
    }

    fn replayed(
        cx: &Cx,
        block: usize,
        bound: Option<(&Iteration, Option<usize>)>,
        execution: &mut BlockExecution,
        (writes, pick, shared): (Vec<WriteTrace>, Option<Pick>, Vec<Alias>),
        store: &Variable,
    ) {
        let owner = &cx.plan.blocks.refs[block];
        let bound = bound.map(|((name, path, owner), index)| {
            let instance = match (store.dot(path), index) {
                (Some(Variable::Array(items)), Some(index)) => {
                    items.borrow().get(index).map(Variable::shallow_clone)
                }
                (Some(found @ Variable::Object(_)), _) => Some(found),
                _ => None,
            };
            let wrapper = owner
                .as_ref()
                .zip(instance.as_ref())
                .and_then(|(owner, instance)| {
                    let missing = instance
                        .as_object()
                        .is_some_and(|fields| fields.borrow().get_str(owner).is_none());
                    let parent = path.rsplit_once('.').map(|(parent, _)| parent)?;
                    let parent = store.dot(parent).filter(|_| missing)?;
                    let wrapper = instance.depth_clone(1);
                    wrapper.as_object()?.borrow_mut().insert_str(owner, parent);
                    Some((owner, wrapper))
                });
            (name, instance, wrapper)
        });
        for (at, write) in writes.iter().enumerate() {
            let value = match at == 0 && !shared.is_empty() {
                true => Self::aliased(store, &write.value, &shared),
                false => write.value.deep_clone(),
            };
            let relative = bound.as_ref().and_then(|(name, instance, wrapper)| {
                let rest = write.path.strip_prefix(name.as_ref())?.strip_prefix('.')?;
                let target = wrapper
                    .as_ref()
                    .map(|(_, wrapper)| wrapper)
                    .or(instance.as_ref());
                Some((rest, target))
            });
            match relative {
                Some((rest, Some(target))) => {
                    target.dot_insert(rest, value);
                }
                Some((_, None)) => {}
                None => {
                    store.dot_insert(&write.path, value);
                }
            }
        }
        let scoped = match &bound {
            None => store.shallow_clone(),
            Some((name, instance, wrapper)) => {
                let scoped = store.depth_clone(1);
                let target = wrapper
                    .as_ref()
                    .map(|(_, wrapper)| wrapper)
                    .or(instance.as_ref());
                if let (Some(fields), Some(target)) = (scoped.as_object(), target) {
                    let mut fields = fields.borrow_mut();
                    fields.remove(&Variable::dollar_key());
                    fields.insert_str(name, target.shallow_clone());
                }
                scoped
            }
        };
        if let Some(reads) = cx.artifact.reads.get(owner) {
            for read in reads.iter() {
                if read.via_alias || read.unresolved {
                    continue;
                }
                if let Some(value) = scoped.dot(&read.path) {
                    execution
                        .operand_values
                        .entry(read.path.clone())
                        .or_insert_with(|| value.deep_clone());
                }
            }
        }
        if let Some(plan) = cx.artifact.read_plans.get(owner) {
            let mut reads: Vec<Arc<str>> = plan.unconditional.to_vec();
            if let Some(pick) = &pick {
                pick.collect_reads(plan, &mut reads);
            }
            reads.sort();
            reads.dedup();
            execution.reads = reads;
        }
        execution.writes = writes;
        if let Some((_, Some(instance), Some((owner, wrapper)))) = &bound {
            if let (Some(written), Some(target)) = (wrapper.as_object(), instance.as_object()) {
                let mut target = target.borrow_mut();
                for (key, value) in written.borrow().iter() {
                    if key.as_str() != owner.as_ref() {
                        target.insert(key.clone(), value.shallow_clone());
                    }
                }
            }
        }
    }

    fn aliased(store: &Variable, value: &Variable, shared: &[Alias]) -> Variable {
        let item = |path: &str, index: usize| match store.dot(path) {
            Some(Variable::Array(items)) => items.borrow().get(index).map(Variable::shallow_clone),
            _ => None,
        };
        if let Some(found) = shared
            .iter()
            .find(|(position, _, _)| position.is_none())
            .and_then(|(_, path, index)| item(path, *index))
        {
            return found;
        }
        let value = value.deep_clone();
        if let Variable::Array(items) = &value {
            let mut items = items.borrow_mut();
            for (position, path, index) in shared {
                let found = position.zip(item(path, *index));
                if let Some((slot, found)) = found.and_then(|(p, f)| Some((items.get_mut(p)?, f))) {
                    *slot = found;
                }
            }
        }
        value
    }

    fn late(&self, block: usize, arm: usize, unit: usize) -> bool {
        self.recorder
            .arms
            .iter()
            .rev()
            .filter(|(b, a, _, _)| *b == block && *a == arm)
            .find_map(|(_, _, units, truths)| truths.get(local(units, unit)?).copied())
            .unwrap_or(false)
    }

    fn block_trace(
        &self,
        plan: &PolicyPlan,
        commit: &Commit,
        unit: usize,
        member: bool,
    ) -> Executed {
        let block = commit.block;
        let extras = self.recorder.extras;
        let mut writes = Vec::new();
        let mut write = |path: &Arc<str>, value: &Variable| {
            if extras && !path.is_empty() {
                writes.push(WriteTrace {
                    path: path.clone(),
                    value: value.clone(),
                });
            }
        };
        let shared = match extras {
            true => commit.shared(unit),
            false => Vec::new(),
        };
        let (trace, pick, shared) = match &plan.blocks.rules[block].kind {
            BlockKind::Expression(ir) => {
                let value = match ir.key.is_empty() || ir.value.is_empty() {
                    true => Variable::Null,
                    false => {
                        let value = commit.written(None, unit).unwrap_or(Variable::Null);
                        write(&ir.key, &value);
                        value
                    }
                };
                let trace = BlockTrace::Expression {
                    property: ir.key.clone(),
                    value,
                };
                (trace, None, shared)
            }
            BlockKind::Assertion(ir) => {
                let result = !ir.conditions.is_empty()
                    && matches!(commit.written(None, unit), Some(Variable::Bool(true)));
                write(&ir.output, &Variable::Bool(result));
                let trace = BlockTrace::Assertion {
                    result,
                    conditions: commit
                        .truths
                        .iter()
                        .find_map(|(truths, units)| {
                            let local = units.binary_search(&unit).ok()?;
                            Some(
                                ir.conditions
                                    .iter()
                                    .zip(truths)
                                    .map(|(condition, truth)| ConditionTrace {
                                        id: condition.id.clone(),
                                        result: Bits::get(truth, local),
                                    })
                                    .collect(),
                            )
                        })
                        .unwrap_or_default(),
                };
                (trace, None, Vec::new())
            }
            BlockKind::Match(ir) => {
                let arms = match member {
                    true => self.members.get(block),
                    false => self.arms.get(block),
                };
                let matched = arms.and_then(|arms| arms.get(unit).copied().flatten());
                let tried = matched.map_or(ir.arms.len(), |arm| arm + 1);
                let shown = match extras {
                    true => ir.arms.len(),
                    false => tried.min(ir.arms.len()),
                };
                let matched_arm = matched
                    .and_then(|arm| ir.arms.get(arm))
                    .map(|arm| arm.id.clone());
                let value = commit.written(None, unit).unwrap_or(Variable::Null);
                write(&ir.key, &value);
                let trace = BlockTrace::Match {
                    matched_arm: matched_arm.clone(),
                    value,
                    arms: ir.arms[..shown]
                        .iter()
                        .enumerate()
                        .map(|(at, arm)| ConditionTrace {
                            id: arm.id.clone(),
                            result: match at < tried {
                                true => Some(at) == matched,
                                false => self.late(block, at, unit),
                            },
                        })
                        .collect(),
                };
                let pick = extras.then(|| Pick::Match(MatchSelection { matched_arm }));
                (trace, pick, shared)
            }
            BlockKind::DecisionTable(ir) => {
                return self.table_trace(plan, commit, ir, unit);
            }
        };
        Executed {
            trace,
            writes,
            pick,
            shared,
        }
    }

    fn table_trace(
        &self,
        plan: &PolicyPlan,
        commit: &Commit,
        ir: &DecisionTableIr,
        unit: usize,
    ) -> Executed {
        let block = commit.block;
        let extras = self.recorder.extras;
        let mut matched_rows: Vec<u32> = Vec::new();
        let mut evaluations: Vec<HashMap<Arc<str>, Variable>> = Vec::new();
        let mut used: Vec<(u32, Arc<str>)> = Vec::new();
        let mut writes: Vec<WriteTrace> = Vec::new();
        let mut written: Vec<Arc<str>> = Vec::new();
        let mut collected: Vec<(Arc<str>, Vec<Variable>)> = ir
            .outputs
            .iter()
            .filter(|output| output.collect && !output.field.is_empty())
            .map(|output| (output.field.clone(), Vec::new()))
            .collect();
        collected.dedup_by(|a, b| a.0 == b.0);
        if let (Some(table), Some(chosen)) = (&plan.flat(block).table, self.chosen.get(block)) {
            let words = table.words();
            let matched = chosen
                .matched
                .get(unit * words..(unit + 1) * words)
                .unwrap_or_default();
            let picked = table.picked();
            let collects = picked.iter().any(|output| output.collect);
            let mut pending = picked.iter().filter(|output| !output.collect).count();
            let mut taken = vec![false; picked.len()];
            let mut items: Vec<(&Arc<str>, usize)> = Vec::new();
            for rule in Bits::rows(matched) {
                if !collects && pending == 0 && !matched_rows.is_empty() {
                    break;
                }
                let origin = table.origin(rule);
                let mut values: HashMap<Arc<str>, Variable> = HashMap::new();
                for (at, output) in picked.iter().enumerate() {
                    if !output.fills(rule) || (!output.collect && taken[at]) {
                        continue;
                    }
                    let field = ir
                        .outputs
                        .iter()
                        .find(|o| o.id == output.id)
                        .map_or_else(|| output.field.clone(), |o| o.field.clone());
                    let value = match output.collect {
                        true => {
                            let index = match items.iter_mut().find(|(f, _)| **f == output.field) {
                                Some((_, count)) => {
                                    *count += 1;
                                    *count - 1
                                }
                                None => {
                                    items.push((&output.field, 1));
                                    0
                                }
                            };
                            commit
                                .written(Some(&output.field), unit)
                                .and_then(|list| list.as_array()?.borrow().get(index).cloned())
                        }
                        false => {
                            taken[at] = true;
                            pending -= 1;
                            match output.constants.get(rule) {
                                Some(Some(constant)) => Some(constant.variable()),
                                _ => commit.written(Some(&output.field), unit),
                            }
                        }
                    }
                    .unwrap_or(Variable::Null);
                    if extras {
                        used.push((origin, output.id.clone()));
                        match output.collect {
                            true => {
                                if let Some((_, list)) =
                                    collected.iter_mut().find(|(f, _)| *f == field)
                                {
                                    list.push(value.clone());
                                }
                            }
                            false => {
                                writes.push(WriteTrace {
                                    path: field.clone(),
                                    value: value.clone(),
                                });
                                written.push(field.clone());
                            }
                        }
                    }
                    values.insert(field, value);
                }
                matched_rows.push(origin);
                evaluations.push(values);
            }
        }
        if extras {
            for output in &ir.outputs {
                if !output.collect && !output.field.is_empty() && !written.contains(&output.field) {
                    writes.push(WriteTrace {
                        path: output.field.clone(),
                        value: Variable::Null,
                    });
                    written.push(output.field.clone());
                }
            }
            writes.extend(collected.into_iter().map(|(path, values)| WriteTrace {
                path,
                value: Variable::from_array(values),
            }));
        }
        let extra = extras
            .then(|| {
                self.recorder
                    .passes
                    .iter()
                    .rev()
                    .filter(|(b, _, _)| *b == block)
                    .find_map(|(_, units, bytes)| bytes.get(local(units, unit)?))
                    .map(|bytes| DecisionTableExtras {
                        input_pass: base64::engine::general_purpose::STANDARD.encode(bytes),
                    })
            })
            .flatten();
        let trace = BlockTrace::DecisionTable {
            matched_ids: matched_rows
                .iter()
                .map(|&rule| {
                    ir.rules
                        .get(rule as usize)
                        .and_then(|rule| rule.get(crate::policy::blocks::ROW_ID_KEY))
                        .filter(|id| !id.is_empty())
                        .cloned()
                })
                .collect(),
            matched_rows,
            evaluations,
            extras: extra,
        };
        Executed {
            trace,
            writes,
            pick: extras.then(|| Pick::Table(TableSelection::used(used))),
            shared: Vec::new(),
        }
    }
}
