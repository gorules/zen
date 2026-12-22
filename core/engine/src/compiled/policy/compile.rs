use crate::compiled::access::{Layout, Lifetime, Versions};
use crate::{
    compiled::compiler::{table::Table, Expr, Projection},
    policy::{
        blocks::{BlockKind, ConditionOperator},
        evaluator::EvalArtifact,
        queries::{dependency::WriteScope, scope::EntityForm},
        refs::RefPoolIndex,
        BlockRef, EvaluationError,
    },
};
use ahash::HashMap;
use std::sync::Arc;
use zen_expression::{context::location, lane::LaneProgram, Variable};

pub(crate) struct Entity {
    pub name: Arc<str>,
    pub path: Arc<str>,
    pub owner: Option<Arc<str>>,
}
pub(crate) struct Arm {
    pub id: Arc<str>,
    pub condition: Option<Expr>,
    pub value: Option<Expr>,
}
pub(crate) struct Condition {
    pub test: Expr,
    pub depth: u32,
    pub op: ConditionOperator,
}
pub(crate) enum Action {
    Write {
        path: Arc<str>,
        value: Option<Expr>,
    },
    Assert {
        path: Arc<str>,
        conditions: Vec<Condition>,
    },
    Match {
        path: Arc<str>,
        arms: Vec<Arm>,
    },
    Table(Table),
}
pub(crate) struct Instruction {
    pub owner: BlockRef,
    pub op: Action,
    pub entity: Option<Entity>,
    pub access: Versions,
    pub ordered: bool,
    pub branches: Vec<Vec<Arc<str>>>,
    pub label: u64,
}
pub(crate) struct Policy {
    pub source: Arc<EvalArtifact>,
    pub path: Arc<str>,
    pub(crate) instructions: Vec<Instruction>,
    ids: HashMap<BlockRef, usize>,
    pub conditional: HashMap<Arc<str>, Vec<usize>>,
    pub(crate) default: Plan,
}
#[derive(Default)]
pub(crate) struct Plan {
    pub roots: Vec<usize>,
    pub goals: Vec<Arc<str>>,
    required: Vec<Required>,
    pub projection: Option<Projection>,
    pub order: Vec<usize>,
}
struct Required {
    key: Arc<str>,
    optional: Vec<bool>,
    alias: Option<(String, Vec<bool>)>,
}
fn missing(input: &Variable, key: &str, steps: &[bool]) -> bool {
    let mut value = input.clone();
    for (i, k) in key.split('.').enumerate() {
        if !value.is_object() {
            return false;
        }
        match value.dot(k) {
            None | Some(Variable::Null) => return !steps[i..].iter().any(|x| *x),
            Some(x) => value = x,
        }
    }
    false
}
impl Policy {
    pub(crate) fn compile(path: Arc<str>, source: Arc<EvalArtifact>) -> Self {
        crate::compiled::diagnostics::COMPILES
            .set(crate::compiled::diagnostics::compilations() + 1);
        let ids = source
            .rule_by_ref
            .keys()
            .enumerate()
            .map(|(i, k)| (k.clone(), i))
            .collect();
        let mut p = Self {
            path,
            source,
            ids,
            conditional: HashMap::default(),
            instructions: vec![],
            default: Plan::default(),
        };
        for (owner, block) in p.source.rule_by_ref.iter() {
            let entity = match block.write_scope(&p.source.classifier) {
                WriteScope::Entity(name) => {
                    p.source.entity_sources.get(name.as_ref()).map(|e| Entity {
                        name: name.clone(),
                        path: e.path.clone(),
                        owner: e.owner.clone(),
                    })
                }
                _ => None,
            };
            let mut dependencies = Vec::new();
            if let Some(plan) = p.source.read_plans.get(owner) {
                for key in plan.unconditional.iter() {
                    p.resolve(key, &mut dependencies)
                }
            }
            let id = &block.id;
            let optional =
                |s: &Arc<str>, field: &str| (!s.is_empty()).then(|| Expr::new(s, &[id, field]));
            let op = match &block.kind {
                BlockKind::Expression(e) => Action::Write {
                    path: e.key.clone(),
                    value: optional(&e.value, &e.id),
                },
                BlockKind::Match(m) => Action::Match {
                    path: m.key.clone(),
                    arms: m
                        .arms
                        .iter()
                        .map(|a| Arm {
                            id: a.id.clone(),
                            condition: optional(&a.condition, &a.id),
                            value: optional(&a.value, &a.id),
                        })
                        .collect(),
                },
                BlockKind::Assertion(a) => Action::Assert {
                    path: a.output.clone(),
                    conditions: a
                        .conditions
                        .iter()
                        .map(|c| Condition {
                            test: Expr::new(&c.expression, &[id, &c.id]),
                            depth: c.depth,
                            op: c.operator,
                        })
                        .collect(),
                },
                BlockKind::DecisionTable(t) => Action::Table(Table::policy(id, t)),
            };
            let plan = p.source.read_plans.get(owner);
            let branches: Vec<_> = match &op {
                Action::Match { arms, .. } => arms
                    .iter()
                    .map(|arm| {
                        plan.and_then(|p| p.match_arm_reads(&arm.id))
                            .unwrap_or_default()
                            .to_vec()
                    })
                    .collect(),
                Action::Table(table) => (0..table.rules.len())
                    .flat_map(|row| {
                        table.columns.iter().map(move |c| {
                            plan.map(|p| p.cell_reads(row as u32, &c.id))
                                .unwrap_or_default()
                        })
                    })
                    .collect(),
                _ => vec![],
            };
            for key in branches.iter().flatten() {
                if !p.conditional.contains_key(key) {
                    let mut ids = Vec::new();
                    p.resolve(key, &mut ids);
                    p.conditional.insert(key.clone(), ids);
                }
            }
            let ordered = entity.as_ref().is_some_and(|entity| {
                p.source.reads.get(owner).is_some_and(|reads| {
                    reads.iter().any(|read| {
                        let path: &str = read.path.as_ref();
                        path == entity.name.as_ref()
                            || path == entity.path.as_ref()
                            || path.starts_with(&format!("{}.", entity.path))
                            || entity.owner.as_ref().is_some_and(|o| {
                                path == o.as_ref()
                                    || path.starts_with(&format!("{}.{}", entity.name, o))
                            })
                    })
                })
            });
            let mut access = Versions::new(dependencies);
            access.lifetime = Lifetime::Retained;
            p.instructions.push(Instruction {
                op,
                owner: owner.clone(),
                access,
                ordered,
                branches,
                entity,
                label: location(&[&owner.policy_path, id]),
            });
        }
        p.default = p.plan(&[]).unwrap_or_default();
        p
    }
    pub(crate) fn resolve(&self, mut key: &str, out: &mut Vec<usize>) {
        loop {
            let writers = self.source.eval_graph.demand_writers_for(key);
            if !writers.is_empty() {
                for owner in writers {
                    if let Some(&id) = self.ids.get(owner) {
                        if !out.contains(&id) {
                            out.push(id)
                        }
                    }
                }
                return;
            }
            let Some((prefix, _)) = key.rsplit_once('.') else {
                return;
            };
            key = prefix;
        }
    }
    pub(crate) fn plan(&self, goals: &[Arc<str>]) -> Result<Plan, EvaluationError> {
        let a = &self.source;
        for goal in goals {
            if !a.eval_graph.contains(goal) {
                return Err(EvaluationError::GoalNotFound(goal.clone()));
            }
        }
        let goals = if goals.is_empty() {
            a.eval_graph.terminal_sinks(&a.members)
        } else {
            goals.to_vec()
        };
        let form = EntityForm::new(&a.entity_sources);
        let mut roots = vec![];
        for key in &goals {
            self.resolve(key, &mut roots)
        }
        let mut required: Vec<_> = a
            .eval_graph
            .reachable_input_paths(&goals, &a.members)
            .into_iter()
            .filter(|key| {
                !form
                    .rewrite(key)
                    .is_some_and(|x| a.eval_graph.written_at(&x, &a.members))
            })
            .map(|key| {
                let alias = key.split_once('.').and_then(|(entity, suffix)| {
                    let path = format!("{}.{suffix}", a.entity_sources.get(entity)?.path);
                    let steps = a.data_model_paths.optional_steps(&path);
                    Some((path, steps))
                });
                Required {
                    optional: a.data_model_paths.optional_steps(&key),
                    key,
                    alias,
                }
            })
            .collect();
        required.sort_by(|a, b| a.key.cmp(&b.key));
        let order = self.order(&roots);
        let projection = if goals == a.eval_graph.terminal_sinks(&a.members) {
            self.fuse(&order)
        } else {
            None
        };
        Ok(Plan {
            roots,
            goals,
            required,
            projection,
            order,
        })
    }
    fn order(&self, roots: &[usize]) -> Vec<usize> {
        let mut order = Vec::new();
        let mut stack: Vec<_> = roots.iter().rev().map(|&id| (id, false)).collect();
        let mut seen = vec![false; self.instructions.len()];
        while let Some((id, emit)) = stack.pop() {
            let step = &self.instructions[id];
            if emit {
                order.push(id);
                continue;
            }
            if std::mem::replace(&mut seen[id], true) {
                continue;
            }
            stack.push((id, true));
            stack.extend(step.access.inputs.iter().rev().map(|&id| (id, false)));
        }
        order
    }
    fn fuse(&self, order: &[usize]) -> Option<Projection> {
        if !self.source.reference_fields.is_empty() {
            return None;
        }
        let mut entries = vec![];
        let mut keys = vec![];
        for &id in order {
            if self.instructions[id].entity.is_some() {
                return None;
            }
            let Action::Write {
                path,
                value: Some(value),
            } = &self.instructions[id].op
            else {
                return None;
            };
            let effects = value.code.as_ref().ok()?.effects(0)?;
            if effects.assigns()
                || effects.reads_root()
                || effects.draws()
                || effects.reads_dollar()
                || path.is_empty()
                || keys.iter().any(|k: &Arc<str>| {
                    k == path
                        || k.strip_prefix(path.as_ref())
                            .is_some_and(|s| s.starts_with('.'))
                        || path
                            .strip_prefix(k.as_ref())
                            .is_some_and(|s| s.starts_with('.'))
                })
            {
                return None;
            }
            entries.push((path.to_string(), value.source.to_string()));
            keys.push(path.clone());
        }
        if entries.is_empty() {
            return None;
        }
        LaneProgram::compile_fused(&entries)
            .ok()
            .map(|code| Projection::new(keys, code))
    }
    /// Validation observes every declared root, including unused inputs,
    /// plus required reads that have no declaration. A passthrough field's
    /// type and validity have no bearing on these checks.
    pub(super) fn validation_sites<'a>(&self, layout: &'a Layout) -> &'a [usize] {
        use crate::policy::queries::path::PathRoot;
        layout.validation_sites.get_or_init(|| {
            layout
                .fields
                .iter()
                .enumerate()
                .filter_map(|(i, (path, _))| {
                    let root = path.split('.').next()?;
                    let observed = |key: &str| key.split('.').next() == Some(root);
                    let declared = self.source.data_model_paths.declares(root)
                        || matches!(
                            self.source.classifier.classify(root),
                            PathRoot::Entity { .. }
                        );
                    (declared
                        || self.default.required.iter().any(|r| {
                            observed(&r.key)
                                || r.alias.as_ref().is_some_and(|(path, _)| observed(path))
                        }))
                    .then_some(i)
                })
                .collect()
        })
    }
    /// A valid dense numeric or boolean row proves validity for other
    /// dense rows with these physical types. Recheck masks on every batch.
    pub(super) fn checked_layout(
        &self,
        input: &zen_expression::lane::Columns,
        layout: &Layout,
        sites: &[usize],
    ) -> bool {
        use zen_expression::lane::Values;
        if input.rows == 0
            || !sites.iter().all(|&i| {
                let c = &input[i].1;
                c.len() >= input.rows
                    && matches!(
                        c.values,
                        Values::I64(_) | Values::Dec(_) | Values::Bool { .. }
                    )
            })
        {
            return false;
        }
        if layout.validated.get().is_none() {
            crate::compiled::diagnostics::record("validate layout", 1, 0);
            let Some(index) = (0..input.rows).find(|&i| sites.iter().all(|&j| input[j].1.valid(i)))
            else {
                return false;
            };
            if self.prepare(input.row(index), &self.default).is_err() {
                return false;
            }
            let _ = layout.validated.set(());
        }
        true
    }
    pub(crate) fn prepare(
        &self,
        input: Variable,
        plan: &Plan,
    ) -> Result<Variable, EvaluationError> {
        let a = &self.source;
        let store = a.input_schema.convert_dates(&input).unwrap_or(input);
        let mut errors = a.input_schema.validate(&store);
        errors.sort_by(|a, b| {
            fn key(s: &str) -> impl Iterator<Item = (&str, Option<usize>)> {
                s.split(['.', '[', ']']).filter(|k| !k.is_empty()).map(|k| {
                    match k.parse::<usize>() {
                        Ok(n) => ("", Some(n)),
                        Err(_) => (k, None),
                    }
                })
            }
            key(&a.path).cmp(key(&b.path))
        });
        if !errors.is_empty() {
            return Err(EvaluationError::InputValidationFailed { errors });
        }
        if !a.reference_fields.is_empty() {
            let pool = RefPoolIndex::from_input(
                &store,
                a.reference_fields.iter().map(|r| r.target.clone()),
            );
            for field in &a.reference_fields {
                let Some(lookup) = pool.pool_for(&field.target) else {
                    continue;
                };
                let Some(value) = store.dot(&field.path) else {
                    continue;
                };
                let resolve = |v: &Variable| lookup.get(&v.as_rc_str()?).cloned();
                if field.array {
                    if let Some(a) = value.as_array() {
                        for v in a.borrow_mut().iter_mut() {
                            if let Some(x) = resolve(v) {
                                *v = x;
                            }
                        }
                    }
                } else if let Some(x) = resolve(&value) {
                    store.dot_insert(&field.path, x);
                }
            }
        }
        let missing: Vec<_> = plan
            .required
            .iter()
            .filter(|r| {
                missing(&store, &r.key, &r.optional)
                    && r.alias.as_ref().is_none_or(|(p, s)| missing(&store, p, s))
            })
            .map(|r| r.key.clone())
            .collect();
        if missing.is_empty() {
            Ok(store)
        } else {
            Err(EvaluationError::MissingRequiredInputs {
                goals: plan.goals.clone(),
                missing,
            })
        }
    }
}
