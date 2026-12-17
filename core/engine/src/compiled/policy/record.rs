//! A block operating on an object store. Selection retains its original
//! receivers while the scheduler evaluates any conditional dependencies.
use crate::policy::blocks::{
    Block, BlockKind, BlockReadPlan, BlockWrites, DecisionTableIr, ExecutionContext,
    ExecutionError, PropertyRead,
};
use crate::policy::evaluator::{Driver, EvalArtifact, InstanceSlot, PhaseScope, Pick};
use crate::workspace::types::{BlockExecution, BlockRef};
use ahash::HashMap;
use std::{cell::RefCell, rc::Rc, sync::Arc};
use zen_expression::{Isolate, Variable};
use zen_types::{rccell::RcCell, symbol::Symbol, variable::VariableMap};

pub(crate) type Iteration = (Arc<str>, Arc<str>, Option<Arc<str>>);
pub(crate) struct Record<'a> {
    pub artifact: &'a EvalArtifact,
    pub store: &'a Variable,
    pub env: Variable,
    pub entry: &'a Arc<str>,
    pub trace: bool,
    pub extras: bool,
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

struct Writes<'a>(Option<MemberWrites<'a>>);

impl BlockWrites for Writes<'_> {
    fn prepare(&self, store: &Variable, path: &str, value: Variable) -> Variable {
        if !matches!(value, Variable::Object(_) | Variable::Array(_)) {
            return value;
        }
        // Retain aliases unless inserting the value would reach the receiver
        // through the visible scope or through the member behind its wrapper.
        let member = self
            .0
            .as_ref()
            .and_then(|m| zen_types::path::DotPath::tail(path, m.name).map(|field| (m, field)));
        if !store.dot_insert_cycles(path, &value)
            && !member.is_some_and(|(m, _)| m.reached_by(&value))
        {
            return value;
        }
        if let Some((member, field)) = member {
            member.defer_field(field);
        }
        value.deep_clone()
    }

    fn collected(
        &self,
        ctx: &ExecutionContext,
        table: &DecisionTableIr,
        mut fields: HashMap<Arc<str>, Vec<Variable>>,
    ) {
        // Apply each collection once in declaration order, including in traces.
        for col in &table.outputs {
            if let Some(values) = fields.remove(&col.field) {
                ctx.write(&col.field, Variable::from_array(values));
            }
        }
    }
}

/// A snapshot must be visible to later table cells in this member, but not
/// included in the next member's copy of its owner. Save only fields whose
/// writes would otherwise close a cycle. Ordinary writes stay live.
struct MemberWrites<'a> {
    name: &'a str,
    wrapped: bool,
    target: &'a Variable,
    saved: RefCell<Vec<SavedField>>,
}

struct SavedField {
    receiver: RcCell<VariableMap>,
    key: Symbol,
    value: Option<Variable>,
}

impl SavedField {
    fn swap(mut self) -> Self {
        self.value = match self.value {
            Some(value) => self.receiver.borrow_mut().insert(self.key.clone(), value),
            None => self.receiver.borrow_mut().remove(&self.key),
        };
        self
    }
}

impl MemberWrites<'_> {
    // A synthetic owner refers to the actual instance behind its scope wrapper.
    fn reached_by(&self, value: &Variable) -> bool {
        self.wrapped
            && matches!(self.target, Variable::Object(o) if value.reaches_any(&[Rc::as_ptr(o).cast()]))
    }

    fn defer_field(&self, path: &str) {
        let mut parent = self.target.shallow_clone();
        let mut fields = path.split('.').peekable();
        while let Some(field) = fields.next() {
            let Variable::Object(receiver) = parent else {
                return;
            };
            let value = receiver.borrow().get_str(field).cloned();
            // Save the leaf or the first missing parent that dot_insert creates.
            match value {
                Some(next) if fields.peek().is_some() => parent = next,
                value => {
                    self.saved.borrow_mut().push(SavedField {
                        receiver,
                        key: Symbol::from(field),
                        value,
                    });
                    break;
                }
            }
        }
    }

    fn stage(self, pending: &mut Vec<SavedField>) {
        let start = pending.len();
        for field in self.saved.into_inner().into_iter().rev() {
            pending.push(field.swap());
        }
        pending[start..].reverse();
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
                writes: None,
                write_log: None,
                env_mirror: Some(&self.env),
                isolate: self.isolate,
            };
            return Driver::select_pick(rule, &ctx).map(Selection::One);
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
                        writes: None,
                        write_log: None,
                        env_mirror: None,
                        isolate,
                    };
                    picks.push(Driver::select_pick(rule, &ctx)?);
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
                let write_log = self.trace.then(|| RefCell::new(Vec::new()));
                let isolate = self.isolate;
                let env = self.env.shallow_clone();
                let ctx = ExecutionContext {
                    store: self.store,
                    policy_path: &owner.policy_path,
                    block_id: &rule.id,
                    trace: self.trace,
                    extras: self.extras,
                    writes: Some(&Writes(None)),
                    write_log: write_log.as_ref(),
                    env_mirror: Some(&env),
                    isolate,
                };

                self.bind_env(isolate);
                let bt = Driver::commit_pick(rule, &ctx, &pick)?;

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
        let mut pending = Vec::new();
        for (idx, instance) in instances.iter().enumerate() {
            let Some(slot) = phase.bind(instance, &owner_binding) else {
                continue;
            };
            let write_log = self.trace.then(|| RefCell::new(Vec::new()));
            let writes = Writes(Some(MemberWrites {
                name: &phase.entity_key,
                wrapped: matches!(slot, InstanceSlot::Wrapped { .. }),
                target: instance,
                saved: RefCell::default(),
            }));
            let ctx = ExecutionContext {
                store: &phase.scoped,
                policy_path: &owner.policy_path,
                block_id: &rule.id,
                trace: self.trace,
                extras: self.extras,
                writes: Some(&writes),
                write_log: write_log.as_ref(),
                env_mirror: None,
                isolate,
            };
            let result = Driver::commit_pick(rule, &ctx, &picks[idx]);
            let operand_values = match (&result, self.trace) {
                (Ok(_), true) => {
                    Block::operand_values(self.extras, self.reads_for(owner), &phase.scoped)
                }
                _ => HashMap::default(),
            };
            slot.write_back(instance);
            if let Some(member) = writes.0 {
                member.stage(&mut pending);
            }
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
        for field in pending {
            field.swap();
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
