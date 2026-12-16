//! A block operating on an object store. Selection retains its original
//! receivers while the scheduler evaluates any conditional dependencies.
use super::blocks::{
    Block, BlockKind, BlockReadPlan, ExecutionContext, ExecutionError, MatchSelection,
    PropertyRead, TableSelection,
};
use super::evaluator::EvalArtifact;
use crate::workspace::types::{BlockExecution, BlockRef, BlockTrace};
use ahash::{HashMap, HashMapExt};
use std::{cell::RefCell, rc::Rc, sync::Arc};
use zen_expression::{Isolate, Variable};
use zen_types::{rccell::RcCell, symbol::Symbol};

pub(crate) type Iteration = (Arc<str>, Arc<str>, Option<Arc<str>>);
pub(crate) struct Record<'a> {
    pub artifact: &'a EvalArtifact,
    pub store: &'a Variable,
    pub env: Variable,
    pub entry: &'a Arc<str>,
    pub trace: bool,
    pub extras: bool,
    pub record_writes: bool,
    pub isolate: &'a RefCell<Isolate>,
    pub executions: Vec<BlockExecution>,
}

pub(crate) enum Selection {
    One(Pick),
    Members {
        path: Arc<str>,
        key: Rc<str>,
        single: bool,
        instances: Vec<Variable>,
        owner: Option<(String, Variable)>,
        picks: Vec<Pick>,
    },
    Empty,
}

impl Selection {
    pub(crate) fn reads(&self, plan: Option<&BlockReadPlan>) -> Vec<Arc<str>> {
        let mut demanded = Vec::new();
        if let Some(plan) = plan {
            match self {
                Self::One(pick) => pick.collect_reads(plan, &mut demanded),
                Self::Members { picks, .. } => {
                    for pick in picks {
                        pick.collect_reads(plan, &mut demanded)
                    }
                    demanded.sort();
                    demanded.dedup();
                }
                Self::Empty => {}
            }
        }
        demanded
    }
}
pub(crate) enum Pick {
    Unconditional,
    Match(MatchSelection),
    Table(TableSelection),
}

impl Pick {
    fn collect_reads(&self, plan: &BlockReadPlan, out: &mut Vec<Arc<str>>) {
        match self {
            Pick::Match(selection) => {
                if let Some(arm_id) = &selection.matched_arm {
                    if let Some(reads) = plan.match_arm_reads(arm_id) {
                        out.extend(reads.iter().cloned());
                    }
                }
            }
            Pick::Table(selection) => {
                for (row_idx, col_id) in &selection.used_cells {
                    out.extend(plan.cell_reads(*row_idx, col_id));
                }
            }
            Pick::Unconditional => {}
        }
    }
}

struct PhaseScope {
    scoped: Variable,
    entity_key: Rc<str>,
}

impl PhaseScope {
    fn new(store: &Variable, entity_key: Rc<str>) -> Self {
        Self {
            scoped: store.depth_clone(1),
            entity_key,
        }
    }

    fn bind(
        &self,
        instance: &Variable,
        owner_binding: &Option<(String, Variable)>,
    ) -> Option<InstanceSlot> {
        let scoped_fields = self.scoped.as_object()?;

        let needs_owner = match (owner_binding, instance.as_object()) {
            (Some((name, _)), Some(fields)) => {
                !fields.borrow().contains_key(&Symbol::from(name.as_str()))
            }
            _ => false,
        };

        let (bound, slot) = if needs_owner {
            let wrapper = instance.depth_clone(1);
            let synthetic_owner = match (owner_binding, wrapper.as_object()) {
                (Some((name, owner_var)), Some(wrapper_fields)) => {
                    let key = Symbol::from(name.as_str());
                    let injected = owner_var.shallow_clone();
                    wrapper_fields
                        .borrow_mut()
                        .insert(key.clone(), injected.shallow_clone());
                    Some((key, injected))
                }
                _ => None,
            };
            let bound = wrapper.shallow_clone();
            (
                bound,
                InstanceSlot::Wrapped {
                    wrapper,
                    synthetic_owner,
                },
            )
        } else {
            (instance.shallow_clone(), InstanceSlot::Direct)
        };

        {
            let mut fields = scoped_fields.borrow_mut();
            fields.remove(&Variable::dollar_key());
            fields.insert(Symbol::from(self.entity_key.as_ref()), bound);
        }
        Some(slot)
    }
}

enum InstanceSlot {
    Direct,
    Wrapped {
        wrapper: Variable,
        synthetic_owner: Option<(Symbol, Variable)>,
    },
}

