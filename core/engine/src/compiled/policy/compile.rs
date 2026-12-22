use crate::compiled::access::{Layout, Lifetime, Read, Versions, Write};
use crate::{
    compiled::{
        compiler::{Expr, Projection},
        program::*,
    },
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
    pub path: Read,
    pub owner: Option<(Arc<str>, Read)>,
}
pub(crate) struct Dependency {
    pub path: Arc<str>,
    pub writers: Vec<Id>,
}
pub(crate) struct Demand {
    pub owner: BlockRef,
    pub entity: Option<Entity>,
    pub iteration: Iteration,
    pub branches: Vec<Vec<Dependency>>,
    pub reads: Vec<Arc<str>>,
    pub operands: Vec<Read>,
}
pub(crate) type Block = Step<Demand>;
struct Reference {
    path: Write,
    target: Arc<str>,
    array: bool,
}
pub(crate) struct Policy {
    pub source: Arc<EvalArtifact>,
    pub path: Arc<str>,
    pub code: Program<Demand>,
    refs: Vec<Reference>,
    ids: HashMap<BlockRef, Id>,
    pub(crate) default: Plan,
    goals: std::sync::Mutex<Vec<Arc<Plan>>>,
}
#[derive(Default)]
pub(crate) struct Plan {
    pub roots: Vec<Id>,
    pub goals: Vec<Arc<str>>,
    required: Vec<Required>,
    pub projection: Option<Projection>,
    pub order: Vec<Id>,
    pub writes: Vec<Write>,
}
struct Required {
    key: Read,
    optional: Vec<bool>,
    alias: Option<(Read, Vec<bool>)>,
}
impl Required {
    fn missing(input: &Variable, key: &Read, steps: &[bool]) -> bool {
        let mut value = input.clone();
        for (i, k) in key.parts().iter().enumerate() {
            if !value.is_object() {
                return false;
            }
            match value
                .as_object()
                .and_then(|v| v.borrow().get_str(k).cloned())
            {
                None | Some(Variable::Null) => return !steps[i..].iter().any(|x| *x),
                Some(x) => value = x,
            }
        }
        false
    }
}
impl Policy {
    pub(crate) fn compile(path: Arc<str>, source: Arc<EvalArtifact>) -> Self {
        crate::compiled::diagnostics::COMPILES
            .set(crate::compiled::diagnostics::compilations() + 1);
        let ids = source
            .rule_by_ref
            .keys()
            .enumerate()
            .map(|(i, k)| (k.clone(), Id(i)))
            .collect();
        let mut p = Self {
            path,
            refs: source
                .reference_fields
                .iter()
                .map(|f| Reference {
                    path: Write::compile(&f.path),
                    target: f.target.clone(),
                    array: f.array,
                })
                .collect(),
            source,
            ids,
            code: Program {
                steps: vec![],
                inputs: Default::default(),
            },
            default: Plan::default(),
            goals: Default::default(),
        };
        for (owner, block) in p.source.rule_by_ref.iter() {
            let entity = match block.write_scope(&p.source.classifier) {
                WriteScope::Entity(name) => {
                    p.source.entity_sources.get(name.as_ref()).map(|e| Entity {
                        name: name.clone(),
                        path: Read::compile(&e.path),
                        owner: e.owner.as_ref().and_then(|name| {
                            Some((
                                name.clone(),
                                Read::compile(&e.path.rsplit_once('.')?.0.into()),
                            ))
                        }),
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
                BlockKind::Expression(e) => {
                    let code = LaneProgram::compile_many_located(
                        &[(&e.key, &e.value)],
                        false,
                        &[location(&[id, &e.id])],
                    );
                    let path = Write::compile(&e.key);
                    let fields = vec![Field {
                        id: e.id.clone(),
                        path: path.clone(),
                        value: e.value.clone(),
                        history: zen_expression::lane::SourceInfo::reads(&e.value, false).nodes,
                    }];
                    Instruction::Assign(Assignment {
                        fields,
                        projection: code
                            .map(|c| Projection::new(vec![path], c))
                            .map_err(crate::compiled::compiler::Fault),
                        assembled: false,
                        repeated: false,
                    })
                }
                BlockKind::Match(m) => {
                    let columns = vec![Target {
                        id: id.clone(),
                        path: Write::compile(&m.key),
                        list: None,
                    }];
                    let rules = m
                        .arms
                        .iter()
                        .map(|a| {
                            let cell = |s| {
                                optional(s, &a.id)
                                    .map(|e| (FieldId(0), e))
                                    .into_iter()
                                    .collect()
                            };
                            Rule {
                                id: Some(a.id.clone()),
                                tests: cell(&a.condition),
                                writes: cell(&a.value),
                            }
                        })
                        .collect();
                    Instruction::Switch(Switch::branches(Dispatch::First, columns, rules))
                }
                BlockKind::Assertion(a) => Instruction::Assert(Assertion {
                    path: Write::compile(&a.output),
                    conditions: a
                        .conditions
                        .iter()
                        .map(|c| Condition {
                            test: Expr::new(&c.expression, &[id, &c.id]),
                            depth: c.depth,
                            op: match c.operator {
                                ConditionOperator::And => Operator::And,
                                ConditionOperator::Or => Operator::Or,
                            },
                        })
                        .collect(),
                }),
                BlockKind::DecisionTable(t) => Instruction::Switch(Switch::policy(id, t)),
            };
            let plan = p.source.read_plans.get(owner);
            let mut branches = vec![];
            if let Instruction::Switch(s) = &op {
                for (row, rule) in s.rules.iter().enumerate() {
                    for col in &s.columns {
                        let paths = match s.mode {
                            Dispatch::First => plan
                                .and_then(|p| p.match_arm_reads(rule.id.as_ref()?))
                                .unwrap_or_default()
                                .to_vec(),
                            _ => plan
                                .map(|p| p.cell_reads(row as u32, &col.id))
                                .unwrap_or_default(),
                        };
                        branches.push(
                            paths
                                .into_iter()
                                .map(|path| {
                                    let mut writers = vec![];
                                    p.resolve(&path, &mut writers);
                                    Dependency { path, writers }
                                })
                                .collect(),
                        );
                    }
                }
            }
            let ordered = entity.as_ref().is_some_and(|entity| {
                p.source.reads.get(owner).is_some_and(|reads| {
                    reads.iter().any(|read| {
                        let path: &str = read.path.as_ref();
                        path == entity.name.as_ref()
                            || path == entity.path.key.as_ref()
                            || path.starts_with(&format!("{}.", entity.path.key))
                            || entity.owner.as_ref().is_some_and(|(o, _)| {
                                path == o.as_ref()
                                    || path.starts_with(&format!("{}.{}", entity.name, o))
                            })
                    })
                })
            });
            let mut access = Versions::new(dependencies);
            access.lifetime = Lifetime::Retained;
            let operands = p
                .source
                .reads
                .get(owner)
                .into_iter()
                .flat_map(|v| v.iter())
                .filter(|r| !r.via_alias && !r.unresolved)
                .map(|r| Read::compile(&r.path))
                .collect();
            let reads = plan.map(|p| p.unconditional.to_vec()).unwrap_or_default();
            let iteration = if ordered {
                Iteration::Ordered
            } else if entity.is_some() {
                Iteration::Each
            } else {
                Iteration::Once
            };
            let binding = Demand {
                owner: owner.clone(),
                iteration,
                entity,
                branches,
                operands,
                reads,
            };
            p.code.steps.push(Step {
                binding,
                op,
                access,
                label: location(&[&owner.policy_path, id]),
            });
        }
        p.default = p.plan(&[]).unwrap_or_default();
        p
    }
    pub(crate) fn resolve(&self, mut key: &str, out: &mut Vec<Id>) {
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
    pub(crate) fn requested(&self, goals: &[Arc<str>]) -> Result<Arc<Plan>, EvaluationError> {
        let mut known = self.goals.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = known.iter().find(|p| p.goals == goals) {
            return Ok(p.clone());
        }
        let plan = Arc::new(self.plan(goals)?);
        if known.len() == 8 {
            known.remove(0);
        }
        known.push(plan.clone());
        Ok(plan)
    }
    fn plan(&self, goals: &[Arc<str>]) -> Result<Plan, EvaluationError> {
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
                    Some((Read::compile(&path.into()), steps))
                });
                Required {
                    optional: a.data_model_paths.optional_steps(&key),
                    key: Read::compile(&key),
                    alias,
                }
            })
            .collect();
        required.sort_by(|a, b| a.key.key.cmp(&b.key.key));
        let order = self.order(&roots);
        let projection = if goals == a.eval_graph.terminal_sinks(&a.members) {
            self.fuse(&order)
        } else {
            None
        };
        let mut writes = vec![];
        for &id in &order {
            match &self.code[id].op {
                Instruction::Assign(a) => writes.extend(a.fields.iter().map(|f| f.path.clone())),
                Instruction::Switch(s) => writes.extend(s.columns.iter().map(|c| c.path.clone())),
                Instruction::Assert(a) => writes.push(a.path.clone()),
                _ => {}
            }
        }
        Ok(Plan {
            writes,
            roots,
            goals,
            required,
            projection,
            order,
        })
    }
    fn order(&self, roots: &[Id]) -> Vec<Id> {
        let mut order = Vec::new();
        let mut stack: Vec<_> = roots.iter().rev().map(|&id| (id, false)).collect();
        let mut seen = vec![false; self.code.steps.len()];
        while let Some((id, emit)) = stack.pop() {
            let step = &self.code[id];
            if emit {
                order.push(id);
                continue;
            }
            if std::mem::replace(&mut seen[id.0], true) {
                continue;
            }
            stack.push((id, true));
            stack.extend(step.access.inputs.iter().rev().map(|&id| (id, false)));
        }
        order
    }
    fn fuse(&self, order: &[Id]) -> Option<Projection> {
        if !self.source.reference_fields.is_empty() {
            return None;
        }
        let mut entries = vec![];
        let mut keys = vec![];
        for &id in order {
            if self.code[id].binding.entity.is_some() {
                return None;
            }
            let Instruction::Assign(assign) = &self.code[id].op else {
                return None;
            };
            let value = assign.fields.first()?;
            let path = &value.path.key;
            if value.value.is_empty() {
                return None;
            }
            let effects = assign.projection.as_ref().ok()?.code.effects(0)?;
            if effects.assigns()
                || effects.reads_root()
                || effects.draws()
                || effects.reads_dollar()
                || path.is_empty()
                || keys.iter().any(|k: &Write| {
                    let k = &k.key;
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
            entries.push((path.to_string(), value.value.to_string()));
            keys.push(value.path.clone());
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
                .schema
                .0
                .iter()
                .enumerate()
                .filter_map(|(i, (path, _))| {
                    let root = path.root();
                    let observed = |key: &Read| key.root() == root;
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
        rows: crate::compiled::Selection,
    ) -> bool {
        use zen_expression::lane::Values;
        if input.rows == 0
            || !sites.iter().all(|&i| {
                let c = &input[i].1;
                c.len() >= input.rows
                    && match c.values {
                        Values::I64(_) | Values::Dec(_) | Values::Bool { .. } => true,
                        Values::Scaled { scale, .. } => scale.len() >= input.rows,
                        _ => false,
                    }
            })
        {
            return false;
        }
        if layout.validated.get().is_none() {
            crate::compiled::diagnostics::Diagnostics::record("validate layout", 1, 0);
            let Some(index) = rows
                .into_iter()
                .find(|&i| sites.iter().all(|&j| input[j].1.valid(i)))
            else {
                return false;
            };
            if self
                .prepare(layout.schema.row(input, index, None), &self.default)
                .is_err()
            {
                return false;
            }
            let _ = layout.validated.set(());
        }
        true
    }
    fn validation_key(s: &str) -> impl Iterator<Item = (&str, Option<usize>)> {
        s.split(['.', '[', ']'])
            .filter(|k| !k.is_empty())
            .map(|k| match k.parse::<usize>() {
                Ok(n) => ("", Some(n)),
                Err(_) => (k, None),
            })
    }
    pub(crate) fn prepare(
        &self,
        input: Variable,
        plan: &Plan,
    ) -> Result<Variable, EvaluationError> {
        let a = &self.source;
        let store = a.input_schema.convert_dates(&input).unwrap_or(input);
        let mut errors = a.input_schema.validate(&store);
        errors.sort_by(|a, b| Self::validation_key(&a.path).cmp(Self::validation_key(&b.path)));
        if !errors.is_empty() {
            return Err(EvaluationError::InputValidationFailed { errors });
        }
        if !self.refs.is_empty() {
            let pool = RefPoolIndex::from_input(&store, self.refs.iter().map(|r| r.target.clone()));
            for field in &self.refs {
                let Some(lookup) = pool.pool_for(&field.target) else {
                    continue;
                };
                let Some(value) = field.path.get(&store) else {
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
                    field.path.insert(&store, x);
                }
            }
        }
        let missing: Vec<_> = plan
            .required
            .iter()
            .filter(|r| {
                Required::missing(&store, &r.key, &r.optional)
                    && r.alias
                        .as_ref()
                        .is_none_or(|(p, s)| Required::missing(&store, p, s))
            })
            .map(|r| r.key.key.clone())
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