impl InstanceSlot {
    fn write_back(&self, instance: &Variable) {
        let Self::Wrapped {
            wrapper,
            synthetic_owner,
        } = self
        else {
            return;
        };
        let (Some(written), Some(target)) = (wrapper.as_object(), instance.as_object()) else {
            return;
        };
        let written = written.borrow();
        let mut target = target.borrow_mut();
        for (key, value) in written.iter() {
            if Self::is_injected_owner(synthetic_owner, key.clone(), value) {
                continue;
            }
            target.insert(key.clone(), value.shallow_clone());
        }
    }

    fn is_injected_owner(
        synthetic_owner: &Option<(Symbol, Variable)>,
        key: Symbol,
        value: &Variable,
    ) -> bool {
        match synthetic_owner {
            Some((owner_key, injected)) if owner_key.as_str() == key.as_str() => {
                Self::same_ref(value, injected)
            }
            _ => false,
        }
    }

    fn same_ref(a: &Variable, b: &Variable) -> bool {
        match (a, b) {
            (Variable::Object(x), Variable::Object(y)) => RcCell::ptr_eq(x, y),
            (Variable::Array(x), Variable::Array(y)) => RcCell::ptr_eq(x, y),
            (Variable::String(x), Variable::String(y)) => x == y,
            _ => a == b,
        }
    }
}

impl Record<'_> {
    fn bind_env(&self, isolate: &RefCell<Isolate>) {
        if let Some(fields) = self.env.as_object() {
            fields.borrow_mut().remove(&Variable::dollar_key());
        }
        isolate
            .borrow_mut()
            .set_environment(self.env.shallow_clone());
    }

    fn select_pick(&self, rule: &Block, ctx: &ExecutionContext) -> Result<Pick, ExecutionError> {
        match &rule.kind {
            BlockKind::Match(m) => m.select(ctx).map(Pick::Match),
            BlockKind::DecisionTable(d) => d
                .select_with_index(ctx, self.record_writes)
                .map(Pick::Table),
            BlockKind::Expression(_) | BlockKind::Assertion(_) => Ok(Pick::Unconditional),
        }
    }

    fn commit_pick(
        rule: &Block,
        ctx: &ExecutionContext,
        pick: &Pick,
    ) -> Result<BlockTrace, ExecutionError> {
        match (&rule.kind, pick) {
            (BlockKind::Match(m), Pick::Match(selection)) => m.commit(ctx, selection),
            (BlockKind::DecisionTable(d), Pick::Table(selection)) => d.commit(ctx, selection),
            _ => rule.execute(ctx),
        }
    }

    pub(crate) fn select(
        &self,
        owner: &BlockRef,
        rule: &Block,
        iteration: Option<&Iteration>,
    ) -> Result<Selection, ExecutionError> {
        let Some((entity, iter_path, owner_name)) = iteration else {
            if !matches!(rule.kind, BlockKind::Match(_) | BlockKind::DecisionTable(_)) {
                return Ok(Selection::One(Pick::Unconditional));
            }
            self.bind_env(self.isolate);
            let ctx = ExecutionContext {
                store: self.store,
                policy_path: &owner.policy_path,
                block_id: &rule.id,
                trace: self.trace,
                extras: self.extras,
                write_log: None,
                env_mirror: Some(&self.env),
                isolate: self.isolate,
            };
            return self.select_pick(rule, &ctx).map(Selection::One);
        };
        let Some(target) = self.store.dot(iter_path.as_ref()) else {
            return Ok(Selection::Empty);
        };
        let single = target.as_object().is_some();
        let instances: Vec<Variable> = match target.as_array() {
            Some(arr) => arr.borrow().iter().map(|v| v.shallow_clone()).collect(),
            None if single => vec![target.shallow_clone()],
            None => return Ok(Selection::Empty),
        };
        let owner_binding = owner_name.as_deref().and_then(|name| {
            let owner_path = iter_path.rsplit_once('.').map(|(o, _)| o)?;
            self.store
                .dot(owner_path)
                .map(|var| (name.to_string(), var))
        });
        let entity_key: Rc<str> = Rc::from(entity.as_ref());

        let picks: Vec<Pick> =
            if matches!(rule.kind, BlockKind::Match(_) | BlockKind::DecisionTable(_)) {
                let phase = PhaseScope::new(self.store, entity_key.clone());
                let isolate = self.isolate;
                isolate
                    .borrow_mut()
                    .set_environment(phase.scoped.shallow_clone());
                let mut picks = Vec::with_capacity(instances.len());
                for instance in &instances {
                    let Some(_slot) = phase.bind(instance, &owner_binding) else {
                        picks.push(Pick::Unconditional);
                        continue;
                    };
                    let ctx = ExecutionContext {
                        store: &phase.scoped,
                        policy_path: &owner.policy_path,
                        block_id: &rule.id,
                        trace: self.trace,
                        extras: self.extras,
                        write_log: None,
                        env_mirror: None,
                        isolate,
                    };
                    picks.push(self.select_pick(rule, &ctx)?);
                }
                picks
            } else {
                instances.iter().map(|_| Pick::Unconditional).collect()
            };

        Ok(Selection::Members {
            path: iter_path.clone(),
            key: entity_key,
            single,
            instances,
            owner: owner_binding,
            picks,
        })
    }
    pub(crate) fn commit(
        &mut self,
        owner: &BlockRef,
        rule: &Block,
        selection: Selection,
    ) -> Result<(), ExecutionError> {
        let (iter_path, entity_key, single, instances, owner_binding, picks) = match selection {
            Selection::Empty => return Ok(()),
            Selection::One(pick) => {
                let write_log = (self.trace && (self.extras || self.record_writes))
                    .then(|| RefCell::new(Vec::new()));
                let isolate = self.isolate;
                let env = self.env.shallow_clone();
                let ctx = ExecutionContext {
                    store: self.store,
                    policy_path: &owner.policy_path,
                    block_id: &rule.id,
                    trace: self.trace,
                    extras: self.extras,
                    write_log: write_log.as_ref(),
                    env_mirror: Some(&env),
                    isolate,
                };

                self.bind_env(isolate);
                let bt = Self::commit_pick(rule, &ctx, &pick)?;

                if self.trace {
                    let trace_policy_path =
                        (&owner.policy_path != self.entry).then(|| owner.policy_path.clone());
                    let operand_values =
                        Block::operand_values(self.extras, self.reads_for(owner), self.store);
                    self.executions.push(BlockExecution {
                        block_id: rule.id.clone(),
                        policy_path: trace_policy_path,
                        instance_path: None,
                        trace: bt,
                        operand_values,
                        writes: write_log.map(RefCell::into_inner).unwrap_or_default(),
                        reads: self.execution_reads(owner, &pick),
                    });
                }

                return Ok(());
            }
            Selection::Members {
                path,
                key,
                single,
                instances,
                owner,
                picks,
            } => (path, key, single, instances, owner, picks),
        };
        let trace_policy_path =
            (&owner.policy_path != self.entry).then(|| owner.policy_path.clone());
        let phase = PhaseScope::new(self.store, entity_key);
        let isolate = self.isolate;
        isolate
            .borrow_mut()
            .set_environment(phase.scoped.shallow_clone());
        for (idx, instance) in instances.iter().enumerate() {
            let Some(slot) = phase.bind(instance, &owner_binding) else {
                continue;
            };
            let write_log = (self.trace && (self.extras || self.record_writes))
                .then(|| RefCell::new(Vec::new()));
            let ctx = ExecutionContext {
                store: &phase.scoped,
                policy_path: &owner.policy_path,
                block_id: &rule.id,
                trace: self.trace,
                extras: self.extras,
                write_log: write_log.as_ref(),
                env_mirror: None,
                isolate,
            };
            let result = Self::commit_pick(rule, &ctx, &picks[idx]);
            let operand_values = match (&result, self.trace) {
                (Ok(_), true) => {
                    Block::operand_values(self.extras, self.reads_for(owner), &phase.scoped)
                }
                _ => HashMap::default(),
            };
            slot.write_back(instance);
            let bt = result?;
            if self.trace {
                self.executions.push(BlockExecution {
                    block_id: rule.id.clone(),
                    policy_path: trace_policy_path.clone(),
                    instance_path: Some(match single {
                        true => iter_path.clone(),
                        false => format!("{iter_path}.{idx}").into(),
                    }),
                    trace: bt,
                    operand_values,
                    writes: write_log.map(RefCell::into_inner).unwrap_or_default(),
                    reads: self.execution_reads(owner, &picks[idx]),
                });
            }
        }
        Ok(())
    }

    fn reads_for(&self, owner: &BlockRef) -> &[PropertyRead] {
        if self.extras {
            self.artifact
                .reads
                .get(owner)
                .map(|r| r.as_ref())
                .unwrap_or(&[])
        } else {
            &[]
        }
    }

    fn execution_reads(&self, owner: &BlockRef, pick: &Pick) -> Vec<Arc<str>> {
        if !self.extras {
            return Vec::new();
        }
        let Some(plan) = self.artifact.read_plans.get(owner) else {
            return Vec::new();
        };
        let mut reads: Vec<Arc<str>> = plan.unconditional.to_vec();
        pick.collect_reads(plan, &mut reads);
        reads.sort();
        reads.dedup();
        reads
    }
}

impl Block {
    fn operand_values(
        extras: bool,
        reads: &[PropertyRead],
        store: &Variable,
    ) -> HashMap<Arc<str>, Variable> {
        let mut out: HashMap<Arc<str>, Variable> = HashMap::new();
        if !extras {
            return out;
        }
        for read in reads {
            if read.via_alias || read.unresolved {
                continue;
            }
            if let Some(value) = store.dot(&read.path) {
                out.entry(read.path.clone())
                    .or_insert_with(|| value.deep_clone());
            }
        }
        out
    }
}
